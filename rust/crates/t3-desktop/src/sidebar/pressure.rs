//! What the sidebar says about a machine that is out of memory, disk space or CPU
//! (`SidebarHostPressureWarning.tsx`, `SidebarThreadHostPressure.tsx`,
//! `host-pressure-dismissals`). Only severe pressure earns a notice.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    Anchor, AnyElement, App, Context, Div, Entity, FontWeight, Global, InteractiveElement,
    IntoElement, ParentElement, SharedString, Stateful, StatefulInteractiveElement, Styled,
    anchored, deferred, div, point, px,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ServerKey;

use super::Sidebar;
use crate::session::{Machine, Session};
use crate::settings::pages::diagnostics::bytes;
use crate::theme::Theme;
use crate::time;
use crate::toast::{self, Toast};
use crate::ui::{Tipped as _, icon, popup};

/// `HOST_PRESSURE_KINDS`: what ends turns first, what slows them after it.
const KINDS: [&str; 4] = ["memory", "disk", "cpu", "io"];
const HOUR: i64 = 60 * 60 * 1000;
const DISMISSALS: &str = "hostPressureDismissals";

/// One machine's warning of one kind, hidden on this device.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Dismissal {
    environment_id: String,
    kind: String,
    /// When the problem began, by the server's clock; unknown from an older server.
    since: Option<i64>,
    /// When it may show again; `None` hides it until the problem ends.
    until: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Hide {
    UntilClear,
    Hour,
    Tomorrow,
}

/// A machine with something to say.
struct Strained {
    key: ServerKey,
    environment: String,
    label: String,
    pressure: Value,
    kinds: Vec<&'static str>,
}

fn since(pressure: &Value, kind: &str) -> Option<i64> {
    pressure["severeSince"][kind].as_i64()
}

/// `shownHostPressureKinds`.
fn shown(
    dismissals: &[Dismissal],
    environment: &str,
    pressure: &Value,
    now: i64,
) -> Vec<&'static str> {
    let hidden = |kind: &str| {
        dismissals.iter().any(|dismissal| {
            dismissal.environment_id == environment
                && dismissal.kind == kind
                && match dismissal.until {
                    None => dismissal.since == since(pressure, kind),
                    Some(until) => now < until,
                }
        })
    };
    let severe = KINDS.into_iter().filter(|kind| pressure[kind] == "severe");
    severe.filter(|kind| !hidden(kind)).collect()
}

/// 9:00 the next day here.
fn tomorrow(now: i64) -> i64 {
    const DAY: i64 = 24 * HOUR;
    let offset = time::local_offset();
    ((now + offset).div_euclid(DAY) + 1) * DAY + 9 * HOUR - offset
}

/// `hideHostPressure`: hides what the notice showed, and drops hides that are over.
fn hidden(old: Vec<Dismissal>, targets: &[Strained], hide: Hide, now: i64) -> Vec<Dismissal> {
    let added: Vec<Dismissal> = targets
        .iter()
        .flat_map(|target| {
            target.kinds.iter().map(|kind| {
                let since = since(&target.pressure, kind);
                Dismissal {
                    environment_id: target.environment.clone(),
                    kind: (*kind).to_owned(),
                    since,
                    until: match hide {
                        Hide::Tomorrow => Some(tomorrow(now)),
                        Hide::UntilClear if since.is_some() => None,
                        _ => Some(now + HOUR),
                    },
                }
            })
        })
        .collect();
    let stays = |dismissal: &Dismissal| {
        let replaced = added.iter().any(|next| {
            next.environment_id == dismissal.environment_id && next.kind == dismissal.kind
        });
        !replaced && dismissal.until.is_none_or(|until| now < until)
    };
    let mut all: Vec<Dismissal> = old.into_iter().filter(stays).collect();
    all.extend(added);
    all
}

/// Whether `heaviestAgents` is ranked by CPU: memory wins a tie.
fn by_cpu(pressure: &Value) -> bool {
    let rank = |kind: &str| match pressure[kind].as_str() {
        Some("severe") => 2,
        Some("elevated") => 1,
        _ => 0,
    };
    rank("cpu") > rank("memory")
}

fn usage(agent: &Value, by_cpu: bool) -> String {
    match agent["cpuCores"].as_f64().filter(|_| by_cpu) {
        Some(1.) => "1 core".into(),
        Some(cores) => format!("{cores} cores"),
        None => bytes(agent["memoryBytes"].as_f64().unwrap_or(0.)),
    }
}

/// Why a thread is marked: its agent is among the heaviest on a machine short of memory or CPU.
pub(super) fn note(machine: &Machine, thread: &ThreadId) -> Option<String> {
    let pressure = &machine.server_config["hostPressure"];
    if !machine.is_connected() || (pressure["memory"] != "severe" && pressure["cpu"] != "severe") {
        return None;
    }
    let agents = pressure["heaviestAgents"].as_array()?;
    let agent = agents
        .iter()
        .find(|agent| agent["threadId"].as_str() == Some(thread.as_str()))?;
    let by_cpu = by_cpu(pressure);
    let state = if by_cpu {
        "overloaded"
    } else {
        "low on memory"
    };
    Some(format!(
        "Using {} while this machine is {state}. Stopping it helps the rest.",
        usage(agent, by_cpu)
    ))
}

/// Overload covers both CPU and storage stalls, which share one title.
fn title_group(kind: &str) -> &str {
    if kind == "io" { "cpu" } else { kind }
}

fn title(kind: &str, name: Option<&str>) -> String {
    match (title_group(kind), name) {
        ("memory", None) => "Low on memory".into(),
        ("memory", Some(name)) => format!("{name} is low on memory"),
        ("disk", None) => "Almost out of disk space".into(),
        ("disk", Some(name)) => format!("{name} is almost out of disk space"),
        (_, None) => "Machine overloaded".into(),
        (_, Some(name)) => format!("{name} is overloaded"),
    }
}

fn explanation(kind: &str, pressure: Option<&Value>) -> String {
    match kind {
        "memory" => "Agents keep waiting while the system frees up memory, so they may stop \
                     responding. Stopping the largest agent helps the rest."
            .into(),
        "disk" => {
            let rest = "Remove worktrees you no longer need.";
            match pressure.and_then(|pressure| pressure["diskFreeBytes"].as_f64()) {
                None => format!("Agents fail once the disk is full. {rest}"),
                Some(free) => format!(
                    "{} left where T3 Code keeps its data and worktrees. Agents fail once it is \
                     full. {rest}",
                    bytes(free)
                ),
            }
        }
        "cpu" => {
            "Work waits for a free CPU most of the time, so agents and builds run slowly.".into()
        }
        _ => "Work waits on disk reads and writes most of the time, so agents run slowly.".into(),
    }
}

/// One notice however many machines are strained.
fn pill_title(strained: &[Strained]) -> String {
    let [first, rest @ ..] = strained else {
        return String::new();
    };
    if rest.is_empty() {
        return title(first.kinds[0], Some(&first.label));
    }
    let count = strained.len();
    let group = title_group(first.kinds[0]);
    if rest
        .iter()
        .any(|entry| title_group(entry.kinds[0]) != group)
    {
        return format!("{count} machines need attention");
    }
    match group {
        "memory" => format!("{count} machines are low on memory"),
        "disk" => format!("{count} machines are almost out of disk space"),
        _ => format!("{count} machines are overloaded"),
    }
}

/// The threads being force stopped, wherever that was asked for.
#[derive(Default)]
struct Stopping(Vec<ThreadId>);

impl Global for Stopping {}

/// `useForceStopThread`: ends an agent that no longer answers Stop.
fn force_stop(session: &Entity<Session>, server: ServerKey, thread: ThreadId, cx: &mut App) {
    let stopping = cx.default_global::<Stopping>();
    if stopping.0.contains(&thread) {
        return;
    }
    stopping.0.push(thread.clone());
    let answer = session.read(cx).send_request(
        server,
        "orchestration.forceStopThread",
        json!({ "threadId": thread }),
    );
    let session = session.clone();
    cx.spawn(async move |cx| {
        let answer = answer.await;
        cx.update(|cx| {
            cx.default_global::<Stopping>().0.retain(|id| *id != thread);
            session.update(cx, |_, cx| cx.notify());
            match answer {
                Err(error) => toast::show(
                    Toast::new(toast::Kind::Error, "Could not force stop the agent")
                        .description(error),
                    cx,
                ),
                Ok(result) => settled(&result, cx),
            }
        });
    })
    .detach();
}

fn settled(result: &Value, cx: &mut App) {
    let info = |title: &'static str| Toast::new(toast::Kind::Info, title);
    match result["outcome"].as_str() {
        Some("releasing") => {
            toast::show(info("Turn stopped; the agent is still shutting down"), cx);
        }
        Some("shared") => {
            let others = result["sharedWithThreadIds"].as_array().map_or(0, Vec::len);
            let description = match others {
                0 => "It is shared with other working threads. Stop those to free it.".into(),
                1 => "It is shared with 1 working thread. Stop that thread to free it.".into(),
                _ => format!("It is shared with {others} working threads. Stop those to free it."),
            };
            toast::show(
                info("Turn stopped; the agent process kept running").description(description),
                cx,
            );
        }
        _ => {}
    }
}

/// `InlineButton`.
fn link(id: impl Into<SharedString>, label: &str, muted: bool, theme: &Theme) -> Stateful<Div> {
    let (ink, hover) = (theme.muted_foreground, theme.foreground);
    let ring = crate::ui::outline(theme);
    div()
        .id(id.into())
        .flex_none()
        .cursor_pointer()
        .font_weight(FontWeight::MEDIUM)
        .text_color(if muted { ink } else { hover })
        .tab_index(0)
        .hover(move |style| style.underline().text_color(hover))
        .focus_visible(move |style| style.rounded(px(2.)).shadow(vec![ring]))
        .child(label.to_owned())
}

impl Sidebar {
    fn strained(&self, cx: &mut App) -> Vec<Strained> {
        let dismissals = crate::settings::store::client_value(DISMISSALS, cx);
        let dismissals: Vec<Dismissal> = serde_json::from_value(dismissals).unwrap_or_default();
        let now = time::now_ms();
        let session = self.session.read(cx);
        let machines = session.connected_machines().into_iter();
        machines
            .filter_map(|machine| {
                let pressure = &machine.server_config["hostPressure"];
                let environment = machine.saved.id.clone()?;
                let kinds = shown(&dismissals, &environment, pressure, now);
                (!kinds.is_empty()).then(|| Strained {
                    key: machine.key,
                    environment,
                    label: machine.environment_label().to_owned(),
                    pressure: pressure.clone(),
                    kinds,
                })
            })
            .collect()
    }

    fn hide_pressure(&mut self, hide: Hide, cx: &mut Context<Self>) {
        let strained = self.strained(cx);
        let old = crate::settings::store::client_value(DISMISSALS, cx);
        let old = serde_json::from_value(old).unwrap_or_default();
        let kept = hidden(old, &strained, hide, time::now_ms());
        self.pressure_open = false;
        crate::settings::store::set_client(vec![(DISMISSALS.into(), json!(kept))], cx);
        cx.notify();
    }

    /// The notice over the footer's buttons.
    pub(super) fn pressure_notice(
        &mut self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let strained = self.strained(cx);
        if strained.is_empty() {
            self.pressure_open = false;
            return None;
        }
        // A hide runs out, or a server that has stopped sending goes quiet, with the clock.
        self.follow_minutes(cx);
        // Without the time a problem began, its end can't be told.
        let until_clear = strained
            .iter()
            .all(|entry| entry.pressure["severeSince"].is_object());
        let label = pill_title(&strained);
        let (warning, ink) = (theme.warning, theme.warning_foreground);
        let hover = warning.opacity(if theme.is_dark() { 0.24 } else { 0.16 });
        let rest = warning.opacity(if theme.is_dark() { 0.16 } else { 0.08 });
        let is_open = self.pressure_open;
        let ring = crate::dialog::focus_ring(theme);
        let pill = div()
            .id("host-pressure")
            .flex()
            .items_center()
            .w_full()
            .h(px(28.))
            .gap(px(6.))
            .px(px(7.))
            .rounded(px(6.))
            .border_1()
            .border_color(warning.opacity(if is_open { 0.4 } else { 0.32 }))
            .bg(if is_open { hover } else { rest })
            .hover(move |style| style.bg(hover).border_color(warning.opacity(0.4)))
            .focus_visible(move |style| style.shadow(vec![ring]))
            .tab_index(0)
            .cursor_pointer()
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(ink)
            .child(icon("triangle-alert", px(14.), ink).flex_none())
            .child(div().mr(px(20.)).min_w_0().truncate().child(label.clone()))
            .on_hover(cx.listener(|this, over: &bool, _, _| this.over_pressure = *over))
            .on_click(cx.listener(|this, _, window, cx| {
                this.pressure_open = !this.pressure_open;
                if this.pressure_open {
                    this.pressure_focus.focus(window, cx);
                }
                cx.notify();
            }))
            .when(!is_open, |pill| pill.tip(label));
        let close = {
            let default = if until_clear {
                Hide::UntilClear
            } else {
                Hide::Hour
            };
            div()
                .id("host-pressure-dismiss")
                .absolute()
                .top(px(6.))
                .right_1()
                .flex()
                .items_center()
                .justify_center()
                .size(px(16.))
                .rounded(px(6.))
                .tab_index(0)
                .opacity(0.)
                .group_hover("host-pressure", |style| style.opacity(1.))
                .focus_visible(|style| style.opacity(1.))
                .hover(move |style| style.bg(warning.opacity(0.24)))
                .cursor_pointer()
                .child(icon("x", px(12.), ink.opacity(0.64)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.hide_pressure(default, cx);
                }))
        };
        let details = is_open.then(|| self.pressure_details(&strained, until_clear, theme, cx));
        Some(
            div()
                .group("host-pressure")
                .relative()
                .flex_none()
                .mx(px(18.))
                .pt_1()
                .child(
                    div()
                        .relative()
                        .child(pill)
                        .child(close)
                        .children(details.map(|details| {
                            div().absolute().top_0().left_0().child(
                                deferred(
                                    anchored()
                                        .anchor(Anchor::BottomLeft)
                                        .offset(point(px(0.), px(-4.)))
                                        .snap_to_window_with_margin(px(5.))
                                        .child(details),
                                )
                                .with_priority(1),
                            )
                        })),
                )
                .into_any_element(),
        )
    }

    fn follow_minutes(&mut self, cx: &mut Context<Self>) {
        if self.pressure_clock.is_some() {
            return;
        }
        let now = time::now_ms();
        let next = std::time::Duration::from_millis((60_000 - now.rem_euclid(60_000)) as u64);
        self.pressure_clock = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(next).await;
            let _ = this.update(cx, |this, cx| {
                this.pressure_clock = None;
                cx.notify();
            });
        }));
    }

    fn pressure_details(
        &self,
        strained: &[Strained],
        until_clear: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let mut parts: Vec<AnyElement> = Vec::new();
        if let [only] = strained {
            parts.extend(explanations(
                &only.kinds,
                Some(&only.pressure),
                Some(&only.label),
                theme,
            ));
            parts.extend(self.agents(only, theme, cx));
        } else {
            let kinds: Vec<&'static str> = KINDS
                .into_iter()
                .filter(|kind| strained.iter().any(|entry| entry.kinds.contains(kind)))
                .collect();
            parts.extend(explanations(&kinds, None, None, theme));
            for entry in strained {
                let mut names: Vec<String> = Vec::new();
                for kind in &entry.kinds {
                    let name = title(kind, None);
                    if !names.contains(&name) {
                        names.push(name);
                    }
                }
                let section = div()
                    .mt_3()
                    .pt_2()
                    .border_t_1()
                    .border_color(theme.border.opacity(0.6))
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .line_height(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .child(entry.label.clone()),
                    )
                    .when(kinds.len() > 1, |section| {
                        section.child(small(names.join(" · "), theme).mt(px(2.)))
                    })
                    .children(self.agents(entry, theme, cx));
                parts.push(section.into_any_element());
            }
        }
        let choice = |id: &'static str, label: &str, hide: Hide| {
            link(id, label, false, theme)
                .on_click(cx.listener(move |this, _, _, cx| this.hide_pressure(hide, cx)))
        };
        let choices = div()
            .mt_3()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x_3()
            .gap_y_1()
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .pt_2()
            .text_xs()
            .line_height(px(16.))
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child("Dismiss notice"),
            )
            .when(until_clear, |row| {
                row.child(choice(
                    "pressure-clear",
                    "Until it clears",
                    Hide::UntilClear,
                ))
            })
            .child(choice("pressure-hour", "For 1 hour", Hide::Hour))
            .child(choice("pressure-day", "Until tomorrow", Hide::Tomorrow));
        popup(theme)
            .id("host-pressure-details")
            .key_context("Popover")
            .track_focus(&self.pressure_focus)
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    this.pressure_open = false;
                    cx.notify();
                }
            }))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_pressure {
                    this.pressure_open = false;
                    cx.notify();
                }
            }))
            .px_3()
            .py_2()
            .text_color(theme.foreground)
            .children(parts)
            .child(choices)
    }

    fn agents(&self, entry: &Strained, theme: &Theme, cx: &Context<Self>) -> Option<AnyElement> {
        let agents = entry.pressure["heaviestAgents"].as_array()?;
        if agents.is_empty() {
            return None;
        }
        let by_cpu = by_cpu(&entry.pressure);
        let session = self.session.read(cx);
        let machine = session.machine(entry.key);
        let stops = machine.may_operate() && machine.supports("threadForceStop");
        let stopping = cx.try_global::<Stopping>();
        let rows = agents.iter().enumerate().map(|(at, agent)| {
            let kind = agent["agent"].as_str().unwrap_or_default();
            let thread = agent["threadId"].as_str().map(ThreadId::from);
            let shell = thread
                .as_ref()
                .and_then(|thread| session.shell.threads.get(thread));
            let name = match (&shell, &thread) {
                (Some(shell), _) => shell.title.clone(),
                (None, None) => format!("{kind} (shared)"),
                (None, Some(_)) => kind.to_owned(),
            };
            let label = match &thread {
                None => div().truncate().child(name).into_any_element(),
                Some(thread) => {
                    let (session, thread) = (self.session.clone(), thread.clone());
                    link(format!("pressure-open-{at}"), &name, false, theme)
                        .truncate()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pressure_open = false;
                            session.update(cx, |session, cx| {
                                session.select_thread(thread.clone(), cx);
                            });
                            cx.notify();
                        }))
                        .into_any_element()
                }
            };
            let stop = thread.filter(|_| stops).map(|thread| {
                let busy = stopping.is_some_and(|stopping| stopping.0.contains(&thread));
                let (session, server) = (self.session.clone(), entry.key);
                link(
                    format!("pressure-stop-{at}"),
                    if busy {
                        "Force stopping..."
                    } else {
                        "Force stop"
                    },
                    true,
                    theme,
                )
                .when(busy, |button| button.opacity(0.64))
                .on_click(cx.listener(move |_, _, _, cx| {
                    force_stop(&session, server, thread.clone(), cx);
                    cx.notify();
                }))
            });
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .text_xs()
                .line_height(px(16.))
                .child(div().flex().flex_1().min_w_0().child(label))
                .child(
                    div()
                        .flex_none()
                        .text_color(theme.muted_foreground)
                        .child(usage(agent, by_cpu)),
                )
                .children(stop)
        });
        Some(
            div()
                .mt_2()
                .flex()
                .flex_col()
                .gap_1()
                .children(rows)
                .into_any_element(),
        )
    }
}

/// `text-2xs text-muted-foreground`.
fn small(text: String, theme: &Theme) -> Div {
    div()
        .text_size(px(11.))
        .line_height(px(16.))
        .text_color(theme.muted_foreground)
        .child(text)
}

/// Each problem once, those that share a title under it.
fn explanations(
    kinds: &[&str],
    pressure: Option<&Value>,
    name: Option<&str>,
    theme: &Theme,
) -> Vec<AnyElement> {
    let block = |(at, kind): (usize, &&str)| {
        let titled = at == 0 || title_group(kinds[at - 1]) != title_group(kind);
        div()
            .when(at > 0, Styled::mt_3)
            .when(titled, |block| {
                block.child(
                    div()
                        .text_sm()
                        .line_height(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title(kind, name)),
                )
            })
            .child(
                small(explanation(kind, pressure), theme)
                    .mt_1()
                    .max_w(px(256.)),
            )
            .into_any_element()
    };
    kinds.iter().enumerate().map(block).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strained(pressure: &Value, kinds: Vec<&'static str>) -> Vec<Strained> {
        vec![Strained {
            key: ServerKey::default(),
            environment: "one".into(),
            label: "One".into(),
            pressure: pressure.clone(),
            kinds,
        }]
    }

    #[test]
    fn a_hidden_problem_shows_again_when_it_returns() {
        let first = json!({ "memory": "severe", "severeSince": { "memory": 5 } });
        let kinds = shown(&[], "one", &first, 10);
        assert_eq!(kinds, ["memory"]);
        let hides = hidden(Vec::new(), &strained(&first, kinds), Hide::UntilClear, 10);
        assert!(shown(&hides, "one", &first, i64::MAX).is_empty());
        assert_eq!(shown(&hides, "two", &first, 10), ["memory"]);
        let again = json!({ "memory": "severe", "severeSince": { "memory": 9 } });
        assert_eq!(shown(&hides, "one", &again, 10), ["memory"]);
    }

    #[test]
    fn a_problem_without_a_start_is_hidden_for_an_hour() {
        let old = json!({ "disk": "severe" });
        let hides = hidden(
            Vec::new(),
            &strained(&old, vec!["disk"]),
            Hide::UntilClear,
            0,
        );
        assert!(shown(&hides, "one", &old, HOUR - 1).is_empty());
        assert_eq!(shown(&hides, "one", &old, HOUR), ["disk"]);
    }
}
