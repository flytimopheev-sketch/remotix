use std::fmt;

use secrecy::SecretString;
use serde::{Deserialize, Serialize};

/// Протокол подключения.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Protocol {
    #[serde(rename = "RDP")]
    Rdp,
    #[serde(rename = "VNC")]
    Vnc,
    #[serde(rename = "SSH")]
    Ssh,
}

impl Protocol {
    /// Порт по умолчанию: 3389 RDP, 5900 VNC, 22 SSH.
    pub fn default_port(self) -> u16 {
        match self {
            Protocol::Rdp => 3389,
            Protocol::Vnc => 5900,
            Protocol::Ssh => 22,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Rdp => "RDP",
            Protocol::Vnc => "VNC",
            Protocol::Ssh => "SSH",
        }
    }
}

/// Дополнительные параметры RDP.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RdpOptions {
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    /// Открывать сессию в полноэкранном режиме и запрашивать у сервера
    /// разрешение текущего монитора.
    #[serde(default)]
    pub fullscreen: bool,
    #[serde(default = "default_color_depth")]
    pub color_depth: u32,
    #[serde(default)]
    pub domain: String,
    /// Показывать домашний каталог пользователя РЕД ОС в удалённом
    /// «Проводнике» Windows как диск `Remotix Home`.
    ///
    /// Включено по умолчанию: заказчику нужен доступ к локальным файлам
    /// сразу после RDP-подключения. Отключите, если сервер не должен видеть
    /// содержимое домашнего каталога.
    #[serde(default = "default_true")]
    pub redirect_drives: bool,
    #[serde(default)]
    pub redirect_printers: bool,
    /// Двунаправленный буфер обмена: локальный <-> удалённый (канал cliprdr).
    #[serde(default = "default_true")]
    pub clipboard: bool,
    #[serde(default = "default_true")]
    pub clipboard_to_remote: bool,
    #[serde(default = "default_true")]
    pub clipboard_from_remote: bool,
    /// Аутентификация NLA (CredSSP). Современные серверы Windows требуют её.
    #[serde(default = "default_true")]
    pub nla: bool,
    /// Разрешить Standard RDP Security (RC4 без TLS). По умолчанию выключено:
    /// этот режим не защищает от подмены сервера и считается устаревшим.
    #[serde(default)]
    pub allow_legacy_security: bool,
    /// Не проверять TLS-сертификат RDP-сервера. По умолчанию выключено:
    /// сертификат проверяется по системным корневым центрам. Включайте для
    /// самоподписанных сертификатов в доверенной сети.
    #[serde(default)]
    pub ignore_certificate: bool,
}

fn default_color_depth() -> u32 {
    32
}

fn default_true() -> bool {
    true
}

/// По умолчанию буфер обмена включён в обе стороны.
impl Default for RdpOptions {
    fn default() -> Self {
        Self {
            width: 0,
            height: 0,
            fullscreen: false,
            color_depth: default_color_depth(),
            domain: String::new(),
            // Клиенты заказчика ожидают увидеть домашнюю папку РЕД ОС в
            // «Проводнике» Windows сразу после подключения. Это можно
            // отключить в свойствах профиля, если доступ не нужен.
            redirect_drives: true,
            redirect_printers: false,
            clipboard: true,
            clipboard_to_remote: true,
            clipboard_from_remote: true,
            nla: true,
            allow_legacy_security: false,
            ignore_certificate: false,
        }
    }
}

/// Дополнительные параметры VNC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VncOptions {
    #[serde(default)]
    pub view_only: bool,
    #[serde(default = "default_quality")]
    pub compression_quality: u32,
    #[serde(default)]
    pub via_ssh_tunnel: bool,
}

impl Default for VncOptions {
    fn default() -> Self {
        Self {
            view_only: false,
            compression_quality: default_quality(),
            via_ssh_tunnel: false,
        }
    }
}

fn default_quality() -> u32 {
    6
}

/// Направление SSH-переадресации портов.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum SshForwardKind {
    /// Локальный порт → удалённый узел (`ssh -L`).
    #[default]
    Local,
    /// Порт на сервере → локальный узел (`ssh -R`).
    Remote,
    /// Локальный SOCKS5-прокси (`ssh -D`).
    Dynamic,
}

impl SshForwardKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SshForwardKind::Local => "local",
            SshForwardKind::Remote => "remote",
            SshForwardKind::Dynamic => "dynamic",
        }
    }

    /// Короткая подпись для интерфейса и файла конфигурации.
    pub fn short(self) -> char {
        match self {
            SshForwardKind::Local => 'L',
            SshForwardKind::Remote => 'R',
            SshForwardKind::Dynamic => 'D',
        }
    }
}

/// Одно правило переадресации SSH-портов.
///
/// Для `Local` и `Dynamic` `bind_host:bind_port` — адрес на стороне клиента;
/// для `Remote` — адрес, который слушает удалённый SSH-сервер. У `Dynamic`
/// поля `target_*` не используются: SOCKS5-клиент сам сообщает цель.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshForward {
    #[serde(default)]
    pub kind: SshForwardKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub bind_host: String,
    #[serde(default)]
    pub bind_port: u16,
    #[serde(default)]
    pub target_host: String,
    #[serde(default)]
    pub target_port: u16,
}

impl Default for SshForward {
    fn default() -> Self {
        Self {
            kind: SshForwardKind::Local,
            enabled: true,
            bind_host: "127.0.0.1".to_string(),
            bind_port: 0,
            target_host: String::new(),
            target_port: 0,
        }
    }
}

impl SshForward {
    /// Разбирает строку редактора профиля/импорта:
    ///
    /// * `L [bind:]port host:port` — локальная переадресация;
    /// * `R [bind:]port host:port` — удалённая переадресация;
    /// * `D [bind:]port` — динамический SOCKS5-прокси.
    ///
    /// Строка, начинающаяся с `-`, создаёт выключенное правило. Пустые
    /// строки и комментарии (`#`) пропускаются вызывающим кодом.
    pub fn parse_line(line: &str) -> Result<Option<Self>, String> {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return Ok(None);
        }
        let (enabled, text) = match trimmed.strip_prefix('-') {
            Some(rest) => (false, rest.trim()),
            None => (true, trimmed),
        };
        if text.is_empty() {
            return Err("пустое правило переадресации".to_string());
        }

        let mut tokens = text.split_whitespace();
        let kind_token = tokens
            .next()
            .ok_or_else(|| "не указан тип переадресации".to_string())?
            .to_ascii_lowercase();
        let kind = match kind_token.as_str() {
            "l" | "local" | "локальная" => SshForwardKind::Local,
            "r" | "remote" | "удалённая" => SshForwardKind::Remote,
            "d" | "dynamic" | "динамическая" | "socks" => SshForwardKind::Dynamic,
            other => {
                return Err(format!(
                    "неизвестный тип переадресации «{other}» (ожидается L, R или D)"
                ))
            }
        };

        let bind_spec = tokens
            .next()
            .ok_or_else(|| "не указан порт прослушивания".to_string())?;
        let bind = parse_host_port(bind_spec, "127.0.0.1")?;
        if bind.1 == 0 && kind != SshForwardKind::Local {
            return Err("порт прослушивания должен быть больше нуля".to_string());
        }
        if kind == SshForwardKind::Dynamic {
            if tokens.next().is_some() {
                return Err("для D ожидается только адрес прослушивания".to_string());
            }
            return Ok(Some(Self {
                kind,
                enabled,
                bind_host: bind.0,
                bind_port: bind.1,
                ..Self::default()
            }));
        }

        let target_spec = tokens
            .next()
            .ok_or_else(|| "не указан целевой узел host:port".to_string())?;
        if tokens.next().is_some() {
            return Err("слишком много полей в правиле переадресации".to_string());
        }
        let target = parse_host_port(target_spec, "")?;
        if target.0.is_empty() || target.1 == 0 {
            return Err("целевой узел должен иметь вид host:port".to_string());
        }

        Ok(Some(Self {
            kind,
            enabled,
            bind_host: bind.0,
            bind_port: bind.1,
            target_host: target.0,
            target_port: target.1,
        }))
    }

    /// Список правил в текст, по одному на строку (для редактора профиля).
    pub fn render(forwards: &[Self]) -> String {
        forwards
            .iter()
            .map(Self::to_line)
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Обратное представление для редактора профиля.
    pub fn to_line(&self) -> String {
        let mut line = String::new();
        if !self.enabled {
            line.push('-');
        }
        line.push(self.kind.short());
        line.push(' ');
        line.push_str(&format_host_port(&self.bind_host, self.bind_port));
        if self.kind != SshForwardKind::Dynamic {
            line.push(' ');
            line.push_str(&format_host_port(&self.target_host, self.target_port));
        }
        line
    }

    /// Человекочитаемое описание для журнала и диалога туннелей.
    pub fn summary(&self) -> String {
        match self.kind {
            SshForwardKind::Local => format!(
                "L {} → {}:{}",
                format_host_port(&self.bind_host, self.bind_port),
                self.target_host,
                self.target_port
            ),
            SshForwardKind::Remote => format!(
                "R {} ← {}:{}",
                format_host_port(&self.bind_host, self.bind_port),
                self.target_host,
                self.target_port
            ),
            SshForwardKind::Dynamic => format!(
                "D {} (SOCKS5)",
                format_host_port(&self.bind_host, self.bind_port)
            ),
        }
    }
}

/// `host:port` с поддержкой `[IPv6]:port` и значения только из порта.
fn parse_host_port(value: &str, default_host: &str) -> Result<(String, u16), String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("пустой адрес".to_string());
    }
    if let Some(rest) = value.strip_prefix('[') {
        let end = rest
            .find(']')
            .ok_or_else(|| format!("не закрыта скобка IPv6 в «{value}»"))?;
        let host = rest[..end].to_string();
        let port = rest[end + 1..]
            .strip_prefix(':')
            .ok_or_else(|| format!("не указан порт в «{value}»"))?
            .parse::<u16>()
            .map_err(|_| format!("некорректный порт в «{value}»"))?;
        return Ok((host, port));
    }
    if let Ok(port) = value.parse::<u16>() {
        return Ok((default_host.to_string(), port));
    }
    match value.rsplit_once(':') {
        Some((host, port)) => {
            if host.contains(':') {
                return Err(format!(
                    "IPv6-адрес в «{value}» должен быть в квадратных скобках"
                ));
            }
            let port = port
                .parse::<u16>()
                .map_err(|_| format!("некорректный порт в «{value}»"))?;
            Ok((host.to_string(), port))
        }
        None => Err(format!("не указан порт в «{value}»")),
    }
}

fn format_host_port(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else if host.is_empty() {
        port.to_string()
    } else {
        format!("{host}:{port}")
    }
}

fn default_keepalive_interval() -> u32 {
    30
}

fn default_reconnect_delay() -> u32 {
    5
}

fn default_reconnect_attempts() -> u32 {
    5
}

/// Дополнительные параметры SSH.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshOptions {
    /// Команды, которые отправляются в PTY после успешного входа. Несколько
    /// команд разделяются переводом строки.
    #[serde(default)]
    pub connect_command: String,
    #[serde(default)]
    pub use_agent: bool,
    /// Двухступенчатый вход: сначала аутентификация под локальным
    /// администратором, затем в интерактивной сессии `su -` под root
    /// (root_password передаётся автоматически в ответ на prompt "Password:").
    #[serde(default)]
    pub su_to_root: bool,
    /// Интервал keepalive в секундах; 0 отключает его.
    #[serde(default = "default_keepalive_interval")]
    pub keepalive_interval: u32,
    /// Автоматически восстанавливать оборвавшуюся сессию.
    #[serde(default = "default_true")]
    pub auto_reconnect: bool,
    /// Пауза перед повторным подключением, секунды.
    #[serde(default = "default_reconnect_delay")]
    pub reconnect_delay: u32,
    /// Максимум попыток; 0 — повторять без ограничения.
    #[serde(default = "default_reconnect_attempts")]
    pub reconnect_attempts: u32,
    /// Правила переадресации портов, которые запускаются для профиля.
    #[serde(default)]
    pub forwards: Vec<SshForward>,
}

impl Default for SshOptions {
    fn default() -> Self {
        Self {
            connect_command: String::new(),
            use_agent: false,
            su_to_root: false,
            keepalive_interval: default_keepalive_interval(),
            auto_reconnect: true,
            reconnect_delay: default_reconnect_delay(),
            reconnect_attempts: default_reconnect_attempts(),
            forwards: Vec::new(),
        }
    }
}

/// Неконфиденциальная часть профиля подключения (учётные данные шифруются отдельно).
///
/// Секреты не попадают в `Debug` и не сериализуются: даже случайный
/// `serde_json::to_string(&profile)` не выгрузит пароль в лог или файл.
#[derive(Clone, Serialize, Deserialize)]
pub struct Profile {
    pub id: i64,
    pub name: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    /// Пароль. Секрет не попадает в Debug и сериализацию, память затирается.
    #[serde(skip)]
    pub password: Option<SecretString>,
    pub ssh_key_path: Option<String>,
    /// Пароль ключа SSH. Хранится как SecretString, а не как обычная строка.
    #[serde(skip)]
    pub ssh_key_passphrase: Option<SecretString>,
    /// Пароль root для двухступенчатого входа (su) — зашифрован.
    #[serde(skip)]
    pub root_password: Option<SecretString>,
    pub group_id: Option<i64>,
    /// Профиль-бастион (SSH jump host): через него открывается подключение.
    /// Ссылка на другой SSH-профиль, поэтому пароль/ключ бастиона хранятся
    /// и шифруются в нём, а не дублируются здесь.
    #[serde(default)]
    pub bastion_profile_id: Option<i64>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub icon: Option<String>,
    pub notes: Option<String>,
    /// MAC-адрес для Wake-on-LAN (не секрет).
    #[serde(default)]
    pub mac_address: Option<String>,
    #[serde(default)]
    pub rdp_options: RdpOptions,
    #[serde(default)]
    pub vnc_options: VncOptions,
    #[serde(default)]
    pub ssh_options: SshOptions,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_connected_at: Option<i64>,
}

impl fmt::Debug for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profile")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<скрыт>"))
            .field("ssh_key_path", &self.ssh_key_path)
            .field(
                "ssh_key_passphrase",
                &self.ssh_key_passphrase.as_ref().map(|_| "<скрыт>"),
            )
            .field(
                "root_password",
                &self.root_password.as_ref().map(|_| "<скрыт>"),
            )
            .field("group_id", &self.group_id)
            .field("bastion_profile_id", &self.bastion_profile_id)
            .field("tags", &self.tags)
            .field("icon", &self.icon)
            .field("notes", &self.notes)
            .field("mac_address", &self.mac_address)
            .field("rdp_options", &self.rdp_options)
            .field("vnc_options", &self.vnc_options)
            .field("ssh_options", &self.ssh_options)
            .field("created_at", &self.created_at)
            .field("updated_at", &self.updated_at)
            .field("last_connected_at", &self.last_connected_at)
            .finish()
    }
}

/// Данные для создания/редактирования профиля.
#[derive(Clone, Default)]
pub struct NewProfile {
    pub name: String,
    pub protocol: Option<Protocol>,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<SecretString>,
    pub ssh_key_path: Option<String>,
    pub ssh_key_passphrase: Option<SecretString>,
    pub root_password: Option<SecretString>,
    pub group_id: Option<i64>,
    /// Профиль-бастион (SSH jump host) — ссылка на существующий профиль.
    pub bastion_profile_id: Option<i64>,
    /// Имя профиля-бастиона до сохранения в базу. Используется импортом
    /// `~/.ssh/config` для `ProxyJump`: бастион добавляется первым, после чего
    /// `bastion_profile_id` заполняется его настоящим id.
    pub bastion_ref: Option<String>,
    pub tags: Vec<String>,
    pub icon: Option<String>,
    pub notes: Option<String>,
    /// MAC-адрес для Wake-on-LAN (не секрет).
    pub mac_address: Option<String>,
    /// Дополнительные параметры протоколов (сохраняются в JSON-колонках).
    pub rdp_options: RdpOptions,
    pub vnc_options: VncOptions,
    pub ssh_options: SshOptions,
}

impl fmt::Debug for NewProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewProfile")
            .field("name", &self.name)
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<скрыт>"))
            .field("ssh_key_path", &self.ssh_key_path)
            .field(
                "ssh_key_passphrase",
                &self.ssh_key_passphrase.as_ref().map(|_| "<скрыт>"),
            )
            .field(
                "root_password",
                &self.root_password.as_ref().map(|_| "<скрыт>"),
            )
            .field("group_id", &self.group_id)
            .field("bastion_profile_id", &self.bastion_profile_id)
            .field("bastion_ref", &self.bastion_ref)
            .field("tags", &self.tags)
            .field("icon", &self.icon)
            .field("notes", &self.notes)
            .field("mac_address", &self.mac_address)
            .field("rdp_options", &self.rdp_options)
            .field("vnc_options", &self.vnc_options)
            .field("ssh_options", &self.ssh_options)
            .finish()
    }
}

/// Группа подключений.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NewGroup {
    pub id: i64,
    pub name: String,
    pub parent_id: Option<i64>,
}

/// Запись в журнале подключений.
#[derive(Debug, Clone)]
pub struct HistoryEntry {
    pub id: i64,
    pub profile_id: i64,
    pub profile_name: String,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub status: String,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile_with_secrets() -> Profile {
        Profile {
            id: 1,
            name: "test".to_string(),
            protocol: Protocol::Ssh,
            host: "example.org".to_string(),
            port: 22,
            username: Some("alice".to_string()),
            password: Some(SecretString::from("password-secret".to_string())),
            ssh_key_path: None,
            ssh_key_passphrase: Some(SecretString::from("passphrase-secret".to_string())),
            root_password: Some(SecretString::from("root-secret".to_string())),
            group_id: None,
            bastion_profile_id: None,
            tags: vec![],
            icon: None,
            notes: None,
            mac_address: Some("AA:BB:CC:DD:EE:FF".to_string()),
            rdp_options: RdpOptions::default(),
            vnc_options: VncOptions::default(),
            ssh_options: SshOptions::default(),
            created_at: 0,
            updated_at: 0,
            last_connected_at: None,
        }
    }

    #[test]
    fn debug_redacts_profile_secrets() {
        let text = format!("{:?}", profile_with_secrets());
        assert!(!text.contains("password-secret"));
        assert!(!text.contains("passphrase-secret"));
        assert!(!text.contains("root-secret"));
        assert!(text.contains("<скрыт>"));
    }

    #[test]
    fn serialization_omits_profile_secrets() {
        let text = serde_json::to_string(&profile_with_secrets()).expect("сериализация профиля");
        assert!(!text.contains("password-secret"));
        assert!(!text.contains("passphrase-secret"));
        assert!(!text.contains("root-secret"));
        assert!(!text.contains("password"));
        assert!(!text.contains("passphrase"));
    }

    #[test]
    fn legacy_rdp_security_is_off_by_default() {
        let options: RdpOptions = serde_json::from_str("{}").expect("старый JSON без новых полей");
        assert!(options.nla);
        assert!(!options.allow_legacy_security);
    }

    #[test]
    fn debug_redacts_new_profile_secrets() {
        let profile = NewProfile {
            password: Some(SecretString::from("password-secret".to_string())),
            root_password: Some(SecretString::from("root-secret".to_string())),
            ..Default::default()
        };
        let text = format!("{profile:?}");
        assert!(!text.contains("password-secret"));
        assert!(!text.contains("root-secret"));
    }
}

#[cfg(test)]
mod defaults_regression_tests {
    use super::*;

    /// РЕГРЕССИЯ: старый JSON без новых полей не должен выключать двусторонний
    /// буфер обмена — serde-дефолты обязаны совпадать с Default.
    #[test]
    fn rdp_options_serde_defaults_match_default_impl() {
        let parsed: RdpOptions = serde_json::from_str("{}").expect("пустой JSON");
        let d = RdpOptions::default();
        assert_eq!(parsed.clipboard, d.clipboard);
        assert_eq!(parsed.clipboard_to_remote, d.clipboard_to_remote);
        assert_eq!(parsed.clipboard_from_remote, d.clipboard_from_remote);
        assert_eq!(parsed.color_depth, d.color_depth);
        assert_eq!(parsed.nla, d.nla);
    }

    /// РЕГРЕССИЯ: качество VNC в Default и в serde — одно и то же.
    #[test]
    fn vnc_options_default_quality_matches_serde() {
        let parsed: VncOptions = serde_json::from_str("{}").expect("пустой JSON");
        assert_eq!(
            VncOptions::default().compression_quality,
            parsed.compression_quality
        );
    }

    #[test]
    fn ssh_options_serde_defaults_match_default_impl() {
        let parsed: SshOptions = serde_json::from_str("{}").expect("пустой JSON");
        let default = SshOptions::default();
        assert_eq!(parsed.keepalive_interval, default.keepalive_interval);
        assert_eq!(parsed.auto_reconnect, default.auto_reconnect);
        assert_eq!(parsed.reconnect_delay, default.reconnect_delay);
        assert_eq!(parsed.reconnect_attempts, default.reconnect_attempts);
        assert!(parsed.forwards.is_empty());
    }

    #[test]
    fn ssh_forward_parses_and_roundtrips() {
        let local = SshForward::parse_line("L 8080 192.0.2.10:80")
            .expect("local")
            .expect("rule");
        assert_eq!(local.kind, SshForwardKind::Local);
        assert_eq!(local.bind_host, "127.0.0.1");
        assert_eq!(local.bind_port, 8080);
        assert_eq!(local.target_host, "192.0.2.10");
        assert_eq!(local.target_port, 80);
        assert_eq!(
            SshForward::parse_line(&local.to_line())
                .expect("roundtrip")
                .expect("rule"),
            local
        );

        let remote = SshForward::parse_line("R 0.0.0.0:9090 127.0.0.1:22")
            .expect("remote")
            .expect("rule");
        assert_eq!(remote.kind, SshForwardKind::Remote);
        assert_eq!(remote.bind_host, "0.0.0.0");
        assert_eq!(remote.bind_port, 9090);
        assert_eq!(remote.target_port, 22);

        let dynamic = SshForward::parse_line("D [::1]:1080")
            .expect("dynamic")
            .expect("rule");
        assert_eq!(dynamic.kind, SshForwardKind::Dynamic);
        assert_eq!(dynamic.bind_host, "::1");
        assert_eq!(dynamic.bind_port, 1080);
        assert!(dynamic.target_host.is_empty());
    }

    #[test]
    fn ssh_forward_rejects_invalid_rules() {
        assert!(SshForward::parse_line("X 8080 host:80").is_err());
        assert!(SshForward::parse_line("L 8080").is_err());
        assert!(SshForward::parse_line("D 127.0.0.1:1080 extra").is_err());
        assert!(SshForward::parse_line("L [::1 8080 host:80").is_err());
        assert!(SshForward::parse_line("   # comment")
            .expect("comment")
            .is_none());
    }

    #[test]
    fn ssh_forward_can_be_disabled_visually() {
        let rule = SshForward::parse_line("- L 8080 host:80")
            .expect("disabled rule")
            .expect("rule");
        assert!(!rule.enabled);
        assert!(rule.to_line().starts_with('-'));
    }
}
