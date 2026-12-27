//! `t3`, `t3 start` and `t3 serve` (`cli/server.ts`), and the processes a server starts itself.

use crate::config::{Mode, ServeFlags, ServerConfig, StartupPresentation, normalize_cwd_argument};
use crate::host::shell_environment;
use crate::ownership::OwnershipError;
use crate::server::ServeError;

use super::output::CliError;
use super::parser::Args;
use super::{Failure, Outcome};

fn flags(args: &Args, startup: StartupPresentation) -> ServeFlags {
    ServeFlags {
        mode: args.text("mode").map(|mode| match mode {
            "desktop" => Mode::Desktop,
            _ => Mode::Web,
        }),
        port: args.port("port"),
        host: args.owned("host"),
        base_dir: args.owned("base-dir"),
        cwd: args.owned("cwd"),
        dev_url: args.owned("dev-url"),
        no_browser: args.given_flag("no-browser"),
        auto_bootstrap_project: None,
        tailscale_serve: args.given_flag("tailscale-serve"),
        tailscale_serve_port: args.port("tailscale-serve-port"),
        lan: args.given_flag("lan"),
        bootstrap_fd: args.int("bootstrap-fd"),
        log_requests: args.given_flag("log-websocket-events"),
        startup,
    }
}

/// `t3 [cwd]`: a lone word that is no folder is a mistyped command.
pub fn default(args: &Args) -> Outcome {
    if let Some(cwd) = args.text("cwd") {
        let cwd = normalize_cwd_argument(cwd);
        let explicit = matches!(cwd.as_str(), "." | ".." | "~") || cwd.contains(['/', '\\']);
        if !explicit && !std::path::Path::new(&cwd).is_dir() {
            return Err(Failure::User(format!(
                "Unknown command {}. Use \"t3 --help\" for commands or an explicit path such as \
                 \"t3 ./my-project\" for a new directory.",
                serde_json::Value::from(cwd)
            )));
        }
    }
    start(args)
}

pub fn start(args: &Args) -> Outcome {
    adopt_before_bootstrap(args);
    let mut flags = flags(args, StartupPresentation::Browser);
    flags.auto_bootstrap_project = args.given_flag("auto-bootstrap-project-from-cwd");
    let config = ServerConfig::resolve(flags)?;
    refuse_second_server(&config)?;
    shell_environment::adopt();
    run(config)
}

pub fn serve(args: &Args) -> Outcome {
    adopt_before_bootstrap(args);
    let config = ServerConfig::resolve(flags(args, StartupPresentation::Headless))?;
    shell_environment::adopt();
    run(config)
}

/// The envelope on `--bootstrap-fd` can be read only once.
fn adopt_before_bootstrap(args: &Args) {
    if args.int("bootstrap-fd").is_some() {
        shell_environment::adopt();
    }
}

/// Opening another server on a home that has one would only fail later and say less.
fn refuse_second_server(config: &ServerConfig) -> Outcome {
    if config.mode == Mode::Desktop {
        return Ok(());
    }
    let Some(running) = super::running_server::live_runtime_state(&config.state_dir) else {
        return Ok(());
    };
    if running.get("ownerId").is_some() && !crate::ownership::is_held(&config.state_dir) {
        return Ok(());
    }
    let base_dir = config.base_dir.to_string_lossy();
    let pair = super::invocation::host_cli_command("pair", &["--base-dir", &base_dir]);
    Err(Failure::User(format!(
        "A T3 Code server is already running for {base_dir} (pid {}, {}). To open it, run \
         `{pair}` and open the pairing URL it prints. To start another server, stop this one first \
         or use a different --base-dir.",
        running["pid"],
        running["origin"].as_str().unwrap_or_default()
    )))
}

fn run(config: ServerConfig) -> Outcome {
    // Large async state machines (nested tracker/provider dispatch) overflowed tokio's
    // 2 MiB default worker stack in debug builds; 8 MiB is reserved virtual memory only.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(8 * 1024 * 1024)
        .build()
        .map_err(|error| Failure::error("PlatformError", error))?;
    let result = runtime.block_on(crate::server::run(config));
    // Open WebSocket subscriptions may still hold runtime tasks; do not wait for them.
    runtime.shutdown_background();
    let stopped = result.map_err(|error| {
        let tag = match &error {
            ServeError::Ownership(OwnershipError::AlreadyRunning(_)) => "ServerAlreadyRunningError",
            ServeError::Ownership(OwnershipError::Failed { .. }) => "ServerOwnershipError",
            ServeError::ServiceUpdating(_) => "BootServiceUpdatingError",
            ServeError::Launcher(_) => "ServiceLauncherClientError",
            ServeError::ManagedPolicy(_) => "ManagedPolicyFileError",
            ServeError::PolicyRefused(_) => "ManagedPolicyRefusedError",
            ServeError::Db(_) | ServeError::Pairing(_) => "SqlError",
            ServeError::Io { .. } => "ServeError",
        };
        Failure::error(tag, error)
    });
    // A server ends when it is told to, which Node reports as an interrupted process.
    stopped.and(Err(Failure::Exit(130)))
}

const SERVICE_LAUNCHER: &str = "__service-launcher";

/// `--flag value` pairs of the commands this build adds to Node's.
fn pairs(args: &[String]) -> Result<Vec<(&str, &str)>, Failure> {
    let mut pairs = Vec::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let unexpected = || Failure::User(format!("Unexpected argument {arg}."));
        let name = arg.strip_prefix("--").ok_or_else(unexpected)?;
        pairs.push(match name.split_once('=') {
            Some(pair) => pair,
            None => {
                let missing = || Failure::User(format!("Missing value for flag --{name}."));
                (name, &**rest.next().ok_or_else(missing)?)
            }
        });
    }
    Ok(pairs)
}

fn unknown(flag: &str) -> Failure {
    Failure::User(format!("Unrecognized flag: --{flag}"))
}

/// The commands other processes run, before anything a person's command needs; the exit code when
/// `args` names one.
pub fn run_worker(args: &[String]) -> Option<i32> {
    let (command, args) = args.split_first()?;
    let bridge = |failure: String| {
        eprintln!("t3: {failure}");
        Failure::Exit(2)
    };
    if command == crate::speech::WORKER_COMMAND {
        return Some(crate::speech::worker_main::run(args));
    }
    let result = match command.as_str() {
        // ACP agents spawn the bridge per session and the call per terminal tool call.
        "acp-mcp-bridge" => super::wait(async {
            crate::provider::mcp_bridge::run_stdio_bridge()
                .await
                .map_err(bridge)
        }),
        "acp-mcp-call" => super::wait(async {
            let result = crate::provider::mcp_bridge::run_call(args)
                .await
                .map_err(bridge)?;
            println!("{result}");
            Ok(())
        }),
        // What Antigravity starts instead of a browser. It ends well even when nobody reads it any
        // more, as Antigravity would open a real browser otherwise.
        crate::provider::antigravity::BROWSER_COMMAND => {
            use std::io::Write as _;
            let line =
                crate::provider::antigravity::browser_line(args.first().map_or("", |url| url));
            let _ = writeln!(std::io::stderr(), "{line}");
            Ok(())
        }
        crate::cloud::ledger::GUARD => super::wait(async {
            if let [state_dir] = args {
                crate::cloud::ledger::guard(std::path::Path::new(state_dir)).await;
            }
            Ok(())
        }),
        shell_environment::COMMAND => super::wait(async {
            shell_environment::print().await;
            Ok(())
        }),
        SERVICE_LAUNCHER => service_launcher(),
        super::app_release::COMMAND => super::wait(super::app_release::run(args)),
        crate::host::release::PREFLIGHT => {
            crate::host::release::print_preflight(args.first().map(std::path::Path::new));
            Ok(())
        }
        "__managed-chatgpt-token" => managed_chatgpt_token(args),
        "__document-text" => document_text(args),
        "__bundle-node" => bundle_node(args),
        "mcp-token" => mcp_token(args),
        _ => return None,
    };
    Some(match result {
        Ok(()) => 0,
        Err(Failure::Exit(code)) => code,
        Err(Failure::Line { message, code }) => {
            eprintln!("{message}");
            code
        }
        Err(Failure::User(message)) => {
            let error = [CliError::user(message)];
            eprintln!(
                "{}",
                super::output::errors(&error, super::Terminal::detect())
            );
            1
        }
        Err(Failure::Error { tag, message }) => {
            eprintln!("{}", super::log("ERROR", &format!("{tag}: {message}")));
            1
        }
        Err(Failure::Help(_)) => 1,
    })
}

/// What the background service's unit starts.
fn service_launcher() -> Outcome {
    use super::service::{launcher, manager};
    let failed = |error: Box<dyn std::error::Error + Send + Sync>| {
        eprintln!("[service-launcher] {error}");
        Failure::Exit(1)
    };
    let config = ServerConfig::resolve(ServeFlags::default())?;
    let host = manager::Host::this();
    let service = super::service::service_of(&config, &host);
    // Only a launcher the service manager started may change the unit.
    let service = (!host.inside_unit.is_empty()).then_some(&service);
    launcher::run(&config.base_dir, service).map_err(failed)
}

/// A managed Codex's `auth.command`: the bare token on stdout.
fn managed_chatgpt_token(args: &[String]) -> Outcome {
    use std::io::Write as _;
    let token = crate::provider::chatgpt_broker::run_token_command(args).map_err(|error| {
        Failure::Line {
            message: error.into(),
            code: 1,
        }
    })?;
    let _ = std::io::stdout().write_all(token.as_bytes());
    Ok(())
}

/// Node's isolated extractor entry point: exit 2 rejects the document.
fn document_text(args: &[String]) -> Outcome {
    use crate::provider::document_text::{Stop, extract};
    let argument = |index: usize| args.get(index).map(String::as_str).unwrap_or_default();
    match extract(std::path::Path::new(argument(0)), argument(1)) {
        Ok(text) => {
            use std::io::Write as _;
            let _ = std::io::stdout().write_all(text.as_bytes());
            Ok(())
        }
        Err(Stop::Io(error)) => Err(Failure::error("PlatformError", error)),
        Err(_) => Err(Failure::Exit(2)),
    }
}

/// A bearer token for `/mcp`, or a launched agent's token for one thread; for tests and scripts.
fn mcp_token(args: &[String]) -> Outcome {
    let (mut base_dir, mut label, mut thread) = (None, None, None);
    let mut options = crate::mcp::token::ThreadOptions::default();
    for (name, value) in pairs(args)? {
        let value = value.to_owned();
        match name {
            "base-dir" => base_dir = Some(value),
            "label" => label = Some(value),
            "thread" => thread = Some(value),
            "capabilities" => {
                let capabilities = value.split(',').filter(|c| !c.is_empty());
                options.capabilities = Some(capabilities.map(str::to_owned).collect());
            }
            "provider-instance" => options.provider_instance = Some(value),
            "subagent" => options.subagent = value == "true",
            "access" => options.access = Some(value),
            other => return Err(unknown(other)),
        }
    }
    let token =
        crate::mcp::token::run_with(base_dir, label, thread, options).map_err(Failure::User)?;
    println!("{token}");
    Ok(())
}

/// Writes this binary, or `--exe`, with the Node runtime and workers appended.
fn bundle_node(args: &[String]) -> Outcome {
    use std::path::{Path, PathBuf};
    let Some((out, args)) = args.split_first() else {
        return Err(Failure::User("__bundle-node needs an output path.".into()));
    };
    let (mut exe, mut workers, mut node, mut level) = (None, None, None, 19);
    for (name, value) in pairs(args)? {
        match name {
            "exe" => exe = Some(PathBuf::from(value)),
            "workers" => workers = Some(PathBuf::from(value)),
            "node" => node = Some(PathBuf::from(value)),
            "level" => {
                level = value
                    .parse()
                    .map_err(|_| Failure::User("--level is a number.".into()))?;
            }
            other => return Err(unknown(other)),
        }
    }
    let workers = workers
        .or_else(|| Some(crate::node_runtime::runtime().ok()?.workers))
        .ok_or_else(|| Failure::User("No worker tree: pass --workers.".into()))?;
    let failed = |error: std::io::Error| Failure::error("PlatformError", error);
    let exe = match exe {
        Some(exe) => exe,
        None => std::env::current_exe().map_err(failed)?,
    };
    let sizes = crate::node_runtime::bundle(&exe, &workers, node.as_deref(), Path::new(out), level)
        .map_err(|error| Failure::error("PlatformError", error))?;
    println!(
        "executable {} bytes, payload {} bytes ({} uncompressed), total {} bytes",
        sizes.executable,
        sizes.payload,
        sizes.uncompressed,
        sizes.executable + sizes.payload + 48
    );
    Ok(())
}
