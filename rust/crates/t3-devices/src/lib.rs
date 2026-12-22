//! The device layer agents use to drive simulators and emulators.
//!
//! One [`DeviceBackend`] trait covers the verbs an agent needs (boot, launch,
//! accessibility snapshot, input, screenshot, record). Backends:
//!
//! - [`X86SimBackend`]: Apple simulators on Linux through simbox's `x86sim`
//!   engine (no VM).
//! - [`AndroidBackend`]: Android emulators and phones through the SDK's `adb`
//!   and `emulator`.
//! - [`AgentDeviceBackend`]: callstack's `agent-device` CLI, for Android and
//!   for Apple simulators on macOS hosts.
//!
//! The `t3-device` binary exposes the same verbs to agents as a shell command.

mod agent_device;
mod android;
mod ax;
mod hub;
pub mod live;
pub mod pixels;
mod process;
mod x86sim;

use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

pub use agent_device::AgentDeviceBackend;
pub use android::AndroidBackend;
pub use ax::{AxNode, Rect, Snapshot};
pub use hub::FoldPosture;
pub use live::{FrameRing, LiveFrame, LiveFrames, PixelFormat, RingWriter, ring_poll_interval};
pub use x86sim::{PRESETS, Preset, X86SimBackend};

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A tool, SDK or device the call needs is missing or not set up.
    #[error("{0}")]
    Unavailable(String),
    #[error("{program} failed{}: {detail}", code.map(|c| format!(" (exit {c})")).unwrap_or_default())]
    Command {
        program: String,
        code: Option<i32>,
        detail: String,
    },
    #[error("timed out {0}")]
    Timeout(String),
    #[error("unexpected output from {program}: {detail}")]
    Parse { program: String, detail: String },
    /// The request cannot apply: unknown ref, unsupported button, bad argument.
    #[error("{0}")]
    Invalid(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "unavailable",
            Self::Command { .. } => "command_failed",
            Self::Timeout(_) => "timeout",
            Self::Parse { .. } => "invalid_payload",
            Self::Invalid(_) => "invalid_request",
            Self::Io(_) => "io",
        }
    }

    pub(crate) fn parse(program: &str, detail: impl ToString) -> Self {
        Self::Parse {
            program: program.to_owned(),
            detail: detail.to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Ios,
    Android,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Device {
    /// What every other call takes: an adb serial once booted (an AVD name
    /// before), an x86sim device name, or a simulator UDID.
    pub id: String,
    pub name: String,
    pub platform: Platform,
    pub model: Option<String>,
    pub os_version: Option<String>,
    pub booted: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Ok,
    Warn,
    Fail,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Check {
    pub name: String,
    pub level: Level,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

impl Check {
    pub(crate) fn new(name: &str, level: Level, detail: impl Into<String>) -> Self {
        Self {
            name: name.to_owned(),
            level,
            detail: detail.into(),
            fix: None,
        }
    }

    pub(crate) fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Readiness {
    pub backend: &'static str,
    /// A device can boot and be driven now.
    pub ready: bool,
    pub checks: Vec<Check>,
}

impl Readiness {
    pub(crate) fn from_checks(backend: &'static str, checks: Vec<Check>) -> Self {
        let ready = checks.iter().all(|c| c.level != Level::Fail);
        Self {
            backend,
            ready,
            checks,
        }
    }
}

/// Where an input lands: a snapshot ref (`@e3`) or a point in the coordinate
/// space the backend's snapshot frames use.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Target {
    Ref(String),
    Point { x: f64, y: f64 },
}

impl FromStr for Target {
    type Err = String;

    /// `@e3`, or `x,y`.
    fn from_str(s: &str) -> Result<Self, String> {
        if s.starts_with('@') && s.len() > 1 {
            return Ok(Self::Ref(s.to_owned()));
        }
        let parsed = s
            .split_once(',')
            .and_then(|(x, y)| Some((x.trim().parse().ok()?, y.trim().parse().ok()?)));
        match parsed {
            Some((x, y)) => Ok(Self::Point { x, y }),
            None => Err(format!(
                "expected a ref like @e3 or a point like 540,1200, got {s:?}"
            )),
        }
    }
}

/// A swipe. Directions name the way the finger moves, from mid-screen.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Swipe {
    Up,
    Down,
    Left,
    Right,
    Line {
        from: (f64, f64),
        to: (f64, f64),
        ms: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Button {
    Home,
    Back,
    AppSwitcher,
    Lock,
    VolumeUp,
    VolumeDown,
    Enter,
    /// Deletes the character before the cursor.
    Backspace,
}

impl FromStr for Button {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        Ok(match s {
            "home" => Self::Home,
            "back" => Self::Back,
            "app-switcher" => Self::AppSwitcher,
            "lock" | "power" => Self::Lock,
            "volume-up" => Self::VolumeUp,
            "volume-down" => Self::VolumeDown,
            "enter" | "return" => Self::Enter,
            "backspace" | "delete" => Self::Backspace,
            _ => {
                return Err(format!(
                    "unknown button {s:?}: home, back, app-switcher, lock, volume-up, volume-down, enter, backspace"
                ));
            }
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Input {
    Tap {
        target: Target,
    },
    /// Types into the focused field, or taps `into` first.
    Type {
        text: String,
        into: Option<Target>,
    },
    Swipe {
        swipe: Swipe,
    },
    Press {
        button: Button,
    },
}

/// What a device reports of the settings the Device panel shows (`DeviceSettings` in
/// `packages/contracts/src/device.ts`); `None` where it cannot be read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    /// `light` or `dark`.
    pub appearance: Option<&'static str>,
    /// `small`, `default`, `large` or `extra-large`.
    pub text_size: Option<&'static str>,
}

/// `textSizeFromAndroid` in `apps/server/src/device/DeviceActions.ts`.
pub fn text_size_from_android(scale: f64) -> &'static str {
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
pub fn text_size_from_ios(category: &str) -> &'static str {
    match category {
        "small" | "extra-small" | "medium" => "small",
        "large" => "default",
        "extra-extra-large" => "large",
        c if c.starts_with("accessibility") => "extra-large",
        c if c.contains("extra") => "large",
        _ => "default",
    }
}

/// A device setting agents change (agent-device's `settings`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Setting {
    /// Dark mode on or off.
    Appearance { dark: bool },
    /// A text size name (`small`, `large`, `extra-large`, ...) or the backend's own value.
    TextSize(String),
    /// Grants or revokes a permission (`camera`, `photos`, `location`, ... or a platform name).
    Permission {
        grant: bool,
        name: String,
        app: String,
    },
}

/// A still of the screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

impl Frame {
    pub fn from_png(png: Vec<u8>) -> Result<Self> {
        const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
        if png.len() < 24 || !png.starts_with(SIGNATURE) || &png[12..16] != b"IHDR" {
            return Err(Error::parse("screenshot", "not a PNG image"));
        }
        let be = |at: usize| u32::from_be_bytes([png[at], png[at + 1], png[at + 2], png[at + 3]]);
        Ok(Self {
            width: be(16),
            height: be(20),
            png,
        })
    }
}

#[async_trait]
pub trait DeviceBackend: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    /// Never fails: what is missing shows up as failed checks.
    async fn readiness(&self) -> Readiness;
    async fn list(&self) -> Result<Vec<Device>>;
    /// Boots the device if it is off and waits until it is usable. Returns the
    /// device under its authoritative id (an AVD name becomes `emulator-5554`).
    async fn boot(&self, id: &str) -> Result<Device>;
    async fn shutdown(&self, id: &str) -> Result<()>;
    /// Opens an app: an Android package (or `package/activity`) or a bundle id.
    async fn launch(&self, id: &str, app: &str) -> Result<()>;
    /// Stops the app if it runs, then opens it.
    async fn relaunch(&self, id: &str, app: &str) -> Result<()> {
        self.launch(id, app).await
    }
    /// Opens a URL (a deep link), in `app` when given and the platform can say which.
    async fn open_url(&self, id: &str, url: &str, app: Option<&str>) -> Result<()> {
        let _ = (id, url, app);
        Err(unsupported(self.name(), "opening URLs"))
    }
    /// Lets the device reach a Metro bundler on this machine's `port`.
    async fn reach_host_port(&self, id: &str, port: u16) -> Result<()> {
        let _ = (id, port);
        Ok(())
    }
    /// Installed app ids, user-installed ones where the platform tells them apart.
    async fn apps(&self, id: &str) -> Result<Vec<String>> {
        let _ = id;
        Err(unsupported(self.name(), "listing apps"))
    }
    /// Installs an `.app`, `.ipa` or `.apk`.
    async fn install(&self, id: &str, path: &Path) -> Result<()> {
        let _ = (id, path);
        Err(unsupported(self.name(), "installing apps"))
    }
    async fn settings(&self, id: &str, setting: &Setting) -> Result<()> {
        let _ = (id, setting);
        Err(unsupported(self.name(), "settings"))
    }
    /// The settings the Device panel shows; what cannot be read stays `None`.
    async fn read_settings(&self, id: &str) -> Result<Settings> {
        let _ = id;
        Ok(Settings::default())
    }
    /// Turns the device to `portrait`, `landscape_left`, `portrait_upside_down` or
    /// `landscape_right` (the panel's rotate menu).
    async fn orient(&self, id: &str, orientation: &str) -> Result<()> {
        let _ = (id, orientation);
        Err(unsupported(self.name(), "rotation"))
    }
    /// Starts recording the screen into an MP4 at `out`; [`Self::record_stop`] finishes it.
    /// The recording outlives this process: its state is kept on disk.
    async fn record_start(&self, id: &str, out: &Path) -> Result<()> {
        let _ = (id, out);
        Err(unsupported(self.name(), "record start"))
    }
    /// Stops the recording [`Self::record_start`] began and returns where it was saved.
    async fn record_stop(&self, id: &str) -> Result<PathBuf> {
        let _ = id;
        Err(unsupported(self.name(), "record stop"))
    }
    async fn snapshot(&self, id: &str) -> Result<Snapshot>;
    /// The accessibility frames the Device panel draws, as expo-device-hub answers them: the
    /// `serve-emu` snapshot for Android, serve-sim's `ax` tree for Apple.
    async fn accessibility(&self, id: &str, captured_at: &str) -> Result<serde_json::Value> {
        let _ = captured_at;
        let snapshot = self.snapshot(id).await?;
        Ok(hub::apple_accessibility(
            &snapshot,
            self.display_size(id).await?,
        ))
    }
    /// An Android foldable's posture, set first when `posture` is given.
    async fn fold(&self, id: &str, posture: Option<FoldPosture>) -> Result<serde_json::Value> {
        let _ = (id, posture);
        Err(unsupported(self.name(), "folding"))
    }
    async fn input(&self, id: &str, input: &Input) -> Result<()>;
    async fn screenshot(&self, id: &str) -> Result<Frame>;
    /// A screenshot for an agent: Apple simulators save 1x points unless `density` asks for that
    /// many pixels per point, as agent-device does; other platforms save device pixels.
    async fn screenshot_at(&self, id: &str, density: Option<u32>) -> Result<Frame> {
        let _ = density;
        self.screenshot(id).await
    }
    /// Records the screen for `secs` seconds into an MP4 at `out`.
    async fn record(&self, id: &str, out: &Path, secs: u32) -> Result<()>;
    /// The screen's size in the pixels `Target::Point` and `Swipe::Line` take.
    async fn display_size(&self, id: &str) -> Result<(u32, u32)> {
        let frame = self.screenshot(id).await?;
        Ok((frame.width, frame.height))
    }
    /// The screen as it changes, scaled to fit `max_side` pixels where the source can scale.
    /// Defaults to a screenshot poll that forwards changed images.
    async fn live(self: Arc<Self>, id: &str, _max_side: u32) -> Result<LiveFrames> {
        Ok(live::poll_screenshots(
            self,
            id.to_owned(),
            std::time::Duration::from_millis(500),
        ))
    }
    /// A shared-memory frame ring the device itself publishes (x86sim), which a viewer on this
    /// machine reads directly instead of anything [`DeviceBackend::live`] produces.
    async fn frame_ring(&self, _id: &str) -> Option<PathBuf> {
        None
    }
    /// [`DeviceBackend::boot`], reporting long steps (downloading a missing OS) as they go.
    async fn boot_with_progress(
        &self,
        id: &str,
        _progress: &(dyn Fn(String) + Send + Sync),
    ) -> Result<Device> {
        self.boot(id).await
    }
    /// A finger going down, moving, or lifting at `(x, y)` display pixels, delivered as it
    /// happens. `Ok(false)` means the device only takes whole gestures (`Input::Tap`/`Swipe`).
    async fn touch(&self, _id: &str, _phase: TouchPhase, _x: f64, _y: f64) -> Result<bool> {
        Ok(false)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
}

fn unsupported(backend: &str, what: &str) -> Error {
    Error::Invalid(format!("the {backend} backend does not support {what}"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendKind {
    X86Sim,
    Android,
    AgentDevice,
}

impl FromStr for BackendKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        match s {
            "x86sim" => Ok(Self::X86Sim),
            "android" | "adb" => Ok(Self::Android),
            "agent-device" => Ok(Self::AgentDevice),
            _ => Err(format!(
                "unknown backend {s:?}: x86sim, android, agent-device"
            )),
        }
    }
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::X86Sim => "x86sim",
            Self::Android => "android",
            Self::AgentDevice => "agent-device",
        }
    }
}

/// The backend of `kind`, configured from this host's environment.
pub fn backend(kind: BackendKind) -> Arc<dyn DeviceBackend> {
    match kind {
        BackendKind::X86Sim => Arc::new(X86SimBackend::discover()),
        BackendKind::Android => Arc::new(AndroidBackend::discover()),
        BackendKind::AgentDevice => Arc::new(AgentDeviceBackend::discover()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_targets() {
        assert_eq!("@e3".parse(), Ok(Target::Ref("@e3".into())));
        assert_eq!(
            "540, 1200".parse(),
            Ok(Target::Point {
                x: 540.0,
                y: 1200.0
            })
        );
        assert!("@".parse::<Target>().is_err());
        assert!("e3".parse::<Target>().is_err());
    }

    #[test]
    fn reads_png_size() {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&1080u32.to_be_bytes());
        png.extend_from_slice(&2400u32.to_be_bytes());
        let frame = Frame::from_png(png).unwrap();
        assert_eq!((frame.width, frame.height), (1080, 2400));
        assert!(Frame::from_png(b"GIF89a".to_vec()).is_err());
    }
}
