//! Перенаправление сервера (Server Redirection, [MS-RDPBCGR] 2.2.13) и RDSTLS
//! ([MS-RDPBCGR] 2.2.17, 5.4.5.3) с одноразовыми учётными данными.
//!
//! GNOME Remote Desktop в режиме удалённого входа делает это после входа по NLA:
//! системный демон передаёт подключение гриттеру, затем сессии пользователя,
//! каждый раз со своим сертификатом в PDU.
//!
//! Выполняется только передача тому же компьютеру: в уже подключённой сессии
//! после NLA, не более [`MAX_HANDOVERS`] раз, с одноразовыми учётными данными
//! RDSTLS и ровно одним сертификатом цели. Переподключение идёт на уже
//! используемый адрес (без повторного DNS), запрашивается RDSTLS, принимается
//! только сертификат из PDU (подпись рукопожатия проверяется). Секреты не
//! попадают в UI, логи или Client Info PDU.
//!
//! [MS-RDPBCGR]: https://learn.microsoft.com/en-us/openspecs/windows_protocols/ms-rdpbcgr/

use ironrdp_pdu_new as pdu_new;
use ironrdp_pdu_new::rdp::server_redirection::{
    ServerRedirectionFlags as F, ServerRedirectionPdu, ELEMENT_TYPE_CERTIFICATE,
    ENCODING_TYPE_ASN1_DER,
};
use zeroize::{Zeroize, Zeroizing};

pub const MAX_PASSWORD: usize = 512;
pub const MAX_GUID: usize = 256;
pub const MAX_USERNAME_CHARS: usize = 256;
pub const MAX_CERTIFICATE: usize = 16 << 10;
/// Предел IronRDP для opaque routing token.
pub const MAX_ROUTING_TOKEN: usize = 238;
/// Максимум рукопожатий: гриттер, затем сессия пользователя.
pub const MAX_HANDOVERS: u8 = 2;

/// Одноразовые учётные данные передачи. Затираются при drop, не печатаются.
pub struct Handover {
    pub session_id: u32,
    /// X.224 routing token (load-balance info без CRLF), например `Cookie: msts=1234`.
    pub routing_token: String,
    pub username: Zeroizing<String>,
    pub guid: Zeroizing<Vec<u8>>,
    pub password: Zeroizing<Vec<u8>>,
    /// SHA-256 сертификата цели (DER): единственный принимаемый сертификат второго подключения.
    pub certificate_sha256: [u8; 32],
}

impl std::fmt::Debug for Handover {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Handover(<redacted>)")
    }
}

const REQUIRED: F = F::LOAD_BALANCE_INFO
    .union(F::USERNAME)
    .union(F::PASSWORD)
    .union(F::PASSWORD_IS_PK_ENCRYPTED)
    .union(F::REDIRECTION_GUID)
    .union(F::TARGET_CERTIFICATE);
const ALLOWED: F = REQUIRED
    .union(F::DONT_STORE_USERNAME)
    .union(F::SERVER_TSV_CAPABLE);

/// Почему перенаправление отклонено (показывается в подробностях; без секретов).
#[derive(Debug, PartialEq, Eq)]
pub struct Refused(pub String);

/// Забирает одноразовые учётные данные из `pdu` (в PDU не остаётся копии пароля
/// или GUID) и проверяет, что это передача, которую мы выполняем.
pub fn handover(mut pdu: ServerRedirectionPdu) -> Result<Handover, Refused> {
    let password = Zeroizing::new(pdu.password.take().unwrap_or_default());
    let guid = Zeroizing::new(pdu.redirection_guid.take().unwrap_or_default());
    let username = Zeroizing::new(pdu.username.take().unwrap_or_default());
    let flags = pdu.flags;
    let names_elsewhere = F::TARGET_NET_ADDRESS
        | F::TARGET_FQDN
        | F::TARGET_NETBIOS_NAME
        | F::TARGET_NET_ADDRESSES
        | F::CLIENT_TSV_URL;
    if flags.intersects(names_elsewhere) || pdu.target_net_address.is_some() {
        return Err(Refused(
            "сервер просит продолжить на другом компьютере (указан адрес цели); \
             выполняется только передача на тот же компьютер"
                .into(),
        ));
    }
    if flags.intersects(F::SMARTCARD_LOGON | F::DOMAIN) || pdu.domain.is_some() {
        return Err(Refused(
            "перенаправление требует домен или вход по смарт-карте; это не поддерживается".into(),
        ));
    }
    if !flags.contains(REQUIRED) {
        return Err(Refused(format!(
            "этот вид перенаправления не поддерживается (нужна передача тому же компьютеру \
             с одноразовыми учётными данными RDSTLS; флаги 0x{:08x})",
            flags.bits()
        )));
    }
    let unknown = flags.difference(ALLOWED);
    if !unknown.is_empty() {
        return Err(Refused(format!(
            "перенаправление содержит неизвестные флаги (0x{:08x})",
            unknown.bits()
        )));
    }
    if password.is_empty() || password.len() > MAX_PASSWORD {
        return Err(Refused(
            "одноразовый пароль отсутствует или слишком длинный".into(),
        ));
    }
    if guid.is_empty() || guid.len() > MAX_GUID {
        return Err(Refused(
            "GUID перенаправления отсутствует или слишком длинный".into(),
        ));
    }
    let chars = username.chars().count();
    if chars == 0 || chars > MAX_USERNAME_CHARS || username.chars().any(char::is_control) {
        return Err(Refused(
            "имя пользователя отсутствует, слишком длинное или непечатаемое".into(),
        ));
    }
    let lb = pdu.load_balance_info.take().unwrap_or_default();
    let lb = lb.strip_suffix(b"\r\n").unwrap_or(&lb);
    if lb.is_empty()
        || lb.len() > MAX_ROUTING_TOKEN
        || !lb.iter().all(|b| (0x20..=0x7E).contains(b))
    {
        return Err(Refused(
            "routing token отсутствует, слишком длинный или непечатаемый ASCII".into(),
        ));
    }
    let routing_token = String::from_utf8_lossy(lb).into_owned();
    let container = pdu
        .target_certificate
        .take()
        .ok_or_else(|| Refused("перенаправление не указывает сертификат цели".into()))?;
    // Ровно один элемент, DER-сертификат.
    let [element] = container.elements.as_slice() else {
        return Err(Refused(format!(
            "контейнер сертификата цели содержит {} элементов вместо одного",
            container.elements.len()
        )));
    };
    if element.element_type != ELEMENT_TYPE_CERTIFICATE
        || element.encoding != ENCODING_TYPE_ASN1_DER
        || element.data.is_empty()
        || element.data.len() > MAX_CERTIFICATE
    {
        return Err(Refused(
            "сертификат цели не является одним DER-сертификатом разумного размера".into(),
        ));
    }
    use x509_cert::der::Decode as _;
    if x509_cert::Certificate::from_der(&element.data).is_err() {
        return Err(Refused("сертификат цели не разбирается".into()));
    }
    Ok(Handover {
        session_id: pdu.session_id,
        routing_token,
        username,
        guid,
        password,
        certificate_sha256: certificate_sha256(&element.data),
    })
}

/// SHA-256 от DER-сертификата.
pub fn certificate_sha256(der: &[u8]) -> [u8; 32] {
    use sha2::{Digest as _, Sha256};
    let digest = Sha256::digest(der);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Серверы на основе FreeRDP (GNOME Remote Desktop) шлют Enhanced Security
/// Server Redirection PDU с выставленной версией Share Control PDU (`pduType`
/// `0x001A`), которую MS-RDPBCGR 2.2.13.3.1 требует нулевой, а IronRDP
/// отклоняет. Вызывается только после ошибки IronRDP на slow-path кадре.
pub fn decode_versioned_redirection(frame: &[u8]) -> Option<ServerRedirectionPdu> {
    let ctx = pdu_new::mcs::decode_send_data_indication(frame).ok()?;
    let data = ctx.user_data;
    if data.len() < 6 || u16::from_le_bytes([data[2], data[3]]) != 0x001A {
        return None;
    }
    let mut copy = Zeroizing::new(data.to_vec());
    copy[2] = 0x0A;
    copy[3] = 0x00;
    let pdu = pdu_new::rdp::server_redirection::decode_server_redirection(&copy)
        .ok()
        .flatten();
    copy.zeroize();
    pdu
}

/// Декодирует Server Redirection в обеих версиях Share Control PDU: обычной
/// (`0x000A`) и с выставленной версией (`0x001A`, которую шлют серверы на
/// основе FreeRDP). Возвращает `None`, если кадр — не перенаправление.
pub fn decode_redirection(frame: &[u8]) -> Option<ServerRedirectionPdu> {
    if let Some(pdu) = decode_versioned_redirection(frame) {
        return Some(pdu);
    }
    let ctx = pdu_new::mcs::decode_send_data_indication(frame).ok()?;
    pdu_new::rdp::server_redirection::decode_server_redirection(ctx.user_data)
        .ok()
        .flatten()
}

/// Set Error Info, присланный сервером на этапе настройки подключения.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerErrorInfo {
    /// `ERRINFO_NONE`: ошибки нет, PDU нужно пропустить.
    None,
    /// Описание ошибки (без секретов).
    Description(String),
}

fn parse_error_info(d: &[u8]) -> Option<ServerErrorInfo> {
    use pdu_new::rdp::headers::{ShareControlHeader, ShareControlPdu, ShareDataPdu};
    let h = ironrdp_core_new::decode::<ShareControlHeader>(d).ok()?;
    let ShareControlPdu::Data(data) = h.share_control_pdu else {
        return None;
    };
    let ShareDataPdu::ServerSetErrorInfo(e) = data.share_data_pdu else {
        return None;
    };
    use pdu_new::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode};
    Some(match e.0 {
        ErrorInfo::ProtocolIndependentCode(ProtocolIndependentCode::None) => ServerErrorInfo::None,
        other => ServerErrorInfo::Description(other.description().to_owned()),
    })
}

/// Декодирует Set Error Info из кадра на этапе активации/реактивации.
/// Возвращает `None`, если это не Set Error Info.
pub fn decode_error_info(frame: &[u8]) -> Option<ServerErrorInfo> {
    let ctx = pdu_new::mcs::decode_send_data_indication(frame).ok()?;
    parse_error_info(ctx.user_data)
}

/// PDU, пришедший на этапе лицензирования и не являющийся лицензионным
/// (без `SEC_LICENSE_PKT`), который декодер IronRDP отклонил бы.
#[derive(Debug)]
pub enum Stray {
    /// Лицензионный PDU или то, что IronRDP обрабатывает сам (автоопределение,
    /// heartbeat, multitransport): оставляем IronRDP.
    Licensing,
    /// Очередное Server Redirection (любая версия Share Control).
    Redirect(Box<ServerRedirectionPdu>),
    /// Set Error Info: `None` — «нет ошибки» (пропустить), иначе описание ошибки.
    ErrorInfo(Option<String>),
    /// Connect-time Auto-Detect Request на канале, который IronRDP не выбирает
    /// для message channel (сервер на FreeRDP шлёт его и без него).
    AutoDetect {
        channel: u16,
        request: pdu_new::rdp::autodetect::AutoDetectRequest,
    },
    /// Heartbeat (SEC_HEARTBEAT): отвечать не нужно.
    Heartbeat,
    /// Deactivate All (Share Control pduType 6): сервер разорвал share.
    DeactivateAll,
    /// Что-то ещё: канал и первые байты для подробностей (секретов здесь нет).
    Other(String),
}

/// Классифицирует кадр на этапе лицензирования. Никогда не паникует на
/// враждебном вводе.
pub fn stray_during_licensing(frame: &[u8]) -> Stray {
    use pdu_new::rdp::headers::{ShareControlHeader, ShareControlPdu, ShareDataPdu};
    let Ok(ctx) = pdu_new::mcs::decode_send_data_indication(frame) else {
        return Stray::Licensing;
    };
    let d = ctx.user_data;
    if d.len() < 4 {
        return Stray::Licensing;
    }
    let flags = u16::from_le_bytes([d[0], d[1]]);
    let flags_hi = u16::from_le_bytes([d[2], d[3]]);
    if let Some(p) = decode_versioned_redirection(frame) {
        return Stray::Redirect(Box::new(p));
    }
    if let Ok(Some(p)) = pdu_new::rdp::server_redirection::decode_server_redirection(d) {
        return Stray::Redirect(Box::new(p));
    }
    if let Ok(h) = ironrdp_core_new::decode::<ShareControlHeader>(d) {
        if let ShareControlPdu::Data(data) = h.share_control_pdu {
            if let ShareDataPdu::ServerSetErrorInfo(_) = data.share_data_pdu {
                return match parse_error_info(d) {
                    Some(ServerErrorInfo::None) => Stray::ErrorInfo(None),
                    Some(ServerErrorInfo::Description(text)) => Stray::ErrorInfo(Some(text)),
                    None => Stray::Licensing,
                };
            }
        }
    }
    // SEC_LICENSE_PKT: лицензионный PDU.
    if flags & 0x0080 != 0 {
        return Stray::Licensing;
    }
    // Deactivate All: длина Share Control, затем pduType 6 (любая версия).
    if usize::from(flags) == d.len() && flags_hi & 0x000F == 0x0006 {
        return Stray::DeactivateAll;
    }
    // Auto-detect и heartbeat (Basic Security Header).
    if flags & 0x1000 != 0 {
        if let Ok(req) = ironrdp_core_new::decode::<pdu_new::rdp::autodetect::AutoDetectReqPdu>(d) {
            return Stray::AutoDetect {
                channel: ctx.channel_id,
                request: req.request,
            };
        }
    }
    if flags & 0x4000 != 0 && d.len() == 8 {
        return Stray::Heartbeat;
    }
    // Multitransport (SEC_TRANSPORT_REQ): обрабатывает IronRDP.
    if flags_hi == 0 && flags & 0x0002 != 0 {
        return Stray::Licensing;
    }
    Stray::Other(format!("канал {}: {}", ctx.channel_id, hex(d, 32)))
}

/// Hex-представление `bytes` (не более `max`) для отладочных подробностей.
pub fn hex(bytes: &[u8], max: usize) -> String {
    let mut s: Vec<String> = bytes.iter().take(max).map(|b| format!("{b:02x}")).collect();
    if bytes.len() > max {
        s.push(format!("(+{} bytes)", bytes.len() - max));
    }
    s.join(" ")
}

const VERSION_1: u16 = 0x0001;
const TYPE_CAPABILITIES: u16 = 0x0001;
const TYPE_AUTHREQ: u16 = 0x0002;
const TYPE_AUTHRSP: u16 = 0x0004;
const DATA_CAPABILITIES: u16 = 0x0001;
const DATA_PASSWORD_CREDS: u16 = 0x0001;
const DATA_RESULT_CODE: u16 = 0x0001;
pub const CAPABILITIES_LEN: usize = 8;
pub const AUTH_RESPONSE_LEN: usize = 10;

fn u16_at(b: &[u8], i: usize) -> u16 {
    u16::from_le_bytes([b[i], b[i + 1]])
}

/// RDSTLS Capabilities PDU сервера (2.2.17.1): должна поддерживаться версия 1.
pub fn check_capabilities(b: &[u8; CAPABILITIES_LEN]) -> Result<(), String> {
    if u16_at(b, 0) != VERSION_1
        || u16_at(b, 2) != TYPE_CAPABILITIES
        || u16_at(b, 4) != DATA_CAPABILITIES
    {
        return Err("первое сообщение RDSTLS сервера — не capabilities PDU".into());
    }
    if u16_at(b, 6) & VERSION_1 == 0 {
        return Err("сервер не поддерживает RDSTLS версии 1".into());
    }
    Ok(())
}

fn utf16z(s: &str) -> Zeroizing<Vec<u8>> {
    let mut v = Zeroizing::new(Vec::with_capacity((s.len() + 1) * 2));
    for u in s.encode_utf16().chain(std::iter::once(0)) {
        v.extend_from_slice(&u.to_le_bytes());
    }
    v
}

fn push_field(out: &mut Vec<u8>, field: &[u8]) -> Result<(), String> {
    let n = u16::try_from(field.len()).map_err(|_| "поле RDSTLS слишком длинное".to_string())?;
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(field);
    Ok(())
}

/// RDSTLS Authentication Request клиента с Password Credentials (2.2.17.2).
pub fn auth_request(h: &Handover) -> Result<Zeroizing<Vec<u8>>, String> {
    let mut out = Zeroizing::new(Vec::with_capacity(
        16 + h.guid.len() + h.password.len() + 64,
    ));
    for v in [VERSION_1, TYPE_AUTHREQ, DATA_PASSWORD_CREDS] {
        out.extend_from_slice(&v.to_le_bytes());
    }
    push_field(&mut out, &h.guid)?;
    push_field(&mut out, &utf16z(&h.username))?;
    push_field(&mut out, &utf16z(""))?;
    push_field(&mut out, &h.password)?;
    Ok(out)
}

/// RDSTLS Authentication Response сервера (2.2.17.4).
pub fn check_auth_response(b: &[u8; AUTH_RESPONSE_LEN]) -> Result<(), AuthFailure> {
    if u16_at(b, 0) != VERSION_1 || u16_at(b, 2) != TYPE_AUTHRSP || u16_at(b, 4) != DATA_RESULT_CODE
    {
        return Err(AuthFailure::Malformed);
    }
    match u32::from_le_bytes([b[6], b[7], b[8], b[9]]) {
        0 => Ok(()),
        code => Err(AuthFailure::Refused(code)),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum AuthFailure {
    Malformed,
    Refused(u32),
}

pub fn result_name(code: u32) -> &'static str {
    match code {
        0x0000_0005 => "доступ запрещён",
        0x0000_052e => "ошибка входа",
        0x0000_0530 => "недопустимые часы входа",
        0x0000_0532 => "пароль просрочен",
        0x0000_0533 => "учётная запись отключена",
        0x0000_0773 => "требуется смена пароля",
        0x0000_0775 => "учётная запись заблокирована",
        _ => "неизвестный результат",
    }
}

#[cfg(test)]
pub(crate) use tests::{cert_der, error_info, gnome_like, informational, redirection_frame};

#[cfg(test)]
mod tests {
    use super::*;
    use pdu_new::rdp::server_redirection::TargetCertificateContainer;

    pub(crate) fn cert_der() -> Vec<u8> {
        use base64::Engine as _;
        const DER_B64: &str = "MIIDHTCCAgWgAwIBAgIUXo9YgSvUbPFaKsMr/225hivXG54wDQYJKoZIhvcNAQELBQAwHjEcMBoGA1UEAwwTdGFyZ2V0LmV4YW1wbGUudGVzdDAeFw0yNjEyMTgwODA3MDlaFw0zNjEyMTUwODA3MDlaMB4xHDAaBgNVBAMME3RhcmdldC5leGFtcGxlLnRlc3QwggEiMA0GCSqGSIb3DQEBAQUAA4IBDwAwggEKAoIBAQDAZdm4hOlSaFAqzQ46auNSxV9egky/JdRob+unoleVqUu4GipzrczLmCRbDTkHUKjdJzlXt/ko8Ach4ozeca3h3Qcaz400fgamVNQ/FJq5l6T2LPHDIJwSa97aoDGtJDvyupw/z4+esqyBFWMV1cCkoAgRmGP0Vtuorik2SO6BWjSbxdzkOiA3WgHx37Cav7lnEbDM47qlBRnLPMZB6CUYgeSW5JSZ3kyCIR9lMEa4UFz/frfJFE7swUK4xWNONhaYdYetK3UG67d3pgZzvXzrmBWlVJmwPMYCBRnlAuBpeeIzUSGMp2RuUfkaXg41fBDUYRwljBvbYAFaObJL8DVjAgMBAAGjUzBRMB0GA1UdDgQWBBTTx/cVaDIJDT+M8C7Wb9WeliwsTTAfBgNVHSMEGDAWgBTTx/cVaDIJDT+M8C7Wb9WeliwsTTAPBgNVHRMBAf8EBTADAQH/MA0GCSqGSIb3DQEBCwUAA4IBAQBL0tQSaAbBr75oo8NyaEhtepBHRwk8hXWw1cQLcd9EcYpo28Tl++vLitKBJCjC4DV7BTRWpXCXAv2wTkQBtaiZmJvBscudRXyLbCssl/Z1K/CCcFTwEjEI74agzct9SQqDKKmNVFmFJ82Ps3yz5tEEUqZzX/d0ZV1NZ9DoqXBZH2xvvE/7TqCaCk1tmi4HXewXa9fzRoekh0qiyxsZJOFZ6YjQMsp7v++3TrQk/jKxsFWihbLOWfw2MA55uqBy2tDBEPgPY6jH9CrSkw2qWZDe2RMDeiubUtZGWidky55wOifBEvn8ZdLVtUlANuTMoZVzsgtxzMDFUYhC9p+gptyZ";
        base64::engine::general_purpose::STANDARD
            .decode(DER_B64)
            .unwrap()
    }

    pub(crate) fn gnome_like(cert: Vec<u8>) -> ServerRedirectionPdu {
        let mut p = ServerRedirectionPdu {
            session_id: 7,
            ..Default::default()
        };
        p.flags = REQUIRED;
        p.load_balance_info = Some(b"Cookie: msts=3141592\r\n".to_vec());
        p.username = Some("someone".into());
        p.password = Some(utf16z("one-time-0123456789").to_vec());
        p.redirection_guid = Some(utf16z("q83vEjRWeJCrze8SNFZ4kA==").to_vec());
        p.target_certificate = Some(TargetCertificateContainer::from_certificate_der(cert));
        p
    }

    #[test]
    fn a_gnome_handover_is_followed_with_its_one_time_credentials() {
        let der = cert_der();
        let h = handover(gnome_like(der.clone())).unwrap();
        assert_eq!(h.session_id, 7);
        assert_eq!(h.routing_token, "Cookie: msts=3141592");
        assert_eq!(h.username.as_str(), "someone");
        assert_eq!(h.certificate_sha256, certificate_sha256(&der));
        assert!(!format!("{h:?}").contains("one-time"));
    }

    #[test]
    fn anything_else_is_refused() {
        let der = cert_der();
        type Mutate = fn(&mut ServerRedirectionPdu);
        let cases: &[(&str, Mutate)] = &[
            ("target address", |p| {
                p.flags |= F::TARGET_NET_ADDRESS;
                p.target_net_address = Some("192.0.2.9".into());
            }),
            ("fqdn", |p| p.flags |= F::TARGET_FQDN),
            ("netbios", |p| p.flags |= F::TARGET_NETBIOS_NAME),
            ("address list", |p| p.flags |= F::TARGET_NET_ADDRESSES),
            ("tsv url", |p| p.flags |= F::CLIENT_TSV_URL),
            ("domain", |p| {
                p.flags |= F::DOMAIN;
                p.domain = Some("LAB".into());
            }),
            ("smart card", |p| p.flags |= F::SMARTCARD_LOGON),
            ("no rdstls marker", |p| {
                p.flags.remove(F::PASSWORD_IS_PK_ENCRYPTED)
            }),
            ("no certificate", |p| {
                p.flags.remove(F::TARGET_CERTIFICATE);
                p.target_certificate = None;
            }),
            ("unknown flag", |p| {
                p.flags |= F::from_bits_retain(0x8000_0000);
            }),
            ("empty password", |p| p.password = Some(Vec::new())),
            ("huge password", |p| {
                p.password = Some(vec![1; MAX_PASSWORD + 1])
            }),
            ("huge guid", |p| {
                p.redirection_guid = Some(vec![1; MAX_GUID + 1])
            }),
            ("control char in user", |p| {
                p.username = Some("a\u{1b}[2J".into())
            }),
            ("long user", |p| {
                p.username = Some("u".repeat(MAX_USERNAME_CHARS + 1))
            }),
            ("binary routing token", |p| {
                p.load_balance_info = Some(vec![0x01, 0x02])
            }),
            ("long routing token", |p| {
                p.load_balance_info = Some(vec![b'a'; MAX_ROUTING_TOKEN + 1])
            }),
            ("two certificate elements", |p| {
                let c = p.target_certificate.as_mut().unwrap();
                let first = c.elements[0].clone();
                c.elements.push(first);
            }),
            ("not a certificate", |p| {
                p.target_certificate = Some(TargetCertificateContainer::from_certificate_der(vec![
                    1, 2, 3,
                ]))
            }),
        ];
        for (name, mutate) in cases {
            let mut p = gnome_like(der.clone());
            mutate(&mut p);
            assert!(handover(p).is_err(), "{name} must be refused");
        }
        let mut with_target = gnome_like(der);
        with_target.target_net_address = Some("other.example".into());
        let Err(refused) = handover(with_target) else {
            panic!("another target must be refused");
        };
        assert!(!refused.0.contains("other.example"));
    }

    #[test]
    fn rdstls_messages_match_the_spec_layout() {
        assert!(check_capabilities(&[1, 0, 1, 0, 1, 0, 1, 0]).is_ok());
        assert!(check_capabilities(&[1, 0, 1, 0, 1, 0, 2, 0]).is_err());
        assert!(check_capabilities(&[1, 0, 4, 0, 1, 0, 1, 0]).is_err());
        assert_eq!(check_auth_response(&[1, 0, 4, 0, 1, 0, 0, 0, 0, 0]), Ok(()));
        assert_eq!(
            check_auth_response(&[1, 0, 4, 0, 1, 0, 0x2e, 0x05, 0, 0]),
            Err(AuthFailure::Refused(0x052e))
        );
        assert_eq!(result_name(0x052e), "ошибка входа");
        assert_eq!(
            check_auth_response(&[1, 0, 1, 0, 1, 0, 0, 0, 0, 0]),
            Err(AuthFailure::Malformed)
        );
        let h = Handover {
            session_id: 1,
            routing_token: "Cookie: msts=1".into(),
            username: Zeroizing::new("ab".into()),
            guid: Zeroizing::new(vec![0xAA, 0xBB]),
            password: Zeroizing::new(vec![0x11, 0x22, 0x33]),
            certificate_sha256: [0; 32],
        };
        let req = auth_request(&h).unwrap();
        assert_eq!(
            req.as_slice(),
            &[
                1, 0, 2, 0, 1, 0, 2, 0, 0xAA, 0xBB, 6, 0, b'a', 0, b'b', 0, 0, 0, 2, 0, 0, 0, 3, 0,
                0x11, 0x22, 0x33,
            ]
        );
    }

    pub(crate) fn informational() -> ServerRedirectionPdu {
        ServerRedirectionPdu {
            flags: F::NO_REDIRECT,
            ..Default::default()
        }
    }

    pub(crate) fn redirection_frame(pdu: &ServerRedirectionPdu, versioned: bool) -> Vec<u8> {
        use pdu_new::mcs::{McsMessage, SendDataIndication};
        use pdu_new::x224::X224;
        let packet = ironrdp_core_new::encode_vec(pdu).unwrap();
        let mut user = Vec::new();
        let total = 6 + 2 + packet.len() + 1;
        user.extend_from_slice(&(total as u16).to_le_bytes());
        let pdu_type: u16 = if versioned { 0x001A } else { 0x000A };
        user.extend_from_slice(&pdu_type.to_le_bytes());
        user.extend_from_slice(&1002u16.to_le_bytes());
        user.extend_from_slice(&[0, 0]);
        user.extend_from_slice(&packet);
        user.push(0);
        ironrdp_core_new::encode_vec(&X224(McsMessage::SendDataIndication(SendDataIndication {
            initiator_id: 1002,
            channel_id: 1003,
            user_data: std::borrow::Cow::Owned(user),
        })))
        .unwrap()
    }

    fn versioned_frame(pdu: &ServerRedirectionPdu) -> Vec<u8> {
        redirection_frame(pdu, true)
    }

    pub(crate) fn error_info(code: u32) -> Vec<u8> {
        let mut u = Vec::new();
        u.extend_from_slice(&22u16.to_le_bytes());
        u.extend_from_slice(&0x0017u16.to_le_bytes());
        u.extend_from_slice(&1002u16.to_le_bytes());
        u.extend_from_slice(&0x0001_03EAu32.to_le_bytes());
        u.push(0);
        u.push(1);
        u.extend_from_slice(&4u16.to_le_bytes());
        u.push(0x2F);
        u.push(0);
        u.extend_from_slice(&0u16.to_le_bytes());
        u.extend_from_slice(&code.to_le_bytes());
        sdi(1003, u)
    }

    #[test]
    fn a_versioned_share_control_header_is_decoded_by_the_shim() {
        let pdu = gnome_like(cert_der());
        let frame = versioned_frame(&pdu);
        let ctx = pdu_new::mcs::decode_send_data_indication(&frame).unwrap();
        let direct = pdu_new::rdp::server_redirection::decode_server_redirection(ctx.user_data)
            .expect("new decoder accepts the versioned header");
        assert_eq!(direct.expect("ok").session_id, 7);
        let back = decode_versioned_redirection(&frame).expect("decoded");
        assert_eq!(back.session_id, 7);
        assert_eq!(back.username.as_deref(), Some("someone"));
        assert!(handover(back).is_ok());
        let mut other = frame.clone();
        let user_len = 6 + 2 + ironrdp_core_new::encode_vec(&pdu).unwrap().len() + 1;
        let start = other.len() - user_len;
        other[start + 2] = 0x17;
        assert!(decode_versioned_redirection(&other).is_none());
        assert!(decode_versioned_redirection(&[0x03, 0, 0, 4]).is_none());
    }

    pub(crate) fn sdi(channel: u16, user: Vec<u8>) -> Vec<u8> {
        use pdu_new::mcs::{McsMessage, SendDataIndication};
        use pdu_new::x224::X224;
        ironrdp_core_new::encode_vec(&X224(McsMessage::SendDataIndication(SendDataIndication {
            initiator_id: 1002,
            channel_id: channel,
            user_data: std::borrow::Cow::Owned(user),
        })))
        .unwrap()
    }

    #[test]
    fn non_licensing_pdus_during_licensing_are_recognised() {
        let license = sdi(
            1003,
            vec![0x80, 0x02, 0, 0, 0xFF, 0x03, 0x10, 0x00, 7, 0, 0, 0],
        );
        assert!(matches!(stray_during_licensing(&license), Stray::Licensing));
        let redirect = versioned_frame(&gnome_like(cert_der()));
        assert!(matches!(
            stray_during_licensing(&redirect),
            Stray::Redirect(_)
        ));
        assert!(matches!(
            stray_during_licensing(&error_info(0)),
            Stray::ErrorInfo(None)
        ));
        match stray_during_licensing(&error_info(0x0000_0003)) {
            Stray::ErrorInfo(Some(text)) => assert!(!text.is_empty()),
            other => panic!("{other:?}"),
        }
        let rtt = sdi(
            0,
            vec![0x00, 0x10, 0, 0, 0x06, 0x00, 0x05, 0x00, 0x01, 0x10],
        );
        match stray_during_licensing(&rtt) {
            Stray::AutoDetect { channel, request } => {
                assert_eq!(channel, 0);
                assert_eq!(
                    request,
                    pdu_new::rdp::autodetect::AutoDetectRequest::RttRequest {
                        sequence_number: 5,
                        request_type: 0x1001
                    }
                );
            }
            other => panic!("{other:?}"),
        }
        let heartbeat = sdi(1004, vec![0x00, 0x40, 0, 0, 0, 30, 3, 6]);
        assert!(matches!(
            stray_during_licensing(&heartbeat),
            Stray::Heartbeat
        ));
        let deactivate = sdi(
            1003,
            vec![
                0x0d, 0x00, 0x16, 0x00, 0xed, 0x03, 0, 0, 0, 0, 0x01, 0x00, 0x00,
            ],
        );
        assert!(matches!(
            stray_during_licensing(&deactivate),
            Stray::DeactivateAll
        ));
        match stray_during_licensing(&sdi(1003, vec![0x12, 0x00, 0x99, 0x00, 1, 2])) {
            Stray::Other(s) => assert!(s.starts_with("канал 1003: 12 00 99 00"), "{s}"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            stray_during_licensing(&[1, 2, 3]),
            Stray::Licensing
        ));
    }

    #[test]
    fn hostile_redirection_bytes_never_panic() {
        let frame = versioned_frame(&gnome_like(cert_der()));
        let mut s: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = move || {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s
        };
        for _ in 0..3000 {
            let mut m = frame.clone();
            for _ in 0..(next() % 6 + 1) {
                let i = (next() as usize) % m.len();
                m[i] = next() as u8;
            }
            if next() % 3 == 0 {
                m.truncate((next() as usize) % m.len());
            }
            if let Some(p) = decode_versioned_redirection(&m) {
                let _ = handover(p);
            }
            let _ = stray_during_licensing(&m);
        }
    }
}
