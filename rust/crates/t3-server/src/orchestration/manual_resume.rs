//! Resume after a stop or a usage limit (`manualContinuationOfRunId`): a run without a message of
//! its own. The provider continues its own turn; what it never received is sent instead.

use std::collections::{HashMap, HashSet};

use serde_json::{Value, json};
use t3_protocol::commands::MessageDispatch;

use super::handoff_turn::Records;
use super::str_field;

/// What a resume says once something has to be told with it, so the agent has a request to act on.
pub const RESUME_PROMPT: &str = "Continue where you left off.";

/// The command as `dispatchMessage` takes it: whatever text came with it, a resume has none and
/// shows a notice of its own.
pub fn without_text(command: &MessageDispatch) -> Option<MessageDispatch> {
    command
        .extra
        .get("manualContinuationOfRunId")
        .filter(|run| run.is_string())?;
    let mut resume = command.clone();
    resume.text = String::new();
    resume.extra.insert(
        "notification".into(),
        json!({"source": {"kind": "system"}, "outcome": "updated", "summary": "Resumed thread"}),
    );
    Some(resume)
}

/// Whether this start resumes the source run. A steer that restarted the run brought a message.
pub fn is_resume(run: &Value, attempt: &Value) -> bool {
    run["manualContinuationOfRunId"].is_string() && attempt["reason"] != "steering_restart"
}

/// `unsentManualContinuationSource`: the run whose message the provider never received.
pub fn unsent_source<'a>(records: &'a Records, run: &Value) -> Option<&'a Value> {
    let runs: HashMap<&str, &Value> = records
        .runs
        .iter()
        .filter_map(|run| Some((str_field(run, "id")?, run)))
        .collect();
    let accepted = records.accepted_attempt_ids();
    let latest = |run_id: &str, matches: &dyn Fn(&Value) -> bool| {
        records
            .attempts
            .iter()
            .filter(|attempt| attempt["runId"] == run_id && matches(attempt))
            .filter_map(|attempt| attempt["attemptOrdinal"].as_i64())
            .max()
            .unwrap_or(0)
    };
    let mut visited = HashSet::new();
    let mut next = str_field(run, "manualContinuationOfRunId");
    while let Some(source_id) = next.filter(|id| visited.insert(*id)) {
        let source = *runs.get(source_id)?;
        let delivered = latest(source_id, &|attempt| {
            str_field(attempt, "id").is_some_and(|id| accepted.contains(id))
        });
        // An accepted attempt delivered everything before it; only a later steering restart's
        // message is unsent.
        let restarted = latest(source_id, &|attempt| {
            attempt["reason"] == "steering_restart"
        });
        if restarted > delivered {
            return Some(source);
        }
        if delivered > 0 {
            return None;
        }
        next = str_field(source, "manualContinuationOfRunId");
        if next.is_none() {
            return Some(source);
        }
    }
    None
}
