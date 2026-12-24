//! Which of Claude's permission modes its settings turn off, and what a thread that lost one shows
//! (`resolveClaudeModeAvailability`, `claudeAutoModeUnavailableNotice`).

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::claude_launch::LaunchArgs;
use crate::config::ServerConfig;
use crate::host::keybindings::parse_lenient_json;

/// Who turned Auto off, in the order Node names them.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub(crate) enum LimitReason {
    Managed,
    User,
    Project,
}

#[derive(Default, PartialEq, Eq, Debug)]
pub(crate) struct ModeAvailability {
    pub bypass_disabled: bool,
    pub auto_disabled_by: Option<LimitReason>,
}

fn read(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| parse_lenient_json(&text))
        .unwrap_or(Value::Null)
}

pub(crate) fn managed_settings() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.json")
    } else {
        PathBuf::from("/etc/claude-code/managed-settings.json")
    }
}

pub(crate) fn mode_availability(
    config_dir: &Path,
    cwd: &Path,
    launch_args: &LaunchArgs,
) -> ModeAvailability {
    let launch = launch_args.settings(cwd).ok().flatten();
    let sources = [
        (
            LimitReason::Managed,
            read(&config_dir.join("remote-settings.json")),
        ),
        (LimitReason::Managed, read(&managed_settings())),
        (LimitReason::User, read(&config_dir.join("settings.json"))),
        (LimitReason::User, launch.map_or(Value::Null, Value::Object)),
        (
            LimitReason::Project,
            read(&cwd.join(".claude/settings.json")),
        ),
        (
            LimitReason::Project,
            read(&cwd.join(".claude/settings.local.json")),
        ),
    ];
    ModeAvailability {
        bypass_disabled: sources.iter().any(|(_, settings)| {
            settings["permissions"]["disableBypassPermissionsMode"] == "disable"
        }),
        auto_disabled_by: sources
            .iter()
            .filter(|(_, settings)| {
                settings["disableAutoMode"] == "disable"
                    || settings["permissions"]["disableAutoMode"] == "disable"
            })
            .map(|(reason, _)| *reason)
            .min(),
    }
}

/// `runtimeModeLimits`: the modes an instance cannot run in a folder, read from Claude's settings
/// files without starting it; no other provider reports any.
pub(crate) fn mode_limits(config: &ServerConfig, instance_id: &str, cwd: &Path) -> Value {
    let settings = crate::server_config::read_settings(&config.settings_path());
    let configured = settings
        .get("providerInstances")
        .and_then(|instances| instances.get(instance_id));
    let driver = configured
        .and_then(|instance| instance["driver"].as_str())
        .unwrap_or(instance_id);
    if driver != "claudeAgent" {
        return json!([]);
    }
    let launch = super::claude::launch_base(&super::instance_entry(config, instance_id));
    let Some(home) = super::claude_fork::config_dir(&launch.env) else {
        return json!([]);
    };
    let reason = match mode_availability(&home, cwd, &launch.launch_args).auto_disabled_by {
        Some(LimitReason::Managed) => "managed-settings",
        Some(LimitReason::User) => "user-settings",
        Some(LimitReason::Project) => "project-settings",
        None => return json!([]),
    };
    json!([{"mode": "auto", "reason": reason}])
}

pub(crate) fn auto_unavailable_notice(reason: Option<LimitReason>) -> String {
    const SWITCH: &str = "Switch this thread to Supervised or Auto-accept edits";
    match reason {
        Some(LimitReason::Managed) => format!(
            "Asking about each action: your organization's Claude settings turn auto mode off. {SWITCH}."
        ),
        Some(LimitReason::User) => format!(
            "Asking about each action: your Claude settings turn auto mode off. {SWITCH}, or change the setting."
        ),
        Some(LimitReason::Project) => format!(
            "Asking about each action: this project's Claude settings turn auto mode off. {SWITCH}, or change the setting."
        ),
        None => format!(
            "Asking about each action: Claude's auto mode is unavailable here, and Claude did not say why. Some models have none. {SWITCH}, or try another model."
        ),
    }
}
