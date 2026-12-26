//! Wire types shared by the T3 Code server and its clients: the Effect RPC framing over
//! WebSocket, T3's transport additions, and the core method schemas. JSON shapes follow Effect
//! Schema's encoding: unknown keys are tolerated and kept in `extra`, absent optional keys are
//! omitted, and nullable required keys encode as `null`.

pub mod commands;
pub mod common;
pub mod config;
mod error_text;
pub mod errors;
pub mod frame_parts;
pub mod http;
pub mod plan;
pub mod qr;
pub mod rpc;
pub mod semver;
pub mod serde_util;
pub mod shell;
pub mod terminal_output;
mod terminal_output_width;
pub mod thread;
pub mod utf16;

/// Method names (`C/rpc.ts` `WS_METHODS`, `C/orchestrationV2.ts:4566-4590`).
pub mod methods {
    pub const SERVER_PROBE: &str = "server.probe";
    pub const SERVER_GET_CONFIG: &str = "server.getConfig";
    pub const SERVER_REFRESH_PROVIDERS: &str = "server.refreshProviders";
    pub const SUBSCRIBE_SERVER_CONFIG: &str = "subscribeServerConfig";
    pub const SUBSCRIBE_SHELL: &str = "orchestration.subscribeShell";
    pub const SUBSCRIBE_THREAD: &str = "orchestration.subscribeThread";
    pub const DISPATCH_COMMAND: &str = "orchestration.dispatchCommand";
    pub const LAUNCH_THREAD: &str = "orchestration.launchThread";
    pub const GET_TURN_ITEM: &str = "orchestration.getTurnItem";
    pub const GET_THREAD_PROJECTION: &str = "orchestration.getThreadProjection";
}
