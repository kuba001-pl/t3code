//! The `device.*` RPCs and `subscribeDeviceState` (`packages/contracts/src/rpc.ts`). Scopes follow
//! `apps/server/src/auth/RpcAuthorization.ts`. Host configuration (SSH, Expo, Simlock hosts) is
//! not served: this server has only the local host.

use serde_json::{Value, json};
use t3_protocol::rpc::{CauseReason, Exit};
use tokio::sync::mpsc;

use t3_devices::{DeviceBackend, Platform, Setting};

use super::{DeviceError, HOST_ID};
use crate::SharedState;
use crate::auth::{Session, legacy_parent};
use crate::rpc::Reply;

const READ: &str = "orchestration:read";
const OPERATE: &str = "orchestration:operate";
const SETTINGS: &str = "settings:write";

fn scope(tag: &str) -> Option<&'static str> {
    Some(match tag {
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

fn missing(field: &str) -> Reply {
    Reply::Exit(crate::rpc::die(format!(
        "Expected {{ readonly {field}: string, ... }}, got a payload without one"
    )))
}

fn other_host(host: Option<&str>) -> Option<Reply> {
    host.filter(|h| *h != HOST_ID).map(|host| {
        fail(json!({
            "_tag": "DeviceHostUnavailableError",
            "hostId": host,
            "reason": "This server serves devices on this machine only.",
        }))
    })
}

/// Handles `tag` if it is a device method.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = scope(tag)?;
    if !session.has_scope(scope) {
        return Some(fail(json!({
            "_tag": "EnvironmentAuthorizationError",
            "message": format!("The authenticated token is missing required scope: {scope}."),
            "requiredScope": legacy_parent(scope),
            "requiredPermission": scope,
        })));
    }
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
            if payload.get("inspectOnly") != Some(&json!(true)) {
                devices.refresh(true).await;
            }
            success(devices.state_json())
        }
        "device.configure" => success(devices.state_json()),
        "device.open" => {
            if let Some(reply) = other_host(str_field(payload, "hostId")) {
                return Some(reply);
            }
            let (Some(thread), Some(device)) = (
                str_field(payload, "threadId"),
                str_field(payload, "deviceId"),
            ) else {
                return Some(missing("threadId, deviceId"));
            };
            let boot = payload.get("boot") != Some(&json!(false));
            match devices.open(thread, device, boot).await {
                Ok(session) => success(json!(session)),
                Err(error) => device_error(error),
            }
        }
        "device.close" => {
            if let Some(reply) = other_host(str_field(payload, "hostId")) {
                return Some(reply);
            }
            let Some(thread) = str_field(payload, "threadId") else {
                return Some(missing("threadId"));
            };
            let shutdown = payload.get("shutdown") == Some(&json!(true));
            match devices
                .close(thread, str_field(payload, "deviceId"), shutdown)
                .await
            {
                Ok(()) => success(Value::Null),
                Err(error) => device_error(error),
            }
        }
        "device.shutdown" => {
            if let Some(reply) = other_host(str_field(payload, "hostId")) {
                return Some(reply);
            }
            let Some(device) = str_field(payload, "deviceId") else {
                return Some(missing("deviceId"));
            };
            match devices.shutdown(device).await {
                Ok(()) => success(Value::Null),
                Err(error) => device_error(error),
            }
        }
        "device.detail" => {
            let Some(device) = str_field(payload, "deviceId") else {
                return Some(missing("deviceId"));
            };
            match devices.locate(device).await {
                Ok((device, backend)) => success(detail(&device.id, backend.as_ref()).await),
                Err(error) => device_error(error),
            }
        }
        "device.action" => action(state, payload).await,
        // Remote device hosts are not served by this server.
        _ => fail(json!({
            "_tag": "DeviceHostUnavailableError",
            "hostId": str_field(payload, "id").or(str_field(payload, "hostId")).unwrap_or("remote"),
            "reason": "This server serves devices on this machine only.",
        })),
    })
}

/// `DeviceDetail`: the settings the panel's rail shows. A setting that cannot be read is left
/// out, and the panel disables its control (`readIos` / `readAndroid` in `DeviceActions.ts`).
async fn detail(device_id: &str, backend: &dyn DeviceBackend) -> Value {
    let settings = backend.read_settings(device_id).await.unwrap_or_default();
    let mut read = json!({});
    if let Some(appearance) = settings.appearance {
        read["appearance"] = json!(appearance);
    }
    if let Some(size) = settings.text_size {
        read["textSize"] = json!(size);
    }
    json!({
        "hostId": HOST_ID,
        "deviceId": device_id,
        "settings": read,
        "foregroundApp": null,
        "readAt": crate::time::now_iso(),
    })
}

/// `runDeviceAction` for the actions this server's backends carry out; the rest answer
/// `DeviceActionUnavailableError` like an unsupported action on the TS server.
async fn action(state: &SharedState, payload: &Value) -> Reply {
    let Some(device_id) = str_field(payload, "deviceId") else {
        return missing("deviceId");
    };
    let (device, backend) = match state.devices.locate(device_id).await {
        Ok(found) => found,
        Err(error) => return fail(error.wire()),
    };
    let kind = str_field(payload, "type").unwrap_or_default();
    let value = str_field(payload, "value");
    let android = device.platform == Platform::Android;
    let (operation, result) = match (kind, value) {
        ("setAppearance", Some(value @ ("light" | "dark"))) => (
            "appearance",
            backend
                .settings(
                    &device.id,
                    &Setting::Appearance {
                        dark: value == "dark",
                    },
                )
                .await,
        ),
        ("setTextSize", Some(value @ ("small" | "default" | "large" | "extra-large"))) => (
            "text size",
            backend
                .settings(&device.id, &Setting::TextSize(value.to_owned()))
                .await,
        ),
        ("setOrientation", Some(value)) if android => {
            ("orientation", backend.orient(&device.id, value).await)
        }
        ("openUrl", _) if str_field(payload, "url").is_some() => (
            "open url",
            backend
                .open_url(
                    &device.id,
                    str_field(payload, "url").unwrap_or_default(),
                    None,
                )
                .await,
        ),
        ("launchApp", _) if str_field(payload, "appId").is_some() => (
            "launch",
            backend
                .launch(&device.id, str_field(payload, "appId").unwrap_or_default())
                .await,
        ),
        _ => {
            return fail(json!({
                "_tag": "DeviceActionUnavailableError",
                "operation": kind,
                "platform": device.platform,
                "reason": "unsupported",
            }));
        }
    };
    match result {
        Ok(()) => success(detail(&device.id, backend.as_ref()).await),
        Err(error) => fail(DeviceError::Operation { operation, error }.wire()),
    }
}
