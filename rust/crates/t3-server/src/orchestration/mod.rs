//! Orchestration v2: the projection tables the Node server writes, served in the exact wire
//! shapes of `packages/contracts/src/orchestrationV2.ts`, and the write path that keeps them
//! (commands → [`sink`] → effects on the [`worker`]).
//!
//! Stored `payload_json` is already the Effect-encoded form, so rows pass through as JSON values.
//! What the TS server adds on top (decoding defaults, DateTime re-encoding, derived shell fields,
//! wire-only omissions) is reproduced here explicitly.

pub mod attachments;
pub mod background_note;
pub mod branch_name;
pub mod checkpoints;
pub mod cohort;
pub mod commands;
pub mod composer_context;
pub mod created;
pub mod delegation;
pub mod delivery;
pub mod engine;
pub mod feedback_request;
pub mod find;
pub mod force_stop;
pub mod fork_dispatch;
pub mod goal_command;
pub mod groups;
pub mod guest_share;
pub mod handoff;
pub mod handoff_request;
pub mod handoff_turn;
pub mod idle_compaction;
pub mod ids;
pub mod imported_history;
pub mod legacy_import;
pub mod limit_recovery;
pub mod link_request;
pub mod live;
pub mod lost_runtime;
pub mod maintenance;
pub mod manual_resume;
pub mod mcp_apps;
pub mod mcp_tools;
pub mod mutations;
pub mod native_child_work;
pub mod notification;
pub mod opens;
pub mod output;
pub mod pr_watch;
pub mod provider_gate;
pub mod queue_hold;
pub mod queued_start;
pub mod recovery;
pub mod remote_task;
pub mod restart;
pub mod rollback;
pub mod runtime;
pub mod search;
pub mod secret_request;
pub(crate) mod settle_lookup;
pub mod settle_scripts;
pub mod settlement;
pub mod setup_script;
pub mod shell;
pub mod shell_changes;
pub mod shell_stream;
pub mod shell_trim;
pub mod shell_wire;
pub mod sink;
pub mod start_note;
pub mod steer;
pub mod stop_tasks;
pub mod stored_item;
pub mod switch;
pub mod task_questions;
pub mod text_deltas;
pub mod thread;
pub mod thread_http;
pub mod thread_move;
pub mod thread_stream;
pub mod title_prompt;
pub mod titles;
pub mod unread_steers;
pub mod wire;
pub mod wire_compact;
pub mod worker;
pub mod workflow_script;
pub mod workspace;

use serde_json::{Map, Value};

pub const PROJECTION_SCHEMA_VERSION: i64 = 2;

pub fn parse_payload(text: &str) -> rusqlite::Result<Value> {
    serde_json::from_str(text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
    })
}

/// JS `value ?? null`: a missing key or `null` both read as `null`.
pub fn or_null(object: &Value, key: &str) -> Value {
    object.get(key).cloned().unwrap_or(Value::Null)
}

pub fn str_field<'a>(object: &'a Value, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

/// Epoch millis of a `DateTimeUtc` field, for the comparisons the TS code makes on decoded dates.
pub fn date_ms(object: &Value, key: &str) -> Option<i64> {
    str_field(object, key).and_then(crate::time::parse_iso)
}

/// Re-encodes the listed `DateTimeUtc` keys the way Effect does (`toISOString`).
pub fn normalize_dates(object: &mut Map<String, Value>, keys: &[&str]) {
    for key in keys {
        if let Some(Value::String(text)) = object.get_mut(*key) {
            *text = crate::time::normalize_iso(text);
        }
    }
}

/// Inserts `default` for an absent key (`Schema.withDecodingDefault`).
pub fn default_key(object: &mut Map<String, Value>, key: &str, default: Value) {
    if !object.contains_key(key) {
        object.insert(key.to_owned(), default);
    }
}

/// `left.localeCompare(right)` for the ASCII ids it is used on. ICU collation differs from a byte
/// compare only for non-ASCII or mixed-case punctuation-heavy ids.
pub fn locale_compare(left: &str, right: &str) -> std::cmp::Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| right.cmp(left))
}
