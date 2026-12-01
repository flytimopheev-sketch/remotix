//! Переадресация портов SSH: локальная (`-L`), динамическая SOCKS5 (`-D`) и
//! удалённая (`-R`).
//!
//! Движок работает в потоке терминальной сессии: libssh2 нельзя вызывать из
//! нескольких потоков одновременно, а открытие direct-tcpip-канала хранит
//! состояние в самой сессии. Поэтому за один проход открывается не более
//! одного канала, а остальные соединения ждут в очереди.

use std::io::{self, Read, Write};
use std::net::{Ipv6Addr, Shutdown, TcpListener, TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::models::{SshForward, SshForwardKind};

/// Тайм-аут подключения к цели удалённой переадресации (локальный узел).
const TARGET_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Сколько ждём SOCKS-рукопожатие или открытие канала, прежде чем оборвать
/// соединение.
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);

/// Ответ SOCKS5 «соединение установлено» (`BND.ADDR` = 0.0.0.0:0).
const SOCKS_OK: [u8; 10] = [5, 0, 0, 1, 0, 0, 0, 0, 0, 0];
/// Ответ SOCKS5 «общий отказ».
const SOCKS_FAIL: [u8; 10] = [5, 1, 0, 1, 0, 0, 0, 0, 0, 0];

/// Одно активное соединение: локальный сокет ↔ SSH-канал.
struct Tunnel {
    stream: TcpStream,
    channel: ssh2::Channel,
    /// Данные, ожидающие записи в канал.
    to_channel: Vec<u8>,
    /// Данные, ожидающие записи в сокет (включая отложенный ответ SOCKS).
    to_stream: Vec<u8>,
    stream_closed: bool,
    channel_closed: bool,
    eof_sent: bool,
    shutdown_done: bool,
}

impl Tunnel {
    fn new(
        stream: TcpStream,
        channel: ssh2::Channel,
        to_stream: Vec<u8>,
        to_channel: Vec<u8>,
    ) -> Self {
        Self {
            stream,
            channel,
            to_channel,
            to_stream,
            stream_closed: false,
            channel_closed: false,
            eof_sent: false,
            shutdown_done: false,
        }
    }

    /// Один неблокирующий шаг перекачки. `false` — соединение завершено.
    fn step(&mut self) -> bool {
        let mut buf = [0u8; 16 * 1024];

        // Локальный клиент → канал (SSH-сервер → цель).
        if self.to_channel.is_empty() && !self.stream_closed {
            match self.stream.read(&mut buf) {
                Ok(0) => {
                    self.stream_closed = true;
                    if !self.eof_sent {
                        let _ = self.channel.send_eof();
                        self.eof_sent = true;
                    }
                }
                Ok(n) => self.to_channel.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return false,
            }
        }
        if !self.to_channel.is_empty() {
            match self.channel.write(&self.to_channel) {
                Ok(n) if n > 0 => {
                    self.to_channel.drain(..n);
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return false,
            }
        }

        // Канал → локальный клиент.
        if self.to_stream.is_empty() && !self.channel_closed {
            match self.channel.read(&mut buf) {
                Ok(0) => {
                    self.channel_closed = true;
                    if !self.shutdown_done {
                        let _ = self.stream.shutdown(Shutdown::Write);
                        self.shutdown_done = true;
                    }
                }
                Ok(n) => self.to_stream.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return false,
            }
        }
        if !self.to_stream.is_empty() {
            match self.stream.write(&self.to_stream) {
                Ok(n) if n > 0 => {
                    self.to_stream.drain(..n);
                }
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(_) => return false,
            }
        }

        !(self.stream_closed
            && self.channel_closed
            && self.to_channel.is_empty()
            && self.to_stream.is_empty())
    }
}

/// Фаза SOCKS5-рукопожатия.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SocksPhase {
    /// Приветствие: версия и список методов аутентификации.
    Greeting,
    /// Запрос CONNECT с адресом цели.
    Request,
}

/// Соединение, ожидающее открытия SSH-канала.
struct Pending {
    stream: TcpStream,
    host: String,
    port: u16,
    /// Байты, которые нужно отправить клиенту (ответ SOCKS).
    out: Vec<u8>,
    /// Байты клиента, пришедшие вместе с SOCKS-запросом (ранние данные).
    early: Vec<u8>,
    /// Незавершённое SOCKS-рукопожатие.
    socks: Option<(SocksPhase, Vec<u8>)>,
    /// Правило `-D`: клиенту нужен ответ SOCKS5, а не просто закрытие.
    dynamic: bool,
    deadline: Instant,
}

/// Соединение удалённой переадресации, для которого локальная цель
/// подключается в отдельном потоке (чтобы не блокировать терминал).
struct RemotePending {
    channel: ssh2::Channel,
    rx: mpsc::Receiver<io::Result<TcpStream>>,
    deadline: Instant,
}

struct LocalRule {
    listener: TcpListener,
    forward: SshForward,
}

struct RemoteRule {
    listener: ssh2::Listener,
    forward: SshForward,
}

/// Движок переадресации портов одной SSH-сессии.
pub struct ForwardEngine {
    local: Vec<LocalRule>,
    remote: Vec<RemoteRule>,
    pending: Vec<Pending>,
    remote_pending: Vec<RemotePending>,
    tunnels: Vec<Tunnel>,
}

impl ForwardEngine {
    /// Запускает правила профиля.
    ///
    /// Вызывать, пока сессия ещё блокирующая: удалённый листенер
    /// (`channel_forward_listen`) требует обмена с сервером. Возвращает
    /// движок и сообщения для пользователя.
    pub fn start(session: &ssh2::Session, forwards: &[SshForward]) -> (Self, Vec<String>) {
        let mut engine = Self {
            local: Vec::new(),
            remote: Vec::new(),
            pending: Vec::new(),
            remote_pending: Vec::new(),
            tunnels: Vec::new(),
        };
        let mut notes = Vec::new();

        for forward in forwards.iter().filter(|f| f.enabled) {
            let bind_host = if forward.bind_host.trim().is_empty() {
                "127.0.0.1"
            } else {
                forward.bind_host.trim()
            };
            match forward.kind {
                SshForwardKind::Local | SshForwardKind::Dynamic => {
                    match TcpListener::bind((bind_host, forward.bind_port)) {
                        Ok(listener) => {
                            let _ = listener.set_nonblocking(true);
                            let addr = listener
                                .local_addr()
                                .map(|a| a.to_string())
                                .unwrap_or_else(|_| format!("{bind_host}:{}", forward.bind_port));
                            notes.push(if forward.kind == SshForwardKind::Dynamic {
                                format!("SOCKS5-прокси слушает {addr}")
                            } else {
                                format!(
                                    "переадресация {addr} → {}:{} активна",
                                    forward.target_host, forward.target_port
                                )
                            });
                            engine.local.push(LocalRule {
                                listener,
                                forward: forward.clone(),
                            });
                        }
                        Err(e) => notes.push(format!(
                            "переадресация {}:{} не запущена: {e}",
                            forward.bind_host, forward.bind_port
                        )),
                    }
                }
                SshForwardKind::Remote => {
                    match session.channel_forward_listen(forward.bind_port, Some(bind_host), None) {
                        Ok((listener, bound_port)) => {
                            notes.push(format!(
                                "удалённая переадресация {bind_host}:{bound_port} → {}:{} активна",
                                forward.target_host, forward.target_port
                            ));
                            engine.remote.push(RemoteRule {
                                listener,
                                forward: forward.clone(),
                            });
                        }
                        Err(e) => notes.push(format!(
                            "удалённая переадресация {}:{} не запущена: {e}",
                            forward.bind_host, forward.bind_port
                        )),
                    }
                }
            }
        }

        (engine, notes)
    }

    /// Продвигает все соединения. Вызывается из цикла сессии.
    pub fn poll(&mut self, session: &ssh2::Session) {
        self.accept_local();
        self.step_pending(session);
        self.accept_remote();
        self.collect_remote();
        self.tunnels.retain_mut(Tunnel::step);
    }

    /// Есть ли соединение, ожидающее открытия канала.
    ///
    /// libssh2 хранит состояние открытия канала в сессии, поэтому пока
    /// `channel_direct_tcpip` не завершился, открывать другие каналы
    /// (например, канал метрик) нельзя.
    pub fn has_pending_open(&self) -> bool {
        self.pending.iter().any(|pending| pending.socks.is_none())
    }

    /// Принимает новые подключения к локальным листенерам.
    fn accept_local(&mut self) {
        let mut incoming = Vec::new();
        for rule in &self.local {
            loop {
                match rule.listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(true);
                        let dynamic = rule.forward.kind == SshForwardKind::Dynamic;
                        incoming.push(Pending {
                            stream,
                            host: rule.forward.target_host.clone(),
                            port: rule.forward.target_port,
                            out: Vec::new(),
                            early: Vec::new(),
                            socks: dynamic.then(|| (SocksPhase::Greeting, Vec::new())),
                            dynamic,
                            deadline: Instant::now() + OPEN_TIMEOUT,
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }
        self.pending.extend(incoming);
    }

    /// Продвигает SOCKS-рукопожатия и открывает SSH-каналы.
    fn step_pending(&mut self, session: &ssh2::Session) {
        let now = Instant::now();
        let mut keep = Vec::with_capacity(self.pending.len());
        let mut open_attempted = false;

        for mut pending in self.pending.drain(..) {
            if now >= pending.deadline {
                if pending.dynamic {
                    let _ = pending.stream.set_nonblocking(false);
                    let _ = pending.stream.write_all(&pending.out);
                    let _ = pending.stream.write_all(&SOCKS_FAIL);
                }
                continue;
            }
            if pending.socks.is_some() {
                if !flush_to(&mut pending.stream, &mut pending.out) {
                    continue;
                }
                match step_socks(&mut pending) {
                    SocksDecision::NeedMore => {
                        keep.push(pending);
                        continue;
                    }
                    SocksDecision::Failed => {
                        let _ = pending.stream.set_nonblocking(false);
                        let _ = pending.stream.write_all(&pending.out);
                        // При неподдерживаемом методе ответ [5, 0xff] уже
                        // подготовлен; на запрос CONNECT отвечаем общим отказом.
                        if !matches!(pending.socks, Some((SocksPhase::Greeting, _))) {
                            let _ = pending.stream.write_all(&SOCKS_FAIL);
                        }
                        continue;
                    }
                    SocksDecision::Ready => {}
                }
            }

            // libssh2 хранит состояние direct-tcpip в сессии: одновременно
            // можно продвигать только одно открытие.
            if open_attempted {
                keep.push(pending);
                continue;
            }
            open_attempted = true;

            match session.channel_direct_tcpip(&pending.host, pending.port, None) {
                Ok(channel) => {
                    // Ответ SOCKS5 отправляем только после реального
                    // открытия канала, вместе с остальными данными.
                    if pending.dynamic {
                        pending.out.extend_from_slice(&SOCKS_OK);
                    }
                    self.tunnels.push(Tunnel::new(
                        pending.stream,
                        channel,
                        pending.out,
                        pending.early,
                    ));
                }
                Err(e) => {
                    let io_err: io::Error = e.into();
                    if io_err.kind() == io::ErrorKind::WouldBlock {
                        keep.push(pending);
                    } else if pending.dynamic {
                        let _ = pending.stream.set_nonblocking(false);
                        let _ = pending.stream.write_all(&pending.out);
                        let _ = pending.stream.write_all(&SOCKS_FAIL);
                    }
                }
            }
        }

        self.pending = keep;
    }

    /// Принимает входящие соединения удалённых переадресаций.
    fn accept_remote(&mut self) {
        let mut incoming = Vec::new();
        for rule in &mut self.remote {
            while let Ok(channel) = rule.listener.accept() {
                let host = rule.forward.target_host.clone();
                let port = rule.forward.target_port;
                let (tx, rx) = mpsc::channel();
                std::thread::spawn(move || {
                    let _ = tx.send(connect_target(&host, port));
                });
                incoming.push(RemotePending {
                    channel,
                    rx,
                    deadline: Instant::now() + OPEN_TIMEOUT,
                });
            }
        }
        self.remote_pending.extend(incoming);
    }

    /// Забирает результаты подключения к локальным целям удалённых правил.
    fn collect_remote(&mut self) {
        let now = Instant::now();
        let mut keep = Vec::new();
        for pending in self.remote_pending.drain(..) {
            match pending.rx.try_recv() {
                Ok(Ok(stream)) => {
                    let _ = stream.set_nonblocking(true);
                    self.tunnels
                        .push(Tunnel::new(stream, pending.channel, Vec::new(), Vec::new()));
                }
                Ok(Err(_)) => {}
                Err(mpsc::TryRecvError::Empty) => {
                    if now < pending.deadline {
                        keep.push(pending);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {}
            }
        }
        self.remote_pending = keep;
    }
}

/// Результат шага SOCKS-рукопожатия.
enum SocksDecision {
    NeedMore,
    Ready,
    Failed,
}

/// Читает и продвигает SOCKS5-рукопожатие. `Ready` — цель известна,
/// можно открывать канал.
fn step_socks(pending: &mut Pending) -> SocksDecision {
    let Some((phase, buf)) = pending.socks.as_mut() else {
        return SocksDecision::Ready;
    };
    if !read_available(&mut pending.stream, buf) {
        return SocksDecision::Failed;
    }

    if *phase == SocksPhase::Greeting {
        if buf.len() < 2 {
            return SocksDecision::NeedMore;
        }
        if buf[0] != 5 {
            return SocksDecision::Failed;
        }
        let methods = buf[1] as usize;
        if buf.len() < 2 + methods {
            return SocksDecision::NeedMore;
        }
        // Поддерживаем только «без аутентификации».
        if !buf[2..2 + methods].contains(&0) {
            pending.out.extend_from_slice(&[5, 0xff]);
            return SocksDecision::Failed;
        }
        pending.out.extend_from_slice(&[5, 0]);
        buf.drain(..2 + methods);
        *phase = SocksPhase::Request;
    }

    match parse_socks_connect(buf) {
        SocksParse::NeedMore => SocksDecision::NeedMore,
        SocksParse::Rejected => SocksDecision::Failed,
        SocksParse::Connect {
            host,
            port,
            consumed,
        } => {
            let early = buf.split_off(consumed);
            pending.early = early;
            pending.host = host;
            pending.port = port;
            pending.socks = None;
            SocksDecision::Ready
        }
    }
}

/// Разобранный SOCKS5-запрос `CONNECT`.
enum SocksParse {
    NeedMore,
    Connect {
        host: String,
        port: u16,
        consumed: usize,
    },
    Rejected,
}

fn parse_socks_connect(buf: &[u8]) -> SocksParse {
    if buf.len() < 4 {
        return SocksParse::NeedMore;
    }
    // Версия 5, команда CONNECT (1).
    if buf[0] != 5 || buf[1] != 1 {
        return SocksParse::Rejected;
    }
    match buf[3] {
        1 => {
            if buf.len() < 10 {
                return SocksParse::NeedMore;
            }
            let host = format!("{}.{}.{}.{}", buf[4], buf[5], buf[6], buf[7]);
            let port = u16::from_be_bytes([buf[8], buf[9]]);
            finished(host, port, 10)
        }
        3 => {
            if buf.len() < 5 {
                return SocksParse::NeedMore;
            }
            let len = buf[4] as usize;
            if len == 0 {
                return SocksParse::Rejected;
            }
            if buf.len() < 5 + len + 2 {
                return SocksParse::NeedMore;
            }
            let Ok(host) = std::str::from_utf8(&buf[5..5 + len]) else {
                return SocksParse::Rejected;
            };
            let port = u16::from_be_bytes([buf[5 + len], buf[6 + len]]);
            finished(host.to_string(), port, 5 + len + 2)
        }
        4 => {
            if buf.len() < 22 {
                return SocksParse::NeedMore;
            }
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&buf[4..20]);
            let host = Ipv6Addr::from(octets).to_string();
            let port = u16::from_be_bytes([buf[20], buf[21]]);
            finished(host, port, 22)
        }
        _ => SocksParse::Rejected,
    }
}

fn finished(host: String, port: u16, consumed: usize) -> SocksParse {
    if host.is_empty() || port == 0 {
        return SocksParse::Rejected;
    }
    SocksParse::Connect {
        host,
        port,
        consumed,
    }
}

/// Пишет всё, что возможно, не блокируясь. `false` — сокет оборвался.
fn flush_to(stream: &mut TcpStream, buf: &mut Vec<u8>) -> bool {
    while !buf.is_empty() {
        match stream.write(buf) {
            Ok(0) => return false,
            Ok(n) => {
                buf.drain(..n);
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
            Err(_) => return false,
        }
    }
    true
}

/// Дочитывает доступные байты. `false` — сокет закрыт или сломан.
fn read_available(stream: &mut TcpStream, buf: &mut Vec<u8>) -> bool {
    let mut chunk = [0u8; 2048];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => return false,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return true,
            Err(_) => return false,
        }
    }
}

/// TCP-подключение к локальной цели удалённой переадресации.
fn connect_target(host: &str, port: u16) -> io::Result<TcpStream> {
    let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "узел не найден");
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, TARGET_CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn socks_ipv4_connect_is_parsed() {
        let request = [5, 1, 0, 1, 10, 0, 0, 5, 0x01, 0xbb];
        match parse_socks_connect(&request) {
            SocksParse::Connect {
                host,
                port,
                consumed,
            } => {
                assert_eq!(host, "10.0.0.5");
                assert_eq!(port, 443);
                assert_eq!(consumed, 10);
            }
            _ => panic!("ожидался CONNECT"),
        }
    }

    #[test]
    fn socks_domain_connect_is_parsed() {
        let request = [
            5, 1, 0, 3, 11, b'e', b'x', b'a', b'm', b'p', b'l', b'e', b'.', b'o', b'r', b'g', 0x00,
            0x50,
        ];
        match parse_socks_connect(&request) {
            SocksParse::Connect {
                host,
                port,
                consumed,
            } => {
                assert_eq!(host, "example.org");
                assert_eq!(port, 80);
                assert_eq!(consumed, 18);
            }
            _ => panic!("ожидался CONNECT"),
        }
    }

    #[test]
    fn socks_ipv6_connect_is_parsed() {
        let mut request = vec![5, 1, 0, 4];
        request.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        request.extend_from_slice(&8080u16.to_be_bytes());
        match parse_socks_connect(&request) {
            SocksParse::Connect { host, port, .. } => {
                assert_eq!(host, "::1");
                assert_eq!(port, 8080);
            }
            _ => panic!("ожидался CONNECT"),
        }
    }

    #[test]
    fn socks_request_waits_for_full_packet() {
        assert!(matches!(
            parse_socks_connect(&[5, 1, 0, 1, 10]),
            SocksParse::NeedMore
        ));
        assert!(matches!(
            parse_socks_connect(&[5, 1, 0, 3, 11, b'a']),
            SocksParse::NeedMore
        ));
        assert!(matches!(parse_socks_connect(&[5, 1]), SocksParse::NeedMore));
    }

    #[test]
    fn socks_rejects_non_connect_commands_and_bad_version() {
        // UDP ASSOCIATE (0x03).
        assert!(matches!(
            parse_socks_connect(&[5, 3, 0, 1, 127, 0, 0, 1, 0, 53]),
            SocksParse::Rejected
        ));
        // SOCKS4.
        assert!(matches!(
            parse_socks_connect(&[4, 1, 0, 1, 127, 0, 0, 1, 0, 53]),
            SocksParse::Rejected
        ));
        // Порт 0.
        assert!(matches!(
            parse_socks_connect(&[5, 1, 0, 1, 127, 0, 0, 1, 0, 0]),
            SocksParse::Rejected
        ));
        // Пустое доменное имя.
        assert!(matches!(
            parse_socks_connect(&[5, 1, 0, 3, 0, 0, 80]),
            SocksParse::Rejected
        ));
    }
}

/// Проверки на живом SSH-сервере (запускаются только явно).
///
/// Нужен sshd с разрешённым `AllowTcpForwarding`. Параметры задаются
/// переменными окружения:
///
/// * `REMOTIX_SSH_TEST_HOST` — по умолчанию `127.0.0.1`;
/// * `REMOTIX_SSH_TEST_PORT` — по умолчанию `2222`;
/// * `REMOTIX_SSH_TEST_USER` — по умолчанию `tunnel`;
/// * `REMOTIX_SSH_TEST_PASSWORD` — если задан, вход по паролю (как в CI);
/// * `REMOTIX_SSH_TEST_KEY` — иначе путь к закрытому ключу
///   (по умолчанию `/tmp/remotix-sshd/client_key`).
///
/// Запуск: `cargo test --locked -- --ignored ssh_forward::live_tests`.
#[cfg(test)]
mod live_tests {
    use super::*;
    use std::path::Path;

    fn env_or(name: &str, default: &str) -> String {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| default.to_string())
    }

    fn connect() -> ssh2::Session {
        let host = env_or("REMOTIX_SSH_TEST_HOST", "127.0.0.1");
        let port: u16 = env_or("REMOTIX_SSH_TEST_PORT", "2222").parse().unwrap();
        let user = env_or("REMOTIX_SSH_TEST_USER", "tunnel");
        let key = env_or("REMOTIX_SSH_TEST_KEY", "/tmp/remotix-sshd/client_key");
        let tcp = TcpStream::connect((host.as_str(), port)).expect("TCP до sshd");
        let mut session = ssh2::Session::new().unwrap();
        session.set_tcp_stream(tcp);
        session.handshake().expect("SSH-рукопожатие");
        match std::env::var("REMOTIX_SSH_TEST_PASSWORD")
            .ok()
            .filter(|value| !value.is_empty())
        {
            Some(password) => session
                .userauth_password(&user, &password)
                .expect("вход по паролю"),
            None => session
                .userauth_pubkey_file(&user, None, Path::new(&key), None)
                .expect("вход по ключу"),
        }
        assert!(session.authenticated());
        session.set_blocking(false);
        session
    }

    fn free_port() -> u16 {
        TcpListener::bind(("127.0.0.1", 0))
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// TCP-эхо на 127.0.0.1: принимает до трёх соединений.
    fn echo_server() -> u16 {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(3) {
                let Ok(mut stream) = stream else { continue };
                std::thread::spawn(move || {
                    let mut buf = [0u8; 1024];
                    loop {
                        match stream.read(&mut buf) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if stream.write_all(&buf[..n]).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
        port
    }

    fn local_rule(bind_port: u16, target_port: u16) -> SshForward {
        SshForward {
            kind: SshForwardKind::Local,
            enabled: true,
            bind_host: "127.0.0.1".into(),
            bind_port,
            target_host: "127.0.0.1".into(),
            target_port,
        }
    }

    /// Читает ровно `buf.len()` байт, продвигая движок между попытками.
    fn read_exact_pumped(
        engine: &mut ForwardEngine,
        session: &ssh2::Session,
        client: &mut TcpStream,
        buf: &mut [u8],
    ) {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut filled = 0;
        while filled < buf.len() && Instant::now() < deadline {
            engine.poll(session);
            match client.read(&mut buf[filled..]) {
                Ok(0) => panic!("соединение закрыто до ответа"),
                Ok(n) => filled += n,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) => {}
                Err(e) => panic!("{e}"),
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(filled, buf.len(), "не дождались ответа");
    }

    fn assert_echo(
        engine: &mut ForwardEngine,
        session: &ssh2::Session,
        client: &mut TcpStream,
        payload: &[u8],
    ) {
        client.write_all(payload).unwrap();
        let mut got = vec![0u8; payload.len()];
        read_exact_pumped(engine, session, client, &mut got);
        assert_eq!(got, payload);
    }

    #[test]
    #[ignore = "нужен живой sshd (REMOTIX_SSH_TEST_*)"]
    fn local_forward_roundtrip() {
        let echo_port = echo_server();
        let bind_port = free_port();
        let session = connect();
        let (mut engine, notes) =
            ForwardEngine::start(&session, &[local_rule(bind_port, echo_port)]);
        assert!(
            notes.iter().any(|note| note.contains("активна")),
            "{notes:?}"
        );
        let mut client = TcpStream::connect(("127.0.0.1", bind_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        assert_echo(&mut engine, &session, &mut client, b"local-forward");
    }

    #[test]
    #[ignore = "нужен живой sshd (REMOTIX_SSH_TEST_*)"]
    fn dynamic_socks_roundtrip() {
        let echo_port = echo_server();
        let bind_port = free_port();
        let session = connect();
        let forwards = [SshForward {
            kind: SshForwardKind::Dynamic,
            enabled: true,
            bind_host: "127.0.0.1".into(),
            bind_port,
            target_host: String::new(),
            target_port: 0,
        }];
        let (mut engine, notes) = ForwardEngine::start(&session, &forwards);
        assert!(
            notes.iter().any(|note| note.contains("SOCKS5")),
            "{notes:?}"
        );
        let mut client = TcpStream::connect(("127.0.0.1", bind_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();

        // Приветствие: SOCKS5, один метод — без аутентификации.
        client.write_all(&[5, 1, 0]).unwrap();
        let mut greeting = [0u8; 2];
        read_exact_pumped(&mut engine, &session, &mut client, &mut greeting);
        assert_eq!(greeting, [5, 0]);

        // CONNECT на IPv4-адрес эхо-сервера.
        let mut request = vec![5, 1, 0, 1, 127, 0, 0, 1];
        request.extend_from_slice(&echo_port.to_be_bytes());
        client.write_all(&request).unwrap();
        let mut reply = [0u8; 10];
        read_exact_pumped(&mut engine, &session, &mut client, &mut reply);
        assert_eq!(reply[0], 5);
        assert_eq!(reply[1], 0, "SOCKS5 отказал в соединении");

        assert_echo(&mut engine, &session, &mut client, b"socks-forward");
    }

    #[test]
    #[ignore = "нужен живой sshd (REMOTIX_SSH_TEST_*)"]
    fn remote_forward_roundtrip() {
        let echo_port = echo_server();
        let bind_port = free_port();
        let session = connect();
        // Регистрация удалённого листенера — блокирующая операция.
        session.set_blocking(true);
        let forwards = [SshForward {
            kind: SshForwardKind::Remote,
            enabled: true,
            bind_host: "127.0.0.1".into(),
            bind_port,
            target_host: "127.0.0.1".into(),
            target_port: echo_port,
        }];
        let (mut engine, notes) = ForwardEngine::start(&session, &forwards);
        session.set_blocking(false);
        assert!(
            notes.iter().any(|note| note.contains("активна")),
            "{notes:?}"
        );
        let mut client = TcpStream::connect(("127.0.0.1", bind_port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_millis(50)))
            .unwrap();
        assert_echo(&mut engine, &session, &mut client, b"remote-forward");
    }
}
