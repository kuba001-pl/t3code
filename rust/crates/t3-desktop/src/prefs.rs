//! The client settings that change how things are drawn everywhere, held where every renderer can
//! read them without a context (`appInit.tsx` sets them on the document's root).

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, RwLock};

use gpui_kit::{App, Font, FontFeatures, Pixels, SharedString, Styled, px};
use serde_json::Value;

use crate::assets::{MONO_FONT, UI_FONT};
use crate::settings::store::client;
use crate::timeline::ToolCalls;

/// `--chat-content-max-width`.
const COMFORTABLE: f32 = 736.;
const WIDE: f32 = 1_152.;
/// `resolveTerminalFontSizePreference`: the code size, unless fonts are set apart.
const CODE_SIZE: f32 = 13.;
/// `text-sm`, unless fonts are set apart.
const PROMPT_SIZE: f32 = 14.;
const ROOT_SIZE: f32 = 16.;

static CHAT_WIDTH: AtomicU32 = AtomicU32::new(COMFORTABLE.to_bits());
static BLUE_ORANGE: AtomicBool = AtomicBool::new(false);
static EFFORT_BARS: AtomicBool = AtomicBool::new(false);
static MATH: AtomicBool = AtomicBool::new(true);
static WORKING_SHELF: AtomicBool = AtomicBool::new(true);
static FOLDERS: AtomicBool = AtomicBool::new(false);
static FOLDER_LINES: AtomicBool = AtomicBool::new(false);
static CLOCK: AtomicU8 = AtomicU8::new(0);
static TOOL_CALLS: AtomicU8 = AtomicU8::new(0);
static TERMINAL_SIZE: AtomicU32 = AtomicU32::new(CODE_SIZE.to_bits());
static CODE: AtomicU32 = AtomicU32::new(CODE_SIZE.to_bits());
static PROMPT: AtomicU32 = AtomicU32::new(PROMPT_SIZE.to_bits());
/// The interface size over its default of 16.
static SCALE: AtomicU32 = AtomicU32::new(1f32.to_bits());
/// `appearanceContrast` and `glassOpacity`, in percent.
static CONTRAST: AtomicU32 = AtomicU32::new(100f32.to_bits());
static GLASS: AtomicU32 = AtomicU32::new(80f32.to_bits());
static FONTS: RwLock<Fonts> = RwLock::new(Fonts {
    ui: SharedString::new_static(UI_FONT),
    mono: SharedString::new_static(MONO_FONT),
    composer: None,
    terminal: SharedString::new_static(MONO_FONT),
});

#[derive(Clone, PartialEq)]
struct Fonts {
    ui: SharedString,
    mono: SharedString,
    composer: Option<SharedString>,
    terminal: SharedString,
}

fn fonts() -> Fonts {
    FONTS
        .read()
        .map_or_else(|held| held.into_inner().clone(), |held| held.clone())
}

/// Whether letters advance by whole pixels, as in Chromium on a display with a scale of 1.
static WHOLE_PIXELS: AtomicBool = AtomicBool::new(false);

/// Takes over the scale of the display the window is on, before anything is drawn.
pub fn set_display_scale(scale: f32) {
    WHOLE_PIXELS.store(scale <= 1., Ordering::Relaxed);
}

/// The features every text is drawn with, besides its own. `wpix` is known to the vendored text
/// system only: see `rust/vendor/README.md`.
pub fn font_features(own: &[(&str, u32)]) -> FontFeatures {
    let whole = WHOLE_PIXELS.load(Ordering::Relaxed);
    let whole = whole.then(|| ("wpix".to_owned(), 1));
    let own = own.iter().map(|(tag, value)| ((*tag).to_owned(), *value));
    FontFeatures(Arc::new(own.chain(whole).collect()))
}

/// `tabular-nums`.
pub fn tabular<E: Styled>(element: E) -> E {
    element.font_features(font_features(&[("tnum", 1)]))
}

/// `letter-spacing` in ems, as a font feature of the vendored text system.
pub fn letter_spacing(ems: f32) -> (&'static str, u32) {
    ("trak", ((ems * 1000.).round() as i32).cast_unsigned())
}

/// `tracking-tight`.
pub fn tight() -> FontFeatures {
    font_features(&[letter_spacing(-0.025)])
}

/// A font for text the app shapes by itself.
pub fn font(family: impl Into<SharedString>) -> Font {
    let mut font = gpui_kit::font(family);
    font.features = font_features(&[]);
    font
}

pub fn ui_font() -> SharedString {
    fonts().ui
}

pub fn mono_font() -> SharedString {
    fonts().mono
}

pub fn composer_font() -> SharedString {
    let fonts = fonts();
    fonts.composer.unwrap_or(fonts.ui)
}

pub fn terminal_font() -> SharedString {
    fonts().terminal
}

fn read(value: &AtomicU32) -> f32 {
    f32::from_bits(value.load(Ordering::Relaxed))
}

pub fn terminal_size() -> Pixels {
    px(read(&TERMINAL_SIZE))
}

/// `--font-size-code`.
pub fn code_size() -> Pixels {
    px(read(&CODE))
}

/// `--font-size-prompt`.
pub fn prompt_size() -> Pixels {
    px(read(&PROMPT))
}

/// A length the web gives in rem, written in pixels of the default interface size.
pub fn dp(length: f32) -> Pixels {
    px(scaled(length))
}

pub fn scaled(length: f32) -> f32 {
    length * read(&SCALE)
}

/// The reverse of [`dp`].
pub fn units(length: Pixels) -> f32 {
    f32::from(length) / read(&SCALE)
}

/// The document's root size, which the kit's own rem lengths follow.
pub fn root_size() -> Pixels {
    dp(ROOT_SIZE)
}

pub fn contrast() -> f32 {
    read(&CONTRAST)
}

/// `--appearance-contrast-boost`, as a share.
pub fn contrast_boost() -> f32 {
    (contrast() - 100.).max(0.) / 100.
}

/// `--glass-opacity`, as a share.
pub fn glass() -> f32 {
    read(&GLASS) / 100.
}

pub fn chat_width() -> Pixels {
    dp(read(&CHAT_WIDTH))
}

/// The diffs' blue and orange in place of green and red.
pub fn blue_orange() -> bool {
    BLUE_ORANGE.load(Ordering::Relaxed)
}

pub fn effort_bars() -> bool {
    EFFORT_BARS.load(Ordering::Relaxed)
}

/// `mathRenderingEnabled`.
pub fn math() -> bool {
    MATH.load(Ordering::Relaxed)
}

/// The sidebar's Working section. Folders already separate the work, so they go without it.
pub fn working_shelf() -> bool {
    WORKING_SHELF.load(Ordering::Relaxed) && !folders()
}

/// `boringSidebarEnabled`: the sidebar's threads in project folders.
pub fn folders() -> bool {
    FOLDERS.load(Ordering::Relaxed)
}

/// `boringSidebarMultilineRows`.
pub fn folder_lines() -> bool {
    FOLDER_LINES.load(Ordering::Relaxed)
}

/// A 12-hour clock or not, where the setting says so.
pub fn hour12() -> Option<bool> {
    match CLOCK.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

pub fn tool_calls() -> ToolCalls {
    match TOOL_CALLS.load(Ordering::Relaxed) {
        1 => ToolCalls::HideSuccessful,
        2 => ToolCalls::HideAll,
        3 => ToolCalls::Zen,
        _ => ToolCalls::All,
    }
}

/// The first family of a CSS list that is installed.
fn installed(list: &str, known: &[String]) -> Option<SharedString> {
    list.split(',')
        .map(|name| name.trim().trim_matches(['"', '\'']))
        .find_map(|name| {
            let found = known
                .iter()
                .find(|known| known.eq_ignore_ascii_case(name))?;
            Some(found.clone().into())
        })
}

fn swap(held: &AtomicU32, value: f32) -> bool {
    held.swap(value.to_bits(), Ordering::Relaxed) != value.to_bits()
}

/// Takes the settings over, and redraws every window when something changed.
pub fn apply(cx: &mut App) {
    let values = &client(cx).values;
    let text = |key: &str| values.get(key).and_then(Value::as_str).unwrap_or_default();
    let number = |key: &str| values.get(key).and_then(Value::as_f64);
    let chat_width = match text("chatWidth") {
        "wide" => WIDE,
        "full" => f32::from(u16::MAX),
        _ => COMFORTABLE,
    };
    let clock = match text("timestampFormat") {
        "12-hour" => 1,
        "24-hour" => 2,
        _ => 0,
    };
    let tool_calls = match text("toolCallVisibility") {
        "hideSuccessful" => 1,
        "hideAll" => 2,
        "zen" => 3,
        _ => 0,
    };
    let blue_orange = text("diffColorScheme") == "blue-orange";
    let shelf = values.get("sidebarWorkingShelfEnabled") != Some(&Value::Bool(false));
    let on = |key: &str| values.get(key) == Some(&Value::Bool(true));
    let (folders, folder_lines) = (on("boringSidebarEnabled"), on("boringSidebarMultilineRows"));
    let math = values.get("mathRenderingEnabled") != Some(&Value::Bool(false));
    let bars = text("effortDisplay") == "bars";
    let language = text("language").to_owned();
    let apart = values.get("typographyAdvanced") == Some(&Value::Bool(true));
    let size = number(if apart {
        "fontSizeTerminal"
    } else {
        "fontSizeCode"
    });
    let size = size.map_or(CODE_SIZE, |size| size.round().clamp(8., 20.) as f32);
    let within = |key: &str, default: f32, low: f64, high: f64| {
        number(key).map_or(default, |size| size.round().clamp(low, high) as f32)
    };
    let scale = within("fontSizeInterface", ROOT_SIZE, 12., 20.) / ROOT_SIZE;
    let prompt = if apart {
        within("fontSizePrompt", PROMPT_SIZE, 12., 20.)
    } else {
        PROMPT_SIZE * scale
    };
    let code = within("fontSizeCode", CODE_SIZE, 10., 18.);
    let contrast = within("appearanceContrast", 100., 50., 200.);
    let glass = within("glassOpacity", 80., 40., 100.);
    let families = [
        "fontFamilySans",
        "fontFamilyCode",
        "fontFamilyComposer",
        "fontFamilyTerminal",
    ]
    .map(|key| text(key).to_owned());
    let known = if families.iter().all(String::is_empty) {
        Vec::new()
    } else {
        cx.text_system().all_font_names()
    };
    let [ui, mono, composer, terminal] = families.map(|list| installed(&list, &known));
    let mono = mono.unwrap_or(MONO_FONT.into());
    let next = Fonts {
        ui: ui.unwrap_or(UI_FONT.into()),
        composer: composer.filter(|_| apart),
        terminal: if apart {
            terminal.unwrap_or(MONO_FONT.into())
        } else {
            mono.clone()
        },
        mono,
    };

    let mut changed = swap(&CHAT_WIDTH, chat_width);
    changed |= CLOCK.swap(clock, Ordering::Relaxed) != clock;
    changed |= TOOL_CALLS.swap(tool_calls, Ordering::Relaxed) != tool_calls;
    changed |= BLUE_ORANGE.swap(blue_orange, Ordering::Relaxed) != blue_orange;
    changed |= WORKING_SHELF.swap(shelf, Ordering::Relaxed) != shelf;
    changed |= FOLDERS.swap(folders, Ordering::Relaxed) != folders;
    changed |= FOLDER_LINES.swap(folder_lines, Ordering::Relaxed) != folder_lines;
    changed |= MATH.swap(math, Ordering::Relaxed) != math;
    changed |= EFFORT_BARS.swap(bars, Ordering::Relaxed) != bars;
    changed |= swap(&TERMINAL_SIZE, size);
    changed |= swap(&CODE, code) | swap(&PROMPT, prompt);
    changed |= crate::i18n::select(&language);
    let resized = swap(&SCALE, scale);
    if swap(&CONTRAST, contrast) | swap(&GLASS, glass) {
        crate::repaint_theme(cx);
        changed = true;
    }
    if resized {
        let root = root_size();
        gpui_kit::component::Theme::update(cx, |theme| {
            theme.font_size = root;
            theme.radius = crate::theme::radius();
            theme.radius_lg = crate::theme::radius_xl();
        });
        changed = true;
    }
    if fonts() != next {
        gpui_kit::component::Theme::update(cx, |theme| {
            theme.font_family = next.ui.clone();
            theme.mono_font_family = next.mono.clone();
        });
        if let Ok(mut held) = FONTS.write() {
            *held = next;
        }
        changed = true;
    }
    if changed {
        cx.refresh_windows();
    }
}
