Name:           remotix
Version:        1.15.0
Release:        1%{?dist}
Summary:        Клиент удалённого доступа (RDP/SSH) для РЕД ОС
License:        MIT
URL:            https://github.com/flytimopheev-sketch/remotix
Source0:        %{name}-%{version}.tar.gz
# Tarball с зависимостями crates.io: cargo vendor vendor (готовится один раз
# на машине с интернетом), чтобы сборка на РЕД ОС шла полностью офлайн.
Source1:        %{name}-vendor-%{version}.tar.gz

# Отдельный debuginfo-пакет не нужен: бинарник и так небольшой.
%global debug_package %{nil}

BuildRequires:  gcc
BuildRequires:  cargo
BuildRequires:  rust
BuildRequires:  pkg-config
BuildRequires:  gtk4-devel
BuildRequires:  openssl-devel
BuildRequires:  sqlite-devel
# Примечание: VTE для GTK4 в сборке не нужен — терминал подгружает
# libvte-2.91-gtk4.so.0 динамически (libloading) и работает без него.
# Примечание: freerdp-devel больше не нужен — RDP через IronRDP (чистый Rust,
# все зависимости вендорятся в vendor/). Системный openssl используется только
# для libssh2; rustls (ring) для RDP-канала — полностью офлайн.

Requires:       gtk4
# rustls проверяет TLS-сертификат RDP-сервера по системному CA bundle.
# Без этого пакета на минимальной РЕД ОС подключение к Windows/ xrdp падает
# ещё до проверки сертификата сервера.
Requires:       ca-certificates
# libssh2 собирается статически из vendor/libssh2-sys и входит в бинарник,
# поэтому отдельный системный пакет libssh2 в рантайме не требуется.
# VTE для GTK4 опционален: с ним SSH-терминал получает полную эмуляцию
# (ANSI, vim/htop), без него используется встроенный упрощённый терминал.
Recommends:     vte291-gtk4
# Для печати из RDP-сеанса нужны lp/lpr из CUPS; без них задания остаются
# в ~/.local/share/remotix/prints как PostScript для ручной печати.
Recommends:     cups-client

%description
Единый интерфейс для подключения к удалённым рабочим столам и серверам
по протоколам RDP и SSH, аналог Remmina/RustDesk. Работает полностью
офлайн, без облака и телеметрии. Учётные данные хранятся зашифрованными
(Argon2id + AES-256-GCM). SSH-терминал использует VTE для GTK4, если он
установлен в системе, иначе — встроенный упрощённый терминал.

%prep
rm -rf %{_builddir}/%{name}-%{version}
mkdir -p %{_builddir}/%{name}-%{version}
tar -xzf %{SOURCE0} -C %{_builddir}/%{name}-%{version} --strip-components=1
tar -xzf %{SOURCE1} -C %{_builddir}/%{name}-%{version}
cp %{_sourcedir}/Cargo.lock %{_builddir}/%{name}-%{version}/Cargo.lock 2>/dev/null || true
chmod -Rf a+rX,u+w,g-w,o-w %{_builddir}/%{name}-%{version}

%build
cd %{_builddir}/%{name}-%{version}
cargo build --release --offline

%install
cd %{_builddir}/%{name}-%{version}
install -Dm755 target/release/remotix %{buildroot}%{_bindir}/remotix
install -Dm644 packaging/remotix.desktop %{buildroot}%{_datadir}/applications/remotix.desktop
install -Dm644 resources/icons/remotix.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/remotix.svg
install -Dm644 packaging/remotix.metainfo.xml %{buildroot}%{_datadir}/metainfo/remotix.metainfo.xml
install -Dm644 LICENSE %{buildroot}%{_datadir}/licenses/%{name}/LICENSE

%files
%license %{_datadir}/licenses/%{name}/LICENSE
%{_bindir}/remotix
%{_datadir}/applications/remotix.desktop
%{_datadir}/icons/hicolor/scalable/apps/remotix.svg
%{_datadir}/metainfo/remotix.metainfo.xml

%changelog
* Fri Dec 25 2026 Remotix Team <flytimopheev@gmail.com> - 1.15.0
- RDP: задания виртуального принтера отправляются в локальный CUPS через
  lp/lpr без shell, тайм-аут 5 с, очередь REMOTIX_PRINTER, spool при ошибке
  или отсутствии CUPS; добавлен Recommends cups-client
- RDP: Server Redirection и Set Error Info перехватываются также на этапе
  активации; информационные редиректы пропускаются, без NLA — отказ
- RDP: SurfaceCommands, BitmapCodecs и FrameAcknowledge только при непустых
  кодеках; ошибка финализации показывает неожиданный PDU
- Безопасность: IronRDP-only, RC4 только явным разрешением, TLS-проверка,
  handover после NLA не более двух раз с pinned SHA-256; Rust 2021 и GTK 4.4
* Thu Dec 24 2026 Remotix Team <flytimopheev@gmail.com> - 1.14.1
- RDP: исправлено подключение к GNOME Remote Desktop в РЕД ОС и
  FreeRDP-совместимым серверам — AutoDetect на message channel во всех фазах
  connector, обязательный Bandwidth Measure Results на Stop
- RDP: Stop без Payload корректно декодируется в ironrdp-pdu 0.11.1;
  восстановлен BasicSecurityHeader расшифрованного AutoDetect в RC4
- Безопасность: IronRDP-only, RC4 только явным разрешением, TLS-проверка и
  ограничения передачи сеанса сохранены; Rust 2021 и GTK 4.4 без изменений
* Wed Dec 23 2026 Remotix Team <flytimopheev@gmail.com> - 1.14.0
- RDP: Server Redirection + RDSTLS после NLA, до двух передач на тот же
  компьютер с закреплением сертификата цели по SHA-256
- RDP: Deactivation-Reactivation без обрыва, обработка служебных PDU
  лицензирования xrdp/FreeRDP и AutoDetect (устранено «сервер закрыл соединение»)
- RDP: компактный индикатор только со скоростью и кадрами/с; удалены панель
  масштаба, журнала и Ctrl+Alt+Del, поле и команда Ctrl+Alt+Del
- Интерфейс: новый векторный логотип, чистая шапка без кнопки «Новый профиль»
  и поиска; поиск перенесён над списком профилей
- Сборка: прямые зависимости ironrdp-pdu 0.11.1 и sha2 0.11 (уже в vendor/)
* Thu Dec 17 2026 Remotix Team <flytimopheev@gmail.com> - 1.13.0
- RDP: графический конвейер EGFX (MS-RDPEGFX) — RemoteFX, Planar, ClearCodec,
  RFX Progressive и Alpha; подтверждённые возможности сверяются с предложенными
- RDP: меньше задержек — убраны полное сравнение и лишние копии кадра, кадр
  отправляется только по изменению, опрос UI 4 мс и объединение кадров
- Интерфейс: редизайн в духе MyXterm и Quasar, тема «Графит (тёмная)» по умолчанию
- Сборка: MSRV Rust 1.94 из-за ironrdp-egfx; обновлён vendor.tar.zst
* Fri Dec 11 2026 Remotix Team <flytimopheev@gmail.com> - 1.12.1
- RDP: полный экран только для окна удалённой сессии, главное окно не затрагивается
- RDP: явное доверие TLS-сертификату по кнопке с сохранением в профиле
- RDP: переадресация домашней папки включена по умолчанию (отключается в профиле)
- RPM: добавлена зависимость ca-certificates для проверки TLS-сертификата
- Безопасность: serde_json 1.0.157 (RUSTSEC-2026-0649, -0650, -0659)
* Tue Dec 08 2026 Remotix Team <flytimopheev@gmail.com> - 1.12.0
- RDP: полный экран, Ctrl+Alt+Enter и запрос разрешения текущего монитора
- RDP: Refresh Rect и автоперерисовка против чёрного экрана и «TLS 0 к/с»
- RDP: исправлен буфер обмена, подсказка про TLS-сертификат, индикатор «кадр/с»
- SFTP: переключение на root в открытой сессии, панель F2-F10, просмотр и правка
- Сниппеты: десять практичных примеров при первом запуске
- Терминал: Ctrl+Shift+C копирует выделенный фрагмент
- Диагностика: logs/crash.log с backtrace и перехват падений RDP/SFTP
* Fri Dec 04 2026 Remotix Team <flytimopheev@gmail.com> - 1.11.0
- RDP: переадресация домашнего каталога и виртуального PostScript-принтера
- RDP: проверка TLS-сертификата по системным корням, явное отключение в профиле
- RDP: исправлены правая кнопка и двойной клик, вход доменного администратора
- RDP: понятные ошибки декодирования вместо ссылки на function.rs:250
- SFTP: работа от root через sudo/su, горячие клавиши Far/MC и прогресс передачи
- Быстрое подключение: host, user@host и URI ssh://, rdp://, vnc://
- «О программе»: только автор, без ссылки на репозиторий
* Tue Dec 01 2026 Remotix Team <flytimopheev@gmail.com> - 1.10.0
- SSH: переадресация портов L/R/D и SOCKS5-прокси из профиля
- SSH: импорт ~/.ssh/config с ProxyJump, ServerAliveInterval и форвардами
- SSH: автопереподключение после обрыва и keepalive
- SSH: разделение терминала на две панели (Ctrl+Shift+D)
- RDP: мышь, колесо и автологин для xrdp/РЕД ОС; подсказка про RC4
- SFTP: вход по ключу/агенту/паролю и корректная ошибка подключения
* Fri Nov 21 2026 Remotix Team <flytimopheev@gmail.com> - 1.9.3
- RDP: включён программный рендеринг курсора — указатель удалённой сессии
  рисуется библиотекой в кадровый буфер и виден всегда (1.9.2 держал
  pointer_software_rendering=false, и курсора не было нигде)
- RDP: локальный курсор GTK над удалённым экраном скрыт — дубликатов не остаётся
- RDP: кадр с курсором уходит в UI сразу после ввода, не дожидаясь ответа
  сервера (флаг image_dirty) — курсор не замирает на простаивающем столе
- RDP: регрессионный тест курсора без сети (цветной указатель + ввод мыши)
- Оформление: скруглённые кнопки/поля, пилюли протоколов, карточка быстрого
  подключения, плавающая панель RDP, пилюля качества, скруглённые вкладки и
  строки SFTP
* Fri Nov 20 2026 Remotix Team <flytimopheev@gmail.com> - 1.9.2
- RDP: курсор рисуется в кадре — ввод указателя идёт через
  ActiveStage::process_fastpath_input, а не мимо него вручную собранным кадром
- RDP: колесо крутит на 120 единиц за щелчок (WHEEL_DELTA), дробный dy не теряется
- RDP: NLA pubKeyAuth, TLS leftover, CLIPRDR, качество соединения, полный экран
- CONTEXT.md: архитектура, принятые решения, статус задач
* Wed Nov 18 2026 Remotix Team <flytimopheev@gmail.com> - 1.9.1
- RDP: исправлен ввод мыши по TLS/NLA — убран лишний TS_SECURITY_HEADER
  из slow-path кадра: сервер читал numEvents=0 и игнорировал события
- Строгий тест разбора TS_INPUT_PDU_DATA по структуре кадра
* Mon Nov 16 2026 Remotix Team <flytimopheev@gmail.com> - 1.9.0
- Сниппеты с параметрами {{имя}} и {{имя:по умолчанию}} + 9 тестов
- Встроенные expect-паки: отпечаток хоста, sudo, парольная фраза, APT + 6 тестов
- Импорт инвентаря Ansible (INI): группы, :vars, :children + 10 тестов
* Mon Nov 16 2026 Remotix Team <flytimopheev@gmail.com> - 1.8.0
- RDP: режимы масштаба экрана — вписать / 1:1 / растянуть, кнопка в панели
- RDP: кнопка полного экрана в просмотрщике
- Геометрия просмотра вынесена в rdp_screen + 9 unit-тестов
- Координаты мыши считаются по выбранному режиму масштаба
* Mon Nov 16 2026 Remotix Team <flytimopheev@gmail.com> - 1.7.4
- RDP: исправлена мышь — клики не доходили до сервера из-за флага PTRFLAGS_MOVE
- RDP: MOVE ставится только для перемещения (MS-RDPBCGR), клик = BUTTON|DOWN
- RDP: точное сообщение при требовании NLA (CredSSP) вместо подсказки про RC4
- RDP: при выключенном NLA предлагается включить его; видна причина отказа NLA
- Сборка ошибки RDP вынесена в connection_error_message + unit-тесты
* Mon Nov 16 2026 Remotix Team <flytimopheev@gmail.com> - 1.7.3
- Смена мастер-пароля: перешифровка сниппетов и expect-правил, одна транзакция,
  ошибка вместо паники на повреждённом шифротексте
- Терминал без VTE: CSI r сбрасывает область прокрутки (семантика xterm)
- RDP: serde-дефолты буфера обмена совпадают с Default (старые профили)
- Экспорт журнала в CSV: экранирование «;», кавычек и переводов строк
- Санитайзер логов: маскирование кириллических ключей в верхнем регистре
- 60+ новых unit-тестов: эмулятор терминала, настройки, XDG-пути, смена пароля
- Объявлен MSRV: rust-version = 1.88
* Thu Nov 12 2026 Remotix Team <flytimopheev@gmail.com> - 1.7.2
- RDP: перепаковка bitmap-строк с padding (xrdp) — без диагональных полос
- RDP: правильный порядок каналов BGRA для cairo (ARgb32)
- RDP: диалог учётных данных, ранняя проверка логина, без дублей ошибок
- RDP: NLA через HYBRID без HYBRID_EX (совместимость с xrdp/РЕД ОС)
- RDP: маска кнопок мыши, перетаскивание, колесо и фокус клавиатуры
- RDP: одиночный битый кадр не обрывает сессию (до трёх подряд)
- Группы: созданная группа сразу видна в боковой панели
- SSH: запасной терминал без VTE поддерживает полноэкранные приложения
- Регрессионный тест bitmap-обновлений с дополненной шириной строки
* Mon Nov 09 2026 Remotix Team <flytimopheev@gmail.com> - 1.7.1
- RDP: license exchange без сертификата в Server License Request
  (xrdp security_layer=rdp, Windows «Уровень безопасности: RDP»)
- RDP: исправлена endianness ключа в проприетарном сертификате
- Регрессионные тесты для fallback-ключа и проприетарного сертификата
- Безопасность: обновлён libsqlite3-sys до SQLite 3.54.1 (RUSTSEC-2026-0459)
* Tue Nov 03 2026 Remotix Team <flytimopheev@gmail.com> - 1.7.0
- SSH-бастионы (jump host) через channel_direct_tcpip
- Автоответы на вывод терминала (expect-правила с * и ?)
- Запись SSH-сессий в формате script(1)/scriptreplay(1)
- Сниппеты команд SSH-терминала с шифрованным хранением
- Сводка журнала: итоги, период и топ-5 профилей
- Восстановление открытых вкладок после разблокировки
- Генератор паролей и палитры терминала
- Запуск по ссылке: --connect и URI ssh://, rdp://, vnc://
- Проверка доступности узла, Wake-on-LAN и метрики SSH-хоста
- Импорт подключений из CSV, группы профилей и фильтр по тегам
- RPM: libssh2 статически встроен, системная зависимость убрана
- libz-sys 1.1.31: устранён RUSTSEC-2026-0418
* Tue Oct 27 2026 Remotix Team <flytimopheev@gmail.com> - 1.6.0
- SSH: строгая проверка ключа хоста, диалог с SHA256-отпечатком, запрет
  изменённых ключей, безопасное дополнение known_hosts
- SSH: тайм-ауты подключения и рукопожатия, keepalive для долгих сеансов
- Секреты: скрытие в Debug, затирание памяти, очистка при блокировке
- Импорт профилей из ~/.ssh/config, Remmina, файлов .rdp и JSON Remotix
- Предпросмотр импорта с числом добавляемых/пропущенных и причинами
- Защита от дублей по протоколу, хосту, порту и логину; пароли не
  импортируются и не экспортируются
* Fri Oct 23 2026 Remotix Team <flytimopheev@gmail.com> - 1.5.8
- SFTP: одиночный щелчок только выделяет, вход — двойным щелчком или Enter
- Список профилей: одиночный щелчок выбирает профиль, подключение — двойным
- SFTP: после перехода выделяется «..», выделение не застревает
- SFTP: имя выделенного каталога читается (белым по синему)
- Включены исправления 1.5.7: вход по ключу/ssh-agent, стабильные переходы,
  пути Windows, завершение потока при закрытии вкладки
* Fri Oct 23 2026 Remotix Team <flytimopheev@gmail.com> - 1.5.7
- SFTP: вход по ключу и через ssh-agent — те же способы, что у терминала
- SFTP: список не пересоздаётся каждые 300 мс, двойной щелчок по каталогу
  и прокрутка работают; команды обрабатываются сразу
- SFTP: распознаются абсолютные пути Windows (C:/…, C:\…) для OpenSSH
- SFTP: закрытие вкладки завершает фоновый поток и SSH-сессию
* Fri Oct 23 2026 Remotix Team <flytimopheev@gmail.com> - 1.5.6
- RDP: подключение к RC4-серверам с сертификатом длиннее 1024 байт
  (проприетарные ключи RSA-4096 и цепочки X.509)
- RDP: поддержка certChainVersion 2 — ключ берётся из последнего
  (терминального) сертификата цепочки
* Fri Oct 23 2026 Remotix Team <flytimopheev@gmail.com> - 1.5.5
- RDP: поддержка Standard RDP Security (RC4) — запасной режим для серверов
  без TLS/NLA (xrdp с security_layer=rdp, старые версии Windows)
- RDP: шифруются Client Info, лицензирование, slow-path/fast-path PDU,
  ввод мыши и клавиатуры; IronRDP собран из third_party/
* Fri Oct 23 2026 Remotix Team <flytimopheev@gmail.com> - 1.5.4
- SFTP: вход в каталоги на серверах, не сообщающих тип объекта в атрибутах
  (проверка по opendir, канонизация пути через realpath)
- SFTP: верные значки папок и сортировка «сначала каталоги» на таких серверах
- RDP: уточнённое сообщение для серверов только со Standard RDP Security
* Thu Oct 22 2026 Remotix Team <flytimopheev@gmail.com> - 1.5.3
- Строка состояния больше не растягивает окно: фиксированная ширина метки,
  текст обрезается многоточием, полный — во всплывающей подсказке
- SFTP: переходы по каталогам работают и на серверах, не отдающих права
  объектов; ошибка «не каталог» показывается явно
- SFTP: сочетания клавиш как в терминале — Ctrl+C (копировать), Ctrl+V
  (вставить), Delete (удалить)
- RDP: понятная подсказка, если сервер умеет только Standard RDP Security
* Thu Oct 22 2026 Remotix Team <flytimopheev@gmail.com> - 1.5.2
- RDP: окно больше не расширяется по ширине (экран рисуется в области
  отрисовки с нулевым минимальным размером и масштабируется под окно)
- Боковую панель нельзя свернуть совсем (минимальная ширина 200 пикселей)
- В сообщении об ошибке RDP подсказка «на порту отвечает не RDP-сервер»
  теперь в начале текста
* Thu Oct 22 2026 Remotix Team <flytimopheev@gmail.com> - 1.5.1
- SFTP: исправлен вход в каталоги на сервере (было «[SFTP(2)] no such file»)
- RDP: перебор вариантов защиты (NLA, NLA+TLS, TLS) и понятное сообщение
  об ошибке с проверкой, что на порту отвечает именно RDP-сервер
* Thu Oct 22 2026 Remotix Team <flytimopheev@gmail.com> - 1.5.0
- SFTP: список снова листается стрелками, выделение не сбрасывается при
  автообновлении каталога
- Правый клик по профилю больше не выбрасывает программу
- Удаление профиля больше не падает с «FOREIGN KEY constraint failed»
- RDP: окно не раздувается по ширине, исправлен обмен токенами NLA (CredSSP)
- Порт в редакторе профиля больше не сбрасывается на стандартный
* Wed Oct 21 2026 Remotix Team <flytimopheev@gmail.com> - 1.4.0
- Исправлен запуск графического интерфейса в РЕД ОС: приложение больше не
  завершается с «GLib-GIO-CRITICAL: This application can not open files»
- Мастер-пароль запрашивается до показа главного окна (диалог привязан к
  приложению и больше не закрывает его)
- Рабочий список профилей, редактор подключений, поиск и горячие клавиши
* Mon Sep 07 2026 Remotix Team <flytimopheev@gmail.com> - 1.4.0
- Первый выпуск: RDP/SSH, SFTP, шифрование, история подключений

