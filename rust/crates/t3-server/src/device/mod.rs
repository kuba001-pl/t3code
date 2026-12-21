//! Simulators and emulators on this machine (`apps/server/src/device/DeviceService.ts`), driven
//! through `t3-devices` instead of expo-device-hub.
//!
//! One backend owns each device: x86sim for Apple simulators on Linux (no VM), agent-device for
//! Apple simulators on macOS, and adb/emulator for Android. Listing never boots anything; a
//! device boots only when it is opened. The live screen runs only while someone watches it.

mod emu;
pub mod http;
mod input;
mod live;
pub mod rpc;
pub mod tools;
mod video;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};
use t3_devices::{BackendKind, DeviceBackend, Level, Platform, Readiness};
use tokio::sync::watch;

pub use live::{LiveFrame, LiveHub};

pub const HOST_ID: &str = "local";
pub const HOST_LABEL: &str = "This machine";
pub const HUB_BASE_PATH: &str = "/api/device-hub";
/// The server setting (Settings → Labs) that turns on Apple simulators without Xcode (x86sim).
/// Not in Node's settings schema: unknown keys survive settings patches, and absent reads as off.
pub const X86SIM_SETTING: &str = "x86simEnabled";
const X86SIM_OFF: &str = "Apple simulators without Xcode are a highly experimental Labs feature. Turn them on in Settings → Labs.";

/// How often an unknown device id may trigger a re-list. Every device route takes an id from the
/// request, so without this a client could make each request run every backend's list.
const UNKNOWN_RELIST_INTERVAL: Duration = Duration::from_secs(3);

/// The x86sim check that only input needs: boot, frames and screenshots work without it.
const X86SIM_INPUT_CHECK: &str = "Apple's simulator parts";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    pub host_id: String,
    pub id: String,
    pub platform: Platform,
    pub name: String,
    pub version: String,
    pub booted: bool,
    pub physical: bool,
    /// Which driver owns it; kept off the wire, which is the TS `DeviceSummary`.
    #[serde(skip)]
    pub backend: &'static str,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSession {
    pub thread_id: String,
    pub host_id: String,
    pub device_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opened_as: Option<String>,
    pub platform: Platform,
    pub opened_at: String,
}

#[derive(Clone, Debug)]
struct PlatformStatus {
    platform: Platform,
    available: bool,
    reason: Option<String>,
    /// Booting and watching work, input does not (x86sim without Xcode's parts).
    input_unavailable: Option<String>,
}

#[derive(Default)]
struct State {
    devices: Vec<DeviceSummary>,
    sessions: Vec<DeviceSession>,
    booting: Vec<(DeviceSummary, String)>,
    /// What a long boot is doing (downloading a missing OS), by device id. Sent as the booting
    /// device's `progress`, which T3's decoders ignore and the desktop panel shows.
    boot_progress: HashMap<String, String>,
    platforms: Vec<PlatformStatus>,
    /// Why a listing was incomplete.
    detail: Option<String>,
    incomplete: Vec<Platform>,
    listed: bool,
    revision: u64,
}

/// A device operation's failure, encoded as the TS contract's tagged errors.
#[derive(Debug)]
pub enum DeviceError {
    NotFound(String),
    PlatformUnavailable(Platform, String),
    Boot {
        device: String,
        error: t3_devices::Error,
    },
    Operation {
        operation: &'static str,
        error: t3_devices::Error,
    },
}

impl DeviceError {
    pub fn wire(&self) -> Value {
        let cause =
            |error: &t3_devices::Error| json!({"name": "Error", "message": error.to_string()});
        match self {
            Self::NotFound(device) => json!({
                "_tag": "DeviceNotFoundError", "hostId": HOST_ID, "deviceId": device,
            }),
            Self::PlatformUnavailable(platform, reason) => json!({
                "_tag": "DevicePlatformUnavailableError", "hostId": HOST_ID,
                "platform": platform, "reason": reason,
            }),
            Self::Boot { device, error } => {
                let reason = match error {
                    t3_devices::Error::Timeout(_) => "timeout",
                    e if e.to_string().to_lowercase().contains("disk") => "disk_space",
                    _ => "launch_failed",
                };
                let diagnostics: String = error.to_string().chars().take(2000).collect();
                json!({
                    "_tag": "DeviceBootError", "hostId": HOST_ID, "deviceId": device,
                    "reason": reason, "diagnostics": diagnostics, "cause": cause(error),
                })
            }
            Self::Operation { operation, error } => {
                let mut wire = json!({
                    "_tag": "DeviceOperationError", "operation": operation,
                    "reason": "command_failed", "cause": cause(error),
                });
                if let t3_devices::Error::Command {
                    code: Some(code), ..
                } = error
                {
                    wire["exitCode"] = json!(code);
                }
                wire
            }
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::NotFound(device) => format!("Device {device} was not found on host {HOST_ID}."),
            Self::PlatformUnavailable(platform, reason) => {
                format!("{platform:?} devices are unavailable on host {HOST_ID}: {reason}")
            }
            Self::Boot { device, error } => format!("Device {device} failed to boot: {error}"),
            Self::Operation { operation, error } => format!("Device {operation} failed: {error}"),
        }
    }
}

struct Driver {
    kind: BackendKind,
    backend: Arc<dyn DeviceBackend>,
    /// Apple simulators only, when one backend lists both platforms.
    platform: Option<Platform>,
}

pub struct DeviceService {
    drivers: Vec<Driver>,
    /// The Labs toggle for x86sim; while off its driver lists nothing and owns nothing.
    x86sim_enabled: AtomicBool,
    state: Mutex<State>,
    changed: watch::Sender<u64>,
    live: Mutex<HashMap<String, Weak<LiveHub>>>,
    inputs: Mutex<HashMap<String, Weak<input::InputQueue>>>,
    /// Where bound `t3-device` launchers for agents are written.
    targets_dir: PathBuf,
    /// When an unknown id last re-listed devices.
    unknown_relist: Mutex<Option<Instant>>,
}

/// Keeps the x86sim driver in step with its Labs toggle, from startup on.
pub fn follow_x86sim_setting(state: &crate::SharedState) {
    let state = state.clone();
    let mut changes = state.host.settings.subscribe();
    let enabled = |settings: &serde_json::Map<String, Value>| {
        settings.get(X86SIM_SETTING) == Some(&Value::Bool(true))
    };
    tokio::spawn(async move {
        let on = enabled(&state.host.settings.get());
        state.devices.set_x86sim_enabled(on).await;
        loop {
            match changes.recv().await {
                Ok(settings) => state.devices.set_x86sim_enabled(enabled(&settings)).await,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    let on = enabled(&state.host.settings.get());
                    state.devices.set_x86sim_enabled(on).await;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl DeviceService {
    /// The drivers this host can use. Apple simulators: x86sim on Linux x86_64 (zero-VM, off
    /// until the Labs toggle turns it on), agent-device on macOS. Android: adb and the emulator
    /// everywhere.
    pub fn new(state_dir: PathBuf) -> Self {
        let mut drivers = Vec::new();
        if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            drivers.push(Driver {
                kind: BackendKind::X86Sim,
                backend: t3_devices::backend(BackendKind::X86Sim),
                platform: None,
            });
        }
        if cfg!(target_os = "macos") {
            drivers.push(Driver {
                kind: BackendKind::AgentDevice,
                backend: t3_devices::backend(BackendKind::AgentDevice),
                platform: Some(Platform::Ios),
            });
        }
        drivers.push(Driver {
            kind: BackendKind::Android,
            backend: t3_devices::backend(BackendKind::Android),
            platform: None,
        });
        let service = Self::with_drivers(drivers, state_dir);
        service.x86sim_enabled.store(false, Ordering::Relaxed);
        // Sessions do not survive a restart, so neither do their launchers (the quickStart
        // promises this).
        let _ = std::fs::remove_dir_all(&service.targets_dir);
        service
    }

    fn with_drivers(drivers: Vec<Driver>, state_dir: PathBuf) -> Self {
        let (changed, _) = watch::channel(0);
        Self {
            drivers,
            x86sim_enabled: AtomicBool::new(true),
            state: Mutex::default(),
            changed,
            live: Mutex::default(),
            inputs: Mutex::default(),
            targets_dir: state_dir.join("device").join("targets"),
            unknown_relist: Mutex::default(),
        }
    }

    fn bump(&self, state: &mut State) {
        state.revision += 1;
        self.changed.send_replace(state.revision);
    }

    /// Notifies on every state change; the value is the revision.
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// Lists once if nothing was listed yet.
    pub async fn ensure_listed(&self) {
        if !lock(&self.state).listed {
            self.refresh(true).await;
        }
    }

    /// Re-lists every backend's devices, and re-checks readiness when `readiness` is set.
    pub async fn refresh(&self, readiness: bool) {
        let mut devices: Vec<DeviceSummary> = Vec::new();
        let mut problems = Vec::new();
        let mut incomplete = Vec::new();
        for driver in self.active_drivers() {
            match driver.backend.list().await {
                Ok(found) => {
                    for device in found {
                        if driver.platform.is_some_and(|p| p != device.platform)
                            || devices.iter().any(|d| d.id == device.id)
                        {
                            continue;
                        }
                        devices.push(summary(device, driver.kind));
                    }
                }
                // An engine that is not installed lists nothing; readiness says why.
                Err(t3_devices::Error::Unavailable(_)) => {}
                Err(error) => {
                    problems.push(format!("{}: {error}", driver.kind.as_str()));
                    incomplete.push(match driver.kind {
                        BackendKind::Android => Platform::Android,
                        _ => Platform::Ios,
                    });
                }
            }
        }
        let platforms = if readiness {
            Some(self.platforms().await)
        } else {
            None
        };
        let mut state = lock(&self.state);
        state.devices = devices;
        state.detail = (!problems.is_empty()).then(|| problems.join("\n"));
        state.incomplete = incomplete;
        if let Some(platforms) = platforms {
            state.platforms = platforms;
        }
        state.listed = true;
        self.bump(&mut state);
    }

    async fn platforms(&self) -> Vec<PlatformStatus> {
        let mut out = Vec::new();
        for platform in [Platform::Ios, Platform::Android] {
            let driver = self.active_drivers().find(|d| match d.kind {
                BackendKind::Android => platform == Platform::Android,
                _ => platform == Platform::Ios,
            });
            let Some(driver) = driver else {
                out.push(PlatformStatus {
                    platform,
                    available: false,
                    reason: Some(if self.has_x86sim() {
                        X86SIM_OFF.into()
                    } else {
                        "Apple simulators need macOS with Xcode.".into()
                    }),
                    input_unavailable: None,
                });
                continue;
            };
            out.push(platform_status(platform, &driver.backend.readiness().await));
        }
        out
    }

    fn driver(&self, kind: BackendKind) -> Option<&Driver> {
        self.active_drivers().find(|d| d.kind == kind)
    }

    fn active_drivers(&self) -> impl Iterator<Item = &Driver> {
        let x86sim = self.x86sim_enabled.load(Ordering::Relaxed);
        self.drivers
            .iter()
            .filter(move |d| x86sim || d.kind != BackendKind::X86Sim)
    }

    fn has_x86sim(&self) -> bool {
        self.drivers.iter().any(|d| d.kind == BackendKind::X86Sim)
    }

    /// Applies the Labs toggle; a change re-lists, so x86sim devices appear or disappear at once.
    /// Turning it off first shuts down x86sim's booted simulators and ends their sessions, since
    /// nothing could reach them afterwards.
    pub async fn set_x86sim_enabled(&self, on: bool) {
        if !self.has_x86sim() || self.x86sim_enabled.load(Ordering::Relaxed) == on {
            return;
        }
        if !on {
            let x86sim = BackendKind::X86Sim.as_str();
            let booted: Vec<String> = lock(&self.state)
                .devices
                .iter()
                .filter(|d| d.backend == x86sim && d.booted)
                .map(|d| d.id.clone())
                .collect();
            if let Some(driver) = self.driver(BackendKind::X86Sim) {
                for id in &booted {
                    let _ = driver.backend.shutdown(id).await;
                }
            }
            let ended: Vec<DeviceSession> = {
                let mut state = lock(&self.state);
                let owned: Vec<String> = state
                    .devices
                    .iter()
                    .filter(|d| d.backend == x86sim)
                    .map(|d| d.id.clone())
                    .collect();
                let (ended, kept) = std::mem::take(&mut state.sessions)
                    .into_iter()
                    .partition(|s| owned.contains(&s.device_id));
                state.sessions = kept;
                self.bump(&mut state);
                ended
            };
            for session in ended {
                let name = tools::session_name(&session.thread_id, &session.device_id);
                let _ = std::fs::remove_dir_all(self.targets_dir.join(name));
            }
        }
        self.x86sim_enabled.store(on, Ordering::Relaxed);
        self.refresh(true).await;
    }

    /// The device and the backend that owns it, listing again once if it is unknown (at most
    /// once per [`UNKNOWN_RELIST_INTERVAL`] across callers).
    pub async fn locate(
        &self,
        device_id: &str,
    ) -> Result<(DeviceSummary, Arc<dyn DeviceBackend>), DeviceError> {
        for attempt in 0..2 {
            let found = lock(&self.state)
                .devices
                .iter()
                .find(|d| d.id == device_id)
                .cloned();
            if let Some(device) = found {
                let kind: BackendKind = device.backend.parse().expect("backend names parse");
                // The toggle can turn a driver off between listing and lookup.
                if let Some(driver) = self.driver(kind) {
                    return Ok((device, driver.backend.clone()));
                }
                return Err(DeviceError::NotFound(device_id.to_owned()));
            }
            if attempt == 0 && self.may_relist_for_unknown() {
                self.refresh(false).await;
            }
        }
        Err(DeviceError::NotFound(device_id.to_owned()))
    }

    fn may_relist_for_unknown(&self) -> bool {
        let mut last = lock(&self.unknown_relist);
        if last.is_some_and(|at| at.elapsed() < UNKNOWN_RELIST_INTERVAL) {
            return false;
        }
        *last = Some(Instant::now());
        true
    }

    /// Why input cannot reach this device's platform, if it cannot.
    pub fn input_unavailable(&self, platform: Platform) -> Option<String> {
        lock(&self.state)
            .platforms
            .iter()
            .find(|p| p.platform == platform)
            .and_then(|p| p.input_unavailable.clone())
    }

    /// Opens `device_id` for a thread, booting it first unless `boot` is false.
    pub async fn open(
        &self,
        thread_id: &str,
        device_id: &str,
        boot: bool,
    ) -> Result<DeviceSession, DeviceError> {
        self.ensure_listed().await;
        let (mut device, backend) = self.locate(device_id).await?;
        let availability = lock(&self.state)
            .platforms
            .iter()
            .find(|p| p.platform == device.platform)
            .cloned();
        if let Some(PlatformStatus {
            available: false,
            reason,
            ..
        }) = availability
        {
            return Err(DeviceError::PlatformUnavailable(
                device.platform,
                reason.unwrap_or_default(),
            ));
        }
        let opened_as = device.id.clone();
        if !device.booted && boot {
            {
                let mut state = lock(&self.state);
                state.booting.push((device.clone(), thread_id.to_owned()));
                self.bump(&mut state);
            }
            let progress = |text: String| {
                let mut state = lock(&self.state);
                state.boot_progress.insert(opened_as.clone(), text);
                self.bump(&mut state);
            };
            let booted = backend.boot_with_progress(&device.id, &progress).await;
            {
                let mut state = lock(&self.state);
                state.booting.retain(|(d, _)| d.id != opened_as);
                state.boot_progress.remove(&opened_as);
                self.bump(&mut state);
            }
            let booted = booted.map_err(|error| DeviceError::Boot {
                device: opened_as.clone(),
                error,
            })?;
            self.refresh(false).await;
            device = self.locate(&booted.id).await?.0;
        }
        let session = DeviceSession {
            thread_id: thread_id.to_owned(),
            host_id: HOST_ID.to_owned(),
            device_id: device.id.clone(),
            opened_as: (opened_as != device.id).then_some(opened_as),
            platform: device.platform,
            opened_at: crate::time::now_iso(),
        };
        let mut state = lock(&self.state);
        state
            .sessions
            .retain(|s| !(s.thread_id == thread_id && s.device_id == session.device_id));
        state.sessions.push(session.clone());
        self.bump(&mut state);
        Ok(session)
    }

    /// Closes a thread's sessions (one device, or all), shutting the devices down if asked.
    pub async fn close(
        &self,
        thread_id: &str,
        device_id: Option<&str>,
        shutdown: bool,
    ) -> Result<(), DeviceError> {
        let closed: Vec<DeviceSession> = {
            let mut state = lock(&self.state);
            let (closed, kept) = std::mem::take(&mut state.sessions)
                .into_iter()
                .partition(|s| {
                    s.thread_id == thread_id && device_id.is_none_or(|id| s.device_id == id)
                });
            state.sessions = kept;
            self.bump(&mut state);
            closed
        };
        for session in &closed {
            let name = tools::session_name(&session.thread_id, &session.device_id);
            let _ = std::fs::remove_dir_all(self.targets_dir.join(name));
        }
        if shutdown {
            for session in closed {
                self.shutdown(&session.device_id).await?;
            }
        }
        Ok(())
    }

    pub async fn shutdown(&self, device_id: &str) -> Result<(), DeviceError> {
        let (device, backend) = self.locate(device_id).await?;
        backend
            .shutdown(&device.id)
            .await
            .map_err(|error| DeviceError::Operation {
                operation: "shutdown",
                error,
            })?;
        {
            let mut state = lock(&self.state);
            state.sessions.retain(|s| s.device_id != device.id);
            self.bump(&mut state);
        }
        self.refresh(false).await;
        Ok(())
    }

    pub async fn screenshot(&self, device_id: &str) -> Result<t3_devices::Frame, DeviceError> {
        let (device, backend) = self.locate(device_id).await?;
        backend
            .screenshot(&device.id)
            .await
            .map_err(|error| DeviceError::Operation {
                operation: "screenshot",
                error,
            })
    }

    pub fn sessions(&self) -> Vec<DeviceSession> {
        lock(&self.state).sessions.clone()
    }

    pub fn devices(&self) -> Vec<DeviceSummary> {
        lock(&self.state).devices.clone()
    }

    /// The shared live view of a device's screen; it stops when the last holder drops it.
    pub async fn watch(&self, device_id: &str) -> Result<Arc<LiveHub>, DeviceError> {
        if let Some(hub) = lock(&self.live).get(device_id).and_then(Weak::upgrade) {
            return Ok(hub);
        }
        let (device, backend) = self.locate(device_id).await?;
        let mut live = lock(&self.live);
        if let Some(hub) = live.get(device_id).and_then(Weak::upgrade) {
            return Ok(hub);
        }
        let hub = LiveHub::start(backend, device.id.clone());
        live.retain(|_, hub| hub.strong_count() > 0);
        live.insert(device.id, Arc::downgrade(&hub));
        Ok(hub)
    }

    /// The live view of a device someone is already watching, without starting one.
    pub fn watching(&self, device_id: &str) -> Option<watch::Receiver<live::LiveState>> {
        lock(&self.live)
            .get(device_id)
            .and_then(Weak::upgrade)
            .map(|hub| hub.state())
    }

    /// The device's input queue, shared by every panel driving it.
    async fn input(&self, device_id: &str) -> Result<Arc<input::InputQueue>, DeviceError> {
        if let Some(queue) = lock(&self.inputs).get(device_id).and_then(Weak::upgrade) {
            return Ok(queue);
        }
        let (device, backend) = self.locate(device_id).await?;
        let mut inputs = lock(&self.inputs);
        if let Some(queue) = inputs.get(device_id).and_then(Weak::upgrade) {
            return Ok(queue);
        }
        let queue = input::InputQueue::start(backend, device.id.clone());
        inputs.retain(|_, queue| queue.strong_count() > 0);
        inputs.insert(device.id, Arc::downgrade(&queue));
        Ok(queue)
    }

    /// `DeviceServiceState` as the TS server encodes it (local host only).
    pub fn state_json(&self) -> Value {
        let state = lock(&self.state);
        let platforms: Vec<Value> = state
            .platforms
            .iter()
            .map(|p| {
                let mut v = json!({"platform": p.platform, "available": p.available});
                if let Some(reason) = p.reason.as_ref().or(p.input_unavailable.as_ref()) {
                    v["reason"] = json!(reason);
                }
                v
            })
            .collect();
        let mut host_status = json!({"status": "ready"});
        if let Some(detail) = &state.detail {
            host_status["detail"] = json!(detail);
            host_status["incompletePlatforms"] = json!(state.incomplete);
            if state.incomplete.contains(&Platform::Android) {
                host_status["androidDiscoveryIncomplete"] = json!(true);
            }
        }
        let booting: Vec<Value> = state
            .booting
            .iter()
            .map(|(device, thread)| {
                let mut v = serde_json::to_value(device).expect("device encodes");
                v["threadId"] = json!(thread);
                if let Some(progress) = state.boot_progress.get(&device.id) {
                    v["progress"] = json!(progress);
                }
                v
            })
            .collect();
        json!({
            "hostStatus": if state.listed { "ready" } else { "starting" },
            "hostStatuses": {HOST_ID: host_status},
            "hosts": [{
                "id": HOST_ID,
                "label": HOST_LABEL,
                "kind": "local",
                "platforms": platforms,
                "hubInstalled": true,
                "agentDeviceInstalled": self.driver(BackendKind::AgentDevice).is_some(),
            }],
            "easHosts": [],
            "simlockHosts": [],
            "devices": state.devices,
            "sessions": state.sessions,
            "bootingDevices": booting,
            "onboardingCompleted": true,
            "agentAccessEnabled": true,
            "hubBasePath": HUB_BASE_PATH,
            "revision": state.revision,
        })
    }
}

fn summary(device: t3_devices::Device, backend: BackendKind) -> DeviceSummary {
    let physical = device.platform == Platform::Android
        && device.booted
        && !device.id.starts_with("emulator-");
    let version = match (device.platform, device.os_version) {
        (Platform::Android, Some(v)) if !v.starts_with("Android") => format!("Android {v}"),
        (_, Some(v)) => v,
        (_, None) => String::new(),
    };
    DeviceSummary {
        host_id: HOST_ID.to_owned(),
        id: device.id,
        platform: device.platform,
        name: device.name,
        version,
        booted: device.booted,
        physical,
        backend: backend.as_str(),
    }
}

/// A failed check as one sentence; a fix whose command the detail already gives is left out.
fn describe(check: &t3_devices::Check) -> String {
    let mut text = if check.detail.starts_with(&check.name) {
        check.detail.clone()
    } else {
        format!("{}: {}", check.name, check.detail)
    };
    if let Some(fix) = &check.fix {
        let command = fix.rsplit(": ").next().unwrap_or(fix);
        if !text.contains(command.trim_end_matches(['.', ' '])) {
            text.push_str(&format!(" Fix: {fix}"));
        }
    }
    text
}

fn platform_status(platform: Platform, readiness: &Readiness) -> PlatformStatus {
    let failed: Vec<_> = readiness
        .checks
        .iter()
        .filter(|c| c.level == Level::Fail)
        .collect();
    let input = failed
        .iter()
        .find(|c| readiness.backend == "x86sim" && c.name == X86SIM_INPUT_CHECK);
    let blocking = failed
        .iter()
        .find(|c| !(readiness.backend == "x86sim" && c.name == X86SIM_INPUT_CHECK));
    PlatformStatus {
        platform,
        available: blocking.is_none(),
        reason: blocking.map(|c| describe(c)),
        input_unavailable: input.map(|c| describe(c)),
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use t3_devices::{Device, Frame, Input, Snapshot};

    use super::*;

    /// An Android backend with fixed devices that counts its lists.
    #[derive(Default)]
    pub struct FakeBackend {
        pub devices: Vec<Device>,
        pub lists: AtomicUsize,
    }

    impl FakeBackend {
        pub fn lists(&self) -> usize {
            self.lists.load(Ordering::SeqCst)
        }
    }

    fn unsupported<T>() -> t3_devices::Result<T> {
        Err(t3_devices::Error::Invalid("fake".into()))
    }

    #[async_trait::async_trait]
    impl DeviceBackend for FakeBackend {
        fn name(&self) -> &'static str {
            "android"
        }
        async fn readiness(&self) -> Readiness {
            Readiness {
                backend: "android",
                ready: true,
                checks: Vec::new(),
            }
        }
        async fn list(&self) -> t3_devices::Result<Vec<Device>> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            Ok(self.devices.clone())
        }
        async fn boot(&self, id: &str) -> t3_devices::Result<Device> {
            self.devices
                .iter()
                .find(|d| d.id == id)
                .cloned()
                .ok_or_else(|| t3_devices::Error::Invalid(id.into()))
        }
        async fn shutdown(&self, _: &str) -> t3_devices::Result<()> {
            Ok(())
        }
        async fn launch(&self, _: &str, _: &str) -> t3_devices::Result<()> {
            unsupported()
        }
        async fn snapshot(&self, _: &str) -> t3_devices::Result<Snapshot> {
            unsupported()
        }
        async fn input(&self, _: &str, _: &Input) -> t3_devices::Result<()> {
            unsupported()
        }
        async fn screenshot(&self, _: &str) -> t3_devices::Result<Frame> {
            unsupported()
        }
        async fn record(&self, _: &str, _: &Path, _: u32) -> t3_devices::Result<()> {
            unsupported()
        }
    }

    pub fn booted(id: &str) -> Device {
        Device {
            id: id.into(),
            name: id.into(),
            platform: Platform::Android,
            model: None,
            os_version: Some("17".into()),
            booted: true,
        }
    }

    /// A service over one fake Android backend.
    pub fn service(backend: Arc<FakeBackend>, state_dir: PathBuf) -> DeviceService {
        DeviceService::with_drivers(
            vec![Driver {
                kind: BackendKind::Android,
                backend,
                platform: None,
            }],
            state_dir,
        )
    }

    pub fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
            .block_on(future)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use t3_devices::Check;

    #[test]
    fn unknown_ids_relist_at_most_once_per_interval() {
        let backend = Arc::new(fake::FakeBackend {
            devices: vec![fake::booted("emulator-5554")],
            ..Default::default()
        });
        let dir = tempfile::tempdir().unwrap();
        let service = fake::service(backend.clone(), dir.path().to_owned());
        fake::block_on(async {
            service.ensure_listed().await;
            assert_eq!(backend.lists(), 1);
            assert!(service.locate("emulator-5554").await.is_ok());
            assert_eq!(backend.lists(), 1, "a known id lists nothing");
            for _ in 0..5 {
                assert!(matches!(
                    service.locate("nope").await,
                    Err(DeviceError::NotFound(_))
                ));
            }
            assert_eq!(backend.lists(), 2, "unknown ids relisted once");
            *lock(&service.unknown_relist) = Some(Instant::now() - UNKNOWN_RELIST_INTERVAL);
            let _ = service.locate("nope").await;
            assert_eq!(backend.lists(), 3, "and again after the interval");
        });
    }

    fn check(name: &str, level: Level) -> Check {
        Check {
            name: name.into(),
            level,
            detail: "detail".into(),
            fix: None,
        }
    }

    #[test]
    fn x86sim_labs_toggle_hides_and_closes_its_simulators() {
        let mut iphone = fake::booted("iphone");
        iphone.platform = Platform::Ios;
        let backend = Arc::new(fake::FakeBackend {
            devices: vec![iphone],
            ..Default::default()
        });
        let dir = tempfile::tempdir().unwrap();
        let service = DeviceService::with_drivers(
            vec![Driver {
                kind: BackendKind::X86Sim,
                backend,
                platform: None,
            }],
            dir.path().to_owned(),
        );
        fake::block_on(async {
            service.refresh(true).await;
            service.open("thread-1", "iphone", false).await.unwrap();
            assert_eq!(service.sessions().len(), 1);

            service.set_x86sim_enabled(false).await;
            assert!(service.devices().is_empty());
            assert!(service.sessions().is_empty(), "its sessions end");
            let ios = lock(&service.state)
                .platforms
                .iter()
                .find(|p| p.platform == Platform::Ios)
                .cloned()
                .unwrap();
            assert!(!ios.available);
            assert_eq!(ios.reason.as_deref(), Some(X86SIM_OFF));
            assert!(matches!(
                service.open("thread-1", "iphone", false).await,
                Err(DeviceError::NotFound(_))
            ));

            service.set_x86sim_enabled(true).await;
            assert_eq!(service.devices().len(), 1, "back on, listed again");
        });
    }

    #[test]
    fn x86sim_without_xcode_parts_boots_but_takes_no_input() {
        let readiness = Readiness {
            backend: "x86sim",
            ready: false,
            checks: vec![
                check("x86sim engine", Level::Ok),
                check(X86SIM_INPUT_CHECK, Level::Fail),
            ],
        };
        let status = platform_status(Platform::Ios, &readiness);
        assert!(status.available);
        assert!(status.input_unavailable.is_some());

        let readiness = Readiness {
            backend: "x86sim",
            ready: false,
            checks: vec![check("Runtimes", Level::Fail)],
        };
        let status = platform_status(Platform::Ios, &readiness);
        assert!(!status.available);
        assert_eq!(status.reason.as_deref(), Some("Runtimes: detail"));
    }
}
