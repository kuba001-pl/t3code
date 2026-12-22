use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio::process::Command;

use crate::android::find_sdk;
use crate::ax::{AxNode, Rect, Snapshot, non_empty};
use crate::process::{self, command, failure, output_any, stdout};
use crate::{
    Action, ActionError, Button, Check, Device, DeviceBackend, Error, Frame, Input, Level,
    Platform, Readiness, Result, Settings, Swipe, Target, panel,
};

/// The version T3 Code pins (`apps/server/src/device/deviceToolVersions.json`).
pub const AGENT_DEVICE_VERSION: &str = "0.22.0";

const SHORT: Duration = Duration::from_secs(90);
const BOOT: Duration = Duration::from_secs(360);

/// callstack's `agent-device` CLI. On Android it adds a snapshot helper APK
/// (faster, richer trees than `uiautomator dump`), settle-and-diff and
/// selectors over raw adb; on macOS it is the way to drive Xcode's simulators.
/// It keeps its own daemon running between calls.
pub struct AgentDeviceBackend {
    /// argv prefix: `[agent-device]` or `[node, agent-device.mjs]`.
    launcher: Option<Vec<PathBuf>>,
    sdk: Option<PathBuf>,
}

impl AgentDeviceBackend {
    pub fn discover() -> Self {
        Self {
            launcher: find_launcher(),
            sdk: find_sdk(),
        }
    }

    fn command(&self) -> Result<Command> {
        let launcher = self.launcher.as_ref().ok_or_else(|| {
            Error::Unavailable(format!(
                "agent-device is not installed: npm install --prefix ~/.local/share/t3-devices/tools/agent-device/{AGENT_DEVICE_VERSION} agent-device@{AGENT_DEVICE_VERSION}"
            ))
        })?;
        let mut cmd = command(&launcher[0]);
        cmd.args(&launcher[1..]);
        // agent-device finds adb and the emulator on PATH.
        if let Some(sdk) = &self.sdk {
            let mut path = vec![sdk.join("platform-tools"), sdk.join("emulator")];
            path.extend(std::env::split_paths(
                &std::env::var_os("PATH").unwrap_or_default(),
            ));
            let path = std::env::join_paths(path).unwrap_or_else(|_| OsString::from(""));
            cmd.env("PATH", path)
                .env("ANDROID_HOME", sdk)
                .env("ANDROID_SDK_ROOT", sdk);
        }
        Ok(cmd)
    }

    /// Runs agent-device itself with `args`, bound to `device`, on this terminal: the bound
    /// launcher's way to give an agent agent-device's whole command set and output.
    pub async fn passthrough(&self, device: &str, args: &[String]) -> Result<i32> {
        let mut cmd = self.command()?;
        cmd.args(args)
            .args(select(flag_value(device)?))
            .args(["--session", &session(device)])
            .stdin(std::process::Stdio::inherit())
            .kill_on_drop(false);
        let status = cmd.status().await?;
        Ok(status.code().unwrap_or(1))
    }

    /// Runs one command, against `device` when given, and returns its `data`. `values` (app names,
    /// refs, typed text, paths) go after `--` so agent-device never reads one as a flag.
    async fn call(
        &self,
        args: &[&str],
        values: &[&str],
        device: Option<&str>,
        timeout: Duration,
    ) -> Result<Value> {
        let mut cmd = self.command()?;
        cmd.args(args);
        if let Some(id) = device {
            cmd.args(select(flag_value(id)?))
                .args(["--session", &session(id)]);
        }
        cmd.arg("--json");
        if !values.is_empty() {
            cmd.arg("--").args(values);
        }
        let out = output_any(&mut cmd, timeout).await?;
        let Ok(doc) = serde_json::from_str::<Value>(&stdout(&out)) else {
            return Err(failure("agent-device", &out));
        };
        if doc.get("success").and_then(Value::as_bool) == Some(true) {
            return Ok(doc.get("data").cloned().unwrap_or(Value::Null));
        }
        let error = doc.get("error").unwrap_or(&Value::Null);
        let field = |key| error.get(key).and_then(Value::as_str).unwrap_or_default();
        let detail = [field("message"), field("hint")]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        Err(Error::Command {
            program: "agent-device".into(),
            code: out.status.code(),
            detail: if detail.is_empty() {
                error.to_string()
            } else {
                detail
            },
        })
    }
}

#[async_trait]
impl DeviceBackend for AgentDeviceBackend {
    fn name(&self) -> &'static str {
        "agent-device"
    }

    async fn readiness(&self) -> Readiness {
        let Some(launcher) = &self.launcher else {
            let check = Check::new("agent-device", Level::Fail, "not installed").fix(format!(
                "npm install --prefix ~/.local/share/t3-devices/tools/agent-device/{AGENT_DEVICE_VERSION} agent-device@{AGENT_DEVICE_VERSION}"
            ));
            return Readiness::from_checks(self.name(), vec![check]);
        };
        let shown: Vec<_> = launcher.iter().map(|p| p.display().to_string()).collect();
        let mut checks = vec![Check::new("agent-device", Level::Ok, shown.join(" "))];
        checks.push(match self.list().await {
            Ok(devices) => Check::new("Devices", Level::Ok, format!("{} visible", devices.len())),
            Err(err) => Check::new("Devices", Level::Fail, err.to_string()),
        });
        Readiness::from_checks(self.name(), checks)
    }

    async fn list(&self) -> Result<Vec<Device>> {
        let data = self.call(&["devices"], &[], None, SHORT).await?;
        let devices = data
            .get("devices")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::parse("agent-device devices", "no devices"))?;
        Ok(devices.iter().filter_map(parse_device).collect())
    }

    async fn read_settings(&self, id: &str) -> Settings {
        if !is_udid(id) {
            return Settings::default();
        }
        let read = |option: &'static str| async move {
            let ran = panel::run(simctl(id, "ui", &[option.to_owned()]), None).await;
            panel::succeeded(option, ran).ok()
        };
        let (appearance, size, contrast) = tokio::join!(
            read("appearance"),
            read("content_size"),
            read("increase_contrast"),
        );
        panel::apple_settings(|option| match option {
            "appearance" => appearance.clone(),
            "content_size" => size.clone(),
            "increase_contrast" => contrast.clone(),
            _ => None,
        })
    }

    async fn perform(&self, id: &str, action: &Action) -> Result<(), ActionError> {
        // Android devices belong to the adb backend.
        action.require_support(Platform::Ios)?;
        let call = panel::simctl(action, false)?;
        let command = simctl(id, call.verb, &call.rest);
        let ran = panel::run(command, call.stdin.as_deref()).await;
        panel::succeeded(call.operation, ran).map(drop)
    }

    async fn boot(&self, id: &str) -> Result<Device> {
        let devices = self.list().await?;
        let matches = |d: &Device| d.id == id || d.name == id;
        if let Some(device) = devices.iter().find(|d| matches(d) && d.booted) {
            return Ok(device.clone());
        }
        // Before boot an AVD is known by name only; agent-device selects it with --device.
        let id = flag_value(id)?;
        let mut args = vec!["boot", "--headless", "--timeout", "300000"];
        if is_udid(id) {
            args.extend(["--platform", "ios", "--udid", id]);
        } else {
            args.extend(["--platform", "android", "--device", id]);
        }
        self.call(&args, &[], None, BOOT).await?;
        self.list()
            .await?
            .into_iter()
            .find(|d| matches(d) && d.booted)
            .ok_or_else(|| {
                Error::parse(
                    "agent-device devices",
                    format!("{id} is not booted after boot"),
                )
            })
    }

    async fn shutdown(&self, id: &str) -> Result<()> {
        self.call(&["close", "--shutdown"], &[], Some(id), BOOT)
            .await
            .map(drop)
    }

    async fn launch(&self, id: &str, app: &str) -> Result<()> {
        self.call(&["open", "--no-snapshot"], &[app], Some(id), SHORT)
            .await
            .map(drop)
    }

    async fn snapshot(&self, id: &str) -> Result<Snapshot> {
        parse_snapshot(&self.call(&["snapshot", "-i"], &[], Some(id), SHORT).await?)
    }

    async fn input(&self, id: &str, input: &Input) -> Result<()> {
        let point = |x: &f64, y: &f64| vec![x.round().to_string(), y.round().to_string()];
        let target = |t: &Target| match t {
            Target::Ref(r) => vec![r.clone()],
            Target::Point { x, y } => point(x, y),
        };
        // The command word, then its user-supplied values (passed after `--`).
        let (command, values): (Vec<&str>, Vec<String>) = match input {
            Input::Tap { target: t } => (vec!["press"], target(t)),
            Input::Type {
                text,
                into: Some(t),
            } => (vec!["fill"], [target(t), vec![text.clone()]].concat()),
            Input::Type { text, into: None } => (vec!["type"], vec![text.clone()]),
            // `scroll` names where the content goes; a swipe names where the finger goes.
            Input::Swipe { swipe } => match swipe {
                Swipe::Up => (vec!["scroll", "down"], vec![]),
                Swipe::Down => (vec!["scroll", "up"], vec![]),
                Swipe::Left => (vec!["scroll", "right"], vec![]),
                Swipe::Right => (vec!["scroll", "left"], vec![]),
                Swipe::Line { from, to, .. } => (
                    vec!["swipe"],
                    [point(&from.0, &from.1), point(&to.0, &to.1)].concat(),
                ),
            },
            Input::Press { button } => match button {
                Button::Home => (vec!["home"], vec![]),
                Button::Back => (vec!["back"], vec![]),
                Button::AppSwitcher => (vec!["app-switcher"], vec![]),
                Button::Lock => (vec!["hardware-button", "power"], vec![]),
                Button::VolumeUp => (vec!["hardware-button", "volume-up"], vec![]),
                Button::VolumeDown => (vec!["hardware-button", "volume-down"], vec![]),
                Button::Enter => (vec!["keyboard", "enter"], vec![]),
                Button::Backspace => {
                    return Err(Error::Invalid(
                        "agent-device has no backspace key; fill the field again instead".into(),
                    ));
                }
            },
        };
        let values: Vec<&str> = values.iter().map(String::as_str).collect();
        self.call(&command, &values, Some(id), SHORT)
            .await
            .map(drop)
    }

    /// The panel's names use underscores, agent-device's use dashes.
    async fn orient(&self, id: &str, orientation: &str) -> Result<()> {
        let orientation = orientation.replace('_', "-");
        self.call(&["orientation"], &[&orientation], Some(id), SHORT)
            .await
            .map(drop)
    }

    async fn screenshot(&self, id: &str) -> Result<Frame> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("screen.png");
        self.call(&["screenshot"], &[&path.to_string_lossy()], Some(id), SHORT)
            .await?;
        Frame::from_png(tokio::fs::read(&path).await?)
    }

    async fn record(&self, id: &str, out: &Path, secs: u32) -> Result<()> {
        let out = std::path::absolute(out)?;
        let out_str = out.to_string_lossy();
        self.call(
            &["record", "start", "--scope", "device"],
            &[&out_str],
            Some(id),
            SHORT,
        )
        .await?;
        tokio::time::sleep(Duration::from_secs(u64::from(secs.clamp(1, 300)))).await;
        self.call(&["record", "stop"], &[], Some(id), SHORT).await?;
        if out.exists() {
            Ok(())
        } else {
            Err(Error::parse(
                "agent-device record",
                format!("no video at {}", out.display()),
            ))
        }
    }
}

/// `$T3_AGENT_DEVICE_BIN`, `agent-device` on `PATH`, then the pinned install
/// T3 Code's layout uses (`<tools>/agent-device/<version>/node_modules/...`).
fn find_launcher() -> Option<Vec<PathBuf>> {
    let with_node = |entry: PathBuf| {
        let is_script = entry.extension().is_some_and(|e| e == "mjs" || e == "js");
        if is_script {
            Some(vec![process::which("node")?, entry])
        } else {
            Some(vec![entry])
        }
    };
    if let Some(bin) = std::env::var_os("T3_AGENT_DEVICE_BIN").filter(|v| !v.is_empty()) {
        return with_node(PathBuf::from(bin));
    }
    if let Some(bin) = process::which("agent-device") {
        return Some(vec![bin]);
    }
    let entry = process::data_home()?
        .join("t3-devices/tools/agent-device")
        .join(AGENT_DEVICE_VERSION)
        .join("node_modules/agent-device/bin/agent-device.mjs");
    entry.is_file().then(|| with_node(entry))?
}

/// Selection flags: simulator UDIDs are Apple, everything else an adb serial.
fn select(id: &str) -> [&str; 4] {
    if is_udid(id) {
        ["--platform", "ios", "--udid", id]
    } else {
        ["--platform", "android", "--serial", id]
    }
}

/// Xcode's own `simctl`, for what agent-device has no command for.
fn simctl(udid: &str, verb: &str, rest: &[String]) -> Command {
    let mut cmd = command("xcrun");
    cmd.args(["simctl", verb, udid]).args(rest);
    cmd
}

fn is_udid(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    groups.iter().map(|g| g.len()).eq([8, 4, 4, 4, 12])
        && groups
            .iter()
            .all(|g| g.chars().all(|c| c.is_ascii_hexdigit()))
}

/// One agent-device session per device, so refs from `snapshot` stay valid
/// for the next `t3-device tap` run.
fn session(id: &str) -> String {
    let safe: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    format!("t3-{safe}")
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    non_empty(v.get(key).and_then(Value::as_str))
}

fn parse_device(d: &Value) -> Option<Device> {
    let platform = match d.get("platform").and_then(Value::as_str)? {
        "android" => Platform::Android,
        "ios" | "apple" => Platform::Ios,
        _ => return None,
    };
    let id = str_field(d, "id")?;
    Some(Device {
        name: str_field(d, "name").unwrap_or_else(|| id.clone()),
        id,
        platform,
        model: str_field(d, "model"),
        os_version: str_field(d, "osVersion"),
        booted: d.get("booted").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// agent-device's flat `nodes` (each with `index`, `parentIndex`, `ref: "e3"`)
/// into a tree. Its refs pass straight back to `press` and `fill`.
fn parse_snapshot(data: &Value) -> Result<Snapshot> {
    let nodes = data
        .get("nodes")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::parse("agent-device snapshot", "no nodes"))?;
    let mut children: HashMap<Option<u64>, Vec<&Value>> = HashMap::new();
    for node in nodes {
        children
            .entry(node.get("parentIndex").and_then(Value::as_u64))
            .or_default()
            .push(node);
    }
    fn build(parent: Option<u64>, children: &HashMap<Option<u64>, Vec<&Value>>) -> Vec<AxNode> {
        let Some(nodes) = children.get(&parent) else {
            return Vec::new();
        };
        nodes
            .iter()
            .map(|n| {
                let flag = |key| n.get(key).and_then(Value::as_bool);
                let mut flags = Vec::new();
                for key in ["selected", "focused", "checked", "editable", "password"] {
                    if flag(key) == Some(true) {
                        flags.push(key.to_owned());
                    }
                }
                if flag("enabled") == Some(false) {
                    flags.push("disabled".to_owned());
                }
                let rect = n.get("rect").unwrap_or(&Value::Null);
                let num = |key| rect.get(key).and_then(Value::as_f64);
                let frame = rect.is_object().then(|| Rect {
                    x: num("x").unwrap_or_default(),
                    y: num("y").unwrap_or_default(),
                    width: num("width").unwrap_or_default(),
                    height: num("height").unwrap_or_default(),
                });
                let reference = str_field(n, "ref").unwrap_or_default();
                AxNode {
                    reference: format!("@{}", reference.trim_start_matches('@')),
                    role: str_field(n, "kind")
                        .or_else(|| str_field(n, "type"))
                        .unwrap_or_else(|| "element".into()),
                    label: str_field(n, "label"),
                    value: str_field(n, "value"),
                    id: str_field(n, "identifier"),
                    frame,
                    flags,
                    children: build(n.get("index").and_then(Value::as_u64), children),
                }
            })
            .collect()
    }
    Ok(Snapshot {
        app: str_field(data, "appBundleId").or_else(|| str_field(data, "appName")),
        nodes: build(None, &children),
    })
}

/// A device id travels as a flag value; one starting with `-` would be read as a flag.
fn flag_value(id: &str) -> Result<&str> {
    if id.starts_with('-') {
        return Err(Error::Invalid(format!("invalid device id {id:?}")));
    }
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_ids_are_never_flags() {
        assert!(flag_value("emulator-5554").is_ok());
        assert!(flag_value("--session").is_err());
    }

    #[test]
    fn tells_udids_from_serials() {
        assert!(is_udid("A1B2C3D4-0000-4E5F-8A9B-0123456789AB"));
        assert!(!is_udid("emulator-5554"));
        assert!(!is_udid("t3-pixel"));
        assert_eq!(select("emulator-5554")[1], "android");
        assert_eq!(session("emulator-5554"), "t3-emulator-5554");
    }

    #[test]
    fn builds_tree_from_flat_nodes() {
        let data = serde_json::json!({
            "appBundleId": "com.android.settings",
            "nodes": [
                {"index": 0, "ref": "e1", "kind": "scroll-area", "depth": 0,
                 "identifier": "com.android.settings:id/main", "rect": {"x": 0, "y": 0, "width": 1080, "height": 2000}},
                {"index": 1, "ref": "e2", "parentIndex": 0, "kind": "group", "label": "Network & internet",
                 "enabled": false, "rect": {"x": 0, "y": 100, "width": 1080, "height": 200}},
                {"index": 2, "ref": "e3", "kind": "text", "label": "1:18"}
            ]
        });
        let snapshot = parse_snapshot(&data).unwrap();
        assert_eq!(
            snapshot.to_text(),
            "App: com.android.settings\n\
             @e1 [scroll-area] id=com.android.settings:id/main (540,1000)\n  \
             @e2 [group] \"Network & internet\" [disabled] (540,200)\n\
             @e3 [text] \"1:18\"\n"
        );
    }
}
