//! `t3 serve`: boot order follows `apps/server/src/server.ts` — take the ownership lock before
//! anything opens the database, open it, load secrets and identity, bind, mint the startup
//! pairing credential, publish `server-runtime.json`, serve until SIGINT/SIGTERM.

use std::net::SocketAddr;
use std::sync::Arc;

use crate::auth::{self, Auth};
use crate::config::{DEFAULT_PORT, ServerConfig};
use crate::host::{lifecycle, managed_policy, self_update};
use crate::orchestration::runtime::Orchestrator;
use crate::ownership::{Ownership, OwnershipError};
use crate::persistence::Db;
use crate::secrets::SecretStore;
use crate::{AppState, SharedState, environment, http};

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
    /// `BootServiceUpdatingError`.
    #[error(
        "The T3 Code background service for {0} is updating. Wait for the update to finish or roll back, then retry."
    )]
    ServiceUpdating(String),
    /// `ServiceLauncherClientError`.
    #[error("{0}")]
    Launcher(String),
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
    address: SocketAddr,
    db: Arc<Db>,
    auth: Auth,
    environment_id: String,
    mcp_oauth: crate::mcp_oauth::McpOAuth,
    orchestrator: Arc<Orchestrator>,
) -> SharedState {
    let label = environment::machine_label(&config.cwd);
    let machine_descriptor = environment::descriptor(&environment_id, &label, config.mode);
    let host = crate::host::HostState::new(&config);
    Arc::new(AppState {
        speech: crate::speech::Speech::new(&config, host.settings.clone()),
        port: address.port(),
        connect: Arc::new(crate::cloud::Connect::new(&config, address)),
        discovery: Arc::new(crate::discovery::Discovery::new(
            &config,
            address.port(),
            &environment_id,
        )),
        db,
        auth,
        environment_id,
        machine_descriptor,
        devices: crate::device::DeviceService::new(
            config.state_dir.clone(),
            crate::host::settings::SettingsStore::new(config.settings_path(), config.secrets_dir()),
        ),
        orchestrator,
        host,
        mcp: Default::default(),
        mcp_oauth,
        workflows: Default::default(),
        finder: Default::default(),
        settle_scripts: Default::default(),
        traces: crate::observability::Traces::start(&config.observability),
        event_loop: crate::observability::event_loop::EventLoopMonitor::new(
            &config.observability.trace_path,
        ),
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
        SocketAddr::from(([127, 0, 0, 1], 0)),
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
    let launcher = config.desktop.as_ref().and_then(|_| parent());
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
    self_update::find_launcher().map_err(ServeError::Launcher)?;
    crate::host::desktop_app::find(&config).map_err(io(String::from("reach the desktop app")))?;
    if self_update::service_is_updating(&config.base_dir) {
        return Err(ServeError::ServiceUpdating(
            config.base_dir.display().to_string(),
        ));
    }
    let ownership = Ownership::acquire(&config.state_dir)?;
    let runtime = config.base_dir.join("runtime");
    crate::cli::app_release::put_back_database(&runtime, crate::server_version())
        .map_err(io("put the database back that an update changed"))?;
    let listener = bind(&config).await?;
    let address = listener.local_addr().map_err(io("local address"))?;
    let port = address.port();
    let upgrade = crate::starting::Upgrade::default();
    let private_only = config.private_network_only;
    let starting = crate::starting::Starting::on(listener, private_only, upgrade.clone());
    let database = config.db_path();
    let opened = tokio::task::spawn_blocking(move || {
        crate::host::storage::run_requested_reclaim(&database);
        let db = Db::open_reporting(&database, &|progress| upgrade.set(progress))?;
        let old_threads = crate::orchestration::legacy_import::import_threads(&db)?;
        Ok::<_, crate::persistence::DbError>((db, old_threads))
    });
    let (db, old_threads) = opened.await.expect("database task panicked")?;
    let db = Arc::new(db);
    crate::host::settings::SettingsStore::new(config.settings_path(), config.secrets_dir())
        .with_database(config.db_path())
        .start()
        .await;
    let signing_key = SecretStore::new(config.secrets_dir())
        .get_or_create_random("server-signing-key", 32)
        .map_err(io("read secrets/server-signing-key.bin"))?;
    // Before any run is recovered or continued: a previous server's agents must be gone by then.
    crate::agent_scope::install(crate::agent_scope::Host::this_machine(), &config.state_dir).await;
    let mcp_oauth = crate::mcp_oauth::McpOAuth::load(&SecretStore::new(config.secrets_dir()))
        .map_err(io("read secrets/mcp-oauth-signing-key.bin"))?;
    let environment_id = environment::load_or_create_environment_id(&config.state_dir)
        .map_err(io("read environment-id"))?;

    let auth = Auth::new(&config, port, &environment_id, signing_key);
    let orchestrator = Orchestrator::new(db.clone(), config.clone());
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
    // Everything that can keep this version from serving is behind it, and nothing ran yet.
    let update_outcome = match self_update::launcher() {
        Some(launcher) => launcher
            .settle(&config.base_dir)
            .await
            .map_err(|error| ServeError::Launcher(error.into()))?,
        None => None,
    };
    self_update::prune_on_start(&config);
    orchestrator.start().await?;
    crate::workspace::projects::probe_scratch_root(&config.base_dir).await;
    crate::terminal::manager::get().set_logs_dir(config.logs_dir().join("terminals"));
    crate::host::keybindings::sync_defaults_on_startup(&config.keybindings_path());
    let state = assemble(
        config.clone(),
        address,
        db,
        auth,
        environment_id,
        mcp_oauth,
        orchestrator.clone(),
    );
    orchestrator.attach(&state);
    if old_threads > 0 {
        state.host.lifecycle.legacy_threads("running", old_threads);
    }
    state
        .connect
        .key()
        .map_err(io("read secrets/cloud-link-ed25519-key-pair.bin"))?;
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
    state.event_loop.start();
    state.speech.start();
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
    let discovery = state.discovery.clone();
    // Checked now, so that the first client does not wait for its timeout.
    tokio::spawn(async move { discovery.on_cloud_vm().await });
    let connect = crate::cloud::startup::start(&state).await;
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

    let opened = if config.auto_bootstrap_project {
        crate::startup::open_working_directory(&state).await
    } else {
        Default::default()
    };
    lifecycle::announce(&state, opened, update_outcome);
    ownership.publish(&config, port);

    let app = http::router(state).into_make_service_with_connect_info::<SocketAddr>();
    let stop = Arc::new(tokio::sync::Notify::new());
    let stopped = stop.clone();
    // Live stream frames are small; Nagle would hold each one for the peer's delayed ACK.
    let private_only = config
        .private_network_only
        .then(crate::lan::PrivateOnly::default);
    let listener = starting.finish().await.map_err(io("local address"))?;
    let listener = axum::serve::ListenerExt::tap_io(listener, move |stream| {
        let _ = stream.set_nodelay(true);
        if let Some(private_only) = &private_only {
            private_only.check(stream);
        }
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
    let importing = tokio::spawn({
        let state = serving.clone();
        async move {
            if state.orchestrator.engine.import_transcripts().await && old_threads > 0 {
                state.host.lifecycle.legacy_threads("complete", old_threads);
            }
        }
    });
    let mut server = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { stopped.notified().await })
            .await
    });
    tokio::select! {
        result = &mut server => {
            result.expect("server task panicked").map_err(io("serve"))?;
        }
        () = async {
            tokio::select! {
                () = shutdown_signal() => {}
                () = launcher_loss(launcher) => {}
                () = serving.host.database_storage.wants_restart() => {}
            }
        } => {
            serving.connect.runtime.begin_shutdown();
            stop.notify_one();
            // Open subscriptions never end on their own; give requests a moment, then exit.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server).await;
        }
    }
    if let Some(tailscale) = tailscale {
        tailscale.stop().await;
    }
    connect.stop().await;
    // Before the orchestrator, which the engine's steps still call into.
    serving.workflows.shutdown().await;
    crate::forge::review_guide::shutdown().await;
    orchestrator.shutdown().await;
    let _ = importing.await;
    serving.speech.close().await;
    serving.host.browser.stop().await;
    if let Some(scopes) = crate::agent_scope::current() {
        scopes.drain().await;
    }
    serving.traces.flush();
    drop(ownership);
    Ok(())
}

/// Whoever started this process, if that was not the system.
#[cfg(unix)]
fn parent() -> Option<i32> {
    let parent = rustix::process::getppid()?.as_raw_nonzero().get();
    (parent > 1).then_some(parent)
}

/// Windows keeps the id of a parent that is gone.
#[cfg(not(unix))]
fn parent() -> Option<i32> {
    None
}

/// `launcherWatch.ts`: ends once the desktop app that started this server is gone, whoever took
/// this process over. An orphan would keep the home's lock and block the next launch.
async fn launcher_loss(launcher: Option<i32>) {
    let Some(launcher) = launcher else {
        return std::future::pending().await;
    };
    while parent() == Some(launcher) {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    eprintln!("desktop launcher is gone; shutting down the backend");
    // A step of the shutdown that hangs would hold the lock as well.
    std::thread::spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(5));
        eprintln!("backend shutdown timed out after launcher loss");
        std::process::exit(1);
    });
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
