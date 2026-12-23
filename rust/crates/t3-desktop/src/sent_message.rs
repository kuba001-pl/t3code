//! Who a prompt in the timeline came from (`resolveUserMessagePresentation`), how prompts sent in
//! a row stand together, and the one line that stands for another agent's or an automation's.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Div, Entity, Hsla, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, canvas, div, linear_color_stop,
    linear_gradient, relative,
};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{Actor, CreationSource, ThreadId};
use t3_client::t3_protocol::thread::{ItemStatus, TurnItem, TurnItemBody};

use crate::find::Within;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{Session, ThreadModel};
use crate::settings::widgets::ghost_muted_button;
use crate::theme::{Theme, radius_2xl};
use crate::timeline::Row;
use crate::ui::{Tipped as _, icon, link};

#[derive(Clone, Copy, PartialEq)]
pub enum Sender {
    You,
    Guest,
    App,
    Agent,
    Automation,
}

/// `LEGACY_AUTOMATION_PREFIX`: what automations wrote before their prompts.
fn after_legacy_prefix(text: &str) -> Option<&str> {
    let (line, rest) = text
        .strip_prefix("[Triggered by schedule task: ")?
        .split_once('\n')?;
    line.trim_end_matches('\r').strip_suffix(']')?;
    rest.strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"))
}

pub fn sender(item: &TurnItem) -> Sender {
    let TurnItemBody::UserMessage {
        created_by,
        creation_source,
        message_id,
        text,
        extra,
        ..
    } = &item.body
    else {
        return Sender::You;
    };
    let given = |key: &str| extra.get(key).is_some_and(|value| !value.is_null());
    let agent = *created_by == Actor::Agent;
    let guest = extra
        .get("context")
        .is_some_and(|context| context["guest"].is_object());
    let legacy = || {
        (agent || message_id.starts_with("scheduled-task-message:"))
            && after_legacy_prefix(text).is_some()
    };
    if guest {
        Sender::Guest
    } else if given("scheduledTaskId") || legacy() {
        Sender::Automation
    } else if !agent {
        Sender::You
    } else if *creation_source == CreationSource::Server {
        Sender::App
    } else {
        Sender::Agent
    }
}

/// How a prompt joins the user's own prompts right above and below it.
#[derive(Clone, Copy, Default)]
pub struct Place {
    pub after: bool,
    pub before: bool,
    /// The one above is marked as a steer too.
    pub steers_on: bool,
}

pub fn place(detail: &ThreadDetail, rows: &[Row], ix: usize) -> Place {
    let own = |ix: Option<usize>| {
        let Row::User(item) = rows.get(ix?)? else {
            return None;
        };
        let item = &detail.rows[*item].item;
        (sender(item) == Sender::You).then_some(item)
    };
    let Some(item) = own(Some(ix)) else {
        return Place::default();
    };
    let above = own(ix.checked_sub(1));
    Place {
        after: above.is_some(),
        before: own(Some(ix + 1)).is_some(),
        steers_on: is_steer(item) && above.is_some_and(is_steer),
    }
}

fn intent(item: &TurnItem) -> &str {
    match &item.body {
        TurnItemBody::UserMessage { input_intent, .. } => input_intent,
        _ => "",
    }
}

fn is_steer(item: &TurnItem) -> bool {
    matches!(intent(item), "steer" | "promoted_queued_to_steer")
}

/// `UserMessageIntentMarker`, over a prompt that joined a running turn.
pub fn steer_marker(item: &TurnItem, place: Place, theme: &Theme) -> Option<AnyElement> {
    if !is_steer(item) || place.steers_on {
        return None;
    }
    let unread = item.base.status == ItemStatus::Pending;
    let (label, tip) = if unread {
        (
            t("Steer · waiting to be read"),
            t(
                "Waiting for the agent to read this. It reads steers between steps, after a running \
             command finishes.",
            ),
        )
    } else if intent(item) == "steer" {
        (t("Steer"), t("Steered the active turn"))
    } else {
        (
            t("Steer"),
            t("Originally queued, then promoted to steer the active turn"),
        )
    };
    let marker = div()
        .id(SharedString::from(format!("steer-{}", item.base.id)))
        .flex()
        .items_center()
        .gap_1()
        .mr_1()
        .text_xs()
        .line_height(dp(12.))
        .text_color(theme.muted_foreground)
        .child(icon("redo-2", dp(12.), theme.muted_foreground))
        .child(label)
        .tip(tip);
    Some(marker.into_any_element())
}

/// `Sent by T3 Code`, over a prompt the app itself sent.
pub fn app_line(theme: &Theme) -> Div {
    div()
        .mr_1()
        .text_size(dp(11.))
        .line_height(dp(16.))
        .text_color(theme.muted_foreground.opacity(0.7))
        .child(t("Sent by T3 Code"))
}

fn fold_key(item: &TurnItem) -> String {
    format!("sender:{}", item.base.id)
}

/// The thread another agent's prompt came from: its id, and its title where it is known.
fn origin(item: &TurnItem, session: &Session) -> (Option<ThreadId>, Option<String>) {
    let TurnItemBody::UserMessage { extra, .. } = &item.body else {
        return (None, None);
    };
    let id = extra.get("senderThreadId").and_then(|id| id.as_str());
    let shell = id.and_then(|id| session.shell.threads.get(id));
    let linked = extra
        .get("linkedSender")
        .and_then(|sender| sender["title"].as_str());
    let title = shell.map(|shell| shell.title.as_str()).or(linked);
    let title = title.map(str::trim).filter(|title| !title.is_empty());
    (
        shell.map(|shell| shell.id.clone()),
        title.map(str::to_owned),
    )
}

/// `FoldedMessageHeader` with the prompt under it once opened. The second is the "Open thread"
/// link for the footer.
pub fn folded(
    item: &TurnItem,
    text: &str,
    markdown: Option<Within>,
    model: &Entity<ThreadModel>,
    session: &Entity<Session>,
    theme: &Theme,
    cx: &App,
) -> (Div, bool, Option<AnyElement>) {
    let key = fold_key(item);
    let open = model.read(cx).expanded.contains(&key);
    let (thread, title) = origin(item, session.read(cx));
    let automation = sender(item) == Sender::Automation;
    let (glyph, label, whole) = match title {
        _ if automation => ("calendar-clock", t("Automation").to_owned(), true),
        Some(title) => ("messages-square", title, false),
        None => ("messages-square", t("Agent").to_owned(), true),
    };
    let text = after_legacy_prefix(text).unwrap_or(text);
    let line = text.lines().find(|line| !line.trim().is_empty());
    let summary = crate::chips::with_labels(line.unwrap_or_default().trim());
    let muted = theme.muted_foreground;
    let toggle = {
        let (model, key) = (model.clone(), key.clone());
        move |_: &gpui_kit::ClickEvent, _: &mut gpui_kit::Window, cx: &mut App| {
            model.update(cx, |model, cx| model.toggle(key.clone(), cx));
        }
    };
    let ring = crate::work_log::ring(theme);
    let header = div()
        .id(SharedString::from(key))
        .flex()
        .w_full()
        .min_w_0()
        .items_center()
        .gap(dp(6.))
        .px_3()
        .py_2()
        .rounded(radius_2xl())
        .cursor_pointer()
        .tab_index(0)
        .focus_visible(move |style| style.shadow(vec![ring.clone()]))
        .child(icon(glyph, dp(16.), muted).flex_none())
        .child(
            div()
                .flex_none()
                .text_color(muted)
                .when(!whole, |label| label.max_w(relative(0.5)).truncate())
                .child(label),
        )
        .child(div().flex_1().min_w_0().truncate().child(summary))
        .child(
            icon(
                if open { "chevron-up" } else { "chevron-down" },
                dp(14.),
                muted,
            )
            .flex_none(),
        )
        .on_click(toggle);
    let bubble = div()
        .max_w(relative(0.8))
        .min_w_0()
        .when(open, Styled::w_full)
        .rounded(radius_2xl())
        .bg(theme.message_surface)
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.foreground)
        .child(header)
        .when(open, |bubble| {
            bubble.child(
                div()
                    .id(SharedString::from(format!("sender-body-{}", item.base.id)))
                    .px_3()
                    .pb_3()
                    .max_h(dp(384.))
                    .overflow_y_scroll()
                    .children(markdown),
            )
        });
    let opens = thread.filter(|_| !automation).map(|thread| {
        let session = session.clone();
        let id = format!("open-sender-{}", item.base.id);
        link(id, t("Open thread"), true, theme)
            .text_xs()
            .on_click(move |_, _, cx| {
                session.update(cx, |session, cx| session.select_thread(thread.clone(), cx));
            })
            .into_any_element()
    });
    (bubble, open, opens)
}

/// `useTallEnoughToFold`: twice the height a folded prompt keeps.
const FOLDED: f32 = 176.;

fn body_key(item: &TurnItem) -> String {
    format!("sent-body:{}", item.base.id)
}

/// The key that opens the prompt, while it is cut short or folded to its first line.
pub fn closed(model: &ThreadModel, item: &TurnItem) -> Option<String> {
    let key = if matches!(sender(item), Sender::Agent | Sender::Automation) {
        fold_key(item)
    } else {
        let key = body_key(item);
        let heights = model.sent_heights.borrow();
        heights.get(&key).filter(|height| **height >= FOLDED * 2.)?;
        key
    };
    (!model.expanded.contains(&key)).then_some(key)
}

/// `CollapsibleUserMessageBody`: a long prompt shows its start, and the rest on request.
pub fn body(
    item: &TurnItem,
    text: &str,
    markdown: Within,
    surface: Hsla,
    model: &Entity<ThreadModel>,
    theme: &Theme,
    cx: &App,
) -> AnyElement {
    let key = body_key(item);
    let state = model.read(cx);
    let heights = state.sent_heights.clone();
    let known = heights.borrow().get(&key).copied();
    // Until it is laid out, about 82 letters to a line of 22.75px.
    let height = known.unwrap_or_else(|| {
        let lines = text
            .lines()
            .map(|line| line.chars().count().div_ceil(82).max(1));
        lines.sum::<usize>() as f32 * 22.75
    });
    let tall = height >= FOLDED * 2.;
    let open = state.expanded.contains(&key);
    let measure = {
        let (model, key, item) = (model.downgrade(), key.clone(), item.base.id.clone());
        canvas(
            move |bounds, window, cx| {
                let next = f32::from(bounds.size.height);
                heights.borrow_mut().insert(key, next);
                if tall != (next >= FOLDED * 2.) {
                    window.defer(cx, move |_, cx| {
                        let _ = model.update(cx, |model, cx| model.redraw_item(&item, cx));
                    });
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
    };
    let whole = div().relative().flex_none().child(measure).child(markdown);
    if !tall {
        return whole.into_any_element();
    }
    let cut = !open;
    let fade = cut.then(|| {
        div()
            .absolute()
            .bottom_0()
            .left_0()
            .right_0()
            .h(dp(28.))
            .bg(linear_gradient(
                180.,
                linear_color_stop(surface.opacity(0.), 0.),
                linear_color_stop(surface, 1.),
            ))
    });
    let label = if open {
        t("Show less")
    } else {
        t("Show full message")
    };
    let model = model.clone();
    let toggle = ghost_muted_button(
        SharedString::from(key.clone()),
        None,
        Some(label.into()),
        24.,
        theme,
    )
    .on_click(move |_, _, cx| {
        model.update(cx, |model, cx| model.toggle(key.clone(), cx));
    });
    div()
        .child(
            div()
                .relative()
                .flex()
                .flex_col()
                .when(cut, |text| text.max_h(dp(FOLDED)).overflow_hidden())
                .child(whole)
                .children(fade),
        )
        .child(div().flex().justify_end().mt(dp(6.)).child(toggle))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::after_legacy_prefix;

    #[test]
    fn an_old_automation_prompt_loses_its_first_line() {
        let text = "[Triggered by schedule task: Nightly]\n\nRun it";
        assert_eq!(after_legacy_prefix(text), Some("Run it"));
        assert_eq!(after_legacy_prefix("Run it"), None);
    }
}
