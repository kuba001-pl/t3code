//! The agent device toolkit (`apps/server/src/mcp/toolkits/device`): `device_list`, `device_open`,
//! `device_screenshot`, `device_close`. Names, descriptions, input schemas and the quickStart are
//! the TS server's, byte for byte (they are evaluated model-facing text). `device_open` binds a
//! `t3-device` launcher, which takes agent-device's commands, to the opened device.
//!
//! Like the TS tools (`hiddenFromOutsideClients`, `requireThreadMcpCapability("device")`), only
//! a launched agent's thread credential sees them, and only one carrying `device` may use them;
//! what it opens belongs to its thread.

use std::path::{Path, PathBuf};

use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use t3_devices::Platform;

use super::{DeviceSummary, HOST_ID, HOST_LABEL};
use crate::SharedState;
use crate::mcp::{Caller, ToolDef, ToolOutput, ToolResult, Toolkit};

pub const TOOLKIT: Toolkit = Toolkit {
    tools,
    enabled: |caller| caller.thread_id.is_some(),
    call,
};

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
            "device_open" | "device_close" if !owns_a_live_run(state, caller).await => Err(
                unavailable("The calling provider no longer owns an active thread run."),
            ),
            "device_open" => open(state, caller, &args).await,
            "device_screenshot" => screenshot(state, caller, &args).await,
            "device_close" => close(state, caller, &args).await,
            _ => return None,
        })
    }
    .boxed()
}

/// `actsAsCaller`: an agent whose turn is over may look at devices but no longer hold them.
async fn owns_a_live_run(state: &SharedState, caller: &Caller) -> bool {
    use crate::mcp::tools::access;
    match access::read_caller(state, caller).await {
        Ok(context) => access::assert_live_caller(caller, &context).is_ok(),
        Err(_) => true,
    }
}

fn unavailable(reason: impl Into<String>) -> Value {
    json!({"_tag": "DeviceToolUnavailableError", "reason": reason.into()})
}

/// `requireDeviceAccess`: the caller's thread, if its credential carries `device`.
fn require_device(caller: &Caller) -> Result<&str, Value> {
    caller.thread_with("device").ok_or_else(|| {
        unavailable(
            "Agent device access is turned off for this environment. Ask the user to turn on the Device hub and Agent device access in Settings > Integrations > Devices; it applies when the agent session next starts, such as in a new thread.",
        )
    })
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

fn require_support(state: &SharedState) -> Result<(), Value> {
    if state.devices.device_settings().enabled {
        return Ok(());
    }
    Err(unavailable(
        "Device support is off. Ask the user to enable it in the Device panel before installing or starting device tools.",
    ))
}

async fn list(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = require_device(caller)?;
    require_support(state)?;
    resolve_host(args)?;
    let devices = &state.devices;
    devices.ensure_listed().await;
    let snapshot = devices.state_json();
    let open: Vec<Value> = devices
        .sessions()
        .into_iter()
        .filter(|s| s.thread_id == thread)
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
    let thread = require_device(caller)?;
    require_support(state)?;
    resolve_host(args)?;
    let devices = &state.devices;
    devices.ensure_listed().await;
    let target = pick(state, args).await?;
    // Agent access is checked again here: it can be turned off while a session runs.
    if !devices.device_settings().agent_access || !devices.hub_running() {
        return Err(unavailable(
            "Agent device access requires enabled device support, agent access, and an available simulator platform on this host.",
        ));
    }
    let session = devices
        .open(thread, &target.id, None, true)
        .await
        .map_err(|e| e.wire())?;
    let (device, _) = devices
        .locate(&session.device_id)
        .await
        .map_err(|e| e.wire())?;
    let name = session_name(thread, &device.id);
    let command = bind_launcher(&devices.targets_dir.join(&name), &device).map_err(unavailable)?;
    let quick_start = quick_start(&device, &command);
    Ok(ToolOutput::Json(json!({
        "device": device,
        "agentDevice": {"command": command, "targetArgs": [], "session": name},
        "quickStart": quick_start,
    })))
}

async fn screenshot(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    let thread = require_device(caller)?;
    resolve_host(args)?;
    let devices = &state.devices;
    let sessions: Vec<_> = devices
        .sessions()
        .into_iter()
        .filter(|s| s.thread_id == thread)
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
    let thread = require_device(caller)?;
    resolve_host(args)?;
    let shutdown = args.get("shutdown") == Some(&json!(true));
    let device = arg(args, "deviceId").map(|id| {
        state
            .devices
            .sessions()
            .into_iter()
            .find(|s| {
                s.thread_id == thread && (s.device_id == id || s.opened_as.as_deref() == Some(id))
            })
            .map_or_else(|| id.to_owned(), |s| s.device_id)
    });
    state
        .devices
        .close(thread, device.as_deref(), shutdown)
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

/// Writes `<dir>/agent-device`, a script that runs `t3-device` bound to this device's backend and
/// id. It is named for the commands it takes, which the quickStart and tool descriptions use.
fn bind_launcher(dir: &Path, device: &DeviceSummary) -> Result<String, String> {
    let binary = device_binary().ok_or(
        "t3-device is not installed next to the T3 server. Build it (cargo build -p t3-devices) or set T3_DEVICE_BIN.",
    )?;
    let path = dir.join("agent-device");
    let script = format!(
        "#!/bin/sh\n# Bound by T3 Code's device_open; removed when the device closes.\nexport T3_DEVICE_BACKEND={}\nexport T3_DEVICE={}\nexport T3_DEVICE_COMMAND={}\nexec {} \"$@\"\n",
        sh_quote(device.backend),
        sh_quote(&device.id),
        sh_quote(&path.to_string_lossy()),
        sh_quote(&binary.to_string_lossy()),
    );
    let write = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let temp = dir.join(".agent-device.tmp");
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

/// `shellWord` in `handlers.ts`.
fn shell_word(value: &str) -> String {
    let plain = !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_./:-".contains(c));
    if plain {
        value.to_owned()
    } else {
        sh_quote(value)
    }
}

/// `agentDeviceQuickStart` in `handlers.ts` for a bound launcher on a local host, verbatim.
fn quick_start(device: &DeviceSummary, command: &str) -> String {
    let executable = shell_word(command);
    let run = |args: &str| format!("{executable} {args}");
    let ios = device.platform == Platform::Ios;
    let platform_notes = if ios {
        "First use builds an XCTest runner and can take a couple of minutes; later commands are fast."
    } else {
        "The Android snapshot helper installs itself on first use."
    };
    [
        format!(
            "The user is watching {} ({}) in the Device panel.",
            device.name, device.version
        ),
        format!(
            "Drive it with {executable}. It is bound to this device and session, so it needs no --platform, --udid, --serial, --config or --session flags. Use this exact path; login shells may reset PATH."
        ),
        "Every app launch, deep link, tap, text entry, alert, setting, screenshot and recording on this device goes through it. Run open <bundle-or-package-id> (apps lists them) before snapshots, CLI screenshots or input; it starts the session they need. Use device_screenshot just to look.".into(),
        format!(
            "  {}  # restarts the app; Expo dev clients connect to their Metro, --metro-port <port> picks it",
            run("open <bundle-or-package-id> --relaunch")
        ),
        format!("  {}", run("open <bundle-or-package-id> <deep-link-url>")),
        format!("  {}  # accessibility tree with @eN refs", run("snapshot -i")),
        format!("  {}", run("press \"@e3\" --settle")),
        format!("  {}", run("fill \"@e5\" \"text\" --settle")),
        format!("  {}", run("alert accept")),
        format!(
            "  {}  # also text-size, permission grant <name>",
            run("settings appearance dark")
        ),
        format!(
            "  {}  # {}or call device_screenshot to look",
            run("screenshot /tmp/shot.png"),
            if ios {
                "iOS saves 1x points; add --pixel-density <n> (3 on most iPhones) for device resolution, "
            } else {
                ""
            }
        ),
        format!(
            "  {}  # then record stop",
            run("record start --scope device /tmp/run.mp4")
        ),
        format!("  {}", run("install <app> <path-to-.app-or-.apk>")),
        format!(
            "Prefer snapshot refs over coordinates. Run {executable} help <command> for flags and {executable} help workflow for guides."
        ),
        "Do not use simctl, idb, adb or ssh for those actions. They stay fine for builds, installs, code sync, Metro, port forwards, logs, test runners and what this command cannot do; come back to it for every UI action and screenshot so the user can watch.".into(),
        "Each device_open returns its own command; opening another device does not retarget this one.".into(),
        "The command is removed when the device closes or T3 Code restarts. If it is missing, call device_open again.".into(),
        platform_notes.into(),
    ]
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

    fn device(id: &str, platform: Platform, version: &str) -> DeviceSummary {
        DeviceSummary {
            host_id: HOST_ID.into(),
            id: id.into(),
            platform,
            name: id.into(),
            version: version.into(),
            booted: true,
            physical: false,
            backend: "android",
        }
    }

    /// The fixtures are `agentDeviceQuickStart` and the tool descriptions as the TS sources
    /// print them; this text is evaluated, so it must not drift.
    #[test]
    fn model_facing_text_is_the_ts_servers() {
        let android = device("t3-pixel", Platform::Android, "Android 17");
        assert_eq!(
            quick_start(&android, "/state/device/targets/t3-abc/agent-device"),
            include_str!("../../tests/fixtures/quickstart-android.txt")
        );
        let ios = device("iphone-18-pro", Platform::Ios, "iOS 27.2");
        assert_eq!(
            quick_start(&ios, "/my state/agent-device"),
            include_str!("../../tests/fixtures/quickstart-ios.txt")
        );
        // `/mcp` lists the catalog; the handlers here must answer the same tools.
        let listed: Vec<Value> =
            serde_json::from_str(include_str!("../../tests/fixtures/device-tools-list.json"))
                .unwrap();
        for (ours, theirs) in tools().iter().zip(&listed) {
            let entry = crate::mcp::catalog::find(ours.name).unwrap();
            assert_eq!(entry.tool["name"], theirs["name"]);
            assert_eq!(entry.tool["description"], theirs["description"]);
            assert_eq!(entry.tool["inputSchema"], theirs["inputSchema"]);
        }
        assert_eq!(tools().len(), listed.len());
    }

    #[test]
    fn quotes_launcher_values_for_sh() {
        assert_eq!(sh_quote("emulator-5554"), "'emulator-5554'");
        assert_eq!(sh_quote("it's"), "'it'\"'\"'s'");
    }
}
