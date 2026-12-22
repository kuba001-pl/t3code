//! The `device.*` RPCs and `subscribeDeviceState` (`packages/contracts/src/rpc.ts`). Scopes follow
//! `apps/server/src/auth/RpcAuthorization.ts`. Host configuration (SSH, Expo, Simlock hosts) is
//! not served: this server has only the local host.

use serde_json::{Map, Value, json};
use t3_protocol::rpc::{CauseReason, Exit};
use tokio::sync::mpsc;

use t3_devices::{Action, ActionError, DeviceBackend};

use super::{Configure, DeviceError, HOST_ID};
use crate::SharedState;
use crate::auth::{Session, legacy_parent};
use crate::rpc::Reply;
use crate::schema::{Field, Presence::*, flag, literal, object, trimmed};

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const SETTINGS: &str = "settings:write";

fn scope(tag: &str, payload: &Value) -> Option<&'static str> {
    let given = |key: &str| payload.get(key).is_some_and(|v| !v.is_null());
    Some(match tag {
        // `requiredScopeForDeviceList`
        "device.list" if given("retryHostId") || given("updateTool") => OPERATE,
        "device.list" | "device.detail" | "subscribeDeviceState" => READ,
        "device.open" | "device.close" | "device.shutdown" | "device.action" => OPERATE,
        "device.configure" | "device.testHost" | "device.easAccount" | "device.simlockIdentity" => {
            SETTINGS
        }
        _ => return None,
    })
}

fn fail(error: Value) -> Reply {
    Reply::Exit(Exit::Failure {
        cause: vec![CauseReason::Fail { error }],
    })
}

fn success(value: Value) -> Reply {
    Reply::Exit(Exit::Success { value })
}

fn str_field<'a>(payload: &'a Value, key: &str) -> Option<&'a str> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn other_host(host: Option<&str>) -> Option<Reply> {
    host.filter(|h| *h != HOST_ID).map(|host| {
        fail(json!({
            "_tag": "DeviceHostUnavailableError", "hostId": host, "reason": "Unknown host.",
        }))
    })
}

/// The request `tag` takes, as its schema in `packages/contracts/src/device.ts` reads it.
fn request(tag: &str, payload: &Value) -> Result<Value, String> {
    let (host, device) = (trimmed(128), trimmed(256));
    let thread = trimmed(usize::MAX);
    let (platform, tool) = (literal(&["ios", "android"]), literal(&["hub", "agent"]));
    let host_id: Field<'_> = ("hostId", Optional, &host);
    let device_id: Field<'_> = ("deviceId", Required, &device);
    let fields: Vec<Field<'_>> = match tag {
        "device.list" => vec![
            ("updateTool", Optional, &tool),
            ("inspectOnly", Optional, &flag),
            ("retryHostId", Optional, &host),
        ],
        "device.configure" => vec![
            ("enabled", Optional, &flag),
            ("agentAccessEnabled", Optional, &flag),
            ("onboardingCompleted", Optional, &flag),
        ],
        "device.open" => vec![
            ("threadId", Required, &thread),
            host_id,
            device_id,
            ("platform", Required, &platform),
            ("boot", Optional, &flag),
        ],
        "device.close" => vec![
            host_id,
            ("threadId", Required, &thread),
            ("deviceId", Optional, &device),
            ("shutdown", Optional, &flag),
        ],
        "device.shutdown" => vec![host_id, device_id, ("platform", Required, &platform)],
        "device.detail" => vec![host_id, device_id],
        _ => return Ok(payload.clone()),
    };
    object(payload, "object", &fields)
}

/// Handles `tag` if it is a device method.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = scope(tag, payload)?;
    if !session.has_scope(scope) {
        return Some(fail(json!({
            "_tag": "EnvironmentAuthorizationError",
            "message": format!("The authenticated token is missing required scope: {scope}."),
            "requiredScope": legacy_parent(scope),
            "requiredPermission": scope,
        })));
    }
    let payload = &match request(tag, payload) {
        Ok(payload) => payload,
        Err(message) => return Some(Reply::Exit(crate::rpc::die(message))),
    };
    if let Some(reply) = other_host(str_field(payload, "hostId")) {
        // Nothing is open on a host that is gone.
        let closed = tag == "device.close";
        return Some(if closed { success(Value::Null) } else { reply });
    }
    let text = |key: &str| payload[key].as_str().unwrap_or_default();
    let devices = &state.devices;
    let device_error = |error: DeviceError| fail(error.wire());
    Some(match tag {
        "subscribeDeviceState" => {
            let (tx, rx) = mpsc::channel(4);
            let state = state.clone();
            tokio::spawn(async move {
                let devices = &state.devices;
                let mut changes = devices.subscribe();
                changes.mark_unchanged();
                devices.ensure_checked().await;
                if tx.send(vec![devices.state_json()]).await.is_err() {
                    return;
                }
                let lister = state.clone();
                tokio::spawn(async move { lister.devices.ensure_listed().await });
                while changes.changed().await.is_ok() {
                    if tx.send(vec![devices.state_json()]).await.is_err() {
                        return;
                    }
                }
            });
            Reply::Feed(rx)
        }
        "device.list" => {
            if payload["updateTool"].is_string() {
                return Some(fail(json!({
                    "_tag": "DeviceOperationError",
                    "operation": "update device tool",
                    "reason": "request_failed",
                    "cause": {
                        "name": "Error",
                        "message": "Tool installation is unavailable in this device service.",
                    },
                })));
            }
            if let Some(reply) = other_host(str_field(payload, "retryHostId")) {
                return Some(reply);
            }
            if payload.get("inspectOnly") == Some(&json!(true)) {
                devices.inspect().await;
            } else {
                devices.ensure_checked().await;
                devices.refresh(true).await;
            }
            success(devices.state_json())
        }
        "device.configure" => {
            let input = Configure {
                enabled: payload["enabled"].as_bool(),
                agent_access: payload["agentAccessEnabled"].as_bool(),
                onboarded: payload["onboardingCompleted"].as_bool(),
            };
            let save = async |patch: Map<String, Value>| {
                let saved = state.host.settings.update(&patch, None).await;
                saved.map(drop).map_err(|error| {
                    let path = state.host.settings.path();
                    crate::workspace::wire::tagged_defect(
                        "ServerSettingsError",
                        format!(
                            "Server settings error at {path} (operation: {}).",
                            error.operation
                        ),
                        None,
                    )
                })
            };
            match devices.configure(input, save).await {
                Ok(()) => success(devices.state_json()),
                Err(error) => device_error(error),
            }
        }
        "device.open" => {
            let boot = payload["boot"] != false;
            let platform = serde_json::from_value(payload["platform"].clone()).ok();
            match devices
                .open(text("threadId"), text("deviceId"), platform, boot)
                .await
            {
                Ok(session) => success(json!(session)),
                Err(error) => device_error(error),
            }
        }
        "device.close" => {
            let shutdown = payload["shutdown"] == true;
            match devices
                .close(text("threadId"), str_field(payload, "deviceId"), shutdown)
                .await
            {
                Ok(()) => success(Value::Null),
                Err(error) => device_error(error),
            }
        }
        "device.shutdown" => match devices.shutdown(text("deviceId")).await {
            Ok(()) => success(Value::Null),
            Err(error) => device_error(error),
        },
        "device.detail" => match devices.locate(text("deviceId")).await {
            Ok((device, backend)) => success(detail(&device.id, backend.as_ref()).await),
            Err(error) => device_error(error),
        },
        "device.action" => action(state, payload).await,
        // Remote device hosts are not served by this server; these are the answers Node's service
        // gives without them.
        "device.easAccount" => fail(json!({
            "_tag": "DeviceEasAccountError",
            "reason": "Expo accounts are unavailable in this device service.",
        })),
        "device.simlockIdentity" => fail(json!({
            "_tag": "DeviceSimlockIdentityError",
            "reason": "Simlock hosts are unavailable in this device service.",
        })),
        _ => fail(json!({
            "_tag": "DeviceHostUnavailableError",
            "hostId": str_field(payload, "id").unwrap_or("remote"),
            "hostLabel": str_field(payload, "label"),
            "reason": "SSH probing is unavailable in this device service.",
        })),
    })
}

/// `DeviceService.detail`. A setting that cannot be read is left out, and the panel disables its
/// control.
async fn detail(device_id: &str, backend: &dyn DeviceBackend) -> Value {
    let settings = backend.read_settings(device_id).await;
    json!({
        "hostId": HOST_ID,
        "deviceId": device_id,
        "settings": settings,
        "foregroundApp": settings.foreground_app.as_ref().map(|id| json!({"id": id})),
        "readAt": crate::time::now_iso(),
    })
}

/// `DeviceActionInput`.
fn action_input(payload: &Value) -> Result<(String, Option<String>, Action), String> {
    const TYPES: [&str; 14] = [
        "setAppearance",
        "setTextSize",
        "setToggle",
        "setLiquidGlass",
        "setColorFilter",
        "setOrientation",
        "setLocation",
        "clearLocation",
        "setPermission",
        "openUrl",
        "launchApp",
        "terminateApp",
        "shake",
        "sendPush",
    ];
    let any = trimmed(usize::MAX);
    let (host, device) = (trimmed(128), trimmed(256));
    let between = |limit: f64| {
        move |value: &Value| match value.as_f64() {
            // JSON has no such numbers, so Node's schema reads them from their names.
            None => Err(match value.as_str() {
                Some("Infinity" | "-Infinity" | "NaN") => {
                    format!("Expected a value between -{limit} and {limit}")
                }
                Some(_) => r#"Expected "Infinity" | "-Infinity" | "NaN""#.to_owned(),
                None => r#"Expected number | "Infinity" | "-Infinity" | "NaN""#.to_owned(),
            }),
            Some(number) if number.abs() > limit => {
                Err(format!("Expected a value between -{limit} and {limit}"))
            }
            Some(_) => Ok(value.clone()),
        }
    };
    let (latitude, longitude) = (between(90.0), between(180.0));
    let appearance = literal(&["light", "dark"]);
    let text_size = literal(&["small", "default", "large", "extra-large"]);
    let toggle = literal(&[
        "reduceMotion",
        "increaseContrast",
        "reduceTransparency",
        "showBorders",
        "voiceOver",
        "networkEnabled",
    ]);
    let glass = literal(&["clear", "tinted"]);
    let filter = literal(&["none", "grayscale", "red-green", "green-red", "blue-yellow"]);
    let orientation = literal(&[
        "portrait",
        "landscape_left",
        "portrait_upside_down",
        "landscape_right",
    ]);
    let permission = literal(&[
        "camera",
        "microphone",
        "photos",
        "contacts",
        "calendar",
        "reminders",
        "location",
        "notifications",
        "motion",
        "media-library",
        "faceid",
    ]);
    let decision = literal(&["grant", "revoke", "reset"]);
    let push = |value: &Value| match value {
        Value::String(_) | Value::Object(_) => Ok(value.clone()),
        _ => Err("Expected string | object".to_owned()),
    };
    let own: Vec<Field<'_>> = match payload["type"].as_str().unwrap_or_default() {
        "setAppearance" => vec![("value", Required, &appearance)],
        "setTextSize" => vec![("value", Required, &text_size)],
        "setToggle" => vec![("setting", Required, &toggle), ("value", Required, &flag)],
        "setLiquidGlass" => vec![("value", Required, &glass)],
        "setColorFilter" => vec![("value", Required, &filter)],
        "setOrientation" => vec![("value", Required, &orientation)],
        "setLocation" => vec![
            ("latitude", Required, &latitude),
            ("longitude", Required, &longitude),
        ],
        "clearLocation" | "shake" => Vec::new(),
        "setPermission" => vec![
            ("appId", Required, &any),
            ("permission", Required, &permission),
            ("decision", Required, &decision),
        ],
        "openUrl" => vec![("url", Required, &any)],
        "launchApp" | "terminateApp" => vec![("appId", Required, &any)],
        "sendPush" => vec![("appId", Required, &any), ("payload", Required, &push)],
        _ => {
            let members = TYPES.map(|name| format!("{{ readonly \"type\": {name:?}, ... }}"));
            return Err(format!("Expected {}", members.join(" | ")));
        }
    };
    let mut fields: Vec<Field<'_>> =
        vec![("hostId", Optional, &host), ("deviceId", Required, &device)];
    fields.extend(own);
    let mut input = object(payload, "object", &fields)?;
    input["type"] = payload["type"].clone();
    let text = |key: &str| input[key].as_str().map(str::to_owned);
    let (device, host) = (text("deviceId").unwrap_or_default(), text("hostId"));
    let action = serde_json::from_value(input).map_err(|error| error.to_string())?;
    Ok((device, host, action))
}

/// `DeviceService.action`.
async fn action(state: &SharedState, payload: &Value) -> Reply {
    let (device_id, host, action) = match action_input(payload) {
        Ok(input) => input,
        Err(message) => return Reply::Exit(crate::rpc::die(message)),
    };
    if let Some(reply) = other_host(host.as_deref()) {
        return reply;
    }
    let (device, backend) = match state.devices.locate(&device_id).await {
        Ok(found) => found,
        Err(error) => return fail(error.wire()),
    };
    match backend.perform(&device.id, &action).await {
        Ok(()) => success(detail(&device.id, backend.as_ref()).await),
        Err(ActionError::Unavailable { operation, reason }) => fail(json!({
            "_tag": "DeviceActionUnavailableError",
            "operation": operation,
            "platform": device.platform,
            "reason": reason,
        })),
        Err(ActionError::Failed { operation, ran }) => fail(json!({
            "_tag": "DeviceOperationError",
            "operation": operation,
            "reason": "command_failed",
            "exitCode": ran.code,
            "cause": ran,
        })),
    }
}
