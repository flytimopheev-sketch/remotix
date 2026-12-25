//! Диалог создания и редактирования профиля подключения.
//!
//! Окно редактора должно жить дольше, чем вызов `present()`: GTK уничтожает
//! объект, когда исчезает последняя ссылка на него из Rust, поэтому открытые
//! редакторы хранятся в списке (GUI работает в одном потоке).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk4::prelude::*;
use gtk4::{
    glib, Adjustment, Button, DropDown, Entry, Grid, Image, Label, PasswordEntry, ScrolledWindow,
    SpinButton, StringList, Switch, TextView, Window,
};
use secrecy::{ExposeSecret, SecretString};

use crate::app::AppState;
use crate::models::{NewProfile, Protocol};

thread_local! {
    /// Открытые редакторы профилей.
    static OPEN_EDITORS: RefCell<Vec<ProfileEditor>> = const { RefCell::new(Vec::new()) };
}

/// Диалог свойств/редактирования профиля подключения.
#[derive(Clone)]
pub struct ProfileEditor {
    window: Window,
    alive: Rc<Cell<bool>>,
}

impl ProfileEditor {
    /// Создаёт диалог редактора профиля.
    ///
    /// `on_saved` вызывается после успешного сохранения профиля,
    /// `on_deleted` — после удаления.
    pub fn new<F, D>(state: &AppState, profile_id: Option<i64>, on_saved: F, on_deleted: D) -> Self
    where
        F: Fn() + 'static,
        D: Fn() + 'static,
    {
        let key = state.unlocked_key();
        let all_profiles = state.db.list_profiles(&key).unwrap_or_default();
        let existing = all_profiles
            .iter()
            .find(|p| Some(p.id) == profile_id)
            .cloned();

        // Бастион — другой сохранённый SSH-профиль. Цепочки не поддерживаются:
        // профиль, который сам ходит через бастион, в список не попадает.
        let bastion_candidates: Vec<(i64, String)> = all_profiles
            .iter()
            .filter(|p| p.protocol == Protocol::Ssh)
            .filter(|p| Some(p.id) != profile_id && p.bastion_profile_id.is_none())
            .map(|p| (p.id, p.name.clone()))
            .collect();

        let window = Window::builder()
            .title(match profile_id {
                Some(_) => "Свойства подключения",
                None => "Новое подключение",
            })
            .default_width(620)
            .default_height(620)
            .modal(true)
            .build();

        // Диалог оформляется так же, как основное окно.
        let settings = crate::settings::Settings::new(state.db.clone());
        crate::ui::theme::apply(&settings.theme(), &window);

        // ---------------- Поля ----------------
        let name = Entry::new();
        name.set_placeholder_text(Some("Например: Сервер бухгалтерии"));

        let protocol = DropDown::builder()
            .model(&StringList::new(&["SSH", "RDP", "VNC"]))
            .selected(0)
            .build();

        let host = Entry::new();
        host.set_placeholder_text(Some("IP-адрес или имя узла"));

        let port = SpinButton::new(
            Some(&Adjustment::new(22.0, 1.0, 65535.0, 1.0, 10.0, 0.0)),
            1.0,
            0,
        );

        let user = Entry::new();
        user.set_placeholder_text(Some("Логин"));

        // Бастион (SSH jump host): первый пункт — «без бастиона».
        let mut bastion_labels: Vec<&str> = vec!["Без бастиона"];
        bastion_labels.extend(bastion_candidates.iter().map(|(_, name)| name.as_str()));
        let bastion = DropDown::builder()
            .model(&StringList::new(&bastion_labels))
            .selected(0)
            .build();
        bastion.set_tooltip_text(Some(
            "Подключение выполняется через другой SSH-профиль (jump host). \
             Бастион должен быть сохранён заранее. Цепочки бастионов не \
             поддерживаются.",
        ));
        let bastion_ids: Rc<Vec<i64>> = Rc::new(
            bastion_candidates
                .iter()
                .map(|(id, _)| *id)
                .collect::<Vec<_>>(),
        );

        let password = PasswordEntry::new();
        password.set_show_peek_icon(true);
        let password_row = password_with_generator(&password);

        // Wake-on-LAN
        let mac = Entry::new();
        mac.set_placeholder_text(Some("AA:BB:CC:DD:EE:FF (необязательно)"));
        mac.set_tooltip_text(Some(
            "MAC-адрес сетевого адаптера. Нужен, чтобы разбудить выключенный хост \
             magic packet (Wake-on-LAN).",
        ));

        // SSH
        let key_path = Entry::new();
        key_path.set_placeholder_text(Some("~/.ssh/id_ed25519"));
        let su_to_root = Switch::new();
        su_to_root.set_halign(gtk4::Align::Start);
        su_to_root.set_active(false);
        let root_password = PasswordEntry::new();
        root_password.set_show_peek_icon(true);
        let root_password_row = password_with_generator(&root_password);

        // Keepalive: интервал heartbeat в секундах, 0 — выключен.
        let keepalive = SpinButton::new(
            Some(&Adjustment::new(30.0, 0.0, 3600.0, 5.0, 30.0, 0.0)),
            1.0,
            0,
        );
        keepalive.set_tooltip_text(Some(
            "Интервал SSH keepalive в секундах. 0 — keepalive выключен.",
        ));
        // Автоматическое переподключение после обрыва.
        let auto_reconnect = Switch::new();
        auto_reconnect.set_halign(gtk4::Align::Start);
        auto_reconnect.set_active(true);
        auto_reconnect
            .set_tooltip_text(Some("Автоматически восстановить оборвавшуюся SSH-сессию."));
        // Переадресация портов: по одному правилу на строку.
        let forwards = TextView::new();
        forwards.set_wrap_mode(gtk4::WrapMode::WordChar);
        forwards.set_monospace(true);
        forwards.set_tooltip_text(Some(
            "Правила переадресации, по одному на строку:\n\
             L 8080 127.0.0.1:80 — локальный порт → узел (ssh -L)\n\
             R 9000 db:5432 — порт на сервере → узел (ssh -R)\n\
             D 1080 — локальный SOCKS5-прокси (ssh -D)\n\
             Строку, начинающуюся с #, можно закомментировать.",
        ));
        let forwards_scroll = ScrolledWindow::builder()
            .min_content_height(72)
            .hexpand(true)
            .child(&forwards)
            .build();

        // RDP
        let domain = Entry::new();
        domain.set_placeholder_text(Some("Домен (необязательно)"));
        let resolution = DropDown::builder()
            .model(&StringList::new(&[
                "1024×768",
                "1280×800",
                "1280×1024",
                "1440×900",
                "1600×900",
                "1920×1080",
                "Полный экран",
            ]))
            .selected(0)
            .build();
        let legacy_rdp = Switch::new();
        legacy_rdp.set_halign(gtk4::Align::Start);
        legacy_rdp.set_active(false);
        legacy_rdp.set_tooltip_text(Some(
            "Standard RDP Security: шифрование RC4 без TLS и без проверки \
             подлинности сервера. Включайте только для доверенных сетей и \
             старых серверов, которые не поддерживают NLA/TLS.",
        ));
        let ignore_certificate = Switch::new();
        ignore_certificate.set_halign(gtk4::Align::Start);
        ignore_certificate.set_active(false);
        ignore_certificate.set_tooltip_text(Some(
            "Не проверять TLS-сертификат RDP-сервера. Нужно для самоподписанных \
             сертификатов RED OS, xrdp и Windows. По умолчанию сертификат \
             проверяется по системным корневым центрам; отключайте проверку \
             только для доверенного сервера в доверенной сети. Это явная \
             настройка профиля, автоматически проверка не отключается.",
        ));
        let redirect_drives = Switch::new();
        redirect_drives.set_halign(gtk4::Align::Start);
        redirect_drives.set_active(crate::models::profile::RdpOptions::default().redirect_drives);
        redirect_drives.set_tooltip_text(Some(
            "Показать домашний каталог РЕД ОС в «Проводнике» удалённого \
             Windows как диск «Remotix Home». Включено по умолчанию; \
             отключите, если удалённый сервер не должен видеть локальные файлы. \
             Требует поддержки RDPDR на сервере.",
        ));
        let redirect_printers = Switch::new();
        redirect_printers.set_halign(gtk4::Align::Start);
        redirect_printers.set_active(false);
        redirect_printers.set_tooltip_text(Some(
            "Виртуальный принтер Remotix: задания печати из удалённого сеанса \
             отправляются на локальный принтер CUPS через lp или lpr. \
             Очередь можно выбрать переменной REMOTIX_PRINTER; иначе \
             используется принтер CUPS по умолчанию. Если CUPS недоступен \
             или отправить задание не удалось, файл PostScript (.ps) \
             остаётся в локальном каталоге печати.",
        ));

        // Значения по умолчанию берём из настроек приложения.
        let settings = crate::settings::Settings::new(state.db.clone());
        let default_resolution = settings.rdp_resolution();
        let nla_default = settings.rdp_nla();

        if let Some(p) = existing.as_ref() {
            name.set_text(&p.name);
            protocol.set_selected(match p.protocol {
                Protocol::Ssh => 0,
                Protocol::Rdp => 1,
                Protocol::Vnc => 2,
            });
            host.set_text(&p.host);
            port.set_value(f64::from(p.port));
            if let Some(u) = p.username.as_ref() {
                user.set_text(u);
            }
            if let Some(pw) = p.password.as_ref() {
                password.set_text(pw.expose_secret());
            }
            if let Some(mac_address) = p.mac_address.as_ref() {
                mac.set_text(mac_address);
            }
            if let Some(k) = p.ssh_key_path.as_ref() {
                key_path.set_text(k);
            }
            su_to_root.set_active(p.ssh_options.su_to_root);
            keepalive.set_value(f64::from(p.ssh_options.keepalive_interval));
            auto_reconnect.set_active(p.ssh_options.auto_reconnect);
            forwards
                .buffer()
                .set_text(&crate::models::SshForward::render(&p.ssh_options.forwards));
            if let Some(rp) = p.root_password.as_ref() {
                root_password.set_text(rp.expose_secret());
            }
            if !p.rdp_options.domain.is_empty() {
                domain.set_text(&p.rdp_options.domain);
            }
            let idx = if p.rdp_options.fullscreen {
                6
            } else {
                match (p.rdp_options.width, p.rdp_options.height) {
                    (1280, 800) => 1,
                    (1280, 1024) => 2,
                    (1440, 900) => 3,
                    (1600, 900) => 4,
                    (1920, 1080) => 5,
                    _ => 0,
                }
            };
            resolution.set_selected(idx);
            legacy_rdp.set_active(p.rdp_options.allow_legacy_security);
            ignore_certificate.set_active(p.rdp_options.ignore_certificate);
            redirect_drives.set_active(p.rdp_options.redirect_drives);
            redirect_printers.set_active(p.rdp_options.redirect_printers);
            if let Some(current) = p.bastion_profile_id {
                if let Some(pos) = bastion_ids.iter().position(|id| *id == current) {
                    bastion.set_selected(pos as u32 + 1);
                }
            }
        } else {
            port.set_value(f64::from(Protocol::Ssh.default_port()));
            // Разрешение экрана по умолчанию — из настроек приложения.
            let idx = match default_resolution.as_str() {
                "1280x800" => 1,
                "1280x1024" => 2,
                "1440x900" => 3,
                "1600x900" => 4,
                "1920x1080" => 5,
                "fullscreen" => 6,
                _ => 0,
            };
            resolution.set_selected(idx);
        }

        // ---------------- Сетка полей ----------------
        let grid = Grid::new();
        grid.set_row_spacing(8);
        grid.set_column_spacing(12);
        for m in ["margin-top", "margin-bottom", "margin-start", "margin-end"] {
            grid.set_property(m, 16);
        }

        // Основные поля.
        add_field(&grid, 0, "Название:", &name);
        add_field(&grid, 1, "Протокол:", &protocol);
        add_field(&grid, 2, "Адрес:", &host);
        add_field(&grid, 3, "Порт:", &port);
        add_field(&grid, 4, "Пользователь:", &user);
        add_field(&grid, 5, "Пароль:", &password_row);
        add_field(&grid, 6, "MAC для Wake-on-LAN:", &mac);

        // Дополнительные параметры — отдельным блоком, чтобы их было видно.
        let extra_title = Label::new(Some("Дополнительно"));
        extra_title.add_css_class("remotix-section-title");
        extra_title.set_xalign(0.0);

        let extra_grid = Grid::new();
        extra_grid.set_row_spacing(8);
        extra_grid.set_column_spacing(12);
        for m in ["margin-start", "margin-end"] {
            extra_grid.set_property(m, 16);
        }

        // Подписи полей, относящихся к конкретному протоколу: их нужно
        // скрывать вместе с самими полями.
        let cap_key = add_field(&extra_grid, 0, "Ключ SSH:", &key_path);
        let cap_su = add_field(&extra_grid, 1, "Вход под root через su -:", &su_to_root);
        let cap_root_pw = add_field(&extra_grid, 2, "Пароль root:", &root_password_row);
        let cap_domain = add_field(&extra_grid, 3, "Домен (RDP):", &domain);
        let cap_res = add_field(&extra_grid, 4, "Разрешение экрана (RDP):", &resolution);
        let cap_legacy = add_field(
            &extra_grid,
            5,
            "Разрешить незащищённый RDP (RC4):",
            &legacy_rdp,
        );
        let cap_cert = add_field(
            &extra_grid,
            6,
            "Не проверять сертификат RDP (доверенный сервер):",
            &ignore_certificate,
        );
        let cap_drives = add_field(
            &extra_grid,
            7,
            "Переадресовать домашнюю папку:",
            &redirect_drives,
        );
        let cap_printers = add_field(
            &extra_grid,
            8,
            "Переадресовать принтер (PostScript):",
            &redirect_printers,
        );
        let cap_bastion = add_field(&extra_grid, 9, "Бастион (SSH):", &bastion);
        let cap_keepalive = add_field(&extra_grid, 10, "Keepalive (сек):", &keepalive);
        let cap_reconnect = add_field(&extra_grid, 11, "Авто-переподключение:", &auto_reconnect);
        let cap_forwards = add_field(&extra_grid, 12, "Переадресация портов:", &forwards_scroll);

        name.set_hexpand(true);
        host.set_hexpand(true);
        user.set_hexpand(true);
        password.set_hexpand(true);
        mac.set_hexpand(true);
        key_path.set_hexpand(true);
        root_password.set_hexpand(true);
        domain.set_hexpand(true);
        port.set_hexpand(true);

        // ---------------- Шапка и подвал ----------------
        let icon = Image::from_icon_name("preferences-system-remote-symbolic");
        let heading = Label::new(Some(match profile_id {
            Some(_) => "Свойства подключения",
            None => "Новое подключение",
        }));
        heading.add_css_class("remotix-dialog-header");

        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        header.append(&icon);
        header.append(&heading);

        let status = Label::new(None);
        status.set_wrap(true);
        status.set_xalign(0.0);
        status.set_hexpand(true);

        let save = Button::with_label("Сохранить");
        save.add_css_class("suggested-action");
        let cancel = Button::with_label("Отмена");
        let remove = Button::with_label("Удалить профиль");
        remove.add_css_class("destructive-action");
        remove.set_visible(profile_id.is_some());
        let check = Button::with_label("Проверить подключение");
        check.set_tooltip_text(Some("Проверить доступность узла по TCP"));

        let footer = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        footer.append(&remove);
        footer.append(&check);
        footer.append(&status);
        footer.append(&cancel);
        footer.append(&save);

        let ui = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        ui.append(&header);
        ui.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        ui.append(&grid);
        ui.append(&extra_title);
        ui.append(&extra_grid);
        ui.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));
        ui.append(&footer);
        window.set_child(Some(&ui));

        // Показываем только поля выбранного протокола.
        let update_visibility: Rc<dyn Fn(u32)> = {
            let key_path = key_path.clone();
            let su_to_root = su_to_root.clone();
            let root_password = root_password.clone();
            let domain = domain.clone();
            let resolution = resolution.clone();
            let legacy_rdp = legacy_rdp.clone();
            let ignore_certificate = ignore_certificate.clone();
            let redirect_drives = redirect_drives.clone();
            let redirect_printers = redirect_printers.clone();
            let bastion = bastion.clone();
            let keepalive = keepalive.clone();
            let auto_reconnect = auto_reconnect.clone();
            let forwards_scroll = forwards_scroll.clone();
            let cap_key = cap_key.clone();
            let cap_su = cap_su.clone();
            let cap_root_pw = cap_root_pw.clone();
            let cap_domain = cap_domain.clone();
            let cap_res = cap_res.clone();
            let cap_legacy = cap_legacy.clone();
            let cap_cert = cap_cert.clone();
            let cap_drives = cap_drives.clone();
            let cap_printers = cap_printers.clone();
            let cap_bastion = cap_bastion.clone();
            let cap_keepalive = cap_keepalive.clone();
            let cap_reconnect = cap_reconnect.clone();
            let cap_forwards = cap_forwards.clone();
            Rc::new(move |protocol_index: u32| {
                let is_ssh = protocol_index == 0;
                let is_rdp = protocol_index == 1;
                key_path.set_visible(is_ssh);
                cap_key.set_visible(is_ssh);
                su_to_root.set_visible(is_ssh);
                cap_su.set_visible(is_ssh);
                let root_pw_visible = is_ssh && su_to_root.is_active();
                root_password.set_visible(root_pw_visible);
                cap_root_pw.set_visible(root_pw_visible);
                domain.set_visible(is_rdp);
                cap_domain.set_visible(is_rdp);
                resolution.set_visible(is_rdp);
                cap_res.set_visible(is_rdp);
                legacy_rdp.set_visible(is_rdp);
                cap_legacy.set_visible(is_rdp);
                ignore_certificate.set_visible(is_rdp);
                cap_cert.set_visible(is_rdp);
                redirect_drives.set_visible(is_rdp);
                cap_drives.set_visible(is_rdp);
                redirect_printers.set_visible(is_rdp);
                cap_printers.set_visible(is_rdp);
                bastion.set_visible(is_ssh);
                cap_bastion.set_visible(is_ssh);
                keepalive.set_visible(is_ssh);
                cap_keepalive.set_visible(is_ssh);
                auto_reconnect.set_visible(is_ssh);
                cap_reconnect.set_visible(is_ssh);
                forwards_scroll.set_visible(is_ssh);
                cap_forwards.set_visible(is_ssh);
            })
        };

        {
            // Начальное состояние видимости.
            update_visibility(protocol.selected());

            let on_protocol = update_visibility.clone();
            let port = port.clone();
            protocol.connect_selected_notify(move |protocol| {
                let index = protocol.selected();
                on_protocol(index);
                // Порт подставляем только при смене протокола пользователем:
                // у существующего профиля порт трогать нельзя.
                port.set_value(f64::from(match index {
                    1 => Protocol::Rdp.default_port(),
                    2 => Protocol::Vnc.default_port(),
                    _ => Protocol::Ssh.default_port(),
                }));
            });

            let su_to_root = su_to_root.clone();
            let root_password = root_password.clone();
            su_to_root.connect_active_notify(move |switch| {
                root_password.set_visible(switch.is_active());
            });
        }
        // Сохранение профиля.
        {
            let window = window.clone();
            let status = status.clone();
            let name = name.clone();
            let protocol = protocol.clone();
            let host = host.clone();
            let port = port.clone();
            let user = user.clone();
            let password = password.clone();
            let mac = mac.clone();
            let key_path = key_path.clone();
            let su_to_root = su_to_root.clone();
            let root_password = root_password.clone();
            let domain = domain.clone();
            let resolution = resolution.clone();
            let legacy_rdp = legacy_rdp.clone();
            let ignore_certificate = ignore_certificate.clone();
            let redirect_drives = redirect_drives.clone();
            let redirect_printers = redirect_printers.clone();
            let bastion = bastion.clone();
            let bastion_ids = bastion_ids.clone();
            let keepalive = keepalive.clone();
            let auto_reconnect = auto_reconnect.clone();
            let forwards = forwards.clone();
            // Опции, которые редактор не показывает (connect_command,
            // use_agent, su-параметры, задержки reconnect), сохраняются
            // как есть — иначе правка профиля затёрла бы импорт.
            let base_options = existing
                .as_ref()
                .map(|p| p.ssh_options.clone())
                .unwrap_or_default();
            let base_rdp_options = existing
                .as_ref()
                .map(|p| p.rdp_options.clone())
                .unwrap_or_default();
            let db = state.db.clone();
            let on_saved = Rc::new(on_saved);

            save.connect_clicked(move |_| {
                let host = host.text().trim().to_string();
                if host.is_empty() {
                    status.set_text("Укажите адрес узла");
                    return;
                }

                let protocol = match protocol.selected() {
                    0 => Protocol::Ssh,
                    1 => Protocol::Rdp,
                    _ => Protocol::Vnc,
                };
                let bastion_profile_id = if protocol == Protocol::Ssh {
                    match bastion.selected() {
                        0 => None,
                        n => bastion_ids.get((n - 1) as usize).copied(),
                    }
                } else {
                    None
                };
                let fullscreen = resolution.selected() == 6;
                // В полноэкранном режиме размер запрашивается у сервера по
                // текущему монитору при подключении. 0 — явный признак
                // «подставить размер монитора», а не жёсткие 1024×768.
                let (width, height) = if fullscreen {
                    (0, 0)
                } else {
                    match resolution.selected() {
                        1 => (1280, 800),
                        2 => (1280, 1024),
                        3 => (1440, 900),
                        4 => (1600, 900),
                        5 => (1920, 1080),
                        _ => (1024, 768),
                    }
                };

                let mac_text = mac.text().trim().to_string();
                let mac_address = if mac_text.is_empty() {
                    None
                } else {
                    match crate::wol::normalize_mac(&mac_text) {
                        Ok(value) => Some(value),
                        Err(e) => {
                            status.set_text(&format!("MAC-адрес: {e}"));
                            return;
                        }
                    }
                };

                let password_secret = Some(SecretString::from(password.text().to_string()))
                    .filter(|s| !s.expose_secret().is_empty());
                let root_password_secret =
                    Some(SecretString::from(root_password.text().to_string()))
                        .filter(|s| !s.expose_secret().is_empty());
                let mut profile = NewProfile {
                    name: name.text().trim().to_string(),
                    protocol: Some(protocol),
                    host: host.clone(),
                    port: port.value() as u16,
                    username: Some(user.text().trim().to_string()).filter(|s| !s.is_empty()),
                    password: password_secret,
                    ssh_key_path: Some(key_path.text().trim().to_string())
                        .filter(|s| !s.is_empty()),
                    root_password: root_password_secret,
                    mac_address,
                    ..Default::default()
                };
                if profile.name.is_empty() {
                    profile.name = profile.host.clone();
                }

                let mut options = base_options.clone();
                options.su_to_root = su_to_root.is_active();
                options.keepalive_interval = keepalive.value() as u32;
                options.auto_reconnect = auto_reconnect.is_active();
                // Правила переадресации редактируются текстом: одна строка —
                // одно правило. Ошибка в строке останавливает сохранение.
                let mut parsed_forwards = Vec::new();
                let buffer = forwards.buffer();
                let all = buffer.text(&buffer.start_iter(), &buffer.end_iter(), true);
                for (index, line) in all.lines().enumerate() {
                    match crate::models::SshForward::parse_line(line) {
                        Ok(Some(rule)) => parsed_forwards.push(rule),
                        Ok(None) => {}
                        Err(e) => {
                            status.set_text(&format!("Переадресация, строка {}: {e}", index + 1));
                            return;
                        }
                    }
                }
                options.forwards = parsed_forwards;
                profile.ssh_options = options;
                profile.bastion_profile_id = bastion_profile_id;

                // Берём существующие RDP-опции, чтобы не потерять настройки,
                // которых нет в редакторе (буфер обмена и т.п.).
                let mut rdp = base_rdp_options.clone();
                rdp.width = width;
                rdp.height = height;
                rdp.fullscreen = fullscreen;
                rdp.domain = domain.text().trim().to_string();
                rdp.nla = nla_default;
                rdp.allow_legacy_security = legacy_rdp.is_active();
                rdp.ignore_certificate = ignore_certificate.is_active();
                rdp.redirect_drives = redirect_drives.is_active();
                rdp.redirect_printers = redirect_printers.is_active();
                profile.rdp_options = rdp;

                let result = match profile_id {
                    Some(id) => db.update_profile(&key, id, &profile),
                    None => db.add_profile(&key, &profile).map(|_| ()),
                };

                match result {
                    Ok(()) => {
                        on_saved();
                        window.close();
                    }
                    Err(e) => status.set_text(&e),
                }
            });
        }

        {
            let window = window.clone();
            cancel.connect_clicked(move |_| window.close());
        }

        // Проверка доступности узла: TCP-проба с тайм-аутом 3 с.
        {
            let check = check.clone();
            let host = host.clone();
            let port = port.clone();
            let status = status.clone();
            check.connect_clicked(move |_| {
                let host_text = host.text().trim().to_string();
                if host_text.is_empty() {
                    status.set_text("Укажите адрес узла");
                    return;
                }
                let port_num = port.value() as u16;
                let addr = crate::host_check::endpoint(&host_text, port_num);
                status.set_text(&format!("Проверяем {addr} (тайм-аут 3 с)…"));

                let (tx, rx) = std::sync::mpsc::channel::<String>();
                std::thread::spawn(move || {
                    let result = match crate::host_check::probe(&host_text, port_num) {
                        Ok(()) => format!("Узел {addr} доступен"),
                        Err(e) => format!("Не удалось подключиться к {addr}: {e}"),
                    };
                    let _ = tx.send(result);
                });

                let status = status.clone();
                glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                    match rx.try_recv() {
                        Ok(text) => {
                            status.set_text(&text);
                            glib::ControlFlow::Break
                        }
                        Err(_) => glib::ControlFlow::Continue,
                    }
                });
            });
        }

        // Удаление профиля — с подтверждением.
        {
            let remove = remove.clone();
            let window = window.clone();
            let db = state.db.clone();
            let on_deleted = Rc::new(on_deleted);
            remove.connect_clicked(move |_| {
                let Some(id) = profile_id else { return };
                let db = db.clone();

                let confirm = gtk4::MessageDialog::builder()
                    .transient_for(&window)
                    .modal(true)
                    .message_type(gtk4::MessageType::Warning)
                    .buttons(gtk4::ButtonsType::None)
                    .text("Удалить профиль?")
                    .secondary_text("Профиль и его настройки будут удалены безвозвратно.")
                    .build();
                confirm.add_button("Удалить", gtk4::ResponseType::Accept);
                confirm.add_button("Отмена", gtk4::ResponseType::Cancel);

                let on_deleted = on_deleted.clone();
                let window = window.clone();
                confirm.connect_response(move |dialog, response| {
                    if response == gtk4::ResponseType::Accept {
                        let db = db.clone();
                        match db.delete_profile(id) {
                            Ok(n) if n > 0 => {
                                on_deleted();
                                window.close();
                            }
                            _ => {}
                        }
                    }
                    dialog.destroy();
                });

                confirm.present();
            });
        }

        // Отслеживаем уничтожение окна, чтобы убирать закрытые редакторы.
        let alive = Rc::new(Cell::new(true));
        {
            let alive = alive.clone();
            window.connect_destroy(move |_| alive.set(false));
        }

        // Ctrl+S — сохранить профиль.
        {
            let window = window.clone();
            let save = save.clone();
            let controller = gtk4::EventControllerKey::new();
            controller.connect_key_pressed(move |_, key, _, state| {
                let ctrl = state.contains(gtk4::gdk::ModifierType::CONTROL_MASK);
                if ctrl && key.name().as_deref() == Some("s") {
                    save.emit_clicked();
                    return glib::Propagation::Stop;
                }
                glib::Propagation::Proceed
            });
            window.add_controller(controller);
        }

        let editor = Self { window, alive };
        OPEN_EDITORS.with(|editors| {
            let mut editors = editors.borrow_mut();
            editors.retain(|e| e.alive.get());
            editors.push(editor.clone());
        });

        editor
    }

    /// Показывает диалог поверх родительского окна.
    pub fn present_transient_for(&self, parent: Option<&Window>) {
        self.window.set_transient_for(parent);
        self.window.present();
    }
}

/// Добавляет на сетку подпись и поле ввода.
fn add_field(grid: &Grid, row: i32, caption: &str, widget: &impl IsA<gtk4::Widget>) -> Label {
    let label = Label::new(Some(caption));
    label.set_xalign(0.0);
    label.add_css_class("remotix-field-caption");
    grid.attach(&label, 0, row, 1, 1);
    grid.attach(widget, 1, row, 1, 1);
    label
}

/// Поле пароля с кнопкой генерации: 20 символов, все классы, `OsRng`.
fn password_with_generator(entry: &PasswordEntry) -> gtk4::Box {
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
    row.set_hexpand(true);
    row.append(entry);

    let generate = Button::with_label("Сгенерировать");
    generate.set_tooltip_text(Some(
        "Сгенерировать пароль из 20 символов: строчные и заглавные буквы, \
         цифры и символы. Источник случайности — ОС.",
    ));
    let target = entry.clone();
    generate.connect_clicked(move |_| {
        target.set_text(&crate::password::generate(crate::password::DEFAULT_LENGTH));
    });
    row.append(&generate);
    row
}
