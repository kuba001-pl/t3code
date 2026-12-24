//! A subagent in the timeline of the thread that started it (`SubagentTimelineLink`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, BoxShadow, ClickEvent, Div, ElementId, Entity, FontWeight, InteractiveElement,
    IntoElement, MouseButton, ParentElement, SharedString, StatefulInteractiveElement, Styled, div,
    point, px, rgb,
};
use serde_json::Value;
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::config::ServerProvider;
use t3_client::t3_protocol::thread::TurnItem;

use super::logic::{card_detail, display_title, is_active, is_terminal, normalize, status_label};
use super::{Intent, avatar, portrait};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::{INFO, Theme};
use crate::time::{now_ms, parse_iso_ms};
use crate::ui::{icon, middle_truncate};
use crate::work_log::fields;
use crate::work_log::row::ring;

pub struct Card {
    id: SharedString,
    title: String,
    /// The linked environment it runs in.
    on: Option<String>,
    driver: Option<String>,
    status: &'static str,
    detail: Option<String>,
    span: (Option<i64>, Option<i64>),
    thread: Option<ThreadId>,
    /// The thread of a task that runs on another machine.
    away: Option<String>,
}

/// `formatElapsedSeconds`.
fn elapsed(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    let (minutes, hours) = (seconds / 60, seconds / 3600);
    match (hours, minutes) {
        (0, 0) => meant!(0x4ece_402a_b422_12cd, "{seconds}s", seconds),
        (0, _) => meant!(
            0x8e4c_1631_604e_90ae,
            "{minutes}m {seconds}s",
            minutes,
            seconds = format!("{:02}", seconds % 60)
        ),
        _ => meant!(
            0xbd43_ef78_050f_c7b2,
            "{hours}h {minutes}m",
            hours,
            minutes = format!("{:02}", minutes % 60)
        ),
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
            title: display_title(base.title.as_deref().unwrap_or(t("Subagent"))),
            on: remote.and_then(|remote| remote["label"].as_str().map(str::to_owned)),
            driver,
            status,
            detail: said.as_deref().and_then(card_detail),
            span: (start, end),
            thread: own
                .get("childThreadId")
                .and_then(Value::as_str)
                .map(str::to_owned),
            away: remote.and_then(|remote| remote["threadId"].as_str().map(str::to_owned)),
        }
    }

    /// Leads to a task on another machine when that is one of ours (`useLinkedThreadOpener`).
    pub fn reach(mut self, session: &Session) -> Self {
        self.away = self
            .away
            .filter(|thread| self.thread.is_none() && session.shell.threads.contains_key(thread));
        self
    }

    fn elapsed((start, end): (Option<i64>, Option<i64>)) -> Option<String> {
        start.zip(end).map(|(start, end)| elapsed(end - start))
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
            .gap(dp(10.))
            .rounded(dp(6.))
            .px_2()
            .py(dp(6.))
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
                            .line_height(dp(16.))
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
                                    .child(tr!("on {}", _ = machine))
                            })),
                    )
                    .child(
                        div()
                            .text_size(dp(11.))
                            .line_height(dp(17.875))
                            .text_color(ink)
                            .child(second),
                    ),
            )
            .when(self.detail.is_some() && self.status != "completed", |row| {
                row.child(div().flex_none().text_xs().text_color(ink).child(label))
            })
            .child(
                crate::prefs::tabular(div())
                    .flex_none()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .children(Self::elapsed(self.span)),
            );
        let direct = self.thread.is_none();
        let Some(thread) = self.thread.or(self.away) else {
            return row.into_any_element();
        };
        let ring = ring(theme);
        let hover = theme.accent.opacity(0.2);
        let (opened, middle) = (session.clone(), session.clone());
        let beside = thread.clone();
        row.cursor_pointer()
            .tab_index(0)
            .hover(move |style| style.bg(hover))
            .focus_visible(move |style| style.shadow(vec![ring]))
            .child(icon(
                "chevron-right",
                dp(14.),
                theme.muted_foreground.opacity(0.6),
            ))
            .on_click(move |event: &ClickEvent, _, cx| {
                let intent = Intent::of(event, cx);
                opened.update(cx, |session, cx| {
                    if direct {
                        session.select_thread(thread.clone().into(), cx);
                    } else {
                        session.open_beside(thread.clone(), intent, cx);
                    }
                });
            })
            .on_mouse_down(MouseButton::Middle, move |_, _, cx| {
                middle.update(cx, |session, cx| {
                    if direct {
                        session.select_thread(beside.clone().into(), cx);
                        return;
                    }
                    session.open_beside(beside.clone(), Intent::Alternate, cx);
                });
            })
            .into_any_element()
    }
}

/// `V2SubagentGroup`: subagents started together, under one line.
pub struct Cards {
    pub id: SharedString,
    pub cards: Vec<Card>,
    pub open: bool,
}

impl Cards {
    /// `summarizeSubagentStatuses`.
    fn summary(&self) -> String {
        const WORDS: [&str; 5] = ["working", "done", "failed", "stopped", "idle"];
        let mut counts = [0; WORDS.len()];
        for card in &self.cards {
            counts[match card.status {
                status if is_active(status) => 0,
                "completed" => 1,
                "failed" => 2,
                "idle" => 4,
                _ => 3,
            }] += 1;
        }
        let said = WORDS.iter().zip(counts).filter(|(_, count)| *count > 0);
        said.map(|(word, count)| format!("{count} {}", t(word)))
            .collect::<Vec<_>>()
            .join(" · ")
    }

    pub fn draw(
        self,
        session: &Entity<Session>,
        theme: &Theme,
        toggle: impl Fn(&mut App) + 'static,
    ) -> AnyElement {
        const SHOWN: usize = 3;
        let count = self.cards.len();
        let is_live = self.cards.iter().any(Card::is_live);
        let has_failed = self.cards.iter().any(|card| card.status == "failed");
        let bright = self.open || is_live;
        let start = self.cards.iter().filter_map(|card| card.span.0).min();
        let ends: Option<Vec<i64>> = self.cards.iter().map(|card| card.span.1).collect();
        let span = (start, ends.and_then(|ends| ends.into_iter().max()));
        let over = |picture: Div, at: usize| picture.when(at > 0, |picture| picture.ml(dp(-6.)));
        let pictures = self.cards.iter().take(SHOWN).enumerate();
        let pictures = pictures.map(|(at, card)| over(portrait(card.driver.as_deref(), theme), at));
        let more = (count > SHOWN).then(|| {
            over(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(24.))
                    .rounded_full()
                    .bg(theme.background.blend(theme.muted))
                    .text_size(dp(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .shadow(vec![BoxShadow {
                        color: theme.background,
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(0.),
                        spread_radius: dp(2.),
                        inset: false,
                    }])
                    .child(format!("+{}", count - SHOWN)),
                SHOWN,
            )
        });
        let status_ink = if is_live {
            rgb(INFO).into()
        } else if has_failed {
            theme.destructive
        } else {
            theme.muted_foreground
        };
        let ring = ring(theme);
        let header = div()
            .id(ElementId::from(self.id.clone()))
            .flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap(dp(10.))
            .py_2()
            .pr(dp(13.))
            .cursor_pointer()
            .text_color(if bright {
                theme.foreground
            } else {
                theme.muted_foreground
            })
            .when(!bright, |line| {
                line.opacity(0.55).hover(|line| line.opacity(1.))
            })
            .tab_index(0)
            .focus_visible(move |style| style.shadow(vec![ring]))
            .on_click(move |_, _, cx| toggle(cx))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .children(pictures)
                    .children(more),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .text_xs()
                            .line_height(dp(16.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(tr!("{count} subagents", count)),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_size(dp(10.))
                            .line_height(dp(14.))
                            .text_color(status_ink)
                            .child(self.summary()),
                    ),
            )
            .child(
                crate::prefs::tabular(div())
                    .flex_none()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .children(Card::elapsed(span)),
            )
            .child(icon(
                if self.open {
                    "chevron-up"
                } else {
                    "chevron-down"
                },
                dp(14.),
                theme.muted_foreground,
            ));
        let list = self.open.then(|| {
            div()
                .my_1()
                .p_1()
                .rounded(dp(8.))
                .border_1()
                .border_color(theme.border.opacity(0.6))
                .bg(theme.card.opacity(0.3))
                .children(self.cards.into_iter().map(|card| card.draw(session, theme)))
        });
        div().child(header).children(list).into_any_element()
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
