//! The orchestration toolkits (`apps/server/src/mcp/toolkits/*/handlers.ts`): what a tool call
//! does once `/mcp` has admitted the caller and checked its arguments.

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};

use super::{Caller, ToolOutput, ToolResult, Toolkit};
use crate::SharedState;

pub mod access;
pub mod attachment;
pub mod capabilities;
pub mod create;
pub mod delegate;
pub mod environment;
mod fallback_model;
pub mod feedback;
pub mod forwarded;
pub mod handoff;
pub mod html;
pub mod issues;
pub mod launch;
pub mod modes;
pub mod organize;
pub mod pr_create;
pub mod pr_forge;
pub mod pr_guides;
pub mod pr_watch;
pub mod preview;
mod preview_tabs;
pub mod project;
pub mod project_clone;
pub mod project_write;
pub mod pull_requests;
pub mod read;
pub mod scheduled;
pub mod search;
pub mod secret;
pub mod send;
pub mod theme;
pub mod thread_handoff;
pub mod thread_import;
pub mod threads;
pub mod transfer;
pub mod worktree;
pub mod writes;

/// State the toolkits keep between calls.
#[derive(Default)]
pub struct ToolState {
    pub scheduled: crate::scheduled_tasks::ScheduledTasks,
}

pub const TOOLKIT: Toolkit = Toolkit {
    tools: Vec::new,
    enabled: |_| true,
    call,
};

/// `OrchestratorMcpFailure`.
pub fn failure(code: &str, message: &str) -> Value {
    json!({"_tag": "OrchestratorMcpFailure", "code": code, "message": message})
}

pub(crate) fn ok(value: Value) -> ToolResult {
    Ok(ToolOutput::Json(value))
}

fn call<'a>(
    state: &'a SharedState,
    caller: &'a Caller,
    name: &'a str,
    args: Value,
) -> BoxFuture<'a, Option<ToolResult>> {
    async move {
        let string = |key: &str| args.get(key).and_then(Value::as_str).map(str::to_owned);
        Some(match name {
            "tool_search" => search::search(state, caller, &string("query").unwrap_or_default()),
            "t3_thread_list" => threads::list(state, caller, &args).await,
            "t3_thread_search" => threads::search(state, caller, &args).await,
            "t3_thread_read" => read::read(state, caller, &args).await,
            "t3_thread_launch" => launch::launch(state, caller, &args).await,
            "t3_project_list" => project::list(state, caller, &args).await,
            "t3_project_read" => project::read(state, caller, &args).await,
            "t3_thread_group" => threads::group(state, caller, &args).await,
            "send_to_user" => threads::send_to_user(state, caller, &args).await,
            "t3_worktree_list" => worktree::list(state, caller, &args).await,
            "t3_worktree_status" => worktree::status(state, caller).await,
            "orchestrator_capabilities" => capabilities::capabilities(state, caller, &args).await,
            "t3_pending_request" => threads::pending_request(state, caller, &args).await,
            "t3_queue" => threads::queue(state, caller, &args).await,
            "t3_thread_configure" => threads::configure(state, caller, &args).await,
            "t3_thread_interrupt" => threads::interrupt(state, caller, &args).await,
            "t3_thread_force_stop" => threads::force_stop(state, caller, &args).await,
            "t3_workflow_stop" => threads::workflow_stop(state, caller, &args).await,
            "t3_workflow" => crate::workflows::tool(state, caller, &args)
                .await
                .map(ToolOutput::Json),
            "t3_background_wait" => threads::background_wait(state, caller, &args).await,
            "t3_feedback" => feedback::submit(state, caller, &args).await,
            "request_secret" => secret::request(state, caller, &args).await,
            "t3_thread_handoff" => thread_handoff::propose(state, caller, &args).await,
            "t3_preview_list" => preview_tabs::list(state, caller, &args).await,
            "t3_preview_close" => preview_tabs::close(state, caller, &args).await,
            "preview_snapshot" => preview::snapshot(state, caller, &args).await,
            name if name.starts_with("preview_") => preview::call(state, caller, name, &args).await,
            "html_preview" => html::preview(state, caller, &args).await,
            "html_render" => html::render(state, caller, &args).await,
            "t3_thread_organize" => organize::organize(state, caller, &args).await,
            "t3_thread_update" => organize::update(state, caller, &args).await,
            "t3_thread_send" => send::send(state, caller, &args).await,
            "t3_thread_wait" => send::wait(state, caller, &args).await,
            "delegate_task" => delegate::delegate(state, caller, &args).await,
            "task_status" => delegate::status(state, caller, &args).await,
            "task_cancel" => delegate::cancel(state, caller, &args).await,
            "create_threads" => create::create(state, caller, &args).await,
            "t3_submit_output" => create::submit_output(state, caller, &args).await,
            "schedule_task" => scheduled::schedule(state, caller, &args).await,
            "list_scheduled_tasks" => scheduled::list(state, caller, &args).await,
            "delete_scheduled_task" => scheduled::delete(state, caller, &args).await,
            "run_scheduled_task_now" => scheduled::run_now(state, caller, &args).await,
            "list_issues" => issues::list_issues(state, caller, &args).await,
            "read_issue" => issues::read_issue(state, caller, &args).await,
            "create_issue" => issues::create_issue(state, caller, &args).await,
            "comment_on_issue" => issues::comment_on_issue(state, caller, &args).await,
            "set_issue_state" => issues::set_issue_state(state, caller, &args).await,
            "link_issue" => issues::link_issue(state, caller, &args).await,
            "unlink_issue" => issues::unlink_issue(state, caller, &args).await,
            "list_thread_issues" => issues::list_thread_issues(state, caller, &args).await,
            "link_pull_request" => pull_requests::link_pull_request(state, caller, &args).await,
            "link_pull_requests" => pull_requests::link_pull_requests(state, caller, &args).await,
            "unlink_pull_request" => pull_requests::unlink_pull_request(state, caller, &args).await,
            "unlink_pull_requests" => {
                pull_requests::unlink_pull_requests(state, caller, &args).await
            }
            "list_thread_pull_requests" => {
                pull_requests::list_thread_pull_requests(state, caller, &args).await
            }
            "pull_request_list" => pull_requests::pull_request_list(state, caller, &args).await,
            "read_pull_request_guide" => {
                pull_requests::read_pull_request_guide(state, caller, &args).await
            }
            "pull_request_read" => pr_forge::pull_request_read(state, caller, &args).await,
            "pull_request_update" => pr_forge::pull_request_update(state, caller, &args).await,
            "pull_request_respond" => pr_forge::pull_request_respond(state, caller, &args).await,
            "pull_request_review" => pr_forge::pull_request_review(state, caller, &args).await,
            "pull_request_merge" => pr_forge::pull_request_merge(state, caller, &args).await,
            "ci_logs" => pr_forge::ci_logs(state, caller, &args).await,
            "ci_rerun" => pr_forge::ci_rerun(state, caller, &args).await,
            "watch_pull_request" => pr_watch::watch_pull_request(state, caller, &args).await,
            "pull_request_create" => pr_create::pull_request_create(state, caller, &args).await,
            "write_pull_request_guides" => {
                pr_guides::write_pull_request_guides(state, caller, &args).await
            }
            "unwatch_pull_request" => pr_watch::unwatch_pull_request(state, caller, &args).await,
            _ => return environment_tools(state, caller, name, &args).await,
        })
    }
    .boxed()
}

/// The project, environment, theme and attachment tools.
async fn environment_tools(
    state: &SharedState,
    caller: &Caller,
    name: &str,
    args: &Value,
) -> Option<ToolResult> {
    Some(match name {
        "t3_theme_read" => theme::read(state, args).await,
        "t3_theme_set" => theme::set(state, caller, args).await,
        "t3_environment_read" => environment::read(state, caller).await,
        "t3_environment_preferences_update" => {
            environment::update_preferences(state, caller, args).await
        }
        "t3_mcp_servers_read" => environment::read_servers(state, caller, args).await,
        "t3_mcp_server_update" => environment::update_server(state, caller, args).await,
        "t3_environment_links" => environment::links(state, caller).await,
        "t3_environment_link" => environment::link(state, caller, args).await,
        "t3_environment_unlink" => environment::unlink(state, caller, args).await,
        "t3_attachment_prepare_upload" => attachment::prepare_upload(state, caller, args).await,
        "t3_attachment_discard" => attachment::discard(state, caller, args).await,
        "t3_thread_send_attachments" => attachment::send(state, caller, args).await,
        "t3_project_create" => project_write::create(state, caller, args).await,
        "t3_project_update" => project_write::update(state, caller, args).await,
        "t3_project_delete" => project_write::delete(state, caller, args).await,
        "t3_project_clone" => project_clone::clone(state, caller, args).await,
        "t3_thread_transfer" => transfer::transfer(state, caller, args).await,
        "t3_worktree_handoff" => handoff::handoff(state, caller, args).await,
        "t3_thread_import" => thread_import::import(state, caller, args).await,
        _ => return None,
    })
}
