//! `ThreadHandoff`: moves a thread to a linked environment with its conversation and git work.
//! One copy stays live: this one takes no turns while moving and only reads once moved; a failed
//! move releases it. An agent can only ask, with a card in its thread: the user accepts it and
//! picks the machine.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use futures_util::StreamExt as _;
use rusqlite::Connection;
use serde_json::{Map, Value, json};
use tokio::sync::broadcast::error::RecvError;

pub mod apply;
pub mod git;
pub mod import;
pub mod pack;
mod reports;
mod submodules;

use super::forward;
use crate::SharedState;
use crate::mcp::tools::access;
use crate::mcp::{Caller, Flags, ThreadCaller};
use crate::mcp_oauth::utf16_prefix;
use crate::orchestration::engine::Published;
use crate::orchestration::sink::read_payload;
use crate::orchestration::{handoff_request, mutations, str_field};
use crate::time;

const DEFAULT_CONTINUATION: &str = "This thread was just moved here from another machine, with its conversation and its uncommitted work. Continue where it left off.";
const CONVERSATION_ONLY: &str =
    "This thread was moved here with its conversation. Continue where it left off.";
const LFS_DOWNLOAD_GUIDANCE: &str = "Tell the user the files are still pointers. Download only from an LFS endpoint already trusted on this machine. If the endpoint is unverified, ask the user to approve it first. A moved .lfsconfig is not a trusted source.";
pub const STILL_FENCED: &str = "This thread arrived over a limited link. Its user here makes it a normal thread before it can move on.";
const SUBAGENTS_STILL_WORK: &str = "Background subagents are still working in this thread. Move it once they finish, or stop them and move it: it brings their reports and, where it can, the files they changed so far.";
const ALREADY_ANSWERED: &str = "This request to move the thread was already answered.";
const MAX_PROMPT_CHARS: usize = 120_000;
/// An upload that gets no answer for this long failed.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const RECOVERY_INTERVAL: Duration = Duration::from_secs(30);

/// One lock per key, kept only while someone holds or waits for it.
#[derive(Default)]
pub struct KeyedLocks(Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>);

impl KeyedLocks {
    pub fn get(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = locked(&self.0);
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        locks.entry(key.to_owned()).or_default().clone()
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `ThreadHandoffError`.
#[derive(Debug)]
pub struct HandoffError {
    pub reason: &'static str,
    pub message: String,
    cause: Option<Value>,
}

type Result<T> = std::result::Result<T, HandoffError>;

impl HandoffError {
    fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
            cause: None,
        }
    }

    fn refused(message: impl Into<String>) -> Self {
        Self::new("refused", message)
    }

    fn failed(message: impl Into<String>) -> Self {
        Self::new("failed", message)
    }

    fn not_found() -> Self {
        Self::new("not_found", "The thread was not found.")
    }

    /// The linked environment's refusal, told to whoever moves the thread.
    fn from_remote(failure: &Value) -> Self {
        if refuses_argument(failure, "subagentBranches") {
            return Self::failed(
                "Update T3 Code on the other machine before moving a thread with subagent branches.",
            );
        }
        let message = str_field(failure, "message").unwrap_or_default();
        Self {
            cause: Some(json!({
                "name": str_field(failure, "_tag").unwrap_or("OrchestratorMcpFailure"),
                "message": message,
            })),
            ..Self::failed(message)
        }
    }

    pub fn to_json(&self) -> Value {
        let mut error = json!({
            "_tag": "ThreadHandoffError", "reason": self.reason, "message": self.message,
        });
        if let Some(cause) = &self.cause {
            error["cause"] = cause.clone();
        }
        error
    }
}

/// Whether an older peer refused the argument while checking the parameters. It can go without
/// the group, but must not silently lose the branches.
fn refuses_argument(failure: &Value, name: &str) -> bool {
    failure["code"] == "invalid_request"
        && str_field(failure, "message").is_some_and(|message| {
            message
                .strip_prefix("Invalid parameters for tool 't3_thread_import': Unknown argument")
                .and_then(|rest| rest.split_once(". Accepted arguments: "))
                .map(|(unknown, _)| unknown.strip_prefix('s').unwrap_or(unknown))
                .is_some_and(|unknown| {
                    unknown
                        .trim_start()
                        .split(", ")
                        .any(|argument| argument.trim_matches('"') == name)
                })
        })
}

/// The thread's agent, acting on its own behalf there through the link.
fn caller_for(thread: &Value) -> Caller {
    let id = str_field(thread, "id").unwrap_or_default().to_owned();
    Caller {
        thread_id: Some(id.clone()),
        capabilities: vec!["orchestration".to_owned()],
        thread: Some(ThreadCaller {
            provider_session_id: format!("handoff:{id}"),
            thread_id: id,
            provider_instance_id: str_field(thread, "providerInstanceId")
                .unwrap_or_default()
                .to_owned(),
            subagent: false,
        }),
        client: None,
        flags: Flags::default(),
        exposure: None,
        direct_tools: false,
        origin: None,
        input: crate::mcp::client_input::InputSlot::default(),
    }
}

async fn read<T: Send + 'static>(
    state: &SharedState,
    read: impl FnOnce(&Connection) -> rusqlite::Result<T> + Send + 'static,
) -> Result<T> {
    state.read(read).await.map_err(|error| {
        eprintln!("handoff: the thread was not read: {error}");
        HandoffError::not_found()
    })
}

async fn thread_of(state: &SharedState, thread_id: &str) -> Result<Value> {
    let id = thread_id.to_owned();
    read(state, move |connection| {
        read_payload(
            connection,
            "orchestration_v2_projection_threads",
            "thread_id",
            &id,
        )
    })
    .await?
    .ok_or_else(HandoffError::not_found)
}

async fn runs_of(state: &SharedState, thread_id: &str) -> Result<Vec<Value>> {
    crate::mcp::tools::delegate::read_runs(state, thread_id)
        .await
        .map_err(|_| HandoffError::not_found())
}

async fn cards_of(state: &SharedState, thread_id: &str) -> Result<Vec<Value>> {
    thread_of(state, thread_id).await?;
    let id = thread_id.to_owned();
    read(state, move |connection| {
        handoff_request::cards(connection, &id)
    })
    .await
}

async fn dispatch(state: &SharedState, command: Value) -> Result<()> {
    Box::pin(state.orchestrator.dispatch_server_json(command))
        .await
        .map(|_| ())
        .map_err(|error| HandoffError::refused(error.to_string()))
}

/// Records a move request's card, new or answered.
pub async fn record_request(state: &SharedState, card: &Value, status: &str) -> Result<()> {
    let id = str_field(card, "id").unwrap_or_default();
    let mut command = json!({
        "type": "handoff_request.record",
        "commandId": format!("handoff-request:{id}:{status}"),
        "threadId": card["threadId"],
        "runId": card["runId"],
        "nodeId": card["nodeId"],
        "turnItemId": id,
    });
    for key in ["environmentId", "label", "projectId", "continuationPrompt"] {
        if let Some(value) = card.get(key).filter(|value| value.is_string()) {
            command[key] = value.clone();
        }
    }
    command["handoffStatus"] = json!(status);
    dispatch(state, command).await
}

/// Ends requests still open, which a newer request or a move by other means replaces.
pub async fn close_open_requests(state: &SharedState, thread_id: &str) -> Result<()> {
    for card in cards_of(state, thread_id).await? {
        if card["handoffStatus"] == "pending" {
            record_request(state, &card, "cancelled").await?;
        }
    }
    Ok(())
}

/// Why this thread cannot be moved, or asked about, from here right now.
pub fn refuse_unmovable(thread: &Value) -> Result<()> {
    if !thread["archivedAt"].is_null() {
        return Err(HandoffError::refused("Unarchive the thread to move it."));
    }
    // Moving on over a broader link would shed the limit this thread arrived with.
    if thread["linkOrigin"].is_object() && access::is_fenced(&thread["linkOrigin"]) {
        return Err(HandoffError::refused(STILL_FENCED));
    }
    match move_state(thread) {
        Some(current @ ("pending" | "departing" | "departed")) => Err(HandoffError::refused(
            format!("This thread's move is already {current}."),
        )),
        _ => Ok(()),
    }
}

fn move_state(thread: &Value) -> Option<&str> {
    str_field(&thread["handoff"], "state")
}

/// One step of a thread's move; the thread must still be in `expected`.
struct Step<'a> {
    thread_id: &'a str,
    expected: Option<&'a str>,
    /// Null clears the move.
    handoff: Value,
    name: &'a str,
    /// The move a clear ends, so clearing a later one is its own command.
    clearing: Option<&'a str>,
    accepts: Option<&'a str>,
}

impl<'a> Step<'a> {
    fn new(thread_id: &'a str, expected: Option<&'a str>, handoff: Value, name: &'a str) -> Self {
        Self {
            thread_id,
            expected,
            handoff,
            name,
            clearing: None,
            accepts: None,
        }
    }

    async fn take(self, state: &SharedState) -> Result<()> {
        let id = str_field(&self.handoff, "handoffId")
            .or(self.clearing)
            .unwrap_or("clear");
        let mut command = json!({
            "type": "thread.handoff.update",
            "commandId": format!("command:handoff:{}:{id}:{}", self.thread_id, self.name),
            "threadId": self.thread_id,
            "expected": self.expected,
            "handoff": self.handoff,
        });
        if let Some(request) = self.accepts {
            command["acceptRequestId"] = json!(request);
        }
        dispatch(state, command).await
    }
}

/// Ends a move as failed. An agent whose request the user accepted ended its turn to wait for
/// the move, so it is woken with the reason.
async fn fail_move(
    state: &SharedState,
    thread_id: &str,
    expected: &str,
    failed: Value,
) -> Result<()> {
    Step::new(thread_id, Some(expected), failed.clone(), "failed")
        .take(state)
        .await?;
    if let Err(error) = tell_agent(state, thread_id, &failed).await {
        eprintln!("handoff: the agent was not told: {}", error.message);
    }
    Ok(())
}

async fn tell_agent(state: &SharedState, thread_id: &str, failed: &Value) -> Result<()> {
    let thread = thread_of(state, thread_id).await?;
    let asked = cards_of(state, thread_id).await?.iter().any(|card| {
        card["acceptedHandoffId"] == failed["handoffId"] && card.get("failure").is_some()
    });
    if !asked || !thread["archivedAt"].is_null() || !thread["deletedAt"].is_null() {
        return Ok(());
    }
    let field = |key: &str| str_field(failed, key).unwrap_or_default();
    let (id, label) = (field("handoffId"), field("label"));
    dispatch(
        state,
        json!({
            "type": "message.dispatch",
            "commandId": format!("command:handoff:{thread_id}:{id}:tell-agent"),
            "threadId": thread_id,
            "messageId": format!("message:handoff-failed:{id}"),
            "text": format!(
                "The user accepted moving this thread to {label}, but the move failed: {} The thread stays here.",
                field("lastError")
            ),
            "notification": {
                "source": {"kind": "background_task"},
                "outcome": "failed",
                "summary": format!("Could not move to {label}"),
            },
            "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "agent",
            "creationSource": "server",
        }),
    )
    .await
}

/// The thread's mode there: its own, lowered to the most its link allows. The other environment
/// refuses a broader one outright, which would fail the whole move.
async fn mode_within_link(state: &SharedState, environment_id: &str, mode: &str) -> String {
    match super::get(state, environment_id).await {
        Ok(Some(link))
            if link.access != "read-only" && access::runtime_mode_above(mode, &link.access) =>
        {
            link.access
        }
        _ => mode.to_owned(),
    }
}

async fn project_of(state: &SharedState, thread: &Value) -> Option<Value> {
    let id = str_field(thread, "projectId")?.to_owned();
    crate::workspace::folder_sync::sync(&state.orchestrator.engine, &id);
    state
        .read(move |connection| crate::orchestration::runtime::read_project_row(connection, &id))
        .await
        .ok()
        .flatten()
        .filter(|project| project["deletedAt"].is_null())
}

/// The project there with this thread's repository, as `options` lists it: its id, or why the
/// user has to choose.
async fn inspect_remote_project(
    state: &SharedState,
    thread: &Value,
    environment_id: &str,
) -> Result<Value> {
    let key = match project_of(state, thread).await {
        Some(project) => {
            let root = str_field(&project, "workspaceRoot").unwrap_or_default();
            crate::forge::identity::resolve(root)
                .await
                .and_then(|identity| str_field(&identity, "canonicalKey").map(str::to_owned))
        }
        None => None,
    };
    let Some(key) = key else {
        return Ok(json!({
            "projectId": null,
            "projectSelectionRequired": true,
            "reason": "Choose the destination project for this thread.",
        }));
    };
    let caller = caller_for(thread);
    let mut matches: Vec<Value> = Vec::new();
    let mut cursor = json!(0);
    while !cursor.is_null() {
        let page = json!({"limit": 100, "cursor": cursor});
        let page = forward::call(
            state,
            &caller,
            "t3_project_list",
            environment_id,
            page.as_object().cloned().unwrap_or_default(),
        )
        .await
        .map_err(|failure| HandoffError::from_remote(&failure))?;
        for project in page["projects"].as_array().into_iter().flatten() {
            if project["repositoryIdentity"]["canonicalKey"] != key.as_str() {
                continue;
            }
            matches.retain(|known| known["id"] != project["id"]);
            matches.push(json!({
                "id": project["id"],
                "title": project["title"],
                "workspaceRoot": project["workspaceRoot"],
            }));
        }
        cursor = page["nextCursor"].clone();
    }
    Ok(match matches.as_slice() {
        [only] => json!({"projectId": only["id"], "reason": null}),
        [] => json!({
            "projectId": null,
            "projectSelectionRequired": true,
            "reason": format!("No project there has this repository ({key}). Add it there first."),
        }),
        several => {
            let titles: Vec<&str> = several.iter().filter_map(|p| p["title"].as_str()).collect();
            json!({
                "projectId": null,
                "projectSelectionRequired": true,
                "reason": format!(
                    "Several projects there have this repository; pick one: {}.",
                    titles.join(", ")
                ),
                "projectChoices": several,
            })
        }
    })
}

/// The project there with this thread's repository, or the one named.
async fn remote_project(
    state: &SharedState,
    thread: &Value,
    environment_id: &str,
    requested: Option<&str>,
) -> Result<String> {
    if let Some(requested) = requested {
        return Ok(requested.to_owned());
    }
    let found = inspect_remote_project(state, thread, environment_id).await?;
    str_field(&found, "projectId")
        .map(str::to_owned)
        .ok_or_else(|| {
            HandoffError::new(
                "project_required",
                str_field(&found, "reason").unwrap_or_default(),
            )
        })
}

/// Uploads the bundle there through its signed upload route.
async fn upload(
    state: &SharedState,
    caller: &Caller,
    environment_id: &str,
    packed: &pack::Package,
) -> Result<Value> {
    const TYPE: &str = "application/x-git-bundle";
    let input = json!({"upload": {
        "type": "file",
        "name": format!("{}.bundle", &packed.snapshot[..packed.snapshot.len().min(12)]),
        "mimeType": TYPE,
        "sizeBytes": packed.bundle_bytes,
    }});
    let prepared = forward::call(
        state,
        caller,
        "t3_attachment_prepare_upload",
        environment_id,
        input.as_object().cloned().unwrap_or_default(),
    )
    .await
    .map_err(|failure| HandoffError::from_remote(&failure))?;
    let resolved = super::resolve(state, environment_id)
        .await
        .map_err(|error| HandoffError::failed(error.message))?;
    let bytes = tokio::fs::read(&packed.bundle_path)
        .await
        .map_err(|_| HandoffError::failed("The bundle could not be read."))?;
    let route = str_field(&prepared, "relativeUrl").unwrap_or_default();
    // The request's own error names the signed upload URL, so it is not passed on.
    let response = super::http()
        .post(format!("{}{route}", resolved.url))
        .header("content-type", TYPE)
        .timeout(UPLOAD_TIMEOUT)
        .body(bytes)
        .send()
        .await
        .map_err(|_| {
            HandoffError::failed("The linked environment stopped answering mid-upload.")
        })?;
    let status = response.status().as_u16();
    if status != 204 {
        // The route answers a refusal with its reason as text.
        let detail = response.text().await.unwrap_or_default();
        let detail = match detail.trim() {
            "" => ".".to_owned(),
            detail => format!(": {}", utf16_prefix(detail, 300)),
        };
        return Err(HandoffError::failed(format!(
            "The linked environment refused the upload (HTTP {status}){detail}"
        )));
    }
    Ok(json!({
        "attachmentId": prepared["attachmentId"],
        "branch": packed.branch,
        "tip": packed.tip,
        "snapshot": packed.snapshot,
    }))
}

/// A branch name there for a subagent's work, distinct per move and per subagent checkout.
fn moved_branch(handoff_id: &str, index: usize, from: Option<&str>) -> String {
    let mut slug = String::new();
    let mut replaced = false;
    for character in from.unwrap_or_default().chars() {
        let kept = character.is_ascii_alphanumeric() || matches!(character, '_' | '-');
        if kept || !replaced {
            slug.push(if kept { character } else { '-' });
        }
        replaced = !kept;
    }
    let slug: String = slug.trim_matches('-').chars().take(80).collect();
    format!(
        "{}{}/{}-{}",
        git::MOVED_BRANCH_PREFIX,
        utf16_prefix(handoff_id, 8),
        index + 1,
        if slug.is_empty() { "subagent" } else { &slug }
    )
}

/// The other repositories the thread works in: its task folder's worktrees, or the project's
/// folders when it runs in the project folder itself.
async fn other_repositories(
    state: &SharedState,
    thread: &Value,
    project: Option<&Value>,
) -> Result<Vec<pack::Folder>> {
    let folder = |entry: &Value, path: &str| pack::Folder {
        path: str_field(entry, path).unwrap_or_default().to_owned(),
        name: str_field(entry, "name").unwrap_or_default().to_owned(),
    };
    let root = project.and_then(|project| str_field(project, "workspaceRoot"));
    if let Some(path) = str_field(thread, "worktreePath") {
        let id = path.to_owned();
        let found = state
            .read(move |connection| crate::workspace::projects::find_task_folder(connection, &id))
            .await
            .map_err(|_| HandoffError::refused("Could not read task folders."))?;
        if let Some(found) = found {
            return Ok(found["repositories"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|repository| folder(repository, "worktreePath"))
                .collect());
        }
        if Some(path) != root {
            return Ok(Vec::new());
        }
    }
    let Some(project) = project else {
        return Ok(Vec::new());
    };
    let project = project.clone();
    tokio::task::spawn_blocking(move || crate::workspace::projects::project_folders(&project))
        .await
        .map(|folders| folders.iter().map(|entry| folder(entry, "path")).collect())
        .map_err(|_| HandoffError::failed("The project's folders could not be read."))
}

fn lfs_notice(packed: Option<&pack::Package>) -> String {
    let Some(packed) = packed else {
        return String::new();
    };
    if packed.lfs {
        return format!(
            " Git LFS files in this checkout arrived as pointers. {LFS_DOWNLOAD_GUIDANCE}"
        );
    }
    if packed.extras.iter().any(|e| e.commit.is_some() && e.lfs) {
        return format!(
            " Some moved subagent branches contain Git LFS pointers. {LFS_DOWNLOAD_GUIDANCE}"
        );
    }
    String::new()
}

/// Moves whose import may have landed without its answer reaching here: thread, handoff.
fn recovering() -> MutexGuard<'static, HashMap<String, String>> {
    static RECOVERING: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);
    locked(&RECOVERING)
}

fn stop_recovering(thread_id: &str, handoff_id: &str) {
    let mut recovering = recovering();
    if recovering.get(thread_id).is_some_and(|id| id == handoff_id) {
        recovering.remove(thread_id);
    }
}

/// One try at a move, from `departing`.
struct Move<'a> {
    state: &'a SharedState,
    thread: &'a Value,
    thread_id: &'a str,
    handoff: &'a Value,
    handoff_id: &'a str,
    environment_id: &'a str,
    /// The import may have landed there, so this thread stays fenced until that is known.
    uncertain: bool,
}

impl Move<'_> {
    async fn call(
        &self,
        tool: &str,
        args: Map<String, Value>,
    ) -> std::result::Result<Value, Value> {
        let caller = caller_for(self.thread);
        forward::call(self.state, &caller, tool, self.environment_id, args).await
    }

    /// Packages the thread's git work and the import that names it.
    async fn package(&self, directory: &str) -> Result<Map<String, Value>> {
        let (state, thread, handoff) = (self.state, self.thread, self.handoff);
        let project_id = remote_project(
            state,
            thread,
            self.environment_id,
            str_field(handoff, "projectId"),
        )
        .await?;
        let project = project_of(state, thread).await;
        let cwd = str_field(thread, "worktreePath").or_else(|| {
            project
                .as_ref()
                .and_then(|project| str_field(project, "workspaceRoot"))
        });
        // A retry confirming an import skips the other repositories: the attempt that sent it
        // already found them clean.
        let folders = if handoff["confirmingImport"] == true {
            Vec::new()
        } else {
            other_repositories(state, thread, project.as_ref()).await?
        };
        let id = self.thread_id.to_owned();
        let (subagents, unlisted) =
            read(state, move |connection| reports::subagents(connection, &id))
                .await
                .unwrap_or_default();
        let mut asked: Vec<pack::Asked> = thread["movedSubagentBranches"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|branch| pack::Asked {
                branch: branch.to_owned(),
                cwd: None,
            })
            .collect();
        let mut checkouts: HashSet<&str> = HashSet::new();
        for (path, branch) in subagents
            .iter()
            .rev()
            .filter_map(reports::Subagent::checkout)
        {
            if Some(path) != cwd && checkouts.insert(path) {
                asked.push(pack::Asked {
                    branch: moved_branch(self.handoff_id, checkouts.len() - 1, branch),
                    cwd: Some(path.to_owned()),
                });
            }
        }
        // A retry still confirms the import it sent when the checkout is gone since.
        let sent = handoff
            .get("sentBundle")
            .filter(|bundle| bundle.is_object())
            .cloned();
        let packed = match cwd {
            None => None,
            // A folder outside git is refused too: moving only the conversation leaves its files
            // behind.
            Some(cwd) => {
                match pack::pack(cwd, self.handoff_id, directory, &folders, &asked).await {
                    Ok(packed) => Some(packed),
                    Err(_) if sent.is_some() => None,
                    Err(error) => return Err(HandoffError::refused(error.message)),
                }
            }
        };
        let uploaded = match &packed {
            None => None,
            Some(packed) => {
                match upload(state, &caller_for(thread), self.environment_id, packed).await {
                    Ok(bundle) => Some(bundle),
                    Err(_) if sent.is_some() => None,
                    Err(error) => return Err(error),
                }
            }
        };
        let bundle = uploaded.or(sent);
        let extras = packed.as_ref().map_or(&[][..], |packed| &packed.extras);
        let branches: Vec<Value> = extras
            .iter()
            .filter_map(|extra| {
                Some(json!({"branch": extra.branch, "commit": extra.commit.as_ref()?}))
            })
            .collect();
        let continuation = str_field(handoff, "continuationPrompt").unwrap_or(match bundle {
            None => CONVERSATION_ONLY,
            Some(_) => DEFAULT_CONTINUATION,
        });
        let notice = lfs_notice(packed.as_ref());
        let room = MAX_PROMPT_CHARS - notice.encode_utf16().count();
        let reports = reports::subagent_reports(&subagents, unlisted, extras);
        let id = self.thread_id.to_owned();
        let messages = state
            .read(move |connection| reports::conversation(connection, &id, reports))
            .await
            .map_err(|_| HandoffError::failed("The conversation could not be read."))?;
        let mode = str_field(thread, "runtimeMode").unwrap_or_default();
        let mut args = Map::new();
        args.insert(
            "source".into(),
            json!({
                "environmentId": state.environment_id,
                "threadId": self.thread_id,
                "handoffId": self.handoff_id,
            }),
        );
        args.insert("projectId".into(), json!(project_id));
        args.insert("title".into(), thread["title"].clone());
        args.insert("modelSelection".into(), thread["modelSelection"].clone());
        args.insert(
            "runtimeMode".into(),
            json!(mode_within_link(state, self.environment_id, mode).await),
        );
        args.insert("interactionMode".into(), thread["interactionMode"].clone());
        args.insert("messages".into(), json!(messages));
        args.insert(
            "continuationPrompt".into(),
            json!(format!("{}{notice}", utf16_prefix(continuation, room))),
        );
        if !branches.is_empty() {
            args.insert("subagentBranches".into(), json!(branches));
        }
        if let Some(bundle) = bundle {
            args.insert("bundle".into(), bundle);
        }
        Ok(args)
    }

    /// The import there, without the group for a peer too old to know it.
    async fn import_there(&self, args: &Map<String, Value>) -> std::result::Result<Value, Value> {
        if let Some(group) = self.thread.get("group").filter(|group| group.is_object()) {
            let mut grouped = args.clone();
            grouped.insert("group".into(), group.clone());
            match self.call("t3_thread_import", grouped).await {
                Err(failure)
                    if refuses_argument(&failure, "group")
                        && !refuses_argument(&failure, "subagentBranches") => {}
                answer => return answer,
            }
        }
        self.call("t3_thread_import", args.clone()).await
    }

    /// Packages, sends and imports. The thread it became there.
    async fn send(&mut self) -> Result<Value> {
        let directory = tempfile::Builder::new()
            .prefix("t3-handoff-")
            .tempdir()
            .map_err(|_| HandoffError::failed("No temp space for the move."))?;
        let args = self.package(&directory.path().to_string_lossy()).await?;
        // The fence is stored before sending an import whose reply may be lost.
        if self.handoff["confirmingImport"] != true {
            let mut confirming = self.handoff.clone();
            confirming["confirmingImport"] = json!(true);
            if let Some(bundle) = args.get("bundle") {
                confirming["sentBundle"] = bundle.clone();
            }
            Step::new(
                self.thread_id,
                Some("departing"),
                confirming,
                "confirming-import",
            )
            .take(self.state)
            .await?;
            recovering().insert(self.thread_id.to_owned(), self.handoff_id.to_owned());
        }
        let failure = match self.import_there(&args).await {
            Ok(imported) => return Ok(imported["threadId"].clone()),
            Err(failure) => failure,
        };
        if failure["code"] != "orchestration_error" {
            // A retried import returns the thread an earlier one created, so a refusal means
            // none landed.
            self.uncertain = false;
            return Err(HandoffError::from_remote(&failure));
        }
        self.uncertain = true;
        self.import_there(&args)
            .await
            .map(|imported| imported["threadId"].clone())
            .map_err(|_| HandoffError::from_remote(&failure))
    }

    /// The move itself: package, send, import, then mark departed.
    async fn run(mut self) -> Result<Value> {
        self.uncertain = self.handoff["confirmingImport"] == true;
        if self.uncertain {
            recovering().insert(self.thread_id.to_owned(), self.handoff_id.to_owned());
        }
        let sent = self.send().await;
        let mut ended = json!({
            "state": "departed",
            "handoffId": self.handoff_id,
            "environmentId": self.environment_id,
            "label": self.handoff["label"],
        });
        match sent {
            Ok(thread_there) => {
                ended["threadId"] = thread_there;
                Step::new(self.thread_id, Some("departing"), ended.clone(), "departed")
                    .take(self.state)
                    .await?;
                stop_recovering(self.thread_id, self.handoff_id);
                Ok(ended)
            }
            Err(error) if self.uncertain => Err(error),
            Err(error) => {
                ended["state"] = json!("failed");
                ended["lastError"] = json!(error.message);
                fail_move(self.state, self.thread_id, "departing", ended).await?;
                stop_recovering(self.thread_id, self.handoff_id);
                Err(error)
            }
        }
    }
}

/// Holds a move while one try at it runs: a turn ending mid-move, or the startup sweep, would
/// otherwise pack and send it a second time.
struct Departing(String);

impl Departing {
    fn claim(handoff_id: &str) -> Option<Self> {
        locked(Self::held())
            .insert(handoff_id.to_owned())
            .then(|| Self(handoff_id.to_owned()))
    }

    fn held() -> &'static Mutex<HashSet<String>> {
        static HELD: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
        &HELD
    }
}

impl Drop for Departing {
    fn drop(&mut self) {
        locked(Self::held()).remove(&self.0);
    }
}

/// The state the move ended in; `None` when another try is at it, or there is no move.
async fn depart(state: &SharedState, thread_id: &str) -> Result<Option<Value>> {
    let thread = thread_of(state, thread_id).await?;
    let handoff = &thread["handoff"];
    if move_state(&thread) != Some("departing") {
        recovering().remove(thread_id);
        return Ok(Some(handoff.clone()).filter(Value::is_object));
    }
    let handoff_id = str_field(handoff, "handoffId").unwrap_or_default();
    let Some(_held) = Departing::claim(handoff_id) else {
        return Ok(None);
    };
    let moving = Move {
        state,
        thread: &thread,
        thread_id,
        handoff,
        handoff_id,
        environment_id: str_field(handoff, "environmentId").unwrap_or_default(),
        uncertain: false,
    };
    moving.run().await.map(Some)
}

/// Background subagents outlive their turn and still change the checkout a move would pack.
async fn subagents_still_work(state: &SharedState, thread_id: &str) -> bool {
    let shell = access::shell(state, thread_id).await.ok().flatten();
    shell.is_some_and(|shell| {
        shell["pendingBackgroundTasks"]
            .as_array()
            .is_some_and(|tasks| tasks.iter().any(|task| task["kind"] == "subagent"))
    })
}

/// Where the thread can go: linked environments with a project of its repository.
pub async fn options(state: &SharedState, thread_id: &str) -> Result<Vec<Value>> {
    let thread = thread_of(state, thread_id).await.map_err(|error| HandoffError {
        // The projection failure stays as its cause.
        cause: Some(json!({
            "name": "OrchestratorProjectionError",
            "message": format!("Failed to load orchestration projection for thread {thread_id}."),
            "cause": {
                "name": "ProjectionStoreThreadNotFoundError",
                "message": format!("No orchestration projection exists for thread {thread_id}."),
            },
        })),
        ..error
    })?;
    let listed = super::list(state)
        .await
        .map_err(|error| HandoffError::failed(error.message))?;
    let cwd = match str_field(&thread, "worktreePath") {
        Some(path) => Some(path.to_owned()),
        None => project_of(state, &thread)
            .await
            .and_then(|project| str_field(&project, "workspaceRoot").map(str::to_owned)),
    };
    // The move would refuse it once accepted, so no destination is offered.
    let not_git = match &cwd {
        Some(cwd) => !pack::can_pack(cwd).await,
        None => false,
    };
    let thread = &thread;
    let options = futures_util::stream::iter(listed).map(|link| async move {
        let mut option = json!({"environmentId": link["environmentId"], "label": link["label"]});
        let reason = if link["status"] == "expired" {
            Some("The link expired.")
        } else if link["status"] != "reachable" {
            Some("Not answering right now.")
        } else if link["access"] == "read-only" {
            Some("This link is read-only, so nothing can be moved over it.")
        } else if not_git {
            Some("This thread's folder is not a Git repository with a commit, so it cannot move.")
        } else {
            None
        };
        let found = match reason {
            Some(reason) => json!({"projectId": null, "reason": reason}),
            None => {
                let environment = str_field(&link, "environmentId").unwrap_or_default();
                inspect_remote_project(state, thread, environment)
                    .await
                    .unwrap_or_else(|error| json!({"projectId": null, "reason": error.message}))
            }
        };
        if let (Some(option), Value::Object(found)) = (option.as_object_mut(), found) {
            option.extend(found);
        }
        option
    });
    Ok(options.buffered(4).collect().await)
}

pub struct Start {
    pub thread_id: String,
    pub environment_id: String,
    pub project_id: Option<String>,
    /// The request this accepts. While the asking turn still runs, the thread moves once it ends.
    pub turn_item_id: Option<String>,
}

/// Moves the thread, for its user. Returns the state the move is in.
pub async fn start(state: &SharedState, input: Start) -> Result<Value> {
    let thread = thread_of(state, &input.thread_id).await?;
    let runs = runs_of(state, &input.thread_id).await?;
    refuse_unmovable(&thread)?;
    let request = match &input.turn_item_id {
        None => None,
        Some(id) => Some(
            cards_of(state, &input.thread_id)
                .await?
                .into_iter()
                .find(|card| card["id"] == id.as_str() && card["handoffStatus"] == "pending")
                .ok_or_else(|| HandoffError::refused(ALREADY_ANSWERED))?,
        ),
    };
    let label = super::list(state)
        .await
        .unwrap_or_default()
        .into_iter()
        .find(|link| link["environmentId"] == input.environment_id.as_str())
        .map(|link| link["label"].clone())
        .ok_or_else(|| HandoffError::refused("That environment is not linked."))?;
    // The project the agent named holds only for the machine it suggested.
    let hint = input.project_id.as_deref().or_else(|| {
        request
            .as_ref()
            .filter(|card| card["environmentId"] == input.environment_id.as_str())
            .and_then(|card| str_field(card, "projectId"))
    });
    // Resolved once and kept, so a restart mid-move lands in the same project.
    let project_id = remote_project(state, &thread, &input.environment_id, hint).await?;
    let busy = runs
        .iter()
        .any(|run| mutations::is_active_run(run) || run["status"] == "queued");
    let mut moving = json!({
        "state": if busy { "pending" } else { "departing" },
        "handoffId": uuid::Uuid::new_v4().simple().to_string(),
        "environmentId": input.environment_id,
        "label": label,
        "projectId": project_id,
    });
    if let Some(prompt) = request
        .as_ref()
        .and_then(|card| card.get("continuationPrompt"))
    {
        moving["continuationPrompt"] = prompt.clone();
    }
    let begin = Begin {
        state: state.clone(),
        current: move_state(&thread).map(str::to_owned),
        request: request.and_then(|card| str_field(&card, "id").map(str::to_owned)),
        thread_id: input.thread_id,
        moving,
        busy,
    };
    // Once the move starts, the server owns it even if the client stops waiting.
    tokio::spawn(begin.run())
        .await
        .map_err(|_| HandoffError::failed("The move stopped unexpectedly."))?
}

struct Begin {
    state: SharedState,
    thread_id: String,
    current: Option<String>,
    request: Option<String>,
    moving: Value,
    busy: bool,
}

impl Begin {
    async fn run(self) -> Result<Value> {
        let (state, thread_id) = (&self.state, self.thread_id.as_str());
        let mut moving = self.moving;
        let step = |handoff: Value, name: &'static str| Step {
            accepts: self.request.as_deref(),
            ..Step::new(thread_id, self.current.as_deref(), handoff, name)
        };
        if self.busy {
            // The agent that asked is still in its turn; anything else the user stops first.
            if self.request.is_none() {
                return Err(HandoffError::refused(
                    "The thread is running a turn. Stop it, then move it.",
                ));
            }
            moving["acceptedAt"] = json!(time::now_iso());
            step(moving, "pending").take(state).await?;
            // The turn may have ended while the other machine was asked about its projects.
            settle(state, thread_id).await;
            let settled = thread_of(state, thread_id).await?;
            return Some(settled["handoff"].clone())
                .filter(Value::is_object)
                .ok_or_else(|| {
                    HandoffError::refused("A message sent in the meantime keeps this thread here.")
                });
        }
        if subagents_still_work(state, thread_id).await {
            return Err(HandoffError::refused(SUBAGENTS_STILL_WORK));
        }
        step(moving.clone(), "departing").take(state).await?;
        if self.request.is_none()
            && let Err(error) = close_open_requests(state, thread_id).await
        {
            eprintln!("handoff: open requests stay open: {}", error.message);
        }
        Ok(depart(state, thread_id).await?.unwrap_or(moving))
    }
}

/// Declines a request, cancels a move still waiting for its turn to end, or clears a failed one,
/// so its notice closes on every client.
pub async fn cancel(
    state: &SharedState,
    thread_id: &str,
    turn_item_id: Option<&str>,
    handoff_id: Option<&str>,
) -> Result<()> {
    if let Some(item) = turn_item_id {
        let cards = cards_of(state, thread_id).await?;
        let request = cards
            .iter()
            .find(|card| card["id"] == item && card["handoffStatus"] == "pending")
            .ok_or_else(|| HandoffError::refused(ALREADY_ANSWERED))?;
        return record_request(state, request, "declined").await;
    }
    let thread = thread_of(state, thread_id).await?;
    let current = str_field(&thread["handoff"], "handoffId");
    let name = match move_state(&thread) {
        Some("pending") => "cancel",
        Some("failed") => "dismiss",
        _ => "",
    };
    if name.is_empty() || handoff_id.is_some_and(|id| current != Some(id)) {
        return Err(HandoffError::refused("This thread has no move to cancel."));
    }
    Step {
        clearing: current,
        ..Step::new(thread_id, move_state(&thread), Value::Null, name)
    }
    .take(state)
    .await
}

/// Makes a thread that was moved here an ordinary thread of this environment, for a user here:
/// it arrived fenced when its link is below full access, since this environment cannot tell that
/// a person accepted the move there.
pub async fn adopt(state: &SharedState, thread_id: &str) -> Result<()> {
    let thread = thread_of(state, thread_id).await?;
    if !thread_id.starts_with("thread:import:") || !thread["linkOrigin"].is_object() {
        return Err(HandoffError::refused(
            "This thread was not moved here from a linked environment.",
        ));
    }
    dispatch(
        state,
        json!({
            "type": "thread.link-origin.adopt",
            "commandId": format!("command:handoff:{thread_id}:adopt"),
            "threadId": thread_id,
        }),
    )
    .await
}

/// A pending move whose turn ended departs; one a restart cut short is settled.
async fn settle(state: &SharedState, thread_id: &str) {
    if let Err(error) = settle_now(state, thread_id).await {
        eprintln!("handoff: {thread_id} did not settle: {}", error.message);
    }
}

async fn settle_now(state: &SharedState, thread_id: &str) -> Result<()> {
    // Every ended turn settles its thread; history is read only when a move is pending.
    let thread = thread_of(state, thread_id).await?;
    if move_state(&thread) == Some("pending") && !settle_pending(state, thread_id).await? {
        return Ok(());
    }
    if move_state(&thread_of(state, thread_id).await?) == Some("departing") {
        depart(state, thread_id).await?;
    }
    Ok(())
}

/// Whether the pending move left that state for `departing`.
async fn settle_pending(state: &SharedState, thread_id: &str) -> Result<bool> {
    let runs = runs_of(state, thread_id).await?;
    let mut handoff = thread_of(state, thread_id).await?["handoff"].take();
    if handoff["state"] != "pending" || runs.iter().any(mutations::is_active_run) {
        return Ok(false);
    }
    // Someone wrote after the user accepted, steered into the turn or queued after it: new
    // instructions win. That is the user, or an agent the user works through.
    let asked = str_field(&handoff, "acceptedAt")
        .and_then(time::parse_iso)
        .or_else(|| {
            let last = runs.last()?;
            str_field(last, "requestedAt").and_then(time::parse_iso)
        });
    let id = thread_id.to_owned();
    let newest = read(state, move |connection| {
        connection.query_row(
            "SELECT MAX(created_at) FROM orchestration_v2_projection_messages
             WHERE thread_id = ?1 AND role = 'user'",
            [id],
            |row| row.get::<_, Option<String>>(0),
        )
    })
    .await?
    .as_deref()
    .and_then(time::parse_iso);
    let written_since = matches!((asked, newest), (Some(asked), Some(newest)) if newest > asked);
    if written_since || runs.iter().any(|run| run["status"] == "queued") {
        Step {
            clearing: str_field(&handoff, "handoffId"),
            ..Step::new(thread_id, Some("pending"), Value::Null, "cancel-by-user")
        }
        .take(state)
        .await?;
        return Ok(false);
    }
    let still_work = subagents_still_work(state, thread_id).await;
    if let Some(fields) = handoff.as_object_mut() {
        fields.shift_remove("acceptedAt");
        if still_work {
            fields.shift_remove("projectId");
            fields.shift_remove("continuationPrompt");
        }
    }
    if still_work {
        handoff["state"] = json!("failed");
        handoff["lastError"] = json!(SUBAGENTS_STILL_WORK);
        fail_move(state, thread_id, "pending", handoff).await?;
        return Ok(false);
    }
    handoff["state"] = json!("departing");
    Step::new(thread_id, Some("pending"), handoff, "departing")
        .take(state)
        .await?;
    Ok(true)
}

/// Each thread settles on its own task: one stalled move must not hold up the others.
fn settle_apart(state: &SharedState, thread_id: String) {
    let state = state.clone();
    tokio::spawn(async move { settle(&state, &thread_id).await });
}

/// Settles moves a restart cut short, or that wait for a turn that ended meanwhile.
async fn sweep(state: &SharedState) {
    let open = state
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT thread_id FROM orchestration_v2_projection_threads
                 WHERE json_extract(payload_json, '$.handoff.state') IN ('pending', 'departing')
                   AND json_extract(payload_json, '$.deletedAt') IS NULL",
            )?;
            let ids = statement.query_map([], |row| row.get::<_, String>(0))?;
            ids.collect::<rusqlite::Result<Vec<_>>>()
        })
        .await;
    match open {
        Ok(open) => {
            for thread_id in open {
                settle_apart(state, thread_id);
            }
        }
        Err(error) => eprintln!("handoff: open moves were not read: {error}"),
    }
}

/// Runs moves whose turn ended, and settles any a restart cut short.
pub fn start_following(state: &SharedState) {
    const ENDED: [&str; 5] = [
        "completed",
        "failed",
        "cancelled",
        "interrupted",
        "rolled_back",
    ];
    // Subscribed before the sweep reads, so a turn that ends meanwhile still settles.
    let mut updates = state.orchestrator.engine.subscribe();
    let state = state.clone();
    tokio::spawn(async move {
        sweep(&state).await;
        let mut tick = tokio::time::interval(RECOVERY_INTERVAL);
        loop {
            let published = tokio::select! {
                published = updates.recv() => published,
                _ = tick.tick() => {
                    let open: Vec<String> = recovering().keys().cloned().collect();
                    for thread_id in open {
                        settle_apart(&state, thread_id);
                    }
                    continue;
                }
            };
            match published {
                Ok(published) => {
                    let Published::Thread { thread_id, events } = &*published else {
                        continue;
                    };
                    let ended = events.iter().any(|stored| {
                        stored.event.kind == "run.updated"
                            && str_field(&stored.event.payload, "status")
                                .is_some_and(|status| ENDED.contains(&status))
                    });
                    if ended {
                        settle_apart(&state, thread_id.clone());
                    }
                }
                Err(RecvError::Lagged(_)) => sweep(&state).await,
                Err(RecvError::Closed) => return,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_peers_name_the_arguments_they_refuse() {
        let refusal = |unknown: &str| {
            json!({"code": "invalid_request", "message": format!(
                "Invalid parameters for tool 't3_thread_import': Unknown {unknown}. Accepted arguments: \"source\", \"title\"."
            )})
        };
        let both = refusal("arguments \"group\", \"subagentBranches\"");
        assert!(refuses_argument(&both, "group"));
        assert!(refuses_argument(&both, "subagentBranches"));
        assert!(!refuses_argument(&both, "source"));
        assert!(refuses_argument(&refusal("argument \"group\""), "group"));
        assert!(!refuses_argument(
            &json!({"code": "invalid_request", "message": "No."}),
            "group"
        ));
    }

    #[test]
    fn moved_branches_keep_a_readable_name() {
        let name = |from| moved_branch("0123456789abcdef", 1, from);
        assert_eq!(
            name(Some("t3code/fix: a  b/")),
            "t3code/moved/01234567/2-t3code-fix-a-b"
        );
        assert_eq!(name(Some("--")), "t3code/moved/01234567/2-subagent");
        assert_eq!(name(None), "t3code/moved/01234567/2-subagent");
    }
}
