//! Which tab an agent session means, its time limits, and how it hears of failures
//! (`PreviewAutomationBroker.ts`). This server's browser is the only host.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};

use super::failure::{Failure, operation};
use super::text::{prefix, utf16_len};
use super::{Request, ServerBrowser};

const RESPONSE_GRACE: Duration = Duration::from_secs(1);
const DEFAULT_TIMEOUT_MS: u64 = 15_000;
/// The first open may install Chromium.
const OPEN_TIMEOUT_MS: u64 = 660_000;
const MAX_REASON_CHARS: usize = 500;

#[derive(Default)]
pub struct Broker {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    sequence: u64,
    current: HashMap<String, Current>,
}

/// The tab an agent session acts on when it names none.
#[derive(Default)]
struct Current {
    tab: Option<String>,
    /// The request that chose it; an older one that finishes later does not override it.
    chosen_by: Option<u64>,
}

pub struct Call {
    /// Sessions can be shared across threads, so this names the thread too.
    pub agent: String,
    pub thread: String,
    pub operation: &'static str,
    pub input: Value,
    pub tab: Option<String>,
    pub timeout_ms: Option<u64>,
    /// Background reads leave the agent's current tab alone.
    pub updates_current: bool,
}

pub struct Answer {
    pub result: Value,
    /// The tab the call was aimed at.
    pub target: Option<String>,
}

/// What a failure's text needs from the call.
struct Aim<'a> {
    operation: &'static str,
    tab: Option<&'a str>,
    timeout_ms: u64,
    selector: Option<(&'static str, u64)>,
}

impl Broker {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn remember(&self, agent: &str, sequence: u64, tab: Option<&str>, replacing: Option<&str>) {
        let mut state = self.state();
        let Some(current) = state.current.get_mut(agent) else {
            return;
        };
        if current.chosen_by.is_some_and(|chosen| chosen > sequence)
            || replacing.is_some_and(|tab| current.tab.as_deref() != Some(tab))
        {
            return;
        }
        current.tab = tab.map(str::to_owned);
        current.chosen_by = Some(sequence);
    }

    /// Runs a call; fails with the tagged error an agent is told.
    pub async fn invoke(&self, server: &Arc<ServerBrowser>, call: Call) -> Result<Answer, Value> {
        let timeout_ms = call.timeout_ms.unwrap_or(if call.operation == "open" {
            OPEN_TIMEOUT_MS
        } else {
            DEFAULT_TIMEOUT_MS
        });
        let (sequence, target) = {
            let mut state = self.state();
            let sequence = state.sequence;
            state.sequence += 1;
            let current = state.current.entry(call.agent.clone()).or_default();
            (sequence, call.tab.clone().or_else(|| current.tab.clone()))
        };
        let selector = ["locator", "selector"].into_iter().find_map(|kind| {
            let text = call.input[kind].as_str()?;
            Some((kind, utf16_len(text) as u64))
        });
        let timeout = Duration::from_millis(timeout_ms);
        let request = Request {
            operation: call.operation,
            thread: call.thread,
            agent: Some(call.agent.clone()),
            tab: target.clone(),
            explicit: call.tab.is_some(),
            input: call.input,
            timeout,
        };
        let server = server.clone();
        // Goes on past the time limit: a half-done action is not taken back.
        let running = tokio::spawn(async move { server.run(request).await });
        let limit = if call.updates_current {
            timeout + RESPONSE_GRACE
        } else {
            timeout
        };
        let mut aim = Aim {
            operation: call.operation,
            tab: target.as_deref(),
            timeout_ms,
            selector,
        };
        let result = match tokio::time::timeout(limit, running).await {
            Ok(Ok(Ok(result))) => result,
            Ok(Ok(Err(failure))) => {
                let lost = matches!(
                    &failure,
                    Failure::Operation {
                        tag: "PreviewAutomationTabNotFoundError",
                        ..
                    }
                );
                if lost && call.tab.is_none() {
                    // The agent named no tab, so neither name it nor keep aiming at it.
                    aim.tab = None;
                    if call.updates_current && target.is_some() {
                        self.remember(&call.agent, sequence, None, target.as_deref());
                    }
                }
                return Err(error(&aim, &failure));
            }
            Ok(Err(crash)) => {
                let failure = operation("PreviewAutomationExecutionError", crash.to_string());
                return Err(error(&aim, &failure));
            }
            Err(_) => {
                let failure = operation("PreviewAutomationTimeoutError", String::new());
                return Err(error(&aim, &failure));
            }
        };
        if call.updates_current {
            if call.operation == "close" {
                if target.is_some() {
                    self.remember(&call.agent, sequence, None, target.as_deref());
                }
            } else {
                match &result["tabId"] {
                    Value::String(tab) => self.remember(&call.agent, sequence, Some(tab), None),
                    Value::Null if result.get("tabId").is_some() => {
                        self.remember(&call.agent, sequence, None, None);
                    }
                    _ if call.tab.is_some() => {
                        self.remember(&call.agent, sequence, call.tab.as_deref(), None);
                    }
                    _ => {}
                }
            }
        }
        Ok(Answer { result, target })
    }
}

/// `classifyResponseError`, with the error's own text.
fn error(aim: &Aim, failure: &Failure) -> Value {
    let none = Value::Null;
    let (tag, said, detail) = match failure {
        Failure::Operation {
            tag,
            message,
            detail,
        } => (*tag, message.clone(), detail.as_ref().unwrap_or(&none)),
        other => ("PreviewAutomationExecutionError", other.message(), &none),
    };
    let Aim {
        operation,
        timeout_ms,
        ..
    } = aim;
    let mut tag = tag;
    let text = match tag {
        "PreviewAutomationRecordingTooLargeError" => {
            "The recording exceeds 50 MiB. Make a shorter recording.".into()
        }
        "PreviewAutomationTabNotFoundError" => match aim.tab {
            Some(tab) => format!(
                "Preview tab {tab} was not found for {operation}. Omit tabId to use the current tab, or call preview_open."
            ),
            None => format!(
                "No active preview tab was found for {operation}. Call preview_open first."
            ),
        },
        "PreviewAutomationTimeoutError" => {
            let limit = detail["timeoutMs"].as_u64().filter(|limit| *limit > 0);
            let limit = limit.map_or(*timeout_ms, |limit| limit.min(*timeout_ms));
            let stages: Vec<&str> = detail["pendingStages"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            let mut text = format!("Preview automation {operation} timed out after {limit}ms.");
            if !stages.is_empty() {
                text += &format!(" Waiting for: {}.", stages.join(", "));
            }
            if let Some(reason) = detail["reason"].as_str() {
                text += &format!(" {}", prefix(reason, MAX_REASON_CHARS));
            }
            text
        }
        "PreviewAutomationControlInterruptedError" => match detail.as_str() {
            Some("agentMismatch") => {
                "This browser tab belongs to another agent session or a human. Open your own tab."
            }
            Some("unclaimedTab") => {
                "This tab has no agent owner. Ask the user to close it in the browser panel."
            }
            Some("humanControl") => {
                "A human controls this browser tab. Wait until they release control."
            }
            Some("tabRequired") => {
                "Multiple browser tabs belong to this session. Pass a tabId from preview_open or from the tabs listed by preview_status."
            }
            Some("dialogPending") => {
                "A browser dialog is pending. Read preview_status and resolve it with preview_dialog."
            }
            Some("tabLimit") => {
                "Too many server browser tabs are open. Close one with t3_preview_close, or reuse a tabId from preview_status tabs."
            }
            Some("closed") => "This browser tab is closed. Call preview_open.",
            Some("interrupted") => {
                "Browser control changed. Take a fresh snapshot before trying again."
            }
            _ => "",
        }
        .to_owned(),
        "PreviewAutomationInvalidSelectorError" if detail["staleRef"] == true => {
            "This element ref is stale. Navigation, dialogs, and new snapshots replace refs; take a fresh snapshot and use its refs.".into()
        }
        "PreviewAutomationInvalidSelectorError" => match aim.selector {
            Some((kind, length)) => {
                let guidance = if kind == "locator" {
                    "Use aria-ref=<ref> from the latest snapshot or a Playwright role/text selector; put CSS in selector."
                } else {
                    "selector takes CSS; use locator for aria-ref=<ref>, role, or text targets."
                };
                format!(
                    "Preview automation {operation} received an invalid {kind} ({length} characters). {guidance}"
                )
            }
            None => format!("Preview automation {operation} received an invalid selector."),
        },
        "PreviewAutomationTargetNotEditableError" => {
            let kind = detail["selectorKind"]
                .as_str()
                .or(aim.selector.map(|(kind, _)| kind));
            let length = detail["selectorLength"]
                .as_u64()
                .or(aim.selector.map(|(_, length)| length));
            match (kind, length) {
                (Some("focused-element"), _) => format!(
                    "Preview automation {operation} requires an editable focused element."
                ),
                (Some(kind), Some(length)) => format!(
                    "Preview automation {operation} requires an editable {kind} ({length} characters)."
                ),
                _ => format!("Preview automation {operation} requires an editable target."),
            }
        }
        "PreviewAutomationResultTooLargeError" => match detail["maximumBytes"].as_u64() {
            Some(bytes) => format!(
                "Preview automation {operation} produced a result larger than {bytes} bytes."
            ),
            None => {
                format!("Preview automation {operation} produced a result that is too large.")
            }
        },
        _ => {
            tag = "PreviewAutomationExecutionError";
            format!(
                "Preview automation {operation} failed: {}",
                prefix(&said, MAX_REASON_CHARS)
            )
        }
    };
    let text = if text.is_empty() {
        format!("Preview automation {operation} was interrupted on client server-browser.")
    } else {
        text
    };
    json!({"_tag": tag, "message": text})
}
