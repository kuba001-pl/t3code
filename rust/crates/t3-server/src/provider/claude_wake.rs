//! Claude wakes: background subagents and tasks that finish after their root turn ended start
//! a turn of their own. The frames read while no turn runs are held (`wakeBuffers`); once they
//! show a wake began, the adapter asks for a continuation run (`offerWakeContinuation`), whose
//! turn sends no prompt and ingests the held frames instead.

use std::collections::HashSet;

use serde_json::{Value, json};

use super::notification::{Report, background_work_notification};

#[derive(Default)]
pub struct Wake {
    /// `wakeReportsByNativeThread`: task id, report and the user turn that recorded it, in
    /// first-recorded order.
    reports: Vec<(String, Report, u64)>,
    user_turns: u64,
    /// `backgroundedSubagentTaskIds`.
    pub backgrounded: HashSet<String>,
    /// `requestedContinuations`: a wake was offered and no run has drained it yet.
    pub offered: bool,
    /// The held wake's turn start is a Monitor's event: Claude reports none, so a turn that starts
    /// while a Monitor runs, which no wakeup explains, is the only sign.
    pub monitor_event: bool,
    /// The last held task notification's summary, the wake message's text.
    pub detail: Option<String>,
    /// A user turn's result also ended the held wake, so no result of its own is coming
    /// (`absorbedWakes`).
    pub absorbed: bool,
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
    pub fn mark_absorbed<'a>(&mut self, held: impl DoubleEndedIterator<Item = &'a Value>) {
        self.absorbed |= held
            .rev()
            .take_while(|frame| frame["type"] != "result")
            .any(super::claude_echo::is_root_turn_frame);
    }

    /// `clearWakeReports`.
    pub fn clear_reports(&mut self) {
        self.reports.clear();
    }

    /// The continuation run for the held wake (`ProviderContinuationService.dispatchContinuation`).
    pub fn continuation(&mut self, thread_id: &str, message_id: &str) -> Value {
        let reports: Vec<Report> = self
            .reports
            .drain(..)
            .map(|(_, report, _)| report)
            .collect();
        // A recorded report names finished work, which outranks Monitor progress.
        let monitor = std::mem::take(&mut self.monitor_event) && reports.is_empty();
        let monitor = monitor.then_some(Report {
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
        json!({
            "type": "message.dispatch",
            "commandId": format!("provider-continuation:{message_id}"),
            "threadId": thread_id,
            "messageId": message_id,
            "text": self.detail.take().unwrap_or_else(|| "Background task completed.".to_owned()),
            "notification": notification,
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "agent",
            "creationSource": "provider",
        })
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
