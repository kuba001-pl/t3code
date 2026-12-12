//! Dev-only ACP agent that replays recorded transcripts with simulated streaming, so the real
//! ACP adapter, orchestration and UI run without a paid model. A port of
//! `apps/server/scripts/dev-replay-agent.ts`: each scenario is a "model", each prompt plays the
//! next recorded turn.
//!
//! Usage: `t3-dev-replay [<apps/server/scripts dir>]` (defaults to this checkout's).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

const FIXTURES: &str = "../src/orchestration-v2/testkit/fixtures";

/// `(id, name, file relative to the scripts dir)`; the first is the default.
const SCENARIOS: &[(&str, &str, &str)] = &[
    (
        "showcase",
        "Showcase",
        "./dev-replay/showcase_transcript.ndjson",
    ),
    ("todo-list", "Plan and reads", "todo_list"),
    (
        "approval",
        "Write approval",
        "tool_call_read_only_on_request",
    ),
    ("question", "Question", "acp_elicitation"),
    ("multi-turn", "Multi turn", "multi_turn"),
    (
        "command-output",
        "Command output",
        "./dev-replay/command_output_transcript.ndjson",
    ),
    (
        "bench-heavy",
        "Heavy turn",
        "./dev-replay/bench_heavy_transcript.ndjson",
    ),
    (
        "bench-stream",
        "Long stream",
        "./dev-replay/bench_stream_transcript.ndjson",
    ),
];

const REPLAYED_UPDATES: &[&str] = &[
    "agent_message_chunk",
    "agent_thought_chunk",
    "tool_call",
    "tool_call_update",
    "plan",
    "plan_update",
    "plan_removed",
    "session_info_update",
    "usage_update",
];

/// Only requests that ask the user; a replayed `terminal/create` would run a real command.
const REPLAYED_REQUESTS: &[&str] = &["session/request_permission", "elicitation/create"];

const CHUNK_DELAY_MS: u64 = 30;
const FRAME_DELAY_MS: u64 = 250;
const MAX_RECORDED_DELAY_MS: u64 = 2_000;
const WORDS_PER_CHUNK: usize = 3;

#[derive(Clone)]
struct Frame {
    frame: Value,
    after_ms: Option<u64>,
}

#[derive(Clone)]
struct Turn {
    frames: Vec<Frame>,
    stop_reason: String,
}

fn is_replayed(frame: &Value) -> bool {
    let kind = frame["kind"].as_str();
    let method = frame["method"].as_str().unwrap_or_default();
    if kind == Some("request") {
        return REPLAYED_REQUESTS.contains(&method);
    }
    if kind != Some("notification") || method != "session/update" {
        return false;
    }
    frame["params"]["update"]["sessionUpdate"]
        .as_str()
        .is_some_and(|update| REPLAYED_UPDATES.contains(&update))
}

/// Splits a recorded transcript into the turns that follow each `session/prompt`.
fn parse_turns(ndjson: &str) -> Vec<Turn> {
    let mut turns: Vec<Turn> = Vec::new();
    let mut open = false;
    for line in ndjson.lines().filter(|line| !line.trim().is_empty()) {
        let Ok(entry) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(frame) = entry.get("frame") else {
            continue;
        };
        let entry_type = entry["type"].as_str().unwrap_or_default();
        if entry_type == "expect_outbound"
            && frame["kind"] == "request"
            && frame["method"] == "session/prompt"
        {
            turns.push(Turn {
                frames: Vec::new(),
                stop_reason: "end_turn".into(),
            });
            open = true;
            continue;
        }
        // Frames after a prompt's response belong to background work, not to that turn.
        if entry_type != "emit_inbound" || !open {
            continue;
        }
        let Some(turn) = turns.last_mut() else {
            continue;
        };
        if frame["kind"] == "response" && frame["method"] == "session/prompt" {
            if let Some(reason) = frame["result"]["stopReason"].as_str() {
                turn.stop_reason = reason.to_owned();
            }
            open = false;
            continue;
        }
        if is_replayed(frame) {
            turn.frames.push(Frame {
                frame: frame.clone(),
                after_ms: entry.get("afterMs").and_then(Value::as_u64),
            });
        }
    }
    turns
}

/// `text.match(/\S+\s*|\s+/g)` grouped by three words.
fn stream_chunks(text: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(&first) = chars.peek() {
        let mut word = String::new();
        if first.is_whitespace() {
            while let Some(&c) = chars.peek().filter(|c| c.is_whitespace()) {
                word.push(c);
                chars.next();
            }
        } else {
            while let Some(&c) = chars.peek().filter(|c| !c.is_whitespace()) {
                word.push(c);
                chars.next();
            }
            while let Some(&c) = chars.peek().filter(|c| c.is_whitespace()) {
                word.push(c);
                chars.next();
            }
        }
        words.push(word);
    }
    let chunks: Vec<String> = words
        .chunks(WORDS_PER_CHUNK)
        .map(<[String]>::concat)
        .collect();
    if chunks.is_empty() {
        vec![text.to_owned()]
    } else {
        chunks
    }
}

/// Fills the live session, workspace and per-prompt tool ids, so repeated turns add rows.
fn materialize(value: &Value, session_id: &str, workspace: &str, turn_key: &str) -> Value {
    match value {
        Value::String(text) => Value::String(text.replace("<workspace>", workspace)),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| materialize(item, session_id, workspace, turn_key))
                .collect(),
        ),
        Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, entry)| {
                    let value = match key.as_str() {
                        "sessionId" => json!(session_id),
                        "toolCallId" => {
                            let original = entry
                                .as_str()
                                .map_or_else(|| entry.to_string(), str::to_owned);
                            json!(format!("{turn_key}-{original}"))
                        }
                        _ => materialize(entry, session_id, workspace, turn_key),
                    };
                    (key.clone(), value)
                })
                .collect::<Map<String, Value>>(),
        ),
        other => other.clone(),
    }
}

/// The tool call a permission answer rejected, if the user declined or cancelled.
fn rejected_tool_call(request: &Value, answer: &Value) -> Option<String> {
    if request["method"] != "session/request_permission" {
        return None;
    }
    let params = &request["params"];
    let outcome = &answer["outcome"];
    let chosen = params["options"].as_array().and_then(|options| {
        options
            .iter()
            .find(|option| option["optionId"] == outcome["optionId"])
    });
    let rejected = outcome["outcome"] != "selected"
        || chosen
            .and_then(|option| option["kind"].as_str())
            .is_some_and(|kind| kind.starts_with("reject"));
    if rejected {
        params["toolCall"]["toolCallId"].as_str().map(str::to_owned)
    } else {
        None
    }
}

struct Session {
    cwd: String,
    model: String,
    prompt_count: usize,
    cancel: Option<watch::Sender<bool>>,
}

#[derive(Clone)]
struct Agent {
    scripts: PathBuf,
    out: mpsc::UnboundedSender<String>,
    sessions: Arc<Mutex<HashMap<String, Session>>>,
    pending: Arc<Mutex<HashMap<String, oneshot::Sender<Value>>>>,
    next_request: Arc<Mutex<u64>>,
    turns: Arc<Mutex<HashMap<String, Vec<Turn>>>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Waits `ms` (capped) unless the turn is cancelled first; true when cancelled.
async fn sleep(ms: u64, cancel: &mut watch::Receiver<bool>) -> bool {
    if *cancel.borrow() {
        return true;
    }
    tokio::select! {
        () = tokio::time::sleep(Duration::from_millis(ms.min(MAX_RECORDED_DELAY_MS))) => *cancel.borrow(),
        _ = cancel.changed() => true,
    }
}

impl Agent {
    fn send(&self, mut message: Map<String, Value>) {
        let mut full = Map::new();
        full.insert("jsonrpc".into(), json!("2.0"));
        full.append(&mut message);
        let _ = self.out.send(Value::Object(full).to_string());
    }

    fn load_turns(&self, scenario: &str) -> Vec<Turn> {
        if let Some(turns) = lock(&self.turns).get(scenario) {
            return turns.clone();
        }
        let (_, _, file) = SCENARIOS
            .iter()
            .find(|(id, _, _)| *id == scenario)
            .unwrap_or(&SCENARIOS[0]);
        let path = if file.starts_with("./") {
            self.scripts.join(file)
        } else {
            self.scripts
                .join(FIXTURES)
                .join(file)
                .join("registry_transcript.ndjson")
        };
        let turns = parse_turns(&std::fs::read_to_string(path).unwrap_or_default());
        lock(&self.turns).insert(scenario.to_owned(), turns.clone());
        turns
    }

    /// Plays one turn; `Some("cancelled")` when an answer or a cancel stopped it.
    async fn play(
        &self,
        session_id: &str,
        turn: &Turn,
        cancel: &mut watch::Receiver<bool>,
    ) -> Option<&'static str> {
        let cwd = lock(&self.sessions)
            .get(session_id)
            .map(|s| s.cwd.clone())
            .unwrap_or_default();
        // Random, so a session loaded after a restart cannot reuse earlier tool rows.
        let turn_key = uuid::Uuid::new_v4().to_string();
        for recorded in &turn.frames {
            let frame = materialize(&recorded.frame, session_id, &cwd, &turn_key);
            if frame["kind"] == "request" {
                if sleep(recorded.after_ms.unwrap_or(FRAME_DELAY_MS), cancel).await {
                    return None;
                }
                let id = {
                    let mut next = lock(&self.next_request);
                    let id = *next;
                    *next += 1;
                    id
                };
                let (tx, rx) = oneshot::channel();
                lock(&self.pending).insert(id.to_string(), tx);
                let mut message = Map::new();
                message.insert("id".into(), json!(id));
                message.insert("method".into(), frame["method"].clone());
                message.insert("params".into(), frame["params"].clone());
                self.send(message);
                let answer = tokio::select! {
                    answer = rx => answer.unwrap_or(Value::Null),
                    _ = cancel.changed() => Value::Null,
                };
                lock(&self.pending).remove(&id.to_string());
                // The client answers "cancelled" when the user stops the turn mid-request.
                if *cancel.borrow() || answer["outcome"]["outcome"] == "cancelled" {
                    return Some("cancelled");
                }
                let Some(tool_call_id) = rejected_tool_call(&frame, &answer) else {
                    continue;
                };
                // The recording only has the approved path, so a rejection ends the turn here.
                let mut message = Map::new();
                message.insert("method".into(), json!("session/update"));
                message.insert(
                    "params".into(),
                    json!({"sessionId": session_id, "update": {
                        "sessionUpdate": "tool_call_update", "toolCallId": tool_call_id, "status": "failed"}}),
                );
                self.send(message);
                return None;
            }
            let params = &frame["params"];
            let update = &params["update"];
            let content = &update["content"];
            let text = matches!(
                update["sessionUpdate"].as_str(),
                Some("agent_message_chunk" | "agent_thought_chunk")
            ) && content["type"] == "text";
            let text = text.then(|| content["text"].as_str()).flatten();
            // Live recordings hold one frame per token, so text defaults to the chunk pace.
            let first_delay = recorded.after_ms.unwrap_or(if text.is_none() {
                FRAME_DELAY_MS
            } else {
                CHUNK_DELAY_MS
            });
            let chunks: Vec<Option<String>> = match text {
                None => vec![None],
                Some(text) => stream_chunks(text).into_iter().map(Some).collect(),
            };
            for (index, chunk) in chunks.into_iter().enumerate() {
                let delay = if index == 0 {
                    first_delay
                } else {
                    CHUNK_DELAY_MS
                };
                if sleep(delay, cancel).await {
                    return None;
                }
                let params = match chunk {
                    None => params.clone(),
                    Some(chunk) => {
                        let mut params = params.clone();
                        params["update"]["content"]["text"] = json!(chunk);
                        params
                    }
                };
                let mut message = Map::new();
                message.insert("method".into(), frame["method"].clone());
                message.insert("params".into(), params);
                self.send(message);
            }
        }
        None
    }

    async fn handle(&self, method: &str, params: &Value) -> Result<Value, (i64, String)> {
        match method {
            "initialize" => Ok(json!({
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": true,
                    "promptCapabilities": {"image": false, "audio": false, "embeddedContext": true}},
                "authMethods": [],
                "agentInfo": {"name": "t3-dev-replay", "version": "1"},
            })),
            "session/new" | "session/load" => {
                // T3 starts one agent process per thread, so ids must be unique across processes.
                let session_id = if method == "session/load" {
                    params["sessionId"]
                        .as_str()
                        .map_or_else(|| params["sessionId"].to_string(), str::to_owned)
                } else {
                    uuid::Uuid::new_v4().to_string()
                };
                let cwd = params["cwd"].as_str().map_or_else(
                    || {
                        std::env::current_dir()
                            .map(|dir| dir.display().to_string())
                            .unwrap_or_default()
                    },
                    str::to_owned,
                );
                lock(&self.sessions).insert(
                    session_id.clone(),
                    Session {
                        cwd,
                        model: SCENARIOS[0].0.into(),
                        prompt_count: 0,
                        cancel: None,
                    },
                );
                let models: Vec<Value> = SCENARIOS
                    .iter()
                    .map(|(id, name, _)| json!({"modelId": id, "name": name}))
                    .collect();
                let mut result = Map::new();
                if method == "session/new" {
                    result.insert("sessionId".into(), json!(session_id));
                }
                result.insert(
                    "models".into(),
                    json!({"currentModelId": SCENARIOS[0].0, "availableModels": models}),
                );
                Ok(Value::Object(result))
            }
            "session/set_model" => {
                let model = params["modelId"].as_str().unwrap_or_default();
                if !SCENARIOS.iter().any(|(id, _, _)| *id == model) {
                    return Err((-32602, format!("Unknown replay scenario {model}")));
                }
                let session_id = params["sessionId"].as_str().unwrap_or_default();
                if let Some(session) = lock(&self.sessions).get_mut(session_id)
                    && session.model != model
                {
                    session.model = model.to_owned();
                    session.prompt_count = 0;
                }
                Ok(json!({}))
            }
            "session/prompt" => {
                let session_id = params["sessionId"].as_str().unwrap_or_default().to_owned();
                let (model, count, mut cancel) = {
                    let mut sessions = lock(&self.sessions);
                    let Some(session) = sessions.get_mut(&session_id) else {
                        return Err((-32603, format!("Unknown session {session_id}")));
                    };
                    let (tx, rx) = watch::channel(false);
                    session.cancel = Some(tx);
                    let count = session.prompt_count;
                    session.prompt_count += 1;
                    (session.model.clone(), count, rx)
                };
                let turns = self.load_turns(&model);
                let turn = (!turns.is_empty()).then(|| turns[count % turns.len()].clone());
                let ended = match &turn {
                    Some(turn) => self.play(&session_id, turn, &mut cancel).await,
                    None => None,
                };
                if let Some(session) = lock(&self.sessions).get_mut(&session_id) {
                    session.cancel = None;
                }
                let stop_reason = if *cancel.borrow() || ended == Some("cancelled") {
                    "cancelled".to_owned()
                } else {
                    turn.map_or_else(|| "end_turn".to_owned(), |t| t.stop_reason)
                };
                Ok(json!({"stopReason": stop_reason}))
            }
            "session/close" => {
                let session_id = params["sessionId"].as_str().unwrap_or_default();
                if let Some(session) = lock(&self.sessions).remove(session_id)
                    && let Some(cancel) = session.cancel
                {
                    let _ = cancel.send(true);
                }
                Ok(json!({}))
            }
            "authenticate" | "session/set_mode" => Ok(json!({})),
            other => Err((-32601, format!("Method not found: {other}"))),
        }
    }

    fn cancel(&self, session_id: &str) {
        if let Some(cancel) = lock(&self.sessions)
            .get(session_id)
            .and_then(|s| s.cancel.as_ref())
        {
            let _ = cancel.send(true);
        }
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let scripts = std::env::args().nth(1).map_or_else(
        || {
            PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../apps/server/scripts"
            ))
        },
        PathBuf::from,
    );
    let (out, mut out_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(line) = out_rx.recv().await {
            if stdout
                .write_all(format!("{line}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
            let _ = stdout.flush().await;
        }
    });
    let agent = Agent {
        scripts,
        out,
        sessions: Arc::default(),
        pending: Arc::default(),
        next_request: Arc::new(Mutex::new(1)),
        turns: Arc::default(),
    };
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            eprintln!("dev replay agent ignored a line that is not JSON");
            continue;
        };
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            let id = message
                .get("id")
                .map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_owned))
                .unwrap_or_default();
            if let Some(waiter) = lock(&agent.pending).remove(&id) {
                let _ = waiter.send(message.get("result").cloned().unwrap_or(Value::Null));
            }
            continue;
        };
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        match message.get("id").filter(|id| !id.is_null()) {
            None => {
                if method == "session/cancel" {
                    agent.cancel(params["sessionId"].as_str().unwrap_or_default());
                }
            }
            Some(id) => {
                let (agent, id, method) = (agent.clone(), id.clone(), method.to_owned());
                tokio::spawn(async move {
                    let mut reply = Map::new();
                    reply.insert("id".into(), id);
                    match agent.handle(&method, &params).await {
                        Ok(result) => reply.insert("result".into(), result),
                        Err((code, message)) => {
                            reply.insert("error".into(), json!({"code": code, "message": message}))
                        }
                    };
                    agent.send(reply);
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_like_the_regex() {
        assert_eq!(
            stream_chunks("The project has a single  math\nmodule."),
            vec!["The project has ", "a single  math\n", "module."]
        );
        assert_eq!(stream_chunks(""), vec![""]);
        assert_eq!(stream_chunks("  lead"), vec!["  lead"]);
    }

    #[test]
    fn every_scenario_parses() {
        let agent_dir = PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../apps/server/scripts"
        ));
        for (id, _, file) in SCENARIOS {
            let path = if file.starts_with("./") {
                agent_dir.join(file)
            } else {
                agent_dir
                    .join(FIXTURES)
                    .join(file)
                    .join("registry_transcript.ndjson")
            };
            let turns = parse_turns(&std::fs::read_to_string(&path).unwrap());
            assert!(!turns.is_empty(), "{id} has no turns");
        }
    }
}
