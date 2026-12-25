//! The setup of a thread's new worktree (`WorktreeSetupCard.tsx`, `useWorktreeSetup.ts`): its
//! stages while the branch is fetched, the files are checked out and the setup script runs, and
//! what went wrong when one failed.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, Div, Entity, FontWeight, Hsla, InteractiveElement as _, IntoElement,
    ParentElement as _, StatefulInteractiveElement as _, Styled as _, StyledText, Task, Window,
    div, px,
};
use serde_json::{Value, json};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{RunStatus, ThreadId};
use t3_client::t3_protocol::thread::TurnItemBody;
use t3_client::{Client, StreamEvent};

use crate::i18n::{meaning, t};
use crate::prefs::{dp, mono_font};
use crate::session::{Session, ThreadModel};
use crate::settings::widgets::ghost_muted_button;
use crate::shine;
use crate::theme::Theme;
use crate::time;
use crate::timeline::Row;
use crate::ui::{Tipped as _, icon, middle_truncate};

/// `OUTPUT_TAIL_LINES`.
const TAIL: usize = 4;

/// "Open terminal" of the card: the drawer shows the setup script's terminal.
pub struct OpenSetupTerminal(pub String);

impl gpui_kit::EventEmitter<OpenSetupTerminal> for Session {}

#[derive(Default)]
pub struct State {
    thread: Option<ThreadId>,
    follow: Option<Task<()>>,
    /// The latest snapshot. The server drops a finished one, which stays here.
    held: Option<Value>,
    released: bool,
    /// The row the card stands under.
    at: Option<usize>,
    details: bool,
    /// The popover of "Background setup" is open.
    chip: bool,
}

/// `worktreeSetupAgentStarted`: the agent works while the setup goes on.
fn handed_off(snapshot: &Value) -> bool {
    stages(snapshot).any(|stage| stage["id"] == "agent" && stage["status"] == "done")
}

fn stages(snapshot: &Value) -> impl Iterator<Item = &Value> {
    snapshot["stages"].as_array().into_iter().flatten()
}

fn running(snapshot: &Value) -> bool {
    snapshot["phase"] == "running"
}

fn at(value: &Value) -> Option<i64> {
    time::parse_iso_ms(value.as_str()?)
}

/// When each message of the user was sent, with the row of the timeline.
fn sent(detail: &ThreadDetail, rows: &[Row]) -> Vec<(usize, i64)> {
    let of = rows.iter().enumerate().filter_map(|(row, kind)| {
        let Row::User(item) = kind else { return None };
        let base = &detail.rows[*item].item.base;
        let sent = base.started_at.as_ref().unwrap_or(&base.updated_at);
        Some((row, time::parse_iso_ms(sent)?))
    });
    of.collect()
}

impl State {
    /// `holdWorktreeSetupSnapshot`.
    fn hold(&mut self, latest: Value) {
        if latest.is_null() {
            if self.held.as_ref().is_some_and(running) {
                self.held = None;
            }
            self.released = true;
            return;
        }
        let newer = self.held.as_ref().is_some_and(|held| {
            !self.released
                && held["attemptId"] == latest["attemptId"]
                && held["sequence"].as_u64() > latest["sequence"].as_u64()
        });
        if !newer {
            self.held = Some(latest);
            self.released = false;
        }
    }

    /// `resolveVisibleWorktreeSetup`: a setup that is over leaves with the next message, and a
    /// good one once the agent runs.
    fn visible(&self, detail: &ThreadDetail) -> Option<&Value> {
        let snapshot = self.held.as_ref()?;
        if running(snapshot) {
            return Some(snapshot);
        }
        let messages = detail.rows.iter().filter_map(|row| {
            let TurnItemBody::UserMessage { .. } = &row.item.body else {
                return None;
            };
            let base = &row.item.base;
            time::parse_iso_ms(base.started_at.as_ref().unwrap_or(&base.updated_at))
        });
        let queued = detail
            .runs
            .iter()
            .filter(|run| run.status == RunStatus::Queued);
        let queued = queued.filter_map(|run| time::parse_iso_ms(&run.requested_at));
        let all: Vec<i64> = messages.chain(queued).collect();
        let ended = at(&snapshot["endedAt"]);
        if let (Some(latest), true) = (all.iter().max(), all.len() > 1)
            && ended.is_none_or(|ended| ended <= *latest)
        {
            return None;
        }
        let good = snapshot["phase"] == "done"
            && detail.runs.iter().any(|run| run.started_at.is_some())
            && !stages(snapshot).any(|stage| stage["status"] == "failed");
        (!good).then_some(snapshot)
    }
}

/// Whether the agent took over in the thread's newest run.
fn embedded(snapshot: &Value, detail: &ThreadDetail) -> bool {
    let latest = detail.runs.iter().max_by_key(|run| run.ordinal);
    handed_off(snapshot) && latest.is_some_and(|run| run.started_at.is_some())
}

/// The row the card stands under.
fn place(snapshot: &Value, detail: &ThreadDetail, rows: &[Row]) -> Option<usize> {
    let working = rows
        .iter()
        .position(|row| matches!(row, Row::Working { .. }));
    let sent = sent(detail, rows);
    let last = rows.len().checked_sub(1)?;
    if embedded(snapshot, detail) {
        // The working row has a chip while it goes on.
        if running(snapshot) && working.is_some() {
            return None;
        }
        let ended = at(&snapshot["endedAt"]);
        let turn = sent
            .iter()
            .enumerate()
            .rfind(|(turn, (_, sent))| *turn > 0 && ended.is_some_and(|ended| ended > *sent));
        if let Some((turn, _)) = turn {
            return Some(sent.get(turn + 1).map_or(last, |(next, _)| next - 1));
        }
    } else if matches!(snapshot["phase"].as_str(), Some("running" | "done")) && working.is_some() {
        return working;
    }
    Some(sent.first().map_or(last, |(row, _)| *row))
}

impl ThreadModel {
    /// Follows the setup while there may be one, and puts its card in place.
    pub fn follow_setup(&mut self, client: Option<&Client>, cx: &mut Context<Self>) {
        let Some(detail) = &self.detail else { return };
        if self.setup.thread != self.thread_id {
            self.setup = State {
                thread: self.thread_id.clone(),
                ..State::default()
            };
        }
        let preparing = detail
            .activity_run()
            .is_some_and(|run| run.status == RunStatus::Preparing);
        let wanted = preparing
            || detail.thread.worktree_path.is_some()
            || self.setup.held.as_ref().is_some_and(running);
        if !wanted {
            self.setup.follow = None;
        } else if self.setup.follow.is_none()
            && let (Some(client), Some(thread)) = (client, &self.thread_id)
            && let Ok(stream) =
                client.stream::<Value>("subscribeWorktreeSetup", json!({"threadId": thread}))
        {
            let (pump, mut batches) = crate::bridge::pump(stream);
            self.setup.follow = Some(cx.spawn(async move |this, cx| {
                let _pump = pump;
                while let Some(batch) = batches.recv().await {
                    let latest = batch.into_iter().rev().find_map(|event| match event {
                        Ok(StreamEvent::Item(snapshot)) => Some(snapshot),
                        _ => None,
                    });
                    let Some(latest) = latest else { continue };
                    let alive = this.update(cx, |this, cx| {
                        this.setup.hold(latest);
                        this.place_setup();
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            }));
        }
        self.place_setup();
    }

    /// Moves the card to its row; both rows get a new height.
    fn place_setup(&mut self) {
        let place = self.detail.as_ref().and_then(|detail| {
            let snapshot = self.setup.visible(detail)?;
            place(snapshot, detail, self.rows())
        });
        let before = std::mem::replace(&mut self.setup.at, place);
        for row in [before, place].into_iter().flatten() {
            self.remeasure_row(row);
        }
    }

    fn remeasure_row(&self, row: usize) {
        if row < self.list.item_count() {
            self.list.remeasure_items(row..row + 1);
        }
    }

    /// `isPreparingWorktree`: nothing else is said while the files are still on their way.
    pub fn prepares_worktree(&self) -> bool {
        let Some(detail) = &self.detail else {
            return false;
        };
        let preparing = detail
            .activity_run()
            .is_some_and(|run| run.status == RunStatus::Preparing);
        let visible = self.setup.visible(detail);
        preparing || visible.is_some_and(|snapshot| running(snapshot) && !handed_off(snapshot))
    }

    /// Whether the card says what goes on, so the timeline needs no "Thinking" beside it.
    pub fn setup_speaks(&self) -> bool {
        let shown = self.setup.at.and(self.detail.as_ref());
        shown
            .and_then(|detail| Some((detail, self.setup.visible(detail)?)))
            .is_some_and(|(detail, snapshot)| {
                !embedded(snapshot, detail)
                    && matches!(snapshot["phase"].as_str(), Some("running" | "done"))
            })
    }

    fn toggle_setup(&mut self, what: impl FnOnce(&mut State) -> &mut bool, cx: &mut Context<Self>) {
        let on = what(&mut self.setup);
        *on = !*on;
        if let Some(row) = self.setup.at {
            self.remeasure_row(row);
        }
        cx.notify();
    }
}

fn elapsed(start: &Value, end: &Value, live: bool) -> Option<String> {
    let start = at(start)?;
    let end = at(end).or_else(|| live.then(time::now_ms))?;
    Some(time::format_duration((end - start).max(0) as f64 / 1000.))
}

fn header(snapshot: &Value) -> &'static str {
    match snapshot["phase"].as_str() {
        Some("done") if stages(snapshot).any(|stage| stage["status"] == "failed") => {
            t("Worktree ready, setup script failed")
        }
        Some("done") => t("Worktree ready"),
        Some("failed") => t("Worktree setup failed"),
        Some("cancelled") => t("Worktree setup cancelled"),
        _ => t("Setting up worktree…"),
    }
}

fn stage_icon(status: &str) -> &'static str {
    match status {
        "done" => "check",
        "running" => "loader-circle",
        "failed" => "x",
        "warning" => "circle-alert",
        "skipped" => "minus",
        _ => "circle",
    }
}

fn stage_ink(status: &str, theme: &Theme) -> Hsla {
    match status {
        "failed" => theme.error_foreground,
        "warning" => theme.warning_foreground,
        "pending" => theme.secondary_label.opacity(0.4),
        _ => theme.secondary_label,
    }
}

/// "Setting up worktree…" with the light over it.
pub fn preparing_label(theme: &Theme, window: &Window, cx: &mut App) -> StyledText {
    let inks = (theme.muted_foreground, theme.foreground);
    let text = t("Setting up worktree…");
    shine::label(text, (shine::Kind::Line, 0.), inks.0, inks.1, window, cx).0
}

fn quiet(text: impl IntoElement, theme: &Theme) -> Div {
    div()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(text)
}

/// A line of the work log with something at its end.
fn line(status: &str, label: AnyElement, trailing: Vec<Div>, theme: &Theme) -> Div {
    let dimmed = if status == "pending" { 0.4 } else { 1. };
    div()
        .flex()
        .items_center()
        // `WorkLogRow` outside a group.
        .min_h(dp(28.))
        .px(dp(2.))
        .min_w_0()
        .gap(dp(6.))
        .text_sm()
        .line_height(dp(22.75))
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(dp(24.))
                .child(icon(
                    stage_icon(status),
                    dp(16.),
                    theme.icon_muted.opacity(dimmed),
                )),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_color(stage_ink(status, theme))
                .child(label),
        )
        .children(trailing)
}

fn stage_line(
    stage: &Value,
    snapshot: &Value,
    theme: &Theme,
    window: &Window,
    cx: &mut App,
) -> Div {
    let status = stage["status"].as_str().unwrap_or("pending");
    let id = stage["id"].as_str().unwrap_or_default();
    let label = match id {
        "fetch" => t("Fetch base branch"),
        "checkout" => t("Check out files"),
        "submodules" => t("Init submodules"),
        "agent" => t("Start agent"),
        _ => match snapshot["setupScript"]["name"].as_str() {
            Some(name) => name,
            None => t("Run setup script"),
        },
    };
    let detail = stage["detail"].as_str();
    let trailing = match status {
        "pending" => None,
        "skipped" => Some(detail.unwrap_or_else(|| t("skipped")).to_owned()),
        "running" if id == "checkout" && stage["percent"].is_number() => {
            Some(format!("{}%", stage["percent"]))
        }
        _ => detail.map(str::to_owned),
    };
    let time = (!matches!(status, "skipped" | "pending"))
        .then(|| {
            let end = if stage["endedAt"].is_null() {
                &snapshot["endedAt"]
            } else {
                &stage["endedAt"]
            };
            elapsed(&stage["startedAt"], end, running(snapshot))
        })
        .flatten();
    let label = if status == "running" {
        let inks = (theme.secondary_label, theme.foreground);
        let kind = (shine::Kind::Line, 0.);
        let (label, _) = shine::label(label.to_owned(), kind, inks.0, inks.1, window, cx);
        label.into_any_element()
    } else {
        label.to_owned().into_any_element()
    };
    let trailing = trailing
        .map(|text| {
            quiet(text, theme)
                .min_w_0()
                .max_w(gpui_kit::relative(0.5))
                .truncate()
        })
        .into_iter()
        .chain(time.map(|time| quiet(time, theme).flex_none()))
        .collect();
    line(status, label, trailing, theme)
}

/// The last lines the setup script wrote.
fn tail(stage: &Value, theme: &Theme) -> Div {
    let failed = stage["status"] == "failed";
    let lines: Vec<&str> = stage["tail"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let (edge, surface, ink) = if failed {
        let share = if theme.is_dark() { 0.16 } else { 0.08 };
        (
            theme.destructive.opacity(0.2),
            theme.destructive.opacity(share),
            theme.error_foreground,
        )
    } else {
        (theme.border, theme.code_background, theme.muted_foreground)
    };
    let rows = (0..TAIL).map(|slot| {
        let line = (lines.len() + slot).checked_sub(TAIL);
        let line = line.and_then(|at| lines.get(at)).copied().unwrap_or("");
        div().h(dp(17.875)).truncate().child(line.to_owned())
    });
    div()
        .mb_1()
        .ml_8()
        .overflow_hidden()
        .rounded(dp(6.))
        .border_1()
        .border_color(edge)
        .bg(surface)
        .px(dp(10.))
        .py(dp(6.))
        .font_family(mono_font())
        .text_size(dp(11.))
        .line_height(dp(17.875))
        .text_color(ink)
        .children(rows)
}

fn details(snapshot: &Value, theme: &Theme) -> Div {
    let facts = [
        (t("Branch"), snapshot["branch"].as_str(), true),
        (t("Base"), snapshot["baseRef"].as_str(), true),
        (t("Path"), snapshot["worktreePath"].as_str(), true),
        (
            meaning(0xdc60_a552_6165_8ce6, "Setup"),
            snapshot["setupScript"]["command"].as_str(),
            false,
        ),
    ];
    let facts = facts
        .into_iter()
        .filter_map(|(name, value, middle)| Some((name, value?.to_owned(), middle)));
    let (names, values): (Vec<_>, Vec<_>) = facts
        .map(|(name, value, middle)| {
            let value = if middle {
                middle_truncate(value)
            } else {
                div().truncate().child(value)
            };
            (div().h(dp(16.)).child(name), value.h(dp(16.)).min_w_0())
        })
        .unzip();
    div()
        .flex()
        .gap_3()
        .mt_1()
        .mb(dp(6.))
        .ml_8()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap(dp(2.))
                .text_color(theme.foreground.opacity(0.8))
                .children(names),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .gap(dp(2.))
                .font_family(mono_font())
                .children(values),
        )
}

/// The card under row `ix`, when it belongs there.
pub fn under(
    ix: usize,
    model: &Entity<ThreadModel>,
    session: &Entity<Session>,
    theme: &Theme,
    window: &Window,
    cx: &mut App,
) -> Option<Div> {
    let (snapshot, embedded) = {
        let model = model.read(cx);
        let detail = model
            .detail
            .as_ref()
            .filter(|_| model.setup.at == Some(ix))?;
        let snapshot = model.setup.visible(detail)?;
        (snapshot.clone(), embedded(snapshot, detail))
    };
    Some(card(&snapshot, embedded, model, session, theme, window, cx))
}

fn card(
    snapshot: &Value,
    embedded: bool,
    model: &Entity<ThreadModel>,
    session: &Entity<Session>,
    theme: &Theme,
    window: &Window,
    cx: &mut App,
) -> Div {
    let live = running(snapshot);
    if live {
        model.read(cx).working_drawn.set(true);
    }
    let phase = snapshot["phase"].as_str().unwrap_or("running");
    let is_open = model.read(cx).setup.details;
    let script = stages(snapshot).find(|stage| stage["id"] == "setup-script");
    let mut body = div().flex().flex_col();
    if !embedded && matches!(phase, "failed" | "cancelled") {
        let ink = if phase == "failed" {
            theme.error_foreground
        } else {
            theme.muted_foreground
        };
        let took = elapsed(&snapshot["startedAt"], &snapshot["endedAt"], false);
        body = body.child(
            div()
                .border_b_1()
                .border_color(theme.border.opacity(0.6))
                .pt_1()
                .pb_2()
                .mb(dp(6.))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .h(dp(24.))
                        .gap_2()
                        .px_1()
                        .text_sm()
                        .text_color(ink)
                        .child(div().flex_1().min_w_0().truncate().child(header(snapshot)))
                        .children(took.map(|took| quiet(took, theme).flex_none())),
                ),
        );
    }
    if embedded && !live {
        let broken = phase != "done" || script.is_some_and(|stage| stage["status"] == "failed");
        let status = if broken { "failed" } else { "done" };
        let took = elapsed(&snapshot["startedAt"], &snapshot["endedAt"], false);
        let trailing = took.map(|took| quiet(took, theme).flex_none());
        let label = header(snapshot).into_any_element();
        body = body.child(line(status, label, trailing.into_iter().collect(), theme));
    } else {
        for stage in stages(snapshot) {
            body = body.child(stage_line(stage, snapshot, theme, window, cx));
            let wrote = stage["tail"]
                .as_array()
                .is_some_and(|tail| !tail.is_empty());
            let shows = stage["status"] == "failed" || (stage["status"] == "running" && wrote);
            if stage["id"] == "setup-script" && shows {
                body = body.child(tail(stage, theme));
            }
        }
    }
    let error = snapshot["error"].as_str().filter(|_| phase == "failed");
    let chevron = if is_open {
        "chevron-down"
    } else {
        "chevron-right"
    };
    let button = |id: &'static str, glyph, label: &'static str| {
        ghost_muted_button(id, Some(glyph), Some(label.into()), 24., theme)
    };
    let toggled = model.clone();
    let terminal = snapshot["setupScript"]["terminalId"]
        .as_str()
        .filter(|_| script.is_some_and(|stage| stage["status"] != "pending"))
        .map(str::to_owned);
    let cancel = (live && !embedded).then(|| {
        let (session, thread) = (session.clone(), snapshot["threadId"].clone());
        button("setup-cancel", "x", t("Cancel")).on_click(move |_, _, cx| {
            let input = json!({"threadId": thread});
            session.update(cx, |session, cx| {
                session.rpc("worktreeSetup.cancel", input, cx, |_, _, _| {});
            });
        })
    });
    body.children(error.map(|error| {
        quiet(error.to_owned(), theme)
            .mt_1()
            .ml_8()
            .line_height(dp(16.))
    }))
    .child(
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(dp(2.))
            .mt(dp(2.))
            .ml(dp(19.))
            .child(
                button("setup-details", chevron, t("Details")).on_click(move |_, _, cx| {
                    toggled.update(cx, |model, cx| {
                        model.toggle_setup(|setup| &mut setup.details, cx);
                    });
                }),
            )
            .children(terminal.map(|terminal| {
                let session = session.clone();
                button("setup-terminal", "terminal", t("Open terminal")).on_click(
                    move |_, _, cx| {
                        let terminal = OpenSetupTerminal(terminal.clone());
                        session.update(cx, |_, cx| cx.emit(terminal));
                    },
                )
            }))
            .children(cancel),
    )
    .when(is_open, |card| card.child(details(snapshot, theme)))
}

/// "Background setup" at the end of the working row, with the card in a popover.
pub fn chip(
    model: &Entity<ThreadModel>,
    session: &Entity<Session>,
    theme: &Theme,
    window: &Window,
    cx: &mut App,
) -> Option<Div> {
    let (snapshot, is_open) = {
        let model = model.read(cx);
        let detail = model.detail.as_ref()?;
        let snapshot = model.setup.visible(detail)?;
        if !running(snapshot) || !embedded(snapshot, detail) {
            return None;
        }
        (snapshot.clone(), model.setup.chip)
    };
    let popup = is_open.then(|| {
        let content = card(&snapshot, true, model, session, theme, window, cx);
        let outside = model.clone();
        gpui_kit::deferred(
            gpui_kit::anchored()
                .anchor(gpui_kit::Anchor::TopRight)
                .snap_to_window_with_margin(dp(8.))
                .child(
                    crate::ui::popup(theme)
                        .occlude()
                        .mt_1()
                        .w(dp(384.))
                        .p_2()
                        .text_color(theme.foreground)
                        .child(content)
                        .on_mouse_down_out(move |_, _, cx| {
                            outside.update(cx, |model, cx| {
                                model.setup.chip = false;
                                cx.notify();
                            });
                        }),
                ),
        )
    });
    let name = snapshot["setupScript"]["name"].as_str();
    let tip = tr!(
        "Background setup is still running: {scriptName}. Show setup progress.",
        scriptName = name.unwrap_or_else(|| t("Setup script"))
    );
    let toggled = model.clone();
    let over = (theme.accent, theme.foreground);
    Some(
        div()
            .relative()
            .flex_none()
            .ml_auto()
            .child(
                div()
                    .id("background-setup")
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(dp(20.))
                    .px(dp(6.))
                    .rounded(dp(6.))
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(move |style| style.bg(over.0).text_color(over.1))
                    .child(icon("loader-circle", dp(12.), theme.muted_foreground))
                    .child(t("Background setup"))
                    .tip(tip)
                    .on_click(move |_, _, cx| {
                        toggled.update(cx, |model, cx| {
                            model.toggle_setup(|setup| &mut setup.chip, cx);
                        });
                    }),
            )
            .child(
                div()
                    .absolute()
                    .right(px(0.))
                    .bottom(px(0.))
                    .children(popup),
            ),
    )
}
