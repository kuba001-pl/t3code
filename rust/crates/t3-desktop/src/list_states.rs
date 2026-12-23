//! What the Pull requests and Issues pages show in place of rows, and beside them when a machine
//! could not be read (`PullRequestListGhost`, `PullRequestListEmptyState`,
//! `PullRequestsUnavailableState`).

use gpui_kit::{
    AnyElement, FontWeight, IntoElement, ParentElement, SharedString, Stateful, Styled, div,
    relative, svg,
};
use gpui_kit::{Div, InteractiveElement as _};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{outline_button, outline_button_with};
use crate::theme::{Theme, radius};
use crate::ui::{empty_media, icon};

/// `Empty`: a mark, a title and its description, and what can be done about it.
pub fn empty(
    mark: AnyElement,
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    actions: Vec<Stateful<Div>>,
    theme: &Theme,
) -> AnyElement {
    let title = div()
        .text_xl()
        .line_height(dp(28.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.foreground)
        .child(title.into());
    let description = description.map(|description| {
        div()
            .mt_1()
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.muted_foreground)
            .child(description)
    });
    let page = div()
        .flex()
        .flex_1()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_6()
        .p_12()
        .text_center()
        .child(mark)
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .max_w(dp(384.))
                .child(title)
                .children(description),
        );
    if actions.is_empty() {
        return page.into_any_element();
    }
    let actions = div()
        .flex()
        .flex_wrap()
        .justify_center()
        .gap_2()
        .children(actions);
    page.child(actions).into_any_element()
}

/// `BranchMark`: a branch that joins nothing.
pub fn branch_mark(theme: &Theme) -> AnyElement {
    svg()
        .path("icons/branch-mark.svg")
        .flex_none()
        .w(dp(128.))
        .h(dp(80.))
        .text_color(theme.muted_foreground)
        .into_any_element()
}

pub fn unavailable(
    title: &'static str,
    error: impl Into<SharedString>,
    retry: Option<Stateful<Div>>,
    theme: &Theme,
) -> AnyElement {
    let mark = empty_media("git-pull-request", theme)
        .mb_6()
        .into_any_element();
    empty(
        mark,
        title,
        Some(error.into()),
        retry.into_iter().collect(),
        theme,
    )
}

/// A 28px outline button with a 14px glyph; without its handler it reads as busy.
pub fn action(
    id: &'static str,
    icon_name: &'static str,
    label: &'static str,
    busy: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let glyph = icon(icon_name, dp(14.), theme.foreground).into_any_element();
    let button = outline_button_with(id, Some(glyph), label, false, theme);
    if busy {
        return button.opacity(0.64).cursor_default();
    }
    button
}

/// Rows that were read stay, under why the others are missing.
pub fn notice(
    text: impl Into<SharedString>,
    retry: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
    theme: &Theme,
) -> AnyElement {
    let surface = if theme.is_dark() { 0.16 } else { 0.08 };
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .rounded(radius())
        .border_1()
        .border_color(theme.warning.opacity(0.3))
        .bg(theme.warning.opacity(surface))
        .px_3()
        .py_2()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.foreground)
        .child(div().min_w_0().child(text.into()))
        .child(retry(outline_button(
            "list-retry",
            None,
            t("Retry"),
            true,
            theme,
        )))
        .into_any_element()
}

pub fn ghost(rows: usize, caption: Option<SharedString>, theme: &Theme) -> AnyElement {
    const TITLES: [f32; 7] = [0.6, 0.4, 0.5, 2. / 3., 0.4, 0.6, 0.5];
    const DETAILS: [f32; 7] = [0.4, 1. / 3., 0.4, 0.25, 1. / 3., 0.4, 1. / 3.];
    let ink = theme.muted_foreground.opacity(0.15);
    let bar = move |height: f32| div().h(dp(height)).rounded(dp(4.)).bg(ink);
    let caption = caption.map(|caption| {
        div()
            .px_3()
            .pb_1()
            .text_xs()
            .line_height(dp(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(caption)
    });
    let rows = (TITLES.iter().zip(DETAILS))
        .cycle()
        .take(rows)
        .map(move |(title, details)| {
            div()
                .flex()
                .items_center()
                .gap_2()
                .px_3()
                .py(dp(10.))
                .child(bar(16.).w(dp(16.)).flex_none().rounded_full())
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap(dp(6.))
                        .child(bar(16.).w(relative(*title)))
                        .child(bar(14.).w(relative(details))),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_none()
                        .items_end()
                        .gap(dp(6.))
                        .child(bar(12.).w(dp(48.)))
                        .child(bar(12.).w(dp(64.))),
                )
        });
    div()
        .id("list-ghost")
        .flex()
        .flex_col()
        .gap(dp(2.))
        .children(caption)
        .children(rows)
        .into_any_element()
}
