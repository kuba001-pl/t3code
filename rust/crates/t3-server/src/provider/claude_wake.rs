//! Claude wakes: background subagents and tasks that finish after their root turn ended start
//! a turn of their own. The frames read while no turn runs are held (`wakeBuffers`); once they
//! show a wake began, the adapter asks for a continuation run (`offerWakeContinuation`), whose
//! turn sends no prompt and ingests the held frames instead.

use std::collections::{HashSet, VecDeque};

use serde_json::{Value, json};

use super::claude_echo::{is_empty_notification_success, is_root_turn_frame};
use super::notification::{Report, background_work_notification};

/// How far a cancelled wake got, whose frames are dropped until it ends.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Retired {
    /// Claude may never open its turn, so a later task's notification lets go of it instead.
    Unopened,
    Opened,
}

/// `requestedContinuations`: a wake was offered and no run has drained it yet.
struct Latch {
    token: u64,
    /// Where the wake ends in the held frames, once known: its result, or the last frame a user
    /// turn absorbed.
    end: Option<usize>,
    retired: Option<Retired>,
    /// Offered as Monitor progress, which starts no delegated follow-up.
    monitor_event: bool,
}

/// The held frames a continuation takes.
pub struct Drained {
    pub frames: Vec<Value>,
    /// A user turn's result also ended them, so none of their own is coming.
    pub absorbed: bool,
    /// The CLI that opened their turn is gone (`bufferedWakeSources`), so it cannot finish it.
    pub is_cut_off: bool,
    /// Frames of a later wake stay behind for a continuation of their own.
    pub leaves_later: bool,
}

#[derive(Default)]
pub struct Wake {
    /// `wakeReportsByNativeThread`: task id, report and the user turn that recorded it, in
    /// first-recorded order.
    reports: Vec<(String, Report, u64)>,
    user_turns: u64,
    /// `backgroundedSubagentTaskIds`.
    pub backgrounded: HashSet<String>,
    latch: Option<Latch>,
    tokens: u64,
    /// `monitorEventWakeStarts`: turn starts (by `uuid`) that are a Monitor's event. Claude
    /// reports none, so a turn that starts while a Monitor runs, which no wakeup explains, is the
    /// only sign.
    monitor_starts: HashSet<String>,
    /// The last held task notification's summary, the wake message's text.
    detail: Option<String>,
    /// A user turn's result also ended the held wake, so no result of its own is coming
    /// (`absorbedWakes`).
    absorbed: bool,
    /// How many of the held frames a CLI that is gone sent.
    foreign: usize,
}

fn is_notification(frame: &Value) -> bool {
    frame["type"] == "system" && frame["subtype"] == "task_notification"
}

fn is_turn_start(frame: &Value) -> bool {
    frame["type"] == "system" && frame["subtype"] == "init"
}

/// A result that ends a turn.
fn ends_turn(frame: &Value) -> bool {
    frame["type"] == "result" && !is_empty_notification_success(frame)
}

/// Whether a root turn frame follows the last lifecycle result, which ends no turn and closes
/// the root frames before it.
fn opened_turn(frames: &[Value]) -> bool {
    frames
        .iter()
        .rev()
        .take_while(|frame| !is_empty_notification_success(frame))
        .any(is_root_turn_frame)
}

impl Wake {
    /// `recordWakeReport`.
    pub fn record(&mut self, task_id: &str, report: Report) {
        let turn = self.user_turns;
        match self.reports.iter_mut().find(|(id, ..)| id == task_id) {
            Some(entry) => {
                entry.1 = report;
                entry.2 = turn;
            }
            None => self.reports.push((task_id.to_owned(), report, turn)),
        }
    }

    /// `startUserTurnForWakeReports`: reports outlive one user turn, not two.
    pub fn start_user_turn(&mut self) {
        self.user_turns += 1;
        let turn = self.user_turns;
        self.reports.retain(|(_, _, recorded)| recorded + 1 >= turn);
    }

    /// `markAbsorbedWake`: Claude runs one root turn at a time, so a user turn's result also ends
    /// a wake it folded in.
    pub fn mark_absorbed(&mut self, held: &VecDeque<Value>) {
        if self.retired().is_some() {
            self.latch = None;
            return;
        }
        let Some(last) = held
            .iter()
            .rposition(|frame| frame["type"] == "result" || is_root_turn_frame(frame))
            .filter(|at| held[*at]["type"] != "result")
        else {
            return;
        };
        self.absorbed = true;
        if let Some(latch) = &mut self.latch {
            latch.end.get_or_insert(last);
        }
    }

    /// The CLI that sent the `held` frames is gone.
    pub fn inherited(&mut self, held: usize) {
        self.foreign = held;
    }

    /// A continuation was asked for that has not drained the wake.
    pub fn is_offered(&self) -> bool {
        self.latch.is_some()
    }

    pub fn retired(&self) -> Option<Retired> {
        self.latch.as_ref()?.retired
    }

    pub fn set_retired(&mut self, retired: Retired) {
        if let Some(latch) = &mut self.latch {
            latch.retired = Some(retired);
        }
    }

    /// `releaseContinuationLatch`.
    pub fn release(&mut self) {
        self.latch = None;
    }

    /// Takes note of a frame that is about to be held behind `held` others.
    pub fn hold(&mut self, frame: &Value, held: usize, is_monitor: bool) {
        if is_root_turn_frame(frame) {
            self.absorbed = false;
        }
        if is_monitor
            && is_turn_start(frame)
            && let Some(uuid) = frame["uuid"].as_str()
        {
            self.monitor_starts.insert(uuid.to_owned());
        }
        if is_notification(frame)
            && let Some(summary) = frame["summary"].as_str().filter(|text| !text.is_empty())
        {
            self.detail = Some(summary.to_owned());
        }
        if ends_turn(frame)
            && let Some(latch) = &mut self.latch
        {
            latch.end.get_or_insert(held);
        }
    }

    /// `isClaudeMonitorEventWake`: the first held wake is a Monitor event, and its result, once
    /// known, a task notification's.
    fn is_monitor_event(&self, held: &[Value]) -> bool {
        let Some(at) = held.iter().position(is_turn_start) else {
            return false;
        };
        held[at]["uuid"]
            .as_str()
            .is_some_and(|uuid| self.monitor_starts.contains(uuid))
            && held[at + 1..]
                .iter()
                .find(|frame| ends_turn(frame))
                .is_none_or(|result| result["origin"]["kind"] == "task-notification")
    }

    /// `holdsBufferedWake`.
    pub fn is_held_in(&self, frames: &[Value]) -> bool {
        opened_turn(frames)
            || frames.iter().any(|frame| {
                ends_turn(frame)
                    || (is_notification(frame)
                        && self.reports.iter().any(|(id, report, _)| {
                            frame["task_id"] == id.as_str() && report.kind == "subagent"
                        }))
            })
    }

    /// Takes the frames of the offered wake for its continuation. One that carries the Monitor
    /// tag starts no delegated follow-up, so a wake behind it is left for its own continuation.
    pub fn drain(&mut self, held: &mut VecDeque<Value>) -> Drained {
        let own_end = self
            .latch
            .take()
            .filter(|latch| latch.monitor_event)
            .and_then(|latch| latch.end)
            .filter(|end| self.is_held_in(&held.make_contiguous()[end + 1..]));
        let foreign = std::mem::take(&mut self.foreign);
        let is_cut_off = |frames: &[Value]| {
            frames
                .iter()
                .rposition(is_root_turn_frame)
                .is_some_and(|at| at < foreign)
        };
        let Some(end) = own_end else {
            self.detail = None;
            self.monitor_starts.clear();
            let frames: Vec<Value> = std::mem::take(held).into();
            return Drained {
                is_cut_off: is_cut_off(&frames),
                frames,
                absorbed: std::mem::take(&mut self.absorbed),
                leaves_later: false,
            };
        };
        let later = held.split_off(end + 1);
        let frames: Vec<Value> = std::mem::replace(held, later).into();
        self.foreign = foreign.saturating_sub(frames.len());
        Drained {
            is_cut_off: is_cut_off(&frames),
            absorbed: frames[end]["type"] != "result",
            frames,
            leaves_later: true,
        }
    }

    /// `retireOfferedWake`: no run will take the wake `token` was offered for, so what it would
    /// have shown goes. Starts of subagents that still run stay, because their later frames find
    /// their owner by them. The tasks whose notifications went, and whether a wake held behind
    /// this one may be offered now; `None` when another wake was offered meanwhile.
    pub fn retire(
        &mut self,
        token: u64,
        held: &mut VecDeque<Value>,
    ) -> Option<(HashSet<String>, bool)> {
        let latch = self.latch.as_ref().filter(|latch| latch.token == token)?;
        let end = latch.end;
        let later = held.split_off(end.map_or(held.len(), |end| end + 1));
        let retired: Vec<Value> = std::mem::replace(held, later).into();
        let tasks: HashSet<String> = retired
            .iter()
            .filter(|frame| is_notification(frame))
            .filter_map(|frame| frame["task_id"].as_str().map(str::to_owned))
            .collect();
        let opened = opened_turn(&retired);
        let settled: HashSet<String> = retired
            .iter()
            .flat_map(super::claude_subagents::settled_tool_uses)
            .collect();
        let has =
            |ids: &HashSet<String>, id: &Value| id.as_str().is_some_and(|id| ids.contains(id));
        let kept = retired.into_iter().filter(|frame| {
            frame["type"] == "system"
                && frame["subtype"] == "task_started"
                && !has(&tasks, &frame["task_id"])
                && !has(&settled, &frame["tool_use_id"])
        });
        for frame in kept.rev() {
            held.push_front(frame);
        }
        self.reframed(held, &tasks);
        if end.is_none() {
            self.set_retired(if opened {
                Retired::Opened
            } else {
                Retired::Unopened
            });
            return Some((tasks, false));
        }
        self.latch = None;
        self.absorbed = false;
        Some((tasks, true))
    }

    /// `dropSettledSubagents`: a retired wake's dropped tool results still settle the subagents
    /// it kept for later frames.
    pub fn drop_settled(&mut self, held: &mut VecDeque<Value>, settled: &HashSet<String>) {
        let is_settled = |id: &Value| id.as_str().is_some_and(|id| settled.contains(id));
        let tasks: HashSet<String> = held
            .iter()
            .filter(|frame| {
                frame["type"] == "system"
                    && frame["subtype"] == "task_started"
                    && is_settled(&frame["tool_use_id"])
            })
            .filter_map(|frame| frame["task_id"].as_str().map(str::to_owned))
            .collect();
        let before = held.len();
        held.retain(|frame| {
            !is_settled(&frame["parent_tool_use_id"])
                && !(frame["type"] == "system"
                    && frame["task_id"]
                        .as_str()
                        .is_some_and(|id| tasks.contains(id)))
        });
        if held.len() != before {
            self.reframed(held, &tasks);
        }
    }

    /// `replaceWakeBuffer`: what the held frames say changed with them.
    fn reframed(&mut self, held: &VecDeque<Value>, dropped: &HashSet<String>) {
        self.detail = held
            .iter()
            .rev()
            .filter(|frame| is_notification(frame))
            .find_map(|frame| frame["summary"].as_str().filter(|text| !text.is_empty()))
            .map(str::to_owned);
        self.reports.retain(|(id, ..)| !dropped.contains(id));
        self.foreign = self.foreign.min(held.len());
    }

    /// `clearWakeReports`.
    pub fn clear_reports(&mut self) {
        self.reports.clear();
    }

    /// `offerWakeContinuation`: the continuation run for the held wake, and the token to retire
    /// it by; `None` while one is asked for.
    pub fn offer(
        &mut self,
        held: &[Value],
        thread_id: &str,
        message_id: &str,
    ) -> Option<(Value, u64)> {
        if self.latch.is_some() {
            return None;
        }
        // A recorded report names finished work, which outranks Monitor progress.
        let monitor_event = self.reports.is_empty() && self.is_monitor_event(held);
        self.tokens += 1;
        self.latch = Some(Latch {
            token: self.tokens,
            end: held.iter().position(ends_turn),
            retired: None,
            monitor_event,
        });
        let reports: Vec<Report> = self
            .reports
            .drain(..)
            .map(|(_, report, _)| report)
            .collect();
        let monitor = monitor_event.then_some(Report {
            kind: "monitor",
            label: None,
            outcome: "updated",
            child_thread_id: None,
            exit_code: None,
        });
        let reports: Vec<Report> = reports.into_iter().chain(monitor).collect();
        let notification = background_work_notification(&reports).unwrap_or_else(|| {
            json!({"source": {"kind": "background_task"}, "outcome": "updated",
                "summary": "Background activity updated"})
        });
        let command = json!({
            "type": "message.dispatch",
            "commandId": format!("provider-continuation:{message_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "text": self.detail.as_deref().unwrap_or("Background task completed."),
            "notification": notification,
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "agent",
            "creationSource": "provider",
        });
        Some((command, self.tokens))
    }
}

/// `claudeTaskOutcome`.
pub fn task_outcome(status: Option<&str>) -> &'static str {
    match status {
        Some("completed") => "completed",
        Some("stopped") => "cancelled",
        _ => "failed",
    }
}
