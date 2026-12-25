# CONTEXT — Remotix

Живой документ проекта: архитектура, принятые решения, статус задач.
Хранится в репозитории, а не в песочнице агента (песочница эфемерна).

> Для нового сеанса/агента: начинай с этого файла. Здесь текущий релиз,
> принятые решения, открытые пункты и особенности среды — не нужно
> перечитывать весь код и заново выяснять, что уже сделано.

## Проект
- github.com/flytimopheev-sketch/remotix (MIT, ветка main).
- Клиент удалённого доступа для РЕД ОС: SSH, RDP, SFTP, VNC. Rust + GTK4, офлайн.
- Последний опубликованный релиз: **v1.15.0** (25.12.2026, коммит
  `659ba57b`), RPM/SRPM прикреплены к GitHub Release; CI — success
  (main run `51740184224`, tag run `51741709388`).
- В 1.10.0 вошли: `d4bbe314` (RDP-мышь/RC4-подсказка/автологин, SFTP-вход),
  `e8352519` (импорт `~/.ssh/config`: ProxyJump, keepalive, forwards; поля
  профиля), `3dbe28b3` (переадресация L/R/D + SOCKS5, автопереподключение,
  две панели), `694e8ae3` (версия 1.10.0, CHANGELOG/spec/README).
- **v1.11.0** (04.12.2026) закрывает все 9 пунктов заказчика от 01.12.2026:
  релизный коммит содержит версию 1.11.0, CHANGELOG, spec, metainfo, README,
  CONTEXT и весь код. Тег `v1.11.0` ставится на этот коммит после зелёного CI;
  фактические run/ссылки — на странице GitHub Releases.
- **v1.12.0** (08.12.2026) закрывает шесть пунктов заказчика после 1.11.0:
  чёрный экран RDP и «TLS 0 к/с», полный экран по `Ctrl+Alt+Enter`, root SFTP
  в уже открытой сессии, панель F2–F10 и просмотр/правка файлов, буфер обмена,
  примеры сниппетов и диагностика падений. Тег и GitHub Release созданы, RPM
  собраны, но quality gate упал на advisories `serde_json 1.0.151`; релиз
  заменяется версией 1.12.1.
- **v1.12.1** (11.12.2026) — замена 1.12.0: отдельное окно полного экрана RDP,
  явное доверие TLS-сертификату по кнопке, системный CA bundle и зависимость
  `ca-certificates`, переадресация домашней папки по умолчанию, актуальная
  диагностика RDPDR и `serde_json 1.0.157`. Локальные fmt/clippy/тесты и
  live-smoke xrdp пройдены; тег `v1.12.1` и GitHub Release опубликованы, CI
  зелёный, RPM/SRPM прикреплены.
- **v1.13.0** (17.12.2026) — ответ на `remotix.txt`: RDP EGFX (MS-RDPEGFX) как
  в MyXterm, оптимизация задержек RDP до Windows-хостов и редизайн интерфейса
  в духе MyXterm и Quasar (тема «Графит (тёмная)» по умолчанию). MSRV поднят
  до Rust 1.94 из-за нового стека IronRDP EGFX; `vendor.tar.zst` пересобран.
  Тег `v1.13.0` и GitHub Release опубликованы, CI зелёный.
- **v1.14.0** (23.12.2026) — follow-up после 1.13.0: надёжность RDP к РЕД ОС
  (Server Redirection + RDSTLS после NLA, Deactivation–Reactivation,
  перехват служебных PDU лицензирования и AutoDetect), новый векторный логотип,
  чистая шапка без кнопки «Новый профиль» и поиска, компактный RDP-индикатор
  только со скоростью и кадрами/с, удаление панели и `Ctrl+Alt+Del`.
  Локальные fmt/clippy/тесты, cargo deny, live-smoke xrdp и проверка
  скриншотов пройдены; тег `v1.14.0` и GitHub Release опубликованы, CI зелёный.
- **v1.14.1** (24.12.2026) — исправление RDP к GNOME Remote Desktop в РЕД ОС и
  FreeRDP-совместимым серверам: AutoDetect на message channel обрабатывается
  коннектором во всех фазах подключения, включая обязательный
  `BandwidthMeasureResults` на `BW_STOP_CONNECT_TIME`; Stop без payload
  декодируется в `ironrdp-pdu`. Локальные fmt/clippy/тесты и live-smoke xrdp
  пройдены; тег `v1.14.1` и GitHub Release опубликованы, CI зелёный.
- **v1.15.0** (25.12.2026) — реальная печать RDP через локальный CUPS
  (`lp`/`lpr` без shell, тайм-аут 5 с, `REMOTIX_PRINTER`, spool при
  ошибке/отсутствии CUPS) и перехват `Server Redirection`/`Set Error Info`
  также на этапе активации; информационные редиректы пропускаются,
  `SurfaceCommands`/`BitmapCodecs`/`FrameAcknowledge` объявляются только при
  настроенных кодеках. Локальные fmt/clippy/тесты и cargo deny пройдены;
  CI main/tag зелёный, тег `v1.15.0` и GitHub Release опубликованы,
  `remotix-1.15.0-1.x86_64.rpm` и `remotix-1.15.0-1.src.rpm` прикреплены.

## Стек
- Rust 1.94+ + gtk4-rs (`v4_4`, совместимость с GTK 4.4/EL9 4.6); рендер cairo
  ImageSurface, BgrA32 (совместим с cairo ARgb32 на LE).
- RDP: вендоренный старый IronRDP в third_party/ (pdu, session, connector,
  graphics), плюс rdpdr 0.7.0 и rdpsnd 0.9.0 для переадресации папки/принтера.
  ironrdp-core не вендорен (crates.io), реэкспортится через `pub use ironrdp_core::*`.
  **FreeRDP не используется** — только чистый Rust.
- RDP EGFX: `ironrdp-egfx 0.5.1` (`default-features = false`) и алиасы
  `ironrdp-dvc-new = { package = "ironrdp-dvc", version = "=0.10.1" }`,
  `ironrdp-core-new = { package = "ironrdp-core", version = "=0.3.1" }`.
  Новый стек сосуществует со старым через адаптер DVC в
  `src/protocols/rdp/gfx.rs`; именно эти крейты требуют Rust 1.94.
- RDP handover/реактивация (1.14.0): прямые зависимости
  `ironrdp-pdu-new = { package = "ironrdp-pdu", version = "=0.11.1", features = ["std"] }`
  (ServerRedirectionPdu, connect-time AutoDetect, версионный Share Control) и
  `sha2 0.11` (SHA-256 сертификата цели). Оба крейта уже входили в `vendor/`
  и `vendor.tar.zst` транзитивно — офлайн-архив не пересобирался.
  `third_party/ironrdp-connector`, `third_party/ironrdp-session` пропатчены
  под передачу сеанса и неблокирующую реактивацию.
- SSH: libssh2 (crate `ssh2`); SFTP — подсистема SFTP; для root-режима —
  минимальный SFTP v3 клиент поверх exec-канала `sudo`/`su` + OpenSSH
  `sftp-server` (src/ui/sftp_root.rs). Терминал VTE (динамически) или TextView.
- TLS: rustls. NLA/CredSSP: sspi (+ KDC по TCP/UDP/HTTP). Хранение: aes-gcm + argon2.
- Офлайн-сборка: vendor.tar.zst + packaging/ci/unpack-vendor.sh. В 1.12.1
  обновлён `serde_json` до 1.0.157; в 1.13.0 `vendor/` (386 крейтов) и
  `vendor.tar.zst` пересобраны с `ironrdp-egfx 0.5.1`, `ironrdp-dvc 0.10.1`,
  `ironrdp-core 0.3.1` и их транзитивными зависимостями.

## Ключевые места кода
- src/protocols/rdp.rs — соединение, ввод, кадры, CLIPRDR, EGFX.
  - connect_with(credssp, tls, legacy); security_modes() — лестница попыток.
  - normalize_rdp_identity() — DOMAIN\user / UPN / отдельный домен.
  - tls_client_config()/load_system_roots() — проверка TLS по системным корням,
    явное отключение через RdpOptions::ignore_certificate.
  - RDPDR/RDPSND подключаются только при redirect_drives/redirect_printers.
  - GfxSession: `DrdynvcClient::new().with_listener(gfx.listener())` до
    подключения; `sync_image(image)` после разбора вывода помечает image_dirty;
    ошибка подтверждения возможностей EGFX завершает сессию.
  - extract_tls_server_public_key() — DER RSAPublicKey для CredSSP pubKeyAuth.
  - send_key — fast-path. send_mouse/send_wheel — см. решения №1, 6, 7 ниже.
  - write_input_frame → secure_outgoing_frame → queue_input → flush_outgoing.
  - flush_outgoing пишет в нижележащий поток (Framed не реализует io::Write),
    WouldBlock — не ошибка, остаток уходит на следующем шаге.
  - finalize_connection (1.14.0; активация — 1.15.0) — блокирующее завершение
    подключения: для TLS/NLA и handover перехватывает служебные PDU на этапах
    лицензирования и активации (Server Redirection, Deactivate All, Set Error
    Info, heartbeat); message-channel AutoDetect передаётся коннектору,
    внешний AutoDetectResponder отвечает только на запросы вне канала
    сообщений на этапе лицензирования; legacy RC4 идёт без перехвата.
    В 1.15.0 добавлены `SetupPhase::{Licensing, Activation}`, пропуск
    информационных редиректов и `ERRINFO_NONE`, понятные ошибки с указанием
    этапа; ожидаемые PDU активации по-прежнему обрабатывает коннектор.
  - src/protocols/rdp/redirect.rs — разбор ServerRedirection (обычный и
    версионный Share Control 0x001A), Client Handover после NLA (не более
    MAX_HANDOVERS=2, только same-computer), RDSTLS с одноразовыми кредами и
    routing token, ClientClusterData, PinnedCertificateVerifier (SHA-256 цели
    из PDU), password-free activation factory.
  - start_reactivation/run_reactivation — неблокирующая Deactivation–
    Reactivation через ConnectionActivationSequence, FastPath encrypt/decrypt,
    ActiveStage::reactivate, пересоздание DecodedImage и полный refresh.
- src/protocols/rdp/gfx.rs — адаптер `ironrdp-egfx 0.5.1` (`GraphicsPipelineClient`,
  DVC 0.10) к старому `DrdynvcClient` (DVC 0.8): EgfxListener/EgfxAdapter,
  RawDvcMessage, capabilities V10.7–V10.2/V10/V8.1/V8 с AVC_DISABLED и
  SMALL_CACHE (без THIN_CLIENT), AvcRefused, confirm_problem(), sync_image():
  ResetGraphics → `DecodedImage::reset_preserving_pointer`, области →
  `apply_rgba32(..., false)`, границы кадра проверяются, диагностика в rdp.log.
- third_party/ironrdp-session/src/image.rs — публичные
  `reset_preserving_pointer(width, height)` и `apply_rgba32(data, rect, ...)`,
  блит с сохранением программного курсора, `require_bitmap_data_size` из
  ironrdp-session 0.13.
- third_party/ironrdp-connector/src/connection.rs — `create_gcc_blocks` всегда
  выставляет `SUPPORT_DYN_VC_GFX_PROTOCOL`; с 1.14.0 `with_cluster_data`
  (ClientClusterData), `activation_factory` с `password_free_config`,
  `encode_autodetect_response`; с 1.14.1 message-channel demux в начале
  `ClientConnector::step` для ConnectTimeAutoDetection/LicensingExchange/
  CapabilitiesExchange/ConnectionFinalization, общее окно Bandwidth Measure
  (`connect_time_bw_started_at`/`connect_time_bw_bytes`), обязательный
  `BandwidthMeasureResults` на `BW_STOP_CONNECT_TIME` (≥1 мс, Stop без Start),
  игнорирование посторонних PDU канала и восстановление встроенного
  `BasicSecurityHeader` для расшифрованного RC4 `AUTODETECT_REQ`.
- src/ui/theme.rs — общий BASE_STYLE + генератор тёмных палитр
  (DARK_TEMPLATE/DARK_PALETTES: graphite/cosmic/ocean/carbon), светлая тема
  наследует системные цвета; `DEFAULT_THEME = "graphite"`, старая тема `dark`
  мигрирует на «Графит»; CSS совместим с GTK 4.4 (без `:focus-visible`).
- src/protocols/rdp/rdpdr.rs — серверная часть RDPDR: диск Remotix Home
  (только домашний каталог) и виртуальный PostScript-принтер «Remotix
  Printer» (spool в data_dir/prints). С 1.15.0 закрытое задание печати
  отправляется локальному CUPS через `lp`/`lpr` без shell (тайм-аут 5 с,
  `REMOTIX_PRINTER`, ограниченный stderr); при ошибке/отсутствии CUPS файл
  остаётся в spool. Wire-level unit-тесты и тесты печати с поддельными
  `lp`/`lpr`.
- src/ui/rdp_viewer.rs — DrawingArea в Overlay; Motion/GestureClick/Scroll;
  current_button() для правой кнопки и двойного клика; map_coordinates;
  worker шлёт копию кадра только при take_image_dirty() (без полного memcmp и
  лишних копий), спит 1 мс только в простое без PDU/ввода; UI-таймер 4 мс
  забирает пачку событий и склеивает последовательные Frame до последнего.
  С 1.14.0 панель управления удалена: поверх экрана только компактный
  индикатор слева сверху (`remotix-rdp-quality*`) со скоростью и кадрами/с,
  подробности в tooltip, скрывается при обрыве. FullscreenView: Overlay
  переносится в отдельное окно и возвращается на вкладку, ссылки на виджеты
  слабые, сильные окна — в thread-local реестре.
- src/ui/logo.rs — векторный логотип Cairo для шапки; resources/icons/remotix.svg
  повторяет его форму и цвета для ярлыка/рабочего стола.
- src/ui/main_window.rs — on_trust_certificate: кнопка доверия сохраняет
  `ignore_certificate` в профиль, закрывает упавшую вкладку и переподключается.
  С 1.14.0 шапка: логотип Cairo, название, версия, справа только меню; кнопка
  «Новый профиль» и поиск из шапки убраны. Поиск (Ctrl+F) — над списком
  профилей; создание — «Создать профиль» в приветственной карточке или Ctrl+N.
  Сайдбар: quick-connect, фильтр/теги, счётчики, карточки профилей; статусбар.
- src/rdp_screen.rs — ScaleMode (Fit/OneToOne/Stretch), geometry(), map_point().
- src/protocols/ssh.rs — SshConnection: TCP → kex → auth (agent/ключ/пароль),
  known_hosts, бастион, keepalive.
- src/protocols/ssh_forward.rs — ForwardEngine L/R/D, SOCKS5 CONNECT,
  unit-тесты и живые тесты (`#[ignore]`, нужен sshd).
- src/ui/terminal.rs — поток SSH-сессии (libssh2 в одном потоке), recording,
  keepalive/автопереподключение, интеграция переадресации, split/unsplit.
- src/ui/main_window.rs — вкладки и TerminalSplit, меню «Терминал», restore,
  быстрое подключение через ConnectTarget.
- src/import/ssh_config.rs — импорт ~/.ssh/config в два прохода, ProxyJump.
- src/models/profile.rs — SshOptions (keepalive, reconnect, forwards),
  SshForward (parse/render), RdpOptions (TLS, drive/printer).
- src/ui/profile_editor.rs — поля профиля; add_field() раскладывает Grid;
  все Switch с halign=Start.
- src/ui/sftp_tab.rs / sftp_client.rs — SFTP-панели, F5–F8 с диалогами,
  прогресс с throttling, уникальные имена копий, Backend::{Sftp,Root}.
- src/ui/sftp_root.rs — минимальный SFTP v3 поверх sudo/su; with_handle
  закрывает дескрипторы даже при ошибке передачи.
- third_party/ironrdp-session/src/active_stage.rs и fast_path.rs:
  - process_fastpath_input(image, events) — кодирует ввод И рисует курсор в image.
  - secure_outgoing_frame: при security == None (TLS/NLA) — no-op.
  - ActiveStageOutput: ResponseFrame, GraphicsUpdate, PointerBitmap/Position/Hidden/Default,
    Terminate, DeactivateAll, MultitransportRequest, AutoDetect.
  - С 1.14.0: публичные reactivate (сброс состояния, fast-path) и
    encrypt/decrypt FastPath через текущий security; x224 mod реэкспортирует
    нужные типы для реактивации.
- DecodedImage::move_pointer / update_pointer — **pub(crate)**, из приложения
  напрямую недоступны; для EGFX добавлены публичные reset_preserving_pointer
  и apply_rgba32.

## Принятые решения
1. Мышь: полные 16-битные pointerFlags. В fast-path они лежат в ТЕЛЕ
   TS_FP_INPUT_MOUSE_EVENT; 5-битный eventFlags заголовка выбирает только тип
   события. Прежний вывод «fast-path не выражает DOWN» был ошибочным.
2. TS_SECURITY_HEADER в MCS user_data писать нельзя (1.9.1): в TLS/NLA его нет,
   в RC4 обёртку добавляет secure_outgoing_frame. Лишние 4 байта → numEvents=0.
3. Slow-path ввод требует Share Control + Share Data Header (PDUTYPE2_INPUT) —
   добавлено в a0b2822cf.
4. Тесты кадров — разбором структуры, а не поиском байтов через windows(2).
5. Релиз только после зелёного CI на ветке (workflow_dispatch), затем FF main + тег.
6. **Курсор.** Единственный публичный путь отрисовки указателя —
   ActiveStage::process_fastpath_input: он вызывает image.move_pointer внутри себя.
   Ручная сборка кадров этот шаг пропускала, поэтому курсора в сессии не было видно
   («мышь не управляется») при рабочем вводе. Мышь и колесо переведены на
   process_fastpath_input; ручная сборка slow-path кадра удалена.
7. **Колесо.** GTK dy (±1) — это ЩЕЛЧКИ, а не единицы вращения. Один щелчок = 120
   (WHEEL_DELTA). wheel_rotation_units() переводит щелчки в единицы и ограничивает
   ±2 щелчка на PDU (9-битное поле [-256, 255]). Дробный dy не усекается в ноль.
8. **Рендеринг курсора — ТОЛЬКО программный (1.9.3).** Правка 1.9.2 (решение 6)
   была недостаточной: при pointer_software_rendering=false (Accelerated)
   библиотека отдаёт PointerBitmap наружу, DecodedImage::pointer остаётся None и
   move_pointer не рисует ничего — курсора нет даже через process_fastpath_input.
   connect_with включает pointer_software_rendering=true: серверные указатели
   рисуются в кадровый буфер (update_pointer), ввод мыши двигает их (move_pointer).
   Регрессионный тест server_pointer_rendered_and_client_input_moves_cursor
   фиксирует оба режима без сети (синтетический TS_COLORPOINTERATTRIBUTE,
   xor-маска 24bpp — декодер ожидает именно её).
9. **Кадр с курсором — без ожидания сервера.** Рисованный вводом курсор раньше
   уходил в UI только вместе с очередным кадром сервера: цикл сравнивал пиксели
   лишь после Ok(true). RdpConnection::image_dirty (take_image_dirty) помечает
   буфер после GraphicsUpdate от send_pointer_events/run, и цикл просмотра
   отправляет кадр и при Ok(false).
10. **Локальный курсор над удалённым экраном скрыт** (cursor "none" в
    rdp_viewer): виден ровно один указатель — тот, что рисует сессия,
    включая скрытый курсор и спецформы (I-beam, resize и т.д.).
11. **SSH-переадресация — в потоке сессии.** libssh2 не потокобезопасен;
    локальные листенеры неблокирующие, direct-tcpip повторяется при EAGAIN,
    одновременно открывается один канал (метрики ждут). Удалённые —
    channel_forward_listen. SOCKS5: только CONNECT, без аутентификации;
    ответ клиенту — после реального открытия канала.
12. **Автопереподключение** — только если сессия уже была установлена.
    `exit`/EOF и закрытие вкладки не переподключают. Новая оболочка, запись
    продолжается в тот же файл; по умолчанию 5 попыток × 5 с (SshOptions,
    `reconnect_attempts = 0` — без ограничения).
13. **Панели** — две независимые SSH-сессии одного профиля. Вторая панель
    копирует профиль с пустым forwards (порты уже заняты первой); максимум две.
14. **Импорт ~/.ssh/config** — два прохода, чтобы ProxyJump ссылался на Host,
    объявленный ниже. ProxyCommand произвольной формы не исполняется.
    ServerAliveInterval → keepalive; Local/Remote/DynamicForward → forwards.
15. **SFTP** — обычный режим работает по подсистеме SFTP и логинится основным
    SSH-пользователем. Root-режим (su_to_root) — отдельный минимальный SFTP v3
    клиент поверх exec-канала: `sudo -n`, `sudo -S` или `su -c` запускает
    штатный OpenSSH `sftp-server`; открывается `/root`. Это не libssh2::Sftp и
    не самодельный сервер: права и ошибки обрабатывает sftp-server. SCP
    отдельно не реализован — только SFTP.
16. **RDP-сертификат** — TLS-проверка включена по умолчанию и идёт по системным
    корням (`SSL_CERT_FILE`, затем стандартные bundle РЕД ОС/EL). Отключение —
    только явный per-profile `ignore_certificate`, не глобально. NLA pubKeyAuth
    не ломается: ключ по-прежнему берётся из TLS-сертификата.
17. **RDPDR** — один диск (DRIVE_DEVICE_ID=1, «Remotix Home») и один принтер
    (PRINTER_DEVICE_ID=2, «Remotix Printer»). Диск показывает только
    home_dir; пути от Windows санитизируются, симлинки за корень отклоняются.
    Принтер std-only: Create/Write/Close, PostScript, лимит размера. С 1.15.0
    готовое задание уходит в локальный CUPS (`lp`/`lpr`), файл spool — только
    резерв при ошибке/отсутствии CUPS (см. решение 30). RDPDR и RDPSND
    подключаются вместе (Windows не активирует RDPDR без RDPSND), но только
    если включена хотя бы одна переадресация.
18. **Доменный RDP-вход** — `DOMAIN\user` разбирается на домен и логин, UPN
    остаётся целиком, отдельное поле домена не дублируется. Смешанные формы
    (`DOMAIN\user@domain`) и конфликт домена с полем — ошибка до подключения.
19. **Ошибки декодирования RDP** — `SessionError::report()` даёт полную цепочку
    source; пропускается не более 8 подряд, затем сессия завершается с
    подробностью. Паника в фоне пишется в журнал RDP, стандартный hook
    сохраняется (backtrace при RUST_BACKTRACE=1).
20. **Быстрое подключение** — единый `ConnectTarget::parse` для строки, `--connect`
    и URI; `host`/`user@host` = SSH:22, схемы ssh/rdp/vnc задают протокол и порт.
    Совпавший сохранённый профиль даёт пароль/ключ/бастион.
21. **Мышь RDP** — второй аргумент `GestureClick::pressed/released` — `n_press`,
    а не кнопка; номер кнопки только `gesture.current_button()`. Иначе правая
    кнопка и второй клик двойного щелчка уходили как левая/средняя.
22. **SFTP-копии** — существующие имена не перезаписываются: `(копия)`,
    `(копия 2)`, …; удалённое сравнение без учёта регистра (Windows SFTP).
    Прогресс шлётся не чаще 10 раз/с + финальный кадр; передачи потоковые по
    64 КиБ.
23. **RDP EGFX (1.13.0).** Как в MyXterm: объявляем DVC-канал
    `Microsoft::Windows::RDS::Graphics` и `SUPPORT_DYN_VC_GFX_PROTOCOL`; новый
    `ironrdp-egfx 0.5.1` декодирует RemoteFX/Planar/ClearCodec/RFX
    Progressive/Alpha, старый `ironrdp-session 0.11` только принимает готовые
    RGBA-области. Рекламируем V10.7/V10.6/V10.5/V10.4/V10.3/V10.2/V10/V8.1/V8
    с AVC_DISABLED и SMALL_CACHE, без THIN_CLIENT; подтверждённый набор обязан
    входить в предложенный, иначе сессия завершается ошибкой. AVC не
    поддерживается: AvcRefused логирует нарушение, кадр не рисуется. При
    отсутствии EGFX у сервера остаётся legacy bitmap-путь.
24. **Задержки RDP (1.13.0).** Убраны полное `memcmp` каждого кадра и
    дублирующие копии; worker копирует кадр только по `take_image_dirty()`,
    спит 1 мс только в простое, UI опрашивает очередь каждые 4 мс и склеивает
    подряд идущие `Frame` до последнего. Курсор по-прежнему обновляет кадр
    сразу через image_dirty.
25. **Оформление (1.13.0).** Тема по умолчанию — «Графит (тёмная)» (MyXterm:
    графит + фиолетово-синий акцент), фирменный оранжевый знак и фокус из
    Quasar; светлая тема использует базовый CSS и системные `@accent_bg_color`
    / `@accent_fg_color`, тёмные палитры генерируются из DARK_TEMPLATE.
    GTK 4.4: только `v4_4`-API и CSS без `:focus-visible` (4.6+); фокус
    кнопок не рисуется на старте, поля и выпадающие списки подсвечиваются.
    Старый id `dark` автоматически падает на `THEMES[0]` — «Графит».
26. **RDP handover/RDSTLS (1.14.0).** Передача сеанса следует только после
    NLA: `ServerRedirectionPdu` обычного и версионного Share Control (`0x001A`)
    разбирается `ironrdp-pdu 0.11.1`; первоначальное перенаправление до входа
    (балансировка) отклоняется, во время лицензирования/передачи допускается
    не более `MAX_HANDOVERS=2` и только same-computer. Повторное подключение
    идёт на уже использованный peer без DNS, с `ClientClusterData`
    (`REDIRECTION_SUPPORTED | REDIRECTED_SESSION_FIELD_VALID`, V4, session_id),
    `ConnectionInitiationWaitConfirm { RDSTLS|SSL }` и заранее полученным
    Connection Confirm; RDSTLS-обмен — без CredSSP, логин/пароль/домен и
    routing token передаются только туда, секреты zeroize и не логируются.
    `PinnedCertificateVerifier` принимает только точный SHA-256 сертификата
    цели из PDU (проверка подписи handshake — crypto provider rustls). Фабрика
    реактивации хранит конфиг без пароля (`password_free_config`).
27. **Лицензирование RDP и AutoDetect (1.14.0–1.14.1).** `finalize_connection` —
    собственный блокирующий цикл поверх `ClientConnector::step`: для TLS/NLA и
    handover перехватывает stray PDU (Deactivate All, Set Error Info,
    Server Redirection, heartbeat, AutoDetect вне message channel);
    message-channel AutoDetect обрабатывает коннектор в начале каждого шага
    (`ConnectTimeAutoDetection`, `LicensingExchange`, `CapabilitiesExchange`,
    `ConnectionFinalization`) с общим окном Bandwidth Measure; на
    `BW_STOP_CONNECT_TIME` всегда отправляется `BandwidthMeasureResults` с
    интервалом ≥1 мс, Payload/Stop считают 8-байтный Auto-Detect header, Stop
    без Payload декодируется в `ironrdp-pdu 0.11.1`, посторонние PDU канала
    игнорируются без смены фазы. `AutoDetectResponder` и
    `ClientConnector::encode_autodetect_response` остаются для запросов вне
    канала; для legacy RC4 перехват выключен. `Set Error Info` показывается
    текстом, Deactivate All запускает реактивацию, перенаправление — handover
    или отказ. Это устраняет «сервер закрыл соединение» и зависание на
    измерении полосы в xrdp/FreeRDP/GNOME Remote Desktop.
28. **Реактивация RDP (1.14.0).** Неблокирующая:
    `ConnectionActivationSequence::create()` из сохранённой factory
    продвигается в `run()` по таймеру/готовности сокета; новые PDU
    расшифровываются, исходящие FastPath шифруются текущим security, изображение
    пересоздаётся под новый размер, `ActiveStage::reactivate` сбрасывает
    счётчики, после активации запрашивается полный кадр. Не держит поток UI и
    не теряет ввод/кадры, пришедшие между шагами.
29. **Интерфейс 1.14.0.** Шапка: только логотип Cairo (`src/ui/logo.rs`),
    название, версия и меню; кнопка «Новый профиль» и поиск из шапки удалены,
    поиск (`Ctrl+F`) живёт над списком профилей. RDP-оверлей — одна маленькая
    строка слева сверху: скорость (`кбит/с` < 1000, иначе `Мбит/с` с одним
    знаком) · `кадр/с`; подробности в tooltip. Панель масштаба/журнала и
    `Ctrl+Alt+Del` удалены целиком (UI, настройки, `RdpConnection`), экран
    всегда Fit; полный экран — отдельное окно (`F11`/`Ctrl+Alt+Enter`),
    автообновление полного кадра сохранено. GTK 4.4/CSS без 4.6-селекторов.
30. **Печать RDP через CUPS (1.15.0).** При закрытии задания backend ищет в
    `PATH` `lp`, затем `lpr`, и запускает команду напрямую (без shell):
    `lp [-d очередь] файл` или `lpr [-P очередь] файл`. Очередь берётся из
    `REMOTIX_PRINTER` только после проверки (не пусто, ≤128 байт, не
    начинается с `-`, без пробелов/управляющих символов), иначе используется
    принтер CUPS по умолчанию. Ожидание ограничено 5 с; при тайм-ауте процесс
    убивается. stderr пишется в ограниченный временный файл (до 1024 байт,
    в журнал до 300 символов) и удаляется вместе с временным файлом; после
    успешной постановки в очередь `.ps` удаляется. При ошибке/тайм-ауте
    файл остаётся в `~/.local/share/remotix/prints`, сервер получает
    `UNSUCCESSFUL`. Если `lp`/`lpr` не найдены, задание остаётся в spool,
    пишется предупреждение, сервер получает `SUCCESS` (совместимый fallback).
    Spool-каталог `0700`, задания `0600`, имена санитизируются.
31. **Служебные PDU на активации (1.15.0).** `SetupPhase` определяет этап по
    состоянию коннектора до шага: `ConnectTimeAutoDetection` и
    `LicensingExchange` — лицензирование, `CapabilitiesExchange` и
    `ConnectionFinalization` — активация. На обоих этапах при TLS/NLA/handover
    перехватываются `Server Redirection` (обычный и версионный `0x001A`),
    `Set Error Info` и heartbeat; `LB_NOREDIRECT` и `ERRINFO_NONE`
    пропускаются, неинформативный редирект после NLA уходит в handover, а без
    NLA отклоняется с отдельной ошибкой. Ожидаемые PDU активации передаются
    коннектору, ошибка финализации печатает неожиданный PDU. В
    `connection_activation.rs` `SurfaceCommands`, `BitmapCodecs` и
    `FrameAcknowledge` добавляются в Confirm Active только при непустом списке
    кодеков в `BitmapConfig`.

## CI (.github/workflows/build-rpm.yml)
- Триггеры: push main, теги v*, workflow_dispatch (input publish_release).
- Quality gate: unpack vendor → apt (libgtk-4-dev, libssl-dev) → clippy --all-targets
  -D warnings → fmt --check → deny check.
- build-rpm: EL9 chroot (AlmaLinux 9) → release build → unit tests → живые тесты
  L/R/D и SOCKS5 (sshd 127.0.0.1:2222, tester/secret) → smoke launch → smoke GUI
  → ELF/glibc → rpmbuild → проверка RPM → artifact → attach к релизу по тегу.
- Релиз: поднять версию в Cargo.toml/Cargo.lock/remotix.spec и README, добавить
  запись в CHANGELOG и %changelog, коммит, тег `vX.Y.Z`, push обоих. Release notes
  можно создать/поправить через API до CI — пайплайн сохранит name/body и
  прикрепит RPM.
- Грабли: rustfmt разбивает assert_eq! с кириллическим сообщением на несколько строк;
  clippy -D warnings ловит manual_range_contains (использовать (a..=b).contains(&x));
  cargo-deny на Windows офлайн не видит yanked-статусы — это warning, CI с сетью
  авторитетен.

## Журнал 01–04.12.2026
- 1.11.0: закрыты все 9 пунктов заказчика от 01.12.2026:
  - About без ссылки; RDP current_button (правая кнопка/двойной клик);
    `report()` + panic hook; нормализация доменного логина; быстрое
    подключение через `ConnectTarget`; root SFTP через sudo/su; F5–F8,
    диалоги, прогресс и безопасные копии; TLS-проверка + RDPDR диск/принтер;
    Switch с `halign=Start`.
- Новые файлы: `src/protocols/rdp/rdpdr.rs`, `src/ui/sftp_root.rs`,
  `third_party/ironrdp-rdpdr` (0.7.0), `third_party/ironrdp-rdpsnd` (0.9.0).
- Локальный quality gate (04.12.2026): fmt --check, clippy -D warnings,
  `cargo test --locked` — 368 passed, 7 ignored; интеграционные
  `rdp_bitmap_padding` 1/1 и `rdpsec` 8/8; живые L/R/D + SOCKS5 — 3/3;
  root SFTP — 1/1; `cargo deny check` — advisories/bans/licenses/sources ok.
- CI #138/#139/#140 (1.10.0) — success; 350 passed, 6 ignored на 01.12.2026.

## Журнал 08.12.2026
- 1.12.0: закрыты шесть пунктов заказчика после 1.11.0:
  - RDP: Refresh Rect в Client Confirm Active; `request_full_refresh()` сразу
    после подключения и каждые 3 с без нового кадра (до 10 раз); кнопка `⟳`;
    полностью чёрный первый кадр не считается изображением; подсказка через
    8 с; статус «кадр/с» вместо «к/с».
  - Полный экран: `RdpOptions::fullscreen`, размер монитора подставляется в
    просмотрщике; `F11` и `Ctrl+Alt+Enter` переключают в обе стороны.
  - SFTP: `use_root`/`use_user` в уже открытой SSH-сессии, кнопка `root`,
    панель F2–F10, встроенный просмотр/редактор до 1 МиБ, fallback на обычный
    SFTP при неудачном повышении.
  - CLIPRDR: клиентские capabilities сразу после Monitor Ready, без дублей
    при поздних серверных caps.
  - Сниппеты: `seed_default_snippets` с маркером `snippets_seeded`, десять
    примеров, пользовательские команды и удалённые примеры не затрагиваются.
  - Падения: `logs/crash.log` с backtrace и ротацией 4 МиБ, `catch_unwind` в
    RDP/SFTP-потоках с понятной ошибкой; `Ctrl+Shift+C` копирует выделение.
- Локальный quality gate: fmt/clippy, 376 unit + 9 integration, 7 ignored;
  живые проверки RDP/xrdp, буфера обмена, полного экрана, root SFTP и
  копирования из терминала.

## Журнал 11.12.2026
- Выпуск 1.12.1 вместо красного 1.12.0:
  - Полный экран RDP вынесен в отдельное `gtk4::Window`: Overlay с экраном
    переносится туда и возвращается на вкладку. Главное окно Remotix,
    вкладки и боковая панель не затрагиваются. `F11`/`Ctrl+Alt+Enter`
    обрабатываются на Overlay; закрытие окна менеджером возвращает на вкладку.
  - Слабые ссылки на root/overlay/area в обработчиках и thread-local реестр
    сильных окон исключают циклы «виджет → окно → виджет»; при уничтожении
    корня вкладки временное окно закрывается, RDP-поток останавливается.
  - Ошибка TLS-сертификата показывает кнопку «Доверять серверу и
    переподключиться». Решение сохраняется в профиле (id > 0), вкладка
    закрывается и открывается заново; проверка не отключается автоматически.
  - `load_system_roots()` читает RHEL/РЕД ОС bundle
    `/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem` и
    `/etc/pki/tls/certs/ca-bundle.crt`; в RPM добавлен `Requires:
    ca-certificates`.
  - `RdpOptions::redirect_drives` по умолчанию `true`; редактор нового
    профиля показывает включённый переключатель, отключение доступно.
    RDPDR логирует каталог, включение и ответ сервера на announce.
  - `serde_json` обновлён 1.0.151 → 1.0.157, закрыты RUSTSEC-2026-0649,
    -0650, -0659; vendor/ и vendor.tar.zst пересобраны.
- Локальный quality gate: fmt, clippy `-D warnings`, 384 unit + 9 integration
  тестов (7 ignored), live-smoke xrdp/Xvfb: TLS 1280×800, RDPDR `Remotix Home`,
  отдельное окно `Remotix — удалённый рабочий стол` (в Xvfb без WM размер
  200×200, полноэкранный размер проверяется оконным менеджером).
- Ограничение: реальные РЕД ОС и Windows Server недоступны; xrdp в контейнере
  стартует без sesman, поэтому проверены подключение и окна, но не удалённый
  рабочий стол и не RDPDR со стороны Windows.

## Журнал 17.12.2026
- Выпуск 1.13.0 по `remotix.txt` (RDP на РЕД ОС, лаги RDP к Windows, редизайн):
  - EGFX: добавлен `src/protocols/rdp/gfx.rs`, зависимости `ironrdp-egfx 0.5.1`
    и алиасы `ironrdp-dvc-new 0.10.1`, `ironrdp-core-new 0.3.1`; старый и новый
    стеки IronRDP сосуществуют, DVC-адаптер превращает новые сообщения в
    RawDvcMessage. Рекламируются возможности V10.7–V10.2/V10/V8.1/V8 с
    AVC_DISABLED/SMALL_CACHE, проверяется подтверждённый набор; AVC не
    декодируется и логируется. `create_gcc_blocks` всегда выставляет
    `SUPPORT_DYN_VC_GFX_PROTOCOL`.
  - `DecodedImage`: публичные сброс с сохранением указателя и RGBA32-блит,
    проверка `require_bitmap_data_size` из ironrdp-session 0.13.
  - Задержки: убраны полный memcmp и лишние копии кадра; worker отправляет
    кадр только по `take_image_dirty()`, спит 1 мс только в простое; UI
    опрашивает очередь каждые 4 мс и склеивает подряд идущие кадры.
  - UI: theme.rs переписан (BASE_STYLE + DARK_TEMPLATE/DARK_PALETTES:
    graphite/cosmic/ocean/carbon), по умолчанию «Графит (тёмная)»; обновлены
    main_window.rs (шапка, сайдбар, карточки, счётчики, приветствие, статусбар),
    редактор профиля/переключатели, оверлеи RDP. Старый id `dark` мигрирует на
    «Графит». Визуальная проверка в Xvfb (тёмная/светлая темы, профили,
    выбранная строка, меню, редактор профиля) — без CSS-предупреждений;
    убраны дубль заголовка в шапке и фокусное кольцо кнопки на старте.
  - MSRV поднят 1.88 → 1.94 (требование нового стека EGFX), Cargo.toml/lock,
    spec, metainfo, README, CHANGELOG, user-guide и make-rpm-sources.sh
    обновлены; vendor/ (386 крейтов) и vendor.tar.zst пересобраны.
- Локальный quality gate: `cargo fmt --check`, `cargo clippy --locked
  --all-targets -- -D warnings`, `cargo test --locked` (383 unit + 9
  integration, 7 ignored), `cargo deny check` (advisories/bans/licenses/sources
  ok; офлайн-предупреждения index-failure — см. ниже).
- Live-smoke xrdp/Xvfb после изменений: подключение TLS 1024×768 прошло,
  RDPDR/CLIPRDR инициализированы, затем сервер закрыл сессию (в контейнере
  нет рабочего sesman, как и в 1.12.1) — legacy fallback без EGFX не сломан.

## Журнал 23.12.2026
- Выпуск 1.14.0 (follow-up после 1.13.0):
  - RDP: `src/protocols/rdp/redirect.rs` — Server Redirection (обычный и
    версионный Share Control), Client Handover/RDSTLS после NLA (не более 2,
    same-computer, pin SHA-256 сертификата цели), `finalize_connection` с
    перехватом служебных PDU лицензирования, `AutoDetectResponder` и
    `encode_autodetect_response`; legacy RC4 без перехвата. В connector
    добавлены `with_cluster_data`, `activation_factory`/`password_free_config`;
    в session — FastPath encrypt/decrypt и `ActiveStage::reactivate`.
  - Реактивация Deactivate–Reactivate неблокирующая: сохранённая фабрика
    активации, `ConnectionActivationSequence::create()` в `run()`,
    пересоздание `DecodedImage`, полный refresh.
  - Прямые зависимости `ironrdp-pdu-new` (0.11.1) и `sha2 0.11`; vendor/ и
    vendor.tar.zst не менялись (уже входили транзитивно).
  - UI: `src/ui/logo.rs` + обновлённый `resources/icons/remotix.svg`; шапка
    без «Новый профиль» и поиска (поиск в сайдбаре, `Ctrl+F`); RDP-оверлей
    только `скорость · кадр/с`; панель масштаба/журнала и `Ctrl+Alt+Del`
    удалены из UI, настроек, RdpConnection и Settings; тесты оверлея.
  - Документация: README, user-guide, CHANGELOG, metainfo, spec, CONTEXT;
    `docs/screenshot.png` обновлён под новую шапку и версию.
- Локальный quality gate (23.12.2026, после бампа версии):
  `cargo fmt -- --check`, `cargo clippy --offline --locked --all-targets -- -D warnings`,
  `cargo test --offline --locked` (прокси RDP на 3389 остановлен) — 392 unit
  passed / 0 failed / 8 ignored; `rdp_bitmap_padding` 1/1; `rdpsec` 8/8;
  `cargo deny check` — advisories/bans/licenses/sources ok (офлайн-предупреждения
  про yanked-статусы ожидаемы).
- Live-smoke под Xvfb (GTK 4.12): `live_main_window_header_smoke` — главное
  окно v1.14.0 (1120×720): логотип, название, версия, меню справа; в шапке
  нет «Новый профиль» и поиска, поиск над списком профилей; снимок сохранён в
  `docs/screenshot.png`. `live_rdp_ui_smoke` (REMOTIX_TEST_IGNORE_CERT=1) —
  TLS-подключение к xrdp 127.0.0.1:3389, экран 1024×768, RDPDR/CLIPRDR
  инициализированы; поверх окна только компактный индикатор
  `25,3 Мбит/с · 256 кадр/с`, панели нет. Рабочий стол чёрный: VNC-сессия
  xrdp в контейнере без рабочего стола; handover/RDSTLS и реальный EGFX
  требуют целевого стенда.

## Журнал 24.12.2026
- Выпуск 1.14.1 (исправление подключения к GNOME Remote Desktop в РЕД ОС):
  - `third_party/ironrdp-connector/src/connection.rs`: message-channel demux
    в начале `ClientConnector::step` для `ConnectTimeAutoDetection`,
    `LicensingExchange`, `CapabilitiesExchange`, `ConnectionFinalization`;
    RTT/Start/Payload/Stop обрабатываются во всех фазах, поля
    `connect_time_bw_started_at`/`connect_time_bw_bytes` общие для подключения,
    Payload/Stop считают 8-байтный Auto-Detect header, Stop всегда получает
    `BandwidthMeasureResults` (≥1 мс, orphan Stop — 1 мс), посторонние PDU
    message channel игнорируются без смены фазы; для расшифрованного RC4
    `AUTODETECT_REQ` восстановлен встроенный `BasicSecurityHeader`.
  - `third_party/ironrdp-pdu/src/rdp/autodetect.rs`: `BW_STOP_CONNECT_TIME`
    с `headerLength == 6` декодируется как Stop без payload.
  - `src/protocols/rdp.rs`: AutoDetect на message channel передаётся
    коннектору; внешний `AutoDetectResponder` — только для запросов вне канала;
    добавлен регрессионный тест
    `connector_answers_message_channel_autodetect_in_every_phase`.
  - Версия 1.14.1 в `Cargo.toml`/`Cargo.lock`/`remotix.spec`/README/metainfo;
    CHANGELOG и CONTEXT обновлены; `vendor/` и `vendor.tar.zst` не менялись.
- Локальный quality gate (24.12.2026): `cargo fmt --check`, `cargo clippy
  --locked --all-targets -- -D warnings`, `cargo deny check`
  (advisories/bans/licenses/sources ok, офлайн-предупреждения про yanked
  ожидаемы), регрессионный тест и live legacy xrdp
  `connects_with_standard_rdp_security -- --ignored` проходят. Полный
  `cargo test --locked` с остановленным тестовым прокси 127.0.0.1:3389 (как в
  CI): 393 passed, 8 ignored + интеграционные `rdp_bitmap_padding` 1/1,
  `rdpsec` 8/8. При поднятом локальном xrdp два live-теста
  (`connects_and_receives_frame`, `full_refresh_request_is_accepted_by_server`)
  падают только на самоподписанном сертификате xrdp с `CA:TRUE`
  (`CAUsedAsEndEntity`); временная проверка с `ignore_certificate` подтвердила
  TLS-подключение и получение кадра, правки теста откачены. Это ограничение
  тестового сертификата, не кода; живой РЕД ОС с GNOME Remote Desktop
  недоступен. Тестовый прокси на 3389 после проверки остановлен.
- CI и GitHub Release для тега `v1.14.1` проверены: CI runs 51538035168 и
  51540103361 — success; GitHub Release содержит
  `remotix-1.14.1-1.x86_64.rpm` и `remotix-1.14.1-1.src.rpm`.

## Журнал 25.12.2026
- Выпуск 1.15.0:
  - RDPDR-печать: `LocalPrinter`/`PrintTool`, поиск `lp`/`lpr` в `PATH`,
    проверка `REMOTIX_PRINTER`, argv без shell, тайм-аут 5 с с kill, захват
    stderr в ограниченный файл и его очистка; успешная отправка удаляет
    `.ps`, ошибка/тайм-аут оставляет файл и возвращает `UNSUCCESSFUL`,
    отсутствие CUPS оставляет файл и возвращает `SUCCESS`.
  - RDP: `SetupPhase`, `ServerErrorInfo`, `decode_error_info`; в
    `finalize_connection` перехват `Server Redirection`, `Set Error Info`,
    `Deactivate All` и heartbeat на лицензировании и активации; пропуск
    `LB_NOREDIRECT`/`ERRINFO_NONE`; отказ редиректа без NLA; в
    `connect_with`/`run_reactivation` — сброс состояния и следование
    handover; в `connection_activation.rs` gating surface/codec capability;
    диагностика неожиданного PDU финализации.
  - Тесты: redirect/информационные редиректы в лицензировании и активации,
    `Set Error Info` с этапом, gating возможностей, guard handover (NLA,
    лимит 2, отказ чужому адресу), безопасные argv и fake-`lp`/`lpr` для
    успеха/ошибки/тайм-аута/отсутствия CUPS.
  - Документация и UI: подсказка принтера в редакторе профиля, README,
    user-guide, architecture, CHANGELOG, spec (+`Recommends: cups-client`),
    metainfo, версия 1.15.0 в Cargo.toml/Cargo.lock.
- Локальный quality gate (25.12.2026): `cargo fmt --check` — успешно;
  `cargo clippy --locked --all-targets -- -D warnings` — без предупреждений;
  `cargo test --locked` — 402 passed, 0 failed, 8 ignored; интеграционные
  `rdp_bitmap_padding` — 1/1, `rdpsec` — 8/8; `cargo deny check` —
  advisories/bans/licenses/sources ok (офлайн-предупреждения cargo-deny об
  отсутствии доступа к yanked-статусам ожидаемы, не ошибки).
- Публикация 1.15.0: коммит `659ba57b`; CI main run `51740184224` — success
  (Quality gate, build-rpm); тег `v1.15.0`, tag run `51741709388` — success;
  GitHub Release https://github.com/flytimopheev-sketch/remotix/releases/tag/v1.15.0
  содержит `remotix-1.15.0-1.x86_64.rpm` (4 297 425 байт) и
  `remotix-1.15.0-1.src.rpm` (218 017 693 байта).

## Статус задач
- [x] 1.9.1: убран TS_SECURITY_HEADER + строгий тест. CI зелёный, релиз опубликован.
- [x] NLA pubKeyAuth (a0b2822cf): ключ берётся из сертификата сервера.
- [x] Share Data Header в slow-path (a0b2822cf).
- [x] CLIPRDR, качество, полный экран (a00e06965).
- [x] 1.9.3 (2026-11-21): мышь RDP, программный курсор, image_dirty,
      скрытый локальный курсор, оформление.
- [x] 1.10.0 (01.12.2026): RDP-мышь (оверлей), RC4-подсказка, автологин xrdp,
      SFTP-вход; импорт ~/.ssh/config; L/R/D + SOCKS5; keepalive,
      автопереподключение; две панели; релиз и RPM. CI #140/#139 success.
- [x] 1.11.0 (04.12.2026): все 9 пунктов заказчика; см. раздел ниже.
- [x] После 1.11.0: push main, зелёный CI, тег v1.11.0, GitHub Release с RPM.
- [x] 1.12.0 (08.12.2026): шесть пунктов заказчика после 1.11.0; тег и RPM
      опубликованы, но quality gate красный из-за advisories serde_json.
- [x] 1.12.1 (11.12.2026): полный экран в отдельном окне, явное доверие
      сертификату, CA bundle и `ca-certificates`, RDPDR по умолчанию,
      serde_json 1.0.157. Локальные проверки и CI пройдены; тег v1.12.1 и
      GitHub Release опубликованы, красный 1.12.0 помечен pre-release.
- [x] 1.13.0 (17.12.2026): RDP EGFX (как в MyXterm), оптимизация задержек RDP
      (dirty-only кадры, 4 мс UI, объединение кадров), редизайн в духе MyXterm
      и Quasar («Графит (тёмная)» по умолчанию), MSRV 1.94, vendor.tar.zst.
      Локальные fmt/clippy/тесты и визуальный QA пройдены; тег v1.13.0 и
      GitHub Release опубликованы, CI зелёный.
- [x] 1.14.0 (23.12.2026): RDP handover/RDSTLS после NLA, Deactivation–
      Reactivation, перехват служебных PDU лицензирования и AutoDetect,
      новый логотип/шапка без кнопки и поиска, компактный RDP-индикатор,
      удаление панели и Ctrl+Alt+Del. Тег v1.14.0 и GitHub Release
      опубликованы, CI зелёный.
- [x] 1.14.1 (24.12.2026): RDP к GNOME Remote Desktop в РЕД ОС — AutoDetect
      на message channel во всех фазах коннектора, общее окно Bandwidth
      Measure, обязательный `BandwidthMeasureResults` на Stop, Stop без
      Payload в `ironrdp-pdu`, восстановление `BasicSecurityHeader` для RC4
      AutoDetect. Локальные проверки пройдены; CI зелёный, тег v1.14.1 и
      GitHub Release опубликованы, RPM/SRPM прикреплены.
- [x] 1.15.0 (25.12.2026): RDP-печать через локальный CUPS и перехват
      Redirection/Set Error Info на активации, gating возможностей. Локальные
      проверки пройдены; CI зелёный, тег v1.15.0 и GitHub Release
      опубликованы, RPM/SRPM прикреплены.
- [ ] Живая проверка RDP на Windows Server: EGFX-поток, лаги, правая
      кнопка/двойной клик, доменный администратор, RDPDR-диск и печать.
      В среде агента Windows-хоста и РЕД ОС нет; протокол покрыт
      юнит-тестами и legacy xrdp smoke.
- [ ] Живая проверка на РЕД ОС / GNOME Remote Desktop: Server Redirection +
      RDSTLS после NLA, смена разрешения (Deactivation–Reactivate), реальный
      EGFX-поток и обработка xrdp/FreeRDP без обрыва. Покрыто юнит-тестами
      (redirect.rs, AutoDetectResponder, PinnedCertificateVerifier) и
      live-smoke xrdp только на этапе подключения/TLS.
- [ ] Аппаратный курсор GTK (PointerBitmap через gdk::Cursor) — будущее
      улучшение; сейчас программный курсор обновляется в момент ввода.
- [ ] 10.252.1.66:3389 — ECONNREFUSED: проблема хоста (xrdp не слушает/firewall).

## Пункты заказчика 01.12.2026 — выполнены в 1.11.0

Источник: `remotix.txt` (замечания после 1.10.0).

1. [x] **«О программе»: убрать ссылку на репозиторий, оставить автора.**
   `src/app.rs::show_about`: удалены `.website(...)` и `.website_label(...)`;
   остались автор, лицензия и версия.

2. [x] **RDP на Windows: двойной клик и правая кнопка.**
   Причина — второй аргумент `GestureClick::pressed/released` это `n_press`,
   а не номер кнопки. Теперь кнопка берётся из `current_button()`, маппинг
   вынесен в `gdk_button_bit()`, есть тест RIGHT/LEFT/MIDDLE и игнорирование
   колеса/боковых кнопок. Живой Windows-хост всё ещё нужен для финальной
   проверки.

3. [x] **Лог `decode error` + `function.rs:250`.**
   `SessionError::report()` печатает полную цепочку source; классификация
   `SessionErrorKind::Decode`, пропуск до 8 битых кадров, затем завершение
   с подробной ошибкой. Добавлен panic hook: место/причина паники попадают
   в журнал RDP, стандартный backtrace сохраняется.

4. [x] **Доменный администратор RDP.**
   `normalize_rdp_identity()` разбирает `DOMAIN\user`, UPN, отдельное поле
   домена; конфликтующие/смешанные формы отклоняются до NLA. Покрыто
   тестами down-level/UPN/separate/conflicting/mixed. Нужен живой Windows
   Server для подтверждения NLA и RC4.

5. [x] **Быстрое подключение как в Remmina.**
   Без FreeRDP: строка понимает `host`, `user@host`, URI `ssh://`, `rdp://`,
   `vnc://`, порт и IPv6. Используется общий `ConnectTarget::parse` /
   `connect_target`; совпавший профиль даёт сохранённые пароль/ключ/бастион.
   `quick_profile` удалён.

6. [x] **SFTP при входе local → su → root.**
   `src/ui/sftp_root.rs` — минимальный SFTP v3 клиент поверх exec-канала;
   `sudo -n`, `sudo -S` или `su -c` запускает OpenSSH `sftp-server`, панель
   открывается в `/root`. `SftpPanel` получил `Backend::{Sftp,Root}`;
   root-дескрипторы закрываются через `with_handle` даже при ошибке.
   Живой тест `root_sftp_reaches_root_directory` проходит.

7. [x] **SFTP: навигация и статус копирования как в Far/MC.**
   F5–F8, Tab/Enter/Backspace, Ctrl+R/C/V/Delete; F6/F7 — диалоги имени,
   F8 и перезапись — подтверждение. Прогресс с именем файла, процентами и
   байтами, throttling 10 Гц + финал; передачи потоковые по 64 КиБ.
   Копии не перезаписываются: `(копия)`, `(копия 2)`, …; удалённое сравнение
   без учёта регистра (ASCII и кириллица).

8. [x] **FreeRDP-совместимые функции RDP.**
   FreeRDP не добавлен. TLS-проверка включена по умолчанию по системным
   корням, отключение — явный per-profile `ignore_certificate`. RDPDR 0.7.0
   и RDPSND 0.9.0 вендорены: диск «Remotix Home» (только home_dir) и
   виртуальный PostScript-принтер «Remotix Printer» (spool в data_dir/prints).
   Каналы подключаются только при включённой переадресации.

9. [x] **Широкие растянутые переключатели.**
   У всех `GtkSwitch` (auto_reconnect, legacy_rdp, su_to_root, certificate,
   drives, printers) выставлен `halign=Start`; раскладка проверена скриншотом
   в Xvfb (SSH и RDP режимы).

## Ограничения 1.11.0
- RDPDR проверен wire-level юнит-тестами; живой Windows Server и реальные
  принт-серверы в среде агента недоступны. Пробрасывается один домашний
  каталог и один виртуальный PostScript-принтер; задания не отправляются на
  локальные принтеры автоматически, съёмные носители не пробрасываются.
- RDPDR volume information отдаёт статическую ёмкость (1 ТиБ / 512 ГиБ
  свободно), а не реальную статистику ФС. Lock/notify завершаются
  `EmptyResponse`; поведение с конкретными Windows не проверено.
- Root SFTP требует OpenSSH `sftp-server` и настроенного `sudo`/`su`; на
  нестандартных серверах возможны ограничения. Пароль root хранится
  зашифрованным в профиле.
- `NoopRdpsndBackend` объявляет ноль аудиоформатов; звук RDP не проверялся.
- Новые rdpdr/rdpsnd используют edition 2024 и заявляют rust-version 1.88;
  фактическая сборка проверена на Rust 1.99.1 (EL9 CI использует свой rustc).
- FreeRDP по-прежнему не используется; RDP остаётся на IronRDP.

## Ограничения 1.15.0
- Реального хоста РЕД ОС / GNOME Remote Desktop и Windows Server в среде
  агента нет: перехват Redirection/Set Error Info на лицензировании и
  активации, пропуск информационных редиректов, отказ без NLA, лимит двух
  передач, guard смены адреса и gating возможностей подтверждены
  синтетическими тестами; живой smoke xrdp проверяет TLS-подключение и
  интерфейс, но не handover/RDSTLS и не реальный EGFX-поток.
- Реальный CUPS и физический принтер в среде агента недоступны: печать
  проверена тестами с поддельными `lp`/`lpr` (успех, ошибка, тайм-аут,
  отсутствие CUPS, argv без shell); формат PostScript на конкретном
  принтере/драйвере требует проверки на целевом стенде.
- Отправка задания в CUPS синхронна в потоке RDP-сеанса и ограничена 5 с:
  при недоступном CUPS сеанс может кратковременно замедлиться на время
  ожидания; файл задания при этом сохраняется.
- Локальные live xrdp-тесты `connects_and_receives_frame` и
  `full_refresh_request_is_accepted_by_server` при поднятом xrdp падают на
  самоподписанном сертификате xrdp с `CA:TRUE` (`CAUsedAsEndEntity`) — это
  ограничение тестового сертификата, а не кода.

## Ограничения 1.14.1
- Реального хоста РЕД ОС / GNOME Remote Desktop в среде агента нет:
  message-channel AutoDetect, Stop без Payload, окно Bandwidth Measure и ответ
  `BandwidthMeasureResults` подтверждены детерминированным регрессионным тестом
  `connector_answers_message_channel_autodetect_in_every_phase` и синтетикой;
  живой xrdp smoke проверяет только TLS-подключение/интерфейс, не GNOME RD.
- Локальные live xrdp-тесты `connects_and_receives_frame` и
  `full_refresh_request_is_accepted_by_server` при поднятом xrdp в этой среде
  падают на самоподписанном сертификате xrdp с `CA:TRUE`
  (`CAUsedAsEndEntity`); это ограничение тестового сертификата, а не кода.
  `connects_with_standard_rdp_security` (legacy RC4) проходит.

## Ограничения 1.14.0
- Реальных хостов РЕД ОС с GNOME Remote Desktop, Windows Server и xrdp с EGFX
  в среде агента нет. Server Redirection/RDSTLS, Deactivation–Reactivate,
  AutoDetect и PinnedCertificateVerifier проверены юнит-тестами; живой
  xrdp-smoke подтверждает TLS-подключение, RDPDR/CLIPRDR и отображение
  компактного оверлея, но VNC-сессия xrdp в контейнере без рабочего стола
  показывает чёрный экран и не проверяет реальный графический поток/handover.
- PinnedCertificateVerifier принимает только точный SHA-256 сертификата цели
  из Server Redirection PDU; handshake-подпись проверяется crypto provider
  rustls. Если целевой сервер предъявит другой сертификат (балансировщик,
  перевыпуск), передача сеанса будет отклонена — это намеренная защита.
- Перенаправление до завершения NLA не выполняется (защита от использования
  клиента как участника балансировки); поддерживается только передача уже
  аутентифицированной сессии на тот же компьютер, не более двух раз.
- `vendor/` и `vendor.tar.zst` не пересобирались: `ironrdp-pdu 0.11.1` и
  `sha2 0.11` уже входили в них транзитивно; изменились только прямые
  зависимости в Cargo.toml/Cargo.lock.
- GTK 4.4: API ограничены `gtk4/v4_4`, CSS без `:focus-visible` и других
  селекторов 4.6+; визуальная проверка — GTK 4.12 в контейнере, EL9 CI
  собирает на GTK 4.6. Проверки на реальном GTK 4.4 не было.

## Ограничения 1.13.0
- Реальные хост РЕД ОС и Windows Server в среде агента отсутствуют. EGFX
  проверен сборкой и юнит-тестами (наборы возможностей, подтверждение,
  RawDvcMessage, apply_rgba32/blit с курсором); поведение с настоящим
  Windows-сервером, включая декодирование RemoteFX/ClearCodec/RFX Progressive
  и реальную плавность, требует проверки на стенде. Legacy xrdp по-прежнему
  покрывает fallback-путь без EGFX.
- AVC/H.264 не поддерживается: все наборы возможностей рекламируются с
  AVC_DISABLED, AvcRefused логирует нарушение и не рисует кадр.
- MSRV 1.94 из-за `ironrdp-egfx 0.5.1`/`ironrdp-dvc 0.10.1`/`ironrdp-core
  0.3.1`; проверено на rustc 1.99.1 (Docker/EL9 chroot через rustup stable).
  Для сборки из исходников на РЕД ОС нужен Rust 1.94+, готовый RPM из CI
  собирается в EL9 и Rust на целевой машине не требует.
- GTK 4.4: API ограничены фичей `gtk4/v4_4`, в CSS нет `:focus-visible` и
  других селекторов 4.6+; визуальная проверка выполнялась в контейнере
  (GTK 4.12), EL9 CI собирает на GTK 4.6. Проверки на реальном GTK 4.4 не
  было.

## Ограничения среды агента

### Текущая среда (04.12.2026)
- Хост Windows, репозиторий `C:\Users\U\Documents\Проект по умолчанию\remotix`.
  Linux-сборка/тесты выполняются в контейнере `remotix-live` (репозиторий в
  `/work`). Если контейнера нет — создать заново, поставить
  libgtk-4-dev/libssl-dev и распаковать vendor.
- После перезапуска Docker Desktop контейнер мог остановиться (exit 137), а
  sshd внутри — не подняться. Запуск:
  `docker start remotix-live` и `/usr/sbin/sshd -p 2222` (в контейнере).
- Локально на Windows работают `cargo fmt --check` и
  `cargo metadata --no-deps --locked --offline`; полноценная сборка требует
  Linux + GTK4.
- Живой sshd для тестов (при поднятом контейнере): 127.0.0.1:2222,
  пользователь `tester`, пароль `secret`, PasswordAuthentication yes,
  AllowTcpForwarding yes (как в CI). Имена переопределяются
  `REMOTIX_SSH_TEST_HOST/PORT/USER/PASSWORD/KEY`.
- Гейт в Linux-контейнере:
  ```sh
  cargo fmt --check
  cargo clippy --locked --all-targets -- -D warnings
  cargo test --locked
  REMOTIX_SSH_TEST_USER=tester REMOTIX_SSH_TEST_PASSWORD=secret \
    cargo test --locked --bin remotix ssh_forward::live_tests -- --ignored
  REMOTIX_TEST_ROOT_PASSWORD=rootsecret \
    cargo test --locked --bin remotix root_sftp_reaches_root_directory -- --ignored
  PATH=/tmp/cargo-deny/bin:$PATH cargo deny check
  ```
- `cargo-deny` на Windows офлайн не видит yanked-статусы — это warning, а не
  ошибка; авторитетен CI с сетью.
- `gh` может отсутствовать. GitHub API — через токен из `git credential fill`
  (`protocol=https`, `host=github.com`); токен не печатать. Релиз и ассеты
  создаёт tag-пайплайн; release notes можно заранее создать/поправить API.
- Старые заметки про локальный rustc/GTK/Xvfb (если Docker недоступен):

- rustc/cargo можно поставить локально (rustup, static.rust-lang.org доступен);
  GTK4-заголовки ставятся без root: apt-get download libgtk-4-dev + цепочка
  зависимостей, dpkg -x в ~/gtkroot, PKG_CONFIG_PATH на
  ~/gtkroot/usr/lib/x86_64-linux-gnu/pkgconfig. Линковка — RUSTFLAGS
  "-L ~/gtkroot/usr/lib/x86_64-linux-gnu", запуск — LD_LIBRARY_PATH туда же.
  GTK4 4.18 (trixie) собирает проект без ошибок.
- Скриншоты UI: Xvfb (apt-get download xvfb xauth x11-apps x11-utils xdotool
  libxdo3 libxtst6 → ~/gtkroot), GSK_RENDERER=cairo (GL в Xvfb рисует пустые
  окна), REMOTIX_MASTER_PASSWORD=test, xwd -id <окно> + scripts/xwd2png.py
  (XWD = 25 полей, bpp 24/32, пиксели после header_size + ncolors*12).
  Значки Adwaita не грузятся (нет pixbuf-SVG) — это артефакт песочницы.
- vendor/ (386 крейтов) распаковывается packaging/ci/unpack-vendor.sh; сборка
  офлайн через .cargo/config.toml. Диск: target/ ~5 ГБ — следить за местом.
