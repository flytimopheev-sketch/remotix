use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use secrecy::ExposeSecret;

use crate::models::Profile;

use super::sftp_root::RootSftp;

/// Запись каталога (файл или подкаталог).
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Имя объекта.
    pub name: String,
    /// Это каталог.
    pub is_dir: bool,
    /// Размер в байтах.
    pub size: u64,
    /// Время изменения (unix-время).
    pub modified: i64,
}

/// Чем читать удалённую файловую систему.
enum Backend {
    /// Обычная подсистема SFTP от имени вошедшего пользователя.
    Sftp(ssh2::Sftp),
    /// `sftp-server`, запущенный через `sudo`/`su` от root.
    Root(RootSftp),
}

/// Двухпанельный SFTP-клиент (данные для отображения в GTK4-окне).
pub struct SftpPanel {
    pub local_dir: PathBuf,
    pub remote_dir: String,
    session: Option<ssh2::Session>,
    backend: Option<Backend>,
    /// Кэш «объект является каталогом» для серверов, которые не присылают
    /// тип объекта в атрибутах (`S_IFDIR`). Сбрасывается при смене каталога.
    dir_cache: HashMap<String, bool>,
}

/// Максимальный размер файла для встроенного просмотрщика/редактора.
pub const MAX_TEXT_FILE: usize = 1024 * 1024;

impl SftpPanel {
    pub fn new(profile: &Profile) -> Result<Self, String> {
        Self::new_with_host_key(
            profile,
            None,
            &crate::protocols::ssh::HostKeyConfig::default(),
        )
    }

    /// Подключение с явной проверкой ключа хоста (терминал/SFTP используют
    /// диалог подтверждения, тесты — временный known_hosts). `bastion` —
    /// профиль SSH-бастиона, через который идёт соединение.
    pub fn new_with_host_key(
        profile: &Profile,
        bastion: Option<&Profile>,
        host_key: &crate::protocols::ssh::HostKeyConfig<'_>,
    ) -> Result<Self, String> {
        // Способы входа (пароль, ключ, ssh-agent) те же, что у терминала.
        let username = crate::protocols::ssh::effective_username(profile);
        let session =
            crate::protocols::ssh::connect_session_with(profile, &username, bastion, host_key)?;

        // Если включён вход под root, поднимаем отдельный sftp-server через
        // sudo/su. Обычная подсистема SFTP всегда работает от вошедшего
        // пользователя, поэтому /root через неё недоступен.
        let mut backend = if profile.ssh_options.su_to_root {
            let root_password = profile
                .root_password
                .as_ref()
                .map(|p| p.expose_secret())
                .filter(|p| !p.is_empty());
            Backend::Root(RootSftp::connect(&session, root_password)?)
        } else {
            Backend::Sftp(session.sftp().map_err(|e| e.to_string())?)
        };

        // Начальный каталог — абсолютный путь домашнего каталога пользователя.
        // Относительные пути сервер SFTP разрешает от своего рабочего
        // каталога, который не обязательно совпадает с домашним, поэтому
        // дальше работаем только с абсолютными путями.
        let remote_dir = match &mut backend {
            Backend::Sftp(sftp) => sftp
                .realpath(Path::new("."))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "/".to_string()),
            Backend::Root(root) => root
                .realpath("/root")
                .unwrap_or_else(|_| "/root".to_string()),
        };

        Ok(Self {
            local_dir: crate::config::home_dir(),
            remote_dir,
            session: Some(session),
            backend: Some(backend),
            dir_cache: HashMap::new(),
        })
    }

    fn sftp(&mut self) -> Result<&ssh2::Sftp, String> {
        match self.backend.as_mut() {
            Some(Backend::Sftp(sftp)) => Ok(sftp),
            Some(Backend::Root(_)) => Err("операция доступна только в обычном SFTP".to_string()),
            None => Err("SFTP-сессия не открыта".to_string()),
        }
    }

    fn root(&mut self) -> Result<&mut RootSftp, String> {
        match self.backend.as_mut() {
            Some(Backend::Root(root)) => Ok(root),
            Some(Backend::Sftp(_)) => Err("root-режим SFTP не включён".to_string()),
            None => Err("SFTP-сессия не открыта".to_string()),
        }
    }

    /// Отправляет keepalive, если libssh2 считает, что пора.
    ///
    /// SFTP-поток работает в блокирующем режиме, но между операциями может
    /// простаивать; явный вызов не даёт NAT забыть сессию.
    pub fn keepalive(&self) {
        if let Some(session) = self.session.as_ref() {
            let _ = session.keepalive_send();
        }
    }

    /// Текущий каталог сервера (абсолютный путь).
    pub fn remote_path(&self) -> String {
        let dir = self.remote_dir.trim_end_matches('/');
        if dir.is_empty() {
            "/".to_string()
        } else {
            dir.to_string()
        }
    }

    /// Признак каталога по битам режима (S_IFDIR).
    fn is_dir_mode(perm: Option<u32>) -> bool {
        perm.map(|mode| (mode & 0o170000) == 0o040000)
            .unwrap_or(false)
    }

    /// Тип объекта в атрибутах неизвестен: сервер прислал только права
    /// доступа (`0o755`), без битов `S_IF*`.
    fn type_unknown(perm: Option<u32>) -> bool {
        perm.map(|mode| (mode & 0o170000) == 0).unwrap_or(true)
    }

    /// Абсолютный ли путь на сервере: Unix (`/…`) или Windows (`C:/…`,
    /// `C:\…`, `\\сервер\…`). SFTP-сервер под Windows отдаёт путь с буквой
    /// диска, и без этой проверки переход в родительский каталог склеивал
    /// его с текущим.
    fn is_absolute(path: &str) -> bool {
        if path.starts_with('/') || path.starts_with('\\') {
            return true;
        }
        let bytes = path.as_bytes();
        bytes.len() >= 3 && bytes[1] == b':' && (bytes[2] == b'/' || bytes[2] == b'\\')
    }

    /// Получает абсолютный путь: относительный — относительно текущего
    /// каталога сервера.
    fn resolve(&self, path: &str) -> String {
        if Self::is_absolute(path) {
            let trimmed = path.trim_end_matches('/');
            return if trimmed.is_empty() {
                "/".to_string()
            } else if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
                // Корень диска Windows: «C:» → «C:/».
                format!("{trimmed}/")
            } else {
                trimmed.to_string()
            };
        }
        let current = self.remote_dir.trim_end_matches('/');
        if current.is_empty() {
            path.to_string()
        } else {
            format!("{current}/{path}")
        }
    }

    /// Перейти в каталог на сервере.
    ///
    /// Путь строится от текущего каталога (см. `resolve`). Надёжный признак
    /// каталога — возможность его открыть (`opendir`): часть SFTP-серверов
    /// не присылает тип объекта (`S_IFDIR`) в атрибутах, и проверка по
    /// режиму ошибочно объявляла каталог файлом.
    pub fn cd(&mut self, path: &str) -> Result<(), String> {
        let full = self.resolve(path);

        let target = match self.backend.as_mut() {
            Some(Backend::Root(root)) => {
                let real = root.realpath(&full).or_else(|_| root.realpath(path))?;
                let stat = root.stat(&real)?;
                if !stat.is_dir() {
                    return Err(format!("{full} — не каталог"));
                }
                real
            }
            Some(Backend::Sftp(sftp)) => {
                let mut target = full.clone();
                let mut opened = sftp.opendir(Path::new(&target)).is_ok();
                if !opened && full != path {
                    // Запасной вариант: сервер мог разрешить путь относительно
                    // своего рабочего каталога.
                    if sftp.opendir(Path::new(path)).is_ok() {
                        target = path.to_string();
                        opened = true;
                    }
                }
                if !opened {
                    // Различаем «это файл» и «каталог недоступен», чтобы
                    // сообщение было понятным.
                    if let Ok(stat) = sftp.stat(Path::new(&full)) {
                        let is_file = stat
                            .perm
                            .map(|mode| {
                                let kind = mode & 0o170000;
                                kind != 0 && kind != 0o040000
                            })
                            .unwrap_or(false);
                        if is_file {
                            return Err(format!("{full} — не каталог"));
                        }
                    }
                    return Err(format!("не удалось открыть каталог {full}"));
                }

                // Канонический путь: корректно обрабатываем «..» и
                // символические ссылки, чтобы дальнейшие переходы строились
                // от реального каталога.
                if let Ok(real) = sftp.realpath(Path::new(&target)) {
                    let real = real.to_string_lossy().into_owned();
                    if !real.is_empty() {
                        target = real;
                    }
                }
                target
            }
            None => return Err("SFTP-сессия не открыта".to_string()),
        };

        self.remote_dir = target;
        self.dir_cache.clear();
        Ok(())
    }

    /// Подняться на уровень выше.
    pub fn cd_up(&mut self) -> Result<(), String> {
        let current = self.remote_path();
        let parent = match current.rfind('/') {
            Some(0) => "/".to_string(),
            Some(i) => current[..i].to_string(),
            None => "/".to_string(),
        };
        self.cd(&parent)
    }

    /// Список файлов удалённого каталога.
    pub fn remote_list(&mut self) -> Result<Vec<Entry>, String> {
        if let Some(Backend::Root(root)) = self.backend.as_mut() {
            return root.list_dir(&self.remote_dir);
        }

        let mut out: Vec<Entry> = Vec::new();
        // Объекты, тип которых сервер не сообщил: проверим их отдельно.
        let mut unknown: Vec<(usize, String)> = Vec::new();
        let remote_dir = self.remote_dir.clone();

        {
            let sftp = self.sftp()?;
            for entry in sftp
                .readdir(Path::new(&remote_dir))
                .map_err(|e| e.to_string())?
            {
                let (path, stat) = entry;
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if name.is_empty() || name == "." || name == ".." {
                    continue;
                }
                if Self::type_unknown(stat.perm) {
                    let full = Path::new(&self.remote_dir)
                        .join(&name)
                        .to_string_lossy()
                        .into_owned();
                    unknown.push((out.len(), full));
                }
                out.push(Entry {
                    name,
                    is_dir: Self::is_dir_mode(stat.perm),
                    size: stat.size.unwrap_or(0),
                    modified: stat.mtime.unwrap_or(0) as i64,
                });
            }
        }

        // Сервер не присылает тип объекта — определяем каталог по
        // возможности его открыть. Результат кэшируем, чтобы не делать
        // лишних запросов при каждом обновлении списка.
        if !unknown.is_empty() {
            let cache = self.dir_cache.clone();
            let mut probes = Vec::new();
            {
                let sftp = self.sftp()?;
                for (idx, full) in unknown {
                    let is_dir = match cache.get(&full) {
                        Some(cached) => *cached,
                        None => {
                            let probe = sftp.opendir(Path::new(&full)).is_ok();
                            probes.push((full, probe));
                            probe
                        }
                    };
                    if let Some(entry) = out.get_mut(idx) {
                        entry.is_dir = is_dir;
                    }
                }
            }
            for (full, probe) in probes {
                self.dir_cache.insert(full, probe);
            }
        }

        // Сначала каталоги, затем файлы — как в файловом менеджере.
        out.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(out)
    }

    /// Загрузка файла на сервер.
    pub fn upload(&mut self, local: &Path, remote_name: &str) -> Result<(), String> {
        self.upload_with_progress(local, remote_name, &mut |_, _| {})
    }

    /// Загрузка с отчётом о прогрессе (байты передано / всего).
    pub fn upload_with_progress(
        &mut self,
        local: &Path,
        remote_name: &str,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        let remote = Path::new(&self.remote_dir).join(remote_name);
        match self.backend.as_mut() {
            Some(Backend::Root(root)) => root.upload(local, &remote.to_string_lossy(), progress),
            Some(Backend::Sftp(sftp)) => {
                let total = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
                let mut input = std::fs::File::open(local)
                    .map_err(|e| format!("открытие {}: {e}", local.display()))?;
                let mut output = sftp
                    .create(&remote)
                    .map_err(|e| format!("создание {remote_name}: {e}"))?;
                let mut buf = vec![0u8; 64 * 1024];
                let mut done = 0u64;
                loop {
                    let n = input
                        .read(&mut buf)
                        .map_err(|e| format!("чтение {}: {e}", local.display()))?;
                    if n == 0 {
                        break;
                    }
                    output
                        .write_all(&buf[..n])
                        .map_err(|e| format!("запись {remote_name}: {e}"))?;
                    done = done.saturating_add(n as u64);
                    progress(done, total);
                }
                Ok(())
            }
            None => Err("SFTP-сессия не открыта".to_string()),
        }
    }

    /// Скачивание файла с сервера.
    pub fn download(&mut self, remote_name: &str, local: &Path) -> Result<(), String> {
        self.download_with_progress(remote_name, local, &mut |_, _| {})
    }

    /// Скачивание с отчётом о прогрессе.
    pub fn download_with_progress(
        &mut self,
        remote_name: &str,
        local: &Path,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        let remote = Path::new(&self.remote_dir).join(remote_name);
        match self.backend.as_mut() {
            Some(Backend::Root(root)) => root.download(&remote.to_string_lossy(), local, progress),
            Some(Backend::Sftp(sftp)) => {
                let total = sftp.stat(&remote).ok().and_then(|s| s.size).unwrap_or(0);
                let mut input = sftp
                    .open(&remote)
                    .map_err(|e| format!("открытие {remote_name}: {e}"))?;
                let mut output = std::fs::File::create(local)
                    .map_err(|e| format!("создание {}: {e}", local.display()))?;
                let mut buf = vec![0u8; 64 * 1024];
                let mut done = 0u64;
                loop {
                    let n = input
                        .read(&mut buf)
                        .map_err(|e| format!("чтение {remote_name}: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    output
                        .write_all(&buf[..n])
                        .map_err(|e| format!("запись {}: {e}", local.display()))?;
                    done = done.saturating_add(n as u64);
                    progress(done, total);
                }
                Ok(())
            }
            None => Err("SFTP-сессия не открыта".to_string()),
        }
    }

    /// Создание папки на сервере.
    pub fn mkdir(&mut self, name: &str) -> Result<(), String> {
        let path = Path::new(&self.remote_dir).join(name);
        match self.backend.as_mut() {
            Some(Backend::Root(root)) => root.mkdir(&path.to_string_lossy()),
            Some(Backend::Sftp(sftp)) => sftp
                .mkdir(&path, 0o755)
                .map_err(|e| format!("создание {name}: {e}")),
            None => Err("SFTP-сессия не открыта".to_string()),
        }
    }

    /// Переименование объекта на сервере.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        let src = Path::new(&self.remote_dir).join(from);
        let dst = Path::new(&self.remote_dir).join(to);
        match self.backend.as_mut() {
            Some(Backend::Root(root)) => {
                root.rename(&src.to_string_lossy(), &dst.to_string_lossy())
            }
            Some(Backend::Sftp(sftp)) => sftp
                .rename(&src, &dst, None)
                .map_err(|e| format!("переименование {from}: {e}")),
            None => Err("SFTP-сессия не открыта".to_string()),
        }
    }

    /// Удаление объекта на сервере.
    pub fn remove(&mut self, name: &str) -> Result<(), String> {
        let path = Path::new(&self.remote_dir).join(name);
        match self.backend.as_mut() {
            Some(Backend::Root(root)) => root.remove(&path.to_string_lossy()),
            Some(Backend::Sftp(sftp)) => {
                let is_dir = sftp
                    .lstat(&path)
                    .ok()
                    .and_then(|s| s.perm)
                    .map(|mode| (mode & 0o170000) == 0o040000)
                    .unwrap_or(false);
                if is_dir {
                    sftp.rmdir(&path)
                        .map_err(|e| format!("удаление {name}: {e}"))
                } else {
                    sftp.unlink(&path)
                        .map_err(|e| format!("удаление {name}: {e}"))
                }
            }
            None => Err("SFTP-сессия не открыта".to_string()),
        }
    }

    /// Текущий backend работает от root.
    pub fn is_root(&self) -> bool {
        matches!(self.backend, Some(Backend::Root(_)))
    }

    /// Переключает существующую SSH-сессию на SFTP от root.
    ///
    /// Отдельный `sftp-server` запускается через sudo/su в новом канале; сама
    /// SSH-сессия и проверка ключа хоста повторно не выполняются. Это важно
    /// для сценария заказчика: вход обычным администратором, затем `su`/sudo
    /// и доступ ко всем каталогам, включая `/root`.
    pub fn use_root(&mut self, password: Option<&str>) -> Result<(), String> {
        let mut root = {
            let session = self.session.as_ref().ok_or("SSH-сессия не открыта")?;
            RootSftp::connect(session, password)?
        };
        let dir = root
            .realpath("/root")
            .unwrap_or_else(|_| "/root".to_string());
        self.backend = Some(Backend::Root(root));
        self.remote_dir = dir;
        self.dir_cache.clear();
        Ok(())
    }

    /// Возвращает обычный SFTP от имени вошедшего пользователя.
    pub fn use_user(&mut self) -> Result<(), String> {
        let (sftp, dir) = {
            let session = self.session.as_ref().ok_or("SSH-сессия не открыта")?;
            let sftp = session.sftp().map_err(|e| e.to_string())?;
            let dir = sftp
                .realpath(Path::new("."))
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| "/".to_string());
            (sftp, dir)
        };
        self.backend = Some(Backend::Sftp(sftp));
        self.remote_dir = dir;
        self.dir_cache.clear();
        Ok(())
    }

    /// Читает удалённый файл как UTF-8 для встроенного просмотрщика.
    pub fn read_text(&mut self, name: &str) -> Result<String, String> {
        let remote = Path::new(&self.remote_dir).join(name);
        let bytes = match self.backend.as_mut() {
            Some(Backend::Root(root)) => {
                root.read_file(&remote.to_string_lossy(), MAX_TEXT_FILE)?
            }
            Some(Backend::Sftp(sftp)) => {
                let size = sftp.stat(&remote).ok().and_then(|s| s.size).unwrap_or(0);
                if size > MAX_TEXT_FILE as u64 {
                    return Err(format!(
                        "Файл {name} слишком большой для просмотра/правки ({} байт, максимум {})",
                        size, MAX_TEXT_FILE
                    ));
                }
                let file = sftp
                    .open(&remote)
                    .map_err(|e| format!("открытие {name}: {e}"))?;
                let mut bytes = Vec::new();
                file.take(MAX_TEXT_FILE as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| format!("чтение {name}: {e}"))?;
                if bytes.len() > MAX_TEXT_FILE {
                    return Err(format!("Файл {name} слишком большой для просмотра/правки"));
                }
                bytes
            }
            None => return Err("SFTP-сессия не открыта".to_string()),
        };
        String::from_utf8(bytes).map_err(|_| format!("{name}: файл не является текстом UTF-8"))
    }

    /// Сохраняет текст в удалённый файл (перезаписывает содержимое).
    pub fn write_text(&mut self, name: &str, text: &str) -> Result<(), String> {
        let remote = Path::new(&self.remote_dir).join(name);
        let data = text.as_bytes();
        match self.backend.as_mut() {
            Some(Backend::Root(root)) => root.write_file(&remote.to_string_lossy(), data),
            Some(Backend::Sftp(sftp)) => {
                let mut file = sftp
                    .create(&remote)
                    .map_err(|e| format!("создание {name}: {e}"))?;
                file.write_all(data)
                    .and_then(|_| file.flush())
                    .map_err(|e| format!("запись {name}: {e}"))
            }
            None => Err("SFTP-сессия не открыта".to_string()),
        }
    }

    /// Копирование файла на сервере (в пределах текущего каталога).
    pub fn copy(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.copy_with_progress(from, to, &mut |_, _| {})
    }

    /// Копирование с отчётом о прогрессе.
    pub fn copy_with_progress(
        &mut self,
        from: &str,
        to: &str,
        progress: &mut dyn FnMut(u64, u64),
    ) -> Result<(), String> {
        let src = Path::new(&self.remote_dir).join(from);
        let dst = Path::new(&self.remote_dir).join(to);
        match self.backend.as_mut() {
            Some(Backend::Root(root)) => {
                root.copy(&src.to_string_lossy(), &dst.to_string_lossy(), progress)
            }
            Some(Backend::Sftp(sftp)) => {
                let total = sftp.stat(&src).ok().and_then(|s| s.size).unwrap_or(0);
                let mut input = sftp.open(&src).map_err(|e| format!("чтение {from}: {e}"))?;
                let mut output = sftp
                    .create(&dst)
                    .map_err(|e| format!("создание {to}: {e}"))?;
                let mut buf = vec![0u8; 64 * 1024];
                let mut done = 0u64;
                loop {
                    let n = input
                        .read(&mut buf)
                        .map_err(|e| format!("чтение {from}: {e}"))?;
                    if n == 0 {
                        break;
                    }
                    output
                        .write_all(&buf[..n])
                        .map_err(|e| format!("запись {to}: {e}"))?;
                    done = done.saturating_add(n as u64);
                    progress(done, total);
                }
                Ok(())
            }
            None => Err("SFTP-сессия не открыта".to_string()),
        }
    }
}

/// Содержимое локального каталога.
pub fn local_list(dir: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let meta = entry.metadata().ok();
            out.push(Entry {
                name,
                is_dir: meta.as_ref().map(|m| m.is_dir()).unwrap_or(false),
                size: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                modified: meta
                    .as_ref()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0),
            });
        }
    }
    out.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::profile::{RdpOptions, SshOptions, VncOptions};
    use crate::models::Protocol;
    use crate::protocols::ssh::HostKeyConfig;
    use secrecy::SecretString;

    /// Временный known_hosts: тест не должен трогать файл пользователя.
    struct TempKnownHosts(PathBuf);

    impl Drop for TempKnownHosts {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// Профиль тестового SFTP-сервера.
    fn test_profile() -> Profile {
        Profile {
            id: 0,
            name: "test".to_string(),
            protocol: Protocol::Ssh,
            host: "127.0.0.1".to_string(),
            port: 2222,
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
            rdp_options: RdpOptions::default(),
            vnc_options: VncOptions::default(),
            ssh_options: SshOptions::default(),
            created_at: 0,
            updated_at: 0,
            last_connected_at: None,
        }
    }

    /// SFTP: в каталог можно войти по имени — путь строится от текущего
    /// каталога сервера, а не от его рабочего каталога.
    ///
    /// Требует SSH-сервера на `127.0.0.1:2222`; без него тест пропускается.
    #[test]
    fn enters_remote_directory() {
        if std::net::TcpStream::connect("127.0.0.1:2222").is_err() {
            eprintln!("SSH-сервер на 127.0.0.1:2222 недоступен — тест пропущен");
            return;
        }

        let known_hosts = TempKnownHosts(std::env::temp_dir().join(format!(
            "remotix-sftp-known-hosts-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        )));
        let host_key = HostKeyConfig {
            known_hosts: known_hosts.0.clone(),
            accept_new: true,
            verifier: None,
        };
        let profile = test_profile();
        let mut panel = SftpPanel::new_with_host_key(&profile, None, &host_key)
            .expect("подключение к SFTP-серверу");

        // Начальный каталог — абсолютный путь.
        let start = panel.remote_path();
        assert!(
            start.starts_with('/'),
            "начальный путь должен быть абсолютным: {start}"
        );

        // Ищем каталог, в который можно войти.
        let listing = panel.remote_list().expect("список удалённого каталога");
        let Some(dir) = listing.iter().find(|e| e.is_dir) else {
            eprintln!("в домашнем каталоге нет подкаталогов — тест пропущен");
            return;
        };

        panel.cd(&dir.name).expect("вход в каталог на сервере");
        let current = panel.remote_path();
        assert!(
            current.starts_with('/'),
            "после входа путь должен остаться абсолютным: {current}"
        );
        assert!(
            current != start,
            "после входа путь должен измениться: {current} == {start}"
        );
        assert!(
            current.ends_with(&dir.name),
            "в пути должно быть имя каталога: {current}"
        );

        // На уровень выше — снова абсолютный путь.
        panel.cd_up().expect("переход в родительский каталог");
        assert_eq!(panel.remote_path(), start);
    }

    /// SFTP через бастион: сессия к целевому узлу открывается внутри канала
    /// `direct-tcpip`. Бастион и цель — один и тот же sshd.
    #[test]
    fn connects_through_bastion() {
        if std::net::TcpStream::connect("127.0.0.1:2222").is_err() {
            eprintln!("SSH-сервер на 127.0.0.1:2222 недоступен — тест пропущен");
            return;
        }

        let known_hosts = TempKnownHosts(std::env::temp_dir().join(format!(
            "remotix-sftp-bastion-known-hosts-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        )));
        let host_key = HostKeyConfig {
            known_hosts: known_hosts.0.clone(),
            accept_new: true,
            verifier: None,
        };
        let bastion = test_profile();
        let profile = test_profile();
        let mut panel = SftpPanel::new_with_host_key(&profile, Some(&bastion), &host_key)
            .expect("подключение к SFTP через бастион");

        assert!(
            panel.remote_path().starts_with('/'),
            "начальный путь должен быть абсолютным: {}",
            panel.remote_path()
        );
        panel
            .remote_list()
            .expect("список удалённого каталога через бастион");
    }

    /// SFTP под Windows отдаёт абсолютные пути с буквой диска — такие пути
    /// не должны склеиваться с текущим каталогом.
    #[test]
    fn resolves_windows_and_unix_absolute_paths() {
        let panel = SftpPanel {
            local_dir: PathBuf::from("/tmp"),
            remote_dir: "C:/Users/tester".to_string(),
            session: None,
            backend: None,
            dir_cache: HashMap::new(),
        };
        assert_eq!(panel.resolve("C:/"), "C:/");
        assert_eq!(panel.resolve("C:\\Windows"), "C:\\Windows");
        assert_eq!(panel.resolve("Documents"), "C:/Users/tester/Documents");
        assert_eq!(panel.resolve("C:/Users"), "C:/Users");

        let unix = SftpPanel {
            local_dir: PathBuf::from("/tmp"),
            remote_dir: "/home/tester".to_string(),
            session: None,
            backend: None,
            dir_cache: HashMap::new(),
        };
        assert_eq!(unix.resolve("/"), "/");
        assert_eq!(unix.resolve("/etc"), "/etc");
        assert_eq!(unix.resolve("docs"), "/home/tester/docs");
    }

    /// Живой тест root-режима: `su -c sftp-server` и доступ к `/root`.
    ///
    /// Запускается вручную с паролем root:
    /// `REMOTIX_TEST_ROOT_PASSWORD=... cargo test -- --ignored root_sftp`.
    #[test]
    #[ignore = "нужен sshd на 127.0.0.1:2222 и пароль root в REMOTIX_TEST_ROOT_PASSWORD"]
    fn root_sftp_reaches_root_directory() {
        if std::net::TcpStream::connect("127.0.0.1:2222").is_err() {
            eprintln!("SSH-сервер на 127.0.0.1:2222 недоступен — тест пропущен");
            return;
        }
        let Ok(root_password) = std::env::var("REMOTIX_TEST_ROOT_PASSWORD") else {
            eprintln!("REMOTIX_TEST_ROOT_PASSWORD не задан — тест пропущен");
            return;
        };

        let known_hosts = TempKnownHosts(std::env::temp_dir().join(format!(
            "remotix-sftp-root-known-hosts-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        )));
        let host_key = HostKeyConfig {
            known_hosts: known_hosts.0.clone(),
            accept_new: true,
            verifier: None,
        };
        let mut profile = test_profile();
        // Сценарий заказчика: сначала вход обычным администратором, затем
        // повышение до root уже поверх открытой SSH-сессии.
        profile.ssh_options.su_to_root = false;
        profile.root_password = Some(SecretString::from(root_password));

        let mut panel =
            SftpPanel::new_with_host_key(&profile, None, &host_key).expect("SFTP администратора");
        assert!(!panel.is_root(), "до повышения backend должен быть обычным");
        assert_ne!(panel.remote_path(), "/root");

        panel
            .use_root(profile.root_password.as_ref().map(|p| p.expose_secret()))
            .expect("переключение SFTP на root");
        assert!(panel.is_root(), "после повышения backend должен быть root");
        assert_eq!(panel.remote_path(), "/root");

        let dir = format!("remotix-test-{}", std::process::id());
        panel.mkdir(&dir).expect("создание каталога в /root");
        panel.cd(&dir).expect("вход в каталог /root");
        assert!(panel.remote_path().ends_with(&dir));

        let local = std::env::temp_dir().join(format!("{dir}.txt"));
        std::fs::write(&local, b"root sftp").expect("временный файл");
        panel.upload(&local, "probe.txt").expect("загрузка в /root");
        assert_eq!(
            panel.read_text("probe.txt").expect("просмотр из /root"),
            "root sftp"
        );

        panel
            .write_text("probe.txt", "root sftp edited")
            .expect("правка файла в /root");
        assert_eq!(
            panel.read_text("probe.txt").expect("повторный просмотр"),
            "root sftp edited"
        );

        panel
            .rename("probe.txt", "renamed.txt")
            .expect("переименование в /root");
        panel
            .copy("renamed.txt", "copied.txt")
            .expect("копирование в /root");
        assert_eq!(
            panel.read_text("copied.txt").expect("просмотр копии"),
            "root sftp edited"
        );

        let downloaded = std::env::temp_dir().join(format!("{dir}.down"));
        panel
            .download("renamed.txt", &downloaded)
            .expect("скачивание из /root");
        assert_eq!(
            std::fs::read(&downloaded).expect("прочитанный файл"),
            b"root sftp edited"
        );
        panel.remove("renamed.txt").expect("удаление файла");
        panel.remove("copied.txt").expect("удаление копии");
        panel.cd_up().expect("выход из каталога");
        panel.remove(&dir).expect("удаление каталога");

        panel.use_user().expect("возврат к SFTP администратора");
        assert!(
            !panel.is_root(),
            "после возврата backend должен быть обычным"
        );
        assert_ne!(panel.remote_path(), "/root");

        let _ = std::fs::remove_file(local);
        let _ = std::fs::remove_file(downloaded);
    }
}
