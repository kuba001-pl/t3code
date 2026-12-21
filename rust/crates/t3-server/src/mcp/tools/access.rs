//! Who may do what (`McpToolAccess.ts`, `threadAccess.ts`): the calling thread's shell and mode
//! limits, the refusals T3 gives, thread links and the shared failures.

use serde_json::{Value, json};

use super::failure;
use crate::SharedState;
use crate::mcp::Caller;
use crate::orchestration::shell::read_thread_shell;

/// `threadLinkFor`: an outside client gets its hosted app's link; a thread gets a Markdown link.
pub fn caller_thread_link(
    state: &SharedState,
    caller: &Caller,
    thread_id: &str,
    title: Option<&str>,
) -> String {
    match caller
        .client
        .as_ref()
        .and_then(|c| c.hosted_app_url.as_deref())
    {
        Some(origin) => format!(
            "{origin}/threads/{}/{}",
            hosted_segment(&state.environment_id),
            hosted_segment(thread_id)
        ),
        None => thread_link(&state.environment_id, thread_id, title),
    }
}

/// `formatThreadLink`: a Markdown link to `t3-thread://v2/<env>/<thread>`.
pub fn thread_link(environment_id: &str, thread_id: &str, title: Option<&str>) -> String {
    let href = thread_link_href(environment_id, thread_id);
    let destination = if href.contains(['(', ')']) {
        format!("<{href}>")
    } else {
        href.clone()
    };
    match title.map(link_label).filter(|label| !label.is_empty()) {
        Some(label) => format!("[{label}]({destination})"),
        None => format!("<{href}>"),
    }
}

/// `UNSAFE_HREF`: whitespace, `<`, `>`, `\` and control characters.
fn unsafe_href(text: &str) -> bool {
    text.chars()
        .any(|c| c.is_whitespace() || matches!(c, '<' | '>' | '\\') || c.is_control())
}

fn thread_link_href(environment_id: &str, thread_id: &str) -> String {
    let joined = format!("{environment_id}{thread_id}");
    if environment_id.contains('/') || unsafe_href(&joined) {
        format!(
            "https://app.t3.codes/threads/{}/{}",
            hosted_segment(environment_id),
            hosted_segment(thread_id)
        )
    } else {
        format!("t3-thread://v2/{environment_id}/{thread_id}")
    }
}

/// `encodeURIComponent`, then `.!~*'()` percent-encoded too.
fn hosted_segment(id: &str) -> String {
    let mut out = String::new();
    for byte in id.as_bytes() {
        let c = *byte as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// `UNFINISHED_DRIVE_PATH`: `C:`, `C:\Users\me`, `C:/work` at the end of `text`.
fn unfinished_drive_path(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    // Find a `[A-Za-z]:` whose tail is empty or `[\\/]\S*`, preceded by start or a non-word char.
    for (start, letter) in chars.iter().enumerate() {
        if !letter.is_ascii_alphabetic() || chars.get(start + 1) != Some(&':') {
            continue;
        }
        let boundary = start == 0 || {
            let before = chars[start - 1];
            !(before.is_alphanumeric() || before == '_')
        };
        if !boundary {
            continue;
        }
        let tail = &chars[start + 2..];
        if tail.is_empty()
            || (matches!(tail[0], '\\' | '/') && tail[1..].iter().all(|c| !c.is_whitespace()))
        {
            return true;
        }
    }
    false
}

/// `linkLabel`: whitespace runs collapsed, trimmed, Markdown punctuation escaped.
fn link_label(label: &str) -> String {
    let collapsed = label.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for (index, character) in collapsed.char_indices() {
        if matches!(
            character,
            '[' | ']' | '\\' | '*' | '_' | '`' | '~' | '<' | '&' | '|' | '$'
        ) {
            let word_start = collapsed[..index].rfind(' ').map_or(0, |at| at + 1);
            if unfinished_drive_path(&collapsed[word_start..index]) {
                out.push_str(&format!("&#{};", character as u32));
            } else {
                out.push('\\');
                out.push(character);
            }
        } else {
            out.push(character);
        }
    }
    out
}

/// `unavailable()`.
pub fn unavailable() -> Value {
    failure(
        "orchestration_error",
        "The operation could not be completed.",
    )
}

/// A live (not deleted) thread's shell.
pub async fn shell(state: &SharedState, thread_id: &str) -> Result<Option<Value>, Value> {
    let id = thread_id.to_owned();
    state
        .read(move |connection| read_thread_shell(connection, &id))
        .await
        .map_err(|_| unavailable())
}

/// The modes a caller may not exceed (`CallerLimits`).
#[derive(Clone, Debug)]
pub struct Limits {
    pub runtime_mode: String,
    pub interaction_mode: String,
}

/// `threadAccess.Caller`: the calling thread's shell, if a thread calls, and its limits.
pub struct Context {
    pub shell: Option<Value>,
    pub limits: Limits,
}

/// `clientModeCeiling`: an outside client acts in default mode, up to its approved access.
fn client_limits(caller: &Caller) -> Limits {
    let access = caller
        .client
        .as_ref()
        .map_or("read-only", |client| client.access.as_str());
    let mut runtime_mode = if access == "read-only" {
        "approval-required"
    } else {
        access
    };
    // `withRuntimeModeCeiling`: a client approved above an administrator's ceiling acts as if it
    // had narrowed itself to it.
    if let Some((_, ceiling)) = crate::host::managed_policy::runtime_mode_ceiling()
        && runtime_mode_above(runtime_mode, ceiling)
    {
        runtime_mode = ceiling;
    }
    Limits {
        runtime_mode: runtime_mode.into(),
        interaction_mode: "default".into(),
    }
}

/// `loadCaller` (threadAccess): the calling thread must still exist.
pub async fn load_caller(state: &SharedState, caller: &Caller) -> Result<Context, Value> {
    let Some(thread) = &caller.thread else {
        return Ok(Context {
            shell: None,
            limits: client_limits(caller),
        });
    };
    let Some(shell) = shell(state, &thread.thread_id).await? else {
        return Err(failure(
            "thread_not_found",
            "The calling thread was not found.",
        ));
    };
    let limits = Limits {
        runtime_mode: shell["runtimeMode"]
            .as_str()
            .unwrap_or("full-access")
            .into(),
        interaction_mode: shell["interactionMode"]
            .as_str()
            .unwrap_or("default")
            .into(),
    };
    Ok(Context {
        shell: Some(shell),
        limits,
    })
}

/// `readCaller`: `loadCaller` for a credential that may control threads.
pub async fn read_caller(state: &SharedState, caller: &Caller) -> Result<Context, Value> {
    if !caller.has_capability("orchestration") {
        return Err(failure(
            "capability_denied",
            "This credential cannot control threads.",
        ));
    }
    load_caller(state, caller).await
}

/// `requireCapability` (OrchestratorMcpService).
pub fn require_orchestration(caller: &Caller) -> Result<(), Value> {
    if caller.has_capability("orchestration") {
        Ok(())
    } else {
        Err(failure(
            "capability_denied",
            "This MCP credential does not grant orchestration capabilities.",
        ))
    }
}

/// `refuseReadOnlyClient`.
pub fn refuse_read_only_client(caller: &Caller) -> Result<(), Value> {
    if caller
        .client
        .as_ref()
        .is_some_and(|client| client.access == "read-only")
    {
        return Err(failure(
            "capability_denied",
            "This tool changes the environment, and this MCP client was approved for read-only access.",
        ));
    }
    Ok(())
}

/// `hasPendingBackgroundSubagent`.
fn has_pending_background_subagent(tasks: &Value, instance: Option<&str>) -> bool {
    tasks.as_array().is_some_and(|tasks| {
        tasks.iter().any(|task| {
            task["kind"] == "subagent"
                && task
                    .get("providerInstanceId")
                    .and_then(Value::as_str)
                    .is_none_or(|id| Some(id) == instance)
        })
    })
}

/// `isLiveCallerShell`.
pub fn is_live_caller_shell(shell: &Value, instance: Option<&str>) -> bool {
    shell["archivedAt"].is_null()
        && shell["providerInstanceId"].as_str() == instance
        && (!shell["activeRunId"].is_null()
            || has_pending_background_subagent(&shell["pendingBackgroundTasks"], instance))
}

/// `assertLiveCaller`.
pub fn assert_live_caller(caller: &Caller, context: &Context) -> Result<(), Value> {
    let Some(shell) = &context.shell else {
        return Ok(());
    };
    let instance = caller
        .thread
        .as_ref()
        .map(|t| t.provider_instance_id.as_str());
    if is_live_caller_shell(shell, instance) {
        Ok(())
    } else {
        Err(failure(
            "parent_not_active",
            "The calling provider no longer owns an active thread run.",
        ))
    }
}

/// `writingCaller`: not a read-only client, a caller that exists and is live.
pub async fn writing_caller(state: &SharedState, caller: &Caller) -> Result<Context, Value> {
    refuse_read_only_client(caller)?;
    let context = load_caller(state, caller).await?;
    assert_live_caller(caller, &context)?;
    Ok(context)
}

const RUNTIME_MODES: [&str; 4] = [
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];

fn runtime_rank(mode: &str) -> usize {
    RUNTIME_MODES
        .iter()
        .position(|m| *m == mode)
        .unwrap_or(RUNTIME_MODES.len())
}

/// `isRuntimeModeAbove`.
pub fn runtime_mode_above(mode: &str, limit: &str) -> bool {
    runtime_rank(mode) > runtime_rank(limit)
}

/// `interactionModeRank`: plan, then default.
fn interaction_rank(mode: &str) -> u8 {
    u8::from(mode != "plan")
}

/// `assertTargetWithinLimits` (without peer links).
pub fn assert_target_within_limits(limits: &Limits, target: &Value) -> Result<(), Value> {
    let runtime = target["runtimeMode"].as_str().unwrap_or_default();
    let interaction = target["interactionMode"].as_str().unwrap_or_default();
    let code = if runtime_mode_above(runtime, &limits.runtime_mode) {
        Some("runtime_mode_escalation_denied")
    } else if interaction_rank(interaction) > interaction_rank(&limits.interaction_mode) {
        Some("interaction_mode_escalation_denied")
    } else {
        None
    };
    match code {
        None => Ok(()),
        Some(code) => Err(failure(
            code,
            &format!(
                "Thread \"{}\" runs in {runtime}/{interaction}, above this caller's {}/{} limit. For linked calls, this limit is also capped by the link's approved access. This call does not create an approval request. Have the user act directly in the target thread through an authorized client.",
                target["id"].as_str().unwrap_or_default(),
                limits.runtime_mode,
                limits.interaction_mode
            ),
        )),
    }
}

/// `writesThreads`' checks: a live writing caller, and each named other thread within its limits.
pub async fn writes_threads(
    state: &SharedState,
    caller: &Caller,
    threads: &[Option<&str>],
) -> Result<Context, Value> {
    let context = writing_caller(state, caller).await?;
    for thread_id in threads.iter().flatten() {
        if Some(*thread_id) == caller.thread.as_ref().map(|t| t.thread_id.as_str()) {
            continue;
        }
        if let Some(target) = shell(state, thread_id).await? {
            assert_target_within_limits(&context.limits, &target)?;
        }
    }
    Ok(context)
}

/// `required`: a field the chosen action needs.
pub fn required<'a>(args: &'a Value, name: &str) -> Result<&'a Value, Value> {
    match args.get(name) {
        None => Err(failure(
            "invalid_request",
            &format!("This action needs `{name}`."),
        )),
        Some(value) => Ok(value),
    }
}

/// `resolveThreadId` / `resolveProjectId`: the named one, else the caller's own.
pub fn target_thread(context: &Context, thread_id: Option<&str>) -> Result<String, Value> {
    match (thread_id, &context.shell) {
        (Some(id), _) => Ok(id.to_owned()),
        (None, Some(shell)) => Ok(shell["id"].as_str().unwrap_or_default().to_owned()),
        (None, None) => Err(failure(
            "target_required",
            "Pass threadId: this MCP client is not running inside a T3 thread.",
        )),
    }
}

/// `threadNotFound`, without link suggestions.
pub fn thread_not_found(caller: &Caller, message: &str) -> Value {
    let links_hint = if caller.client.as_ref().is_some_and(|c| c.linked) {
        ""
    } else {
        " Thread ids belong to one environment: for a thread on a linked one, find it with `t3_environment_links` and pass its `environmentId` to a tool that takes one."
    };
    failure("thread_not_found", &format!("{message}{links_hint}"))
}

/// `mcp:<uuid>`, a fresh command id.
pub fn new_command_id() -> String {
    format!("mcp:{}", uuid::Uuid::new_v4())
}

/// `{ sequence }`.
pub fn sequence(sequence: i64) -> Value {
    json!({ "sequence": sequence })
}
