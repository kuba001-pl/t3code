//! `provider-core/server/notification.ts`: the notification a wake run's message carries for the
//! background work that finished while its thread was idle.

use serde_json::{Value, json};

/// `BackgroundWorkReport`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    /// `subagent`, `command`, `monitor` or `background_task`.
    pub kind: &'static str,
    pub label: Option<String>,
    /// `completed`, `failed`, `cancelled`, `updated` or `unknown`.
    pub outcome: &'static str,
    pub child_thread_id: Option<String>,
    pub exit_code: Option<i64>,
}

const LABEL_MAX_LENGTH: usize = 80;

/// `reportLabel`: the label's first line, cut to 80 UTF-16 units with an ellipsis.
pub fn report_label(label: Option<&str>) -> Option<String> {
    let first = label?.trim().split('\n').next()?.trim();
    if first.is_empty() {
        return None;
    }
    let units: Vec<u16> = first.encode_utf16().collect();
    if units.len() <= LABEL_MAX_LENGTH {
        return Some(first.to_owned());
    }
    let mut end = LABEL_MAX_LENGTH - 1;
    if (0xd800..=0xdbff).contains(&units[end - 1]) && (0xdc00..=0xdfff).contains(&units[end]) {
        end -= 1;
    }
    Some(format!("{}…", String::from_utf16_lossy(&units[..end])))
}

fn noun(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "subagent" => ("Subagent", "subagents"),
        "command" => ("Command", "commands"),
        "monitor" => ("Monitor", "monitors"),
        _ => ("Background task", "background tasks"),
    }
}

fn outcome_verb(kind: &str, outcome: &str) -> &'static str {
    match outcome {
        "failed" => "failed",
        "cancelled" => "was stopped",
        "updated" if kind == "monitor" => "reported new output",
        "updated" => "updated",
        _ => "finished",
    }
}

fn combined_outcome(reports: &[Report]) -> &'static str {
    let has = |outcome: &str| reports.iter().any(|report| report.outcome == outcome);
    if has("failed") {
        "failed"
    } else if has("cancelled") {
        "cancelled"
    } else if !reports.is_empty() && reports.iter().all(|report| report.outcome == "completed") {
        "completed"
    } else if has("updated") {
        "updated"
    } else {
        "unknown"
    }
}

fn exit_suffix(report: &Report) -> String {
    match (report.kind, report.exit_code) {
        ("command", Some(code)) => format!(" (exit {code})"),
        _ => String::new(),
    }
}

fn named_report(report: &Report, capitalize: bool, verb: Option<&str>) -> String {
    let noun = noun(report.kind).0;
    let noun = if capitalize {
        noun.to_owned()
    } else {
        noun.to_lowercase()
    };
    let named = match report_label(report.label.as_deref()) {
        Some(label) => format!("{noun} \"{label}\""),
        None => noun,
    };
    let verb = verb.map(|verb| format!(" {verb}")).unwrap_or_default();
    format!("{named}{verb}{}", exit_suffix(report))
}

const OUTCOME_GROUPS: [&str; 4] = ["failed", "cancelled", "updated", "completed"];

fn group_verb(group: &str, count: usize) -> &'static str {
    match group {
        "failed" => "failed",
        "cancelled" if count == 1 => "was stopped",
        "cancelled" => "were stopped",
        "updated" => "updated",
        _ => "finished",
    }
}

fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

fn reports_summary(reports: &[Report]) -> String {
    let first = &reports[0];
    if reports.len() == 1 {
        let noun = noun(first.kind).0;
        let label = report_label(first.label.as_deref())
            .map(|label| format!(" \"{label}\""))
            .unwrap_or_default();
        return format!(
            "{noun}{label} {}{}",
            outcome_verb(first.kind, first.outcome),
            exit_suffix(first)
        );
    }
    let groups: Vec<(&str, usize)> = OUTCOME_GROUPS
        .iter()
        .filter_map(|group| {
            let count = reports
                .iter()
                .filter(|report| {
                    let outcome = if report.outcome == "unknown" {
                        "completed"
                    } else {
                        report.outcome
                    };
                    outcome == *group
                })
                .count();
            (count > 0).then_some((*group, count))
        })
        .collect();
    if reports.len() > 3
        || reports
            .iter()
            .all(|report| report_label(report.label.as_deref()).is_none())
    {
        let same_kind = reports.iter().all(|report| report.kind == first.kind);
        let (single, plural) = noun(if same_kind {
            first.kind
        } else {
            "background_task"
        });
        let names: Vec<String> = groups
            .iter()
            .enumerate()
            .map(|(index, (group, count))| {
                let noun = if index > 0 {
                    String::new()
                } else if *count == 1 {
                    format!(" {}", single.to_lowercase())
                } else {
                    format!(" {plural}")
                };
                format!("{count}{noun} {}", group_verb(group, *count))
            })
            .collect();
        return join_names(&names);
    }
    if groups.len() > 1 {
        let names: Vec<String> = reports
            .iter()
            .enumerate()
            .map(|(index, report)| {
                named_report(
                    report,
                    index == 0,
                    Some(outcome_verb(report.kind, report.outcome)),
                )
            })
            .collect();
        return join_names(&names);
    }
    let names: Vec<String> = reports
        .iter()
        .enumerate()
        .map(|(index, report)| named_report(report, index == 0, None))
        .collect();
    format!(
        "{} {}",
        join_names(&names),
        group_verb(groups[0].0, reports.len())
    )
}

/// `reportsSource`, encoded as the wire schema stores it (a subagent is the legacy
/// `background_task` with `work: "subagent"`, a command `background_command`).
fn reports_source(reports: &[Report]) -> Value {
    let first = &reports[0];
    if reports.iter().any(|report| report.kind != first.kind) {
        return json!({"kind": "background_task"});
    }
    match first.kind {
        "subagent" => match first
            .child_thread_id
            .as_deref()
            .filter(|_| reports.len() == 1)
        {
            Some(child) => {
                json!({"kind": "background_task", "work": "subagent", "childThreadId": child})
            }
            None => json!({"kind": "background_task", "work": "subagent"}),
        },
        "command" => json!({"kind": "background_command"}),
        kind => json!({"kind": kind}),
    }
}

/// `backgroundWorkNotification`.
pub fn background_work_notification(reports: &[Report]) -> Option<Value> {
    let first = reports.first()?;
    let mut notification = json!({
        "source": reports_source(reports),
        "outcome": combined_outcome(reports),
        "summary": reports_summary(reports),
    });
    let command = (reports.len() == 1 && first.kind == "command")
        .then(|| first.label.as_deref().map(str::trim))
        .flatten()
        .filter(|command| !command.is_empty());
    if let Some(command) = command
        && report_label(Some(command)).as_deref() != Some(command)
    {
        notification["detail"] = json!(command);
    }
    Some(notification)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn subagent(label: &str, outcome: &'static str) -> Report {
        Report {
            kind: "subagent",
            label: Some(label.into()),
            outcome,
            child_thread_id: Some("thread:subagent:x".into()),
            exit_code: None,
        }
    }

    #[test]
    fn summaries_name_one_report_or_group_several() {
        let one = background_work_notification(&[subagent("Agent B", "cancelled")]).unwrap();
        assert_eq!(one["summary"], "Subagent \"Agent B\" was stopped");
        assert_eq!(
            one["source"],
            json!({"kind": "background_task", "work": "subagent", "childThreadId": "thread:subagent:x"})
        );
        let two =
            background_work_notification(&[subagent("A", "completed"), subagent("B", "completed")])
                .unwrap();
        assert_eq!(two["summary"], "Subagent \"A\" and subagent \"B\" finished");
        assert_eq!(
            two["source"],
            json!({"kind": "background_task", "work": "subagent"})
        );
        let mixed =
            background_work_notification(&[subagent("A", "failed"), subagent("B", "completed")])
                .unwrap();
        assert_eq!(
            mixed["summary"],
            "Subagent \"A\" failed and subagent \"B\" finished"
        );
        assert_eq!(mixed["outcome"], "failed");
    }
}
