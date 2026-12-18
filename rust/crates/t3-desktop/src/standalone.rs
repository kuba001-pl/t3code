//! `StandalonePage` (`components/ui/standalone-page.tsx`): the centred card the pairing and
//! recovery screens use, with its header, error alert and note box.

use gpui_kit::{
    AnyElement, BoxShadow, Div, FontWeight, IntoElement, ParentElement, Styled, div, point, px,
    svg,
};

use crate::settings::widgets::{fade, field_bg, shadow_xs};
use crate::theme::{RADIUS, RADIUS_2XL, RADIUS_XL, Theme};

/// The page: `bg-background px-4 py-10`, the card `max-w-xl rounded-2xl border p-6` in
/// `dialog-glass` (background/80 over the background, drawn opaque here).
pub fn page(theme: &Theme, children: Vec<AnyElement>) -> Div {
    let dark = theme.is_dark();
    div()
        .flex()
        .size_full()
        .items_center()
        .justify_center()
        .px_4()
        .py_10()
        .bg(theme.background)
        .text_color(theme.foreground)
        .child(
            div()
                .flex()
                .flex_col()
                .w_full()
                .max_w(px(576.))
                .p_6()
                .rounded(RADIUS_2XL)
                .border_1()
                .border_color(theme.border)
                .bg(theme.background)
                .shadow(if dark {
                    vec![
                        BoxShadow {
                            color: gpui_kit::black().opacity(0.9),
                            offset: point(px(0.), px(24.)),
                            blur_radius: px(72.),
                            spread_radius: px(-24.),
                            inset: false,
                        },
                        BoxShadow {
                            color: gpui_kit::white().opacity(0.04),
                            offset: point(px(0.), px(1.)),
                            blur_radius: px(0.),
                            spread_radius: px(0.),
                            inset: true,
                        },
                    ]
                } else {
                    vec![BoxShadow {
                        color: gpui_kit::black().opacity(0.65),
                        offset: point(px(0.), px(24.)),
                        blur_radius: px(64.),
                        spread_radius: px(-24.),
                        inset: false,
                    }]
                })
                .children(children),
        )
}

/// `StandalonePageHeader`: the T3 Code wordmark, `text-xl` title and muted description.
pub fn header(title: impl Into<String>, description: impl Into<String>, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .h(px(28.))
                .child(
                    svg()
                        .path("icons/t3-wordmark.svg")
                        .w(px(20.))
                        .h(px(12.))
                        .text_color(theme.foreground),
                )
                .child(
                    div()
                        .text_size(px(18.))
                        .line_height(px(28.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.muted_foreground)
                        .child("Code"),
                ),
        )
        .child(
            div()
                .mt_6()
                .text_xl()
                .line_height(px(25.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title.into()),
        )
        .child(
            div()
                .mt_2()
                .text_sm()
                .line_height(px(20.))
                .text_color(theme.muted_foreground)
                .child(description.into()),
        )
}

/// `Alert variant="error"`: `rounded-xl`, destructive/16 fill, destructive/32 border, text-sm.
pub fn error_alert(message: impl Into<String>, theme: &Theme) -> Div {
    div()
        .px(px(15.))
        .py(px(12.))
        .rounded(RADIUS_XL)
        .border_1()
        .border_color(theme.destructive.opacity(0.32))
        .bg(theme.destructive.opacity(0.16))
        .text_sm()
        .line_height(px(20.))
        .text_color(fade(theme.error_foreground, 0.8))
        .child(message.into())
}

/// The note under a form: `rounded-lg border-border/70 bg-background/55 px-3 py-3 text-xs`.
pub fn note(theme: &Theme) -> Div {
    div()
        .px_3()
        .py_3()
        .rounded(RADIUS)
        .border_1()
        .border_color(fade(theme.border, 0.7))
        .bg(theme.background)
        .text_xs()
        .line_height(px(19.5))
        .text_color(theme.muted_foreground)
}

/// `Input` (default size): a 32px bordered box; the `InputState` sits inside without its frame.
pub fn field(input: impl IntoElement, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .h(px(32.))
        .px(px(11.))
        .rounded(RADIUS)
        .border_1()
        .border_color(theme.input)
        .bg(field_bg(theme))
        .shadow(shadow_xs(theme))
        .text_sm()
        .child(div().flex_1().min_w_0().child(input))
}

/// A labelled field: `text-sm font-medium` label, 8px, the field.
pub fn labelled(label: &'static str, field: Div, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_sm()
                .line_height(px(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(label),
        )
        .child(field)
}
