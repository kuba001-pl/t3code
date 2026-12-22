//! Which of Claude's permission modes its settings turn off, and what a thread that lost one shows
//! (`resolveClaudeModeAvailability`, `claudeAutoModeUnavailableNotice`).

use std::path::{Path, PathBuf};

use serde_json::Value;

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

/// The `--settings` launch argument: inline JSON or a file.
fn launch_settings(launch_args: &[String], cwd: &Path) -> Value {
    let value = launch_args.iter().enumerate().find_map(|(at, arg)| {
        arg.strip_prefix("--settings=").or_else(|| {
            (arg == "--settings")
                .then(|| launch_args.get(at + 1))?
                .map(String::as_str)
        })
    });
    match value.map(str::trim) {
        Some(inline) if inline.starts_with('{') => {
            parse_lenient_json(inline).unwrap_or(Value::Null)
        }
        Some(path) if !path.is_empty() => read(&cwd.join(super::codex::expand_home(path))),
        _ => Value::Null,
    }
}

pub(crate) fn mode_availability(
    config_dir: &Path,
    cwd: &Path,
    launch_args: &[String],
) -> ModeAvailability {
    let managed = if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/ClaudeCode/managed-settings.json")
    } else {
        PathBuf::from("/etc/claude-code/managed-settings.json")
    };
    let sources = [
        (
            LimitReason::Managed,
            read(&config_dir.join("remote-settings.json")),
        ),
        (LimitReason::Managed, read(&managed)),
        (LimitReason::User, read(&config_dir.join("settings.json"))),
        (LimitReason::User, launch_settings(launch_args, cwd)),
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
