//! `t3_project_clone` (`SourceControlRepositoryService.cloneRepository`): clones a repository into
//! a new or empty folder. Agents' calls have no clone deadline.

use serde_json::Value;

use super::{failure, ok, writes};
use crate::SharedState;
use crate::forge::repository::{CloneOptions, clone_repository};
use crate::mcp::{Caller, ToolResult};

pub async fn clone(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_writer(state, caller).await?;
    // Agents' MCP calls have their own long budget, and an aborted call drops (kills) git.
    let options = CloneOptions {
        no_deadline: true,
        ..CloneOptions::default()
    };
    match clone_repository(state, args, &options).await {
        Ok(result) => ok(result),
        Err(error) => Err(failure(
            "orchestration_error",
            error["detail"].as_str().unwrap_or_default(),
        )),
    }
}
