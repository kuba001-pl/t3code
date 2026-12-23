//! A subagent in the timeline of the thread that started it (`SubagentTimelineLink`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, BoxShadow, ClickEvent, ElementId, Entity, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    point, px,
};
use serde_json::Value;
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::config::ServerProvider;
use t3_client::t3_protocol::thread::TurnItem;

use super::logic::{card_detail, display_title, is_active, is_terminal, normalize, status_label};
use super::{Intent, avatar};
use crate::session::Session;
use crate::theme::Theme;
use crate::time::{now_ms, parse_iso_ms};
use crate::ui::{icon, middle_truncate};
use crate::work_log::fields;

pub struct Card {
    id: SharedString,
    title: String,
    /// The linked environment it runs in.
    on: Option<String>,
    driver: Option<String>,
    status: &'static str,
    detail: Option<String>,
    elapsed: Option<String>,
    thread: Option<ThreadId>,
}

/// `formatElapsedSeconds`.
fn elapsed(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    let (minutes, hours) = (seconds / 60, seconds / 3600);
    match (hours, minutes) {
        (0, 0) => format!("{seconds}s"),
        (0, _) => format!("{minutes}m {:02}s", seconds % 60),
        _ => format!("{hours}h {:02}m", minutes % 60),
    }
}

impl Card {
    /// `agent` is the thread's record of the subagent, which is ahead of the item that shows it.
    pub fn new(item: &TurnItem, agent: Option<&Value>, providers: &[ServerProvider]) -> Self {
        let own = fields(item);
        let of = |name: &str| {
            let filled = |value: &Value| {
                let text = value.as_str().map(str::trim)?;
                (!text.is_empty()).then(|| text.to_owned())
            };
            agent
                .and_then(|agent| filled(&agent[name]))
                .or_else(|| filled(own.get(name)?))
        };
        let base = &item.base;
        let status = agent
            .and_then(|agent| agent["status"].as_str())
            .map(normalize)
            .unwrap_or_else(|| {
                let status = serde_json::to_value(base.status).unwrap_or_default();
                normalize(status.as_str().unwrap_or(""))
            });
        let (result, progress) = (of("result"), of("progress"));
        let said = if is_terminal(status) {
            result.or(progress)
        } else {
            progress.or(result)
        };
        let instance = of("providerInstanceId");
        let driver = providers
            .iter()
            .find(|provider| Some(&provider.instance_id) == instance.as_ref())
            .map(|provider| provider.driver.clone())
            .or_else(|| of("driver"));
        let at = |name: &str, own: Option<&String>| {
            let recorded = agent.and_then(|agent| agent[name].as_str());
            parse_iso_ms(recorded.or(own.map(String::as_str))?)
        };
        let start = at("startedAt", base.started_at.as_ref());
        let end = if is_active(status) {
            Some(now_ms())
        } else {
            at("completedAt", base.completed_at.as_ref())
        };
        let remote = own
            .get("remoteChild")
            .or_else(|| agent?.get("remoteChild"))
            .filter(|remote| remote.is_object());
        Self {
            id: format!("subagent-{}", base.id).into(),
            title: display_title(base.title.as_deref().unwrap_or("Subagent")),
            on: remote.and_then(|remote| remote["label"].as_str().map(str::to_owned)),
            driver,
            status,
            detail: said.as_deref().and_then(card_detail),
            elapsed: start.zip(end).map(|(start, end)| elapsed(end - start)),
            thread: own
                .get("childThreadId")
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }

    pub fn is_live(&self) -> bool {
        is_active(self.status)
    }

    pub fn draw(self, session: &Entity<Session>, theme: &Theme) -> AnyElement {
        let is_failed = self.status == "failed";
        let label = status_label(self.status);
        let ink = if is_failed {
            theme.destructive
        } else {
            theme.muted_foreground
        };
        let second = match &self.detail {
            None => div().truncate().child(label),
            Some(path) if path.contains('/') && !path.contains(' ') => {
                middle_truncate(path.clone())
            }
            Some(detail) => div().truncate().child(detail.clone()),
        };
        let row = div()
            .id(ElementId::from(self.id))
            .flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap(px(10.))
            .rounded(px(6.))
            .px_2()
            .py(px(6.))
            .child(avatar(self.driver.as_deref(), self.status, theme))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .text_xs()
                            .line_height(px(16.))
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(self.title),
                            )
                            .children(self.on.map(|machine| {
                                div()
                                    .flex_none()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("on {machine}"))
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(17.875))
                            .text_color(ink)
                            .child(second),
                    ),
            )
            .when(self.detail.is_some() && self.status != "completed", |row| {
                row.child(div().flex_none().text_xs().text_color(ink).child(label))
            })
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .children(self.elapsed),
            );
        let Some(thread) = self.thread else {
            return row.into_any_element();
        };
        let ring = BoxShadow {
            color: theme.ring.opacity(0.7),
            offset: point(px(0.), px(0.)),
            blur_radius: px(0.),
            spread_radius: px(2.),
            inset: true,
        };
        let hover = theme.accent.opacity(0.2);
        let (opened, middle) = (session.clone(), session.clone());
        let beside = thread.clone();
        row.cursor_pointer()
            .tab_index(0)
            .hover(move |style| style.bg(hover))
            .focus_visible(move |style| style.shadow(vec![ring]))
            .child(icon(
                "chevron-right",
                px(14.),
                theme.muted_foreground.opacity(0.6),
            ))
            .on_click(move |event: &ClickEvent, _, cx| {
                let intent = Intent::of(event, cx);
                opened.update(cx, |session, cx| {
                    session.open_beside(thread.clone(), intent, cx);
                });
            })
            .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                middle.update(cx, |session, cx| {
                    session.open_beside(beside.clone(), Intent::Alternate, cx);
                });
            })
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::elapsed;

    #[test]
    fn elapsed_time_keeps_two_units() {
        assert_eq!(elapsed(9_900), "9s");
        assert_eq!(elapsed(65_000), "1m 05s");
        assert_eq!(elapsed(3_720_000), "1h 02m");
    }
}
