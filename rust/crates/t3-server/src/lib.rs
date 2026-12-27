//! T3 Code server (Rust port of `apps/server`). It shares the T3 home with the Node server
//! (same `statev2.sqlite`, secrets, ownership lock) and speaks the same HTTP + Effect RPC
//! WebSocket protocol, so existing web, desktop and mobile clients connect unchanged.
//!
//! Current slices: transport, auth/pairing, server config, the orchestration shell and thread
//! streams with live deltas, projects, the command core (launch, turns, approvals, questions,
//! interrupt) and ACP providers.

pub mod agent_scope;
pub mod auth;
pub mod bootstrap;
pub mod browser;
pub mod cli;
pub mod cloud;
pub mod config;
pub mod device;
pub mod discovery;
mod dpop;
pub mod environment;
pub mod feedback;
pub mod forge;
pub mod guest;
pub mod host;
pub mod host_address;
mod html_render;
pub mod http;
pub mod http_client;
pub mod http_compression;
mod lan;
pub mod mcp;
pub mod mcp_oauth;
pub mod node_runtime;
pub mod observability;
pub mod orchestration;
pub mod ownership;
pub mod peer;
pub mod persistence;
mod project_http;
pub mod provider;
pub mod provider_processes;
mod request_log;
pub mod review;
pub mod rpc;
pub mod scheduled_tasks;
pub mod schema;
pub mod secrets;
pub mod server;
pub mod server_config;
pub mod settings_redaction;
pub(crate) mod speech;
mod starting;
pub mod startup;
pub mod static_app;
pub mod tailscale;
pub mod terminal;
pub mod time;
pub mod vcs;
mod workflow_host;
pub mod workflow_worker;
pub mod workflows;
pub mod workspace;
pub mod ws;

use std::sync::Arc;

use serde_json::Value;

use crate::auth::Auth;
use crate::config::ServerConfig;
use crate::persistence::Db;

/// Version of this server build.
/// `serverVersion` as reported to clients: the release's, which `T3_RELEASE_VERSION` names when it
/// is built. Any other build has one no Node server has, so client caches keyed on it never mix
/// data from the two.
pub fn server_version() -> &'static str {
    match option_env!("T3_RELEASE_VERSION") {
        Some(version) => version,
        None => concat!(env!("CARGO_PKG_VERSION"), "-rust"),
    }
}

/// Everything a request handler needs.
pub struct AppState {
    pub config: ServerConfig,
    pub port: u16,
    pub db: Arc<Db>,
    pub auth: Auth,
    pub environment_id: String,
    /// The descriptor under the machine's own name; [`AppState::descriptor`] is what clients get.
    pub machine_descriptor: Value,
    pub devices: device::DeviceService,
    pub orchestrator: Arc<orchestration::runtime::Orchestrator>,
    pub host: host::HostState,
    pub mcp: mcp::McpState,
    pub mcp_oauth: mcp_oauth::McpOAuth,
    pub workflows: workflow_worker::Engine,
    pub finder: orchestration::find::Finder,
    pub settle_scripts: orchestration::settle_scripts::SettleScripts,
    pub traces: observability::Traces,
    pub connect: Arc<cloud::Connect>,
    pub discovery: Arc<discovery::Discovery>,
    pub event_loop: Arc<observability::event_loop::EventLoopMonitor>,
    pub(crate) speech: speech::Speech,
}

pub type SharedState = Arc<AppState>;

impl AppState {
    /// `ServerEnvironment.getDescriptor`: `environmentName` renames this environment live, and
    /// empty means the machine's name.
    pub fn descriptor(&self) -> Value {
        let mut descriptor =
            environment::named(&self.machine_descriptor, &self.host.settings.get());
        environment::add_runtime_fields(&mut descriptor, &self.connect.secrets);
        descriptor
    }

    pub fn config_inputs(
        &self,
        session: &auth::Session,
        found: discovery::Found,
    ) -> server_config::ConfigInputs<'_> {
        server_config::ConfigInputs {
            config: &self.config,
            descriptor: self.descriptor(),
            auth_descriptor: &self.auth.descriptor,
            client: session.settings_client,
            upload_route: session.upload_route,
            scratch_root: workspace::projects::scratch_root(&self.db),
            found,
            last_stall: self.event_loop.latest_noticeable_stall(),
        }
    }

    /// Runs a read on a pooled connection off the async runtime.
    pub async fn read<T: Send + 'static>(
        self: &Arc<Self>,
        read: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.read(read))
            .await
            .expect("database task panicked")
    }

    /// Runs a write transaction on the writer connection off the async runtime.
    pub async fn write<T: Send + 'static>(
        self: &Arc<Self>,
        write: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
    ) -> rusqlite::Result<T> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || db.write(write))
            .await
            .expect("database task panicked")
    }
}
