//! The execution environment descriptor (`GET /.well-known/t3/environment`, and
//! `config.environment` in the server config stream). Mirrors
//! `apps/server/src/environment/ServerEnvironment.ts`, but advertises only the capabilities this
//! server implements: clients gate features on them, and absent means "older server".

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::persistence::MIGRATION_HEAD;

/// Reads `<stateDir>/environment-id`, creating it (a UUID) on first start.
pub fn load_or_create_environment_id(state_dir: &Path) -> std::io::Result<String> {
    let path = state_dir.join("environment-id");
    let read = || -> std::io::Result<Option<String>> {
        match std::fs::read_to_string(&path) {
            Ok(text) if !text.trim().is_empty() => Ok(Some(text.trim().to_owned())),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    };
    if let Some(id) = read()? {
        return Ok(id);
    }
    std::fs::create_dir_all(state_dir)?;
    let temp = state_dir.join(format!(".environment-id-{}", uuid::Uuid::new_v4()));
    std::fs::write(&temp, format!("{}\n", uuid::Uuid::new_v4()))?;
    if std::fs::metadata(&path).is_ok_and(|m| m.len() == 0) {
        std::fs::remove_file(&path)?;
    }
    let linked = std::fs::hard_link(&temp, &path);
    let _ = std::fs::remove_file(&temp);
    match linked {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    read()?.ok_or_else(|| std::io::Error::other("environment-id is empty"))
}

/// `resolveServerEnvironmentLabel` minus the macOS/WSL branches: env override, the pretty host
/// name, the host name, the cwd's base name.
pub fn machine_label(cwd: &Path) -> String {
    if let Some(label) = std::env::var("T3CODE_ENVIRONMENT_LABEL")
        .ok()
        .map(|label| label.trim().to_owned())
        .filter(|label| !label.is_empty())
    {
        return label;
    }
    if let Some(pretty) = std::fs::read_to_string("/etc/machine-info")
        .ok()
        .and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("PRETTY_HOSTNAME=").map(unquote))
        })
        .filter(|name| !name.is_empty())
    {
        return pretty;
    }
    if let Some(host) = hostname() {
        return host;
    }
    cwd.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .map_or_else(|| "T3 environment".to_owned(), str::to_owned)
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    for quote in ['"', '\''] {
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner.replace("\\\"", "\"").replace("\\\\", "\\");
        }
    }
    value.to_owned()
}

pub fn hostname() -> Option<String> {
    ["/proc/sys/kernel/hostname", "/etc/hostname"]
        .iter()
        .find_map(|path| std::fs::read_to_string(path).ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|out| String::from_utf8(out.stdout).ok())
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
        })
}

fn platform() -> Value {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "linux" => "linux",
        "windows" => "windows",
        _ => "unknown",
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => "other",
    };
    let mut platform = Map::new();
    platform.insert("os".into(), json!(os));
    platform.insert("arch".into(), json!(arch));
    if let Some(machine) = machine_kind() {
        platform.insert("machine".into(), json!(machine));
    }
    Value::Object(platform)
}

/// Linux DMI chassis mapping from `ServerEnvironmentMachine.ts`.
fn machine_kind() -> Option<&'static str> {
    if let Ok(kind) = std::env::var("T3CODE_ENVIRONMENT_MACHINE_KIND") {
        return match kind.trim() {
            "desktop" => Some("desktop"),
            "laptop" => Some("laptop"),
            "server" => Some("server"),
            "cloud" => Some("cloud"),
            _ => None,
        };
    }
    if std::env::consts::OS != "linux" {
        return None;
    }
    let read = |name: &str| {
        std::fs::read_to_string(format!("/sys/class/dmi/id/{name}"))
            .map(|text| text.trim().to_ascii_lowercase())
            .unwrap_or_default()
    };
    let identity = format!("{} {}", read("sys_vendor"), read("product_name"));
    const VM_MARKERS: [&str; 9] = [
        "qemu",
        "kvm",
        "vmware",
        "virtualbox",
        "xen",
        "amazon ec2",
        "google compute",
        "microsoft corporation virtual",
        "cloud",
    ];
    if VM_MARKERS.iter().any(|marker| identity.contains(marker)) {
        return Some("cloud");
    }
    match read("chassis_type").parse::<u32>().ok()? {
        3..=7 | 13 | 15 | 16 | 35 => Some("desktop"),
        8..=10 | 14 | 31 | 32 => Some("laptop"),
        17..=24 | 28 => Some("server"),
        _ => None,
    }
}

/// Capabilities this server implements, in Node's order. Keep this list honest: each one changes
/// client behavior. Left out because the feature is missing: hostPressure off Linux, serverBrowser on
/// Windows, voice.
fn capabilities(mode: crate::config::Mode) -> Value {
    // Node sends them in the order of the wire schema.
    let names = [
        "repositoryIdentity",
        "connectionProbe",
        "accessTokenRenewal",
        "sessionKeyPairing",
        "attachmentUploads",
        "questionAttachments",
        "fileAttachments",
        "pullRequests",
        "pullRequestChecks",
        "issues",
        "sideChats",
        "vcsBranchStatus",
        "inlineMessageContext",
        "requiredWorktreeBootstrap",
        "threadSettlement",
        "threadAutoSettlement",
        "storageCleanup",
        "storageCleanupRun",
        "databaseStorage",
        "otlpEndpointCheck",
        "textGeneratorUpdates",
        "secretSourceCheck",
        "projectWorktreeCleanup",
        "settledWorktreeCleanup",
        "worktreesDirectory",
        "threadAutoSettlementScope",
        "threadRestartContinuation",
        "projectSettingsOverrides",
        "projectProviderInstanceOverrides",
        "threadSnooze",
        "threadForceStop",
        "hostPressure",
        "environmentThemes",
        "usageLimitSources",
        "providerWorkspaceSnapshotsOnDemand",
        "modelCatalogRefresh",
        "usagePriceOverrides",
        "usageModelAliases",
        "threadPinning",
        "threadPinReorder",
        "threadActiveReorder",
        "threadAutoSettleOptOut",
        "threadProjectFromScratch",
        "threadTitleRegeneration",
        "threadVisitedTracking",
        "threadPullRequestLinking",
        "serverResolvedCommandContext",
        "threadStop",
        "localServerStop",
        "previewTunnelSetting",
        "threadPullRequests",
        "threadPullRequestWatch",
        "pullRequestStackActions",
        "npmReleaseLookup",
        "agentActivityPublishing",
        "projectCloneTracking",
        "projectOrganization",
        "threadWorkspaceMoves",
        "ignoredFileListing",
        "ignoredFileSearch",
        "environmentIcon",
        "environmentName",
        "commandOutputStreaming",
        "serverBrowser",
        "peerLinks",
        "threadGroups",
        "mcpModeLimitHeader",
        "linkFence",
        "linkThreadStream",
        "linkClientPairing",
        "linkPairingForLink",
        "runScopedThreadWait",
        "threadImport",
        "mcpApprovalCodes",
        "peerLinkPairingCodes",
        "mcpHostedApproval",
        "triage",
        "oneTimeSchedules",
        "freshContext",
        "scheduledTaskThreadModes",
        "scheduledTaskGateScripts",
        "voiceTranscription",
        "cloudVoiceTranscription",
        "voicePcm16",
        "shellThreadFamilies",
        "shellOlderSettled",
        "htmlPreviewTheme",
        "linkedThreadRefreshes",
        "agentFeedback",
        "issueLinkedThreads",
        "issueTrackerAccounts",
        "wsAckWindow",
    ];
    let known = names.into_iter().filter_map(|name| {
        let value = match name {
            // A socket on a direct route is told its larger cap (`build_config`).
            "fileAttachments" => {
                json!({ "maxUploadBytes": crate::host::assets::upload::MAX_FILE_BYTES })
            }
            "wsAckWindow" => json!(crate::ws::MAX_ACK_WINDOW),
            // Clients seed Live Activities unless told that this server publishes none.
            "agentActivityPublishing" => json!(false),
            "hostPressure" if !cfg!(target_os = "linux") => return None,
            "voiceTranscription" => json!(crate::speech::can_transcribe()),
            // The browser cannot be started on Windows yet.
            "localServerStop" | "serverBrowser" if cfg!(windows) => return None,
            _ => json!(true),
        };
        Some((name.to_owned(), value))
    });
    let updates = crate::host::self_update::capabilities(mode);
    let updates = updates
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value));
    Value::Object(known.chain(updates).collect())
}

/// The descriptor under the name the settings give this environment, else as it is.
pub fn named(descriptor: &Value, settings: &Map<String, Value>) -> Value {
    let mut descriptor = descriptor.clone();
    let name = settings.get("environmentName").and_then(Value::as_str);
    if let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) {
        descriptor["label"] = json!(name);
    }
    descriptor
}

/// What the `t3 connect` command and the passing of days change while this server runs.
pub fn add_runtime_fields(descriptor: &mut Value, secrets: &crate::secrets::SecretStore) {
    descriptor["capabilities"]["agentActivityPublishing"] =
        json!(crate::cloud::config::publishing_active(secrets));
    if let (Some(always_on), Some(descriptor)) = (
        crate::cloud::always_on::read(secrets),
        descriptor.as_object_mut(),
    ) {
        let before = descriptor
            .keys()
            .position(|key| key == "capabilities")
            .unwrap_or(descriptor.len());
        descriptor.shift_insert(before, "alwaysOn".into(), json!(always_on));
    }
}

pub fn descriptor(environment_id: &str, label: &str, mode: crate::config::Mode) -> Value {
    json!({
        "environmentId": environment_id,
        "label": label,
        "platform": platform(),
        "serverVersion": crate::server_version(),
        "orchestrationProtocolVersion": t3_protocol::http::ORCHESTRATION_PROTOCOL_VERSION,
        "databaseMigration": MIGRATION_HEAD,
        "capabilities": capabilities(mode),
    })
}
