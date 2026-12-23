//! `server.prepareTriage` (`apps/server/src/triage/TriageService.ts` and `triageSession.ts`):
//! writes a triage session folder (context + playbook) and starts a source clone.

mod source;
pub mod text;

use std::path::Path;

use serde_json::{Value, json};

use self::text::{
    ContextInput, ContextPaths, Entry, TRIAGE_PROMPT_FILE_NAME, build_app_prompt, build_context,
    build_seed_prompt,
};
use crate::SharedState;
use crate::config::ServerConfig;
use crate::workspace::wire::io_defect;

/// `TriageService.prepare`: Ok = the RPC success value, Err = the wire error.
pub async fn prepare(state: &SharedState, payload: &Value) -> Result<Value, Value> {
    let config = &state.config;
    let version = crate::server_version();
    let source_clone = source::start_source_clone(&config.base_dir, &version).await;
    let client = describe_client(payload.get("client").unwrap_or(&Value::Null));
    let server = format!(
        "running (pid {}, version {version}); this session runs inside it",
        std::process::id()
    );
    let session = write_session(config, &Entry::App { client }, &server, Some(&source_clone))
        .await
        .map_err(|(error, path)| {
            json!({
                "_tag": "ServerPrepareTriageError",
                "cause": io_defect(&error, "open", &path),
            })
        })?;
    Ok(json!({"prompt": build_app_prompt(&session.prompt)}))
}

fn describe_client(client: &Value) -> String {
    let text = |key: &str| client.get(key).and_then(Value::as_str);
    [
        Some(text("label").unwrap_or("an unknown client").to_owned()),
        text("appVersion").map(|value| format!("version {value}")),
        text("os").map(|value| format!("on {value}")),
        text("browser").map(|value| format!("in {value}")),
        (text("webDeployment") == Some("hosted")).then(|| "(app.t3.codes)".to_owned()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ")
}

/// The files a triage session starts from.
pub struct Session {
    pub directory: std::path::PathBuf,
    pub context: String,
    pub prompt: String,
}

/// `writeTriageSession`; a failure names the file it was about.
pub async fn write_session(
    config: &ServerConfig,
    entry: &Entry,
    server: &str,
    source_clone: Option<&text::SourceClone>,
) -> Result<Session, (std::io::Error, String)> {
    let now = crate::time::now_iso();
    let session_dir = config
        .state_dir
        .join("triage")
        .join(now.replace(':', "-").replacen('.', "-", 1));
    tokio::fs::create_dir_all(&session_dir)
        .await
        .map_err(|error| (error, session_dir.to_string_lossy().into_owned()))?;

    let logs = config.logs_dir();
    let display = |path: &Path| path.to_string_lossy().into_owned();
    let context_path = session_dir.join("context.md");
    let context = build_context(&ContextInput {
        generated_at: &now,
        entry,
        os: &os_line(),
        node_version: "not applicable (this is the Rust server; there is no Node runtime)",
        server,
        source_clone,
        paths: &ContextPaths {
            state_dir: display(&config.state_dir),
            db_path: display(&config.db_path()),
            settings_path: display(&config.settings_path()),
            logs_dir: display(&logs),
            service_log_path: display(&logs.join("boot-service.log")),
            desktop_backend_log_glob: display(&logs.join("server-child*.log*")),
            relay_client_log_path: display(&logs.join("relay-client.ndjson")),
            server_trace_path: display(&logs.join("server.trace.ndjson")),
            provider_event_log_path: display(&logs.join("provider").join("events.log")),
            terminal_logs_dir: display(&logs.join("terminals")),
            provider_status_cache_dir: display(&config.caches_dir()),
            secrets_dir: display(&config.secrets_dir()),
            source_cache_dir: display(&config.base_dir.join("source")),
        },
    });
    tokio::fs::write(&context_path, context)
        .await
        .map_err(|error| (error, display(&context_path)))?;

    let prompt_path = session_dir.join(TRIAGE_PROMPT_FILE_NAME);
    tokio::fs::write(
        &prompt_path,
        build_seed_prompt(&display(&context_path), entry),
    )
    .await
    .map_err(|error| (error, display(&prompt_path)))?;
    Ok(Session {
        context: display(&context_path),
        prompt: display(&prompt_path),
        directory: session_dir,
    })
}

/// Node's `${platform} ${arch} (${os.release()})`.
fn os_line() -> String {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    };
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .or_else(|| {
            std::process::Command::new("uname")
                .arg("-r")
                .output()
                .ok()
                .and_then(|output| String::from_utf8(output.stdout).ok())
        })
        .map_or_else(|| "unknown".to_owned(), |text| text.trim().to_owned());
    format!("{platform} {arch} ({release})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_clients_like_node() {
        assert_eq!(describe_client(&json!({})), "an unknown client");
        assert_eq!(
            describe_client(&json!({
                "label": "T3 Code",
                "appVersion": "1.2.3",
                "os": "macOS",
                "browser": "Safari",
                "webDeployment": "hosted",
            })),
            "T3 Code version 1.2.3 on macOS in Safari (app.t3.codes)"
        );
        assert_eq!(
            describe_client(&json!({"label": "Phone", "os": "iOS", "webDeployment": "local"})),
            "Phone on iOS"
        );
    }
}
