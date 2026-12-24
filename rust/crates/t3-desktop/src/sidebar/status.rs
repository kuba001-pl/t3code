//! A row's status in place of its time (`SidebarThreadRow`'s `topStatus`): what the thread is
//! doing, how long it has been, and that it woke from a snooze.

use gpui_kit::{Context, FontWeight, Hsla, InteractiveElement, ParentElement, Styled, div};
use serde_json::Value;
use t3_client::ConnectionStatus;
use t3_client::status::ThreadIndicator;
use t3_client::t3_protocol::shell::ThreadShell;

use super::Sidebar;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::Theme;
use crate::ui::{icon, indicator_style};
use crate::{snooze, time};

pub struct Status {
    pub label: &'static str,
    pub icon: &'static str,
    pub color: Hsla,
    /// What its duration counts from, in milliseconds.
    pub since: Option<i64>,
    /// When it woke; a click dismisses that.
    pub woke: Option<String>,
}

/// `resolveThreadWorkingStartedAt`.
fn working_since(thread: &ThreadShell) -> Option<i64> {
    let field = |name: &str| thread.extra.get(name);
    let at = |name: &str| {
        field(name)
            .and_then(Value::as_str)
            .and_then(time::parse_iso_ms)
    };
    if field("activityRunStartedAt").is_some() {
        return at("activityRunStartedAt");
    }
    let running = field("latestRunCompletedAt").is_none_or(Value::is_null)
        && thread.active_run_id.is_some()
        && thread.latest_run_id == thread.active_run_id;
    running
        .then(|| at("latestRunStartedAt").or_else(|| at("latestRunRequestedAt")))
        .flatten()
}

/// The thread's machine is away while the thread is at work.
pub(super) fn away(session: &Session, thread: &ThreadShell) -> Option<&'static str> {
    let work = session.shell.family.work(thread);
    if !matches!(
        work,
        ThreadIndicator::Working | ThreadIndicator::Preparing | ThreadIndicator::Waiting
    ) {
        return None;
    }
    match session.machine(thread.server).status {
        ConnectionStatus::Connected { .. } => None,
        ConnectionStatus::Connecting => Some(t("Connecting")),
        ConnectionStatus::Reconnecting { .. } => Some(t("Reconnecting")),
        _ => Some(t("Offline")),
    }
}

/// The status's glyph and words.
pub fn face(status: &Status, size: f32) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id("status")
        .flex()
        .items_center()
        .gap_1()
        .font_weight(FontWeight::MEDIUM)
        .text_color(status.color)
        .child(icon(status.icon, dp(size), status.color))
        .child(status.label)
}

pub fn of(session: &Session, thread: &ThreadShell, now_ms: i64, theme: &Theme) -> Option<Status> {
    let indicator = session.shell.family.indicator(thread);
    let asks = matches!(
        indicator,
        ThreadIndicator::Approval | ThreadIndicator::Input | ThreadIndicator::Request
    );
    if !asks && let Some(label) = away(session, thread) {
        return Some(Status {
            label,
            icon: "unplug",
            color: theme.muted_foreground,
            since: None,
            woke: None,
        });
    }
    if matches!(indicator, ThreadIndicator::Idle | ThreadIndicator::Done)
        && let Some(woke) = snooze::woke_at(thread, now_ms).filter(|woke| unseen(thread, woke))
    {
        return Some(Status {
            label: crate::i18n::meaning(0x6bf3_499c_98fc_67f2, "Woke"),
            icon: "alarm-clock",
            color: theme.warning_foreground,
            since: None,
            woke: Some(woke),
        });
    }
    let (mut label, icon, color) = indicator_style(indicator, theme)?;
    let since = match indicator {
        ThreadIndicator::Working | ThreadIndicator::Preparing => working_since(thread),
        ThreadIndicator::Waiting => {
            let ended = thread.extra.get("latestRunCompletedAt");
            ended.and_then(Value::as_str).and_then(time::parse_iso_ms)
        }
        _ => None,
    };
    let goal = thread.extra.get("goal").map(|goal| &goal["status"]);
    if indicator == ThreadIndicator::Working && goal.is_some_and(|status| status == "active") {
        label = t("Goal");
    }
    Some(Status {
        label,
        icon,
        color,
        since,
        woke: None,
    })
}

/// The user has not opened the thread since it woke.
fn unseen(thread: &ThreadShell, woke: &str) -> bool {
    let visited = thread.extra.get("lastVisitedAt").and_then(Value::as_str);
    let visited = visited.and_then(time::parse_iso_ms);
    thread.settled_override.as_deref() != Some("settled")
        && visited.is_none_or(|visited| time::parse_iso_ms(woke).is_some_and(|woke| visited < woke))
}

/// `formatWorkingDurationLabel`.
pub fn duration(elapsed_ms: i64) -> String {
    let seconds = (elapsed_ms / 1000).max(0);
    let minutes = seconds / 60;
    if seconds < 60 {
        tr!("{count}s", count = seconds)
    } else if minutes < 60 {
        tr!("{count}m", count = minutes)
    } else {
        tr!(
            "{hours}h {minutes}m",
            hours = minutes / 60,
            minutes = minutes % 60
        )
    }
}

/// Milliseconds until [`duration`] reads differently.
fn next_change(elapsed_ms: i64) -> i64 {
    let step = if elapsed_ms < 60_000 { 1_000 } else { 60_000 };
    step - elapsed_ms.rem_euclid(step)
}

impl Sidebar {
    /// The row's duration, which draws the sidebar again when it changes.
    pub(super) fn row_duration(&self, since: i64, now_ms: i64) -> gpui_kit::AnyElement {
        use gpui_kit::{IntoElement as _, ParentElement as _};
        let elapsed = now_ms - since;
        let next = next_change(elapsed);
        self.next_tick.set(Some(
            self.next_tick.get().map_or(next, |held| held.min(next)),
        ));
        crate::prefs::tabular(div())
            .flex_none()
            .child(duration(elapsed))
            .into_any_element()
    }

    /// Waits for the next change of the durations this render drew, if it drew any.
    pub(super) fn schedule_tick(&mut self, cx: &Context<Self>) {
        self.tick = self.next_tick.take().map(|wait| {
            let wait = std::time::Duration::from_millis(wait.max(1).cast_unsigned());
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_duration_is_drawn_again_only_when_it_reads_differently() {
        assert_eq!(duration(59_999), "59s");
        assert_eq!(next_change(59_400), 600);
        assert_eq!(duration(60_000), "1m");
        assert_eq!(next_change(61_000), 59_000);
        assert_eq!(duration(3 * 3_600_000 + 65_000), "3h 1m");
    }
}
