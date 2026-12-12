//! The agent device toolkit (`apps/server/src/mcp/toolkits/device`): `device_list`, `device_open`,
//! `device_screenshot`, `device_close`. Names, descriptions and input schemas are the TS
//! server's, as `advertisedJsonSchema` prints them. `device_open` binds a `t3-device` launcher to
//! the opened device instead of an agent-device one.

use std::path::{Path, PathBuf};

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use t3_devices::Platform;

use super::{DeviceSummary, HOST_ID, HOST_LABEL};
use crate::SharedState;
use crate::mcp::{Caller, ToolDef, ToolOutput, ToolResult, Toolkit};

pub const TOOLKIT: Toolkit = Toolkit { tools, call };

fn tools() -> Vec<ToolDef> {
    let string = || json!({"type": "string"});
    vec![
        ToolDef {
            name: "device_list",
            title: "List devices",
            description: "List iOS Simulators and Android Emulators on every device host, what each host can run, and what is open in this thread's Device panel. Call before `device_open` when you do not know a device id.",
            input_schema: json!({"type": "object", "properties": {
                "hostId": {"type": "string", "description": "Limit to one device host. Defaults to all hosts."},
            }}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        ToolDef {
            name: "device_open",
            title: "Open device",
            description: "Open a simulator or emulator for this thread. Pass `deviceId` and `hostId` from `device_list`. Boots it if needed and shows it in the user's Device panel. Returns the `agent-device` CLI call pinned to that device. Drive the device with that CLI.",
            input_schema: json!({"type": "object", "properties": {
                "deviceId": string(),
                "platform": {"type": "string", "enum": ["ios", "android"], "description": "Needed with no `deviceId` when both platforms exist."},
                "hostId": string(),
            }}),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: true,
        },
        ToolDef {
            name: "device_screenshot",
            title: "Screenshot device",
            description: "Get a PNG of an open device's screen. For taps and text, use the `agent-device` CLI.",
            input_schema: json!({"type": "object", "properties": {
                "deviceId": string(),
                "hostId": string(),
            }}),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: true,
        },
        ToolDef {
            name: "device_close",
            title: "Close device",
            description: "Remove a device from this thread's Device panel. `shutdown=true` also turns it off.",
            input_schema: json!({"type": "object", "properties": {
                "deviceId": string(),
                "hostId": string(),
                "shutdown": {"type": "boolean", "description": "Also turn it off. Default false."},
            }}),
            read_only: false,
            destructive: true,
            idempotent: true,
            open_world: true,
        },
    ]
}

fn call<'a>(
    state: &'a SharedState,
    caller: &'a Caller,
    name: &'a str,
    args: Value,
) -> BoxFuture<'a, Option<ToolResult>> {
    async move {
        Some(match name {
            "device_list" => list(state, caller, &args).await,
            "device_open" => open(state, caller, &args).await,
            "device_screenshot" => screenshot(state, caller, &args).await,
            "device_close" => close(state, caller, &args).await,
            _ => return None,
        })
    }
    .boxed()
}

fn unavailable(reason: impl Into<String>) -> Value {
    json!({"_tag": "DeviceToolUnavailableError", "reason": reason.into()})
}

fn arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// `resolveHostId`: the host's id or its label; this server has only the local host.
fn resolve_host(args: &Value) -> Result<(), Value> {
    match arg(args, "hostId") {
        None => Ok(()),
        Some(host) if host == HOST_ID || host.eq_ignore_ascii_case(HOST_LABEL) => Ok(()),
        Some(host) => {
            let selector: String = host.chars().take(128).collect();
            Err(unavailable(format!(
                "No device host {selector}. Known hosts: {HOST_LABEL} ({HOST_ID})."
            )))
        }
    }
}

async fn list(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    resolve_host(args)?;
    let devices = &state.devices;
    devices.ensure_listed().await;
    let snapshot = devices.state_json();
    let open: Vec<Value> = devices
        .sessions()
        .into_iter()
        .filter(|s| s.thread_id == caller.thread_id)
        .map(|s| json!({"hostId": s.host_id, "deviceId": s.device_id}))
        .collect();
    Ok(ToolOutput::Json(json!({
        "hostStatuses": snapshot["hostStatuses"],
        "hosts": snapshot["hosts"],
        "devices": snapshot["devices"],
        "open": open,
    })))
}

/// `pickDevice`: the named device, else the booted (or first) one of the platform asked for.
async fn pick(state: &SharedState, args: &Value) -> Result<DeviceSummary, Value> {
    let devices = &state.devices;
    if let Some(device_id) = arg(args, "deviceId") {
        return devices
            .locate(device_id)
            .await
            .map(|(d, _)| d)
            .map_err(|_| {
                unavailable(format!(
                    "No device {device_id} on any host. Call device_list for current ids."
                ))
            });
    }
    let platform = match arg(args, "platform") {
        Some("ios") => Some(Platform::Ios),
        Some("android") => Some(Platform::Android),
        _ => None,
    };
    let candidates: Vec<DeviceSummary> = devices
        .devices()
        .into_iter()
        .filter(|d| platform.is_none_or(|p| d.platform == p))
        .collect();
    if candidates.is_empty() {
        return Err(unavailable(match platform {
            None => "No simulators or emulators were found. Call device_list to see why.".into(),
            Some(p) => format!(
                "No {} devices were found on host {HOST_ID}. Call device_list to see why.",
                if p == Platform::Ios { "ios" } else { "android" }
            ),
        }));
    }
    if platform.is_none()
        && candidates.iter().any(|d| d.platform == Platform::Ios)
        && candidates.iter().any(|d| d.platform == Platform::Android)
    {
        return Err(unavailable(
            "Both iOS and Android devices are available; pass platform or deviceId.",
        ));
    }
    Ok(candidates
        .iter()
        .find(|d| d.booted)
        .unwrap_or(&candidates[0])
        .clone())
}

async fn open(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    resolve_host(args)?;
    let devices = &state.devices;
    devices.ensure_listed().await;
    let target = pick(state, args).await?;
    let session = devices
        .open(&caller.thread_id, &target.id, true)
        .await
        .map_err(|e| e.wire())?;
    let (device, _) = devices
        .locate(&session.device_id)
        .await
        .map_err(|e| e.wire())?;
    let name = session_name(&caller.thread_id, &device.id);
    let command = bind_launcher(&devices.targets_dir.join(&name), &device).map_err(unavailable)?;
    let quick_start = quick_start(
        &device,
        &command,
        devices.input_unavailable(device.platform),
    );
    Ok(ToolOutput::Json(json!({
        "device": device,
        "agentDevice": {"command": command, "targetArgs": [], "session": name},
        "quickStart": quick_start,
    })))
}

async fn screenshot(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    resolve_host(args)?;
    let devices = &state.devices;
    let sessions: Vec<_> = devices
        .sessions()
        .into_iter()
        .filter(|s| s.thread_id == caller.thread_id)
        .collect();
    let target = match arg(args, "deviceId") {
        None => sessions.last(),
        Some(id) => sessions
            .iter()
            .find(|s| s.device_id == id || s.opened_as.as_deref() == Some(id)),
    };
    let Some(target) = target else {
        return Err(unavailable(match arg(args, "deviceId") {
            None => "No device is open in this thread. Call device_open first.".into(),
            Some(id) => format!("Device {id} is not open in this thread. Call device_open first."),
        }));
    };
    let (device, _) = devices
        .locate(&target.device_id)
        .await
        .map_err(|e| e.wire())?;
    let frame = devices.screenshot(&device.id).await.map_err(|e| e.wire())?;
    Ok(ToolOutput::Image {
        metadata: json!({
            "device": device,
            "screenshot": {"mimeType": "image/png", "width": frame.width, "height": frame.height},
        }),
        png: frame.png,
    })
}

async fn close(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    resolve_host(args)?;
    let shutdown = args.get("shutdown") == Some(&json!(true));
    let device = arg(args, "deviceId").map(|id| {
        state
            .devices
            .sessions()
            .into_iter()
            .find(|s| {
                s.thread_id == caller.thread_id
                    && (s.device_id == id || s.opened_as.as_deref() == Some(id))
            })
            .map_or_else(|| id.to_owned(), |s| s.device_id)
    });
    state
        .devices
        .close(&caller.thread_id, device.as_deref(), shutdown)
        .await
        .map_err(|e| e.wire())?;
    Ok(ToolOutput::Json(json!({})))
}

/// `t3-<sha256(thread, host, device)[:24]>`, as `AgentDeviceTarget.ts` names sessions.
pub fn session_name(thread_id: &str, device_id: &str) -> String {
    let digest = Sha256::digest(format!("{thread_id}\0{HOST_ID}\0{device_id}"));
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    format!("t3-{}", &hex[..24])
}

/// `T3_DEVICE_BIN`, the `t3-device` next to this server's binary, then `PATH`.
fn device_binary() -> Option<PathBuf> {
    let executable = |path: &Path| path.is_file().then(|| path.to_owned());
    if let Some(bin) = std::env::var_os("T3_DEVICE_BIN").filter(|v| !v.is_empty()) {
        return executable(Path::new(&bin));
    }
    let sibling = std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("t3-device")));
    sibling.as_deref().and_then(executable).or_else(|| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .find_map(|dir| executable(&dir.join("t3-device")))
    })
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

/// Writes `<dir>/t3-device`, a script that runs `t3-device` bound to this device's backend and id.
fn bind_launcher(dir: &Path, device: &DeviceSummary) -> Result<String, String> {
    let binary = device_binary().ok_or(
        "t3-device is not installed next to the T3 server. Build it (cargo build -p t3-devices) or set T3_DEVICE_BIN.",
    )?;
    let script = format!(
        "#!/bin/sh\n# Bound by T3 Code's device_open; removed when the device closes.\nexport T3_DEVICE_BACKEND={}\nexport T3_DEVICE={}\nexec {} \"$@\"\n",
        sh_quote(device.backend),
        sh_quote(&device.id),
        sh_quote(&binary.to_string_lossy()),
    );
    let path = dir.join("t3-device");
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let temp = dir.join(".t3-device.tmp");
        std::fs::write(&temp, script)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o700))?;
        }
        std::fs::rename(&temp, &path)
    };
    write().map_err(|e| format!("Could not write the device command: {e}"))?;
    Ok(path.to_string_lossy().into_owned())
}

/// The TS quickStart (`agentDeviceQuickStart`), for `t3-device`'s verbs.
fn quick_start(device: &DeviceSummary, command: &str, input_unavailable: Option<String>) -> String {
    let plain = command
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_./:-".contains(c));
    let run = if plain {
        command.to_owned()
    } else {
        sh_quote(command)
    };
    let screenshot_note = if device.platform == Platform::Ios {
        "saves device pixels, "
    } else {
        ""
    };
    let platform_note = match (device.backend, input_unavailable) {
        ("x86sim", Some(reason)) => format!(
            "This is an x86sim Apple simulator on Linux. Screenshots, snapshots and recordings work; launch, tap, type and swipe do not until Apple's simulator parts are set up: {reason}"
        ),
        ("x86sim", None) => "This is an x86sim Apple simulator on Linux; there is no Xcode, so use this command instead of simctl.".into(),
        _ if device.platform == Platform::Android => {
            "Snapshots read the screen with uiautomator, which cannot run while another tool (such as agent-device) holds the device.".into()
        }
        _ => String::new(),
    };
    [
        format!(
            "The user is watching {} ({}) in the Device panel.",
            device.name, device.version
        ),
        format!(
            "Drive it with {run}. It is bound to this device, so it needs no --backend or --device flags. Use this exact path; login shells may reset PATH."
        ),
        "Every app launch, tap, text entry, screenshot and recording on this device goes through it. Use device_screenshot just to look.".into(),
        format!("  {run} launch <bundle-or-package-id>  # opens the app"),
        format!("  {run} snapshot  # accessibility tree with @eN refs"),
        format!("  {run} tap \"@e3\"  # or tap <x> <y> in device pixels"),
        format!("  {run} type \"text\" --into \"@e5\""),
        format!("  {run} swipe up  # or swipe <x1> <y1> <x2> <y2>"),
        format!("  {run} press home  # back, app-switcher, lock, enter, backspace"),
        format!(
            "  {run} screenshot /tmp/shot.png  # {screenshot_note}or call device_screenshot to look"
        ),
        format!("  {run} record /tmp/run.mp4 --secs 5"),
        format!("Prefer snapshot refs over coordinates. Run {run} help <command> for flags."),
        "Do not use simctl, idb, adb or ssh for those actions. They stay fine for builds, installs, code sync, Metro, port forwards, logs, test runners and what this command cannot do; come back to it for every UI action and screenshot so the user can watch.".into(),
        "Each device_open returns its own command; opening another device does not retarget this one.".into(),
        "The command is removed when the device closes. If it is missing, call device_open again.".into(),
        platform_note,
    ]
    .into_iter()
    .filter(|line| !line.is_empty())
    .collect::<Vec<_>>()
    .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_names_are_stable_and_short() {
        let name = session_name("thread-1", "emulator-5554");
        assert_eq!(name, session_name("thread-1", "emulator-5554"));
        assert_ne!(name, session_name("thread-2", "emulator-5554"));
        assert_eq!(name.len(), 3 + 24);
    }

    #[test]
    fn quotes_launcher_values_for_sh() {
        assert_eq!(sh_quote("emulator-5554"), "'emulator-5554'");
        assert_eq!(sh_quote("it's"), "'it'\"'\"'s'");
    }
}
