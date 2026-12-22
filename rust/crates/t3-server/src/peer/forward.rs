//! `PeerForwarding` and `McpToolAccess.routed`: runs T3's MCP tools in a linked environment for
//! an agent here. The tool's own rule checks the agent here first; the linked environment then
//! holds the call to the link's access, narrowed to the agent's modes.

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::client::{self, Call, Sender};
use crate::SharedState;
use crate::mcp::Caller;
use crate::mcp::tools::access;
use crate::mcp::tools::{failure, modes, send, writes};

/// The largest position a cursor takes (`Number.MAX_SAFE_INTEGER`).
const NEWEST: i64 = 9_007_199_254_740_991;

/// What an agent hears when it names another machine while a managed policy turns links off.
pub fn links_off() -> Value {
    failure(
        "capability_denied",
        "Linked environments is turned off on this machine by its organization's policy, so no tool can act on another machine. Leave out environmentId to work here.",
    )
}

/// The caller's own limits and thread, which travel with every forwarded call: the peer sees
/// only the link's credential. Work a link started never uses this environment's links, since
/// the peer would see this environment's session instead of that link, and its fence could not
/// hold.
async fn forwarding_caller(state: &SharedState, caller: &Caller) -> Result<access::Context, Value> {
    let context = access::read_caller(state, caller).await?;
    access::assert_not_linked(caller, &context, "use this environment's links")?;
    Ok(context)
}

/// Every caller here reaches the peer as the one link session, so a retry key is scoped to its
/// caller before it leaves.
fn scoped_request_id(namespace: &str, client_request_id: &str) -> String {
    let digest = Sha256::digest(format!("{namespace}\n{client_request_id}").as_bytes());
    format!("fwd:{}", crate::host::assets::store::hex(&digest))
}

/// The linked environment refuses a mode above the link's access too, but as broader than the
/// parent's, which misleads when the parent here is broader. A read-only or expired link is left
/// to say so itself.
async fn assert_within_link_access(
    state: &SharedState,
    environment_id: &str,
    requested: Option<&str>,
) -> Result<(), Value> {
    let Some(requested) = requested else {
        return Ok(());
    };
    let link = super::get(state, environment_id)
        .await
        .map_err(|error| failure("orchestration_error", &error.message))?;
    match link {
        Some(link)
            if !link.expired()
                && link.access != "read-only"
                && access::runtime_mode_above(requested, &link.access) =>
        {
            Err(failure(
                "runtime_mode_escalation_denied",
                &format!(
                    "Linked environment \"{}\" was linked with {access} access, so work there cannot run in {requested}. Omit runtimeMode to run it at a mode up to {access}, or link it again with broader access.",
                    link.label,
                    access = link.access
                ),
            ))
        }
        _ => Ok(()),
    }
}

/// `forward`: one call as this caller, whatever a policy says about starting new ones.
pub async fn forward(
    state: &SharedState,
    caller: &Caller,
    tool: &str,
    environment_id: &str,
    mut arguments: Map<String, Value>,
) -> Result<Value, Value> {
    let context = forwarding_caller(state, caller).await?;
    arguments.remove("environmentId");
    assert_within_link_access(
        state,
        environment_id,
        arguments.get("runtimeMode").and_then(Value::as_str),
    )
    .await?;
    // A pending upload lives here, so it cannot go with the call.
    if arguments
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|attachments| !attachments.is_empty())
    {
        return Err(failure(
            "invalid_request",
            "A launch in a linked environment cannot carry attachments yet.",
        ));
    }
    if let Some(Value::String(id)) = arguments.get_mut("clientRequestId") {
        *id = scoped_request_id(&caller.request_namespace(), id);
    }
    // So a message sent there names the thread that sent it, even to a client that cannot reach
    // here.
    let sender = context.shell.as_ref().map(|shell| Sender {
        environment_id: state.environment_id.clone(),
        thread_id: shell["id"].as_str().unwrap_or_default().to_owned(),
        title: shell["title"].as_str().unwrap_or_default().to_owned(),
    });
    client::call(
        state,
        Call {
            environment_id,
            tool,
            arguments: Value::Object(arguments),
            limits: context.limits,
            sender,
        },
    )
    .await
}

/// Whether an older peer refused `beforePosition` while checking the parameters.
fn refuses_before_position(refusal: &Value) -> bool {
    refusal["code"] == "invalid_request"
        && refusal["message"].as_str().is_some_and(|message| {
            message
                .strip_prefix("Invalid parameters for tool 't3_thread_read': Unknown argument")
                .and_then(|rest| rest.split_once(". Accepted arguments: "))
                .is_some_and(|(unknown, _)| unknown.contains("\"beforePosition\""))
        })
}

/// `PeerForwarding.call`: runs `tool` in the linked environment.
pub async fn call(
    state: &SharedState,
    caller: &Caller,
    tool: &str,
    environment_id: &str,
    mut arguments: Map<String, Value>,
) -> Result<Value, Value> {
    if !caller.flags.linked_environments {
        return Err(links_off());
    }
    if tool == "t3_thread_wait" {
        let timeout = send::wait_timeout(arguments.get("timeoutMs"))?;
        arguments.insert("timeoutMs".into(), json!(timeout));
    }
    // Older peers page some cursorless reads forward; ask for the newest page, as a read here
    // gets.
    let cursorless = tool == "t3_thread_read"
        && !arguments.contains_key("afterPosition")
        && !arguments.contains_key("beforePosition");
    if cursorless {
        let mut newest = arguments.clone();
        newest.insert("beforePosition".into(), json!(NEWEST));
        match forward(state, caller, tool, environment_id, newest).await {
            Err(refusal) if refuses_before_position(&refusal) => {}
            answer => return answer,
        }
    }
    forward(state, caller, tool, environment_id, arguments).await
}

/// `PeerForwarding.links`: the environments this one links to, as an agent sees them.
pub async fn links(state: &SharedState, caller: &Caller) -> Result<Value, Value> {
    forwarding_caller(state, caller).await?;
    if !caller.flags.linked_environments {
        return Err(links_off());
    }
    let listed = super::list(state)
        .await
        .map_err(|error| failure("orchestration_error", &error.message))?;
    let links: Vec<Value> = listed
        .iter()
        .map(|link| {
            json!({
                "environmentId": link["environmentId"],
                "label": link["label"],
                "status": link["status"],
                "access": link["access"],
                "expiresAt": link["expiresAt"],
                "lastError": link["lastError"],
            })
        })
        .collect();
    Ok(json!({
        "environmentId": state.environment_id,
        "links": links,
        "notListed": "Not listed: not linked yet. Call t3_environment_link with a hint from the user's words.",
    }))
}

/// How a tool's own rule checks a caller here before its call goes to a linked environment
/// (`remoteCheckOf`).
enum LocalCheck {
    Reads,
    Writes,
    WritesHere,
    Environment,
    Starts,
}

fn local_check(tool: &str, arguments: &Map<String, Value>) -> LocalCheck {
    use LocalCheck::{Environment, Reads, Starts, Writes, WritesHere};
    let action = arguments.get("action").and_then(Value::as_str);
    match tool {
        "schedule_task" if !arguments.contains_key("scheduledTaskId") => Starts,
        "schedule_task" | "delete_scheduled_task" => Writes,
        "t3_thread_launch" => Starts,
        "run_scheduled_task_now"
        | "t3_project_create"
        | "t3_project_update"
        | "t3_project_delete"
        | "t3_project_clone"
        | "t3_environment_preferences_update"
        | "t3_mcp_server_update" => Environment,
        "t3_thread_transfer" if action != Some("status") => WritesHere,
        "t3_thread_configure" if arguments.contains_key("modelSelection") => WritesHere,
        "t3_pending_request" if action == Some("respond") => WritesHere,
        "t3_queue" if !matches!(action, Some("list" | "read")) => WritesHere,
        "t3_workflow_stop"
        | "t3_thread_update"
        | "t3_thread_send"
        | "t3_thread_interrupt"
        | "t3_thread_force_stop"
        | "t3_thread_organize"
        | "t3_thread_group"
        | "link_pull_request"
        | "link_pull_requests"
        | "unlink_pull_request"
        | "unlink_pull_requests"
        | "watch_pull_request"
        | "unwatch_pull_request"
        | "write_pull_request_guides"
        | "pull_request_create"
        | "pull_request_update"
        | "pull_request_respond"
        | "pull_request_review"
        | "pull_request_merge"
        | "ci_rerun" => WritesHere,
        _ => Reads,
    }
}

/// A tool call naming another environment: checks the caller here as the tool itself would, then
/// runs it there.
pub async fn route(
    state: &SharedState,
    caller: &Caller,
    tool: &str,
    environment_id: &str,
    arguments: Map<String, Value>,
) -> Result<Value, Value> {
    if !caller.flags.linked_environments {
        return Err(links_off());
    }
    match local_check(tool, &arguments) {
        LocalCheck::Reads => {}
        LocalCheck::Writes => {
            writes::orchestrating_caller(state, caller).await?;
        }
        LocalCheck::WritesHere => {
            access::writing_caller(state, caller).await?;
        }
        LocalCheck::Environment => {
            writes::environment_forwarder(state, caller).await?;
        }
        LocalCheck::Starts => {
            let context = access::writing_caller(state, caller).await?;
            let asked = |key: &str| arguments.get(key).and_then(Value::as_str);
            modes::resolve_runtime_mode(&context.limits.runtime_mode, asked("runtimeMode"), None)?;
            modes::resolve_interaction_mode(
                &context.limits.interaction_mode,
                asked("interactionMode"),
            )?;
        }
    }
    call(state, caller, tool, environment_id, arguments).await
}
