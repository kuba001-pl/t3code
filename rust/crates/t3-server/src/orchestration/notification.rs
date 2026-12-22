//! `packages/provider-core/src/server/notification.ts`: the turn item a notice message shows as
//! (a finished delegated task's wake, a launch notice) instead of a user message.

use serde_json::{Map, Value, json};

use super::str_field;

const LABEL_MAX_LENGTH: usize = 80;

/// `reportLabel`: the first line, cut to 80 UTF-16 units with an ellipsis.
pub(super) fn report_label(label: Option<&str>) -> Option<String> {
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

/// `delegatedTaskReport`'s outcome.
fn task_outcome(task: Option<&Value>) -> &'static str {
    match task.and_then(|t| str_field(t, "status")) {
        Some("failed") => "failed",
        Some("cancelled" | "interrupted") => "cancelled",
        Some("completed") => "completed",
        _ => "unknown",
    }
}

/// `combinedOutcome`.
fn combined(outcomes: &[&str]) -> &'static str {
    if outcomes.contains(&"failed") {
        "failed"
    } else if outcomes.contains(&"cancelled") {
        "cancelled"
    } else if !outcomes.is_empty() && outcomes.iter().all(|o| *o == "completed") {
        "completed"
    } else if outcomes.contains(&"updated") {
        "updated"
    } else {
        "unknown"
    }
}

/// `delegatedCompletionNotification`.
fn delegated_notification(completion: &Value, tasks: &[Value]) -> Value {
    let task_ids: Vec<&Value> = completion["taskIds"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let reports: Vec<(Option<String>, &'static str, Option<&Value>)> = task_ids
        .iter()
        .map(|id| {
            let task = tasks.iter().find(|t| t["id"] == **id);
            let label = task.and_then(|t| {
                str_field(t, "title")
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .or_else(|| str_field(t, "prompt"))
            });
            let child = task.map(|t| &t["childThreadId"]).filter(|c| c.is_string());
            (report_label(label), task_outcome(task), child)
        })
        .collect();
    let delegated_by_run = tasks
        .iter()
        .filter(|t| t["origin"] == "app_owned" && t["runId"] == completion["parentRunId"])
        .count();
    let outcome = combined(&reports.iter().map(|r| r.1).collect::<Vec<_>>());
    let verb = match outcome {
        "failed" => "failed",
        "cancelled" => "stopped",
        _ => "finished",
    };
    if let [(label, _, child)] = reports.as_slice() {
        let mut source = json!({"kind": "delegated_task", "taskIds": task_ids});
        if let Some(child) = child {
            source["childThreadId"] = (*child).clone();
        }
        let named = label
            .as_ref()
            .map(|l| format!(" \"{l}\""))
            .unwrap_or_default();
        return json!({
            "source": source,
            "outcome": outcome,
            "summary": format!("Delegated task{named} {verb}"),
        });
    }
    let labels: Vec<&String> = reports.iter().filter_map(|r| r.0.as_ref()).collect();
    let count = if delegated_by_run > task_ids.len() {
        format!("{} of {delegated_by_run}", task_ids.len())
    } else {
        task_ids.len().to_string()
    };
    let listed = if labels.is_empty() {
        String::new()
    } else {
        format!(
            ": {}",
            labels
                .iter()
                .map(|l| l.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    json!({
        "source": {"kind": "delegated_task", "taskIds": task_ids},
        "outcome": outcome,
        "summary": format!("{count} delegated tasks {verb}{listed}"),
    })
}

const BASE_KEYS: [&str; 14] = [
    "id",
    "threadId",
    "runId",
    "nodeId",
    "providerThreadId",
    "providerTurnId",
    "nativeItemRef",
    "parentItemId",
    "ordinal",
    "status",
    "title",
    "startedAt",
    "completedAt",
    "updatedAt",
];
const USER_MESSAGE_KEYS: [&str; 9] = [
    "type",
    "messageId",
    "inputIntent",
    "text",
    "attachments",
    "createdBy",
    "creationSource",
    "scheduledTaskId",
    "modelSwitch",
];

/// `notificationTurnItem`: a notice's user message item becomes a `notification` item.
pub fn turn_item(item: Value, message: &Value, tasks: &[Value]) -> Value {
    if item["type"] != "user_message" {
        return item;
    }
    let notification = match message.get("delegatedCompletion").filter(|d| d.is_object()) {
        Some(completion) => delegated_notification(completion, tasks),
        None => match message.get("notification").filter(|n| n.is_object()) {
            Some(notification) => notification.clone(),
            None => return item,
        },
    };
    let Value::Object(mut fields) = item else {
        return item;
    };
    let mut out = Map::new();
    for key in BASE_KEYS {
        if let Some(value) = fields.remove(key) {
            out.insert(key.to_owned(), value);
        }
    }
    for key in USER_MESSAGE_KEYS {
        fields.remove(key);
    }
    out.append(&mut fields);
    out.insert("type".into(), json!("notification"));
    if let Value::Object(notification) = super::commands::reorder(
        notification,
        &["source", "sourceRunId", "outcome", "summary", "detail"],
    ) {
        out.extend(notification);
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_cut_at_eighty_units() {
        assert_eq!(report_label(Some("  a\nb")), Some("a".into()));
        assert_eq!(report_label(Some(" \n")), None);
        let long = "x".repeat(100);
        assert_eq!(
            report_label(Some(&long)).unwrap().encode_utf16().count(),
            80
        );
    }

    #[test]
    fn a_single_task_names_its_child() {
        let tasks = [
            json!({"id": "t1", "title": "Child one", "status": "completed",
            "childThreadId": "c1", "origin": "app_owned", "runId": "r1", "prompt": "p"}),
        ];
        let item = turn_item(
            json!({"id": "i", "type": "user_message", "messageId": "m", "text": "x",
                "attachments": [], "createdBy": "agent", "creationSource": "server"}),
            &json!({"delegatedCompletion": {"parentRunId": "r1", "generation": 1, "taskIds": ["t1"]}}),
            &tasks,
        );
        assert_eq!(
            item,
            json!({"id": "i", "type": "notification",
                "source": {"kind": "delegated_task", "taskIds": ["t1"], "childThreadId": "c1"},
                "outcome": "completed", "summary": "Delegated task \"Child one\" finished"})
        );
    }
}
