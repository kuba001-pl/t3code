//! What a machine reports about the open thread while the card shows it: the servers it started
//! (`ThreadServersPanel.tsx`) and its scheduled tasks (`ThreadAutomationsPanel.tsx`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement, Styled, Task, div, px,
};
use serde_json::{Value, json};
use t3_client::StreamEvent;
use t3_client::t3_protocol::shell::ServerKey;

use super::rows::{self, action, heading};
use super::{Request, ThreadDetails};
use crate::bridge;
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Selection;
use crate::settings::pages::scheduled_tasks::schedule_line;
use crate::settings::widgets::{nested_scroll, switch};
use crate::theme::{Theme, radius};
use crate::toast::{Kind, Toast};
use crate::ui::{Tipped, icon};

/// `SERVER_PAGE_COUNT`.
const PAGE: usize = 4;

/// A stream of whole lists from one machine.
pub(super) struct Feed {
    machine: ServerKey,
    latest: Result<Value, String>,
    _follow: Task<()>,
}

fn report(title: &'static str, error: impl Into<gpui_kit::SharedString>, cx: &mut App) {
    crate::toast::show(Toast::new(Kind::Error, title).description(error), cx);
}

impl ThreadDetails {
    /// Follows `method` on the thread's machine; `slot` keeps it while its block shows.
    fn follow(
        &mut self,
        method: &'static str,
        slot: fn(&mut Self) -> &mut Option<Feed>,
        cx: &mut Context<Self>,
    ) {
        let machine = self.session.read(cx).key;
        if slot(self)
            .as_ref()
            .is_some_and(|feed| feed.machine == machine)
        {
            return;
        }
        *slot(self) = None;
        let Some(client) = self.session.read(cx).client().cloned() else {
            return;
        };
        let Ok(stream) = client.stream::<Value>(method, json!({})) else {
            return;
        };
        let (pump, mut batches) = bridge::pump(stream);
        let follow = cx.spawn(async move |this, cx| {
            let _pump = pump;
            while let Some(batch) = batches.recv().await {
                let latest = batch.into_iter().rev().find_map(|event| match event {
                    Ok(StreamEvent::Item(list)) => Some(Ok(list)),
                    Ok(StreamEvent::Resubscribed) => None,
                    Err(error) => Some(Err(error.to_string())),
                });
                let Some(latest) = latest else { continue };
                let alive = this.update(cx, |this, cx| {
                    if let Some(feed) = slot(this)
                        && feed.latest != latest
                    {
                        feed.latest = latest;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        *slot(self) = Some(Feed {
            machine,
            latest: Ok(Value::Null),
            _follow: follow,
        });
    }

    /// One change at a time: `busy` names the row it runs for.
    fn change(
        &mut self,
        busy: String,
        method: &'static str,
        payload: Value,
        failed: &'static str,
        cx: &mut Context<Self>,
    ) {
        if self.busy_row.is_some() {
            return;
        }
        let session = self.session.read(cx);
        let answer = session.call_on(session.key, method, payload);
        let task = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.busy_row = None;
                if let Err(failure) = answer {
                    report(failed, failure.message, cx);
                }
                cx.notify();
            });
        });
        self.busy_row = Some((busy, task));
        cx.notify();
    }

    fn is_busy(&self, row: &str) -> bool {
        self.busy_row.as_ref().is_some_and(|(busy, _)| busy == row)
    }

    /// The entries of a feed's list that `belongs` ties to the open thread.
    fn of_thread(
        &self,
        feed: Option<&Feed>,
        list: &str,
        belongs: impl Fn(&Value, &str) -> bool,
        cx: &App,
    ) -> Vec<Value> {
        let Selection::Thread(thread) = &self.session.read(cx).selection else {
            return Vec::new();
        };
        let entries = (feed.and_then(|feed| feed.latest.as_ref().ok())).map(|value| &value[list]);
        (entries.and_then(Value::as_array).into_iter().flatten())
            .filter(|entry| belongs(entry, thread.as_str()))
            .cloned()
            .collect()
    }

    pub(super) fn servers(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.follow(
            "subscribeDiscoveredLocalServers",
            |this| &mut this.servers,
            cx,
        );
        let servers = self.of_thread(
            self.servers.as_ref(),
            "servers",
            |server, thread| {
                server["terminal"]["threadId"] == thread || server["agent"]["threadId"] == thread
            },
            cx,
        );
        if servers.is_empty() {
            return None;
        }
        let session = self.session.read(cx);
        let local = session.is_local();
        let can_stop = session.supports("localServerStop");
        let shown = self.servers_shown.max(PAGE);
        let list = servers
            .iter()
            .take(shown)
            .enumerate()
            .map(|(index, server)| {
                let port = server["port"].as_u64().unwrap_or_default();
                let pid = server["pid"].as_u64().filter(|_| can_stop);
                let row_key = format!("server:{port}");
                let stopping = self.is_busy(&row_key);
                let started = if server["terminal"].is_null() {
                    t("Agent")
                } else {
                    t("Terminal")
                };
                let about = match server["processName"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                {
                    Some(process) => format!("{started} · {process}"),
                    None => started.to_owned(),
                };
                let url = server["url"].as_str().unwrap_or_default().to_owned();
                let group = gpui_kit::SharedString::from(format!("details-server-{index}"));
                let row = rows::row(("details-server", index), theme)
                    .h_auto()
                    .py(dp(7.))
                    .child(icon("globe", dp(16.), theme.muted_foreground))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap(dp(2.))
                            .line_height(dp(16.))
                            .when(pid.is_some(), Styled::pr_6)
                            .child(
                                div()
                                    .truncate()
                                    .text_sm()
                                    .line_height(dp(16.))
                                    .text_color(theme.foreground.opacity(0.85))
                                    .child(format!("localhost:{port}")),
                            )
                            .child(
                                div()
                                    .truncate()
                                    .text_size(dp(11.))
                                    .line_height(dp(16.))
                                    .font_weight(FontWeight::NORMAL)
                                    .text_color(theme.muted_foreground)
                                    .child(about),
                            ),
                    )
                    .tip_left(16., "Open in your browser.", Vec::new())
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                        if local {
                            cx.open_url(&url);
                            return;
                        }
                        // This computer's browser would open its own port instead.
                        report(
                            t("Unable to open in browser"),
                            tr!("localhost:{port} runs on another machine, and port forwarding isn't available for it right now.", port),
                            cx,
                        );
                    }));
                let stop = pid.map(|pid| {
                    let ink = theme.destructive;
                    let glyph = if stopping {
                        icon("loader-circle", dp(12.), ink).into_any_element()
                    } else {
                        div()
                            .size(dp(9.))
                            .rounded(px(1.5))
                            .bg(ink)
                            .into_any_element()
                    };
                    let button = action(("details-server-stop", index), glyph, !stopping, theme)
                        .tip_left(4., t("Stop server"), Vec::new())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.change(
                                row_key.clone(),
                                "preview.stopLocalServer",
                                json!({ "pid": pid, "port": port }),
                                t("Could not stop server"),
                                cx,
                            );
                        }));
                    div()
                        .absolute()
                        .right_1()
                        .top_0()
                        .bottom_0()
                        .flex()
                        .items_center()
                        .when(!stopping, |actions| {
                            actions
                                .opacity(0.)
                                .group_hover(group.clone(), |style| style.opacity(1.))
                        })
                        .child(button)
                });
                div().relative().group(group).child(row).children(stop)
            });
        let hidden = servers.len().saturating_sub(shown);
        let more = (servers.len() > PAGE).then(|| {
            rows::more("details-servers-more", hidden == 0, hidden.min(PAGE), theme).on_click(
                cx.listener(move |this, _, _, cx| {
                    this.servers_shown = if hidden > 0 { shown + PAGE } else { PAGE };
                    cx.notify();
                }),
            )
        });
        Some(
            div()
                .child(heading(
                    crate::i18n::meaning(0x0959_2a93_0d28_bb13, "Servers"),
                    None,
                    theme,
                ))
                .children(list)
                .children(more)
                .into_any_element(),
        )
    }

    pub(super) fn automations(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.follow("scheduledTasks.subscribe", |this| &mut this.automations, cx);
        let feed = self.automations.as_ref()?;
        let failure = feed.latest.as_ref().err().cloned();
        let zone = (feed.latest.as_ref().ok()).and_then(|value| value["timeZone"].as_str());
        let tasks = self.of_thread(
            Some(feed),
            "tasks",
            |task, thread| task["threadId"] == thread,
            cx,
        );
        if tasks.is_empty() && failure.is_none() {
            return None;
        }
        let busy = self.busy_row.is_some();
        let ink = theme.muted_foreground;
        let manage = action(
            "details-automations-manage",
            icon("settings-2", dp(14.), ink),
            true,
            theme,
        )
        .tip(t("Manage scheduled tasks"))
        .on_click(cx.listener(|_, _, _, cx| cx.emit(Request::Automations(None))));
        let list = tasks.into_iter().enumerate().map(|(index, task)| {
            let id = task["id"].as_str().unwrap_or_default().to_owned();
            let title = task["title"].as_str().unwrap_or_default().to_owned();
            let enabled = task["enabled"] == true;
            let running = task["lastRunStatus"] == "running";
            let schedule = schedule_line(&task, zone);
            let dot: Hsla = match task["lastRunStatus"].as_str() {
                Some("running") => gpui_kit::rgb(0x00_a6_f4).into(),
                Some("succeeded") => gpui_kit::rgb(0x00_bc_7d).into(),
                Some("failed") => theme.destructive,
                _ => ink.opacity(0.4),
            };
            let run = (task["schedule"]["type"] != "webhook").then(|| {
                let id = id.clone();
                let enabled = !busy && !running;
                let button = action(
                    ("details-automation-run", index),
                    icon("play", dp(14.), theme.foreground.opacity(0.8)),
                    enabled,
                    theme,
                )
                .tip(t("Run now"));
                button.when(enabled, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        this.change(
                            id.clone(),
                            "scheduledTasks.runNow",
                            json!({ "id": id }),
                            t("Could not run automation"),
                            cx,
                        );
                    }))
                })
            });
            let edit = action(
                ("details-automation-edit", index),
                icon("pencil", dp(14.), theme.foreground.opacity(0.8)),
                true,
                theme,
            )
            .tip(t("Edit automation"))
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.emit(Request::Automations(Some(task.clone())));
            }));
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap(dp(10.))
                .px(dp(10.))
                .py(dp(6.))
                .rounded(radius())
                .child(
                    div()
                        .relative()
                        .flex_none()
                        .child(icon("calendar-clock", dp(16.), ink))
                        .child(
                            div()
                                .absolute()
                                .top(dp(-4.))
                                .right(dp(-4.))
                                .size(dp(6.))
                                .rounded_full()
                                .bg(dot),
                        ),
                )
                .child(
                    div()
                        .id(("details-automation", index))
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .line_height(dp(20.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground.opacity(0.8))
                                .child(title.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(dp(11.))
                                .line_height(dp(16.))
                                .text_color(ink)
                                .child(schedule.clone()),
                        )
                        .tip_left(4., title, vec![schedule]),
                )
                .child(edit)
                .children(run)
                .child(
                    switch(("details-automation-on", index), enabled, busy, theme).when(
                        !busy,
                        |switch| {
                            switch.on_click(cx.listener(move |this, _, _, cx| {
                                this.change(
                                    id.clone(),
                                    "scheduledTasks.setEnabled",
                                    json!({ "id": id, "enabled": !enabled }),
                                    t("Could not update automation"),
                                    cx,
                                );
                            }))
                        },
                    ),
                )
        });
        let rows = nested_scroll(
            div()
                .id("details-automations")
                .flex()
                .flex_col()
                .max_h(dp(216.))
                .children(list),
            &self.automations_scroll,
        );
        Some(
            div()
                .child(heading(
                    t("Automations"),
                    Some(manage.into_any_element()),
                    theme,
                ))
                .child(rows)
                .children(failure.map(|error| {
                    div()
                        .px(dp(10.))
                        .py(dp(6.))
                        .text_size(dp(11.))
                        .line_height(dp(16.))
                        .text_color(theme.destructive)
                        .child(tr!("Could not load automations: {}", _ = error))
                }))
                .into_any_element(),
        )
    }
}
