//! What a server does for the person who started it (`serverRuntimeStartup.ts`,
//! `startupAccess.ts`): opens a project for its folder, then the browser, or prints how to pair.

use std::fmt::Write as _;
use std::process::Stdio;

use serde_json::{Map, Value, json};

use crate::config::{Mode, StartupPresentation};
use crate::host_address;
use crate::orchestration::runtime::ProjectFailure;
use crate::{SharedState, auth};

const DEFAULT_MODEL: &str = "gpt-6.3-astra";

/// `Console.log` of an info line in the server's log.
fn info(message: &str) {
    println!("{}", crate::cli::log("INFO", message));
}

/// `resolveAutoBootstrapWelcomeTargets`: a project for the folder the server runs in, with a
/// thread to type into, both named in the welcome event.
pub async fn open_working_directory(state: &SharedState) -> Map<String, Value> {
    let root = state.config.cwd.to_string_lossy().into_owned();
    let found = state
        .read({
            let root = root.clone();
            move |connection| {
                use rusqlite::OptionalExtension as _;
                connection
                    .query_row(
                        "SELECT project_id FROM projection_projects
                         WHERE workspace_root = ?1 AND deleted_at IS NULL
                         ORDER BY created_at LIMIT 1",
                        [root],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()
            }
        })
        .await
        .ok()
        .flatten();
    let created = found.is_none();
    let project_id = match found {
        Some(id) => id,
        None => {
            let id = uuid::Uuid::new_v4().to_string();
            let title = state.config.cwd.file_name().map_or_else(
                || "project".to_owned(),
                |name| name.to_string_lossy().into_owned(),
            );
            let input = json!({
                "type": "project.create",
                "commandId": uuid::Uuid::new_v4().to_string(),
                "projectId": id,
                "title": title,
                "workspaceRoot": root,
            });
            let input = input.as_object().expect("an object");
            match crate::mcp::tools::project_write::create_project(state, input).await {
                Ok(_) => id,
                Err(ProjectFailure::Invalid(detail)) => {
                    crate::cli::warn(&format!(
                        "Skipped bootstrap project {{ detail: '{detail}' }}"
                    ));
                    return Map::new();
                }
                Err(error) => {
                    crate::cli::warn(&format!(
                        "Skipped bootstrap project {{ detail: '{}' }}",
                        error.message()
                    ));
                    return Map::new();
                }
            }
        }
    };
    let mut targets = Map::new();
    targets.insert("bootstrapProjectId".into(), json!(project_id));
    targets.insert("bootstrapProjectCreated".into(), json!(created));
    let (thread, created) = match listed_thread(state, &project_id).await {
        Some(thread) => (Some(thread), false),
        None => (launch_thread(state, &project_id).await, true),
    };
    if let Some(thread) = thread {
        targets.insert("bootstrapThreadId".into(), json!(thread));
        targets.insert("bootstrapThreadCreated".into(), json!(created));
    }
    targets
}

/// The project's newest thread that the sidebar lists.
async fn listed_thread(state: &SharedState, project_id: &str) -> Option<String> {
    let project_id = project_id.to_owned();
    state
        .read(move |connection| {
            use rusqlite::OptionalExtension as _;
            connection
                .query_row(
                    "SELECT thread_id FROM orchestration_v2_projection_threads
                     WHERE project_id = ?1 AND deleted_at IS NULL AND archived_at IS NULL
                       AND json_extract(payload_json, '$.lineage.relationshipToParent') IS NOT 'subagent'
                       AND json_extract(payload_json, '$.lineage.sideChat') IS NOT 1
                       AND json_extract(payload_json, '$.lineage.workflowStep') IS NOT 1
                     ORDER BY updated_at DESC, thread_id LIMIT 1",
                    [project_id],
                    |row| row.get(0),
                )
                .optional()
        })
        .await
        .ok()
        .flatten()
}

async fn launch_thread(state: &SharedState, project_id: &str) -> Option<String> {
    let settings = state.host.settings.get();
    let setting = |key: &str| {
        settings
            .get("projectSettingsOverrides")
            .and_then(|overrides| overrides.get(project_id)?.get(key))
            .or_else(|| settings.get(key))
            .filter(|value| !value.is_null())
            .cloned()
    };
    let launch = json!({
        "commandId": uuid::Uuid::new_v4().to_string(),
        "projectId": project_id,
        "title": "New thread",
        "modelSelection": setting("defaultModelSelection")
            .unwrap_or_else(|| json!({"instanceId": "codex", "model": DEFAULT_MODEL})),
        "interactionMode": "default",
        "runtimeMode": setting("defaultRuntimeMode").unwrap_or_else(|| json!("full-access")),
        "workspaceStrategy": {"type": "root"},
        "createdBy": "system",
        "creationSource": "server",
    });
    let mut launch: t3_protocol::commands::ThreadLaunch = serde_json::from_value(launch).ok()?;
    if let Err(refusal) = state.orchestrator.check_launch(&mut launch).await {
        info(&format!("Skipped bootstrap thread: {}", refusal.message));
        return None;
    }
    match state.orchestrator.launch(launch).await {
        Ok(launched) => Some(launched.thread_id),
        Err(error) => {
            crate::cli::warn(&format!("Failed to launch bootstrap thread: {error}"));
            None
        }
    }
}

/// Tells the user how to get in: opens the browser (`t3`), or prints the pairing details
/// (`t3 serve`).
pub async fn announce(state: &SharedState, tailscale: bool) -> rusqlite::Result<()> {
    let config = &state.config;
    let headless = config.startup == StartupPresentation::Headless;
    let base = if headless {
        let served = if tailscale {
            tailnet_url(state).await
        } else {
            None
        };
        served.unwrap_or_else(|| {
            host_address::connection_string(
                config.host.as_deref(),
                state.port,
                config.private_network_only,
            )
        })
    } else {
        config
            .dev_url
            .clone()
            .unwrap_or_else(|| config.origin(state.port))
    };
    if !headless && config.mode == Mode::Desktop {
        open_browser(state, &base);
        return Ok(());
    }
    if headless && crate::host::self_update::launcher().is_some() {
        // The service's log is no place for a pairing code.
        println!(
            "T3 Code server is ready.\nConnection string: {base}\nRun `t3 pair` on this machine to connect a device.\n"
        );
        return Ok(());
    }
    let ttl = if config.is_dev() {
        auth::DEV_STARTUP_PAIRING_TTL_MS
    } else {
        auth::PAIRING_TTL_MS
    };
    let inner = state.clone();
    let link = state
        .write(move |connection| {
            inner.auth.create_pairing_link(
                connection,
                &auth::administrative_scopes(),
                "administrative-bootstrap",
                None,
                ttl,
                None,
            )
        })
        .await?;
    let pairing_url = auth::pairing_url(&base, &link.credential);
    if headless {
        println!("{}", headless_output(&base, &link.credential, &pairing_url));
    } else {
        info("Authentication required. Open T3 Code using the pairing URL.");
        println!("  pairingUrl: {pairing_url}");
        open_browser(state, &base);
    }
    Ok(())
}

/// `resolveTailscaleServeConnectionString`: the Tailscale Serve address once it answers. Its first
/// HTTPS request may take seconds, for the certificate.
async fn tailnet_url(state: &SharedState) -> Option<String> {
    for attempt in 0..5 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
        if let Some(url) = state.discovery.served_address().await {
            return Some(url.trim_end_matches('/').to_owned());
        }
    }
    None
}

/// `formatHeadlessServeOutput`.
fn headless_output(base: &str, token: &str, pairing_url: &str) -> String {
    let mut out = format!(
        "T3 Code server is ready.\nConnection string: {base}\nToken: {token}\nPairing URL: \
         {pairing_url}\nApp link: {}\n",
        auth::pairing_app_link(pairing_url)
    );
    let local = url::Url::parse(base).is_ok_and(|url| {
        url.scheme() == "https" || url.host_str().is_some_and(host_address::is_loopback_name)
    });
    if !local {
        out.push_str(
            "\nWarning: this address uses plain HTTP. Anyone on the same network can read the\n\
             token and control this machine. Use it over a VPN or tailnet you trust.\n",
        );
    }
    let _ = writeln!(out, "\n{}", terminal_qr_code(pairing_url));
    out
}

/// `renderTerminalQrCode`: two rows of modules per line of half blocks.
pub fn terminal_qr_code(text: &str) -> String {
    const MARGIN: isize = 2;
    let Some(code) = t3_protocol::qr::encode_text(text, t3_protocol::qr::Ecc::Medium) else {
        return String::new();
    };
    let size = code.size as isize;
    let dark =
        |x: isize, y: isize| x >= 0 && y >= 0 && code.module(x.unsigned_abs(), y.unsigned_abs());
    let rows: Vec<String> = (-MARGIN..size + MARGIN)
        .step_by(2)
        .map(|y| {
            (-MARGIN..size + MARGIN)
                .map(|x| match (dark(x, y), dark(x, y + 1)) {
                    (true, true) => '\u{2588}',
                    (true, false) => '\u{2580}',
                    (false, true) => '\u{2584}',
                    (false, false) => ' ',
                })
                .collect()
        })
        .collect();
    rows.join("\n")
}

/// `launchBrowser`: whether something took the address.
pub fn launch_browser(target: &str) -> bool {
    let (command, args): (&str, Vec<&str>) = if cfg!(target_os = "macos") {
        ("open", vec![target])
    } else if cfg!(windows) {
        ("rundll32", vec!["url.dll,FileProtocolHandler", target])
    } else {
        ("xdg-open", vec![target])
    };
    let started = std::process::Command::new(command)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    // Reaped off the runtime: the opener may live as long as the browser it started.
    started
        .map(|mut child| std::thread::spawn(move || child.wait()))
        .is_ok()
}

/// `maybeOpenBrowser`.
fn open_browser(state: &SharedState, target: &str) {
    if !state.config.no_browser && !launch_browser(target) {
        info(
            "browser auto-open unavailable { hint: 'Open the pairing URL above in your browser.' }",
        );
    }
}
