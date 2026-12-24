//! What T3 runs inside pages. The files are the scripts the Node server uses.

use serde_json::{Value, json};

use crate::browser::{self, Session};

pub const TITLE_WORLD: &str = "t3-preview-title";
pub const TITLE_BINDING: &str = "__t3PreviewTitleChanged";
pub const CLIPBOARD_WORLD: &str = "t3-preview-clipboard";

pub const CLIPBOARD: &str = include_str!("../../../assets/browser/tab/clipboard.js");
pub const EDITABLE_AT_POINT: &str =
    include_str!("../../../assets/browser/tab/editable-at-point.js");
/// Cancels the press on a dropdown after the page's own handlers, so its native list, which no
/// screencast shows, never opens.
pub const GUARD_SELECT: &str = include_str!("../../../assets/browser/tab/guard-select.js");
pub const OFFER_SELECT: &str = include_str!("../../../assets/browser/tab/offer-select.js");
pub const CHOOSE_OPTION: &str = include_str!("../../../assets/browser/tab/choose-option.js");
pub const HIDDEN_VALUES: &str = include_str!("../../../assets/browser/tab/hidden-values.js");
pub const SHRINK_IMAGE: &str = include_str!("../../../assets/browser/tab/shrink-image.js");
pub const FOCUS_TEXT: &str = include_str!("../../../assets/browser/tab/focus-text.js");
pub const VALUE_ONLY_INPUT: &str = include_str!("../../../assets/browser/tab/value-only-input.js");
const TITLE_CHANGE: &str = include_str!("../../../assets/browser/tab/title-change.js");
const RECORDER: &str = include_str!("../../../assets/browser/tab/recorder.js");

/// Calls the title binding once the document's title differs from the `reported` one.
pub fn title_change(reported: &str) -> String {
    TITLE_CHANGE.replace("__REPORTED__", &json!(reported).to_string())
}

pub fn recorder(frame_rate: u64) -> String {
    RECORDER
        .replace("__FRAME_RATE__", &frame_rate.to_string())
        .replace("__MAX_BYTES__", &super::recording::MAX_BYTES.to_string())
}

/// A world the page's scripts cannot reach, in `frame` or the main one. The browser keeps one per
/// name and document.
pub async fn isolated_world(
    session: &Session,
    frame: Option<&str>,
    name: &str,
) -> browser::Result<i64> {
    let frame = if let Some(frame) = frame {
        json!(frame)
    } else {
        let mut tree = session.send("Page.getFrameTree", json!({})).await?;
        tree["frameTree"]["frame"]["id"].take()
    };
    let world = session
        .send(
            "Page.createIsolatedWorld",
            json!({"frameId": frame, "worldName": name}),
        )
        .await?;
    Ok(world["executionContextId"].as_i64().unwrap_or_default())
}

/// The ids of a `Page.getFrameTree` answer, parents first.
pub fn frame_ids(tree: &Value) -> Vec<String> {
    fn add(node: &Value, ids: &mut Vec<String>) {
        ids.extend(node["frame"]["id"].as_str().map(str::to_owned));
        for child in node["childFrames"].as_array().into_iter().flatten() {
            add(child, ids);
        }
    }
    let mut ids = Vec::new();
    add(&tree["frameTree"], &mut ids);
    ids
}
