//! Оформление интерфейса Remotix.
//!
//! Дизайн вдохновлён лучшими чертами MyXterm (тёмный графит, фиолетово-синие
//! акценты, карточки с цветной полосой протокола) и Quasar (тёплый оранжевый
//! фирменный знак, тёмная рабочая область, аккуратные рамки и фокус).
//!
//! Светлая тема наследует системные цвета рабочего окружения, а тёмные
//! палитры («Графит» по умолчанию, «Cosmic», «Океан», «Уголь») задают полную
//! цветовую схему явно. Все стили — подмножество CSS GTK 4.4/4.6, совместимое
//! с РЕД ОС (без возможностей GTK 4.6+).

use gtk4::prelude::*;
use gtk4::CssProvider;

/// Описание темы оформления.
pub struct Theme {
    /// Идентификатор (сохраняется в настройках).
    pub id: &'static str,
    /// Название для интерфейса.
    pub name: &'static str,
    /// Тёмная ли палитра.
    pub dark: bool,
}

/// Доступные темы. Первая — тема по умолчанию («Графит»).
pub const THEMES: &[Theme] = &[
    Theme {
        id: "graphite",
        name: "Графит (тёмная)",
        dark: true,
    },
    Theme {
        id: "light",
        name: "Светлая",
        dark: false,
    },
    Theme {
        id: "cosmic",
        name: "Cosmic",
        dark: true,
    },
    Theme {
        id: "ocean",
        name: "Океан",
        dark: true,
    },
    Theme {
        id: "carbon",
        name: "Уголь",
        dark: true,
    },
];

/// Тема по умолчанию.
pub const DEFAULT_THEME: &str = "graphite";

/// Цветовая палитра тёмной темы. Подставляется в общий CSS-шаблон, чтобы
/// все тёмные темы имели одинаковую аккуратную вёрстку и различались цветом.
struct DarkPalette {
    id: &'static str,
    bg: &'static str,
    header: &'static str,
    sidebar: &'static str,
    surface: &'static str,
    raised: &'static str,
    hover: &'static str,
    border: &'static str,
    separator: &'static str,
    text: &'static str,
    secondary: &'static str,
    muted: &'static str,
    accent: &'static str,
    accent_fill: &'static str,
    accent_hover: &'static str,
    accent_active: &'static str,
    accent_fg: &'static str,
    selected: &'static str,
    ok: &'static str,
    warn: &'static str,
    error: &'static str,
    orange: &'static str,
    logo_fg: &'static str,
    focus: &'static str,
}

const DARK_PALETTES: &[DarkPalette] = &[
    // «Графит»: палитра MyXterm (графитовые поверхности, фиолетово-синий
    // акцент) + тёплый оранжевый Quasar для фирменного знака, VNC и фокуса.
    DarkPalette {
        id: "graphite",
        bg: "#0E0F12",
        header: "#131418",
        sidebar: "#131418",
        surface: "#17191D",
        raised: "#1E2026",
        hover: "#272A31",
        border: "#31343C",
        separator: "#24262D",
        text: "#ECEDF0",
        secondary: "#B0B4BD",
        muted: "#8D919C",
        accent: "#8FA6FF",
        accent_fill: "#4A63E0",
        accent_hover: "#5C74EE",
        accent_active: "#4058CC",
        accent_fg: "#FFFFFF",
        selected: "#232B45",
        ok: "#4CC38A",
        warn: "#F0B658",
        error: "#F2777A",
        orange: "#F0883E",
        logo_fg: "#1A120A",
        focus: "#F0883E",
    },
    // «Cosmic»: глубокий индиго.
    DarkPalette {
        id: "cosmic",
        bg: "#12122B",
        header: "#18183A",
        sidebar: "#18183A",
        surface: "#1E1E46",
        raised: "#292958",
        hover: "#34346A",
        border: "#3B3B7A",
        separator: "#29295C",
        text: "#ECEAFF",
        secondary: "#BCB8E8",
        muted: "#8F8AC2",
        accent: "#B7A6FF",
        accent_fill: "#6C5CE7",
        accent_hover: "#7D6FF0",
        accent_active: "#5B4BD6",
        accent_fg: "#FFFFFF",
        selected: "#2B2D6B",
        ok: "#6EE7B7",
        warn: "#F6C177",
        error: "#FF8A8A",
        orange: "#FF9F5A",
        logo_fg: "#1B112B",
        focus: "#B7A6FF",
    },
    // «Океан»: холодные бирюзовые тона.
    DarkPalette {
        id: "ocean",
        bg: "#0A1B22",
        header: "#0F232C",
        sidebar: "#0F232C",
        surface: "#132B35",
        raised: "#1A3844",
        hover: "#224754",
        border: "#2B5563",
        separator: "#1D3E4A",
        text: "#E4F5F8",
        secondary: "#A9CED8",
        muted: "#7FA6B2",
        accent: "#6FD6E8",
        accent_fill: "#147F98",
        accent_hover: "#1A93AE",
        accent_active: "#10738A",
        accent_fg: "#FFFFFF",
        selected: "#16404E",
        ok: "#6FD6A8",
        warn: "#F2C879",
        error: "#FF8A8A",
        orange: "#F2A65A",
        logo_fg: "#1A120A",
        focus: "#6FD6E8",
    },
    // «Уголь»: нейтральный тёмно-серый.
    DarkPalette {
        id: "carbon",
        bg: "#121315",
        header: "#17181B",
        sidebar: "#17181B",
        surface: "#1C1E21",
        raised: "#25272B",
        hover: "#2E3136",
        border: "#363A40",
        separator: "#24262A",
        text: "#E5E6E8",
        secondary: "#AEB1B6",
        muted: "#85898F",
        accent: "#9BA7C7",
        accent_fill: "#5069B8",
        accent_hover: "#607AD0",
        accent_active: "#445BA3",
        accent_fg: "#FFFFFF",
        selected: "#2A2F3D",
        ok: "#5BC98F",
        warn: "#E9B65C",
        error: "#F07C7C",
        orange: "#E9974A",
        logo_fg: "#1A120A",
        focus: "#9BA7C7",
    },
];

/// Общие стили и светлая тема (наследует системные цвета рабочего окружения).
const BASE_STYLE: &str = r#"
/* ============================================================
   Общие элементы: скругления, типографика, спокойные переходы
   ============================================================ */
button,
entry,
spinbutton,
dropdown,
combobox {
    border-radius: 9px;
}
button {
    font-weight: 500;
}
button.flat.remotix-menu-item,
notebook > header > tabs > tab,
.remotix-sidebar row {
    transition: background-color 140ms ease-out;
}

/* ============================================================
   Шапка окна: фирменный знак, действие, поиск и меню
   ============================================================ */
headerbar.remotix-header {
    box-shadow: none;
    min-height: 52px;
    padding: 0 10px;
    border-bottom: 1px solid alpha(@theme_fg_color, 0.10);
}
headerbar.remotix-header button {
    padding: 5px 10px;
}
headerbar.remotix-header menubutton > button {
    background-color: transparent;
    background-image: none;
    border-color: transparent;
    box-shadow: none;
}
.remotix-brand {
    padding: 0 4px 0 2px;
}
.remotix-logo-mark {
    background-color: #F0883E;
    color: #1A120A;
    font-weight: 800;
    font-size: 1.0em;
    border-radius: 8px;
    padding: 0;
}
.remotix-brand-title {
    font-weight: 800;
    font-size: 1.12em;
}
.remotix-brand-version {
    font-size: 0.70em;
    font-weight: 700;
    padding: 1px 7px;
    border-radius: 999px;
    background-color: alpha(@theme_fg_color, 0.08);
    opacity: 0.72;
}
.remotix-new-profile {
    font-weight: 700;
}
.remotix-search {
    border-radius: 999px;
    min-height: 32px;
    padding: 0 12px;
}

/* ============================================================
   Боковая панель со списком подключений
   ============================================================ */
.remotix-sidebar-box {
    border-right: 1px solid alpha(@theme_fg_color, 0.10);
}
.remotix-quick {
    background-color: alpha(@theme_base_color, 0.65);
    border: 1px solid alpha(@theme_fg_color, 0.10);
    border-radius: 14px;
    padding: 12px;
}
.remotix-section-caption {
    font-size: 0.70em;
    font-weight: 800;
    opacity: 0.58;
}
.remotix-count-pill {
    font-size: 0.70em;
    font-weight: 700;
    padding: 1px 8px;
    border-radius: 999px;
    background-color: alpha(@theme_fg_color, 0.08);
    opacity: 0.75;
}
.remotix-icon-button {
    padding: 5px;
    min-width: 30px;
    min-height: 30px;
}
.remotix-sidebar-heading {
    padding: 2px 14px 6px 14px;
}
.remotix-sidebar {
    background-color: transparent;
}
.remotix-sidebar row {
    background-color: transparent;
    border-radius: 10px;
    padding: 0;
    margin: 2px 10px;
}
.remotix-sidebar row:hover {
    background-color: alpha(@theme_fg_color, 0.06);
}
.remotix-sidebar row.selected,
.remotix-sidebar row:selected {
    background-color: @accent_bg_color;
    color: @accent_fg_color;
}
.remotix-sidebar row.selected label,
.remotix-sidebar row:selected label {
    color: @accent_fg_color;
}
.remotix-profile-card {
    padding: 9px 12px 9px 10px;
}
.remotix-profile-stripe {
    min-width: 3px;
    min-height: 28px;
    border-radius: 2px;
}
.remotix-profile-stripe.remotix-proto-ssh {
    background-color: #2F9E6B;
}
.remotix-profile-stripe.remotix-proto-rdp {
    background-color: #5B73F0;
}
.remotix-profile-stripe.remotix-proto-vnc {
    background-color: #E07A2E;
}
.remotix-profile-name {
    font-weight: 600;
}
.remotix-profile-details {
    font-size: 0.82em;
    opacity: 0.64;
}

/* Метка протокола: «пилюля» с цветом протокола. */
.remotix-tag {
    font-size: 0.68em;
    font-weight: 800;
    padding: 1px 7px;
    border-radius: 999px;
    background-color: alpha(@theme_fg_color, 0.12);
}
.remotix-tag.remotix-tag-ssh {
    color: #1C7C53;
    background-color: alpha(#2F9E6B, 0.16);
}
.remotix-tag.remotix-tag-rdp {
    color: #364FC7;
    background-color: alpha(#5B73F0, 0.16);
}
.remotix-tag.remotix-tag-vnc {
    color: #A95412;
    background-color: alpha(#E07A2E, 0.16);
}
.remotix-sidebar row.selected .remotix-tag,
.remotix-sidebar row:selected .remotix-tag {
    background-color: alpha(#ffffff, 0.22);
    color: @accent_fg_color;
}

/* Группы подключений */
.remotix-sidebar row.remotix-group-row,
.remotix-sidebar row.remotix-group-row:hover,
.remotix-sidebar row.remotix-group-row:selected {
    background-color: transparent;
    color: inherit;
}
.remotix-group-box {
    padding: 7px 6px 4px 6px;
}
.remotix-group-arrow {
    font-size: 0.82em;
    opacity: 0.55;
}
.remotix-group-title {
    font-weight: 700;
    font-size: 0.82em;
    opacity: 0.72;
}
.remotix-group-count {
    font-size: 0.72em;
    font-weight: 700;
    opacity: 0.55;
    padding: 0 4px;
}

/* ============================================================
   Строка состояния
   ============================================================ */
.remotix-statusbar {
    padding: 6px 12px;
    font-size: 0.85em;
    border-top: 1px solid alpha(@theme_fg_color, 0.10);
}
.remotix-statusbar button {
    padding: 3px 7px;
    min-height: 0;
}
.remotix-status-ok {
    color: #2f8f55;
    font-weight: 600;
}
.remotix-status-error {
    color: #cf3f37;
    font-weight: 600;
}
.remotix-status-busy {
    color: #b97a12;
    font-weight: 600;
}
.remotix-hint {
    opacity: 0.55;
    font-size: 0.95em;
}

/* ============================================================
   Вкладки сессий и приветственная карточка
   ============================================================ */
notebook > header {
    background-color: transparent;
    border-bottom: 1px solid alpha(@theme_fg_color, 0.10);
}
notebook > header > tabs > tab {
    padding: 5px 9px;
    border-radius: 8px;
    margin: 3px 2px;
    min-height: 0;
}
notebook > header > tabs > tab:hover {
    background-color: alpha(@theme_fg_color, 0.06);
}
.remotix-session {
    font-family: monospace;
}
.remotix-empty {
    font-size: 1.0em;
    opacity: 0.55;
}
.remotix-welcome {
    background-color: alpha(@theme_base_color, 0.96);
    border: 1px solid alpha(@theme_fg_color, 0.10);
    border-radius: 18px;
    padding: 28px 34px;
    box-shadow: 0 14px 40px alpha(#000000, 0.18);
}
.remotix-welcome-icon {
    color: @accent_bg_color;
}
.remotix-welcome-title {
    font-weight: 800;
    font-size: 1.5em;
}
.remotix-welcome-text {
    opacity: 0.68;
}
.remotix-welcome-cta {
    font-weight: 700;
    padding: 6px 16px;
}
.remotix-tab-close {
    padding: 0;
    min-width: 18px;
    min-height: 18px;
    opacity: 0.55;
}
.remotix-tab-close:hover {
    opacity: 1;
}

/* Пункты контекстного меню профиля */
.remotix-menu-item {
    padding: 7px 12px;
    border-radius: 8px;
}

/* Контекстное меню: убираем жёсткую рамку стандартного поповера. */
popover > contents {
    padding: 5px;
    border-radius: 12px;
    border-style: none;
    box-shadow: 0 6px 20px alpha(#000000, 0.20);
}

/* ============================================================
   Файловый менеджер SFTP
   ============================================================ */
.remotix-file-list {
    background-color: transparent;
}
.remotix-file-list row {
    border-radius: 8px;
    margin: 1px 6px;
    padding: 3px 8px;
}
.remotix-file-list row:hover {
    background-color: alpha(@theme_fg_color, 0.08);
}
.remotix-file-list row.selected,
.remotix-file-list row:selected,
.remotix-file-list row.selected:backdrop,
.remotix-file-list row:selected:backdrop {
    background-color: @accent_bg_color;
}
.remotix-file-list row.selected label,
.remotix-file-list row:selected label,
.remotix-file-list row.selected:backdrop label,
.remotix-file-list row:selected:backdrop label {
    color: @accent_fg_color;
}
.remotix-dir {
    color: @accent_bg_color;
    font-weight: 700;
}
.remotix-file {
    color: @theme_fg_color;
}
.remotix-file-size {
    font-size: 0.8em;
    opacity: 0.55;
}
.remotix-dir-up {
    opacity: 0.6;
    font-style: italic;
}
.remotix-pane-local,
.remotix-pane-remote {
    border: 1px solid alpha(@theme_fg_color, 0.10);
    border-radius: 10px;
    margin: 4px;
}
.remotix-pane-local {
    background-color: alpha(@theme_base_color, 0.35);
}
.remotix-pane-remote {
    background-color: alpha(@theme_base_color, 0.55);
}
.remotix-pane-path {
    font-weight: 700;
    font-size: 0.9em;
}

/* ============================================================
   Диалоги
   ============================================================ */
.remotix-dialog-header {
    font-weight: 800;
    font-size: 1.15em;
    padding-bottom: 6px;
}
.remotix-field-caption {
    font-size: 0.85em;
    opacity: 0.68;
}
.remotix-section-title {
    font-weight: 800;
    font-size: 0.92em;
    padding: 10px 0 4px 0;
}

/* ============================================================
   Экран удалённого рабочего стола
   ============================================================ */
.remotix-remote-screen {
    background-color: #0A0C10;
    /* Курсор над экраном скрывается в коде (рисует удалённая сессия). */
}
/* Отдельное окно полного экрана: чёрный фон по краям кадра. */
.remotix-remote-window {
    background-color: #000000;
}
.remotix-rdp-spinner {
    color: #ECEDF0;
}
.remotix-rdp-hint {
    color: #E6EDF3;
    background-color: alpha(#0E1118, 0.82);
    border: 1px solid alpha(#ffffff, 0.10);
    border-radius: 14px;
    padding: 14px 18px;
    font-size: 1.02em;
}
/* Плавающая панель управления сессией: тёмная стеклянная «пилюля». */
.remotix-rdp-toolbar {
    background-color: alpha(#131418, 0.88);
    border: 1px solid alpha(#ffffff, 0.12);
    border-radius: 14px;
    padding: 6px;
    box-shadow: 0 8px 24px alpha(#000000, 0.35);
}
.remotix-rdp-toolbar button {
    padding: 4px 10px;
    border-radius: 9px;
    color: #ECEDF0;
    background-color: alpha(#ffffff, 0.08);
    border: 1px solid alpha(#ffffff, 0.08);
}
.remotix-rdp-toolbar button:hover {
    background-color: alpha(#ffffff, 0.16);
}
.remotix-rdp-toolbar button:active {
    background-color: alpha(#ffffff, 0.24);
}
.remotix-rdp-quality {
    background-color: alpha(#000000, 0.50);
    border: 1px solid alpha(#ffffff, 0.08);
    color: #E6EDF3;
    border-radius: 999px;
    padding: 4px 10px;
    font-size: 0.85em;
    font-weight: 600;
}
.remotix-rdp-quality-good {
    color: #4CC38A;
}
.remotix-rdp-quality-warn {
    color: #F0B658;
}
.remotix-rdp-quality-bad {
    color: #F2777A;
}

/* ============================================================
   Резервный терминал
   ============================================================ */
.remotix-terminal {
    background-color: #0E0F12;
    color: #E6EDF3;
}
"#;

/// CSS-шаблон тёмной палитры. Токены `__ИМЯ__` заменяются цветами из
/// [`DARK_PALETTES`] при сборке таблицы стилей.
const DARK_TEMPLATE: &str = r#"
/* ============================================================
   Тёмная палитра: __ID__
   ============================================================ */
.remotix-theme-__ID__ {
    background-color: __BG__;
    color: __TEXT__;
}
.remotix-theme-__ID__ window,
.remotix-theme-__ID__ dialog,
.remotix-theme-__ID__ messagedialog {
    background-color: __BG__;
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-root {
    background-color: __BG__;
}

/* Шапка */
.remotix-theme-__ID__ headerbar.remotix-header {
    background-color: __HEADER__;
    background-image: none;
    color: __TEXT__;
    border-bottom: 1px solid __SEPARATOR__;
    box-shadow: none;
}
.remotix-theme-__ID__ headerbar.remotix-header windowcontrols button,
.remotix-theme-__ID__ headerbar.remotix-header button.titlebutton {
    background-color: transparent;
    background-image: none;
    border-color: transparent;
    color: __SECONDARY__;
}
.remotix-theme-__ID__ headerbar.remotix-header windowcontrols button:hover,
.remotix-theme-__ID__ headerbar.remotix-header button.titlebutton:hover {
    background-color: __HOVER__;
    color: __TEXT__;
}
.remotix-theme-__ID__ headerbar.remotix-header menubutton > button {
    background-color: transparent;
    border-color: transparent;
    color: __SECONDARY__;
}
.remotix-theme-__ID__ headerbar.remotix-header menubutton > button:hover {
    background-color: __HOVER__;
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-logo-mark {
    background-color: __ORANGE__;
    color: __LOGO_FG__;
}
.remotix-theme-__ID__ .remotix-brand-title {
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-brand-version {
    background-color: __RAISED__;
    color: __SECONDARY__;
    opacity: 1;
}
.remotix-theme-__ID__ searchentry.remotix-search,
.remotix-theme-__ID__ .remotix-search {
    background-color: __SURFACE__;
    background-image: none;
    color: __TEXT__;
    border: 1px solid __BORDER__;
    box-shadow: none;
}
.remotix-theme-__ID__ searchentry.remotix-search:focus-within,
.remotix-theme-__ID__ .remotix-search:focus-within {
    border-color: __FOCUS__;
    box-shadow: 0 0 0 2px alpha(__FOCUS__, 0.22);
}
.remotix-theme-__ID__ .remotix-search image {
    color: __MUTED__;
}

/* Кнопки */
.remotix-theme-__ID__ button {
    background-color: __RAISED__;
    background-image: none;
    color: __TEXT__;
    border: 1px solid __BORDER__;
    box-shadow: none;
}
.remotix-theme-__ID__ button:hover {
    background-color: __HOVER__;
    border-color: __BORDER__;
    color: __TEXT__;
}
.remotix-theme-__ID__ button:active,
.remotix-theme-__ID__ button:checked {
    background-color: __SURFACE__;
    color: __TEXT__;
}
.remotix-theme-__ID__ button:disabled {
    opacity: 0.45;
}
.remotix-theme-__ID__ button.flat {
    background-color: transparent;
    border-color: transparent;
    box-shadow: none;
}
.remotix-theme-__ID__ button.flat:hover {
    background-color: __HOVER__;
}
.remotix-theme-__ID__ button.suggested-action {
    background-color: __ACCENT_FILL__;
    border-color: __ACCENT_FILL__;
    color: __ACCENT_FG__;
    font-weight: 700;
}
.remotix-theme-__ID__ button.suggested-action:hover {
    background-color: __ACCENT_HOVER__;
    border-color: __ACCENT_HOVER__;
    color: __ACCENT_FG__;
}
.remotix-theme-__ID__ button.suggested-action:active {
    background-color: __ACCENT_ACTIVE__;
    border-color: __ACCENT_ACTIVE__;
    color: __ACCENT_FG__;
}
.remotix-theme-__ID__ button.destructive-action {
    background-color: alpha(__ERROR__, 0.14);
    border-color: alpha(__ERROR__, 0.35);
    color: __ERROR__;
}
.remotix-theme-__ID__ button.destructive-action:hover {
    background-color: alpha(__ERROR__, 0.24);
    color: __ERROR__;
}

/* Поля ввода, выпадающие списки, счётчики */
.remotix-theme-__ID__ entry,
.remotix-theme-__ID__ spinbutton,
.remotix-theme-__ID__ spinbutton entry,
.remotix-theme-__ID__ dropdown > button,
.remotix-theme-__ID__ combobox > box {
    background-color: __SURFACE__;
    background-image: none;
    color: __TEXT__;
    border: 1px solid __BORDER__;
    box-shadow: none;
}
.remotix-theme-__ID__ entry:focus,
.remotix-theme-__ID__ spinbutton:focus,
.remotix-theme-__ID__ spinbutton entry:focus,
.remotix-theme-__ID__ dropdown > button:focus {
    border-color: __FOCUS__;
    box-shadow: 0 0 0 2px alpha(__FOCUS__, 0.20);
}
.remotix-theme-__ID__ spinbutton button {
    background-color: transparent;
    border: none;
    box-shadow: none;
}
.remotix-theme-__ID__ spinbutton button:hover {
    background-color: __HOVER__;
}
.remotix-theme-__ID__ dropdown > button:hover,
.remotix-theme-__ID__ combobox > box:hover {
    background-color: __HOVER__;
}
.remotix-theme-__ID__ switch {
    background-color: __RAISED__;
    background-image: none;
    border: 1px solid __BORDER__;
}
.remotix-theme-__ID__ switch:checked {
    background-color: __ACCENT_FILL__;
    background-image: none;
    border-color: __ACCENT_FILL__;
}
.remotix-theme-__ID__ progressbar trough {
    background-color: __RAISED__;
    border: none;
}
.remotix-theme-__ID__ progressbar progress {
    background-color: __ACCENT_FILL__;
    border: none;
}
.remotix-theme-__ID__ spinner {
    color: __ACCENT__;
}

/* Вкладки */
.remotix-theme-__ID__ notebook {
    background-color: transparent;
    color: __TEXT__;
}
.remotix-theme-__ID__ notebook > header {
    background-color: __HEADER__;
    background-image: none;
    border-bottom: 1px solid __SEPARATOR__;
    box-shadow: none;
}
.remotix-theme-__ID__ notebook > header > tabs > tab {
    background-color: transparent;
    color: __SECONDARY__;
    border: 1px solid transparent;
    border-radius: 8px;
    padding: 5px 10px;
    margin: 4px 2px;
    min-height: 0;
    box-shadow: none;
}
.remotix-theme-__ID__ notebook > header > tabs > tab:hover {
    background-color: __HOVER__;
    color: __TEXT__;
}
.remotix-theme-__ID__ notebook > header > tabs > tab:checked {
    background-color: __RAISED__;
    color: __TEXT__;
    border-color: __BORDER__;
}
.remotix-theme-__ID__ .remotix-tab-close {
    color: __SECONDARY__;
    opacity: 0.7;
}
.remotix-theme-__ID__ .remotix-tab-close:hover {
    background-color: __HOVER__;
    color: __TEXT__;
    opacity: 1;
}

/* Всплывающие меню и контекстные поповеры */
.remotix-theme-__ID__ popover > contents,
.remotix-theme-__ID__ popover.menu > contents {
    background-color: __SURFACE__;
    color: __TEXT__;
    border: 1px solid __BORDER__;
    border-radius: 12px;
    padding: 6px;
    box-shadow: 0 10px 30px alpha(#000000, 0.45);
}
.remotix-theme-__ID__ popover modelbutton {
    color: __TEXT__;
    border-radius: 8px;
    padding: 6px 10px;
}
.remotix-theme-__ID__ popover modelbutton:hover {
    background-color: __HOVER__;
}
.remotix-theme-__ID__ popover separator {
    background-color: __SEPARATOR__;
}
.remotix-theme-__ID__ button.flat.remotix-menu-item:hover {
    background-color: __HOVER__;
    color: __TEXT__;
}

/* Боковая панель */
.remotix-theme-__ID__ .remotix-sidebar-box {
    background-color: __SIDEBAR__;
    border-right: 1px solid __SEPARATOR__;
}
.remotix-theme-__ID__ .remotix-sidebar-box separator {
    background-color: __SEPARATOR__;
    min-height: 1px;
}
.remotix-theme-__ID__ .remotix-quick {
    background-color: __SURFACE__;
    border: 1px solid __BORDER__;
    border-radius: 14px;
    box-shadow: 0 10px 28px alpha(#000000, 0.22);
}
.remotix-theme-__ID__ .remotix-quick entry {
    background-color: __BG__;
    border: 1px solid __BORDER__;
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-quick entry:focus {
    border-color: __FOCUS__;
    box-shadow: 0 0 0 2px alpha(__FOCUS__, 0.18);
}
.remotix-theme-__ID__ .remotix-section-caption {
    color: __MUTED__;
    opacity: 1;
}
.remotix-theme-__ID__ .remotix-count-pill {
    background-color: __RAISED__;
    color: __SECONDARY__;
    opacity: 1;
}
.remotix-theme-__ID__ .remotix-sidebar {
    background-color: transparent;
}
.remotix-theme-__ID__ .remotix-sidebar row {
    background-color: transparent;
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-sidebar row:hover {
    background-color: __HOVER__;
}
.remotix-theme-__ID__ .remotix-sidebar row.selected,
.remotix-theme-__ID__ .remotix-sidebar row:selected,
.remotix-theme-__ID__ .remotix-sidebar row.selected:hover,
.remotix-theme-__ID__ .remotix-sidebar row:selected:hover {
    background-color: __SELECTED__;
    color: __TEXT__;
    box-shadow: inset 0 0 0 1px alpha(__ACCENT__, 0.38);
}
.remotix-theme-__ID__ .remotix-sidebar row.remotix-group-row,
.remotix-theme-__ID__ .remotix-sidebar row.remotix-group-row:hover,
.remotix-theme-__ID__ .remotix-sidebar row.remotix-group-row:selected {
    background-color: transparent;
    color: __TEXT__;
    box-shadow: none;
}
.remotix-theme-__ID__ .remotix-profile-name {
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-profile-details {
    color: __SECONDARY__;
    opacity: 0.72;
}
.remotix-theme-__ID__ .remotix-sidebar row.selected label.remotix-profile-name,
.remotix-theme-__ID__ .remotix-sidebar row:selected label.remotix-profile-name {
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-sidebar row.selected label.remotix-profile-details,
.remotix-theme-__ID__ .remotix-sidebar row:selected label.remotix-profile-details {
    color: __SECONDARY__;
    opacity: 0.86;
}
.remotix-theme-__ID__ .remotix-tag {
    background-color: __RAISED__;
    color: __SECONDARY__;
}
.remotix-theme-__ID__ .remotix-tag.remotix-tag-ssh,
.remotix-theme-__ID__ .remotix-sidebar row.selected .remotix-tag.remotix-tag-ssh,
.remotix-theme-__ID__ .remotix-sidebar row:selected .remotix-tag.remotix-tag-ssh {
    background-color: alpha(__OK__, 0.16);
    color: __OK__;
}
.remotix-theme-__ID__ .remotix-tag.remotix-tag-rdp,
.remotix-theme-__ID__ .remotix-sidebar row.selected .remotix-tag.remotix-tag-rdp,
.remotix-theme-__ID__ .remotix-sidebar row:selected .remotix-tag.remotix-tag-rdp {
    background-color: alpha(__ACCENT__, 0.16);
    color: __ACCENT__;
}
.remotix-theme-__ID__ .remotix-tag.remotix-tag-vnc,
.remotix-theme-__ID__ .remotix-sidebar row.selected .remotix-tag.remotix-tag-vnc,
.remotix-theme-__ID__ .remotix-sidebar row:selected .remotix-tag.remotix-tag-vnc {
    background-color: alpha(__ORANGE__, 0.16);
    color: __ORANGE__;
}
.remotix-theme-__ID__ .remotix-profile-stripe.remotix-proto-ssh {
    background-color: __OK__;
}
.remotix-theme-__ID__ .remotix-profile-stripe.remotix-proto-rdp {
    background-color: __ACCENT__;
}
.remotix-theme-__ID__ .remotix-profile-stripe.remotix-proto-vnc {
    background-color: __ORANGE__;
}
.remotix-theme-__ID__ .remotix-group-arrow,
.remotix-theme-__ID__ .remotix-group-count {
    color: __MUTED__;
    opacity: 1;
}
.remotix-theme-__ID__ .remotix-group-title {
    color: __MUTED__;
    opacity: 1;
}

/* Строка состояния */
.remotix-theme-__ID__ .remotix-statusbar {
    background-color: __HEADER__;
    color: __SECONDARY__;
    border-top: 1px solid __SEPARATOR__;
}
.remotix-theme-__ID__ .remotix-statusbar button {
    background-color: transparent;
    border-color: transparent;
    color: __SECONDARY__;
    padding: 3px 7px;
}
.remotix-theme-__ID__ .remotix-statusbar button:hover {
    background-color: __HOVER__;
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-hint {
    color: __MUTED__;
    opacity: 1;
}
.remotix-theme-__ID__ .remotix-status-ok {
    color: __OK__;
}
.remotix-theme-__ID__ .remotix-status-error {
    color: __ERROR__;
}
.remotix-theme-__ID__ .remotix-status-busy {
    color: __WARN__;
}
.remotix-theme-__ID__ .remotix-field-caption {
    color: __MUTED__;
    opacity: 1;
}
.remotix-theme-__ID__ .remotix-dialog-header,
.remotix-theme-__ID__ .remotix-section-title {
    color: __TEXT__;
}

/* Приветствие и пустые состояния */
.remotix-theme-__ID__ .remotix-empty {
    color: __MUTED__;
    opacity: 1;
}
.remotix-theme-__ID__ .remotix-welcome {
    background-color: __SURFACE__;
    border: 1px solid __BORDER__;
    box-shadow: 0 24px 60px alpha(#000000, 0.45);
}
.remotix-theme-__ID__ .remotix-welcome-icon {
    color: __ACCENT__;
}
.remotix-theme-__ID__ .remotix-welcome-title {
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-welcome-text {
    color: __SECONDARY__;
}

/* Разделитель панелей, прокрутка */
.remotix-theme-__ID__ paned > separator {
    background-color: __SEPARATOR__;
    min-width: 1px;
    min-height: 1px;
}
.remotix-theme-__ID__ scrollbar {
    background-color: transparent;
    border: none;
}
.remotix-theme-__ID__ scrollbar slider {
    background-color: alpha(__TEXT__, 0.18);
    border: none;
    border-radius: 999px;
    min-width: 6px;
    min-height: 6px;
}
.remotix-theme-__ID__ scrollbar slider:hover {
    background-color: alpha(__TEXT__, 0.30);
}

/* Файловый менеджер SFTP */
.remotix-theme-__ID__ .remotix-pane-local {
    background-color: __HEADER__;
    border: 1px solid __SEPARATOR__;
}
.remotix-theme-__ID__ .remotix-pane-remote {
    background-color: __SURFACE__;
    border: 1px solid __BORDER__;
}
.remotix-theme-__ID__ .remotix-file-list {
    background-color: transparent;
}
.remotix-theme-__ID__ .remotix-file-list row:hover {
    background-color: __HOVER__;
}
.remotix-theme-__ID__ .remotix-file-list row.selected,
.remotix-theme-__ID__ .remotix-file-list row:selected,
.remotix-theme-__ID__ .remotix-file-list row.selected:backdrop,
.remotix-theme-__ID__ .remotix-file-list row:selected:backdrop {
    background-color: __SELECTED__;
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-file-list row.selected label,
.remotix-theme-__ID__ .remotix-file-list row:selected label,
.remotix-theme-__ID__ .remotix-file-list row.selected:backdrop label,
.remotix-theme-__ID__ .remotix-file-list row:selected:backdrop label {
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-file {
    color: __TEXT__;
}
.remotix-theme-__ID__ .remotix-dir {
    color: __ACCENT__;
}
.remotix-theme-__ID__ .remotix-file-size {
    color: __MUTED__;
    opacity: 1;
}
.remotix-theme-__ID__ .remotix-pane-path {
    color: __TEXT__;
}

/* Панель управления RDP всегда тёмная: она лежит поверх удалённого экрана. */
.remotix-theme-__ID__ .remotix-rdp-toolbar button {
    background-color: alpha(#ffffff, 0.08);
    border: 1px solid alpha(#ffffff, 0.08);
    color: #ECEDF0;
}
.remotix-theme-__ID__ .remotix-rdp-toolbar button:hover {
    background-color: alpha(#ffffff, 0.16);
    color: #FFFFFF;
}
.remotix-theme-__ID__ .remotix-rdp-toolbar button:active {
    background-color: alpha(#ffffff, 0.24);
    color: #FFFFFF;
}
"#;

/// Собирает полную таблицу стилей: общую часть и все тёмные палитры.
fn build_stylesheet() -> String {
    let mut css = String::from(BASE_STYLE);
    for palette in DARK_PALETTES {
        let replacements = [
            ("__ID__", palette.id),
            ("__BG__", palette.bg),
            ("__HEADER__", palette.header),
            ("__SIDEBAR__", palette.sidebar),
            ("__SURFACE__", palette.surface),
            ("__RAISED__", palette.raised),
            ("__HOVER__", palette.hover),
            ("__BORDER__", palette.border),
            ("__SEPARATOR__", palette.separator),
            ("__TEXT__", palette.text),
            ("__SECONDARY__", palette.secondary),
            ("__MUTED__", palette.muted),
            ("__ACCENT_FILL__", palette.accent_fill),
            ("__ACCENT_HOVER__", palette.accent_hover),
            ("__ACCENT_ACTIVE__", palette.accent_active),
            ("__ACCENT_FG__", palette.accent_fg),
            ("__ACCENT__", palette.accent),
            ("__SELECTED__", palette.selected),
            ("__ORANGE__", palette.orange),
            ("__LOGO_FG__", palette.logo_fg),
            ("__ERROR__", palette.error),
            ("__FOCUS__", palette.focus),
            ("__WARN__", palette.warn),
            ("__OK__", palette.ok),
        ];
        let mut block = String::from(DARK_TEMPLATE);
        for (token, value) in replacements {
            block = block.replace(token, value);
        }
        css.push_str(&block);
    }
    css
}

/// Устанавливает стили приложения (один раз за сеанс).
///
/// Вызывать нужно **после** инициализации GTK (иначе создание
/// `GtkCssProvider` паникует) — то есть из обработчика окна.
pub fn install() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let provider = CssProvider::new();
        provider.load_from_data(&build_stylesheet());

        if let Some(display) = gtk4::gdk::Display::default() {
            gtk4::style_context_add_provider_for_display(
                &display,
                &provider,
                gtk4::STYLE_PROVIDER_PRIORITY_APPLICATION,
            );
        }
    });
}

/// Применяет тему оформления: переключает тёмный вариант GTK и ставит
/// на корневой виджет класс темы (палитра задаётся в CSS).
pub fn apply(id: &str, root: &impl IsA<gtk4::Widget>) {
    let theme = THEMES.iter().find(|t| t.id == id).unwrap_or(&THEMES[0]);

    // Тёмный вариант адвайты.
    if let Some(settings) = gtk4::Settings::default() {
        settings.set_property("gtk-application-prefer-dark-theme", theme.dark);
    }

    for t in THEMES {
        root.remove_css_class(&format!("remotix-theme-{}", t.id));
    }
    // Старое имя темы «dark» из сохранённых настроек мигрирует на «Графит».
    root.remove_css_class("remotix-theme-dark");
    root.add_css_class(&format!("remotix-theme-{}", theme.id));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Все идентификаторы тем уникальны, а тема по умолчанию — «Графит».
    #[test]
    fn theme_ids_are_unique_and_known_ids_resolve() {
        let mut ids = std::collections::HashSet::new();
        for t in THEMES {
            assert!(ids.insert(t.id), "повторяющийся идентификатор темы");
            assert!(!t.name.is_empty());
        }
        // Неизвестный идентификатор (включая старое «dark») откатывается
        // на первую тему — «Графит».
        assert!(THEMES.iter().find(|t| t.id == "no-such").is_none());
        assert!(THEMES.iter().find(|t| t.id == "dark").is_none());
        assert_eq!(DEFAULT_THEME, "graphite");
        assert_eq!(DEFAULT_THEME, THEMES[0].id);
    }

    /// В собранной таблице стилей нет незаменённых токенов и есть правила
    /// для каждой тёмной палитры.
    #[test]
    fn stylesheet_has_all_dark_palettes_and_no_tokens() {
        let css = build_stylesheet();
        assert!(!css.contains("__"), "остались незаменённые токены");
        assert!(css.contains(".remotix-theme-graphite"));
        assert!(css.contains(".remotix-theme-cosmic"));
        assert!(css.contains(".remotix-theme-ocean"));
        assert!(css.contains(".remotix-theme-carbon"));
        // Фигурные скобки в CSS сбалансированы — грубая проверка синтаксиса.
        let opens = css.matches('{').count();
        let closes = css.matches('}').count();
        assert_eq!(opens, closes, "несбалансированные фигурные скобки в CSS");
    }
}
