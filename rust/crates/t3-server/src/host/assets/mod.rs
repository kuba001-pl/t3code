//! Assets and attachments (placeholder until the port lands).

use axum::Router;
use serde_json::Value;

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;

/// Handles `assets.*` / `attachments.*` RPCs.
pub async fn dispatch(
    _state: &SharedState,
    _session: &Session,
    _tag: &str,
    _payload: &Value,
) -> Option<Reply> {
    None
}

/// The asset and attachment upload HTTP routes.
pub fn routes() -> Router<SharedState> {
    Router::new()
}
