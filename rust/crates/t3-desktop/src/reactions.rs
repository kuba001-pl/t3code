//! `PullRequestReactionBar` (`PullRequestReactions.tsx`), shared by pull requests and issues: the
//! reaction pills, which toggle the viewer's own reaction, and the add pill with its picker.

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, ElementId, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, deferred, div,
};
use serde_json::Value;

use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

/// `PULL_REQUEST_REACTION_ORDER`.
pub const ORDER: [&str; 8] = [
    "thumbs-up",
    "thumbs-down",
    "laugh",
    "hooray",
    "confused",
    "heart",
    "rocket",
    "eyes",
];

/// `pullRequestReactionName`.
fn name(content: &str) -> &'static str {
    match content {
        "thumbs-up" => t("thumbs up"),
        "thumbs-down" => t("thumbs down"),
        "laugh" => t("laugh"),
        "hooray" => t("hooray"),
        "confused" => t("confused"),
        "heart" => t("heart"),
        "rocket" => t("rocket"),
        _ => t("eyes"),
    }
}

/// Sets the open picker: the bar's id, or none.
pub type OpenPicker<T> = fn(&mut T, Option<String>, &mut Context<T>);
/// Adds (true) or removes (false) the viewer's reaction.
pub type Toggle<T> = Rc<dyn Fn(&mut T, &'static str, bool, &mut Context<T>)>;

#[allow(clippy::too_many_arguments)]
pub fn bar<T: 'static>(
    id: &str,
    list: &Value,
    can_react: bool,
    open: bool,
    theme: &Theme,
    cx: &mut Context<T>,
    set_open: OpenPicker<T>,
    toggle: Toggle<T>,
) -> Option<AnyElement> {
    let shown: Vec<&Value> = ORDER
        .iter()
        .filter_map(|content| {
            list.as_array()?
                .iter()
                .find(|reaction| reaction["content"].as_str() == Some(content))
        })
        .collect();
    if shown.is_empty() && !can_react {
        return None;
    }
    let pill = |key: String| {
        div()
            .id(ElementId::Name(key.into()))
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(dp(24.))
            .px_2()
            .rounded_full()
            .border_1()
            .text_xs()
            .line_height(dp(16.))
    };
    let hover_border = theme.primary.opacity(0.6);
    let mut row = div().flex().flex_wrap().items_center().gap_1();
    for reaction in shown {
        let content = ORDER
            .iter()
            .copied()
            .find(|c| reaction["content"].as_str() == Some(c))
            .unwrap_or("eyes");
        let reacted = reaction["viewerHasReacted"].as_bool() == Some(true);
        let toggle = toggle.clone();
        row = row.child(
            pill(format!("{id}-{content}"))
                .when(reacted, |pill| {
                    pill.border_color(theme.primary.opacity(0.6))
                        .bg(theme.primary.opacity(0.1))
                        .text_color(theme.foreground)
                })
                .when(!reacted, |pill| {
                    pill.border_color(theme.border.opacity(0.7))
                        .bg(theme.muted.opacity(0.4))
                        .text_color(theme.muted_foreground)
                })
                .when(can_react, |pill| {
                    pill.cursor_pointer()
                        .hover(move |style| style.border_color(hover_border))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            toggle(this, content, !reacted, cx);
                        }))
                })
                .tip(name(content))
                .child(crate::issues::reaction_emoji(content))
                .child(reaction["count"].as_u64().unwrap_or(0).to_string()),
        );
    }
    if can_react {
        let key = id.to_owned();
        let picker = open.then(|| {
            let buttons = ORDER.iter().map(|content| {
                let reacted = list.as_array().is_some_and(|list| {
                    list.iter().any(|r| {
                        r["content"].as_str() == Some(content)
                            && r["viewerHasReacted"].as_bool() == Some(true)
                    })
                });
                let toggle = toggle.clone();
                let hover = theme.accent;
                let button = div()
                    .id(ElementId::Name(format!("{id}-pick-{content}").into()))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(28.))
                    .rounded(dp(6.))
                    .text_base()
                    .cursor_pointer()
                    .when(reacted, |b| b.bg(theme.primary.opacity(0.1)))
                    .hover(move |style| style.bg(hover))
                    .tip(name(content))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        set_open(this, None, cx);
                        toggle(this, content, !reacted, cx);
                    }))
                    .child(crate::issues::reaction_emoji(content));
                crate::settings::widgets::tabbed(button, theme)
            });
            deferred(
                div().absolute().bottom(dp(28.)).left_0().child(
                    // `padding="compact"`: py-2 and a 12px inline inset.
                    crate::menu::popover(theme)
                        .id(ElementId::Name(format!("{id}-picker").into()))
                        .px_3()
                        .py_2()
                        .on_mouse_down_out(cx.listener(move |this, _, _, cx| {
                            set_open(this, None, cx);
                        }))
                        .child(div().flex().items_center().gap(dp(2.)).children(buttons)),
                ),
            )
            .with_priority(1)
        });
        let muted = theme.muted_foreground;
        row = row.child(
            div()
                .relative()
                .child(
                    pill(format!("{id}-add"))
                        .px(dp(6.))
                        .border_color(theme.border.opacity(0.7))
                        .text_color(muted)
                        .cursor_pointer()
                        .hover(move |style| style.border_color(hover_border))
                        .tip(t("Add a reaction"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            set_open(this, (!open).then(|| key.clone()), cx);
                        }))
                        .child(icon("smile-plus", dp(14.), muted)),
                )
                .children(picker),
        );
    }
    Some(row.into_any_element())
}
