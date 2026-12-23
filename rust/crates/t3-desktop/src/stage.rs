//! How a Dev or Nightly environment is marked (`SidebarStageBackdrop.tsx`): its artwork behind the
//! sidebar's header and in the send button, a version pill, or nothing.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, LazyLock};

use gpui_kit::{App, Image, ImageFormat, Img, Styled, img, px};
use serde_json::Value;

use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::Appearance;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Channel {
    Dev,
    Nightly,
}

impl Channel {
    /// The channel names are part of the product's name, so no language changes them.
    pub fn name(self) -> &'static str {
        match self {
            Self::Dev => "Dev",
            Self::Nightly => "Nightly",
        }
    }

    fn art(self) -> &'static str {
        match self {
            Self::Dev => include_str!("../assets/settings/stage-dev.svg"),
            Self::Nightly => include_str!("../assets/settings/stage-nightly.svg"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mark {
    Artwork(Channel),
    Pill(Channel),
    None,
}

impl Mark {
    pub fn artwork(self) -> Option<Channel> {
        match self {
            Self::Artwork(channel) => Some(channel),
            _ => None,
        }
    }
}

/// `useEnvironmentStageLabel`: the main server's channel, else this build's.
pub fn channel(session: &Session) -> Option<Channel> {
    let nightly = session.server_version().is_some_and(|version| {
        ["-nightly.", "-preview."]
            .iter()
            .any(|mark| version.contains(mark))
    });
    if nightly {
        Some(Channel::Nightly)
    } else {
        cfg!(debug_assertions).then_some(Channel::Dev)
    }
}

/// `resolveServerBackedAppDisplayName`.
pub fn app_name(session: &Session) -> String {
    match channel(session) {
        Some(channel) => format!("T3 Code ({})", channel.name()),
        None => "T3 Code".to_owned(),
    }
}

/// `useEnvironmentIdentificationMode` and what it draws. Themes other than the built-in ones with
/// artwork of their own show the pill in its place.
pub fn mark(channel: Option<Channel>, appearance: Appearance, cx: &mut App) -> Mark {
    let mode = crate::settings::store::client_value("environmentIdentificationMode", cx);
    let artwork = match mode.as_str().unwrap_or("artwork") {
        "none" => return Mark::None,
        "pill" => return channel.map_or(Mark::None, Mark::Pill),
        "nightly-artwork" => Some(Channel::Nightly),
        "dev-artwork" => Some(Channel::Dev),
        _ => channel,
    };
    if theme_lacks_art(appearance, cx) {
        return channel.map_or(Mark::None, Mark::Pill);
    }
    artwork.map_or(Mark::None, Mark::Artwork)
}

fn theme_lacks_art(appearance: Appearance, cx: &mut App) -> bool {
    let theme = crate::theme_half(appearance, cx);
    theme.is_some_and(|id| COLORS[id.as_str()].is_null())
}

/// `environmentIdentificationDescription`.
pub fn description(channel: Option<Channel>, appearance: Appearance, cx: &mut App) -> &'static str {
    let mode = crate::settings::store::client_value("environmentIdentificationMode", cx);
    let art = match mode.as_str().unwrap_or("artwork") {
        "none" | "pill" => false,
        "nightly-artwork" | "dev-artwork" => true,
        _ => channel.is_some(),
    };
    match (art && theme_lacks_art(appearance, cx), channel.is_some()) {
        (true, true) => {
            t("Only built-in themes show artwork, so this theme shows the version pill.")
        }
        (true, false) => t("Only built-in themes show artwork."),
        (false, true) => t("Choose how Dev and Nightly environments are identified."),
        (false, false) => t("Show Dev or Nightly artwork in the sidebar header."),
    }
}

/// The art's `--stage-*` colours of T3 Code and of each theme that has its own, from `index.css`.
static COLORS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../assets/settings/stage-colors.json")).unwrap_or_default()
});

/// `sidebar-stage-backdrop`: the art fades into the sidebar towards its lower edge. The stops are
/// the web's mask times what its overlay leaves.
const FADE: &str = concat!(
    r##"<linearGradient id="fade" x1="0" y1="0" x2="0" y2="96" gradientUnits="userSpaceOnUse">"##,
    r##"<stop offset=".28" stop-color="#fff"/><stop offset=".4" stop-color="#fff" stop-opacity=".9"/>"##,
    r##"<stop offset=".52" stop-color="#fff" stop-opacity=".7"/><stop offset=".55" stop-color="#fff" stop-opacity=".63"/>"##,
    r##"<stop offset=".64" stop-color="#fff" stop-opacity=".318"/><stop offset=".75" stop-color="#fff" stop-opacity=".083"/>"##,
    r##"<stop offset=".85" stop-color="#fff" stop-opacity=".008"/><stop offset=".92" stop-color="#fff" stop-opacity="0"/>"##,
    r##"</linearGradient><mask id="shown" maskUnits="userSpaceOnUse" x="0" y="0" width="2400" height="96">"##,
    r##"<rect width="2400" height="96" fill="url(#fade)"/></mask>"##,
);

/// The header's art: 80px high, and wide enough for any sidebar.
pub fn header(channel: Channel, appearance: Appearance, cx: &mut App) -> Img {
    img(picture(channel, true, appearance, cx))
        .w(dp(2_000.))
        .h(dp(80.))
}

/// The send button's art, `size` wide (`StageBackdropButtonArt`).
pub fn button(channel: Channel, size: f32, appearance: Appearance, cx: &mut App) -> Img {
    img(picture(channel, false, appearance, cx))
        .size(dp(size))
        .rounded(px(999.))
}

fn picture(channel: Channel, header: bool, appearance: Appearance, cx: &mut App) -> Arc<Image> {
    type Key = (Channel, bool, bool, Option<String>);
    thread_local! {
        static DRAWN: RefCell<HashMap<Key, Arc<Image>>> = RefCell::default();
    }
    let theme = crate::theme_half(appearance, cx);
    let dark = appearance == Appearance::Dark;
    let key = (channel, header, dark, theme);
    DRAWN.with_borrow_mut(|drawn| {
        if let Some(known) = drawn.get(&key) {
            return known.clone();
        }
        let svg = draw(channel, header, dark, key.3.as_deref());
        let image = Arc::new(Image::from_bytes(ImageFormat::Svg, svg.into_bytes()));
        drawn.insert(key, image.clone());
        image
    })
}

fn draw(channel: Channel, header: bool, dark: bool, theme: Option<&str>) -> String {
    let own = theme.map(|id| &COLORS[id]).filter(|own| own.is_object());
    let colors = &own.unwrap_or(&COLORS["t3-code"])[if dark { "dark" } else { "light" }];
    let mut art = channel.art().to_owned();
    for (name, color) in colors.as_object().into_iter().flatten() {
        art = art.replace(
            &format!("#{{{name}}}"),
            &format!("#{}", color.as_str().unwrap_or_default()),
        );
    }
    let left = match (header, channel) {
        (true, _) => 0,
        (false, Channel::Nightly) => 96,
        (false, Channel::Dev) => 64,
    };
    let (size, width) = if header {
        (r#"width="2000" height="80""#, 2_400)
    } else {
        (r#"width="64" height="64""#, 96)
    };
    // `width="100%"` of the web's far wider picture.
    let art = art.replace(r#"width="100%""#, r#"width="2400""#);
    let art = if header {
        format!(r#"{FADE}<g mask="url(#shown)">{art}</g>"#)
    } else {
        art
    };
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" {size} fill="none" viewBox="{left} 0 {width} 96">{art}</svg>"#
    )
}

#[cfg(test)]
mod tests {
    use super::{COLORS, Channel, draw};

    #[test]
    fn every_theme_colours_the_whole_art() {
        for theme in COLORS.as_object().expect("themes").keys() {
            for channel in [Channel::Dev, Channel::Nightly] {
                let art = draw(channel, true, true, Some(theme));
                assert!(!art.contains("#{"), "{theme} leaves a colour open");
                assert!(roxmltree::Document::parse(&art).is_ok());
            }
        }
    }
}
