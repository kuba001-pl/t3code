//! The note a provider turn starts with (`ProviderTurnStartService`'s `restartNote`): what the
//! agent cannot know about its earlier turns, told until a completed turn proves it was read.

use std::collections::HashSet;

use rusqlite::Connection;
use serde_json::Value;

use super::background_note::{
    MAX_LABEL_LENGTH, compact_label, label_with_id, latest_started_run, merge_work,
};
use super::delivery::ran_after;
use super::handoff_turn::{Records, payloads};
use super::restart::{MAX_NOTE_ENTRIES, background_work_note, continuation_note, lost_work};
use super::{date_ms, handoff, str_field};

const FAILURE_NOTE: &str = "Note: T3 Code stopped your previous turn because of a server error, not because of the user. A tool call reported as rejected or interrupted by the user in that turn was cut short by that error; no person asked you to stop.";

pub fn start_note(
    connection: &Connection,
    records: &Records,
    run: &Value,
) -> rusqlite::Result<String> {
    let Some(provider_thread_id) = str_field(run, "providerThreadId") else {
        return Ok(String::new());
    };
    let start = Start {
        connection,
        records,
        run,
        provider_thread_id,
    };
    let mut parts = Vec::new();
    if start.previous_turn_failed() && !start.is_command(run)? {
        parts.push(FAILURE_NOTE.to_owned());
    }
    let work = start.cancelled_work()?;
    if !work.is_empty() {
        parts.push(background_work_note(&work, false));
    }
    let tasks = start.stopped_tasks()?;
    if !tasks.is_empty() {
        parts.push(stopped_tasks_note(&tasks));
    }
    Ok(parts.join("\n\n"))
}

struct Start<'a> {
    connection: &'a Connection,
    records: &'a Records,
    run: &'a Value,
    provider_thread_id: &'a str,
}

impl Start<'_> {
    /// The run's prompt is a native slash command, which carries no note.
    fn is_command(&self, run: &Value) -> rusqlite::Result<bool> {
        let message = super::sink::read_payload(
            self.connection,
            "orchestration_v2_projection_messages",
            "message_id",
            str_field(run, "userMessageId").unwrap_or_default(),
        )?;
        Ok(message.is_some_and(|message| {
            handoff::is_slash_command(
                str_field(&message, "role").unwrap_or_default(),
                str_field(&message, "text").unwrap_or_default(),
            )
        }))
    }

    /// `previousTurnInterruptedOnFailure`.
    fn previous_turn_failed(&self) -> bool {
        let earlier: Vec<Value> = self
            .records
            .runs
            .iter()
            .filter(|run| run["id"] != self.run["id"])
            .cloned()
            .collect();
        let Some(previous) = latest_started_run(&earlier, self.provider_thread_id) else {
            return false;
        };
        previous["status"] == "failed"
            && !previous["activeAttemptId"].is_null()
            && self
                .records
                .provider_turns
                .iter()
                .filter(|turn| turn["runAttemptId"] == previous["activeAttemptId"])
                .max_by_key(|turn| turn["ordinal"].as_i64())
                .is_some_and(|turn| turn["status"] == "interrupted")
    }

    /// The runs a completed turn answered, optionally only turns of this provider thread.
    fn answered(&self, on_thread: bool) -> (HashSet<&str>, HashSet<&str>) {
        let attempts: HashSet<&str> = self
            .records
            .provider_turns
            .iter()
            .filter(|turn| {
                turn["status"] == "completed"
                    && (!on_thread || turn["providerThreadId"] == self.provider_thread_id)
            })
            .filter_map(|turn| str_field(turn, "runAttemptId"))
            .collect();
        let runs = self
            .records
            .attempts
            .iter()
            .filter(|attempt| str_field(attempt, "id").is_some_and(|id| attempts.contains(id)))
            .filter_map(|attempt| str_field(attempt, "runId"))
            .collect();
        (attempts, runs)
    }

    /// `pendingRestartCancelledBackgroundWork`.
    fn cancelled_work(&self) -> rusqlite::Result<Vec<Value>> {
        let on_thread = |run: &&Value| run["providerThreadId"] == self.provider_thread_id;
        let sources: Vec<&Value> = self
            .records
            .runs
            .iter()
            .filter(on_thread)
            .filter(|source| !lost_work(source).is_empty() && ran_after(self.run, source))
            .collect();
        if sources.is_empty()
            || self.run.get("restartContinuationOfRunId").is_some()
            || self.is_command(self.run)?
        {
            return Ok(Vec::new());
        }
        let (attempts, runs) = self.answered(true);
        // An earlier attempt of this run may have told it already.
        let told = self.records.attempts.iter().any(|attempt| {
            attempt["runId"] == self.run["id"]
                && attempt["id"] != self.run["activeAttemptId"]
                && str_field(attempt, "id").is_some_and(|id| attempts.contains(id))
        });
        if told {
            return Ok(Vec::new());
        }
        let mut prompted: Option<&Value> = None;
        for run in self.records.runs.iter().filter(on_thread) {
            let Some(attempt) = str_field(run, "activeAttemptId") else {
                continue;
            };
            let answered = attempts.contains(attempt)
                || str_field(run, "id").is_some_and(|id| runs.contains(id));
            if run["id"] != self.run["id"]
                && run["status"] != "rolled_back"
                && answered
                && prompted.is_none_or(|latest| ran_after(run, latest))
                && !self.is_command(run)?
                && self.told_its_work(run)
            {
                prompted = Some(run);
            }
        }
        Ok(sources
            .into_iter()
            .filter(|source| prompted.is_none_or(|prompted| !ran_after(prompted, source)))
            .fold(Vec::new(), |work, source| {
                merge_work(&work, &lost_work(source))
            }))
    }

    /// A restart continuation that resumed natively, with no note, told the agent nothing.
    fn told_its_work(&self, run: &Value) -> bool {
        let Some(source) = str_field(run, "restartContinuationOfRunId") else {
            return true;
        };
        self.records
            .runs
            .iter()
            .find(|run| str_field(run, "id") == Some(source))
            .is_some_and(|source| {
                let Records {
                    runs,
                    attempts,
                    provider_turns,
                    ..
                } = self.records;
                !continuation_note(source, runs, attempts, provider_turns)
                    .0
                    .is_empty()
            })
    }

    /// `pendingStoppedDelegatedTasks`.
    fn stopped_tasks(&self) -> rusqlite::Result<Vec<Value>> {
        let kept = || {
            self.records.runs.iter().filter(|run| {
                run["providerThreadId"] == self.provider_thread_id && run["status"] != "rolled_back"
            })
        };
        let stopped: HashSet<&str> = kept()
            .filter(|run| {
                let cohort = &run["delegatedCompletion"];
                cohort["disposition"] == "stopped" || cohort["reopenedAfterStop"] == true
            })
            .filter_map(|run| str_field(run, "id"))
            .collect();
        if stopped.is_empty() || self.is_command(self.run)? {
            return Ok(Vec::new());
        }
        let (_, answered) = self.answered(false);
        let mut told = i64::MIN;
        for run in kept() {
            if str_field(run, "id").is_some_and(|id| answered.contains(id))
                && !self.is_command(run)?
            {
                told = told.max(date_ms(run, "requestedAt").unwrap_or(i64::MIN));
            }
        }
        let tasks = payloads(
            self.connection,
            "SELECT payload_json FROM orchestration_v2_projection_subagents WHERE thread_id = ?1
             ORDER BY rowid",
            [str_field(self.run, "threadId").unwrap_or_default()],
        )?;
        Ok(tasks
            .into_iter()
            .filter(|task| {
                task["origin"] == "app_owned"
                    && str_field(task, "runId").is_some_and(|run| stopped.contains(run))
                    && task["status"] == "interrupted"
                    && task.get("cancelledRunId").is_none()
                    && task["completionDelivery"]["state"] == "disposed"
                    && date_ms(task, "completedAt").is_some_and(|ended| told <= ended)
            })
            .collect())
    }
}

/// `stoppedDelegatedTasksNote`.
fn stopped_tasks_note(tasks: &[Value]) -> String {
    let mut lines = vec!["Note: Stop on this thread also stopped these delegated tasks before they finished. They will not report back on their own, so check them with task_status and start again what you still need:".to_owned()];
    for task in tasks.iter().take(MAX_NOTE_ENTRIES) {
        let title = &task["title"];
        let name = if compact_label(title, MAX_LABEL_LENGTH).is_some() {
            title
        } else {
            &task["prompt"]
        };
        let id = str_field(task, "id").unwrap_or_default();
        let label = label_with_id(name, "delegated task", &format!(" (task {id})"));
        lines.push(format!("- {label}"));
    }
    if tasks.len() > MAX_NOTE_ENTRIES {
        lines.push(format!("- and {} more", tasks.len() - MAX_NOTE_ENTRIES));
    }
    lines.join("\n")
}

/// `abandonedProviderTurns`: turns still stored as running although their run ended without
/// completing, each with that run's id. The session is not reusable until they stop.
pub fn abandoned_turns(records: &Records, run: &Value) -> Vec<(Value, String)> {
    let ended: Vec<&Value> = records
        .runs
        .iter()
        .filter(|previous| {
            previous["ordinal"].as_i64() < run["ordinal"].as_i64()
                && previous["providerThreadId"] == run["providerThreadId"]
                && matches!(
                    str_field(previous, "status"),
                    Some("interrupted" | "failed" | "cancelled" | "rolled_back")
                )
        })
        .collect();
    let owner = |turn: &Value| {
        let attempt = &turn["runAttemptId"];
        let run = records
            .attempts
            .iter()
            .find(|known| known["id"] == *attempt)
            .map_or(&Value::Null, |known| &known["runId"]);
        ended
            .iter()
            .find(|ended| ended["activeAttemptId"] == *attempt || ended["id"] == *run)
            .and_then(|ended| str_field(ended, "id"))
            .map(str::to_owned)
    };
    records
        .provider_turns
        .iter()
        .filter(|turn| {
            turn["status"] == "running" && turn["providerThreadId"] == run["providerThreadId"]
        })
        .filter_map(|turn| Some((turn.clone(), owner(turn)?)))
        .collect()
}
