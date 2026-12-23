//! The card's row controls (`ThreadDetailsControl.tsx`, `threadDetailsPanelStyles.ts`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Div, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, Window, div, px,
};

use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::{Theme, radius};
use crate::ui::icon;

/// `hover:bg-black/[0.035] dark:hover:bg-white/[0.08]`.
pub fn hover_fill(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        gpui_kit::white().opacity(0.08)
    } else {
        gpui_kit::black().opacity(0.035)
    }
}

/// A row that only informs.
pub fn plain(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    div()
        .id(id)
        .flex()
        .items_center()
        .w_full()
        .h(dp(32.))
        .gap(dp(10.))
        .px(dp(11.))
        .rounded(radius())
        .text_size(dp(13.))
        .line_height(dp(18.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground.opacity(0.8))
}

/// `part="row"`.
pub fn row(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    let fill = hover_fill(theme);
    plain(id, theme)
        .cursor_pointer()
        .hover(move |style| style.bg(fill))
}

/// `ThreadDetailsSection`'s heading, with its controls at the end.
pub fn heading(title: impl Into<SharedString>, actions: Option<AnyElement>, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .min_h(dp(32.))
        .mb_1()
        .px(dp(10.))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(dp(11.))
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(title.into()),
        )
        .children(actions)
}

/// `part="icon"`: a small square control inside a row.
pub fn action(
    id: impl Into<ElementId>,
    glyph: impl IntoElement,
    enabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let fill = hover_fill(theme);
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(24.))
        .rounded(dp(6.))
        .map(|button| {
            if enabled {
                button.cursor_pointer().hover(move |style| style.bg(fill))
            } else {
                button.opacity(0.64)
            }
        })
        .child(glyph)
}

/// A row's text, cut at the end.
pub fn label(text: impl Into<SharedString>) -> Div {
    div().flex_1().min_w_0().truncate().child(text.into())
}

/// `part="primary"`: the acting half of a split row.
pub fn primary(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    row(id, theme).flex_1().min_w_0().rounded_r(px(0.))
}

/// `part="secondary"`: the chevron half.
pub fn secondary(
    id: impl Into<ElementId>,
    open: bool,
    enabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let fill = hover_fill(theme);
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .w(dp(32.))
        .min_h(dp(32.))
        .self_stretch()
        .rounded_r(radius())
        .when(open, |half| half.bg(fill))
        .map(|half| {
            if enabled {
                half.cursor_pointer().hover(move |style| style.bg(fill))
            } else {
                half.opacity(0.64)
            }
        })
        .child(icon("chevron-down", dp(16.), theme.muted_foreground))
}

/// The hairline between two halves, shown while the row is in use.
fn hairline(open: bool, theme: &Theme) -> Div {
    let line = theme.border.opacity(0.65);
    div()
        .flex_none()
        .w(px(1.))
        .h(dp(16.))
        .when(open, |rule| rule.bg(line))
        .group_hover("details-split", move |style| style.bg(line))
}

/// A split row up to its secondary half, which the caller adds.
pub fn split(primary: impl IntoElement, open: bool, theme: &Theme) -> Div {
    let fill = hover_fill(theme);
    div()
        .group("details-split")
        .relative()
        .flex()
        .items_center()
        .w_full()
        .rounded(radius())
        .when(open, |row| row.bg(fill))
        .hover(move |style| style.bg(fill))
        .child(primary)
        .child(hairline(open, theme))
}

/// `part="select"`: one control drawn as a label and a chevron.
pub fn select(
    id: &'static str,
    open: bool,
    theme: &Theme,
    content: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
    on_hover: impl Fn(&bool, &mut Window, &mut App) + 'static,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> Stateful<Div> {
    let label: AnyElement = content(primary((id, 0usize), theme)).into_any_element();
    let fill = hover_fill(theme);
    div()
        .id(id)
        .group("details-split")
        .flex()
        .items_center()
        .w_full()
        .h(dp(32.))
        .rounded(radius())
        .cursor_pointer()
        .when(open, |row| row.bg(fill))
        .hover(move |style| style.bg(fill))
        .on_hover(on_hover)
        .on_click(on_click)
        .child(label)
        .child(hairline(open, theme))
        .child(secondary((id, 1usize), false, true, theme))
}

/// `part="row" tone="muted"`.
pub fn muted(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    let hover_ink = theme.foreground.opacity(0.8);
    let fill = hover_fill(theme);
    plain(id, theme)
        .text_color(theme.muted_foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(fill).text_color(hover_ink))
}

/// `ThreadDetailsMoreButton`.
pub fn more(id: &'static str, expanded: bool, remaining: usize, theme: &Theme) -> Stateful<Div> {
    muted(id, theme)
        .child(icon(
            if expanded {
                "chevron-up"
            } else {
                "chevron-down"
            },
            dp(16.),
            theme.muted_foreground,
        ))
        .child(if expanded {
            t("Show less").to_owned()
        } else {
            tr!("Show {} more", _ = remaining)
        })
}
