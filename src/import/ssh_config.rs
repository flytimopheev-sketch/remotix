//! Разбор `~/.ssh/config`.
//!
//! Поддерживаются директивы, которые влияют на SSH-профиль Remotix:
//! `Host`, `HostName`, `User`, `Port`, `IdentityFile`, `Include`,
//! `ProxyJump`/`ProxyCommand`, `ServerAliveInterval`, `ForwardAgent`,
//! `RemoteCommand` и `LocalForward`/`RemoteForward`/`DynamicForward`.
//! Шаблоны (`Host *`) и `Match` не создают профилей: для них нет конкретного
//! сервера. `ProxyJump` импортируется как отдельный профиль-бастион, на
//! который ссылается основной профиль.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::import::normalize::{ImportPreview, Source};
use crate::models::{NewProfile, Protocol, SshForward, SshForwardKind, SshOptions};

/// Путь к пользовательскому конфигу SSH.
pub fn default_path() -> PathBuf {
    crate::config::home_dir().join(".ssh").join("config")
}

/// Разбирает `~/.ssh/config`.
pub fn scan_default() -> Result<ImportPreview, String> {
    parse_file(&default_path())
}

/// Разбирает файл и рекурсивно подключённые через `Include` файлы.
pub fn parse_file(path: &Path) -> Result<ImportPreview, String> {
    if !path.exists() {
        return Err(format!("Файл не найден: {}", path.display()));
    }
    let mut context = Context::new();
    context
        .parse_file(path)
        .map_err(|e| format!("не удалось прочитать {}: {e}", path.display()))?;
    context.finish();
    Ok(context.preview)
}

/// Разбирает уже прочитанный текст. Нужен для тестов и для `Include`.
pub fn parse_text(text: &str, origin: &str) -> ImportPreview {
    let mut context = Context::new();
    context.parse_text(text, Path::new(origin));
    context.finish();
    context.preview
}

struct Context {
    preview: ImportPreview,
    visited: HashSet<PathBuf>,
    depth: usize,
    /// Параметры уже разобранных Host-блоков: нужны, если `ProxyJump`
    /// ссылается на бастион, объявленный ниже по файлу (шаблоны собираются
    /// до создания профилей, поэтому порядок Host не важен).
    templates: HashMap<String, HostTemplate>,
    /// Имена уже добавленных профилей-бастионов, чтобы не дублировать их при
    /// нескольких Host с одним и тем же ProxyJump.
    bastions: HashSet<String>,
    /// Разобранные Host-блоки, ещё не превращённые в профили: создание
    /// отложено до конца разбора, чтобы разрешить ProxyJump по имени.
    pending: Vec<PendingBlock>,
}

impl Context {
    fn new() -> Self {
        Self {
            preview: ImportPreview::default(),
            visited: HashSet::new(),
            depth: 0,
            templates: HashMap::new(),
            bastions: HashSet::new(),
            pending: Vec::new(),
        }
    }
}

/// Host-блок, ждущий превращения в профиль(и).
struct PendingBlock {
    origin: String,
    block: Block,
}

#[derive(Clone, Default)]
struct HostTemplate {
    host_name: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity: Option<String>,
}

#[derive(Clone, Debug)]
struct ProxyJump {
    user: Option<String>,
    host: String,
    /// Явно указанный порт; `None` — берётся из шаблона Host или 22.
    port: Option<u16>,
}

#[derive(Default)]
struct Block {
    patterns: Vec<String>,
    host_name: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    identity: Option<String>,
    extra_identities: usize,
    proxy_jump: Option<ProxyJump>,
    keepalive_interval: Option<u32>,
    use_agent: Option<bool>,
    connect_command: Option<String>,
    forwards: Vec<SshForward>,
}

impl Context {
    fn parse_file(&mut self, path: &Path) -> std::io::Result<()> {
        if self.depth > 8 {
            self.preview
                .note("Слишком глубокая вложенность Include — разбор остановлен");
            return Ok(());
        }
        let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if !self.visited.insert(canonical) {
            self.preview
                .note(format!("Циклический Include пропущен: {}", path.display()));
            return Ok(());
        }

        let text = std::fs::read_to_string(path)?;
        self.depth += 1;
        self.parse_text(&text, path);
        self.depth -= 1;
        Ok(())
    }

    fn parse_text(&mut self, text: &str, origin: &Path) {
        let mut block = Block::default();
        let mut in_match = false;
        let origin_text = origin.display().to_string();

        for raw_line in text.lines() {
            let line = strip_comment(raw_line).trim();
            if line.is_empty() {
                continue;
            }
            let Some((key, value)) = split_key_value(line) else {
                continue;
            };
            let key_lower = key.to_ascii_lowercase();

            if key_lower == "host" {
                self.flush(&mut block, &origin_text);
                in_match = false;
                block.patterns = value
                    .split_whitespace()
                    .map(unquote)
                    .filter(|p| !p.is_empty())
                    .collect();
                if block.patterns.is_empty() {
                    self.preview
                        .note(format!("{origin_text}: пустая директива Host"));
                }
                continue;
            }

            if key_lower == "match" {
                self.flush(&mut block, &origin_text);
                in_match = true;
                self.preview.note(format!(
                    "{origin_text}: блок Match пропущен (условные правила не импортируются)"
                ));
                continue;
            }

            if key_lower == "include" {
                // Include не сбрасывает текущий Host: строки после него в
                // основном файле всё ещё относятся к этому блоку. Параметры
                // без Host внутри включённого файла не переносим — это
                // отдельный контекст.
                for include in expand_include(value, origin) {
                    if include.exists() {
                        if let Err(e) = self.parse_file(&include) {
                            self.preview
                                .note(format!("Include {} не прочитан: {e}", include.display()));
                        }
                    } else {
                        self.preview
                            .note(format!("Include не найден: {}", include.display()));
                    }
                }
                continue;
            }

            if in_match || block.patterns.is_empty() {
                continue;
            }

            match key_lower.as_str() {
                "hostname" => block.host_name = non_empty(unquote(value)),
                "user" => block.user = non_empty(unquote(value)),
                "port" => match value.trim().parse::<u16>() {
                    Ok(port) if port > 0 => block.port = Some(port),
                    _ => self.preview.note(format!(
                        "{origin_text}: некорректный Port «{}» — будет 22",
                        value.trim()
                    )),
                },
                "identityfile" => {
                    if let Some(path) = non_empty(unquote(value)) {
                        if block.identity.is_none() {
                            block.identity = Some(path);
                        } else {
                            block.extra_identities += 1;
                        }
                    }
                }
                "proxyjump" => {
                    let value = unquote(value);
                    if !value.is_empty() && !value.eq_ignore_ascii_case("none") {
                        match parse_proxy_jump(&value) {
                            Some(jump) => block.proxy_jump = Some(jump),
                            None => self
                                .preview
                                .note(format!("{origin_text}: ProxyJump «{value}» не распознан")),
                        }
                    }
                }
                "proxycommand" => {
                    let value = unquote(value);
                    if !value.is_empty() && !value.eq_ignore_ascii_case("none") {
                        if let Some(jump) = parse_proxy_command(&value) {
                            block.proxy_jump = Some(jump);
                        } else {
                            // Не отбрасываем профиль: чаще всего прямое
                            // подключение тоже работает, а причина остаётся
                            // видимой в предпросмотре.
                            self.preview.note(format!(
                                "{origin_text}: ProxyCommand «{value}» не сведён к ProxyJump; \
                                 профиль импортируется без бастиона"
                            ));
                        }
                    }
                }
                "serveraliveinterval" => match value.trim().parse::<u32>() {
                    Ok(seconds) => block.keepalive_interval = Some(seconds),
                    Err(_) => self.preview.note(format!(
                        "{origin_text}: некорректный ServerAliveInterval «{}»",
                        value.trim()
                    )),
                },
                "forwardagent" => {
                    block.use_agent = Some(matches!(
                        value.trim().to_ascii_lowercase().as_str(),
                        "yes" | "true" | "on"
                    ));
                }
                "remotecommand" => {
                    block.connect_command = non_empty(unquote(value));
                }
                "localforward" | "remoteforward" | "dynamicforward" => {
                    let kind = if key_lower == "localforward" {
                        SshForwardKind::Local
                    } else if key_lower == "remoteforward" {
                        SshForwardKind::Remote
                    } else {
                        SshForwardKind::Dynamic
                    };
                    match parse_forward_directive(kind, value) {
                        Ok(forward) => block.forwards.push(forward),
                        Err(e) => self.preview.note(format!(
                            "{origin_text}: {key} «{}» пропущена: {e}",
                            value.trim()
                        )),
                    }
                }
                _ => {}
            }
        }

        self.flush(&mut block, &origin_text);
    }

    /// Откладывает блок: профили создаются в [`Context::finish`], когда
    /// известны все Host-блоки файла (нужно для разрешения `ProxyJump`).
    fn flush(&mut self, block: &mut Block, origin: &str) {
        let block = std::mem::take(block);
        if block.patterns.is_empty() {
            return;
        }
        self.pending.push(PendingBlock {
            origin: origin.to_string(),
            block,
        });
    }

    /// Итоговый проход: сначала собирает шаблоны Host-блоков, затем
    /// создаёт профили (включая профили-бастионы для `ProxyJump`).
    fn finish(&mut self) {
        let pending = std::mem::take(&mut self.pending);

        // Шаблоны: параметры Host-блоков, на которые может сослаться
        // ProxyJump, объявленный в другом месте файла.
        let mut declared: HashSet<String> = HashSet::new();
        for item in &pending {
            let block = &item.block;
            if block.patterns.is_empty() {
                continue;
            }
            let template = HostTemplate {
                host_name: block.host_name.clone(),
                user: block.user.clone(),
                port: block.port,
                identity: block.identity.clone(),
            };
            for pattern in &block.patterns {
                let name = pattern.trim();
                if name.is_empty() {
                    continue;
                }
                declared.insert(name.to_string());
                self.templates
                    .entry(name.to_string())
                    .or_insert_with(|| template.clone());
            }
        }

        for item in pending {
            self.emit_block(item.block, &item.origin, &declared);
        }
    }

    /// Создаёт профили из отложенного Host-блока, при необходимости
    /// добавляя профиль-бастион для `ProxyJump`.
    fn emit_block(&mut self, block: Block, origin: &str, declared: &HashSet<String>) {
        if block.patterns.is_empty() {
            return;
        }

        // Бастион создаётся до основных профилей, чтобы при подтверждении
        // импорта он уже был в списке кандидатов.
        let bastion_ref = block
            .proxy_jump
            .as_ref()
            .map(|jump| self.ensure_bastion(jump, origin, declared));

        for pattern in &block.patterns {
            let name = pattern.trim().to_string();
            if name.is_empty() {
                continue;
            }
            if name.contains('*') || name.contains('?') || name.contains('!') || name.contains('%')
            {
                self.preview.skip(
                    Source::SshConfig,
                    name,
                    "шаблон или динамическое имя Host — конкретный сервер не определён",
                );
                continue;
            }

            let host = block.host_name.clone().unwrap_or_else(|| name.clone());
            if host.contains('%') {
                self.preview.skip(
                    Source::SshConfig,
                    name,
                    "динамический HostName (%) не поддерживается",
                );
                continue;
            }

            let mut ssh_options = SshOptions::default();
            if let Some(seconds) = block.keepalive_interval {
                ssh_options.keepalive_interval = seconds;
            }
            if let Some(use_agent) = block.use_agent {
                ssh_options.use_agent = use_agent;
            }
            if let Some(command) = &block.connect_command {
                ssh_options.connect_command = command.clone();
            }
            ssh_options.forwards = block.forwards.clone();

            let profile = NewProfile {
                name: name.clone(),
                protocol: Some(Protocol::Ssh),
                host,
                port: block.port.unwrap_or(22),
                username: block.user.clone(),
                ssh_key_path: block.identity.clone(),
                bastion_ref: bastion_ref.clone(),
                ssh_options,
                ..Default::default()
            };
            self.preview
                .push(Source::SshConfig, format!("{origin}: Host {name}"), profile);
        }

        if block.extra_identities > 0 {
            self.preview.note(format!(
                "{origin}: для Host {} использован первый IdentityFile, остальные ({}) не импортированы",
                block.patterns.join(", "),
                block.extra_identities
            ));
        }
    }

    /// Возвращает имя профиля-бастиона, создавая его при необходимости.
    ///
    /// Если `Host <имя>` уже объявлен в файле, бастион создаётся своим
    /// блоком — здесь только запоминается имя для ссылки.
    fn ensure_bastion(
        &mut self,
        jump: &ProxyJump,
        origin: &str,
        declared: &HashSet<String>,
    ) -> String {
        let template = self.templates.get(&jump.host).cloned();
        let declared_elsewhere = declared.contains(&jump.host);

        let bastion_name = jump.host.clone();
        if !declared_elsewhere && !self.bastions.contains(&bastion_name) {
            self.bastions.insert(bastion_name.clone());
            let host = template
                .as_ref()
                .and_then(|t| t.host_name.clone())
                .unwrap_or_else(|| jump.host.clone());
            let bastion = NewProfile {
                name: bastion_name.clone(),
                protocol: Some(Protocol::Ssh),
                host,
                port: jump
                    .port
                    .or_else(|| template.as_ref().and_then(|t| t.port))
                    .unwrap_or(22),
                username: jump
                    .user
                    .clone()
                    .or_else(|| template.as_ref().and_then(|t| t.user.clone())),
                ssh_key_path: template.as_ref().and_then(|t| t.identity.clone()),
                ..Default::default()
            };
            self.preview.push(
                Source::SshConfig,
                format!("{origin}: ProxyJump {bastion_name}"),
                bastion,
            );
        }
        bastion_name
    }
}

/// Убирает комментарий `#`, не трогая `#` внутри кавычек.
fn strip_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    for (index, ch) in line.char_indices() {
        match ch {
            '\'' | '"' => {
                if quote == Some(ch) {
                    quote = None;
                } else if quote.is_none() {
                    quote = Some(ch);
                }
            }
            '#' if quote.is_none() => return &line[..index],
            _ => {}
        }
    }
    line
}

/// Делит строку на ключ и значение (`Key value` или `Key=value`).
fn split_key_value(line: &str) -> Option<(&str, &str)> {
    let index = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let key = line[..index].trim();
    if key.is_empty() {
        return None;
    }
    let value = line[index..]
        .trim_start_matches(|c: char| c.is_whitespace() || c == '=')
        .trim();
    Some((key, value))
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 {
        let first = value.chars().next().unwrap_or('\0');
        let last = value.chars().last().unwrap_or('\0');
        if (first == '"' && last == '"') || (first == '\'' && last == '\'') {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

fn non_empty(value: String) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value)
    }
}

/// Разбирает значение `ProxyJump`: `host`, `user@host`, `host:port`,
/// `user@host:port`, а также список через запятую (берётся первый прыжок).
///
/// Возвращает `None`, если значение не похоже на прыжок (например,
/// `ProxyCommand`-подобная строка с пробелами и ключами).
fn parse_proxy_jump(value: &str) -> Option<ProxyJump> {
    let first = value.split(',').next()?.trim();
    if first.is_empty() || first.contains(char::is_whitespace) {
        return None;
    }
    // Отбрасываем scp-подобные префиксы вида ssh://.
    let spec = first.strip_prefix("ssh://").unwrap_or(first);

    let (user, host_spec) = match spec.split_once('@') {
        Some((user, rest)) => (Some(user.to_string()), rest),
        None => (None, spec),
    };

    let (host, port) = if let Some(rest) = host_spec.strip_prefix('[') {
        // [IPv6]:port
        let end = rest.find(']')?;
        let host = rest[..end].to_string();
        let port = rest[end + 1..]
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok());
        (host, port)
    } else {
        match host_spec.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => {
                let port = port.parse::<u16>().ok()?;
                (host.to_string(), Some(port))
            }
            Some(_) => {
                // Без скобок IPv6 неоднозначен — считаем всю строку хостом.
                (host_spec.to_string(), None)
            }
            None => (host_spec.to_string(), None),
        }
    };

    if host.is_empty() {
        return None;
    }
    if let Some(user) = &user {
        if user.is_empty() {
            return None;
        }
    }

    Some(ProxyJump { user, host, port })
}

/// Сводит `ProxyCommand` к прыжку, если это `ssh`-обёртка:
/// `ssh -W host:port bastion`, `ssh bastion`, `ssh -p 2222 bastion`.
///
/// Возвращает `None` для произвольных команд (`nc`, `connect`, скриптов) —
/// такие случаи остаются без бастиона с предупреждением в предпросмотре.
fn parse_proxy_command(value: &str) -> Option<ProxyJump> {
    let mut tokens = tokenize_command(value);
    if tokens.first().map(String::as_str) != Some("ssh") {
        return None;
    }
    tokens.remove(0);

    let mut target: Option<String> = None;
    let mut port: Option<u16> = None;
    let mut user: Option<String> = None;
    let mut i = 0;
    while i < tokens.len() {
        let token = tokens[i].as_str();
        match token {
            // -W host:port: проксируем поток, цель — сама proxied-хост.
            // `%h`/`%p` — плейсхолдеры цели, порт прыжка берётся из `-p`.
            "-W" | "-w" => {
                let spec = tokens.get(i + 1)?;
                if let Some((_, spec_port)) = spec.rsplit_once(':') {
                    if !spec_port.contains('%') {
                        port = Some(spec_port.parse::<u16>().ok()?);
                    }
                }
                i += 2;
                continue;
            }
            "-p" | "-P" => {
                port = Some(tokens.get(i + 1)?.parse().ok()?);
                i += 2;
                continue;
            }
            "-l" => {
                user = tokens.get(i + 1).cloned();
                i += 2;
                continue;
            }
            flag if flag.starts_with('-') => {
                // Прочие опции ssh: одиночные без значения или с значением.
                if matches!(token, "-i" | "-F" | "-o" | "-J" | "-I" | "-c") {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
            other => {
                target = Some(other.to_string());
                i += 1;
                continue;
            }
        }
    }

    let target = target?;
    let jump = parse_proxy_jump(&target)?;
    Some(ProxyJump {
        user: jump.user.or(user),
        port: port.or(jump.port),
        ..jump
    })
}

/// Разбирает директиву `LocalForward`/`RemoteForward`/`DynamicForward`.
///
/// Синтаксис OpenSSH: `LocalForward [bind_address:]port host:port`,
/// `DynamicForward [bind_address:]port`. Значение разделяется пробелами,
/// поэтому IPv6-адресы должны быть в квадратных скобках.
fn parse_forward_directive(kind: SshForwardKind, value: &str) -> Result<SshForward, String> {
    // SshForward::parse_line ожидает строку с типом в начале — собираем её
    // заново и переиспользуем общий разбор.
    let mut line = String::new();
    line.push_str(kind.as_str());
    line.push(' ');
    line.push_str(value.trim());
    match SshForward::parse_line(&line)? {
        Some(forward) => Ok(forward),
        None => Err("пустое правило переадресации".to_string()),
    }
}

/// Разбирает команду на токены, учитывая одинарные/двойные кавычки.
fn tokenize_command(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in value.chars() {
        match ch {
            '\'' | '"' if quote.is_none() => quote = Some(ch),
            c if Some(c) == quote => quote = None,
            c if c.is_whitespace() && quote.is_none() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(ch),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// Раскрывает `~` и простые маски `*`/`?` в `Include`.
fn expand_include(value: &str, config: &Path) -> Vec<PathBuf> {
    let base = config.parent().unwrap_or_else(|| Path::new("."));
    let mut result = Vec::new();
    for token in value.split_whitespace() {
        let token = unquote(token);
        let expanded = crate::import::normalize::expand_home(&token);
        let path = PathBuf::from(expanded);
        let path = if path.is_absolute() {
            path
        } else {
            base.join(path)
        };

        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if name.contains('*') || name.contains('?') {
            if let Some(parent) = path.parent() {
                if let Ok(entries) = std::fs::read_dir(parent) {
                    let mut matches: Vec<PathBuf> = entries
                        .flatten()
                        .map(|entry| entry.path())
                        .filter(|candidate| {
                            candidate
                                .file_name()
                                .map(|n| glob_match(&name, &n.to_string_lossy()))
                                .unwrap_or(false)
                        })
                        .collect();
                    matches.sort();
                    result.extend(matches);
                }
            }
        } else {
            result.push(path);
        }
    }
    result
}

/// Простая маска для имён файлов: `*` — любая последовательность, `?` — один
/// символ. Пути каталогов уже выделены заранее.
fn glob_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; text.len() + 1]; pattern.len() + 1];
    dp[0][0] = true;
    for i in 1..=pattern.len() {
        if pattern[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=pattern.len() {
        for j in 1..=text.len() {
            dp[i][j] = match pattern[i - 1] {
                '*' => dp[i - 1][j] || dp[i][j - 1],
                '?' => dp[i - 1][j - 1],
                ch => dp[i - 1][j - 1] && ch == text[j - 1],
            };
        }
    }
    dp[pattern.len()][text.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_hosts_and_skips_patterns() {
        let text = "\
Host web
    HostName 192.0.2.10
    User admin
    Port 2222
    IdentityFile ~/.ssh/id_ed25519

Host db
    HostName db.example.org

Host *
    User root
";
        let preview = parse_text(text, "test-config");
        assert_eq!(preview.imported(), 2);
        let web = &preview.candidates[0].profile;
        assert_eq!(web.name, "web");
        assert_eq!(web.host, "192.0.2.10");
        assert_eq!(web.port, 2222);
        assert_eq!(web.username.as_deref(), Some("admin"));
        assert!(web.ssh_key_path.is_some());
        assert!(web.password.is_none());

        assert!(preview
            .skipped
            .iter()
            .any(|s| s.name == "*" && s.reason.contains("шаблон")));
    }

    #[test]
    fn proxyjump_creates_bastion_and_link() {
        let preview = parse_text(
            "Host behind\n HostName 10.0.0.5\n ProxyJump bastion\n",
            "test",
        );
        // Основной профиль + профиль-бастион.
        assert_eq!(preview.imported(), 2);
        let behind = preview
            .candidates
            .iter()
            .find(|c| c.profile.name == "behind")
            .expect("профиль behind");
        assert_eq!(behind.profile.bastion_ref.as_deref(), Some("bastion"));
        let bastion = preview
            .candidates
            .iter()
            .find(|c| c.profile.name == "bastion")
            .expect("профиль бастиона");
        assert_eq!(bastion.profile.host, "bastion");
        assert_eq!(bastion.profile.port, 22);
        // Бастион идёт перед основным профилем.
        assert_eq!(preview.candidates[0].profile.name, "bastion");
    }

    #[test]
    fn proxyjump_resolves_forward_reference_to_host_block() {
        // Host бастиона объявлен ПОСЛЕ основного блока — шаблон должен
        // подхватить HostName/User/Port.
        let preview = parse_text(
            "Host behind\n HostName 10.0.0.5\n ProxyJump jump\n\
             Host jump\n HostName 192.168.5.5\n User jumper\n Port 2222\n",
            "test",
        );
        assert_eq!(preview.imported(), 2);
        let behind = preview
            .candidates
            .iter()
            .find(|c| c.profile.name == "behind")
            .expect("профиль behind");
        assert_eq!(behind.profile.bastion_ref.as_deref(), Some("jump"));
        // Бастион создан своим Host-блоком, дубля нет.
        let jump = preview
            .candidates
            .iter()
            .find(|c| c.profile.name == "jump")
            .expect("профиль jump");
        assert_eq!(jump.profile.host, "192.168.5.5");
        assert_eq!(jump.profile.username.as_deref(), Some("jumper"));
        assert_eq!(jump.profile.port, 2222);
        assert_eq!(
            preview
                .candidates
                .iter()
                .filter(|c| c.profile.name == "jump")
                .count(),
            1
        );
    }

    #[test]
    fn proxyjump_with_user_and_port_creates_bastion_profile() {
        let preview = parse_text(
            "Host app\n HostName 10.0.0.9\n ProxyJump ops@jump.example:2200\n",
            "test",
        );
        assert_eq!(preview.imported(), 2);
        let bastion = &preview.candidates[0].profile;
        assert_eq!(bastion.name, "jump.example");
        assert_eq!(bastion.host, "jump.example");
        assert_eq!(bastion.username.as_deref(), Some("ops"));
        assert_eq!(bastion.port, 2200);
    }

    #[test]
    fn proxy_command_ssh_wrapper_is_converted_to_jump() {
        let preview = parse_text(
            "Host inner\n HostName 10.0.0.7\n ProxyCommand ssh -W %h:%p -p 2222 bastion\n",
            "test",
        );
        assert_eq!(preview.imported(), 2);
        let inner = preview
            .candidates
            .iter()
            .find(|c| c.profile.name == "inner")
            .expect("профиль inner");
        assert_eq!(inner.profile.bastion_ref.as_deref(), Some("bastion"));
        let bastion = &preview.candidates[0].profile;
        assert_eq!(bastion.name, "bastion");
        assert_eq!(bastion.port, 2222);
    }

    #[test]
    fn unsupported_proxy_command_imports_without_bastion() {
        let preview = parse_text(
            "Host via-nc\n HostName 10.0.0.8\n ProxyCommand nc %h %p\n",
            "test",
        );
        assert_eq!(preview.imported(), 1);
        assert!(preview.candidates[0].profile.bastion_ref.is_none());
        assert!(preview.notes.iter().any(|n| n.contains("ProxyCommand")));
    }

    #[test]
    fn ssh_options_are_imported() {
        let preview = parse_text(
            "Host opts\n HostName 10.0.0.6\n\
             \x20 ServerAliveInterval 45\n\
             \x20 ForwardAgent yes\n\
             \x20 RemoteCommand tmux new -A\n\
             \x20 LocalForward 8080 127.0.0.1:80\n\
             \x20 DynamicForward 1080\n\
             \x20 RemoteForward 9000 db.internal:5432\n",
            "test",
        );
        assert_eq!(preview.imported(), 1);
        let profile = &preview.candidates[0].profile;
        let opts = &profile.ssh_options;
        assert_eq!(opts.keepalive_interval, 45);
        assert!(opts.use_agent);
        assert_eq!(opts.connect_command, "tmux new -A");
        assert_eq!(opts.forwards.len(), 3);
        assert_eq!(opts.forwards[0].kind, SshForwardKind::Local);
        assert_eq!(opts.forwards[0].bind_port, 8080);
        assert_eq!(opts.forwards[0].target_host, "127.0.0.1");
        assert_eq!(opts.forwards[0].target_port, 80);
        assert_eq!(opts.forwards[1].kind, SshForwardKind::Dynamic);
        assert_eq!(opts.forwards[1].bind_port, 1080);
        assert_eq!(opts.forwards[2].kind, SshForwardKind::Remote);
        assert_eq!(opts.forwards[2].target_host, "db.internal");
        assert_eq!(opts.forwards[2].target_port, 5432);
        // Значения по умолчанию сохранены.
        assert!(opts.auto_reconnect);
        assert!(!opts.su_to_root);
    }

    #[test]
    fn invalid_forward_is_noted_and_skipped() {
        let preview = parse_text(
            "Host badf\n HostName 10.0.0.4\n LocalForward nonsense\n",
            "test",
        );
        assert_eq!(preview.imported(), 1);
        assert!(preview.notes.iter().any(|n| n.contains("LocalForward")));
        assert!(preview.candidates[0]
            .profile
            .ssh_options
            .forwards
            .is_empty());
    }

    #[test]
    fn match_block_is_ignored() {
        let preview = parse_text(
            "Host direct\n HostName 10.0.0.1\nMatch host 10.0.0.1\n User root\n",
            "test",
        );
        assert_eq!(preview.imported(), 1);
        assert!(preview.notes.iter().any(|n| n.contains("Match")));
    }

    #[test]
    fn comments_and_equals_are_supported() {
        let preview = parse_text(
            "Host=quoted # comment\n HostName=\"10.0.0.9\"\n User = bob\n",
            "test",
        );
        assert_eq!(preview.imported(), 1);
        let profile = &preview.candidates[0].profile;
        assert_eq!(profile.host, "10.0.0.9");
        assert_eq!(profile.username.as_deref(), Some("bob"));
    }

    #[test]
    fn glob_matches_file_names() {
        assert!(glob_match("config.d/*.conf", "config.d/a.conf"));
        assert!(glob_match("*.conf", "a.conf"));
        assert!(!glob_match("*.conf", "a.txt"));
    }

    /// Каталог с временными конфигами для тестов Include; удаляется на выходе.
    struct TempConfigDir(PathBuf);

    impl TempConfigDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("remotix-ssh-config-{}-{tag}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("temp dir");
            TempConfigDir(dir)
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, text).expect("write config");
            path
        }
    }

    impl Drop for TempConfigDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn include_pulls_in_hosts_and_reports_missing() {
        let dir = TempConfigDir::new("include");
        dir.write("inc.conf", "Host inc1\n  HostName 10.1.0.1\n");
        let main = dir.write(
            "config",
            &format!(
                "Include {}\nInclude {}/missing.conf\nHost main1\n  HostName 10.1.0.2\n",
                dir.0.join("inc.conf").display(),
                dir.0.display()
            ),
        );

        let preview = parse_file(&main).expect("parse");
        assert_eq!(preview.imported(), 2);
        assert!(preview
            .candidates
            .iter()
            .any(|c| c.profile.name == "inc1" && c.profile.host == "10.1.0.1"));
        assert!(preview
            .candidates
            .iter()
            .any(|c| c.profile.name == "main1" && c.profile.host == "10.1.0.2"));
        assert!(preview.notes.iter().any(|n| n.contains("не найден")));
    }

    #[test]
    fn include_cycle_is_detected() {
        let dir = TempConfigDir::new("cycle");
        let a = dir.write(
            "a.conf",
            &format!(
                "Include {}\nHost from-a\n  HostName 10.2.0.1\n",
                dir.0.join("b.conf").display()
            ),
        );
        dir.write(
            "b.conf",
            &format!(
                "Include {}\nHost from-b\n  HostName 10.2.0.2\n",
                dir.0.join("a.conf").display()
            ),
        );

        let preview = parse_file(&a).expect("parse");
        assert_eq!(preview.imported(), 2);
        assert!(preview.notes.iter().any(|n| n.contains("Циклический")));
    }

    #[test]
    fn include_inside_host_keeps_block_context() {
        // Include внутри блока Host не сбрасывает его: HostName после
        // Include по-прежнему относится к Host main. Параметры включённого
        // файла без собственного Host (User inc-user) не переносятся.
        let dir = TempConfigDir::new("inner");
        dir.write("inc2.conf", "User inc-user\n");
        let main = dir.write(
            "config",
            &format!(
                "Host main\n  Include {}\n  HostName 10.5.0.1\n",
                dir.0.join("inc2.conf").display()
            ),
        );

        let preview = parse_file(&main).expect("parse");
        assert_eq!(preview.imported(), 1);
        let profile = &preview.candidates[0].profile;
        assert_eq!(profile.name, "main");
        assert_eq!(profile.host, "10.5.0.1");
        assert_eq!(profile.username, None);
    }

    #[test]
    fn ipv6_host_is_preserved() {
        let preview = parse_text("Host v6\n  HostName 2001:db8::1\n  Port 2200\n", "test");
        assert_eq!(preview.imported(), 1);
        let profile = &preview.candidates[0].profile;
        assert_eq!(profile.host, "2001:db8::1");
        assert_eq!(profile.port, 2200);
    }

    #[test]
    fn non_ascii_host_is_preserved() {
        let preview = parse_text(
            "Host сервер-тест\n  HostName сервер.example.рф\n  User админ\n",
            "test",
        );
        assert_eq!(preview.imported(), 1);
        let profile = &preview.candidates[0].profile;
        assert_eq!(profile.name, "сервер-тест");
        assert_eq!(profile.host, "сервер.example.рф");
        assert_eq!(profile.username.as_deref(), Some("админ"));
    }

    #[test]
    fn match_before_any_host_is_harmless() {
        let preview = parse_text(
            "Match host *.corp\n  User root\nHost real\n  HostName 10.3.0.1\n",
            "test",
        );
        assert_eq!(preview.imported(), 1);
        assert!(preview.notes.iter().any(|n| n.contains("Match")));
        // User root из блока Match не применился к реальному хосту.
        assert_eq!(preview.candidates[0].profile.username, None);
    }

    #[test]
    fn multiple_patterns_make_multiple_profiles() {
        let preview = parse_text("Host web db\n  HostName 10.4.0.1\n", "test");
        assert_eq!(preview.imported(), 2);
        assert_eq!(preview.candidates[0].profile.name, "web");
        assert_eq!(preview.candidates[1].profile.name, "db");
        assert_eq!(preview.candidates[1].profile.host, "10.4.0.1");
    }

    #[test]
    fn invalid_port_is_noted_and_defaults() {
        let preview = parse_text("Host bad\n  HostName 10.6.0.1\n  Port 99999\n", "test");
        assert_eq!(preview.imported(), 1);
        assert!(preview.notes.iter().any(|n| n.contains("Port")));
        assert_eq!(preview.candidates[0].profile.port, 22);
    }
}
