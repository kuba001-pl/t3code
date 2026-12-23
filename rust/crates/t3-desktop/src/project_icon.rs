//! A project's mark: its chosen Lucide icon, its favicon, or the two-letter monogram tile the web
//! app derives from the name (`ProjectFavicon.tsx`, `apps/web/src/projectIdentity.ts`,
//! `packages/shared/src/projectMonogram.ts`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, FontWeight, Hsla, IntoElement, ParentElement, Pixels, Styled, StyledImage as _,
    div, px, rgb,
};
use serde_json::Value;
use t3_client::t3_protocol::shell::ProjectShell;

use crate::i18n::t;
use crate::prefs::{dp, mono_font};
use crate::theme::Theme;
use crate::ui::icon;

thread_local! {
    /// Loaded favicons by `getProjectFaviconResourceKey` (root and chosen path); `None` once the
    /// server said the project has none. Filled by `Session::load_favicons`.
    static FAVICONS: RefCell<HashMap<String, Option<Favicon>>> = RefCell::default();
}

/// A decoded favicon and its width over height (1 when the format's size isn't read).
#[derive(Clone)]
pub struct Favicon {
    pub image: Arc<gpui_kit::Image>,
    pub aspect: f32,
}

/// The favicon cache key for a project.
pub fn favicon_key(project: &ProjectShell) -> String {
    let path = project
        .extra
        .get("faviconPath")
        .and_then(Value::as_str)
        .unwrap_or_default();
    // Two machines can hold different projects at the same path.
    format!(
        "{}\u{0}{}\u{0}{path}",
        project.server, project.workspace_root
    )
}

pub fn favicon_known(key: &str) -> bool {
    FAVICONS.with(|cache| cache.borrow().contains_key(key))
}

pub fn set_favicon(key: String, image: Option<Favicon>) {
    FAVICONS.with(|cache| cache.borrow_mut().insert(key, image));
}

fn favicon(project: &ProjectShell) -> Option<Favicon> {
    FAVICONS.with(|cache| cache.borrow().get(&favicon_key(project)).cloned().flatten())
}

/// `PROJECT_ICON_COLORS` order; each is Tailwind `-600` (light) and `-400` (dark).
const COLORS: &[(&str, u32, u32)] = &[
    ("gray", 0x4a_55_65, 0x99_a1_af),
    ("red", 0xe7_00_0b, 0xff_64_67),
    ("orange", 0xf5_49_00, 0xff_89_04),
    ("amber", 0xe1_71_00, 0xff_b9_00),
    ("yellow", 0xd0_87_00, 0xfd_c7_00),
    ("lime", 0x5e_a5_00, 0x9a_e6_00),
    ("green", 0x00_a6_3e, 0x05_df_72),
    ("emerald", 0x00_99_66, 0x00_d4_92),
    ("teal", 0x00_96_89, 0x00_d5_be),
    ("cyan", 0x00_92_b8, 0x00_d3_f2),
    ("sky", 0x00_84_d1, 0x00_bc_ff),
    ("blue", 0x15_5d_fc, 0x51_a2_ff),
    ("indigo", 0x4f_39_f6, 0x7c_86_ff),
    ("violet", 0x7f_22_fe, 0xa6_84_ff),
    ("purple", 0x98_10_fa, 0xc2_7a_ff),
    ("fuchsia", 0xc8_00_de, 0xed_6a_ff),
    ("pink", 0xe6_00_76, 0xfb_64_b6),
    ("rose", 0xec_00_3f, 0xff_63_7e),
];

/// `projectColor`: a 31-multiplier hash of the lowercased name over the palette.
pub fn color_index(name: &str) -> usize {
    let seed = name.trim().to_lowercase();
    let seed = if seed.is_empty() {
        "project".into()
    } else {
        seed
    };
    seed.chars()
        .fold(0, |index, ch| (index * 31 + ch as usize) % COLORS.len())
}

/// `projectMonogram` for letters and digits: first letter, then the first digit after it, else
/// the last word's first letter, else the first word's last letter.
pub fn monogram(name: &str) -> String {
    let words: Vec<Vec<char>> = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(|word| word.chars().collect())
        .collect();
    let Some(first_word) = words.first() else {
        return t("PR").into();
    };
    let first = first_word[0];
    let second = first_word[1..]
        .iter()
        .copied()
        .find(|ch| ch.is_numeric())
        .or_else(|| (words.len() > 1).then(|| words[words.len() - 1][0]))
        .unwrap_or(*first_word.last().unwrap_or(&first));
    first.to_uppercase().chain(second.to_uppercase()).collect()
}

fn palette(name: &str, theme: &Theme) -> Hsla {
    let (_, light, dark) = COLORS
        .iter()
        .find(|(color, _, _)| *color == name)
        .unwrap_or(&COLORS[11]);
    rgb(if theme.is_dark() { *dark } else { *light }).into()
}

/// The 16px (or `size`) mark drawn before a project's name.
pub fn project_icon(
    project: Option<&ProjectShell>,
    title: &str,
    size: Pixels,
    theme: &Theme,
) -> AnyElement {
    project_icon_with(project, title, size, theme, false)
}

/// `project_icon`, optionally `opacity-40 grayscale` (settled rows at rest).
pub fn project_icon_with(
    project: Option<&ProjectShell>,
    title: &str,
    size: Pixels,
    theme: &Theme,
    dimmed: bool,
) -> AnyElement {
    let tone = |color: Hsla| {
        if dimmed {
            Hsla { s: 0., ..color }.opacity(0.4)
        } else {
            color
        }
    };
    let chosen = project.and_then(|project| project.extra.get("projectIcon"));
    if let Some(Value::Object(chosen)) = chosen
        && chosen.get("kind").and_then(Value::as_str) == Some("lucide")
        && let Some(name) = chosen.get("name").and_then(Value::as_str)
    {
        let color = palette(
            chosen
                .get("color")
                .and_then(Value::as_str)
                .unwrap_or("gray"),
            theme,
        );
        return icon(name, size, tone(color)).into_any_element();
    }
    // `ProjectFaviconImage`: `size-3.5 rounded-[25%] object-contain`.
    if let Some(favicon) = project.and_then(favicon) {
        // The web rounds the square box and the contained image sits inside it, so a letterboxed
        // image keeps only the part of the corner that reaches it; GPUI rounds the drawn image.
        let short = f32::from(size) / favicon.aspect.max(1. / favicon.aspect);
        let inset = (f32::from(size) - short) / 2.;
        return gpui_kit::img(gpui_kit::ImageSource::Image(favicon.image))
            .size(size)
            .flex_none()
            .rounded(px((f32::from(size) * 0.25 - inset).max(0.)))
            .object_fit(gpui_kit::ObjectFit::Contain)
            .when(dimmed, |image| image.grayscale(true).opacity(0.4))
            .into_any_element();
    }
    let color = palette(COLORS[color_index(title)].0, theme);
    let (tile, color) = if dimmed {
        (tone(color.opacity(0.14)), tone(color))
    } else {
        (color.opacity(0.14), color)
    };
    let text = monogram(title);
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(size)
        .rounded(size * 0.25)
        .bg(tile)
        .text_color(color)
        .font_family(mono_font())
        .font_weight(FontWeight::BOLD)
        .text_size(size * (8.25 / 16.))
        .line_height(size)
        .child(text)
        .into_any_element()
}

/// `px(16.)` re-exported for callers that only need the default size.
pub fn icon_size() -> Pixels {
    dp(16.)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monograms_match_the_web() {
        assert_eq!(monogram("t3-probe"), "T3");
        assert_eq!(monogram("server"), "SR");
        assert_eq!(monogram("RAGE9-Studio"), "R9");
        assert_eq!(monogram("revictory"), "RY");
        assert_eq!(monogram(""), "PR");
    }

    #[test]
    fn colors_match_the_web() {
        assert_eq!(COLORS[color_index("t3-probe")].0, "pink");
    }
}
