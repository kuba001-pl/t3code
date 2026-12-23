//! Browser tabs of threads (`preview.*`, `subscribePreviewEvents`), in the clients or in the
//! browser this server runs.

mod decode;
mod profiles;
mod sessions;

pub(crate) use sessions::in_schema_order;
mod url;

use serde_json::Value;

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use crate::workspace::wire::{die, fail, require, success};

pub use decode::viewport;
pub use profiles::{Profiles, folder_name as profile_folder};
pub use sessions::{PreviewError, Previews, base36};
pub use url::normalize;

const READ: &str = "orchestration:read";
const OPERATE: &str = "preview:operate";

/// Handles the preview methods.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = match tag {
        "preview.list" | "subscribePreviewEvents" => READ,
        "preview.open"
        | "preview.resize"
        | "preview.adjust"
        | "preview.close"
        | "preview.clearProfile"
        | "preview.reportProfiles"
        | "preview.reportStatus" => OPERATE,
        _ => return None,
    };
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    Some(match handle(state, session, tag, payload).await {
        Ok(reply) => reply,
        Err(defect) => die(defect),
    })
}

async fn handle(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Result<Reply, String> {
    let previews = &state.host.previews;
    let answer = |result: Result<Value, PreviewError>| match result {
        Ok(value) => success(value),
        Err(error) => fail(error.to_wire()),
    };
    Ok(match tag {
        "preview.open" => answer(previews.open(&decode::open(payload)?)),
        "preview.resize" => answer(previews.resize(&decode::resize(payload)?)),
        "preview.adjust" => answer(previews.adjust(&decode::adjust(payload)?)),
        "preview.reportStatus" => answer(
            previews
                .report_status(&decode::report_status(payload)?, false)
                .map(|()| Value::Null),
        ),
        "preview.close" => {
            let input = decode::close(payload)?;
            let thread_id = input["threadId"].as_str().unwrap_or_default();
            state
                .host
                .browser
                .close_tabs(thread_id, input["tabId"].as_str())
                .await;
            success(Value::Null)
        }
        "preview.list" => {
            let input = decode::list(payload)?;
            success(previews.list(input["threadId"].as_str().unwrap_or_default()))
        }
        "preview.clearProfile" => {
            let input = decode::clear_profile(payload)?;
            let profile_id = input["profileId"].as_str().unwrap_or_default();
            match state.host.browser.contexts.clear_profile(profile_id).await {
                Ok(()) => success(Value::Null),
                Err(error) => {
                    let folder = state.host.browser.contexts.folder(profile_id);
                    let cause =
                        crate::workspace::wire::io_defect(&error, "rm", &folder.to_string_lossy());
                    fail(serde_json::json!({
                        "_tag": "PreviewClearProfileError",
                        "profileId": profile_id,
                        "cause": cause,
                    }))
                }
            }
        }
        "preview.reportProfiles" => {
            let input = decode::report_profiles(payload)?;
            state
                .host
                .browser_profiles
                .report(session.rpc_client_id, input)
                .await;
            success(Value::Null)
        }
        _ => follow(previews),
    })
}

fn follow(previews: &Previews) -> Reply {
    let mut events = previews.events();
    let (sender, receiver) = tokio::sync::mpsc::channel(8);
    tokio::spawn(async move {
        loop {
            let mut batch = Vec::new();
            tokio::select! {
                received = events.recv_many(&mut batch, 64) => {
                    if received == 0 || sender.send(batch).await.is_err() {
                        break;
                    }
                }
                () = sender.closed() => break,
            }
        }
    });
    Reply::Feed(receiver)
}
