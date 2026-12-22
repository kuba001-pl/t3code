//! What makes Claude go on by itself: its `/goal`, Stop hooks that answer a finished reply, and the
//! wakeups and cron jobs it schedules. None of them reports a background task, so each is read
//! from the frames around it.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::claude_adapter::{ClaudeTurn, native_ref, root_text};
use crate::orchestration::sink::Event;
use crate::time::now_ms;

/// Claude fires a wakeup early by jitter and minute rounding, at most this much.
const EARLY_FIRE_MARGIN_MS: i64 = 120_000;

/// Task types Claude's own goal check waits for (`CLAUDE_GOAL_DEFERRING_TASK_TYPES`).
pub const GOAL_DEFERRING_TASK_TYPES: [&str; 4] = [
    "local_agent",
    "remote_agent",
    "in_process_teammate",
    "local_workflow",
];

/// The wakeup and cron jobs this Claude process holds; they end with it.
#[derive(Default)]
pub struct Schedule {
    calls: HashSet<String>,
    wakeup_at: Option<i64>,
    /// Claude started a turn by itself inside the margin, which may be the wakeup.
    possibly_early: bool,
    /// The last turn start may have been the wakeup's.
    pub started_turn: bool,
    /// Its last Stop hook listed cron or `/loop` jobs.
    pub crons: bool,
}

pub type SharedSchedule = Arc<Mutex<Schedule>>;

impl Schedule {
    /// `CLAUDE_SCHEDULED_WAKEUP_TASK`, one stable row per session.
    pub fn pending_task(&self) -> Option<Value> {
        self.wakeup_at.map(|_| {
            json!({"taskId": "claude-scheduled-wakeup", "kind": "background_task",
                "description": "Scheduled wakeup"})
        })
    }

    pub fn holds_process(&self) -> bool {
        self.wakeup_at.is_some() || self.crons
    }

    pub fn cancel_wakeup(&mut self) {
        self.wakeup_at = None;
    }

    /// `trackClaudeScheduledWakeup`.
    pub fn track(&mut self, message: &Value, idle: bool) {
        if message["type"] == "system" && message["subtype"] == "init" {
            let now = now_ms();
            self.started_turn = self
                .wakeup_at
                .is_some_and(|at| now >= at - EARLY_FIRE_MARGIN_MS);
            let Some(at) = self.wakeup_at else {
                return;
            };
            if now >= at {
                self.wakeup_at = None;
            } else if idle && now >= at - EARLY_FIRE_MARGIN_MS {
                self.possibly_early = true;
            }
            return;
        }
        if message["type"] == "result" {
            // A task notification starts a turn by itself too, and its result says so.
            if std::mem::take(&mut self.possibly_early)
                && message["origin"]["kind"] != "task-notification"
            {
                self.wakeup_at = None;
            }
            return;
        }
        let blocks = message["message"]["content"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        if message["type"] == "assistant" {
            for block in blocks {
                if block["type"] == "tool_use"
                    && block["name"] == "ScheduleWakeup"
                    && let Some(id) = block["id"].as_str()
                {
                    self.calls.insert(id.to_owned());
                }
            }
        }
        if message["type"] != "user" {
            return;
        }
        let returned = blocks
            .iter()
            .filter_map(|block| block["tool_use_id"].as_str())
            .filter(|id| self.calls.remove(*id))
            .count();
        if returned == 0 {
            return;
        }
        // `stop: true` reports 0. A failed call clears too: losing the hold early is recoverable,
        // a hold that outlives its wakeup is not.
        self.possibly_early = false;
        self.wakeup_at = (returned == 1)
            .then(|| message["tool_use_result"]["scheduledFor"].as_f64())
            .flatten()
            .filter(|at| *at > 0.0)
            .map(|at| at as i64);
    }
}

/// `claudeStopHookFeedback`: what a blocking Stop hook told Claude when it went on.
fn stop_hook_feedback(message: &Value) -> Option<String> {
    if message["type"] != "user"
        || !message["parent_tool_use_id"].is_null()
        || message["isSynthetic"] != true
    {
        return None;
    }
    root_text(&message["message"])
        .strip_prefix("Stop hook feedback:\n")
        .map(str::to_owned)
}

/// "Goal active: <objective> (3 turns)" or "(not yet evaluated)".
fn active_goal(text: &str) -> Option<(&str, i64)> {
    let rest = text.strip_prefix("Goal active: ")?;
    rest.match_indices(" (").find_map(|(at, _)| {
        let note = &rest[at + 2..];
        if at == 0 {
            return None;
        }
        if note.starts_with("not yet evaluated)") {
            return Some((&rest[..at], 0));
        }
        let (turns, tail) = note.split_once(" turn")?;
        (tail.starts_with(')') || tail.starts_with("s)"))
            .then(|| turns.parse().ok())
            .flatten()
            .map(|turns| (&rest[..at], turns))
    })
}

/// `nextClaudeGoal`: the goal after this frame, or `None` when the frame says nothing about it.
fn next_goal(current: &Value, message: &Value) -> Option<Value> {
    // Claude drops a goal on a context, sign-in or billing failure and reports it only here.
    if message["type"] == "system"
        && message["subtype"] == "informational"
        && message["content"]
            .as_str()
            .is_some_and(|text| text.starts_with("Goal cleared after an unrecoverable error ("))
    {
        return Some(Value::Null);
    }
    if message["type"] == "assistant" {
        if !message["parent_tool_use_id"].is_null() || message["message"]["model"] != "<synthetic>"
        {
            return None;
        }
        let text = root_text(&message["message"]);
        let text = text.trim();
        if let Some(objective) = text.strip_prefix("Goal set: ") {
            let objective = objective.trim();
            return (!objective.is_empty())
                .then(|| json!({"objective": objective, "status": "active", "checks": 0}));
        }
        if text.starts_with("Goal cleared: ") || text.starts_with("No goal set") {
            return Some(Value::Null);
        }
        let (objective, checks) = active_goal(text)?;
        let mut goal = if current["objective"] == objective {
            current.clone()
        } else {
            json!({"objective": objective})
        };
        goal["status"] = json!("active");
        goal["checks"] = json!(checks);
        return Some(goal);
    }
    let feedback = stop_hook_feedback(message)?;
    let check = feedback.strip_prefix(&format!("[{}]: ", current["objective"].as_str()?))?;
    let mut goal = current.clone();
    goal["status"] = json!("active");
    goal["checks"] = json!(current["checks"].as_i64().unwrap_or(0) + 1);
    goal["lastCheck"] = json!(check.trim());
    Some(goal)
}

impl ClaudeTurn {
    /// `trackClaudeGoal`, and the row for a Stop hook that is not the goal's own check.
    pub(crate) fn on_continuation_sign(&mut self, message: &Value) -> Vec<Event> {
        let current = self.provider_thread["goal"].clone();
        if current["status"] == "active"
            && message["type"] == "assistant"
            && message["parent_tool_use_id"].is_null()
            && message["message"]["model"] != "<synthetic>"
        {
            self.goal_checked = true;
        }
        let next = next_goal(&current, message);
        let mut events = Vec::new();
        if next.is_none()
            && let Some(feedback) = stop_hook_feedback(message)
        {
            events.extend(self.stop_hook_row(message, feedback.trim()));
        }
        if let Some(goal) = next.filter(|goal| *goal != current) {
            self.provider_thread["goal"] = goal;
            events.push(self.current_thread());
        }
        events
    }

    fn stop_hook_row(&mut self, message: &Value, feedback: &str) -> Vec<Event> {
        const TITLE: &str = "Stop hook asked Claude to continue";
        // Claude ended its native turn on this reply; the run goes on only for the hook.
        let mut events = self.answer_so_far();
        let (native_id, strength) = match message["uuid"].as_str() {
            Some(uuid) => (uuid.to_owned(), "strong"),
            None => (format!("stop-hook:{}", self.ctx.provider_turn_id()), "weak"),
        };
        events.push(self.item_event(self.turn_item(
            &native_id,
            native_ref(&native_id, strength),
            "completed",
            json!({"type": "notification", "title": TITLE, "source": {"kind": "system"},
                "outcome": "updated", "summary": TITLE, "detail": feedback}),
        )));
        events
    }

    /// The thread's goal once the turn ends: an active one Claude checked and let stand is met.
    pub(crate) fn settled_goal(&mut self, completed: bool, result: Option<&Value>) -> Value {
        let mut goal = self.provider_thread["goal"].clone();
        let reason = result.map_or(&Value::Null, |result| &result["terminal_reason"]);
        if goal["status"] == "active"
            && std::mem::take(&mut self.goal_checked)
            && completed
            && (reason.is_null() || *reason == "completed")
            && !self.subagents.defers_goal()
        {
            goal["status"] = json!("complete");
            if let Some(goal) = goal.as_object_mut() {
                goal.shift_remove("lastCheck");
            }
            self.provider_thread["goal"] = goal.clone();
        }
        goal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_goal_follows_claudes_own_words() {
        let said = |text: &str| {
            json!({"type": "assistant", "parent_tool_use_id": null, "message":
                {"model": "<synthetic>", "content": [{"type": "text", "text": text}]}})
        };
        let set = next_goal(&Value::Null, &said("Goal set: ship it")).unwrap();
        assert_eq!(set["objective"], "ship it");
        let feedback = json!({"type": "user", "parent_tool_use_id": null, "isSynthetic": true,
            "message": {"content": "Stop hook feedback:\n[ship it]: tests fail"}});
        let checked = next_goal(&set, &feedback).unwrap();
        assert_eq!(checked["checks"], 1);
        assert_eq!(checked["lastCheck"], "tests fail");
        let active = next_goal(&checked, &said("Goal active: ship it (4 turns)")).unwrap();
        assert_eq!(
            (&active["checks"], &active["lastCheck"]),
            (&json!(4), &json!("tests fail"))
        );
        assert_eq!(
            next_goal(&active, &said("Goal cleared: ship it")),
            Some(Value::Null)
        );
        assert_eq!(next_goal(&active, &said("Working on it")), None);
    }

    #[test]
    fn a_wakeup_is_held_until_it_fires_or_is_replaced() {
        let mut schedule = Schedule::default();
        let call = |id: &str| {
            json!({"type": "assistant", "message": {"content":
                [{"type": "tool_use", "id": id, "name": "ScheduleWakeup", "input": {}}]}})
        };
        let answer = |id: &str, at: i64| {
            json!({"type": "user", "message": {"content": [{"type": "tool_result",
                "tool_use_id": id}]}, "tool_use_result": {"scheduledFor": at}})
        };
        let start = json!({"type": "system", "subtype": "init"});
        schedule.track(&call("a"), false);
        schedule.track(&answer("a", now_ms() + 600_000), false);
        schedule.track(&start, true);
        assert!(schedule.pending_task().is_some());
        schedule.track(&call("b"), false);
        schedule.track(&answer("b", now_ms() + 60_000), false);
        schedule.track(&start, true);
        schedule.track(
            &json!({"type": "result", "origin": {"kind": "task-notification"}}),
            true,
        );
        assert!(schedule.pending_task().is_some());
        schedule.track(&start, true);
        schedule.track(&json!({"type": "result"}), true);
        assert!(schedule.pending_task().is_none());
    }
}
