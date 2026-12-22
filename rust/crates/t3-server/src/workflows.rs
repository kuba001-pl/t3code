//! The `workflows.*` RPCs (`ws.ts`) behind the Labs switch (`WorkflowRuntime.gate`).
//!
//! T3's own engine runs definitions, in a Node process of its own (`workflow_worker`), and these
//! RPCs go to it. This module decides when that process is needed and answers the two states that
//! need no engine itself: off, and on with nothing to run (`Workflows.disabled`). So Node never
//! starts on a server that uses no workflow.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use regex::Regex;
use serde_json::{Value, json};
use t3_protocol::rpc::Exit;

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workflow_worker::{Phase, RETRY, Worker};
use crate::workspace::wire::{die, fail, require, success};

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const FILES: &str = "filesystem:read";
const TERMINAL: &str = "terminal:operate";

const OFF: &str = "Workflows are off on this server. Turn them on in its Settings → Labs → Workflows, or without a desktop, set \"workflowsEnabled\": true in userdata/settings.json in its T3 home (~/.t3 by default).";
const NONE_DEFINED: &str =
    "This server defines no workflows yet. Add a file to the workflows folder of its T3 home.";
const NAMING: &str = "Name the file with letters, digits, dashes, underscores and dots, ending in .ts: for example release.ts.";
/// How long a change in the folder settles before it is looked at (`RELOAD_SETTLE`).
const SETTLE: Duration = Duration::from_millis(300);

fn definition_file(name: &str) -> bool {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| Regex::new(r"^[A-Za-z0-9_][\w.-]*\.(ts|mts|js|mjs)$").expect("pattern"))
        .is_match(name)
}

fn code_file(name: &str) -> bool {
    static PATTERN: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    PATTERN
        .get_or_init(|| Regex::new(r"^[^.].*\.(ts|mts|js|mjs)$").expect("pattern"))
        .is_match(name)
}

fn enabled(state: &SharedState) -> bool {
    state.host.settings.get().get("workflowsEnabled") == Some(&json!(true))
}

/// The definitions folder or single file: `T3CODE_WORKFLOWS`, else `workflows` in the T3 home.
struct Where {
    target: PathBuf,
    directory: PathBuf,
    single: bool,
}

fn location(state: &SharedState) -> Where {
    let target = std::env::var("T3CODE_WORKFLOWS")
        .ok()
        .map(|path| {
            std::env::current_dir()
                .map(|cwd| cwd.join(&path))
                .unwrap_or_else(|_| PathBuf::from(&path))
        })
        .unwrap_or_else(|| state.config.base_dir.join("workflows"));
    let single = target
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(definition_file);
    let directory = if single {
        target.parent().map(Path::to_path_buf).unwrap_or_default()
    } else {
        target.clone()
    };
    Where {
        target,
        directory,
        single,
    }
}

/// `make` creates the folder as workflows turn on.
pub async fn ensure_folder(state: &SharedState) {
    if enabled(state) {
        let _ = tokio::fs::create_dir_all(location(state).directory).await;
    }
}

/// Whether there is anything for the engine to do: a definition, or a run kept from before.
async fn needed(state: &SharedState) -> bool {
    if !enabled(state) {
        return false;
    }
    if entries(&location(state))
        .await
        .iter()
        .any(|name| definition_file(name))
    {
        return true;
    }
    state
        .read(|connection| {
            connection.query_row("SELECT EXISTS(SELECT 1 FROM workflow_runs)", [], |row| {
                row.get(0)
            })
        })
        .await
        .unwrap_or(true)
}

/// The engine, started when it is needed. Once up it stays up while workflows are on, as T3's
/// does, so removing the last definition does not take its history away.
async fn engine(state: &SharedState) -> Phase {
    let phase = state.workflows.watch().borrow().clone();
    let up = matches!(&phase, Phase::Running(worker) if worker.is_alive());
    let wanted = enabled(state) && (up || needed(state).await);
    state.workflows.settle(state, wanted).await
}

/// Starts and stops the engine as the switch turns and the folder fills, and brings it back when
/// it ends by itself.
pub fn start(state: &SharedState) {
    let state = state.clone();
    let mut changes = state.host.settings.subscribe();
    tokio::spawn(async move {
        loop {
            ensure_folder(&state).await;
            let phase = engine(&state).await;
            // Only an idle switched-on server needs to hear about the first definition file: a
            // running engine watches the folder itself.
            let mut folder = match (&phase, enabled(&state)) {
                (Phase::Idle, true) => watch_folder(&location(&state).directory),
                _ => None,
            };
            // A file may have arrived before the watch did.
            if folder.is_some() && needed(&state).await {
                continue;
            }
            tokio::select! {
                changed = changes.recv() => match changed {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Turned off, it is stopped instead: told too, it would answer its
                        // watchers a second time.
                        if enabled(&state) {
                            state.workflows.settings_changed(&state);
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                () = async {
                    match folder.as_mut() {
                        Some((_, events)) => { events.recv().await; }
                        None => std::future::pending().await,
                    }
                } => tokio::time::sleep(SETTLE).await,
                () = state.workflows.ended() => tokio::time::sleep(Duration::from_secs(1)).await,
                () = tokio::time::sleep(RETRY), if matches!(phase, Phase::Failed(..))
                    || (folder.is_none() && enabled(&state) && matches!(phase, Phase::Idle)) => {}
            }
        }
    });
}

/// A folder's changes; `true` when the folder itself was removed or moved away.
pub type FolderWatch = (
    notify::RecommendedWatcher,
    tokio::sync::mpsc::UnboundedReceiver<bool>,
);

pub fn watch_folder(directory: &Path) -> Option<FolderWatch> {
    use notify::Watcher;
    let (tx, events) = tokio::sync::mpsc::unbounded_channel();
    let folder = directory.to_owned();
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        if let Ok(event) = event
            && !event.kind.is_access()
        {
            let moved = event.kind.is_remove()
                || matches!(
                    event.kind,
                    notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                );
            let _ = tx.send(moved && event.paths.contains(&folder));
        }
    })
    .ok()?;
    watcher
        .watch(directory, notify::RecursiveMode::NonRecursive)
        .ok()?;
    Some((watcher, events))
}

async fn entries(place: &Where) -> Vec<String> {
    if tokio::fs::metadata(&place.directory).await.is_err() {
        return Vec::new();
    }
    if place.single {
        return match tokio::fs::metadata(&place.target).await {
            Ok(_) => place
                .target
                .file_name()
                .map(|name| vec![name.to_string_lossy().into_owned()])
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
    }
    let mut names = Vec::new();
    if let Ok(mut dir) = tokio::fs::read_dir(&place.directory).await {
        while let Ok(Some(entry)) = dir.next_entry().await {
            names.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    names.sort();
    names
}

fn told(problem: &Value) -> String {
    let message = problem["message"].as_str().unwrap_or_default();
    match problem["file"].as_str() {
        Some(file) => format!("{file}: {message}"),
        None => message.to_owned(),
    }
}

/// `WorkflowDefinitions.read` with no engine up. With `down`, the engine could not start, which is
/// then what is wrong with each file.
async fn read(state: &SharedState, down: Option<&str>) -> Value {
    let place = location(state);
    let listed = entries(&place).await;
    let mut files = Vec::new();
    let mut broken = Vec::new();
    for name in listed.iter().filter(|name| definition_file(name)) {
        let source = tokio::fs::read_to_string(place.directory.join(name))
            .await
            .unwrap_or_default();
        let problem = json!({
            "message": down.unwrap_or("The workflow engine has not loaded it yet."),
            "file": name,
        });
        broken.push(problem.clone());
        files.push(json!({"name": name, "source": source, "workflows": [], "problems": [problem]}));
    }
    let misnamed: Vec<Value> = listed
        .iter()
        .filter(|name| code_file(name) && !definition_file(name))
        .map(|name| json!({"message": format!("It is not loaded. {NAMING}"), "file": name}))
        .collect();
    let reported: Vec<String> = broken.iter().chain(&misnamed).map(told).collect();
    json!({
        "directory": place.directory.display().to_string(),
        "single": place.single,
        "files": files,
        "problems": misnamed,
        "revision": i32::from(!reported.is_empty()),
        "problem": if reported.is_empty() { Value::Null } else { json!(reported.join("\n")) },
    })
}

fn refusal(problems: Vec<Value>) -> Value {
    json!({"changed": false, "problems": problems})
}

fn off_definitions(state: &SharedState) -> Value {
    let place = location(state);
    json!({
        "directory": place.directory.display().to_string(),
        "single": place.single,
        "files": [],
        "problems": [{"message": OFF}],
        "revision": 0,
        "problem": null,
    })
}

/// Why `name` cannot be a file here (`refused`), if it cannot.
fn refused(place: &Where, name: &str) -> Option<Value> {
    let alone = || {
        json!({"message": format!(
            "This server reads its workflows from {} alone.",
            place.target.display()
        )})
    };
    let basename = place
        .target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    if place.single && Some(name) != basename.as_deref() {
        Some(alone())
    } else if definition_file(name) {
        None
    } else {
        Some(json!({"message": NAMING}))
    }
}

async fn save(state: &SharedState, payload: &Value) -> Value {
    if !enabled(state) {
        return refusal(vec![json!({"message": OFF})]);
    }
    let name = payload["name"].as_str().unwrap_or_default();
    if let Some(problem) = refused(&location(state), name) {
        return refusal(vec![problem]);
    }
    // Saving a definition is using one, and checking it takes the engine.
    match state.workflows.settle(state, true).await {
        Phase::Running(worker) => {
            match worker
                .call("workflows.saveDefinition", payload, json!({}))
                .await
            {
                Exit::Success { value } => value,
                Exit::Failure { .. } => refusal(vec![
                    json!({"message": "The workflow engine stopped before it saved the file.", "file": name}),
                ]),
            }
        }
        Phase::Failed(problem, _) => refusal(vec![json!({"message": problem, "file": name})]),
        Phase::Idle => refusal(vec![json!({"message": OFF})]),
    }
}

async fn remove(state: &SharedState, name: &str) -> Value {
    if !enabled(state) {
        return refusal(vec![json!({"message": OFF})]);
    }
    let place = location(state);
    let no = if place.single {
        Some(json!({"message": format!(
            "This server reads its workflows from {} alone.",
            place.target.display()
        )}))
    } else {
        refused(&place, name)
    };
    if let Some(problem) = no {
        return refusal(vec![problem]);
    }
    let path = place.directory.join(name);
    if let Err(error) = tokio::fs::remove_file(&path).await {
        return refusal(vec![json!({"message": format!(
            "Could not delete {name}: {}",
            platform_error_text(&error, "remove", &path)
        )})]);
    }
    json!({"changed": true, "problems": []})
}

/// The message of Effect's `PlatformError` for a failed `FileSystem` call.
fn platform_error_text(error: &std::io::Error, method: &str, path: &Path) -> String {
    let (tag, code) = match error.kind() {
        std::io::ErrorKind::NotFound => ("NotFound", "ENOENT"),
        std::io::ErrorKind::PermissionDenied => ("PermissionDenied", "EACCES"),
        std::io::ErrorKind::IsADirectory => ("BadResource", "EISDIR"),
        _ => ("Unknown", "EIO"),
    };
    // Node's `rm` looks the path up first, so a missing file fails in `lstat`.
    let syscall = if code == "ENOENT" { "lstat" } else { "rm" };
    let message = match code {
        "ENOENT" => "no such file or directory",
        "EACCES" => "permission denied",
        "EISDIR" => "is a directory",
        _ => "i/o error",
    };
    format!(
        "{tag}: FileSystem.{method} ({}): {code}: {message}, {syscall} '{}'",
        path.display(),
        path.display()
    )
}

fn request_error(message: &str) -> Reply {
    fail(json!({"_tag": "WorkflowRequestError", "message": message}))
}

/// `workflows.subscribe` and `workflows.counts`. A watcher outlives a turn of the switch and a
/// restart of the engine: each one hands it the next one's stream (`gate.followed`).
fn follow(state: &SharedState, tag: &'static str, payload: &Value) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let (state, payload) = (state.clone(), payload.clone());
    tokio::spawn(async move {
        let mut phases = state.workflows.watch();
        let mut settings = state.host.settings.subscribe();
        loop {
            let phase = engine(&state).await;
            phases.mark_unchanged();
            let on = enabled(&state);
            if let Phase::Running(worker) = &phase {
                let mut stream = worker.subscribe(tag, &payload);
                loop {
                    tokio::select! {
                        chunk = stream.chunks.recv() => match chunk {
                            Some(values) => {
                                if tx.send(values).await.is_err() {
                                    return;
                                }
                            }
                            None => break,
                        },
                        () = tx.closed() => return,
                    }
                }
                if worker.is_alive() {
                    continue;
                }
            } else {
                let frame = idle_frame(&state, tag, on, &phase).await;
                if tx.send(vec![frame]).await.is_err() {
                    return;
                }
            }
            // Until the engine comes, goes, or the switch turns.
            loop {
                tokio::select! {
                    changed = phases.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        break;
                    }
                    changed = settings.recv() => {
                        if matches!(changed, Err(tokio::sync::broadcast::error::RecvError::Closed)) {
                            return;
                        }
                        if enabled(&state) != on {
                            break;
                        }
                    }
                    () = tx.closed() => return,
                }
            }
        }
    });
    Reply::Feed(rx)
}

/// What a watcher sees while no engine is up.
async fn idle_frame(state: &SharedState, tag: &str, on: bool, phase: &Phase) -> Value {
    if tag == "workflows.counts" {
        return json!({"needsYou": 0, "active": 0, "total": 0});
    }
    let mut list = json!({"workflows": [], "runs": [], "questions": []});
    if on {
        ensure_folder(state).await;
        let definitions = read(state, down(phase)).await;
        list["definition"] =
            json!({"revision": definitions["revision"], "problem": definitions["problem"]});
    }
    list
}

fn down(phase: &Phase) -> Option<&str> {
    match phase {
        Phase::Failed(problem, _) => Some(problem),
        _ => None,
    }
}

/// A string field, with the decode defect the workflow schemas give (no `got`).
fn string_field(payload: &Value, key: &str, optional: bool) -> Result<(), Reply> {
    match payload.get(key) {
        Some(Value::String(_)) => Ok(()),
        None if optional => Ok(()),
        None => Err(die(format!("Missing key\n  at [\"{key}\"]"))),
        Some(_) if optional => Err(die(format!("Expected string | null\n  at [\"{key}\"]"))),
        Some(_) => Err(die(format!("Expected string\n  at [\"{key}\"]"))),
    }
}

pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = match tag {
        "workflows.subscribe" | "workflows.counts" | "workflows.get" | "workflows.about" => READ,
        "workflows.answer" | "workflows.resume" | "workflows.cancel" => OPERATE,
        "workflows.getDefinition" => FILES,
        "workflows.saveDefinition" | "workflows.deleteDefinition" => TERMINAL,
        _ => return None,
    };
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    let fields: &[&str] = match tag {
        "workflows.get" | "workflows.resume" => &["runId"],
        "workflows.about" => &["subject"],
        "workflows.answer" => &["runId", "name", "choice"],
        "workflows.cancel" => &["runId"],
        "workflows.saveDefinition" => &["name", "source"],
        "workflows.deleteDefinition" => &["name"],
        _ => &[],
    };
    for field in fields {
        if let Err(reply) = string_field(payload, field, false) {
            return Some(reply);
        }
    }
    if matches!(tag, "workflows.answer" | "workflows.cancel")
        && let Err(reply) = string_field(payload, "reason", true)
    {
        return Some(reply);
    }
    if tag == "workflows.subscribe"
        && payload
            .get("changes")
            .is_some_and(|changes| !changes.is_boolean())
    {
        return Some(die("Expected boolean\n  at [\"changes\"]"));
    }
    match tag {
        "workflows.subscribe" => return Some(follow(state, "workflows.subscribe", payload)),
        "workflows.counts" => return Some(follow(state, "workflows.counts", payload)),
        "workflows.saveDefinition" => return Some(success(save(state, payload).await)),
        _ => {}
    }
    let phase = engine(state).await;
    if let Phase::Running(worker) = &phase {
        return Some(ask(state, worker, session, tag, payload).await);
    }
    let on = enabled(state);
    let text = |key: &str| payload[key].as_str().unwrap_or_default().to_owned();
    Some(match tag {
        "workflows.getDefinition" => success(if on {
            ensure_folder(state).await;
            read(state, down(&phase)).await
        } else {
            off_definitions(state)
        }),
        "workflows.deleteDefinition" => success(remove(state, &text("name")).await),
        _ if !on => request_error(OFF),
        "workflows.get" => request_error(&format!("Workflow run {} was not found.", text("runId"))),
        "workflows.about" => success(json!({"runs": [], "questions": []})),
        _ => request_error(down(&phase).unwrap_or(NONE_DEFINED)),
    })
}

async fn ask(
    state: &SharedState,
    worker: &Arc<Worker>,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Reply {
    let more = if tag == "workflows.answer" {
        json!({"answeredBy": {
            "label": crate::workflow_host::client_label(state, &session.session_id).await,
            "sessionId": session.session_id,
        }})
    } else {
        json!({})
    };
    Reply::Exit(worker.call(tag, payload, more).await)
}

/// The `t3_workflow` tool: its handler runs in the engine's process, with this caller. `Err` is
/// the tool's own failure.
pub async fn tool(
    state: &SharedState,
    caller: &crate::mcp::Caller,
    arguments: &Value,
) -> Result<Value, Value> {
    let failure = |message: &str| crate::mcp::tools::failure("invalid_request", message);
    let action = arguments["action"].as_str().unwrap_or_default();
    // The engine checks this again; with none up, a refusal still comes before anything else.
    if !matches!(action, "list" | "read" | "questions" | "store") {
        let access = crate::mcp::tools::access::writing_caller(state, caller).await?;
        let what = "start or change workflow runs, or read hook paths";
        crate::mcp::tools::access::assert_not_linked(caller, &access, what)?;
        // `assertBroadestAccess`: full access, or an administrator's ceiling below it.
        let broadest = crate::host::managed_policy::runtime_mode_ceiling()
            .map_or("full-access", |(_, ceiling)| ceiling);
        let limits = &access.limits;
        if crate::mcp::tools::access::runtime_mode_above(broadest, &limits.runtime_mode)
            || limits.interaction_mode != "default"
        {
            return Err(crate::mcp::tools::failure(
                "capability_denied",
                &format!(
                    "Only a caller with {broadest}/default access can {what}, because that work picks its own modes. This caller is limited to {}/{}.",
                    limits.runtime_mode, limits.interaction_mode
                ),
            ));
        }
    }
    let worker = match engine(state).await {
        Phase::Running(worker) => worker,
        Phase::Failed(problem, _) => return Err(failure(&problem)),
        Phase::Idle if !enabled(state) => return Err(failure(OFF)),
        // `Workflows.disabled`: nothing is defined and nothing ran.
        Phase::Idle => {
            return match Some(action) {
                Some("hooks") => Ok(json!({"hooks": []})),
                Some("store") => Ok(json!({"entries": []})),
                Some("questions") => Ok(json!({"questions": []})),
                Some("list") if arguments["limit"].is_null() && arguments["before"].is_null() => {
                    Ok(json!({"runs": []}))
                }
                Some("list") => Ok(json!({"runs": [], "more": false})),
                Some("read") => Err(failure(&match arguments["runId"].as_str() {
                    Some(run) => format!("Workflow run {run} was not found."),
                    None => "This action needs `runId`.".into(),
                })),
                _ => Err(failure(NONE_DEFINED)),
            };
        }
    };
    let client = caller.client.as_ref().map(|client| {
        json!({
            "sessionId": client.session_id,
            "label": client.label,
            "access": client.access,
            "linked": client.linked,
        })
    });
    let mut scope = json!({
        "environmentId": state.environment_id,
        "capabilities": caller.capabilities,
        "issuedAt": crate::time::now_ms(),
        "requestNamespace": caller.request_namespace(),
        "workflows": true,
    });
    if let Some(client) = client {
        scope["client"] = client;
    }
    if let Some(thread) = &caller.thread {
        scope["thread"] = json!({
            "threadId": thread.thread_id,
            "providerSessionId": thread.provider_session_id,
            "providerInstanceId": thread.provider_instance_id,
        });
    }
    match worker
        .call(
            "mcp.t3_workflow",
            &json!({"scope": scope, "arguments": arguments}),
            json!({}),
        )
        .await
    {
        Exit::Success { value } if value["isFailure"] == true => Err(value["value"].clone()),
        Exit::Success { value } => Ok(value["value"].clone()),
        Exit::Failure { .. } => Err(failure("The workflow engine could not answer.")),
    }
}

/// `Workflows.deliver` for a request to a workflow's hook, as `{status, body, outcome}`.
pub async fn deliver_hook(state: &SharedState, request: &Value) -> Value {
    let not_found = json!({
        "status": 404, "body": {"error": "hook_not_found"}, "outcome": "not_found",
    });
    match engine(state).await {
        Phase::Running(worker) => match worker.call("hooks.deliver", request, json!({})).await {
            Exit::Success { value } => value,
            Exit::Failure { .. } => json!({
                "status": 500, "body": {"error": "internal_error"}, "outcome": "error",
            }),
        },
        Phase::Failed(..) => json!({
            "status": 500, "body": {"error": "internal_error"}, "outcome": "error",
        }),
        Phase::Idle => not_found,
    }
}
