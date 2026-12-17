//! Просмотрщик удалённого рабочего стола (RDP).
//!
//! Сессия работает в отдельном потоке: там крутится цикл IronRDP, который
//! декодирует кадры сервера и принимает клавиатуру/мышь. В поток GTK кадры
//! приходят готовыми пикселями (RGBA32) и выводятся через `GdkMemoryTexture`.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use gtk4::prelude::*;
use gtk4::{
    cairo, gdk, gio, glib, pango, Box as GtkBox, Button, DrawingArea, Label, Overlay, Spinner,
};

use crate::models::Profile;
use crate::protocols::rdp::{
    ClipboardConfig, MouseEvent, RdpConnection, RdpKey, MOUSE_LEFT, MOUSE_MIDDLE, MOUSE_RIGHT,
};
use crate::protocols::Connection;
use crate::ui::SessionState;

/// События от потока RDP в интерфейс.
enum ToUi {
    /// Готовый кадр удалённого рабочего стола (RGBA32, построчно).
    Frame {
        width: u32,
        height: u32,
        pixels: Vec<u8>,
    },
    /// Текст из удалённого буфера обмена (содержимое не логируется).
    ClipboardText(String),
    /// Снимок качества соединения для индикатора.
    Quality {
        summary: String,
        tooltip: String,
        /// CSS-класс: good / warn / bad.
        class: &'static str,
    },
    /// Изменилось состояние сессии.
    State(SessionState),
}

/// События от интерфейса в поток RDP.
enum ToRdp {
    Key {
        key: RdpKey,
        pressed: bool,
    },
    Mouse {
        x: u32,
        y: u32,
        /// Маска кнопок в порядке RDP (см. `protocols::rdp::MOUSE_*`).
        buttons: u8,
        event: MouseEvent,
    },
    Wheel {
        x: u32,
        y: u32,
        delta: i32,
    },
    /// Синтетическая последовательность `Ctrl+Alt+Del`.
    CtrlAltDel,
    /// Запросить у сервера полную перерисовку экрана.
    Refresh,
    /// Локальный текст, который нужно объявить удалённой стороне.
    ClipboardText(String),
}

/// Полноэкранное окно только для удалённого рабочего стола.
///
/// Нельзя переводить в полный экран главное окно Remotix: вместе с RDP
/// исчезают вкладки, боковая панель и меню. Просмотрщик переносится в
/// отдельное окно, а после выхода возвращается на свою вкладку. Вкладка
/// при этом остаётся на месте — меняется только родитель Overlay.
#[derive(Clone)]
struct FullscreenView {
    root: glib::WeakRef<GtkBox>,
    overlay: glib::WeakRef<Overlay>,
    area: glib::WeakRef<DrawingArea>,
    window: Rc<RefCell<Option<glib::WeakRef<gtk4::Window>>>>,
}

thread_local! {
    /// Сильные ссылки на временные полноэкранные окна. Держать их в
    /// `FullscreenView` нельзя: обработчики кнопок/клавиш создали бы цикл
    /// «виджет → окно → виджет», и вкладка не освобождалась бы после закрытия.
    static FULLSCREEN_WINDOWS: RefCell<Vec<gtk4::Window>> = const { RefCell::new(Vec::new()) };
}

impl FullscreenView {
    fn new(root: &GtkBox, overlay: &Overlay, area: &DrawingArea) -> Self {
        let view = Self {
            root: root.downgrade(),
            overlay: overlay.downgrade(),
            area: area.downgrade(),
            window: Rc::new(RefCell::new(None)),
        };

        // Если вкладку закрыли в полноэкранном режиме, корень уничтожается,
        // а Overlay живёт в отдельном окне. Закрываем и его, чтобы не
        // оставить «сиротское» окно с остановленной RDP-сессией.
        {
            let window = view.window.clone();
            root.connect_destroy(move |_| {
                if let Some(weak) = window.borrow_mut().take() {
                    if let Some(window) = weak.upgrade() {
                        remove_fullscreen_window(&window);
                        window.destroy();
                    }
                }
            });
        }

        view
    }

    fn current_window(&self) -> Option<gtk4::Window> {
        let mut slot = self.window.borrow_mut();
        let window = slot.as_ref().and_then(|weak| weak.upgrade());
        if window.is_none() {
            *slot = None;
        }
        window
    }

    /// Переключает полноэкранное окно удалённой сессии.
    fn toggle(&self) {
        if self.current_window().is_some() {
            self.leave();
        } else {
            self.enter();
        }
    }

    fn enter(&self) {
        if self.current_window().is_some() {
            return;
        }
        let (Some(root), Some(overlay), Some(area)) = (
            self.root.upgrade(),
            self.overlay.upgrade(),
            self.area.upgrade(),
        ) else {
            return;
        };

        let window = gtk4::Window::new();
        window.set_title(Some("Remotix — удалённый рабочий стол"));
        window.add_css_class("remotix-remote-window");
        if let Some(parent) = root.root().and_then(|w| w.downcast::<gtk4::Window>().ok()) {
            window.set_transient_for(Some(&parent));
            window.set_application(parent.application().as_ref());
        }
        FULLSCREEN_WINDOWS.with(|windows| windows.borrow_mut().push(window.clone()));

        // Закрытие окна (Alt+F4, менеджер окон) не должно уничтожать
        // просмотрщик и RDP-сессию: сначала возвращаем экран на вкладку.
        {
            let view = self.clone();
            window.connect_close_request(move |_| {
                view.leave();
                glib::Propagation::Stop
            });
        }

        overlay.unparent();
        window.set_child(Some(&overlay));
        *self.window.borrow_mut() = Some(window.downgrade());
        window.present();
        window.fullscreen();

        glib::idle_add_local_once(move || {
            area.grab_focus();
        });
    }

    fn leave(&self) {
        let Some(window) = self.current_window() else {
            return;
        };
        *self.window.borrow_mut() = None;
        let (Some(root), Some(overlay), Some(area)) = (
            self.root.upgrade(),
            self.overlay.upgrade(),
            self.area.upgrade(),
        ) else {
            remove_fullscreen_window(&window);
            window.destroy();
            return;
        };

        // Отцепляем Overlay до destroy(), иначе вместе с временным окном
        // уничтожится DrawingArea и поток RDP остановится.
        window.set_child(None::<&gtk4::Widget>);
        if overlay.parent().is_none() {
            root.append(&overlay);
        }
        if window.is_fullscreen() {
            window.unfullscreen();
        }
        remove_fullscreen_window(&window);
        window.destroy();

        if let Some(main) = root.root().and_then(|w| w.downcast::<gtk4::Window>().ok()) {
            main.present();
        }

        glib::idle_add_local_once(move || {
            area.grab_focus();
        });
    }
}

/// Убирает окно из реестра, не давая ему пережить закрытие вкладки.
fn remove_fullscreen_window(window: &gtk4::Window) {
    FULLSCREEN_WINDOWS.with(|windows| {
        windows.borrow_mut().retain(|candidate| candidate != window);
    });
}

/// Вкладка с просмотрщиком удалённого рабочего стола.
pub struct RdpViewer {
    root: GtkBox,
}

impl RdpViewer {
    /// Создаёт просмотрщик и запускает подключение в фоновом потоке.
    pub fn new(
        mut profile: Profile,
        on_state: Rc<dyn Fn(SessionState)>,
        on_trust_certificate: Rc<dyn Fn(Profile)>,
    ) -> Self {
        let root = GtkBox::new(gtk4::Orientation::Vertical, 0);

        // Экран рисуется в DrawingArea: у него нулевой минимальный размер,
        // поэтому окно приложения не «раздувается» до ширины удалённого
        // рабочего стола (и его можно сузить мышью). Картинка масштабируется
        // под размер окна с сохранением пропорций.
        let area = DrawingArea::new();
        area.set_hexpand(true);
        area.set_vexpand(true);
        area.add_css_class("remotix-remote-screen");

        // «Полный экран» в профиле означает не только безрамочное окно, но и
        // удалённый рабочий стол размером с текущий монитор. Иначе картинка
        // 1024×768 растягивается на весь экран и выглядит размытой.
        if profile.rdp_options.fullscreen {
            if let Some((width, height)) = primary_monitor_size(&area) {
                profile.rdp_options.width = width;
                profile.rdp_options.height = height;
                crate::logging::rdp_info(&format!(
                    "RDP: полноэкранный режим, запрашиваем рабочий стол {width}×{height}"
                ));
            }
        }

        // Размер удалённого экрана (нужен для пересчёта координат мыши).
        let remote_size = Rc::new(Cell::new((0u32, 0u32)));

        // Режим масштаба удалённого экрана: вписать / 1:1 / растянуть.
        let scale_mode = Rc::new(Cell::new(crate::rdp_screen::ScaleMode::default()));

        // Последний полученный кадр.
        let frame: Rc<RefCell<Option<cairo::ImageSurface>>> = Rc::new(RefCell::new(None));

        let spinner = Spinner::new();
        spinner.add_css_class("remotix-rdp-spinner");
        spinner.set_spinning(true);
        // Дочерние виджеты GtkOverlay по умолчанию растягиваются на всю
        // площадь и перехватывают указатель. Спиннер и подсказка — только
        // индикаторы: они не должны становиться целью событий мыши, иначе
        // DrawingArea под ними никогда не получит клик.
        spinner.set_halign(gtk4::Align::Center);
        spinner.set_valign(gtk4::Align::Center);
        spinner.set_can_target(false);

        let hint = Label::new(Some("Подключение к удалённому рабочему столу…"));
        hint.add_css_class("remotix-rdp-hint");
        // Текст ошибки бывает длинным: переносим его по словам, чтобы он не
        // растягивал окно приложения.
        hint.set_wrap(true);
        hint.set_max_width_chars(60);
        hint.set_justify(gtk4::Justification::Center);
        hint.set_halign(gtk4::Align::Center);
        hint.set_valign(gtk4::Align::Center);
        hint.set_can_target(false);

        // Ошибку самоподписанного сертификата нельзя исправлять молча:
        // показываем отдельную кнопку. Пользователь сам решает доверять
        // серверу, после чего профиль явно помечается `ignore_certificate`.
        let cert_btn = Button::with_label("Доверять серверу и переподключиться");
        cert_btn.add_css_class("suggested-action");
        cert_btn.set_halign(gtk4::Align::Center);
        cert_btn.set_visible(false);
        cert_btn.set_tooltip_text(Some(
            "Разрешить подключение к этому RDP-серверу без проверки TLS-сертификата. \
             Настройка сохраняется в профиле; для доверенного сервера в доверенной сети.",
        ));
        let hint_box = GtkBox::new(gtk4::Orientation::Vertical, 10);
        hint_box.set_halign(gtk4::Align::Center);
        hint_box.set_valign(gtk4::Align::Center);
        hint_box.append(&hint);
        hint_box.append(&cert_btn);
        let profile_for_trust = profile.clone();
        {
            let on_trust = on_trust_certificate.clone();
            let profile_for_trust = profile_for_trust.clone();
            let button = cert_btn.clone();
            cert_btn.connect_clicked(move |_| {
                button.set_sensitive(false);
                let mut trusted = profile_for_trust.clone();
                trusted.rdp_options.ignore_certificate = true;
                crate::logging::rdp_info(
                    "RDP: пользователь явно разрешил доверять TLS-сертификату сервера",
                );
                let on_trust = on_trust.clone();
                // Не уничтожаем текущую вкладку из обработчика её же кнопки:
                // даём GTK завершить сигнал и только затем переоткрываем сессию.
                glib::idle_add_local_once(move || on_trust(trusted));
            });
        }

        let (tx_ui, rx_ui) = mpsc::channel::<ToUi>();
        let (tx_rdp, rx_rdp) = mpsc::channel::<ToRdp>();
        // Закрытие вкладки должно останавливать поток RDP, даже если
        // обработчики буфера обмена ещё держат отправитель канала.
        let cancelled = Arc::new(AtomicBool::new(false));

        // Буфер обмена: слушаем локальные изменения и отправляем текст в
        // поток RDP. Начальное содержимое читаем при появлении вкладки —
        // оно будет объявлено после Monitor Ready канала CLIPRDR.
        let clipboard_cfg = ClipboardConfig::from_profile(&profile);
        let last_remote_text: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let clipboard_active = Rc::new(Cell::new(false));
        let clipboard = if clipboard_cfg.enabled {
            Some(area.display().clipboard())
        } else {
            None
        };
        if clipboard_cfg.to_remote {
            if let Some(clipboard) = clipboard.clone() {
                let tx = tx_rdp.clone();
                let last_remote = last_remote_text.clone();
                let active = clipboard_active.clone();
                let handler_id =
                    Rc::new(RefCell::new(Some(clipboard.connect_changed(move |clip| {
                        if !active.get() {
                            return;
                        }
                        send_clipboard_text(clip, &tx, &last_remote);
                    }))));
                // GDK-буфер обмена общий для приложения: без явного
                // отключения обработчик переживёт закрытие вкладки и будет
                // держать канал RDP открытым.
                let clipboard_for_destroy = clipboard.clone();
                area.connect_destroy(move |_| {
                    if let Some(id) = handler_id.borrow_mut().take() {
                        clipboard_for_destroy.disconnect(id);
                    }
                });

                // Локальный буфер отправляем только когда вкладка видима:
                // иначе несколько RDP-сессий начнут пересылать изменения
                // друг другу и зациклят буфер между вкладками.
                {
                    let tx = tx_rdp.clone();
                    let last_remote = last_remote_text.clone();
                    let active = clipboard_active.clone();
                    let clipboard = clipboard.clone();
                    area.connect_map(move |_| {
                        active.set(true);
                        send_clipboard_text(&clipboard, &tx, &last_remote);
                    });
                }
                {
                    let active = clipboard_active.clone();
                    area.connect_unmap(move |_| active.set(false));
                }
            }
        }
        {
            let cancelled = cancelled.clone();
            area.connect_destroy(move |_| cancelled.store(true, Ordering::Relaxed));
        }

        // Панель управления сессией.
        let cad = Button::with_label("Ctrl+Alt+Del");
        cad.set_tooltip_text(Some("Отправить в удалённую сессию Ctrl+Alt+Del"));

        let quality = Label::new(Some("Подключение…"));
        quality.add_css_class("remotix-rdp-quality");
        quality.add_css_class("remotix-rdp-quality-warn");
        quality.set_tooltip_text(Some(
            "Качество RDP: протокол безопасности, отклик на ввод, кадры/с и ошибки декодирования",
        ));
        quality.set_ellipsize(pango::EllipsizeMode::End);
        quality.set_max_width_chars(56);

        let log_btn = Button::with_label("Лог");
        log_btn.set_tooltip_text(Some(
            "Открыть диагностический журнал RDP (без паролей и содержимого буфера)",
        ));
        {
            let hint = hint.clone();
            log_btn.connect_clicked(move |_| match crate::logging::ensure_rdp_log_file() {
                Ok(path) => {
                    crate::logging::rdp_info("диагностический журнал RDP открыт из просмотрщика");
                    let uri = gio::File::for_path(&path).uri();
                    if let Err(e) =
                        gio::AppInfo::launch_default_for_uri(&uri, None::<&gio::AppLaunchContext>)
                    {
                        crate::logging::rdp_warn(&format!("не удалось открыть журнал RDP: {e}"));
                        hint.set_text(&format!(
                            "Не удалось открыть журнал RDP: {e}\n{}",
                            path.display()
                        ));
                        hint.set_visible(true);
                    }
                }
                Err(e) => {
                    crate::logging::rdp_warn(&format!("не удалось создать журнал RDP: {e}"));
                    hint.set_text(&format!("Не удалось создать журнал RDP: {e}"));
                    hint.set_visible(true);
                }
            });
        }

        let panel = GtkBox::new(gtk4::Orientation::Horizontal, 8);
        panel.set_halign(gtk4::Align::End);
        panel.set_valign(gtk4::Align::Start);
        panel.set_margin_top(10);
        panel.set_margin_end(10);
        // Полупрозрачная «пилюля» поверх удалённого экрана: кнопки видны
        // и на светлом, и на тёмном рабочем столе.
        panel.add_css_class("remotix-rdp-toolbar");
        let scale_btn = Button::with_label(scale_mode.get().label());
        scale_btn.set_tooltip_text(Some("Масштаб экрана: вписать / 1:1 / растянуть"));
        {
            let mode = scale_mode.clone();
            let area_sc = area.downgrade();
            let btn = scale_btn.clone();
            scale_btn.connect_clicked(move |_| {
                let next = mode.get().next();
                mode.set(next);
                btn.set_label(next.label());
                if let Some(area) = area_sc.upgrade() {
                    area.queue_draw();
                }
            });
        }

        let refresh_btn = Button::with_label("⟳");
        refresh_btn.set_tooltip_text(Some(
            "Перерисовать экран. Если после подключения виден только чёрный фон, \
             нажмите эту кнопку: сервер заново пришлёт содержимое рабочего стола.",
        ));
        {
            let tx = tx_rdp.clone();
            refresh_btn.connect_clicked(move |_| {
                let _ = tx.send(ToRdp::Refresh);
            });
        }

        let fs_btn = Button::with_label("⛶");
        fs_btn.set_tooltip_text(Some(
            "Полный экран: F11 или Ctrl+Alt+Enter. Повторное нажатие возвращает окно.",
        ));

        panel.append(&quality);
        panel.append(&scale_btn);
        panel.append(&refresh_btn);
        panel.append(&log_btn);
        panel.append(&fs_btn);
        panel.append(&cad);

        let overlay = Overlay::new();
        overlay.set_child(Some(&area));
        overlay.add_overlay(&spinner);
        overlay.add_overlay(&hint_box);
        overlay.add_overlay(&panel);
        root.append(&overlay);

        let fullscreen = FullscreenView::new(&root, &overlay, &area);
        {
            let fullscreen = fullscreen.clone();
            fs_btn.connect_clicked(move |_| fullscreen.toggle());
        }

        // F11 и Ctrl+Alt+Enter ловим на Overlay: фокус может быть на кнопке
        // панели, а не на DrawingArea. Overlay переносится в отдельное
        // полноэкранное окно вместе с контроллером, поэтому комбинация
        // работает и там, и на вкладке. Повторные press-события при
        // удержании клавиши не должны дёргать полноэкранный режим.
        let fs_combo_down = Rc::new(Cell::new(false));
        {
            let fullscreen = fullscreen.clone();
            let f11_down = Rc::new(Cell::new(false));
            let combo_down = fs_combo_down.clone();
            let controller = gtk4::EventControllerKey::new();
            controller.set_propagation_phase(gtk4::PropagationPhase::Capture);
            controller.connect_key_pressed({
                let f11_down = f11_down.clone();
                let combo_down = combo_down.clone();
                move |_, key, _, state| {
                    if key == gdk::Key::F11 {
                        if !f11_down.replace(true) {
                            fullscreen.toggle();
                        }
                        glib::Propagation::Stop
                    } else if is_fullscreen_combo(key, state) {
                        // Первый Return запускает переключение, последующие
                        // (автоповтор удерживаемой клавиши) игнорируются.
                        if !combo_down.replace(true) {
                            fullscreen.toggle();
                        }
                        glib::Propagation::Stop
                    } else {
                        glib::Propagation::Proceed
                    }
                }
            });
            controller.connect_key_released(move |_, key, _, _| {
                if key == gdk::Key::F11 {
                    f11_down.set(false);
                    return;
                }
                if is_enter_key(key) && combo_down.get() {
                    // Отпускание придёт и в DrawingArea. Не сбрасываем флаг
                    // сразу, иначе обработчик экрана отправит в RDP
                    // «отпускание Enter», которому не предшествовало нажатие.
                    let combo = combo_down.clone();
                    glib::timeout_add_local_once(Duration::from_millis(250), move || {
                        combo.set(false);
                    });
                }
            });
            overlay.add_controller(controller);
        }

        // Профиль «Полный экран» открывает окно без рамки сразу после
        // появления вкладки. Ждём map: до этого корневое окно ещё не готово
        // к переключению.
        if profile.rdp_options.fullscreen {
            let fullscreen = fullscreen.clone();
            let once = Rc::new(Cell::new(false));
            area.connect_map(move |_| {
                if !once.replace(true) {
                    glib::idle_add_local_once({
                        let fullscreen = fullscreen.clone();
                        move || fullscreen.toggle()
                    });
                }
            });
        }

        // ---------------- Отрисовка кадра ----------------
        {
            let frame = frame.clone();
            let remote_size = remote_size.clone();
            let mode = scale_mode.clone();
            area.set_draw_func(move |area, cr, _width, _height| {
                let surface = match frame.borrow().as_ref() {
                    Some(s) => s.clone(),
                    None => return,
                };
                let (rw, rh) = remote_size.get();
                if rw == 0 || rh == 0 {
                    return;
                }
                let w = area.width() as f64;
                let h = area.height() as f64;
                if w <= 0.0 || h <= 0.0 {
                    return;
                }
                // Геометрия зависит от выбранного режима масштаба.
                let g = crate::rdp_screen::geometry(rw, rh, w, h, mode.get());
                let _ = cr.save();
                cr.translate(g.off_x, g.off_y);
                cr.scale(g.scale_x, g.scale_y);
                let _ = cr.set_source_surface(&surface, 0.0, 0.0);
                let _ = cr.paint();
                let _ = cr.restore();
            });
        }

        {
            let tx = tx_rdp.clone();
            cad.connect_clicked(move |_| {
                let _ = tx.send(ToRdp::CtrlAltDel);
            });
        }

        // ---------------- Поток RDP ----------------
        {
            let tx_ui = tx_ui.clone();
            let cancelled = cancelled.clone();
            std::thread::spawn(move || {
                // Паника в фоновом потоке не должна оставлять вкладку в
                // вечном «подключении»: ловим её, пишем crash.log хуком и
                // показываем пользователю понятную ошибку.
                let panic_tx = tx_ui.clone();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    let mut conn = RdpConnection::new(profile);
                    if cancelled.load(Ordering::Relaxed) {
                        return;
                    }

                    if let Err(e) = conn.connect() {
                        let _ = tx_ui.send(ToUi::State(SessionState::Failed(e)));
                        return;
                    }
                    if cancelled.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = tx_ui.send(ToUi::State(SessionState::Connected));

                    // Неблокирующий сокет: иначе цикл просмотра не сможет
                    // обрабатывать клавиатуру и мышь, пока сервер молчит.
                    if let Err(e) = conn.set_nonblocking(true) {
                        let _ = tx_ui.send(ToUi::State(SessionState::Failed(e)));
                        return;
                    }

                    // Некоторые серверы после подключения не присылают первый
                    // кадр, пока их не попросят перерисовать рабочий стол.
                    // Запрос безопасен и для серверов без refresh-rect: они
                    // просто его игнорируют.
                    let _ = conn.request_full_refresh();
                    let mut last_frame_at = Instant::now();
                    let mut refresh_count = 0u32;

                    let mut frames_since: u32 = 0;
                    let mut bytes_mark: u64 = 0;
                    let mut errors_mark: u32 = 0;
                    let mut stats_at = Instant::now();
                    loop {
                        if cancelled.load(Ordering::Relaxed) {
                            return;
                        }

                        // Ввод от пользователя. Disconnected означает, что
                        // вкладку закрыли: поток RDP больше не нужен.
                        let mut handled_input = false;
                        loop {
                            match rx_rdp.try_recv() {
                                Ok(event) => {
                                    handled_input = true;
                                    match event {
                                        ToRdp::Key { key, pressed } => conn.send_key(key, pressed),
                                        ToRdp::Mouse {
                                            x,
                                            y,
                                            buttons,
                                            event,
                                        } => conn.send_mouse(x, y, buttons, event),
                                        ToRdp::Wheel { x, y, delta } => {
                                            conn.send_wheel(x, y, delta)
                                        }
                                        ToRdp::CtrlAltDel => conn.send_ctrl_alt_del(),
                                        ToRdp::Refresh => {
                                            if let Err(e) = conn.request_full_refresh() {
                                                crate::logging::rdp_warn(&format!(
                                                    "RDP: не удалось запросить перерисовку: {e}"
                                                ));
                                            } else {
                                                last_frame_at = Instant::now();
                                                refresh_count = 0;
                                            }
                                        }
                                        ToRdp::ClipboardText(text) => conn.set_clipboard(&text),
                                    }
                                }
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => return,
                            }
                        }

                        let processed_pdu: bool;
                        match conn.run() {
                            Ok(active) => {
                                processed_pdu = active;
                                if !active {
                                    if let Some(reason) = conn.close_reason() {
                                        crate::logging::rdp_info(&format!(
                                            "RDP-сессия завершена: {reason}"
                                        ));
                                        let _ = tx_ui.send(ToUi::State(SessionState::Closed));
                                        return;
                                    }
                                }
                                // Отправляем кадр только когда пиксели реально
                                // изменились: GraphicsUpdate серверной рамки, EGFX
                                // или перерисовка курсора при вводе мыши. Полное
                                // сравнение буфера и лишние копии убраны — именно
                                // они добавляли задержку на каждом кадре.
                                if conn.take_image_dirty() {
                                    if let Some((w, h)) = conn.image_size() {
                                        let pixels = conn.image_pixels();
                                        if !pixels.is_empty() {
                                            frames_since = frames_since.saturating_add(1);
                                            last_frame_at = Instant::now();
                                            refresh_count = 0;
                                            let _ = tx_ui.send(ToUi::Frame {
                                                width: u32::from(w),
                                                height: u32::from(h),
                                                pixels: pixels.to_vec(),
                                            });
                                        }
                                    }
                                }
                            }
                            Err(e) => {
                                crate::logging::rdp_error(&format!("RDP-сессия: {e}"));
                                let _ = tx_ui.send(ToUi::State(SessionState::Failed(e)));
                                return;
                            }
                        }

                        // Если новых кадров нет, повторяем запрос полной
                        // перерисовки. Считать «кадров нет» по пустому буферу
                        // нельзя: сервер может прислать один чёрный кадр и
                        // замолчать — именно так выглядит чёрный экран при
                        // «TLS 0 к/с». Поэтому ориентируемся на время
                        // последнего нового кадра, а не на его содержимое.
                        if last_frame_at.elapsed() >= Duration::from_secs(3) && refresh_count < 10 {
                            refresh_count = refresh_count.saturating_add(1);
                            last_frame_at = Instant::now();
                            if let Err(e) = conn.request_full_refresh() {
                                crate::logging::rdp_warn(&format!(
                                    "RDP: повторный запрос перерисовки не отправлен: {e}"
                                ));
                            }
                        }

                        // Текст, который сервер положил в удалённый буфер.
                        for text in conn.take_clipboard_text() {
                            let _ = tx_ui.send(ToUi::ClipboardText(text));
                        }

                        // Раз в секунду обновляем индикатор качества. Задержка —
                        // время от последнего ввода до ответа сервера, ошибки —
                        // ошибки декодирования кадров за последнюю секунду.
                        if stats_at.elapsed() >= Duration::from_secs(1) {
                            let q = conn.quality();
                            let errors_since = q.decode_errors.saturating_sub(errors_mark);
                            let latency = q
                                .latency_ms
                                .map(|ms| format!("{ms} мс"))
                                .unwrap_or_else(|| "—".to_string());
                            let kbps =
                                ((q.bytes_received.saturating_sub(bytes_mark)) * 8 / 1000) as u32;
                            // «к/с» в старой строке читалось как килобайты в
                            // секунду и сбивало с толку: на статичном рабочем
                            // столе всегда 0. Пишем явно «кадр/с».
                            let summary = format!(
                                "{} · {} · {} кадр/с · ошибки {}",
                                q.security.label(),
                                latency,
                                frames_since,
                                errors_since
                            );
                            let tooltip = format!(
                            "Безопасность: {}\nОтклик на ввод: {}\nКадров в секунду: {}\nТрафик: {} кбит/с\nОшибки декодирования за секунду: {} (всего {})",
                            q.security.label(),
                            latency,
                            frames_since,
                            kbps,
                            errors_since,
                            q.decode_errors
                        );
                            let latency_ms = q.latency_ms.unwrap_or(0);
                            let class = if errors_since > 3 || latency_ms > 250 {
                                "remotix-rdp-quality-bad"
                            } else if errors_since > 0 || latency_ms > 100 {
                                "remotix-rdp-quality-warn"
                            } else {
                                "remotix-rdp-quality-good"
                            };
                            let _ = tx_ui.send(ToUi::Quality {
                                summary,
                                tooltip,
                                class,
                            });
                            stats_at = Instant::now();
                            frames_since = 0;
                            bytes_mark = q.bytes_received;
                            errors_mark = q.decode_errors;
                        }

                        // Пока сервер и пользователь молчат — короткий сон,
                        // чтобы не жечь процессор. При активном потоке PDU или
                        // вводе цикл крутится без задержки и разбирает очередь
                        // кадров максимально быстро.
                        if !processed_pdu && !handled_input {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                    }
                }));
                if outcome.is_err() {
                    let log = crate::logging::crash_log_path().display().to_string();
                    let _ = panic_tx.send(ToUi::State(SessionState::Failed(format!(
                        "Внутренняя ошибка RDP-потока. Подробности записаны в {log}"
                    ))));
                }
            });
        }

        // ---------------- Вывод кадров в GTK ----------------
        {
            // Слабая ссылка: таймер не должен удерживать экран (и всю
            // вкладку) после её закрытия.
            let area = area.downgrade();
            let frame = frame.clone();
            let spinner = spinner.clone();
            let hint = hint.clone();
            let cert_btn = cert_btn.clone();
            let cert_trusted = profile_for_trust.rdp_options.ignore_certificate;
            let remote_size = remote_size.clone();
            let on_state = on_state.clone();
            let quality = quality.clone();
            let clipboard = clipboard.clone();
            let last_remote_text = last_remote_text.clone();
            let cancelled = cancelled.clone();

            let mut was_connected = false;
            let mut connected_at: Option<Instant> = None;
            let mut got_frame = false;
            let mut no_frame_warned = false;
            // 4 мс: заметно меньше прежних 25 мс, но всё ещё незаметно для
            // процессора. Кадры забираются пачкой, поэтому несколько
            // накопившихся кадров не создают несколько ImageSurface.
            glib::timeout_add_local(Duration::from_millis(4), move || {
                if cancelled.load(Ordering::Relaxed) || area.upgrade().is_none() {
                    return glib::ControlFlow::Break;
                }

                let mut events = Vec::new();
                while let Ok(event) = rx_ui.try_recv() {
                    events.push(event);
                }

                let mut iter = events.into_iter().peekable();
                while let Some(event) = iter.next() {
                    match event {
                        ToUi::Frame {
                            width,
                            height,
                            pixels,
                        } => {
                            let (mut width, mut height, mut pixels) = (width, height, pixels);
                            // Несколько кадров подряд в одной порции: рисуем
                            // только самый свежий, остальные сразу освобождаем.
                            while matches!(iter.peek(), Some(ToUi::Frame { .. })) {
                                if let Some(ToUi::Frame {
                                    width: next_width,
                                    height: next_height,
                                    pixels: next_pixels,
                                }) = iter.next()
                                {
                                    width = next_width;
                                    height = next_height;
                                    pixels = next_pixels;
                                }
                            }
                            remote_size.set((width, height));
                            // Первый кадр может быть полностью чёрным: сервер
                            // присылает его до готовности рабочего стола. Такой
                            // кадр не считаем «картинка пришла», иначе через
                            // 8 секунд пользователь не увидит подсказку и
                            // останется с чёрным экраном и «0 к/с». Альфа в
                            // BGRA32 всегда 255, поэтому проверяем только
                            // цветовые каналы.
                            let has_picture = frame_has_picture(&pixels);
                            // Кадр приходит в формате BGRA32 (BgrA32) — это
                            // нативный порядок байтов cairo ARgb32, поэтому
                            // буфер отдаётся в ImageSurface без конвертации.
                            let surface = cairo::ImageSurface::create_for_data(
                                pixels,
                                cairo::Format::ARgb32,
                                width as i32,
                                height as i32,
                                width as i32 * 4,
                            );
                            match surface {
                                Ok(surface) => {
                                    *frame.borrow_mut() = Some(surface);
                                    if let Some(area) = area.upgrade() {
                                        area.queue_draw();
                                    }
                                    got_frame |= has_picture;
                                    spinner.set_spinning(false);
                                    spinner.set_visible(false);
                                    if has_picture {
                                        hint.set_visible(false);
                                    }
                                }
                                Err(e) => {
                                    crate::logging::rdp_warn(&format!(
                                        "не удалось подготовить кадр RDP: {e}"
                                    ));
                                }
                            }
                        }
                        ToUi::ClipboardText(text) => {
                            if !clipboard_cfg.from_remote {
                                continue;
                            }
                            if let Some(clipboard) = clipboard.as_ref() {
                                // Запоминаем текст, чтобы обработчик changed
                                // не отправил его обратно как локальное
                                // изменение (эхо удалённого буфера).
                                *last_remote_text.borrow_mut() = Some(text.clone());
                                clipboard.set_text(&text);
                            }
                        }
                        ToUi::Quality {
                            summary,
                            tooltip,
                            class,
                        } => {
                            quality.set_text(&summary);
                            quality.set_tooltip_text(Some(&tooltip));
                            for old in [
                                "remotix-rdp-quality-good",
                                "remotix-rdp-quality-warn",
                                "remotix-rdp-quality-bad",
                            ] {
                                quality.remove_css_class(old);
                            }
                            quality.add_css_class(class);
                        }
                        ToUi::State(state) => {
                            match &state {
                                SessionState::Connected => {
                                    was_connected = true;
                                    connected_at = Some(Instant::now());
                                    got_frame = false;
                                    no_frame_warned = false;
                                    spinner.set_spinning(false);
                                    cert_btn.set_visible(false);
                                    quality.set_text("Ожидание данных…");
                                    // После подключения сразу отдаём фокус
                                    // экрану, чтобы клавиатура работала без
                                    // обязательного первого клика.
                                    if let Some(area) = area.upgrade() {
                                        glib::idle_add_local_once(move || {
                                            area.grab_focus();
                                        });
                                    }
                                }
                                SessionState::Failed(e) => {
                                    spinner.set_spinning(false);
                                    spinner.set_visible(false);
                                    quality.set_text("—");
                                    connected_at = None;
                                    let cert_problem =
                                        !cert_trusted && looks_like_certificate_error(e);
                                    cert_btn.set_visible(cert_problem);
                                    let prefix = if was_connected {
                                        "Сессия завершена с ошибкой"
                                    } else {
                                        "Ошибка подключения"
                                    };
                                    hint.set_text(&format!("{prefix}: {e}"));
                                    hint.set_visible(true);
                                }
                                SessionState::Closed => {
                                    spinner.set_spinning(false);
                                    spinner.set_visible(false);
                                    quality.set_text("—");
                                    connected_at = None;
                                    cert_btn.set_visible(false);
                                    hint.set_text("Сессия завершена: сервер закрыл соединение.");
                                    hint.set_visible(true);
                                }
                                SessionState::Connecting => {}
                            }
                            on_state(state);
                        }
                    }
                }

                // Подключение установлено, но сервер так и не прислал ни
                // одного кадра. Показываем не только «TLS 0 к/с», но и
                // объяснение с действием.
                if !got_frame && !no_frame_warned {
                    if let Some(at) = connected_at {
                        if at.elapsed() > Duration::from_secs(8) {
                            no_frame_warned = true;
                            spinner.set_spinning(false);
                            spinner.set_visible(false);
                            quality.set_text("Нет кадров");
                            hint.set_text(
                                "Соединение установлено, но сервер не прислал изображение.\n\
                                 Нажмите «⟳» на панели или измените размер окна. \
                                 Если экран остаётся чёрным, проверьте, что на сервере \
                                 запущен рабочий стол (а не только вход в систему).",
                            );
                            hint.set_visible(true);
                        }
                    }
                }
                glib::ControlFlow::Continue
            });
        }

        // ---------------- Клавиатура ----------------
        {
            let tx = tx_rdp.clone();
            let fs_combo_down = fs_combo_down.clone();
            let controller = gtk4::EventControllerKey::new();
            controller.connect_key_pressed({
                let tx = tx.clone();
                move |_, key, keycode, _state| {
                    let _ = tx.send(ToRdp::Key {
                        key: rdp_key(key, keycode),
                        pressed: true,
                    });
                    glib::Propagation::Stop
                }
            });
            controller.connect_key_released(move |_, key, keycode, _state| {
                // F11 и Ctrl+Alt+Enter переключают полный экран в capture-фазе
                // корня; их release в удалённую сессию отправлять не нужно.
                if key == gdk::Key::F11 {
                    return;
                }
                if is_enter_key(key) && fs_combo_down.get() {
                    fs_combo_down.set(false);
                    return;
                }
                let _ = tx.send(ToRdp::Key {
                    key: rdp_key(key, keycode),
                    pressed: false,
                });
            });
            area.add_controller(controller);
        }

        // ---------------- Мышь ----------------
        // DrawingArea по умолчанию не получает фокус клавиатуры; без этого
        // клавиши после клика уходили в никуда. Запоминаем и позицию курсора:
        // событие колеса не содержит координат, а раньше они всегда были (0,0).
        area.set_focusable(true);
        area.set_can_focus(true);
        let pressed = Rc::new(Cell::new(0u8));
        let pointer = Rc::new(Cell::new((0.0f64, 0.0f64)));

        // Локальный курсор над удалённым экраном скрываем: указатель рисует
        // сама RDP-сессия (программный рендеринг в кадровый буфер) — виден
        // ровно один курсор, тот, что удалённая сторона считает нужным
        // показать (стрелка, I-beam, «рука», скрытый курсор игр). Без
        // скрытия поверх удалённого курсора висел бы локальный дубликат.
        area.set_cursor_from_name(Some("none"));

        {
            let tx = tx_rdp.clone();
            // Слабые ссылки обязательны: контроллер принадлежит area, а его
            // замыкание не должно владеть area — иначе цикл не даёт GTK
            // уничтожить виджет и остановить RDP-поток при закрытии вкладки.
            let area_ref = area.downgrade();
            let remote_size = remote_size.clone();
            let pressed = pressed.clone();
            let pointer = pointer.clone();
            let mode = scale_mode.clone();
            let controller = gtk4::EventControllerMotion::new();
            controller.connect_motion(move |_, x, y| {
                pointer.set((x, y));
                let (rw, rh) = remote_size.get();
                if rw == 0 || rh == 0 {
                    return;
                }
                let Some(area_ref) = area_ref.upgrade() else {
                    return;
                };
                let (rx, ry) = map_coordinates(&area_ref, x, y, rw, rh, mode.get());
                // Движение с зажатой кнопкой — это drag: маска кнопок должна
                // оставаться в событии, иначе сервер не тянет окно/выделение.
                let _ = tx.send(ToRdp::Mouse {
                    x: rx,
                    y: ry,
                    buttons: pressed.get(),
                    event: MouseEvent::Move,
                });
            });
            area.add_controller(controller);
        }

        {
            let tx = tx_rdp.clone();
            let area_ref = area.downgrade();
            let remote_size = remote_size.clone();
            let pressed = pressed.clone();
            let pointer = pointer.clone();
            let mode = scale_mode.clone();
            let controller = gtk4::GestureClick::new();
            controller.set_button(0); // любая кнопка мыши
            let tx_release = tx.clone();
            let area_release = area_ref.clone();
            let remote_release = remote_size.clone();
            let pressed_release = pressed.clone();
            controller.connect_pressed(move |gesture, _n_press, x, y| {
                // В GTK4 второй аргумент сигнала pressed/released — это
                // количество нажатий (n_press), а не номер кнопки. Номер
                // кнопки нужно брать у самого жеста: иначе правая кнопка
                // превращалась в левую, а второй клик двойного — в среднюю.
                let Some(area_ref) = area_ref.upgrade() else {
                    return;
                };
                area_ref.grab_focus();
                pointer.set((x, y));
                let Some(bit) = gdk_button_bit(gesture.current_button()) else {
                    return;
                };
                let (rw, rh) = remote_size.get();
                if rw == 0 || rh == 0 {
                    return;
                }
                let (rx, ry) = map_coordinates(&area_ref, x, y, rw, rh, mode.get());
                pressed.set(pressed.get() | bit);
                let _ = tx.send(ToRdp::Mouse {
                    x: rx,
                    y: ry,
                    buttons: pressed.get(),
                    event: MouseEvent::ButtonDown,
                });
            });
            let mode_release = scale_mode.clone();
            controller.connect_released(move |gesture, _n_press, x, y| {
                let Some(bit) = gdk_button_bit(gesture.current_button()) else {
                    return;
                };
                let (rw, rh) = remote_release.get();
                if rw == 0 || rh == 0 {
                    return;
                }
                let Some(area_release) = area_release.upgrade() else {
                    return;
                };
                let (rx, ry) = map_coordinates(&area_release, x, y, rw, rh, mode_release.get());
                // В событии отпускания кнопка должна остаться в маске, но без
                // DOWN — именно так RDP понимает button-up.
                let released = pressed_release.get() | bit;
                let _ = tx_release.send(ToRdp::Mouse {
                    x: rx,
                    y: ry,
                    buttons: released,
                    event: MouseEvent::ButtonUp,
                });
                pressed_release.set(pressed_release.get() & !bit);
            });
            area.add_controller(controller);
        }

        {
            let tx = tx_rdp.clone();
            let area_ref = area.downgrade();
            let remote_size = remote_size.clone();
            let pointer = pointer.clone();
            let mode = scale_mode.clone();
            let controller = gtk4::EventControllerScroll::new(
                gtk4::EventControllerScrollFlags::VERTICAL
                    | gtk4::EventControllerScrollFlags::DISCRETE,
            );
            controller.connect_scroll(move |_, _dx, dy| {
                let (rw, rh) = remote_size.get();
                if rw == 0 || rh == 0 {
                    return glib::Propagation::Proceed;
                }
                // Один щелчок = 120 единиц вращения; дробный dy (плавная
                // прокрутка) не должен усыхать в ноль при усечении до i32.
                let notches = if dy.abs() >= 1.0 {
                    -(dy as i32)
                } else if dy != 0.0 {
                    -(dy.signum() as i32)
                } else {
                    return glib::Propagation::Proceed;
                };
                let (px, py) = pointer.get();
                let Some(area_ref) = area_ref.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                let (rx, ry) = map_coordinates(&area_ref, px, py, rw, rh, mode.get());
                let _ = tx.send(ToRdp::Wheel {
                    x: rx,
                    y: ry,
                    delta: notches,
                });
                glib::Propagation::Stop
            });
            area.add_controller(controller);
        }

        Self { root }
    }

    /// Корневой виджет вкладки.
    pub fn root(&self) -> &GtkBox {
        &self.root
    }
}

/// Возвращает размер основного монитора в пикселях.
///
/// GDK отдаёт геометрию монитора в «пикселях приложения»; для удалённого
/// рабочего стола нужен именно видимый размер, а не физическая матрица.
fn primary_monitor_size(area: &DrawingArea) -> Option<(u32, u32)> {
    let display = area.display();
    let monitors = display.monitors();
    let object = monitors.item(0)?;
    let monitor = object.downcast::<gdk::Monitor>().ok()?;
    let geometry = monitor.geometry();
    let width = u32::try_from(geometry.width()).ok()?;
    let height = u32::try_from(geometry.height()).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

/// Есть ли в BGRA-кадре хоть один цветной/светлый пиксель.
///
/// Полностью чёрный первый кадр сервер часто присылает до готовности
/// рабочего стола; его нельзя считать признаком того, что изображение уже
/// пришло. Альфа-канал всегда 255 и в проверке не участвует.
fn frame_has_picture(pixels: &[u8]) -> bool {
    pixels
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[0] > 8 || px[1] > 8 || px[2] > 8)
}

/// `Enter` на основной или цифровой клавиатуре.
fn is_enter_key(key: gdk::Key) -> bool {
    matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
}

/// Сочетание `Ctrl+Alt+Enter` — переключение полноэкранного режима.
fn is_fullscreen_combo(key: gdk::Key, state: gdk::ModifierType) -> bool {
    let forbidden = gdk::ModifierType::SHIFT_MASK
        | gdk::ModifierType::SUPER_MASK
        | gdk::ModifierType::META_MASK;
    is_enter_key(key)
        && state.contains(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK)
        && !state.intersects(forbidden)
}

/// Признак того, что подключение не прошло именно проверку TLS-сертификата.
///
/// IronRDP и rustls формулируют ошибку по-разному в зависимости от версии;
/// перечисляем известные варианты и нашу собственную подсказку. Ошибка не
/// должна приводить к автоматическому отключению проверки — только к
/// появлению явной кнопки доверия.
fn looks_like_certificate_error(message: &str) -> bool {
    let lower = message.to_lowercase();
    [
        "invalid peer certificate",
        "invalid certificate",
        "unknownissuer",
        "unknown issuer",
        "ca used as end entity",
        "certificateerror",
        "tls-сертификат",
        "сертификат rdp-сервера",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// Читает текст из GDK-буфера и отправляет его в поток RDP.
///
/// `last_remote` хранит текст, который мы только что записали в локальный
/// буфер из удалённой сессии: его нельзя отправлять обратно как «локальное
/// изменение», иначе получится эхо.
fn send_clipboard_text(
    clipboard: &gdk::Clipboard,
    tx: &mpsc::Sender<ToRdp>,
    last_remote: &Rc<RefCell<Option<String>>>,
) {
    let tx = tx.clone();
    let last_remote = last_remote.clone();
    clipboard.read_text_async(None::<&gio::Cancellable>, move |result| {
        // Пустой буфер или не текстовое содержимое (например, картинка)
        // означает, что удалённый текст больше не актуален.
        let text = match result {
            Ok(Some(text)) => text.to_string(),
            Ok(None) => String::new(),
            Err(e) => {
                crate::logging::rdp_warn(&format!(
                    "CLIPRDR: не удалось прочитать локальный буфер обмена: {e}"
                ));
                return;
            }
        };
        let is_echo = {
            let guard = last_remote.borrow();
            guard.as_deref() == Some(text.as_str())
        };
        if is_echo {
            return;
        }
        *last_remote.borrow_mut() = None;
        let _ = tx.send(ToRdp::ClipboardText(text));
    });
}

/// Переводит номер кнопки GDK (1 — левая, 2 — средняя, 3 — правая) в маску
/// RDP. Номер кнопки берётся из `GestureClick::current_button()`, а не из
/// аргумента сигнала: там передаётся `n_press`.
fn gdk_button_bit(button: u32) -> Option<u8> {
    match button {
        1 => Some(MOUSE_LEFT),
        2 => Some(MOUSE_MIDDLE),
        3 => Some(MOUSE_RIGHT),
        _ => None,
    }
}

/// Переводит координаты виджета в координаты удалённого экрана.
///
/// Геометрия считается в `rdp_screen` — там же она проверяется unit-тестами
/// для всех режимов масштаба.
fn map_coordinates(
    area: &DrawingArea,
    x: f64,
    y: f64,
    remote_w: u32,
    remote_h: u32,
    mode: crate::rdp_screen::ScaleMode,
) -> (u32, u32) {
    crate::rdp_screen::map_point(
        x,
        y,
        remote_w,
        remote_h,
        area.width().max(1) as f64,
        area.height().max(1) as f64,
        mode,
    )
}

/// Преобразует клавишу GDK в событие ввода RDP.
///
/// Основной путь — X11-сканкод (set 1): сервер сам учитывает состояние
/// Shift/Ctrl/Alt по таким событиям. Для редких клавиш используется таблица,
/// для остальных — аппаратный код клавиши.
fn rdp_key(key: gdk::Key, keycode: u32) -> RdpKey {
    if let Some((code, extended)) = scancode_for(key) {
        return RdpKey::Scancode { code, extended };
    }

    // Аппаратный код GDK на X11 — это X11-номер клавиши минус 8.
    let code = keycode.saturating_sub(8);
    if code > 0 && code < 0x80 {
        RdpKey::Scancode {
            code: code as u8,
            extended: false,
        }
    } else {
        match key.to_unicode() {
            Some(c) => RdpKey::Char(c),
            None => RdpKey::Scancode {
                code: 0,
                extended: false,
            },
        }
    }
}

/// Таблица соответствия «клавиша GDK → X11-сканкод (set 1)».
///
/// Основная часть клавиатуры (буквы, цифры, знаки) берётся из аппаратного
/// кода GDK: на X11 это X11-код клавиши минус 8. Для служебных клавиш
/// (стрелки, Home/End, F11/F12, клавиатура) X11-коды не совпадают с
/// set-1, поэтому для них используется таблица.
fn scancode_for(key: gdk::Key) -> Option<(u8, bool)> {
    let (code, extended) = match key {
        gdk::Key::Return | gdk::Key::KP_Enter => (0x1c, false),
        gdk::Key::Escape => (0x01, false),
        gdk::Key::BackSpace => (0x0e, false),
        gdk::Key::Tab | gdk::Key::ISO_Left_Tab => (0x0f, false),
        gdk::Key::space => (0x39, false),
        gdk::Key::Left => (0x4b, true),
        gdk::Key::Up => (0x48, true),
        gdk::Key::Right => (0x4d, true),
        gdk::Key::Down => (0x50, true),
        gdk::Key::Home => (0x47, true),
        gdk::Key::End => (0x4f, true),
        gdk::Key::Page_Up => (0x49, true),
        gdk::Key::Page_Down => (0x51, true),
        gdk::Key::Insert => (0x52, true),
        gdk::Key::Delete => (0x53, true),
        gdk::Key::KP_0 => (0x52, false),
        gdk::Key::KP_1 => (0x53, false),
        gdk::Key::KP_2 => (0x54, false),
        gdk::Key::KP_3 => (0x55, false),
        gdk::Key::KP_4 => (0x56, false),
        gdk::Key::KP_5 => (0x57, false),
        gdk::Key::KP_6 => (0x58, false),
        gdk::Key::KP_7 => (0x59, false),
        gdk::Key::KP_8 => (0x5a, false),
        gdk::Key::KP_9 => (0x5b, false),
        gdk::Key::KP_Divide => (0x35, true),
        gdk::Key::KP_Multiply => (0x37, false),
        gdk::Key::KP_Subtract => (0x4a, false),
        gdk::Key::KP_Add => (0x4e, false),
        gdk::Key::KP_Decimal => (0x53, false),
        gdk::Key::F1 => (0x3b, false),
        gdk::Key::F2 => (0x3c, false),
        gdk::Key::F3 => (0x3d, false),
        gdk::Key::F4 => (0x3e, false),
        gdk::Key::F5 => (0x3f, false),
        gdk::Key::F6 => (0x40, false),
        gdk::Key::F7 => (0x41, false),
        gdk::Key::F8 => (0x42, false),
        gdk::Key::F9 => (0x43, false),
        gdk::Key::F10 => (0x44, false),
        gdk::Key::F11 => (0x57, false),
        gdk::Key::F12 => (0x58, false),
        gdk::Key::Shift_R => (0x36, false),
        gdk::Key::Control_R => (0x1d, true),
        gdk::Key::Alt_R => (0x38, true),
        gdk::Key::Super_L => (0x5b, true),
        gdk::Key::Super_R => (0x5c, true),
        gdk::Key::Caps_Lock => (0x3a, false),
        gdk::Key::Num_Lock => (0x45, true),
        gdk::Key::Scroll_Lock => (0x46, true),
        _ => return None,
    };
    Some((code, extended))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdk_buttons_map_to_rdp_masks() {
        assert_eq!(gdk_button_bit(1), Some(MOUSE_LEFT));
        assert_eq!(gdk_button_bit(2), Some(MOUSE_MIDDLE));
        assert_eq!(gdk_button_bit(3), Some(MOUSE_RIGHT));
        // Кнопки 4/5 — колесо, 8/9 — боковые; RDP-просмотрщик их не
        // обрабатывает через GestureClick.
        assert_eq!(gdk_button_bit(0), None);
        assert_eq!(gdk_button_bit(4), None);
        assert_eq!(gdk_button_bit(8), None);
    }

    #[test]
    fn fullscreen_combo_accepts_ctrl_alt_enter_only() {
        let base = gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK;
        assert!(is_fullscreen_combo(gdk::Key::Return, base));
        assert!(is_fullscreen_combo(gdk::Key::KP_Enter, base));
        assert!(!is_fullscreen_combo(
            gdk::Key::Return,
            gdk::ModifierType::CONTROL_MASK
        ));
        assert!(!is_fullscreen_combo(
            gdk::Key::Return,
            gdk::ModifierType::ALT_MASK
        ));
        assert!(!is_fullscreen_combo(
            gdk::Key::Return,
            base | gdk::ModifierType::SHIFT_MASK
        ));
        assert!(!is_fullscreen_combo(gdk::Key::F11, base));
    }

    #[test]
    fn certificate_errors_are_recognized_without_auto_trust() {
        assert!(looks_like_certificate_error(
            "invalid peer certificate: UnknownIssuer"
        ));
        assert!(looks_like_certificate_error(
            "Проверка TLS-сертификата RDP-сервера не пройдена"
        ));
        assert!(!looks_like_certificate_error(
            "не удалось подключиться к 10.0.0.1:3389: timed out"
        ));
    }

    #[test]
    fn black_first_frame_is_not_treated_as_picture() {
        // BGRA32: цветовые каналы нулевые, альфа 255 — это чёрный кадр.
        let black = [0u8, 0, 0, 255, 0, 0, 0, 255];
        assert!(!frame_has_picture(&black));
        let gray = [9u8, 9, 9, 255];
        assert!(frame_has_picture(&gray));
        let blue = [255u8, 0, 0, 255];
        assert!(frame_has_picture(&blue));
    }

    /// Живой smoke-тест RDP-просмотрщика: X11 + xrdp на 127.0.0.1:3389.
    ///
    /// Запускается вручную (`--ignored`) под Xvfb. Окно висит 5 минут,
    /// чтобы можно было проверить мышь/клавиатуру через xdotool и снять
    /// скриншоты.
    #[test]
    #[ignore = "требует X11 и xrdp на 127.0.0.1:3389"]
    fn live_rdp_ui_smoke() {
        use crate::models::profile::{Profile, RdpOptions, SshOptions, VncOptions};
        use crate::models::Protocol;
        use secrecy::SecretString;

        if gtk4::init().is_err() {
            return;
        }

        let mut profile = Profile {
            id: 0,
            name: "live-rdp".to_string(),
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
            rdp_options: RdpOptions::default(),
            vnc_options: VncOptions::default(),
            ssh_options: SshOptions::default(),
            created_at: 0,
            updated_at: 0,
            last_connected_at: None,
        };

        if std::env::var_os("REMOTIX_TEST_IGNORE_CERT").is_some() {
            // Локальный xrdp использует самоподписанный сертификат; в live-
            // тесте проверяем подключение/отрисовку, а не CA-инфраструктуру.
            profile.rdp_options.ignore_certificate = true;
        }

        if std::env::var_os("REMOTIX_TEST_FULLSCREEN").is_some() {
            // Профиль «Полный экран»: ширина/высота 0 означают «взять размер
            // монитора». Это проверяется вручную под Xvfb + xdotool.
            profile.rdp_options.fullscreen = true;
            profile.rdp_options.width = 0;
            profile.rdp_options.height = 0;
        }

        let window = gtk4::Window::new();
        window.set_title(Some("remotix-live-rdp"));
        window.set_default_size(1000, 700);
        let on_state: Rc<dyn Fn(SessionState)> = Rc::new(|_| {});
        let on_trust: Rc<dyn Fn(Profile)> = Rc::new(|_| {});
        let viewer = RdpViewer::new(profile, on_state, on_trust);
        window.set_child(Some(&viewer.root));
        window.present();

        let main_loop = glib::MainLoop::new(None, false);
        let quit = main_loop.clone();
        glib::timeout_add_seconds_local(300, move || {
            quit.quit();
            glib::ControlFlow::Break
        });
        main_loop.run();
    }
}
