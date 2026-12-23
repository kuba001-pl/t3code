//! `withCompactShellWire` (`orchestrationV2ShellWire.ts`): shell rows for clients that ask, without
//! the fields a client fills in itself, and with repeated strings sent once in `ids`.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use super::str_field;
use super::wire::utf16_len;

/// What a subscriber or request opted in to.
#[derive(Debug, Clone, Copy, Default)]
pub struct Compact {
    pub shell: bool,
    pub ids: bool,
}

impl Compact {
    pub fn of(payload: &Value) -> Self {
        Self {
            shell: payload["compactShell"] == true,
            ids: payload["compactIds"] == true,
        }
    }
}

const THREAD_NULLS: &[&str] = &[
    "branch",
    "worktreePath",
    "forkedFrom",
    "activeProviderThreadId",
    "latestRunId",
    "latestRunRequestedAt",
    "latestRunStartedAt",
    "latestRunCompletedAt",
    "activeRunId",
    "activityRunStartedAt",
    "activityRunStatus",
    "lastError",
    "lastErrorClass",
    "lastErrorCode",
    "usageLimitResetAt",
    "pendingRuntimeRequest",
    "latestVisibleMessage",
    "latestUserMessageAt",
    "latestUserAuthoredMessageAt",
    "goal",
    "archivedAt",
    "settledOverride",
    "settledAt",
    "unsettledAt",
    "snoozedUntil",
    "snoozedAt",
    "limitRecovery",
    "pinnedAt",
    "autoSettleDisabledAt",
    "pinOrderKey",
    "lastVisitedAt",
    "opens",
    "titleRegeneration",
    "lastTitleRegeneration",
    "deletedAt",
];

const THREAD_TEXTS: &[(&str, &str)] = &[
    ("createdBy", "user"),
    ("creationSource", "web"),
    ("runtimeMode", "full-access"),
    ("interactionMode", "default"),
    ("status", "idle"),
];

const THREAD_FALSE: &[&str] = &[
    "latestRunStopRequested",
    "latestRunBackgroundWake",
    "blockedOnThreadWait",
    "hasActionableProposedPlan",
];

const THREAD_ZERO: &[&str] = &["pendingGuestMessageCount", "itemCount"];
const THREAD_EMPTY: &[&str] = &["pendingBackgroundTasks", "providerInstanceHistory"];

const THREAD_IDS: &[&str] = &[
    "id",
    "projectId",
    "providerInstanceId",
    "branch",
    "worktreePath",
    "activeProviderThreadId",
    "latestRunId",
    "activeRunId",
];
const PROJECT_IDS: &[&str] = &["id", "workspaceRoot"];

fn is_empty_array(value: &Value) -> bool {
    value.as_array().is_some_and(Vec::is_empty)
}

/// `compactThreadShell`.
fn compact_thread(row: &Value) -> Value {
    let Some(object) = row.as_object() else {
        return row.clone();
    };
    let instance = str_field(&row["modelSelection"], "instanceId");
    let items = row["itemCount"].as_i64().unwrap_or(0);
    let touched = str_field(row, "settledAt").or_else(|| str_field(row, "createdAt"));
    let is_default = |key: &str, value: &Value| match value {
        Value::Null => THREAD_NULLS.contains(&key),
        Value::Bool(false) => THREAD_FALSE.contains(&key),
        Value::Number(number) => {
            (number.as_i64() == Some(0) && THREAD_ZERO.contains(&key))
                || (key == "visibleItemCount" && number.as_i64() == Some(items))
        }
        Value::String(text) => match key {
            "providerInstanceId" => instance == Some(text),
            "updatedAt" => touched == Some(text),
            _ => THREAD_TEXTS.contains(&(key, text.as_str())),
        },
        Value::Array(values) => values.is_empty() && THREAD_EMPTY.contains(&key),
        _ => false,
    };
    let mut out = Map::new();
    for (key, value) in object {
        if is_default(key, value) {
            continue;
        }
        let Some(lineage) = value.as_object().filter(|_| key == "lineage") else {
            out.insert(key.clone(), value.clone());
            continue;
        };
        let lineage: Map<String, Value> = lineage
            .iter()
            .filter(|(field, value)| match field.as_str() {
                "parentThreadId" | "relationshipToParent" => !value.is_null(),
                "rootThreadId" => **value != row["id"],
                _ => true,
            })
            .map(|(field, value)| (field.clone(), value.clone()))
            .collect();
        if !lineage.is_empty() {
            out.insert(key.clone(), Value::Object(lineage));
        }
    }
    Value::Object(out)
}

/// `compactProjectShell`.
fn compact_project(row: &Value) -> Value {
    let Some(object) = row.as_object() else {
        return row.clone();
    };
    let created = str_field(row, "createdAt");
    object
        .iter()
        .filter(|(key, value)| match key.as_str() {
            "defaultModelSelection" => !value.is_null(),
            "scripts" => !is_empty_array(value),
            "updatedAt" => created.is_none() || value.as_str() != created,
            _ => true,
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<Map<_, _>>()
        .into()
}

fn rows_mut<'a>(container: &'a mut Value, key: &str) -> impl Iterator<Item = &'a mut Value> {
    container
        .get_mut(key)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
}

/// `compactSnapshotContainer`.
fn compact_container(container: &mut Value, omit_empty: &[&str]) {
    for project in rows_mut(container, "projects") {
        *project = compact_project(project);
    }
    for key in ["threads", "archivedThreads"] {
        for thread in rows_mut(container, key) {
            *thread = compact_thread(thread);
        }
    }
    if let Some(object) = container.as_object_mut() {
        object.retain(|key, value| !(omit_empty.contains(&key.as_str()) && is_empty_array(value)));
    }
}

/// Calls `visit` on every string `ids` can hold, in the order `internSnapshotStrings` refers to
/// them, which is what numbers them.
fn each_internable(container: &mut Value, visit: &mut dyn FnMut(&mut Value)) {
    fn fields(row: &mut Value, keys: &[&str], visit: &mut dyn FnMut(&mut Value)) {
        for key in keys {
            if let Some(value) = row.get_mut(*key) {
                visit(value);
            }
        }
    }
    let selection = |row: &mut Value, key: &str, visit: &mut dyn FnMut(&mut Value)| {
        if let Some(selection) = row.get_mut(key) {
            fields(selection, &["instanceId", "model"], visit);
        }
    };
    for project in rows_mut(container, "projects") {
        fields(project, PROJECT_IDS, visit);
        selection(project, "defaultModelSelection", visit);
    }
    for key in ["threads", "archivedThreads"] {
        for thread in rows_mut(container, key) {
            fields(thread, THREAD_IDS, visit);
            selection(thread, "modelSelection", visit);
            if let Some(lineage) = thread.get_mut("lineage") {
                fields(lineage, &["parentThreadId", "rootThreadId"], visit);
            }
            rows_mut(thread, "providerInstanceHistory").for_each(&mut *visit);
        }
    }
    if let Some(older) = container.get_mut("olderSettled") {
        for count in rows_mut(older, "counts") {
            fields(count, &["projectId"], visit);
        }
    }
    for count in rows_mut(container, "counts") {
        fields(count, &["projectId"], visit);
    }
}

/// `internSnapshotStrings`: the strings that repeat, each replaced by its index in the result.
fn intern(container: &mut Value) -> Vec<String> {
    let mut counts: HashMap<String, usize> = HashMap::new();
    each_internable(container, &mut |value| {
        if let Some(text) = value.as_str().filter(|text| utf16_len(text) >= 2) {
            match counts.get_mut(text) {
                Some(count) => *count += 1,
                None => {
                    counts.insert(text.to_owned(), 1);
                }
            }
        }
    });
    let mut ids: Vec<String> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    each_internable(container, &mut |value| {
        let Some(text) = value.as_str() else { return };
        if counts.get(text).is_none_or(|count| *count < 2) {
            return;
        }
        let position = match index.get(text) {
            Some(position) => *position,
            None => {
                ids.push(text.to_owned());
                index.insert(text.to_owned(), ids.len() - 1);
                ids.len() - 1
            }
        };
        *value = json!(position);
    });
    ids
}

/// A response that is itself a snapshot: the shell over HTTP, archived threads, a thread family,
/// older settled threads. `omit_empty` are the arrays that schema lets a client fill in.
pub fn encode_container(mut container: Value, compact: Compact, omit_empty: &[&str]) -> Value {
    if compact.shell {
        compact_container(&mut container, omit_empty);
        container["compactShell"] = json!(true);
    }
    if compact.ids {
        let ids = intern(&mut container);
        if !ids.is_empty() {
            container["ids"] = json!(ids);
        }
    }
    container
}

/// An item of the shell stream. Only snapshots intern; one row repeats too little.
pub fn encode_item(mut item: Value, compact: Compact) -> Value {
    match str_field(&item, "kind") {
        Some("snapshot") => {
            let mut snapshot = item["snapshot"].take();
            if compact.shell {
                compact_container(&mut snapshot, &["projects", "threads", "archivedThreads"]);
                item["compactShell"] = json!(true);
            }
            if compact.ids {
                let ids = intern(&mut snapshot);
                if !ids.is_empty() {
                    item["ids"] = json!(ids);
                }
            }
            item["snapshot"] = snapshot;
        }
        Some("thread.updated") if compact.shell => {
            item["thread"] = compact_thread(&item["thread"]);
            item["compactShell"] = json!(true);
        }
        Some("project.updated") if compact.shell => {
            item["project"] = compact_project(&item["project"]);
            item["compactShell"] = json!(true);
        }
        _ => {}
    }
    item
}
