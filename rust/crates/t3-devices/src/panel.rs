//! The Device panel's actions and the settings its rail shows, as commands for `adb` and `simctl`
//! (`apps/server/src/device/DeviceActions.ts`).

use std::process::Stdio;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use crate::Platform;

const TIMEOUT: Duration = Duration::from_secs(20);
/// What serve-sim's helper would do, which only Xcode's simulators have.
const HELPER_MISSING: &str = "helper_missing";
const UNSUPPORTED: &str = "unsupported";

/// `DeviceActionInput` in `packages/contracts/src/device.ts`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Action {
    SetAppearance {
        value: String,
    },
    SetTextSize {
        value: String,
    },
    SetToggle {
        setting: String,
        value: bool,
    },
    SetLiquidGlass {
        value: String,
    },
    SetColorFilter {
        value: String,
    },
    SetOrientation {
        value: String,
    },
    SetLocation {
        latitude: f64,
        longitude: f64,
    },
    ClearLocation,
    SetPermission {
        app_id: String,
        permission: String,
        decision: String,
    },
    OpenUrl {
        url: String,
    },
    LaunchApp {
        app_id: String,
    },
    TerminateApp {
        app_id: String,
    },
    Shake,
    SendPush {
        app_id: String,
        payload: Value,
    },
}

/// How a command ended; 124 stands for a timeout and 127 for one that could not start.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Ran {
    pub stdout: String,
    pub stderr: String,
    pub code: i32,
}

impl From<std::process::Output> for Ran {
    fn from(output: std::process::Output) -> Self {
        Self {
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            code: output.status.code().unwrap_or(127),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum ActionError {
    Unavailable {
        operation: &'static str,
        reason: &'static str,
    },
    Failed {
        operation: &'static str,
        ran: Ran,
    },
}

/// What a device reports of the settings the panel shows (`DeviceSettings` in
/// `packages/contracts/src/device.ts`); `None` where it cannot be read.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// `light` or `dark`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub appearance: Option<&'static str>,
    /// `small`, `default`, `large` or `extra-large`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text_size: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_motion: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub increase_contrast: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_transparency: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network_enabled: Option<bool>,
    /// The app in front (Android).
    #[serde(skip)]
    pub foreground_app: Option<String>,
}

fn unsupported(operation: &'static str) -> ActionError {
    ActionError::Unavailable {
        operation,
        reason: UNSUPPORTED,
    }
}

impl Action {
    /// `supportsAction`.
    pub(crate) fn require_support(&self, platform: Platform) -> Result<(), ActionError> {
        let ios = platform == Platform::Ios;
        let (operation, supported) = match self {
            Self::SetToggle { setting, .. } => (
                "setToggle",
                match setting.as_str() {
                    "reduceMotion" => true,
                    "networkEnabled" => !ios,
                    _ => ios,
                },
            ),
            Self::SetLiquidGlass { .. } => ("setLiquidGlass", ios),
            Self::SetColorFilter { .. } => ("setColorFilter", ios),
            Self::SendPush { .. } => ("sendPush", ios),
            Self::SetOrientation { .. } => ("setOrientation", !ios),
            Self::Shake => ("shake", false),
            _ => return Ok(()),
        };
        if supported {
            Ok(())
        } else {
            Err(unsupported(operation))
        }
    }
}

pub(crate) async fn run(mut command: Command, stdin: Option<&str>) -> Ran {
    let failed = |code: i32, stderr: String| Ran {
        stdout: String::new(),
        stderr,
        code,
    };
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let ran = async {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let (Some(mut pipe), Some(text)) = (child.stdin.take(), stdin) {
            // A command that ends without reading says why itself.
            drop(pipe.write_all(text.as_bytes()).await);
        }
        child.wait_with_output().await
    };
    match tokio::time::timeout(TIMEOUT, ran).await {
        Ok(Ok(output)) => output.into(),
        Ok(Err(error)) => failed(127, error.to_string()),
        Err(_) => failed(124, String::new()),
    }
}

pub(crate) fn succeeded(operation: &'static str, ran: Ran) -> Result<String, ActionError> {
    if ran.code == 0 {
        Ok(ran.stdout)
    } else {
        Err(ActionError::Failed { operation, ran })
    }
}

/// adb joins its arguments unescaped before the device's shell parses them.
pub(crate) fn android_word(word: &str) -> String {
    let is_plain = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !word.is_empty() && word.chars().all(is_plain) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// The Android permissions behind one the panel offers.
pub(crate) fn android_permissions(permission: &str) -> Option<&'static [&'static str]> {
    Some(match permission {
        "camera" => &["android.permission.CAMERA"],
        "microphone" => &["android.permission.RECORD_AUDIO"],
        "photos" => &[
            "android.permission.READ_MEDIA_IMAGES",
            "android.permission.READ_EXTERNAL_STORAGE",
        ],
        "contacts" => &[
            "android.permission.READ_CONTACTS",
            "android.permission.WRITE_CONTACTS",
        ],
        "calendar" => &[
            "android.permission.READ_CALENDAR",
            "android.permission.WRITE_CALENDAR",
        ],
        "location" => &[
            "android.permission.ACCESS_FINE_LOCATION",
            "android.permission.ACCESS_COARSE_LOCATION",
        ],
        "notifications" => &["android.permission.POST_NOTIFICATIONS"],
        "motion" => &["android.permission.ACTIVITY_RECOGNITION"],
        _ => return None,
    })
}

/// `textSizeFromAndroid` in `apps/server/src/device/DeviceActions.ts`.
fn text_size_from_android(scale: f64) -> &'static str {
    if scale <= 0.9 {
        "small"
    } else if scale >= 1.25 {
        "extra-large"
    } else if scale >= 1.1 {
        "large"
    } else {
        "default"
    }
}

/// `textSizeFromIos` in `apps/server/src/device/DeviceActions.ts`.
fn text_size_from_ios(category: &str) -> &'static str {
    match category {
        "small" | "extra-small" | "medium" => "small",
        "large" => "default",
        "extra-extra-large" => "large",
        c if c.starts_with("accessibility") => "extra-large",
        c if c.contains("extra") => "large",
        _ => "default",
    }
}

/// What Android's commands print of its settings; `None` for one that failed.
pub(crate) struct AndroidReadings {
    pub night: Option<String>,
    pub font_scale: Option<String>,
    pub animator_scale: Option<String>,
    pub wifi: Option<String>,
    pub window: Option<String>,
}

/// `Number(text)`, which reads blank text as zero.
fn number(text: &str) -> f64 {
    let text = text.trim();
    if text.is_empty() {
        return 0.0;
    }
    text.parse().unwrap_or(f64::NAN)
}

impl AndroidReadings {
    /// `readAndroid`.
    pub fn settings(&self) -> Settings {
        let read = |value: &'_ Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| *value != "null")
                .map(str::to_owned)
        };
        let night = self.night.as_deref().unwrap_or_default();
        Settings {
            appearance: if night.contains("yes") {
                Some("dark")
            } else if night.contains("no") {
                Some("light")
            } else {
                None
            },
            text_size: read(&self.font_scale)
                .filter(|scale| !scale.is_empty())
                .map(|scale| number(&scale))
                .filter(|scale| scale.is_finite())
                .map(text_size_from_android),
            reduce_motion: read(&self.animator_scale).map(|scale| number(&scale) == 0.0),
            network_enabled: match read(&self.wifi).as_deref() {
                Some("1") => Some(true),
                Some("0") => Some(false),
                _ => None,
            },
            foreground_app: self.window.as_deref().and_then(focused_app),
            ..Settings::default()
        }
    }
}

/// The package of the focused window in `dumpsys window`:
/// `mCurrentFocus=Window{8a1 u0 com.example/com.example.Main}`.
fn focused_app(dump: &str) -> Option<String> {
    dump.lines().find_map(|line| {
        let (_, window) = ["mCurrentFocus=", "mFocusedApp="]
            .iter()
            .find_map(|name| line.split_once(name))?;
        let mut words = window.split_once('{')?.1.split(' ');
        let user = words.nth(1)?.strip_prefix('u')?;
        let (app, _) = words.next()?.split_once('/')?;
        let is_user = !user.is_empty() && user.bytes().all(|byte| byte.is_ascii_digit());
        (is_user && !app.is_empty()).then(|| app.to_owned())
    })
}

/// A `simctl` call: `simctl <verb> <device> <rest>`.
#[derive(Debug, PartialEq)]
pub(crate) struct Simctl {
    pub operation: &'static str,
    pub verb: &'static str,
    pub rest: Vec<String>,
    pub stdin: Option<String>,
}

fn ios_text_size(size: &str) -> &'static str {
    match size {
        "small" => "small",
        "large" => "extra-extra-large",
        "extra-large" => "accessibility-large",
        _ => "large",
    }
}

/// `runIos`. `sets_motion` is for x86sim, whose `ui` also takes the options Xcode's lacks.
pub(crate) fn simctl(action: &Action, sets_motion: bool) -> Result<Simctl, ActionError> {
    let missing = |operation| ActionError::Unavailable {
        operation,
        reason: HELPER_MISSING,
    };
    let call = |operation, verb, rest: &[&str]| {
        Ok(Simctl {
            operation,
            verb,
            rest: rest.iter().map(|word| (*word).to_owned()).collect(),
            stdin: None,
        })
    };
    match action {
        Action::SetAppearance { value } => call("appearance", "ui", &["appearance", value]),
        Action::SetTextSize { value } => {
            call("text size", "ui", &["content_size", ios_text_size(value)])
        }
        Action::SetToggle { setting, value } => {
            let state = if *value { "enabled" } else { "disabled" };
            match setting.as_str() {
                "increaseContrast" => {
                    call("increase contrast", "ui", &["increase_contrast", state])
                }
                "reduceMotion" if sets_motion => {
                    call("accessibility", "ui", &["reduce_motion", state])
                }
                "reduceTransparency" if sets_motion => {
                    call("accessibility", "ui", &["reduce_transparency", state])
                }
                _ => Err(missing("accessibility")),
            }
        }
        Action::SetLiquidGlass { .. } | Action::SetColorFilter { .. } => {
            Err(missing("accessibility"))
        }
        Action::SetLocation {
            latitude,
            longitude,
        } => call(
            "location",
            "location",
            &["set", &format!("{latitude},{longitude}")],
        ),
        Action::ClearLocation => call("location", "location", &["clear"]),
        // simctl has no notification permission; serve-sim writes it.
        Action::SetPermission { permission, .. } if permission == "notifications" => {
            Err(missing("permission"))
        }
        Action::SetPermission {
            app_id,
            permission,
            decision,
        } => call("permission", "privacy", &[decision, permission, app_id]),
        Action::OpenUrl { url } => call("open url", "openurl", &[url]),
        Action::LaunchApp { app_id } => call("launch", "launch", &[app_id]),
        Action::TerminateApp { app_id } => call("terminate", "terminate", &[app_id]),
        Action::SendPush { app_id, payload } => {
            let payload = match payload {
                Value::String(alert) => json!({"aps": {"alert": alert}}),
                payload => payload.clone(),
            };
            Ok(Simctl {
                operation: "push",
                verb: "push",
                rest: vec![app_id.clone(), "-".into()],
                stdin: Some(payload.to_string()),
            })
        }
        Action::Shake => Err(unsupported("shake")),
        Action::SetOrientation { .. } => Err(unsupported("setOrientation")),
    }
}

/// `readIos`, from what `simctl ui <option>` prints.
pub(crate) fn apple_settings(read: impl Fn(&str) -> Option<String>) -> Settings {
    let value = |option| {
        read(option)
            .map(|value| value.trim().to_lowercase())
            .filter(|value| !value.is_empty())
    };
    let enabled = |option| value(option).map(|value| value == "enabled");
    Settings {
        appearance: match value("appearance").as_deref() {
            Some("light") => Some("light"),
            Some("dark") => Some("dark"),
            _ => None,
        },
        text_size: value("content_size").map(|size| text_size_from_ios(&size)),
        increase_contrast: enabled("increase_contrast"),
        reduce_motion: enabled("reduce_motion"),
        reduce_transparency: enabled("reduce_transparency"),
        ..Settings::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_android_settings() {
        let read = |text: &str| Some(text.to_owned());
        let settings = AndroidReadings {
            night: read("Night mode: yes\n"),
            font_scale: read("1.15\n"),
            animator_scale: read("0.0\n"),
            wifi: read("1\n"),
            window: read(
                "  mCurrentFocus=null\n  mFocusedApp=ActivityRecord{8a1 u0 com.example/.Main t12}\n",
            ),
        }
        .settings();
        assert_eq!(
            settings,
            Settings {
                appearance: Some("dark"),
                text_size: Some("large"),
                reduce_motion: Some(true),
                network_enabled: Some(true),
                foreground_app: Some("com.example".into()),
                ..Settings::default()
            }
        );
        let unset = AndroidReadings {
            night: read("Night mode: no\n"),
            font_scale: read("null\n"),
            animator_scale: read("null\n"),
            wifi: None,
            window: read("mCurrentFocus=Window{8a1 u0 StatusBar}\n"),
        }
        .settings();
        assert_eq!(
            unset,
            Settings {
                appearance: Some("light"),
                ..Settings::default()
            }
        );
    }

    #[test]
    fn quotes_what_the_device_shell_would_split() {
        assert_eq!(android_word("https://a.b/c?d=1"), "'https://a.b/c?d=1'");
        assert_eq!(android_word("com.example"), "com.example");
        assert_eq!(android_word("it's; reboot"), r"'it'\''s; reboot'");
    }

    #[test]
    fn asks_simctl_like_the_ts_server() {
        let push = Action::SendPush {
            app_id: "com.example".into(),
            payload: json!("Hi"),
        };
        assert_eq!(
            simctl(&push, false).unwrap(),
            Simctl {
                operation: "push",
                verb: "push",
                rest: vec!["com.example".into(), "-".into()],
                stdin: Some(r#"{"aps":{"alert":"Hi"}}"#.into()),
            }
        );
        let motion = Action::SetToggle {
            setting: "reduceMotion".into(),
            value: true,
        };
        assert!(simctl(&motion, false).is_err());
        assert_eq!(
            simctl(&motion, true).unwrap().rest,
            ["reduce_motion", "enabled"]
        );
    }
}
