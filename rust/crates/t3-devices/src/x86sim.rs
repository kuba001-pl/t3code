use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;

use crate::ax::{AxNode, Rect, Snapshot, non_empty};
use crate::process::{self, command, failure, output_any, stdout};
use crate::{
    Action, ActionError, Button, Check, Device, DeviceBackend, Error, Frame, Input, Level,
    LiveFrames, Platform, Ran, Readiness, Result, Setting, Settings, Swipe, Target, live, panel,
};

const SHORT: Duration = Duration::from_secs(60);
const BOOT: Duration = Duration::from_secs(600);

/// A device model to create on first boot: `t3-device boot -d iphone-18-pro`.
/// Mirrors simbox's preset table (`simbox native presets`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preset {
    pub alias: &'static str,
    /// The model name `x86sim device create --model` takes.
    pub model: &'static str,
    pub platform: &'static str,
    /// The runtime build it needs (`x86sim runtime fetch BUILD`).
    pub runtime: &'static str,
}

const IOS: &str = "24B8117";
const WATCHOS: &str = "24S118";
const TVOS: &str = "24K150";
const VISIONOS: &str = "24N120";

macro_rules! presets {
    ($($alias:literal, $model:literal, $platform:literal, $runtime:expr;)*) => {
        &[$(Preset { alias: $alias, model: $model, platform: $platform, runtime: $runtime }),*]
    };
}

pub const PRESETS: &[Preset] = presets![
    "iphone-18-pro", "iPhone 18 Pro", "ios", IOS;
    "iphone-18-pro-max", "iPhone 18 Pro Max", "ios", IOS;
    "iphone-duo", "iPhone Duo", "ios", "24B91016s";
    "ipad-pro-13", "iPad Pro 13-inch (M5)", "ipados", IOS;
    "ipad-pro-11", "iPad Pro 11-inch (M5)", "ipados", IOS;
    "ipad-air", "iPad Air 13-inch (M4)", "ipados", IOS;
    "ipad-air-11", "iPad Air 11-inch (M4)", "ipados", IOS;
    "ipad-mini", "iPad mini (A20 Pro)", "ipados", IOS;
    "watch-ultra-4", "Apple Watch Ultra 4 (49mm)", "watchos", WATCHOS;
    "watch-12-46", "Apple Watch Series 12 (46mm)", "watchos", WATCHOS;
    "watch-12-42", "Apple Watch Series 12 (42mm)", "watchos", WATCHOS;
    "apple-tv-4k", "Apple TV 4K (4th generation)", "tvos", TVOS;
    "apple-tv-4k-1080p", "Apple TV 4K (4th generation) (at 1080p)", "tvos", TVOS;
    "apple-tv-4k-3rd", "Apple TV 4K (3rd generation)", "tvos", TVOS;
    "vision-pro", "Apple Vision Pro", "visionos", VISIONOS;
    "vision-pro-1080p", "Apple Vision Pro (at 1080p)", "visionos", VISIONOS;
];

/// A preset's OS as the device list labels it, and its runtime's download size in GB
/// (`x86sim runtime list all`).
fn runtime_info(build: &str) -> (&'static str, f32) {
    match build {
        IOS | "24B91016s" => ("iOS 27.2", 8.3),
        WATCHOS => ("watchOS 27.2", 3.9),
        TVOS => ("tvOS 27.2", 3.8),
        VISIONOS => ("visionOS 27.2", 7.7),
        _ => ("", 0.0),
    }
}

/// x86sim's installed runtimes: `<data>/x86sim/runtimes/<platform>-<version>-<build>-<arch>`.
fn runtimes_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| process::home().map(|home| home.join(".local/share")))
        .map(|data| data.join("x86sim/runtimes"))
}

/// Every device a user can open, the way Xcode lists simulators: the devices already made, then
/// each preset not made yet, which its first start creates. A preset whose runtime is not
/// installed says what starting it downloads.
fn catalog(mut devices: Vec<Device>, installed: &[String]) -> Vec<Device> {
    for preset in PRESETS {
        if devices.iter().any(|d| d.id == preset.alias) {
            continue;
        }
        let (os, gb) = runtime_info(preset.runtime);
        let os_version = if installed.iter().any(|b| b == preset.runtime) {
            os.to_owned()
        } else {
            format!("{os} ({gb} GB download)")
        };
        devices.push(Device {
            id: preset.alias.to_owned(),
            name: preset.alias.to_owned(),
            platform: Platform::Ios,
            model: Some(preset.model.to_owned()),
            os_version: Some(os_version),
            booted: false,
        });
    }
    devices
}

/// Apple simulators on Linux through simbox's zero-VM `x86sim` engine. Devices
/// are addressed by name.
pub struct X86SimBackend {
    bin: Option<PathBuf>,
    /// Where x86sim keeps installed runtimes.
    runtimes: Option<PathBuf>,
}

impl X86SimBackend {
    pub fn discover() -> Self {
        Self {
            bin: find_binary(),
            runtimes: runtimes_dir(),
        }
    }

    /// A specific `x86sim`, whose runtimes sit beside it in `runtimes/`.
    pub fn with_binary(bin: impl Into<PathBuf>) -> Self {
        let bin = bin.into();
        Self {
            runtimes: bin.parent().map(|dir| dir.join("runtimes")),
            bin: Some(bin),
        }
    }

    fn installed_builds(&self) -> Vec<String> {
        let Some(entries) = self
            .runtimes
            .as_ref()
            .and_then(|dir| std::fs::read_dir(dir).ok())
        else {
            return Vec::new();
        };
        entries
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                Some(name.split('-').nth(2)?.to_owned())
            })
            .collect()
    }

    pub fn binary(&self) -> Option<&Path> {
        self.bin.as_deref()
    }

    /// The devices `x86sim device create` has made.
    async fn created(&self) -> Result<Vec<Device>> {
        parse_devices(&self.run(&["device", "list", "--json"], SHORT).await?)
    }

    /// Downloads and installs a runtime (`x86sim runtime fetch`), reporting its newest output
    /// line (the download's progress) as it goes.
    async fn fetch_runtime(
        &self,
        build: &str,
        progress: &(dyn Fn(String) + Send + Sync),
    ) -> Result<()> {
        use tokio::io::AsyncReadExt as _;
        let bin = self
            .bin
            .as_ref()
            .ok_or_else(|| Error::Unavailable("x86sim is not installed".into()))?;
        let (os, gb) = runtime_info(build);
        progress(format!("Downloading the {os} runtime ({gb} GB)…"));
        let mut cmd = command(bin);
        if bin
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("appimage"))
        {
            cmd.arg("x86sim");
        }
        let mut child = cmd
            .args(["runtime", "fetch", build])
            .env("LC_ALL", "C")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        let mut out = child.stdout.take().expect("piped stdout");
        let mut err = child.stderr.take().expect("piped stderr");
        let mut tail = String::new();
        let (mut a, mut b) = (vec![0u8; 4096], vec![0u8; 4096]);
        let (mut out_open, mut err_open) = (true, true);
        while out_open || err_open {
            let read = tokio::select! {
                n = out.read(&mut a), if out_open => n.map(|n| (n, &a, true)),
                n = err.read(&mut b), if err_open => n.map(|n| (n, &b, false)),
            };
            let Ok((n, buf, is_out)) = read else { break };
            if n == 0 {
                if is_out {
                    out_open = false;
                } else {
                    err_open = false;
                }
                continue;
            }
            tail.push_str(&String::from_utf8_lossy(&buf[..n]));
            // Progress bars redraw with `\r`; the newest complete line is the current state.
            if let Some(line) = tail
                .split(['\r', '\n'])
                .rev()
                .skip(1)
                .map(str::trim)
                .find(|l| !l.is_empty())
            {
                progress(format!("{os} runtime: {line}"));
            }
            if tail.len() > 8192 {
                tail = tail.split_off(tail.len() - 1024);
            }
        }
        let status = child.wait().await?;
        if !status.success() {
            return Err(Error::Command {
                program: "x86sim runtime fetch".into(),
                code: status.code(),
                detail: tail
                    .trim()
                    .chars()
                    .rev()
                    .take(600)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect(),
            });
        }
        Ok(())
    }

    async fn exec(&self, args: &[&str], timeout: Duration) -> Result<Output> {
        let bin = self.bin.as_ref().ok_or_else(|| {
            Error::Unavailable(
                "x86sim is not installed: run `simbox engine install --backend x86sim` or set SIMBOX_X86SIM_BIN"
                    .into(),
            )
        })?;
        let appimage = bin
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("appimage"));
        let mut extract = appimage && !Path::new("/dev/fuse").exists();
        loop {
            let mut cmd = command(bin);
            if appimage {
                cmd.arg("x86sim");
            }
            cmd.args(args).env("LC_ALL", "C");
            // A started device outlives this server, as a simulator outlives T3's hub: keep the
            // device's processes out of our process group so stopping the server leaves it running.
            if args.first() == Some(&"start") {
                cmd.process_group(0);
            }
            if extract {
                cmd.env("APPIMAGE_EXTRACT_AND_RUN", "1");
            }
            let out = output_any(&mut cmd, timeout).await?;
            if !out.status.success() && appimage && !extract && is_fuse_error(&out) {
                extract = true;
                continue;
            }
            return Ok(out);
        }
    }

    async fn run(&self, args: &[&str], timeout: Duration) -> Result<String> {
        let out = self.exec(args, timeout).await?;
        if !out.status.success() {
            return Err(failure("x86sim", &out));
        }
        Ok(stdout(&out))
    }

    async fn on(&self, id: &str, args: &[&str], timeout: Duration) -> Result<String> {
        let mut argv = vec!["--phone", phone(id)?];
        argv.extend_from_slice(args);
        self.run(&argv, timeout).await
    }
}

#[async_trait]
impl DeviceBackend for X86SimBackend {
    fn name(&self) -> &'static str {
        "x86sim"
    }

    async fn readiness(&self) -> Readiness {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            let check = Check::new("Host", Level::Fail, "x86sim runs on Linux x86_64 only")
                .fix("On macOS use the agent-device backend with Xcode's simulators.");
            return Readiness::from_checks(self.name(), vec![check]);
        }
        let Some(bin) = &self.bin else {
            let check = Check::new("x86sim engine", Level::Fail, "not installed")
                .fix("simbox engine install --backend x86sim (or set SIMBOX_X86SIM_BIN)");
            return Readiness::from_checks(self.name(), vec![check]);
        };
        let mut checks = vec![Check::new(
            "x86sim engine",
            Level::Ok,
            bin.display().to_string(),
        )];
        // `check` exits 1 when something fails; its JSON says what.
        match self.exec(&["check", "--json"], SHORT).await {
            Ok(out) => match parse_checks(&stdout(&out)) {
                Ok(found) => checks.extend(found),
                Err(err) => checks.push(Check::new("x86sim check", Level::Fail, err.to_string())),
            },
            Err(err) => checks.push(Check::new("x86sim check", Level::Fail, err.to_string())),
        }
        Readiness::from_checks(self.name(), checks)
    }

    async fn list(&self) -> Result<Vec<Device>> {
        let created = self.created().await?;
        Ok(catalog(created, &self.installed_builds()))
    }

    async fn boot(&self, id: &str) -> Result<Device> {
        self.boot_with_progress(id, &|_| {}).await
    }

    async fn boot_with_progress(
        &self,
        id: &str,
        progress: &(dyn Fn(String) + Send + Sync),
    ) -> Result<Device> {
        let name = phone(id)?;
        let mut device = self.created().await?.into_iter().find(|d| d.id == name);
        if device.is_none() {
            let preset = PRESETS.iter().find(|p| p.alias == name).ok_or_else(|| {
                let aliases: Vec<_> = PRESETS.iter().map(|p| p.alias).collect();
                Error::Invalid(format!(
                    "no x86sim device named {name}; boot a preset to create it: {}",
                    aliases.join(", ")
                ))
            })?;
            if !self.installed_builds().iter().any(|b| b == preset.runtime) {
                self.fetch_runtime(preset.runtime, progress).await?;
            }
            progress(format!("Creating {name}…"));
            self.run(&["device", "create", "--model", preset.model, name], BOOT)
                .await?;
        }
        if !device.as_ref().is_some_and(|d| d.booted) {
            self.run(&["start", name], BOOT).await?;
        }
        let secs = BOOT.as_secs().to_string();
        self.on(name, &["wait", "home", &secs], BOOT + SHORT)
            .await?;
        device = self.list().await?.into_iter().find(|d| d.id == name);
        device.ok_or_else(|| {
            Error::parse("x86sim device list", format!("{name} vanished after boot"))
        })
    }

    async fn shutdown(&self, id: &str) -> Result<()> {
        self.run(&["stop", phone(id)?], BOOT).await.map(drop)
    }

    async fn launch(&self, id: &str, app: &str) -> Result<()> {
        self.on(id, &["launch", bundle_id(app)?], SHORT)
            .await
            .map(drop)
    }

    async fn snapshot(&self, id: &str) -> Result<Snapshot> {
        parse_snapshot(&self.on(id, &["snapshot", "--json"], SHORT).await?)
    }

    async fn input(&self, id: &str, input: &Input) -> Result<()> {
        // Device pixels are never negative, and a leading `-` would read as a flag.
        let point = |x: f64, y: f64| {
            [
                x.round().max(0.0).to_string(),
                y.round().max(0.0).to_string(),
            ]
        };
        let args: Vec<String> = match input {
            Input::Tap {
                target: Target::Ref(r),
            } => vec!["tap".into(), target_ref(r)?.to_owned()],
            Input::Tap {
                target: Target::Point { x, y },
            } => [vec!["tap".into()], point(*x, *y).to_vec()].concat(),
            Input::Type { text, into } => {
                let mut args = vec!["type".to_owned()];
                match into {
                    Some(Target::Ref(r)) => {
                        args.extend(["--into".into(), target_ref(r)?.to_owned()]);
                    }
                    Some(target @ Target::Point { .. }) => {
                        let tap = Input::Tap {
                            target: target.clone(),
                        };
                        self.input(id, &tap).await?;
                    }
                    None => {}
                }
                args.extend(["--".into(), text.clone()]);
                args
            }
            Input::Swipe { swipe } => match swipe {
                Swipe::Up => vec!["swipe".into(), "up".into()],
                Swipe::Down => vec!["swipe".into(), "down".into()],
                Swipe::Left => vec!["swipe".into(), "left".into()],
                Swipe::Right => vec!["swipe".into(), "right".into()],
                Swipe::Line { from, to, ms } => {
                    let mut args = vec!["swipe".to_owned()];
                    args.extend(point(from.0, from.1));
                    args.extend(point(to.0, to.1));
                    args.push(ms.to_string());
                    args
                }
            },
            Input::Press { button } => match button {
                Button::Home => vec!["button".into(), "home".into()],
                Button::Lock => vec!["button".into(), "lock".into()],
                Button::VolumeUp => vec!["button".into(), "volup".into()],
                Button::VolumeDown => vec!["button".into(), "voldown".into()],
                Button::Back => vec!["swipe".into(), "back".into()],
                Button::AppSwitcher => vec!["appswitcher".into()],
                Button::Enter => vec!["key".into(), "return".into()],
                Button::Backspace => vec!["key".into(), "delete".into()],
            },
        };
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.on(id, &args, SHORT).await.map(drop)
    }

    async fn screenshot(&self, id: &str) -> Result<Frame> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("screen.png");
        self.on(id, &["screenshot", &path.to_string_lossy()], SHORT)
            .await?;
        Frame::from_png(tokio::fs::read(&path).await?)
    }

    async fn record(&self, id: &str, out: &Path, secs: u32) -> Result<()> {
        let name = phone(id)?;
        let secs = secs.clamp(1, 300);
        let out = std::path::absolute(out)?;
        let out_str = out.to_string_lossy();
        let max = secs.to_string();
        self.run(&["record", name, "start", &out_str, "--max", &max], SHORT)
            .await?;
        tokio::time::sleep(Duration::from_secs(u64::from(secs))).await;
        let stopped = self.run(&["record", name, "stop"], SHORT).await;
        // `--max` may already have ended it, in which case stop has nothing to do.
        if out.exists() {
            Ok(())
        } else {
            stopped.map(drop)
        }
    }

    /// The frame ring's size: device pixels, what `tap X Y` takes.
    /// `screenshot --scale N` saves the screen N times smaller than its pixels.
    async fn screenshot_at(&self, id: &str, density: Option<u32>) -> Result<Frame> {
        let full = self.screenshot(id).await?;
        let model = self.list().await?.into_iter().find(|d| d.id == id);
        let scale = points_scale(model.and_then(|d| d.model).as_deref().unwrap_or(""));
        let divisor = match density {
            Some(d) if d >= scale => return Ok(full),
            Some(d) => scale / d.max(1),
            None => scale,
        };
        if divisor <= 1 {
            return Ok(full);
        }
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("screen.png");
        let divisor = divisor.to_string();
        let args = ["screenshot", &path.to_string_lossy(), "--scale", &divisor];
        self.on(id, &args, SHORT).await?;
        Frame::from_png(tokio::fs::read(&path).await?)
    }

    async fn relaunch(&self, id: &str, app: &str) -> Result<()> {
        let args = ["launch", "--terminate-running-process", bundle_id(app)?];
        self.on(id, &args, SHORT).await.map(drop)
    }

    async fn open_url(&self, id: &str, url: &str, _app: Option<&str>) -> Result<()> {
        self.on(id, &["openurl", target_ref(url)?], SHORT)
            .await
            .map(drop)
    }

    async fn apps(&self, id: &str) -> Result<Vec<String>> {
        parse_apps(&self.on(id, &["listapps", "--json"], SHORT).await?)
    }

    async fn install(&self, id: &str, path: &Path) -> Result<()> {
        let path = std::path::absolute(path)?;
        self.on(id, &["install", &path.to_string_lossy()], BOOT)
            .await
            .map(drop)
    }

    async fn settings(&self, id: &str, setting: &Setting) -> Result<()> {
        let args: Vec<&str> = match setting {
            Setting::Appearance { dark } => {
                vec!["ui", "appearance", if *dark { "dark" } else { "light" }]
            }
            Setting::TextSize(size) => vec!["ui", "content_size", ios_content_size(size)?],
            Setting::Permission { grant, name, app } => vec![
                "privacy",
                if *grant { "grant" } else { "revoke" },
                target_ref(name)?,
                bundle_id(app)?,
            ],
        };
        self.on(id, &args, SHORT).await.map(drop)
    }

    async fn read_settings(&self, id: &str) -> Settings {
        let read =
            |option: &'static str| async move { self.on(id, &["ui", option], SHORT).await.ok() };
        let (appearance, size, contrast, motion, transparency) = tokio::join!(
            read("appearance"),
            read("content_size"),
            read("increase_contrast"),
            read("reduce_motion"),
            read("reduce_transparency"),
        );
        panel::apple_settings(|option| match option {
            "appearance" => appearance.clone(),
            "content_size" => size.clone(),
            "increase_contrast" => contrast.clone(),
            "reduce_motion" => motion.clone(),
            _ => transparency.clone(),
        })
    }

    async fn perform(&self, id: &str, action: &Action) -> Result<(), ActionError> {
        action.require_support(Platform::Ios)?;
        let call = panel::simctl(action, true)?;
        let not_run = |error: Error| ActionError::Failed {
            operation: call.operation,
            ran: Ran {
                stdout: String::new(),
                stderr: error.to_string(),
                code: 127,
            },
        };
        let mut words = vec!["--phone", phone(id).map_err(not_run)?, call.verb];
        words.extend(call.rest.iter().map(String::as_str));
        let mut payload = None;
        if let Some(text) = &call.stdin {
            let file = tempfile::NamedTempFile::new().map_err(|error| not_run(error.into()))?;
            std::fs::write(file.path(), text).map_err(|error| not_run(error.into()))?;
            words.pop();
            payload = Some(file);
        }
        let path = payload.as_ref().map(|file| file.path().to_string_lossy());
        words.extend(path.as_deref());
        let output = self.exec(&words, SHORT).await.map_err(not_run)?;
        panel::succeeded(call.operation, output.into()).map(drop)
    }

    async fn record_start(&self, id: &str, out: &Path) -> Result<()> {
        let name = phone(id)?;
        let out = std::path::absolute(out)?;
        let out_str = out.to_string_lossy();
        self.run(&["record", name, "start", &out_str, "--max", "300"], SHORT)
            .await?;
        let dir = process::state_dir().join("x86sim");
        let state = dir.join(format!("{name}.recording"));
        process::write_state_atomically(&dir, &state, out_str.as_bytes())?;
        Ok(())
    }

    async fn record_stop(&self, id: &str) -> Result<PathBuf> {
        let name = phone(id)?;
        let state = process::state_dir()
            .join("x86sim")
            .join(format!("{name}.recording"));
        let out = std::fs::read_to_string(&state).ok().map(PathBuf::from);
        let stopped = self.run(&["record", name, "stop"], SHORT).await;
        let _ = std::fs::remove_file(&state);
        match out {
            Some(out) if out.exists() => Ok(out),
            Some(out) => stopped.map(|_| out),
            None => stopped.and(Err(Error::Invalid(
                "no recording is running; run record start first".into(),
            ))),
        }
    }

    async fn display_size(&self, id: &str) -> Result<(u32, u32)> {
        let path = self.ring(id).await?;
        live::ring_size(&path)
            .ok_or_else(|| Error::Unavailable(format!("{id} is not running; boot it first")))
    }

    /// The device's shared-memory frame ring; x86sim does not scale it.
    async fn live(self: Arc<Self>, id: &str, _max_side: u32) -> Result<LiveFrames> {
        Ok(live::follow_ring(self.ring(id).await?))
    }

    async fn frame_ring(&self, id: &str) -> Option<PathBuf> {
        self.ring(id).await.ok()
    }
}

impl X86SimBackend {
    async fn ring(&self, id: &str) -> Result<PathBuf> {
        let name = phone(id)?;
        let list = self.run(&["device", "list", "--json"], SHORT).await?;
        ring_path(&list, name)
    }
}

/// `/dev/shm/x86sim-<folder without "device-">-simfb.ring`, as x86sim's launcher names it.
fn ring_path(device_list: &str, name: &str) -> Result<PathBuf> {
    let doc = json("x86sim device list", device_list)?;
    let folder = doc
        .get("phones")
        .and_then(Value::as_array)
        .and_then(|phones| {
            phones
                .iter()
                .find(|p| p.get("name").and_then(Value::as_str) == Some(name))
        })
        .and_then(|p| p.get("path").and_then(Value::as_str))
        .and_then(|path| Path::new(path).file_name()?.to_str().map(str::to_owned))
        .ok_or_else(|| Error::Invalid(format!("no x86sim device named {name}")))?;
    let folder = folder.strip_prefix("device-").unwrap_or(&folder);
    Ok(PathBuf::from(format!(
        "/dev/shm/x86sim-{folder}-simfb.ring"
    )))
}

/// x86sim device names: `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`.
/// An app's bundle id (`com.example.app`); anything else could be read as a launch flag.
fn bundle_id(app: &str) -> Result<&str> {
    let valid = app.starts_with(|c: char| c.is_ascii_alphanumeric())
        && app
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if valid {
        Ok(app)
    } else {
        Err(Error::Invalid(format!("{app:?} is not a bundle id")))
    }
}

/// An element target (`@e3` or a label); never one that looks like a flag.
/// The panel's text sizes as Dynamic Type sizes (`IOS_TEXT_SIZES` in `DeviceActions.ts`); other
/// values pass through to `x86sim ui content_size`.
fn ios_content_size(size: &str) -> Result<&str> {
    Ok(match size {
        "small" => "small",
        "default" => "large",
        "large" => "extra-extra-large",
        "extra-large" => "accessibility-large",
        other => target_ref(other)?,
    })
}

fn target_ref(target: &str) -> Result<&str> {
    if target.is_empty() || target.starts_with('-') {
        return Err(Error::Invalid(format!("invalid target {target:?}")));
    }
    Ok(target)
}

fn phone(id: &str) -> Result<&str> {
    let valid = id.len() <= 64
        && id.starts_with(|c: char| c.is_ascii_alphanumeric())
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if valid {
        Ok(id)
    } else {
        Err(Error::Invalid(format!(
            "{id:?} is not an x86sim device name"
        )))
    }
}

fn is_fuse_error(out: &Output) -> bool {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    )
    .to_lowercase();
    [
        "libfuse.so.2",
        "appimages require fuse",
        "cannot mount appimage",
    ]
    .iter()
    .any(|needle| text.contains(needle))
}

/// `$SIMBOX_X86SIM_BIN` (authoritative when set), simbox's managed engine,
/// `x86sim` on `PATH`, then the launcher's own AppImage.
fn find_binary() -> Option<PathBuf> {
    if let Some(bin) = std::env::var_os("SIMBOX_X86SIM_BIN").filter(|v| !v.is_empty()) {
        let bin = PathBuf::from(bin);
        return process::is_executable(&bin).then_some(bin);
    }
    let simbox_home = std::env::var_os("SIMBOX_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(process::data_home()?.join("simbox")));
    let current = simbox_home.map(|h| h.join("engine/x86sim/current"));
    current
        .iter()
        .flat_map(|dir| [dir.join("x86sim.AppImage"), dir.join("x86sim")])
        .find(|p| process::is_executable(p))
        .or_else(|| process::which("x86sim"))
        .or_else(|| {
            Some(process::data_home()?.join("x86sim/x86sim.AppImage"))
                .filter(|p| process::is_executable(p))
        })
}

fn json(program: &str, text: &str) -> Result<Value> {
    serde_json::from_str(text).map_err(|e| Error::parse(program, e))
}

fn str_field(v: &Value, key: &str) -> Option<String> {
    non_empty(v.get(key).and_then(Value::as_str))
}

/// `x86sim check --json`: `{schema: 1, ready, checks: [{name, level, detail, fix?}]}`.
fn parse_checks(text: &str) -> Result<Vec<Check>> {
    let doc = json("x86sim check", text)?;
    let checks = doc
        .get("checks")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::parse("x86sim check", "no checks"))?;
    Ok(checks
        .iter()
        .map(|c| Check {
            name: str_field(c, "name").unwrap_or_default(),
            level: match c.get("level").and_then(Value::as_str) {
                Some("ok") => Level::Ok,
                Some("warn") => Level::Warn,
                _ => Level::Fail,
            },
            detail: str_field(c, "detail").unwrap_or_default(),
            fix: str_field(c, "fix"),
        })
        .collect())
}

/// `x86sim device list --json`: `{schema: 1, phones: [{id, name, model, os, state, ...}]}`.
fn parse_devices(text: &str) -> Result<Vec<Device>> {
    let doc = json("x86sim device list", text)?;
    if doc.get("schema").and_then(Value::as_u64) != Some(1) {
        return Err(Error::parse("x86sim device list", "unsupported schema"));
    }
    let phones = doc
        .get("phones")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::parse("x86sim device list", "no phones"))?;
    Ok(phones
        .iter()
        .filter_map(|p| {
            let name = str_field(p, "name")?;
            Some(Device {
                id: name.clone(),
                name,
                platform: Platform::Ios,
                model: str_field(p, "model"),
                os_version: str_field(p, "os"),
                booted: p.get("state").and_then(Value::as_str) == Some("running"),
            })
        })
        .collect())
}

/// `x86sim --phone N snapshot --json`: `{schema: 1, front: [bundle], elements:
/// [{ref: "e7", role, label, value, id, frame: [x, y, w, h]}]}`, flat. x86sim
/// keeps refs stable across snapshots and `tap @e7` takes them back.
fn parse_snapshot(text: &str) -> Result<Snapshot> {
    let doc = json("x86sim snapshot", text)?;
    let elements = doc
        .get("elements")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::parse("x86sim snapshot", "no elements"))?;
    let nodes = elements
        .iter()
        .filter_map(|e| {
            Some(AxNode {
                reference: format!("@{}", str_field(e, "ref")?.trim_start_matches('@')),
                role: str_field(e, "role").unwrap_or_else(|| "element".into()),
                label: str_field(e, "label"),
                value: str_field(e, "value"),
                id: str_field(e, "id"),
                frame: e.get("frame").and_then(parse_frame),
                flags: e
                    .get("states")
                    .and_then(Value::as_array)
                    .map(|s| s.iter().filter_map(|v| non_empty(v.as_str())).collect())
                    .unwrap_or_default(),
                children: Vec::new(),
            })
        })
        .collect();
    Ok(Snapshot {
        app: doc
            .get("front")
            .and_then(Value::as_array)
            .and_then(|front| non_empty(front.first()?.as_str())),
        nodes,
    })
}

/// `[x, y, w, h]` or `{x, y, width|w, height|h}`, in points.
/// Pixels per point of a device model's screen, as Apple's simulator renders it.
fn points_scale(model: &str) -> u32 {
    if model.starts_with("iPhone") {
        3
    } else if model.contains("(at 1080p)") {
        1
    } else {
        2
    }
}

/// `listapps --json`: an array of apps, or an object holding one, each with a bundle id.
fn parse_apps(text: &str) -> Result<Vec<String>> {
    let doc = json("x86sim listapps", text)?;
    let list = match &doc {
        Value::Array(list) => list,
        Value::Object(o) => o
            .get("apps")
            .and_then(Value::as_array)
            .ok_or_else(|| Error::parse("x86sim listapps", "no apps"))?,
        _ => return Err(Error::parse("x86sim listapps", "not a list")),
    };
    let mut apps: Vec<String> = list
        .iter()
        .filter_map(|app| match app {
            Value::String(id) => Some(id.clone()),
            app => [
                "bundle_id",
                "bundleId",
                "bundle",
                "id",
                "CFBundleIdentifier",
            ]
            .iter()
            .find_map(|key| str_field(app, key)),
        })
        .collect();
    apps.sort();
    Ok(apps)
}

fn parse_frame(v: &Value) -> Option<Rect> {
    let n = |v: Option<&Value>| v.and_then(Value::as_f64);
    let [x, y, width, height] = match v {
        Value::Array(a) if a.len() == 4 => [n(a.first()), n(a.get(1)), n(a.get(2)), n(a.get(3))],
        Value::Object(o) => [
            n(o.get("x")),
            n(o.get("y")),
            n(o.get("width").or(o.get("w"))),
            n(o.get("height").or(o.get("h"))),
        ],
        _ => return None,
    };
    Some(Rect {
        x: x?,
        y: y?,
        width: width?,
        height: height?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_every_preset_beside_the_made_devices() {
        let made = Device {
            id: "ipad-pro-11".into(),
            name: "ipad-pro-11".into(),
            platform: Platform::Ios,
            model: Some("iPad Pro 11-inch (M5)".into()),
            os_version: Some("iOS 27.2".into()),
            booted: true,
        };
        let all = catalog(vec![made.clone()], &[IOS.to_owned()]);
        assert_eq!(all.len(), PRESETS.len());
        assert_eq!(all[0], made);
        let find = |id: &str| all.iter().find(|d| d.id == id).unwrap();
        assert_eq!(find("ipad-mini").os_version.as_deref(), Some("iOS 27.2"));
        assert!(!find("ipad-mini").booted);
        assert_eq!(
            find("watch-ultra-4").os_version.as_deref(),
            Some("watchOS 27.2 (3.9 GB download)")
        );
        assert_eq!(
            find("vision-pro").model.as_deref(),
            Some("Apple Vision Pro")
        );
    }

    #[test]
    fn flag_like_values_never_reach_x86sim() {
        assert!(bundle_id("com.apple.Preferences").is_ok());
        assert!(bundle_id("--console").is_err());
        assert!(bundle_id("com.x y").is_err());
        assert!(target_ref("@e3").is_ok());
        assert!(target_ref("-w").is_err());
    }

    #[test]
    fn validates_device_names() {
        assert!(phone("iphone-18-pro").is_ok());
        assert!(phone("QA_1.2").is_ok());
        assert!(phone("-rf").is_err());
        assert!(phone("a b").is_err());
        assert!(phone("").is_err());
    }

    #[test]
    fn parses_real_check_output() {
        let checks = parse_checks(include_str!("../tests/fixtures/x86sim/check.json")).unwrap();
        let parts = checks
            .iter()
            .find(|c| c.name == "Apple's simulator parts")
            .unwrap();
        assert_eq!(parts.level, Level::Fail);
        assert!(parts.fix.as_deref().unwrap().contains("Xcode.xip"));
        assert_eq!(
            checks.iter().find(|c| c.name == "Darling").unwrap().level,
            Level::Ok
        );
    }

    #[test]
    fn parses_frames_either_way() {
        let rect = Rect {
            x: 1.0,
            y: 2.0,
            width: 3.0,
            height: 4.0,
        };
        assert_eq!(parse_frame(&serde_json::json!([1, 2, 3, 4])), Some(rect));
        assert_eq!(
            parse_frame(&serde_json::json!({"x": 1, "y": 2, "w": 3, "h": 4})),
            Some(rect)
        );
        assert_eq!(parse_frame(&serde_json::json!([1, 2])), None);
    }

    #[test]
    fn presets_cover_every_apple_platform() {
        for platform in ["ios", "ipados", "watchos", "tvos", "visionos"] {
            assert!(PRESETS.iter().any(|p| p.platform == platform), "{platform}");
        }
    }
}
