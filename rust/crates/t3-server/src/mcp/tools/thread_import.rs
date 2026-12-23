//! `t3_thread_import` and `ThreadImportService`: the receiving half of a move. The thread's id
//! derives from the source thread and the handoff, so a retried import returns the first one's
//! thread.

use std::sync::LazyLock;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::access;
use super::attachment;
use super::launch::project_worktree_path;
use super::modes::{
    provider_option_descriptors, refuse_agent_mode_pick, resolve_interaction_mode,
    resolve_runtime_mode,
};
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};
use crate::orchestration::imported_history::{self, event, message_events};
use crate::orchestration::sink::Event;
use crate::orchestration::{mutations, str_field};
use crate::peer::handoff::{KeyedLocks, import};
use crate::server_config;

const PREFIX: &str = "thread-import:v1";

fn invalid(message: &str) -> Value {
    failure("invalid_request", message)
}

struct Import {
    args: Value,
    runtime_mode: String,
    interaction_mode: String,
    link_origin: Option<Value>,
    worktree_path: Option<String>,
    group: Option<Value>,
    bundle: Option<import::Request>,
}

pub async fn import(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let text = |key: &str| str_field(args, key);
    let context = access::writing_caller(state, caller).await?;
    let runtime_mode =
        resolve_runtime_mode(&context.limits.runtime_mode, text("runtimeMode"), None)?;
    let interaction_mode =
        resolve_interaction_mode(&context.limits.interaction_mode, text("interactionMode"))?;
    let link_origin = access::link_origin(caller, &context);
    if !caller.client.as_ref().is_some_and(|client| client.linked) {
        return Err(failure(
            "capability_denied",
            "Only a linked environment moving a thread here can import one.",
        ));
    }
    let undated = |message: &Value| {
        str_field(message, "createdAt")
            .and_then(crate::time::parse_iso)
            .is_none()
    };
    if args["messages"]
        .as_array()
        .is_some_and(|messages| messages.iter().any(undated))
    {
        return Err(invalid("Every message needs a createdAt that is a date."));
    }
    access::read_caller(state, caller).await?;
    let project = super::project::project_row(state, text("projectId").unwrap_or_default())
        .await?
        .ok_or_else(|| invalid("The project was not found."))?;
    let root = str_field(&project, "workspaceRoot").unwrap_or_default();
    let bundle = args.get("bundle").filter(|bundle| bundle.is_object());
    let subagent_branches: Vec<(String, String)> = args["subagentBranches"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|sent| {
            let field = |key: &str| str_field(sent, key).unwrap_or_default().to_owned();
            (field("branch"), field("commit"))
        })
        .collect();
    if !subagent_branches.is_empty() && bundle.is_none() {
        return Err(invalid("Subagent branches require a Git bundle."));
    }
    if text("worktreePath").is_some() && bundle.is_some() {
        return Err(invalid(
            "A bundle lands in a new worktree; omit worktreePath.",
        ));
    }
    let worktree_path = match text("worktreePath") {
        Some(path) => Some(project_worktree_path(root, path).await?),
        None => None,
    };
    let selection = &args["modelSelection"];
    let instance = str_field(selection, "instanceId").unwrap_or_default();
    let settings = server_config::read_settings(&state.config.settings_path());
    let providers = server_config::read_providers(&state.config.caches_dir(), &settings);
    let provider = providers.iter().find(|p| p["instanceId"] == instance);
    refuse_agent_mode_pick(
        &runtime_mode,
        selection.get("options"),
        &provider_option_descriptors(provider),
        None,
    )?;
    // A mode this provider does not offer steps down, so the thread shows what it runs in.
    let supported: Vec<Value> = provider
        .and_then(|p| p["supportedRuntimeModes"].as_array())
        .cloned()
        .unwrap_or_default();
    let import = Import {
        runtime_mode: resolve_runtime_mode(&runtime_mode, None, Some((instance, &supported)))?,
        interaction_mode,
        worktree_path,
        // A moved thread keeps its group only where Thread groups is on.
        group: args
            .get("group")
            .filter(|group| caller.flags.thread_groups && !group.is_null())
            .cloned(),
        bundle: bundle.map(|bundle| import::Request {
            repo_root: root.to_owned(),
            handoff_id: str_field(&args["source"], "handoffId")
                .unwrap_or_default()
                .to_owned(),
            upload_owner: attachment::upload_owner(caller),
            fenced: link_origin.as_ref().is_some_and(access::is_fenced),
            bundle: bundle.clone(),
            subagent_branches,
        }),
        link_origin,
        args: args.clone(),
    };
    // A sender that stops waiting must not leave the checkout without its thread.
    let state = state.clone();
    tokio::spawn(async move { import_thread(&state, &import).await })
        .await
        .map_err(|_| access::unavailable())?
        .and_then(ok)
}

fn imported_thread_id(source: &Value) -> String {
    let field = |key: &str| str_field(source, key).unwrap_or_default();
    let named = format!(
        "{}\n{}\n{}",
        field("environmentId"),
        field("threadId"),
        field("handoffId")
    );
    let digest = crate::host::assets::store::hex(&Sha256::digest(named.as_bytes()));
    format!("thread:import:{}", &digest[..32])
}

async fn import_thread(state: &SharedState, import: &Import) -> Result<Value, Value> {
    static IMPORTS: LazyLock<KeyedLocks> = LazyLock::new(KeyedLocks::default);
    let thread_id = imported_thread_id(&import.args["source"]);
    let project_id = &import.args["projectId"];
    let created = {
        let lock = IMPORTS.get(&thread_id);
        let _guard = lock.lock().await;
        let landed = match access::shell(state, &thread_id).await? {
            Some(existing) => Some(existing),
            None => create(state, import, &thread_id).await?,
        };
        // A retry, or the loser of a race, continues the thread only as the import that made it.
        if let Some(landed) = &landed {
            if landed["projectId"] != *project_id {
                return Err(invalid(&format!(
                    "This handoff was already imported into another project ({}).",
                    str_field(landed, "projectId").unwrap_or_default()
                )));
            }
            let session = |origin: Option<&Value>| {
                origin
                    .and_then(|origin| str_field(origin, "sessionId"))
                    .map(str::to_owned)
            };
            if session(landed.get("linkOrigin")) != session(import.link_origin.as_ref()) {
                return Err(invalid(
                    "This handoff was already imported over another link.",
                ));
            }
        }
        landed.is_none()
    };
    let run_id = continue_there(state, import, &thread_id).await;
    Ok(json!({
        "threadId": thread_id,
        "projectId": project_id,
        "created": created,
        "runId": run_id,
    }))
}

/// Writes the thread and its history. `Some` is the thread another write put there first.
async fn create(
    state: &SharedState,
    import: &Import,
    thread_id: &str,
) -> Result<Option<Value>, Value> {
    let workspace = match &import.bundle {
        Some(request) => Some(import::apply_bundle(state, request).await?),
        None => None,
    };
    let args = &import.args;
    let now = crate::time::now_iso();
    let (branch, worktree_path) = match &workspace {
        Some(workspace) => (json!(workspace.branch), json!(workspace.worktree_path)),
        None => (args["branch"].clone(), json!(import.worktree_path)),
    };
    let instance = &args["modelSelection"]["instanceId"];
    let mut thread = json!({
        "createdBy": "agent",
        "creationSource": "mcp",
        "id": thread_id,
        "projectId": args["projectId"],
        "title": args["title"],
        "providerInstanceId": instance,
        "modelSelection": args["modelSelection"],
        "runtimeMode": import.runtime_mode,
        "interactionMode": import.interaction_mode,
        "branch": branch,
        "worktreePath": worktree_path,
        "linkedPullRequest": null,
        "branchPullRequest": null,
        "activeProviderThreadId": null,
        "historyOrigin": "v1_import",
        "lineage": {
            "parentThreadId": null, "relationshipToParent": null, "rootThreadId": thread_id,
        },
        "forkedFrom": null,
        "createdAt": now,
        "updatedAt": now,
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "unsettledAt": null,
        "snoozedUntil": null,
        "snoozedAt": null,
        "pinnedAt": null,
        "pinOrderKey": null,
        "activeOrderKey": null,
        "lastVisitedAt": null,
        "deletedAt": null,
    });
    if let Some(group) = &import.group {
        thread["group"] = group.clone();
    }
    if let Some(request) = &import.bundle
        && !request.subagent_branches.is_empty()
    {
        let names: Vec<&String> = request.subagent_branches.iter().map(|(b, _)| b).collect();
        thread["movedSubagentBranches"] = json!(names);
    }
    if let Some(origin) = &import.link_origin {
        thread["linkOrigin"] = origin.clone();
    }
    let mut events: Vec<Event> = vec![
        event(
            format!("{PREFIX}:thread:{thread_id}:created"),
            thread_id,
            "thread.created",
            &now,
            mutations::canonical_thread(thread),
        )
        .instance(instance.as_str()),
    ];
    for (index, message) in args["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let field = |key: &str| str_field(message, key).unwrap_or_default();
        events.extend(message_events(
            PREFIX,
            thread_id,
            index,
            &imported_history::Message {
                role: field("role"),
                text: field("text"),
                at: &crate::time::normalize_iso(field("createdAt")),
            },
        ));
    }
    let Err(error) = state.orchestrator.engine.write(events, Vec::new()).await else {
        return Ok(None);
    };
    // A concurrent retry may have written the same events first.
    if let Some(raced) = access::shell(state, thread_id).await? {
        return Ok(Some(raced));
    }
    eprintln!("thread import: {thread_id} was not written: {error}");
    // The checkout was made for a thread that now does not exist.
    if let Some(workspace) = workspace {
        workspace.undo.run().await;
    }
    Err(failure(
        "orchestration_error",
        "The thread could not be imported.",
    ))
}

/// Sends the continuation prompt once; a retry replays the same command. The thread already
/// exists, so the import holds even if its first run could not start.
async fn continue_there(state: &SharedState, import: &Import, thread_id: &str) -> Value {
    let args = &import.args;
    let Some(prompt) = str_field(args, "continuationPrompt") else {
        return Value::Null;
    };
    let message_id = format!("{thread_id}:continue");
    let failed = |message: &str| {
        eprintln!("thread import: {thread_id} did not continue: {message}");
        Value::Null
    };
    // The user here may have raised the thread's modes since it was imported.
    let held = match access::shell(state, thread_id).await {
        Ok(Some(thread)) => access::modes_within(
            &thread,
            &access::Limits {
                runtime_mode: import.runtime_mode.clone(),
                interaction_mode: import.interaction_mode.clone(),
            },
        ),
        _ => false,
    };
    if !held {
        return failed("its modes are above the ones it was imported with");
    }
    let source = &args["source"];
    let sent = state
        .orchestrator
        .dispatch_json(json!({
            "type": "message.dispatch",
            "commandId": format!("command:thread-import:{thread_id}:continue"),
            "threadId": thread_id,
            "messageId": message_id,
            "linkedSender": {
                "environmentId": source["environmentId"],
                "threadId": source["threadId"],
                "title": args["title"],
            },
            "text": prompt,
            "attachments": [],
            "modelSelection": args["modelSelection"],
            "dispatchMode": {"type": "start_immediately"},
            "createdBy": "agent",
            "creationSource": "mcp",
        }))
        .await;
    if let Err(error) = sent {
        return failed(&error.to_string());
    }
    let runs = super::delegate::read_runs(state, thread_id)
        .await
        .unwrap_or_default();
    runs.iter()
        .find(|run| run["userMessageId"] == message_id.as_str())
        .map_or(Value::Null, |run| run["id"].clone())
}
