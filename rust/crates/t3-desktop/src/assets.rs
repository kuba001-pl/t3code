//! Icons, images and fonts. The SVGs are the Lucide icons and provider marks the web app draws
//! (`assets/icons`, embedded by `build.rs`); the fonts are static cuts of the web app's Inter
//! Variable (`@fontsource-variable/inter`, latin subset), one per weight the UI uses, because
//! GPUI selects faces by weight rather than setting the variation axis.

use std::borrow::Cow;

use gpui_kit::{App, AssetSource, Result, SharedString};

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

pub static INTER: [&[u8]; 4] = [
    include_bytes!("../assets/fonts/Inter-Regular.ttf"),
    include_bytes!("../assets/fonts/Inter-Medium.ttf"),
    include_bytes!("../assets/fonts/Inter-SemiBold.ttf"),
    include_bytes!("../assets/fonts/Inter-Bold.ttf"),
];
pub const UI_FONT: &str = "Inter";
/// `ui-monospace, …, "Liberation Mono", monospace` resolves to Liberation Mono on Linux.
pub const MONO_FONT: &str = "Liberation Mono";

/// What every text of the window inherits: whole-pixel letters where Chromium has them, and
/// colour emoji before cosmic-text's Unix list, which reaches DejaVu Sans (monochrome emoticons)
/// first; browsers draw emoji from the emoji font. Needs the vendored `gpui-pre-wgpu` patch.
/// The Chinese, Japanese and Korean face is named because cosmic-text only takes a face of the
/// exact weight, which for semibold is a serif one.
pub fn base_text<E: gpui_kit::Styled>(mut element: E) -> E {
    let wide = match crate::i18n::language() {
        "zh" => "Noto Sans CJK SC",
        "ko" => "Noto Sans CJK KR",
        _ => "Noto Sans CJK JP",
    };
    element.text_style().font_fallbacks = Some(gpui_kit::FontFallbacks::from_fonts(vec![
        "Noto Color Emoji".into(),
        "DejaVu Sans".into(),
        wide.into(),
    ]));
    element.text_style().font_features = Some(crate::prefs::font_features(&[]));
    element
}

pub fn load_fonts(cx: &mut App) {
    let faces = INTER.iter().map(|bytes| Cow::Borrowed(*bytes)).collect();
    if let Err(error) = cx.text_system().add_fonts(faces) {
        eprintln!("could not load Inter: {error}");
    }
}

/// Lucide's stroke of 2 drawn at 1.75 (`index.css`: `svg.lucide[stroke-width="2"]`).
fn lighter(path: &str, svg: &[u8]) -> Option<Vec<u8>> {
    const STROKE: &str = "stroke-width=\"2\"";
    let svg = std::str::from_utf8(svg).ok()?;
    let lucide = path.starts_with("icons/") && !path.starts_with("icons/pierre-");
    (lucide && svg.contains(STROKE))
        .then(|| svg.replace(STROKE, "stroke-width=\"1.75\"").into_bytes())
}

pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = EMBEDDED.iter().find(|(name, _)| *name == path) {
            return Ok(Some(match lighter(path, bytes) {
                Some(svg) => Cow::Owned(svg),
                None => Cow::Borrowed(*bytes),
            }));
        }
        if let Some(name) = path.strip_prefix(crate::lucide::PREFIX) {
            return Ok(crate::lucide::svg(name).map(Cow::Owned));
        }
        gpui_kit::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut names = gpui_kit::assets::Assets.list(path)?;
        names.extend(
            EMBEDDED
                .iter()
                .filter(|(name, _)| name.starts_with(path))
                .map(|(name, _)| SharedString::from(*name)),
        );
        Ok(names)
    }
}
