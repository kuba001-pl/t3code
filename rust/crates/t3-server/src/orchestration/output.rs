//! A run asked for a structured result (`apps/server/src/orchestration-v2/runOutput.ts`): the
//! schema rides on the run and into its prompt, and `t3_submit_output` checks what the agent
//! hands back (`run.output.submit`).

use rusqlite::Connection;
use serde_json::{Map, Value, json};

use super::engine::{Plan, Refusal};
use super::mutations::{load_thread, runs};
use super::sink::Event;
use super::str_field;

/// `MAX_SCHEMA_CHARS`.
pub const MAX_SCHEMA_CHARS: usize = 32_000;

/// `isProviderCommand`: a command its provider runs itself, which takes no appended text.
pub fn is_provider_command(text: &str, attachments: usize) -> bool {
    let trimmed = text.trim().to_lowercase();
    attachments == 0
        && (matches!(trimmed.as_str(), "/compact" | "/logout")
            || trimmed == "/goal"
            || trimmed.starts_with("/goal "))
}

/// `outputRequestProblem`: why a message cannot be asked for a result under this schema.
pub fn request_problem(schema: &Value, text: &str, attachments: usize) -> Option<String> {
    if is_provider_command(text, attachments) {
        return Some("A command cannot be asked for a result. Ask for it in a message.".into());
    }
    if serde_json::to_string(schema).map_or(0, |s| s.encode_utf16().count()) > MAX_SCHEMA_CHARS {
        return Some(format!(
            "The output schema is larger than {MAX_SCHEMA_CHARS} characters."
        ));
    }
    None
}

/// `outputInstructions`: appended to the turn's prompt.
pub fn instructions(schema: &Value) -> String {
    [
        "A program reads the result of this turn, not a person.".to_owned(),
        "When the work is done, call the `t3_submit_output` tool once with `json` set to JSON text matching this JSON Schema:".to_owned(),
        schema.to_string(),
        "If you could not finish, still submit, with the fields that say so. A rejected submission names what did not fit: correct it and submit again.".to_owned(),
    ]
    .join("\n")
}

/// `Expected <type>` as Effect names a JSON Schema type.
fn expected(schema: &Value) -> String {
    if let Some(constant) = schema.get("const") {
        return format!("Expected {constant}");
    }
    if let Some(options) = schema["enum"].as_array() {
        return format!(
            "Expected {}",
            options
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join(" | ")
        );
    }
    let name = |t: &str| match t {
        "integer" => "an integer".to_owned(),
        "array" => "array".to_owned(),
        other => other.to_owned(),
    };
    match &schema["type"] {
        Value::String(t) => format!("Expected {}", name(t)),
        Value::Array(types) => format!(
            "Expected {}",
            types
                .iter()
                .filter_map(Value::as_str)
                .map(name)
                .collect::<Vec<_>>()
                .join(" | ")
        ),
        _ => "Expected a valid value".into(),
    }
}

fn type_matches(kind: &str, value: &Value) -> bool {
    match kind {
        "string" => value.is_string(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        _ => true,
    }
}

/// Effect's decode of a schema built from JSON Schema, with `errors: "all"` and excess
/// properties refused: each issue as `<message>\n  at <path>`.
fn validate(schema: &Value, value: &Value, path: &str, issues: &mut Vec<String>) {
    let push = |issues: &mut Vec<String>, message: String| {
        issues.push(if path.is_empty() {
            message
        } else {
            format!("{message}\n  at {path}")
        });
    };
    if schema == &Value::Bool(true) || schema.as_object().is_some_and(Map::is_empty) {
        return;
    }
    if let Some(constant) = schema.get("const")
        && constant != value
    {
        return push(issues, expected(schema));
    }
    if let Some(options) = schema["enum"].as_array()
        && !options.contains(value)
    {
        return push(issues, expected(schema));
    }
    if let Some(alternatives) = schema["anyOf"].as_array().or(schema["oneOf"].as_array()) {
        let fits = alternatives.iter().any(|alternative| {
            let mut nested = Vec::new();
            validate(alternative, value, path, &mut nested);
            nested.is_empty()
        });
        if !fits {
            push(
                issues,
                "Expected a value matching one of the alternatives".into(),
            );
        }
        return;
    }
    let types: Vec<&str> = match &schema["type"] {
        Value::String(t) => vec![t.as_str()],
        Value::Array(t) => t.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    if !types.is_empty() && !types.iter().any(|t| type_matches(t, value)) {
        return push(issues, expected(schema));
    }
    match value {
        Value::Object(object) => {
            let properties = schema["properties"].as_object();
            let required: Vec<&str> = schema["required"]
                .as_array()
                .map(|r| r.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if let Some(properties) = properties {
                for (key, property) in properties {
                    let at = format!("{path}[\"{key}\"]");
                    match object.get(key) {
                        None if required.contains(&key.as_str()) => {
                            issues.push(format!("Missing key\n  at {at}"));
                        }
                        None => {}
                        Some(item) => validate(property, item, &at, issues),
                    }
                }
            }
            let closed = schema["additionalProperties"] == false;
            for (key, item) in object {
                if properties.is_some_and(|p| p.contains_key(key)) {
                    continue;
                }
                let at = format!("{path}[\"{key}\"]");
                if closed {
                    issues.push(format!("Expected no excess property\n  at {at}"));
                } else if let Some(extra) =
                    schema.get("additionalProperties").filter(|a| a.is_object())
                {
                    validate(extra, item, &at, issues);
                }
            }
        }
        Value::Array(items) => {
            if let Some(item_schema) = schema.get("items").filter(|i| i.is_object()) {
                for (index, item) in items.iter().enumerate() {
                    validate(item_schema, item, &format!("{path}[{index}]"), issues);
                }
            }
        }
        _ => {}
    }
}

/// `checkOutput`: the parsed value, or the problem and what in it did not fit.
pub fn check(schema: &Value, json_text: &str) -> Result<Value, (String, Option<String>)> {
    let Ok(value) = serde_json::from_str::<Value>(json_text) else {
        return Err(("`json` is not valid JSON text.".into(), None));
    };
    let mut issues = Vec::new();
    validate(schema, &value, "", &mut issues);
    if issues.is_empty() {
        Ok(value)
    } else {
        Err((
            "The result does not match the schema.".into(),
            Some(issues.join("\n")),
        ))
    }
}

/// `rejectionText`: the problem, then what did not fit, cut to 2000 UTF-16 units.
pub fn rejection_text(problem: &str, cause: Option<&str>) -> String {
    match cause {
        None => problem.to_owned(),
        Some(cause) => {
            let units: Vec<u16> = cause.encode_utf16().collect();
            let mut end = units.len().min(2000);
            if end < units.len() && (0xd800..=0xdbff).contains(&units[end - 1]) {
                end -= 1;
            }
            format!("{problem}\n{}", String::from_utf16_lossy(&units[..end]))
        }
    }
}

/// The run a submission goes to (`submitRunOutput`): the active run asked for a result, else the
/// newest asked run that completed without one while a run is still active.
pub fn submission_run(connection: &Connection, thread_id: &str) -> Result<Option<Value>, Refusal> {
    let runs = runs(connection, thread_id)?;
    let active = runs
        .iter()
        .filter(|run| super::mutations::is_active_run(run))
        .max_by_key(|run| run["ordinal"].as_i64());
    let asked = runs
        .iter()
        .filter(|run| {
            run.get("outputSchema").is_some_and(|s| !s.is_null())
                && run["status"] != "queued"
                && !(run["status"] == "cancelled"
                    && run["startedAt"].is_null()
                    && run.get("restartContinuationOfRunId").is_none())
        })
        .max_by_key(|run| run["ordinal"].as_i64());
    let owed = asked.filter(|run| run["status"] == "completed" && run.get("output").is_none());
    let run = match active {
        Some(active) if active.get("outputSchema").is_some_and(|s| !s.is_null()) => Some(active),
        _ => owed,
    };
    Ok(match (active, run) {
        (Some(_), Some(run)) => Some(run.clone()),
        _ => None,
    })
}

/// `dispatchRunOutputSubmit`.
pub fn decide_submit(connection: &Connection, command: &Value, now: &str) -> Result<Plan, Refusal> {
    let thread_id = str_field(command, "threadId").unwrap_or_default();
    let run_id = str_field(command, "runId").unwrap_or_default();
    let thread = load_thread(connection, thread_id)?;
    if !thread["deletedAt"].is_null() {
        return Err(Refusal(format!("Thread {thread_id} is deleted.")));
    }
    if !thread["archivedAt"].is_null() {
        return Err(Refusal(format!("Thread {thread_id} is archived.")));
    }
    let run = runs(connection, thread_id)?
        .into_iter()
        .find(|run| run["id"] == run_id)
        .filter(|run| run.get("outputSchema").is_some_and(|s| !s.is_null()))
        .ok_or_else(|| Refusal(format!("Run {run_id} was not asked for a result.")))?;
    let owes = run["status"] == "completed" && run.get("output").is_none();
    if !super::mutations::is_active_run(&run) && !owes {
        return Err(Refusal(format!(
            "Run {run_id} is {} and takes no result.",
            str_field(&run, "status").unwrap_or_default()
        )));
    }
    Ok(Plan {
        events: vec![
            Event::new(
                thread_id,
                "run.output-submitted",
                now,
                json!({"runId": run_id, "output": {"value": command["value"], "submittedAt": now}}),
            )
            .run(Some(run_id))
            .node(str_field(&run, "rootNodeId"))
            .instance(str_field(&run, "providerInstanceId")),
        ],
        effects: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_like_effect() {
        let schema = json!({"type": "object", "properties": {"answer": {"type": "string"},
            "score": {"type": "number"}}, "required": ["answer"], "additionalProperties": false});
        assert!(check(&schema, r#"{"answer": "x"}"#).is_ok());
        assert_eq!(
            check(&schema, r#"{"answer": 5, "score": "high"}"#)
                .unwrap_err()
                .1
                .unwrap(),
            "Expected string\n  at [\"answer\"]\nExpected number\n  at [\"score\"]"
        );
        assert_eq!(
            check(&schema, "[1]").unwrap_err().1.unwrap(),
            "Expected object"
        );
        assert_eq!(
            check(&schema, r#"{"answer": "x", "extra": 1}"#)
                .unwrap_err()
                .1
                .unwrap(),
            "Expected no excess property\n  at [\"extra\"]"
        );
        assert_eq!(
            check(&schema, "nope").unwrap_err().0,
            "`json` is not valid JSON text."
        );
    }
}
