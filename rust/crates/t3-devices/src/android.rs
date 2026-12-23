use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use tokio::process::Command;

use crate::ax::{AxNode, Rect, Snapshot, non_empty};
use crate::process::{self, command, output, stdout};
use crate::{
    Action, ActionError, Button, Check, Device, DeviceBackend, Error, Frame, Input, Level,
    LiveFrames, Platform, Ran, Readiness, Result, Setting, Settings, Swipe, Target, TouchPhase,
    live, panel,
};

const SHORT: Duration = Duration::from_secs(30);
const BOOT_TIMEOUT: Duration = Duration::from_secs(300);
const LONG: Duration = Duration::from_secs(300);

/// Android emulators and phones through the SDK's `adb` and `emulator`.
pub struct AndroidBackend {
    sdk: Option<PathBuf>,
    state_dir: PathBuf,
    /// The live touch connection to the emulator last touched, by serial.
    touch: tokio::sync::Mutex<Option<(String, live::EmulatorTouch)>>,
}

impl AndroidBackend {
    pub fn discover() -> Self {
        Self {
            sdk: find_sdk(),
            state_dir: process::state_dir().join("android"),
            touch: tokio::sync::Mutex::new(None),
        }
    }

    pub fn sdk(&self) -> Option<&Path> {
        self.sdk.as_deref()
    }

    /// `<sdk>/<dir>/<name>`, else `name` on `PATH`.
    pub(crate) fn tool(&self, dir: &str, name: &str) -> Option<PathBuf> {
        self.sdk
            .as_ref()
            .map(|sdk| {
                sdk.join(dir)
                    .join(format!("{name}{}", std::env::consts::EXE_SUFFIX))
            })
            .filter(|p| process::is_executable(p))
            .or_else(|| process::which(name))
    }

    pub(crate) fn adb(&self) -> Result<Command> {
        let adb = self.tool("platform-tools", "adb").ok_or_else(|| {
            Error::Unavailable(
                "Android Platform-Tools (adb) not found. Install them with sdkmanager or set ANDROID_HOME."
                    .into(),
            )
        })?;
        Ok(command(adb))
    }

    async fn adb_out(
        &self,
        serial: Option<&str>,
        args: &[&str],
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let mut cmd = self.adb()?;
        if let Some(serial) = serial {
            cmd.args(["-s", serial]);
        }
        Ok(output(cmd.args(args), timeout).await?.stdout)
    }

    async fn shell(&self, serial: &str, script: &str) -> Result<String> {
        let out = self
            .adb_out(Some(serial), &["shell", script], SHORT)
            .await?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    async fn panel_adb(
        &self,
        serial: &str,
        operation: &'static str,
        words: &[&str],
    ) -> Result<String, ActionError> {
        let mut adb = self
            .adb()
            .map_err(|error| could_not_start(operation, &error))?;
        adb.args(["-s", serial]).args(words);
        panel::succeeded(operation, panel::run(adb, None).await)
    }

    async fn panel_shell(
        &self,
        serial: &str,
        operation: &'static str,
        words: &[&str],
    ) -> Result<String, ActionError> {
        let words: Vec<String> = words.iter().map(|word| panel::android_word(word)).collect();
        let mut arguments = vec!["shell"];
        arguments.extend(words.iter().map(String::as_str));
        self.panel_adb(serial, operation, &arguments).await
    }

    async fn serials(&self) -> Result<Vec<String>> {
        let out = self.adb_out(None, &["devices"], SHORT).await?;
        Ok(String::from_utf8_lossy(&out)
            .lines()
            .skip(1)
            .filter_map(
                |line| match line.split_whitespace().collect::<Vec<_>>()[..] {
                    [serial, "device"] => Some(serial.to_owned()),
                    _ => None,
                },
            )
            .collect())
    }

    async fn avd_name(&self, serial: &str) -> Option<String> {
        if !serial.starts_with("emulator-") {
            return None;
        }
        let out = self
            .adb_out(Some(serial), &["emu", "avd", "name"], SHORT)
            .await
            .ok()?;
        non_empty(String::from_utf8_lossy(&out).lines().next())
    }

    async fn avds(&self) -> Result<Vec<String>> {
        let Some(emulator) = self.tool("emulator", "emulator") else {
            return Ok(Vec::new());
        };
        let out = output(command(emulator).arg("-list-avds"), SHORT).await?;
        Ok(stdout(&out)
            .lines()
            .map(str::trim)
            // The emulator prints INFO/WARNING lines to stdout too.
            .filter(|l| !l.is_empty() && !l.contains(' '))
            .map(str::to_owned)
            .collect())
    }

    /// The adb serial for a running device named by serial or AVD name.
    async fn serial(&self, id: &str) -> Result<String> {
        let serials = self.serials().await?;
        if serials.iter().any(|s| s == id) {
            return Ok(id.to_owned());
        }
        for serial in serials {
            if self.avd_name(&serial).await.as_deref() == Some(id) {
                return Ok(serial);
            }
        }
        Err(Error::Invalid(format!(
            "{id} is not running; boot it first"
        )))
    }

    async fn running(&self, serial: &str) -> Result<Device> {
        let props = self
            .shell(
                serial,
                "getprop ro.build.version.release; getprop ro.product.model; \
                 getprop ro.product.manufacturer",
            )
            .await?;
        let mut props = props.lines();
        let os_version = non_empty(props.next());
        let model = non_empty(props.next());
        let manufacturer = non_empty(props.next());
        let name = match (self.avd_name(serial).await, &model, manufacturer) {
            (Some(avd), _, _) => avd,
            (None, Some(model), Some(manufacturer)) => format!("{manufacturer} {model}"),
            (None, Some(model), None) => model.clone(),
            (None, None, _) => serial.to_owned(),
        };
        Ok(Device {
            id: serial.to_owned(),
            name,
            platform: Platform::Android,
            model,
            os_version,
            booted: true,
        })
    }

    async fn wait_booted(
        &self,
        serial: &str,
        emulator: Option<&mut std::process::Child>,
        log: &Path,
    ) -> Result<()> {
        let deadline = Instant::now() + BOOT_TIMEOUT;
        let mut emulator = emulator;
        loop {
            if let Some(child) = emulator.as_deref_mut()
                && let Some(status) = child.try_wait()?
            {
                return Err(Error::Command {
                    program: "emulator".into(),
                    code: status.code(),
                    detail: log_tail(log),
                });
            }
            let booted = self
                .adb_out(
                    Some(serial),
                    &["shell", "getprop", "sys.boot_completed"],
                    SHORT,
                )
                .await
                .is_ok_and(|out| out.trim_ascii() == b"1");
            if booted {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(Error::Timeout(format!("waiting for {serial} to boot")));
            }
            tokio::time::sleep(Duration::from_millis(1500)).await;
        }
    }

    fn recording_path(&self, serial: &str) -> PathBuf {
        self.state_dir
            .join(format!("{}.recording.json", sanitize(serial)))
    }

    fn snapshot_path(&self, serial: &str) -> PathBuf {
        self.state_dir
            .join(format!("{}.snapshot.json", sanitize(serial)))
    }

    async fn point(&self, serial: &str, target: &Target) -> Result<(f64, f64)> {
        let reference = match target {
            Target::Point { x, y } => return Ok((*x, *y)),
            Target::Ref(reference) => reference,
        };
        let stale = || {
            Error::Invalid(format!(
                "{reference} is not in the last snapshot of {serial}; take a new snapshot"
            ))
        };
        let saved = tokio::fs::read(self.snapshot_path(serial))
            .await
            .map_err(|_| stale())?;
        let snapshot: Snapshot = serde_json::from_slice(&saved).map_err(|_| stale())?;
        let node = snapshot.find(reference).ok_or_else(stale)?;
        let frame = node
            .frame
            .ok_or_else(|| Error::Invalid(format!("{reference} has no frame")))?;
        Ok(frame.center())
    }

    /// The screen in its current orientation: `dumpsys window displays` gives the rotated size
    /// (`cur=2400x1080` in landscape), which `input tap` coordinates follow; `wm size` gives
    /// the portrait one whatever the rotation.
    async fn screen_size(&self, serial: &str) -> Result<(f64, f64)> {
        let current = self
            .shell(
                serial,
                "dumpsys window displays | grep -o 'cur=[0-9]*x[0-9]*'",
            )
            .await
            .ok()
            .and_then(|out| parse_current_size(&out));
        if let Some(size) = current {
            return Ok(size);
        }
        let out = self.shell(serial, "wm size").await?;
        // "Override size" (when set) follows "Physical size" and wins.
        out.lines()
            .rev()
            .find_map(|l| {
                let (w, h) = l.split_once(':')?.1.trim().split_once('x')?;
                Some((w.parse().ok()?, h.parse().ok()?))
            })
            .ok_or_else(|| Error::parse("wm size", out.trim()))
    }

    /// Android's display rotation in quarter turns (`ROTATION_90` is 1).
    async fn display_rotation(&self, serial: &str) -> Option<u32> {
        let out = self
            .shell(
                serial,
                "dumpsys display | grep -o 'mCurrentOrientation=[0-3]'",
            )
            .await
            .ok()?;
        parse_rotation(&out)
    }

    /// Keeps `display` at the display's rotation while the screen changes: a rotation always
    /// repaints, so it is read a moment after images arrive and never while the screen is still.
    fn follow_rotation(
        self: Arc<Self>,
        serial: String,
        display: tokio::sync::watch::Sender<u32>,
        activity: Arc<tokio::sync::Notify>,
    ) -> impl Future<Output = ()> + Send + 'static {
        const SETTLE: Duration = Duration::from_millis(600);
        async move {
            loop {
                tokio::select! {
                    () = activity.notified() => {}
                    () = display.closed() => return,
                }
                tokio::time::sleep(SETTLE).await;
                if let Some(rotation) = self.display_rotation(&serial).await {
                    display.send_if_modified(|current| {
                        let changed = *current != rotation;
                        *current = rotation;
                        changed
                    });
                }
            }
        }
    }

    async fn tap(&self, serial: &str, (x, y): (f64, f64)) -> Result<()> {
        self.shell(serial, &format!("input tap {} {}", x.round(), y.round()))
            .await?;
        Ok(())
    }
}

#[async_trait]
impl DeviceBackend for AndroidBackend {
    fn name(&self) -> &'static str {
        "android"
    }

    async fn readiness(&self) -> Readiness {
        let mut checks = Vec::new();
        checks.push(match &self.sdk {
            Some(sdk) => Check::new("Android SDK", Level::Ok, sdk.display().to_string()),
            None => Check::new("Android SDK", Level::Warn, "not found")
                .fix("Install Android Studio or the command-line tools, or set ANDROID_HOME."),
        });
        checks.push(match self.tool("platform-tools", "adb") {
            Some(adb) => Check::new("Platform-Tools", Level::Ok, adb.display().to_string()),
            None => Check::new("Platform-Tools", Level::Fail, "adb not found")
                .fix("sdkmanager platform-tools"),
        });
        checks.push(match self.tool("emulator", "emulator") {
            Some(emulator) => Check::new("Emulator", Level::Ok, emulator.display().to_string()),
            None => Check::new(
                "Emulator",
                Level::Warn,
                "not installed: physical devices only",
            )
            .fix("sdkmanager emulator"),
        });
        checks.push(match self.avds().await {
            Ok(avds) if !avds.is_empty() => Check::new("AVDs", Level::Ok, avds.join(", ")),
            Ok(_) => Check::new("AVDs", Level::Warn, "none").fix(
                "sdkmanager \"system-images;android-37.0;google_apis;x86_64\", then avdmanager create avd -n NAME -k <that image>",
            ),
            Err(err) => Check::new("AVDs", Level::Warn, err.to_string()),
        });
        if cfg!(target_os = "linux") {
            let kvm = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/kvm");
            checks.push(match kvm {
                Ok(_) => Check::new("KVM", Level::Ok, "/dev/kvm is accessible"),
                Err(err) => Check::new("KVM", Level::Warn, format!("/dev/kvm: {err}"))
                    .fix("Add yourself to the kvm group; without it the emulator is very slow."),
            });
        }
        Readiness::from_checks(self.name(), checks)
    }

    async fn list(&self) -> Result<Vec<Device>> {
        let mut devices = Vec::new();
        for serial in self.serials().await? {
            devices.push(self.running(&serial).await?);
        }
        for avd in self.avds().await? {
            if !devices.iter().any(|d| d.name == avd) {
                devices.push(Device {
                    id: avd.clone(),
                    name: avd,
                    platform: Platform::Android,
                    model: None,
                    os_version: None,
                    booted: false,
                });
            }
        }
        Ok(devices)
    }

    async fn boot(&self, id: &str) -> Result<Device> {
        process::create_private_dir(&self.state_dir)?;
        let log = self
            .state_dir
            .join(format!("emulator-{}.log", sanitize(id)));
        if let Ok(serial) = self.serial(id).await {
            self.wait_booted(&serial, None, &log).await?;
            return self.running(&serial).await;
        }
        let emulator = self.tool("emulator", "emulator").ok_or_else(|| {
            Error::Unavailable("The Android Emulator is not installed: sdkmanager emulator".into())
        })?;
        let avds = self.avds().await?;
        if !avds.iter().any(|a| a == id) {
            return Err(Error::Invalid(format!(
                "no AVD named {id} (have: {})",
                avds.join(", ")
            )));
        }
        let taken = self.serials().await?;
        let port = (5554..=5682)
            .step_by(2)
            .find(|p| {
                !taken.contains(&format!("emulator-{p}"))
                    && std::net::TcpListener::bind(("127.0.0.1", *p)).is_ok()
                    && std::net::TcpListener::bind(("127.0.0.1", p + 1)).is_ok()
            })
            .ok_or_else(|| Error::Unavailable("no free emulator console port".into()))?;
        // Headless, the emulator's "auto" renderer is software (8-14 fps here); the host GPU, as
        // Android Studio's embedded emulator uses, renders 60. An AVD that names a renderer keeps
        // it, and a host GPU that fails to start falls back to the AVD's own choice.
        let gpus: &[Option<&str>] = if avd_gpu_mode(id).is_none_or(|m| m == "auto") {
            &[Some("host"), None]
        } else {
            &[None]
        };
        let serial = format!("emulator-{port}");
        let mut last_error = None;
        let mut booted = None;
        for gpu in gpus {
            let log_file = std::fs::File::create(&log)?;
            let mut cmd = std::process::Command::new(&emulator);
            // gRPC (loopback, token-guarded) streams the screen as it changes; see `live.rs`.
            let grpc_port = (port + 3000).to_string();
            cmd.args([
                "-avd",
                id,
                "-port",
                &port.to_string(),
                "-no-window",
                "-no-audio",
                "-no-boot-anim",
                "-grpc",
                &grpc_port,
                "-grpc-use-token",
            ])
            .stdin(std::process::Stdio::null())
            .stdout(log_file.try_clone()?)
            .stderr(log_file);
            if let Some(gpu) = gpu {
                cmd.args(["-gpu", gpu]);
            }
            if let Some(sdk) = &self.sdk {
                cmd.env("ANDROID_HOME", sdk).env("ANDROID_SDK_ROOT", sdk);
            }
            // The emulator outlives this call (and the t3-device process), so keep
            // it out of our process group: a Ctrl-C here must not kill the device.
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
            let mut child = cmd.spawn()?;
            match self.wait_booted(&serial, Some(&mut child), &log).await {
                Ok(()) => {
                    booted = Some(child);
                    break;
                }
                Err(error) => {
                    // Don't leave a half-booted headless emulator holding its port.
                    let _ = child.kill();
                    let _ = child.wait();
                    last_error = Some(error);
                }
            }
        }
        let Some(mut child) = booted else {
            return Err(last_error
                .unwrap_or_else(|| Error::Unavailable("the emulator did not start".into())));
        };
        // The emulator outlives this call; reap it when it exits so a long-lived host (the
        // desktop app) never collects zombies.
        std::thread::spawn(move || child.wait());
        self.running(&serial).await
    }

    async fn shutdown(&self, id: &str) -> Result<()> {
        let serial = self.serial(id).await?;
        self.adb_out(Some(&serial), &["emu", "kill"], SHORT).await?;
        let deadline = Instant::now() + SHORT;
        while self.serials().await?.contains(&serial) {
            if Instant::now() > deadline {
                return Err(Error::Timeout(format!("waiting for {serial} to shut down")));
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        Ok(())
    }

    async fn launch(&self, id: &str, app: &str) -> Result<()> {
        let serial = self.serial(id).await?;
        let quoted = shell_quote(app);
        let script = if app.contains('/') {
            format!("am start -W -n {quoted}")
        } else {
            format!("monkey -p {quoted} -c android.intent.category.LAUNCHER 1")
        };
        let out = self.shell(&serial, &script).await?;
        if out.contains("No activities found") || out.contains("Error:") || out.contains("aborted")
        {
            return Err(Error::Command {
                program: "adb shell".into(),
                code: None,
                detail: out.trim().to_owned(),
            });
        }
        Ok(())
    }

    async fn snapshot(&self, id: &str) -> Result<Snapshot> {
        let serial = self.serial(id).await?;
        let dump = |s: String| async move {
            let out = self
                .adb_out(
                    Some(&s),
                    &["exec-out", "uiautomator", "dump", "/dev/tty"],
                    SHORT,
                )
                .await?;
            Ok::<_, Error>(String::from_utf8_lossy(&out).into_owned())
        };
        // uiautomator gives up while the screen animates ("could not get idle state").
        let mut xml = dump(serial.clone()).await?;
        if !xml.contains("</hierarchy>") {
            tokio::time::sleep(Duration::from_millis(500)).await;
            xml = dump(serial.clone()).await?;
        }
        let snapshot = parse_uiautomator(&xml)?;
        let json = serde_json::to_vec(&snapshot).map_err(|e| Error::Io(e.into()))?;
        process::write_state_atomically(&self.state_dir, &self.snapshot_path(&serial), &json)?;
        Ok(snapshot)
    }

    async fn input(&self, id: &str, input: &Input) -> Result<()> {
        let serial = self.serial(id).await?;
        match input {
            Input::Tap { target } => {
                let point = self.point(&serial, target).await?;
                self.tap(&serial, point).await?;
            }
            Input::Type { text, into } => {
                if !text.is_ascii() {
                    return Err(Error::Invalid(
                        "adb input text takes ASCII only; use the agent-device backend for other text".into(),
                    ));
                }
                if let Some(target) = into {
                    let point = self.point(&serial, target).await?;
                    self.tap(&serial, point).await?;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
                let escaped = shell_quote(&text.replace(' ', "%s"));
                self.shell(&serial, &format!("input text {escaped}"))
                    .await?;
            }
            Input::Swipe { swipe } => {
                let ((x1, y1), (x2, y2), ms) = match swipe {
                    Swipe::Line { from, to, ms } => (*from, *to, *ms),
                    direction => {
                        let (w, h) = self.screen_size(&serial).await?;
                        let (cx, cy) = (w / 2.0, h / 2.0);
                        let (dx, dy) = (w * 0.3, h * 0.25);
                        let (from, to) = match direction {
                            Swipe::Up => ((cx, cy + dy), (cx, cy - dy)),
                            Swipe::Down => ((cx, cy - dy), (cx, cy + dy)),
                            Swipe::Left => ((cx + dx, cy), (cx - dx, cy)),
                            _ => ((cx - dx, cy), (cx + dx, cy)),
                        };
                        (from, to, 300)
                    }
                };
                let script = format!(
                    "input swipe {} {} {} {} {ms}",
                    x1.round(),
                    y1.round(),
                    x2.round(),
                    y2.round()
                );
                self.shell(&serial, &script).await?;
            }
            Input::Press { button } => {
                let key = match button {
                    Button::Home => "KEYCODE_HOME",
                    Button::Back => "KEYCODE_BACK",
                    Button::AppSwitcher => "KEYCODE_APP_SWITCH",
                    Button::Lock => "KEYCODE_POWER",
                    Button::VolumeUp => "KEYCODE_VOLUME_UP",
                    Button::VolumeDown => "KEYCODE_VOLUME_DOWN",
                    Button::Enter => "KEYCODE_ENTER",
                    Button::Backspace => "KEYCODE_DEL",
                };
                self.shell(&serial, &format!("input keyevent {key}"))
                    .await?;
            }
        }
        Ok(())
    }

    async fn screenshot(&self, id: &str) -> Result<Frame> {
        let serial = self.serial(id).await?;
        let png = self
            .adb_out(Some(&serial), &["exec-out", "screencap", "-p"], SHORT)
            .await?;
        Frame::from_png(png)
    }

    async fn record(&self, id: &str, out: &Path, secs: u32) -> Result<()> {
        let serial = self.serial(id).await?;
        let secs = secs.clamp(1, 180);
        let remote = remote_recording();
        // Removes the device's file (and stops its recorder) even when this call is dropped
        // mid-recording, as when the panel's request goes away.
        let _cleanup = RemoteRecording {
            adb: self.tool("platform-tools", "adb"),
            serial: serial.clone(),
            path: remote.clone(),
        };
        let timeout = Duration::from_secs(u64::from(secs) + 30);
        let record = [
            "shell",
            "screenrecord",
            "--time-limit",
            &secs.to_string(),
            &remote,
        ];
        self.adb_out(Some(&serial), &record, timeout).await?;
        let out = out.to_string_lossy();
        self.adb_out(Some(&serial), &["pull", &remote, &out], SHORT)
            .await
            .map(drop)
    }

    async fn relaunch(&self, id: &str, app: &str) -> Result<()> {
        let serial = self.serial(id).await?;
        let package = app.split('/').next().unwrap_or(app);
        self.shell(&serial, &format!("am force-stop {}", shell_quote(package)))
            .await?;
        self.launch(&serial, app).await
    }

    async fn open_url(&self, id: &str, url: &str, app: Option<&str>) -> Result<()> {
        let serial = self.serial(id).await?;
        let mut script = format!(
            "am start -W -a android.intent.action.VIEW -d {}",
            shell_quote(url)
        );
        if let Some(app) = app {
            let package = app.split('/').next().unwrap_or(app);
            script += &format!(" {}", shell_quote(package));
        }
        let out = self.shell(&serial, &script).await?;
        if out.contains("Error:") {
            return Err(Error::Command {
                program: "adb shell am start".into(),
                code: None,
                detail: out.trim().to_owned(),
            });
        }
        Ok(())
    }

    async fn reach_host_port(&self, id: &str, port: u16) -> Result<()> {
        let serial = self.serial(id).await?;
        let spec = format!("tcp:{port}");
        self.adb_out(Some(&serial), &["reverse", &spec, &spec], SHORT)
            .await
            .map(drop)
    }

    async fn apps(&self, id: &str) -> Result<Vec<String>> {
        let serial = self.serial(id).await?;
        let out = self.shell(&serial, "pm list packages -3").await?;
        let mut apps: Vec<String> = out
            .lines()
            .filter_map(|l| l.trim().strip_prefix("package:"))
            .map(str::to_owned)
            .collect();
        apps.sort();
        Ok(apps)
    }

    async fn install(&self, id: &str, path: &Path) -> Result<()> {
        let serial = self.serial(id).await?;
        let path = path.to_string_lossy();
        self.adb_out(Some(&serial), &["install", "-r", &path], LONG)
            .await
            .map(drop)
    }

    async fn settings(&self, id: &str, setting: &Setting) -> Result<()> {
        let serial = self.serial(id).await?;
        let script = match setting {
            Setting::Appearance { dark } => {
                format!("cmd uimode night {}", if *dark { "yes" } else { "no" })
            }
            Setting::TextSize(size) => {
                format!("settings put system font_scale {}", font_scale(size)?)
            }
            Setting::Permission { grant, name, app } => format!(
                "pm {} {} {}",
                if *grant { "grant" } else { "revoke" },
                shell_quote(app),
                shell_quote(&android_permission(name))
            ),
        };
        let out = self.shell(&serial, &script).await?;
        if out.contains("Exception") || out.contains("Error") || out.contains("Unknown") {
            return Err(Error::Command {
                program: "adb shell".into(),
                code: None,
                detail: out.trim().to_owned(),
            });
        }
        Ok(())
    }

    async fn read_settings(&self, id: &str) -> Settings {
        let Ok(serial) = self.serial(id).await else {
            return Settings::default();
        };
        let read = |words: &'static [&'static str]| {
            let serial = &serial;
            async move { self.panel_shell(serial, "read", words).await.ok() }
        };
        let (night, font_scale, animator_scale, wifi, window) = tokio::join!(
            read(&["cmd", "uimode", "night"]),
            read(&["settings", "get", "system", "font_scale"]),
            read(&["settings", "get", "global", "animator_duration_scale"]),
            read(&["settings", "get", "global", "wifi_on"]),
            // API 36 dropped the focus from `dumpsys window windows`.
            read(&["dumpsys", "window"]),
        );
        panel::AndroidReadings {
            night,
            font_scale,
            animator_scale,
            wifi,
            window,
        }
        .settings()
    }

    /// `runAndroid`.
    async fn perform(&self, id: &str, action: &Action) -> Result<(), ActionError> {
        action.require_support(Platform::Android)?;
        let serial = &self
            .serial(id)
            .await
            .map_err(|error| could_not_start("device", &error))?;
        let shell = |operation, words: &[&str]| {
            let words: Vec<String> = words.iter().map(|word| (*word).to_owned()).collect();
            async move {
                let words: Vec<&str> = words.iter().map(String::as_str).collect();
                self.panel_shell(serial, operation, &words).await.map(drop)
            }
        };
        match action {
            Action::SetAppearance { value } => {
                let night = if value == "dark" { "yes" } else { "no" };
                shell("appearance", &["cmd", "uimode", "night", night]).await
            }
            Action::SetTextSize { value } => {
                let scale = match value.as_str() {
                    "small" => "0.85",
                    "large" => "1.15",
                    "extra-large" => "1.3",
                    _ => "1.0",
                };
                let words = ["settings", "put", "system", "font_scale", scale];
                shell("text size", &words).await
            }
            Action::SetToggle { setting, value } if setting == "networkEnabled" => {
                let state = if *value { "enable" } else { "disable" };
                shell("network", &["svc", "wifi", state]).await?;
                shell("network", &["svc", "data", state]).await
            }
            Action::SetToggle { value, .. } => {
                let scale = if *value { "0" } else { "1" };
                for key in [
                    "animator_duration_scale",
                    "transition_animation_scale",
                    "window_animation_scale",
                ] {
                    let words = ["settings", "put", "global", key, scale];
                    shell("reduce motion", &words).await?;
                }
                Ok(())
            }
            Action::SetOrientation { value } => self
                .orient(serial, value)
                .await
                .map_err(|error| could_not_start("orientation", &error)),
            Action::SetLocation {
                latitude,
                longitude,
            } => {
                let (longitude, latitude) = (longitude.to_string(), latitude.to_string());
                let words = ["emu", "geo", "fix", &longitude, &latitude];
                self.panel_adb(serial, "location", &words).await.map(drop)
            }
            Action::SetPermission {
                app_id,
                permission,
                decision,
            } => {
                let Some(permissions) = panel::android_permissions(permission) else {
                    return Err(ActionError::Unavailable {
                        operation: "permission",
                        reason: "unsupported",
                    });
                };
                let verb = if decision == "grant" {
                    "grant"
                } else {
                    "revoke"
                };
                // `pm` rejects a permission the app or the system does not declare, and some
                // are listed for several Android versions: fail only when none applied.
                let mut failure = None;
                let mut applied = false;
                for permission in permissions {
                    match shell("permission", &["pm", verb, app_id, permission]).await {
                        Ok(()) => applied = true,
                        Err(error) => failure = failure.or(Some(error)),
                    }
                }
                failure.filter(|_| !applied).map_or(Ok(()), Err)
            }
            Action::OpenUrl { url } => {
                let view = "android.intent.action.VIEW";
                shell("open url", &["am", "start", "-a", view, "-d", url]).await
            }
            Action::LaunchApp { app_id } => {
                let launcher = "android.intent.category.LAUNCHER";
                shell("launch", &["monkey", "-p", app_id, "-c", launcher, "1"]).await
            }
            Action::TerminateApp { app_id } => {
                shell("terminate", &["am", "force-stop", app_id]).await
            }
            // The emulator cannot clear a location; reading the settings again is all there is.
            _ => Ok(()),
        }
    }

    async fn accessibility(&self, id: &str, captured_at: &str) -> Result<serde_json::Value> {
        let serial = self.serial(id).await?;
        crate::hub::android_accessibility(self, &serial, captured_at).await
    }

    async fn fold(
        &self,
        id: &str,
        posture: Option<crate::FoldPosture>,
    ) -> Result<serde_json::Value> {
        let serial = self.serial(id).await?;
        crate::hub::fold(self, &serial, posture).await
    }

    /// `setOrientation` in `DeviceActions.ts`: an emulator turns by tilting its accelerometer
    /// (a user-rotation lock leaves the captured display put), a phone by a rotation lock.
    async fn orient(&self, id: &str, orientation: &str) -> Result<()> {
        let serial = self.serial(id).await?;
        let wm = self.shell(&serial, "wm size").await.unwrap_or_default();
        let (gravity, rotation) = android_orientation(orientation, landscape_native(&wm))?;
        if serial.starts_with("emulator-") {
            self.shell(
                &serial,
                "settings put system accelerometer_rotation 1; cmd window user-rotation free",
            )
            .await?;
            self.adb_out(
                Some(&serial),
                &["emu", "sensor", "set", "acceleration", gravity],
                SHORT,
            )
            .await?;
        } else {
            self.shell(
                &serial,
                &format!("cmd window user-rotation lock {rotation}"),
            )
            .await?;
        }
        Ok(())
    }

    /// Runs `screenrecord` in the background on the device, so it outlives this process.
    async fn record_start(&self, id: &str, out: &Path) -> Result<()> {
        let serial = self.serial(id).await?;
        let state = self.recording_path(&serial);
        if state.exists() {
            return Err(Error::Invalid(
                "a recording is already running on this device; run record stop first".into(),
            ));
        }
        let remote = remote_recording();
        let script = format!(
            "nohup screenrecord --time-limit 180 {remote} >/dev/null 2>&1 </dev/null & echo $!"
        );
        let pid = self.shell(&serial, &script).await?;
        let pid: u32 = pid
            .trim()
            .parse()
            .map_err(|_| Error::parse("screenrecord", pid.trim()))?;
        let out = std::path::absolute(out)?;
        let saved = serde_json::json!({"pid": pid, "remote": remote, "out": out});
        process::write_state_atomically(&self.state_dir, &state, saved.to_string().as_bytes())?;
        Ok(())
    }

    async fn record_stop(&self, id: &str) -> Result<PathBuf> {
        let serial = self.serial(id).await?;
        let state = self.recording_path(&serial);
        let saved: serde_json::Value = std::fs::read(&state)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| {
                Error::Invalid("no recording is running; run record start first".into())
            })?;
        let _ = std::fs::remove_file(&state);
        let pid = saved["pid"].as_u64().unwrap_or(0);
        let (Some(remote), Some(out)) = (saved["remote"].as_str(), saved["out"].as_str()) else {
            return Err(Error::Invalid("the recording's state is unreadable".into()));
        };
        if !remote.starts_with("/sdcard/t3-record-") || pid == 0 {
            return Err(Error::Invalid("the recording's state is unreadable".into()));
        }
        let _cleanup = RemoteRecording {
            adb: self.tool("platform-tools", "adb"),
            serial: serial.clone(),
            path: remote.to_owned(),
        };
        // screenrecord finishes the MP4 on SIGINT; wait for it to exit before pulling.
        self.shell(&serial, &format!("kill -INT {pid}")).await?;
        let deadline = Instant::now() + Duration::from_secs(10);
        while self
            .shell(
                &serial,
                // `|| true`: once it has exited, the probe must not fail the shell call.
                &format!("kill -0 {pid} 2>/dev/null && echo running || true"),
            )
            .await?
            .contains("running")
        {
            if Instant::now() > deadline {
                return Err(Error::Timeout("waiting for screenrecord to finish".into()));
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        self.adb_out(Some(&serial), &["pull", remote, out], SHORT)
            .await?;
        Ok(PathBuf::from(out))
    }

    async fn display_size(&self, id: &str) -> Result<(u32, u32)> {
        let serial = self.serial(id).await?;
        let (w, h) = self.screen_size(&serial).await?;
        Ok((w as u32, h as u32))
    }

    /// Emulators with gRPC take the finger as it moves; phones get whole gestures through adb.
    async fn touch(&self, id: &str, phase: TouchPhase, x: f64, y: f64) -> Result<bool> {
        let mut touch = self.touch.lock().await;
        if touch.as_ref().is_none_or(|(serial, _)| serial != id) {
            let serial = self.serial(id).await?;
            let Some(grpc) = serial
                .strip_prefix("emulator-")
                .and_then(|port| port.parse().ok())
                .and_then(live::find_emulator_grpc)
            else {
                return Ok(false);
            };
            *touch = Some((id.to_owned(), live::EmulatorTouch::connect(&grpc).await?));
        }
        let Some((_, connection)) = touch.as_mut() else {
            return Ok(false);
        };
        if let Err(error) = connection.send(x, y, phase != TouchPhase::Up).await {
            *touch = None;
            return Err(error);
        }
        Ok(true)
    }

    /// An emulator started with `-grpc` streams its screen; anything else is polled.
    async fn live(self: Arc<Self>, id: &str, max_side: u32) -> Result<LiveFrames> {
        let serial = self.serial(id).await?;
        let grpc = serial
            .strip_prefix("emulator-")
            .and_then(|port| port.parse().ok())
            .and_then(live::find_emulator_grpc);
        if let Some(grpc) = grpc {
            let rotation = self.display_rotation(&serial).await.unwrap_or(0);
            let (display, rotations) = tokio::sync::watch::channel(rotation);
            let activity = Arc::new(tokio::sync::Notify::new());
            match live::stream_emulator(grpc, max_side, rotations, activity.clone()).await {
                Ok(frames) => {
                    tokio::spawn(self.follow_rotation(serial, display, activity));
                    return Ok(frames);
                }
                Err(error) => eprintln!("t3-devices: {error}; polling screenshots instead"),
            }
        }
        Ok(live::poll_screenshots(
            self,
            serial,
            Duration::from_millis(500),
        ))
    }
}

/// `ANDROID_HOME`, `ANDROID_SDK_ROOT`, the default install paths, then the SDK
/// around `adb` on `PATH`. Prefers one that has both adb and the emulator.
pub(crate) fn find_sdk() -> Option<PathBuf> {
    find_sdk_dir()
}

/// Where AVDs live: `ANDROID_AVD_HOME`, `ANDROID_EMULATOR_HOME/avd`, then `~/.android/avd`.
fn avd_home() -> Option<PathBuf> {
    let var = |name: &str| {
        std::env::var_os(name)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    var("ANDROID_AVD_HOME")
        .or_else(|| var("ANDROID_EMULATOR_HOME").map(|home| home.join("avd")))
        .or_else(|| process::home().map(|home| home.join(".android/avd")))
}

/// The AVD's `hw.gpu.mode` (`auto`, `host`, `swiftshader_indirect`, ...), if its config names one.
fn avd_gpu_mode(id: &str) -> Option<String> {
    let home = avd_home()?;
    let dir = std::fs::read_to_string(home.join(format!("{id}.ini")))
        .ok()
        .and_then(|ini| ini_value(&ini, "path").map(PathBuf::from))
        .unwrap_or_else(|| home.join(format!("{id}.avd")));
    ini_value(
        &std::fs::read_to_string(dir.join("config.ini")).ok()?,
        "hw.gpu.mode",
    )
}

fn ini_value(text: &str, key: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (k, v) = line.split_once('=')?;
        (k.trim() == key).then(|| v.trim().to_owned())
    })
}

fn find_sdk_dir() -> Option<PathBuf> {
    let home = process::home();
    let candidates = ["ANDROID_HOME", "ANDROID_SDK_ROOT"]
        .into_iter()
        .filter_map(|var| {
            std::env::var_os(var)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
        .chain(
            home.iter()
                .flat_map(|h| [h.join("Android/Sdk"), h.join("Library/Android/sdk")]),
        )
        .chain(std::env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("Android/Sdk")))
        .chain([PathBuf::from("/opt/android-sdk")])
        .chain(
            process::which("adb")
                .and_then(|adb| adb.canonicalize().ok())
                .and_then(|adb| {
                    let dir = adb.parent()?;
                    (dir.file_name()? == "platform-tools")
                        .then(|| dir.parent().map(Path::to_path_buf))?
                }),
        )
        .collect::<Vec<_>>();
    let has = |sdk: &Path, dir: &str, name: &str| {
        process::is_executable(
            &sdk.join(dir)
                .join(format!("{name}{}", std::env::consts::EXE_SUFFIX)),
        )
    };
    candidates
        .iter()
        .find(|sdk| has(sdk, "platform-tools", "adb") && has(sdk, "emulator", "emulator"))
        .or_else(|| {
            candidates
                .iter()
                .find(|sdk| has(sdk, "platform-tools", "adb"))
        })
        .cloned()
}

fn sanitize(id: &str) -> String {
    id.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// `mCurrentOrientation=N` from `dumpsys display`.
fn parse_rotation(out: &str) -> Option<u32> {
    out.lines()
        .find_map(|l| l.trim().strip_prefix("mCurrentOrientation="))?
        .parse()
        .ok()
        .filter(|r| *r < 4)
}

/// The first `cur=WxH` in `dumpsys window displays`.
fn parse_current_size(out: &str) -> Option<(f64, f64)> {
    let (w, h) = out
        .lines()
        .find_map(|l| l.trim().strip_prefix("cur="))?
        .split_once('x')?;
    let (w, h) = (w.parse::<f64>().ok()?, h.parse::<f64>().ok()?);
    (w > 0.0 && h > 0.0).then_some((w, h))
}

/// A device path no other recording uses: this process, a counter and the time.
fn remote_recording() -> String {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(
        "/sdcard/t3-record-{}-{n}-{nanos:08x}.mp4",
        std::process::id()
    )
}

/// Stops the recorder writing `path` and deletes the file when dropped. Drop cannot wait, so a
/// detached `adb` does it; the path is unique to one recording, so nothing else matches.
struct RemoteRecording {
    adb: Option<PathBuf>,
    serial: String,
    path: String,
}

impl Drop for RemoteRecording {
    fn drop(&mut self) {
        let Some(adb) = &self.adb else { return };
        // Matched by pid, not `pkill -f`: that would match (and kill) this shell first.
        let script = format!(
            "for p in $(pidof screenrecord); do grep -q {path} /proc/$p/cmdline && kill -INT $p; done; sleep 1; rm -f {path}",
            path = shell_quote(&self.path)
        );
        let child = std::process::Command::new(adb)
            .args(["-s", &self.serial, "shell", &script])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
        if let Ok(mut child) = child {
            std::thread::spawn(move || child.wait());
        }
    }
}

/// A panel action's failure before any command of its own ran.
fn could_not_start(operation: &'static str, error: &Error) -> ActionError {
    let code = match error {
        Error::Command {
            code: Some(code), ..
        } => *code,
        Error::Timeout(_) => 124,
        _ => 127,
    };
    ActionError::Failed {
        operation,
        ran: Ran {
            stdout: String::new(),
            stderr: error.to_string(),
            code,
        },
    }
}

/// `wm size` reports the natural size; an `Override size:` line follows and wins.
fn landscape_native(wm_size: &str) -> bool {
    wm_size
        .lines()
        .rev()
        .filter_map(|line| line.split_once("size: ")?.1.trim().split_once('x'))
        .filter_map(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)))
        .next()
        .is_some_and(|(w, h)| w > h)
}

/// The emulator gravity and rotation lock for an orientation (`ANDROID_GRAVITY`,
/// `ANDROID_ROTATION`); a landscape-native tablet sits a quarter turn further along.
fn android_orientation(orientation: &str, landscape_native: bool) -> Result<(&'static str, u8)> {
    const ORDER: [&str; 4] = [
        "portrait",
        "landscape_left",
        "portrait_upside_down",
        "landscape_right",
    ];
    const GRAVITY: [&str; 4] = ["0:9.81:0", "9.81:0:0", "0:-9.81:0", "-9.81:0:0"];
    let index = ORDER
        .iter()
        .position(|o| *o == orientation)
        .ok_or_else(|| Error::Invalid(format!("unknown orientation {orientation:?}")))?;
    let index = if landscape_native {
        (index + 3) % 4
    } else {
        index
    };
    Ok((GRAVITY[index], index as u8))
}

/// `font_scale` for a text size name, or a number as given.
fn font_scale(size: &str) -> Result<f64> {
    Ok(match size {
        "extra-small" | "xs" | "small" => 0.85,
        "default" | "medium" | "normal" => 1.0,
        "large" => 1.15,
        "extra-large" | "xl" => 1.3,
        "extra-extra-large" | "xxl" | "largest" => 1.5,
        "extra-extra-extra-large" | "xxxl" => 1.8,
        _ => match size.parse::<f64>() {
            Ok(scale) if (0.5..=3.0).contains(&scale) => scale,
            _ => {
                return Err(Error::Invalid(format!(
                    "unknown text size {size:?}: small, default, large, extra-large, extra-extra-large or a scale like 1.3"
                )));
            }
        },
    })
}

/// A permission's Android name: `camera` is `android.permission.CAMERA`.
fn android_permission(name: &str) -> String {
    if name.contains('.') {
        return name.to_owned();
    }
    let short = match name.to_ascii_lowercase().as_str() {
        "microphone" | "mic" => "RECORD_AUDIO".to_owned(),
        "location" => "ACCESS_FINE_LOCATION".to_owned(),
        "photos" | "media" => "READ_MEDIA_IMAGES".to_owned(),
        "contacts" => "READ_CONTACTS".to_owned(),
        "calendar" => "READ_CALENDAR".to_owned(),
        "notifications" => "POST_NOTIFICATIONS".to_owned(),
        _ => name.to_ascii_uppercase().replace('-', "_"),
    };
    format!("android.permission.{short}")
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn log_tail(log: &Path) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(15)..].join("\n")
}

/// Turns `uiautomator dump` XML into a snapshot. Layout wrappers that carry no
/// text and take no input are dropped and their children hoisted, so refs
/// (assigned in document order) land on things an agent can read or act on.
pub(crate) fn parse_uiautomator(xml: &str) -> Result<Snapshot> {
    let start = xml.find("<?xml").or_else(|| xml.find("<hierarchy"));
    let end = xml.rfind("</hierarchy>").map(|i| i + "</hierarchy>".len());
    let (Some(start), Some(end)) = (start, end) else {
        return Err(Error::parse(
            "uiautomator",
            xml.trim().chars().take(300).collect::<String>(),
        ));
    };
    let doc =
        roxmltree::Document::parse(&xml[start..end]).map_err(|e| Error::parse("uiautomator", e))?;
    let mut snapshot = Snapshot {
        app: doc
            .descendants()
            .find(|n| n.has_tag_name("node"))
            .and_then(|n| non_empty(n.attribute("package"))),
        nodes: Vec::new(),
    };
    let mut next = 0;
    convert(doc.root_element(), &mut snapshot.nodes, &mut next);
    Ok(snapshot)
}

fn convert(parent: roxmltree::Node<'_, '_>, out: &mut Vec<AxNode>, next: &mut usize) {
    for node in parent.children().filter(|n| n.has_tag_name("node")) {
        let attr = |name| node.attribute(name).unwrap_or_default();
        let flag = |name| attr(name) == "true";
        let class = attr("class");
        let short = class.rsplit('.').next().unwrap_or(class);
        let editable = short.contains("EditText") || short == "AutoCompleteTextView";
        let text = non_empty(Some(attr("text")));
        let desc = non_empty(Some(attr("content-desc")));
        let acts =
            flag("clickable") || flag("long-clickable") || flag("checkable") || flag("scrollable");
        if text.is_none() && desc.is_none() && !acts && !editable {
            convert(node, out, next);
            continue;
        }
        *next += 1;
        let role = match short {
            "Button" | "ImageButton" | "MaterialButton" => "button",
            _ if editable => "textfield",
            "TextView" | "MaterialTextView" => "text",
            "ImageView" => "image",
            "Switch" | "SwitchCompat" | "SwitchMaterial" | "MaterialSwitch" => "switch",
            "CheckBox" | "MaterialCheckBox" => "checkbox",
            "RadioButton" => "radio",
            "SeekBar" => "slider",
            "ScrollView"
            | "HorizontalScrollView"
            | "NestedScrollView"
            | "RecyclerView"
            | "ListView" => "scroll",
            "WebView" => "webview",
            "ProgressBar" => "progress",
            _ if flag("clickable") => "button",
            _ => "group",
        };
        let (label, value) = if editable {
            (desc.or_else(|| non_empty(Some(attr("hint")))), text)
        } else if text.is_none() && desc.is_none() && flag("clickable") {
            (descendant_text(node), None)
        } else {
            (text.or(desc), None)
        };
        let mut flags = Vec::new();
        for (attr_name, name) in [
            ("clickable", "clickable"),
            ("long-clickable", "long-clickable"),
            ("scrollable", "scrollable"),
            ("checked", "checked"),
            ("selected", "selected"),
            ("focused", "focused"),
            ("password", "password"),
        ] {
            if flag(attr_name) {
                flags.push(name.to_owned());
            }
        }
        if attr("enabled") == "false" {
            flags.push("disabled".to_owned());
        }
        let mut ax = AxNode {
            reference: format!("@e{next}"),
            role: role.to_owned(),
            label,
            value,
            id: non_empty(Some(attr("resource-id"))),
            frame: parse_bounds(attr("bounds")),
            flags,
            children: Vec::new(),
        };
        convert(node, &mut ax.children, next);
        out.push(ax);
    }
}

/// The texts under a labelless control, as a screen reader would join them.
fn descendant_text(node: roxmltree::Node<'_, '_>) -> Option<String> {
    let parts: Vec<&str> = node
        .descendants()
        .skip(1)
        .filter_map(|n| {
            [n.attribute("text"), n.attribute("content-desc")]
                .into_iter()
                .flatten()
                .map(str::trim)
                .find(|s| !s.is_empty())
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// `[x1,y1][x2,y2]`.
fn parse_bounds(bounds: &str) -> Option<Rect> {
    let nums: Vec<f64> = bounds
        .split(|c: char| !c.is_ascii_digit() && c != '-')
        .filter(|s| !s.is_empty())
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let [x1, y1, x2, y2] = nums[..] else {
        return None;
    };
    Some(Rect {
        x: x1,
        y: y1,
        width: x2 - x1,
        height: y2 - y1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETTINGS: &str = include_str!("../tests/fixtures/uiautomator-settings.xml");

    #[test]
    fn parses_real_settings_dump() {
        let snapshot = parse_uiautomator(SETTINGS).unwrap();
        assert_eq!(snapshot.app.as_deref(), Some("com.android.settings"));
        let text = snapshot.to_text();
        // Layout wrappers are gone; the first kept node is the search bar.
        assert!(
            text.starts_with("App: com.android.settings\n@e1 [button] \"Search Settings\""),
            "{text}"
        );
        // Only clickable rows borrow their children's texts, not scroll views.
        assert!(
            text.contains("[scroll] id=com.android.settings:id/main_content_scrollable_container"),
            "{text}"
        );
        let network = text
            .lines()
            .find(|l| l.contains("\"Network & internet\""))
            .expect("Network & internet row");
        assert!(network.contains("[text]"), "{network}");
        // A clickable row with no text of its own takes its children's texts.
        assert!(
            text.lines()
                .any(|l| l.contains("[button] \"Network & internet, ") && l.contains("[clickable]")),
            "{text}"
        );
        let first = snapshot.find("@e1").unwrap();
        assert_eq!(
            first.id.as_deref(),
            Some("com.android.settings:id/search_action_bar")
        );
        assert_eq!(first.frame.unwrap().center(), (540.0, 247.5));
    }

    #[test]
    fn refs_follow_document_order_and_skip_wrappers() {
        let xml = r#"<?xml version='1.0' encoding='UTF-8' standalone='yes' ?><hierarchy rotation="0">
            <node class="android.widget.FrameLayout" package="com.example" bounds="[0,0][100,200]" text="" content-desc="">
              <node class="android.widget.EditText" text="hi" hint="Search" focused="true" clickable="true" bounds="[0,0][100,50]" resource-id="com.example:id/q"/>
              <node class="android.widget.LinearLayout" clickable="true" enabled="false" bounds="[0,50][100,100]">
                <node class="android.widget.TextView" text="Row" bounds="[0,50][100,100]"/>
              </node>
            </node></hierarchy>UI hierchary dumped to: /dev/tty"#;
        let snapshot = parse_uiautomator(xml).unwrap();
        assert_eq!(
            snapshot.to_text(),
            "App: com.example\n\
             @e1 [textfield] \"Search\" value=\"hi\" id=com.example:id/q [clickable focused] (50,25)\n\
             @e2 [button] \"Row\" [clickable disabled] (50,75)\n  @e3 [text] \"Row\" (50,75)\n"
        );
    }

    #[test]
    fn rejects_dump_errors() {
        let err = parse_uiautomator("ERROR: could not get idle state.").unwrap_err();
        assert_eq!(err.kind(), "invalid_payload");
    }

    #[test]
    fn reads_the_rotated_screen_size() {
        assert_eq!(
            parse_current_size("cur=2400x1080\ncur=2400x1080\n"),
            Some((2400.0, 1080.0))
        );
        assert_eq!(parse_current_size("cur=1080x2400"), Some((1080.0, 2400.0)));
        assert_eq!(parse_current_size(""), None);
        assert_eq!(parse_rotation("mCurrentOrientation=1\n"), Some(1));
        assert_eq!(parse_rotation("mCurrentOrientation=7"), None);
        assert_eq!(parse_current_size("cur=0x0"), None);
    }

    #[test]
    fn recordings_get_their_own_device_paths() {
        let (a, b) = (remote_recording(), remote_recording());
        assert_ne!(a, b);
        assert!(
            a.starts_with("/sdcard/t3-record-") && a.ends_with(".mp4"),
            "{a}"
        );
    }

    #[test]
    fn maps_settings_to_android_values() {
        assert_eq!(android_permission("camera"), "android.permission.CAMERA");
        assert_eq!(
            android_permission("microphone"),
            "android.permission.RECORD_AUDIO"
        );
        assert_eq!(
            android_permission("android.permission.READ_SMS"),
            "android.permission.READ_SMS"
        );
        assert_eq!(font_scale("large").unwrap(), 1.15);
        assert_eq!(font_scale("1.3").unwrap(), 1.3);
        assert!(font_scale("huge").is_err());
    }

    #[test]
    fn rotates_like_the_ts_server() {
        assert_eq!(
            android_orientation("landscape_left", false).unwrap(),
            ("9.81:0:0", 1)
        );
        assert!(landscape_native(
            "Physical size: 1080x2400\nOverride size: 2560x1600"
        ));
        assert!(!landscape_native("Physical size: 1080x2400"));
        // A landscape-native tablet's portrait is rotation 3.
        assert_eq!(
            android_orientation("portrait", true).unwrap(),
            ("-9.81:0:0", 3)
        );
        assert!(android_orientation("sideways", false).is_err());
    }

    #[test]
    fn parses_bounds() {
        assert_eq!(
            parse_bounds("[42,153][1038,342]"),
            Some(Rect {
                x: 42.0,
                y: 153.0,
                width: 996.0,
                height: 189.0
            })
        );
        assert_eq!(parse_bounds("garbage"), None);
    }
}
