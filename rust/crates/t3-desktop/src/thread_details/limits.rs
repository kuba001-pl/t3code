//! "Usage limits" (`ThreadDetailsUsage.tsx`): what is left of the selected provider's windows.

use gpui_kit::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::Value;

use super::gauges::{Gauge, Tone, rows};
use super::{Request, ThreadDetails};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::store::client_value;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::time;
use crate::usage::access::Prompt;

const MINUTE: i64 = 60_000;

/// `limitsNotice`: why a login shows no windows.
pub fn notice(limits: &Value) -> Option<String> {
    if limits["needsUsageAccess"] == true {
        return Some(t("Allow usage access to show this agent's limits.").into());
    }
    let unavailable = &limits["unavailable"];
    let fallback = match unavailable["reason"].as_str() {
        Some("unsupported") => t("This account has no subscription limits."),
        Some("probeFailed") => t("Could not read limits."),
        _ => {
            let empty = limits["windows"].as_array().is_none_or(Vec::is_empty);
            return empty.then(|| t("No limits reported.").into());
        }
    };
    Some(unavailable["message"].as_str().unwrap_or(fallback).into())
}

/// `sortUsageWindows` for Antigravity, which meters Gemini and other models apart.
pub fn antigravity_order(window: &Value) -> (u8, String, u8, String) {
    let id = window["id"].as_str().unwrap_or_default();
    let label = window["label"].as_str().unwrap_or_default();
    let group = (label.split_once(" · "))
        .map(|(group, _)| group.trim().to_lowercase())
        .filter(|group| !group.is_empty());
    let prefix = id.rsplit_once('-').map(|(prefix, _)| prefix.to_lowercase());
    let starts = |text: &Option<String>, with: &str| {
        text.as_deref().is_some_and(|text| text.starts_with(with))
    };
    let names = |with: &str| group.as_deref().is_some_and(|group| group.contains(with));
    let rank = if prefix.as_deref() == Some("gemini")
        || starts(&prefix, "gemini-")
        || starts(&group, "gemini")
    {
        0
    } else if prefix.as_deref() == Some("3p")
        || starts(&prefix, "3p-")
        || names("claude")
        || names("gpt")
    {
        1
    } else {
        2
    };
    let key = (group.filter(|group| group != "antigravity"))
        .or(prefix)
        .unwrap_or_else(|| id.to_lowercase());
    let kind = match window["kind"].as_str() {
        Some("session") => 0,
        Some("weekly") => 1,
        Some("monthly") => 2,
        _ => 3,
    };
    (rank, key, kind, id.to_owned())
}

/// `formatDuration`: "2d 4h", "3h 20m", "5m".
pub fn duration(ms: i64) -> String {
    let minutes = ms.max(0) / MINUTE;
    let (days, hours) = (minutes / 1_440, minutes / 60 % 24);
    match (days, hours) {
        (1.., _) => tr!("{days}d {hours}h", days, hours),
        (_, 1..) => {
            let minutes = minutes % 60;
            meant!(0x87bf_9917_a934_9f91, "{hours}h {minutes}m", hours, minutes)
        }
        _ => {
            let minutes = if ms > 0 { minutes.max(1) } else { 0 };
            meant!(0x8d96_2e28_492f_3fd6, "{minutes}m", minutes)
        }
    }
}

/// `LimitRow`.
fn gauge(window: &Value, account: Option<&str>, show_used: bool, now: i64) -> Gauge {
    let used = window["usedPercent"].as_f64().unwrap_or_default();
    let left = (100. - used.clamp(0., 100.)).round();
    let shown = |left: f64| if show_used { 100. - left } else { left };
    let resets = window["resetsAt"].as_str();
    let resets_at = resets.and_then(time::parse_iso_ms);
    let length = window["windowDurationMins"].as_f64().unwrap_or_default() * MINUTE as f64;
    let elapsed = (resets_at.filter(|_| length > 0.))
        .map(|at| ((length - (at - now) as f64) / length).clamp(0., 1.));
    let time_left = elapsed.map(|elapsed| ((1. - elapsed) * 100.).round());
    let pace = elapsed.map(|elapsed| match used - elapsed * 100. {
        gap if gap > 5. => t("Ahead of pace"),
        gap if gap < -5. => t("Under pace"),
        _ => t("On pace"),
    });
    let mut details: Vec<String> = account.map(str::to_owned).into_iter().collect();
    details.extend((pace.zip(time_left)).map(|(pace, left)| {
        format!(
            "{pace} · {}",
            tr!("{timeLeft}% of the window left", timeLeft = left)
        )
    }));
    if let Some((iso, at)) = resets.zip(resets_at).filter(|(_, at)| *at > now) {
        details.push(tr!(
            "Resets in {duration} · {time}",
            duration = duration(at - now),
            time = time::upcoming(iso)
        ));
    }
    let label = window["label"].as_str().unwrap_or_default().to_owned();
    let value = shown(left);
    let headline = if show_used {
        tr!("{label}: {used}% used", label, used = value)
    } else {
        tr!("{label}: {left}% left", label, left)
    };
    Gauge {
        label: label.into(),
        fill: Some(value as f32),
        tone: match left {
            ..=10. => Tone::Error,
            ..=20. => Tone::Warning,
            _ => Tone::Plain,
        },
        tick: time_left.map(|left| shown(left) as f32),
        value: format!("{value}%"),
        headline,
        details,
        opens_usage: true,
    }
}

impl ThreadDetails {
    pub(super) fn usage(
        &mut self,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let show_used = client_value("usageLimitsShowUsed", cx) == true;
        let instance = self.toolbar.read(cx).model(cx)?.instance_id;
        let session = self.session.read(cx);
        let now = time::now_ms();
        let provider = session.providers.iter().find(|p| p.instance_id == instance);
        let limits = provider.and_then(|provider| provider.extra.get("usageLimits"));
        let sources = session.server_config["usageLimitSources"].as_array();
        let mut gauges: Vec<Gauge> = (sources.into_iter().flatten())
            .filter(|source| source["kind"] == "http")
            .flat_map(|source| source["quotaAccounts"].as_array().into_iter().flatten())
            .filter(|account| account["providerInstanceId"] == instance.as_str())
            .flat_map(|account| {
                let windows = account["windows"].as_array().into_iter().flatten();
                windows.map(|window| gauge(window, account["label"].as_str(), show_used, now))
            })
            .collect();
        let asks = limits.is_some_and(|limits| limits["needsUsageAccess"] == true)
            && session.may("providers:manage");
        let asks = provider.filter(|_| asks).map(|provider| Prompt {
            machine: session.key,
            instance: provider.instance_id.clone(),
            driver: provider.driver.clone(),
        });
        if let Some(limits) = limits.filter(|limits| limits.is_object() && asks.is_none()) {
            match notice(limits) {
                Some(notice) if gauges.is_empty() => gauges.push(Gauge {
                    label: t("Limits").into(),
                    fill: None,
                    tone: Tone::Plain,
                    tick: None,
                    value: t("Unavailable").into(),
                    headline: notice,
                    details: Vec::new(),
                    opens_usage: true,
                }),
                Some(_) => {}
                None => {
                    let mut windows = limits["windows"].as_array().cloned().unwrap_or_default();
                    if provider.is_some_and(|provider| provider.driver == "antigravity") {
                        windows.sort_by_cached_key(antigravity_order);
                    }
                    let own = windows
                        .iter()
                        .map(|window| gauge(window, None, show_used, now));
                    gauges.splice(0..0, own.collect::<Vec<_>>());
                }
            }
        }
        let asks = asks.map(|prompt| set_up(prompt, theme, cx));
        if gauges.is_empty() {
            self.usage_tick = None;
            return asks;
        }
        // The countdowns read to the minute.
        if self.usage_tick.is_none() {
            self.usage_tick = Some(cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(time::until_next(MINUTE))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    this.usage_tick = None;
                    cx.notify();
                });
            }));
        }
        let open = cx.listener(|_, (): &(), _, cx| cx.emit(Request::Usage));
        let rows = rows(gauges, theme, window, Some(std::rc::Rc::new(open)));
        Some(div().children(asks).child(rows).into_any_element())
    }
}

/// `UsageAccessRow`: limits that need the agent's sign-in, which nobody has allowed yet.
fn set_up(prompt: Prompt, theme: &Theme, cx: &Context<ThreadDetails>) -> AnyElement {
    let ring = crate::dialog::focus_ring(theme);
    let button = widgets::outline_button(
        "usage-set-up",
        None,
        crate::i18n::meaning(0x4dd4_656e_cbf1_e048, "Set up"),
        true,
        theme,
    )
    .h(dp(20.))
    .px(dp(5.))
    .rounded(dp(4.))
    .text_size(dp(11.))
    .tab_index(0)
    .focus_visible(move |style| style.shadow(vec![ring]))
    .on_click(cx.listener(move |_, _, _, cx| cx.emit(Request::UsageAccess(prompt.clone()))));
    div()
        .flex()
        .h_6()
        .items_center()
        .justify_between()
        .px(dp(10.))
        .text_xs()
        .child(div().text_color(theme.muted_foreground).child(t("Limits")))
        .child(button)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_window_reads_as_room_left_with_its_pace() {
        let now = time::parse_iso_ms("2026-12-23T10:00:00.000Z").unwrap();
        let window = json!({
            "id": "five_hour", "label": "5h", "kind": "session", "usedPercent": 85.2,
            "resetsAt": "2026-12-23T12:30:00.000Z", "windowDurationMins": 300,
        });
        let left = gauge(&window, None, false, now);
        assert_eq!(
            (left.fill, left.tick, left.value.as_str()),
            (Some(15.), Some(50.), "15%")
        );
        assert!(left.tone == Tone::Warning);
        assert_eq!(left.details[0], "Ahead of pace · 50% of the window left");
        assert!(left.details[1].starts_with("Resets in 2h 30m · "));
        let used = gauge(&window, None, true, now);
        assert_eq!(
            (used.fill, used.headline.as_str()),
            (Some(85.), "5h: 85% used")
        );
    }
}
