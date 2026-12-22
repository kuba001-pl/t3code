//! `HandoffImport`: the checkout a handed-off thread works in here, from its uploaded bundle.

use serde_json::Value;

use super::apply::{self, Undo};
use crate::SharedState;
use crate::host::assets::store;
use crate::mcp::tools::{attachment, failure};
use crate::orchestration::str_field;
use crate::workspace::known;
use crate::workspace::paths;

pub struct Request {
    pub repo_root: String,
    pub handoff_id: String,
    pub upload_owner: String,
    pub fenced: bool,
    pub bundle: Value,
    pub subagent_branches: Vec<(String, String)>,
}

/// A checkout made for an import; `undo` takes it back when the thread is not written.
pub struct Workspace {
    pub worktree_path: String,
    pub branch: Option<String>,
    pub undo: Undo,
}

fn invalid(message: &str) -> Value {
    failure("invalid_request", message)
}

/// Applies the bundle in a new worktree of the project. The upload is spent either way.
pub async fn apply_bundle(state: &SharedState, request: &Request) -> Result<Workspace, Value> {
    let id = str_field(&request.bundle, "attachmentId").unwrap_or_default();
    if store::thread_segment(id).as_deref() != Some(store::PENDING_SEGMENT) {
        return Err(invalid(
            "The bundle must be a pending upload from t3_attachment_prepare_upload.",
        ));
    }
    if !attachment::owns_upload(id, &request.upload_owner) {
        return Err(invalid(
            "Only the caller that prepared a pending upload can import it.",
        ));
    }
    let Some(bundle_path) = store::resolve_by_id(&state.config.attachments_dir(), id) else {
        return Err(invalid("The bundle upload was not found. Upload it again."));
    };
    let applied = apply_upload(state, request, &bundle_path.to_string_lossy()).await;
    attachment::drop_upload(state, id).await;
    applied
}

async fn apply_upload(
    state: &SharedState,
    request: &Request,
    bundle_path: &str,
) -> Result<Workspace, Value> {
    let settings = crate::server_config::read_settings(&state.config.settings_path());
    let setting = settings
        .get("worktreesDirectory")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let default_dir = known::default_worktrees_dir(state);
    let Some(parent) = known::resolve_worktrees_directory(setting, &default_dir) else {
        return Err(invalid(
            "This environment's worktree location is not usable. Fix it in Settings → Storage.",
        ));
    };
    let bundle = |key: &str| str_field(&request.bundle, key).map(str::to_owned);
    let branch = bundle("branch");
    // Thread worktree paths are stored trimmed, so the folder must not end in whitespace the
    // branch keeps. A branch of spaces and a dot would name the parent itself.
    let folder = branch.as_deref().unwrap_or_default().replace('/', "-");
    let name = match folder.trim() {
        "" | "." => format!("handoff-{}", request.handoff_id),
        name => name.to_owned(),
    };
    let preferred = paths::join(&[&parent, &paths::basename(&request.repo_root), &name]);
    // An earlier move of the same branch may still have its checkout there.
    let worktree_path = if std::path::Path::new(&preferred)
        .try_exists()
        .unwrap_or(true)
    {
        let short: String = request.handoff_id.chars().take(8).collect();
        format!("{preferred}-{short}")
    } else {
        preferred
    };
    let input = apply::Input {
        repo_root: request.repo_root.clone(),
        worktree_path,
        handoff_id: request.handoff_id.clone(),
        bundle_path: bundle_path.to_owned(),
        branch,
        tip: bundle("tip").unwrap_or_default(),
        snapshot: bundle("snapshot").unwrap_or_default(),
        submodules: crate::vcs::worktree_submodules(state, &request.repo_root).await,
        fenced: request.fenced,
        extras: request.subagent_branches.clone(),
    };
    let (branch, undo) = apply::apply(&input)
        .await
        .map_err(|error| invalid(&error.message))?;
    Ok(Workspace {
        worktree_path: input.worktree_path,
        branch,
        undo,
    })
}
