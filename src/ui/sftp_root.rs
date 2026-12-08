//! SFTP от имени root через `sudo`/`su`.
//!
//! libssh2 умеет открывать только штатную подсистему `sftp` от текущего
//! пользователя. Если профиль требует `su -` (пункт «Вход под root через su»),
//! обычный SFTP остаётся непривилегированным и `/root` недоступен. Здесь мы
//! запускаем стандартный `sftp-server` через `sudo` или `su` в отдельном
//! exec-канале и говорим с ним по минимальному протоколу SFTP v3.
//!
//! Это не самодельный бэкдор: серверная сторона — обычный OpenSSH
//! `sftp-server`, поэтому права, символические ссылки и ошибки обрабатывает
//! он. Клиент реализует только операции, нужные файловому менеджеру.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;

use ssh2::{Channel, Session};

use super::sftp_client::Entry;

const FXP_INIT: u8 = 1;
const FXP_VERSION: u8 = 2;
const FXP_OPEN: u8 = 3;
const FXP_CLOSE: u8 = 4;
const FXP_READ: u8 = 5;
const FXP_WRITE: u8 = 6;
const FXP_STAT: u8 = 17;
const FXP_OPENDIR: u8 = 11;
const FXP_READDIR: u8 = 12;
const FXP_REMOVE: u8 = 13;
const FXP_MKDIR: u8 = 14;
const FXP_RMDIR: u8 = 15;
const FXP_REALPATH: u8 = 16;
const FXP_RENAME: u8 = 18;

const FXP_STATUS: u8 = 101;
const FXP_HANDLE: u8 = 102;
const FXP_DATA: u8 = 103;
const FXP_NAME: u8 = 104;
const FXP_ATTRS: u8 = 105;

const FX_OK: u32 = 0;
const FX_EOF: u32 = 1;

const FXF_READ: u32 = 0x0000_0001;
const FXF_WRITE: u32 = 0x0000_0002;
const FXF_CREAT: u32 = 0x0000_0008;
const FXF_TRUNC: u32 = 0x0000_0010;

const ATTR_SIZE: u32 = 0x0000_0001;
const ATTR_UIDGID: u32 = 0x0000_0002;
const ATTR_PERMISSIONS: u32 = 0x0000_0004;
const ATTR_ACMODTIME: u32 = 0x0000_0008;
const ATTR_EXTENDED: u32 = 0x8000_0000;

const MAX_PACKET: u32 = 16 * 1024 * 1024;
const TRANSFER_CHUNK: usize = 64 * 1024;

/// Атрибуты объекта, которые нужны списку и проверке каталога.
#[derive(Clone, Copy, Debug, Default)]
pub struct RemoteStat {
    pub size: u64,
    pub mtime: i64,
    pub perm: Option<u32>,
}

impl RemoteStat {
    pub fn is_dir(self) -> bool {
        self.perm
            .map(|mode| (mode & 0o170000) == 0o040000)
            .unwrap_or(false)
    }
}

/// SFTP-клиент, работающий поверх канала `sudo`/`su`.
pub struct RootSftp {
    channel: Channel,
    next_id: u32,
}

impl RootSftp {
    /// Открывает `sftp-server` от root.
    ///
    /// Сначала пробуем `sudo -n` (NOPASSWD), затем `sudo -S` с паролем и,
    /// наконец, `su -c`. Так работают и машины с sudo, и минимальные
    /// серверы, где разрешён только `su`.
    pub fn connect(session: &Session, password: Option<&str>) -> Result<Self, String> {
        let server = find_sftp_server(session)?;
        let mut errors = Vec::new();

        if sudo_nopasswd(session) {
            match Self::start(session, &format!("sudo -n {}", shell_quote(&server)), None) {
                Ok(root) => return Ok(root),
                Err(e) => errors.push(format!("sudo -n: {e}")),
            }
        }

        if let Some(password) = password.filter(|p| !p.is_empty()) {
            let sudo = format!("sudo -S -p '' {}", shell_quote(&server));
            match Self::start(session, &sudo, Some(password)) {
                Ok(root) => return Ok(root),
                Err(e) => errors.push(format!("sudo: {e}")),
            }

            let inner = format!("exec {}", shell_quote(&server));
            let su = format!("su -c {}", shell_quote(&inner));
            match Self::start(session, &su, Some(password)) {
                Ok(root) => return Ok(root),
                Err(e) => errors.push(format!("su: {e}")),
            }
        } else {
            errors.push("в профиле не задан пароль root".to_string());
        }

        Err(format!(
            "не удалось открыть SFTP от root ({}). Проверьте пароль root \
             и доступность sudo/su на сервере",
            errors.join("; ")
        ))
    }

    fn start(session: &Session, command: &str, password: Option<&str>) -> Result<Self, String> {
        let mut channel = session
            .channel_session()
            .map_err(|e| format!("канал SSH: {e}"))?;
        channel
            .exec(command)
            .map_err(|e| format!("запуск {command}: {e}"))?;
        if let Some(password) = password {
            channel
                .write_all(password.as_bytes())
                .and_then(|_| channel.write_all(b"\n"))
                .and_then(|_| channel.flush())
                .map_err(|e| format!("передача пароля root: {e}"))?;
        }

        let mut root = Self {
            channel,
            next_id: 1,
        };
        root.init()?;
        Ok(root)
    }

    fn init(&mut self) -> Result<(), String> {
        let mut body = Vec::with_capacity(4);
        put_u32(&mut body, 3);
        self.send_raw(FXP_INIT, &body)?;

        let (kind, body) = self.read_packet()?;
        if kind != FXP_VERSION {
            return Err(format!("сервер ответил пакетом {kind} вместо VERSION"));
        }
        let mut r = Reader::new(&body);
        let version = r.u32()?;
        if version < 3 {
            return Err(format!("слишком старая версия SFTP: {version}"));
        }
        Ok(())
    }

    fn send_raw(&mut self, kind: u8, body: &[u8]) -> Result<(), String> {
        let len = u32::try_from(body.len().saturating_add(1))
            .map_err(|_| "слишком большой SFTP-пакет".to_string())?;
        let mut packet = Vec::with_capacity(len as usize + 4);
        packet.extend_from_slice(&len.to_be_bytes());
        packet.push(kind);
        packet.extend_from_slice(body);
        self.channel
            .write_all(&packet)
            .and_then(|_| self.channel.flush())
            .map_err(|e| format!("запись в root SFTP: {e}"))
    }

    fn read_packet(&mut self) -> Result<(u8, Vec<u8>), String> {
        let len = self.read_u32()?;
        if len == 0 || len > MAX_PACKET {
            return Err(format!("некорректная длина SFTP-пакета: {len}"));
        }
        let kind = self.read_u8()?;
        let mut body = vec![0u8; (len - 1) as usize];
        self.read_exact(&mut body)?;
        Ok((kind, body))
    }

    fn read_u8(&mut self) -> Result<u8, String> {
        let mut buf = [0u8; 1];
        self.read_exact(&mut buf)?;
        Ok(buf[0])
    }

    fn read_u32(&mut self) -> Result<u32, String> {
        let mut buf = [0u8; 4];
        self.read_exact(&mut buf)?;
        Ok(u32::from_be_bytes(buf))
    }

    fn read_exact(&mut self, buf: &mut [u8]) -> Result<(), String> {
        let mut pos = 0;
        while pos < buf.len() {
            match self.channel.read(&mut buf[pos..]) {
                Ok(0) => {
                    return Err(
                        "канал root SFTP закрыт (неверный пароль root или sudo/su недоступны)"
                            .to_string(),
                    )
                }
                Ok(n) => pos += n,
                Err(e) => return Err(format!("чтение root SFTP: {e}")),
            }
        }
        Ok(())
    }

    fn request(&mut self, kind: u8, payload: &[u8]) -> Result<(u8, Vec<u8>), String> {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let mut body = Vec::with_capacity(4 + payload.len());
        put_u32(&mut body, id);
        body.extend_from_slice(payload);
        self.send_raw(kind, &body)?;

        let (response, body) = self.read_packet()?;
        let mut r = Reader::new(&body);
        let response_id = r.u32()?;
        if response_id != id {
            return Err(format!(
                "root SFTP: ответ на запрос {response_id}, ожидался {id}"
            ));
        }
        Ok((response, r.rest().to_vec()))
    }

    fn status_code(body: &[u8]) -> Result<(u32, String), String> {
        let mut r = Reader::new(body);
        let code = r.u32()?;
        let message = String::from_utf8_lossy(r.string()?).into_owned();
        Ok((code, message))
    }

    fn expect_status(kind: u8, body: &[u8], action: &str) -> Result<(), String> {
        if kind != FXP_STATUS {
            return Err(format!("{action}: неожиданный ответ {kind}"));
        }
        let (code, message) = Self::status_code(body)?;
        if code == FX_OK {
            Ok(())
        } else if message.is_empty() {
            Err(format!("{action}: код {code}"))
        } else {
            Err(format!("{action}: {message} (код {code})"))
        }
    }

    fn open_handle(&mut self, path: &str, flags: u32, attrs: &[u8]) -> Result<Vec<u8>, String> {
        let mut payload = Vec::new();
        put_string(&mut payload, path.as_bytes());
        put_u32(&mut payload, flags);
        payload.extend_from_slice(attrs);
        let (kind, body) = self.request(FXP_OPEN, &payload)?;
        if kind != FXP_HANDLE {
            if kind == FXP_STATUS {
                let (code, message) = Self::status_code(&body)?;
                return Err(format!("открытие {path}: {message} (код {code})"));
            }
            return Err(format!("открытие {path}: неожиданный ответ {kind}"));
        }
        let mut r = Reader::new(&body);
        Ok(r.string()?.to_vec())
    }

    fn close_handle(&mut self, handle: &[u8]) -> Result<(), String> {
        let mut payload = Vec::new();
        put_string(&mut payload, handle);
        let (kind, body) = self.request(FXP_CLOSE, &payload)?;
        Self::expect_status(kind, &body, "закрытие файла")
    }

    /// Выполняет операцию с открытым файлом и закрывает дескриптор даже при
    /// ошибке чтения/записи.
    ///
    /// Иначе сбой на середине передачи оставлял дескриптор на сервере до
    /// конца SSH-сессии, а для root-режима это ещё и удерживало файл.
    fn with_handle<T>(
        &mut self,
        handle: Vec<u8>,
        action: impl FnOnce(&mut Self, &[u8]) -> Result<T, String>,
    ) -> Result<T, String> {
        let result = action(self, &handle);
        let closed = self.close_handle(&handle);
        match (result, closed) {
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
            (Ok(value), Ok(())) => Ok(value),
        }
    }

    fn open_dir(&mut self, path: &str) -> Result<Vec<u8>, String> {
        let mut payload = Vec::new();
        put_string(&mut payload, path.as_bytes());
        let (kind, body) = self.request(FXP_OPENDIR, &payload)?;
        if kind != FXP_HANDLE {
            if kind == FXP_STATUS {
                let (code, message) = Self::status_code(&body)?;
                return Err(format!("открытие каталога {path}: {message} (код {code})"));
            }
            return Err(format!(
                "открытие каталога {path}: неожиданный ответ {kind}"
            ));
        }
        let mut r = Reader::new(&body);
        Ok(r.string()?.to_vec())
    }

    fn read_data(
        &mut self,
        handle: &[u8],
        offset: u64,
        len: u32,
    ) -> Result<Option<Vec<u8>>, String> {
        let mut payload = Vec::new();
        put_string(&mut payload, handle);
        put_u64(&mut payload, offset);
        put_u32(&mut payload, len);
        let (kind, body) = self.request(FXP_READ, &payload)?;
        match kind {
            FXP_DATA => {
                let mut r = Reader::new(&body);
                Ok(Some(r.string()?.to_vec()))
            }
            FXP_STATUS => {
                let (code, message) = Self::status_code(&body)?;
                if code == FX_EOF {
                    Ok(None)
                } else {
                    Err(format!("чтение файла: {message} (код {code})"))
                }
            }
            _ => Err(format!("чтение файла: неожиданный ответ {kind}")),
        }
    }

    fn write_data(&mut self, handle: &[u8], offset: u64, data: &[u8]) -> Result<(), String> {
        let mut payload = Vec::new();
        put_string(&mut payload, handle);
        put_u64(&mut payload, offset);
        put_string(&mut payload, data);
        let (kind, body) = self.request(FXP_WRITE, &payload)?;
        Self::expect_status(kind, &body, "запись файла")
    }

    /// Канонический путь (разрешает `..` и символические ссылки).
    pub fn realpath(&mut self, path: &str) -> Result<String, String> {
        let mut payload = Vec::new();
        put_string(&mut payload, path.as_bytes());
        let (kind, body) = self.request(FXP_REALPATH, &payload)?;
        if kind != FXP_NAME {
            if kind == FXP_STATUS {
                let (code, message) = Self::status_code(&body)?;
                return Err(format!("realpath {path}: {message} (код {code})"));
            }
            return Err(format!("realpath {path}: неожиданный ответ {kind}"));
        }
        let mut r = Reader::new(&body);
        let count = r.u32()?;
        if count == 0 {
            return Err(format!("realpath {path}: сервер вернул пустой путь"));
        }
        let name = r.string()?;
        Ok(String::from_utf8_lossy(name).into_owned())
    }

    pub fn stat(&mut self, path: &str) -> Result<RemoteStat, String> {
        let mut payload = Vec::new();
        put_string(&mut payload, path.as_bytes());
        let (kind, body) = self.request(FXP_STAT, &payload)?;
        if kind != FXP_ATTRS {
            if kind == FXP_STATUS {
                let (code, message) = Self::status_code(&body)?;
                return Err(format!("stat {path}: {message} (код {code})"));
            }
            return Err(format!("stat {path}: неожиданный ответ {kind}"));
        }
        let mut r = Reader::new(&body);
        parse_attrs(&mut r)
    }

    pub fn list_dir(&mut self, path: &str) -> Result<Vec<Entry>, String> {
        let handle = self.open_dir(path)?;
        let mut out = self.with_handle(handle, |this, handle| {
            let mut out = Vec::new();
            loop {
                let mut payload = Vec::new();
                put_string(&mut payload, handle);
                let (kind, body) = this.request(FXP_READDIR, &payload)?;
                match kind {
                    FXP_NAME => {
                        let mut r = Reader::new(&body);
                        let count = r.u32()?;
                        for _ in 0..count {
                            let name = r.string()?;
                            let _longname = r.string()?;
                            let attrs = parse_attrs(&mut r)?;
                            let name = String::from_utf8_lossy(name).into_owned();
                            if name.is_empty() || name == "." || name == ".." {
                                continue;
                            }
                            out.push(Entry {
                                name,
                                is_dir: attrs.is_dir(),
                                size: attrs.size,
                                modified: attrs.mtime,
                            });
                        }
                    }
                    FXP_STATUS => {
                        let (code, message) = Self::status_code(&body)?;
                        if code == FX_EOF {
                            break;
                        }
                        return Err(format!("чтение каталога {path}: {message} (код {code})"));
                    }
                    _ => {
                        return Err(format!("чтение каталога {path}: неожиданный ответ {kind}"));
                    }
                }
            }
            Ok(out)
        })?;

        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(out)
    }

    pub fn mkdir(&mut self, path: &str) -> Result<(), String> {
        let mut payload = Vec::new();
        put_string(&mut payload, path.as_bytes());
        put_u32(&mut payload, ATTR_PERMISSIONS);
        put_u32(&mut payload, 0o755);
        let (kind, body) = self.request(FXP_MKDIR, &payload)?;
        Self::expect_status(kind, &body, &format!("создание каталога {path}"))
    }

    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        let mut payload = Vec::new();
        put_string(&mut payload, from.as_bytes());
        put_string(&mut payload, to.as_bytes());
        let (kind, body) = self.request(FXP_RENAME, &payload)?;
        Self::expect_status(kind, &body, &format!("переименование {from}"))
    }

    pub fn remove(&mut self, path: &str) -> Result<(), String> {
        let mut payload = Vec::new();
        put_string(&mut payload, path.as_bytes());
        let (kind, body) = self.request(FXP_REMOVE, &payload)?;
        if kind == FXP_STATUS {
            let (code, message) = Self::status_code(&body)?;
            if code == FX_OK {
                return Ok(());
            }
            // Каталог удаляется только RMDIR. Пробуем его, чтобы F8 работал
            // одинаково для файлов и папок.
            let (kind, body) = self.request(FXP_RMDIR, &payload)?;
            if kind == FXP_STATUS {
                let (rm_code, rm_message) = Self::status_code(&body)?;
                if rm_code == FX_OK {
                    return Ok(());
                }
                return Err(format!(
                    "удаление {path}: {message}; как каталог: {rm_message} (код {rm_code})"
                ));
            }
            return Err(format!("удаление {path}: {message} (код {code})"));
        }
        Err(format!("удаление {path}: неожиданный ответ {kind}"))
    }

    /// Читает файл целиком, но не больше `max` байт.
    ///
    /// Ограничение нужно редактору: открывать многогигабайтный журнал в
    /// TextView бессмысленно и опасно для памяти.
    pub fn read_file(&mut self, remote: &str, max: usize) -> Result<Vec<u8>, String> {
        let stat = self.stat(remote)?;
        if stat.size > max as u64 {
            return Err(format!(
                "Файл {remote} слишком большой для просмотра/правки ({} байт, максимум {max})",
                stat.size
            ));
        }
        let handle = self.open_handle(remote, FXF_READ, &[0, 0, 0, 0])?;
        self.with_handle(handle, |this, handle| {
            let mut out = Vec::new();
            let mut offset = 0u64;
            loop {
                let request = TRANSFER_CHUNK.min(max.saturating_add(1).saturating_sub(out.len()));
                if request == 0 {
                    break;
                }
                let Some(data) = this.read_data(handle, offset, request as u32)? else {
                    break;
                };
                if data.is_empty() {
                    break;
                }
                out.extend_from_slice(&data);
                if out.len() > max {
                    return Err(format!(
                        "Файл {remote} слишком большой для просмотра/правки"
                    ));
                }
                offset = offset.saturating_add(data.len() as u64);
            }
            Ok(out)
        })
    }

    /// Перезаписывает файл содержимым (создаёт при отсутствии).
    pub fn write_file(&mut self, remote: &str, data: &[u8]) -> Result<(), String> {
        let handle = self.open_handle(remote, FXF_WRITE | FXF_CREAT | FXF_TRUNC, &[0, 0, 0, 0])?;
        self.with_handle(handle, |this, handle| {
            let mut offset = 0u64;
            for chunk in data.chunks(TRANSFER_CHUNK) {
                this.write_data(handle, offset, chunk)?;
                offset = offset.saturating_add(chunk.len() as u64);
            }
            Ok(())
        })
    }

    pub fn download(
        &mut self,
        remote: &str,
        local: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        let total = self.stat(remote).map(|s| s.size).unwrap_or(0);
        let mut file =
            File::create(local).map_err(|e| format!("создание {}: {e}", local.display()))?;
        let handle = self.open_handle(remote, FXF_READ, &[0, 0, 0, 0])?;
        self.with_handle(handle, |this, handle| {
            let mut offset = 0u64;
            while let Some(data) = this.read_data(handle, offset, TRANSFER_CHUNK as u32)? {
                if data.is_empty() {
                    break;
                }
                file.write_all(&data)
                    .map_err(|e| format!("запись {}: {e}", local.display()))?;
                offset = offset.saturating_add(data.len() as u64);
                progress(offset, total);
            }
            Ok(())
        })
    }

    pub fn upload(
        &mut self,
        local: &Path,
        remote: &str,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        let total = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
        let mut file =
            File::open(local).map_err(|e| format!("открытие {}: {e}", local.display()))?;
        let handle = self.open_handle(
            remote,
            FXF_WRITE | FXF_CREAT | FXF_TRUNC,
            &encode_attrs(0o644),
        )?;
        self.with_handle(handle, |this, handle| {
            let mut buf = vec![0u8; TRANSFER_CHUNK];
            let mut offset = 0u64;
            loop {
                let n = file
                    .read(&mut buf)
                    .map_err(|e| format!("чтение {}: {e}", local.display()))?;
                if n == 0 {
                    break;
                }
                this.write_data(handle, offset, &buf[..n])?;
                offset = offset.saturating_add(n as u64);
                progress(offset, total);
            }
            Ok(())
        })
    }

    pub fn copy(
        &mut self,
        from: &str,
        to: &str,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        let total = self.stat(from).map(|s| s.size).unwrap_or(0);
        let src = self.open_handle(from, FXF_READ, &[0, 0, 0, 0])?;
        self.with_handle(src, |this, src| {
            let dst =
                this.open_handle(to, FXF_WRITE | FXF_CREAT | FXF_TRUNC, &encode_attrs(0o644))?;
            this.with_handle(dst, |this, dst| {
                let mut offset = 0u64;
                while let Some(data) = this.read_data(src, offset, TRANSFER_CHUNK as u32)? {
                    if data.is_empty() {
                        break;
                    }
                    this.write_data(dst, offset, &data)?;
                    offset = offset.saturating_add(data.len() as u64);
                    progress(offset, total);
                }
                Ok(())
            })
        })
    }
}

fn parse_attrs(r: &mut Reader<'_>) -> Result<RemoteStat, String> {
    let flags = r.u32()?;
    let mut stat = RemoteStat::default();
    if flags & ATTR_SIZE != 0 {
        stat.size = r.u64()?;
    }
    if flags & ATTR_UIDGID != 0 {
        let _uid = r.u32()?;
        let _gid = r.u32()?;
    }
    if flags & ATTR_PERMISSIONS != 0 {
        stat.perm = Some(r.u32()?);
    }
    if flags & ATTR_ACMODTIME != 0 {
        stat.mtime = i64::from(r.u32()?);
        let _atime = r.u32()?;
    }
    if flags & ATTR_EXTENDED != 0 {
        let count = r.u32()?;
        for _ in 0..count {
            let _type = r.string()?;
            let _data = r.string()?;
        }
    }
    Ok(stat)
}

fn encode_attrs(mode: u32) -> Vec<u8> {
    let mut attrs = Vec::with_capacity(8);
    put_u32(&mut attrs, ATTR_PERMISSIONS);
    put_u32(&mut attrs, mode);
    attrs
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_be_bytes());
}

fn put_string(out: &mut Vec<u8>, value: &[u8]) {
    put_u32(out, u32::try_from(value.len()).unwrap_or(u32::MAX));
    out.extend_from_slice(value);
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or_else(|| "переполнение SFTP-пакета".to_string())?;
        if end > self.data.len() {
            return Err("обрезанный SFTP-пакет".to_string());
        }
        let out = &self.data[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u32(&mut self) -> Result<u32, String> {
        let bytes = self.take(4)?;
        Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, String> {
        let bytes = self.take(8)?;
        Ok(u64::from_be_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    fn string(&mut self) -> Result<&'a [u8], String> {
        let len = self.u32()? as usize;
        self.take(len)
    }

    fn rest(&self) -> &'a [u8] {
        &self.data[self.pos..]
    }
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn run_command(session: &Session, command: &str) -> Result<(String, String, i32), String> {
    let mut channel = session
        .channel_session()
        .map_err(|e| format!("канал SSH: {e}"))?;
    channel
        .exec(command)
        .map_err(|e| format!("запуск {command}: {e}"))?;
    let mut stdout = String::new();
    channel
        .read_to_string(&mut stdout)
        .map_err(|e| format!("чтение {command}: {e}"))?;
    let mut stderr = String::new();
    let _ = channel.stderr().read_to_string(&mut stderr);
    let _ = channel.wait_close();
    let status = channel.exit_status().unwrap_or(-1);
    Ok((stdout, stderr, status))
}

fn find_sftp_server(session: &Session) -> Result<String, String> {
    let command = "for p in \
        /usr/lib/openssh/sftp-server \
        /usr/libexec/openssh/sftp-server \
        /usr/lib/ssh/sftp-server \
        /usr/libexec/sftp-server \
        /usr/local/libexec/sftp-server; do \
        if [ -x \"$p\" ]; then printf '%s' \"$p\"; exit 0; fi; \
        done; command -v sftp-server";
    let (stdout, _stderr, _status) = run_command(session, command)?;
    let path = stdout.trim();
    if path.is_empty() {
        return Err("на сервере не найден OpenSSH sftp-server".to_string());
    }
    Ok(path.to_string())
}

fn sudo_nopasswd(session: &Session) -> bool {
    run_command(session, "sudo -n true")
        .map(|(_, _, status)| status == 0)
        .unwrap_or(false)
}
