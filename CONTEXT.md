# CONTEXT — Remotix

Живой документ проекта: архитектура, принятые решения, статус задач.
Хранится в репозитории, а не в песочнице агента (песочница эфемерна).

> Для нового сеанса/агента: начинай с этого файла. Здесь текущий релиз,
> принятые решения, открытые пункты и особенности среды — не нужно
> перечитывать весь код и заново выяснять, что уже сделано.

## Проект
- github.com/flytimopheev-sketch/remotix (MIT, ветка main).
- Клиент удалённого доступа для РЕД ОС: SSH, RDP, SFTP, VNC. Rust + GTK4, офлайн.
- Последний опубликованный релиз: **v1.10.0** (01.12.2026, коммит `694e8ae3`),
  RPM прикреплены к GitHub Release; CI run #140 — success.
- В 1.10.0 вошли: `d4bbe314` (RDP-мышь/RC4-подсказка/автологин, SFTP-вход),
  `e8352519` (импорт `~/.ssh/config`: ProxyJump, keepalive, forwards; поля
  профиля), `3dbe28b3` (переадресация L/R/D + SOCKS5, автопереподключение,
  две панели), `694e8ae3` (версия 1.10.0, CHANGELOG/spec/README).
- `main` синхронизирован с `origin/main`, рабочее дерево чистое.

## Стек
- Rust + gtk4-rs; рендер cairo ImageSurface, BgrA32 (совместим с cairo ARgb32 на LE).
- RDP: вендоренный IronRDP в third_party/ (pdu, session, connector, graphics).
  ironrdp-core не вендорен (crates.io), реэкспортится через `pub use ironrdp_core::*`.
  **FreeRDP не используется** — только чистый Rust.
- SSH: libssh2 (crate `ssh2`); SFTP — подсистема SFTP; терминал VTE
  (динамически) или упрощённый TextView.
- TLS: rustls. NLA/CredSSP: sspi (+ KDC по TCP/UDP/HTTP). Хранение: aes-gcm + argon2.
- Офлайн-сборка: vendor.tar.zst + packaging/ci/unpack-vendor.sh.

## Ключевые места кода
- src/protocols/rdp.rs — соединение, ввод, кадры, CLIPRDR.
  - connect_with(credssp, tls, legacy); security_modes() — лестница попыток.
  - extract_tls_server_public_key() — DER RSAPublicKey для CredSSP pubKeyAuth.
  - send_key — fast-path. send_mouse/send_wheel — см. решения №1, 6, 7 ниже.
  - write_input_frame → secure_outgoing_frame → queue_input → flush_outgoing.
  - flush_outgoing пишет в нижележащий поток (Framed не реализует io::Write),
    WouldBlock — не ошибка, остаток уходит на следующем шаге.
- src/ui/rdp_viewer.rs — DrawingArea в Overlay; Motion/GestureClick/Scroll;
  map_coordinates → rdp_screen::map_point.
- src/rdp_screen.rs — ScaleMode (Fit/OneToOne/Stretch), geometry(), map_point().
- src/protocols/ssh.rs — SshConnection: TCP → kex → auth (agent/ключ/пароль),
  known_hosts, бастион, keepalive.
- src/protocols/ssh_forward.rs — ForwardEngine L/R/D, SOCKS5 CONNECT,
  unit-тесты и живые тесты (`#[ignore]`, нужен sshd).
- src/ui/terminal.rs — поток SSH-сессии (libssh2 в одном потоке), recording,
  keepalive/автопереподключение, интеграция переадресации, split/unsplit.
- src/ui/main_window.rs — вкладки и TerminalSplit, меню «Терминал», restore.
- src/import/ssh_config.rs — импорт ~/.ssh/config в два прохода, ProxyJump.
- src/models/profile.rs — SshOptions (keepalive, reconnect, forwards),
  SshForward (parse/render), RdpOptions.
- src/ui/profile_editor.rs — поля профиля; add_field() раскладывает Grid.
- src/ui/sftp_tab.rs / sftp_client.rs — SFTP-панели, F5–F8, Tab/Enter/Backspace.
- third_party/ironrdp-session/src/active_stage.rs:
  - process_fastpath_input(image, events) — кодирует ввод И рисует курсор вimage.
  - secure_outgoing_frame: при security == None (TLS/NLA) — no-op.
  - ActiveStageOutput: ResponseFrame, GraphicsUpdate, PointerBitmap/Position/Hidden/Default,
    Terminate, DeactivateAll, MultitransportRequest, AutoDetect.
- DecodedImage::move_pointer / update_pointer — **pub(crate)**, из приложения недоступны.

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
15. **SFTP** — работает по подсистеме SFTP и логинится основным SSH-пользователем;
    режим su-root для файлов НЕ поддержан (см. открытый п. 6). SCP отдельно не
    реализован — только SFTP.
16. **RDP-сертификат** — TLS-проверка сейчас отключена всегда
    (`NoCertificateVerification`), отдельной галочки нет (см. открытый п. 8).
    При добавлении опции сделать поведение явным и не ломать NLA pubKeyAuth.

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

## Журнал 26.11–01.12.2026
- `d4bbe314`: RDP-мышь, подсказка RC4/xrdp, автологин, SFTP-вход.
- `e8352519`: импорт ~/.ssh/config (ProxyJump в два прохода, ServerAliveInterval,
  forwards), поля SshOptions в профиле, редактор.
- `3dbe28b3`: ssh_forward.rs (L/R/D, SOCKS5), keepalive, reconnect, split panes,
  живые тесты, docs, deny RUSTSEC-2026-0620 (AVX-512 не включается на EL9).
- `694e8ae3`: релиз 1.10.0, версия в Cargo.toml/lock/spec/README, CHANGELOG.
- CI #138/#139/#140 — success; 350 passed, 6 ignored (на 01.12.2026).

## Статус задач
- [x] 1.9.1: убран TS_SECURITY_HEADER + строгий тест. CI зелёный, релиз опубликован.
- [x] NLA pubKeyAuth (a0b2822cf): ключ берётся из сертификата сервера.
- [x] Share Data Header в slow-path (a0b2822cf).
- [x] CLIPRDR, качество, полный экран (a00e06965).
- [x] 1.9.3 (2026-11-21): **мышь RDP починена полностью** — программный
      рендеринг курсора (решение 8) + image_dirty (решение 9) + скрытый
      локальный курсор (решение 10) + обновлённое оформление. Локальная
      проверка: cargo test 330/330, clippy -D warnings, fmt --check, скриншоты
      UI в Xvfb (светлая/Cosmic, диалог профиля). Оформление зафиксировано в
      CHANGELOG/spec/metainfo. Релиз-подтверждение на живом xrdp — за
      пользователем.
- [x] 1.10.0 (01.12.2026): RDP-мышь (оверлей), подсказка RC4, автологин xrdp,
      SFTP-вход; импорт ~/.ssh/config; L/R/D + SOCKS5; keepalive,
      автопереподключение; две панели; документация; релиз и RPM.
      CI: #140 success (тег), #139 success (main).
- [ ] Открытые пункты заказчика от 01.12.2026 — см. следующий раздел.
- [ ] Аппаратный курсор GTK (отрисовка PointerBitmap через gdk::Cursor) —
      возможное будущее улучшение: курсор двигался бы без перерисовки кадра.
      Сейчас не нужно: программный курсор обновляется в момент ввода.
- [ ] 10.252.1.66:3389 — ECONNREFUSED: проблема хоста (xrdp не слушает / firewall).

## Открытые пункты заказчика (01.12.2026)

Источник: `remotix.txt` (замечания после 1.10.0). `[ ]` — не начато.

1. [ ] **«О программе»: убрать ссылку на репозиторий, оставить автора.**
   Заказчик: «в О приложении убрать репозиторий проекта, оставить только автора».
   `src/app.rs::show_about`: удалить `.website(...)` и `.website_label(...)`
   (строки ~540–541); авторы уже заданы.

2. [ ] **RDP на Windows: не работают двойной клик и правая кнопка.**
   Заказчик: «При подключении по rdp на windows-хосты не работает двойное
   нажатие мышки, а также правая кнопка мышки».
   Ввод идёт fast-path MousePdu; `send_mouse`/`mouse_flags` уже умеют RIGHT
   (кнопка 3 → MOUSE_RIGHT) и DOWN/UP без MOVE. Проверить: приходит ли
   `GestureClick` для button=3 (`set_button(0)`), не съедает ли событие
   контекстное меню/жест, отправляется ли MOVE перед DOWN, не теряется ли
   второй клик серии. Нужен живой Windows-хост и лог отправленных PDU;
   добавить юнит-тест RIGHT/DOWN/UP и двойную пару.

3. [ ] **В логе `decode error` + `/rustc/.../library/core/src/ops/function.rs:250`.**
   Заказчик: «В логе пишет decode error /rustc/.../library/core/src/ops/function.rs:250».
   Это место — паника внутри замыкания (`FnOnce::call_once`), а не обязательно
   декодер. Нужен полный лог с текстом паники и `RUST_BACKTRACE=1`.
   Смотреть `src/protocols/rdp.rs::run` (decode_errors/rdp_warn) и замыкания
   таймеров в `rdp_viewer.rs`; проверить границы кадра/курсора.

4. [ ] **Некоторые хосты не пускают под доменным администратором.**
   Заказчик: «На некоторые хосты не подключается под доменным паролем
   администратора».
   Сейчас `Credentials::UsernamePassword { username, password }` + отдельное
   поле `domain`. Если логин введён как `DOMAIN\user` или `user@domain`, а
   поле домена пустое/заполнено — NLA может собрать неверный principal.
   Нормализовать: разбирать `DOMAIN\user`/UPN, не дублировать домен, проверить
   `INFO_AUTOLOGON`; нужен тест на Windows Server с NLA и RC4.

5. [ ] **Быстрое подключение как в Remmina.**
   Заказчик: «Посмотри как сделано подключение в Remmina, какая технология,
   и сделай тут тоже легкое быстрое подключение».
   Remmina = GTK3 + FreeRDP (C) + плагины; у нас осознанно IronRDP (чистый
   Rust), FreeRDP не используется. Не менять RDP-движок; улучшать UX: строка
   `user@host`, URI `ssh://`/`rdp://`, выбор протокола/порта, недавние.
   Текущий `quick_entry` понимает только `user@host` (SSH) — расширить и
   переиспользовать `connect_target`/`--connect`.

6. [ ] **SFTP при двухступенчатом входе (local → su → root).**
   Заказчик: «SFTP работает по принципу если в ssh-подключниях прописан
   локальный пароль? А если у меня сначала под локальным заходишь а затем еще
   root пароль нужен, потому что иначе файлы нельзя перекидывать».
   Сейчас SFTP логинится основным SSH-пользователем и не выполняет `su`.
   Файлы root недоступны, если у local-пользователя нет прав. Варианты:
   отдельный root-профиль/ключ; `sudo`-обёртка sftp-server через exec-канал
   (сложно: пароль sudo до старта SFTP); NOPASSWD; изменить права. Решение
   принять с заказчиком; в UI явно писать, какой пользователь у SFTP.

7. [ ] **SFTP: навигация и статус копирования как в Far/MC.**
   Заказчик: «в SFTP-подключении нет горячих клавиш, нет навигации, как
   допустим в обычных командерах, чтобы при копировании было видно статус
   как в far, mc».
   F5–F8/Tab/Enter/Backspace уже есть, но F6/F7 создают `<name>.renamed` и
   `new-folder` без диалога; копирование не показывает прогресс/очередь/ошибки,
   нет подтверждения перезаписи. Добавить диалоги имени, прогресс-бар/статус
   (байты, скорость, текущий файл), очередь и overwrite-политику.
   Смотреть `src/ui/sftp_tab.rs`, `ToSftp`/`ToUi`, `sftp_client.rs`.

8. [ ] **FreeRDP-совместимые функции RDP.**
   Заказчик: «Какая версия freerdp используется? кнопка или галочка
   Игнорировать сертификат, нужен проброс домашней папки, подключение
   принтера, то есть там откуда я запускаю remotix установлены принтеры,
   должен пробросить эти принтеры, как в программе FreeRDP».
   FreeRDP не используется (IronRDP). `redirect_drives`/`redirect_printers`
   в RdpOptions импортируются из Remmina/.rdp, но в соединении НЕ реализованы:
   нужен RDPDR (static virtual channel) + printer/drive PDUs — крупная задача.
   «Игнорировать сертификат»: TLS-проверка уже отключена всегда
   (`NoCertificateVerification`); галочки нет. Сделать опцию явной (решить,
   проверять ли по умолчанию) и не ломать NLA pubKeyAuth. Проброс домашней
   папки = drive redirection (RDPDR), принтеры = printer redirection; без
   RDPDR это не «включить флагом».

9. [ ] **Широкие растянутые переключатели в редакторе профиля.**
   Заказчик: «Ползунки Авто-переподключение, разрешить незащищенный RDP и тд
   широкие растянутые».
   `GtkSwitch` в `add_field` попадает в Grid-колонку с fill и растягивается.
   Задать `set_halign(Align::Start)`/`set_valign(Align::Center)` для
   `auto_reconnect`, `legacy_rdp`, `su_to_root` и остальных Switch; проверить
   скриншотом в Xvfb.

## Ограничения среды агента

### Текущая среда (01.12.2026)
- Хост Windows, репозиторий `C:\Users\U\Documents\Проект по умолчанию\remotix`.
  Docker Desktop на 01.12.2026 не был запущен; Linux-сборка/тесты выполняются
  в контейнере `remotix-live` (репозиторий в `/work`). Если контейнера нет —
  создать заново, поставить libgtk-4-dev/libssl-dev и распаковать vendor.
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
    cargo test --locked -- --ignored ssh_forward::live_tests
  cargo deny check
  ```
- `cargo-deny` на Windows офлайн не видит yanked-статусы — это warning, а не
  ошибка; авторитетен CI с сетью.
- `gh` не установлен. GitHub API — через токен из `git credential fill`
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
- vendor/ (372 крейта) распаковывается packaging/ci/unpack-vendor.sh; сборка
  офлайн через .cargo/config.toml. Диск: target/ ~5 ГБ — следить за местом.
