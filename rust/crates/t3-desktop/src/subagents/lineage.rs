//! The subagents as the thread details card lists them (`ThreadRelationshipsControl.tsx`,
//! `ThreadLineageWorkflowRow.tsx`): one line each, workflows folding out into their phases.

use std::cmp::Reverse;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled, div, px,
};
use t3_client::store::ShellState;
use t3_client::t3_protocol::common::ThreadId;

use super::logic::{self, Row, Stop, Timing, Workflow, is_terminal};
use super::{Account, Card, Intent, OpenSubagent, Subagents, dot_ink};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::theme::Theme;
use crate::thread_details::rows;
use crate::ui::{Tipped, icon};

/// `ThreadRelationshipIcon`: a 16px mark with the status on its corner.
pub fn mark(glyph: AnyElement, above: bool, status: &str, theme: &Theme) -> Div {
    div()
        .relative()
        .flex()
        .flex_none()
        .size(dp(16.))
        .child(glyph)
        .child(
            div()
                .absolute()
                .right(dp(-4.))
                .map(|dot| {
                    if above {
                        dot.top(dp(-4.))
                    } else {
                        dot.bottom(dp(-4.))
                    }
                })
                .size(dp(8.))
                .rounded_full()
                .border_2()
                .border_color(theme.popover)
                .bg(dot_ink(status, theme)),
        )
}

pub fn title(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .flex_1()
        .min_w_0()
        .truncate()
        .text_sm()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground.opacity(0.85))
        .child(text.into())
}

/// The small text at a row's end.
pub fn trailing(text: impl Into<SharedString>, failed: bool, theme: &Theme) -> Div {
    div()
        .flex_none()
        .text_size(dp(11.))
        .line_height(dp(16.))
        .font_weight(FontWeight::NORMAL)
        .text_color(if failed {
            theme.destructive
        } else {
            theme.muted_foreground
        })
        .child(text.into())
}

/// `SectionHeaderStatus`.
pub fn section_status(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .flex_none()
        .text_size(dp(10.))
        .line_height(dp(10.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.error_foreground)
        .child(text.into())
}

/// Where a click on a row leads.
enum Target {
    /// A thread of this machine, beside the open one or in its place.
    Here(ThreadId),
    /// A task's thread on another machine this app is connected to.
    There(ThreadId),
    Nowhere,
}

struct Line {
    key: String,
    account: Account,
    title: String,
    status: &'static str,
    trailing: String,
    card: Card,
    target: Target,
}

impl Subagents {
    /// The thread's own subagents: the ones still at work, or those done.
    /// The newest thread first (`orderWebThreadLineageRows`), other machines' agents after them.
    pub fn direct(&self, finished: bool, shell: &ShellState) -> Vec<Row> {
        let mut rows: Vec<Row> = (self.overview.rows.iter())
            .filter(|row| row.depth == 0)
            .map(|row| {
                let child = row.thread.as_ref().and_then(|id| shell.threads.get(id));
                let mut row = row.clone();
                row.status = logic::relation_status(row.agent.as_ref(), child, row.status);
                row
            })
            .filter(|row| (is_terminal(row.status) || row.status == "idle") == finished)
            .collect();
        rows.sort_by_cached_key(|row| {
            let created = row
                .thread
                .as_ref()
                .and_then(|id| shell.threads.get(id))
                .map(|thread| thread.created_at.clone());
            (row.thread.is_none(), Reverse(created), row.thread.clone())
        });
        rows
    }

    /// Counts running times on while the card shows them.
    pub fn keep_time(&mut self, cx: &mut Context<Self>) {
        self.schedule_tick(cx);
    }

    fn remote_target(&self, row: &Row, session: &Session) -> Target {
        let Some(remote) = row.agent.as_ref().map(|agent| &agent["remoteChild"]) else {
            return Target::Nowhere;
        };
        let thread = remote["threadId"].as_str().map(ThreadId::from);
        thread
            .filter(|id| session.shell.threads.contains_key(id))
            .map_or(Target::Nowhere, Target::There)
    }

    fn line(&self, line: Line, end: f32, theme: &Theme, cx: &mut Context<Self>) -> Stateful<Div> {
        let glyph = line.account.mark(dp(16.), theme);
        let key = line.key.clone();
        let row = rows::row(SharedString::from(format!("lineage-{key}")), theme)
            .when(end > 0., |row| row.pr(px(end)))
            .child(mark(glyph, line.account.crowded, line.status, theme))
            .child(title(line.title.clone(), theme))
            .child(trailing(line.trailing, line.status == "failed", theme))
            .on_hover({
                let key = key.clone();
                cx.listener(move |this, hovered: &bool, _, cx| this.rest(&key, *hovered, cx))
            })
            .when(self.card.as_ref() == Some(&key), |row| {
                row.child(
                    div()
                        .absolute()
                        .top(gpui_kit::relative(0.5))
                        .left(dp(-12.))
                        .child(gpui_kit::deferred(
                            gpui_kit::anchored()
                                .anchor(gpui_kit::Anchor::RightCenter)
                                .snap_to_window_with_margin(dp(4.))
                                .child(line.card.render(line.title, theme)),
                        )),
                )
            });
        let (thread, there) = match line.target {
            Target::Here(thread) => (thread, false),
            Target::There(thread) => (thread, true),
            Target::Nowhere => return row.cursor_default(),
        };
        let middle = thread.clone();
        row.on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
            (this.card, this.resting) = (None, None);
            let intent = if there {
                Intent::Main
            } else if event.modifiers().secondary(cx) {
                Intent::Alternate
            } else {
                Intent::Primary
            };
            cx.emit(OpenSubagent {
                thread: thread.clone(),
                intent,
            });
        }))
        .on_mouse_down(
            MouseButton::Middle,
            cx.listener(move |_, _, _, cx| {
                cx.emit(OpenSubagent {
                    thread: middle.clone(),
                    intent: if there {
                        Intent::Main
                    } else {
                        Intent::Alternate
                    },
                });
            }),
        )
    }

    /// The stop control that takes the place of a row's time while the pointer is on it.
    fn stop_button(
        &self,
        row: &Row,
        right: f32,
        group: &SharedString,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let stop = row.stop.clone().filter(|_| self.may_stop(cx))?;
        let key = row.key.clone();
        let idle = self.stopping.is_none();
        let label = if matches!(stop, Stop::Workflow { .. }) {
            t("Stop entire workflow")
        } else {
            t("Stop subagent")
        };
        let ink = theme.destructive;
        let glyph = if self.stopping.as_ref() == Some(&key) {
            icon("loader-circle", dp(12.), ink).into_any_element()
        } else {
            div()
                .size(dp(9.))
                .rounded(px(1.5))
                .bg(ink)
                .into_any_element()
        };
        // The row's time shows through nothing: this sits on the surface the row rests on.
        let button = rows::action(
            SharedString::from(format!("lineage-stop-{key}")),
            glyph,
            idle,
            theme,
        )
        .tip_left(4., label, Vec::new())
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            this.stop(key.clone(), &stop, cx);
        }));
        Some(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right(px(right))
                .flex()
                .items_center()
                .invisible()
                .group_hover(group.clone(), Styled::visible)
                .child(div().rounded(dp(6.)).bg(theme.popover).child(button))
                .into_any_element(),
        )
    }

    pub fn lineage_row(&self, row: &Row, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let who = self.identify(row, cx);
        let elapsed = row.timing.label(crate::time::now_ms());
        let failed = row.status == "failed";
        let status = elapsed
            .filter(|_| !failed)
            .unwrap_or_else(|| logic::status_label(row.status).to_owned());
        let remote = (row.agent.as_ref()).and_then(|agent| agent["remoteChild"]["label"].as_str());
        let target = match (&row.thread, remote) {
            (Some(thread), None) => Target::Here(thread.clone()),
            _ => self.remote_target(row, self.session.read(cx)),
        };
        let line = Line {
            key: row.key.clone(),
            account: who.account.clone(),
            title: who.title.clone(),
            status: row.status,
            trailing: match remote {
                Some(remote) => format!(
                    "{} · {status}",
                    tr!("on {environment}", environment = remote)
                ),
                None => status,
            },
            // The card tells how the task went, the row where its thread stands.
            card: self.card_of(
                (self.overview.rows.iter())
                    .find(|held| held.key == row.key)
                    .unwrap_or(row),
                &who,
                cx,
            ),
            target,
        };
        let group: SharedString = format!("lineage-group-{}", row.key).into();
        let Some(workflow) = &row.workflow else {
            return div()
                .relative()
                .group(group.clone())
                .child(self.line(line, 0., theme, cx))
                .children(self.stop_button(row, 4., &group, theme, cx))
                .into_any_element();
        };
        let open = self.expanded.get(&row.key).copied().unwrap_or(false);
        let key = row.key.clone();
        let more = rows::secondary(
            SharedString::from(format!("lineage-more-{key}")),
            false,
            true,
            theme,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            this.expanded.insert(key.clone(), !open);
            cx.notify();
        }));
        let head = rows::split(
            self.line(line, 0., theme, cx).flex_1().min_w_0(),
            false,
            theme,
        )
        .group(group.clone())
        .children(self.stop_button(row, 36., &group, theme, cx))
        .child(more);
        div()
            .child(head)
            .when(open, |item| {
                item.child(self.phases(row, workflow, &who.account, theme, cx))
            })
            .into_any_element()
    }

    fn phases(
        &self,
        row: &Row,
        workflow: &Workflow,
        account: &Account,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let now = crate::time::now_ms();
        let instance = (row.agent.as_ref())
            .map(|agent| logic::text(agent, "providerInstanceId").to_owned())
            .unwrap_or_default();
        let phases = workflow
            .phases
            .iter()
            .filter(|phase| !phase.members.is_empty());
        let mut list = div().flex().flex_col().pl(dp(26.));
        for phase in phases {
            let at = (row.key.clone(), phase.index);
            let open = self.phases.get(&at).copied().unwrap_or(phase.running);
            let ink = theme.muted_foreground;
            let elapsed = logic::phase_timing(phase).label(now);

            let failed = phase.members.iter().any(|member| member.status == "failed");
            list = list.child(
                rows::row(
                    SharedString::from(format!("lineage-phase-{}-{}", at.0, at.1)),
                    theme,
                )
                .gap_2()
                .when(!phase.running, |head| head.text_color(ink))
                .child(rows::label(phase.title.clone()))
                .children(failed.then(|| section_status(t("Failed"), theme)))
                .child(trailing(
                    tr!(
                        "{settled}/{count} agents",
                        settled = phase.settled,
                        count = phase.members.len()
                    ),
                    false,
                    theme,
                ))
                .children(elapsed.map(|elapsed| trailing(elapsed, false, theme)))
                .child(icon(
                    if open {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    dp(14.),
                    ink,
                ))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.phases.insert(at.clone(), !open);
                    cx.notify();
                })),
            );
            if !open {
                continue;
            }
            for (index, member) in phase.members.iter().enumerate() {
                let timing: &Timing = &member.timing;
                let elapsed = timing.label(now);
                let model = member.model.as_deref().unwrap_or_default();
                let line = Line {
                    key: format!("{}-{}-{index}", row.key, phase.index),
                    account: account.clone(),
                    title: member.title.clone(),
                    status: member.status,
                    trailing: elapsed.clone().unwrap_or_default(),
                    card: Card::Agent {
                        account: account.clone(),
                        model: self.model_name(&instance, model, cx),
                        status: member.status,
                        elapsed,
                        place: Vec::new(),
                        preview: member.detail.clone(),
                    },
                    target: member.thread.clone().map_or(Target::Nowhere, Target::Here),
                };
                list = list.child(self.line(line, 0., theme, cx));
            }
        }
        list
    }
}
