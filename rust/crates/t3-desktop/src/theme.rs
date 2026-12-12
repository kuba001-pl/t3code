//! Dark theme tokens for the desktop shell. The single place colors and sizes live.

use gpui_kit::{Hsla, Pixels, px, rgb};

pub struct Theme {
    pub background: Hsla,
    pub sidebar: Hsla,
    pub border: Hsla,
    pub foreground: Hsla,
    pub muted_foreground: Hsla,
    pub sidebar_width: Pixels,
}

impl Theme {
    pub fn dark() -> Self {
        Self {
            background: rgb(0x0a_0a_0a).into(),
            sidebar: rgb(0x14_14_14).into(),
            border: rgb(0x26_26_26).into(),
            foreground: rgb(0xfa_fa_fa).into(),
            muted_foreground: rgb(0xa1_a1_a1).into(),
            sidebar_width: px(260.),
        }
    }
}
