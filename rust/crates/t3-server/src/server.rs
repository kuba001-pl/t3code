//! `t3 serve`: boot order follows `apps/server/src/server.ts` — take the ownership lock before
//! anything opens the database, open it, load secrets and identity, bind, mint the startup
//! pairing credential, publish `server-runtime.json`, serve until SIGINT/SIGTERM.

use std::net::SocketAddr;
use std::sync::Arc;

use crate::auth::{self, Auth};
use crate::config::{DEFAULT_PORT, ServerConfig};
use crate::host::managed_policy;
use crate::orchestration::runtime::Orchestrator;
use crate::ownership::{Ownership, OwnershipError};
use crate::persistence::Db;
use crate::secrets::SecretStore;
use crate::{AppState, SharedState, environment, http, server_config};

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(transparent)]
    Ownership(#[from] OwnershipError),
    #[error("database: {0}")]
    Db(#[from] crate::persistence::DbError),
    #[error("{context}: {source}")]
    Io {
        context: String,
        source: std::io::Error,
    },
    #[error("startup pairing credential: {0}")]
    Pairing(#[from] rusqlite::Error),
    /// `ManagedPolicyRefusedError`: the policy does not allow this configuration.
    #[error("{0}")]
    PolicyRefused(String),
    /// `ManagedPolicyFileError`: the policy cannot be enforced; the message says why.
    #[error("{0}")]
    ManagedPolicy(String),
}

fn io(context: impl Into<String>) -> impl FnOnce(std::io::Error) -> ServeError {
    let context = context.into();
    move |source| ServeError::Io { context, source }
}

async fn bind(config: &ServerConfig) -> Result<tokio::net::TcpListener, ServeError> {
    let host = config.bind_host();
    let port = config.port.unwrap_or(DEFAULT_PORT);
    match tokio::net::TcpListener::bind((host.as_str(), port)).await {
        Ok(listener) => Ok(listener),
        // The web default picks 3773 when free, else any free port (`findAvailablePort`).
        Err(_) if config.port.is_none() => tokio::net::TcpListener::bind((host.as_str(), 0))
            .await
            .map_err(io(format!("bind {host}:0"))),
        Err(error) => Err(io(format!("bind {host}:{port}"))(error)),
    }
}

/// The state a server works on, with nothing of it running yet.
fn assemble(
    config: ServerConfig,
    port: u16,
    db: Arc<Db>,
    auth: Auth,
    environment_id: String,
    mcp_oauth: crate::mcp_oauth::McpOAuth,
    orchestrator: Arc<Orchestrator>,
) -> SharedState {
    let settings = server_config::read_settings(&config.settings_path());
    let machine_descriptor =
        environment::descriptor(&environment_id, &environment::machine_label(&config.cwd));
    let named = environment::named(&machine_descriptor, &settings);
    Arc::new(AppState {
        port,
        db,
        auth,
        environment_id,
        machine_descriptor,
        devices: crate::device::DeviceService::new(
            config.state_dir.clone(),
            crate::host::settings::SettingsStore::new(config.settings_path(), config.secrets_dir()),
        ),
        orchestrator,
        host: crate::host::HostState::new(&config, &named),
        mcp: Default::default(),
        mcp_oauth,
        workflows: Default::default(),
        finder: Default::default(),
        settle_scripts: Default::default(),
        traces: crate::observability::Traces::start(&config.observability),
        config,
    })
}

/// The state of a home nobody serves, for a command that changes it under the ownership lock.
pub fn offline_state(
    config: ServerConfig,
    db: Arc<Db>,
    auth: Auth,
) -> std::io::Result<SharedState> {
    let mcp_oauth = crate::mcp_oauth::McpOAuth::unsaved()?;
    let environment_id = environment::load_or_create_environment_id(&config.state_dir)?;
    let orchestrator = Orchestrator::new(db.clone(), config.clone());
    let state = assemble(
        config,
        0,
        db,
        auth,
        environment_id,
        mcp_oauth,
        orchestrator.clone(),
    );
    orchestrator.attach(&state);
    Ok(state)
}

pub async fn run(config: ServerConfig) -> Result<(), ServeError> {
    // A policy this server cannot fully enforce stops it rather than leave it looking managed.
    let policy =
        managed_policy::load(&managed_policy::path()).map_err(ServeError::ManagedPolicy)?;
    if let Some(policy) = &policy {
        eprintln!(
            "Managed policy applies. path={} organization={}",
            policy.path, policy.summary["organization"]
        );
    }
    managed_policy::install(policy);
    let auth_policy = match (config.is_loopback(), config.mode) {
        (false, _) => "remote-reachable",
        (true, crate::config::Mode::Desktop) => "desktop-managed-local",
        (true, crate::config::Mode::Web) => "loopback-browser",
    };
    managed_policy::check_reachability(auth_policy, config.host.as_deref())
        .map_err(ServeError::PolicyRefused)?;
    config
        .prepare_directories()
        .map_err(io(format!("prepare {}", config.base_dir.display())))?;
    let ownership = Ownership::acquire(&config.state_dir)?;
    let db = Arc::new(Db::open(&config.db_path())?);
    crate::host::settings::SettingsStore::new(config.settings_path(), config.secrets_dir())
        .with_database(config.db_path())
        .start()
        .await;
    let signing_key = SecretStore::new(config.secrets_dir())
        .get_or_create_random("server-signing-key", 32)
        .map_err(io("read secrets/server-signing-key.bin"))?;
    let mcp_oauth = crate::mcp_oauth::McpOAuth::load(&SecretStore::new(config.secrets_dir()))
        .map_err(io("read secrets/mcp-oauth-signing-key.bin"))?;
    let environment_id = environment::load_or_create_environment_id(&config.state_dir)
        .map_err(io("read environment-id"))?;

    let listener = bind(&config).await?;
    let port = listener.local_addr().map_err(io("local address"))?.port();
    let auth = Auth::new(&config, port, &environment_id, signing_key);
    let orchestrator = Orchestrator::new(db.clone(), config.clone());
    let address = listener.local_addr().map_err(io("local address"))?;
    orchestrator
        .providers
        .mcp
        .attach(crate::provider::mcp::McpHost {
            registry: auth.thread_credentials.clone(),
            environment_id: environment_id.clone(),
            endpoint: crate::provider::mcp::endpoint(address),
            tools: Some(crate::provider::mcp::ToolsSource {
                settings: crate::host::settings::SettingsStore::new(
                    config.settings_path(),
                    config.secrets_dir(),
                ),
                secrets_dir: config.secrets_dir(),
                db: db.clone(),
            }),
        });
    crate::forge::identity::use_settings(crate::host::settings::SettingsStore::new(
        config.settings_path(),
        config.secrets_dir(),
    ));
    orchestrator.start().await?;
    crate::workspace::projects::probe_scratch_root(&config.base_dir).await;
    crate::terminal::manager::get().set_logs_dir(config.logs_dir().join("terminals"));
    crate::host::keybindings::sync_defaults_on_startup(&config.keybindings_path());
    let state = assemble(
        config.clone(),
        port,
        db,
        auth,
        environment_id,
        mcp_oauth,
        orchestrator.clone(),
    );
    orchestrator.attach(&state);
    if let Some(policy) = managed_policy::current() {
        let remote = managed_policy::allows_remote_clients(&policy.document);
        let connect = managed_policy::allows_connect(&policy.document);
        state
            .write(move |connection| auth::revoke_disallowed(connection, remote, connect))
            .await?;
    }
    let serving = state.clone();
    state.host.settings.sweep_orphaned_project_overrides().await;
    let watched = state.clone();
    tokio::spawn(async move { watched.host.settings.watch_file().await });
    state.host.browser.start(&config.base_dir);
    crate::host::telemetry::start(&state);
    crate::workspace::folder_sync::sync_all(&state).await;
    crate::dpop::start_marker_sweep(config.secrets_dir());
    crate::host::cleanup::start(&state);
    crate::host::storage::start(&state);
    crate::host::usage_sources::start(&state);
    crate::forge::github::app::start(&state);
    crate::forge::pr_linked::start(&state);
    crate::scheduled_tasks::start(&state);
    crate::peer::delegation::start(&state);
    crate::peer::handoff::start_following(&state);
    crate::workflows::start(&state);
    crate::host::mcp_relay::watch_policy(&state);
    crate::device::follow_x86sim_setting(&state);
    {
        // `loopbackUrlHostForAddress`: an unspecified bind address reads as 127.0.0.1.
        let host = if address.ip().is_unspecified() {
            "127.0.0.1".to_owned()
        } else {
            address.ip().to_string()
        };
        let (base_dir, secrets_dir) = (config.base_dir.clone(), config.secrets_dir());
        // A policy that turns T3 Connect off keeps its tunnel down.
        let connect = managed_policy::current()
            .is_none_or(|policy| managed_policy::allows_connect(&policy.document));
        tokio::spawn(async move {
            if !connect {
                return;
            }
            crate::host::connect_tunnel::start_if_origin_confirmed(
                &base_dir,
                &secrets_dir,
                &host,
                port,
            )
            .await;
        });
    }
    crate::orchestration::settlement::start(&state);
    state.orchestrator.start_run_end_reactions();
    state.orchestrator.start_question_reactions();
    crate::forge::pr_sync::start(&state);
    crate::forge::pr_watch_reactor::start(&state);
    crate::forge::thread_branch_prs::start(&state);
    crate::provider::reconfigure::start(&state);
    crate::provider::background_compaction::start(&state);
    crate::orchestration::idle_compaction::start(&state);
    // Editor discovery probes helpers; warm its cache before the first config read.
    std::thread::spawn(crate::workspace::editor::available_editors);

    if config.auto_bootstrap_project {
        crate::startup::open_working_directory(&state).await;
    }
    ownership.publish(&config, port);

    let app = http::router(state).into_make_service_with_connect_info::<SocketAddr>();
    let stop = Arc::new(tokio::sync::Notify::new());
    let stopped = stop.clone();
    // Live stream frames are small; Nagle would hold each one for the peer's delayed ACK.
    let listener = axum::serve::ListenerExt::tap_io(listener, |stream| {
        let _ = stream.set_nodelay(true);
    });
    let tailscale = match config.tailscale_serve_port {
        Some(serve_port) => {
            let host = match config.host.as_deref() {
                Some(host) if !crate::config::is_wildcard_host(host) => {
                    crate::config::format_host_for_url(host)
                }
                _ => "127.0.0.1".to_owned(),
            };
            crate::tailscale::Published::start(host, port, serve_port).await
        }
        None => None,
    };
    crate::startup::announce(&serving, tailscale.is_some()).await?;
    let mut server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { stopped.notified().await })
            .await
    });
    tokio::select! {
        result = &mut server => {
            result.expect("server task panicked").map_err(io("serve"))?;
        }
        () = shutdown_signal() => {
            stop.notify_one();
            // Open subscriptions never end on their own; give requests a moment, then exit.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;
        }
    }
    if let Some(tailscale) = tailscale {
        tailscale.stop().await;
    }
    crate::host::connect_tunnel::stop().await;
    // Before the orchestrator, which the engine's steps still call into.
    serving.workflows.shutdown().await;
    orchestrator.shutdown().await;
    serving.host.browser.stop().await;
    serving.traces.flush();
    drop(ownership);
    Ok(())
}

async fn shutdown_signal() {
    let interrupt = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = interrupt => {}
        () = terminate => {}
    }
}
