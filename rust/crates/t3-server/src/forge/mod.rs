//! Tranche (b) entry point: review, pull requests, issues, issue trackers, source control
//! repositories and project clones (`apps/server/src/{review,pullRequest,issue,sourceControl}`
//! over the `packages/source-control-*` forge providers).

use serde_json::Value;

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;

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
    None
}
