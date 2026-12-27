//! `Alert`: a tinted card with a glyph, a title, what it says and its actions.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Div, FontWeight, Hsla, ParentElement as _, SharedString, Styled as _, div,
};

use crate::prefs::dp;
use crate::theme::{Theme, mix, radius_xl};
use crate::ui::icon;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Error,
    Warning,
}

pub struct Alert {
    pub tone: Tone,
    pub glyph: &'static str,
    /// The glyph's own color, not the tone's.
    pub glyph_ink: Option<Hsla>,
    pub title: Option<SharedString>,
    pub body: AnyElement,
    pub action: Option<AnyElement>,
    /// `size="compact"`: smaller text and padding.
    pub compact: bool,
    /// `surface="glass"`: it lies over the conversation, so the page shows through its tint alone.
    pub glass: bool,
}

impl Alert {
    pub fn draw(self, theme: &Theme) -> Div {
        let strength = if theme.is_dark() { 0.16 } else { 0.08 };
        let (border, tint, title, body, glyph) = match self.tone {
            Tone::Plain => (
                theme.border,
                if theme.is_dark() {
                    theme.input.opacity(0.32)
                } else {
                    gpui_kit::transparent_black()
                },
                theme.foreground,
                theme.muted_foreground,
                theme.muted_foreground,
            ),
            Tone::Error => (
                theme.destructive.opacity(0.32),
                theme.destructive.opacity(strength),
                theme.error_foreground,
                theme.error_foreground.opacity(0.8),
                theme.destructive,
            ),
            Tone::Warning => (
                theme.warning.opacity(0.32),
                theme.warning.opacity(strength),
                theme.warning_foreground,
                theme.warning_foreground.opacity(0.8),
                theme.warning,
            ),
        };
        let surface = match self.tone {
            _ if !self.glass => tint,
            Tone::Plain => theme.background,
            Tone::Error => mix(theme.destructive, theme.background, 0.04),
            Tone::Warning => mix(theme.warning, theme.background, 0.04),
        };
        let line = dp(if self.compact { 16. } else { 20. });
        let slot = || div().flex().flex_none().items_center().h(line);
        div()
            .rounded(radius_xl())
            .border_1()
            .border_color(border)
            .bg(surface)
            .map(|card| {
                if self.compact {
                    card.px_3().py_2().text_xs()
                } else {
                    card.px(dp(14.)).py_3().text_sm()
                }
            })
            .line_height(line)
            .child(
                div()
                    .flex()
                    .items_start()
                    .gap_2()
                    .when(self.action.is_some(), |row| row.min_h(dp(24.)).pt(dp(2.)))
                    .child(slot().child(icon(self.glyph, dp(16.), self.glyph_ink.unwrap_or(glyph))))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(dp(2.))
                            .children(self.title.map(|text| {
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(title)
                                    .child(text)
                            }))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(dp(if self.compact { 8. } else { 10. }))
                                    .text_color(body)
                                    .child(self.body),
                            ),
                    )
                    .children(self.action.map(|action| slot().gap_1().child(action))),
            )
    }
}
