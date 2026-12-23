//! Главное окно Remotix.
//!
//! Оформление повторяет макет `mockup.html`: шапка окна с поиском, боковая
//! панель со списком подключений, вкладки активных сессий и строка состояния.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{
    gio, glib, Box as GtkBox, Button, DropDown, Entry, HeaderBar, Image, Label, ListBox,
    ListBoxRow, MenuButton, Notebook, Orientation, Overlay, Paned, Popover, ScrolledWindow,
    SearchEntry, StringList,
};

use crate::app::AppState;
use crate::connect_target::ConnectTarget;
use crate::host_check;
use crate::models::{Profile, Protocol};
use crate::protocols::ssh::SshConnection;
use crate::ui::history_tab::HistoryTab;
use crate::ui::profile_editor::ProfileEditor;
use crate::ui::rdp_viewer::RdpViewer;
use crate::ui::sftp_tab::SftpTab;
use crate::ui::terminal::{TerminalExtras, TerminalTab};
use crate::ui::SessionState;
use crate::wol;

/// Что открыть после успешной проверки доступности узла.
#[derive(Clone, Copy, Debug)]
enum ConnectAction {
    /// Обычная сессия: SSH-терминал или RDP-просмотрщик.
    Session,
    /// Двухпанельный SFTP-клиент.
    Sftp,
}

/// Строка боковой панели: заголовок группы или подключение.
#[derive(Clone, Debug)]
enum SideRow {
    Group { id: i64, name: String, depth: usize },
    // В коробке: Profile заметно крупнее Group, Box держит enum компактным.
    Profile(Box<Profile>),
}

/// Тип вкладки сессии, которую можно восстановить при следующем запуске.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RestoreKind {
    Ssh,
    Sftp,
    Rdp,
}

impl RestoreKind {
    fn key(self) -> &'static str {
        match self {
            RestoreKind::Ssh => "ssh",
            RestoreKind::Sftp => "sftp",
            RestoreKind::Rdp => "rdp",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "ssh" => Some(RestoreKind::Ssh),
            "sftp" => Some(RestoreKind::Sftp),
            "rdp" => Some(RestoreKind::Rdp),
            _ => None,
        }
    }
}

/// Разбирает запись списка вкладок `kind:id` (например, `ssh:12`).
fn parse_restore_item(item: &str) -> Option<(RestoreKind, i64)> {
    let (kind, id) = item.split_once(':')?;
    let id = id.parse::<i64>().ok()?;
    (id > 0).then_some((RestoreKind::parse(kind)?, id))
}

/// Открытая вкладка сессии для восстановления: заголовок (он же ключ
/// дедупликации), профиль и тип вкладки.
#[derive(Clone, Debug)]
struct RestoreTab {
    title: String,
    profile_id: i64,
    kind: RestoreKind,
}

/// Действия разделения панелей для открытой вкладки SSH-терминала.
#[derive(Clone)]
struct TerminalSplit {
    profile: Profile,
    split: Rc<dyn Fn(&GtkBox) -> bool>,
    unsplit: Rc<dyn Fn() -> bool>,
    can_split: Rc<dyn Fn() -> bool>,
}

/// Главное окно: список подключений, вкладки сессий, строка состояния.
#[derive(Clone)]
pub struct MainWindow {
    /// Корневой контейнер окна (панель сессий + строка состояния).
    pub root: GtkBox,
    /// Шапка окна (заголовок, кнопки, поиск, меню).
    pub header: HeaderBar,
    state: Rc<AppState>,
    notebook: Notebook,
    search: SearchEntry,
    quick_entry: Entry,
    status: Label,
    sidebar: ListBox,
    welcome: GtkBox,
    /// Счётчик подключений в заголовке боковой панели.
    profiles_count: Label,
    /// Все профили из базы (до фильтрации) — для списка тегов.
    all: Rc<RefCell<Vec<Profile>>>,
    /// Строки боковой панели: индекс строки → группа/подключение.
    rows: Rc<RefCell<Vec<SideRow>>>,
    /// Свёрнутые группы (persist в настройках приложения).
    collapsed: Rc<RefCell<std::collections::HashSet<i64>>>,
    /// Выбранный тег-фильтр (None — показывать все).
    tag_filter: Rc<RefCell<Option<String>>>,
    /// Защита от рекурсии: пересборка списка тегов снова вызывает
    /// `selected_notify`, а тот — `refresh_profiles`.
    tag_updating: Rc<Cell<bool>>,
    tags_combo: DropDown,
    tags_list: StringList,
    /// Состояния активных сессий: (название, состояние).
    sessions: Rc<RefCell<Vec<(String, SessionState)>>>,
    /// Открытые вкладки сессий: (название, страница).
    session_pages: Rc<RefCell<Vec<(String, gtk4::Widget)>>>,
    /// Вкладки, которые нужно открыть при следующем запуске.
    restore_tabs: Rc<RefCell<Vec<RestoreTab>>>,
    /// Разделение панелей терминалов: название вкладки → действия.
    terminal_splits: Rc<RefCell<Vec<(String, TerminalSplit)>>>,
}

impl MainWindow {
    pub fn new(state: AppState) -> Self {
        let state = Rc::new(state);

        // ---------------- Шапка окна ----------------
        // Чистая современная шапка: слева фирменный знак, название и версия,
        // справа — только главное меню. Быстрые действия и поиск живут в
        // боковой панели и в приветственной карточке, не перегружая шапку.
        let header = HeaderBar::new();
        header.add_css_class("remotix-header");
        // Пустой заголовочный виджет нужен, чтобы GTK не выводил в центре
        // шапки системный заголовок окна поверх нашего фирменного блока.
        let title_spacer = Label::new(None);
        header.set_title_widget(Some(&title_spacer));

        let logo = crate::ui::logo::header_logo(30);
        let brand_title = Label::new(Some("Remotix"));
        brand_title.add_css_class("remotix-brand-title");
        brand_title.set_valign(gtk4::Align::Center);
        let brand_version = Label::new(Some(concat!("v", env!("CARGO_PKG_VERSION"))));
        brand_version.add_css_class("remotix-brand-version");
        brand_version.set_valign(gtk4::Align::Center);
        let brand = GtkBox::new(Orientation::Horizontal, 8);
        brand.add_css_class("remotix-brand");
        brand.append(&logo);
        brand.append(&brand_title);
        brand.append(&brand_version);
        header.pack_start(&brand);

        let menu_button = MenuButton::new();
        menu_button.set_icon_name("open-menu-symbolic");
        menu_button.add_css_class("remotix-menu-button");
        menu_button.set_tooltip_text(Some("Главное меню"));
        header.pack_end(&menu_button);

        // ---------------- Боковая панель ----------------
        let sidebar = ListBox::new();
        sidebar.set_selection_mode(gtk4::SelectionMode::Single);
        // В GTK4 список по умолчанию активируется одиночным щелчком. Для
        // профилей это неудобно: чтобы выбрать профиль для SFTP или
        // редактирования, приходилось бы каждый раз открывать сессию.
        // Подключаемся по двойному щелчку, как написано в README.
        sidebar.set_activate_on_single_click(false);
        sidebar.add_css_class("remotix-sidebar");

        let quick_caption = Label::new(Some("БЫСТРОЕ ПОДКЛЮЧЕНИЕ"));
        quick_caption.set_xalign(0.0);
        quick_caption.add_css_class("remotix-section-caption");

        let quick_entry = Entry::new();
        quick_entry.set_placeholder_text(Some("host, user@host, rdp://host"));
        quick_entry.add_css_class("remotix-quick-entry");
        quick_entry.set_tooltip_text(Some(
            "Подключение без создания профиля. По умолчанию SSH; схемы rdp://, \
             vnc:// и ssh:// выбирают протокол, порт можно указать через двоеточие. \
             Сохранённый профиль с тем же хостом и логином подхватит пароль/ключ.",
        ));
        let quick_btn = Button::with_label("Подключиться");
        quick_btn.add_css_class("suggested-action");
        quick_btn.add_css_class("remotix-quick-btn");
        quick_btn.set_hexpand(true);

        let quick_box = GtkBox::new(Orientation::Vertical, 7);
        for m in ["margin-top", "margin-bottom", "margin-start", "margin-end"] {
            quick_box.set_property(m, 12);
        }
        // Карточка: скруглённый фон выделит блок поиска/подключения
        // над остальной панелью.
        quick_box.add_css_class("remotix-quick");
        quick_box.append(&quick_caption);
        quick_box.append(&quick_entry);
        quick_box.append(&quick_btn);

        // Поиск перенесён из шапки в боковую панель: функция и Ctrl+F
        // сохраняются, а верхняя панель остаётся чистой.
        let search = SearchEntry::new();
        search.set_placeholder_text(Some("Поиск: имя, адрес, логин"));
        search.add_css_class("remotix-search");
        search.set_hexpand(true);
        search.set_margin_start(12);
        search.set_margin_end(12);
        search.set_margin_top(8);
        search.set_margin_bottom(2);
        search.set_tooltip_text(Some("Поиск по имени, адресу и логину (Ctrl+F)"));

        // Фильтр по тегу + кнопка создания группы.
        let tags_list = StringList::new(&["Все теги"]);
        let tags_combo = DropDown::builder().model(&tags_list).selected(0).build();
        tags_combo.add_css_class("remotix-tags-combo");
        tags_combo.set_hexpand(true);
        tags_combo.set_tooltip_text(Some("Показать подключения только с этим тегом"));
        let new_group_btn = Button::from_icon_name("folder-new-symbolic");
        new_group_btn.add_css_class("remotix-icon-button");
        new_group_btn.set_tooltip_text(Some("Новая группа подключений"));

        let tag_label = Label::new(Some("Тег:"));
        tag_label.add_css_class("remotix-field-caption");
        let filter_row = GtkBox::new(Orientation::Horizontal, 6);
        filter_row.add_css_class("remotix-filter-row");
        filter_row.set_margin_start(12);
        filter_row.set_margin_end(12);
        filter_row.set_margin_top(2);
        filter_row.set_margin_bottom(6);
        filter_row.append(&tag_label);
        filter_row.append(&tags_combo);
        filter_row.append(&new_group_btn);

        // Заголовок списка подключений со счётчиком.
        let sidebar_heading = GtkBox::new(Orientation::Horizontal, 6);
        sidebar_heading.add_css_class("remotix-sidebar-heading");
        let sidebar_heading_label = Label::new(Some("ПОДКЛЮЧЕНИЯ"));
        sidebar_heading_label.set_xalign(0.0);
        sidebar_heading_label.set_hexpand(true);
        sidebar_heading_label.add_css_class("remotix-section-caption");
        let profiles_count = Label::new(Some("0"));
        profiles_count.add_css_class("remotix-count-pill");
        sidebar_heading.append(&sidebar_heading_label);
        sidebar_heading.append(&profiles_count);

        let scroll = ScrolledWindow::new();
        scroll.set_child(Some(&sidebar));
        scroll.set_vexpand(true);
        scroll.set_hscrollbar_policy(gtk4::PolicyType::Never);

        let sidebar_box = GtkBox::new(Orientation::Vertical, 0);
        sidebar_box.add_css_class("remotix-sidebar-box");
        sidebar_box.append(&quick_box);
        sidebar_box.append(&gtk4::Separator::new(Orientation::Horizontal));
        sidebar_box.append(&search);
        sidebar_box.append(&filter_row);
        sidebar_box.append(&sidebar_heading);
        sidebar_box.append(&scroll);

        // ---------------- Вкладки сессий ----------------
        let notebook = Notebook::new();
        notebook.set_vexpand(true);
        notebook.set_scrollable(true);
        notebook.set_show_border(false);
        notebook.set_tab_pos(gtk4::PositionType::Top);

        // Приветственная карточка вместо голого текста: показывается, когда
        // нет открытых вкладок (поверх пустого блокнота).
        let welcome = GtkBox::new(Orientation::Vertical, 10);
        welcome.add_css_class("remotix-welcome");
        welcome.set_halign(gtk4::Align::Center);
        welcome.set_valign(gtk4::Align::Center);
        let welcome_icon = Image::from_icon_name("utilities-terminal-symbolic");
        welcome_icon.set_pixel_size(42);
        welcome_icon.add_css_class("remotix-welcome-icon");
        let welcome_title = Label::new(Some("Добро пожаловать в Remotix"));
        welcome_title.add_css_class("remotix-welcome-title");
        let welcome_text = Label::new(Some(
            "Выберите подключение в списке слева или создайте новое.\n\
             Быстрое подключение: host, user@host, rdp://host",
        ));
        welcome_text.set_justify(gtk4::Justification::Center);
        welcome_text.set_wrap(true);
        welcome_text.set_max_width_chars(54);
        welcome_text.add_css_class("remotix-welcome-text");
        let welcome_btn = Button::with_label("Создать профиль");
        welcome_btn.add_css_class("suggested-action");
        welcome_btn.add_css_class("remotix-welcome-cta");
        welcome_btn.set_halign(gtk4::Align::Center);
        welcome_btn.set_margin_top(6);
        welcome.append(&welcome_icon);
        welcome.append(&welcome_title);
        welcome.append(&welcome_text);
        welcome.append(&welcome_btn);

        let overlay = Overlay::new();
        overlay.set_child(Some(&notebook));
        overlay.add_overlay(&welcome);

        let paned = Paned::new(Orientation::Horizontal);
        paned.add_css_class("remotix-main-paned");
        paned.set_start_child(Some(&sidebar_box));
        paned.set_end_child(Some(&overlay));
        paned.set_position(300);
        paned.set_resize_start_child(false);
        paned.set_vexpand(true);
        // Боковую панель нельзя свернуть совсем: иначе рабочая область
        // «уезжает» влево и окно выглядит бесконечно широким.
        paned.connect_notify_local(Some("position"), move |paned, _| {
            if paned.position() < 200 {
                paned.set_position(200);
            }
        });

        // ---------------- Строка состояния ----------------
        let status = Label::new(Some("Готово"));
        status.set_xalign(0.0);
        // Ограничение ширины: иначе длинный текст (например, ошибка
        // подключения) растягивает строку состояния и всё окно. Полный
        // текст — во всплывающей подсказке.
        status.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        status.set_lines(1);
        status.set_max_width_chars(60);

        let history_btn = Button::from_icon_name("view-history-symbolic");
        history_btn.set_tooltip_text(Some("Журнал подключений"));
        let sftp_btn = Button::from_icon_name("folder-remote-symbolic");
        sftp_btn.set_tooltip_text(Some("SFTP-клиент"));

        let hints = Label::new(Some(
            "Ctrl+N — профиль · Ctrl+F — поиск · Ctrl+L — блокировка · Ctrl+Q — выход",
        ));
        hints.add_css_class("remotix-hint");
        hints.set_halign(gtk4::Align::End);
        hints.set_ellipsize(gtk4::pango::EllipsizeMode::End);

        // Распорка прижимает подсказки к правому краю, а кнопки остаются
        // рядом со статусом слева.
        let status_spacer = GtkBox::new(Orientation::Horizontal, 0);
        status_spacer.set_hexpand(true);

        let statusbar = GtkBox::new(Orientation::Horizontal, 8);
        statusbar.add_css_class("remotix-statusbar");
        statusbar.append(&status);
        statusbar.append(&history_btn);
        statusbar.append(&sftp_btn);
        statusbar.append(&status_spacer);
        statusbar.append(&hints);

        let root = GtkBox::new(Orientation::Vertical, 0);
        root.add_css_class("remotix-root");
        root.append(&paned);
        root.append(&statusbar);

        let collapsed0 = Self::load_collapsed(&state);
        let win = Self {
            root,
            header,
            state,
            notebook,
            search: search.clone(),
            quick_entry: quick_entry.clone(),
            status,
            sidebar: sidebar.clone(),
            welcome,
            profiles_count,
            all: Rc::new(RefCell::new(Vec::new())),
            rows: Rc::new(RefCell::new(Vec::new())),
            collapsed: Rc::new(RefCell::new(collapsed0)),
            tag_filter: Rc::new(RefCell::new(None)),
            tag_updating: Rc::new(Cell::new(false)),
            tags_combo: tags_combo.clone(),
            tags_list: tags_list.clone(),
            sessions: Rc::new(RefCell::new(Vec::new())),
            session_pages: Rc::new(RefCell::new(Vec::new())),
            restore_tabs: Rc::new(RefCell::new(Vec::new())),
            terminal_splits: Rc::new(RefCell::new(Vec::new())),
        };

        // ---------------- Обработчики ----------------
        {
            let win = win.clone();
            welcome_btn.connect_clicked(move |_| win.open_profile_editor(None));
        }
        {
            let win = win.clone();
            quick_btn.connect_clicked(move |_| win.quick_connect());
        }
        {
            let win = win.clone();
            quick_entry.connect_activate(move |_| win.quick_connect());
        }
        {
            let win = win.clone();
            search.connect_search_changed(move |_| win.refresh_profiles());
        }
        {
            let win = win.clone();
            tags_combo.connect_selected_notify(move |_| {
                if win.tag_updating.get() {
                    return;
                }
                let index = win.tags_combo.selected();
                let tag = if index > 0 {
                    win.tags_list.string(index).map(|item| item.to_string())
                } else {
                    None
                };
                *win.tag_filter.borrow_mut() = tag;
                win.refresh_profiles();
            });
        }
        {
            let win = win.clone();
            new_group_btn.connect_clicked(move |_| win.ask_create_group(None));
        }
        {
            let win = win.clone();
            sidebar.connect_row_activated(move |_, row| {
                let index = row.index();
                if index < 0 {
                    return;
                }
                if let Some(SideRow::Group { id, .. }) = win.rows.borrow().get(index as usize) {
                    win.toggle_group(*id);
                }
                let profile = match win.rows.borrow().get(index as usize) {
                    Some(SideRow::Profile(p)) => Some((**p).clone()),
                    _ => None,
                };
                if let Some(profile) = profile {
                    win.connect_profile(profile);
                }
            });
        }
        {
            let win = win.clone();
            history_btn.connect_clicked(move |_| win.open_history_tab());
        }
        {
            let win = win.clone();
            sftp_btn.connect_clicked(move |_| win.open_sftp_tab());
        }
        {
            let win = win.clone();
            let menu = build_main_menu();
            menu_button.set_menu_model(Some(&menu));
            // Пункты меню вызывают те же действия, что и кнопки.
            let _ = &win;
        }

        win.refresh_profiles();
        win.restore_sessions();
        win
    }

    /// Переводит фокус в поле поиска (Ctrl+F).
    pub fn focus_search(&self) {
        self.search.grab_focus();
    }

    /// Открывает редактор профиля (None — создание нового).
    pub fn open_profile_editor(&self, profile_id: Option<i64>) {
        let after_save = self.clone();
        let after_delete = self.clone();
        let editor = ProfileEditor::new(
            self.state.as_ref(),
            profile_id,
            move || {
                after_save.refresh_profiles();
            },
            move || {
                after_delete.refresh_profiles();
            },
        );
        editor.present_transient_for(self.window().as_ref());
    }

    /// Дублирует профиль: копия создаётся сразу, без диалогов.
    pub fn duplicate_profile(&self, profile: &Profile) {
        let key = self.state.unlocked_key();
        let copy = crate::models::NewProfile {
            name: format!("{} (копия)", profile.name),
            protocol: Some(profile.protocol),
            host: profile.host.clone(),
            port: profile.port,
            username: profile.username.clone(),
            password: profile.password.clone(),
            ssh_key_path: profile.ssh_key_path.clone(),
            ssh_key_passphrase: profile.ssh_key_passphrase.clone(),
            root_password: profile.root_password.clone(),
            group_id: profile.group_id,
            bastion_profile_id: profile.bastion_profile_id,
            bastion_ref: None,
            tags: profile.tags.clone(),
            icon: profile.icon.clone(),
            notes: profile.notes.clone(),
            mac_address: profile.mac_address.clone(),
            rdp_options: profile.rdp_options.clone(),
            vnc_options: profile.vnc_options.clone(),
            ssh_options: profile.ssh_options.clone(),
        };

        match self.state.db.add_profile(&key, &copy) {
            Ok(_) => {
                self.set_status(&format!("Создана копия профиля «{}»", copy.name));
                self.refresh_profiles();
            }
            Err(e) => self.set_status(&format!("Не удалось создать копию: {e}")),
        }
    }

    /// Удаляет профиль.
    pub fn delete_profile(&self, profile: &Profile) {
        match self.state.db.delete_profile(profile.id) {
            Ok(n) if n > 0 => {
                self.set_status(&format!("Профиль «{}» удалён", profile.name));
                self.refresh_profiles();
            }
            Ok(_) => self.set_status("Профиль не найден"),
            Err(e) => self.set_status(&format!("Не удалось удалить профиль: {e}")),
        }
    }

    /// Быстрое подключение: `host`, `user@host` или URI (`rdp://`, `vnc://`,
    /// `ssh://`) без создания профиля. Сохранённый профиль с тем же
    /// протоколом, хостом, портом и логином подхватывается автоматически —
    /// вместе с сохранёнными ключами и паролем.
    pub fn quick_connect(&self) {
        let text = self.quick_entry.text().trim().to_string();
        match ConnectTarget::parse(&text) {
            Ok(target) => {
                self.quick_entry.set_text("");
                self.connect_target(target);
            }
            Err(e) => self.set_status(&format!(
                "Быстрое подключение: {e}. Примеры: host, user@host, \
                 rdp://user@host, vnc://host:5900"
            )),
        }
    }

    /// Открывает цель из `--connect` или URI (`ssh://`, `rdp://`, `vnc://`).
    ///
    /// Если сохранённый профиль совпадает по протоколу, хосту, порту и логину,
    /// используется он — так подхватываются сохранённые ключи и пароли.
    /// Иначе открывается временная сессия без учётных данных.
    pub fn connect_target(&self, target: ConnectTarget) {
        let saved = self
            .all
            .borrow()
            .iter()
            .find(|profile| target.matches(profile))
            .cloned();
        let profile = saved.unwrap_or_else(|| target.to_profile());
        self.connect_profile(profile);
    }

    /// Стирает расшифрованные профили из памяти при блокировке.
    ///
    /// Активные вкладки сессий уже держат собственные копии профиля и
    /// продолжают работать; их секреты очистятся при закрытии вкладки.
    pub fn lock_secrets(&self) {
        self.all.borrow_mut().clear();
        self.rows.borrow_mut().clear();
        crate::ui::clear_list(&self.sidebar);
    }

    /// Перечитывает профили из базы и обновляет боковую панель.
    pub fn refresh_profiles(&self) {
        let key = self.state.unlocked_key();
        let all_profiles = match self.state.db.list_profiles(&key) {
            Ok(profiles) => profiles,
            Err(e) => {
                self.set_status(&format!("Ошибка чтения профилей: {e}"));
                return;
            }
        };

        // Запоминаем выбранный профиль: после пересборки списка выделение
        // пропадает, и кнопка «SFTP-клиент» не находит, к чему подключаться.
        let selected_id = self.selected_profile().map(|p| p.id);

        let filter = self.search.text().trim().to_lowercase();
        let tag = self.tag_filter.borrow().clone();
        let visible: Vec<Profile> = all_profiles
            .iter()
            .filter(|p| {
                let text_match = filter.is_empty()
                    || p.name.to_lowercase().contains(&filter)
                    || p.host.to_lowercase().contains(&filter)
                    || p.username
                        .as_ref()
                        .map(|u| u.to_lowercase().contains(&filter))
                        .unwrap_or(false);
                let tag_match = tag
                    .as_ref()
                    .is_none_or(|want| p.tags.iter().any(|have| have == want));
                text_match && tag_match
            })
            .cloned()
            .collect();

        // Список тегов в фильтре: пересобираем, сохраняя выбранный тег.
        self.update_tag_filter(&all_profiles);
        self.tag_updating.set(false);

        let groups = self.state.db.list_groups().unwrap_or_default();
        // Дерево групп показываем всегда, когда группы есть. Раньше «плоский»
        // режим включался при пустом фильтре, поэтому созданная (и вообще
        // любая) группа не отображалась, пока пользователь что-нибудь не
        // введёт в поиск.
        let filtered = !filter.is_empty() || tag.is_some();
        self.rebuild_sidebar(&groups, &visible, filtered);
        if filtered {
            self.profiles_count
                .set_text(&format!("{} / {}", visible.len(), all_profiles.len()));
        } else {
            self.profiles_count
                .set_text(&all_profiles.len().to_string());
        }

        // Восстанавливаем выделение прежнего профиля.
        if let Some(id) = selected_id {
            if let Some(index) = self
                .rows
                .borrow()
                .iter()
                .position(|row| matches!(row, SideRow::Profile(p) if p.id == id))
            {
                if let Some(r) = self.sidebar.row_at_index(index as i32) {
                    self.sidebar.select_row(Some(&r));
                }
            }
        }

        *self.all.borrow_mut() = all_profiles;
    }

    /// Пересобирает список тегов в фильтре: уникальные значения из всех
    /// профилей, по алфавиту. Выбранный тег сохраняется, если он ещё есть.
    fn update_tag_filter(&self, all_profiles: &[Profile]) {
        let mut tags: Vec<String> = Vec::new();
        for profile in all_profiles {
            for tag in &profile.tags {
                let tag = tag.trim().to_string();
                if !tag.is_empty() && !tags.contains(&tag) {
                    tags.push(tag);
                }
            }
        }
        tags.sort();

        let selected: Option<String> = self.tag_filter.borrow().clone();
        let selected_index = match &selected {
            Some(tag) => tags
                .iter()
                .position(|t| t == tag)
                .map(|i| i + 1)
                .unwrap_or(0),
            None => 0,
        };
        if selected.is_some() && selected_index == 0 {
            // Тег пропал из базы (профиль удалён/переименован) — сброс.
            *self.tag_filter.borrow_mut() = None;
        }

        // Пересборка модели сбрасывает выделение: подписка сработает, но
        // флаг гасит рекурсию (notify вызывается синхронно внутри set_selected).
        let items: Vec<String> = std::iter::once("Все теги".to_string())
            .chain(tags)
            .collect();
        let additions: Vec<&str> = items.iter().map(String::as_str).collect();
        self.tag_updating.set(true);
        self.tags_list
            .splice(0, self.tags_list.n_items(), &additions);
        self.tags_combo.set_selected(selected_index as u32);
        self.tag_updating.set(false);
    }

    /// Строит строки боковой панели: дерево групп + плоский список профилей
    /// без группы. Если групп нет вовсе — прежний плоский список.
    ///
    /// `filtered` означает, что задан поиск/тег. В этом случае пустые группы
    /// не показываем и при отсутствии совпадений выводим «Ничего не найдено».
    /// Без фильтра дерево строится даже для пустых групп: иначе только что
    /// созданная группа выглядит как «не создалась».
    fn rebuild_sidebar(
        &self,
        groups: &[(i64, String, Option<i64>)],
        visible: &[Profile],
        filtered: bool,
    ) {
        self.clear_sidebar();

        let mut rows = self.rows.borrow_mut();
        rows.clear();

        let show_empty = || {
            let empty = Label::new(Some("Ничего не найдено."));
            empty.set_justify(gtk4::Justification::Center);
            empty.set_margin_top(18);
            empty.set_margin_bottom(12);
            empty.add_css_class("remotix-empty");
            self.sidebar.append(&empty);
        };

        if groups.is_empty() {
            // Группы не заданы — прежний плоский список.
            for profile in visible {
                let row = self.build_profile_row(profile, 0);
                self.sidebar.append(&row);
                rows.push(SideRow::Profile(Box::new(profile.clone())));
            }
            if filtered && visible.is_empty() {
                show_empty();
            }
            return;
        }

        if filtered && visible.is_empty() {
            show_empty();
            return;
        }

        // Профили по группам.
        let mut orphans: Vec<&Profile> = Vec::new();
        let mut by_group: std::collections::HashMap<i64, Vec<&Profile>> =
            std::collections::HashMap::new();
        for profile in visible {
            match profile.group_id {
                Some(id) if groups.iter().any(|(gid, _, _)| *gid == id) => {
                    by_group.entry(id).or_default().push(profile);
                }
                _ => orphans.push(profile),
            }
        }

        let collapsed = self.collapsed.borrow();
        let mut emit_group =
            |rows: &mut Vec<SideRow>, id: i64, name: &str, depth: usize, direct: usize| {
                let is_collapsed = collapsed.contains(&id);
                let row = self.build_group_row(id, name, depth, direct, is_collapsed);
                self.sidebar.append(&row);
                rows.push(SideRow::Group {
                    id,
                    name: name.to_string(),
                    depth,
                });
                is_collapsed
            };
        let emit_group = &mut emit_group;

        // Рекурсивный обход сверху вниз (children выбираются из полного
        // списка групп по parent_id). Виджеты и строки передаются одним
        // комплектом, чтобы не тянуть через walk длинный хвост аргументов.
        struct SideSink<'a> {
            sidebar: &'a ListBox,
            rows: &'a mut Vec<SideRow>,
            emit_group: EmitGroup<'a>,
            build_profile_row: &'a dyn Fn(&Profile, usize) -> ListBoxRow,
        }

        type EmitGroup<'a> = &'a mut dyn FnMut(&mut Vec<SideRow>, i64, &str, usize, usize) -> bool;

        fn walk(
            parent: Option<i64>,
            groups: &[(i64, String, Option<i64>)],
            by_group: &std::collections::HashMap<i64, Vec<&Profile>>,
            ui: &mut SideSink<'_>,
            depth: usize,
        ) {
            // Сначала подгруппы (по алфавиту), затем подключения.
            let mut children: Vec<&(i64, String, Option<i64>)> =
                groups.iter().filter(|(_, _, p)| *p == parent).collect();
            children.sort_by_key(|g| g.1.to_lowercase());

            for (id, name, _) in children.iter() {
                let direct = by_group.get(id).map(|v| v.len()).unwrap_or(0);
                let is_collapsed = (ui.emit_group)(ui.rows, *id, name, depth, direct);
                if !is_collapsed {
                    walk(Some(*id), groups, by_group, ui, depth + 1);
                }
            }

            if let Some(profiles) = parent.and_then(|id| by_group.get(&id)) {
                for profile in profiles {
                    let row = (ui.build_profile_row)(profile, depth);
                    ui.sidebar.append(&row);
                    ui.rows
                        .push(SideRow::Profile(Box::new((**profile).clone())));
                }
            }
        }
        let _ = &mut rows;
        walk(
            None,
            groups,
            &by_group,
            &mut SideSink {
                sidebar: &self.sidebar,
                rows: &mut rows,
                emit_group,
                build_profile_row: &|p, d| self.build_profile_row(p, d),
            },
            0,
        );

        // Подключения без группы — после всех групп.
        if !orphans.is_empty() {
            let mut sorted: Vec<&&Profile> = orphans.iter().collect();
            sorted.sort_by_key(|p| p.name.to_lowercase());
            for profile in sorted {
                let row = self.build_profile_row(profile, 0);
                self.sidebar.append(&row);
                rows.push(SideRow::Profile(Box::new((**profile).clone())));
            }
        }
    }

    /// Свёрнутые группы из настроек (id через запятую).
    fn load_collapsed(state: &AppState) -> std::collections::HashSet<i64> {
        state
            .db
            .get_setting("ui.collapsed_groups")
            .map(|value| {
                value
                    .split(',')
                    .filter_map(|v| v.trim().parse::<i64>().ok())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn save_collapsed(&self) {
        let ids = self.collapsed.borrow();
        let value = ids
            .iter()
            .map(|id| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let _ = self.state.db.set_setting("ui.collapsed_groups", &value);
    }

    /// Строка профиля в боковой панели: цветная полоса протокола, название,
    /// метка, адрес и теги (карточка в стиле MyXterm).
    fn build_profile_row(&self, profile: &Profile, depth: usize) -> ListBoxRow {
        let row = ListBoxRow::new();
        row.add_css_class("remotix-profile-row");

        let name = Label::new(Some(&profile.name));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        name.add_css_class("remotix-profile-name");

        let tag = Label::new(Some(profile.protocol.as_str()));
        tag.add_css_class("remotix-tag");
        // Цвет метки — в зависимости от протокола (семантические классы
        // оставлены для светлой темы, собственные — для палитр).
        tag.add_css_class(match profile.protocol {
            Protocol::Ssh => "success",
            Protocol::Rdp => "accent",
            Protocol::Vnc => "warning",
        });
        tag.add_css_class(match profile.protocol {
            Protocol::Ssh => "remotix-tag-ssh",
            Protocol::Rdp => "remotix-tag-rdp",
            Protocol::Vnc => "remotix-tag-vnc",
        });

        let title_row = GtkBox::new(Orientation::Horizontal, 8);
        title_row.append(&name);
        title_row.append(&tag);

        let details = Label::new(Some(&format!(
            "{}:{} · {}",
            profile.host,
            profile.port,
            profile.username.clone().unwrap_or_else(|| "—".to_string())
        )));
        details.set_xalign(0.0);
        details.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        details.add_css_class("remotix-profile-details");

        // Теги — отдельной строкой мелким шрифтом.
        let tags_text = profile.tags.join(" · ");
        let tags_label = if tags_text.is_empty() {
            None
        } else {
            let label = Label::new(Some(&tags_text));
            label.set_xalign(0.0);
            label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
            label.add_css_class("remotix-profile-details");
            Some(label)
        };

        let box_ = GtkBox::new(Orientation::Vertical, 2);
        box_.set_hexpand(true);
        box_.set_margin_start(8);
        box_.append(&title_row);
        box_.append(&details);
        if let Some(tags_label) = &tags_label {
            box_.append(tags_label);
        }

        // Цветная полоса слева, как на карточках MyXterm: цвет зависит от
        // протокола (SSH — зелёный, RDP — фиолетовый, VNC — оранжевый).
        let stripe = GtkBox::new(Orientation::Vertical, 0);
        stripe.add_css_class("remotix-profile-stripe");
        stripe.add_css_class(match profile.protocol {
            Protocol::Ssh => "remotix-proto-ssh",
            Protocol::Rdp => "remotix-proto-rdp",
            Protocol::Vnc => "remotix-proto-vnc",
        });
        stripe.set_size_request(3, -1);
        stripe.set_valign(gtk4::Align::Fill);
        stripe.set_vexpand(true);

        let card = GtkBox::new(Orientation::Horizontal, 8);
        card.add_css_class("remotix-profile-card");
        // Вложенность сдвигает всю карточку вместе с цветной полосой, а не
        // только текст — так строка остаётся компактной на любой глубине.
        card.set_margin_start(16 * depth as i32);
        card.append(&stripe);
        card.append(&box_);

        row.set_child(Some(&card));

        // Контекстное меню профиля (правая кнопка мыши).
        {
            let popover = self.profile_popover(profile.clone());

            let controller = gtk4::GestureClick::new();
            controller.set_button(3);
            let popup = popover.clone();
            let row_ref = row.clone();
            controller.connect_pressed(move |_, _, x, y| {
                // Поповеру нужен родитель — без него GTK ругается в консоль,
                // а при показе приложение падает. Родителем делаем окно
                // приложения: строка профиля может быть пересоздана, и
                // поповер не должен быть её дочерним виджетом.
                let Some(toplevel) = row_ref.root() else {
                    return;
                };
                if popup.parent().is_none() {
                    popup.set_parent(&toplevel);
                }

                // Координаты клика переводим в систему координат окна.
                let (px, py) = row_ref
                    .translate_coordinates(&toplevel, x, y)
                    .unwrap_or((x, y));
                popup.set_pointing_to(Some(&gtk4::gdk::Rectangle::new(px as i32, py as i32, 1, 1)));
                popup.popup();
            });
            row.add_controller(controller);
        }

        row
    }

    /// Контекстное меню профиля: подключиться, изменить, дублировать, удалить.
    fn profile_popover(&self, profile: Profile) -> Popover {
        let popover = Popover::new();
        popover.set_autohide(true);

        let box_ = GtkBox::new(Orientation::Vertical, 0);
        box_.set_margin_top(4);
        box_.set_margin_bottom(4);
        box_.set_margin_start(4);
        box_.set_margin_end(4);

        let add_item = |container: &GtkBox, label: &str, action: Box<dyn Fn(&Profile)>| {
            let button = Button::new();
            button.add_css_class("flat");
            button.add_css_class("remotix-menu-item");
            button.set_hexpand(true);
            let text = Label::new(Some(label));
            text.set_xalign(0.0);
            button.set_child(Some(&text));
            {
                let profile = profile.clone();
                button.connect_clicked(move |_| action(&profile));
            }
            container.append(&button);
        };

        let win = self.clone();
        add_item(
            &box_,
            "Подключиться",
            Box::new(move |p: &Profile| {
                win.connect_profile(p.clone());
            }),
        );

        let win = self.clone();
        add_item(
            &box_,
            "Изменить…",
            Box::new(move |p: &Profile| {
                win.open_profile_editor(Some(p.id));
            }),
        );

        let win = self.clone();
        add_item(
            &box_,
            "Дублировать",
            Box::new(move |p: &Profile| {
                win.duplicate_profile(p);
            }),
        );

        let win = self.clone();
        add_item(
            &box_,
            "Переместить в группу…",
            Box::new(move |p: &Profile| {
                win.move_profile_to_group(p.clone());
            }),
        );

        let win = self.clone();
        add_item(
            &box_,
            "Удалить",
            Box::new(move |p: &Profile| {
                win.delete_profile(p);
            }),
        );

        popover.set_child(Some(&box_));
        popover
    }

    /// Строка группы: стрелка раскрытия, название и число подключений.
    fn build_group_row(
        &self,
        id: i64,
        name: &str,
        depth: usize,
        count: usize,
        is_collapsed: bool,
    ) -> ListBoxRow {
        let row = ListBoxRow::new();
        row.add_css_class("remotix-group-row");

        let arrow = Label::new(Some(if is_collapsed { "▸" } else { "▾" }));
        arrow.add_css_class("remotix-group-arrow");
        let title = Label::new(Some(name));
        title.set_xalign(0.0);
        title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        title.set_hexpand(true);
        title.add_css_class("remotix-group-title");

        let counter = Label::new(Some(count.to_string().as_str()));
        counter.add_css_class("remotix-group-count");

        let box_ = GtkBox::new(Orientation::Horizontal, 6);
        box_.add_css_class("remotix-group-box");
        box_.set_margin_start(4 + 16 * depth as i32);
        box_.append(&arrow);
        box_.append(&title);
        box_.append(&counter);
        row.set_child(Some(&box_));
        row.set_activatable(false);

        // Одиночный щелчок по строке группы — раскрыть/свернуть.
        {
            let win = self.clone();
            let click = gtk4::GestureClick::new();
            click.set_button(1);
            click.connect_pressed(move |gesture, _, _, _| {
                gesture.set_state(gtk4::EventSequenceState::Claimed);
                win.toggle_group(id);
            });
            row.add_controller(click);
        }

        // Контекстное меню группы (правая кнопка мыши).
        {
            let popover = self.group_popover(id, name);

            let controller = gtk4::GestureClick::new();
            controller.set_button(3);
            let popup = popover.clone();
            let row_ref = row.clone();
            controller.connect_pressed(move |_, _, x, y| {
                let Some(toplevel) = row_ref.root() else {
                    return;
                };
                if popup.parent().is_none() {
                    popup.set_parent(&toplevel);
                }
                let (px, py) = row_ref
                    .translate_coordinates(&toplevel, x, y)
                    .unwrap_or((x, y));
                popup.set_pointing_to(Some(&gtk4::gdk::Rectangle::new(px as i32, py as i32, 1, 1)));
                popup.popup();
            });
            row.add_controller(controller);
        }

        row
    }

    /// Контекстное меню группы: подгруппа, переименование, удаление.
    fn group_popover(&self, id: i64, name: &str) -> Popover {
        let popover = Popover::new();
        popover.set_autohide(true);

        let box_ = GtkBox::new(Orientation::Vertical, 0);
        box_.set_margin_top(4);
        box_.set_margin_bottom(4);
        box_.set_margin_start(4);
        box_.set_margin_end(4);

        let add_item = |container: &GtkBox, label: &str, action: Box<dyn Fn()>| {
            let button = Button::new();
            button.add_css_class("flat");
            button.add_css_class("remotix-menu-item");
            button.set_hexpand(true);
            let text = Label::new(Some(label));
            text.set_xalign(0.0);
            button.set_child(Some(&text));
            button.connect_clicked(move |_| action());
            container.append(&button);
        };

        let win = self.clone();
        add_item(
            &box_,
            "Добавить подгруппу…",
            Box::new(move || {
                win.ask_create_group(Some(id));
            }),
        );

        let win = self.clone();
        add_item(
            &box_,
            "Переименовать…",
            Box::new({
                let name = name.to_string();
                move || {
                    win.ask_rename_group(id, &name);
                }
            }),
        );

        let win = self.clone();
        add_item(
            &box_,
            "Удалить группу",
            Box::new({
                let name = name.to_string();
                move || {
                    win.confirm_delete_group(id, &name);
                }
            }),
        );

        popover.set_child(Some(&box_));
        popover
    }

    /// Раскрывает или сворачивает группу (с persist).
    fn toggle_group(&self, id: i64) {
        let inserted = self.collapsed.borrow_mut().insert(id);
        if !inserted {
            self.collapsed.borrow_mut().remove(&id);
        }
        self.save_collapsed();
        self.refresh_profiles();
    }

    /// Диалог «название группы» (None — корневая группа).
    fn ask_create_group(&self, parent_id: Option<i64>) {
        let caption = match parent_id {
            Some(_) => "Новая подгруппа",
            None => "Новая группа",
        };
        self.ask_text(
            caption,
            "Название группы:",
            "",
            move |win, name| {
                let result = win.state.db.create_group(&name, parent_id);
                match result {
                    Ok(_) => {
                        win.set_status(&format!("Группа «{name}» создана"));
                        win.refresh_profiles();
                    }
                    Err(e) => win.set_status(&format!("Не удалось создать группу: {e}")),
                }
            },
        );
    }

    fn ask_rename_group(&self, id: i64, current: &str) {
        self.ask_text(
            "Переименовать группу",
            "Название группы:",
            current,
            move |win, name| match win.state.db.rename_group(id, &name) {
                Ok(()) => {
                    win.set_status(&format!("Группа переименована в «{name}»"));
                    win.refresh_profiles();
                }
                Err(e) => win.set_status(&format!("Не удалось переименовать: {e}")),
            },
        );
    }

    fn confirm_delete_group(&self, id: i64, name: &str) {
        // Строка уходит в замыкание 'static — владеем ею.
        let name = name.to_string();
        let dialog = gtk4::MessageDialog::builder()
            .modal(true)
            .message_type(gtk4::MessageType::Warning)
            .buttons(gtk4::ButtonsType::None)
            .text(format!("Удалить группу «{name}»?").as_str())
            .secondary_text(
                "Подключения останутся в списке (без группы), \
                 а подгруппы поднимутся на уровень выше.",
            )
            .build();
        dialog.set_transient_for(self.window().as_ref());
        dialog.add_button("Удалить", gtk4::ResponseType::Accept);
        dialog.add_button("Отмена", gtk4::ResponseType::Cancel);

        let win = self.clone();
        dialog.connect_response(move |dialog, response| {
            dialog.destroy();
            if response == gtk4::ResponseType::Accept {
                match win.state.db.delete_group(id) {
                    Ok(_) => {
                        win.set_status(&format!("Группа «{name}» удалена"));
                        win.refresh_profiles();
                    }
                    Err(e) => win.set_status(&format!("Не удалось удалить группу: {e}")),
                }
            }
        });
        dialog.present();
    }

    /// Диалог перемещения подключения в группу.
    fn move_profile_to_group(&self, profile: Profile) {
        let groups = self.state.db.list_groups().unwrap_or_default();
        // Плоский список с отступами по глубине вложенности: родители
        // идут раньше детей.
        let ordered = order_groups(&groups);

        let mut items: Vec<String> = vec!["Без группы".to_string()];
        for (gid, gname, _) in &ordered {
            let depth = group_depth(*gid, &groups);
            items.push(format!("{}{}", "  ".repeat(depth), gname));
        }

        let dialog = gtk4::Window::builder()
            .title("Переместить в группу")
            .modal(true)
            .default_width(420)
            .build();
        dialog.set_transient_for(self.window().as_ref());

        let model = StringList::new(&items.iter().map(String::as_str).collect::<Vec<_>>());
        let combo = DropDown::builder().model(&model).build();
        combo.set_hexpand(true);

        // Текущая группа профиля.
        let current_index = profile.group_id.and_then(|gid| {
            ordered
                .iter()
                .position(|(id, _, _)| *id == gid)
                .map(|i| i + 1)
        });
        combo.set_selected(current_index.unwrap_or(0) as u32);

        let label = Label::new(Some(&format!("Подключение: {}", profile.name)));
        label.set_xalign(0.0);
        label.set_margin_top(16);
        label.set_margin_start(16);
        label.set_margin_end(16);

        let combo_row = GtkBox::new(Orientation::Horizontal, 8);
        combo_row.set_margin_top(8);
        combo_row.set_margin_start(16);
        combo_row.set_margin_end(16);
        combo_row.append(&combo);

        let ok = Button::with_label("Переместить");
        ok.add_css_class("suggested-action");
        let cancel = Button::with_label("Отмена");
        let buttons = GtkBox::new(Orientation::Horizontal, 8);
        buttons.set_margin_top(16);
        buttons.set_margin_bottom(16);
        buttons.set_margin_start(16);
        buttons.set_margin_end(16);
        buttons.set_halign(gtk4::Align::End);
        buttons.append(&cancel);
        buttons.append(&ok);

        let content = GtkBox::new(Orientation::Vertical, 0);
        content.append(&label);
        content.append(&combo_row);
        content.append(&buttons);
        dialog.set_child(Some(&content));

        {
            let dialog = dialog.clone();
            let profile_id = profile.id;
            let win = self.clone();
            ok.connect_clicked(move |_| {
                let selected = combo.selected() as usize;
                let group_id = if selected == 0 {
                    None
                } else {
                    ordered.get(selected - 1).map(|(id, _, _)| *id)
                };
                match win.state.db.set_profile_group(profile_id, group_id) {
                    Ok(()) => {
                        win.set_status("Подключение перемещено");
                        win.refresh_profiles();
                        dialog.close();
                    }
                    Err(e) => win.set_status(&format!("Не удалось переместить: {e}")),
                }
            });
        }
        {
            let dialog = dialog.clone();
            cancel.connect_clicked(move |_| dialog.close());
        }

        dialog.present();
    }

    /// Универсальный диалог с одним текстовым полем.
    fn ask_text<F>(&self, title: &str, caption: &str, initial: &str, on_ok: F)
    where
        F: Fn(&MainWindow, String) + 'static,
    {
        let window = gtk4::Window::builder()
            .title(title)
            .modal(true)
            .default_width(420)
            .resizable(false)
            .build();
        window.set_transient_for(self.window().as_ref());

        let label = Label::new(Some(caption));
        label.set_xalign(0.0);
        label.set_margin_top(16);
        label.set_margin_start(16);
        label.set_margin_end(16);

        let entry = Entry::new();
        entry.set_text(initial);
        entry.set_hexpand(true);
        let entry_row = GtkBox::new(Orientation::Horizontal, 8);
        entry_row.set_margin_top(8);
        entry_row.set_margin_start(16);
        entry_row.set_margin_end(16);
        entry_row.append(&entry);

        let ok = Button::with_label("ОК");
        ok.add_css_class("suggested-action");
        let cancel = Button::with_label("Отмена");
        let buttons = GtkBox::new(Orientation::Horizontal, 8);
        buttons.set_margin_top(16);
        buttons.set_margin_bottom(16);
        buttons.set_margin_start(16);
        buttons.set_margin_end(16);
        buttons.set_halign(gtk4::Align::End);
        buttons.append(&cancel);
        buttons.append(&ok);

        let content = GtkBox::new(Orientation::Vertical, 0);
        content.append(&label);
        content.append(&entry_row);
        content.append(&buttons);
        window.set_child(Some(&content));

        let win = self.clone();
        {
            let window = window.clone();
            let entry = entry.clone();
            ok.connect_clicked(move |_| {
                let text = entry.text().trim().to_string();
                if text.is_empty() {
                    return;
                }
                window.close();
                on_ok(&win, text);
            });
        }
        {
            let window = window.clone();
            cancel.connect_clicked(move |_| window.close());
        }
        // Enter в поле = ОК.
        {
            let ok = ok.clone();
            entry.connect_activate(move |_| ok.emit_clicked());
        }

        window.present();
    }

    /// Удаляет все строки боковой панели.
    fn clear_sidebar(&self) {
        crate::ui::clear_list(&self.sidebar);
    }

    /// Открывает подключение к выбранному профилю.
    ///
    /// Сначала выполняется быстрая TCP-проба. Если узел выключен, Remotix
    /// предлагает отправить Wake-on-LAN, а не ждёт тайм-аута SSH/RDP.
    pub fn connect_profile(&self, profile: Profile) {
        if profile.protocol == Protocol::Vnc {
            self.set_status("VNC: поддержка протокола в разработке");
            return;
        }
        if profile.protocol == Protocol::Rdp && profile.rdp_options.allow_legacy_security {
            self.confirm_legacy_rdp(profile);
            return;
        }
        self.check_host_then(profile, ConnectAction::Session);
    }

    /// Предупреждает перед подключением с Standard RDP Security (RC4).
    ///
    /// Флаг включается только в профиле, но даже при нём пользователь должен
    /// каждый раз подтвердить, что понимает риск: в этом режиме нет TLS и
    /// проверки подлинности сервера.
    fn confirm_legacy_rdp(&self, profile: Profile) {
        let dialog = gtk4::MessageDialog::builder()
            .modal(true)
            .message_type(gtk4::MessageType::Warning)
            .buttons(gtk4::ButtonsType::None)
            .text("Небезопасный режим RDP")
            .secondary_text(
                "Профиль разрешает Standard RDP Security (шифр RC4 без TLS). \
                 В этом режиме Remotix не проверяет подлинность сервера, а \
                 трафик защищён устаревшим шифрованием.\n\n\
                 Продолжайте, только если доверяете сети и серверу.",
            )
            .build();
        dialog.set_transient_for(self.window().as_ref());
        dialog.add_button("Продолжить", gtk4::ResponseType::Accept);
        dialog.add_button("Отмена", gtk4::ResponseType::Cancel);

        let win = self.clone();
        dialog.connect_response(move |dialog, response| {
            dialog.destroy();
            if response == gtk4::ResponseType::Accept {
                win.check_host_then(profile.clone(), ConnectAction::Session);
            } else {
                win.set_status(&format!("{}: подключение отменено", profile.host));
            }
        });
        dialog.present();
    }

    /// Проверяет доступность узла и вызывает действие только после успеха.
    fn check_host_then(&self, profile: Profile, action: ConnectAction) {
        if profile.host.trim().is_empty() || profile.port == 0 {
            self.open_connection(profile, action);
            return;
        }

        // Через бастион прямой TCP-пробы целевого узла недостаточно: узел
        // может быть доступен только изнутри сети. Ошибку покажет сессия.
        if profile.protocol == Protocol::Ssh && profile.bastion_profile_id.is_some() {
            self.open_connection(profile, action);
            return;
        }

        let host = profile.host.trim().to_string();
        let port = profile.port;
        let addr = host_check::endpoint(&host, port);
        self.set_status(&format!("Проверяем доступность {addr}…"));

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(host_check::probe(&host, port));
        });

        let win = self.clone();
        let profile = Rc::new(profile);
        let _ = glib::timeout_add_local(Duration::from_millis(100), move || match rx.try_recv() {
            Ok(Ok(())) => {
                win.open_connection((*profile).clone(), action);
                glib::ControlFlow::Break
            }
            Ok(Err(error)) => {
                win.show_host_offline((*profile).clone(), error, action);
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => {
                win.show_host_offline(
                    (*profile).clone(),
                    "проверка доступности прервана".to_string(),
                    action,
                );
                glib::ControlFlow::Break
            }
        });
    }

    /// Открывает сессию или SFTP после успешной проверки.
    fn open_connection(&self, profile: Profile, action: ConnectAction) {
        match action {
            ConnectAction::Session => match profile.protocol {
                Protocol::Ssh => self.open_ssh_terminal(profile),
                Protocol::Rdp => self.open_rdp_session(profile),
                Protocol::Vnc => self.set_status("VNC: поддержка протокола в разработке"),
            },
            ConnectAction::Sftp => self.open_sftp_for_profile(profile),
        }
    }

    /// Диалог для выключенного/недоступного узла.
    fn show_host_offline(&self, profile: Profile, error: String, action: ConnectAction) {
        let mac = profile
            .mac_address
            .as_deref()
            .and_then(|value| wol::normalize_mac(value).ok());
        let can_wake = mac.is_some();

        let title = format!("Хост {} не отвечает", profile.host);
        let secondary = match mac.as_deref() {
            Some(mac) => format!(
                "{error}\n\nВозможно, хост выключен. Разбудить его по Wake-on-LAN \
                 (MAC {mac})?"
            ),
            None => format!(
                "{error}\n\nВозможно, хост выключен. MAC-адрес не задан — укажите его \
                 в свойствах профиля, чтобы использовать Wake-on-LAN."
            ),
        };

        let dialog = gtk4::MessageDialog::builder()
            .modal(true)
            .message_type(gtk4::MessageType::Warning)
            .buttons(gtk4::ButtonsType::None)
            .text(title.as_str())
            .secondary_text(secondary.as_str())
            .build();
        dialog.set_transient_for(self.window().as_ref());

        if can_wake {
            dialog.add_button("Разбудить", gtk4::ResponseType::Yes);
            dialog.add_button("Подключиться всё равно", gtk4::ResponseType::No);
        } else {
            dialog.add_button("Подключиться всё равно", gtk4::ResponseType::Yes);
        }
        dialog.add_button("Отмена", gtk4::ResponseType::Cancel);

        let win = self.clone();
        let profile = profile.clone();
        dialog.connect_response(move |dialog, response| {
            dialog.destroy();
            let wake = can_wake && response == gtk4::ResponseType::Yes;
            let connect_anyway = response == gtk4::ResponseType::No
                || (!can_wake && response == gtk4::ResponseType::Yes);

            if wake {
                win.wake_and_connect(profile.clone(), action);
            } else if connect_anyway {
                win.open_connection(profile.clone(), action);
            } else {
                win.set_status(&format!("{}: подключение отменено", profile.host));
            }
        });
        dialog.present();
    }

    /// Отправляет magic packet и ждёт, пока узел снова станет доступен.
    fn wake_and_connect(&self, profile: Profile, action: ConnectAction) {
        let raw_mac = profile.mac_address.clone();
        let Some(raw_mac) = raw_mac else {
            self.show_wake_failed(profile, "в профиле не задан MAC-адрес", action);
            return;
        };
        let mac = match wol::normalize_mac(&raw_mac) {
            Ok(mac) => mac,
            Err(error) => {
                self.show_wake_failed(profile, &error, action);
                return;
            }
        };

        let (progress, status, cancelled) = self.wake_progress_dialog(&profile, &mac);
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        let host = profile.host.clone();
        let port = profile.port;
        let cancel_flag = cancelled.clone();
        let mac_for_thread = mac.clone();

        std::thread::spawn(move || {
            let mut sent = false;
            let mut last_error = None;
            for attempt in 0..3 {
                if cancel_flag.load(Ordering::Relaxed) {
                    break;
                }
                match wol::send_magic_packet(&mac_for_thread) {
                    Ok(()) => sent = true,
                    Err(error) => last_error = Some(error),
                }
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(300));
                }
            }

            if cancel_flag.load(Ordering::Relaxed) {
                let _ = tx.send(Err("отменено".to_string()));
                return;
            }
            if !sent {
                let error =
                    last_error.unwrap_or_else(|| "не удалось отправить magic packet".to_string());
                let _ = tx.send(Err(error));
                return;
            }

            let outcome = host_check::wait_until_online(
                &host,
                port,
                host_check::WAKE_WAIT,
                host_check::RETRY_INTERVAL,
                || cancel_flag.load(Ordering::Relaxed),
            );
            let result = match outcome {
                host_check::WaitOutcome::Online => Ok(()),
                host_check::WaitOutcome::TimedOut { last_error } => {
                    Err(format!("хост не стал доступен: {last_error}"))
                }
                host_check::WaitOutcome::Cancelled => Err("отменено".to_string()),
            };
            let _ = tx.send(result);
        });

        let win = self.clone();
        let profile = Rc::new(profile);
        let started = Instant::now();
        let _ = glib::timeout_add_local(Duration::from_millis(250), move || match rx.try_recv() {
            Ok(Ok(())) => {
                progress.close();
                win.set_status(&format!("{}: хост проснулся, подключаемся…", profile.host));
                win.open_connection((*profile).clone(), action);
                glib::ControlFlow::Break
            }
            Ok(Err(error)) => {
                let was_cancelled = cancelled.load(Ordering::Relaxed);
                progress.close();
                if was_cancelled {
                    win.set_status(&format!("{}: ожидание отменено", profile.host));
                } else {
                    win.set_status(&format!("{}: {error}", profile.host));
                    win.show_wake_failed((*profile).clone(), &error, action);
                }
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => {
                let left = host_check::WAKE_WAIT
                    .saturating_sub(started.elapsed())
                    .as_secs();
                status.set_text(&format!(
                    "Magic packet отправлен. Ждём, пока откроется порт {}… \
                         Осталось {} с.",
                    profile.port, left
                ));
                glib::ControlFlow::Continue
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                progress.close();
                win.set_status(&format!("{}: ожидание прервано", profile.host));
                glib::ControlFlow::Break
            }
        });
    }

    /// Окно ожидания пробуждения с кнопкой отмены.
    fn wake_progress_dialog(
        &self,
        profile: &Profile,
        mac: &str,
    ) -> (Rc<gtk4::Window>, Label, Arc<AtomicBool>) {
        let window = gtk4::Window::builder()
            .title("Wake-on-LAN")
            .modal(true)
            .resizable(false)
            .default_width(480)
            .build();
        window.set_transient_for(self.window().as_ref());

        let heading = Label::new(Some(&format!("Хост {} не отвечает", profile.host)));
        heading.add_css_class("remotix-dialog-header");
        heading.set_xalign(0.0);

        let detail = Label::new(Some(&format!(
            "Отправляем magic packet на {mac}.\n\
             Ожидаем, пока откроется порт {} (до 10 минут).",
            profile.port
        )));
        detail.set_wrap(true);
        detail.set_xalign(0.0);
        detail.set_max_width_chars(56);

        let status = Label::new(Some("Отправляем magic packet…"));
        status.set_wrap(true);
        status.set_xalign(0.0);

        let spinner = gtk4::Spinner::new();
        spinner.start();
        let progress_row = GtkBox::new(Orientation::Horizontal, 8);
        progress_row.append(&spinner);
        progress_row.append(&status);

        let cancel = Button::with_label("Отмена");
        cancel.set_halign(gtk4::Align::End);

        let content = GtkBox::new(Orientation::Vertical, 12);
        for margin in ["margin-top", "margin-bottom", "margin-start", "margin-end"] {
            content.set_property(margin, 16);
        }
        content.append(&heading);
        content.append(&detail);
        content.append(&progress_row);
        content.append(&cancel);
        window.set_child(Some(&content));

        let cancelled = Arc::new(AtomicBool::new(false));
        {
            let cancelled = cancelled.clone();
            window.connect_close_request(move |_| {
                cancelled.store(true, Ordering::Relaxed);
                glib::Propagation::Proceed
            });
        }
        {
            let cancelled = cancelled.clone();
            let window = window.clone();
            cancel.connect_clicked(move |_| {
                cancelled.store(true, Ordering::Relaxed);
                window.close();
            });
        }

        window.present();
        (Rc::new(window), status, cancelled)
    }

    /// Сообщение после неудачного ожидания или ошибки magic packet.
    fn show_wake_failed(&self, profile: Profile, error: &str, action: ConnectAction) {
        let secondary = format!(
            "{error}\n\nМожно попробовать подключиться всё равно — например, если \
             Wake-on-LAN на этом хосте не настроен."
        );
        let dialog = gtk4::MessageDialog::builder()
            .modal(true)
            .message_type(gtk4::MessageType::Warning)
            .buttons(gtk4::ButtonsType::None)
            .text("Не удалось разбудить хост")
            .secondary_text(secondary.as_str())
            .build();
        dialog.set_transient_for(self.window().as_ref());
        dialog.add_button("Подключиться всё равно", gtk4::ResponseType::Yes);
        dialog.add_button("Отмена", gtk4::ResponseType::Cancel);

        let win = self.clone();
        let profile = profile.clone();
        dialog.connect_response(move |dialog, response| {
            dialog.destroy();
            if response == gtk4::ResponseType::Yes {
                win.open_connection(profile.clone(), action);
            } else {
                win.set_status(&format!("{}: подключение отменено", profile.host));
            }
        });
        dialog.present();
    }

    /// Окно приложения — родитель для диалогов.
    fn window(&self) -> Option<gtk4::Window> {
        self.root
            .root()
            .and_then(|w| w.downcast::<gtk4::Window>().ok())
    }

    /// Открывает SSH-сессию во встроенном терминале.
    pub fn open_ssh_terminal(&self, profile: Profile) {
        let title = format!(
            "ssh {}@{}",
            profile.username.as_deref().unwrap_or("?"),
            profile.host
        );
        let restore_id = profile.id;

        // Если такая сессия уже открыта — просто переключаемся на её вкладку.
        if let Some(page) = self.existing_session(&title) {
            self.focus_session(&page);
            self.set_status(&format!("{title}: сессия уже открыта"));
            return;
        }

        match self.build_ssh_tab(&profile, &title) {
            Ok(tab) => {
                self.terminal_splits.borrow_mut().push((
                    title.clone(),
                    TerminalSplit {
                        profile,
                        split: tab.split.clone(),
                        unsplit: tab.unsplit.clone(),
                        can_split: tab.can_split.clone(),
                    },
                ));
                self.append_session(&title, "utilities-terminal-symbolic", &tab.root);
                self.track_tab(&title, restore_id, RestoreKind::Ssh);
                self.set_status(&format!("{title}: подключение…"));
            }
            Err(e) => self.set_status(&format!("{title}: {e}")),
        }
    }

    /// Создаёт вкладку SSH-терминала, не добавляя её в ноутбук.
    ///
    /// Нужна и обычному подключению, и второй панели разделённого
    /// терминала: обе сессии используют одни настройки и профиль.
    fn build_ssh_tab(&self, profile: &Profile, title: &str) -> Result<TerminalTab, String> {
        let on_state = {
            let win = self.clone();
            let title = title.to_string();
            let profile_id = profile.id;
            let started = crate::db::repository::now();
            Rc::new(move |state: SessionState| {
                win.log_connection(profile_id, started, &state);
                win.on_session_state(&title, state);
            })
        };

        let settings = crate::settings::Settings::new(self.state.db.clone());
        let font_size = settings.terminal_font_size();
        let metrics_enabled = settings.terminal_metrics();
        let recording_enabled = settings.terminal_recording();
        let palette = crate::ui::palette::resolve(&settings.terminal_color_scheme());
        let expect_rules = self.expect_rules();
        let snippets = self.snippets();

        let conn = match self.bastion_for(profile) {
            Some(bastion) => SshConnection::with_bastion(profile.clone(), bastion),
            None => SshConnection::new(profile.clone()),
        };

        TerminalTab::new_ssh(
            title,
            conn,
            on_state,
            font_size,
            metrics_enabled,
            recording_enabled,
            TerminalExtras {
                expect_rules,
                snippets,
                palette,
            },
        )
    }

    /// Разделяет текущую вкладку SSH-терминала на две панели.
    pub fn split_terminal(&self) {
        let Some(title) = self.current_page_title() else {
            self.set_status("Нет активной вкладки");
            return;
        };
        let handles = self
            .terminal_splits
            .borrow()
            .iter()
            .find(|(name, _)| *name == title)
            .map(|(_, handles)| handles.clone());
        let Some(handles) = handles else {
            self.set_status("Разделить можно только SSH-терминал");
            return;
        };
        // Проверяем до создания второй сессии: иначе при повторном
        // нажатии открывалось бы лишнее SSH-соединение, которое тут же
        // отцеплялось.
        if !(handles.can_split)() {
            self.set_status(&format!("{title}: панель уже разделена"));
            return;
        }

        // Вторая панель — отдельное соединение: переадресации уже подняты
        // первой сессией, повторно занимать порты нельзя.
        let mut profile = handles.profile.clone();
        profile.ssh_options.forwards.clear();
        match self.build_ssh_tab(&profile, &title) {
            Ok(tab) => {
                if (handles.split)(&tab.root) {
                    self.set_status(&format!("{title}: панель разделена"));
                } else {
                    self.set_status(&format!("{title}: панель уже разделена"));
                }
            }
            Err(e) => self.set_status(&format!("{title}: {e}")),
        }
    }

    /// Убирает вторую панель текущей вкладки (если она есть).
    pub fn unsplit_terminal(&self) {
        let Some(title) = self.current_page_title() else {
            self.set_status("Нет активной вкладки");
            return;
        };
        let handles = self
            .terminal_splits
            .borrow()
            .iter()
            .find(|(name, _)| *name == title)
            .map(|(_, handles)| handles.clone());
        match handles {
            Some(handles) if (handles.unsplit)() => {
                self.set_status(&format!("{title}: разделение убрано"));
            }
            Some(_) => self.set_status(&format!("{title}: панель не разделена")),
            None => self.set_status("Разделение доступно только для SSH-терминала"),
        }
    }

    /// Название вкладки, которая сейчас показана в ноутбуке.
    fn current_page_title(&self) -> Option<String> {
        let index = self.notebook.current_page()?;
        let page = self.notebook.nth_page(Some(index))?;
        self.session_pages
            .borrow()
            .iter()
            .find(|(_, p)| *p == page)
            .map(|(title, _)| title.clone())
    }

    /// Открывает RDP-сессию (просмотрщик удалённого рабочего стола).
    pub fn open_rdp_session(&self, profile: Profile) {
        let title = format!(
            "RDP {}@{}",
            profile.username.as_deref().unwrap_or("?"),
            profile.host
        );
        let restore_id = profile.id;

        if let Some(page) = self.existing_session(&title) {
            self.focus_session(&page);
            self.set_status(&format!("{title}: сессия уже открыта"));
            return;
        }

        // Профиль без учётных данных (создан вручную, импортирован из .rdp
        // или восстановлен при запуске) раньше доходил до сервера и падал
        // с «не указан логин» уже после открытия сокета. Спрашиваем
        // недостающее заранее — до создания вкладки.
        if rdp_credentials_missing(&profile) {
            self.prompt_rdp_credentials(profile);
            return;
        }

        let on_state = {
            let win = self.clone();
            let title = title.clone();
            let profile_id = profile.id;
            let started = crate::db::repository::now();
            Rc::new(move |state: SessionState| {
                win.log_connection(profile_id, started, &state);
                win.on_session_state(&title, state);
            })
        };

        // Явное доверие сертификату: пользователь нажал кнопку в ошибке
        // подключения. Сохраняем решение в профиле (если он создан в базе),
        // закрываем неудачную вкладку и переподключаемся. Проверка TLS не
        // отключается ни автоматически, ни без нажатия пользователя.
        let on_trust_certificate = {
            let win = self.clone();
            let title = title.clone();
            Rc::new(move |trusted: Profile| {
                win.remember_trusted_rdp_certificate(&trusted);
                win.close_session_by_title(&title);
                win.open_rdp_session(trusted);
            })
        };

        let viewer = RdpViewer::new(profile, on_state, on_trust_certificate);
        self.append_session(&title, "computer-symbolic", viewer.root());
        self.track_tab(&title, restore_id, RestoreKind::Rdp);
        self.set_status(&format!("{title}: подключение…"));
    }

    /// Сохраняет явное разрешение не проверять TLS-сертификат RDP-сервера.
    ///
    /// Вызывается только после нажатия пользователем кнопки доверия в
    /// просмотрщике. Для временных профилей (id 0) значение действует в
    /// пределах текущей сессии.
    fn remember_trusted_rdp_certificate(&self, profile: &Profile) {
        if profile.id <= 0 {
            self.set_status(&format!(
                "{}: сертификат принят только для этой сессии (профиль не сохранён)",
                profile.host
            ));
            return;
        }

        let key = self.state.unlocked_key();
        let update = crate::models::NewProfile {
            name: profile.name.clone(),
            protocol: Some(profile.protocol),
            host: profile.host.clone(),
            port: profile.port,
            username: profile.username.clone(),
            password: profile.password.clone(),
            ssh_key_path: profile.ssh_key_path.clone(),
            ssh_key_passphrase: profile.ssh_key_passphrase.clone(),
            root_password: profile.root_password.clone(),
            group_id: profile.group_id,
            bastion_profile_id: profile.bastion_profile_id,
            bastion_ref: None,
            tags: profile.tags.clone(),
            icon: profile.icon.clone(),
            notes: profile.notes.clone(),
            mac_address: profile.mac_address.clone(),
            rdp_options: profile.rdp_options.clone(),
            vnc_options: profile.vnc_options.clone(),
            ssh_options: profile.ssh_options.clone(),
        };
        match self.state.db.update_profile(&key, profile.id, &update) {
            Ok(()) => {
                self.set_status(&format!(
                    "{}: сертификат сервера принят и сохранён в профиле",
                    profile.host
                ));
                self.refresh_profiles();
            }
            Err(e) => self.set_status(&format!(
                "{}: сертификат принят для этой сессии, но профиль не сохранён: {e}",
                profile.host
            )),
        }
    }

    /// Закрывает открытую сессию с указанным заголовком, если она есть.
    fn close_session_by_title(&self, title: &str) {
        let Some(page) = self.existing_session(title) else {
            return;
        };
        if let Some(index) = self.notebook.page_num(&page) {
            self.notebook.remove_page(Some(index));
        }
        self.session_pages
            .borrow_mut()
            .retain(|(_, page_in_list)| *page_in_list != page);
        self.terminal_splits
            .borrow_mut()
            .retain(|(session_title, _)| session_title != title);
        self.untrack_tab(title);
        self.update_welcome();
    }

    /// Запрашивает у пользователя недостающие учётные данные RDP.
    ///
    /// Введённые значения действуют только для текущего подключения и не
    /// записываются в профиль: сохранение секретов — отдельное осознанное
    /// действие в редакторе профиля.
    fn prompt_rdp_credentials(&self, profile: Profile) {
        let dialog = gtk4::Dialog::builder()
            .modal(true)
            .title("Учётные данные RDP")
            .build();
        dialog.set_transient_for(self.window().as_ref());
        dialog.add_button("Отмена", gtk4::ResponseType::Cancel);
        dialog.add_button("Подключиться", gtk4::ResponseType::Accept);
        dialog.set_default_response(gtk4::ResponseType::Accept);

        let mut missing: Vec<&str> = Vec::new();
        if username_missing(&profile) {
            missing.push("логин");
        }
        if profile.password.is_none() {
            missing.push("пароль");
        }
        let text = format!(
            "Для подключения к {} не указан {}. Данные используются только для \
             этой сессии и не сохраняются в профиле.",
            profile.host,
            missing.join(" и ")
        );
        let hint = Label::new(Some(&text));
        hint.set_wrap(true);
        hint.set_xalign(0.0);

        let username = Entry::new();
        username.set_text(profile.username.as_deref().unwrap_or(""));
        username.set_placeholder_text(Some("Имя пользователя"));

        let password = gtk4::PasswordEntry::new();
        password.set_show_peek_icon(true);
        password.set_activates_default(true);
        if let Some(existing) = &profile.password {
            use secrecy::ExposeSecret as _;
            password.set_text(existing.expose_secret());
        }

        let domain = Entry::new();
        domain.set_text(&profile.rdp_options.domain);
        domain.set_placeholder_text(Some("Домен (необязательно)"));

        let error = Label::new(None);
        error.add_css_class("error");
        error.set_visible(false);
        error.set_xalign(0.0);

        let grid = gtk4::Grid::builder()
            .row_spacing(8)
            .column_spacing(12)
            .margin_top(12)
            .margin_bottom(12)
            .margin_start(12)
            .margin_end(12)
            .build();
        grid.attach(&hint, 0, 0, 2, 1);
        grid.attach(&Label::new(Some("Пользователь:")), 0, 1, 1, 1);
        grid.attach(&username, 1, 1, 1, 1);
        grid.attach(&Label::new(Some("Пароль:")), 0, 2, 1, 1);
        grid.attach(&password, 1, 2, 1, 1);
        grid.attach(&Label::new(Some("Домен:")), 0, 3, 1, 1);
        grid.attach(&domain, 1, 3, 1, 1);
        grid.attach(&error, 0, 4, 2, 1);
        dialog.content_area().append(&grid);

        let win = self.clone();
        let host = profile.host.clone();
        let username_entry = username.clone();
        dialog.connect_response(move |dialog, response| {
            if response != gtk4::ResponseType::Accept {
                dialog.destroy();
                win.set_status(&format!("RDP {host}: подключение отменено"));
                return;
            }

            let name = username_entry.text().trim().to_string();
            if name.is_empty() {
                error.set_text("Укажите имя пользователя");
                error.set_visible(true);
                username_entry.grab_focus();
                return;
            }

            let mut updated = profile.clone();
            updated.username = Some(name);
            let secret = password.text().to_string();
            // Пустой пароль — осознанный выбор пользователя (некоторые
            // серверы его допускают), поэтому сохраняем именно Some(""):
            // иначе повторная проверка снова открыла бы этот диалог.
            updated.password = Some(secrecy::SecretString::from(secret));
            updated.rdp_options.domain = domain.text().trim().to_string();
            dialog.destroy();
            win.open_rdp_session(updated);
        });
        dialog.present();
        username.grab_focus();
    }

    /// Страница уже открытой сессии с таким заголовком.
    fn existing_session(&self, title: &str) -> Option<gtk4::Widget> {
        self.session_pages
            .borrow()
            .iter()
            .find(|(name, _)| name == title)
            .map(|(_, page)| page.clone())
    }

    /// Переключает рабочую область на указанную вкладку.
    fn focus_session(&self, page: &gtk4::Widget) {
        if let Some(index) = self.notebook.page_num(page) {
            self.notebook.set_current_page(Some(index));
        }
    }

    /// Открывает вкладку журнала подключений.
    pub fn open_history_tab(&self) {
        let tab = HistoryTab::new(self.state.clone());
        self.append_session("История", "view-history-symbolic", &tab.root);
    }

    /// Открывает SFTP-клиент для выбранного профиля.
    pub fn open_sftp_tab(&self) {
        let profile = match self.selected_profile() {
            Some(p) => p,
            None => {
                self.set_status("Сначала выберите подключение в списке слева");
                return;
            }
        };
        // SFTP живёт поверх SSH: для RDP/VNC-профиля открывать бессмысленно.
        if profile.protocol != Protocol::Ssh {
            self.set_status("SFTP доступен только для SSH-профилей");
            return;
        }
        self.check_host_then(profile, ConnectAction::Sftp);
    }

    /// Создаёт вкладку SFTP после проверки доступности узла.
    fn open_sftp_for_profile(&self, profile: Profile) {
        if profile.protocol != Protocol::Ssh {
            self.set_status("SFTP доступен только для SSH-профилей");
            return;
        }
        let title = format!("SFTP {}", profile.host);
        let restore_id = profile.id;

        if let Some(page) = self.existing_session(&title) {
            self.focus_session(&page);
            self.set_status(&format!("{title}: сессия уже открыта"));
            return;
        }

        let on_state = {
            let win = self.clone();
            let title = title.clone();
            Rc::new(move |state: SessionState| win.on_session_state(&title, state))
        };

        // Закрытие вкладки (F10) — нам нужна ссылка на страницу ноутбука,
        // которая появляется только после создания вкладки.
        let page_cell: Rc<RefCell<Option<gtk4::Widget>>> = Rc::new(RefCell::new(None));
        let on_close = {
            let notebook = self.notebook.clone();
            let page_cell = page_cell.clone();
            let session_pages = self.session_pages.clone();
            let win = self.clone();
            let title = title.clone();
            Rc::new(move || {
                if let Some(page) = page_cell.borrow().clone() {
                    if let Some(index) = notebook.page_num(&page) {
                        notebook.remove_page(Some(index));
                    }
                    session_pages.borrow_mut().retain(|(_, p)| *p != page);
                }
                win.untrack_tab(&title);
                win.update_welcome();
            })
        };

        let bastion = self.bastion_for(&profile);
        let tab = SftpTab::new(profile, bastion, on_state, on_close);
        let page = tab.root.clone().upcast::<gtk4::Widget>();
        *page_cell.borrow_mut() = Some(page.clone());

        self.append_session(&title, "folder-remote-symbolic", &page);
        self.track_tab(&title, restore_id, RestoreKind::Sftp);
        self.set_status(&format!("{title}: подключение…"));
    }

    /// Профиль-бастион для подключения. Бастионом может быть только другой
    /// SSH-профиль; список профилей уже прочитан при обновлении окна.
    fn bastion_for(&self, profile: &Profile) -> Option<Profile> {
        let id = profile.bastion_profile_id?;
        if id == profile.id {
            return None;
        }
        self.all
            .borrow()
            .iter()
            .find(|p| p.id == id && p.protocol == Protocol::Ssh)
            .cloned()
    }

    /// Профиль, выбранный в боковой панели.
    pub fn selected_profile(&self) -> Option<Profile> {
        let row = self.sidebar.selected_row()?;
        let index = row.index();
        if index < 0 {
            return None;
        }
        match self.rows.borrow().get(index as usize) {
            Some(SideRow::Profile(profile)) => Some((**profile).clone()),
            _ => None,
        }
    }

    /// Добавляет вкладку сессии в рабочую область.
    fn append_session(&self, title: &str, icon_name: &str, widget: &impl IsA<gtk4::Widget>) {
        let icon = Image::from_icon_name(icon_name);
        let label = Label::new(Some(title));

        let tab_box = GtkBox::new(Orientation::Horizontal, 6);
        tab_box.append(&icon);
        tab_box.append(&label);

        // Кнопка закрытия вкладки.
        let close = Button::from_icon_name("window-close-symbolic");
        close.add_css_class("remotix-tab-close");
        close.set_tooltip_text(Some("Закрыть вкладку"));
        tab_box.append(&close);

        let page = widget.clone().upcast::<gtk4::Widget>();
        self.notebook.append_page(&page, Some(&tab_box));
        self.notebook.set_tab_reorderable(&page, true);
        self.notebook.next_page();

        self.session_pages
            .borrow_mut()
            .push((title.to_string(), page.clone()));

        {
            let notebook = self.notebook.clone();
            let page = page.clone();
            let session_pages = self.session_pages.clone();
            let terminal_splits = self.terminal_splits.clone();
            let win = self.clone();
            let title = title.to_string();
            close.connect_clicked(move |_| {
                if let Some(index) = notebook.page_num(&page) {
                    notebook.remove_page(Some(index));
                }
                session_pages.borrow_mut().retain(|(_, p)| *p != page);
                // Действия разделения держат ссылки на виджеты панели —
                // после закрытия вкладки их нужно отпустить.
                terminal_splits.borrow_mut().retain(|(t, _)| *t != title);
                win.untrack_tab(&title);
                win.update_welcome();
            });
        }

        self.welcome.set_visible(false);
        self.on_session_state(title, SessionState::Connecting);
    }

    /// Показывает приглашение, когда не осталось ни одной вкладки.
    fn update_welcome(&self) {
        self.welcome.set_visible(self.notebook.n_pages() == 0);
    }

    /// Запоминает вкладку для восстановления при следующем запуске.
    fn track_tab(&self, title: &str, profile_id: i64, kind: RestoreKind) {
        // Быстрое подключение (id 0) в базе не сохраняется — восстановить его
        // нечем.
        if profile_id <= 0 {
            return;
        }
        {
            let mut tabs = self.restore_tabs.borrow_mut();
            tabs.retain(|t| t.title != title);
            tabs.push(RestoreTab {
                title: title.to_string(),
                profile_id,
                kind,
            });
        }
        self.save_restore_tabs();
    }

    /// Убирает вкладку из списка восстановления (закрыта пользователем).
    fn untrack_tab(&self, title: &str) {
        let changed = {
            let mut tabs = self.restore_tabs.borrow_mut();
            let before = tabs.len();
            tabs.retain(|t| t.title != title);
            tabs.len() != before
        };
        if changed {
            self.save_restore_tabs();
        }
    }

    /// Сохраняет список открытых вкладок в meta (`ssh:12,sftp:3`).
    fn save_restore_tabs(&self) {
        let list = self
            .restore_tabs
            .borrow()
            .iter()
            .map(|t| format!("{}:{}", t.kind.key(), t.profile_id))
            .collect::<Vec<_>>()
            .join(",");
        let settings = crate::settings::Settings::new(self.state.db.clone());
        if let Err(e) = settings.set_session_tabs(&list) {
            crate::logging::warn(&format!("не удалось сохранить список вкладок: {e}"));
        }
    }

    /// Открывает вкладки, сохранённые при прошлом выходе.
    ///
    /// Профили могли быть удалены или сменить протокол — такие записи
    /// пропускаются. Список перезаписывается по мере открытия, поэтому
    /// устаревшие записи не накапливаются.
    fn restore_sessions(&self) {
        let settings = crate::settings::Settings::new(self.state.db.clone());
        if !settings.session_restore() {
            return;
        }
        let saved = settings.session_tabs();
        if saved.trim().is_empty() {
            return;
        }

        if let Err(e) = settings.set_session_tabs("") {
            crate::logging::warn(&format!("не удалось очистить список вкладок: {e}"));
        }

        for item in saved.split(',') {
            let Some((kind, id)) = parse_restore_item(item) else {
                continue;
            };
            let profile = self.all.borrow().iter().find(|p| p.id == id).cloned();
            let Some(profile) = profile else {
                continue;
            };
            match (kind, profile.protocol) {
                (RestoreKind::Ssh, Protocol::Ssh) => self.open_ssh_terminal(profile),
                (RestoreKind::Sftp, Protocol::Ssh) => self.open_sftp_for_profile(profile),
                (RestoreKind::Rdp, Protocol::Rdp) => self.open_rdp_session(profile),
                _ => {}
            }
        }
    }

    /// Записывает результат подключения в журнал.
    fn log_connection(&self, profile_id: i64, started: i64, state: &SessionState) {
        if profile_id <= 0 {
            return;
        }
        let ended = crate::db::repository::now();
        let (status, error) = match state {
            SessionState::Connected => ("success", None),
            SessionState::Failed(e) => ("error", Some(("E_CONNECT".to_string(), e.clone()))),
            _ => return,
        };
        let _ = self
            .state
            .db
            .add_history(profile_id, started, Some(ended), status, error);
    }

    /// Включённые expect-правила из БД: ответы расшифровываются ключом
    /// хранилища и уходят в поток сессии (SecretString — открытие только
    /// в момент отправки). Ошибка чтения не должна блокировать подключение.
    fn expect_rules(&self) -> Vec<crate::expect::Rule> {
        let key = self.state.unlocked_key();
        match self.state.db.list_expect_rules(&key) {
            Ok(rows) => rows
                .into_iter()
                .filter(|r| r.enabled)
                .map(|r| crate::expect::Rule {
                    pattern: r.pattern,
                    send: r.send,
                    once: r.once,
                })
                .collect(),
            Err(e) => {
                crate::logging::warn(&format!("expect-правила не загружены: {e}"));
                Vec::new()
            }
        }
    }

    /// Сохранённые команды для меню «Сниппеты» в SSH-вкладке.
    fn snippets(&self) -> Vec<crate::db::repository::SnippetRow> {
        let key = self.state.unlocked_key();
        match self.state.db.list_snippets(&key) {
            Ok(rows) => rows,
            Err(e) => {
                crate::logging::warn(&format!("сниппеты не загружены: {e}"));
                Vec::new()
            }
        }
    }

    /// Обновляет состояние сессии в строке состояния.
    pub fn on_session_state(&self, title: &str, state: SessionState) {
        if let SessionState::Failed(error) = &state {
            if crate::protocols::ssh::is_host_key_mismatch(error) {
                self.show_host_key_mismatch(error);
            }
        }
        {
            let mut sessions = self.sessions.borrow_mut();
            if let Some(item) = sessions.iter_mut().find(|(name, _)| name == title) {
                item.1 = state.clone();
            } else {
                sessions.push((title.to_string(), state.clone()));
            }
        }

        let text = format!("{title}: {}", crate::logging::sanitize(&state.text()));
        self.reset_status_style();
        self.status.add_css_class(state.css_class());
        self.status.set_text(&text);
        self.status.set_tooltip_text(Some(&text));
    }

    /// Показывает диалог при изменении ключа SSH-хоста.
    ///
    /// Подключение к этому моменту уже прервано; диалог нужен, чтобы
    /// пользователь не пропустил предупреждение в строке состояния.
    fn show_host_key_mismatch(&self, error: &str) {
        let message = crate::logging::sanitize(error);
        let dialog = gtk4::MessageDialog::builder()
            .modal(true)
            .message_type(gtk4::MessageType::Error)
            .buttons(gtk4::ButtonsType::None)
            .text("Ключ SSH-хоста изменился")
            .secondary_text(message.as_str())
            .build();
        dialog.set_transient_for(self.window().as_ref());
        dialog.add_button("Закрыть", gtk4::ResponseType::Close);
        dialog.connect_response(|dialog, _| dialog.destroy());
        dialog.present();
    }

    /// Пишет сообщение в строку состояния.
    pub fn set_status(&self, text: &str) {
        self.reset_status_style();
        self.status.set_text(text);
        // Полный текст — во всплывающей подсказке: в строке состояния он
        // обрезается, чтобы окно не разъезжалось.
        self.status.set_tooltip_text(Some(text));
    }

    /// Убирает классы состояния из строки состояния.
    fn reset_status_style(&self) {
        for class in [
            "remotix-status-ok",
            "remotix-status-error",
            "remotix-status-busy",
        ] {
            self.status.remove_css_class(class);
        }
    }
}

/// Главное меню приложения.
fn build_main_menu() -> gio::Menu {
    let menu = gio::Menu::new();

    let profiles = gio::Menu::new();
    profiles.append(Some("Новый профиль"), Some("win.new-profile"));
    profiles.append(Some("Дублировать профиль"), Some("win.duplicate-profile"));
    profiles.append(Some("Удалить профиль"), Some("win.delete-profile"));
    profiles.append(Some("Импорт подключений…"), Some("win.import"));
    menu.append_section(None, &profiles);

    let services = gio::Menu::new();
    services.append(Some("Журнал подключений"), Some("win.history"));
    services.append(Some("SFTP-клиент"), Some("win.sftp"));
    menu.append_section(None, &services);

    let terminal = gio::Menu::new();
    terminal.append(Some("Разделить терминал"), Some("win.split-terminal"));
    terminal.append(Some("Убрать разделение"), Some("win.unsplit-terminal"));
    menu.append_section(None, &terminal);

    let app = gio::Menu::new();
    app.append(Some("Параметры…"), Some("win.settings"));
    app.append(Some("О программе"), Some("win.about"));
    app.append(Some("Выход"), Some("win.quit"));
    menu.append_section(None, &app);

    menu
}

/// Плоский порядок групп «родители раньше детей», по алфавиту на каждом
/// уровне. Используется в диалогах выбора группы.
fn order_groups(groups: &[(i64, String, Option<i64>)]) -> Vec<(i64, String, Option<i64>)> {
    let mut result = Vec::with_capacity(groups.len());

    fn walk(
        parent: Option<i64>,
        groups: &[(i64, String, Option<i64>)],
        result: &mut Vec<(i64, String, Option<i64>)>,
    ) {
        let mut children: Vec<&(i64, String, Option<i64>)> =
            groups.iter().filter(|(_, _, p)| *p == parent).collect();
        children.sort_by_key(|g| g.1.to_lowercase());
        for child in children {
            result.push(child.clone());
            walk(Some(child.0), groups, result);
        }
    }

    walk(None, groups, &mut result);
    result
}

/// Глубина вложенности группы (0 — корневая).
fn group_depth(id: i64, groups: &[(i64, String, Option<i64>)]) -> usize {
    let mut depth = 0usize;
    let mut current = Some(id);
    while let Some(gid) = current {
        if depth > 32 {
            break; // защита от циклов
        }
        match groups.iter().find(|entry| entry.0 == gid) {
            Some((_, _, Some(parent))) => {
                depth += 1;
                current = Some(*parent);
            }
            _ => break,
        }
    }
    depth
}

/// Признак пустого (или отсутствующего) логина.
fn username_missing(profile: &Profile) -> bool {
    profile
        .username
        .as_deref()
        .map(str::trim)
        .unwrap_or_default()
        .is_empty()
}

/// Профилю RDP не хватает учётных данных для подключения.
///
/// Пароль `Some("")` считается заданным: пользователь мог осознанно
/// подтвердить пустой пароль в диалоге подключения.
fn rdp_credentials_missing(profile: &Profile) -> bool {
    profile.protocol == Protocol::Rdp && (username_missing(profile) || profile.password.is_none())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Формат списка вкладок в meta: `kind:id` через запятую.
    #[test]
    fn restore_items_are_parsed() {
        assert_eq!(parse_restore_item("ssh:12"), Some((RestoreKind::Ssh, 12)));
        assert_eq!(parse_restore_item("sftp:3"), Some((RestoreKind::Sftp, 3)));
        assert_eq!(parse_restore_item("rdp:7"), Some((RestoreKind::Rdp, 7)));
        assert_eq!(parse_restore_item("vnc:5"), None, "VNC не восстанавливаем");
        assert_eq!(parse_restore_item("ssh:0"), None, "быстрое подключение");
        assert_eq!(parse_restore_item("ssh:-3"), None);
        assert_eq!(parse_restore_item("ssh"), None);
        assert_eq!(parse_restore_item("ssh:"), None);
    }

    #[test]
    fn restore_kind_keys_roundtrip() {
        for kind in [RestoreKind::Ssh, RestoreKind::Sftp, RestoreKind::Rdp] {
            assert_eq!(RestoreKind::parse(kind.key()), Some(kind));
        }
    }

    #[test]
    fn rdp_credentials_prompt_only_for_missing_values() {
        let mut profile = ConnectTarget::parse("host")
            .expect("профиль быстрого подключения")
            .to_profile();
        profile.protocol = Protocol::Rdp;
        assert!(
            rdp_credentials_missing(&profile),
            "нет ни логина, ни пароля"
        );

        profile.username = Some("   ".to_string());
        assert!(rdp_credentials_missing(&profile), "логин из пробелов пуст");

        profile.username = Some("user".to_string());
        assert!(rdp_credentials_missing(&profile), "не хватает пароля");

        profile.password = Some(secrecy::SecretString::from(String::new()));
        assert!(
            !rdp_credentials_missing(&profile),
            "пустой пароль подтверждён"
        );

        profile.protocol = Protocol::Ssh;
        assert!(
            !rdp_credentials_missing(&profile),
            "SSH не требует RDP-диалога"
        );
    }

    /// Живой smoke-тест главного окна под X11 для визуальной проверки шапки,
    /// логотипа и поиска в боковой панели. Запускается вручную с `--ignored`.
    #[test]
    #[ignore = "требует X11; используется для визуальной проверки интерфейса"]
    fn live_main_window_header_smoke() {
        use crate::models::NewProfile;

        if gtk4::init().is_err() {
            return;
        }
        let db = crate::db::repository::Database::open(":memory:").expect("БД в памяти");
        let key = [7u8; 32];
        for (name, protocol, host, port, tags) in [
            (
                "RED OS — рабочий стол",
                Protocol::Rdp,
                "192.168.10.20",
                3389,
                vec!["работа".to_string()],
            ),
            (
                "Продакшен SSH",
                Protocol::Ssh,
                "prod.example.ru",
                22,
                vec!["серверы".to_string()],
            ),
            (
                "Офисный VNC",
                Protocol::Vnc,
                "192.168.10.31",
                5900,
                vec!["офис".to_string()],
            ),
        ] {
            db.add_profile(
                &key,
                &NewProfile {
                    name: name.to_string(),
                    protocol: Some(protocol),
                    host: host.to_string(),
                    port,
                    username: Some("admin".to_string()),
                    tags,
                    ..NewProfile::default()
                },
            )
            .expect("профиль");
        }

        crate::ui::theme::install();
        let state = crate::app::AppState::new(Rc::new(db), key);
        let main = MainWindow::new(state);
        let window = gtk4::Window::new();
        window.set_title(Some("remotix-live-main"));
        window.set_titlebar(Some(&main.header));
        window.set_default_size(1120, 720);
        window.set_child(Some(&main.root));
        crate::ui::theme::apply(crate::ui::theme::DEFAULT_THEME, &window);
        window.present();

        let main_loop = glib::MainLoop::new(None, false);
        let quit = main_loop.clone();
        glib::timeout_add_seconds_local(120, move || {
            quit.quit();
            glib::ControlFlow::Break
        });
        main_loop.run();
    }
}
