//! `ManagedPolicy` (`apps/server/src/policy/ManagedPolicy.ts`, `@t3tools/shared/managedPolicyFile`,
//! `contracts/managedPolicy.ts`): the administrator's machine-wide policy file, read once at
//! startup. A file this server cannot fully enforce stops it instead of leaving it looking
//! managed: unknown keys, invalid values, and the parts of Node's schema not ported here
//! (managed settings, provider limits).

use std::sync::OnceLock;

use serde_json::{Map, Value, json};

/// `SERVER_EXIT_CODE_MANAGED_POLICY`.
pub const EXIT_CODE: i32 = 77;

const RUNTIME_MODES: [&str; 4] = [
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];
const CLIENTS: [&str; 3] = ["desktop", "local-browser", "remote"];
const BOOLEAN_LIMITS: [&str; 7] = [
    "connect",
    "webhookTasks",
    "telemetry",
    "browserCookieImport",
    "previewTunnel",
    "worktreeLayoutCommands",
    "linkedEnvironments",
];

/// The loaded policy (`ManagedPolicy` service).
#[derive(Debug, Clone)]
pub struct Policy {
    pub path: String,
    pub document: Value,
    /// `ManagedPolicySummary`: what clients are told.
    pub summary: Value,
}

static POLICY: OnceLock<Option<Policy>> = OnceLock::new();

/// The policy this server runs under, once [`install`] ran; `None` when unmanaged.
pub fn current() -> Option<&'static Policy> {
    POLICY.get().and_then(Option::as_ref)
}

/// Fixes the policy for the server's life (the first call wins, as one server runs per process).
pub fn install(policy: Option<Policy>) {
    let _ = POLICY.set(policy);
}

/// `managedPolicyPath`.
pub fn system_path() -> &'static str {
    if cfg!(target_os = "macos") {
        "/Library/Application Support/T3Code/policy.json"
    } else if cfg!(windows) {
        "C:\\Program Files\\T3Code\\policy.json"
    } else {
        "/etc/t3code/policy.json"
    }
}

/// Where the policy is read from: `T3CODE_DEV_MANAGED_POLICY_PATH` in development builds only,
/// as Node honors it only on its dev channel; any override a user can set in a release build is
/// a way around the policy.
pub fn path() -> String {
    if cfg!(debug_assertions)
        && let Ok(path) = std::env::var("T3CODE_DEV_MANAGED_POLICY_PATH")
    {
        return path;
    }
    system_path().to_owned()
}

/// `ManagedPolicyFileError.message`.
fn file_error(path: &str, reason: &str) -> String {
    format!(
        "T3 Code cannot use the managed policy at {path}: {reason}. It will not start until an administrator fixes this."
    )
}

/// `load`: the policy at `path`, `None` when no file is there, or the refusal message.
pub fn load(path: &str) -> Result<Option<Policy>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(file_error(path, "the file cannot be read")),
    };
    let schema = |detail: &str| {
        file_error(
            path,
            &format!("it is not valid JSON or does not match the policy schema ({detail})"),
        )
    };
    let raw: Value =
        serde_json::from_str(&text).map_err(|_| schema("Expected a valid JSON string"))?;
    let document = decode(&raw).map_err(|detail| schema(&detail))?;
    let document = with_retired_links_setting(document);
    if let Some(reason) = unenforceable(&document) {
        return Err(file_error(path, &reason));
    }
    let summary = summarize(&document);
    Ok(Some(Policy {
        path: path.to_owned(),
        document,
        summary,
    }))
}

fn at(path: &[String]) -> String {
    path.iter().map(|segment| format!("[{segment}]")).collect()
}

fn key(name: &str) -> String {
    serde_json::to_string(name).unwrap_or_default()
}

fn located(message: &str, path: &[String]) -> String {
    if path.is_empty() {
        message.to_owned()
    } else {
        format!("{message} at {}", at(path))
    }
}

fn object<'a>(value: &'a Value, path: &[String]) -> Result<&'a Map<String, Value>, String> {
    value
        .as_object()
        .ok_or_else(|| located("Expected object", path))
}

fn child(path: &[String], name: &str) -> Vec<String> {
    let mut next = path.to_vec();
    next.push(key(name));
    next
}

fn no_excess(map: &Map<String, Value>, known: &[&str], path: &[String]) -> Result<(), String> {
    match map.keys().find(|name| !known.contains(&name.as_str())) {
        Some(extra) => Err(located("Expected no excess property", &child(path, extra))),
        None => Ok(()),
    }
}

/// `TrimmedNonEmptyString`: trimmed, and not blank.
fn trimmed(value: &Value, path: &[String]) -> Result<Value, String> {
    let text = value
        .as_str()
        .ok_or_else(|| located("Expected string", path))?;
    let text = crate::mcp_oauth::js_trim(text);
    if text.is_empty() {
        return Err(located("Expected a non-blank string", path));
    }
    Ok(json!(text))
}

fn literal(value: &Value, options: &[&str], path: &[String]) -> Result<Value, String> {
    match value.as_str() {
        Some(text) if options.contains(&text) => Ok(json!(text)),
        _ => Err(located(
            &format!(
                "Expected {}",
                options
                    .iter()
                    .map(|option| key(option))
                    .collect::<Vec<_>>()
                    .join(" | ")
            ),
            path,
        )),
    }
}

fn boolean(value: &Value, path: &[String]) -> Result<Value, String> {
    value
        .as_bool()
        .map(Value::Bool)
        .ok_or_else(|| located("Expected boolean", path))
}

/// `ManagedPolicyDocument`, decoded with excess properties rejected.
fn decode(raw: &Value) -> Result<Value, String> {
    let root: Vec<String> = Vec::new();
    let map = object(raw, &root)?;
    let mut out = Map::new();
    match map.get("schemaVersion") {
        None => return Err(located("Missing key", &child(&root, "schemaVersion"))),
        Some(version) if version.as_f64() == Some(1.0) => {
            out.insert("schemaVersion".into(), json!(1));
        }
        Some(_) => return Err(located("Expected 1", &child(&root, "schemaVersion"))),
    }
    let organization = map
        .get("organization")
        .ok_or_else(|| located("Missing key", &child(&root, "organization")))?;
    out.insert(
        "organization".into(),
        trimmed(organization, &child(&root, "organization"))?,
    );
    if let Some(url) = map.get("supportUrl") {
        out.insert(
            "supportUrl".into(),
            trimmed(url, &child(&root, "supportUrl"))?,
        );
    }
    if let Some(settings) = map.get("settings") {
        out.insert(
            "settings".into(),
            decode_settings(settings, &child(&root, "settings"))?,
        );
    }
    if let Some(limits) = map.get("limits") {
        out.insert(
            "limits".into(),
            decode_limits(limits, &child(&root, "limits"))?,
        );
    }
    no_excess(
        map,
        &[
            "schemaVersion",
            "organization",
            "supportUrl",
            "settings",
            "limits",
        ],
        &root,
    )?;
    Ok(Value::Object(out))
}

fn decode_settings(value: &Value, path: &[String]) -> Result<Value, String> {
    let map = object(value, path)?;
    let mut out = Map::new();
    for (name, setting) in map {
        let here = child(path, name);
        let entry = object(setting, &here)?;
        let value = entry
            .get("value")
            .ok_or_else(|| located("Missing key", &child(&here, "value")))?;
        let locked = entry
            .get("locked")
            .ok_or_else(|| located("Missing key", &child(&here, "locked")))?;
        let locked = boolean(locked, &child(&here, "locked"))?;
        no_excess(entry, &["value", "locked"], &here)?;
        out.insert(name.clone(), json!({"value": value, "locked": locked}));
    }
    Ok(Value::Object(out))
}

fn decode_limits(value: &Value, path: &[String]) -> Result<Value, String> {
    let map = object(value, path)?;
    let mut out = Map::new();
    if let Some(mode) = map.get("maxRuntimeMode") {
        out.insert(
            "maxRuntimeMode".into(),
            literal(mode, &RUNTIME_MODES, &child(path, "maxRuntimeMode"))?,
        );
    }
    if let Some(clients) = map.get("clients") {
        let here = child(path, "clients");
        let list = clients
            .as_array()
            .ok_or_else(|| located("Expected array", &here))?;
        if list.is_empty() {
            return Err(located("Missing key", &child_index(&here, 0)));
        }
        let decoded = list
            .iter()
            .enumerate()
            .map(|(index, client)| literal(client, &CLIENTS, &child_index(&here, index)))
            .collect::<Result<Vec<_>, _>>()?;
        out.insert("clients".into(), Value::Array(decoded));
    }
    for name in BOOLEAN_LIMITS {
        if let Some(flag) = map.get(name) {
            out.insert(name.into(), boolean(flag, &child(path, name))?);
        }
    }
    if let Some(providers) = map.get("providers") {
        // Shape only: this server refuses a policy that limits providers (`unenforceable`).
        out.insert(
            "providers".into(),
            object(providers, &child(path, "providers"))?.clone().into(),
        );
    }
    if let Some(updates) = map.get("updates") {
        out.insert(
            "updates".into(),
            decode_updates(updates, &child(path, "updates"))?,
        );
    }
    no_excess(
        map,
        &[
            "maxRuntimeMode",
            "clients",
            "connect",
            "webhookTasks",
            "telemetry",
            "browserCookieImport",
            "previewTunnel",
            "worktreeLayoutCommands",
            "linkedEnvironments",
            "providers",
            "updates",
        ],
        path,
    )?;
    Ok(Value::Object(out))
}

fn child_index(path: &[String], index: usize) -> Vec<String> {
    let mut next = path.to_vec();
    next.push(index.to_string());
    next
}

fn decode_updates(value: &Value, path: &[String]) -> Result<Value, String> {
    let map = object(value, path)?;
    let mut out = Map::new();
    let mode = map
        .get("mode")
        .ok_or_else(|| located("Missing key", &child(path, "mode")))?;
    out.insert(
        "mode".into(),
        literal(mode, &["auto", "off"], &child(path, "mode"))?,
    );
    if let Some(feed) = map.get("feedUrl") {
        let here = child(path, "feedUrl");
        let trimmed = trimmed(feed, &here)?;
        let text = trimmed.as_str().unwrap_or_default();
        let https = text.len() > 8
            && text[..8].eq_ignore_ascii_case("https://")
            && !text[8..].starts_with(|c: char| c.is_whitespace() || c == '/');
        if !https {
            return Err(located("Expected an https URL", &here));
        }
        out.insert("feedUrl".into(), trimmed);
    }
    if let Some(nightly) = map.get("allowNightly") {
        out.insert(
            "allowNightly".into(),
            boolean(nightly, &child(path, "allowNightly"))?,
        );
    }
    no_excess(map, &["mode", "feedUrl", "allowNightly"], path)?;
    Ok(Value::Object(out))
}

/// `withRetiredLinksSetting`: links were once a setting; a policy that locked it off still
/// switches them off.
fn with_retired_links_setting(mut document: Value) -> Value {
    let Some(retired) = document["settings"]
        .as_object_mut()
        .and_then(|settings| settings.remove("linkedEnvironmentsEnabled"))
    else {
        return document;
    };
    if retired["locked"] == true && retired["value"] == false {
        let mut limits = Map::new();
        limits.insert("linkedEnvironments".into(), json!(false));
        if let Some(existing) = document["limits"].as_object() {
            for (name, value) in existing {
                limits.insert(name.clone(), value.clone());
            }
        }
        document["limits"] = Value::Object(limits);
    }
    document
}

/// The parts of Node's policy this server cannot enforce yet, as a refusal reason. Starting
/// anyway would look managed without being managed.
fn unenforceable(document: &Value) -> Option<String> {
    if let Some(settings) = document["settings"].as_object()
        && let Some(path) = settings.keys().next()
    {
        let segments: Vec<&str> = path.split('.').collect();
        if segments.iter().any(|segment| segment.is_empty()) {
            return Some(format!("\"{path}\" is not a settings path"));
        }
        if !super::settings::defaults().contains_key(segments[0]) {
            return Some(format!(
                "\"{path}\" is not a setting this version can manage"
            ));
        }
        return Some(format!(
            "\"{path}\" is a managed setting, which this server cannot enforce yet"
        ));
    }
    if document["limits"].get("providers").is_some() {
        return Some(
            "limits.providers is a provider limit, which this server cannot enforce yet".into(),
        );
    }
    None
}

/// Every driver's launch fields a runtime-mode ceiling takes from users (`lockedInstanceFields`
/// under `maxRuntimeMode`: each driver's launch configuration and whole `environment` belong to
/// the administrator), as Node lists them.
const CEILING_LOCKED_INSTANCE_FIELDS: &[(&str, &[&str])] = &[
    (
        "codex",
        &[
            "config.binaryPath",
            "config.launchArgs",
            "config.homePath",
            "config.shadowHomePath",
            "environment",
        ],
    ),
    (
        "claudeAgent",
        &[
            "config.binaryPath",
            "config.launchArgs",
            "config.homePath",
            "environment",
        ],
    ),
    ("antigravity", &["config.binaryPath", "environment"]),
    ("cursor", &["config.binaryPath", "environment"]),
    ("fx", &["config.binaryPath", "environment"]),
    ("kiro", &["config.binaryPath", "environment"]),
    ("muse", &["config.binaryPath", "environment"]),
    (
        "opencode",
        &["config.binaryPath", "config.serverUrl", "environment"],
    ),
    (
        "pi",
        &["config.binaryPath", "config.launchArgs", "environment"],
    ),
    (
        "acpRegistry",
        &["config.commandPath", "config.commandArgs", "environment"],
    ),
];

/// `ManagedProviders.applyLimits` under a runtime-mode ceiling with no pinned instances: every
/// known driver's instance loses its launch fields and environment, so nothing a user set can
/// launch an agent past the ceiling (`overlayInstance`).
pub fn apply_limits(settings: &mut Map<String, Value>) {
    let Some(policy) = current() else {
        return;
    };
    if policy.document["limits"].get("maxRuntimeMode").is_none() {
        return;
    }
    let Some(Value::Object(instances)) = settings.get_mut("providerInstances") else {
        return;
    };
    for instance in instances.values_mut() {
        let Some(envelope) = instance.as_object_mut() else {
            continue;
        };
        let driver = envelope
            .get("driver")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let Some((_, fields)) = CEILING_LOCKED_INSTANCE_FIELDS
            .iter()
            .find(|(known, _)| *known == driver)
        else {
            continue;
        };
        let had_config = envelope.contains_key("config");
        let mut config = envelope
            .remove("config")
            .and_then(|config| config.as_object().cloned())
            .unwrap_or_default();
        for field in fields
            .iter()
            .filter_map(|field| field.strip_prefix("config."))
        {
            config.remove(field);
        }
        envelope.remove("environment");
        if had_config || !config.is_empty() {
            envelope.insert("config".into(), Value::Object(config));
        }
    }
}

/// `ManagedPolicyRefusedError.message`.
pub fn refused(document: &Value, action: &str, detail: Option<&str>) -> String {
    let organization = document["organization"]
        .as_str()
        .unwrap_or("Your organization");
    match detail {
        Some(detail) => format!("{organization}'s policy does not allow {action}, {detail}."),
        None => format!("{organization}'s policy does not allow {action}."),
    }
}

/// `checkServerReachability` before the server binds: a policy file rules out every client kind
/// it leaves out of `limits.clients`.
pub fn check_reachability(auth_policy: &str, host: Option<&str>) -> Result<(), String> {
    let Some(policy) = current() else {
        return Ok(());
    };
    let document = &policy.document;
    let wanted = match auth_policy {
        "desktop-managed-local" => "desktop",
        "loopback-browser" => "local-browser",
        _ => "remote",
    };
    let allowed = document["limits"]["clients"]
        .as_array()
        .is_none_or(|clients| clients.iter().any(|client| client == wanted));
    if allowed {
        return Ok(());
    }
    Err(match wanted {
        "remote" => refused(
            document,
            "remote clients",
            Some(&format!(
                "so the server cannot listen on {}",
                match host {
                    Some("") => "every interface",
                    Some(host) => host,
                    None => "this host",
                }
            )),
        ),
        "desktop" => refused(document, "the desktop app", None),
        _ => refused(document, "browsers on this machine", None),
    })
}

/// `ManagedLimits.allowsRemoteClients`: anything off this machine may pair.
pub fn allows_remote_clients(document: &Value) -> bool {
    document["limits"]["clients"]
        .as_array()
        .is_none_or(|clients| clients.iter().any(|client| client == "remote"))
}

/// `createPairingLink`'s refusal: every link but the startup one lets another device pair.
pub fn pairing_refusal() -> Option<String> {
    let document = &current()?.document;
    (!allows_remote_clients(document)).then(|| {
        refused(
            document,
            "remote clients",
            Some("so this server cannot create pairing links"),
        )
    })
}

/// `ManagedLimits.allowsConnect`: Connect is remote access too.
pub fn allows_connect(document: &Value) -> bool {
    document["limits"]["connect"] != false && allows_remote_clients(document)
}

/// `summarizeLimits` and the summary around it: only what clients may see.
fn summarize(document: &Value) -> Value {
    let mut summary = Map::new();
    summary.insert("organization".into(), document["organization"].clone());
    if let Some(url) = document.get("supportUrl") {
        summary.insert("supportUrl".into(), url.clone());
    }
    summary.insert("lockedSettings".into(), json!([]));
    if let Some(limits) = document.get("limits").and_then(Value::as_object) {
        let mut out = Map::new();
        if let Some(mode) = limits.get("maxRuntimeMode") {
            out.insert("maxRuntimeMode".into(), mode.clone());
        }
        if let Some(clients) = limits.get("clients") {
            out.insert("clients".into(), clients.clone());
        }
        if !allows_connect(document) {
            out.insert("connect".into(), json!(false));
        }
        // `connect` is summarized above: also false when `clients` leaves out `remote`.
        for name in &BOOLEAN_LIMITS[1..] {
            if let Some(value) = limits.get(*name) {
                out.insert((*name).into(), value.clone());
            }
        }
        if limits.contains_key("maxRuntimeMode") {
            let locked: Map<String, Value> = CEILING_LOCKED_INSTANCE_FIELDS
                .iter()
                .map(|(driver, fields)| ((*driver).to_owned(), json!(fields)))
                .collect();
            out.insert("providers".into(), json!({"lockedInstanceFields": locked}));
        }
        if let Some(updates) = limits.get("updates") {
            let mut kept = Map::new();
            kept.insert("mode".into(), updates["mode"].clone());
            if let Some(nightly) = updates.get("allowNightly") {
                kept.insert("allowNightly".into(), nightly.clone());
            }
            out.insert("updates".into(), Value::Object(kept));
        }
        summary.insert("limits".into(), Value::Object(out));
    }
    Value::Object(summary)
}

/// `limits.maxRuntimeMode` with the organization, when the policy sets one.
pub fn runtime_mode_ceiling() -> Option<(&'static str, &'static str)> {
    let policy = current()?;
    Some((
        policy.document["organization"].as_str()?,
        policy.document["limits"]["maxRuntimeMode"].as_str()?,
    ))
}

/// `managedRuntimeModeCeilingMessage`.
pub fn ceiling_message(organization: &str, ceiling: &str) -> String {
    let label = match ceiling {
        "approval-required" => "Supervised",
        "auto-accept-edits" => "Auto-accept edits",
        "auto" => "Auto",
        _ => "Full access",
    };
    format!("{organization} limits threads to {label}.")
}

/// `managedRuntimeModeDenial`: why `mode` is unavailable under the ceiling.
pub fn runtime_mode_denial(mode: &str) -> Option<String> {
    let (organization, ceiling) = runtime_mode_ceiling()?;
    crate::mcp::tools::access::runtime_mode_above(mode, ceiling)
        .then(|| ceiling_message(organization, ceiling))
}

/// Whether a refusal is `OrchestratorRuntimeModeAboveCeilingError`'s message.
pub fn is_ceiling_refusal(text: &str) -> bool {
    runtime_mode_ceiling().is_some_and(|(organization, ceiling)| {
        let limit = ceiling_message(organization, ceiling);
        text == limit || text == format!("{limit} Switch this thread's mode to continue.")
    })
}

/// `managedCapabilityDenial` for the boolean limits and `remoteClients`.
pub fn capability_denial(capability: &str) -> Option<String> {
    let policy = current()?;
    let document = &policy.document;
    let limits = document.get("limits")?;
    let denied = match capability {
        "remoteClients" => !allows_remote_clients(document),
        "connect" => !allows_connect(document),
        other => limits[other] == false,
    };
    let label = match capability {
        "remoteClients" => "connecting from other devices",
        "connect" => "T3 Connect",
        "webhookTasks" => "webhook tasks",
        "browserCookieImport" => "importing browser cookies",
        "previewTunnel" => "opening this machine's local servers on other devices",
        "worktreeLayoutCommands" => "project worktree layout commands",
        "linkedEnvironments" => "linked environments",
        other => other,
    };
    denied.then(|| {
        format!(
            "{}'s policy does not allow {label}.",
            document["organization"].as_str().unwrap_or_default()
        )
    })
}

/// `managedCapabilityDenial(…, "linkedEnvironments")`, borrowed for the server's life.
pub fn links_disabled() -> Option<&'static str> {
    static DENIAL: OnceLock<Option<String>> = OnceLock::new();
    DENIAL
        .get_or_init(|| capability_denial("linkedEnvironments"))
        .as_deref()
}

/// `deniedBy` for `telemetry`: the policy can only switch analytics off.
pub fn telemetry_denied() -> bool {
    current().is_some_and(|policy| policy.document["limits"]["telemetry"] == false)
}
