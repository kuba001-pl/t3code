//! `t3 pair`: mint a one-time pairing credential for the server running on a T3 home, the way
//! `apps/server/src/cli/pair.ts` does: find it through `server-runtime.json`, confirm it answers,
//! then insert the link straight into its `statev2.sqlite` (WAL lets the CLI write while the
//! server runs). Works against a Node or a Rust server.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::auth;
use crate::ownership::{is_pid_alive, read_runtime_state};

#[derive(Debug, Default)]
pub struct PairFlags {
    pub base_dir: Option<String>,
    pub label: Option<String>,
    pub scopes: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PairError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error("No running T3 Code server found for {0}. Start one with `t3 serve`, then retry.")]
    NotRunning(String),
    #[error("The server at {origin} speaks orchestration protocol {found}; this CLI needs 2.")]
    Protocol { origin: String, found: i64 },
    #[error("unknown scope {0:?}")]
    Scope(String),
    #[error("database: {0}")]
    Db(#[from] rusqlite::Error),
}

struct LiveServer {
    state_dir: PathBuf,
    origin: String,
    dev_url: Option<String>,
    label: String,
}

/// `GET <origin>/.well-known/t3/environment` over plain HTTP/1.1.
fn probe(origin: &str) -> Option<Value> {
    let authority = origin.strip_prefix("http://")?.trim_end_matches('/');
    let mut stream = TcpStream::connect(authority).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    write!(
        stream,
        "GET /.well-known/t3/environment HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut response = Vec::new();
    stream.read_to_end(&mut response).ok()?;
    let text = String::from_utf8_lossy(&response);
    let (head, body) = text.split_once("\r\n\r\n")?;
    head.starts_with("HTTP/1.1 200")
        .then(|| serde_json::from_str(body).ok())?
}

fn find_live_server(base_dir: &Path) -> Result<LiveServer, PairError> {
    for state in ["userdata", "dev"] {
        let state_dir = base_dir.join(state);
        let Some(runtime) = read_runtime_state(&state_dir.join("server-runtime.json")) else {
            continue;
        };
        let alive = runtime
            .get("pid")
            .and_then(Value::as_u64)
            .is_some_and(is_pid_alive);
        let Some(origin) = runtime.get("origin").and_then(Value::as_str) else {
            continue;
        };
        if !alive {
            continue;
        }
        let Some(descriptor) = probe(origin) else {
            continue;
        };
        let protocol = descriptor
            .get("orchestrationProtocolVersion")
            .and_then(Value::as_i64)
            .unwrap_or(1);
        if protocol != 2 {
            return Err(PairError::Protocol {
                origin: origin.to_owned(),
                found: protocol,
            });
        }
        return Ok(LiveServer {
            state_dir,
            origin: origin.to_owned(),
            dev_url: runtime
                .get("devUrl")
                .and_then(Value::as_str)
                .map(str::to_owned),
            label: descriptor
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or("T3 Code")
                .to_owned(),
        });
    }
    Err(PairError::NotRunning(base_dir.display().to_string()))
}

pub fn run(flags: PairFlags) -> Result<(), PairError> {
    let base_dir = crate::config::ServerConfig::base_dir_from(flags.base_dir)?;
    let server = find_live_server(&base_dir)?;
    let scopes = if flags.scopes.is_empty() {
        auth::standard_scopes()
    } else {
        for scope in &flags.scopes {
            if !auth::is_grant_scope(scope) {
                return Err(PairError::Scope(scope.clone()));
            }
        }
        flags.scopes
    };
    let label = flags.label.unwrap_or_else(|| "t3 pair".to_owned());
    let connection = rusqlite::Connection::open(server.state_dir.join("statev2.sqlite"))?;
    connection.execute_batch("PRAGMA busy_timeout = 5000;")?;
    let link = auth::create_pairing_link(
        &connection,
        &scopes,
        "one-time-token",
        Some(&label),
        auth::PAIRING_TTL_MS,
    )?;
    let base = server.dev_url.as_deref().unwrap_or(&server.origin);
    let pairing_url = auth::pairing_url(base, &link.credential);
    println!("Pairing with {} ({}).", server.label, server.origin);
    println!();
    println!("Pairing URL: {pairing_url}");
    println!("App link: {}", auth::pairing_app_link(&pairing_url));
    println!("Token: {}", link.credential);
    println!("Expires: {}", crate::time::format_iso(link.expires_at_ms));
    Ok(())
}
