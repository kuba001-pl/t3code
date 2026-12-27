//! The vendors' own install scripts (`VendorCliInstallation.ts`): they put `claude`, `codex` or
//! `agy` on the PATH like an install by hand. A script that leaves no usable Antigravity CLI is
//! followed by T3's managed runtime, under the same operation.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::process::Command;
use tokio::sync::{broadcast, watch};
use tokio::task::AbortHandle;

use super::antigravity::install::Installation;
use super::child::GroupChild;
use super::codex_installation::{InstallError, failed};
use super::{lock, maintenance};

type Env = Vec<(String, String)>;

const SCRIPT_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const VERSION_TIMEOUT: Duration = Duration::from_secs(30);
/// The fallback's fields a client acts on; a change to any of them makes a finished operation stale.
const SHOWN: [&str; 5] = [
    "operationId",
    "phase",
    "version",
    "installedVersion",
    "canRemove",
];

struct Vendor {
    driver: &'static str,
    name: &'static str,
    binary: &'static str,
    script: &'static str,
}

/// `VENDOR_CLI_INSTALL_COMMANDS`.
const VENDORS: [Vendor; 3] = [
    Vendor {
        driver: "claudeAgent",
        name: "Claude Code",
        binary: "claude",
        script: "curl -fsSL https://claude.ai/install.sh | bash",
    },
    Vendor {
        driver: "codex",
        name: "Codex",
        binary: "codex",
        script: "curl -fsSL https://chatgpt.com/codex/install.sh | CODEX_NON_INTERACTIVE=1 sh",
    },
    Vendor {
        driver: "antigravity",
        name: "Antigravity",
        binary: "agy",
        script: "curl -fsSL https://antigravity.google/cli/install.sh | bash",
    },
];

struct Running {
    operation: String,
    env: BTreeMap<String, String>,
    stop: watch::Sender<bool>,
    done: watch::Receiver<bool>,
}

/// One vendor's installs: the state clients see, and the install that runs.
pub(crate) struct VendorInstall {
    vendor: &'static Vendor,
    gate: tokio::sync::Mutex<()>,
    state: Mutex<Value>,
    changes: broadcast::Sender<Value>,
    running: Mutex<Option<Running>>,
    /// Watches the managed runtime after an operation, so that a later change to it shows.
    follower: Mutex<Option<AbortHandle>>,
}

/// Why an install did not end by itself.
enum Stop {
    Cancelled,
    Failed(InstallError),
}

impl From<InstallError> for Stop {
    fn from(error: InstallError) -> Self {
        Self::Failed(error)
    }
}

struct Installed {
    path: String,
    version: Option<String>,
}

fn is_terminal(state: &Value) -> bool {
    matches!(
        state["phase"].as_str(),
        Some("succeeded" | "failed" | "cancelled")
    )
}

fn idle(driver: &str) -> Value {
    json!({"driver": driver, "operationId": null, "phase": "idle", "downloadedBytes": 0,
        "totalBytes": null, "version": null, "installedVersion": null, "canRemove": false,
        "message": null})
}

/// `VendorCliInstallation`: the installs of a server, which outlive the client that started them.
pub(crate) struct VendorInstalls([Arc<VendorInstall>; 3]);

impl VendorInstalls {
    pub fn new() -> Self {
        Self(VENDORS.each_ref().map(|vendor| {
            Arc::new(VendorInstall {
                vendor,
                gate: tokio::sync::Mutex::default(),
                state: Mutex::new(idle(vendor.driver)),
                changes: broadcast::channel(256).0,
                running: Mutex::default(),
                follower: Mutex::default(),
            })
        }))
    }

    pub fn claude(&self) -> &Arc<VendorInstall> {
        &self.0[0]
    }

    pub fn codex(&self) -> &Arc<VendorInstall> {
        &self.0[1]
    }

    pub fn antigravity(&self) -> &Arc<VendorInstall> {
        &self.0[2]
    }
}

impl VendorInstall {
    pub fn state(&self) -> Value {
        lock(&self.state).clone()
    }

    /// Its changes from now on, and the state now.
    pub fn follow(&self) -> (broadcast::Receiver<Value>, Value) {
        let state = lock(&self.state);
        (self.changes.subscribe(), state.clone())
    }

    fn show(&self, next: Value) {
        let mut state = lock(&self.state);
        *state = next.clone();
        let _ = self.changes.send(next);
    }

    fn update(&self, operation: &str, patch: Value) {
        let mut state = lock(&self.state);
        if state["operationId"] == operation
            && let Value::Object(patch) = patch
        {
            for (key, value) in patch {
                state[key] = value;
            }
            let _ = self.changes.send(state.clone());
        }
    }

    /// The CLI resolves by name on the instance's PATH and prints a version. `agy` also has to be
    /// one this release can run.
    async fn verify(
        &self,
        env: &Env,
        managed: Option<&Arc<Installation>>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<Installed, Stop> {
        if let Some(managed) = managed {
            let found = tokio::select! {
                found = managed.compatible_path(env) => found,
                () = asked(stop) => return Err(Stop::Cancelled),
            };
            let found = found
                .ok_or_else(|| failed("verify", "No compatible Antigravity CLI is on PATH."))?;
            return Ok(Installed {
                path: found.path,
                version: found.version,
            });
        }
        let name = self.vendor.name;
        let path = maintenance::resolve_command(self.vendor.binary, env).ok_or_else(|| {
            failed(
                "verify",
                format!("The {name} installer finished, but T3 Code cannot find the CLI."),
            )
        })?;
        let mut command = Command::new(&path);
        command.arg("--version");
        let grace = Duration::from_secs(2);
        let output = match run(command, env, VERSION_TIMEOUT, grace, stop).await {
            Ran::Ended(0, output) => output,
            Ran::Stopped => return Err(Stop::Cancelled),
            _ => {
                let detail = format!("The {name} CLI was installed but does not start.");
                return Err(failed("verify", detail).into());
            }
        };
        static VERSION: OnceLock<regex::Regex> = OnceLock::new();
        let version = VERSION.get_or_init(|| {
            regex::Regex::new(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?").expect("version pattern")
        });
        let version = version.find(&output).map(|found| found.as_str().to_owned());
        Ok(Installed { path, version })
    }

    /// Runs the vendor's script to the end. What it prints never reaches a client.
    async fn run_script(&self, env: &Env, stop: &mut watch::Receiver<bool>) -> Result<(), Stop> {
        let name = self.vendor.name;
        let mut command = Command::new("/bin/sh");
        command.args(["-c", self.vendor.script]);
        let detail = match run(command, env, SCRIPT_TIMEOUT, Duration::from_secs(5), stop).await {
            Ran::Ended(0, _) => return Ok(()),
            Ran::Stopped => return Err(Stop::Cancelled),
            Ran::Ended(code, _) => format!("The {name} installer failed (exit code {code})."),
            Ran::TimedOut => format!("The {name} installer took too long and was stopped."),
            Ran::NotStarted => format!("Could not run the {name} installer."),
        };
        Err(failed("install", detail).into())
    }

    /// Shows the managed install as this operation's, and cancels it with this one.
    async fn run_managed(
        &self,
        operation: &str,
        managed: &Arc<Installation>,
        seen: &mut Option<Value>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), Stop> {
        let mut mirror = |state: Value| {
            self.update(
                operation,
                json!({"phase": state["phase"], "downloadedBytes": state["downloadedBytes"],
                    "totalBytes": state["totalBytes"], "version": state["version"],
                    "installedVersion": state["installedVersion"],
                    "executablePath": state["executablePath"], "source": state["source"],
                    "canRemove": state["canRemove"], "message": state["message"]}),
            );
            *seen = Some(state);
        };
        let mut changes = managed.changes();
        let started = managed
            .start()
            .await
            .map_err(|error| failed("install", error.detail))?;
        let id = started["operationId"].clone();
        let is_over = id.is_null() || is_terminal(&started);
        mirror(started);
        if is_over {
            return Ok(());
        }
        loop {
            let change = tokio::select! {
                change = changes.recv() => change,
                () = asked(stop) => {
                    let _ = managed.cancel(id.as_str().unwrap_or_default()).await;
                    return Err(Stop::Cancelled);
                }
            };
            let state = match change {
                Ok(state) => state,
                Err(broadcast::error::RecvError::Lagged(_)) => managed.state(),
                Err(broadcast::error::RecvError::Closed) => return Ok(()),
            };
            if state["operationId"] != id {
                continue;
            }
            let is_over = is_terminal(&state);
            mirror(state);
            if is_over {
                return Ok(());
            }
        }
    }

    async fn install(
        &self,
        operation: &str,
        env: &Env,
        managed: Option<&Arc<Installation>>,
        seen: &mut Option<Value>,
        stop: &mut watch::Receiver<bool>,
    ) -> Result<(), Stop> {
        let name = self.vendor.name;
        let succeed = |installed: Installed, seen: &mut Option<Value>| {
            *seen = managed.map(|managed| managed.state());
            self.update(
                operation,
                json!({"phase": "succeeded", "source": "local", "executablePath": installed.path,
                    "installedVersion": installed.version, "version": installed.version,
                    "message": null}),
            );
        };
        // A usable CLI is never installed again.
        match self.verify(env, managed, stop).await {
            Ok(installed) => {
                succeed(installed, seen);
                return Ok(());
            }
            Err(Stop::Cancelled) => return Err(Stop::Cancelled),
            Err(Stop::Failed(_)) => {}
        }
        let message = format!("Running the {name} installer.");
        self.update(
            operation,
            json!({"phase": "downloading", "message": message}),
        );
        let installed = match self.run_script(env, stop).await {
            Ok(()) => {
                let message = format!("Checking the new {name} CLI.");
                self.update(operation, json!({"phase": "verifying", "message": message}));
                self.verify(env, managed, stop).await
            }
            Err(error) => Err(error),
        };
        match (installed, managed) {
            (Ok(installed), _) => {
                succeed(installed, seen);
                Ok(())
            }
            (Err(Stop::Failed(_)), Some(managed)) => {
                eprintln!(
                    "vendor install: the {name} installer left no usable CLI; using T3's runtime"
                );
                self.run_managed(operation, managed, seen, stop).await
            }
            (Err(error), _) => Err(error),
        }
    }

    /// Once the managed runtime changes, this result is stale: going idle shows the runtime's own
    /// state again.
    fn follow_managed(
        self: &Arc<Self>,
        operation: String,
        managed: Arc<Installation>,
        seen: Value,
    ) {
        let install = self.clone();
        let task = tokio::spawn(async move {
            let mut changes = managed.changes();
            let mut state = managed.state();
            while SHOWN.iter().all(|key| state[*key] == seen[*key]) {
                state = match changes.recv().await {
                    Ok(state) => state,
                    Err(broadcast::error::RecvError::Lagged(_)) => managed.state(),
                    Err(broadcast::error::RecvError::Closed) => return,
                };
            }
            if install.state()["operationId"] == operation.as_str() {
                install.show(idle(install.vendor.driver));
            }
        });
        *lock(&self.follower) = Some(task.abort_handle());
    }

    /// `start`: `env` is the instance's environment, with the scripts' folders on the PATH.
    pub async fn start(
        self: &Arc<Self>,
        env: Env,
        managed: Option<Arc<Installation>>,
    ) -> Result<Value, InstallError> {
        let _gate = self.gate.lock().await;
        let name = self.vendor.name;
        let variables: BTreeMap<String, String> = env.iter().cloned().collect();
        let current = self.state();
        if let Some(running) = &*lock(&self.running)
            && !is_terminal(&current)
        {
            // Each environment verifies on its own PATH, so another one cannot share this result.
            if running.env != variables {
                return Err(failed(
                    "install",
                    format!(
                        "Another {name} install is running on this computer. Try again when it finishes."
                    ),
                ));
            }
            return Ok(current);
        }
        let operation = uuid::Uuid::new_v4().to_string();
        let mut next = idle(self.vendor.driver);
        next["operationId"] = json!(operation);
        next["phase"] = json!("verifying");
        next["message"] = json!(format!("Checking for {name}."));
        if let Some(stale) = lock(&self.follower).take() {
            stale.abort();
        }
        self.show(next.clone());
        let (stop, mut stopped) = watch::channel(false);
        let (finished, done) = watch::channel(false);
        *lock(&self.running) = Some(Running {
            operation: operation.clone(),
            env: variables,
            stop,
            done,
        });
        let install = self.clone();
        tokio::spawn(async move {
            let mut seen = None;
            let result = install
                .install(&operation, &env, managed.as_ref(), &mut seen, &mut stopped)
                .await;
            if let Err(error) = result {
                seen = managed.as_ref().map(|managed| managed.state());
                let (phase, message) = match error {
                    Stop::Cancelled => ("cancelled", "Installation cancelled.".to_owned()),
                    Stop::Failed(error) => ("failed", error.detail),
                };
                install.update(&operation, json!({"phase": phase, "message": message}));
            }
            if let Some(managed) = managed {
                let seen = seen.unwrap_or_else(|| managed.state());
                install.follow_managed(operation.clone(), managed, seen);
            }
            lock(&install.running).take_if(|running| running.operation == operation);
            finished.send_replace(true);
        });
        Ok(next)
    }

    /// `cancel`: only this vendor's operation.
    pub async fn cancel(&self, operation: &str) -> Result<Value, InstallError> {
        let running = lock(&self.running)
            .as_ref()
            .filter(|running| running.operation == operation)
            .map(|running| {
                running.stop.send_replace(true);
                running.done.clone()
            });
        if let Some(mut done) = running {
            let _ = done.wait_for(|done| *done).await;
        } else if self.state()["operationId"] != operation {
            return Err(failed(
                "cancel",
                "This installation is no longer current. Refresh its status before cancelling.",
            ));
        }
        Ok(self.state())
    }
}

/// Waits until the user cancels.
async fn asked(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|stop| *stop).await.is_err() {
        std::future::pending::<()>().await;
    }
}

enum Ran {
    /// Its exit code, and the start of what it printed.
    Ended(i32, String),
    Stopped,
    TimedOut,
    NotStarted,
}

/// Runs a program without a terminal or input: a script that asks a question reads end-of-file and
/// stops. Stopping it ends its whole process group, `grace` after it was asked to.
async fn run(
    mut command: Command,
    env: &Env,
    limit: Duration,
    grace: Duration,
    stop: &mut watch::Receiver<bool>,
) -> Ran {
    command
        .env_clear()
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(home) = std::env::home_dir() {
        command.current_dir(home);
    }
    let Ok(mut child) = GroupChild::spawn(&mut command) else {
        return Ran::NotStarted;
    };
    let stdout = child.inner().stdout.take();
    let stderr = child.inner().stderr.take();
    let ended = {
        let work = async {
            let (out, err, status) = tokio::join!(head(stdout), head(stderr), child.inner().wait());
            let code = status.ok().and_then(|status| {
                use std::os::unix::process::ExitStatusExt as _;
                status.code().or_else(|| Some(128 + status.signal()?))
            });
            Ran::Ended(code.unwrap_or(1), out + &err)
        };
        tokio::select! {
            ended = work => ended,
            () = asked(stop) => Ran::Stopped,
            () = tokio::time::sleep(limit) => Ran::TimedOut,
        }
    };
    match ended {
        Ran::Ended(..) => child.kill().await,
        _ => child.stop(true, grace).await,
    }
    ended
}

/// The first 4 KiB of a stream, which is read to its end.
async fn head(stream: Option<impl AsyncRead + Unpin>) -> String {
    let Some(mut stream) = stream else {
        return String::new();
    };
    let (mut kept, mut chunk) = (Vec::new(), [0; 4096]);
    while let Ok(read @ 1..) = stream.read(&mut chunk).await {
        let room = 4096_usize.saturating_sub(kept.len());
        kept.extend_from_slice(&chunk[..read.min(room)]);
    }
    String::from_utf8_lossy(&kept).into_owned()
}
