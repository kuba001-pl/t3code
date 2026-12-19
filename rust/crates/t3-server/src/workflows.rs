//! The `workflows.*` RPCs (`ws.ts`) behind the Labs switch (`WorkflowRuntime.gate`).
//!
//! Node evaluates definition files as TypeScript modules and runs them on its workflow engine.
//! This server cannot evaluate them, so it serves the two states that need no engine: off, and on
//! with no definition that loads (`Workflows.disabled`). A definition file is listed with a
//! problem saying it does not run here.

use std::path::{Path, PathBuf};

use regex::Regex;
use serde_json::{Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, fail, require, success};

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const FILES: &str = "filesystem:read";
const TERMINAL: &str = "terminal:operate";

const OFF: &str = "Workflows are off on this server. Turn them on in its Settings → Labs → Workflows, or without a desktop, set \"workflowsEnabled\": true in userdata/settings.json in its T3 home (~/.t3 by default).";
const NONE_DEFINED: &str =
    "This server defines no workflows yet. Add a file to the workflows folder of its T3 home.";
const NAMING: &str = "Name the file with letters, digits, dashes, underscores and dots, ending in .ts: for example release.ts.";
const UNRUNNABLE: &str = "This server cannot run workflow definitions yet.";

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

/// Keeps the folder there whenever the switch turns on, as each turn runs `make` again.
pub fn start(state: &SharedState) {
    let state = state.clone();
    let mut changes = state.host.settings.subscribe();
    tokio::spawn(async move {
        ensure_folder(&state).await;
        loop {
            match changes.recv().await {
                Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    ensure_folder(&state).await;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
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

fn unrunnable(name: &str) -> Value {
    json!({"message": UNRUNNABLE, "file": name})
}

fn told(problem: &Value) -> String {
    let message = problem["message"].as_str().unwrap_or_default();
    match problem["file"].as_str() {
        Some(file) => format!("{file}: {message}"),
        None => message.to_owned(),
    }
}

/// `WorkflowDefinitions.read`, as `make` reports the folder it last loaded.
async fn read(state: &SharedState) -> Value {
    let place = location(state);
    let listed = entries(&place).await;
    let mut files = Vec::new();
    let mut broken = Vec::new();
    for name in listed.iter().filter(|name| definition_file(name)) {
        let source = tokio::fs::read_to_string(place.directory.join(name))
            .await
            .unwrap_or_default();
        let problem = unrunnable(name);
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

async fn save(state: &SharedState, name: &str) -> Value {
    if !enabled(state) {
        return refusal(vec![json!({"message": OFF})]);
    }
    let place = location(state);
    if let Some(problem) = refused(&place, name) {
        return refusal(vec![problem]);
    }
    // Node writes only a file whose draft loaded; none loads here.
    refusal(vec![unrunnable(name)])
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

/// `workflows.subscribe` and `workflows.counts`: the engine-less frame, sent again on each turn of
/// the switch, which hands a watcher the next service's stream.
type Frame = for<'a> fn(&'a SharedState, bool) -> BoxFuture<'a>;
type BoxFuture<'a> = std::pin::Pin<Box<dyn Future<Output = Value> + Send + 'a>>;

fn follow(state: &SharedState, frame: Frame) -> Reply {
    let (tx, rx) = tokio::sync::mpsc::channel(4);
    let state = state.clone();
    let mut changes = state.host.settings.subscribe();
    tokio::spawn(async move {
        let mut on = enabled(&state);
        loop {
            if tx.send(vec![frame(&state, on).await]).await.is_err() {
                return;
            }
            loop {
                match changes.recv().await {
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if enabled(&state) != on {
                            on = !on;
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        }
    });
    Reply::Feed(rx)
}

fn list_frame(state: &SharedState, on: bool) -> BoxFuture<'_> {
    Box::pin(async move {
        let mut list = json!({"workflows": [], "runs": [], "questions": []});
        if on {
            ensure_folder(state).await;
            let definitions = read(state).await;
            list["definition"] =
                json!({"revision": definitions["revision"], "problem": definitions["problem"]});
        }
        list
    })
}

fn counts_frame(_state: &SharedState, _on: bool) -> BoxFuture<'_> {
    Box::pin(async { json!({"needsYou": 0, "active": 0, "total": 0}) })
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
    let on = enabled(state);
    let text = |key: &str| payload[key].as_str().unwrap_or_default().to_owned();
    Some(match tag {
        "workflows.subscribe" => follow(state, list_frame),
        "workflows.counts" => follow(state, counts_frame),
        "workflows.getDefinition" => success(if on {
            ensure_folder(state).await;
            read(state).await
        } else {
            off_definitions(state)
        }),
        "workflows.saveDefinition" => success(save(state, &text("name")).await),
        "workflows.deleteDefinition" => success(remove(state, &text("name")).await),
        _ if !on => request_error(OFF),
        "workflows.get" => request_error(&format!("Workflow run {} was not found.", text("runId"))),
        "workflows.about" => success(json!({"runs": [], "questions": []})),
        _ => request_error(NONE_DEFINED),
    })
}
