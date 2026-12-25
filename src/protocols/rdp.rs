mod cliprdr;
mod gfx;
mod rdpdr;
mod redirect;

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::time::{Duration, Instant};

use secrecy::ExposeSecret;

use crate::models::Profile;
use crate::protocols::Connection;
use cliprdr::{ClipboardEvent, CliprdrClient};
use gfx::GfxSession;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_rdpdr::Rdpdr;
use ironrdp_rdpsnd::client::{NoopRdpsndBackend, Rdpsnd};
use ironrdp_svc::{SvcMessage, SvcProcessorMessages};
use rdpdr::{FileRedirectionBackend, DRIVE_DEVICE_ID, DRIVE_NAME, PRINTER_DEVICE_ID, PRINTER_NAME};

/// Общий дедлайн на TCP-подключение к RDP-серверу.
const RDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Тайм-аут чтения/записи во время рукопожатия RDP.
const RDP_IO_TIMEOUT: Duration = Duration::from_secs(30);
/// Быстрая проверка баннера не должна задерживать сообщение об ошибке.
const RDP_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// Флаги канала RDP-буфера обмена (cliprdr, VirtualChannel CLIPRDR).
/// Передаются в настройки IronRDP при создании коннектора.
#[derive(Debug, Clone, Copy)]
pub struct ClipboardConfig {
    /// Канал буфера обмена включён.
    pub enabled: bool,
    /// Локальный -> удалённый (копирование в Remotix, вставка на сервере).
    pub to_remote: bool,
    /// Удалённый -> локальный (копирование на сервере, вставка в Remotix).
    pub from_remote: bool,
}

impl ClipboardConfig {
    /// Из настроек профиля: по умолчанию двунаправленный обмен.
    pub fn from_profile(p: &Profile) -> Self {
        let o = &p.rdp_options;
        Self {
            enabled: o.clipboard,
            to_remote: o.clipboard
                && (o.clipboard_to_remote || (!o.clipboard_to_remote && !o.clipboard_from_remote)),
            from_remote: o.clipboard
                && (o.clipboard_from_remote
                    || (!o.clipboard_to_remote && !o.clipboard_from_remote)),
        }
    }
}

/// Фактически согласованный протокол безопасности RDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RdpSecurity {
    /// Сессия ещё не подключена или протокол неизвестен.
    Unknown,
    /// NLA (CredSSP) поверх TLS.
    Nla,
    /// TLS без CredSSP (графический вход).
    Tls,
    /// Standard RDP Security (RC4, без TLS).
    Rc4,
}

impl RdpSecurity {
    /// Короткая подпись для индикатора качества.
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "—",
            Self::Nla => "NLA",
            Self::Tls => "TLS",
            Self::Rc4 => "RC4",
        }
    }
}

/// Снимок качества активной RDP-сессии для индикатора в просмотрщике.
#[derive(Debug, Clone, Copy)]
pub struct RdpQuality {
    /// Активный протокол безопасности.
    pub security: RdpSecurity,
    /// Последняя измеренная задержка отклика на ввод, мс.
    pub latency_ms: Option<u32>,
    /// Сколько кадров не удалось декодировать за сессию.
    pub decode_errors: u32,
    /// Всего байт полезной нагрузки PDU RDP.
    pub bytes_received: u64,
}

/// Слушатель DVC DisplayControl: на каждый DYNVC_CREATE_REQ создаёт свежий
/// клиент. Канал нужен GNOME Remote Desktop / xrdp для подтверждения открытия;
/// изменение разрешения из Remotix пока не запрашивается.
struct DisplayControlListener;

impl ironrdp_dvc::DvcChannelListener for DisplayControlListener {
    fn channel_name(&self) -> &str {
        ironrdp_displaycontrol::CHANNEL_NAME
    }

    fn create(&mut self, _channel_id: u32) -> Option<Box<dyn ironrdp_dvc::DvcProcessor>> {
        Some(Box::new(
            ironrdp_displaycontrol::client::DisplayControlClient::new(|_| Ok(Vec::new())),
        ))
    }
}

/// Поток с префиксом — оборачивает TLS-стрим и сначала отдаёт leftover-байты,
/// прочитанные из TCP до TLS-апгрейда, а затем читает из TLS-стрима.
struct PrefixedStream<S> {
    prefix: Vec<u8>,
    prefix_pos: usize,
    inner: S,
}

impl<S> PrefixedStream<S> {
    fn new(prefix: Vec<u8>, inner: S) -> Self {
        Self {
            prefix,
            prefix_pos: 0,
            inner,
        }
    }

    /// Доступ к вложенному потоку (нужен, например, чтобы перевести сокет
    /// в неблокирующий режим уже после TLS-рукопожатия).
    fn inner_mut(&mut self) -> &mut S {
        &mut self.inner
    }
}

impl<S: Read> Read for PrefixedStream<S> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.prefix_pos < self.prefix.len() {
            let n = (&self.prefix[self.prefix_pos..]).read(buf)?;
            self.prefix_pos += n;
            Ok(n)
        } else {
            self.inner.read(buf)
        }
    }
}

impl<S: Write> Write for PrefixedStream<S> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Поток активной RDP-сессии: либо «голый» TCP (Standard RDP Security,
/// шифрование RC4 на уровне протокола), либо TCP поверх TLS.
///
/// Тип объединяет оба варианта, чтобы остальная часть клиента (Framed,
/// неблокирующий режим) не зависела от выбранного режима безопасности.
enum SessionStream {
    Plain(TcpStream),
    // В коробке — только большой TLS-поток; Box держит перечисление компактным
    // (Read/Write работают через авто-разыменование). `PrefixedStream` лежит
    // ВНУТРИ TLS: байты, прочитанные вместе с X.224-ответом, должны попасть
    // в TLS-рукопожатие, а не быть приняты за открытый текст RDP.
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, PrefixedStream<TcpStream>>>),
}

impl SessionStream {
    fn set_nonblocking(&self, nonblocking: bool) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.set_nonblocking(nonblocking),
            Self::Tls(stream) => stream.sock.inner.set_nonblocking(nonblocking),
        }
    }
}

impl Read for SessionStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            Self::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for SessionStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            Self::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            Self::Tls(stream) => stream.flush(),
        }
    }
}

/// Предел ответа KDC/KDC-прокси: защита от бесконечного потока.
const MAX_KDC_RESPONSE: usize = 4 * 1024 * 1024;

/// NetworkClient для CredSSP: обслуживает запросы SSPI к KDC.
///
/// NLA по NTLM выполняется целиком внутри IronRDP и этот клиент не вызывает.
/// Он нужен для Kerberos: KDC-запросы уходят по TCP/UDP либо через KDC-прокси
/// (HTTP/HTTPS, MS-KKDCP). В KDC-прокси запрос передаётся **в теле** POST,
/// а ответ читается из тела; `Authorization: Negotiate` здесь не используется.
struct RdpNetworkClient {
    ignore_certificate: bool,
}

impl ironrdp_connector::sspi::network_client::NetworkClient for RdpNetworkClient {
    fn send(
        &self,
        request: &ironrdp_connector::sspi::generator::NetworkRequest,
    ) -> Result<Vec<u8>, ironrdp_connector::sspi::Error> {
        use ironrdp_connector::sspi as Sspi;
        use Sspi::network_client::NetworkProtocol;

        let host = request.url.host_str().unwrap_or_default();
        let port = request.url.port_or_known_default().unwrap_or(88);

        let result = match request.protocol {
            NetworkProtocol::Tcp => send_kdc_tcp(host, port, &request.data),
            NetworkProtocol::Udp => send_kdc_udp(host, port, &request.data),
            NetworkProtocol::Http | NetworkProtocol::Https => {
                // KDC-прокси может жить не в корне: сохраняем путь и query.
                let path = request.url.path();
                let path = if path.is_empty() { "/" } else { path };
                let target = match request.url.query() {
                    Some(query) => format!("{path}?{query}"),
                    None => path.to_string(),
                };
                send_kdc_http(
                    host,
                    port,
                    &target,
                    &request.data,
                    request.protocol == NetworkProtocol::Https,
                    self.ignore_certificate,
                )
            }
        };

        result.map_err(|e| Sspi::Error::new(Sspi::ErrorKind::NoAuthenticatingAuthority, e))
    }
}

/// KDC по TCP: запрос уже содержит 4-байтовый префикс длины (его формирует
/// SSPI); ответ приходит с таким же префиксом, его и возвращаем.
fn send_kdc_tcp(host: &str, port: u16, data: &[u8]) -> Result<Vec<u8>, String> {
    let mut stream = tcp_connect(host, port, RDP_CONNECT_TIMEOUT)
        .map_err(|e| format!("KDC {host}:{port}: {e}"))?;
    stream
        .set_read_timeout(Some(RDP_IO_TIMEOUT))
        .map_err(|e| format!("KDC {host}:{port}: тайм-аут чтения: {e}"))?;
    stream
        .set_write_timeout(Some(RDP_IO_TIMEOUT))
        .map_err(|e| format!("KDC {host}:{port}: тайм-аут записи: {e}"))?;
    stream
        .write_all(data)
        .map_err(|e| format!("KDC {host}:{port}: отправка: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("KDC {host}:{port}: отправка: {e}"))?;

    let mut length = [0u8; 4];
    stream
        .read_exact(&mut length)
        .map_err(|e| format!("KDC {host}:{port}: чтение длины ответа: {e}"))?;
    let length = u32::from_be_bytes(length) as usize;
    if length == 0 || length > MAX_KDC_RESPONSE {
        return Err(format!(
            "KDC {host}:{port}: недопустимая длина ответа {length}"
        ));
    }
    let mut response = vec![0u8; length + 4];
    response[..4].copy_from_slice(&(length as u32).to_be_bytes());
    stream
        .read_exact(&mut response[4..])
        .map_err(|e| format!("KDC {host}:{port}: чтение ответа: {e}"))?;
    Ok(response)
}

/// KDC по UDP. SSPI ожидает ответ с 4-байтовым префиксом длины.
fn send_kdc_udp(host: &str, port: u16, data: &[u8]) -> Result<Vec<u8>, String> {
    use std::net::UdpSocket;

    // Для IPv6-буквального адреса нужен IPv6-сокет; для имён обычно IPv4.
    let bind = if host.parse::<std::net::Ipv6Addr>().is_ok() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    };
    let socket = UdpSocket::bind(bind).map_err(|e| format!("KDC UDP {host}:{port}: сокет: {e}"))?;
    socket
        .set_read_timeout(Some(RDP_IO_TIMEOUT))
        .map_err(|e| format!("KDC UDP {host}:{port}: тайм-аут: {e}"))?;
    socket
        .connect((host, port))
        .map_err(|e| format!("KDC UDP {host}:{port}: {e}"))?;
    socket
        .send(data)
        .map_err(|e| format!("KDC UDP {host}:{port}: отправка: {e}"))?;

    let mut buf = vec![0u8; 0xbb80];
    let n = socket
        .recv(&mut buf)
        .map_err(|e| format!("KDC UDP {host}:{port}: чтение ответа: {e}"))?;
    let mut response = Vec::with_capacity(n + 4);
    response.extend_from_slice(&(n as u32).to_be_bytes());
    response.extend_from_slice(&buf[..n]);
    Ok(response)
}

/// KDC-прокси (MS-KKDCP): POST с KDC-сообщением в теле, ответ — тело HTTP.
fn send_kdc_http(
    host: &str,
    port: u16,
    target: &str,
    data: &[u8],
    tls: bool,
    ignore_certificate: bool,
) -> Result<Vec<u8>, String> {
    let tcp = tcp_connect(host, port, RDP_CONNECT_TIMEOUT)
        .map_err(|e| format!("KDC-прокси {host}:{port}: {e}"))?;
    tcp.set_read_timeout(Some(RDP_IO_TIMEOUT))
        .map_err(|e| format!("KDC-прокси {host}:{port}: тайм-аут чтения: {e}"))?;
    tcp.set_write_timeout(Some(RDP_IO_TIMEOUT))
        .map_err(|e| format!("KDC-прокси {host}:{port}: тайм-аут записи: {e}"))?;

    if tls {
        let config = tls_client_config(ignore_certificate)?;
        let server_name = rustls::pki_types::ServerName::try_from(host.to_owned())
            .map_err(|e| format!("некорректное имя KDC-прокси {host}: {e}"))?;
        let client = rustls::ClientConnection::new(Arc::new(config), server_name)
            .map_err(|e| format!("TLS KDC-прокси {host}:{port}: {e}"))?;
        let stream = rustls::StreamOwned::new(client, tcp);
        kdc_http_exchange(stream, host, port, target, data)
    } else {
        kdc_http_exchange(tcp, host, port, target, data)
    }
}

fn kdc_http_exchange<S: Read + Write>(
    mut stream: S,
    host: &str,
    port: u16,
    target: &str,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let request = build_kdc_http_request(host, port, target, data);
    stream
        .write_all(&request)
        .map_err(|e| format!("KDC-прокси {host}:{port}: отправка: {e}"))?;
    stream
        .flush()
        .map_err(|e| format!("KDC-прокси {host}:{port}: отправка: {e}"))?;
    let raw =
        read_http_response(&mut stream).map_err(|e| format!("KDC-прокси {host}:{port}: {e}"))?;
    parse_kdc_http_response(&raw).map_err(|e| format!("KDC-прокси {host}:{port}: {e}"))
}

/// Собирает HTTP/1.1 POST для KDC-прокси. Тело — KDC-сообщение.
fn build_kdc_http_request(host: &str, port: u16, target: &str, data: &[u8]) -> Vec<u8> {
    let host_header = if port == 80 || port == 443 {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let head = format!(
        "POST {target} HTTP/1.1\r\n\
         Host: {host_header}\r\n\
         Content-Type: application/octet-stream\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n",
        data.len()
    );
    let mut request = head.into_bytes();
    request.extend_from_slice(data);
    request
}

/// Читает HTTP-ответ до закрытия соединения или до полного Content-Length.
fn read_http_response<S: Read>(stream: &mut S) -> Result<Vec<u8>, String> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > MAX_KDC_RESPONSE {
                    return Err("ответ больше допустимого размера".to_string());
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            // Сервер вправе не закрывать соединение сразу; если заголовки уже
            // пришли, отдаём то, что успели прочитать.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) && find_header_end(&raw).is_some() =>
            {
                break;
            }
            Err(e) => return Err(format!("чтение ответа: {e}")),
        }
    }
    if raw.is_empty() {
        return Err("сервер закрыл соединение без HTTP-ответа".to_string());
    }
    Ok(raw)
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    raw.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Разбирает HTTP-ответ KDC-прокси: проверяет статус и отделяет тело.
fn parse_kdc_http_response(raw: &[u8]) -> Result<Vec<u8>, String> {
    let end = find_header_end(raw).ok_or_else(|| "неполный HTTP-ответ".to_string())?;
    let head = String::from_utf8_lossy(&raw[..end]);
    let status_line = head.lines().next().unwrap_or_default().trim();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    let code = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("некорректный HTTP-ответ: {status_line}"))?;
    if !version.starts_with("HTTP/") {
        return Err(format!("некорректный HTTP-ответ: {status_line}"));
    }

    let body = &raw[end + 4..];
    if !(200..300).contains(&code) {
        let snippet: String = String::from_utf8_lossy(body)
            .trim()
            .replace(['\r', '\n'], " ")
            .chars()
            .take(200)
            .collect();
        return Err(if snippet.is_empty() {
            format!("HTTP-ответ {status_line}")
        } else {
            format!("HTTP-ответ {status_line}: {snippet}")
        });
    }

    for line in head.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        let length = value
            .trim()
            .parse::<usize>()
            .map_err(|_| format!("некорректный Content-Length: {}", value.trim()))?;
        if length > body.len() {
            return Err(format!(
                "неполный ответ: получено {} из {length} байт",
                body.len()
            ));
        }
        return Ok(body[..length].to_vec());
    }

    Ok(body.to_vec())
}

/// Событие клавиатуры для RDP-сессии.
#[derive(Debug, Clone, Copy)]
pub enum RdpKey {
    /// Служебная клавиша: X11-сканкод (set 1) и признак «расширенной» клавиши.
    Scancode { code: u8, extended: bool },
    /// Символ: Unicode-кодовая точка (запасной путь).
    Char(char),
}

/// Действие с кнопкой мыши в RDP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseEvent {
    /// Перемещение курсора (с зажатыми кнопками или без них).
    Move,
    /// Нажатие кнопки (в RDP — флаг DOWN).
    ButtonDown,
    /// Отпускание кнопки: кнопка остаётся в маске, но DOWN уже нет.
    ButtonUp,
}

/// Маска кнопок мыши: 1 — левая, 2 — правая, 4 — средняя.
///
/// Это порядок битов RDP (`BUTTON1`, `BUTTON2`, `BUTTON3`), а не порядок
/// кнопок GDK (1 — левая, 2 — средняя, 3 — правая).
pub const MOUSE_LEFT: u8 = 0x01;
pub const MOUSE_RIGHT: u8 = 0x02;
pub const MOUSE_MIDDLE: u8 = 0x04;

/// Верификатор TLS-сертификата, принимающий любой сертификат (аналог поведения
/// большинства RDP-клиентов — проверка отпечатка/отзыва делается отдельно).
#[derive(Debug)]
struct NoCertificateVerification;

impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &rustls::pki_types::ServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        vec![
            rustls::SignatureScheme::RSA_PKCS1_SHA1,
            rustls::SignatureScheme::ECDSA_SHA1_Legacy,
            rustls::SignatureScheme::RSA_PKCS1_SHA256,
            rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            rustls::SignatureScheme::RSA_PKCS1_SHA384,
            rustls::SignatureScheme::ECDSA_NISTP384_SHA384,
            rustls::SignatureScheme::RSA_PKCS1_SHA512,
            rustls::SignatureScheme::ECDSA_NISTP521_SHA512,
            rustls::SignatureScheme::RSA_PSS_SHA256,
            rustls::SignatureScheme::RSA_PSS_SHA384,
            rustls::SignatureScheme::RSA_PSS_SHA512,
            rustls::SignatureScheme::ED25519,
            rustls::SignatureScheme::ED448,
        ]
    }
}

/// Верификатор TLS для второго подключения после Server Redirection:
/// принимает ровно один сертификат — тот, SHA-256 (DER) которого пришёл в PDU
/// перенаправления. Цепочка и имя хоста не проверяются (сервер передаёт
/// самоподписанный сертификат цели), но подпись рукопожатия проверяется
/// криптографическим провайдером rustls.
#[derive(Debug)]
struct PinnedCertificateVerifier {
    sha256: [u8; 32],
    supported: rustls::crypto::WebPkiSupportedAlgorithms,
}

impl rustls::client::danger::ServerCertVerifier for PinnedCertificateVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        if redirect::certificate_sha256(end_entity.as_ref()) == self.sha256 {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// TLS-конфигурация с жёстко закреплённым сертификатом цели.
fn pinned_tls_client_config(sha256: [u8; 32]) -> rustls::ClientConfig {
    let provider = rustls::crypto::ring::default_provider();
    let verifier = PinnedCertificateVerifier {
        sha256,
        supported: provider.signature_verification_algorithms,
    };
    let mut config = rustls::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.key_log = Arc::new(rustls::KeyLogFile::new());
    config.resumption = rustls::client::Resumption::disabled();
    config
}

/// Создаёт TLS-конфигурацию для RDP и KDC-прокси.
///
/// При `ignore_certificate = false` проверяет цепочку по системным корневым
/// сертификатам. Раньше проверка была отключена всегда, то есть RDP-сессия
/// молча принимала любой сертификат. Теперь это явная опция профиля.
fn tls_client_config(ignore_certificate: bool) -> Result<rustls::ClientConfig, String> {
    let builder = rustls::ClientConfig::builder();
    let mut config = if ignore_certificate {
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification))
            .with_no_client_auth()
    } else {
        let roots = load_system_roots();
        if roots.is_empty() {
            return Err(
                "не найдены системные корневые сертификаты для проверки TLS. \
                 Установите ca-certificates или включите в профиле \
                 «Не проверять сертификат RDP-сервера»"
                    .to_string(),
            );
        }
        builder.with_root_certificates(roots).with_no_client_auth()
    };

    // Поддержка SSLKEYLOGFILE для отладки (Wireshark).
    config.key_log = Arc::new(rustls::KeyLogFile::new());
    // CredSSP не поддерживает TLS session resumption — отключаем.
    config.resumption = rustls::client::Resumption::disabled();
    Ok(config)
}

/// Загружает корневые сертификаты из стандартных файлов Linux.
///
/// RED OS и совместимые дистрибутивы держат CA bundle в одном из этих путей.
/// `SSL_CERT_FILE` имеет приоритет — это удобно для корпоративного CA.
fn load_system_roots() -> rustls::RootCertStore {
    let mut store = rustls::RootCertStore::empty();
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    if let Some(path) = std::env::var_os("SSL_CERT_FILE") {
        paths.push(path.into());
    }
    for path in [
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/ssl/certs/ca-bundle.crt",
        "/etc/ssl/ca-bundle.pem",
        "/etc/pki/tls/cacert.pem",
        "/etc/ssl/cert.pem",
    ] {
        paths.push(path.into());
    }

    for path in paths {
        let Ok(pem) = std::fs::read_to_string(&path) else {
            continue;
        };
        for cert in pem_certificates(&pem) {
            // Один битый сертификат в bundle не должен ломать остальные.
            let _ = store.add(cert);
        }
    }
    store
}

/// Извлекает DER-сертификаты из PEM-блока.
fn pem_certificates(pem: &str) -> Vec<rustls::pki_types::CertificateDer<'static>> {
    use base64::Engine as _;

    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";

    let mut certs = Vec::new();
    let mut rest = pem;
    while let Some(begin) = rest.find(BEGIN) {
        rest = &rest[begin + BEGIN.len()..];
        let Some(end) = rest.find(END) else {
            break;
        };
        let body: String = rest[..end].lines().map(str::trim).collect();
        rest = &rest[end + END.len()..];
        let Ok(der) = base64::engine::general_purpose::STANDARD.decode(body) else {
            continue;
        };
        if !der.is_empty() {
            certs.push(rustls::pki_types::CertificateDer::from(der));
        }
    }
    certs
}

/// Состояние Deactivation-Reactivation Sequence, растянутой на несколько
/// вызовов `run()`: сокет неблокирующий, и последовательность нельзя ждать
/// целиком в одном вызове.
struct Reactivation {
    sequence: ironrdp_connector::connection_activation::ConnectionActivationSequence,
}

/// Ответы на connect-time Auto-Detect ([MS-RDPBCGR] 3.2.5.14), которые
/// IronRDP 0.10 не обрабатывает вне message channel.
#[derive(Default)]
struct AutoDetectResponder {
    started: Option<Instant>,
    bytes: u32,
}

impl AutoDetectResponder {
    fn answer(
        &mut self,
        request: ironrdp_pdu_new::rdp::autodetect::AutoDetectRequest,
        now: Instant,
    ) -> Option<ironrdp_pdu::rdp::autodetect::AutoDetectRspPdu> {
        use ironrdp_pdu::rdp::autodetect::{
            AutoDetectResponse as A, AutoDetectRspPdu, BW_RESULTS_CONNECT_TIME,
            BW_START_CONNECT_TIME, BW_STOP_CONNECT_TIME,
        };
        use ironrdp_pdu_new::rdp::autodetect::AutoDetectRequest as Q;
        match request {
            Q::RttRequest {
                sequence_number, ..
            } => Some(AutoDetectRspPdu::new(A::RttResponse { sequence_number })),
            Q::BandwidthMeasureStart { request_type, .. }
                if request_type == BW_START_CONNECT_TIME =>
            {
                self.started = Some(now);
                self.bytes = 0;
                None
            }
            Q::BandwidthMeasurePayload { payload, .. } => {
                if self.started.is_some() {
                    let n = u32::try_from(payload.len())
                        .unwrap_or(u32::MAX)
                        .saturating_add(8);
                    self.bytes = self.bytes.saturating_add(n);
                }
                None
            }
            Q::BandwidthMeasureStop {
                sequence_number,
                request_type,
                ..
            } if request_type == BW_STOP_CONNECT_TIME => {
                let delta = self
                    .started
                    .take()
                    .map(|t| u32::try_from(now.duration_since(t).as_millis()).unwrap_or(u32::MAX))
                    .unwrap_or(0)
                    .max(1);
                Some(AutoDetectRspPdu::new(A::BandwidthMeasureResults {
                    sequence_number,
                    response_type: BW_RESULTS_CONNECT_TIME,
                    time_delta_ms: delta,
                    byte_count: std::mem::take(&mut self.bytes),
                }))
            }
            _ => None,
        }
    }
}

/// Чем закончилась настраиваемая нами последовательность подключения.
enum FinalizeOutcome {
    Connected(Box<ironrdp_connector::ConnectionResult>),
    Redirect(Box<ironrdp_pdu_new::rdp::server_redirection::ServerRedirectionPdu>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SetupPhase {
    Licensing,
    Activation,
}

/// Что делать после обработки ответов активной стадии.
enum RunDisposition {
    Continue,
    Closed,
    Deactivate,
}

/// Результат одной ноги переподключения после Server Redirection.
enum HandoverLegOutcome {
    Connected {
        framed: RdpFramed,
        gfx: GfxSession,
        result: Box<ironrdp_connector::ConnectionResult>,
    },
    Redirect(Box<ironrdp_pdu_new::rdp::server_redirection::ServerRedirectionPdu>),
}

/// Подключение RDP через IronRDP (чистый Rust, без FreeRDP FFI).
/// Использует ironrdp-blocking для синхронной работы в отдельном потоке GTK.
/// Поддерживает NLA (CredSSP через `RdpNetworkClient`) и классический
/// TLS+графический вход (PROTOCOL_SSL). Активная стадия даёт ввод (мышь —
/// slow-path с Share Data Header, клавиатура — fast-path), двунаправленный
/// буфер обмена (CLIPRDR) и декодированное изображение рабочего стола.
/// Типы активной RDP-сессии (поток поверх TCP — TLS или «голый» для RC4).
type RdpFramed = ironrdp_blocking::Framed<SessionStream>;
type RdpStage = ironrdp_session::ActiveStage;
type RdpImage = ironrdp_session::image::DecodedImage;

pub struct RdpConnection {
    profile: Profile,
    clipboard: ClipboardConfig,
    connected: bool,
    /// Живой TLS-стрим активной сессии (после успешного connect()).
    framed: Option<RdpFramed>,
    /// Активная стадия: обработка рамок, быстрый путь (fast-path), каналы.
    stage: Option<RdpStage>,
    /// Графический конвейер EGFX (MS-RDPEGFX): клиент в динамическом канале
    /// и его компоновщик. `None` до успешного подключения.
    gfx: Option<GfxSession>,
    /// Декодированное изображение рабочего стола для отрисовки.
    image: Option<RdpImage>,
    /// Сколько подряд кадров не удалось декодировать. Единичный битый
    /// графический/pointer-update не должен обрывать всю сессию, но
    /// бесконечный поток ошибок — повод остановиться.
    decode_errors: u32,
    /// Неотправленные байты ввода: сокет неблокирующий, запись может
    /// вернуть WouldBlock — кадр нельзя терять, его дописываем позже.
    outgoing: Vec<u8>,
    /// Сессия завершена штатно (сервер закрыл соединение). В отличие от
    /// ошибки, UI показывает «сессия закрыта», а не красный статус.
    close_reason: Option<String>,
    /// Согласованный протокол безопасности (NLA/TLS/RC4).
    security: RdpSecurity,
    /// Момент отправки последнего ввода: по нему оценивается отклик.
    input_sent_at: Option<Instant>,
    /// Последняя измеренная задержка отклика на ввод, мс.
    latency_ms: Option<u32>,
    /// Всего байт полезной нагрузки PDU RDP.
    bytes_received: u64,
    /// Ошибки декодирования за всю сессию (для индикатора потерь).
    frame_errors: u32,
    /// Текст из удалённого буфера, ожидающий передачи в GUI-поток.
    clipboard_events: VecDeque<ClipboardEvent>,
    /// Кадровый буфер изменился вне очереди серверных кадров: курсор,
    /// нарисованный библиотекой при отправке ввода мыши. UI должен забрать
    /// пиксели даже когда сервер молчит (`run()` вернул бы `Ok(false)`).
    image_dirty: bool,
    /// Адрес, по которому установлено текущее TCP-соединение. Передача
    /// (Server Redirection) переподключается только к нему, без повторного DNS.
    peer_addr: Option<SocketAddr>,
    /// Пройден ли CredSSP (NLA) на текущем соединении. Передача разрешена
    /// только после NLA.
    nla_active: bool,
    /// Сколько передач уже выполнено (не более `redirect::MAX_HANDOVERS`).
    handover_count: u8,
    /// Фабрика последовательности активации для Deactivation-Reactivation
    /// (например, после изменения размера через Display Control).
    activation_factory:
        Option<ironrdp_connector::connection_activation::ConnectionActivationFactory>,
    /// Идущая последовательность реактивации; `Some` — `run()` продолжает её.
    reactivation: Option<Reactivation>,
}

fn resolve_credssp_generator(
    generator: &mut ironrdp_connector::credssp::CredsspProcessGenerator<'_>,
    network_client: &mut impl ironrdp_connector::sspi::network_client::NetworkClient,
) -> ironrdp_connector::ConnectorResult<ironrdp_connector::sspi::credssp::ClientState> {
    use ironrdp_connector::sspi::generator::GeneratorState;

    let mut state = generator.start();
    loop {
        match state {
            GeneratorState::Suspended(request) => {
                let response = network_client.send(&request).map_err(|e| {
                    ironrdp_connector::ConnectorError::new(
                        "network client send",
                        ironrdp_connector::ConnectorErrorKind::Credssp(e),
                    )
                })?;
                state = generator.resume(Ok(response));
            }
            GeneratorState::Completed(client_state) => {
                return client_state.map_err(|e| {
                    ironrdp_connector::ConnectorError::new(
                        "CredSSP",
                        ironrdp_connector::ConnectorErrorKind::Credssp(e),
                    )
                });
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn perform_credssp_step<S: Read + Write>(
    connector: &mut ironrdp_connector::ClientConnector,
    framed: &mut ironrdp_blocking::Framed<S>,
    network_client: &mut impl ironrdp_connector::sspi::network_client::NetworkClient,
    buf: &mut ironrdp_pdu::WriteBuf,
    server_name: ironrdp_connector::ServerName,
    server_public_key: Vec<u8>,
) -> ironrdp_connector::ConnectorResult<()> {
    use ironrdp_connector::credssp::CredsspSequence;
    use ironrdp_connector::ClientConnectorState;

    let selected_protocol = match connector.state {
        ClientConnectorState::Credssp {
            selected_protocol, ..
        } => selected_protocol,
        _ => {
            return Err(ironrdp_connector::general_err!(
                "invalid connector state for CredSSP sequence"
            ));
        }
    };

    let (mut sequence, mut ts_request) = CredsspSequence::init(
        connector.config.credentials.clone(),
        connector.config.domain.as_deref(),
        selected_protocol,
        server_name,
        server_public_key,
        None,
    )?;

    loop {
        let client_state = {
            let mut generator = sequence.process_ts_request(ts_request);
            resolve_credssp_generator(&mut generator, network_client)?
        };

        buf.clear();
        let written = sequence.handle_process_result(client_state, buf)?;
        if written.size().is_some() {
            framed
                .write_all(buf.filled())
                .map_err(|e| ironrdp_connector::custom_err!("write all", e))?;
        }

        let Some(next_pdu_hint) = sequence.next_pdu_hint() else {
            break;
        };
        let pdu = framed
            .read_by_hint(next_pdu_hint)
            .map_err(|e| ironrdp_connector::custom_err!("read frame by hint", e))?;
        if let Some(next_request) = sequence.decode_server_message(&pdu)? {
            ts_request = next_request;
        } else {
            break;
        }
    }

    connector.mark_credssp_as_done();
    Ok(())
}

/// Завершает последовательность подключения IronRDP 0.10, перехватывая
/// неожиданные PDU на этапах лицензирования и активации, которые старый
/// коннектор не умеет разбирать: Server Redirection, Set Error Info, AutoDetect
/// вне message channel, heartbeat. AutoDetect на message channel передаётся
/// коннектору, чтобы окно Bandwidth Measure было единым на всех этапах. Для
/// NLA/TLS входящие кадры не зашифрованы; для legacy RC4 перехват отключён,
/// потому что кадры зашифрованы.
#[allow(clippy::too_many_arguments)]
fn finalize_connection<S: Read + Write>(
    mut connector: ironrdp_connector::ClientConnector,
    framed: &mut ironrdp_blocking::Framed<S>,
    network_client: &mut impl ironrdp_connector::sspi::network_client::NetworkClient,
    server_name: ironrdp_connector::ServerName,
    server_public_key: Vec<u8>,
    intercept_strays: bool,
    allow_redirect: bool,
) -> Result<FinalizeOutcome, String> {
    use ironrdp_connector::{ClientConnectorState, Sequence as _};

    let mut buf = ironrdp_pdu::WriteBuf::new();
    if connector.should_perform_credssp() {
        perform_credssp_step(
            &mut connector,
            framed,
            network_client,
            &mut buf,
            server_name,
            server_public_key,
        )
        .map_err(|e| describe_error(&e))?;
    }

    let mut autodetect = AutoDetectResponder::default();
    loop {
        buf.clear();
        let written = if let Some(hint) = connector.next_pdu_hint() {
            let pdu = framed
                .read_by_hint(hint)
                .map_err(|e| format!("ошибка чтения PDU: {e}"))?;

            let (io_channel_id, user_channel_id, phase) = match &connector.state {
                ClientConnectorState::ConnectTimeAutoDetection {
                    io_channel_id,
                    user_channel_id,
                } => (
                    Some(*io_channel_id),
                    Some(*user_channel_id),
                    Some(SetupPhase::Licensing),
                ),
                ClientConnectorState::LicensingExchange {
                    io_channel_id,
                    user_channel_id,
                    ..
                } => (
                    Some(*io_channel_id),
                    Some(*user_channel_id),
                    Some(SetupPhase::Licensing),
                ),
                ClientConnectorState::CapabilitiesExchange {
                    connection_activation,
                }
                | ClientConnectorState::ConnectionFinalization {
                    connection_activation,
                    ..
                } => (
                    Some(connection_activation.io_channel_id()),
                    Some(connection_activation.user_channel_id()),
                    Some(SetupPhase::Activation),
                ),
                _ => (None, None, None),
            };

            if intercept_strays {
                if let Some(phase) = phase {
                    match redirect::stray_during_licensing(&pdu) {
                        redirect::Stray::Licensing => {}
                        redirect::Stray::Redirect(redirection) => {
                            if redirection.is_informational() {
                                // LB_NOREDIRECT: информационное перенаправление,
                                // переподключение не требуется.
                                continue;
                            }
                            if allow_redirect {
                                return Ok(FinalizeOutcome::Redirect(redirection));
                            }
                            return Err("сервер запросил передачу сеанса без NLA; передача \
                                 выполняется только после успешного входа по NLA"
                                .to_string());
                        }
                        redirect::Stray::DeactivateAll => {
                            if phase == SetupPhase::Licensing {
                                return Err(
                                    "сервер завершил сеанс на этапе настройки подключения \
                                     (Deactivate All)"
                                        .to_string(),
                                );
                            }
                            // На этапе CapabilitiesExchange коннектор сам
                            // пропускает Deactivate All до Demand Active.
                        }
                        // Запросы Auto-Detect на message channel обрабатывает сам
                        // коннектор, чтобы состояние Bandwidth Measure было общим
                        // для всех этапов.
                        redirect::Stray::AutoDetect { channel, .. }
                            if Some(channel) == connector.message_channel_id => {}
                        redirect::Stray::AutoDetect { channel, request } => {
                            if let Some(reply) = autodetect.answer(request, Instant::now()) {
                                if let (Some(io), Some(user)) = (io_channel_id, user_channel_id) {
                                    let mut reply_buf = ironrdp_pdu::WriteBuf::new();
                                    let written = connector
                                        .encode_autodetect_response(
                                            io,
                                            user,
                                            channel,
                                            &reply,
                                            &mut reply_buf,
                                        )
                                        .map_err(|e| describe_error(&e))?;
                                    if written.size().is_some() {
                                        framed.write_all(reply_buf.filled()).map_err(|e| {
                                            format!("ошибка отправки ответа AutoDetect: {e}")
                                        })?;
                                    }
                                }
                            }
                            continue;
                        }
                        redirect::Stray::Heartbeat => continue,
                        redirect::Stray::ErrorInfo(None) => continue,
                        redirect::Stray::ErrorInfo(Some(text)) => {
                            let stage = match phase {
                                SetupPhase::Licensing => "лицензирования",
                                SetupPhase::Activation => "активации сеанса",
                            };
                            return Err(format!(
                                "сервер сообщил об ошибке на этапе {stage}: {text}"
                            ));
                        }
                        redirect::Stray::Other(head) => {
                            if phase == SetupPhase::Licensing {
                                return Err(format!(
                                    "сервер прислал неожиданный PDU на этапе лицензирования: \
                                     {head}"
                                ));
                            }
                            // На этапе активации это могут быть ожидаемые
                            // Share Control/Data PDU — пусть их разбирает
                            // коннектор и сам сообщает понятную ошибку.
                        }
                    }
                }
            }

            connector
                .step(&pdu, &mut buf)
                .map_err(|e| describe_error(&e))?
        } else {
            connector
                .step_no_input(&mut buf)
                .map_err(|e| describe_error(&e))?
        };

        if written.size().is_some() {
            framed
                .write_all(buf.filled())
                .map_err(|e| format!("ошибка отправки PDU: {e}"))?;
        }

        if matches!(connector.state, ClientConnectorState::Connected { .. }) {
            let state = std::mem::take(&mut connector.state);
            if let ClientConnectorState::Connected { result } = state {
                return Ok(FinalizeOutcome::Connected(Box::new(result)));
            }
        }
    }
}

impl RdpConnection {
    pub fn new(profile: Profile) -> Self {
        let clipboard = ClipboardConfig::from_profile(&profile);
        Self {
            profile,
            clipboard,
            connected: false,
            framed: None,
            stage: None,
            gfx: None,
            image: None,
            decode_errors: 0,
            outgoing: Vec::new(),
            close_reason: None,
            security: RdpSecurity::Unknown,
            input_sent_at: None,
            latency_ms: None,
            bytes_received: 0,
            frame_errors: 0,
            clipboard_events: VecDeque::new(),
            image_dirty: false,
            peer_addr: None,
            nla_active: false,
            handover_count: 0,
            activation_factory: None,
            reactivation: None,
        }
    }

    /// Строит активную стадию RDP-сессии из результата подключения и создаёт
    /// буфер декодированного изображения рабочего стола.
    pub fn setup_active_stage(&mut self, connection_result: ironrdp_connector::ConnectionResult) {
        let desktop_size = connection_result.desktop_size;
        self.activation_factory = Some(connection_result.activation_factory.clone());
        self.reactivation = None;
        // BgrA32 = байтовый порядок BGRA, совместимый с cairo ARgb32
        // (на little-endian): просмотрщик отдаёт буфер в ImageSurface без
        // конвертации. RgbA32 здесь приводил бы к перепутанным R/B.
        self.image = Some(ironrdp_session::image::DecodedImage::new(
            ironrdp_graphics::image_processing::PixelFormat::BgrA32,
            desktop_size.width,
            desktop_size.height,
        ));

        self.close_reason = None;

        self.stage = Some(
            ironrdp_session::ActiveStageBuilder {
                static_channels: connection_result.static_channels,
                user_channel_id: connection_result.user_channel_id,
                io_channel_id: connection_result.io_channel_id,
                message_channel_id: connection_result.message_channel_id,
                share_id: connection_result.share_id,
                compression_type: connection_result.compression_type,
                enable_server_pointer: connection_result.enable_server_pointer,
                pointer_software_rendering: connection_result.pointer_software_rendering,
                // Криптор Standard RDP Security (RC4): коннектор уже зашифровал
                // им Client Info и лицензирование, сессия продолжает шифровать
                // fast-path/slow-path тем же потоком ключей.
                security: connection_result.security,
            }
            .build(),
        );
    }

    /// Обрабатывает один шаг активной стадии (просмотр): читает одну рамку
    /// сервера, декодирует её в изображение и отправляет ответные рамки.
    ///
    /// Возвращает `Ok(true)`, пока сессия активна, `Ok(false)` — когда данных
    /// ещё нет (would-block, вызывайте снова) или сессия штатно закрыта
    /// (см. [`Self::close_reason`]), и `Err` при ошибке/разрыве.
    pub fn run(&mut self) -> Result<bool, String> {
        if self.close_reason.is_some() {
            return Ok(false);
        }

        // Дописываем ввод, который не ушёл из-за WouldBlock.
        self.flush_outgoing();

        if self.reactivation.is_some() {
            return self.run_reactivation();
        }

        let (action, payload) = {
            let framed = self
                .framed
                .as_mut()
                .ok_or("RDP-сессия не инициализирована (нет framed)")?;
            match framed.read_pdu() {
                Ok(pair) => pair,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // Данных пока нет — даём GUI продолжить (вызывать run()
                    // снова по таймеру / активности).
                    return Ok(false);
                }
                // Сервер закрыл соединение (штатный logoff или обрыв) — это не
                // ошибка декодирования. UI покажет «сессия закрыта», а не красную
                // строку «not enough bytes».
                Err(e) if is_connection_closed(&e) => {
                    self.close_reason = Some("сервер закрыл соединение".to_string());
                    return Ok(false);
                }
                Err(e) => return Err(format!("ошибка чтения рамки: {e}")),
            }
        };

        // Отклик измеряем от последнего отправленного ввода до первого
        // ответа сервера. Это не ICMP-RTT, но хорошо показывает, когда
        // сессия начинает «тормозить» на действиях пользователя.
        if let Some(sent) = self.input_sent_at.take() {
            let elapsed = sent.elapsed();
            if elapsed <= Duration::from_secs(5) {
                self.latency_ms = Some(elapsed.as_millis().min(u128::from(u32::MAX)) as u32);
            }
        }
        self.bytes_received = self.bytes_received.saturating_add(payload.len() as u64);

        let mut clipboard_new = Vec::new();
        let outputs = {
            let stage = self
                .stage
                .as_mut()
                .ok_or("RDP-сессия не инициализирована (нет stage)")?;
            let image = self
                .image
                .as_mut()
                .ok_or("RDP-сессия не инициализирована (нет image)")?;
            match stage.process(image, action, &payload) {
                Ok(outputs) => {
                    if let Some(client) = stage.get_svc_processor_mut::<CliprdrClient>() {
                        clipboard_new.extend(client.drain_events());
                    }
                    Ok(outputs)
                }
                Err(e) => Err(e),
            }
        };

        let outputs = match outputs {
            Ok(outputs) => {
                self.decode_errors = 0;
                self.clipboard_events.extend(clipboard_new);
                outputs
            }
            Err(e) => {
                // Сервер передаёт сессию другому процессу/сеансу (GNOME Remote
                // Desktop): старый IronRDP не умеет разбирать Server Redirection
                // и возвращает здесь ошибку декодирования. Проверяем кадр сами.
                if action == ironrdp_pdu::Action::X224 {
                    if let Some(pdu) = redirect::decode_redirection(&payload) {
                        if pdu.is_informational() {
                            // LB_NOREDIRECT: информационное перенаправление,
                            // переподключаться не нужно.
                            return Ok(true);
                        }
                        self.follow_handover(pdu)?;
                        return Ok(true);
                    }
                }

                // `Display` у ironrdp-error показывает только контекст и место
                // создания ошибки — например, `[decode error @ .../function.rs:250]
                // decode error`. Настоящая причина лежит в цепочке source.
                // `report()` печатает её целиком, поэтому в журнале появляется
                // конкретный PDU/поле, а не бесполезная ссылка на core.
                let report = e.report().to_string();
                let is_decode = matches!(e.kind(), ironrdp_session::SessionErrorKind::Decode(_));
                if is_decode {
                    self.decode_errors = self.decode_errors.saturating_add(1);
                    self.frame_errors = self.frame_errors.saturating_add(1);
                    crate::logging::rdp_warn(&format!(
                        "кадр RDP ({} байт) не декодирован ({} подряд): {report}",
                        payload.len(),
                        self.decode_errors
                    ));
                    if self.decode_errors <= MAX_CONSECUTIVE_DECODE_ERRORS {
                        // Рамка уже прочитана целиком, поток не рассинхронизирован.
                        // Пропускаем битый графический/pointer-update и живём дальше.
                        return Ok(true);
                    }
                    return Err(format!(
                        "RDP: {} кадров подряд не декодированы. Последняя ошибка: {report}",
                        self.decode_errors
                    ));
                }
                return Err(format!("ошибка обработки рамки: {report}"));
            }
        };

        match self.process_active_outputs(outputs)? {
            RunDisposition::Continue => Ok(true),
            RunDisposition::Closed => Ok(false),
            RunDisposition::Deactivate => {
                self.start_reactivation()?;
                self.run_reactivation()
            }
        }
    }

    /// Обрабатывает ответы активной стадии: отправляет ответные рамки,
    /// обновляет изображение EGFX и замечает Terminate/DeactivateAll.
    fn process_active_outputs(
        &mut self,
        outputs: Vec<ironrdp_session::ActiveStageOutput>,
    ) -> Result<RunDisposition, String> {
        let mut disposition = RunDisposition::Continue;
        for out in outputs {
            match out {
                ironrdp_session::ActiveStageOutput::ResponseFrame(frame) => {
                    let framed = self
                        .framed
                        .as_mut()
                        .ok_or("RDP-сессия не инициализирована (нет framed)")?;
                    if let Err(e) = framed.write_all(&frame) {
                        if is_connection_closed(&e) {
                            self.close_reason = Some("сервер закрыл соединение".to_string());
                            return Ok(RunDisposition::Closed);
                        }
                        return Err(format!("ошибка отправки ответа: {e}"));
                    }
                }
                ironrdp_session::ActiveStageOutput::Terminate(reason) => {
                    let text = match reason {
                        ironrdp_session::GracefulDisconnectReason::ServerInitiated => {
                            "сервер завершил сеанс".to_string()
                        }
                        ironrdp_session::GracefulDisconnectReason::UserInitiated => {
                            "сеанс завершён".to_string()
                        }
                        ironrdp_session::GracefulDisconnectReason::Other(description) => {
                            format!("сервер завершил сеанс: {description}")
                        }
                    };
                    self.close_reason = Some(text);
                    return Ok(RunDisposition::Closed);
                }
                // Область кадра перерисована (в т.ч. курсор): UI заберёт
                // пиксели в этом же или следующем шаге цикла просмотра.
                ironrdp_session::ActiveStageOutput::GraphicsUpdate(_) => {
                    self.image_dirty = true;
                }
                // Сервер разорвал share (например, GNOME Remote Desktop после
                // изменения размера). Запускаем Deactivation-Reactivation.
                ironrdp_session::ActiveStageOutput::DeactivateAll => {
                    disposition = RunDisposition::Deactivate;
                }
                // PointerBitmap/Position/Hidden/Default не приходят: курсор
                // выбран программный (pointer_software_rendering), библиотека
                // рисует его сама и отдаёт GraphicsUpdate.
                _ => {}
            }
        }

        // EGFX-канал разбирается внутри stage.process (через DrdynvcClient),
        // а готовые области компоновщика забираем здесь и накладываем в кадр.
        if let Some(gfx) = self.gfx.as_ref() {
            if let Some(image) = self.image.as_mut() {
                match gfx.sync_image(image) {
                    Ok(true) => self.image_dirty = true,
                    Ok(false) => {}
                    Err(error) => return Err(error),
                }
            }
        }

        Ok(disposition)
    }

    /// Начинает Deactivation-Reactivation Sequence с сохранённой фабрики
    /// последовательности активации.
    fn start_reactivation(&mut self) -> Result<(), String> {
        let factory = self
            .activation_factory
            .as_ref()
            .ok_or("RDP: нет фабрики активации для реактивации сессии")?;
        self.reactivation = Some(Reactivation {
            sequence: factory.create(),
        });
        Ok(())
    }

    /// Продолжает Deactivation-Reactivation Sequence, не блокируя GUI-поток.
    /// Возвращает `Ok(false)`, если данных пока нет (продолжить в следующем
    /// вызове `run()`), и `Ok(true)` после успешного завершения.
    fn run_reactivation(&mut self) -> Result<bool, String> {
        use ironrdp_connector::connection_activation::ConnectionActivationState;
        use ironrdp_connector::Sequence as _;

        loop {
            let (action, payload) = {
                let framed = self
                    .framed
                    .as_mut()
                    .ok_or("RDP-сессия не инициализирована (нет framed)")?;
                match framed.read_pdu() {
                    Ok(pair) => pair,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        return Ok(false);
                    }
                    Err(e) if is_connection_closed(&e) => {
                        self.close_reason = Some("сервер закрыл соединение".to_string());
                        return Ok(false);
                    }
                    Err(e) => return Err(format!("ошибка чтения рамки: {e}")),
                }
            };

            if action == ironrdp_pdu::Action::FastPath {
                // Во время реактивации сервер может продолжать слать
                // fast-path обновления; обрабатываем их как обычно и
                // возвращаемся к ожиданию X.224-кадра активации.
                let mut clipboard_new = Vec::new();
                let outputs = {
                    let stage = self
                        .stage
                        .as_mut()
                        .ok_or("RDP-сессия не инициализирована (нет stage)")?;
                    let image = self
                        .image
                        .as_mut()
                        .ok_or("RDP-сессия не инициализирована (нет image)")?;
                    match stage.process(image, action, &payload) {
                        Ok(outputs) => {
                            if let Some(client) = stage.get_svc_processor_mut::<CliprdrClient>() {
                                clipboard_new.extend(client.drain_events());
                            }
                            Ok(outputs)
                        }
                        Err(e) => Err(e),
                    }
                };
                let outputs = outputs.map_err(|e| {
                    format!(
                        "ошибка обработки fast-path во время реактивации: {}",
                        e.report()
                    )
                })?;
                self.clipboard_events.extend(clipboard_new);
                match self.process_active_outputs(outputs)? {
                    RunDisposition::Closed => return Ok(false),
                    RunDisposition::Continue | RunDisposition::Deactivate => {}
                }
                continue;
            }

            // Для Standard RDP Security (RC4) входящий X.224-кадр нужно
            // расшифровать до передачи последовательности активации; для
            // TLS функция ничего не делает.
            let frame = {
                let stage = self
                    .stage
                    .as_ref()
                    .ok_or("RDP-сессия не инициализирована (нет stage)")?;
                stage
                    .decrypt_inbound_frame(ironrdp_pdu::Action::X224, &payload)
                    .map_err(|e| format!("ошибка расшифровки PDU реактивации: {}", e.report()))?
                    .into_owned()
            };

            // Во время реактивации сервер может прислать Server Redirection
            // или Set Error Info. Старый коннектор их не разбирает; проверяем
            // сами после расшифровки (для RC4) и до передачи в sequence.
            if let Some(pdu) = redirect::decode_redirection(&frame) {
                if pdu.is_informational() {
                    continue;
                }
                self.reactivation = None;
                self.follow_handover(pdu)?;
                return Ok(true);
            }
            if let Some(error_info) = redirect::decode_error_info(&frame) {
                match error_info {
                    redirect::ServerErrorInfo::None => continue,
                    redirect::ServerErrorInfo::Description(text) => {
                        return Err(format!(
                            "сервер сообщил об ошибке при реактивации сеанса: {text}"
                        ));
                    }
                }
            }

            let mut buf = ironrdp_pdu::WriteBuf::new();
            let (written, finalized) = {
                let reactivation = self
                    .reactivation
                    .as_mut()
                    .ok_or("RDP: последовательность реактивации не найдена")?;
                let written = reactivation
                    .sequence
                    .step(&frame, &mut buf)
                    .map_err(|e| format!("ошибка реактивации RDP: {}", describe_error(&e)))?;
                let finalized = match reactivation.sequence.connection_activation_state() {
                    ConnectionActivationState::Finalized {
                        desktop_size,
                        share_id,
                        enable_server_pointer,
                        pointer_software_rendering,
                    } => Some((
                        desktop_size,
                        share_id,
                        enable_server_pointer,
                        pointer_software_rendering,
                    )),
                    _ => None,
                };
                (written, finalized)
            };

            if written.size().is_some() {
                let secured = {
                    let stage = self
                        .stage
                        .as_ref()
                        .ok_or("RDP-сессия не инициализирована (нет stage)")?;
                    stage
                        .secure_outgoing_frame(buf.filled().to_vec())
                        .map_err(|e| format!("ошибка шифрования PDU реактивации: {}", e.report()))?
                };
                if !secured.is_empty() && !queue_input(&mut self.outgoing, secured) {
                    return Err("очередь ввода RDP переполнена при реактивации".to_string());
                }
                self.flush_outgoing();
            }

            if let Some((
                desktop_size,
                share_id,
                enable_server_pointer,
                pointer_software_rendering,
            )) = finalized
            {
                self.image = Some(ironrdp_session::image::DecodedImage::new(
                    ironrdp_graphics::image_processing::PixelFormat::BgrA32,
                    desktop_size.width,
                    desktop_size.height,
                ));

                let (io_channel_id, user_channel_id) = {
                    let reactivation = self
                        .reactivation
                        .as_ref()
                        .ok_or("RDP: последовательность реактивации не найдена")?;
                    (
                        reactivation.sequence.io_channel_id(),
                        reactivation.sequence.user_channel_id(),
                    )
                };
                {
                    let stage = self
                        .stage
                        .as_mut()
                        .ok_or("RDP-сессия не инициализирована (нет stage)")?;
                    stage.reactivate(
                        io_channel_id,
                        user_channel_id,
                        share_id,
                        enable_server_pointer,
                        pointer_software_rendering,
                    );
                }

                self.reactivation = None;
                self.decode_errors = 0;
                self.frame_errors = 0;
                self.latency_ms = None;
                self.input_sent_at = None;
                self.bytes_received = 0;
                self.image_dirty = true;
                crate::logging::rdp_info(&format!(
                    "RDP: реактивация завершена, экран {}x{}",
                    desktop_size.width, desktop_size.height
                ));
                self.request_full_refresh()?;
                return Ok(true);
            }
        }
    }

    /// Выполняет Server Redirection после NLA: проверяет PDU, закрывает старое
    /// соединение и переподключается к тому же адресу с RDSTLS и закреплённым
    /// сертификатом цели. При повторном перенаправлении на этапе лицензирования
    /// новой ноги следует ему (не более двух ног суммарно).
    fn follow_handover(
        &mut self,
        pdu: ironrdp_pdu_new::rdp::server_redirection::ServerRedirectionPdu,
    ) -> Result<(), String> {
        if !self.nla_active {
            return Err(
                "сервер запросил передачу сеанса без NLA; передача выполняется только \
                 после входа по NLA"
                    .to_string(),
            );
        }
        if self.handover_count >= redirect::MAX_HANDOVERS {
            return Err(
                "сервер запросил ещё одну передачу сеанса; допускается не более двух".to_string(),
            );
        }
        let mut handover = match redirect::handover(pdu) {
            Ok(h) => h,
            Err(redirect::Refused(message)) => {
                return Err(format!("перенаправление отклонено: {message}"));
            }
        };
        let peer = self
            .peer_addr
            .ok_or("неизвестен адрес сервера для переподключения после перенаправления")?;

        crate::logging::rdp_info(&format!(
            "RDP: сервер передаёт сеанс; переподключение к {peer} (передача {}/{})",
            self.handover_count + 1,
            redirect::MAX_HANDOVERS
        ));

        // Старое соединение закрывается до начала нового: сервер передаёт
        // сокет другому процессу/сеансу.
        self.framed = None;
        self.stage = None;
        self.image = None;
        self.gfx = None;
        self.reactivation = None;
        self.outgoing.clear();

        let mut followed = self.handover_count;
        loop {
            let outcome = self.connect_handover_leg(peer, &handover)?;
            followed = followed.saturating_add(1);
            match outcome {
                HandoverLegOutcome::Connected {
                    framed,
                    gfx,
                    result,
                } => {
                    self.framed = Some(framed);
                    self.gfx = Some(gfx);
                    self.set_nonblocking(true)?;
                    self.handover_count = followed;
                    // После RDSTLS соединение защищено TLS, но нового CredSSP
                    // нет; NLA исходной сессии уже пройден, поэтому повторные
                    // передачи по-прежнему разрешены.
                    self.security = RdpSecurity::Tls;
                    self.decode_errors = 0;
                    self.frame_errors = 0;
                    self.latency_ms = None;
                    self.input_sent_at = None;
                    self.bytes_received = 0;
                    self.setup_active_stage(*result);
                    self.image_dirty = true;
                    crate::logging::rdp_info(&format!(
                        "RDP: передача сеанса завершена (всего передач: {})",
                        self.handover_count
                    ));
                    let _ = self.request_full_refresh();
                    return Ok(());
                }
                HandoverLegOutcome::Redirect(next_pdu) => {
                    if followed >= redirect::MAX_HANDOVERS {
                        return Err(
                            "сервер запросил ещё одну передачу сеанса; допускается не более двух"
                                .to_string(),
                        );
                    }
                    handover = match redirect::handover(*next_pdu) {
                        Ok(h) => h,
                        Err(redirect::Refused(message)) => {
                            return Err(format!("повторное перенаправление отклонено: {message}"));
                        }
                    };
                }
            }
        }
    }

    /// Одна нога передачи: TCP к уже известному адресу, X.224 с routing token,
    /// RDSTLS поверх TLS с закреплённым сертификатом и остаток RDP-подключения.
    fn connect_handover_leg(
        &self,
        peer: SocketAddr,
        handover: &redirect::Handover,
    ) -> Result<HandoverLegOutcome, String> {
        use ironrdp_connector::{ClientConnectorState, Sequence as _};

        let mut tcp = TcpStream::connect_timeout(&peer, RDP_CONNECT_TIMEOUT)
            .map_err(|e| format!("не удалось переподключиться к {peer}: {e}"))?;
        tcp.set_read_timeout(Some(RDP_IO_TIMEOUT))
            .map_err(|e| format!("не удалось задать тайм-аут чтения: {e}"))?;
        tcp.set_write_timeout(Some(RDP_IO_TIMEOUT))
            .map_err(|e| format!("не удалось задать тайм-аут записи: {e}"))?;
        let client_addr = tcp
            .local_addr()
            .map_err(|e| format!("не удалось получить локальный адрес: {e}"))?;

        let request = ironrdp_pdu_new::nego::ConnectionRequestWithOpaqueRoutingToken {
            request: ironrdp_pdu_new::nego::ConnectionRequest {
                nego_data: None,
                flags: ironrdp_pdu_new::nego::RequestFlags::empty(),
                protocol: ironrdp_pdu_new::nego::SecurityProtocol::RDSTLS
                    | ironrdp_pdu_new::nego::SecurityProtocol::SSL,
                correlation_info: None,
            },
            routing_token: ironrdp_pdu_new::nego::OpaqueRoutingToken(
                handover.routing_token.clone(),
            ),
        };
        let request_bytes = ironrdp_core_new::encode_vec(&ironrdp_pdu_new::x224::X224(request))
            .map_err(|e| format!("не удалось закодировать запрос переподключения: {e}"))?;
        tcp.write_all(&request_bytes)
            .map_err(|e| format!("не удалось отправить запрос переподключения: {e}"))?;
        tcp.flush()
            .map_err(|e| format!("не удалось отправить запрос переподключения: {e}"))?;

        let mut framed = ironrdp_blocking::Framed::new(tcp);
        let confirm = framed
            .read_by_hint(&ironrdp_pdu::X224_HINT)
            .map_err(|e| format!("не удалось получить подтверждение переподключения: {e}"))?;
        let selected = match ironrdp_core_new::decode::<
            ironrdp_pdu_new::x224::X224<ironrdp_pdu_new::nego::ConnectionConfirm>,
        >(&confirm)
        {
            Ok(ironrdp_pdu_new::x224::X224(
                ironrdp_pdu_new::nego::ConnectionConfirm::Response { protocol, .. },
            )) => protocol,
            Ok(ironrdp_pdu_new::x224::X224(
                ironrdp_pdu_new::nego::ConnectionConfirm::Failure { code },
            )) => {
                return Err(format!(
                    "сервер отклонил переподключение после перенаправления ({code:?})"
                ));
            }
            Err(e) => {
                return Err(format!(
                    "не удалось разобрать подтверждение переподключения: {e}"
                ));
            }
        };
        if selected != ironrdp_pdu_new::nego::SecurityProtocol::RDSTLS {
            return Err(format!(
                "сервер выбрал {selected:?} вместо RDSTLS; одноразовый пароль \
                 передаётся только через RDSTLS"
            ));
        }

        let (tcp, leftover) = framed.into_inner();
        if !leftover.is_empty() {
            return Err(
                "сервер прислал данные до TLS-рукопожатия после перенаправления".to_string(),
            );
        }

        let tls_config = Arc::new(pinned_tls_client_config(handover.certificate_sha256));
        let server_name = rustls::pki_types::ServerName::try_from(self.profile.host.clone())
            .map_err(|e| format!("некорректное имя сервера: {e}"))?;
        let client = rustls::ClientConnection::new(tls_config, server_name)
            .map_err(|e| format!("ошибка создания TLS-соединения после перенаправления: {e}"))?;
        let stream = PrefixedStream::new(Vec::new(), tcp);
        let mut tls_stream = rustls::StreamOwned::new(client, stream);
        tls_stream
            .conn
            .complete_io(&mut tls_stream.sock)
            .map_err(|e| format!("ошибка TLS-рукопожатия после перенаправления: {e}"))?;

        // RDSTLS: возможности сервера, одноразовые учётные данные, вердикт.
        let mut caps = [0u8; redirect::CAPABILITIES_LEN];
        tls_stream
            .read_exact(&mut caps)
            .map_err(|e| format!("RDSTLS: не удалось прочитать возможности сервера: {e}"))?;
        redirect::check_capabilities(&caps).map_err(|m| format!("RDSTLS: {m}"))?;
        let auth = redirect::auth_request(handover).map_err(|m| format!("RDSTLS: {m}"))?;
        tls_stream
            .write_all(&auth)
            .map_err(|e| format!("RDSTLS: не удалось отправить учётные данные: {e}"))?;
        tls_stream
            .flush()
            .map_err(|e| format!("RDSTLS: не удалось отправить учётные данные: {e}"))?;
        drop(auth);
        let mut response = [0u8; redirect::AUTH_RESPONSE_LEN];
        tls_stream
            .read_exact(&mut response)
            .map_err(|e| format!("RDSTLS: не удалось прочитать ответ сервера: {e}"))?;
        match redirect::check_auth_response(&response) {
            Ok(()) => {}
            Err(redirect::AuthFailure::Malformed) => {
                return Err("RDSTLS: некорректный ответ сервера".to_string());
            }
            Err(redirect::AuthFailure::Refused(code)) => {
                return Err(format!(
                    "RDSTLS: сервер отклонил вход (0x{code:08x}, {})",
                    redirect::result_name(code)
                ));
            }
        }

        let mut framed = ironrdp_blocking::Framed::new(SessionStream::Tls(Box::new(tls_stream)));
        let gfx = GfxSession::new();
        let connector_config = self.build_connector_config(
            ironrdp_connector::Credentials::UsernamePassword {
                username: handover.username.to_string(),
                password: String::new(),
            },
            None,
            false,
            false,
            true,
            false,
        );
        let mut connector = ironrdp_connector::ClientConnector::new(connector_config, client_addr)
            .with_cluster_data(ironrdp_pdu::gcc::ClientClusterData {
                flags: ironrdp_pdu::gcc::RedirectionFlags::REDIRECTION_SUPPORTED
                    | ironrdp_pdu::gcc::RedirectionFlags::REDIRECTED_SESSION_FIELD_VALID,
                redirection_version: ironrdp_pdu::gcc::RedirectionVersion::V4,
                redirected_session_id: handover.session_id,
            });
        self.attach_channels(&mut connector, &gfx);

        // Передаём коннектору уже полученное Connection Confirm так, будто он
        // сам запросил RDSTLS: дальше он ведёт MCS/лицензирование/активацию.
        connector.state = ClientConnectorState::ConnectionInitiationWaitConfirm {
            requested_protocol: ironrdp_pdu::nego::SecurityProtocol::RDSTLS
                | ironrdp_pdu::nego::SecurityProtocol::SSL,
        };
        let mut scratch = ironrdp_pdu::WriteBuf::new();
        connector.step(&confirm, &mut scratch).map_err(|e| {
            format!(
                "ошибка разбора подтверждения RDSTLS: {}",
                describe_error(&e)
            )
        })?;
        let selected_ok = matches!(
            connector.state,
            ClientConnectorState::EnhancedSecurityUpgrade { selected_protocol }
                if selected_protocol == ironrdp_pdu::nego::SecurityProtocol::RDSTLS
        );
        if !selected_ok {
            return Err(
                "последовательность подключения после перенаправления не согласована с RDSTLS"
                    .to_string(),
            );
        }
        connector.mark_security_upgrade_as_done();

        let outcome = finalize_connection(
            connector,
            &mut framed,
            &mut RdpNetworkClient {
                ignore_certificate: false,
            },
            ironrdp_connector::ServerName::from(self.profile.host.clone()),
            Vec::new(),
            true,
            true,
        )
        .map_err(|e| format!("ошибка подключения после перенаправления: {e}"))?;

        match outcome {
            FinalizeOutcome::Connected(result) => Ok(HandoverLegOutcome::Connected {
                framed,
                gfx,
                result,
            }),
            FinalizeOutcome::Redirect(pdu) => Ok(HandoverLegOutcome::Redirect(pdu)),
        }
    }

    /// Причина штатного закрытия сессии; `None`, пока сессия активна.
    pub fn close_reason(&self) -> Option<&str> {
        self.close_reason.as_deref()
    }

    /// Снимок качества соединения для индикатора в GUI.
    pub fn quality(&self) -> RdpQuality {
        RdpQuality {
            security: self.security,
            latency_ms: self.latency_ms,
            decode_errors: self.frame_errors,
            bytes_received: self.bytes_received,
        }
    }

    /// Забирает текст, полученный из удалённого буфера обмена.
    ///
    /// Наружу отдаются только строки: тип события канала остаётся внутри
    /// модуля, а GUI не нужно знать про CLIPRDR-детали.
    pub fn take_clipboard_text(&mut self) -> Vec<String> {
        self.clipboard_events
            .drain(..)
            .map(|event| match event {
                ClipboardEvent::Text(text) => text,
            })
            .collect()
    }
}

impl Connection for RdpConnection {
    fn profile(&self) -> &Profile {
        &self.profile
    }

    fn connect(&mut self) -> Result<(), String> {
        // Проверяем логин до сетевых попыток. Иначе «не указан логин»
        // возвращался из каждого режима безопасности (2–3 раза подряд),
        // а вслед за ним показывались подсказки про RC4/NLA — хотя
        // проблема была не в сервере, а в профиле.
        if profile_username(&self.profile).is_none() {
            return Err("не указан логин RDP: укажите имя пользователя в свойствах \
                 профиля или введите его в диалоге подключения"
                .to_string());
        }

        // Порядок попыток: сначала NLA+TLS (CredSSP) — так требуют Windows
        // 10/11, RDS и серверы с NLA. Затем только TLS — для серверов без
        // NLA. Последний NLA-вариант без флага SSL оставлен для редких
        // серверов, которые не принимают SSL в паре с HYBRID.
        // Standard RDP Security (RC4 без TLS) пробуем только при явном
        // разрешении в профиле: молчаливый откат на устаревший режим
        // недопустим (нет проверки сервера, слабое шифрование).
        let nla = self.profile.rdp_options.nla;
        let allow_legacy = self.profile.rdp_options.allow_legacy_security;
        let modes = security_modes(nla, allow_legacy);

        let mut errors: Vec<String> = Vec::new();
        for (credssp, tls, legacy) in modes {
            match self.connect_with(credssp, tls, legacy) {
                Ok(()) => return Ok(()),
                Err(e) => {
                    crate::logging::rdp_warn(&format!(
                        "режим RDP (NLA={credssp}, TLS={tls}, RC4={legacy}) не сработал: {e}"
                    ));
                    errors.push(e);
                }
            }
        }

        let addr = format!("{}:{}", self.profile.host, self.profile.port);
        let banner = probe_rdp_banner(&self.profile.host, self.profile.port);
        Err(connection_error_message(
            &addr,
            banner.as_deref(),
            &errors,
            allow_legacy,
            nla,
        ))
    }

    fn disconnect(&mut self) {
        self.connected = false;
    }
}

/// Проверяет, что на порту отвечает именно RDP-сервер.
///
/// Возвращает баннер сервера, если это не RDP (например, «SSH-2.0-OpenSSH…»
/// или текст HTTP-ошибки), — по нему видно, что указан неверный порт.
fn probe_rdp_banner(host: &str, port: u16) -> Option<String> {
    let mut stream = tcp_connect(host, port, RDP_PROBE_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(RDP_PROBE_TIMEOUT)).ok()?;
    let mut buf = [0u8; 64];
    let n = stream.read(&mut buf).ok()?;
    if n == 0 {
        return None;
    }
    // TPKT-заголовок RDP начинается с 0x03 0x00.
    if buf[0] == 0x03 && n > 1 && buf[1] == 0x00 {
        return None;
    }
    let text = String::from_utf8_lossy(&buf[..n]);
    let text = text.trim().replace(['\r', '\n'], " ");
    if text.is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Предел неотправленного ввода: дальше буфер сбрасывается, чтобы сессия
/// не копила бесконечную очередь при мёртвом соединении.
const MAX_PENDING_INPUT: usize = 64 * 1024;

/// Сколько подряд битых кадров можно пропустить, прежде чем завершить сессию.
/// Одиночные неизвестные update-типы встречаются на практике; серия из
/// десятка означает, что декодер и сервер несовместимы и сессия бесполезна.
const MAX_CONSECUTIVE_DECODE_ERRORS: u32 = 8;

/// Кладёт кадр в очередь ввода. `false` — буфер переполнен и сброшен.
fn queue_input(queue: &mut Vec<u8>, frame: Vec<u8>) -> bool {
    if frame.is_empty() {
        return true;
    }
    if queue.len() + frame.len() > MAX_PENDING_INPUT {
        queue.clear();
        return false;
    }
    queue.extend_from_slice(&frame);
    true
}

/// Переводит щелчки колеса в единицы вращения RDP (WHEEL_DELTA = 120).
///
/// `WheelRotationMask` — 9-битное поле в дополнительном коде, диапазон
/// [-256, 255], поэтому в один PDU помещается не больше двух щелчков.
/// Раньше GTK-овский `dy` (±1) уходил в кадр как есть: сервер видел 1/120
/// щелчка, и прокрутка была практически незаметна.
fn wheel_rotation_units(notches: i32) -> i16 {
    (notches.clamp(-2, 2) * 120) as i16
}

/// Логин RDP из профиля; `None`, если он пуст или состоит из пробелов.
fn profile_username(profile: &Profile) -> Option<&str> {
    profile
        .username
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
}

/// Приводит логин и домен к формату, который принимает `sspi::Username`.
///
/// Пользователи вводят доменную учётную запись по-разному:
///
/// * `DOMAIN\admin` — домен уже внутри логина;
/// * `admin@corp.example` — UPN, домен уже внутри логина;
/// * `admin` + отдельное поле «Домен»;
/// * `DOMAIN\admin` + отдельное поле «Домен» (частый случай при копировании
///   учётных данных из документации).
///
/// `sspi::Username::new` отвергает смешанный формат, если передать
/// `DOMAIN\admin` и одновременно `Some("DOMAIN")`: получается
/// `DOMAIN\DOMAIN\admin`. Поэтому разделяем логин и домен до коннектора.
fn normalize_rdp_identity(
    username: &str,
    configured_domain: &str,
) -> Result<(String, Option<String>), String> {
    let username = username.trim();
    let configured_domain = configured_domain.trim();
    if username.is_empty() {
        return Err("не указан логин RDP".to_string());
    }

    if let Some((login_domain, account)) = username.split_once('\\') {
        let login_domain = login_domain.trim();
        let account = account.trim();
        if login_domain.is_empty() || account.is_empty() {
            return Err(
                "логин RDP в формате DOMAIN\\пользователь заполнен не полностью".to_string(),
            );
        }
        if account.contains(['\\', '@']) {
            return Err(
                "смешанный формат логина RDP: используйте DOMAIN\\пользователь или \
                 пользователь@домен, но не оба сразу"
                    .to_string(),
            );
        }
        if !configured_domain.is_empty() && !configured_domain.eq_ignore_ascii_case(login_domain) {
            return Err(format!(
                "домен в логине «{login_domain}» не совпадает с полем «Домен» \
                 «{configured_domain}»"
            ));
        }
        return Ok((account.to_string(), Some(login_domain.to_string())));
    }

    // UPN уже содержит доменную часть. Отдельное поле «Домен» для CredSSP
    // не нужно и только мешает: оставляем логин как есть.
    if let Some((account, suffix)) = username.rsplit_once('@') {
        if account.is_empty() || suffix.is_empty() || suffix.contains(['\\', '@']) {
            return Err("некорректный UPN в логине RDP".to_string());
        }
        return Ok((username.to_string(), None));
    }

    if configured_domain.contains(['\\', '@']) || configured_domain.chars().any(char::is_whitespace)
    {
        return Err("некорректное имя домена RDP".to_string());
    }

    let domain = if configured_domain.is_empty() {
        None
    } else {
        Some(configured_domain.to_string())
    };
    Ok((username.to_string(), domain))
}

/// Собирает итоговое сообщение об ошибке подключения из ошибок всех режимов
/// безопасности. Вынесено из `connect()`, чтобы проверять формулировки
/// unit-тестами без сетевого соединения.
///
/// `banner` — ответ порта, если это не RDP-сервер (неверный порт).
/// `nla` — включён ли NLA в профиле; `allow_legacy` — разрешён ли RC4.
fn connection_error_message(
    addr: &str,
    banner: Option<&str>,
    errors: &[String],
    allow_legacy: bool,
    nla: bool,
) -> String {
    // Самое важное — в начало: строка состояния показывает сообщение
    // обрезанным, и пользователь должен сразу увидеть причину.
    let mut message = String::new();
    if let Some(banner) = banner {
        message.push_str(&format!(
            "На порту {addr} отвечает «{banner}», а не RDP-сервер. \
             Проверьте порт (по умолчанию 3389) и адрес узла. "
        ));
    }

    let lower: Vec<String> = errors.iter().map(|e| e.to_lowercase()).collect();
    // Ошибка проверки TLS-сертификата — самая частая причина «Remmina
    // подключается, а Remotix нет» на RED OS/Windows с самоподписанным
    // сертификатом. Проверку нельзя отключать молча, поэтому объясняем, где
    // находится явная настройка доверия.
    let tls_cert_error = lower.iter().any(|e| {
        e.contains("invalid peer certificate")
            || e.contains("invalid certificate")
            || e.contains("unknownissuer")
            || e.contains("ca used as end entity")
            || e.contains("certificateerror")
    });
    if tls_cert_error {
        message.push_str(
            "Проверка TLS-сертификата RDP-сервера не пройдена (обычно это \
             самоподписанный сертификат RED OS или Windows). Если сервер \
             доверенный, включите в свойствах профиля «Не проверять \
             сертификат RDP» — проверка не отключается автоматически. ",
        );
    }

    // Сервер явно требует NLA (CredSSP): откат на TLS/RC4 бессмысленен, а
    // подсказка про RC4 и «проверьте порт» только уводят в сторону.
    let requires_credssp = lower.iter().any(|e| {
        e.contains("requires enhanced rdp security with credssp")
            || e.contains("requires enhanced rdp security with tls or credssp")
    });
    let standard_security_error = lower.iter().any(|e| e.contains("standard rdp security"));

    // Настоящая причина отказа NLA — первая ошибка, не являющаяся требованием
    // CredSSP. Печатаем её один раз под «Причина:» и исключаем из хвоста,
    // иначе одна и та же причина повторялась дважды.
    let nla_cause = if requires_credssp && nla {
        errors
            .iter()
            .find(|e| !e.to_lowercase().contains("requires enhanced rdp security"))
    } else {
        None
    };

    if requires_credssp {
        if nla {
            message.push_str(
                "Сервер требует NLA (CredSSP), но подключиться с NLA не удалось. \
                 Проверьте логин/пароль и домен, а также что учётной записи разрешён \
                 вход по RDP. ",
            );
            if let Some(cause) = nla_cause {
                message.push_str(&format!("Причина: {cause} "));
            }
        } else {
            message.push_str(
                "Сервер требует NLA (CredSSP). Включите NLA в свойствах профиля \
                 и укажите логин/пароль. ",
            );
        }
    } else if standard_security_error && allow_legacy {
        message.push_str(
            "Сервер работает только со Standard RDP Security (шифр RC4), и подключиться \
             в этом режиме не удалось. Проверьте логин/пароль, а также настройки сервера: \
             в xrdp — security_layer=rdp и права пользователя; в Windows — «Уровень \
             безопасности: RDP» и членство в группе удалённых рабочих столов. ",
        );
    } else if !allow_legacy && standard_security_error {
        message.push_str(
            "Если сервер поддерживает только Standard RDP Security (устаревший RC4 \
             без TLS), включите в свойствах профиля «Разрешить незащищённый RDP (RC4)». \
             Этот режим не проверяет подлинность сервера — используйте его только \
             в доверенной сети. ",
        );
    }

    // Ошибки соединяем в одну строку: в строке состояния переносы растягивали
    // бы её на несколько строк. Одинаковые причины повторяются для каждого
    // режима безопасности — оставляем по одному разу. Причины, уже объяснённые
    // выше (требование NLA/RC4 и причина NLA), в хвосте не дублируем.
    let mut unique_errors: Vec<&str> = Vec::new();
    for error in errors {
        let error_lower = error.to_lowercase();
        if requires_credssp && error_lower.contains("requires enhanced rdp security") {
            continue;
        }
        if standard_security_error && error_lower.contains("standard rdp security") {
            continue;
        }
        if nla_cause == Some(error) {
            continue;
        }
        if !unique_errors
            .iter()
            .any(|seen| seen.eq_ignore_ascii_case(error))
        {
            unique_errors.push(error);
        }
    }

    if !unique_errors.is_empty() {
        if !message.is_empty() && !message.ends_with(' ') {
            message.push(' ');
        }
        let tail = unique_errors.join(" · ");
        message.push_str(&tail);
        if !tail.ends_with('.') {
            message.push('.');
        }
        message.push(' ');
    }

    if banner.is_none() && !requires_credssp && !standard_security_error && !tls_cert_error {
        message.push_str("Проверьте адрес, порт (по умолчанию 3389) и доступность узла.");
    }

    message.trim_end().to_string()
}

/// Разрешение экрана RDP для коннектора.
///
/// `0x0` («разрешение не задано») превращаем в `1024x768`: 1x1 рендерить
/// нельзя, а серверу нужен конкретный размер.
fn effective_desktop_size(width: u32, height: u32) -> (u32, u32) {
    if width == 0 || height == 0 {
        (1024, 768)
    } else {
        (width, height)
    }
}

/// Режимы безопасности RDP в порядке попыток.
///
/// Standard RDP Security (RC4) попадает в список только при явном разрешении:
/// иначе даже последняя попытка остаётся с TLS/NLA.
fn security_modes(nla: bool, allow_legacy: bool) -> Vec<(bool, bool, bool)> {
    let mut modes = if nla {
        vec![
            // Обычный NLA: TLS + CredSSP.
            (true, true, false),
            // NLA без явного SSL — совместимость с серверами, которые
            // отвергают SSL в паре с HYBRID. Транспорт всё равно TLS.
            (true, false, false),
            // TLS без NLA: графический вход.
            (false, true, false),
        ]
    } else {
        // Если пользователь выключил NLA, CredSSP не пробуем вообще.
        vec![(false, true, false)]
    };
    if allow_legacy {
        modes.push((false, false, true));
    }
    modes
}

/// Переводит ошибку согласования в понятный текст, когда IronRDP сообщил
/// «client advertised …, but server selected …».
///
/// Так бывает, когда сервер выбрал протокол, который клиент не предлагал:
/// например RED OS/xrdp с `security_layer=rdp` выбирает Standard RDP
/// Security (RC4), а профиль разрешает только TLS/NLA. Без перевода
/// пользователь видит битые флаги протокола вместо причины и не знает,
/// что нужно включить в свойствах профиля.
fn security_transport_error(legacy: bool, message: String) -> String {
    let lower = message.to_ascii_lowercase();
    if lower.contains("client advertised") && lower.contains("server selected") {
        return if legacy {
            "сервер требует Enhanced RDP Security (TLS/NLA), а в профиле разрешён \
             только Standard RDP Security (RC4). Отключите «Разрешить незащищённый \
             RDP (RC4)» и повторите подключение"
                .to_string()
        } else {
            "сервер выбрал Standard RDP Security (RC4 без TLS). Включите в свойствах \
             профиля «Разрешить незащищённый RDP (RC4)», если этот сервер \
             действительно не поддерживает NLA/TLS"
                .to_string()
        };
    }
    message
}

/// TCP-подключение с общим дедлайном на все адреса хоста.
///
/// `TcpStream::connect` использует системный тайм-аут: при выключенном хосте
/// это могут быть минуты. Здесь каждый адрес получает только оставшееся время.
fn tcp_connect(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let addrs = (host, port).to_socket_addrs()?;
    let deadline = Instant::now() + timeout;
    let mut last_error = None;

    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(stream) => return Ok(stream),
            Err(error) => last_error = Some(error),
        }
    }

    Err(last_error
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "истёк тайм-аут подключения")))
}

/// Разворачивает цепочку ошибок IronRDP в читаемый текст: помимо контекста
/// («read frame by hint») показывается и настоящая причина (например,
/// «not enough bytes» — сервер закрыл соединение).
fn describe_error(e: &ironrdp_connector::ConnectorError) -> String {
    use std::error::Error as _;

    let mut text = clean_error_part(&e.to_string());
    let mut source = e.source();
    while let Some(cause) = source {
        let part = clean_error_part(&cause.to_string());
        if !part.is_empty() && !text.contains(&part) {
            text.push_str(": ");
            text.push_str(&part);
        }
        source = cause.source();
    }
    text
}

/// Убирает из ошибки IronRDP отладочный префикс `[контекст @ файл:строка]`
/// и переводит служебные контексты на понятный язык. Пользователю нужна
/// причина, а не путь к исходнику в сборочном контейнере.
fn clean_error_part(part: &str) -> String {
    let (raw_context, kind) = match part
        .strip_prefix('[')
        .and_then(|rest| rest.split_once("] "))
    {
        Some((prefix, kind)) => (prefix.split(" @ ").next().unwrap_or(prefix), kind),
        None => ("", part),
    };

    let context = match raw_context.to_ascii_lowercase().as_str() {
        "write all" => "запись в RDP-соединение",
        "read frame by hint" => "чтение ответа RDP-сервера",
        "read pdu" => "чтение кадра RDP",
        "credssp" => "NLA (CredSSP)",
        "connection initiation" => "согласование RDP",
        "connect finalize" => "завершение RDP-подключения",
        _ => raw_context,
    };
    let kind = match kind {
        "custom error" => "",
        _ => kind,
    };
    let same = !kind.is_empty() && raw_context.eq_ignore_ascii_case(kind);

    let text = match (context, kind) {
        ("", "") => String::new(),
        ("", kind) => kind.to_string(),
        (context, "") => context.to_string(),
        (context, _) if same => context.to_string(),
        (context, kind) => format!("{context}: {kind}"),
    };
    if text.to_ascii_lowercase().contains("not enough bytes") {
        "сервер закрыл соединение до ответа".to_string()
    } else {
        text
    }
}

/// Сервер закрыл соединение: для пользователя это штатное завершение сессии,
/// а не ошибка декодирования (`not enough bytes` из Framed при EOF).
fn is_connection_closed(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::UnexpectedEof
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::NotConnected
    ) || error
        .to_string()
        .to_ascii_lowercase()
        .contains("not enough bytes")
}

/// Достаёт открытый ключ сервера из его TLS-сертификата для CredSSP.
///
/// NLA подписывает `pubKeyAuth` хэшем открытого ключа сервера. Пустой ключ
/// даёт неверную подпись — сервер разрывает соединение (обычно `os error 104`)
/// сразу после проверки учётных данных.
fn extract_tls_server_public_key(
    certs: Option<&[rustls::pki_types::CertificateDer<'_>]>,
) -> Result<Vec<u8>, String> {
    use x509_cert::der::Decode as _;

    let der = certs
        .and_then(|chain| chain.first())
        .ok_or_else(|| "сервер не прислал TLS-сертификат".to_string())?;
    let cert = x509_cert::Certificate::from_der(der.as_ref())
        .map_err(|e| format!("не удалось разобрать TLS-сертификат: {e}"))?;
    let key = cert
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .as_bytes()
        .ok_or_else(|| "открытый ключ TLS-сертификата не выровнен по байтам".to_string())?
        .to_vec();
    if key.is_empty() {
        return Err("пустой открытый ключ в TLS-сертификате".to_string());
    }
    Ok(key)
}

impl RdpConnection {
    /// Собирает конфигурацию коннектора IronRDP из профиля и заданных
    /// параметров безопасности/учётных данных. Общая для обычного подключения
    /// и для переподключения после Server Redirection.
    fn build_connector_config(
        &self,
        credentials: ironrdp_connector::Credentials,
        domain: Option<String>,
        autologon: bool,
        credssp: bool,
        tls: bool,
        legacy: bool,
    ) -> ironrdp_connector::Config {
        let opts = &self.profile.rdp_options;
        let (width, height) = effective_desktop_size(opts.width, opts.height);

        ironrdp_connector::Config {
            desktop_size: ironrdp_connector::DesktopSize {
                width: width as u16,
                height: height as u16,
            },
            desktop_scale_factor: 0,
            enable_tls: tls,
            // NLA (CredSSP) — обязателен для современных серверов Windows.
            enable_credssp: credssp,
            credentials,
            domain,
            client_build: 0,
            client_name: "remotix".to_string(),
            keyboard_type: ironrdp_pdu::gcc::KeyboardType::IbmEnhanced,
            keyboard_subtype: 0,
            keyboard_functional_keys_count: 12,
            keyboard_layout: 0,
            ime_file_name: String::new(),
            bitmap: None,
            dig_product_id: String::new(),
            client_dir: String::new(),
            alternate_shell: String::new(),
            work_dir: String::new(),
            platform: ironrdp_pdu::rdp::capability_sets::MajorPlatformType::UNIX,
            hardware_id: None,
            request_data: None,
            // xrdp и другие не-Windows серверы используют Client Info для
            // автоматического входа. Без этого флага они показывают экран
            // логина даже при сохранённых в профиле учётных данных.
            autologon,
            enable_audio_playback: false,
            performance_flags: ironrdp_pdu::rdp::client_info::PerformanceFlags::default(),
            license_cache: None,
            timezone_info: ironrdp_pdu::rdp::client_info::TimezoneInfo::default(),
            compression_type: None,
            // Курсор удалённой сессии рисуется БИБЛИОТЕКОЙ прямо в кадровый
            // буфер: серверные pointer-обновления попадают в DecodedImage
            // (update_pointer), а ввод мыши перерисовывает его через
            // move_pointer. При false библиотека отдавала бы PointerBitmap
            // наружу для аппаратного курсора, который просмотрщик не
            // реализует, — DecodedImage::pointer оставался None, и курсор
            // не появлялся нигде: мышь выглядела неуправляемой.
            enable_server_pointer: true,
            pointer_software_rendering: true,
            multitransport_flags: None,
            enable_standard_rdp_security: legacy,
        }
    }

    /// Регистрирует статические и динамические каналы на коннекторе.
    fn attach_channels(
        &self,
        connector: &mut ironrdp_connector::ClientConnector,
        gfx: &GfxSession,
    ) {
        let opts = &self.profile.rdp_options;

        if self.clipboard.enabled {
            connector.attach_static_channel(CliprdrClient::new(self.clipboard));
        }
        // DRDYNVC + EGFX: динамический канал графики. Windows-серверы
        // используют его для современного кодирования рабочего стола
        // (RemoteFX Progressive, Planar, ClearCodec), что заметно снижает
        // задержку по сравнению с legacy-bitmap-обновлениями. DisplayControl
        // тоже принимаем: его открывают GNOME Remote Desktop и xrdp; без
        // слушателя сервер получает NO_LISTENER и может завершить сессию.
        connector.attach_static_channel(
            DrdynvcClient::new()
                .with_listener(gfx.listener())
                .with_listener(DisplayControlListener),
        );
        // RDPDR (диски/принтеры) Windows активирует только вместе с RDPSND.
        // Бэкенд создаётся, даже если включено только одно перенаправление:
        // канал один, а состав устройств задаётся ниже.
        if opts.redirect_drives || opts.redirect_printers {
            let spool = crate::config::data_dir().join("prints");
            match FileRedirectionBackend::new(crate::config::home_dir(), spool) {
                Ok(backend) => {
                    let mut rdpdr = Rdpdr::new(Box::new(backend), client_computer_name());
                    if opts.redirect_drives {
                        rdpdr = rdpdr
                            .with_drives(Some(vec![(DRIVE_DEVICE_ID, DRIVE_NAME.to_string())]));
                    }
                    if opts.redirect_printers {
                        rdpdr = rdpdr.with_printer(PRINTER_DEVICE_ID, PRINTER_NAME.to_string());
                    }
                    crate::logging::rdp_info(&format!(
                        "RDPDR: включён (диск «{DRIVE_NAME}»: {}, принтер: {})",
                        if opts.redirect_drives {
                            crate::config::home_dir().display().to_string()
                        } else {
                            "выключен".to_string()
                        },
                        if opts.redirect_printers {
                            "включён"
                        } else {
                            "выключен"
                        }
                    ));
                    connector.attach_static_channel(Rdpsnd::new(Box::new(NoopRdpsndBackend)));
                    connector.attach_static_channel(rdpdr);
                }
                Err(error) => {
                    crate::logging::rdp_warn(&format!(
                        "RDPDR не подключён: не удалось подготовить перенаправление: {error}"
                    ));
                }
            }
        }
    }

    /// Подключение к RDP-серверу в выбранном режиме безопасности.
    ///
    /// `credssp = true` — NLA (CredSSP), `false` — без NLA.
    /// `tls = true` — дополнительно предлагать серверу PROTOCOL_SSL.
    /// `legacy = true` — Standard RDP Security (PROTOCOL_RDP, RC4, без TLS).
    fn connect_with(&mut self, credssp: bool, tls: bool, legacy: bool) -> Result<(), String> {
        let opts = &self.profile.rdp_options;

        // Каждая попытка подключения начинается с чистого состояния: после
        // неудачной попытки (например, NLA с последующим отказом) нельзя
        // оставлять peer_addr/nla_active/счётчик передач от прошлого режима.
        self.connected = false;
        self.framed = None;
        self.stage = None;
        self.reactivation = None;
        self.activation_factory = None;
        self.image = None;
        self.gfx = None;
        self.outgoing.clear();
        self.peer_addr = None;
        self.nla_active = false;
        self.handover_count = 0;
        self.close_reason = None;
        self.security = RdpSecurity::Unknown;

        // Каждая попытка подключения получает свежий графический конвейер:
        // слушатель EGFX привязывается к DrdynvcClient этого коннектора.
        let gfx = GfxSession::new();

        // 1. TCP-подключение к RDP-серверу. connect_timeout не даёт окну
        //    висеть на системном тайм-ауте, если хост выключен или молчит.
        let addr = format!("{}:{}", self.profile.host, self.profile.port);
        let tcp_stream = tcp_connect(&self.profile.host, self.profile.port, RDP_CONNECT_TIMEOUT)
            .map_err(|e| format!("не удалось подключиться к {addr}: {e}"))?;
        tcp_stream
            .set_read_timeout(Some(RDP_IO_TIMEOUT))
            .map_err(|e| format!("не удалось задать тайм-аут чтения: {e}"))?;
        tcp_stream
            .set_write_timeout(Some(RDP_IO_TIMEOUT))
            .map_err(|e| format!("не удалось задать тайм-аут записи: {e}"))?;

        let client_addr = tcp_stream
            .local_addr()
            .map_err(|e| format!("не удалось получить локальный адрес: {e}"))?;
        let peer_addr = tcp_stream
            .peer_addr()
            .map_err(|e| format!("не удалось получить адрес сервера: {e}"))?;

        // 2. Оборачиваем TCP-стрим в blocking Framed
        let mut framed = ironrdp_blocking::Framed::new(tcp_stream);

        // 3. Формируем конфигурацию коннектора IronRDP
        let username = profile_username(&self.profile).ok_or("не указан логин")?;
        let password = self
            .profile
            .password
            .as_ref()
            .map(|p| p.expose_secret())
            .unwrap_or("");
        let (username, domain) = normalize_rdp_identity(username, &opts.domain)?;
        let connector_config = self.build_connector_config(
            ironrdp_connector::Credentials::UsernamePassword {
                username: username.to_string(),
                password: password.to_string(),
            },
            domain,
            !password.is_empty(),
            credssp,
            tls,
            legacy,
        );

        // 4. Создаём коннектор IronRDP и регистрируем каналы до отправки
        //    GCC-блоков: сервер должен увидеть их в Channel Definition.
        let mut connector = ironrdp_connector::ClientConnector::new(connector_config, client_addr);
        self.attach_channels(&mut connector, &gfx);

        // 5. Запускаем процедуру подключения (до TLS-апгрейда)
        let should_upgrade =
            ironrdp_blocking::connect_begin(&mut framed, &mut connector).map_err(|e| {
                security_transport_error(
                    legacy,
                    format!("ошибка начала RDP-подключения: {}", describe_error(&e)),
                )
            })?;

        // 6. Апгрейд безопасности: либо Standard RDP Security (без TLS),
        //    либо TLS-рукопожатие поверх уже открытого TCP-соединения.
        let (tcp_stream, leftover_bytes) = framed.into_inner();

        let (mut framed, upgraded, server_public_key, nla_active) = if legacy {
            let stream = SessionStream::Plain(tcp_stream);
            let framed = ironrdp_blocking::Framed::new_with_leftover(stream, leftover_bytes);
            let upgraded = ironrdp_blocking::mark_as_upgraded(should_upgrade, &mut connector);
            let nla_active = connector.should_perform_credssp();
            (framed, upgraded, Vec::new(), nla_active)
        } else {
            let (tls_stream, server_public_key) = {
                let config = Arc::new(tls_client_config(opts.ignore_certificate)?);

                let server_name =
                    rustls::pki_types::ServerName::try_from(self.profile.host.clone())
                        .map_err(|e| format!("некорректное имя сервера: {e}"))?;

                let client = rustls::ClientConnection::new(config, server_name)
                    .map_err(|e| format!("ошибка создания TLS-соединения: {e}"))?;

                // PrefixedStream — ВНУТРИ TLS: leftover-байты, прочитанные
                // вместе с X.224-ответом, должны пройти через TLS-движок.
                let stream = PrefixedStream::new(leftover_bytes.to_vec(), tcp_stream);
                let mut tls_stream = rustls::StreamOwned::new(client, stream);

                // Завершаем рукопожатие до connect_finalize: для NLA нужен
                // сертификат сервера, а ошибки TLS должны быть видны сразу.
                tls_stream
                    .conn
                    .complete_io(&mut tls_stream.sock)
                    .map_err(|e| format!("ошибка TLS-рукопожатия с {addr}: {e}"))?;

                let server_public_key = if credssp {
                    extract_tls_server_public_key(tls_stream.conn.peer_certificates())?
                } else {
                    Vec::new()
                };
                (tls_stream, server_public_key)
            };

            let framed = ironrdp_blocking::Framed::new(SessionStream::Tls(Box::new(tls_stream)));
            let upgraded = ironrdp_blocking::mark_as_upgraded(should_upgrade, &mut connector);
            // После mark_as_upgraded состояние коннектора уже отражает
            // фактический выбор сервера: Credssp только при HYBRID/HYBRID_EX.
            let nla_active = connector.should_perform_credssp();
            (framed, upgraded, server_public_key, nla_active)
        };

        // 9. Завершаем процедуру подключения (NLA — через RdpNetworkClient).
        //    Для TLS/NLA перехватываем неожиданные PDU на этапах лицензирования
        //    и активации (Server Redirection, Set Error Info, AutoDetect вне
        //    message channel). Первоначальное перенаправление после NLA
        //    выполняем: GNOME Remote Desktop в режиме удалённого входа передаёт
        //    сеанс от системного демона гриттеру/сессии пользователя. Без NLA
        //    передача запрещена.
        self.peer_addr = Some(peer_addr);
        self.nla_active = nla_active;
        self.handover_count = 0;
        let outcome = finalize_connection(
            connector,
            &mut framed,
            &mut RdpNetworkClient {
                ignore_certificate: opts.ignore_certificate,
            },
            ironrdp_connector::ServerName::from(self.profile.host.clone()),
            server_public_key,
            !legacy,
            nla_active,
        )
        .map_err(|e| format!("ошибка завершения RDP-подключения: {e}"))?;
        let connection_result = match outcome {
            FinalizeOutcome::Connected(result) => *result,
            FinalizeOutcome::Redirect(pdu) => {
                // Старое соединение закрываем до открытия ноги передачи.
                drop(framed);
                self.follow_handover(*pdu)?;
                self.connected = true;
                return Ok(());
            }
        };
        let _ = upgraded;

        // 10. Фиксируем фактический протокол безопасности для индикатора:
        //     NLA только если коннектор реально прошёл CredSSP.
        self.security = if nla_active {
            RdpSecurity::Nla
        } else if legacy {
            RdpSecurity::Rc4
        } else {
            RdpSecurity::Tls
        };

        let desktop = connection_result.desktop_size;
        crate::logging::rdp_info(&format!(
            "RDP: подключено к {}:{}, безопасность {}, экран {}x{}",
            self.profile.host,
            self.profile.port,
            self.security.label(),
            desktop.width,
            desktop.height
        ));

        // 11. Сохраняем живой TLS-стрим, графический конвейер и строим
        //     активную стадию (просмотр): рамки сервера будут декодироваться
        //     в изображение методом run().
        self.framed = Some(framed);
        self.gfx = Some(gfx);
        self.peer_addr = Some(peer_addr);
        self.nla_active = nla_active;
        self.handover_count = 0;
        self.setup_active_stage(connection_result);
        self.connected = true;
        Ok(())
    }
}

impl RdpConnection {
    /// Переводит сокет в неблокирующий режим.
    ///
    /// Нужен циклу просмотра: пока сервер не прислал кадр, приложение должно
    /// успевать обрабатывать клавиатуру и мышь.
    pub fn set_nonblocking(&mut self, nonblocking: bool) -> Result<(), String> {
        let framed = self
            .framed
            .as_mut()
            .ok_or("RDP-сессия не инициализирована")?;
        let (stream, _) = framed.get_inner_mut();
        stream
            .set_nonblocking(nonblocking)
            .map_err(|e| format!("не удалось переключить сокет в неблокирующий режим: {e}"))
    }

    /// Размер текущего кадра (ширина, высота) в пикселях; `None`, если
    /// кадр ещё не получен.
    pub fn image_size(&self) -> Option<(u16, u16)> {
        self.image.as_ref().map(|i| (i.width(), i.height()))
    }

    /// Сырые пиксели текущего кадра в порядке RGBA32 (по одному байту на
    /// компонент, построчно сверху вниз). Пустой срез, если кадр не готов.
    pub fn image_pixels(&self) -> &[u8] {
        self.image.as_ref().map(|i| i.data()).unwrap_or(&[])
    }

    /// Просит сервер заново прислать содержимое всего рабочего стола.
    ///
    /// Некоторые RDP-серверы (в частности, xrdp и часть сборок Windows)
    /// после подключения не отправляют первый полный кадр, если клиент не
    /// поддержал Refresh Rect. Для пользователя это выглядит как чёрный
    /// экран при статусе «TLS 0 к/с». Запрос также используется для
    /// автоматического восстановления содержимого после reactivation.
    pub fn request_full_refresh(&mut self) -> Result<(), String> {
        use ironrdp_pdu::geometry::InclusiveRectangle;
        use ironrdp_pdu::rdp::headers::ShareDataPdu;
        use ironrdp_pdu::rdp::refresh_rectangle::RefreshRectanglePdu;

        let (width, height) = self.image_size().unwrap_or_else(|| {
            let (w, h) = effective_desktop_size(
                self.profile.rdp_options.width,
                self.profile.rdp_options.height,
            );
            (
                u16::try_from(w).unwrap_or(1024),
                u16::try_from(h).unwrap_or(768),
            )
        });
        if width == 0 || height == 0 {
            return Err("размер удалённого экрана ещё неизвестен".to_string());
        }
        let pdu = ShareDataPdu::RefreshRectangle(RefreshRectanglePdu {
            areas_to_refresh: vec![InclusiveRectangle {
                left: 0,
                top: 0,
                right: width.saturating_sub(1),
                bottom: height.saturating_sub(1),
            }],
        });
        let frame = {
            let stage = self
                .stage
                .as_ref()
                .ok_or("RDP-сессия не инициализирована")?;
            let mut output = ironrdp_pdu::WriteBuf::new();
            stage
                .encode_static(&mut output, pdu)
                .map_err(|e| format!("запрос перерисовки RDP: {e}"))?;
            output.into_inner()
        };
        if !queue_input(&mut self.outgoing, frame) {
            return Err("очередь ввода RDP переполнена".to_string());
        }
        self.flush_outgoing();
        Ok(())
    }

    /// Отправляет готовую fast-path рамку в сокет, зашифровав её при
    /// необходимости (Standard RDP Security: ввод тоже идёт в RC4-потоке).
    fn write_input_frame(&mut self, frame: Vec<u8>) {
        if frame.is_empty() {
            return;
        }

        let frame = match self.stage.as_ref() {
            Some(stage) => match stage.secure_outgoing_frame(frame) {
                Ok(frame) => frame,
                Err(e) => {
                    crate::logging::rdp_warn(&format!("не удалось зашифровать кадр ввода: {e}"));
                    return;
                }
            },
            None => frame,
        };

        if queue_input(&mut self.outgoing, frame) {
            self.input_sent_at = Some(Instant::now());
        } else {
            crate::logging::rdp_warn("очередь ввода RDP переполнена — буфер сброшен");
        }
        self.flush_outgoing();
    }

    /// Отправляет готовые сообщения статического канала (CLIPRDR).
    ///
    /// `ActiveStage::process_svc_processor_messages` уже накладывает
    /// security-конверт, поэтому кадр кладётся в очередь как есть — повторно
    /// через `write_input_frame` его пропускать нельзя (RC4 зашифровал бы
    /// его дважды).
    fn send_svc_messages(&mut self, messages: Vec<SvcMessage>) {
        if messages.is_empty() {
            return;
        }
        let Some(stage) = self.stage.as_ref() else {
            return;
        };
        let frame = match stage
            .process_svc_processor_messages(SvcProcessorMessages::<CliprdrClient>::new(messages))
        {
            Ok(frame) => frame,
            Err(e) => {
                crate::logging::rdp_warn(&format!("CLIPRDR: не удалось отправить сообщение: {e}"));
                return;
            }
        };
        if !queue_input(&mut self.outgoing, frame) {
            crate::logging::rdp_warn("очередь CLIPRDR переполнена — сообщение сброшено");
        }
        self.flush_outgoing();
    }

    /// Отправляет события указателя через `ActiveStage::process_fastpath_input`.
    ///
    /// Это единственный публичный путь, который не только кодирует ввод, но и
    /// рисует курсор в кадровом буфере: `DecodedImage::move_pointer` объявлен
    /// `pub(crate)` и напрямую недоступен. Пока мышь собирала кадр вручную,
    /// указатель в изображение не попадал вовсе — курсора в сессии не было
    /// видно, хотя клики уходили на сервер.
    fn send_pointer_events(
        &mut self,
        events: Vec<ironrdp_pdu::input::fast_path::FastPathInputEvent>,
    ) {
        if events.is_empty() {
            return;
        }
        let Self {
            stage,
            image,
            outgoing,
            input_sent_at,
            ..
        } = self;
        let (Some(stage), Some(image)) = (stage.as_mut(), image.as_mut()) else {
            return;
        };
        let outputs = match stage.process_fastpath_input(image, &events) {
            Ok(outputs) => outputs,
            Err(e) => {
                crate::logging::rdp_warn(&format!("не удалось отправить ввод указателя: {e}"));
                return;
            }
        };
        for out in outputs {
            match out {
                ironrdp_session::ActiveStageOutput::ResponseFrame(frame) => {
                    if queue_input(outgoing, frame) {
                        *input_sent_at = Some(Instant::now());
                    } else {
                        crate::logging::rdp_warn("очередь ввода RDP переполнена — буфер сброшен");
                    }
                }
                // Библиотека перерисовала курсор в новом месте кадра.
                ironrdp_session::ActiveStageOutput::GraphicsUpdate(_) => {
                    self.image_dirty = true;
                }
                _ => {}
            }
        }
        self.flush_outgoing();
    }

    /// Забирает признак «кадровый буфер изменился вне серверных кадров».
    ///
    /// Курсор при вводе мыши рисуется библиотекой прямо в кадровый буфер.
    /// Без этого флага обновление экрана происходило бы только при
    /// очередном кадре сервера: на простаивающем рабочем столе курсор
    /// замирал, и мышь казалась неуправляемой.
    pub fn take_image_dirty(&mut self) -> bool {
        std::mem::take(&mut self.image_dirty)
    }

    /// Дописывает накопленный ввод в сокет.
    ///
    /// Сокет неблокирующий: `WouldBlock` — не ошибка, а «попробуй позже»,
    /// поэтому остаток сохраняется и уходит на следующем шаге цикла.
    /// Раньше здесь стоял `let _ = framed.write_all(...)`, и кадры ввода
    /// молча терялись — мышь и клавиатура не доходили до сервера.
    fn flush_outgoing(&mut self) {
        let Self {
            framed, outgoing, ..
        } = self;
        let Some(framed) = framed.as_mut() else {
            return;
        };
        // Framed не реализует io::Write — пишем в нижележащий поток,
        // у которого Write есть и который учитывает частичную запись.
        let (stream, _) = framed.get_inner_mut();
        while !outgoing.is_empty() {
            match stream.write(outgoing) {
                Ok(0) => break,
                Ok(n) => {
                    outgoing.drain(..n);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    crate::logging::rdp_warn(&format!("не удалось отправить ввод RDP: {e}"));
                    outgoing.clear();
                    break;
                }
            }
        }
    }

    /// Отправить нажатие/отпускание клавиши (fast-path Keyboard-событие).
    /// `code` — сканкод клавиши; для раскладок, где сканкод определить не удалось,
    /// используется Unicode-событие.
    pub fn send_key(&mut self, key: RdpKey, pressed: bool) {
        use ironrdp_pdu::input::fast_path::{FastPathInput, FastPathInputEvent, KeyboardFlags};
        let mut flags = KeyboardFlags::empty();
        if !pressed {
            flags |= KeyboardFlags::RELEASE;
        }
        let event = match key {
            RdpKey::Scancode { code, extended } => {
                if extended {
                    flags |= KeyboardFlags::EXTENDED1;
                }
                FastPathInputEvent::KeyboardEvent(flags, code)
            }
            RdpKey::Char(c) => FastPathInputEvent::UnicodeKeyboardEvent(flags, c as u16),
        };
        let pdu = FastPathInput::single(event);
        self.write_input_frame(ironrdp_pdu::encode_vec(&pdu).unwrap_or_default());
    }

    /// Отправить движение/клик мыши (fast-path Mouse-событие).
    ///
    /// `buttons` — маска [`MOUSE_LEFT`]/[`MOUSE_RIGHT`]/[`MOUSE_MIDDLE`].
    /// При отпускании кнопки маска должна содержать отпускаемую кнопку, а
    /// `event` — быть [`MouseEvent::ButtonUp`]: RDP узнаёт отпускание по
    /// отсутствию флага DOWN у события с флагом кнопки.
    pub fn send_mouse(&mut self, x: u32, y: u32, buttons: u8, event: MouseEvent) {
        let flags = Self::mouse_flags(buttons, event);
        let pdu = ironrdp_pdu::input::MousePdu {
            flags,
            number_of_wheel_rotation_units: 0,
            x_position: x.clamp(0, u32::from(u16::MAX)) as u16,
            y_position: y.clamp(0, u32::from(u16::MAX)) as u16,
        };
        // Fast-path: 5-битный eventFlags заголовка выбирает только ТИП события,
        // а полные 16-битные pointerFlags лежат в теле TS_FP_INPUT_MOUSE_EVENT
        // (MS-RDPBCGR 2.2.8.1.2.2.3) — DOWN и все три кнопки выражаются.
        self.send_pointer_events(vec![
            ironrdp_pdu::input::fast_path::FastPathInputEvent::MouseEvent(pdu),
        ]);
    }

    /// Флаги fast-path mouse для маски кнопок и действия.
    ///
    /// Вынесено отдельно, чтобы проверять кодирование в unit-тестах без
    /// сетевого соединения.
    fn mouse_flags(buttons: u8, event: MouseEvent) -> ironrdp_pdu::input::mouse::PointerFlags {
        use ironrdp_pdu::input::mouse::PointerFlags;

        // MS-RDPBCGR 2.2.8.1.1.3.1.1.1: PTRFLAGS_MOVE означает «указатель
        // перемещён». Если флаг выставлен, сервер трактует событие как
        // перемещение и ИГНОРИРУЕТ нажатие/отпускание кнопки. Поэтому MOVE
        // ставится только для движения (в т.ч. drag — движение с зажатой
        // кнопкой), а для ButtonDown/ButtonUp его быть не должно.
        let mut flags = match event {
            MouseEvent::Move => PointerFlags::MOVE,
            MouseEvent::ButtonDown => PointerFlags::DOWN,
            MouseEvent::ButtonUp => PointerFlags::empty(),
        };
        if buttons & MOUSE_LEFT != 0 {
            flags |= PointerFlags::LEFT_BUTTON;
        }
        if buttons & MOUSE_RIGHT != 0 {
            flags |= PointerFlags::RIGHT_BUTTON;
        }
        if buttons & MOUSE_MIDDLE != 0 {
            flags |= PointerFlags::MIDDLE_BUTTON_OR_WHEEL;
        }
        flags
    }

    /// Отправить колесо мыши (fast-path Mouse-событие с вертикальным колесом).
    /// `delta` — щелчки колеса (положительные — вверх); один щелчок = 120 единиц.
    pub fn send_wheel(&mut self, x: u32, y: u32, delta: i32) {
        // WheelRotationMask — 9-битное число в дополнительном коде, диапазон
        // [-256, 255]. Знак и величину кодирует сам MousePdu::encode; вручную
        // выставлять WHEEL_NEGATIVE при положительной величине нельзя — сервер
        // прочитает такое как -136 вместо -120.
        let units = wheel_rotation_units(delta);
        let pdu = ironrdp_pdu::input::MousePdu {
            flags: ironrdp_pdu::input::mouse::PointerFlags::VERTICAL_WHEEL,
            number_of_wheel_rotation_units: units,
            x_position: x.clamp(0, u32::from(u16::MAX)) as u16,
            y_position: y.clamp(0, u32::from(u16::MAX)) as u16,
        };
        // Fast-path: 5-битный eventFlags заголовка выбирает только ТИП события,
        // а полные 16-битные pointerFlags лежат в теле TS_FP_INPUT_MOUSE_EVENT
        // (MS-RDPBCGR 2.2.8.1.2.2.3) — DOWN и все три кнопки выражаются.
        self.send_pointer_events(vec![
            ironrdp_pdu::input::fast_path::FastPathInputEvent::MouseEvent(pdu),
        ]);
    }

    /// Загрузить текст в удалённый буфер обмена (уходит на сервер RDP).
    ///
    /// Содержимое не логируется: CLIPRDR пишет только направление, формат и
    /// размер. Если канал ещё не получил Monitor Ready, текст сохраняется в
    /// клиенте и будет объявлен сразу после готовности канала.
    pub fn set_clipboard(&mut self, text: &str) {
        if !self.clipboard.enabled || !self.clipboard.to_remote {
            return;
        }
        let messages = match self.stage.as_mut() {
            Some(stage) => match stage.get_svc_processor_mut::<CliprdrClient>() {
                Some(client) => client.set_local_text(Some(text.to_string())),
                None => {
                    crate::logging::rdp_warn("CLIPRDR: канал не зарегистрирован в сессии");
                    return;
                }
            },
            None => return,
        };
        self.send_svc_messages(messages);
    }
}

/// Имя клиентского компьютера для RDPDR (показывается в проводнике Windows).
fn client_computer_name() -> String {
    for variable in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(value) = std::env::var(variable) {
            let value = value.trim();
            if !value.is_empty() {
                return value.chars().take(64).collect();
            }
        }
    }
    "remotix".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::profile::{RdpOptions, SshOptions, VncOptions};
    use crate::models::Protocol;
    use secrecy::SecretString;
    use std::time::Duration;

    /// Профиль для тестового RDP-сервера.
    fn test_profile() -> Profile {
        Profile {
            id: 0,
            name: "rdp-test".to_string(),
            protocol: Protocol::Rdp,
            host: "127.0.0.1".to_string(),
            port: 3389,
            username: Some("tester".to_string()),
            password: Some(SecretString::from("secret".to_string())),
            ssh_key_path: None,
            ssh_key_passphrase: None,
            root_password: None,
            group_id: None,
            bastion_profile_id: None,
            tags: vec![],
            icon: None,
            notes: None,
            mac_address: None,
            rdp_options: RdpOptions {
                width: 1024,
                height: 768,
                ..Default::default()
            },
            vnc_options: VncOptions::default(),
            ssh_options: SshOptions::default(),
            created_at: 0,
            updated_at: 0,
            last_connected_at: None,
        }
    }

    #[test]
    fn zero_resolution_uses_sensible_default() {
        assert_eq!(effective_desktop_size(0, 0), (1024, 768));
        assert_eq!(effective_desktop_size(1920, 1080), (1920, 1080));
        assert_eq!(effective_desktop_size(1280, 0), (1024, 768));
    }

    /// Флаг «кадровый буфер изменён вводом» по умолчанию снят и после
    /// чтения снова снят: кадр уходит в UI только после реального ввода.
    #[test]
    fn image_dirty_starts_clear_and_resets_after_take() {
        let mut conn = RdpConnection::new(test_profile());
        assert!(
            !conn.take_image_dirty(),
            "без ввода кадр не должен помечаться"
        );
        assert!(!conn.take_image_dirty(), "чтение должно снимать флаг");
    }

    /// Регрессионный тест «мыши» (симуляция сервера без сети).
    ///
    /// Проверяет полный путь курсора в конфигурации, которую использует
    /// `connect_with`: сервер прислал цветной указатель → он нарисован
    /// в кадровый буфер; клиент двигает мышь → курсор перерисован и stage
    /// вернул `GraphicsUpdate`, по которому UI забирает новые пиксели.
    ///
    /// Именно здесь сломались 1.9.1–1.9.2: при `pointer_software_rendering:
    /// false` библиотека отдавала `PointerBitmap` наружу (просмотрщик его
    /// не реализует), `DecodedImage::pointer` оставался `None`, и ввод мыши
    /// не рисовал ничего — на простаивающем рабочем столе курсор замирал.
    #[test]
    fn server_pointer_rendered_and_client_input_moves_cursor() {
        use ironrdp_graphics::image_processing::PixelFormat;
        use ironrdp_pdu::fast_path::{
            EncryptionFlags, FastPathHeader, FastPathUpdatePdu, Fragmentation, UpdateCode,
        };
        use ironrdp_pdu::input::fast_path::FastPathInputEvent;
        use ironrdp_pdu::pointer::{ColorPointerAttribute, Point16};
        use ironrdp_pdu::Action;
        use ironrdp_session::image::DecodedImage;
        use ironrdp_session::{ActiveStageBuilder, ActiveStageOutput};
        use ironrdp_svc::StaticChannelSet;

        // 8x8 указатель: xor-маска 24bpp (TS_COLORPOINTERATTRIBUTE — всегда
        // 24 бита на пиксель), and-маска — 1 бит на пиксель с выравниванием
        // строки до 16 бит: 8 пикселей = 2 байта на строку.
        const POINTER_SIZE: u16 = 8;
        let xor_mask = vec![0x7f_u8; usize::from(POINTER_SIZE) * usize::from(POINTER_SIZE) * 3];
        let and_mask = vec![0x00_u8; usize::from(POINTER_SIZE) * 2];
        let color = ColorPointerAttribute {
            cache_index: 0,
            hot_spot: Point16 { x: 0, y: 0 },
            width: POINTER_SIZE,
            height: POINTER_SIZE,
            xor_mask: &xor_mask,
            and_mask: &and_mask,
        };

        // Серверный fast-path кадр: заголовок + TS_FP_UPDATE(ColorPointer).
        let body = ironrdp_pdu::encode_vec(&color).expect("кодирование TS_COLORPOINTERATTRIBUTE");
        let update_pdu = FastPathUpdatePdu {
            fragmentation: Fragmentation::Single,
            update_code: UpdateCode::ColorPointer,
            compression_flags: None,
            compression_type: None,
            data: &body,
        };
        let update = ironrdp_pdu::encode_vec(&update_pdu).expect("кодирование TS_FP_UPDATE");
        let header = FastPathHeader::new(EncryptionFlags::empty(), update.len());
        let mut frame = ironrdp_pdu::encode_vec(&header).expect("кодирование заголовка fast-path");
        frame.extend_from_slice(&update);

        // Ввод мыши: перемещение в (50, 50).
        let mouse_move = || {
            vec![FastPathInputEvent::MouseEvent(
                ironrdp_pdu::input::MousePdu {
                    flags: ironrdp_pdu::input::mouse::PointerFlags::MOVE,
                    number_of_wheel_rotation_units: 0,
                    x_position: 50,
                    y_position: 50,
                },
            )]
        };
        let draws_graphics = |outputs: &[ironrdp_session::ActiveStageOutput]| {
            outputs
                .iter()
                .any(|out| matches!(out, ActiveStageOutput::GraphicsUpdate(_)))
        };

        let build_stage = |software: bool| {
            ActiveStageBuilder {
                static_channels: StaticChannelSet::new(),
                user_channel_id: 1001,
                io_channel_id: 1002,
                message_channel_id: None,
                share_id: 0,
                compression_type: None,
                enable_server_pointer: true,
                pointer_software_rendering: software,
                security: None,
            }
            .build()
        };

        // 1. Программный рендеринг (как в connect_with): указатель сервера
        //    нарисован в кадровый буфер.
        let mut image = DecodedImage::new(PixelFormat::BgrA32, 100, 100);
        let mut stage = build_stage(true);
        let outputs = stage
            .process(&mut image, Action::FastPath, &frame)
            .expect("обработка серверного кадра с указателем");
        assert!(
            draws_graphics(&outputs),
            "серверный указатель должен рисоваться в кадр при pointer_software_rendering = true"
        );

        // 2. Движение мыши перерисовывает курсор на новом месте.
        let outputs = stage
            .process_fastpath_input(&mut image, &mouse_move())
            .expect("обработка ввода мыши");
        assert!(
            draws_graphics(&outputs),
            "движение мыши должно перерисовывать курсор в кадровом буфере"
        );

        // 3. Аппаратный режим (так было до исправления): указатель в кадр
        //    НЕ попадает, ввод мыши не даёт GraphicsUpdate — режим бесполезен
        //    для просмотрщика без отрисовки PointerBitmap. Фиксирует причину,
        //    по которой connect_with включает программный рендеринг.
        let mut image = DecodedImage::new(PixelFormat::BgrA32, 100, 100);
        let mut stage = build_stage(false);
        let outputs = stage
            .process(&mut image, Action::FastPath, &frame)
            .expect("обработка серверного кадра (аппаратный режим)");
        assert!(
            !draws_graphics(&outputs),
            "в аппаратном режиме указатель не должен рисоваться в кадр"
        );
        let outputs = stage
            .process_fastpath_input(&mut image, &mouse_move())
            .expect("обработка ввода мыши (аппаратный режим)");
        assert!(
            !draws_graphics(&outputs),
            "в аппаратном режиме ввод мыши не рисует курсор — курсора не видно вовсе"
        );
    }

    #[test]
    fn blank_username_is_rejected_before_connecting() {
        let mut profile = test_profile();
        assert_eq!(profile_username(&profile), Some("tester"));

        profile.username = Some("  tester  ".to_string());
        assert_eq!(profile_username(&profile), Some("tester"));

        profile.username = None;
        assert_eq!(profile_username(&profile), None);

        profile.username = Some("   ".to_string());
        assert_eq!(profile_username(&profile), None, "пробелы — не логин");
    }

    #[test]
    fn rdp_identity_accepts_down_level_upn_and_separate_domain() {
        assert_eq!(
            normalize_rdp_identity("DOMAIN\\admin", "").expect("down-level"),
            ("admin".to_string(), Some("DOMAIN".to_string()))
        );
        assert_eq!(
            normalize_rdp_identity("domain\\admin", "DOMAIN").expect("совпадающий домен"),
            ("admin".to_string(), Some("domain".to_string()))
        );
        assert_eq!(
            normalize_rdp_identity("admin@corp.example", "").expect("UPN"),
            ("admin@corp.example".to_string(), None)
        );
        assert_eq!(
            normalize_rdp_identity("admin@corp.example", "CORP").expect("UPN важнее поля"),
            ("admin@corp.example".to_string(), None)
        );
        assert_eq!(
            normalize_rdp_identity(" admin ", " CORP ").expect("отдельный домен"),
            ("admin".to_string(), Some("CORP".to_string()))
        );
        assert_eq!(
            normalize_rdp_identity("admin", "").expect("локальный пользователь"),
            ("admin".to_string(), None)
        );
    }

    #[test]
    fn rdp_identity_rejects_conflicting_or_mixed_formats() {
        assert!(normalize_rdp_identity("", "").is_err());
        assert!(normalize_rdp_identity("\\admin", "").is_err());
        assert!(normalize_rdp_identity("DOMAIN\\", "").is_err());
        assert!(normalize_rdp_identity("DOMAIN\\admin", "OTHER").is_err());
        assert!(normalize_rdp_identity("DOMAIN\\admin@corp", "").is_err());
        assert!(normalize_rdp_identity("admin@", "").is_err());
        assert!(normalize_rdp_identity("@corp", "").is_err());
        assert!(normalize_rdp_identity("admin", "BAD\\DOMAIN").is_err());
        assert!(normalize_rdp_identity("admin", "BAD DOMAIN").is_err());
    }

    #[test]
    fn mouse_release_has_button_without_down_flag() {
        use ironrdp_pdu::input::mouse::PointerFlags;

        let press = RdpConnection::mouse_flags(MOUSE_LEFT, MouseEvent::ButtonDown);
        assert!(press.contains(PointerFlags::LEFT_BUTTON));
        assert!(press.contains(PointerFlags::DOWN));
        assert!(
            !press.contains(PointerFlags::MOVE),
            "нажатие кнопки — не перемещение"
        );

        let release = RdpConnection::mouse_flags(MOUSE_LEFT, MouseEvent::ButtonUp);
        assert!(release.contains(PointerFlags::LEFT_BUTTON));
        assert!(!release.contains(PointerFlags::DOWN));
        assert!(
            !release.contains(PointerFlags::MOVE),
            "отпускание кнопки — не перемещение"
        );

        // Перетаскивание: движение с зажатой кнопкой должно нести её флаг.
        let drag = RdpConnection::mouse_flags(MOUSE_LEFT, MouseEvent::Move);
        assert!(drag.contains(PointerFlags::LEFT_BUTTON));
        assert!(!drag.contains(PointerFlags::DOWN));
        assert!(drag.contains(PointerFlags::MOVE), "drag — это перемещение");
    }

    #[test]
    fn mouse_button_bits_are_rdp_order_not_gdk_order() {
        use ironrdp_pdu::input::mouse::PointerFlags;

        let middle = RdpConnection::mouse_flags(MOUSE_MIDDLE, MouseEvent::ButtonDown);
        assert!(middle.contains(PointerFlags::MIDDLE_BUTTON_OR_WHEEL));
        assert!(!middle.contains(PointerFlags::RIGHT_BUTTON));

        let right = RdpConnection::mouse_flags(MOUSE_RIGHT, MouseEvent::ButtonDown);
        assert!(right.contains(PointerFlags::RIGHT_BUTTON));
        assert!(!right.contains(PointerFlags::MIDDLE_BUTTON_OR_WHEEL));
    }

    #[test]
    fn legacy_security_requires_explicit_opt_in() {
        for nla in [true, false] {
            let modes = security_modes(nla, false);
            assert!(
                modes.iter().all(|(_, _, legacy)| !legacy),
                "RC4 не должен включаться без разрешения (NLA={nla})"
            );

            let modes = security_modes(nla, true);
            assert!(
                modes.contains(&(false, false, true)),
                "с разрешением должен быть режим Standard RDP Security"
            );
        }
    }

    #[test]
    fn security_transport_mismatch_is_reported_before_tls() {
        // Сервер выбрал протокол, который клиент не предлагал: без перевода
        // пользователь видит «client advertised …, but server selected …».
        let mismatch = "ошибка начала RDP-подключения: client advertised 1, \
                        but server selected 0"
            .to_string();
        let err = security_transport_error(false, mismatch.clone());
        assert!(err.contains("Standard RDP Security"), "{err}");
        assert!(err.contains("Разрешить незащищённый RDP"), "{err}");

        let err = security_transport_error(true, mismatch);
        assert!(err.contains("Enhanced RDP Security"), "{err}");

        // Обычные ошибки не подменяются.
        let plain = "ошибка начала RDP-подключения: не удалось подключиться".to_string();
        assert_eq!(security_transport_error(false, plain.clone()), plain);
    }

    /// Проверяет запрос полной перерисовки: именно он лечит «TLS 0 к/с»
    /// и чёрный экран у серверов, которые не шлют первый кадр сами.
    #[test]
    fn full_refresh_request_is_accepted_by_server() {
        if TcpStream::connect("127.0.0.1:3389").is_err() {
            eprintln!("RDP-сервер на 127.0.0.1:3389 недоступен — тест пропущен");
            return;
        }

        let mut conn = RdpConnection::new(test_profile());
        if let Err(e) = conn.connect() {
            panic!("подключение к RDP-серверу не удалось: {e}");
        }
        conn.set_nonblocking(true)
            .expect("неблокирующий режим сокета");
        conn.request_full_refresh()
            .expect("сервер должен принять Refresh Rect");

        // После запроса сессия обязана остаться рабочей и отдать кадр.
        let mut got_frame = false;
        for _ in 0..100 {
            match conn.run() {
                Ok(true) => {
                    got_frame = true;
                    break;
                }
                Ok(false) => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => panic!("сессия разорвалась после Refresh Rect: {e}"),
            }
        }
        assert!(got_frame, "кадр не получен после Refresh Rect");
    }

    /// Проверяет подключение к RDP-серверу и получение кадра рабочего стола.
    ///
    /// Требует запущенного RDP-сервера на `127.0.0.1:3389` (в CI это
    /// контейнер с `xrdp`). Если сервера нет — тест пропускается.
    #[test]
    fn connects_and_receives_frame() {
        if TcpStream::connect("127.0.0.1:3389").is_err() {
            eprintln!("RDP-сервер на 127.0.0.1:3389 недоступен — тест пропущен");
            return;
        }

        let mut conn = RdpConnection::new(test_profile());
        if let Err(e) = conn.connect() {
            panic!("подключение к RDP-серверу не удалось: {e}");
        }
        // Неблокирующий режим: иначе ожидание кадра блокировало бы тест.
        conn.set_nonblocking(true)
            .expect("неблокирующий режим сокета");

        // Ждём первый кадр рабочего стола.
        let mut got_frame = false;
        for _ in 0..100 {
            match conn.run() {
                Ok(true) => {
                    got_frame = true;
                    break;
                }
                Ok(false) => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => panic!("ошибка обработки кадра: {e}"),
            }
        }

        let size = conn
            .image_size()
            .expect("размер кадра должен быть известен");
        assert!(
            size.0 > 0 && size.1 > 0,
            "некорректный размер кадра: {size:?}"
        );
        assert!(!conn.image_pixels().is_empty(), "кадр пустой");
        assert!(got_frame, "кадр не получен");

        // Обратное направление: проверяем, что fast-path ввод мыши
        // не разрывает сессию.
        conn.send_mouse(10, 10, 0, MouseEvent::Move);
        conn.send_mouse(10, 10, MOUSE_LEFT, MouseEvent::ButtonDown);
        conn.send_mouse(10, 10, MOUSE_LEFT, MouseEvent::ButtonUp);
        // Ввод мыши обязан перерисовать курсор в кадровом буфере: сервер
        // прислал указатель (программный рендеринг), поэтому движение
        // помечает буфер «грязным» даже без ответных кадров сервера.
        // Раньше курсор появлялся только вместе с очередным кадром сервера
        // и на простаивающем рабочем столе мышь выглядела неуправляемой.
        assert!(
            conn.take_image_dirty(),
            "ввод мыши должен пометить кадровый буфер как изменённый (курсор перерисован)"
        );
        assert!(!conn.take_image_dirty(), "флаг должен сбрасываться чтением");
        for _ in 0..20 {
            match conn.run() {
                Ok(_) => std::thread::sleep(Duration::from_millis(50)),
                Err(e) => panic!("сессия разорвана после отправки ввода: {e}"),
            }
        }
    }

    /// Проверяет Standard RDP Security (RC4) и license exchange без
    /// сертификата в `SERVER_LICENSE_REQUEST` — путь xrdp с
    /// `security_layer=rdp`.
    ///
    /// Запускать вручную против такого сервера:
    /// `cargo test connects_with_standard_rdp_security -- --ignored`.
    #[test]
    #[ignore = "требует xrdp с security_layer=rdp на 127.0.0.1:3389"]
    fn connects_with_standard_rdp_security() {
        if TcpStream::connect("127.0.0.1:3389").is_err() {
            eprintln!("RDP-сервер на 127.0.0.1:3389 недоступен — тест пропущен");
            return;
        }

        let mut conn = RdpConnection::new(test_profile());
        conn.connect_with(false, false, true)
            .expect("подключение через Standard RDP Security");
        conn.set_nonblocking(true)
            .expect("неблокирующий режим сокета");

        let mut got_frame = false;
        for _ in 0..100 {
            match conn.run() {
                Ok(true) => {
                    got_frame = true;
                    break;
                }
                Ok(false) => std::thread::sleep(Duration::from_millis(100)),
                Err(e) => panic!("ошибка обработки кадра: {e}"),
            }
        }

        assert!(got_frame, "кадр не получен через Standard RDP Security");
        let size = conn
            .image_size()
            .expect("размер кадра должен быть известен");
        assert!(
            size.0 > 0 && size.1 > 0,
            "некорректный размер кадра: {size:?}"
        );
    }

    #[test]
    fn plain_move_has_no_button_flags() {
        use ironrdp_pdu::input::mouse::PointerFlags;
        let mv = RdpConnection::mouse_flags(0, MouseEvent::Move);
        assert!(mv.contains(PointerFlags::MOVE));
        assert!(!mv.contains(PointerFlags::DOWN));
        assert!(!mv.contains(PointerFlags::LEFT_BUTTON));
        assert!(!mv.contains(PointerFlags::RIGHT_BUTTON));
        assert!(!mv.contains(PointerFlags::MIDDLE_BUTTON_OR_WHEEL));
    }

    #[test]
    fn button_events_never_carry_move_flag() {
        use ironrdp_pdu::input::mouse::PointerFlags;
        for (bit, flag) in [
            (MOUSE_LEFT, PointerFlags::LEFT_BUTTON),
            (MOUSE_RIGHT, PointerFlags::RIGHT_BUTTON),
            (MOUSE_MIDDLE, PointerFlags::MIDDLE_BUTTON_OR_WHEEL),
        ] {
            let down = RdpConnection::mouse_flags(bit, MouseEvent::ButtonDown);
            assert!(down.contains(flag));
            assert!(down.contains(PointerFlags::DOWN));
            assert!(
                !down.contains(PointerFlags::MOVE),
                "клик с MOVE сервер игнорирует"
            );

            let up = RdpConnection::mouse_flags(bit, MouseEvent::ButtonUp);
            assert!(up.contains(flag));
            assert!(!up.contains(PointerFlags::DOWN));
            assert!(!up.contains(PointerFlags::MOVE));
        }
    }

    #[test]
    fn credssp_required_with_nla_points_to_credentials_not_rc4() {
        let errors = vec![
            "ошибка завершения RDP-подключения: Соединение разорвано другой стороной (os error 104)"
                .to_string(),
            "ошибка начала RDP-подключения: negotiation failure: server requires Enhanced RDP Security with CredSSP"
                .to_string(),
        ];
        let msg = connection_error_message("host:3389", None, &errors, false, true);
        assert!(msg.contains("требует NLA"), "должно сказать про NLA: {msg}");
        assert!(
            msg.contains("логин/пароль"),
            "должно указать на учётные данные: {msg}"
        );
        assert!(
            msg.contains("os error 104"),
            "нужна настоящая причина отказа NLA: {msg}"
        );
        assert!(
            !msg.contains("RC4"),
            "подсказка про RC4 здесь вредна: {msg}"
        );
        assert!(
            !msg.contains("Проверьте порт"),
            "порт в порядке — сервер требует NLA: {msg}"
        );
    }

    #[test]
    fn credssp_required_without_nla_suggests_enabling_it() {
        let errors = vec![
            "negotiation failure: server requires Enhanced RDP Security with CredSSP".to_string(),
        ];
        let msg = connection_error_message("host:3389", None, &errors, false, false);
        assert!(
            msg.contains("Включите NLA"),
            "NLA выключен — предложить включить: {msg}"
        );
        assert!(!msg.contains("RC4"), "подсказка про RC4 неуместна: {msg}");
    }

    #[test]
    fn standard_security_error_suggests_rc4_when_not_allowed() {
        let errors =
            vec!["negotiation failure: server only supports Standard RDP Security".to_string()];
        let msg = connection_error_message("host:3389", None, &errors, false, true);
        assert!(
            msg.contains("RC4"),
            "для Standard RDP Security нужна подсказка про RC4: {msg}"
        );
        assert!(!msg.contains("требует NLA"), "это не случай NLA: {msg}");
    }

    #[test]
    fn standard_security_with_legacy_allowed_gives_server_hints() {
        let errors = vec!["server only supports Standard RDP Security".to_string()];
        let msg = connection_error_message("host:3389", None, &errors, true, true);
        assert!(
            msg.contains("security_layer=rdp"),
            "нужны подсказки по настройке сервера: {msg}"
        );
    }

    #[test]
    fn wrong_port_banner_is_reported_first() {
        let errors = vec!["не удалось подключиться".to_string()];
        let msg =
            connection_error_message("host:22", Some("SSH-2.0-OpenSSH_8.0"), &errors, false, true);
        assert!(
            msg.contains("не RDP-сервер"),
            "баннер чужого протокола — в начало: {msg}"
        );
        assert!(msg.contains("SSH-2.0-OpenSSH_8.0"));
    }

    #[test]
    fn duplicate_mode_errors_are_joined_once() {
        let e = "Соединение разорвано другой стороной (os error 104)".to_string();
        let msg = connection_error_message("host:3389", None, &[e.clone(), e], false, true);
        assert_eq!(
            msg.matches("os error 104").count(),
            1,
            "одинаковые ошибки — один раз: {msg}"
        );
    }

    #[test]
    fn input_queue_accumulates_and_overflows_safely() {
        let mut q = Vec::new();
        assert!(queue_input(&mut q, vec![1, 2, 3]));
        assert!(queue_input(&mut q, vec![4]));
        assert_eq!(q, vec![1, 2, 3, 4]);
        assert!(
            queue_input(&mut q, Vec::new()),
            "пустой кадр не меняет очередь"
        );
        assert_eq!(q.len(), 4);
        assert!(!queue_input(&mut q, vec![0u8; MAX_PENDING_INPUT + 1]));
        assert!(q.is_empty(), "после переполнения буфер сброшен");
    }

    #[test]
    fn input_queue_accepts_exact_limit() {
        let mut q = vec![0u8; 10];
        assert!(queue_input(&mut q, vec![0u8; MAX_PENDING_INPUT - 10]));
        assert_eq!(q.len(), MAX_PENDING_INPUT);
    }

    /// Разбирает fast-path кадр до списка событий ввода.
    fn decode_fast_path_events(
        frame: &[u8],
    ) -> Vec<ironrdp_pdu::input::fast_path::FastPathInputEvent> {
        use ironrdp_pdu::input::fast_path::FastPathInput;

        let input = ironrdp_pdu::decode::<FastPathInput>(frame).expect("не FastPathInput");
        input.input_events().to_vec()
    }

    /// Соединение, готовое к отправке ввода: есть stage и кадровый буфер
    /// (иначе `send_pointer_events` молча не делает ничего), но сокета нет —
    /// `flush_outgoing` не трогает очередь, и кадры остаются в `outgoing`.
    fn input_ready_connection() -> RdpConnection {
        use ironrdp_graphics::image_processing::PixelFormat;
        use ironrdp_session::image::DecodedImage;
        use ironrdp_session::ActiveStageBuilder;
        use ironrdp_svc::StaticChannelSet;

        let mut conn = RdpConnection::new(test_profile());
        conn.image = Some(DecodedImage::new(PixelFormat::BgrA32, 1024, 768));
        conn.stage = Some(
            ActiveStageBuilder {
                static_channels: StaticChannelSet::new(),
                user_channel_id: 1001,
                io_channel_id: 1002,
                message_channel_id: None,
                share_id: 0,
                compression_type: None,
                enable_server_pointer: true,
                pointer_software_rendering: true,
                security: None,
            }
            .build(),
        );
        conn
    }

    /// Кадр мыши — fast-path: событие Mouse с полными 16-битными
    /// pointerFlags, без обёртки Share Control/Share Data.
    #[test]
    fn mouse_frame_is_fast_path_with_full_pointer_flags() {
        use ironrdp_pdu::input::fast_path::FastPathInputEvent;
        use ironrdp_pdu::input::mouse::PointerFlags;

        let mut conn = input_ready_connection();
        conn.send_mouse(0x1234, 0x0abc, MOUSE_LEFT, MouseEvent::ButtonDown);
        // Заголовок FastPathInput: action=00, numEvents=1 → 0x04; за ним
        // длина данных, затем eventHeader события Mouse (код 1 в битах 5..8).
        assert_eq!(conn.outgoing[0], 0x04, "заголовок FastPathInput");
        assert_eq!(conn.outgoing[2], 0x20, "eventHeader: Mouse, flags=0");

        let events = decode_fast_path_events(&conn.outgoing);
        assert_eq!(events.len(), 1);
        match &events[0] {
            FastPathInputEvent::MouseEvent(m) => {
                assert_eq!((m.x_position, m.y_position), (0x1234, 0x0abc));
                assert_eq!(m.flags, PointerFlags::LEFT_BUTTON | PointerFlags::DOWN);
                assert_eq!(m.number_of_wheel_rotation_units, 0);
            }
            other => panic!("ожидалось событие мыши, получено {other:?}"),
        }
    }

    #[test]
    fn mouse_frame_encodes_wheel_rotation() {
        use ironrdp_pdu::input::fast_path::FastPathInputEvent;
        use ironrdp_pdu::input::mouse::PointerFlags;

        for delta in [120i16, -120i16] {
            let pdu = ironrdp_pdu::input::MousePdu {
                flags: PointerFlags::VERTICAL_WHEEL,
                number_of_wheel_rotation_units: delta,
                x_position: 1,
                y_position: 2,
            };
            let input = ironrdp_pdu::input::fast_path::FastPathInput::single(
                FastPathInputEvent::MouseEvent(pdu),
            );
            let frame = ironrdp_pdu::encode_vec(&input).expect("fast-path кадр");
            let events = decode_fast_path_events(&frame);
            match &events[0] {
                FastPathInputEvent::MouseEvent(m) => {
                    assert!(
                        m.flags.contains(PointerFlags::VERTICAL_WHEEL),
                        "потерян флаг колеса для {delta}"
                    );
                    assert_eq!(
                        m.number_of_wheel_rotation_units, delta,
                        "вращение {delta} не пережило кодирование"
                    );
                    assert_eq!(
                        m.flags.contains(PointerFlags::WHEEL_NEGATIVE),
                        delta < 0,
                        "знак колеса для {delta}"
                    );
                }
                other => panic!("ожидалось событие мыши, получено {other:?}"),
            }
        }
    }

    /// В fast-path вводе нет MCS/Share Control Header: первый байт — заголовок
    /// FastPathInput (action=00, numEvents=1), третий — eventHeader события
    /// Mouse (код 1 в битах 5..8, eventFlags в младших 5 битах = 0).
    #[test]
    fn mouse_frame_has_no_share_control_header() {
        let mut conn = input_ready_connection();
        conn.send_mouse(640, 480, 0, MouseEvent::Move);
        assert_eq!(
            conn.outgoing[0], 0x04,
            "FastPathInput: action=00, 1 событие"
        );
        assert_eq!(conn.outgoing[2], 0x20, "eventHeader: Mouse, flags=0");
        assert_ne!(conn.outgoing[0], 0x03, "не TPKT/MCS");
    }

    #[test]
    fn send_wheel_round_trips_negative_rotation() {
        use ironrdp_pdu::input::fast_path::FastPathInputEvent;
        use ironrdp_pdu::input::mouse::PointerFlags;

        for notches in [1, -1] {
            let mut conn = input_ready_connection();
            conn.send_wheel(10, 20, notches);
            let events = decode_fast_path_events(&conn.outgoing);
            match &events[0] {
                FastPathInputEvent::MouseEvent(m) => {
                    assert_eq!(
                        m.number_of_wheel_rotation_units,
                        i16::try_from(notches * 120).expect("щелчки влезают в i16"),
                        "вращение для {notches} щелчка(ов)"
                    );
                    assert_eq!(
                        m.flags.contains(PointerFlags::WHEEL_NEGATIVE),
                        notches < 0,
                        "знак колеса для {notches}"
                    );
                    assert_eq!((m.x_position, m.y_position), (10, 20));
                }
                other => panic!("ожидалось событие мыши, получено {other:?}"),
            }
        }
    }

    #[test]
    fn extracts_server_public_key_from_tls_certificate() {
        use x509_cert::der::Decode as _;

        let der = include_bytes!("../../tests/fixtures/rsa2048-crt.der");
        let cert = x509_cert::Certificate::from_der(&der[..]).expect("сертификат");
        let expected = cert
            .tbs_certificate
            .subject_public_key_info
            .subject_public_key
            .as_bytes()
            .expect("BIT STRING")
            .to_vec();

        let cert_der = rustls::pki_types::CertificateDer::from(der.to_vec());
        let chain = [cert_der];
        let key = extract_tls_server_public_key(Some(&chain)).expect("ключ сервера");
        assert!(!key.is_empty());
        assert_eq!(key, expected);
        assert_eq!(key[0], 0x30, "ожидался DER PKCS#1 RSAPublicKey");
    }

    #[test]
    fn missing_tls_certificate_is_reported() {
        let err = extract_tls_server_public_key(None).expect_err("без цепочки — ошибка");
        assert!(err.contains("сертификат"), "{err}");
    }

    #[test]
    fn pem_certificates_extract_all_complete_blocks() {
        let pem = "\
            служебный текст\n\
            -----BEGIN CERTIFICATE-----\n\
            dGVzdA==\n\
            -----END CERTIFICATE-----\n\
            -----BEGIN CERTIFICATE-----\n\
            AAEC\n\
            -----END CERTIFICATE-----\n";
        let certs = pem_certificates(pem);
        assert_eq!(certs.len(), 2);
        assert_eq!(certs[0].as_ref(), b"test");
        assert_eq!(certs[1].as_ref(), [0, 1, 2]);
    }

    #[test]
    fn tls_config_can_be_explicitly_insecure() {
        assert!(tls_client_config(true).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn tls_config_defaults_to_system_roots() {
        if load_system_roots().is_empty() {
            eprintln!("системные корневые сертификаты недоступны — проверка пропущена");
            return;
        }
        assert!(tls_client_config(false).is_ok());
    }

    #[test]
    fn auto_detect_responder_handles_connect_time_requests_only() {
        use ironrdp_pdu::rdp::autodetect::{
            AutoDetectResponse as OldResponse, BW_RESULTS_CONNECT_TIME,
        };
        use ironrdp_pdu_new::rdp::autodetect::{
            AutoDetectRequest as NewRequest, BW_START_CONNECT_TIME, BW_START_RELIABLE_UDP,
            BW_STOP_CONNECT_TIME, BW_STOP_RELIABLE_UDP, RTT_REQUEST_CONNECT_TIME,
        };

        let start = Instant::now();
        let mut responder = AutoDetectResponder::default();

        let rtt = responder
            .answer(
                NewRequest::RttRequest {
                    sequence_number: 42,
                    request_type: RTT_REQUEST_CONNECT_TIME,
                },
                start,
            )
            .expect("RTT-запрос должен получить ответ");
        assert_eq!(
            rtt.response,
            OldResponse::RttResponse {
                sequence_number: 42
            }
        );

        assert!(responder
            .answer(
                NewRequest::BandwidthMeasureStart {
                    sequence_number: 1,
                    request_type: BW_START_RELIABLE_UDP,
                },
                start,
            )
            .is_none());
        assert!(responder
            .answer(
                NewRequest::BandwidthMeasurePayload {
                    sequence_number: 1,
                    payload: vec![0; 120],
                },
                start,
            )
            .is_none());
        assert!(responder
            .answer(
                NewRequest::BandwidthMeasureStop {
                    sequence_number: 1,
                    request_type: BW_STOP_RELIABLE_UDP,
                    payload: None,
                },
                start,
            )
            .is_none());

        assert!(responder
            .answer(
                NewRequest::BandwidthMeasureStart {
                    sequence_number: 7,
                    request_type: BW_START_CONNECT_TIME,
                },
                start,
            )
            .is_none());
        assert!(responder
            .answer(
                NewRequest::BandwidthMeasurePayload {
                    sequence_number: 7,
                    payload: vec![0; 100],
                },
                start + Duration::from_millis(5),
            )
            .is_none());
        assert!(responder
            .answer(
                NewRequest::BandwidthMeasurePayload {
                    sequence_number: 7,
                    payload: vec![0; 50],
                },
                start + Duration::from_millis(10),
            )
            .is_none());
        let stop = responder
            .answer(
                NewRequest::BandwidthMeasureStop {
                    sequence_number: 7,
                    request_type: BW_STOP_CONNECT_TIME,
                    payload: None,
                },
                start + Duration::from_millis(25),
            )
            .expect("Stop connect-time должен получить результаты");
        assert_eq!(
            stop.response,
            OldResponse::BandwidthMeasureResults {
                sequence_number: 7,
                response_type: BW_RESULTS_CONNECT_TIME,
                time_delta_ms: 25,
                byte_count: 166,
            }
        );

        let repeated = responder
            .answer(
                NewRequest::BandwidthMeasureStop {
                    sequence_number: 8,
                    request_type: BW_STOP_CONNECT_TIME,
                    payload: None,
                },
                start + Duration::from_millis(30),
            )
            .expect("повторный Stop получает безопасный нулевой результат");
        assert_eq!(
            repeated.response,
            OldResponse::BandwidthMeasureResults {
                sequence_number: 8,
                response_type: BW_RESULTS_CONNECT_TIME,
                time_delta_ms: 1,
                byte_count: 0,
            }
        );
    }

    #[test]
    fn pinned_verifier_accepts_only_the_redirection_certificate() {
        use rustls::client::danger::ServerCertVerifier as _;
        use rustls::pki_types::{CertificateDer, ServerName, UnixTime};

        let der = include_bytes!("../../tests/fixtures/rsa2048-crt.der").to_vec();
        let cert = CertificateDer::from(der.clone());
        let verifier = PinnedCertificateVerifier {
            sha256: redirect::certificate_sha256(&der),
            supported: rustls::crypto::ring::default_provider().signature_verification_algorithms,
        };
        let name = ServerName::try_from("example.test").expect("DNS-имя");
        let now = UnixTime::since_unix_epoch(Duration::from_secs(0));

        assert!(
            verifier
                .verify_server_cert(&cert, &[], &name, &[], now)
                .is_ok(),
            "закреплённый сертификат должен приниматься"
        );
        let error = verifier
            .verify_server_cert(
                &CertificateDer::from(vec![0xDE, 0xAD, 0xBE, 0xEF]),
                &[],
                &name,
                &[],
                now,
            )
            .expect_err("другой сертификат должен отвергаться");
        assert!(
            matches!(
                error,
                rustls::Error::InvalidCertificate(
                    rustls::CertificateError::ApplicationVerificationFailure
                )
            ),
            "ожидалась ошибка закрепления, получено {error:?}"
        );
        assert!(
            !verifier.supported_verify_schemes().is_empty(),
            "должны поддерживаться схемы подписи TLS"
        );
        let _ = pinned_tls_client_config(redirect::certificate_sha256(&der));
    }

    #[test]
    fn connection_closed_errors_are_classified() {
        assert!(is_connection_closed(&io::Error::from(
            io::ErrorKind::UnexpectedEof
        )));
        assert!(is_connection_closed(&io::Error::from(
            io::ErrorKind::ConnectionReset
        )));
        assert!(is_connection_closed(&io::Error::new(
            io::ErrorKind::InvalidData,
            "not enough bytes"
        )));
        assert!(!is_connection_closed(&io::Error::new(
            io::ErrorKind::InvalidData,
            "bad pdu"
        )));
    }

    #[test]
    fn debug_location_is_stripped_from_error() {
        assert_eq!(
            clean_error_part("[write all @ /build/connector.rs:162] custom error"),
            "запись в RDP-соединение"
        );
        assert_eq!(
            clean_error_part("[CredSSP @ /build/connector.rs:90] CredSSP"),
            "NLA (CredSSP)"
        );
        assert_eq!(
            clean_error_part("[read frame by hint @ /build/framed.rs:42] custom error"),
            "чтение ответа RDP-сервера"
        );
        assert_eq!(
            clean_error_part("not enough bytes"),
            "сервер закрыл соединение до ответа"
        );
    }

    #[test]
    fn nla_cause_is_printed_once() {
        let cause = "ошибка завершения RDP-подключения: запись в RDP-соединение: \
                     Соединение разорвано другой стороной (os error 104)"
            .to_string();
        let errors = vec![
            cause.clone(),
            cause,
            "ошибка начала RDP-подключения: negotiation failure: server requires \
             Enhanced RDP Security with CredSSP"
                .to_string(),
        ];
        let msg = connection_error_message("host:3389", None, &errors, false, true);
        assert_eq!(msg.matches("os error 104").count(), 1, "{msg}");
        assert_eq!(msg.matches("Причина:").count(), 1, "{msg}");
        assert_eq!(msg.matches("требует NLA").count(), 1, "{msg}");
    }

    #[test]
    fn tls_certificate_error_explains_explicit_profile_switch() {
        let error = "ошибка TLS-рукопожатия с host:3389: invalid peer certificate: \
                     Other(OtherError(CaUsedAsEndEntity))"
            .to_string();
        let msg = connection_error_message("host:3389", None, &[error], false, true);
        assert!(
            msg.contains("Не проверять сертификат RDP"),
            "должна быть явная подсказка про настройку: {msg}"
        );
        assert!(
            msg.contains("не отключается автоматически"),
            "нельзя обещать молчаливое отключение проверки: {msg}"
        );
        assert!(!msg.contains("Проверьте адрес, порт"), "{msg}");
    }

    #[test]
    fn connection_refused_hint_is_printed_once() {
        let error =
            "не удалось подключиться к host:3389: В соединении отказано (os error 111)".to_string();
        let msg = connection_error_message("host:3389", None, &[error.clone(), error], false, true);
        assert_eq!(msg.matches("os error 111").count(), 1, "{msg}");
        assert_eq!(
            msg.matches("Проверьте адрес, порт").count(),
            1,
            "подсказка про порт не должна дублироваться: {msg}"
        );
    }

    #[test]
    fn kdc_http_request_puts_token_in_body() {
        let data = b"\x01\x02\x03";
        let request = build_kdc_http_request("dc.example.com", 443, "/KdcProxy", data);
        let text = String::from_utf8_lossy(&request);
        assert!(
            text.starts_with("POST /KdcProxy HTTP/1.1\r\n"),
            "неверный request-target: {text}"
        );
        assert!(
            text.contains("Content-Length: 3\r\n"),
            "нет длины тела: {text}"
        );
        assert!(
            !text.contains("Authorization:"),
            "KDC-прокси не использует Negotiate: {text}"
        );
        assert!(
            request.ends_with(&data[..]),
            "KDC-сообщение должно быть в теле запроса"
        );
    }

    #[test]
    fn kdc_http_response_parses_body_and_status() {
        let ok = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n\x01\x02\x03";
        assert_eq!(
            parse_kdc_http_response(ok).expect("ответ 200"),
            vec![1, 2, 3]
        );

        let short = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nabc";
        assert_eq!(
            parse_kdc_http_response(short).expect("Content-Length"),
            b"ab".to_vec()
        );

        let unauthorized = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
        let err = parse_kdc_http_response(unauthorized).expect_err("401 — ошибка");
        assert!(err.contains("401"), "{err}");
    }

    #[test]
    fn wheel_notch_is_120_rotation_units() {
        assert_eq!(wheel_rotation_units(1), 120);
        assert_eq!(wheel_rotation_units(-1), -120);
        assert_eq!(wheel_rotation_units(0), 0);
    }

    #[test]
    fn wheel_units_fit_nine_bit_field() {
        for n in [-100, -3, -2, 2, 3, 100] {
            let u = wheel_rotation_units(n);
            assert!((-256..=255).contains(&u), "не влезает в 9 бит: {u}");
        }
    }

    #[derive(Debug)]
    struct EmptyLicenseCache;

    impl ironrdp_connector::LicenseCache for EmptyLicenseCache {
        fn get_license(
            &self,
            _: ironrdp_pdu::rdp::server_license::LicenseInformation,
        ) -> ironrdp_connector::ConnectorResult<Option<Vec<u8>>> {
            Ok(None)
        }

        fn store_license(
            &self,
            _: ironrdp_pdu::rdp::server_license::LicenseInformation,
        ) -> ironrdp_connector::ConnectorResult<()> {
            Ok(())
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum AutoDetectPhase {
        ConnectTime,
        Licensing,
        Capabilities,
        Finalization,
    }

    fn connector_config_for_tests() -> ironrdp_connector::Config {
        RdpConnection::new(test_profile()).build_connector_config(
            ironrdp_connector::Credentials::UsernamePassword {
                username: "tester".to_string(),
                password: "secret".to_string(),
            },
            None,
            false,
            false,
            true,
            false,
        )
    }

    fn connector_in_phase(phase: AutoDetectPhase) -> ironrdp_connector::ClientConnector {
        use ironrdp_connector::connection_activation::ConnectionActivationSequence;
        use ironrdp_connector::{ClientConnector, ClientConnectorState};

        let config = connector_config_for_tests();
        let mut connector = ClientConnector::new(config.clone(), "127.0.0.1:3389".parse().unwrap());
        connector.message_channel_id = Some(1002);
        connector.state = match phase {
            AutoDetectPhase::ConnectTime => ClientConnectorState::ConnectTimeAutoDetection {
                io_channel_id: 1003,
                user_channel_id: 1004,
            },
            AutoDetectPhase::Licensing => ClientConnectorState::LicensingExchange {
                io_channel_id: 1003,
                user_channel_id: 1004,
                license_exchange: ironrdp_connector::LicenseExchangeSequence::new(
                    1003,
                    "tester".to_string(),
                    None,
                    [0; 4],
                    Arc::new(EmptyLicenseCache),
                ),
            },
            AutoDetectPhase::Capabilities => ClientConnectorState::CapabilitiesExchange {
                connection_activation: ConnectionActivationSequence::new(config, 1003, 1004),
            },
            AutoDetectPhase::Finalization => ClientConnectorState::ConnectionFinalization {
                connection_activation: ConnectionActivationSequence::new(config, 1003, 1004),
            },
        };
        connector
    }

    fn assert_connector_phase(
        connector: &ironrdp_connector::ClientConnector,
        phase: AutoDetectPhase,
    ) {
        use ironrdp_connector::ClientConnectorState;
        match phase {
            AutoDetectPhase::ConnectTime => assert!(matches!(
                connector.state,
                ClientConnectorState::ConnectTimeAutoDetection {
                    io_channel_id: 1003,
                    user_channel_id: 1004,
                }
            )),
            AutoDetectPhase::Licensing => assert!(matches!(
                connector.state,
                ClientConnectorState::LicensingExchange {
                    io_channel_id: 1003,
                    user_channel_id: 1004,
                    ..
                }
            )),
            AutoDetectPhase::Capabilities => assert!(matches!(
                connector.state,
                ClientConnectorState::CapabilitiesExchange { .. }
            )),
            AutoDetectPhase::Finalization => assert!(matches!(
                connector.state,
                ClientConnectorState::ConnectionFinalization { .. }
            )),
        }
    }

    fn message_channel_frame(channel_id: u16, user_data: Vec<u8>) -> Vec<u8> {
        use ironrdp_pdu::mcs::{McsMessage, SendDataIndication};
        use ironrdp_pdu::x224::X224;
        ironrdp_pdu::encode_vec(&X224(McsMessage::SendDataIndication(SendDataIndication {
            initiator_id: 1002,
            channel_id,
            user_data: std::borrow::Cow::Owned(user_data),
        })))
        .expect("encode MCS Send Data Indication")
    }

    fn auto_detect_frame(
        channel_id: u16,
        request: ironrdp_pdu::rdp::autodetect::AutoDetectRequest,
    ) -> Vec<u8> {
        let pdu = ironrdp_pdu::rdp::autodetect::AutoDetectReqPdu::new(request);
        let user_data = ironrdp_pdu::encode_vec(&pdu).expect("encode AutoDetect request");
        message_channel_frame(channel_id, user_data)
    }

    fn auto_detect_response(
        frame: &[u8],
    ) -> (u16, ironrdp_pdu::rdp::autodetect::AutoDetectResponse) {
        use ironrdp_pdu::mcs::McsMessage;
        use ironrdp_pdu::x224::X224;
        let decoded = ironrdp_pdu::decode::<X224<McsMessage<'_>>>(frame)
            .expect("decode AutoDetect response X224");
        let McsMessage::SendDataRequest(request) = decoded.0 else {
            panic!("expected MCS Send Data Request");
        };
        let response = ironrdp_pdu::decode::<ironrdp_pdu::rdp::autodetect::AutoDetectRspPdu>(
            request.user_data.as_ref(),
        )
        .expect("decode AutoDetect response");
        assert_eq!(
            response.security_header.flags,
            ironrdp_pdu::rdp::headers::BasicSecurityHeaderFlags::AUTODETECT_RSP
        );
        (request.channel_id, response.response)
    }

    #[test]
    fn connector_answers_message_channel_autodetect_in_every_phase() {
        use ironrdp_connector::Sequence as _;
        use ironrdp_pdu::rdp::autodetect::{
            AutoDetectRequest as Q, AutoDetectResponse as A, BW_RESULTS_CONNECT_TIME,
            BW_START_CONNECT_TIME, BW_STOP_CONNECT_TIME, RTT_REQUEST_CONNECT_TIME,
        };

        for phase in [
            AutoDetectPhase::ConnectTime,
            AutoDetectPhase::Licensing,
            AutoDetectPhase::Capabilities,
            AutoDetectPhase::Finalization,
        ] {
            let mut connector = connector_in_phase(phase);
            assert_connector_phase(&connector, phase);
            assert!(connector.next_pdu_hint().is_some(), "{phase:?}");

            let mut output = ironrdp_pdu::WriteBuf::new();
            let rtt = auto_detect_frame(
                1002,
                Q::RttRequest {
                    sequence_number: 7,
                    request_type: RTT_REQUEST_CONNECT_TIME,
                },
            );
            let written = connector.step(&rtt, &mut output).expect("RTT request");
            assert!(written.size().is_some(), "{phase:?}: RTT must be answered");
            let (channel, response) = auto_detect_response(output.filled());
            assert_eq!(channel, 1002);
            assert_eq!(response, A::RttResponse { sequence_number: 7 });
            assert_connector_phase(&connector, phase);

            output.clear();
            let start = auto_detect_frame(
                1002,
                Q::BandwidthMeasureStart {
                    sequence_number: 8,
                    request_type: BW_START_CONNECT_TIME,
                },
            );
            let written = connector.step(&start, &mut output).expect("Start request");
            assert!(written.size().is_none(), "{phase:?}: Start has no reply");
            assert!(output.filled().is_empty());
            assert_connector_phase(&connector, phase);

            // An unrelated message-channel PDU (Heartbeat) must be ignored
            // without closing the bandwidth window or leaving the phase.
            let heartbeat =
                message_channel_frame(1002, vec![0x00, 0x40, 0x00, 0x00, 0x08, 30, 3, 6]);
            let written = connector
                .step(&heartbeat, &mut output)
                .expect("Heartbeat must be ignored");
            assert!(written.size().is_none());
            assert!(output.filled().is_empty());
            assert_connector_phase(&connector, phase);

            for (sequence_number, len) in [(9u16, 100usize), (10, 50)] {
                let payload = auto_detect_frame(
                    1002,
                    Q::BandwidthMeasurePayload {
                        sequence_number,
                        payload: vec![0xAB; len],
                    },
                );
                let written = connector
                    .step(&payload, &mut output)
                    .expect("Payload request");
                assert!(written.size().is_none(), "Payload has no reply");
                assert!(output.filled().is_empty());
                assert_connector_phase(&connector, phase);
            }

            let stop = auto_detect_frame(
                1002,
                Q::BandwidthMeasureStop {
                    sequence_number: 11,
                    request_type: BW_STOP_CONNECT_TIME,
                    payload: Some(vec![0xCD; 250]),
                },
            );
            let written = connector.step(&stop, &mut output).expect("Stop request");
            assert!(written.size().is_some(), "{phase:?}: Stop must be answered");
            match auto_detect_response(output.filled()) {
                (
                    channel,
                    A::BandwidthMeasureResults {
                        sequence_number,
                        response_type,
                        time_delta_ms,
                        byte_count,
                    },
                ) => {
                    assert_eq!(channel, 1002);
                    assert_eq!(sequence_number, 11);
                    assert_eq!(response_type, BW_RESULTS_CONNECT_TIME);
                    assert!(time_delta_ms >= 1);
                    // (100 + 8) + (50 + 8) + (250 + 8)
                    assert_eq!(byte_count, 424, "{phase:?}");
                }
                other => panic!("{phase:?}: unexpected response {other:?}"),
            }
            assert_connector_phase(&connector, phase);

            // A new window must not inherit bytes from the previous one.
            output.clear();
            let start = auto_detect_frame(
                1002,
                Q::BandwidthMeasureStart {
                    sequence_number: 12,
                    request_type: BW_START_CONNECT_TIME,
                },
            );
            connector.step(&start, &mut output).expect("second Start");
            output.clear();
            let payload = auto_detect_frame(
                1002,
                Q::BandwidthMeasurePayload {
                    sequence_number: 13,
                    payload: vec![0xEF; 16],
                },
            );
            connector
                .step(&payload, &mut output)
                .expect("second Payload");
            output.clear();
            let stop = auto_detect_frame(
                1002,
                Q::BandwidthMeasureStop {
                    sequence_number: 14,
                    request_type: BW_STOP_CONNECT_TIME,
                    payload: None,
                },
            );
            connector.step(&stop, &mut output).expect("second Stop");
            match auto_detect_response(output.filled()) {
                (
                    _,
                    A::BandwidthMeasureResults {
                        sequence_number,
                        time_delta_ms,
                        byte_count,
                        ..
                    },
                ) => {
                    assert_eq!(sequence_number, 14);
                    assert!(time_delta_ms >= 1);
                    assert_eq!(byte_count, 24, "{phase:?}: second window");
                }
                other => panic!("{phase:?}: unexpected second response {other:?}"),
            }
            assert_connector_phase(&connector, phase);

            // Stop without an open window still gets the minimum interval.
            output.clear();
            let stop = auto_detect_frame(
                1002,
                Q::BandwidthMeasureStop {
                    sequence_number: 15,
                    request_type: BW_STOP_CONNECT_TIME,
                    payload: Some(vec![0; 8]),
                },
            );
            connector
                .step(&stop, &mut output)
                .expect("Stop without Start");
            match auto_detect_response(output.filled()) {
                (
                    _,
                    A::BandwidthMeasureResults {
                        sequence_number,
                        time_delta_ms,
                        byte_count,
                        ..
                    },
                ) => {
                    assert_eq!(sequence_number, 15);
                    assert_eq!(time_delta_ms, 1);
                    assert_eq!(byte_count, 16, "{phase:?}: stop payload + header");
                }
                other => panic!("{phase:?}: unexpected orphan response {other:?}"),
            }
            assert_connector_phase(&connector, phase);
        }
    }

    struct MemoryStream {
        input: std::io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }

    impl std::io::Read for MemoryStream {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.input, buf)
        }
    }

    impl std::io::Write for MemoryStream {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.output.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn run_finalize(
        connector: ironrdp_connector::ClientConnector,
        frames: &[Vec<u8>],
        intercept_strays: bool,
        allow_redirect: bool,
    ) -> (Result<FinalizeOutcome, String>, Vec<u8>) {
        let input: Vec<u8> = frames.concat();
        let mut framed = ironrdp_blocking::Framed::new(MemoryStream {
            input: std::io::Cursor::new(input),
            output: Vec::new(),
        });
        let mut network = RdpNetworkClient {
            ignore_certificate: true,
        };
        let result = finalize_connection(
            connector,
            &mut framed,
            &mut network,
            ironrdp_connector::ServerName::from("127.0.0.1".to_string()),
            Vec::new(),
            intercept_strays,
            allow_redirect,
        );
        let (stream, _) = framed.into_inner();
        (result, stream.output)
    }

    fn expect_redirect(
        result: Result<FinalizeOutcome, String>,
        context: &str,
    ) -> ironrdp_pdu_new::rdp::server_redirection::ServerRedirectionPdu {
        match result {
            Ok(FinalizeOutcome::Redirect(pdu)) => *pdu,
            Ok(_) => panic!("{context}: expected Redirect, got another outcome"),
            Err(error) => panic!("{context}: expected Redirect, got error: {error}"),
        }
    }

    #[test]
    fn redirects_are_followed_during_licensing_and_activation_after_nla() {
        let cert = redirect::cert_der();
        for phase in [
            AutoDetectPhase::ConnectTime,
            AutoDetectPhase::Licensing,
            AutoDetectPhase::Capabilities,
            AutoDetectPhase::Finalization,
        ] {
            for versioned in [false, true] {
                let pdu = redirect::gnome_like(cert.clone());
                let frame = redirect::redirection_frame(&pdu, versioned);
                let (result, output) =
                    run_finalize(connector_in_phase(phase), &[frame], true, true);
                assert!(
                    output.is_empty(),
                    "{phase:?}: redirect must not emit a reply"
                );
                let followed =
                    expect_redirect(result, &format!("{phase:?}, versioned={versioned}"));
                assert_eq!(followed.session_id, 7);
                assert!(!followed.is_informational());
            }
        }
    }

    #[test]
    fn informational_redirects_are_skipped_and_non_nla_redirects_refused() {
        let cert = redirect::cert_der();
        for phase in [
            AutoDetectPhase::ConnectTime,
            AutoDetectPhase::Licensing,
            AutoDetectPhase::Capabilities,
            AutoDetectPhase::Finalization,
        ] {
            let info = redirect::redirection_frame(&redirect::informational(), true);
            let real = redirect::redirection_frame(&redirect::gnome_like(cert.clone()), false);

            let (result, _) = run_finalize(
                connector_in_phase(phase),
                &[info.clone(), real.clone()],
                true,
                true,
            );
            let followed = expect_redirect(result, &format!("{phase:?}: after informational"));
            assert_eq!(followed.session_id, 7);

            let (result, _) = run_finalize(connector_in_phase(phase), &[info], true, true);
            match result {
                Err(error) => assert!(
                    error.contains("ошибка чтения PDU"),
                    "{phase:?}: informational redirect must be skipped, then EOF: {error}"
                ),
                Ok(_) => panic!("{phase:?}: informational redirect must not be returned"),
            }

            let (result, _) = run_finalize(
                connector_in_phase(phase),
                std::slice::from_ref(&real),
                true,
                false,
            );
            match result {
                Err(error) => {
                    assert!(error.contains("без NLA"), "{phase:?}: {error}");
                    assert!(!error.contains("127.0.0.1"), "{phase:?}: {error}");
                }
                Ok(_) => panic!("{phase:?}: redirect without NLA must be refused"),
            }
        }
    }

    #[test]
    fn set_error_info_is_skipped_or_surfaced_with_setup_stage() {
        let real = redirect::redirection_frame(&redirect::gnome_like(redirect::cert_der()), false);
        for phase in [
            AutoDetectPhase::ConnectTime,
            AutoDetectPhase::Licensing,
            AutoDetectPhase::Capabilities,
            AutoDetectPhase::Finalization,
        ] {
            let (result, _) = run_finalize(
                connector_in_phase(phase),
                &[redirect::error_info(0), real.clone()],
                true,
                true,
            );
            let followed = expect_redirect(result, &format!("{phase:?}: ERRINFO_NONE"));
            assert_eq!(followed.session_id, 7);

            let (result, _) = run_finalize(
                connector_in_phase(phase),
                &[redirect::error_info(0x0000_0003)],
                true,
                true,
            );
            let expected_stage = match phase {
                AutoDetectPhase::ConnectTime | AutoDetectPhase::Licensing => "лицензирования",
                AutoDetectPhase::Capabilities | AutoDetectPhase::Finalization => "активации сеанса",
            };
            match result {
                Err(error) => {
                    assert!(
                        error.contains("сервер сообщил об ошибке"),
                        "{phase:?}: {error}"
                    );
                    assert!(error.contains(expected_stage), "{phase:?}: {error}");
                    assert!(!error.contains("неожиданный PDU"), "{phase:?}: {error}");
                    assert!(!error.trim_end().ends_with(':'), "{phase:?}: {error}");
                }
                Ok(_) => panic!("{phase:?}: Set Error Info must abort setup"),
            }
        }
    }

    fn demand_active_frame() -> Vec<u8> {
        use ironrdp_pdu::mcs::{McsMessage, SendDataIndication};
        use ironrdp_pdu::rdp::capability_sets::{DemandActive, ServerDemandActive};
        use ironrdp_pdu::rdp::headers::{ShareControlHeader, ShareControlPdu};
        use ironrdp_pdu::x224::X224;

        let user_data = ironrdp_pdu::encode_vec(&ShareControlHeader {
            pdu_source: 0x03EA,
            share_id: 0x0001_03EA,
            share_control_pdu: ShareControlPdu::ServerDemandActive(ServerDemandActive {
                pdu: DemandActive {
                    source_descriptor: "test".to_string(),
                    capability_sets: Vec::new(),
                },
            }),
        })
        .expect("encode ServerDemandActive");
        ironrdp_pdu::encode_vec(&X224(McsMessage::SendDataIndication(SendDataIndication {
            initiator_id: 0x03EA,
            channel_id: 1003,
            user_data: std::borrow::Cow::Owned(user_data),
        })))
        .expect("encode MCS SendDataIndication")
    }

    fn connector_with_bitmap(
        bitmap: Option<ironrdp_connector::BitmapConfig>,
    ) -> ironrdp_connector::ClientConnector {
        use ironrdp_connector::connection_activation::ConnectionActivationSequence;
        use ironrdp_connector::{ClientConnector, ClientConnectorState};

        let config = ironrdp_connector::Config {
            bitmap,
            ..connector_config_for_tests()
        };
        let mut connector = ClientConnector::new(config.clone(), "127.0.0.1:3389".parse().unwrap());
        connector.message_channel_id = Some(1002);
        connector.state = ClientConnectorState::CapabilitiesExchange {
            connection_activation: ConnectionActivationSequence::new(config, 1003, 1004),
        };
        connector
    }

    fn confirm_active_capabilities(
        bitmap: Option<ironrdp_connector::BitmapConfig>,
    ) -> Vec<ironrdp_pdu::rdp::capability_sets::CapabilitySet> {
        use ironrdp_connector::Sequence as _;
        use ironrdp_pdu::mcs::McsMessage;
        use ironrdp_pdu::rdp::headers::{ShareControlHeader, ShareControlPdu};
        use ironrdp_pdu::x224::X224;

        let frame = demand_active_frame();
        let mut connector = connector_with_bitmap(bitmap);
        let mut output = ironrdp_pdu::WriteBuf::new();
        connector
            .step(&frame, &mut output)
            .expect("CapabilitiesExchange accepts DemandActive");
        let decoded = ironrdp_pdu::decode::<X224<McsMessage<'_>>>(output.filled())
            .expect("decode ConfirmActive X224");
        let McsMessage::SendDataRequest(request) = decoded.0 else {
            panic!("expected MCS SendDataRequest with ConfirmActive");
        };
        let header = ironrdp_pdu::decode::<ShareControlHeader>(request.user_data.as_ref())
            .expect("decode ShareControlHeader");
        let ShareControlPdu::ClientConfirmActive(confirm) = header.share_control_pdu else {
            panic!("expected ClientConfirmActive");
        };
        confirm.pdu.capability_sets
    }

    #[test]
    fn capabilities_announce_surface_and_codecs_only_with_configured_codecs() {
        use ironrdp_pdu::rdp::capability_sets::{client_codecs_capabilities, CapabilitySet};

        let omitted = |caps: &[CapabilitySet]| {
            assert!(
                !caps
                    .iter()
                    .any(|c| matches!(c, CapabilitySet::SurfaceCommands(_))),
                "SurfaceCommands must be omitted without codecs"
            );
            assert!(
                !caps
                    .iter()
                    .any(|c| matches!(c, CapabilitySet::BitmapCodecs(_))),
                "BitmapCodecs must be omitted without codecs"
            );
            assert!(
                !caps
                    .iter()
                    .any(|c| matches!(c, CapabilitySet::FrameAcknowledge(_))),
                "FrameAcknowledge must be omitted without codecs"
            );
        };

        omitted(&confirm_active_capabilities(None));
        omitted(&confirm_active_capabilities(Some(
            ironrdp_connector::BitmapConfig {
                lossy_compression: false,
                color_depth: 32,
                codecs: ironrdp_pdu::rdp::capability_sets::BitmapCodecs(Vec::new()),
            },
        )));

        let codecs = client_codecs_capabilities(&[]).expect("default codecs");
        assert!(!codecs.0.is_empty());
        let caps = confirm_active_capabilities(Some(ironrdp_connector::BitmapConfig {
            lossy_compression: false,
            color_depth: 32,
            codecs,
        }));
        assert!(caps
            .iter()
            .any(|c| matches!(c, CapabilitySet::SurfaceCommands(_))));
        assert!(caps
            .iter()
            .any(|c| matches!(c, CapabilitySet::BitmapCodecs(_))));
        assert!(caps
            .iter()
            .any(|c| matches!(c, CapabilitySet::FrameAcknowledge(_))));
    }

    #[test]
    fn handover_requires_nla_and_is_limited_to_two_legs() {
        use ironrdp_pdu_new::rdp::server_redirection::ServerRedirectionFlags;

        let mut connection = RdpConnection::new(test_profile());
        let pdu = redirect::gnome_like(redirect::cert_der());

        let error = connection
            .follow_handover(pdu.clone())
            .expect_err("redirect without NLA must be refused");
        assert!(error.contains("без NLA"), "{error}");

        connection.nla_active = true;
        connection.handover_count = redirect::MAX_HANDOVERS;
        assert_eq!(redirect::MAX_HANDOVERS, 2);
        let error = connection
            .follow_handover(pdu.clone())
            .expect_err("third handover must be refused");
        assert!(error.contains("не более двух"), "{error}");

        connection.handover_count = 0;
        connection.peer_addr = Some("127.0.0.1:1".parse().unwrap());
        let mut foreign = pdu;
        foreign.flags |= ServerRedirectionFlags::TARGET_NET_ADDRESS;
        foreign.target_net_address = Some("other.example".to_string());
        let error = connection
            .follow_handover(foreign)
            .expect_err("redirection to another target must be refused");
        assert!(error.contains("перенаправление отклонено"), "{error}");
        assert!(!error.contains("other.example"), "{error}");
    }
}
