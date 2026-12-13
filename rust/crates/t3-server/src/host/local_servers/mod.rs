//! Discovered local servers (placeholder until the port lands).

use serde_json::Value;

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;

/// Handles `subscribeDiscoveredLocalServers`.
pub async fn dispatch(
    _state: &SharedState,
    _session: &Session,
    _tag: &str,
    _payload: &Value,
) -> Option<Reply> {
    None
}
