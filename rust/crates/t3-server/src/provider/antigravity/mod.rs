//! Google Antigravity: the `agy` ACP agent, its sign-in, its managed install, and the records its
//! language server keeps beside the protocol.

mod agent;
mod card;
mod children;
mod client_files;
mod configure;
mod edit;
pub(crate) mod install;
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

use serde_json::{Value, json};

pub(crate) use runtime::{Instance, Instances};
pub(crate) use profile::{BROWSER_COMMAND, browser_line};

/// `clientInfo` of `makeAntigravityAcpRuntime`.
pub(crate) fn client_info() -> Value {
    json!({"name": "t3-code", "title": "T3 Code", "version": super::codex::CLIENT_VERSION})
}
