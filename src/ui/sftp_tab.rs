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

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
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
    /// Переключить существующую SSH-сессию на SFTP от root.
    ElevateRoot(String),
    /// Вернуться к обычному SFTP от вошедшего пользователя.
    DropRoot,
    /// Прочитать удалённый файл для F3/F4.
    ReadText {
        name: String,
        editable: bool,
    },
    /// Сохранить изменённый текст удалённого файла.
    WriteText {
        name: String,
        content: String,
    },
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
    /// Текущий режим root включён/выключен.
    RootMode(bool),
    /// Содержимое удалённого файла для встроенного просмотрщика/редактора.
    FileText {
        name: String,
        content: String,
        editable: bool,
    },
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
            let from = local_dir
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .join(&name);
            let mut last = None;
            panel
                .upload_with_progress(&from, &name, &mut |done, total| {
                    send_progress(tx_ui, &name, done, total, &mut last);
                })
                .map(|_| format!("Файл {name} загружен на сервер"))
        }
        ToSftp::Download(name) => {
            let to = local_dir
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .join(&name);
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
        ToSftp::ElevateRoot(password) => {
            panel.use_root(Some(&password))?;
            let _ = tx_ui.send(ToUi::RootMode(true));
            Ok("SFTP: режим root включён, доступны все каталоги".to_string())
        }
        ToSftp::DropRoot => {
            panel.use_user()?;
            let _ = tx_ui.send(ToUi::RootMode(false));
            Ok("SFTP: режим root выключен".to_string())
        }
        ToSftp::ReadText { name, editable } => {
            let content = panel.read_text(&name)?;
            let _ = tx_ui.send(ToUi::FileText {
                name,
                content,
                editable,
            });
            Ok(String::new())
        }
        ToSftp::WriteText { name, content } => {
            panel.write_text(&name, &content)?;
            Ok(format!("Файл {name} сохранён"))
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

/// Функция перечитывания панели; хранится в Rc, потому что нужна и
/// клавиатуре, и кнопкам действий.
type ReloadFn = Rc<dyn Fn()>;
/// Ячейка, в которую локальная панель кладёт своё замыкание перечитывания.
type ReloadSlot = Rc<RefCell<Option<ReloadFn>>>;

/// Действие кнопки панели функций.
#[derive(Clone, Copy)]
enum BarAction {
    Rename,
    View,
    Edit,
    Copy,
    Mkdir,
    Delete,
}

/// Контекст одной панели для общих действий кнопок и клавиатуры.
struct BarPane {
    remote: bool,
    list: ListBox,
    entries: Rc<RefCell<Vec<Entry>>>,
    tx: mpsc::Sender<ToSftp>,
    local_dir: Arc<Mutex<PathBuf>>,
    remote_entries: Rc<RefCell<Vec<Entry>>>,
    status: Label,
    /// Перечитать локальную панель (для удалённой — пустая заглушка).
    reload: Rc<dyn Fn()>,
}

impl BarPane {
    fn selected(&self) -> Option<Entry> {
        selected_entry(&self.list, &self.entries)
    }

    fn parent(&self) -> Option<gtk4::Window> {
        parent_window(&self.list)
    }

    fn run(&self, action: BarAction) {
        let selected = self.selected();
        let parent = self.parent();
        match action {
            BarAction::Rename => {
                let Some(entry) = selected else { return };
                if self.remote {
                    rename_remote(parent, self.tx.clone(), &entry);
                } else {
                    rename_local(
                        parent,
                        self.local_dir.clone(),
                        self.reload.clone(),
                        self.status.clone(),
                        &entry,
                    );
                }
            }
            BarAction::View | BarAction::Edit => {
                let Some(entry) = selected else { return };
                if entry.is_dir {
                    self.status
                        .set_text("Для каталога просмотр/правка недоступны");
                    return;
                }
                let editable = matches!(action, BarAction::Edit);
                if self.remote {
                    if self
                        .tx
                        .send(ToSftp::ReadText {
                            name: entry.name.clone(),
                            editable,
                        })
                        .is_ok()
                    {
                        self.status.set_text(&format!(
                            "Чтение {}{}…",
                            entry.name,
                            if editable { " для правки" } else { "" }
                        ));
                    }
                } else {
                    let path = self
                        .local_dir
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .join(&entry.name);
                    open_local_text(
                        parent,
                        &path,
                        editable,
                        self.reload.clone(),
                        self.status.clone(),
                    );
                }
            }
            BarAction::Copy => {
                let Some(entry) = selected else { return };
                if entry.is_dir {
                    self.status
                        .set_text("Копирование каталогов целиком пока не поддерживается");
                    return;
                }
                if self.remote {
                    copy_remote_to_local(
                        parent,
                        self.tx.clone(),
                        self.local_dir.clone(),
                        self.status.clone(),
                        &entry,
                    );
                } else {
                    copy_local_to_remote(
                        parent,
                        self.tx.clone(),
                        self.remote_entries.clone(),
                        self.status.clone(),
                        &entry,
                    );
                }
            }
            BarAction::Mkdir => {
                if self.remote {
                    mkdir_remote(parent, self.tx.clone());
                } else {
                    mkdir_local(
                        parent,
                        self.local_dir.clone(),
                        self.reload.clone(),
                        self.status.clone(),
                    );
                }
            }
            BarAction::Delete => {
                let Some(entry) = selected else { return };
                if self.remote {
                    delete_remote(parent, self.tx.clone(), &entry);
                } else {
                    delete_local(
                        parent,
                        self.local_dir.clone(),
                        self.reload.clone(),
                        self.status.clone(),
                        &entry,
                    );
                }
            }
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

        let root_active = Rc::new(Cell::new(profile.ssh_options.su_to_root));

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

        // ---------------- Панель функций ----------------
        // Дублирует горячие клавиши кнопками: заказчик просил видимые
        // F2/F3/F4 и остальные действия, а не только скрытые сочетания.
        let actions = GtkBox::new(gtk4::Orientation::Horizontal, 4);
        for m in ["margin-top", "margin-bottom", "margin-start", "margin-end"] {
            actions.set_property(m, 4);
        }
        let mk_action = |label: &str, tip: &str| {
            let b = gtk4::Button::with_label(label);
            b.set_tooltip_text(Some(tip));
            b
        };
        let f2 = mk_action("F2 Имя", "Переименовать выделенный объект");
        let f3 = mk_action("F3 Просмотр", "Открыть файл для просмотра");
        let f4 = mk_action("F4 Правка", "Открыть текстовый файл для редактирования");
        let f5 = mk_action("F5 Копир.", "Копировать в соседнюю панель");
        let f6 = mk_action("F6 Имя", "Переименовать (как F2)");
        let f7 = mk_action("F7 Каталог", "Создать каталог");
        let f8 = mk_action("F8 Удалить", "Удалить объект");
        let f10 = mk_action("F10 Закрыть", "Закрыть вкладку SFTP");
        let refresh_btn = mk_action("⟳", "Обновить удалённый каталог (Ctrl+R)");
        let root_btn = mk_action(
            if root_active.get() {
                "root ✓"
            } else {
                "root"
            },
            "Включить/выключить SFTP от root через sudo/su",
        );
        for b in [
            &f2,
            &f3,
            &f4,
            &f5,
            &f6,
            &f7,
            &f8,
            &f10,
            &refresh_btn,
            &root_btn,
        ] {
            actions.append(b);
        }
        root.append(&actions);

        {
            let tx = tx_sftp.clone();
            let active = root_active.clone();
            let btn = root_btn.clone();
            let root_weak = root.downgrade();
            let status = status.clone();
            root_btn.connect_clicked(move |_| {
                if active.get() {
                    btn.set_label("Переключение…");
                    status.set_text("Возврат к SFTP от обычного пользователя…");
                    let _ = tx.send(ToSftp::DropRoot);
                    return;
                }
                // Всегда спрашиваем пароль при ручном повышении. Сохранённый
                // в профиле пароль уже был испробован при открытии вкладки;
                // если он устарел, повторять его из кнопки бессмысленно.
                let parent = root_weak.upgrade().and_then(|w| parent_window(&w));
                let tx = tx.clone();
                let btn = btn.clone();
                let status = status.clone();
                ask_password(
                    parent,
                    "SFTP от root",
                    "Пароль root для sudo/su:",
                    Rc::new(move |password| {
                        if password.is_empty() {
                            status.set_text("Пароль root не введён");
                            return;
                        }
                        btn.set_label("Переключение…");
                        status.set_text("Включение SFTP от root…");
                        let _ = tx.send(ToSftp::ElevateRoot(password));
                    }),
                );
            });
        }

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
                let tx_panic = tx_ui.clone();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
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
                    let mut root_warning = None;
                    let mut panel =
                        match SftpPanel::new_with_host_key(&profile, bastion.as_ref(), &host_key) {
                            Ok(p) => p,
                            Err(e) if profile.ssh_options.su_to_root => {
                                // Профиль просит root, но sudo/su не сработали
                                // (нет сохранённого пароля, другой пароль,
                                // политика sudo). Не показываем тупиковую
                                // ошибку: открываем обычный SFTP, а повышение
                                // можно повторить кнопкой «root».
                                let mut user_profile = profile.clone();
                                user_profile.ssh_options.su_to_root = false;
                                match SftpPanel::new_with_host_key(
                                    &user_profile,
                                    bastion.as_ref(),
                                    &host_key,
                                ) {
                                    Ok(p) => {
                                        root_warning = Some(format!(
                                        "SFTP открыт от имени пользователя. Root недоступен: {}",
                                        crate::logging::sanitize(&e)
                                    ));
                                        p
                                    }
                                    Err(e2) => {
                                        let _ = tx_ui.send(ToUi::Error(format!(
                                            "Не удалось подключиться: {e2} (root: {e})"
                                        )));
                                        return;
                                    }
                                }
                            }
                            Err(e) => {
                                let _ = tx_ui
                                    .send(ToUi::Error(format!("Не удалось подключиться: {e}")));
                                return;
                            }
                        };
                    let root_active = panel.is_root();
                    let _ = tx_ui.send(ToUi::RootMode(root_active));
                    let _ = tx_ui.send(ToUi::Status(root_warning.unwrap_or_else(|| {
                        if root_active {
                            "SFTP-сессия установлена (root)".to_string()
                        } else {
                            "SFTP-сессия установлена".to_string()
                        }
                    })));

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
                                    || last_listing.as_ref().is_none_or(
                                        |(last_path, last_files)| {
                                            last_path != &path || last_files != &files
                                        },
                                    );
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
                }));
                if outcome.is_err() {
                    let log = crate::logging::crash_log_path().display().to_string();
                    let _ = tx_panic.send(ToUi::Error(format!(
                        "Внутренняя ошибка SFTP-потока. Подробности записаны в {log}"
                    )));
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
            let root_active_out = root_active.clone();
            let root_btn_out = root_btn.clone();
            let tx_sftp_out = tx_sftp.clone();
            let root_weak = root.downgrade();

            // Состояние соединения должно жить между вызовами таймера:
            // иначе ошибка отдельной операции (например, chmod) считалась
            // ошибкой первичного подключения и помечала вкладку сбойной.
            let mut connected = false;
            glib::timeout_add_local(Duration::from_millis(150), move || {
                // До подтверждённого подключения любая ошибка — это ошибка
                // начального соединения, а не сбой отдельной операции.
                loop {
                    match rx_ui.try_recv() {
                        Ok(ToUi::Remote(files, path)) => {
                            let title = if root_active_out.get() {
                                format!("Сервер (root): {path}")
                            } else {
                                format!("Сервер: {path}")
                            };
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
                            root_btn_out.set_label(if root_active_out.get() {
                                "root ✓"
                            } else {
                                "root"
                            });
                        }
                        Ok(ToUi::RootMode(active)) => {
                            root_active_out.set(active);
                            root_btn_out.set_label(if active { "root ✓" } else { "root" });
                        }
                        Ok(ToUi::FileText {
                            name,
                            content,
                            editable,
                        }) => {
                            let save: Option<Rc<dyn Fn(String)>> = if editable {
                                let tx = tx_sftp_out.clone();
                                let save_name = name.clone();
                                Some(Rc::new(move |text| {
                                    let _ = tx.send(ToSftp::WriteText {
                                        name: save_name.clone(),
                                        content: text,
                                    });
                                }))
                            } else {
                                None
                            };
                            let parent = root_weak.upgrade().and_then(|w| parent_window(&w));
                            show_text_window(
                                parent,
                                &format!("Сервер: {name}"),
                                &content,
                                editable,
                                save,
                            );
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
        // Замыкание перечитывания создаётся внутри блока, а панели действий
        // нужно снаружи: сохраняем его в ячейку.
        let local_reload_slot: ReloadSlot = Rc::new(RefCell::new(None));
        {
            let dir = local_dir.clone();
            let list = local_list.clone();
            let path = local_path.clone();
            let entries = local_entries.clone();
            let tx = tx_sftp.clone();
            let reload_slot = local_reload_slot.clone();

            // Перечитать локальный каталог. Rc нужен и клавиатуре, и кнопкам
            // панели действий, поэтому замыкание стирается до dyn Fn.
            let reload: Rc<dyn Fn()> = {
                let dir = dir.clone();
                let list = list.clone();
                let path = path.clone();
                let entries = entries.clone();
                Rc::new(move || {
                    let current = dir.lock().unwrap_or_else(|e| e.into_inner()).clone();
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
                })
            };
            *reload_slot.borrow_mut() = Some(reload.clone());
            reload();

            // Вход в каталог.
            let activate: Rc<dyn Fn(i32)> = {
                let reload = reload.clone();
                let dir = dir.clone();
                let entries = entries.clone();
                Rc::new(move |index: i32| {
                    let mut current = dir.lock().unwrap_or_else(|e| e.into_inner());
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
                                        let current =
                                            dir.lock().unwrap_or_else(|e| e.into_inner()).clone();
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
                                        let to = dir
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .join(&name);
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
                                let path = dir
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .join(&entry.name);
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
                            let mut current = dir.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(parent) = current.parent() {
                                *current = parent.to_path_buf();
                            }
                            drop(current);
                            reload();
                            return glib::Propagation::Stop;
                        }
                        Some("F3") | Some("F4") => {
                            // F3 — просмотр, F4 — правка локального файла.
                            if let Some(entry) = selected {
                                if entry.is_dir {
                                    status.set_text("Для каталога просмотр/правка недоступны");
                                    return glib::Propagation::Stop;
                                }
                                let path = dir
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .join(&entry.name);
                                let editable = key.name().as_deref() == Some("F4");
                                let reload = reload.clone();
                                let status = status.clone();
                                open_local_text(parent, &path, editable, reload, status);
                            }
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
                        Some("F2") | Some("F6") => {
                            // Переименовать локально. F2 — привычная
                            // клавиша переименования в файловых менеджерах,
                            // F6 оставлена для совместимости.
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
                                        let from = dir
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .join(&name);
                                        let to = dir
                                            .lock()
                                            .unwrap_or_else(|e| e.into_inner())
                                            .join(&new_name);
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
                                    let path =
                                        dir.lock().unwrap_or_else(|e| e.into_inner()).join(&name);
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
                                let path = dir
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .join(&entry.name);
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
                        Some("F3") | Some("F4") => {
                            // F3 — просмотр, F4 — правка файла на сервере.
                            if let Some(entry) = selected {
                                if entry.is_dir {
                                    status.set_text("Для каталога просмотр/правка недоступны");
                                    return glib::Propagation::Stop;
                                }
                                let editable = key.name().as_deref() == Some("F4");
                                let name = entry.name;
                                if tx
                                    .send(ToSftp::ReadText {
                                        name: name.clone(),
                                        editable,
                                    })
                                    .is_ok()
                                {
                                    status.set_text(&format!(
                                        "Чтение {name}{}…",
                                        if editable { " для правки" } else { "" }
                                    ));
                                }
                            }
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
                                let to = local_dir.lock().unwrap_or_else(|e| e.into_inner()).join(&name);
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
                        Some("F2") | Some("F6") => {
                            // Переименовать на сервере (F2 или F6).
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

        // ---------------- Кнопки действий и активная панель ----------------
        let active_remote = Rc::new(Cell::new(true));
        {
            let active = active_remote.clone();
            let focus = gtk4::EventControllerFocus::new();
            focus.connect_enter(move |_| active.set(false));
            local_list.add_controller(focus);

            let active = active_remote.clone();
            let focus = gtk4::EventControllerFocus::new();
            focus.connect_enter(move |_| active.set(true));
            remote_list.add_controller(focus);
        }

        {
            let local_reload = local_reload_slot
                .borrow()
                .clone()
                .expect("локальная панель инициализирована");
            let local_ctx = Rc::new(BarPane {
                remote: false,
                list: local_list.clone(),
                entries: local_entries.clone(),
                tx: tx_sftp.clone(),
                local_dir: local_dir.clone(),
                remote_entries: remote_entries.clone(),
                status: status.clone(),
                reload: local_reload.clone(),
            });
            let remote_ctx = Rc::new(BarPane {
                remote: true,
                list: remote_list.clone(),
                entries: remote_entries.clone(),
                tx: tx_sftp.clone(),
                local_dir: local_dir.clone(),
                remote_entries: remote_entries.clone(),
                status: status.clone(),
                reload: local_reload,
            });

            for (button, action) in [
                (f2, BarAction::Rename),
                (f3, BarAction::View),
                (f4, BarAction::Edit),
                (f5, BarAction::Copy),
                (f6, BarAction::Rename),
                (f7, BarAction::Mkdir),
                (f8, BarAction::Delete),
            ] {
                let local_ctx = local_ctx.clone();
                let remote_ctx = remote_ctx.clone();
                let active = active_remote.clone();
                let local_list = local_list.clone();
                let remote_list = remote_list.clone();
                button.connect_clicked(move |_| {
                    let (ctx, list) = if active.get() {
                        (remote_ctx.clone(), remote_list.clone())
                    } else {
                        (local_ctx.clone(), local_list.clone())
                    };
                    list.grab_focus();
                    ctx.run(action);
                });
            }

            {
                let tx = tx_sftp.clone();
                refresh_btn.connect_clicked(move |_| {
                    let _ = tx.send(ToSftp::Refresh);
                });
            }
            {
                let on_close = on_close.clone();
                f10.connect_clicked(move |_| on_close());
            }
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

/// Переименование локального файла (кнопка F2/F6).
fn rename_local(
    parent: Option<gtk4::Window>,
    dir: Arc<Mutex<PathBuf>>,
    reload: Rc<dyn Fn()>,
    status: Label,
    entry: &Entry,
) {
    let name = entry.name.clone();
    let initial = name.clone();
    let confirm_parent = parent.clone();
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
            let from = dir.lock().unwrap_or_else(|e| e.into_inner()).join(&name);
            let to = dir
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .join(&new_name);
            if from == to {
                return;
            }
            if to.exists() {
                // На регистронезависимой ФС `to` может указывать на тот же
                // объект, что и `from`; удалять его нельзя.
                if let (Ok(from_real), Ok(to_real)) =
                    (std::fs::canonicalize(&from), std::fs::canonicalize(&to))
                {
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
                                status.set_text(&format!("Переименовано в {new_name}"));
                                reload();
                            }
                            Err(e) => status.set_text(&format!("Переименование: {e}")),
                        }
                    }),
                );
            } else {
                match std::fs::rename(&from, &to) {
                    Ok(()) => {
                        status.set_text(&format!("Переименовано в {new_name}"));
                        reload();
                    }
                    Err(e) => status.set_text(&format!("Переименование: {e}")),
                }
            }
        }),
    );
}

/// Переименование файла на сервере (кнопка F2/F6).
fn rename_remote(parent: Option<gtk4::Window>, tx: mpsc::Sender<ToSftp>, entry: &Entry) {
    let name = entry.name.clone();
    let initial = name.clone();
    ask_text(
        parent,
        "Переименовать на сервере",
        "Новое имя:",
        &initial,
        Rc::new(move |new_name| {
            if !valid_name(&new_name) || new_name == name {
                return;
            }
            let _ = tx.send(ToSftp::Rename(name.clone(), new_name));
        }),
    );
}

/// Создание локального каталога.
fn mkdir_local(
    parent: Option<gtk4::Window>,
    dir: Arc<Mutex<PathBuf>>,
    reload: Rc<dyn Fn()>,
    status: Label,
) {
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
            let path = dir.lock().unwrap_or_else(|e| e.into_inner()).join(&name);
            match std::fs::create_dir(&path) {
                Ok(()) => {
                    status.set_text(&format!("Каталог {name} создан"));
                    reload();
                }
                Err(e) => status.set_text(&format!("Создание каталога {name}: {e}")),
            }
        }),
    );
}

/// Создание каталога на сервере.
fn mkdir_remote(parent: Option<gtk4::Window>, tx: mpsc::Sender<ToSftp>) {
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
}

/// Удаление локального объекта с подтверждением.
fn delete_local(
    parent: Option<gtk4::Window>,
    dir: Arc<Mutex<PathBuf>>,
    reload: Rc<dyn Fn()>,
    status: Label,
    entry: &Entry,
) {
    let path = dir
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .join(&entry.name);
    let name = entry.name.clone();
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

/// Удаление объекта на сервере с подтверждением.
fn delete_remote(parent: Option<gtk4::Window>, tx: mpsc::Sender<ToSftp>, entry: &Entry) {
    let name = entry.name.clone();
    confirm(
        parent,
        "Удалить объект на сервере?",
        &format!("{name} будет удалён без возможности восстановления."),
        Rc::new(move || {
            let _ = tx.send(ToSftp::Remove(name.clone()));
        }),
    );
}

/// Копирование локального файла на сервер (F5 на локальной панели).
fn copy_local_to_remote(
    parent: Option<gtk4::Window>,
    tx: mpsc::Sender<ToSftp>,
    remote_entries: Rc<RefCell<Vec<Entry>>>,
    status: Label,
    entry: &Entry,
) {
    let name = entry.name.clone();
    let send_name = name.clone();
    let tx_send = tx.clone();
    let send: Rc<dyn Fn()> = Rc::new(move || {
        let _ = tx_send.send(ToSftp::Upload(send_name.clone()));
    });
    if remote_entries
        .borrow()
        .iter()
        .any(|entry| entry.name == name)
    {
        confirm(
            parent,
            "Перезаписать файл на сервере?",
            &format!("{name} уже существует в текущем каталоге сервера."),
            send,
        );
    } else {
        status.set_text(&format!("Загрузка {name} на сервер…"));
        send();
    }
}

/// Копирование файла с сервера в локальный каталог (F5 на удалённой панели).
fn copy_remote_to_local(
    parent: Option<gtk4::Window>,
    tx: mpsc::Sender<ToSftp>,
    local_dir: Arc<Mutex<PathBuf>>,
    status: Label,
    entry: &Entry,
) {
    let name = entry.name.clone();
    let to = local_dir
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .join(&name);
    let send_name = name.clone();
    let tx_send = tx.clone();
    let send: Rc<dyn Fn()> = Rc::new(move || {
        let _ = tx_send.send(ToSftp::Download(send_name.clone()));
    });
    if to.exists() {
        confirm(
            parent,
            "Перезаписать локальный файл?",
            &format!("{name} уже существует в локальном каталоге."),
            send,
        );
    } else {
        status.set_text(&format!("Скачивание {name}…"));
        send();
    }
}

/// Открывает локальный текстовый файл во встроенном просмотрщике/редакторе.
fn open_local_text(
    parent: Option<gtk4::Window>,
    path: &std::path::Path,
    editable: bool,
    reload: Rc<dyn Fn()>,
    status: Label,
) {
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(e) => {
            status.set_text(&format!("{}: {e}", path.display()));
            return;
        }
    };
    if meta.len() > crate::ui::sftp_client::MAX_TEXT_FILE as u64 {
        status.set_text(&format!(
            "{}: файл слишком большой для просмотра/правки ({} байт)",
            path.display(),
            meta.len()
        ));
        return;
    }
    let content = match std::fs::read(path)
        .map_err(|e| e.to_string())
        .and_then(|bytes| String::from_utf8(bytes).map_err(|_| "не UTF-8".to_string()))
    {
        Ok(text) => text,
        Err(e) => {
            status.set_text(&format!("{}: {e}", path.display()));
            return;
        }
    };
    let save: Option<Rc<dyn Fn(String)>> = if editable {
        let path = path.to_path_buf();
        let display = path.display().to_string();
        Some(Rc::new(move |text| {
            match std::fs::write(&path, text.as_bytes()) {
                Ok(()) => {
                    status.set_text(&format!("Файл {display} сохранён"));
                    reload();
                }
                Err(e) => status.set_text(&format!("Запись {display}: {e}")),
            }
        }))
    } else {
        None
    };
    show_text_window(
        parent,
        &format!("Локальный: {}", path.display()),
        &content,
        editable,
        save,
    );
}

/// Показывает текст в отдельном окне; для F4 добавляет кнопку сохранения.
fn show_text_window(
    parent: Option<gtk4::Window>,
    title: &str,
    content: &str,
    editable: bool,
    on_save: Option<Rc<dyn Fn(String)>>,
) {
    let window = gtk4::Window::builder()
        .title(title)
        .default_width(800)
        .default_height(600)
        .build();
    if let Some(parent) = parent.as_ref() {
        window.set_transient_for(Some(parent));
    }
    let root = GtkBox::new(gtk4::Orientation::Vertical, 0);
    let view = gtk4::TextView::new();
    view.set_editable(editable);
    view.set_monospace(true);
    view.set_wrap_mode(gtk4::WrapMode::WordChar);
    view.buffer().set_text(content);
    let scrolled = ScrolledWindow::new();
    scrolled.set_child(Some(&view));
    scrolled.set_vexpand(true);
    root.append(&scrolled);

    let buttons = GtkBox::new(gtk4::Orientation::Horizontal, 8);
    for m in ["margin-top", "margin-bottom", "margin-start", "margin-end"] {
        buttons.set_property(m, 8);
    }
    buttons.set_halign(gtk4::Align::End);
    if let Some(on_save) = on_save {
        let save = gtk4::Button::with_label("Сохранить");
        save.add_css_class("suggested-action");
        {
            let window = window.clone();
            let view = view.clone();
            save.connect_clicked(move |_| {
                let buffer = view.buffer();
                let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
                on_save(text.to_string());
                window.close();
            });
        }
        buttons.append(&save);
    }
    let close = gtk4::Button::with_label("Закрыть");
    {
        let window = window.clone();
        close.connect_clicked(move |_| window.close());
    }
    buttons.append(&close);
    root.append(&buttons);
    window.set_child(Some(&root));
    window.present();
    view.grab_focus();
}

/// Диалог ввода пароля для переключения SFTP на root.
fn ask_password(parent: Option<gtk4::Window>, title: &str, label: &str, on_ok: Rc<dyn Fn(String)>) {
    let window = gtk4::Window::builder()
        .title(title)
        .modal(true)
        .default_width(400)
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
    let entry = gtk4::PasswordEntry::new();
    entry.set_activates_default(true);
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
            let password = entry.text().to_string();
            window.close();
            on_ok(password);
        });
    }
    {
        let ok = ok.clone();
        entry.connect_activate(move |_| ok.emit_clicked());
    }
    window.present();
    entry.grab_focus();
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
