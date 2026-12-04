//! Вкладка SFTP: двухпанельный файловый менеджер в духе Far/Midnight Commander.
//!
//! Управление с клавиатуры:
//!   * `↑` / `↓`      — выбор элемента;
//!   * `Enter`        — войти в каталог;
//!   * `Backspace`    — перейти в родительский каталог;
//!   * `Tab`          — переключить панель;
//!   * `F5`           — скопировать из активной панели в другую;
//!   * `F6`           — переименовать;
//!   * `F7`           — создать каталог;
//!   * `F8`           — удалить;
//!   * `F10`          — закрыть вкладку;
//!   * `Ctrl+R`       — обновить;
//!   * `Ctrl+C`       — скопировать объект в буфер обмена;
//!   * `Ctrl+V`       — вставить объекты из буфера обмена;
//!   * `Delete`       — удалить выделенный объект.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{glib, Box as GtkBox, Label, ListBox, ListBoxRow, Paned, ScrolledWindow};

use crate::models::Profile;
use crate::protocols::ssh::{HostKeyConfig, HostKeyPrompt};
use crate::ui::sftp_client::{local_list as list_local_dir, Entry, SftpPanel};
use crate::ui::SessionState;

/// События от интерфейса к потоку SFTP.
enum ToSftp {
    Refresh,
    Cd(String),
    CdUp,
    Upload(String),
    Download(String),
    Mkdir(String),
    Remove(String),
    Rename(String, String),
    /// Копирование файла на сервере (из текущего каталога в текущий).
    CopyRemote(String, String),
}

/// Объект в буфере обмена файлового менеджера.
#[derive(Clone, Debug)]
enum ClipItem {
    /// Файл в локальном каталоге.
    Local(String),
    /// Файл на сервере.
    Remote(String),
}

/// События от потока SFTP к интерфейсу.
enum ToUi {
    /// Список удалённого каталога и его путь.
    Remote(Vec<Entry>, String),
    /// Прогресс передачи: имя объекта, передано байт, всего байт.
    Progress {
        name: String,
        done: u64,
        total: u64,
    },
    Status(String),
    Error(String),
}

/// Отправляет прогресс в UI не чаще 10 раз в секунду.
///
/// Файл передаётся блоками по 64 КиБ: для гигабайта это тысячи событий,
/// которые перегружают основной поток GTK. Последний блок отправляется
/// всегда, чтобы полоса дошла до 100%.
fn send_progress(
    tx: &mpsc::Sender<ToUi>,
    name: &str,
    done: u64,
    total: u64,
    last: &mut Option<Instant>,
) {
    let finished = total > 0 && done >= total;
    if finished || last.is_none_or(|sent| sent.elapsed() >= Duration::from_millis(100)) {
        let _ = tx.send(ToUi::Progress {
            name: name.to_string(),
            done,
            total,
        });
        *last = Some(Instant::now());
    }
}

/// Выполняет команду файлового менеджера в потоке SFTP.
fn run_sftp_command(
    panel: &mut SftpPanel,
    local_dir: &Mutex<std::path::PathBuf>,
    cmd: ToSftp,
    tx_ui: &mpsc::Sender<ToUi>,
) -> Result<String, String> {
    match cmd {
        ToSftp::Refresh => Ok(String::new()),
        ToSftp::Cd(path) => panel.cd(&path).map(|_| String::new()),
        ToSftp::CdUp => panel.cd_up().map(|_| String::new()),
        ToSftp::Upload(name) => {
            let from = local_dir.lock().unwrap().join(&name);
            let mut last = None;
            panel
                .upload_with_progress(&from, &name, &mut |done, total| {
                    send_progress(tx_ui, &name, done, total, &mut last);
                })
                .map(|_| format!("Файл {name} загружен на сервер"))
        }
        ToSftp::Download(name) => {
            let to = local_dir.lock().unwrap().join(&name);
            let mut last = None;
            panel
                .download_with_progress(&name, &to, &mut |done, total| {
                    send_progress(tx_ui, &name, done, total, &mut last);
                })
                .map(|_| format!("Файл {name} скачан"))
        }
        ToSftp::Mkdir(name) => panel.mkdir(&name).map(|_| format!("Каталог {name} создан")),
        ToSftp::Remove(name) => panel.remove(&name).map(|_| format!("Объект {name} удалён")),
        ToSftp::Rename(from, to) => panel
            .rename(&from, &to)
            .map(|_| format!("Переименовано в {to}")),
        ToSftp::CopyRemote(from, to) => {
            let mut last = None;
            panel
                .copy_with_progress(&from, &to, &mut |done, total| {
                    send_progress(tx_ui, &to, done, total, &mut last);
                })
                .map(|_| format!("Файл {to} создан на сервере"))
        }
    }
}

/// Панель файлового менеджера.
struct Pane {
    /// Список элементов.
    list: ListBox,
    /// Заголовок с путём.
    path: Label,
    /// Содержимое каталога (в списке индекс 0 — пункт «..»).
    entries: Rc<RefCell<Vec<Entry>>>,
    /// Контейнер панели.
    box_: GtkBox,
}

impl Pane {
    fn new(title: &str, remote: bool) -> Self {
        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        header.set_margin_start(8);
        header.set_margin_end(8);
        header.set_margin_top(4);
        header.set_margin_bottom(4);

        let path = Label::new(Some(title));
        path.set_xalign(0.0);
        path.set_hexpand(true);
        path.set_ellipsize(gtk4::pango::EllipsizeMode::Start);
        path.add_css_class("remotix-pane-path");
        header.append(&path);

        let list = ListBox::new();
        list.set_selection_mode(gtk4::SelectionMode::Single);
        // В GTK4 список по умолчанию активируется одиночным щелчком. В
        // файловом менеджере это мешает выделить каталог для копирования
        // или удаления: щелчок сразу входил бы в него. Вход — двойным
        // щелчком или Enter.
        list.set_activate_on_single_click(false);
        // Список должен получать фокус — иначе стрелки не перемещают выделение.
        list.set_focusable(true);
        list.add_css_class("remotix-file-list");

        let scrolled = ScrolledWindow::new();
        scrolled.set_child(Some(&list));
        scrolled.set_vexpand(true);
        scrolled.set_hscrollbar_policy(gtk4::PolicyType::Never);

        let box_ = GtkBox::new(gtk4::Orientation::Vertical, 0);
        box_.add_css_class(if remote {
            "remotix-pane-remote"
        } else {
            "remotix-pane-local"
        });
        box_.append(&header);
        box_.append(&scrolled);

        Self {
            list,
            path,
            entries: Rc::new(RefCell::new(Vec::new())),
            box_,
        }
    }
}

/// Вкладка SFTP-клиента.
pub struct SftpTab {
    pub root: GtkBox,
}

impl SftpTab {
    /// Создаёт вкладку SFTP для профиля. `bastion` — SSH-бастион (если задан
    /// в профиле): соединение открывается через него.
    pub fn new(
        profile: Profile,
        bastion: Option<Profile>,
        on_state: Rc<dyn Fn(SessionState)>,
        on_close: Rc<dyn Fn()>,
    ) -> Self {
        let root = GtkBox::new(gtk4::Orientation::Vertical, 0);

        let (tx_ui, rx_ui) = mpsc::channel::<ToUi>();
        let (tx_sftp, rx_sftp) = mpsc::channel::<ToSftp>();
        let (tx_hk_prompt, rx_hk_prompt) = mpsc::channel::<HostKeyPrompt>();
        let (tx_hk_answer, rx_hk_answer) = mpsc::channel::<bool>();

        // Текущий локальный каталог — общий для интерфейса и потока.
        let local_dir = Arc::new(Mutex::new(crate::config::home_dir()));

        // Буфер обмена файлового менеджера (Ctrl+C / Ctrl+V).
        let clip: Rc<RefCell<Vec<ClipItem>>> = Rc::new(RefCell::new(Vec::new()));

        // ---------------- Строка состояния ----------------
        let status = Label::new(Some("Готово"));
        status.set_xalign(0.0);
        // Фиксированная ширина: длинный текст не должен растягивать окно.
        status.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        status.set_lines(1);
        status.set_width_chars(60);
        status.add_css_class("remotix-field-caption");
        let progress = gtk4::ProgressBar::new();
        progress.set_hexpand(true);
        progress.set_show_text(true);
        progress.set_visible(false);
        let statusbar = GtkBox::new(gtk4::Orientation::Horizontal, 8);
        for m in ["margin-top", "margin-bottom", "margin-start", "margin-end"] {
            statusbar.set_property(m, 6);
        }
        statusbar.append(&status);
        statusbar.append(&progress);
        root.append(&statusbar);

        // ---------------- Панели ----------------
        let local = Pane::new("Локальный", false);
        let remote = Pane::new("Сервер", true);

        let local_box = local.box_.clone();
        let remote_box = remote.box_.clone();
        let local_list = local.list.clone();
        let remote_list = remote.list.clone();
        let local_path = local.path.clone();
        let remote_path = remote.path.clone();
        let local_entries = local.entries.clone();
        let remote_entries = remote.entries.clone();

        let paned = Paned::new(gtk4::Orientation::Horizontal);
        paned.set_start_child(Some(&local_box));
        paned.set_end_child(Some(&remote_box));
        paned.set_position(480);
        paned.set_vexpand(true);
        root.append(&paned);

        // Фокус на удалённой панели: сразу доступны стрелки и Enter.
        remote_list.grab_focus();

        // Вкладку показывают позже, и ноутбук забирает фокус на себя —
        // поэтому возвращаем фокус в список, как только панель показана.
        {
            let remote_list = remote_list.clone();
            remote_list.connect_map(move |list| {
                list.grab_focus();
            });
        }

        // ---------------- Поток SFTP ----------------
        {
            let tx_ui = tx_ui.clone();
            let local_dir = local_dir.clone();
            std::thread::spawn(move || {
                let verifier = move |prompt: &HostKeyPrompt| {
                    tx_hk_prompt.send(prompt.clone()).is_ok()
                        && rx_hk_answer
                            .recv_timeout(Duration::from_secs(300))
                            .unwrap_or(false)
                };
                let host_key = HostKeyConfig {
                    accept_new: false,
                    verifier: Some(&verifier),
                    ..Default::default()
                };
                let mut panel =
                    match SftpPanel::new_with_host_key(&profile, bastion.as_ref(), &host_key) {
                        Ok(p) => p,
                        Err(e) => {
                            let _ =
                                tx_ui.send(ToUi::Error(format!("Не удалось подключиться: {e}")));
                            return;
                        }
                    };
                let _ = tx_ui.send(ToUi::Status("SFTP-сессия установлена".to_string()));

                // Список перерисовывается только при реальном изменении:
                // постоянная перестройка ломала двойной щелчок по каталогу
                // и сбрасывала прокрутку.
                let mut last_listing: Option<(String, Vec<Entry>)> = None;
                let mut last_error: Option<String> = None;

                loop {
                    panel.keepalive();
                    // Ждём команду, но просыпаемся и сами, чтобы заметить
                    // изменения каталога, сделанные снаружи.
                    let first = match rx_sftp.recv_timeout(Duration::from_millis(1000)) {
                        Ok(cmd) => Some(cmd),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    };

                    let mut changed = false;
                    for cmd in first.into_iter().chain(rx_sftp.try_iter()) {
                        changed = true;
                        match run_sftp_command(&mut panel, &local_dir, cmd, &tx_ui) {
                            Ok(msg) if !msg.is_empty() => {
                                let _ = tx_ui.send(ToUi::Status(msg));
                            }
                            Ok(_) => {}
                            Err(e) => {
                                let _ = tx_ui.send(ToUi::Error(e));
                            }
                        }
                    }

                    match panel.remote_list() {
                        Ok(files) => {
                            let path = panel.remote_path();
                            let listing_changed = changed
                                || last_listing.as_ref().is_none_or(|(last_path, last_files)| {
                                    last_path != &path || last_files != &files
                                });
                            if listing_changed {
                                last_listing = Some((path.clone(), files.clone()));
                                let _ = tx_ui.send(ToUi::Remote(files, path));
                            }
                            last_error = None;
                        }
                        Err(e) => {
                            if last_error.as_deref() != Some(e.as_str()) {
                                last_error = Some(e.clone());
                                let _ = tx_ui.send(ToUi::Error(e));
                            }
                        }
                    }
                }
            });
        }

        // ---------------- Отрисовка удалённого списка ----------------
        {
            let status_out = status.clone();
            let progress_out = progress.clone();
            let on_state = on_state.clone();
            let list_ref = remote_list.clone();
            let entries_ref = remote_entries.clone();

            glib::timeout_add_local(Duration::from_millis(150), move || {
                // До подтверждённого подключения любая ошибка — это ошибка
                // начального соединения, а не сбой отдельной операции.
                let mut connected = false;
                loop {
                    match rx_ui.try_recv() {
                        Ok(ToUi::Remote(files, path)) => {
                            let title = format!("Сервер: {path}");
                            if remote_path.text().as_str() != title {
                                // После входа в другой каталог выделяем «..»:
                                // прежний номер строки может указывать в
                                // пустоту или на случайный файл.
                                list_ref.select_row(None::<&ListBoxRow>);
                            }
                            fill_list(&list_ref, &files);
                            remote_path.set_text(&title);
                            *entries_ref.borrow_mut() = files;
                        }
                        Ok(ToUi::Progress { name, done, total }) => {
                            progress_out.set_visible(true);
                            if total > 0 {
                                progress_out
                                    .set_fraction((done as f64 / total as f64).clamp(0.0, 1.0));
                                progress_out.set_text(Some(&format!(
                                    "{name}: {} / {}",
                                    human_size(done),
                                    human_size(total)
                                )));
                            } else {
                                progress_out.pulse();
                                progress_out
                                    .set_text(Some(&format!("{name}: {}", human_size(done))));
                            }
                            status_out.set_text(&format!("Передача {name}…"));
                        }
                        Ok(ToUi::Status(s)) => {
                            progress_out.set_visible(false);
                            progress_out.set_fraction(0.0);
                            status_out.set_text(&s);
                            connected = true;
                            on_state(SessionState::Connected);
                        }
                        Ok(ToUi::Error(e)) => {
                            progress_out.set_visible(false);
                            progress_out.set_fraction(0.0);
                            status_out.set_text(&crate::logging::sanitize(&e));
                            if !connected || crate::protocols::ssh::is_host_key_mismatch(&e) {
                                on_state(SessionState::Failed(e.clone()));
                            }
                        }
                        Err(_) => return glib::ControlFlow::Continue,
                    }
                }
            });
        }

        // ---------------- Проверка ключа SSH-хоста ----------------
        {
            let tx_hk_answer = tx_hk_answer.clone();
            let parent_weak = root.downgrade();
            glib::timeout_add_local(Duration::from_millis(100), move || loop {
                match rx_hk_prompt.try_recv() {
                    Ok(prompt) => {
                        let tx_answer = tx_hk_answer.clone();
                        let parent = parent_weak
                            .upgrade()
                            .and_then(|widget| widget.root())
                            .and_then(|root| root.downcast::<gtk4::Window>().ok());
                        crate::ui::host_key::ask_unknown(
                            parent.as_ref(),
                            prompt,
                            move |accepted| {
                                let _ = tx_answer.send(accepted);
                            },
                        );
                    }
                    Err(mpsc::TryRecvError::Empty) => return glib::ControlFlow::Continue,
                    Err(mpsc::TryRecvError::Disconnected) => return glib::ControlFlow::Break,
                }
            });
        }

        // ---------------- Локальная панель ----------------
        {
            let dir = local_dir.clone();
            let list = local_list.clone();
            let path = local_path.clone();
            let entries = local_entries.clone();
            let tx = tx_sftp.clone();

            // Перечитать локальный каталог.
            let reload = {
                let dir = dir.clone();
                let list = list.clone();
                let path = path.clone();
                let entries = entries.clone();
                move || {
                    let current = dir.lock().unwrap().clone();
                    let files = list_local_dir(&current);
                    let title = format!("Локальный: {}", current.display());
                    if path.text().as_str() != title {
                        // Новый каталог — выделяем «..», а не строку с тем же
                        // номером из прежнего каталога.
                        list.select_row(None::<&ListBoxRow>);
                    }
                    fill_list(&list, &files);
                    path.set_text(&title);
                    *entries.borrow_mut() = files;
                }
            };
            reload();

            // Вход в каталог.
            let activate: Rc<dyn Fn(i32)> = {
                let reload = reload.clone();
                let dir = dir.clone();
                let entries = entries.clone();
                Rc::new(move |index: i32| {
                    let mut current = dir.lock().unwrap();
                    if index <= 0 {
                        // «..» — в родительский каталог.
                        if let Some(parent) = current.parent() {
                            *current = parent.to_path_buf();
                        }
                        drop(current);
                        reload();
                        return;
                    }
                    let items = entries.borrow();
                    let Some(entry) = items.get(index as usize - 1) else {
                        return;
                    };
                    if !entry.is_dir {
                        return;
                    }
                    let name = entry.name.clone();
                    drop(items);
                    *current = current.join(&name);
                    drop(current);
                    reload();
                })
            };

            {
                let activate = activate.clone();
                list.connect_row_activated(move |_, row| {
                    activate(row.index());
                });
            }

            // Клавиши локальной панели.
            let controller = gtk4::EventControllerKey::new();
            controller.connect_key_pressed({
                let dir = dir.clone();
                let entries = entries.clone();
                let list = list.clone();
                let reload = reload.clone();
                let tx = tx.clone();
                let other = remote_list.clone();
                let activate = activate.clone();
                let clip = clip.clone();
                let remote_entries = remote_entries.clone();
                let status = status.clone();
                move |_, key, _, state| {
                    let ctrl = state.contains(gtk4::gdk::ModifierType::CONTROL_MASK);
                    let selected = selected_entry(&list, &entries);
                    let parent = parent_window(&list);
                    match key.name().as_deref() {
                        Some("Tab") => {
                            // Переключаемся на соседнюю панель.
                            other.grab_focus();
                            return glib::Propagation::Stop;
                        }
                        Some("Up") | Some("Down") | Some("Home") | Some("End") => {
                            // GTK4 не листает список стрелками — делаем сами.
                            move_selection(&list, key.name().as_deref().unwrap_or("Down"));
                            return glib::Propagation::Stop;
                        }
                        Some("Return") | Some("KP_Enter") => {
                            // Открыть выделенный каталог.
                            if let Some(row) = list.selected_row() {
                                activate(row.index());
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("c") | Some("C") if ctrl => {
                            // Скопировать объект в буфер обмена.
                            if let Some(entry) = selected {
                                clip.borrow_mut().push(ClipItem::Local(entry.name));
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("v") | Some("V") if ctrl => {
                            // Вставить объекты из буфера обмена.
                            let items = clip.borrow().clone();
                            for item in items {
                                match item {
                                    ClipItem::Local(name) => {
                                        let current = dir.lock().unwrap().clone();
                                        let src = current.join(&name);
                                        let dst = current.join(unique_copy_name(&current, &name));
                                        match std::fs::copy(&src, &dst) {
                                            Ok(_) => status
                                                .set_text(&format!("Скопировано локально: {name}")),
                                            Err(e) => {
                                                status.set_text(&format!("Копирование {name}: {e}"))
                                            }
                                        }
                                    }
                                    ClipItem::Remote(name) => {
                                        let to = dir.lock().unwrap().join(&name);
                                        let tx = tx.clone();
                                        let send_name = name.clone();
                                        let send = Rc::new(move || {
                                            let _ = tx.send(ToSftp::Download(send_name.clone()));
                                        });
                                        if to.exists() {
                                            confirm(
                                                parent.clone(),
                                                "Перезаписать локальный файл?",
                                                &format!(
                                                    "{name} уже существует в локальном каталоге."
                                                ),
                                                send,
                                            );
                                        } else {
                                            send();
                                        }
                                    }
                                }
                            }
                            reload();
                            return glib::Propagation::Stop;
                        }
                        Some("Delete") => {
                            // Удалить выделенный объект.
                            if let Some(entry) = selected {
                                let path = dir.lock().unwrap().join(&entry.name);
                                let name = entry.name.clone();
                                let reload = reload.clone();
                                let status = status.clone();
                                confirm(
                                    parent,
                                    "Удалить объект?",
                                    &format!("{name} будет удалён без возможности восстановления."),
                                    Rc::new(move || match remove_local(&path) {
                                        Ok(()) => {
                                            status.set_text(&format!("Удалено: {name}"));
                                            reload();
                                        }
                                        Err(e) => status.set_text(&format!("Удаление {name}: {e}")),
                                    }),
                                );
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("BackSpace") => {
                            let mut current = dir.lock().unwrap();
                            if let Some(parent) = current.parent() {
                                *current = parent.to_path_buf();
                            }
                            drop(current);
                            reload();
                            return glib::Propagation::Stop;
                        }
                        Some("F5") => {
                            // Скопировать на сервер.
                            if let Some(entry) = selected {
                                if entry.is_dir {
                                    status.set_text(
                                        "Загрузка каталогов целиком пока не поддерживается",
                                    );
                                    return glib::Propagation::Stop;
                                }
                                let name = entry.name;
                                let tx = tx.clone();
                                let send_name = name.clone();
                                let send = Rc::new(move || {
                                    let _ = tx.send(ToSftp::Upload(send_name.clone()));
                                });
                                if remote_entries
                                    .borrow()
                                    .iter()
                                    .any(|entry| entry.name == name)
                                {
                                    confirm(
                                        parent,
                                        "Перезаписать файл на сервере?",
                                        &format!(
                                            "{name} уже существует в текущем каталоге сервера."
                                        ),
                                        send,
                                    );
                                } else {
                                    send();
                                }
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("F6") => {
                            // Переименовать локально.
                            if let Some(entry) = selected {
                                let name = entry.name;
                                let initial = name.clone();
                                let confirm_parent = parent.clone();
                                let dir = dir.clone();
                                let reload = reload.clone();
                                let status = status.clone();
                                ask_text(
                                    parent,
                                    "Переименовать",
                                    "Новое имя:",
                                    &initial,
                                    Rc::new(move |new_name| {
                                        if !valid_name(&new_name) {
                                            status.set_text("Недопустимое имя файла");
                                            return;
                                        }
                                        let from = dir.lock().unwrap().join(&name);
                                        let to = dir.lock().unwrap().join(&new_name);
                                        if from == to {
                                            return;
                                        }
                                        if to.exists() {
                                            // На регистронезависимой ФС `to` может
                                            // указывать на тот же объект, что и
                                            // `from`; удалять его нельзя.
                                            if let (Ok(from_real), Ok(to_real)) = (
                                                std::fs::canonicalize(&from),
                                                std::fs::canonicalize(&to),
                                            ) {
                                                if from_real == to_real {
                                                    return;
                                                }
                                            }
                                            let reload = reload.clone();
                                            let status = status.clone();
                                            confirm(
                                                confirm_parent.clone(),
                                                "Перезаписать объект?",
                                                &format!("{new_name} уже существует."),
                                                Rc::new(move || {
                                                    let _ = remove_local(&to);
                                                    match std::fs::rename(&from, &to) {
                                                        Ok(()) => {
                                                            status.set_text(&format!(
                                                                "Переименовано в {new_name}"
                                                            ));
                                                            reload();
                                                        }
                                                        Err(e) => status.set_text(&format!(
                                                            "Переименование: {e}"
                                                        )),
                                                    }
                                                }),
                                            );
                                        } else {
                                            match std::fs::rename(&from, &to) {
                                                Ok(()) => {
                                                    status.set_text(&format!(
                                                        "Переименовано в {new_name}"
                                                    ));
                                                    reload();
                                                }
                                                Err(e) => {
                                                    status.set_text(&format!("Переименование: {e}"))
                                                }
                                            }
                                        }
                                    }),
                                );
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("F7") => {
                            // Создать локальный каталог.
                            let dir = dir.clone();
                            let reload = reload.clone();
                            let status = status.clone();
                            ask_text(
                                parent,
                                "Создать каталог",
                                "Имя каталога:",
                                "new-folder",
                                Rc::new(move |name| {
                                    if !valid_name(&name) {
                                        status.set_text("Недопустимое имя каталога");
                                        return;
                                    }
                                    let path = dir.lock().unwrap().join(&name);
                                    match std::fs::create_dir(&path) {
                                        Ok(()) => {
                                            status.set_text(&format!("Каталог {name} создан"));
                                            reload();
                                        }
                                        Err(e) => status
                                            .set_text(&format!("Создание каталога {name}: {e}")),
                                    }
                                }),
                            );
                            return glib::Propagation::Stop;
                        }
                        Some("F8") => {
                            // Удалить локально (с подтверждением).
                            if let Some(entry) = selected {
                                let path = dir.lock().unwrap().join(&entry.name);
                                let name = entry.name.clone();
                                let reload = reload.clone();
                                let status = status.clone();
                                confirm(
                                    parent,
                                    "Удалить объект?",
                                    &format!("{name} будет удалён без возможности восстановления."),
                                    Rc::new(move || match remove_local(&path) {
                                        Ok(()) => {
                                            status.set_text(&format!("Удалено: {name}"));
                                            reload();
                                        }
                                        Err(e) => status.set_text(&format!("Удаление {name}: {e}")),
                                    }),
                                );
                            }
                            return glib::Propagation::Stop;
                        }
                        _ => {}
                    }
                    glib::Propagation::Proceed
                }
            });
            list.add_controller(controller);
        }

        // ---------------- Удалённая панель ----------------
        {
            // Вход в каталог на сервере.
            let activate: Rc<dyn Fn(i32)> = {
                let entries = remote_entries.clone();
                let tx = tx_sftp.clone();
                Rc::new(move |index: i32| {
                    if index <= 0 {
                        let _ = tx.send(ToSftp::CdUp);
                        return;
                    }
                    let items = entries.borrow();
                    let Some(entry) = items.get(index as usize - 1) else {
                        return;
                    };
                    // Признак «каталог» у некоторых серверов недоступен,
                    // поэтому пробуем перейти всегда: если это файл,
                    // панель сообщит об ошибке.
                    let name = entry.name.clone();
                    drop(items);
                    let _ = tx.send(ToSftp::Cd(name));
                })
            };

            {
                let activate = activate.clone();
                remote_list.connect_row_activated(move |_, row| {
                    activate(row.index());
                });
            }

            // Клавиши удалённой панели.
            let controller = gtk4::EventControllerKey::new();
            controller.connect_key_pressed({
                let entries = remote_entries.clone();
                let list = remote_list.clone();
                let tx = tx_sftp.clone();
                let other = local_list.clone();
                let activate = activate.clone();
                let clip = clip.clone();
                let local_dir = local_dir.clone();
                let status = status.clone();
                move |_, key, _, state| {
                    let ctrl = state.contains(gtk4::gdk::ModifierType::CONTROL_MASK);
                    let selected = selected_entry(&list, &entries);
                    let parent = parent_window(&list);
                    match key.name().as_deref() {
                        Some("Tab") => {
                            // Переключаемся на соседнюю панель.
                            other.grab_focus();
                            return glib::Propagation::Stop;
                        }
                        Some("Up") | Some("Down") | Some("Home") | Some("End") => {
                            // GTK4 не листает список стрелками — делаем сами.
                            move_selection(&list, key.name().as_deref().unwrap_or("Down"));
                            return glib::Propagation::Stop;
                        }
                        Some("Return") | Some("KP_Enter") => {
                            // Открыть выделенный каталог на сервере.
                            if let Some(row) = list.selected_row() {
                                activate(row.index());
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("BackSpace") => {
                            let _ = tx.send(ToSftp::CdUp);
                            return glib::Propagation::Stop;
                        }
                        Some("F5") => {
                            if let Some(entry) = selected {
                                if entry.is_dir {
                                    status.set_text(
                                        "Скачивание каталогов целиком пока не поддерживается",
                                    );
                                    return glib::Propagation::Stop;
                                }
                                let name = entry.name;
                                let to = local_dir.lock().unwrap().join(&name);
                                let tx = tx.clone();
                                let send_name = name.clone();
                                let send = Rc::new(move || {
                                    let _ = tx.send(ToSftp::Download(send_name.clone()));
                                });
                                if to.exists() {
                                    confirm(
                                        parent,
                                        "Перезаписать локальный файл?",
                                        &format!("{name} уже существует в локальном каталоге."),
                                        send,
                                    );
                                } else {
                                    send();
                                }
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("F6") => {
                            // Переименовать на сервере.
                            if let Some(entry) = selected {
                                let name = entry.name;
                                let initial = name.clone();
                                let tx = tx.clone();
                                ask_text(
                                    parent,
                                    "Переименовать на сервере",
                                    "Новое имя:",
                                    &initial,
                                    Rc::new(move |new_name| {
                                        if !valid_name(&new_name) || new_name == name {
                                            return;
                                        }
                                        let _ = tx.send(ToSftp::Rename(
                                            name.clone(),
                                            new_name,
                                        ));
                                    }),
                                );
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("F7") => {
                            // Создать каталог на сервере.
                            let tx = tx.clone();
                            ask_text(
                                parent,
                                "Создать каталог на сервере",
                                "Имя каталога:",
                                "new-folder",
                                Rc::new(move |name| {
                                    if valid_name(&name) {
                                        let _ = tx.send(ToSftp::Mkdir(name));
                                    }
                                }),
                            );
                            return glib::Propagation::Stop;
                        }
                        Some("F8") => {
                            // Удалить на сервере с подтверждением.
                            if let Some(entry) = selected {
                                let name = entry.name;
                                let tx = tx.clone();
                                confirm(
                                    parent,
                                    "Удалить объект на сервере?",
                                    &format!("{name} будет удалён без возможности восстановления."),
                                    Rc::new(move || {
                                        let _ = tx.send(ToSftp::Remove(name.clone()));
                                    }),
                                );
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("c") | Some("C") if ctrl => {
                            // Скопировать объект в буфер обмена.
                            if let Some(entry) = selected {
                                clip.borrow_mut().push(ClipItem::Remote(entry.name));
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("v") | Some("V") if ctrl => {
                            // Вставить объекты из буфера обмена на сервер.
                            let items = clip.borrow().clone();
                            for item in items {
                                match item {
                                    ClipItem::Local(name) => {
                                        let tx = tx.clone();
                                        let send_name = name.clone();
                                        let send = Rc::new(move || {
                                            let _ = tx.send(ToSftp::Upload(send_name.clone()));
                                        });
                                        if entries
                                            .borrow()
                                            .iter()
                                            .any(|entry| entry.name == name)
                                        {
                                            confirm(
                                                parent.clone(),
                                                "Перезаписать файл на сервере?",
                                                &format!(
                                                    "{name} уже существует на сервере."
                                                ),
                                                send,
                                            );
                                        } else {
                                            send();
                                        }
                                    }
                                    ClipItem::Remote(name) => {
                                        if entries
                                            .borrow()
                                            .iter()
                                            .any(|entry| entry.name == name && entry.is_dir)
                                        {
                                            status.set_text(
                                                "Копирование каталогов на сервере пока не поддерживается",
                                            );
                                            continue;
                                        }
                                        let target =
                                            unique_remote_name(&entries.borrow(), &name);
                                        let _ = tx.send(ToSftp::CopyRemote(name, target));
                                    }
                                }
                            }
                            return glib::Propagation::Stop;
                        }
                        Some("Delete") => {
                            if let Some(entry) = selected {
                                let name = entry.name;
                                let tx = tx.clone();
                                confirm(
                                    parent,
                                    "Удалить объект на сервере?",
                                    &format!("{name} будет удалён без возможности восстановления."),
                                    Rc::new(move || {
                                        let _ = tx.send(ToSftp::Remove(name.clone()));
                                    }),
                                );
                            }
                            return glib::Propagation::Stop;
                        }
                        _ => {}
                    }
                    glib::Propagation::Proceed
                }
            });
            remote_list.add_controller(controller);
        }

        // ---------------- Общие горячие клавиши ----------------
        {
            let tx = tx_sftp.clone();
            let on_close = on_close.clone();
            let controller = gtk4::EventControllerKey::new();
            controller.connect_key_pressed(move |_, key, _, state| {
                let ctrl = state.contains(gtk4::gdk::ModifierType::CONTROL_MASK);
                match key.name().as_deref() {
                    Some("F10") => {
                        on_close();
                        return glib::Propagation::Stop;
                    }
                    Some("r") | Some("R") if ctrl => {
                        let _ = tx.send(ToSftp::Refresh);
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
                glib::Propagation::Proceed
            });
            root.add_controller(controller);
        }

        // Первичная загрузка удалённого каталога.
        let _ = tx_sftp.send(ToSftp::Refresh);

        Self { root }
    }
}

/// Заполняет список элементами каталога.
fn fill_list(list: &ListBox, entries: &[Entry]) {
    // Прежнее выделение: список обновляется каждые 300 мс, и без этого
    // выделение постоянно возвращалось бы на первую строку.
    let selected = list.selected_row().map(|row| row.index()).unwrap_or(-1);

    crate::ui::clear_list(list);
    let mut rows: Vec<ListBoxRow> = Vec::new();

    // Строка «вверх» — как в файловом менеджере.
    let up = ListBoxRow::new();
    let up_label = Label::new(Some("..  (вверх)"));
    up_label.set_xalign(0.0);
    up_label.set_margin_start(8);
    up_label.add_css_class("remotix-dir-up");
    up.set_child(Some(&up_label));
    list.append(&up);
    rows.push(up);

    for entry in entries {
        let row = ListBoxRow::new();
        let row_box = GtkBox::new(gtk4::Orientation::Horizontal, 8);
        row_box.set_margin_start(8);
        row_box.set_margin_end(8);
        row_box.set_margin_top(2);
        row_box.set_margin_bottom(2);

        let icon = Label::new(Some(if entry.is_dir { "📁" } else { "📄" }));
        row_box.append(&icon);

        let name = Label::new(Some(&entry.name));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        name.add_css_class(if entry.is_dir {
            "remotix-dir"
        } else {
            "remotix-file"
        });
        row_box.append(&name);

        if !entry.is_dir {
            let size = Label::new(Some(&human_size(entry.size)));
            size.add_css_class("remotix-file-size");
            row_box.append(&size);
        }

        row.set_child(Some(&row_box));
        list.append(&row);
        rows.push(row);
    }

    // Восстанавливаем выделение; если прежняя строка исчезла (удалили файл,
    // вошли в пустой каталог) — выделяем первую, иначе в списке остаётся
    // невидимое выделение на несуществующей строке.
    let index = if selected >= 0 { selected as usize } else { 0 };
    match rows.get(index).or_else(|| rows.first()) {
        Some(row) => list.select_row(Some(row)),
        None => list.select_row(None::<&ListBoxRow>),
    }
}

/// Имя файла для копии: если имя уже занято, добавляем «(копия)».
///
/// Используется при вставке из буфера обмена — существующий файл
/// перезаписывать нельзя.
fn unique_copy_name(dir: &std::path::Path, name: &str) -> String {
    if !dir.join(name).exists() {
        return name.to_string();
    }
    let mut index = 1u32;
    loop {
        let candidate = copy_name(name, index);
        if !dir.join(&candidate).exists() {
            return candidate;
        }
        index = index.saturating_add(1);
    }
}

/// Имя копии с номером: `файл (копия).txt`, `файл (копия 2).txt`, …
fn copy_name(name: &str, index: u32) -> String {
    let path = std::path::Path::new(name);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| name.to_string());
    let ext = path
        .extension()
        .map(|s| format!(".{}", s.to_string_lossy()));
    let suffix = if index <= 1 {
        " (копия)".to_string()
    } else {
        format!(" (копия {index})")
    };
    match ext {
        Some(e) => format!("{stem}{suffix}{e}"),
        None => format!("{stem}{suffix}"),
    }
}

/// Перемещает выделение в списке файлов.
///
/// GTK4 не обрабатывает стрелки в `GtkListBox` сам (в отличие от GTK3),
/// поэтому навигацию по списку приходится делать вручную — иначе выделение
/// не двигается клавишами.
fn move_selection(list: &ListBox, key: &str) {
    // Собираем строки списка.
    let mut rows: Vec<ListBoxRow> = Vec::new();
    let mut child = list.first_child();
    while let Some(widget) = child {
        if let Some(row) = widget.downcast_ref::<ListBoxRow>() {
            rows.push((*row).clone());
        }
        child = widget.next_sibling();
    }
    if rows.is_empty() {
        return;
    }

    let current = list.selected_row().map(|row| row.index()).unwrap_or(-1);
    let last_index = (rows.len() - 1) as i32;
    let next = match key {
        "Up" => {
            if current <= 0 {
                0
            } else {
                current - 1
            }
        }
        "Down" => {
            if current < 0 {
                0
            } else {
                (current + 1).min(last_index)
            }
        }
        "Home" => 0,
        "End" => last_index,
        _ => return,
    };

    if next >= 0 {
        list.select_row(Some(&rows[next as usize]));
    }
}

/// Выбранный элемент списка (None — «..» или ничего не выбрано).
fn selected_entry(list: &ListBox, entries: &Rc<RefCell<Vec<Entry>>>) -> Option<Entry> {
    let row = list.selected_row()?;
    let index = row.index();
    if index <= 0 {
        return None;
    }
    entries.borrow().get(index as usize - 1).cloned()
}

/// Имя выбранного элемента списка (None — «..» или ничего не выбрано).
fn selected_name(list: &ListBox, entries: &Rc<RefCell<Vec<Entry>>>) -> Option<String> {
    selected_entry(list, entries).map(|entry| entry.name)
}

/// Проверяет имя, введённое в диалоге: без путей и переходов вверх.
fn valid_name(name: &str) -> bool {
    let name = name.trim();
    !name.is_empty() && name != "." && name != ".." && !name.contains('/') && !name.contains('\\')
}

/// Родительское окно для модального диалога.
fn parent_window(widget: &impl IsA<gtk4::Widget>) -> Option<gtk4::Window> {
    widget
        .root()
        .and_then(|root| root.downcast::<gtk4::Window>().ok())
}

/// Небольшой диалог ввода строки (F6/F7 в духе Far).
fn ask_text(
    parent: Option<gtk4::Window>,
    title: &str,
    label: &str,
    initial: &str,
    on_ok: Rc<dyn Fn(String)>,
) {
    let window = gtk4::Window::builder()
        .title(title)
        .modal(true)
        .default_width(380)
        .resizable(false)
        .build();
    if let Some(parent) = parent.as_ref() {
        window.set_transient_for(Some(parent));
    }

    let content = GtkBox::new(gtk4::Orientation::Vertical, 8);
    for m in ["margin-top", "margin-bottom", "margin-start", "margin-end"] {
        content.set_property(m, 12);
    }
    let caption = Label::new(Some(label));
    caption.set_xalign(0.0);
    content.append(&caption);

    let entry = gtk4::Entry::new();
    entry.set_text(initial);
    entry.select_region(0, -1);
    content.append(&entry);

    let buttons = GtkBox::new(gtk4::Orientation::Horizontal, 8);
    buttons.set_halign(gtk4::Align::End);
    let cancel = gtk4::Button::with_label("Отмена");
    let ok = gtk4::Button::with_label("OK");
    ok.add_css_class("suggested-action");
    buttons.append(&cancel);
    buttons.append(&ok);
    content.append(&buttons);
    window.set_child(Some(&content));
    window.set_default_widget(Some(&ok));

    {
        let window = window.clone();
        cancel.connect_clicked(move |_| window.close());
    }
    {
        let window = window.clone();
        let entry = entry.clone();
        let on_ok = on_ok.clone();
        ok.connect_clicked(move |_| {
            let value = entry.text().trim().to_string();
            if value.is_empty() {
                return;
            }
            window.close();
            on_ok(value);
        });
    }
    {
        let ok = ok.clone();
        entry.connect_activate(move |_| ok.emit_clicked());
    }

    window.present();
    entry.grab_focus();
}

/// Подтверждение потенциально разрушительной операции.
fn confirm(parent: Option<gtk4::Window>, title: &str, message: &str, on_ok: Rc<dyn Fn()>) {
    let dialog = gtk4::MessageDialog::builder()
        .modal(true)
        .message_type(gtk4::MessageType::Question)
        .text(title)
        .secondary_text(message)
        .build();
    if let Some(parent) = parent.as_ref() {
        dialog.set_transient_for(Some(parent));
    }
    dialog.add_button("Отмена", gtk4::ResponseType::Cancel);
    dialog.add_button("Продолжить", gtk4::ResponseType::Accept);
    dialog.set_default_response(gtk4::ResponseType::Cancel);
    dialog.connect_response(move |dialog, response| {
        if response == gtk4::ResponseType::Accept {
            on_ok();
        }
        dialog.close();
    });
    dialog.present();
}

/// Удаляет локальный файл или каталог (каталог — рекурсивно).
fn remove_local(path: &std::path::Path) -> std::io::Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Уникальное имя копии в удалённом каталоге.
///
/// Сравнение без учёта регистра: SFTP-сервер может работать на Windows, где
/// `Report.txt` и `report.txt` — один и тот же файл.
fn unique_remote_name(entries: &[Entry], name: &str) -> String {
    let taken = |candidate: &str| {
        let candidate = candidate.to_lowercase();
        entries
            .iter()
            .any(|entry| entry.name.to_lowercase() == candidate)
    };
    if !taken(name) {
        return name.to_string();
    }
    let mut index = 1u32;
    loop {
        let candidate = copy_name(name, index);
        if !taken(&candidate) {
            return candidate;
        }
        index = index.saturating_add(1);
    }
}

/// «Человекочитаемый» размер файла.
fn human_size(size: u64) -> String {
    const UNITS: [&str; 5] = ["Б", "КБ", "МБ", "ГБ", "ТБ"];
    let mut value = size as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{size} {}", UNITS[0])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str) -> Entry {
        Entry {
            name: name.to_string(),
            is_dir: false,
            size: 0,
            modified: 0,
        }
    }

    #[test]
    fn remote_copy_name_skips_existing_copies() {
        let entries = vec![entry("report.txt"), entry("report (копия).txt")];
        assert_eq!(
            unique_remote_name(&entries, "report.txt"),
            "report (копия 2).txt"
        );
        assert_eq!(unique_remote_name(&entries, "new.txt"), "new.txt");
    }

    #[test]
    fn remote_copy_name_respects_windows_case() {
        let entries = vec![entry("REPORT.TXT")];
        assert_eq!(
            unique_remote_name(&entries, "report.txt"),
            "report (копия).txt"
        );
    }

    #[test]
    fn remote_copy_name_respects_cyrillic_case() {
        let entries = vec![entry("ОТЧЁТ.TXT")];
        assert_eq!(
            unique_remote_name(&entries, "отчёт.txt"),
            "отчёт (копия).txt"
        );
    }

    #[test]
    fn local_copy_name_skips_existing_copies() {
        let dir = std::env::temp_dir().join(format!(
            "remotix-copy-names-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("report.txt"), b"one").unwrap();
        std::fs::write(dir.join("report (копия).txt"), b"two").unwrap();
        assert_eq!(unique_copy_name(&dir, "report.txt"), "report (копия 2).txt");
        assert_eq!(unique_copy_name(&dir, "other.txt"), "other.txt");
        let _ = std::fs::remove_dir_all(dir);
    }
}
