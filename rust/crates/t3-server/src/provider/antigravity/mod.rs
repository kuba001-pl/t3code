//! Google Antigravity: the `agy` ACP agent, its sign-in, its managed install, and the records its
//! language server keeps beside the protocol.

mod agent;
mod card;
mod children;
mod client_files;
mod configure;
mod edit;
pub(crate) mod install;
pub(super) mod live;
mod outcome;
pub(crate) mod profile;
mod profile_mcp;
mod prompt;
mod protocol;
mod runtime;
mod session_files;
mod sign_in;
mod skills;
mod text;
mod transcript;
pub(super) mod turn;
mod usage;
mod work;

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::acp::AcpError;
use super::acp_flavor::Configurer;
use super::status_flavors::compare_versions;

pub(super) use protocol::{
    AskForm, approval_card, approval_options, asks, normalize_tool, question, question_answer,
};
pub(super) use prompt::attachment_blocks;
pub(super) use children::{Follow, update_of as subagent_update};
pub(crate) use runtime::{Instance, Instances, runs_goals};
pub(crate) use profile::{BROWSER_COMMAND, browser_line};

/// `antigravitySteersWithPrompt`: from this release agy reads a prompt sent mid-turn as a steer.
const FIRST_STEERED: &str = "1.5.0";

pub(super) fn steers(initialize: &Value) -> bool {
    static VERSION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:v|agy_acp_server_)?(\d+\.\d+\.\d+)").expect("regex")
    });
    let version = initialize["agentInfo"]["version"].as_str();
    version
        .and_then(|version| VERSION.captures(version.trim()))
        .is_some_and(|found| compare_versions(&found[1], FIRST_STEERED).is_ge())
}

/// `antigravityRuntimeModeForSessionMode`: what one of agy's session modes allows.
pub(super) fn granted_mode(mode: &str) -> Option<&'static str> {
    Some(match mode {
        "yolo" => "full-access",
        "auto_edit" => "auto-accept-edits",
        "auto" => "auto",
        "default" => "approval-required",
        _ => return None,
    })
}

pub(super) async fn apply_model(
    session: &Configurer<'_>,
    model: &str,
    default_model: Option<&str>,
) -> Result<(), AcpError> {
    configure::apply_model(session, model, default_model)
        .await
        .map(drop)
}

/// `clientInfo` of `makeAntigravityAcpRuntime`.
pub(crate) fn client_info() -> Value {
    json!({"name": "t3-code", "title": "T3 Code", "version": super::codex::CLIENT_VERSION})
}
