//! Where agents run (`packages/shared/src/AgentScope.ts`, `process/agentScope.ts`): on Linux with a
//! systemd user manager each agent gets a scope of its own in a slice with memory limits, so agents
//! run out of memory before the server and the login session do, and everything an agent left behind
//! ends with it. Without systemd an agent still gets a higher OOM score; other platforms start it
//! as it is.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::Duration;

use indexmap::IndexMap;
use sha2::{Digest as _, Sha256};
use tokio::process::Command;
use tokio::task::JoinSet;

use crate::provider_processes::{self, ProviderProcesses};

const AGENT_SLICE: &str = "app-t3code-agents.slice";
/// Owns every agent slice and competes with the server's unit or scope under app.slice.
const AGENTS_PARENT_SLICE: &str = "app-t3code.slice";
/// Low weights yield CPU and disk to the server under contention. `TasksMax` keeps agents below
/// logind's 33% per-user task limit, leaving forks for the server.
const AGENTS_PARENT_PROPERTIES: [&str; 3] = ["CPUWeight=10", "IOWeight=10", "TasksMax=25%"];
/// systemd's default 90 s stop timeout would outlast our leftover-agent wait. Delegation lets
/// rootless containers manage their own cgroups.
const SCOPE_OPTIONS: [&str; 2] = ["--property=TimeoutStopSec=10s", "--property=Delegate=yes"];
const RUN_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_LEFTOVERS_TIMEOUT: Duration = Duration::from_secs(30);
const STOPPING_POLL_INTERVAL: Duration = Duration::from_millis(100);
const STOPPING_POLL_ATTEMPTS: usize = 20;
const CLEAR_FAILED_INTERVAL: Duration = Duration::from_secs(1);
const CLEAR_FAILED_ATTEMPTS: usize = 120;
const MAX_TRACKED_THREADS: usize = 500;
/// How long a stopping server waits for the scopes of the agents it just ended.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const GIB: u64 = 1024 * 1024 * 1024;

/// Above the user manager's default (200) so agents die before the session, but close to it: jobs
/// agents detach with `systemd-run --user` get that default.
const RAISE_OOM_SCORE: &str = "{ echo 300 >/proc/self/oom_score_adj; } 2>/dev/null";

/// The machine a scope is made on. Tests point it at stand-ins, so that none reaches the real one.
pub struct Host {
    pub path: String,
    pub runtime_dir: Option<String>,
    pub cgroup_root: PathBuf,
    pub meminfo: PathBuf,
}

impl Host {
    pub fn this_machine() -> Self {
        Self {
            path: std::env::var("PATH").unwrap_or_default(),
            runtime_dir: std::env::var("XDG_RUNTIME_DIR").ok(),
            cgroup_root: "/sys/fs/cgroup".into(),
            meminfo: "/proc/meminfo".into(),
        }
    }
}

/// Whose scope a process gets.
#[derive(Clone, Copy, Default)]
pub struct Agent<'a> {
    pub name: &'a str,
    /// The one thread it works for.
    pub thread_id: Option<&'a str>,
    /// Terminals may survive restarts; agents must stay eligible for leftover cleanup.
    pub survives_restart: bool,
    /// Keeps a process several threads share running after a tool ran out of memory.
    pub shared: bool,
}

impl<'a> Agent<'a> {
    pub fn named(name: &'a str) -> Self {
        Self {
            name,
            ..Self::default()
        }
    }
}

pub struct Launch {
    pub command: String,
    pub args: Vec<String>,
    pub unit: Option<Unit>,
}

/// The scope an agent runs in.
pub struct Unit {
    name: String,
    scopes: Arc<AgentScope>,
}

impl Unit {
    /// Reaps what the agent left once it is gone, descendants outside its process group included.
    pub fn stop_after(self, pid: i32) {
        let scopes = self.scopes.clone();
        scopes.spawn(async move {
            provider_processes::exited(pid).await;
            self.scopes.stop(&self.name).await;
        });
    }

    pub fn stop_now(self) {
        let scopes = self.scopes.clone();
        scopes.spawn(async move { self.scopes.stop(&self.name).await });
    }
}

struct Systemd {
    run: String,
    ctl: String,
    runtime_dir: String,
    supports_oom_policy: bool,
}

impl Systemd {
    /// A shared scope goes on after an OOM kill, which then cannot be told to be one thread's.
    fn continues(&self, agent: &Agent<'_>) -> bool {
        agent.shared && self.supports_oom_policy
    }
}

struct Tracked {
    unit: String,
    oom_killed: bool,
    /// Serves other threads too: tracked only to tell an OOM kill on an old systemd.
    shared: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlGroups {
    /// Relative to the cgroup root.
    pub slice: String,
    pub scopes: Vec<ControlGroup>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ControlGroup {
    pub path: String,
    /// `None` for a process several threads share.
    pub thread_id: Option<String>,
    /// What launched it, such as `claude` or `codex`.
    pub agent: String,
}

struct ScopeState {
    load_state: String,
    active_state: String,
    result: String,
    oom_policy: String,
    oom_kills: Option<u64>,
    populated: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
enum Status {
    OomKilled,
    Gone,
    Running,
    Stopping,
}

/// Pipes can close before systemd records an OOM kill, so stopping, empty or OOM-counted scopes
/// remain pending.
fn classify(state: &ScopeState) -> Status {
    if state.result == "oom-kill" {
        Status::OomKilled
    } else if state.load_state != "loaded" || matches!(&*state.active_state, "inactive" | "failed")
    {
        Status::Gone
    } else if state.active_state == "deactivating"
        || state.oom_kills.unwrap_or(0) > 0
        || state.populated == Some(false)
    {
        Status::Stopping
    } else {
        Status::Running
    }
}

struct Output {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl Output {
    fn ok(&self) -> bool {
        self.code == Some(0)
    }
}

pub struct AgentScope {
    host: Host,
    shell: String,
    owned_slice: String,
    systemd: Option<Systemd>,
    /// Launches record the CLI, so a restarted server can end what the crashed one left.
    processes: Option<ProviderProcesses>,
    scopes: Mutex<IndexMap<String, Tracked>>,
    slice_group: Mutex<Option<String>>,
    /// The memory total and whether there is swap, as the limits in force were made from.
    applied: tokio::sync::Mutex<Option<(u64, bool)>>,
    tasks: Mutex<JoinSet<()>>,
}

static CURRENT: OnceLock<Arc<AgentScope>> = OnceLock::new();

/// The running server's scopes; everything starts as it is where no server set them up.
pub fn current() -> Option<&'static Arc<AgentScope>> {
    CURRENT.get()
}

/// Sets the server's scopes up. Startup waits for it: no run may be recovered or continued while
/// a previous server's agents still work.
pub async fn install(host: Host, state_dir: &Path) {
    if !cfg!(target_os = "linux") {
        return;
    }
    let processes = match ProviderProcesses::start(state_dir).await {
        Ok(processes) => Some(processes),
        Err(error) => {
            crate::cli::warn(&format!("Could not record provider processes: {error}"));
            None
        }
    };
    let scope = AgentScope::start(host, state_dir, processes).await;
    let _ = CURRENT.set(scope);
}

/// `AgentScope.wrap` of the running server. `env` is what the agent gets on top of the server's
/// environment; its `PATH` finds the command.
pub async fn wrap(
    agent: &Agent<'_>,
    command: &str,
    args: &[String],
    env: &[(String, String)],
) -> Launch {
    let path = env.iter().rev().find(|(name, _)| name == "PATH");
    let path = path.map(|(_, path)| path.as_str());
    match current() {
        Some(scope) => scope.wrap(agent, command, args, path).await,
        None => as_it_is(command, args),
    }
}

/// A terminal's shell, by its full path. Terminals may survive a restart of the server.
pub fn wrap_terminal(shell: &str, args: &[String]) -> Launch {
    let Some(scope) = current() else {
        return as_it_is(shell, args);
    };
    let limits = scope.clone();
    scope.spawn(async move {
        if let Some(systemd) = &limits.systemd {
            limits.apply_memory_limits(&systemd.ctl).await;
        }
    });
    let agent = Agent {
        survives_restart: true,
        ..Agent::named("terminal")
    };
    scope.launch(&agent, shell.to_owned(), args)
}

/// Whether the thread's agent was killed because memory ran out.
pub async fn oom_killed(thread_id: &str) -> bool {
    match current() {
        Some(scope) => scope.oom_killed(thread_id).await,
        None => false,
    }
}

/// Kills the thread's own agent and all it started; `false` where nothing holds them together.
pub async fn kill(thread_id: &str) -> bool {
    match current() {
        Some(scope) => scope.kill(thread_id).await,
        None => false,
    }
}

/// The groups agents run in, where scopes are on and the first agent started their slice.
pub async fn control_groups() -> Option<ControlGroups> {
    match current() {
        Some(scope) => scope.control_groups().await,
        None => None,
    }
}

/// Forgets the thread's scope: a new provider session is about to open for it.
pub async fn clear(thread_id: &str) {
    if let Some(scope) = current() {
        scope.clear(thread_id).await;
    }
}

/// Forgets a scope of the thread's own: it works in another thread's process from now on.
pub async fn clear_own(thread_id: &str) {
    if let Some(scope) = current()
        && lock(&scope.scopes)
            .get(thread_id)
            .is_some_and(|tracked| !tracked.shared)
    {
        scope.clear(thread_id).await;
    }
}

/// The thread an agent's own environment names.
pub fn thread_in(env: &[(String, String)]) -> Option<&str> {
    let thread = env.iter().find(|(name, _)| name == "T3CODE_THREAD_ID");
    thread.map(|(_, thread)| thread.as_str())
}

/// Records a CLI until the result is dropped.
pub fn register(pid: i32) -> std::io::Result<Option<provider_processes::Registration>> {
    current()
        .and_then(|scope| scope.processes.as_ref())
        .map(|processes| processes.register(pid))
        .transpose()
}

pub fn as_it_is(command: &str, args: &[String]) -> Launch {
    Launch {
        command: command.to_owned(),
        args: args.to_vec(),
        unit: None,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn info(message: &str) {
    println!("{}", crate::cli::log("INFO", message));
}

fn owned_slice(state_dir: &Path) -> String {
    let hash = Sha256::digest(state_dir.to_string_lossy().as_bytes());
    let hash: String = hash
        .iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("app-t3code-agents-{hash}.slice")
}

/// Agents leave about 6 GB free before throttling and 4 GB before an OOM kill (at least half and
/// three quarters of RAM go to agents) so the server and sshd keep working. Without swap,
/// `MemoryHigh` stalls every agent and never reaches the kill.
fn memory_limits(total: u64, has_swap: bool) -> [String; 2] {
    let high = if has_swap {
        total.saturating_sub(6 * GIB).max(total / 2).to_string()
    } else {
        "infinity".to_owned()
    };
    let max = total.saturating_sub(4 * GIB).max(total * 3 / 4);
    [format!("MemoryHigh={high}"), format!("MemoryMax={max}")]
}

fn key_values(text: &str) -> HashMap<&str, &str> {
    text.lines()
        .filter_map(|line| line.split_once('='))
        .filter(|(key, _)| !key.is_empty())
        .map(|(key, value)| (key, value.trim()))
        .collect()
}

fn counter(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))?
        .parse()
        .ok()
}

fn unit_name(name: &str) -> String {
    let id = uuid::Uuid::new_v4().simple().to_string();
    format!("t3code-{name}-{}.scope", &id[..8])
}

/// What launched a scope, by its unit's name.
fn agent_of(unit: &str) -> Option<&str> {
    let (name, id) = unit
        .strip_prefix("t3code-")?
        .strip_suffix(".scope")?
        .rsplit_once('-')?;
    let is_id = id.len() == 8 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    (is_id && !name.is_empty()).then_some(name)
}

/// `resolveCommandPath`, on `path`.
fn resolve(command: &str, path: &str) -> Option<String> {
    crate::provider::maintenance::resolve_command(
        command,
        &vec![("PATH".to_owned(), path.to_owned())],
    )
}

/// systemd-run does not search the caller's folder. `..` stays as spelled: collapsing it would skip
/// a symlinked parent folder.
fn anchor(resolved: String) -> String {
    if resolved.starts_with('/') {
        return resolved;
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    format!("{}/{resolved}", cwd.display())
}

async fn run(command: &str, args: &[&str], timeout: Duration) -> Option<Output> {
    let output = Command::new(command)
        .args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(timeout, output).await.ok()?.ok()?;
    Some(Output {
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    })
}

async fn set_properties(ctl: &str, slice: &str, properties: &[&str]) -> bool {
    let args = [&["--user", "set-property", "--runtime", slice], properties].concat();
    let result = run(ctl, &args, RUN_TIMEOUT).await;
    if result.as_ref().is_some_and(Output::ok) {
        return true;
    }
    crate::cli::warn(&format!(
        "Could not set resource limits on an agents slice. slice={slice} properties={} stderr={}",
        properties.join(" "),
        result.map(|result| result.stderr).unwrap_or_default()
    ));
    false
}

impl AgentScope {
    pub async fn start(
        host: Host,
        state_dir: &Path,
        processes: Option<ProviderProcesses>,
    ) -> Arc<Self> {
        // Termux and similar hosts have no /bin/sh, only an `sh` on PATH.
        let shell = if Path::new("/bin/sh").exists() {
            "/bin/sh".to_owned()
        } else {
            anchor(resolve("sh", &host.path).unwrap_or_else(|| "/bin/sh".to_owned()))
        };
        let mut scope = Self {
            host,
            shell,
            owned_slice: owned_slice(state_dir),
            systemd: None,
            processes,
            scopes: Mutex::default(),
            slice_group: Mutex::default(),
            applied: tokio::sync::Mutex::default(),
            tasks: Mutex::default(),
        };
        scope.systemd = scope.find_systemd().await;
        Arc::new(scope)
    }

    async fn find_systemd(&self) -> Option<Systemd> {
        let Some(runtime_dir) = self.host.runtime_dir.clone().filter(|dir| !dir.is_empty()) else {
            info("Agent scopes are off: XDG_RUNTIME_DIR is not set");
            return None;
        };
        let (Some(systemd_run), Some(ctl)) = (
            resolve("systemd-run", &self.host.path),
            resolve("systemctl", &self.host.path),
        ) else {
            info("Agent scopes are off: systemd-run or systemctl not found");
            return None;
        };
        self.stop_leftover_agents(&ctl).await;
        let slice = format!("--slice={AGENT_SLICE}");
        let probe = async |more: &[&str]| {
            let args = [
                &["--user", "--scope", "--quiet", "--collect", &*slice],
                &SCOPE_OPTIONS[..],
                more,
                &["--", "true"],
            ]
            .concat();
            run(&systemd_run, &args, RUN_TIMEOUT)
                .await
                .is_some_and(|result| result.ok())
        };
        // Scopes take OOMPolicy from systemd 253; older managers still get scopes.
        let supports_oom_policy = probe(&["--property=OOMPolicy=stop"]).await;
        if !supports_oom_policy && !probe(&[]).await {
            info("Agent scopes are off: no systemd user manager");
            return None;
        }
        self.apply_memory_limits(&ctl).await;
        set_properties(&ctl, AGENTS_PARENT_SLICE, &AGENTS_PARENT_PROPERTIES).await;
        let (total, has_swap) = self.memory();
        info(&format!(
            "Agent scopes are on. slice={AGENT_SLICE} {} oomPolicy={supports_oom_policy}",
            memory_limits(total, has_swap).join(" ")
        ));
        Some(Systemd {
            run: systemd_run,
            ctl,
            runtime_dir,
            supports_oom_policy,
        })
    }

    /// Old agents keep their scopes when the server is killed, and the restarted server resumes
    /// their sessions. They stop first, so two copies of one session never work in one worktree.
    async fn stop_leftover_agents(&self, ctl: &str) {
        let shared_home = self
            .processes
            .as_ref()
            .is_some_and(|p| p.has_other_live_owner);
        if shared_home {
            return;
        }
        let args = [
            "--user",
            "show",
            &self.owned_slice,
            "--property=ActiveState,ControlGroup",
        ];
        let Some(shown) = run(ctl, &args, RUN_TIMEOUT).await else {
            return;
        };
        let values = key_values(&shown.stdout);
        if values.get("ActiveState") != Some(&"active") {
            return;
        }
        let group = values.get("ControlGroup").copied().unwrap_or_default();
        if counter(&self.group_file(group, "cgroup.events"), "populated") == Some(0) {
            return;
        }
        let slice = &self.owned_slice;
        crate::cli::warn(&format!(
            "Stopping agents left by a previous server. slice={slice}"
        ));
        let stopped = run(ctl, &["--user", "stop", slice], STOP_LEFTOVERS_TIMEOUT).await;
        if !stopped.as_ref().is_some_and(Output::ok) {
            crate::cli::warn(&format!(
                "Could not stop agents left by a previous server. slice={slice} stderr={}",
                stopped.map(|stopped| stopped.stderr).unwrap_or_default()
            ));
        }
    }

    fn group_dir(&self, group: &str) -> PathBuf {
        self.host.cgroup_root.join(group.trim_start_matches('/'))
    }

    fn group_file(&self, group: &str, file: &str) -> String {
        if group.is_empty() {
            return String::new();
        }
        std::fs::read_to_string(self.group_dir(group).join(file)).unwrap_or_default()
    }

    /// Total memory, and whether there is swap; an unreadable file keeps the throttle.
    fn memory(&self) -> (u64, bool) {
        let text = std::fs::read_to_string(&self.host.meminfo).unwrap_or_default();
        let kib = |key: &str| -> Option<u64> {
            text.lines()
                .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))?
                .trim()
                .strip_suffix(" kB")?
                .trim()
                .parse()
                .ok()
        };
        (
            kib("MemTotal").unwrap_or(0) * 1024,
            kib("SwapTotal") != Some(0),
        )
    }

    /// Virtual machines and containers can resize RAM live, so each launch checks the total the
    /// limits came from again. A failed update is retried by the next launch.
    async fn apply_memory_limits(&self, ctl: &str) {
        let mut applied = self.applied.lock().await;
        let memory = self.memory();
        if *applied == Some(memory) {
            return;
        }
        let limits = memory_limits(memory.0, memory.1);
        if !set_properties(ctl, AGENT_SLICE, &limits.each_ref().map(String::as_str)).await {
            return;
        }
        if let Some((previous, _)) = applied.replace(memory) {
            info(&format!(
                "Agent memory limits follow a memory change. slice={AGENT_SLICE} \
                 previousTotal={previous} total={} {}",
                memory.0,
                limits.join(" ")
            ));
        }
    }

    /// Runs a task a stopping server waits for.
    fn spawn(&self, task: impl Future<Output = ()> + Send + 'static) {
        let mut tasks = lock(&self.tasks);
        while tasks.try_join_next().is_some() {}
        tasks.spawn(task);
    }

    /// Waits until the scopes of ended agents were told to stop.
    pub async fn drain(&self) {
        let mut tasks = std::mem::take(&mut *lock(&self.tasks));
        let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
            while tasks.join_next().await.is_some() {}
        })
        .await;
    }

    async fn read_scope(&self, systemd: &Systemd, unit: &str) -> Option<ScopeState> {
        let args = [
            "--user",
            "show",
            unit,
            "--property=LoadState,ActiveState,Result,OOMPolicy,ControlGroup",
        ];
        let shown = run(&systemd.ctl, &args, RUN_TIMEOUT)
            .await
            .filter(Output::ok)?;
        let values = key_values(&shown.stdout);
        let value = |key: &str| values.get(key).copied().unwrap_or_default();
        let group = value("ControlGroup");
        Some(ScopeState {
            load_state: value("LoadState").to_owned(),
            active_state: value("ActiveState").to_owned(),
            result: value("Result").to_owned(),
            oom_policy: value("OOMPolicy").to_owned(),
            oom_kills: counter(&self.group_file(group, "memory.events"), "oom_kill"),
            populated: counter(&self.group_file(group, "cgroup.events"), "populated")
                .map(|populated| populated == 1),
        })
    }

    /// Clears a failed scope once it ended, so systemd unloads it.
    fn forget(self: &Arc<Self>, unit: String) {
        let scopes = self.clone();
        // A stopping server does not wait for it: a scope may take minutes to fail.
        tokio::spawn(async move {
            let Some(systemd) = &scopes.systemd else {
                return;
            };
            for _ in 0..CLEAR_FAILED_ATTEMPTS {
                let Some(state) = scopes.read_scope(systemd, &unit).await else {
                    return;
                };
                if state.active_state == "failed" {
                    let args = ["--user", "reset-failed", &*unit];
                    run(&systemd.ctl, &args, RUN_TIMEOUT).await;
                    return;
                }
                if state.active_state != "deactivating" {
                    return;
                }
                tokio::time::sleep(CLEAR_FAILED_INTERVAL).await;
            }
        });
    }

    async fn track(
        self: &Arc<Self>,
        systemd: &Systemd,
        thread_id: &str,
        unit: Option<&str>,
        shared: bool,
    ) {
        let (previous, crowded) = {
            let mut scopes = lock(&self.scopes);
            let previous = scopes.shift_remove(thread_id);
            if let Some(unit) = unit {
                let unit = unit.to_owned();
                let tracked = Tracked {
                    unit,
                    oom_killed: false,
                    shared,
                };
                scopes.insert(thread_id.to_owned(), tracked);
            }
            (previous, scopes.len() > MAX_TRACKED_THREADS)
        };
        if let Some(previous) = previous {
            self.forget(previous.unit);
        }
        if crowded {
            self.evict_oldest(systemd).await;
        }
    }

    async fn evict_oldest(self: &Arc<Self>, systemd: &Systemd) {
        let oldest = lock(&self.scopes)
            .first()
            .map(|(thread_id, tracked)| (thread_id.clone(), tracked.unit.clone()));
        let Some((thread_id, unit)) = oldest else {
            return;
        };
        let state = self.read_scope(systemd, &unit).await;
        let still_used = state
            .is_none_or(|state| matches!(classify(&state), Status::Running | Status::Stopping));
        {
            let mut scopes = lock(&self.scopes);
            if scopes
                .get(&thread_id)
                .is_none_or(|tracked| tracked.unit != unit)
            {
                return;
            }
            let Some(tracked) = scopes.shift_remove(&thread_id) else {
                return;
            };
            if still_used {
                scopes.insert(thread_id, tracked);
                return;
            }
        }
        self.forget(unit);
    }

    pub async fn oom_killed(self: &Arc<Self>, thread_id: &str) -> bool {
        let unit = match lock(&self.scopes).get(thread_id) {
            None => return false,
            Some(tracked) if tracked.oom_killed => return true,
            Some(tracked) => tracked.unit.clone(),
        };
        let Some(systemd) = &self.systemd else {
            return false;
        };
        for _ in 0..STOPPING_POLL_ATTEMPTS {
            let Some(state) = self.read_scope(systemd, &unit).await else {
                return false;
            };
            match classify(&state) {
                Status::Running => return false,
                Status::Stopping => tokio::time::sleep(STOPPING_POLL_INTERVAL).await,
                Status::Gone => {
                    self.forget(unit);
                    return false;
                }
                Status::OomKilled => {
                    self.forget(unit.clone());
                    crate::cli::warn(&format!(
                        "Agent scope was killed: out of memory. threadId={thread_id} unit={unit}"
                    ));
                    if let Some(tracked) = lock(&self.scopes)
                        .get_mut(thread_id)
                        .filter(|tracked| tracked.unit == unit)
                    {
                        tracked.oom_killed = true;
                    }
                    return true;
                }
            }
        }
        false
    }

    async fn stop(&self, unit: &str) {
        let Some(systemd) = &self.systemd else {
            return;
        };
        let Some(state) = self.read_scope(systemd, unit).await else {
            return;
        };
        if state.load_state != "loaded"
            || state.active_state != "active"
            || state.result == "oom-kill"
            || state.populated == Some(false)
        {
            return;
        }
        // The kernel counts OOM kills before signaling the victim. OOMPolicy records the result
        // first, before a manual stop can overwrite it. Older managers need us to stop it, and a
        // continuing shared scope records no OOM result: a tool's past kill stays counted.
        if systemd.supports_oom_policy
            && state.oom_policy != "continue"
            && state.oom_kills.is_none_or(|kills| kills > 0)
        {
            return;
        }
        let args = ["--user", "stop", "--no-block", unit];
        let stopped = run(&systemd.ctl, &args, RUN_TIMEOUT).await;
        if !stopped.as_ref().is_some_and(Output::ok) {
            crate::cli::warn(&format!(
                "Could not stop an exited agent's scope. unit={unit} exitCode={:?}",
                stopped.and_then(|stopped| stopped.code)
            ));
        }
    }

    /// Kills every process in the thread's own scope, which works even while the kernel throttles
    /// them. Shared scopes serve other threads and are never killed here.
    pub async fn kill(&self, thread_id: &str) -> bool {
        let unit = match lock(&self.scopes).get(thread_id) {
            Some(tracked) if !tracked.shared => tracked.unit.clone(),
            _ => return false,
        };
        let Some(systemd) = &self.systemd else {
            return false;
        };
        let args = [
            "--user",
            "show",
            &*unit,
            "--property=ActiveState,ControlGroup",
        ];
        let Some(shown) = run(&systemd.ctl, &args, RUN_TIMEOUT)
            .await
            .filter(Output::ok)
        else {
            return false;
        };
        let values = key_values(&shown.stdout);
        if values.get("ActiveState") != Some(&"active") {
            return false;
        }
        // cgroup.kill (Linux 5.14+) kills the whole tree at once; systemd's kill is the fallback.
        let group = values.get("ControlGroup").copied().unwrap_or_default();
        if !group.is_empty()
            && std::fs::write(self.group_dir(group).join("cgroup.kill"), "1").is_ok()
        {
            return true;
        }
        let args = ["--user", "kill", "--signal=SIGKILL", &*unit];
        run(&systemd.ctl, &args, RUN_TIMEOUT)
            .await
            .is_some_and(|killed| killed.ok())
    }

    /// Where agents' memory can be read, with the thread that owns each.
    pub async fn control_groups(&self) -> Option<ControlGroups> {
        let systemd = self.systemd.as_ref()?;
        let known = lock(&self.slice_group).clone();
        let slice = match known {
            Some(slice) => slice,
            None => {
                let args = ["--user", "show", AGENT_SLICE, "--property=ControlGroup"];
                let shown = run(&systemd.ctl, &args, RUN_TIMEOUT).await?;
                // Empty until the first agent starts the slice.
                let slice = (*key_values(&shown.stdout)
                    .get("ControlGroup")
                    .filter(|group| !group.is_empty())?)
                .to_owned();
                *lock(&self.slice_group) = Some(slice.clone());
                slice
            }
        };
        let owned = format!("{}/{}", slice.trim_end_matches('/'), self.owned_slice);
        let units = std::fs::read_dir(self.group_dir(&owned))
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let tracked = lock(&self.scopes);
        let scopes = units
            .iter()
            .filter_map(|unit| {
                let owner = tracked
                    .iter()
                    .find(|(_, tracked)| !tracked.shared && tracked.unit == *unit);
                Some(ControlGroup {
                    path: format!("{owned}/{unit}"),
                    thread_id: owner.map(|(thread_id, _)| thread_id.clone()),
                    agent: agent_of(unit)?.to_owned(),
                })
            })
            .collect();
        Some(ControlGroups { slice, scopes })
    }

    /// Forgets the thread's scope before a provider session opens for it, so a scope only answers
    /// for the session that launched it.
    pub async fn clear(self: &Arc<Self>, thread_id: &str) {
        if !lock(&self.scopes).contains_key(thread_id) {
            return;
        }
        if let Some(systemd) = &self.systemd {
            self.track(systemd, thread_id, None, false).await;
        }
    }

    /// `AgentScope.wrap`. Every step replaces the one before it, so the agent keeps its process id,
    /// its pipes and its signals; systemd-run places it and its descendants in the scope.
    pub async fn wrap(
        self: &Arc<Self>,
        agent: &Agent<'_>,
        command: &str,
        args: &[String],
        path: Option<&str>,
    ) -> Launch {
        let Some(resolved) = resolve(command, path.unwrap_or(&self.host.path)) else {
            return as_it_is(command, args);
        };
        let launch = self.launch(agent, resolved, args);
        if let Some(systemd) = &self.systemd {
            self.apply_memory_limits(&systemd.ctl).await;
            if let Some(thread_id) = agent.thread_id {
                let owned = !systemd.continues(agent);
                let unit = launch.unit.as_ref().filter(|_| owned);
                let unit = unit.map(|unit| unit.name.as_str());
                self.track(systemd, thread_id, unit, agent.shared).await;
            }
        }
        launch
    }

    fn launch(self: &Arc<Self>, agent: &Agent<'_>, resolved: String, args: &[String]) -> Launch {
        let shell = |script: String, before: Vec<String>, command: String| Launch {
            command: self.shell.clone(),
            args: ["-c".to_owned(), script, "t3-agent".to_owned()]
                .into_iter()
                .chain(before)
                .chain([command])
                .chain(args.iter().cloned())
                .collect(),
            unit: None,
        };
        let Some(systemd) = &self.systemd else {
            return shell(
                format!("{RAISE_OOM_SCORE}\nexec \"$@\""),
                Vec::new(),
                resolved,
            );
        };
        let unit = unit_name(agent.name);
        let slice = if agent.survives_restart {
            AGENT_SLICE
        } else {
            &self.owned_slice
        };
        let mut before = vec![
            systemd.runtime_dir.clone(),
            systemd.run.clone(),
            "--user".into(),
            "--scope".into(),
            "--quiet".into(),
            // systemd < 250 forks pkttyagent when stdin is a terminal, and it stays as the
            // command's child.
            "--no-ask-password".into(),
            format!("--slice={slice}"),
            format!("--unit={unit}"),
        ];
        before.extend(SCOPE_OPTIONS.map(str::to_owned));
        let continues = systemd.continues(agent);
        if systemd.supports_oom_policy {
            let policy = if continues { "continue" } else { "stop" };
            before.push(format!("--property=OOMPolicy={policy}"));
        }
        // Without an owning thread nothing reads the result, so systemd may unload the unit even
        // when it fails.
        if agent.thread_id.is_none() || continues {
            before.push("--collect".into());
        }
        before.push("--".into());
        // systemd-run needs XDG_RUNTIME_DIR to reach this user's manager.
        let script = format!(
            "{RAISE_OOM_SCORE}\n: \"${{XDG_RUNTIME_DIR:=$1}}\"\nexport XDG_RUNTIME_DIR\nshift\n\
             exec \"$@\""
        );
        Launch {
            unit: Some(Unit {
                name: unit,
                scopes: self.clone(),
            }),
            ..shell(script, before, anchor(resolved))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SYSTEMCTL: &str = r#"#!/bin/sh
d=${0%/*}
echo "$*" >>"$d/calls"
[ "$2" = show ] || exit 0
[ -f "$d/units/$3" ] && exec cat "$d/units/$3"
printf 'LoadState=not-found\nActiveState=inactive\nResult=success\n'
"#;
    /// Runs the command as it is, as the real one does after it entered the scope.
    const SYSTEMD_RUN: &str = r#"#!/bin/sh
d=${0%/*}
echo "run $*" >>"$d/calls"
case "$*" in *OOMPolicy=*) [ -f "$d/old" ] && exit 1 ;; esac
while [ "$1" != -- ]; do shift; done
shift
exec "$@"
"#;

    /// A machine whose systemd is two scripts, which write down every call.
    struct Machine {
        dir: tempfile::TempDir,
    }

    impl Machine {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt as _;
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("units")).unwrap();
            std::fs::write(
                dir.path().join("meminfo"),
                "MemTotal:       16777216 kB\nSwapTotal:      2097152 kB\n",
            )
            .unwrap();
            for (name, script) in [
                ("systemctl", SYSTEMCTL),
                ("systemd-run", SYSTEMD_RUN),
                ("agent", "#!/bin/sh\nexec sleep \"$1\"\n"),
            ] {
                let path = dir.path().join(name);
                std::fs::write(&path, script).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            Self { dir }
        }

        async fn start(&self) -> Arc<AgentScope> {
            let host = Host {
                path: self.dir.path().display().to_string(),
                runtime_dir: Some("/nowhere".into()),
                cgroup_root: self.dir.path().join("cgroup"),
                meminfo: self.dir.path().join("meminfo"),
            };
            AgentScope::start(host, Path::new("/state/mine"), None).await
        }

        /// An active unit with its cgroup.
        fn unit(&self, name: &str, oom_policy: &str, populated: bool, oom_kills: u64) {
            let group = self.dir.path().join("cgroup").join(name);
            std::fs::create_dir_all(&group).unwrap();
            let events = format!("populated {}\nfrozen 0\n", u8::from(populated));
            std::fs::write(group.join("cgroup.events"), events).unwrap();
            std::fs::write(
                group.join("memory.events"),
                format!("oom 1\noom_kill {oom_kills}\n"),
            )
            .unwrap();
            self.shown(name, "active", "success", oom_policy);
        }

        fn shown(&self, name: &str, active: &str, result: &str, oom_policy: &str) {
            let shown = format!(
                "LoadState=loaded\nActiveState={active}\nResult={result}\nOOMPolicy={oom_policy}\n\
                 ControlGroup=/{name}\n"
            );
            std::fs::write(self.dir.path().join("units").join(name), shown).unwrap();
        }

        fn calls(&self, containing: &str) -> Vec<String> {
            std::fs::read_to_string(self.dir.path().join("calls"))
                .unwrap_or_default()
                .lines()
                .filter(|line| line.contains(containing))
                .map(str::to_owned)
                .collect()
        }
    }

    fn agent<'a>(name: &'a str, thread_id: &'a str) -> Agent<'a> {
        Agent {
            thread_id: Some(thread_id),
            ..Agent::named(name)
        }
    }

    fn unit_of(launch: &Launch) -> String {
        launch.unit.as_ref().unwrap().name.clone()
    }

    /// Other servers' agents run on the same systemd: whatever this server stops, kills or resets
    /// must be its own slice or a scope it started in that slice.
    #[tokio::test]
    async fn only_scopes_of_this_state_folder_are_ever_stopped() {
        let machine = Machine::new();
        let own = owned_slice(Path::new("/state/mine"));
        let other = owned_slice(Path::new("/state/other"));
        assert_ne!(own, other);
        machine.unit(&own, "", true, 0);
        machine.unit(&other, "", true, 0);
        machine.unit(AGENT_SLICE, "", true, 0);
        machine.unit("t3code-claude-0123abcd.scope", "stop", true, 0);

        let scopes = machine.start().await;
        assert_eq!(machine.calls(" stop "), [format!("--user stop {own}")]);

        let mut mine = Vec::new();
        for name in ["claude", "acp"] {
            let launch = scopes
                .wrap(&agent(name, name), "agent", &["0".to_owned()], None)
                .await;
            assert!(launch.args.contains(&format!("--slice={own}")));
            mine.push(unit_of(&launch));
            machine.unit(&unit_of(&launch), "stop", true, 0);
            let mut child = Command::new(&launch.command)
                .args(&launch.args)
                .spawn()
                .unwrap();
            let pid = i32::try_from(child.id().unwrap()).unwrap();
            launch.unit.unwrap().stop_after(pid);
            assert!(child.wait().await.unwrap().success());
        }
        assert!(scopes.kill("claude").await);
        assert!(!scopes.kill("a thread of another server").await);
        scopes.drain().await;

        let killed = machine.dir.path().join("cgroup").join(&mine[0]);
        assert!(killed.join("cgroup.kill").exists());
        let kills = std::fs::read_dir(machine.dir.path().join("cgroup")).unwrap();
        let kills = kills.filter(|group| {
            let group = group.as_ref().unwrap().path();
            group.join("cgroup.kill").exists()
        });
        assert_eq!(kills.count(), 1);
        for call in machine.calls("") {
            let words: Vec<&str> = call.split(' ').collect();
            let target = *words.last().unwrap();
            match words[1] {
                "stop" | "kill" | "reset-failed" => {
                    assert!(
                        target == own || mine.iter().any(|unit| unit == target),
                        "{call}"
                    );
                }
                "set-property" => {
                    assert!(
                        [AGENT_SLICE, AGENTS_PARENT_SLICE].contains(&words[3]),
                        "{call}"
                    );
                }
                _ => assert!(words[1] == "show" || words[0] == "run", "{call}"),
            }
        }
        assert_eq!(machine.calls(" stop --no-block ").len(), 2);
    }

    #[tokio::test]
    async fn a_scope_that_ran_out_of_memory_keeps_its_result() {
        let machine = Machine::new();
        let scopes = machine.start().await;
        let launch = scopes
            .wrap(&agent("claude", "one"), "agent", &[], None)
            .await;
        let unit = unit_of(&launch);
        machine.unit(&unit, "stop", true, 1);
        // A manual stop now would overwrite what OOMPolicy is about to record.
        launch.unit.unwrap().stop_now();
        scopes.drain().await;
        assert!(machine.calls(" stop ").is_empty());
        machine.shown(&unit, "failed", "oom-kill", "stop");
        assert!(scopes.oom_killed("one").await);
        // Known from now on, and gone with the next session.
        machine.shown(&unit, "inactive", "success", "stop");
        assert!(scopes.oom_killed("one").await);
        scopes.clear("one").await;
        assert!(!scopes.oom_killed("one").await);
    }

    #[tokio::test]
    async fn a_shared_scope_is_never_killed_for_one_thread() {
        let machine = Machine::new();
        // Before systemd 253 a shared scope is tracked, to tell an OOM kill.
        std::fs::write(machine.dir.path().join("old"), "").unwrap();
        let scopes = machine.start().await;
        let shared = Agent {
            shared: true,
            ..agent("codex", "one")
        };
        let launch = scopes.wrap(&shared, "agent", &[], None).await;
        assert!(!launch.args.iter().any(|arg| arg.contains("OOMPolicy")));
        machine.unit(&unit_of(&launch), "", true, 0);
        assert!(!scopes.kill("one").await);
        assert!(machine.calls(" kill ").is_empty());
    }

    #[test]
    fn agents_leave_memory_to_the_server() {
        assert_eq!(
            memory_limits(32 * GIB, true),
            [
                format!("MemoryHigh={}", 26 * GIB),
                format!("MemoryMax={}", 28 * GIB)
            ]
        );
        assert_eq!(
            memory_limits(8 * GIB, false),
            [
                "MemoryHigh=infinity".to_owned(),
                format!("MemoryMax={}", 6 * GIB)
            ]
        );
    }
}
