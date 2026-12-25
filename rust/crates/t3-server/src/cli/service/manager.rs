//! The user's service manager and the unit T3 Code has there (`cloud/bootService.ts`,
//! `cloud/serviceProtocol.ts`): systemd on Linux, launchd on macOS. Everything that runs a command
//! goes through a [`Runner`], and every path comes from a [`Host`], so a test never reaches the
//! machine's own.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

use super::state::{SelectionLock, State, replace_durably};
use crate::cli::Failure;

pub const UNIT_FILE: &str = "t3code.service";
const LAUNCHD_LABEL: &str = "com.t3tools.t3code.service";
const PLIST_FILE: &str = "com.t3tools.t3code.service.plist";
const UNIT_ENV: &str = "T3_BOOT_SERVICE_UNIT";
const LOG_FILE: &str = "boot-service.log";
pub const STATE_FILE: &str = "service-state.json";
pub const RESTART_PENDING_FILE: &str = ".restart-pending";
pub const RESTART_MARKER_FILE: &str = "desktop-update-restart";
pub const RESTORE_OOMD_WATCH: &str = include_str!("restore_oomd_watch.sh");

/// Longer than systemd's and launchd's own 90 s, so a stop never races the shutdown.
const STOP_TIMEOUT: Duration = Duration::from_secs(120);
const STEP_TIMEOUT: Duration = Duration::from_secs(60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

pub struct Ran {
    pub code: i32,
    pub stdout: String,
}

/// Runs a command and waits for it; `None` when it could not start or took too long.
pub trait Runner {
    fn run(
        &self,
        command: &str,
        args: &[&str],
        env: &[(String, String)],
        timeout: Duration,
    ) -> Option<Ran>;
}

pub struct System;

impl Runner for System {
    fn run(
        &self,
        command: &str,
        args: &[&str],
        env: &[(String, String)],
        timeout: Duration,
    ) -> Option<Ran> {
        let mut child = std::process::Command::new(command)
            .args(args)
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let mut stdout = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = stdout.read_to_end(&mut bytes);
            String::from_utf8_lossy(&bytes).into_owned()
        });
        let deadline = Instant::now() + timeout;
        let status = loop {
            if let Some(status) = child.try_wait().ok()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        Some(Ran {
            code: status.code().unwrap_or(-1),
            stdout: reader.join().ok()?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Linux,
    Mac,
    Other,
}

/// What the service code may know of the machine.
pub struct Host {
    pub platform: Platform,
    pub home: String,
    pub uid: u32,
    pub config_home: String,
    pub runtime_dir: String,
    pub install_bin_dir: String,
    /// The unit this process runs in, when it does.
    pub inside_unit: String,
    pub sudo_user: String,
}

impl Host {
    pub fn this() -> Self {
        let variable = |name: &str| std::env::var(name).unwrap_or_default();
        #[cfg(unix)]
        let uid = nix::unistd::Uid::current().as_raw();
        #[cfg(not(unix))]
        let uid = 0;
        Self {
            platform: match std::env::consts::OS {
                "linux" => Platform::Linux,
                "macos" => Platform::Mac,
                _ => Platform::Other,
            },
            home: variable("HOME"),
            uid,
            config_home: variable("XDG_CONFIG_HOME"),
            runtime_dir: variable("XDG_RUNTIME_DIR"),
            install_bin_dir: variable("T3CODE_INSTALL_BIN_DIR"),
            inside_unit: variable(UNIT_ENV),
            sudo_user: variable("SUDO_USER"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    UserManagerUnavailable,
    LingerUnavailable,
    LingerDisabled,
    ServiceDisabled,
    ServiceStopped,
    RestartPending,
}

impl Problem {
    pub fn name(self) -> &'static str {
        match self {
            Self::UserManagerUnavailable => "user-manager-unavailable",
            Self::LingerUnavailable => "linger-unavailable",
            Self::LingerDisabled => "linger-disabled",
            Self::ServiceDisabled => "service-disabled",
            Self::ServiceStopped => "service-stopped",
            Self::RestartPending => "restart-pending",
        }
    }

    pub fn advice(self, install: &str, restart: &str) -> String {
        match self {
            Self::UserManagerUnavailable => "Cannot reach the systemd user manager. Run `systemctl --user status` in a login session for the service user. Install your distribution's systemd user-session support if it is missing; do not run T3 with sudo.".into(),
            Self::LingerUnavailable => "Cannot check whether this user can run services after logout. Run `loginctl show-user \"$(id -un)\" --property=Linger` and check that systemd-logind is available.".into(),
            Self::LingerDisabled => "Lingering is disabled. T3 Code will stop when your last login session ends and will not start at boot. Run `sudo loginctl enable-linger \"$(id -un)\"` on this machine, then retry the service command as your normal user.".into(),
            Self::ServiceDisabled => format!("The service is not enabled to start automatically. Run `{install}` to repair it."),
            Self::ServiceStopped => format!("The service is not running. Check the service log (on Linux, also `systemctl --user status t3code.service`), then run `{install}`."),
            Self::RestartPending => format!("A newer version is installed but the service is still running the previous one. Run `{restart}` to switch."),
        }
    }
}

#[derive(Default)]
pub struct Status {
    pub supported: bool,
    pub installed: bool,
    pub current: bool,
    pub installed_version: Option<String>,
    pub installed_base_dir: Option<String>,
    /// The other T3 home the installed unit serves.
    pub other_base_dir: Option<String>,
    pub problems: Vec<Problem>,
    pub unit_path: String,
    pub log_path: String,
}

struct Step {
    name: &'static str,
    command: &'static str,
    args: Vec<String>,
    /// A failure is logged and ignored.
    optional: bool,
    timeout: Duration,
}

fn step(name: &'static str, command: &'static str, args: &[&str]) -> Step {
    Step {
        name,
        command,
        args: args.iter().map(|&arg| arg.to_owned()).collect(),
        optional: false,
        timeout: STEP_TIMEOUT,
    }
}

fn systemctl(name: &'static str, args: &[&str]) -> Step {
    step(name, "systemctl", &[&["--user"], args].concat())
}

fn reload_units() -> [Step; 2] {
    [
        systemctl("reloading systemd user units", &["daemon-reload"]),
        Step {
            optional: true,
            ..step(
                "restoring systemd-oomd's watch on the user manager",
                "/bin/sh",
                &["-c", RESTORE_OOMD_WATCH],
            )
        },
    ]
}

/// systemd expands `%` specifiers, also in unquoted append-log paths.
fn quote_systemd(value: &str) -> String {
    let escaped = value.replace('%', "%%");
    if escaped.contains(|c: char| c.is_whitespace() || "\"'\\".contains(c)) {
        format!("\"{}\"", escaped.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        escaped
    }
}

fn unquote_systemd(raw: &str) -> String {
    let value = match raw.strip_prefix('"').and_then(|raw| raw.strip_suffix('"')) {
        Some(quoted) => quoted.replace("\\\"", "\"").replace("\\\\", "\\"),
        None => raw.to_owned(),
    };
    value.replace("%%", "%")
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn unescape_xml(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

fn unit_variable(unit: &str, name: &str) -> Option<String> {
    let prefix = format!("Environment={name}=");
    if let Some(value) = unit.lines().find_map(|line| line.strip_prefix(&prefix)) {
        return Some(unquote_systemd(value.trim()));
    }
    let (_, rest) = unit.split_once(&format!("<key>{name}</key>"))?;
    let value = rest.trim_start().strip_prefix("<string>")?;
    Some(unescape_xml(value.split_once("</string>")?.0))
}

pub fn is_exact_version(version: &str) -> bool {
    static EXACT: LazyLock<Regex> = LazyLock::new(|| {
        let number = r"(?:0|[1-9]\d*)";
        let word = format!("(?:{number}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)");
        Regex::new(&format!(
            r"^{number}\.{number}\.{number}(?:-{word}(?:\.{word})*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$"
        ))
        .expect("version pattern")
    });
    EXACT.is_match(version)
}

/// `compareExactServiceVersions`: semver order.
pub fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    type Parsed = ([u128; 3], Vec<String>);
    let parse = |version: &str| -> Parsed {
        let version = version.split('+').next().unwrap_or(version);
        let (core, prerelease) = match version.split_once('-') {
            Some((core, prerelease)) => (core, prerelease.split('.').map(str::to_owned).collect()),
            None => (version, Vec::new()),
        };
        let mut numbers = core.split('.').map(|part| part.parse().unwrap_or(0));
        let core = std::array::from_fn(|_| numbers.next().unwrap_or(0));
        (core, prerelease)
    };
    let ((core, words), (other_core, other_words)) = (parse(left), parse(right));
    core.cmp(&other_core).then_with(|| {
        // A release comes after its prereleases.
        match (words.is_empty(), other_words.is_empty()) {
            (true, other) => {
                return if other {
                    Ordering::Equal
                } else {
                    Ordering::Greater
                };
            }
            (false, true) => return Ordering::Less,
            _ => {}
        }
        for (word, other) in words.iter().zip(&other_words) {
            let order = match (word.parse::<u128>(), other.parse::<u128>()) {
                (Ok(word), Ok(other)) => word.cmp(&other),
                (Ok(_), Err(_)) => Ordering::Less,
                (Err(_), Ok(_)) => Ordering::Greater,
                _ => word.cmp(other),
            };
            if order != Ordering::Equal {
                return order;
            }
        }
        words.len().cmp(&other_words.len())
    })
}

/// The launcher's `service-state.json`: the active version, and whether the whole file is one the
/// launcher would accept with no update pending.
fn read_state(text: &str) -> (Option<String>, bool) {
    let Ok(state) = serde_json::from_str::<Value>(text) else {
        return (None, false);
    };
    let version = |value: &Value| {
        let version = value.as_str().filter(|version| is_exact_version(version));
        version.map(str::to_owned)
    };
    let active = version(&state["activeVersion"]);
    let settled = match state.get("update") {
        None => true,
        Some(update) => {
            let (from, target) = (
                version(&update["fromVersion"]),
                version(&update["targetVersion"]),
            );
            let named = update["id"]
                .as_str()
                .is_some_and(|id| !id.trim().is_empty());
            let reasoned = match update.get("reason") {
                None => true,
                Some(reason) => reason
                    .as_str()
                    .is_some_and(|reason| !reason.trim().is_empty()),
            };
            let forward = match (&from, &target) {
                (Some(from), Some(target)) => compare_versions(target, from).is_gt(),
                _ => false,
            };
            let selected = match update["status"].as_str() {
                Some("committed") => target == active,
                Some("rolled-back" | "failed") => from == active,
                _ => false,
            };
            named && reasoned && forward && selected
        }
    };
    let known = matches!(state["protocol"].as_u64(), Some(3 | 4));
    let settled = known && active.is_some() && settled;
    (active, settled)
}

/// The user unit directory a systemd manager reads, from its `UnitPath`. The persistent control
/// directory gives away the manager's own config root.
fn unit_directory(paths: &[&str]) -> Option<String> {
    paths.iter().find_map(|path| {
        let directory = path.strip_suffix(".control")?;
        (path.starts_with('/')
            && path.ends_with("/systemd/user.control")
            && paths.contains(&directory))
        .then(|| directory.to_owned())
    })
}

/// How an install went.
#[derive(Debug, PartialEq)]
pub enum Installed {
    Done,
    /// To a unit of its own, since stopping the service would have ended this process.
    HandedOff,
}

#[derive(Clone, Copy)]
pub struct InstallOptions {
    pub allow_downgrade: bool,
    /// Otherwise the service goes on with what it runs until its next start.
    pub start: bool,
}

pub enum Restarted {
    Done,
    Queued,
    Skipped,
}

fn install_failed() -> Failure {
    Failure::error(
        "BootServiceInstallError",
        "Could not set up the T3 Code background service.",
    )
}

fn update_pending(recovery: Option<&str>) -> Failure {
    let message = match recovery {
        Some(command) => format!(
            "A remote server update is still pending, but its service definition is missing. With the service stopped, run this on the server machine: {command}\nWait for the update to finish or roll back, stop the foreground launcher with Ctrl-C, then retry the install."
        ),
        None => {
            "A remote server update is still pending. Wait for it to finish, then retry.".into()
        }
    };
    Failure::error("BootServiceUpdatePendingError", message)
}

/// T3 Code's unit under this user's service manager.
#[derive(Clone)]
pub struct Service<'a> {
    host: &'a Host,
    runner: &'a dyn Runner,
    env: Vec<(String, String)>,
    base_dir: PathBuf,
    version: String,
    unit_path: PathBuf,
    log_path: PathBuf,
}

impl<'a> Service<'a> {
    pub fn new(
        host: &'a Host,
        runner: &'a dyn Runner,
        base_dir: &Path,
        logs_dir: &Path,
        version: String,
    ) -> Self {
        // Without a login session nothing sets this, and `--user` commands cannot find the bus.
        // Root under sudo must not reach or start a separate root service.
        let root_under_sudo = host.uid == 0 && !host.sudo_user.is_empty();
        let find_bus =
            host.platform == Platform::Linux && host.runtime_dir.is_empty() && !root_under_sudo;
        let env = if find_bus {
            vec![(
                "XDG_RUNTIME_DIR".to_owned(),
                format!("/run/user/{}", host.uid),
            )]
        } else {
            Vec::new()
        };
        let mut service = Self {
            host,
            runner,
            env,
            base_dir: base_dir.to_owned(),
            version,
            unit_path: PathBuf::new(),
            log_path: logs_dir.join(LOG_FILE),
        };
        service.unit_path = service.find_unit_path();
        service
    }

    fn supported(&self) -> bool {
        self.host.platform != Platform::Other && !self.host.home.is_empty()
    }

    fn find_unit_path(&self) -> PathBuf {
        let home = Path::new(&self.host.home);
        if !self.supported() {
            return PathBuf::new();
        }
        if self.host.platform == Platform::Mac {
            return home.join("Library").join("LaunchAgents").join(PLIST_FILE);
        }
        // The manager may not share this shell's environment.
        let asked = self.probe(
            "busctl",
            &[
                "--user",
                "--json=short",
                "get-property",
                "org.freedesktop.systemd1",
                "/org/freedesktop/systemd1",
                "org.freedesktop.systemd1.Manager",
                "UnitPath",
            ],
        );
        let paths = asked
            .filter(|ran| ran.code == 0)
            .and_then(|ran| serde_json::from_str::<Value>(&ran.stdout).ok());
        let paths: Option<Vec<&str>> = paths
            .as_ref()
            .and_then(|paths| paths["data"].as_array())
            .and_then(|paths| paths.iter().map(Value::as_str).collect());
        let directory = paths
            .and_then(|paths| unit_directory(&paths))
            .map(PathBuf::from);
        directory
            .unwrap_or_else(|| {
                let config = Path::new(&self.host.config_home);
                let config = if config.is_absolute() {
                    config.to_owned()
                } else {
                    home.join(".config")
                };
                config.join("systemd").join("user")
            })
            .join(UNIT_FILE)
    }

    fn run(&self, command: &str, args: &[&str], timeout: Duration) -> Option<Ran> {
        self.runner.run(command, args, &self.env, timeout)
    }

    fn probe(&self, command: &str, args: &[&str]) -> Option<Ran> {
        self.run(command, args, PROBE_TIMEOUT)
    }

    fn succeeds(&self, command: &str, args: &[&str]) -> bool {
        self.probe(command, args).is_some_and(|ran| ran.code == 0)
    }

    fn run_steps(&self, steps: &[Step]) -> Result<(), Failure> {
        for step in steps {
            let args: Vec<&str> = step.args.iter().map(String::as_str).collect();
            let message = match self.run(step.command, &args, step.timeout) {
                Some(ran) if ran.code == 0 => continue,
                Some(ran) => format!(
                    "Background setup failed while {} (exit code {}).",
                    step.name, ran.code
                ),
                None => format!("Background setup failed while {}.", step.name),
            };
            let entry = format!("{} {message}\n", crate::time::now_iso());
            let log = std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&self.log_path);
            let _ = log.and_then(|mut log| std::io::Write::write_all(&mut log, entry.as_bytes()));
            if !step.optional {
                return Err(Failure::error("BootServiceCommandError", message));
            }
        }
        Ok(())
    }

    fn launchd_target(&self) -> String {
        format!("gui/{}/{LAUNCHD_LABEL}", self.host.uid)
    }

    fn stop_steps(&self) -> Vec<Step> {
        let stop = match self.host.platform {
            Platform::Mac => Step {
                optional: true,
                ..step(
                    "stopping the installed launch agent",
                    "launchctl",
                    // Undocumented, but waits for the exit; a bootstrap would fail before it.
                    &["bootout", "--wait", &self.launchd_target()],
                )
            },
            _ => systemctl("stopping the installed service", &["stop", UNIT_FILE]),
        };
        vec![Step {
            timeout: STOP_TIMEOUT,
            ..stop
        }]
    }

    /// Once its start limit trips, systemd refuses every start until the state is cleared.
    fn reset_failed() -> Step {
        Step {
            optional: true,
            ..systemctl(
                "clearing the service's failed state",
                &["reset-failed", UNIT_FILE],
            )
        }
    }

    fn bootstrap(&self, name: &'static str) -> Step {
        let domain = format!("gui/{}", self.host.uid);
        let unit = self.unit_path.to_string_lossy();
        step(name, "launchctl", &["bootstrap", &domain, &unit])
    }

    fn enable_steps() -> Vec<Step> {
        let mut steps: Vec<Step> = reload_units().into();
        steps.push(systemctl("enabling the service", &["enable", UNIT_FILE]));
        steps.push(Self::reset_failed());
        steps
    }

    fn activate_steps(&self) -> Vec<Step> {
        if self.host.platform == Platform::Mac {
            return vec![
                // A persisted `launchctl disable` refuses the bootstrap.
                Step {
                    optional: true,
                    ..step(
                        "enabling the launch agent",
                        "launchctl",
                        &["enable", &self.launchd_target()],
                    )
                },
                self.bootstrap("starting the service"),
            ];
        }
        let mut steps = Self::enable_steps();
        steps.push(systemctl("starting the service", &["restart", UNIT_FILE]));
        steps
    }

    fn start_steps(&self) -> Vec<Step> {
        let name = "restarting the service after a failed update";
        if self.host.platform == Platform::Mac {
            return vec![self.bootstrap(name)];
        }
        vec![
            Self::reset_failed(),
            systemctl(name, &["restart", UNIT_FILE]),
        ]
    }

    fn read_unit(&self) -> Option<String> {
        let bytes = std::fs::read(&self.unit_path).ok()?;
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn serves_this_home(&self, unit_home: &str) -> bool {
        let real = |path: &Path| {
            std::fs::canonicalize(path).unwrap_or_else(|_| crate::config::absolute(path))
        };
        real(Path::new(unit_home)) == real(&self.base_dir)
    }

    fn runtime_file(&self, name: &str) -> PathBuf {
        self.base_dir.join("runtime").join(name)
    }

    /// The unit an install of this version writes; `None` for a home systemd cannot run from.
    fn render(&self, unit: &str) -> Option<String> {
        let program = self
            .base_dir
            .join("runtime")
            .join("versions")
            .join(&self.version)
            .join("t3");
        let program = program.to_string_lossy();
        let base_dir = self.base_dir.to_string_lossy();
        let log = self.log_path.to_string_lossy();
        let bin_dir = Some(self.host.install_bin_dir.clone())
            .filter(|dir| !dir.is_empty())
            .or_else(|| unit_variable(unit, "T3CODE_INSTALL_BIN_DIR"))
            .filter(|dir| !dir.is_empty());
        if self.host.platform == Platform::Mac {
            let entry = |name: &str, value: &str| {
                format!(
                    "    <key>{name}</key>\n    <string>{}</string>\n",
                    escape_xml(value)
                )
            };
            let bin_dir = bin_dir
                .map(|dir| entry("T3CODE_INSTALL_BIN_DIR", &dir))
                .unwrap_or_default();
            let (program, log) = (escape_xml(&program), escape_xml(&log));
            return Some(format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{program}</string>
    <string>__service-launcher</string>
  </array>
  <key>EnvironmentVariables</key>
  <dict>
    <key>PATH</key>
    <string></string>
{}{bin_dir}{}  </dict>
  <key>WorkingDirectory</key>
  <string>{}</string>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ThrottleInterval</key>
  <integer>5</integer>
  <key>ExitTimeOut</key>
  <integer>90</integer>
  <key>ProcessType</key>
  <string>Interactive</string>
  <key>StandardOutPath</key>
  <string>{log}</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#,
                entry("T3CODE_HOME", &base_dir),
                entry(UNIT_ENV, PLIST_FILE),
                escape_xml(&self.host.home)
            ));
        }
        if program.contains(|c: char| c < ' ' || "\x7f\"'\\".contains(c)) {
            return None;
        }
        let bin_dir = bin_dir
            .map(|dir| {
                format!(
                    "Environment=T3CODE_INSTALL_BIN_DIR={}\n",
                    quote_systemd(&dir)
                )
            })
            .unwrap_or_default();
        let log = log.replace('%', "%%");
        Some(format!(
            "[Unit]
Description=T3 Code server
StartLimitIntervalSec=300
StartLimitBurst=5

[Service]
Type=simple
WorkingDirectory=%h
Environment=T3CODE_HOME={}
{bin_dir}Environment={UNIT_ENV}={UNIT_FILE}
ExecStart={} __service-launcher
KillMode=mixed
OOMPolicy=continue
Restart=always
RestartSec=5
CPUWeight=1000
IOWeight=1000
MemoryLow=1536M
OOMScoreAdjust=100
StandardOutput=append:{log}
StandardError=append:{log}

[Install]
WantedBy=default.target
",
            quote_systemd(&base_dir),
            quote_systemd(&program)
        ))
    }

    /// What keeps systemd from running a service of this user at all.
    fn systemd_prerequisites(&self) -> Vec<Problem> {
        let mut problems = Vec::new();
        let manager = self.succeeds("systemctl", &["--user", "show-environment"]);
        if !manager {
            problems.push(Problem::UserManagerUnavailable);
        }
        let uid = self.host.uid.to_string();
        let linger = ["show-user", &uid, "--property=Linger", "--value"];
        let linger = self.probe("loginctl", &linger).filter(|ran| ran.code == 0);
        match linger.as_ref().map(|ran| ran.stdout.trim()) {
            Some("yes") => {}
            Some("no") => problems.push(Problem::LingerDisabled),
            _ => problems.push(Problem::LingerUnavailable),
        }
        problems
    }

    fn systemd_problems(&self) -> Vec<Problem> {
        let mut problems = self.systemd_prerequisites();
        if !problems.contains(&Problem::UserManagerUnavailable) {
            let enabled = self.probe("systemctl", &["--user", "is-enabled", UNIT_FILE]);
            if !enabled.is_some_and(|ran| ran.code == 0 && ran.stdout.trim() == "enabled") {
                problems.push(Problem::ServiceDisabled);
            }
            if !self.succeeds("systemctl", &["--user", "is-active", UNIT_FILE]) {
                problems.push(Problem::ServiceStopped);
            }
        }
        problems
    }

    fn launchd_loaded(&self) -> bool {
        self.succeeds("launchctl", &["print", &self.launchd_target()])
    }

    fn launchd_problems(&self) -> Vec<Problem> {
        let mut problems = Vec::new();
        let domain = format!("gui/{}", self.host.uid);
        let disabled = self.probe("launchctl", &["print-disabled", &domain]);
        // Older versions print `true` for `disabled`.
        let marks = ["disabled", "true"].map(|word| format!("\"{LAUNCHD_LABEL}\" => {word}"));
        if disabled
            .is_some_and(|ran| ran.code == 0 && marks.iter().any(|mark| ran.stdout.contains(mark)))
        {
            problems.push(Problem::ServiceDisabled);
        }
        if !self.launchd_loaded() {
            problems.push(Problem::ServiceStopped);
        }
        problems
    }

    pub fn status(&self) -> Status {
        let paths = Status {
            unit_path: self.unit_path.to_string_lossy().into_owned(),
            log_path: self.log_path.to_string_lossy().into_owned(),
            supported: self.supported(),
            ..Status::default()
        };
        let Some(unit) = self.read_unit().filter(|_| paths.supported) else {
            return paths;
        };
        let version_dir = self.runtime_file("versions").join(&self.version);
        let complete = std::fs::read_to_string(version_dir.join(".install-complete"));
        let (installed_version, settled) = std::fs::read_to_string(self.runtime_file(STATE_FILE))
            .map_or((None, false), |text| read_state(&text));
        let installed_base_dir = unit_variable(&unit, "T3CODE_HOME");
        let other_base_dir = installed_base_dir
            .clone()
            .filter(|home| !self.serves_this_home(home));
        // Another spelling of this home is current; repairing it would flip the unit back and
        // forth.
        let ours = match (&installed_base_dir, &other_base_dir) {
            (Some(home), None) if !home.is_empty() => {
                unit.replace(home.as_str(), &self.base_dir.to_string_lossy())
            }
            _ => unit.clone(),
        };
        let mut problems = match self.host.platform {
            Platform::Mac => self.launchd_problems(),
            _ => self.systemd_problems(),
        };
        if self.runtime_file(RESTART_PENDING_FILE).exists() {
            problems.push(Problem::RestartPending);
        }
        let current = problems.is_empty()
            && self
                .render(&unit)
                .is_some_and(|wanted| without_path(&wanted) == without_path(&ours))
            && version_dir.join("t3").exists()
            && complete.is_ok_and(|version| version.trim() == self.version)
            && settled
            && installed_version.as_deref() == Some(&self.version);
        Status {
            installed: true,
            current,
            installed_version,
            installed_base_dir,
            other_base_dir,
            problems,
            ..paths
        }
    }

    pub fn require_supported(&self) -> Result<(), Failure> {
        if self.supported() {
            return Ok(());
        }
        let platform = match std::env::consts::OS {
            "macos" => "darwin",
            "windows" => "win32",
            platform => platform,
        };
        Err(Failure::error(
            "BootServiceUnsupportedError",
            format!(
                "Background setup supports Linux with systemd, macOS with launchd, and Windows with Task Scheduler; this machine reports '{platform}'."
            ),
        ))
    }

    /// The installed unit, when it serves this home.
    fn own_unit(&self) -> Option<String> {
        let unit = self.read_unit()?;
        let home = unit_variable(&unit, "T3CODE_HOME")?;
        self.serves_this_home(&home).then_some(unit)
    }

    /// Runs `steps` with the marker that tells the outgoing server to keep its relay tunnel.
    fn stop_for_restart(&self, steps: &[Step], queued: bool) -> Result<(), Failure> {
        let marker = self.runtime_file(RESTART_MARKER_FILE);
        if std::fs::write(&marker, "").is_err() {
            crate::cli::warn(
                "Could not mark the service restart to preserve its relay tunnel { errorTag: 'PlatformError' }",
            );
        }
        let result = self.run_steps(steps);
        // A server whose restart is only queued still has to read it.
        if !queued || result.is_err() {
            let _ = std::fs::remove_file(&marker);
        }
        result
    }

    pub fn restart(&self) -> Result<Restarted, Failure> {
        self.require_supported()?;
        if self.own_unit().is_none() {
            return Ok(Restarted::Skipped);
        }
        if self.host.inside_unit == UNIT_FILE && self.host.platform == Platform::Linux {
            // Stopping the unit would kill this process before the start.
            self.run_steps(&Self::enable_steps())?;
            let restart = ["restart", "--no-block", UNIT_FILE];
            self.stop_for_restart(&[systemctl("restarting the service", &restart)], true)?;
            return Ok(Restarted::Queued);
        }
        self.stop_for_restart(&self.stop_steps(), false)?;
        self.run_steps(&self.activate_steps()).inspect_err(|_| {
            let _ = self.run_steps(&self.start_steps());
        })?;
        let _ = std::fs::remove_file(self.runtime_file(RESTART_PENDING_FILE));
        Ok(Restarted::Done)
    }

    /// Runs `operation` with this home's service stopped, then starts it again if it was enabled
    /// or running. The operation's own failure is the one reported.
    pub fn with_stopped<T>(
        &self,
        operation: impl FnOnce() -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        if !self.supported() || self.own_unit().is_none() {
            return operation();
        }
        let restore = match self.host.platform {
            Platform::Mac => self.launchd_loaded(),
            _ => {
                let enabled = self.succeeds("systemctl", &["--user", "is-enabled", UNIT_FILE]);
                self.succeeds("systemctl", &["--user", "is-active", UNIT_FILE]) || enabled
            }
        };
        let mut stop = self.stop_steps();
        stop.iter_mut().for_each(|step| step.optional = !restore);
        let result = self.run_steps(&stop).and_then(|()| operation());
        if restore {
            // Start only: activating would also enable a unit the user disabled.
            let started = self.run_steps(&self.start_steps());
            return result.and_then(|value| started.map(|()| value));
        }
        result
    }

    /// `requireSystemdPrerequisites`: turns lingering on when that is all that is missing.
    fn require_prerequisites(&self) -> Result<(), Failure> {
        let refused = |problem: Problem| {
            let advice = problem.advice("t3 service install", "t3 service restart");
            Failure::error(
                "BootServicePrerequisiteError",
                format!("[{}] {advice}", problem.name()),
            )
        };
        let problems = self.systemd_prerequisites();
        let Some(&first) = problems.first() else {
            return Ok(());
        };
        let has = |problem| problems.contains(&problem);
        let disabled = has(Problem::LingerDisabled);
        // logind reports a user without a session, whose manager does not run yet, this way.
        let no_session = has(Problem::LingerUnavailable) && has(Problem::UserManagerUnavailable);
        let root_under_sudo = self.host.uid == 0 && !self.host.sudo_user.is_empty();
        if root_under_sudo || !(disabled || no_session) {
            return Err(refused(first));
        }
        let uid = self.host.uid.to_string();
        self.run_steps(&[step(
            "enabling lingering for this user",
            "loginctl",
            &["enable-linger", "--no-ask-password", &uid],
        )])
        .map_err(|_| {
            refused(if disabled {
                Problem::LingerDisabled
            } else {
                first
            })
        })?;
        // The user manager starts on its own time.
        let mut remaining = self.systemd_prerequisites();
        for _ in 0..10 {
            if !remaining.contains(&Problem::UserManagerUnavailable) {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
            remaining = self.systemd_prerequisites();
        }
        remaining.first().map_or(Ok(()), |&left| Err(refused(left)))
    }

    /// What must hold before an install downloads anything, and the service as it is then: a user
    /// manager that only now started may read its units from another folder.
    pub fn ready_to_install(&self) -> Result<Self, Failure> {
        self.require_supported()?;
        let mut service = self.clone();
        if self.host.platform == Platform::Linux {
            if self.render("").is_none() {
                return Err(Failure::User(format!(
                    "systemd cannot run T3 Code from {}: the path contains a quote, backslash or control character. Choose another T3 home with --base-dir.",
                    Value::from(&*self.base_dir.to_string_lossy())
                )));
            }
            self.require_prerequisites()?;
            service.unit_path = self.find_unit_path();
        }
        service.refuse_other_home()?;
        Ok(service)
    }

    /// The unit is one per user. Rewriting one that serves another home would move the service
    /// onto this home's data, which looks like every thread vanished.
    fn refuse_other_home(&self) -> Result<(), Failure> {
        let home = self
            .read_unit()
            .and_then(|unit| unit_variable(&unit, "T3CODE_HOME"));
        match home.filter(|home| !self.serves_this_home(home)) {
            Some(home) => Err(super::serves_other_home(&home, &self.base_dir)),
            None => Ok(()),
        }
    }

    /// Makes this version, which is unpacked already, the one the service runs.
    pub fn install(&self, options: InstallOptions) -> Result<Installed, Failure> {
        let installed = self.unit_path.exists();
        let restarts = installed && options.start;
        if restarts && self.host.inside_unit == UNIT_FILE && self.host.platform == Platform::Linux {
            self.hand_off_install(options)?;
            return Ok(Installed::HandedOff);
        }
        // Before the locks, which the launcher may be waiting for.
        if restarts {
            self.stop_for_restart(&self.stop_steps(), false)?;
        }
        let result = self.select(options).and_then(|()| {
            if options.start {
                self.run_steps(&self.activate_steps())?;
                self.clear_restart_pending()?;
            }
            Ok(())
        });
        if result.is_err() && restarts {
            let _ = self.run_steps(&self.start_steps());
        }
        result.map(|()| Installed::Done)
    }

    /// Runs the same install from outside the service, which stops it first.
    fn hand_off_install(&self, options: InstallOptions) -> Result<(), Failure> {
        let log = self.log_path.to_string_lossy();
        let (output, error) = (
            format!("--property=StandardOutput=append:{log}"),
            format!("--property=StandardError=append:{log}"),
        );
        let unset = format!("--setenv={UNIT_ENV}=");
        let program = super::launcher::version_dir(&self.base_dir, &self.version).join("t3");
        let program = program.to_string_lossy();
        // systemd expands `$VAR` in arguments, though not in the program's path.
        let base_dir = self.base_dir.to_string_lossy().replace('$', "$$");
        let mut args = vec!["--user", "--collect", "--quiet", &output, &error, &unset];
        args.extend([&*program, "service", "install", "--base-dir", &base_dir]);
        args.extend(options.allow_downgrade.then_some("--allow-downgrade"));
        self.run_steps(&[step(
            "handing the install to a transient unit",
            "systemd-run",
            &args,
        )])
    }

    /// Writes the state and then the unit, each only while nobody else does.
    fn select(&self, options: InstallOptions) -> Result<(), Failure> {
        let failed = |_: std::io::Error| install_failed();
        let state_path = State::path(&self.base_dir);
        let _state = SelectionLock::acquire(&state_path).map_err(failed)?;
        let _unit = SelectionLock::acquire(&self.unit_path).map_err(failed)?;
        let unit = self.read_unit();
        // Read only now: a remote update may have finished since the command looked.
        if let Ok(text) = std::fs::read_to_string(&state_path) {
            let (active, _) = read_state(&text);
            let state: Value = serde_json::from_str(&text).unwrap_or_default();
            if state["update"]["status"] == "pending" {
                let recovery = active.filter(|_| unit.is_none()).map(|active| {
                    let quote = |path: &Path| {
                        format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"))
                    };
                    let program = super::launcher::version_dir(&self.base_dir, &active).join("t3");
                    format!(
                        "T3CODE_HOME={} {} __service-launcher",
                        quote(&self.base_dir),
                        quote(&program)
                    )
                });
                return Err(update_pending(recovery.as_deref()));
            }
            // An uninstall keeps the state, so without a unit there is nothing to downgrade.
            if let Some(active) = active.filter(|_| unit.is_some()) {
                super::refuse_downgrade(&active, &self.version, options.allow_downgrade)?;
            }
        }
        // The files may match the new version even when it does not start; an install then still
        // has something to do.
        let pending = self.runtime_file(RESTART_PENDING_FILE);
        std::fs::write(pending, format!("{}\n", self.version)).map_err(failed)?;
        let text = self
            .render(unit.as_deref().unwrap_or_default())
            .ok_or_else(install_failed)?;
        State::on(&self.version)
            .write(&self.base_dir)
            .map_err(failed)?;
        replace_durably(&self.unit_path, text.as_bytes()).map_err(failed)
    }

    fn clear_restart_pending(&self) -> Result<(), Failure> {
        let failed = |_: std::io::Error| install_failed();
        let _state = SelectionLock::acquire(&State::path(&self.base_dir)).map_err(failed)?;
        let selected = State::read(&self.base_dir).map_err(failed)?;
        // Another install may have selected a version that still waits for a restart.
        if selected.is_some_and(|state| state == State::on(&self.version)) {
            let _ = std::fs::remove_file(self.runtime_file(RESTART_PENDING_FILE));
        }
        Ok(())
    }

    /// The version whose launcher the unit starts.
    pub fn unit_version(&self) -> Option<String> {
        Some(PROGRAM.captures(&self.read_unit()?)?["version"].to_owned())
    }

    /// The program the unit starts.
    pub fn unit_program(&self) -> Option<String> {
        Some(PROGRAM.captures(&self.read_unit()?)?["program"].to_owned())
    }

    /// Where the service manager appends what the service prints.
    pub fn unit_log(&self) -> Option<PathBuf> {
        let unit = self.read_unit()?;
        let of_systemd = unit
            .lines()
            .find_map(|line| line.strip_prefix("StandardOutput=append:"))
            .map(|path| path.trim().replace("%%", "%"));
        let of_launchd = || {
            let (_, rest) = unit.split_once("<key>StandardOutPath</key>")?;
            let value = rest.trim_start().strip_prefix("<string>")?;
            Some(unescape_xml(value.split_once("</string>")?.0))
        };
        of_systemd.or_else(of_launchd).map(PathBuf::from)
    }

    /// `repointServiceUnit`: makes the unit start the launcher of `version`, unless it names a
    /// newer one, serves another home or `is_selected` no longer holds.
    pub fn repoint(&self, version: &str, is_selected: impl Fn() -> bool) -> std::io::Result<()> {
        // Not the state's lock as well: an install takes that one first and then waits for this.
        let _lock = SelectionLock::acquire(&self.unit_path)?;
        if !is_selected() {
            return Ok(());
        }
        let Some(unit) = self.own_unit() else {
            return Ok(());
        };
        let Some(found) = PROGRAM
            .captures(&unit)
            .and_then(|found| found.name("version"))
        else {
            return Ok(());
        };
        let current = found.as_str();
        if is_exact_version(current) && compare_versions(current, version).is_ge() {
            return Ok(());
        }
        let text = format!(
            "{}{version}{}",
            &unit[..found.start()],
            &unit[found.end()..]
        );
        replace_durably(&self.unit_path, text.as_bytes())?;
        if self.host.platform == Platform::Linux {
            let _ = self.run_steps(&reload_units());
        }
        Ok(())
    }

    /// Stops and removes the unit; `false` when there is none.
    pub fn uninstall(&self) -> Result<bool, Failure> {
        self.require_supported()?;
        if !self.unit_path.exists() {
            return Ok(false);
        }
        let deactivate = match self.host.platform {
            Platform::Mac => Step {
                optional: true,
                ..step(
                    "stopping the service",
                    "launchctl",
                    &["bootout", "--wait", &self.launchd_target()],
                )
            },
            _ => systemctl("stopping the service", &["disable", "--now", UNIT_FILE]),
        };
        self.run_steps(&[Step {
            timeout: STOP_TIMEOUT,
            ..deactivate
        }])?;
        std::fs::remove_file(&self.unit_path).map_err(|_| install_failed())?;
        if self.host.platform == Platform::Linux {
            self.run_steps(&reload_units())?;
        }
        Ok(true)
    }
}

/// The program of a unit, up to and with the folder of its version.
static PROGRAM: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?m)(?:^ExecStart="?|<key>ProgramArguments</key>\s*<array>\s*<string>)(?P<program>[^\n<"]*/runtime/versions/(?P<version>[^/\n<"]+)/t3)\b"#,
    )
    .expect("program pattern")
});

/// A launch agent's PATH is the installing shell's, which says nothing about the service.
fn without_path(unit: &str) -> String {
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(<key>PATH</key>\n\s*<string>)[^<]*(</string>)").expect("path pattern")
    });
    PATH.replace(unit, "$1$2").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::cmp::Ordering;

    #[test]
    fn versions_are_in_release_order() {
        let order = [
            "0.0.9",
            "0.1.0-nightly.2",
            "0.1.0-nightly.10",
            "0.1.0-rc",
            "0.1.0",
        ];
        for pair in order.windows(2) {
            assert_eq!(
                compare_versions(pair[0], pair[1]),
                Ordering::Less,
                "{pair:?}"
            );
        }
        assert_eq!(compare_versions("1.2.3+a", "1.2.3+b"), Ordering::Equal);
    }

    /// Answers every command with success and remembers it.
    #[derive(Default)]
    struct Recorded(RefCell<Vec<String>>);

    impl Runner for Recorded {
        fn run(
            &self,
            command: &str,
            args: &[&str],
            _env: &[(String, String)],
            _timeout: Duration,
        ) -> Option<Ran> {
            let line = format!("{command} {}", args.join(" "));
            self.0.borrow_mut().push(line);
            Some(Ran {
                code: 0,
                stdout: String::new(),
            })
        }
    }

    #[test]
    fn a_repair_stops_only_the_service_of_its_own_home() {
        let dir = std::env::temp_dir().join(format!("t3-service-{}", uuid::Uuid::new_v4()));
        let units = dir.join(".config/systemd/user");
        let base = dir.join("it's 100% mine");
        std::fs::create_dir_all(&units).unwrap();
        std::fs::create_dir_all(&base).unwrap();
        let host = Host {
            platform: Platform::Linux,
            home: dir.to_string_lossy().into_owned(),
            uid: 1000,
            config_home: String::new(),
            runtime_dir: "/run/user/1000".into(),
            install_bin_dir: String::new(),
            inside_unit: String::new(),
            sudo_user: String::new(),
        };
        for (home, stops) in [(base.clone(), true), (dir.join("other"), false)] {
            let quoted = quote_systemd(&home.to_string_lossy());
            let unit = format!("[Service]\nEnvironment=T3CODE_HOME={quoted}\n");
            std::fs::write(units.join(UNIT_FILE), unit).unwrap();
            let runner = Recorded::default();
            let service = Service::new(&host, &runner, &base, &dir, "1.0.0".into());
            let failed = service.with_stopped(|| Err::<(), _>(Failure::Exit(3)));
            assert!(matches!(failed, Err(Failure::Exit(3))));
            let ran = runner.0.borrow();
            let has = |word: &str| ran.iter().any(|line| line.contains(word));
            assert_eq!(has("--user stop"), stops, "{ran:?}");
            assert_eq!(has("--user restart"), stops, "{ran:?}");
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
