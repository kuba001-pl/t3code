//! Design tokens, ported from the web app's `apps/web/src/index.css` (`:root` and its dark
//! variant, plus the `[data-app-sidebar]` overrides). The single place colors and sizes live.

use crate::i18n::t;
use crate::prefs::{dp, scaled};
use crate::theme_palette::mix_oklab;
use gpui_kit::{Global, Hsla, Pixels, px, rgb};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    Dark,
    Light,
}

#[derive(Debug, Clone)]
pub struct Theme {
    pub appearance: Appearance,
    pub background: Hsla,
    pub foreground: Hsla,
    pub card: Hsla,
    pub popover: Hsla,
    /// `dropdown-glass` over the canvas: menus, pickers and toasts. GPUI has no backdrop blur, so
    /// what the web would blur through is taken to be the plain page.
    pub glass: Hsla,
    pub muted: Hsla,
    pub muted_foreground: Hsla,
    pub accent: Hsla,
    pub border: Hsla,
    pub input: Hsla,
    pub primary: Hsla,
    pub primary_hover: Hsla,
    pub primary_foreground: Hsla,
    /// `--message-surface`: the user bubble.
    pub message_surface: Hsla,
    pub icon_muted: Hsla,
    pub destructive: Hsla,
    pub error_foreground: Hsla,
    pub warning: Hsla,
    pub warning_foreground: Hsla,
    pub info_foreground: Hsla,
    pub success_foreground: Hsla,
    /// The sidebar's "Input" status (`text-indigo-600 dark:text-indigo-300`).
    pub question_foreground: Hsla,
    pub sidebar: Hsla,
    pub sidebar_foreground: Hsla,
    pub sidebar_muted_foreground: Hsla,
    pub sidebar_row_hover: Hsla,
    /// `--sidebar-control-surface`: round buttons and fields in the sidebar.
    pub sidebar_control_surface: Hsla,
    /// `--sidebar-row-active`: the open thread's card.
    pub sidebar_row_active: Hsla,
    /// `--sidebar-row-selected`: the settings nav's current page.
    pub sidebar_row_selected: Hsla,
    /// The settings nav: `--sidebar` outside the app sidebar's own dark override.
    pub settings_nav: Hsla,
    /// `--ring`: focus and picked-option rings.
    pub ring: Hsla,
    /// `--secondary-label`: card metadata lines.
    pub secondary_label: Hsla,
    /// `--sidebar-icon-color`.
    pub sidebar_icon: Hsla,
    pub sidebar_border: Hsla,
    pub code_background: Hsla,
    /// A chat code block (`.chat-markdown-codeblock`).
    pub code_block: Hsla,
    pub code_block_border: Hsla,
    /// The composer card and the drawers on it: `--chat-composer-glass-surface` at 80% over a
    /// blurred backdrop on the web, the same tone mixed over the canvas here.
    pub composer: Hsla,
    pub composer_border: Hsla,
    pub shadow: bool,
}

/// What Chromium fills selected text with where the page and the desktop say nothing; the text
/// itself turns white.
pub fn selection(is_dark: bool) -> Hsla {
    hex(if is_dark { 0x02_36_a0 } else { 0x33_67_d1 })
}

/// `THREAD_SIDEBAR_MIN_WIDTH` (13rem).
const SIDEBAR_MIN_WIDTH: f32 = 208.;

/// `resolveThreadSidebarMinimumWidth`: 13rem, and never less than at the default size.
pub fn sidebar_min_width() -> f32 {
    scaled(SIDEBAR_MIN_WIDTH).max(SIDEBAR_MIN_WIDTH)
}

/// `THREAD_MAIN_CONTENT_MIN_WIDTH` (40rem).
const MAIN_CONTENT_MIN_WIDTH: f32 = 640.;

/// The width the sidebar was dragged to (or 16rem), before the window clamps it. Read by
/// every view that lays out around the sidebar, so it lives outside any one entity.
static SIDEBAR_PREFERRED: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(256f32.to_bits());

pub fn sidebar_preferred_width() -> f32 {
    f32::from_bits(SIDEBAR_PREFERRED.load(std::sync::atomic::Ordering::Relaxed))
}

pub fn set_sidebar_preferred_width(width: f32) {
    SIDEBAR_PREFERRED.store(width.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

/// The share of the sidebar that shows beside the page: 0 while it is closed or a sheet, and
/// something between while it slides.
static SIDEBAR_SHARE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(1f32.to_bits());

pub fn set_sidebar_share(share: f32) {
    SIDEBAR_SHARE.store(share.to_bits(), std::sync::atomic::Ordering::Relaxed);
}

fn sidebar_share() -> f32 {
    f32::from_bits(SIDEBAR_SHARE.load(std::sync::atomic::Ordering::Relaxed))
}

/// What the sidebar takes from the page beside it.
pub fn sidebar_room(window: &gpui_kit::Window) -> Pixels {
    sidebar_width(window) * sidebar_share()
}

/// `--workspace-gutter-start`: a page's title makes room for the sidebar's toggle once the
/// sidebar is not there to hold it.
pub fn gutter_start() -> Pixels {
    dp(20. + 28. * (1. - sidebar_share()))
}

/// `resolveThreadSidebarMaximumWidth`: the main column keeps 40rem.
pub fn sidebar_max_width(window: &gpui_kit::Window) -> f32 {
    (f32::from(window.viewport_size().width).floor() - MAIN_CONTENT_MIN_WIDTH)
        .max(sidebar_min_width())
}

/// `clampThreadSidebarWidth`: the preferred width, between 13rem and the room the main column
/// leaves.
pub fn sidebar_width(window: &gpui_kit::Window) -> Pixels {
    if is_mobile(window) {
        return window.viewport_size().width - px(12.);
    }
    px(sidebar_preferred_width().clamp(sidebar_min_width(), sidebar_max_width(window)))
}

/// `SIDEBAR_MOBILE_QUERY` (`max-width: 767px`): the sidebar leaves the row and opens as a sheet
/// `100vw - 0.75rem` wide.
pub fn is_mobile(window: &gpui_kit::Window) -> bool {
    window.viewport_size().width < px(768.)
}
/// `--workspace-topbar-height`.
pub const TOPBAR_HEIGHT: Pixels = px(52.);
/// `--control-radius` and `--radius` (0.5rem).
pub fn radius() -> Pixels {
    dp(8.)
}
/// `rounded-xl`: cards.
pub fn radius_xl() -> Pixels {
    dp(12.)
}
/// `rounded-2xl`: the composer and the user bubble.
pub fn radius_2xl() -> Pixels {
    dp(16.)
}
/// `--info`.
pub const INFO: u32 = 0x2b_7f_ff;

impl Global for Theme {}

/// The chosen appearance (`APPEARANCE_OPTIONS`): System follows the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppearanceMode {
    System,
    Light,
    Dark,
}

impl AppearanceMode {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => t("System"),
            Self::Light => t("Light"),
            Self::Dark => t("Dark"),
        }
    }

    /// The stored preference (`theme` in local storage).
    pub fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::System => "monitor",
            Self::Light => "sun",
            Self::Dark => "moon",
        }
    }
}

impl Global for AppearanceMode {}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

fn alpha(value: u32, opacity: f32) -> Hsla {
    let mut color: Hsla = rgb(value).into();
    color.a = opacity;
    color
}

impl Theme {
    pub fn new(appearance: Appearance) -> Self {
        match appearance {
            Appearance::Dark => Self::dark(),
            Appearance::Light => Self::light(),
        }
    }

    pub fn is_dark(&self) -> bool {
        self.appearance == Appearance::Dark
    }

    /// `@variant dark`: a true-black canvas, raised surfaces at neutral-950 + 3% white.
    pub fn dark() -> Self {
        Self {
            appearance: Appearance::Dark,
            background: hex(0x00_00_00),
            foreground: hex(0xf5_f5_f5),
            card: hex(0x11_11_11),
            popover: hex(0x11_11_11),
            glass: hex(0x11_11_11),
            muted: alpha(0xff_ff_ff, 0.03),
            muted_foreground: hex(0xa1_a1_a1),
            accent: alpha(0xff_ff_ff, 0.04),
            border: alpha(0xff_ff_ff, 0.08),
            input: alpha(0xff_ff_ff, 0.11),
            primary: hex(0x34_6b_f1),
            primary_hover: hex(0x2f_60_d9),
            primary_foreground: hex(0xff_ff_ff),
            message_surface: hex(0x1e_1e_1e),
            icon_muted: hex(0xa1_a1_a1),
            destructive: hex(0xfb_41_4a),
            error_foreground: hex(0xff_64_67),
            warning: hex(0xfe_9a_00),
            warning_foreground: hex(0xff_b9_00),
            info_foreground: hex(0x50_a2_ff),
            success_foreground: hex(0x00_d4_92),
            question_foreground: hex(0xa3_b3_ff),
            sidebar: hex(0x00_00_00),
            sidebar_foreground: hex(0xf1_f3_f7),
            sidebar_muted_foreground: hex(0xa1_a1_a1),
            sidebar_row_hover: alpha(0xf1_f3_f7, 0.08),
            sidebar_control_surface: alpha(0xff_ff_ff, 0.03),
            sidebar_row_active: alpha(0xf1_f3_f7, 0.11),
            sidebar_row_selected: alpha(0xff_ff_ff, 0.031),
            settings_nav: hex(0x11_11_11),
            ring: hex(0x34_6b_f1),
            secondary_label: hex(0x8f_8f_8f),
            sidebar_icon: hex(0x8b_8b_8b),
            sidebar_border: alpha(0xff_ff_ff, 0.08),
            code_background: hex(0x0f_0f_0f),
            code_block: alpha(0xf5_f5_f5, 0.0352),
            code_block_border: gpui_kit::transparent_black(),
            composer: hex(0x11_11_11),
            composer_border: alpha(0xf5_f5_f5, 0.05),
            shadow: false,
        }
    }

    /// `:root`: a near-white zinc canvas with white raised surfaces.
    pub fn light() -> Self {
        Self {
            appearance: Appearance::Light,
            background: hex(0xfc_fc_fc),
            foreground: hex(0x18_18_1b),
            card: hex(0xff_ff_ff),
            popover: hex(0xff_ff_ff),
            glass: hex(0xff_ff_ff),
            muted: hex(0xfa_fa_fa),
            muted_foreground: hex(0x71_71_7b),
            accent: hex(0xf4_f4_f5),
            border: hex(0xe4_e4_e7),
            input: hex(0xd4_d4_d8),
            primary: hex(0x1b_4e_d8),
            primary_hover: hex(0x2a_5a_dc),
            primary_foreground: hex(0xff_ff_ff),
            message_surface: hex(0xeb_eb_ed),
            icon_muted: hex(0x71_71_7b),
            destructive: hex(0xfb_2c_36),
            error_foreground: hex(0xc1_00_07),
            warning: hex(0xfe_9a_00),
            warning_foreground: hex(0xbb_4d_00),
            info_foreground: hex(0x14_47_e6),
            success_foreground: hex(0x00_7a_55),
            question_foreground: hex(0x4f_39_f6),
            sidebar: hex(0xfa_fa_fa),
            sidebar_foreground: hex(0x18_18_1b),
            sidebar_muted_foreground: hex(0x71_71_7b),
            sidebar_row_hover: hex(0xfc_fc_fc),
            sidebar_control_surface: hex(0xf4_f4_f5),
            sidebar_row_active: hex(0xff_ff_ff),
            sidebar_row_selected: hex(0xff_ff_ff),
            settings_nav: hex(0xfa_fa_fa),
            ring: hex(0x1b_4e_d8),
            secondary_label: hex(0x71_71_7b),
            sidebar_icon: hex(0x7e_7e_86),
            sidebar_border: hex(0xe4_e4_e7),
            code_background: hex(0xf7_f7_f8),
            code_block: hex(0xfa_fa_fa),
            code_block_border: alpha(0xe4_e4_e7, 0.7),
            composer: hex(0xff_ff_ff),
            composer_border: alpha(0x18_18_1b, 0.08),
            shadow: true,
        }
    }

    /// Points gpui-component's controls (text inputs, markdown, scrollbars) at these tokens, and
    /// code at a custom theme's `syntax` for this appearance.
    pub fn apply_to_components(&self, syntax: Option<&serde_json::Value>, cx: &mut gpui_kit::App) {
        use gpui_kit::component::{Theme as ComponentTheme, ThemeMode};
        let mode = if self.is_dark() {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        };
        ComponentTheme::change(mode, None, cx);
        let tokens = self.clone();
        ComponentTheme::update(cx, move |theme| {
            // The web app's rem: Tailwind's text-sm is 0.875rem = 14px.
            theme.font_size = crate::prefs::root_size();
            theme.font_family = crate::prefs::ui_font();
            theme.mono_font_family = crate::prefs::mono_font();
            theme.radius = radius();
            theme.radius_lg = radius_xl();
            theme.shadow = tokens.shadow;
            theme.focus_ring = false;
            // A steady caret: nothing repaints while the composer sits focused.
            theme.cursor_blink = gpui_kit::component::input::CursorBlink::steady();
            theme.background = tokens.background;
            theme.foreground = tokens.foreground;
            // gpui-kit draws only the chat markdown rules (table rows, hr) in this colour; the
            // app's own borders and inputs use their own tokens.
            theme.border = crate::thread_view::table_rule(&tokens);
            theme.input = tokens.input;
            theme.muted = tokens.code_background;
            theme.muted_foreground = tokens.muted_foreground;
            theme.accent = tokens.accent;
            theme.accent_foreground = tokens.foreground;
            theme.popover = tokens.popover;
            theme.popover_foreground = tokens.foreground;
            theme.primary = tokens.primary;
            theme.primary_hover = tokens.primary_hover;
            theme.primary_foreground = tokens.primary_foreground;
            theme.ring = tokens.primary;
            theme.caret = tokens.foreground;
            theme.link = tokens.info_foreground;
            theme.link_hover = tokens.info_foreground;
            theme.selection = selection(tokens.is_dark());
            theme.scrollbar = gpui_kit::transparent_black();
            // `ChatMarkdown` tables: no fill, hairline row rules.
            theme.table = gpui_kit::transparent_black();
            theme.table_even = gpui_kit::transparent_black();
            theme.table_head = gpui_kit::transparent_black();
            theme.table_head_foreground = tokens.foreground.opacity(0.9);
            theme.table_hover = gpui_kit::transparent_black();
            theme.table_row_border = tokens.foreground.opacity(0.048);
        });
        crate::highlight::install(self.is_dark(), syntax, cx);
    }
}

/// The web's built-in `MAINTAINER_THEMES` (`apps/web/src/themes`), their `ThemeColors` roles
/// per appearance, exported into `assets/settings/themes.json`.
pub static THEMES: std::sync::LazyLock<serde_json::Value> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/settings/themes.json")).unwrap_or_default()
});

impl Theme {
    /// A built-in theme's half for `appearance`.
    pub fn named(id: &str, appearance: Appearance) -> Option<Self> {
        let roles = THEMES["themes"]
            .as_array()?
            .iter()
            .find(|theme| theme["id"] == id)?
            .get("modes")?
            .get(crate::theme_palette::mode_key(appearance))?
            .as_object()?;
        let mut theme = Self::from_roles(roles, appearance);
        if id == "t3-chat" && theme.is_dark() {
            theme.composer_border = hex(0x24_1e_28);
        }
        Some(theme)
    }

    /// A palette's roles over the standard tokens the roles don't cover (status colors, the
    /// sidebar icon).
    pub fn from_roles(roles: &crate::theme_palette::Colors, appearance: Appearance) -> Self {
        let mut theme = Self::new(appearance);
        let set = |field: &mut Hsla, role: &str| {
            let color = crate::theme_palette::to_hex(crate::theme_palette::color(roles, role))
                .and_then(|hex| u32::from_str_radix(&format!("{hex:f<9}")[1..], 16).ok());
            if let Some(value) = color {
                *field = gpui_kit::rgba(value).into();
            }
        };
        set(&mut theme.background, "canvas");
        set(&mut theme.foreground, "text");
        set(&mut theme.card, "surface");
        set(&mut theme.popover, "surfaceOverlay");
        set(&mut theme.muted, "muted");
        set(&mut theme.muted_foreground, "mutedForeground");
        set(&mut theme.accent, "accentSurface");
        set(&mut theme.border, "border");
        set(&mut theme.input, "input");
        set(&mut theme.primary, "messageAction");
        set(&mut theme.primary_hover, "messageActionHover");
        set(&mut theme.primary_foreground, "messageActionForeground");
        set(&mut theme.message_surface, "messageSurface");
        set(&mut theme.icon_muted, "iconMuted");
        set(&mut theme.destructive, "error");
        set(&mut theme.error_foreground, "errorForeground");
        set(&mut theme.warning, "warning");
        set(&mut theme.warning_foreground, "warningForeground");
        set(&mut theme.sidebar, "sidebar");
        set(&mut theme.settings_nav, "sidebar");
        set(&mut theme.sidebar_foreground, "sidebarForeground");
        set(
            &mut theme.sidebar_muted_foreground,
            "sidebarMutedForeground",
        );
        set(&mut theme.sidebar_row_hover, "sidebarRowHover");
        set(&mut theme.sidebar_control_surface, "sidebarControlSurface");
        set(&mut theme.sidebar_row_active, "sidebarRowActive");
        set(&mut theme.sidebar_row_selected, "sidebarRowSelected");
        set(&mut theme.ring, "focus");
        set(&mut theme.sidebar_border, "sidebarBorder");
        set(&mut theme.secondary_label, "secondaryLabel");
        set(&mut theme.code_background, "codeBackground");
        set(&mut theme.composer, "surfaceRaised");
        set(&mut theme.composer_border, "toolbarBorder");
        if theme.is_dark() {
            theme.composer_border = mix(theme.input, theme.background, 0.3);
        }
        theme.code_block = theme.code_background;
        theme.code_block_border = theme.border;
        theme
    }
}

impl Theme {
    /// The colours as the contrast and glass settings leave them (the `--contrast-*` tokens and
    /// `--glass-opacity`).
    #[must_use]
    pub fn settled(mut self, contrast: f32, glass: f32) -> Self {
        // `dropdown-glass`: the surface at 18% over itself at the glass opacity.
        self.glass = mix(self.popover, self.background, 0.18 + 0.82 * glass);
        self.composer = mix(self.composer, self.background, glass);
        if contrast.to_bits() == 100f32.to_bits() {
            return self;
        }
        let base = contrast.min(100.) / 100.;
        let boost = (contrast - 100.).max(0.) / 100.;
        let target = if self.is_dark() {
            gpui_kit::white()
        } else {
            gpui_kit::black()
        };
        let ink = |color: Hsla, under: Hsla, boost: f32| {
            let color = mix_oklab(color, under, f64::from(base));
            mix_oklab(target, color, f64::from(boost))
        };
        let (page, side) = (self.background, self.sidebar);
        let (text, side_text) = (self.foreground, self.sidebar_foreground);
        let line = |color: Hsla, ink: Hsla| mix_alpha(ink, color.opacity(base), boost / 4.);
        self.ring = ink(self.ring, page, boost / 4.);
        for color in [
            &mut self.foreground,
            &mut self.muted_foreground,
            &mut self.secondary_label,
            &mut self.icon_muted,
        ] {
            *color = ink(*color, page, boost);
        }
        for color in [
            &mut self.sidebar_foreground,
            &mut self.sidebar_muted_foreground,
        ] {
            *color = ink(*color, side, boost);
        }
        self.sidebar_icon = mix(self.sidebar_muted_foreground, side, 0.85);
        for color in [&mut self.border, &mut self.input, &mut self.accent] {
            *color = line(*color, text);
        }
        for color in [
            &mut self.sidebar_border,
            &mut self.sidebar_row_hover,
            &mut self.sidebar_row_active,
            &mut self.sidebar_row_selected,
        ] {
            *color = line(*color, side_text);
        }
        self.composer_border = mix_alpha(text, self.composer_border, boost / 4.);
        self
    }
}

/// `color-mix(in srgb, a amount, b)` with alpha: channels mix premultiplied.
fn mix_alpha(a: Hsla, b: Hsla, amount: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    let alpha = a.a * amount + b.a * (1. - amount);
    if alpha <= 0. {
        return gpui_kit::transparent_black();
    }
    let channel = |x: f32, y: f32| (x * a.a * amount + y * b.a * (1. - amount)) / alpha;
    gpui_kit::Rgba {
        r: channel(a.r, b.r),
        g: channel(a.g, b.g),
        b: channel(a.b, b.b),
        a: alpha,
    }
    .into()
}

/// `color-mix(in srgb, a amount, b)` of opaque colours.
pub fn mix(a: Hsla, b: Hsla, amount: f32) -> Hsla {
    let (a, b) = (a.to_rgb(), b.to_rgb());
    let channel = |x: f32, y: f32| x * amount + y * (1. - amount);
    gpui_kit::Rgba {
        r: channel(a.r, b.r),
        g: channel(a.g, b.g),
        b: channel(a.b, b.b),
        a: 1.,
    }
    .into()
}
