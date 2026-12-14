//! Diagnostics and resource telemetry RPCs: process diagnostics and signals, trace diagnostics,
//! resource history and the live telemetry stream (`apps/server/src/ws.ts`).

mod history;
mod model;
mod native;
mod service;
mod trace;

use std::sync::{Arc, OnceLock};

use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, require, success};

const DIAGNOSTICS_READ: &str = "diagnostics:read";
const ENVIRONMENT_MAINTAIN: &str = "environment:maintain";

static TELEMETRY: OnceLock<Arc<service::Telemetry>> = OnceLock::new();

/// Starts the resource monitor supervisor, like Node building its telemetry layer at boot.
pub fn start(state: &SharedState) -> Arc<service::Telemetry> {
    TELEMETRY
        .get_or_init(|| {
            service::Telemetry::start(
                state.config.cwd.clone(),
                state.config.mode == crate::config::Mode::Desktop,
            )
        })
        .clone()
}

pub(crate) fn iso(ms: i64) -> Value {
    json!(crate::time::format_iso(ms))
}

/// A JS number: integral values without a fraction, non-finite ones as `null`.
pub(crate) fn num(value: f64) -> Value {
    if value.is_finite() && value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// JS `String.prototype.trim`; `TrimmedNonEmptyString` fields are trimmed when encoded.
pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
}

pub(crate) fn some(value: impl Into<Value>) -> Value {
    json!({"_tag": "Some", "value": value.into()})
}

pub(crate) fn none() -> Value {
    json!({"_tag": "None"})
}

pub(crate) fn opt(value: Option<impl Into<Value>>) -> Value {
    value.map_or_else(none, some)
}

/// Decodes an integer field the way the contract schema does, with Effect's defect text.
fn int_field(payload: &Value, key: &str, min: i64, optional: bool) -> Result<Option<i64>, Reply> {
    let at = format!("\n  at [\"{key}\"]");
    let value = match payload.get(key) {
        None | Some(Value::Null) if optional => return Ok(None),
        None => return Err(die(format!("Missing key{at}"))),
        Some(value) => value,
    };
    let Some(number) = value.as_f64() else {
        return Err(die(format!("Expected number{at}")));
    };
    if number.fract() != 0.0 || number.abs() > 9_007_199_254_740_991.0 {
        return Err(die(format!("Expected an integer{at}")));
    }
    if number < min as f64 {
        return Err(die(format!(
            "Expected a value greater than or equal to {min}{at}"
        )));
    }
    Ok(Some(number as i64))
}

fn history_input(payload: &Value) -> Result<(i64, i64, Option<i64>), Reply> {
    let window = int_field(payload, "windowMs", 0, false)?.unwrap_or_default();
    let bucket = int_field(payload, "bucketMs", 0, false)?.unwrap_or_default();
    let since = int_field(payload, "sinceTimestamp", 0, true)?;
    Ok((window, bucket, since))
}

fn trace_file(state: &SharedState) -> (std::path::PathBuf, f64) {
    let path = std::env::var("T3CODE_TRACE_FILE")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| state.config.logs_dir().join("server.trace.ndjson"));
    let max_files = std::env::var("T3CODE_TRACE_MAX_FILES")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(10);
    (path, max_files as f64)
}

/// Handles the diagnostics and resource telemetry RPCs.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let telemetry = start(state);
    let scopes: &[&str] = match tag {
        "server.getProcessDiagnostics"
        | "server.getTraceDiagnostics"
        | "server.getProcessResourceHistory"
        | "server.getResourceTelemetryHistory"
        | "subscribeResourceTelemetry" => &[DIAGNOSTICS_READ],
        "server.signalProcess" => &[ENVIRONMENT_MAINTAIN],
        "server.retryResourceTelemetry" => &[ENVIRONMENT_MAINTAIN, DIAGNOSTICS_READ],
        _ => return None,
    };
    if let Some(denied) = require(session, scopes) {
        return Some(denied);
    }
    Some(match handle(state, &telemetry, tag, payload).await {
        Ok(reply) | Err(reply) => reply,
    })
}

async fn handle(
    state: &SharedState,
    telemetry: &Arc<service::Telemetry>,
    tag: &str,
    payload: &Value,
) -> Result<Reply, Reply> {
    Ok(match tag {
        "server.getProcessDiagnostics" => success(telemetry.process_diagnostics().await),
        "server.getTraceDiagnostics" => {
            let (path, max_files) = trace_file(state);
            let read_at = crate::time::now_ms();
            let result = tokio::task::spawn_blocking(move || {
                trace::read_trace_diagnostics(&path, max_files, read_at)
            })
            .await
            .map_err(|error| die(error.to_string()))?;
            success(result)
        }
        "server.getProcessResourceHistory" => {
            let (window, bucket, since) = history_input(payload)?;
            success(telemetry.legacy_history(window, bucket, since).await)
        }
        "server.getResourceTelemetryHistory" => {
            let (window, bucket, since) = history_input(payload)?;
            success(
                telemetry
                    .read_history(window, bucket, since)
                    .await
                    .to_json(),
            )
        }
        "server.retryResourceTelemetry" => success(telemetry.retry().await),
        "server.signalProcess" => {
            let pid = int_field(payload, "pid", 1, false)?.unwrap_or_default();
            let start_time_ms = int_field(payload, "startTimeMs", 0, false)?.unwrap_or_default();
            let signal = match payload.get("signal") {
                None => return Err(die("Missing key\n  at [\"signal\"]")),
                Some(Value::String(signal)) if signal == "SIGINT" || signal == "SIGKILL" => signal,
                Some(_) => return Err(die("Expected \"SIGINT\" | \"SIGKILL\"\n  at [\"signal\"]")),
            };
            success(telemetry.signal(pid, start_time_ms, signal).await)
        }
        "subscribeResourceTelemetry" => {
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            let telemetry = telemetry.clone();
            tokio::spawn(async move {
                let (latest, mut changes) = telemetry.subscribe().await;
                if tx.send(vec![latest.to_json()]).await.is_ok() {
                    loop {
                        tokio::select! {
                            change = changes.recv() => match change {
                                Ok(snapshot) => {
                                    if tx.send(vec![(*snapshot).clone()]).await.is_err() {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            },
                            () = tx.closed() => break,
                        }
                    }
                }
                telemetry.release().await;
            });
            Reply::Feed(rx)
        }
        _ => return Err(die(format!("Unknown request tag: {tag}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_render_like_js() {
        assert_eq!(num(3.0).to_string(), "3");
        assert_eq!(num(-0.0).to_string(), "0");
        assert_eq!(num(1.5).to_string(), "1.5");
        assert_eq!(num(f64::NAN), Value::Null);
    }

    #[test]
    fn decodes_integer_fields_with_schema_messages() {
        let defect = |reply: Reply| match reply {
            Reply::Exit(exit) => format!("{exit:?}"),
            _ => String::new(),
        };
        let payload = json!({"windowMs": 1.5, "bucketMs": -1, "pid": 0});
        assert!(
            defect(int_field(&payload, "windowMs", 0, false).unwrap_err())
                .contains("Expected an integer")
        );
        assert!(
            defect(int_field(&payload, "bucketMs", 0, false).unwrap_err())
                .contains("greater than or equal to 0")
        );
        assert!(
            defect(int_field(&payload, "pid", 1, false).unwrap_err())
                .contains("greater than or equal to 1")
        );
        assert!(
            defect(int_field(&payload, "missing", 0, false).unwrap_err()).contains("Missing key")
        );
        assert_eq!(
            int_field(&json!({"s": null}), "s", 0, true).ok(),
            Some(None)
        );
    }
}
