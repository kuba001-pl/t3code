//! The client settings that change how things are drawn everywhere, held where every renderer can
//! read them without a context (`appInit.tsx` sets them on the document's root).

use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};

use gpui_kit::{App, Pixels, SharedString, px};
use serde_json::Value;

use crate::assets::{MONO_FONT, UI_FONT};
use crate::settings::store::client;
use crate::timeline::ToolCalls;

/// `--chat-content-max-width`.
const COMFORTABLE: f32 = 736.;
const WIDE: f32 = 1_152.;
/// `resolveTerminalFontSizePreference`: the code size, unless fonts are set apart.
const CODE_SIZE: f32 = 13.;

static CHAT_WIDTH: AtomicU32 = AtomicU32::new(COMFORTABLE.to_bits());
static BLUE_ORANGE: AtomicBool = AtomicBool::new(false);
static EFFORT_BARS: AtomicBool = AtomicBool::new(false);
static WORKING_SHELF: AtomicBool = AtomicBool::new(true);
static CLOCK: AtomicU8 = AtomicU8::new(0);
static TOOL_CALLS: AtomicU8 = AtomicU8::new(0);
static TERMINAL_SIZE: AtomicU32 = AtomicU32::new(CODE_SIZE.to_bits());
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

pub fn terminal_size() -> Pixels {
    px(f32::from_bits(TERMINAL_SIZE.load(Ordering::Relaxed)))
}

pub fn chat_width() -> Pixels {
    px(f32::from_bits(CHAT_WIDTH.load(Ordering::Relaxed)))
}

/// The diffs' blue and orange in place of green and red.
pub fn blue_orange() -> bool {
    BLUE_ORANGE.load(Ordering::Relaxed)
}

pub fn effort_bars() -> bool {
    EFFORT_BARS.load(Ordering::Relaxed)
}

/// The sidebar's Working section.
pub fn working_shelf() -> bool {
    WORKING_SHELF.load(Ordering::Relaxed)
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
    let bars = text("effortDisplay") == "bars";
    let language = text("language").to_owned();
    let apart = values.get("typographyAdvanced") == Some(&Value::Bool(true));
    let size = number(if apart {
        "fontSizeTerminal"
    } else {
        "fontSizeCode"
    });
    let size = size.map_or(CODE_SIZE, |size| size.round().clamp(8., 20.) as f32);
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

    let mut changed =
        CHAT_WIDTH.swap(chat_width.to_bits(), Ordering::Relaxed) != chat_width.to_bits();
    changed |= CLOCK.swap(clock, Ordering::Relaxed) != clock;
    changed |= TOOL_CALLS.swap(tool_calls, Ordering::Relaxed) != tool_calls;
    changed |= BLUE_ORANGE.swap(blue_orange, Ordering::Relaxed) != blue_orange;
    changed |= WORKING_SHELF.swap(shelf, Ordering::Relaxed) != shelf;
    changed |= EFFORT_BARS.swap(bars, Ordering::Relaxed) != bars;
    changed |= TERMINAL_SIZE.swap(size.to_bits(), Ordering::Relaxed) != size.to_bits();
    changed |= crate::i18n::select(&language);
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
