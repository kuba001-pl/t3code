//! `t3`: `serve` runs the server; `pair` mints a pairing credential for a running one.

use t3_server::config::{ServeFlags, ServerConfig};
use t3_server::ownership::{EXIT_CODE_STATE_DIR_OWNED, OwnershipError};
use t3_server::pair::PairFlags;
use t3_server::server::ServeError;

const USAGE: &str = "usage:
  t3 serve [--port <n>] [--host <host>] [--base-dir <dir>] [--dev-url <url>] [--mode web|desktop]
  t3 pair  [--base-dir <dir>] [--label <text>] [--scope <scope>]...
  t3 mcp-token [--base-dir <dir>] [--label <text>]   bearer token for /mcp
      [--access read-only|approval-required|auto-accept-edits|full-access]
  t3 mcp-token --thread <id> [--base-dir <dir>]      a launched agent's token for that thread
      [--capabilities a,b] [--provider-instance <id>] [--subagent true]
  t3 browser setup [--base-dir <dir>]                 allow Chrome's sandbox here, install its libraries and fonts
  t3 workflow <command> ...                           start, inspect and steer workflow runs
  t3 acp-mcp-bridge                                   MCP stdio bridge for ACP agents
  t3 acp-mcp-call <tool> <arguments-json|->           one T3 tool call from a terminal
  t3 __bundle-node <out> [--exe <path>] [--workers <dir>] [--node <path>] [--level <n>]
                                                      this binary (or <path>) with the Node workers appended
  t3 --version

Environment: T3CODE_PORT, T3CODE_HOST, T3CODE_HOME, T3CODE_MODE, VITE_DEV_SERVER_URL,
T3CODE_DEV_ALLOWED_ORIGINS, T3CODE_ENVIRONMENT_LABEL.";

fn fail(message: impl std::fmt::Display, code: i32) -> ! {
    eprintln!("t3: {message}");
    std::process::exit(code);
}

/// Splits `--flag value` and `--flag=value` pairs.
fn flag_pairs(args: &[String]) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let Some(name) = arg.strip_prefix("--") else {
            fail(format!("unexpected argument {arg:?}\n{USAGE}"), 2);
        };
        let (name, value) = match name.split_once('=') {
            Some((name, value)) => (name.to_owned(), value.to_owned()),
            None => match iter.next() {
                Some(value) => (name.to_owned(), value.clone()),
                None => fail(format!("--{name} needs a value\n{USAGE}"), 2),
            },
        };
        pairs.push((name, value));
    }
    pairs
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-v") => println!("{}", t3_server::server_version()),
        Some("serve") => {
            let mut flags = ServeFlags::default();
            for (name, value) in flag_pairs(&args[1..]) {
                match name.as_str() {
                    "port" => flags.port = Some(value),
                    "host" => flags.host = Some(value),
                    "base-dir" => flags.base_dir = Some(value),
                    "dev-url" => flags.dev_url = Some(value),
                    "mode" => flags.mode = Some(value),
                    other => fail(format!("unknown flag --{other}\n{USAGE}"), 2),
                }
            }
            let config = ServerConfig::resolve(flags).unwrap_or_else(|error| fail(error, 2));
            // Large async state machines (nested tracker/provider dispatch) overflowed tokio's
            // 2 MiB default worker stack in debug builds; 8 MiB is reserved virtual memory only.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_stack_size(8 * 1024 * 1024)
                .build()
                .unwrap_or_else(|error| fail(error, 1));
            if let Err(error) = runtime.block_on(t3_server::server::run(config)) {
                let code = match error {
                    ServeError::Ownership(OwnershipError::AlreadyRunning(_)) => {
                        EXIT_CODE_STATE_DIR_OWNED
                    }
                    ServeError::ManagedPolicy(_) => t3_server::host::managed_policy::EXIT_CODE,
                    _ => 1,
                };
                fail(error, code);
            }
            // Open WebSocket subscriptions may still hold runtime tasks; do not wait for them.
            runtime.shutdown_background();
        }
        Some("pair") => {
            let mut flags = PairFlags::default();
            for (name, value) in flag_pairs(&args[1..]) {
                match name.as_str() {
                    "base-dir" => flags.base_dir = Some(value),
                    "label" => flags.label = Some(value),
                    "scope" => flags.scopes.push(value),
                    other => fail(format!("unknown flag --{other}\n{USAGE}"), 2),
                }
            }
            if let Err(error) = t3_server::pair::run(flags) {
                fail(error, 1);
            }
        }
        Some("mcp-token") => {
            let (mut base_dir, mut label, mut thread) = (None, None, None);
            let mut options = t3_server::mcp::token::ThreadOptions::default();
            for (name, value) in flag_pairs(&args[1..]) {
                match name.as_str() {
                    "base-dir" => base_dir = Some(value),
                    "label" => label = Some(value),
                    "thread" => thread = Some(value),
                    "capabilities" => {
                        options.capabilities = Some(
                            value
                                .split(',')
                                .filter(|c| !c.is_empty())
                                .map(str::to_owned)
                                .collect(),
                        );
                    }
                    "provider-instance" => options.provider_instance = Some(value),
                    "subagent" => options.subagent = value == "true",
                    "access" => options.access = Some(value),
                    other => fail(format!("unknown flag --{other}\n{USAGE}"), 2),
                }
            }
            match t3_server::mcp::token::run_with(base_dir, label, thread, options) {
                Ok(token) => println!("{token}"),
                Err(error) => fail(error, 1),
            }
        }
        Some("browser") => {
            if args.get(1).map(String::as_str) != Some("setup") {
                fail(USAGE, 2);
            }
            let mut base_dir = None;
            for (name, value) in flag_pairs(&args[2..]) {
                match name.as_str() {
                    "base-dir" => base_dir = Some(value),
                    other => fail(format!("unknown flag --{other}\n{USAGE}"), 2),
                }
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap_or_else(|error| fail(error, 1));
            let setup = t3_server::host::server_browser::host_check::setup(base_dir);
            if let Err(error) = runtime.block_on(setup) {
                fail(error, 1);
            }
        }
        // ACP agents spawn the bridge per session and the call per terminal tool call.
        Some("acp-mcp-bridge") => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap_or_else(|error| fail(error, 1));
            if let Err(error) =
                runtime.block_on(t3_server::provider::mcp_bridge::run_stdio_bridge())
            {
                fail(error, 2);
            }
        }
        Some("acp-mcp-call") => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap_or_else(|error| fail(error, 1));
            match runtime.block_on(t3_server::provider::mcp_bridge::run_call(&args[1..])) {
                Ok(result) => println!("{result}"),
                Err(error) => fail(error, 2),
            }
        }
        // A managed Codex's `auth.command`: the bare token on stdout.
        Some("__managed-chatgpt-token") => {
            use std::io::Write;
            match t3_server::provider::chatgpt_broker::run_token_command(&args[1..]) {
                Ok(token) => {
                    let _ = std::io::stdout().write_all(token.as_bytes());
                }
                Err(error) => {
                    eprintln!("{error}");
                    std::process::exit(1);
                }
            }
        }
        // Node's isolated extractor entry point: exit 2 rejects the document.
        Some("__document-text") => {
            let path = args.get(1).map(String::as_str).unwrap_or_default();
            let extension = args.get(2).map(String::as_str).unwrap_or_default();
            match t3_server::provider::document_text::extract(std::path::Path::new(path), extension)
            {
                Ok(text) => {
                    use std::io::Write;
                    let _ = std::io::stdout().write_all(text.as_bytes());
                }
                Err(t3_server::provider::document_text::Stop::Io(error)) => fail(error, 1),
                Err(_) => std::process::exit(2),
            }
        }
        Some("workflow") => {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap_or_else(|error| fail(error, 1));
            if let Err(message) = runtime.block_on(t3_server::workflow_cli::run(&args[1..])) {
                eprintln!("{message}");
                std::process::exit(1);
            }
        }
        Some("__bundle-node") => {
            let Some(out) = args.get(1) else {
                fail(format!("__bundle-node needs an output path\n{USAGE}"), 2);
            };
            let mut exe = None;
            let mut workers = None;
            let mut node = None;
            let mut level = 19;
            for (name, value) in flag_pairs(&args[2..]) {
                match name.as_str() {
                    "exe" => exe = Some(std::path::PathBuf::from(value)),
                    "workers" => workers = Some(std::path::PathBuf::from(value)),
                    "node" => node = Some(std::path::PathBuf::from(value)),
                    "level" => {
                        level = value
                            .parse()
                            .unwrap_or_else(|_| fail("--level is a number", 2));
                    }
                    other => fail(format!("unknown flag --{other}\n{USAGE}"), 2),
                }
            }
            let workers = workers
                .or_else(|| {
                    t3_server::node_runtime::runtime()
                        .ok()
                        .map(|runtime| runtime.workers)
                })
                .unwrap_or_else(|| fail("no worker tree: pass --workers", 2));
            let exe = exe
                .unwrap_or_else(|| std::env::current_exe().unwrap_or_else(|error| fail(error, 1)));
            match t3_server::node_runtime::bundle(
                &exe,
                &workers,
                node.as_deref(),
                std::path::Path::new(out),
                level,
            ) {
                Ok(sizes) => println!(
                    "executable {} bytes, payload {} bytes ({} uncompressed), total {} bytes",
                    sizes.executable,
                    sizes.payload,
                    sizes.uncompressed,
                    sizes.executable + sizes.payload + 48
                ),
                Err(error) => fail(error, 1),
            }
        }
        Some("help" | "--help" | "-h") | None => println!("{USAGE}"),
        Some(other) => fail(format!("unknown command {other:?}\n{USAGE}"), 2),
    }
}
