//! `PortDiscovery` from `preview/PortScanner.ts`: listener discovery (`/proc` on Linux, `lsof`
//! elsewhere), agent attribution from each listener's launch environment, configured URL probes,
//! and the shared, retained poll that notifies each subscriber when its projection changes.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use tokio::sync::mpsc;

use crate::provider::Providers;

use super::parse::{
    self, Owner, Server, Snapshot, Terminal, has_devtools_port_argument, js_trim, local_server_key,
    normalize_configured_urls, parse_lsof_output, parse_proc_environ_thread, parse_proc_net_tcp,
    parse_proc_stat, project, servers_equal, url_port, web_probe_cache_key,
};

/// `0` turns off listener discovery; configured preview URLs are still probed.
const PORT_DISCOVERY_ENV: &str = "T3CODE_PORT_DISCOVERY";
pub const POLL_INTERVAL: Duration = Duration::from_secs(3);
const LSOF_TIMEOUT: Duration = Duration::from_secs(5);
const LSOF_MAX_OUTPUT_BYTES: usize = 1024 * 1024;
const PROC_FD_WALK_LIMIT: usize = 50_000;
const SOCKET_OWNER_ATTEMPTS: u32 = 3;
const WEB_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const WEB_PROBE_CACHE_TTL_MS: i64 = 15_000;
const WEB_PROBE_CONCURRENCY: usize = 16;
const PS_TIMEOUT: Duration = Duration::from_secs(5);
const PS_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const STOP_GRACE: Duration = Duration::from_secs(3);
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// A listener with an agent thread in its environment; `is_agent_cli` marks the CLI's own ports.
#[derive(Clone, Debug)]
struct AgentListener {
    thread_id: String,
    is_agent_cli: bool,
}

struct ProbeCacheEntry {
    pid: Option<u32>,
    is_web: bool,
    expires_at_ms: i64,
}

/// Everything the scan semaphore guards.
#[derive(Default)]
struct Caches {
    web_probes: HashMap<String, ProbeCacheEntry>,
    lsof_missing: bool,
    socket_owners: SocketOwners,
    socket_owner_misses: HashMap<String, u32>,
    /// Each current listener pid's agent thread, or `None` without one. Cleared while no client
    /// retains the scanner, since unscanned pids can be reused.
    agent_threads: HashMap<u32, Option<AgentListener>>,
    /// An agent that exited, or a cache cleared with a marked listener, owes one listener read.
    /// So does startup, for agents that ran before a restart.
    agent_scan_pending: bool,
    /// The last scan ran beside a live provider session, whose end owes one more read.
    agents_ran: bool,
}

/// Each listening socket's inode and its holder's pid and process name, in discovery order.
type SocketOwners = Vec<(String, (u32, Option<String>))>;

/// `trackAgent`'s count: whether a provider session is live.
pub type AgentsRunning =
    Arc<dyn Fn() -> futures_util::future::BoxFuture<'static, bool> + Send + Sync>;

type Notify = mpsc::UnboundedSender<Vec<Server>>;

struct Subscription {
    configured_urls: Vec<String>,
    last_snapshot: Vec<Server>,
    notify: Notify,
}

#[derive(Default)]
struct State {
    listeners: Vec<(u64, Subscription)>,
    retain_count: usize,
    /// Bumped on each idle-to-retained transition so only the latest poll loop keeps running.
    generation: u64,
    /// Each terminal's processes while it runs a command.
    terminals: HashMap<(String, String), Vec<u32>>,
}

pub struct Scanner {
    state: Mutex<State>,
    caches: tokio::sync::Mutex<Caches>,
    next_listener: AtomicU64,
    listener_discovery: bool,
    http: reqwest::Client,
    agents_running: OnceLock<AgentsRunning>,
}

struct ScanResult {
    listeners: Vec<Server>,
}

impl Scanner {
    pub fn new() -> Self {
        Self {
            state: Mutex::default(),
            caches: tokio::sync::Mutex::new(Caches {
                agent_scan_pending: true,
                ..Caches::default()
            }),
            next_listener: AtomicU64::new(0),
            listener_discovery: std::env::var(PORT_DISCOVERY_ENV).as_deref() != Ok("0"),
            http: crate::http_client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(WEB_PROBE_TIMEOUT)
                .build()
                .expect("http client"),
            agents_running: OnceLock::new(),
        }
    }

    pub fn set_agents_running(&self, agents_running: AgentsRunning) {
        let _ = self.agents_running.set(agents_running);
    }

    /// `registerTerminalProcesses`: no processes drops the terminal.
    pub fn register_terminal(&self, thread_id: &str, terminal_id: &str, processes: Vec<u32>) {
        let key = (thread_id.to_owned(), terminal_id.to_owned());
        let mut state = self.state.lock().expect("scanner state");
        if processes.is_empty() {
            state.terminals.remove(&key);
        } else {
            state.terminals.insert(key, processes);
        }
    }

    fn terminal_owners(&self) -> HashMap<u32, Owner> {
        let state = self.state.lock().expect("scanner state");
        let mut owners = HashMap::new();
        for ((thread_id, terminal_id), processes) in &state.terminals {
            for pid in processes {
                owners.insert(
                    *pid,
                    Owner {
                        terminal: Some(Terminal {
                            thread_id: thread_id.clone(),
                            terminal_id: terminal_id.clone(),
                        }),
                        agent: None,
                    },
                );
            }
        }
        owners
    }

    /// `scan`: one caller's view of a fresh scan.
    pub async fn scan(&self, configured_urls: &[String]) -> Vec<Server> {
        let normalized = normalize_configured_urls(configured_urls);
        let snapshot = self.scan_snapshot(&normalized).await;
        project(&snapshot, &normalized)
    }

    async fn scan_snapshot(&self, configured_urls: &[String]) -> Snapshot {
        let mut caches = self.caches.lock().await;
        self.scan_unlocked(&mut caches, configured_urls).await
    }

    async fn scan_unlocked(&self, caches: &mut Caches, configured_urls: &[String]) -> Snapshot {
        if !self.listener_discovery || cfg!(windows) {
            return self.probe_web_servers(caches, &[], configured_urls).await;
        }
        // A server an agent started can outlive the agent, so listeners are read while the last
        // scan still found one.
        let agents_running = match self.agents_running.get() {
            Some(running) => running().await,
            None => false,
        };
        if caches.agents_ran && !agents_running {
            caches.agent_scan_pending = true;
        }
        caches.agents_ran = agents_running;
        let agents_possible = agents_running
            || caches.agent_scan_pending
            || caches.agent_threads.values().any(Option::is_some);
        let terminals = self.terminal_owners();
        if terminals.is_empty() && configured_urls.is_empty() && !agents_possible {
            return Snapshot::default();
        }
        let mut owned = std::mem::take(caches);
        let (owned, result) = tokio::task::spawn_blocking(move || {
            let result = scan_unix_listeners(&mut owned, agents_possible, &terminals);
            (owned, result)
        })
        .await
        .unwrap_or_else(|_| (Caches::default(), ScanResult { listeners: vec![] }));
        *caches = owned;
        self.probe_web_servers(caches, &result.listeners, configured_urls)
            .await
    }

    /// `probeWebServers`: only configured URLs are requested. Owned listeners are listed as plain
    /// HTTP without a request, since HTTP or TLS bytes break binary protocols.
    async fn probe_web_servers(
        &self,
        caches: &mut Caches,
        servers: &[Server],
        configured_urls: &[String],
    ) -> Snapshot {
        let now = crate::time::now_ms();
        let groups = web_probe_groups(servers, configured_urls);
        let mut probed: Vec<Option<(bool, bool)>> = groups
            .iter()
            .map(|group| {
                caches
                    .web_probes
                    .get(&group.configured_key)
                    .filter(|cached| cached.pid == group.server.pid && cached.expires_at_ms > now)
                    .map(|cached| (cached.is_web, false))
            })
            .collect();
        let pending: Vec<usize> = (0..groups.len())
            .filter(|&index| probed[index].is_none())
            .collect();
        for batch in pending.chunks(WEB_PROBE_CONCURRENCY) {
            let results = futures_util::future::join_all(
                batch
                    .iter()
                    .map(|&index| probe_web_url(&self.http, &groups[index].url)),
            )
            .await;
            for (&index, is_web) in batch.iter().zip(results) {
                probed[index] = Some((is_web, true));
            }
        }
        let completed = crate::time::now_ms();
        caches
            .web_probes
            .retain(|_, probe| probe.expires_at_ms > completed);
        let mut configured = HashMap::new();
        for (group, result) in groups.iter().zip(probed) {
            let (is_web, fresh) = result.unwrap_or_default();
            if fresh {
                caches.web_probes.insert(
                    group.configured_key.clone(),
                    ProbeCacheEntry {
                        pid: group.server.pid,
                        is_web,
                        expires_at_ms: completed + WEB_PROBE_CACHE_TTL_MS,
                    },
                );
            }
            if is_web {
                configured.insert(
                    group.configured_key.clone(),
                    Server {
                        url: group.url.clone(),
                        ..group.server.clone()
                    },
                );
            }
        }
        Snapshot {
            discovered: servers.iter().filter(|s| s.is_owned()).cloned().collect(),
            configured,
        }
    }

    /// Takes a retention: the first one polls at once and starts the shared poll loop.
    pub async fn retain(self: &Arc<Self>, foreground: Arc<dyn Fn() -> bool + Send + Sync>) {
        let generation = {
            let mut state = self.state.lock().expect("scanner state");
            state.retain_count += 1;
            if state.retain_count != 1 {
                return;
            }
            state.generation += 1;
            state.generation
        };
        self.poll_tick().await;
        let scanner = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(POLL_INTERVAL).await;
                {
                    let state = scanner.state.lock().expect("scanner state");
                    if state.retain_count == 0 || state.generation != generation {
                        return;
                    }
                }
                if foreground() {
                    scanner.poll_tick().await;
                }
            }
        });
    }

    pub async fn release(&self) {
        let idle = {
            let mut state = self.state.lock().expect("scanner state");
            state.retain_count = state.retain_count.saturating_sub(1);
            state.retain_count == 0
        };
        if idle {
            let mut caches = self.caches.lock().await;
            clear_owner_caches(&mut caches);
        }
    }

    pub fn subscribe(
        &self,
        configured_urls: &[String],
        initial: Vec<Server>,
        notify: Notify,
    ) -> u64 {
        let id = self.next_listener.fetch_add(1, Ordering::Relaxed);
        let mut state = self.state.lock().expect("scanner state");
        state.listeners.push((
            id,
            Subscription {
                configured_urls: normalize_configured_urls(configured_urls),
                last_snapshot: initial,
                notify,
            },
        ));
        id
    }

    pub fn unsubscribe(&self, id: u64) {
        let mut state = self.state.lock().expect("scanner state");
        state.listeners.retain(|(listener, _)| *listener != id);
    }

    async fn poll_tick(&self) {
        let configured_urls: Vec<String> = {
            let state = self.state.lock().expect("scanner state");
            let mut seen = HashSet::new();
            state
                .listeners
                .iter()
                .flat_map(|(_, subscription)| subscription.configured_urls.iter())
                .filter(|url| seen.insert(url.as_str()))
                .cloned()
                .collect()
        };
        let snapshot = self.scan_snapshot(&configured_urls).await;
        let mut state = self.state.lock().expect("scanner state");
        for (_, subscription) in &mut state.listeners {
            let next = project(&snapshot, &subscription.configured_urls);
            if servers_equal(&subscription.last_snapshot, &next) {
                continue;
            }
            subscription.last_snapshot = next.clone();
            let _ = subscription.notify.send(next);
        }
    }
}

/// Why `stopServer` refused; the wire's `reason`.
#[derive(Debug, PartialEq, Eq)]
pub enum StopError {
    NotFound,
    SharedGroup,
    Unsupported,
    SignalFailed(Option<String>),
}

impl Scanner {
    /// `hasAgentServerForThreads`: whether an agent of one of `thread_ids` started a server that
    /// still listens. Ownership is read afresh, since a reused pid must not pin a session. A
    /// terminal carries its thread's id too, but what runs there belongs to the terminal.
    pub async fn has_agent_server_for_threads(&self, thread_ids: Vec<String>) -> bool {
        if thread_ids.is_empty()
            || cfg!(windows)
            || std::env::var(PORT_DISCOVERY_ENV).as_deref() == Ok("0")
        {
            return false;
        }
        let terminals = self.terminal_owners();
        tokio::task::spawn_blocking(move || {
            let mut caches = Caches::default();
            scan_unix_listeners(&mut caches, true, &terminals);
            caches
                .agent_threads
                .values()
                .flatten()
                .any(|listener| !listener.is_agent_cli && thread_ids.contains(&listener.thread_id))
        })
        .await
        .unwrap_or(false)
    }

    /// `stopServer`: SIGTERM, then SIGKILL, for the job behind a listed server.
    pub async fn stop_server(
        &self,
        providers: &Providers,
        pid: u32,
        port: u16,
    ) -> Result<(), StopError> {
        self.signal_until_stopped(providers, pid, port).await?;
        // Subscribers see the server leave now rather than on the next poll.
        if self.state.lock().expect("scanner state").retain_count > 0 {
            self.poll_tick().await;
        }
        Ok(())
    }

    async fn signal_until_stopped(
        &self,
        providers: &Providers,
        pid: u32,
        port: u16,
    ) -> Result<(), StopError> {
        if cfg!(windows) {
            return Err(StopError::Unsupported);
        }
        {
            // A socket can outlive its cached owner, and the pid comes from a client, so both
            // are read again before a signal is sent.
            let mut caches = self.caches.lock().await;
            caches.socket_owners.retain(|(_, (owner, _))| *owner != pid);
            caches.agent_threads.remove(&pid);
            caches.agent_scan_pending = true;
        }
        let listed = self
            .scan(&[])
            .await
            .iter()
            .any(|server| server.pid == Some(pid) && server.port == port && server.is_owned());
        if !listed {
            return Err(StopError::NotFound);
        }
        let table = read_group_table().await?;
        let pid = i64::from(pid);
        if !table.contains_key(&pid) {
            return Ok(());
        }
        let group = stoppable_process_group(&table, pid, i64::from(std::process::id()))
            .ok_or(StopError::SharedGroup)?;
        // Told before the signal, since the CLI can report the exit before a later step runs.
        let command = match table.get(&group).map(|leader| leader.parent) {
            Some(parent) => tokio::task::spawn_blocking(move || agent_command(group, parent))
                .await
                .ok()
                .flatten(),
            None => None,
        };
        if let Some(command) = &command {
            providers.note_command_stop(command).await;
        }
        let signalled = signal_group(group, rustix::process::Signal::TERM);
        if !matches!(signalled, Ok(true)) {
            if let Some(command) = &command {
                providers.abandon_command_stop(command).await;
            }
            return signalled.map(|_| ());
        }
        // While one of the group's original members is still in it, the group has not been
        // reused, so SIGKILL goes only to the job that ignored SIGTERM.
        let members: Vec<i64> = table
            .iter()
            .filter(|(_, row)| row.group == group)
            .map(|(pid, _)| *pid)
            .collect();
        let deadline = tokio::time::Instant::now() + STOP_GRACE;
        while tokio::time::Instant::now() < deadline {
            tokio::time::sleep(STOP_POLL_INTERVAL).await;
            let running = read_group_table().await.is_ok_and(|current| {
                members
                    .iter()
                    .any(|pid| current.get(pid).is_some_and(|row| row.group == group))
            });
            if !running {
                return Ok(());
            }
        }
        signal_group(group, rustix::process::Signal::KILL)?;
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct GroupRow {
    parent: i64,
    group: i64,
}

/// Fails when `ps` does, so an empty table never reads as every process having exited.
async fn read_group_table() -> Result<HashMap<i64, GroupRow>, StopError> {
    let run = tokio::process::Command::new("ps")
        .args(["-A", "-o", "pid=,ppid=,pgid="])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(PS_TIMEOUT, run)
        .await
        .map_err(|_| StopError::SignalFailed(Some("ps timed out".into())))?
        .map_err(|error| StopError::SignalFailed(Some(error.to_string())))?;
    if !output.status.success() || output.stdout.len() > PS_MAX_OUTPUT_BYTES {
        return Err(StopError::SignalFailed(None));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().map(str::parse::<i64>);
            let (Some(Ok(pid)), Some(Ok(parent)), Some(Ok(group))) =
                (fields.next(), fields.next(), fields.next())
            else {
                return None;
            };
            Some((pid, GroupRow { parent, group }))
        })
        .collect())
}

/// `agentCommandsInGroup`: the agent command a group's leader runs. A job the command moved to a
/// group of its own inherits the name from its parent, and stopping that job does not end the
/// command.
fn agent_command(leader: i64, parent: i64) -> Option<String> {
    let inherited = read_command_name(parent)?;
    read_command_name(leader)?.filter(|command| inherited.as_ref() != Some(command))
}

/// `None` when the process cannot be read.
fn read_command_name(pid: i64) -> Option<Option<String>> {
    if cfg!(target_os = "linux") {
        let raw = read_string(&format!("/proc/{pid}/environ")).ok()?;
        return Some(parse::command_name(raw.split('\0')));
    }
    let args = ["-E", "-ww", "-o", "command=", "-p", &pid.to_string()];
    let stdout = run_command("ps", &args, PS_TIMEOUT, PS_MAX_OUTPUT_BYTES).ok()?;
    Some(parse::command_name(stdout.split_whitespace()))
}

/// `stoppableProcessGroup`: `None` when the group also holds this server, one of its ancestors,
/// or a direct child of it (agent CLIs and terminal shells).
fn stoppable_process_group(table: &HashMap<i64, GroupRow>, pid: i64, server: i64) -> Option<i64> {
    let group = table.get(&pid)?.group;
    if group <= 1 {
        return None;
    }
    let mut guarded = HashSet::from([server]);
    let mut parent = table.get(&server).map(|row| row.parent);
    while let Some(ancestor) = parent.filter(|pid| *pid > 1) {
        if !guarded.insert(ancestor) {
            break;
        }
        parent = table.get(&ancestor).map(|row| row.parent);
    }
    let shared = table
        .iter()
        .any(|(pid, row)| row.group == group && (guarded.contains(pid) || row.parent == server));
    (!shared).then_some(group)
}

/// False when the whole group already exited.
fn signal_group(group: i64, signal: rustix::process::Signal) -> Result<bool, StopError> {
    let Some(group) = i32::try_from(group)
        .ok()
        .filter(|group| *group > 1)
        .and_then(rustix::process::Pid::from_raw)
    else {
        return Ok(false);
    };
    match rustix::process::kill_process_group(group, signal) {
        Ok(()) => Ok(true),
        Err(rustix::io::Errno::SRCH) => Ok(false),
        Err(error) => Err(StopError::SignalFailed(Some(
            if error == rustix::io::Errno::PERM {
                "kill EPERM".into()
            } else {
                error.to_string()
            },
        ))),
    }
}

fn clear_owner_caches(caches: &mut Caches) {
    caches.socket_owners.clear();
    caches.socket_owner_misses.clear();
    let threads = std::mem::take(&mut caches.agent_threads);
    if threads.values().any(Option::is_some) {
        caches.agent_scan_pending = true;
    }
}

struct WebProbeGroup {
    server: Server,
    url: String,
    configured_key: String,
}

/// `makeWebProbeGroups`: one probe per configured resource, matched to its listener by port.
fn web_probe_groups(servers: &[Server], configured_urls: &[String]) -> Vec<WebProbeGroup> {
    let by_key: HashMap<String, &Server> = servers
        .iter()
        .map(|server| (local_server_key(&server.host, server.port), server))
        .collect();
    let mut resources = HashSet::new();
    let mut groups = Vec::new();
    for raw in configured_urls {
        let Ok(url) = url::Url::parse(raw) else {
            continue;
        };
        let host = url.host_str().unwrap_or_default();
        let port = url_port(&url);
        let resource = web_probe_cache_key(raw);
        if !resources.insert(resource.clone()) {
            continue;
        }
        let server = by_key.get(&local_server_key(host, port)).map_or_else(
            || Server {
                host: host.to_owned(),
                port,
                url: raw.clone(),
                process_name: None,
                pid: None,
                terminal: None,
                agent: None,
            },
            |server| (*server).clone(),
        );
        groups.push(WebProbeGroup {
            server,
            url: raw.clone(),
            configured_key: resource,
        });
    }
    groups
}

const NAVIGATION_REDIRECT_STATUSES: [u16; 5] = [301, 302, 303, 307, 308];

/// `probeWebUrl`: a page, or a navigation redirect to one, answers within the probe timeout.
async fn probe_web_url(client: &reqwest::Client, url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    // `fetch` refuses the standard's blocked ports without connecting.
    if parse::is_fetch_bad_port(url_port(&parsed)) {
        return false;
    }
    let request = client.get(parsed).header("accept", "*/*").send();
    let Ok(Ok(response)) = tokio::time::timeout(WEB_PROBE_TIMEOUT, request).await else {
        return false;
    };
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let status = response.status().as_u16();
    if NAVIGATION_REDIRECT_STATUSES.contains(&status)
        && header("location").is_some_and(|location| !js_trim(&location).is_empty())
    {
        return true;
    }
    if !(200..300).contains(&status) || status == 204 || status == 205 {
        return false;
    }
    let content_type = header("content-type")
        .map(|value| js_trim(value.split(';').next().unwrap_or_default()).to_lowercase());
    matches!(
        content_type.as_deref(),
        Some("text/html" | "application/xhtml+xml")
    )
}

// ---- listener discovery (blocking) ----

fn read_string(path: &str) -> std::io::Result<String> {
    std::fs::read(path).map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
}

/// `scanUnixListeners`: `/proc` first, then `lsof`; with lsof missing, a bounded `/proc` walk.
fn scan_unix_listeners(
    caches: &mut Caches,
    agents_possible: bool,
    terminals: &HashMap<u32, Owner>,
) -> ScanResult {
    if let Some(result) = scan_proc_listeners(caches, agents_possible, terminals) {
        return result;
    }
    if caches.lsof_missing {
        return ScanResult { listeners: vec![] };
    }
    match run_command(
        "lsof",
        &["-iTCP", "-sTCP:LISTEN", "-P", "-n", "-F", "pcn"],
        LSOF_TIMEOUT,
        LSOF_MAX_OUTPUT_BYTES,
    ) {
        Ok(stdout) => {
            let owners = resolve_owners(
                caches,
                agents_possible,
                terminals,
                &parse::lsof_process_ids(&stdout),
            );
            ScanResult {
                listeners: parse_lsof_output(&stdout, &owners),
            }
        }
        Err(CommandError::NotFound) => {
            caches.lsof_missing = true;
            scan_proc_listeners(caches, agents_possible, terminals)
                .unwrap_or(ScanResult { listeners: vec![] })
        }
        Err(CommandError::Failed) => ScanResult { listeners: vec![] },
    }
}

/// `resolveOwners`: terminal owners plus agent-started listeners.
fn resolve_owners(
    caches: &mut Caches,
    agents_possible: bool,
    terminals: &HashMap<u32, Owner>,
    pids: &[u32],
) -> HashMap<u32, Owner> {
    let mut owners = terminals.clone();
    if !agents_possible {
        return owners;
    }
    // Runs only once a listener snapshot exists, so a failed read leaves the scan pending.
    caches.agent_scan_pending = false;
    let unowned: Vec<u32> = pids
        .iter()
        .copied()
        .filter(|pid| !terminals.contains_key(pid))
        .collect();
    for (pid, listener) in read_agent_threads(caches, &unowned) {
        if let Some(listener) = listener.filter(|listener| !listener.is_agent_cli) {
            owners.insert(
                pid,
                Owner {
                    terminal: None,
                    agent: Some(listener.thread_id),
                },
            );
        }
    }
    owners
}

/// An agent CLI is spawned directly by this server, so its own ports are not servers it started.
fn is_server_spawned_child(parent: Option<i64>) -> bool {
    parent.is_some_and(|parent| parent == i64::from(std::process::id()))
}

fn read_agent_threads(caches: &mut Caches, pids: &[u32]) -> HashMap<u32, Option<AgentListener>> {
    let unread: Vec<u32> = pids
        .iter()
        .copied()
        .filter(|pid| !caches.agent_threads.contains_key(pid))
        .collect();
    let read: HashMap<u32, Option<AgentListener>> = if unread.is_empty() {
        HashMap::new()
    } else if cfg!(target_os = "linux") {
        unread
            .iter()
            .map(|&pid| (pid, read_proc_listener(pid)))
            .collect()
    } else {
        read_ps_listeners(&unread).unwrap_or_else(|| {
            caches.agent_scan_pending = true;
            HashMap::new()
        })
    };
    let mut next = HashMap::new();
    for pid in pids {
        let listener = caches
            .agent_threads
            .get(pid)
            .or_else(|| read.get(pid))
            .cloned();
        if let Some(listener) = listener {
            next.insert(*pid, listener);
        }
    }
    caches.agent_threads = next.clone();
    next
}

fn read_proc_listener(pid: u32) -> Option<AgentListener> {
    let thread_id = read_string(&format!("/proc/{pid}/environ"))
        .ok()
        .and_then(|raw| parse_proc_environ_thread(&raw))?;
    let is_dev_tools = read_string(&format!("/proc/{pid}/cmdline"))
        .is_ok_and(|cmdline| has_devtools_port_argument(&cmdline));
    if is_dev_tools {
        return None;
    }
    let read_stat = |pid: i64| {
        read_string(&format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|raw| parse_proc_stat(&raw))
    };
    let stat = read_stat(i64::from(pid));
    let leader = match stat {
        Some((_, group)) if group != i64::from(pid) => read_stat(group),
        other => other,
    };
    Some(AgentListener {
        thread_id,
        is_agent_cli: is_server_spawned_child(stat.map(|(parent, _)| parent))
            || is_server_spawned_child(leader.map(|(parent, _)| parent)),
    })
}

/// macOS: `ps -E` appends each process's launch environment to its argv.
fn read_ps_listeners(unread: &[u32]) -> Option<HashMap<u32, Option<AgentListener>>> {
    let list = |pids: &[i64]| {
        pids.iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",")
    };
    let unread: Vec<i64> = unread.iter().map(|&pid| i64::from(pid)).collect();
    let stdout = run_command(
        "ps",
        &[
            "-E",
            "-ww",
            "-o",
            "pid=,ppid=,pgid=,command=",
            "-p",
            &list(&unread),
        ],
        PS_TIMEOUT,
        PS_MAX_OUTPUT_BYTES,
    )
    .ok()?;
    let rows = parse::parse_ps_environment_rows(&stdout);
    let has_row = |pid: i64| rows.iter().any(|(row, _)| i64::from(*row) == pid);
    let mut leaders: Vec<i64> = Vec::new();
    for (_, row) in &rows {
        if row.thread_id.is_some() && !has_row(row.group) && !leaders.contains(&row.group) {
            leaders.push(row.group);
        }
    }
    let leader_parents = if leaders.is_empty() {
        HashMap::new()
    } else {
        run_command(
            "ps",
            &["-o", "pid=,ppid=", "-p", &list(&leaders)],
            PS_TIMEOUT,
            PS_MAX_OUTPUT_BYTES,
        )
        .map(|stdout| parse::parse_ps_parents(&stdout))
        .unwrap_or_default()
    };
    let leader_parent = |group: i64| {
        rows.iter()
            .find(|(pid, _)| i64::from(*pid) == group)
            .map(|(_, row)| row.parent)
            .or_else(|| leader_parents.get(&group).copied())
    };
    Some(
        rows.iter()
            .map(|(pid, row)| {
                (
                    *pid,
                    row.thread_id.as_ref().map(|thread_id| AgentListener {
                        thread_id: thread_id.clone(),
                        is_agent_cli: is_server_spawned_child(Some(row.parent))
                            || is_server_spawned_child(leader_parent(row.group)),
                    }),
                )
            })
            .collect(),
    )
}

/// `findSocketOwners`: walks `/proc/<pid>/fd` for the sockets' holders, within a budget.
fn find_socket_owners(inodes: &HashSet<String>, lsof_missing: bool) -> Option<SocketOwners> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let mut owners: SocketOwners = Vec::new();
    let mut budget = PROC_FD_WALK_LIMIT;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid_text) = name.to_str() else {
            continue;
        };
        if pid_text.is_empty() || !pid_text.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        if owners.len() == inodes.len() || budget == 0 {
            break;
        }
        let fds: Vec<String> = std::fs::read_dir(format!("/proc/{pid_text}/fd"))
            .map(|dir| {
                dir.flatten()
                    .filter_map(|fd| fd.file_name().into_string().ok())
                    .collect()
            })
            .unwrap_or_default();
        let walked = &fds[..fds.len().min(budget)];
        budget -= walked.len();
        let mut matched: Vec<String> = Vec::new();
        for fd in walked {
            let Ok(link) = std::fs::read_link(format!("/proc/{pid_text}/fd/{fd}")) else {
                continue;
            };
            let link = link.to_string_lossy();
            let Some(inode) = link
                .strip_prefix("socket:[")
                .and_then(|rest| rest.strip_suffix(']'))
                .filter(|inode| !inode.is_empty() && inode.bytes().all(|b| b.is_ascii_digit()))
            else {
                continue;
            };
            if inodes.contains(inode) && !owners.iter().any(|(owned, _)| owned == inode) {
                matched.push(inode.to_owned());
            }
        }
        if matched.is_empty() {
            continue;
        }
        let process_name = read_string(&format!("/proc/{pid_text}/comm"))
            .ok()
            .map(|name| js_trim(&name).to_owned())
            .filter(|name| !name.is_empty());
        let pid: u32 = pid_text.parse().unwrap_or_default();
        for inode in matched {
            match owners.iter_mut().find(|(owned, _)| *owned == inode) {
                Some(existing) => existing.1 = (pid, process_name.clone()),
                None => owners.push((inode, (pid, process_name.clone()))),
            }
        }
    }
    (budget > 0 || owners.len() >= inodes.len() || lsof_missing).then_some(owners)
}

/// `scanProcListeners`: Linux listeners from `/proc/net/tcp{,6}` with their owning processes.
fn scan_proc_listeners(
    caches: &mut Caches,
    agents_possible: bool,
    terminals: &HashMap<u32, Owner>,
) -> Option<ScanResult> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let mut readable = Vec::new();
    for path in ["/proc/net/tcp", "/proc/net/tcp6"] {
        match read_string(path) {
            Ok(table) => readable.push(table),
            // Kernels without IPv6 omit tcp6; a denied table can hide listeners on a shared port.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    if readable.is_empty() || !readable.iter().all(|t| parse::proc_tables_have_header(t)) {
        return None;
    }
    let listeners: Vec<(u16, String)> = readable
        .iter()
        .flat_map(|t| parse_proc_net_tcp(t))
        .collect();
    let inodes: HashSet<String> = listeners.iter().map(|(_, inode)| inode.clone()).collect();
    let unseen: HashSet<String> = inodes
        .iter()
        .filter(|inode| {
            !caches
                .socket_owners
                .iter()
                .any(|(known, _)| known == *inode)
                && caches.socket_owner_misses.get(*inode).copied().unwrap_or(0)
                    < SOCKET_OWNER_ATTEMPTS
        })
        .cloned()
        .collect();
    let found = if unseen.is_empty() {
        Vec::new()
    } else {
        find_socket_owners(&unseen, caches.lsof_missing)?
    };
    let mut owners: SocketOwners = Vec::new();
    for (inode, owner) in caches.socket_owners.iter().chain(found.iter()) {
        if !inodes.contains(inode) {
            continue;
        }
        match owners.iter_mut().find(|(known, _)| known == inode) {
            Some(existing) => existing.1 = owner.clone(),
            None => owners.push((inode.clone(), owner.clone())),
        }
    }
    caches
        .socket_owner_misses
        .retain(|inode, _| inodes.contains(inode));
    for inode in &unseen {
        if !found.iter().any(|(owned, _)| owned == inode) {
            *caches.socket_owner_misses.entry(inode.clone()).or_default() += 1;
        }
    }
    caches.socket_owners = owners.clone();
    let mut pids: Vec<u32> = Vec::new();
    for (_, (pid, _)) in &owners {
        if !pids.contains(pid) {
            pids.push(*pid);
        }
    }
    let server_owners = resolve_owners(caches, agents_possible, terminals, &pids);
    let mut seen: Vec<Server> = Vec::new();
    for (port, inode) in &listeners {
        let socket_owner = owners
            .iter()
            .find(|(owned, _)| owned == inode)
            .map(|(_, owner)| owner);
        let owner = socket_owner.and_then(|(pid, _)| server_owners.get(pid));
        let existing = seen.iter().position(|server| server.port == *port);
        if let Some(at) = existing
            && (seen[at].pid.is_some() || socket_owner.is_none())
        {
            if owner.is_none() {
                seen[at] = seen[at].clone().owned_by(None);
            }
            continue;
        }
        let server = Server::listener(
            *port,
            socket_owner.and_then(|(_, name)| name.clone()),
            socket_owner.map(|(pid, _)| *pid),
        )
        .owned_by(if existing.is_some() { None } else { owner });
        match existing {
            Some(at) => seen[at] = server,
            None => seen.push(server),
        }
    }
    seen.sort_by_key(|server| server.port);
    Some(ScanResult { listeners: seen })
}

enum CommandError {
    NotFound,
    Failed,
}

/// Runs a command with a timeout and an output cap, from a blocking thread.
fn run_command(
    command: &str,
    args: &[&str],
    timeout: Duration,
    max_output_bytes: usize,
) -> Result<String, CommandError> {
    use tokio::io::AsyncReadExt;
    tokio::runtime::Handle::current().block_on(async {
        let mut child = tokio::process::Command::new(command)
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => CommandError::NotFound,
                _ => CommandError::Failed,
            })?;
        let mut stdout = child.stdout.take().ok_or(CommandError::Failed)?;
        let run = async {
            let mut output = Vec::new();
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let read = stdout
                    .read(&mut chunk)
                    .await
                    .map_err(|_| CommandError::Failed)?;
                if read == 0 {
                    break;
                }
                output.extend_from_slice(&chunk[..read]);
                // Partial output could hide another app's listener on an owned port.
                if output.len() > max_output_bytes {
                    return Err(CommandError::Failed);
                }
            }
            child.wait().await.map_err(|_| CommandError::Failed)?;
            Ok(String::from_utf8_lossy(&output).into_owned())
        };
        tokio::time::timeout(timeout, run)
            .await
            .map_err(|_| CommandError::Failed)?
    })
}
