//! Tranche (b) entry point: review, pull requests, issues, issue trackers, source control
//! repositories and project clones (`apps/server/src/{review,pullRequest,issue,sourceControl}`
//! over the `packages/source-control-*` forge providers).

pub mod changed_files;
pub mod enrichment;
pub mod git_pull_requests;
pub mod github;
pub mod identity;
pub mod issue_trackers;
pub mod issues;
pub mod kinds;
pub mod merge_message;
pub mod pr_actions;
pub mod pr_activity;
pub mod pr_checks;
pub mod pr_detail;
pub mod pr_details;
pub mod pr_diff;
pub mod pr_dispatch;
pub mod pr_linked;
pub mod pr_list;
pub mod pr_reads;
pub mod pr_stack_actions;
pub mod pr_sync;
pub mod pr_thread;
pub mod pr_watch_eval;
pub mod pr_watch_reactor;
pub mod pr_workflows;
pub mod pr_writes;
pub mod project_clone;
pub mod pull_requests;
pub mod remote;
pub mod repository;
pub mod shell_commands;
pub mod sign_in;
pub mod source_control;
pub mod thread_branch_prs;

use serde_json::Value;

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;

/// A required `NonBlankString` field.
pub fn non_blank_string<'a>(payload: &'a Value, key: &str) -> Result<&'a str, Reply> {
    let value = crate::workspace::wire::str_field(payload, key)?;
    if value.trim().is_empty() {
        return Err(crate::workspace::wire::die(format!(
            "Expected a non-blank string\n  at [\"{key}\"]"
        )));
    }
    Ok(value)
}

/// `String.prototype.normalize("NFC")`.
pub fn nfc(text: &str) -> String {
    icu_normalizer::ComposingNormalizerBorrowed::new_nfc()
        .normalize(text)
        .into_owned()
}

/// The server settings the forge reads credentials and host choices from.
pub fn settings(state: &SharedState) -> Value {
    Value::Object(crate::server_config::read_settings(
        &state.config.settings_path(),
    ))
}

/// Handles `tag` if it belongs to this tranche.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    if let Some(reply) = crate::review::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = git_pull_requests::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = issues::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = pr_dispatch::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = pull_requests::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = source_control::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    if let Some(reply) = sign_in::dispatch(state, session, tag, payload).await {
        return Some(reply);
    }
    issue_trackers::dispatch(state, session, tag, payload).await
}
