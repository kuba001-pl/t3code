//! Starts this computer's server, starts it again when it ends, and stops it with the app
//! (`DesktopBackendManager.ts`).

use std::path::PathBuf;
use std::pin::Pin;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use hmac::{Hmac, Mac as _};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::json;
use sha2::Sha256;
use t3_client::http;
use tokio::io::AsyncReadExt as _;
use tokio::process::{Child, Command as Process};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, timeout};
use url::Url;

use super::exposure;
use super::home::{self, Home, LaunchLock, Settings};
use super::orphan::{self, Tracked};
use super::shell::ShellEnvironment;
use super::wire::Line;

const FIRST_PORT: u16 = 3773;
const FIRST_RESTART_DELAY: Duration = Duration::from_millis(500);
const LONGEST_RESTART_DELAY: Duration = Duration::from_secs(10);
/// Ends in a row, without one that got ready, before the app says so.
const FAILED_STARTS: u32 = 3;
const READY_POLL: Duration = Duration::from_millis(20);
const READY_REQUEST: Duration = Duration::from_secs(1);
const READY_TIMEOUT: Duration = Duration::from_secs(3 * 60);
const TERMINATE_GRACE: Duration = Duration::from_secs(5);
const KILL_GRACE: Duration = Duration::from_secs(2);
const DRAIN: Duration = Duration::from_secs(5);
/// A quitting app's server holds the home until it is gone, which can outlast a relaunch.
const HOME_RELEASE: Duration = Duration::from_secs(10);
const HOME_POLL: Duration = Duration::from_millis(250);
const UPGRADE_POLL: Duration = Duration::from_millis(500);
const OUTPUT_KEPT: usize = 4_000;
const LOG_BYTES: u64 = 10 * 1024 * 1024;
const TOKEN_WINDOW_MS: i64 = 12 * 60 * 60 * 1000;

/// `desktopBootstrap.ts`: another server has the home; a managed policy refused the start.
const EXIT_HOME_OWNED: i32 = 78;
const EXIT_POLICY: i32 = 77;

/// Set for the app itself, not for its server.
const NOT_FOR_THE_SERVER: [&str; 9] = [
    "T3CODE_PORT",
    "T3CODE_MODE",
    "T3CODE_NO_BROWSER",
    "T3CODE_HOST",
    "T3CODE_DESKTOP_WS_URL",
    "T3CODE_DESKTOP_LAN_HOST",
    "T3CODE_DESKTOP_HTTPS_ENDPOINTS",
    "T3CODE_TAILSCALE_SERVE",
    "T3CODE_TAILSCALE_SERVE_PORT",
];

pub struct Launch {
    pub program: PathBuf,
    pub home: Home,
    pub config_dir: PathBuf,
    pub version: String,
    /// `T3CODE_PORT`; without it the first free one from 3773.
    pub port: Option<u16>,
    pub line: Line,
}

/// How to reach a server that is ready.
#[derive(Clone, Debug, PartialEq)]
pub struct Access {
    pub url: Url,
    pub token: String,
    pub environment_id: String,
    pub label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StartFailure {
    pub reason: String,
    pub output: String,
    pub managed_policy: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Starting,
    /// The new version's server changes the database: which step of how many, once it said so.
    Upgrading(Option<(u32, u32)>),
    Ready(Access),
    /// It keeps failing to start; the app goes on trying.
    Failing(StartFailure),
    /// Another server has the home. The text says whose it is and what to do.
    Unavailable(String),
}

pub enum Command {
    /// Starts the server again, with the settings as they are now.
    Restart,
    /// The server refused the token.
    Renew,
    Stop(std::sync::mpsc::Sender<()>),
}

#[derive(Default)]
struct Output(Mutex<String>);

impl Output {
    fn push(&self, text: &str) {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        kept.push_str(text);
        if kept.len() > 4 * OUTPUT_KEPT {
            *kept = tail(&kept).to_owned();
        }
    }

    /// `databaseMigrationProgress`: how far the server's upgrade of the database is, while one runs.
    fn upgrade(&self) -> Option<Option<(u32, u32)>> {
        upgrade(&self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// Whether the server repairs its database, which a large one can keep it at for minutes.
    fn is_reclaiming(&self) -> bool {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let ended = kept.rfind("Reclaimed database space");
        let ended = ended.max(kept.rfind("Database space reclamation failed"));
        kept.rfind("Reclaiming database space") > ended
    }

    fn take(&self) -> String {
        let kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        tail(&kept).to_owned()
    }
}

/// Reads the lines both servers print around their migrations.
fn upgrade(output: &str) -> Option<Option<(u32, u32)>> {
    const STEP: &str = "Upgrading database";
    let begun = output.rfind("Running database migrations");
    let step = output.rfind(STEP);
    let now = begun.max(step)?;
    if output.rfind("Migrations ran successfully") > Some(now) {
        return None;
    }
    let count = step.filter(|step| Some(*step) == Some(now)).and_then(|at| {
        let (count, _) = output[at + STEP.len()..]
            .strip_prefix(" (")?
            .split_once(')')?;
        let (current, total) = count.split_once(" of ")?;
        Some((current.parse().ok()?, total.parse().ok()?))
    });
    Some(count)
}

fn tail(text: &str) -> &str {
    match text.char_indices().rev().nth(OUTPUT_KEPT - 1) {
        Some((start, _)) => &text[start..],
        None => text,
    }
}

fn hmac_hex(secret: &str, message: &str) -> String {
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes a key of any length");
    mac.update(message.as_bytes());
    let bytes = mac.finalize().into_bytes();
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn secret() -> String {
    let half = || uuid::Uuid::new_v4().simple().to_string();
    half() + &half()
}

/// What the server and this app know, and nobody else on the computer.
struct Secrets {
    sign_in: String,
    ready: String,
}

fn free_port() -> Option<u16> {
    let free = |port: u16, host: &str| match std::net::TcpListener::bind((host, port)) {
        Ok(_) => true,
        // Without IPv6 the port is not taken there.
        Err(error) => {
            host == "::"
                && matches!(
                    error.raw_os_error().map(nix::errno::Errno::from_raw),
                    Some(nix::errno::Errno::EADDRNOTAVAIL | nix::errno::Errno::EAFNOSUPPORT)
                )
        }
    };
    (FIRST_PORT..=u16::MAX).find(|port| {
        ["127.0.0.1", "0.0.0.0", "::"]
            .iter()
            .all(|host| free(*port, host))
    })
}

struct Server {
    child: Child,
    pid: i32,
    output: Arc<Output>,
    readers: Vec<JoinHandle<()>>,
    record: Option<Tracked>,
}

impl Server {
    fn start(
        launch: &Launch,
        port: u16,
        settings: &Settings,
        shell: Option<&ShellEnvironment>,
        secrets: &Secrets,
    ) -> Result<Self, String> {
        let missing = || format!("missing server entry at {}", launch.program.display());
        if !launch.program.is_file() {
            return Err(missing());
        }
        let host = if settings.network_access && exposure::has_network_address() {
            "0.0.0.0"
        } else {
            "127.0.0.1"
        };
        let bootstrap = json!({
            "mode": "desktop",
            "noBrowser": true,
            "port": port,
            "t3Home": launch.home.base,
            "host": host,
            "desktopBootstrapToken": secrets.sign_in,
            "desktopBootstrapSecret": secrets.sign_in,
            "desktopReadinessSecret": secrets.ready,
            "desktopAppUpdate": true,
            "tailscaleServeEnabled": settings.tailscale_serve,
            "tailscaleServePort": settings.tailscale_port,
        });
        let input = launch.line.open(bootstrap.to_string());
        let mut command = Process::new(&launch.program);
        command
            .args(shell.is_some().then_some(super::shell::READY))
            .args(["--bootstrap-fd", "0"])
            .stdin(input.map_err(|error| error.to_string())?)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(home) = std::env::var_os("HOME") {
            command.current_dir(home);
        }
        for name in NOT_FOR_THE_SERVER {
            command.env_remove(name);
        }
        if let Some(shell) = shell {
            shell.apply(&mut command);
        }
        let mut child = command.spawn().map_err(|error| error.to_string())?;
        // With it goes this app's hold on the server's end of the line.
        drop(command);
        let pid = child.id().and_then(|pid| i32::try_from(pid).ok());
        let pid = pid.ok_or("the server ended at once")?;
        let record = orphan::track(&launch.config_dir, pid);
        let output = Arc::new(Output::default());
        let readers = [
            child
                .stdout
                .take()
                .map(|stream| read(stream, output.clone())),
            child
                .stderr
                .take()
                .map(|stream| read(stream, output.clone())),
        ];
        Ok(Self {
            child,
            pid,
            output,
            readers: readers.into_iter().flatten().collect(),
            record,
        })
    }

    async fn stop(mut self) {
        let pid = Pid::from_raw(self.pid);
        let _ = kill(pid, Signal::SIGTERM);
        if timeout(TERMINATE_GRACE, self.child.wait()).await.is_err() {
            let _ = kill(pid, Signal::SIGKILL);
            if timeout(KILL_GRACE, self.child.wait()).await.is_err() {
                return;
            }
        }
        if let Some(record) = self.record.take() {
            record.ended();
        }
    }

    /// What it wrote last. A process it left behind may hold its output open.
    async fn ended(mut self) -> String {
        if let Some(record) = self.record.take() {
            record.ended();
        }
        let deadline = Instant::now() + DRAIN;
        for reader in &mut self.readers {
            let _ = tokio::time::timeout_at(deadline, reader).await;
        }
        self.output.take()
    }
}

fn read(
    mut stream: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    output: Arc<Output>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut chunk = [0; 8192];
        while let Ok(size) = stream.read(&mut chunk).await {
            if size == 0 {
                break;
            }
            output.push(&String::from_utf8_lossy(&chunk[..size]));
        }
    })
}

/// Waits until the server that was started, and not another one on its port, answers; then signs
/// in, with `known` when it is still good.
async fn sign_in(
    client: reqwest::Client,
    url: Url,
    ready: String,
    sign_in: String,
    known: Option<Access>,
) -> Access {
    let challenge = uuid::Uuid::new_v4().to_string();
    let proof = hmac_hex(&ready, &format!("t3-desktop-readiness:{challenge}"));
    let mut address = url.clone();
    address.set_path("/.well-known/t3/desktop-readiness");
    address.set_query(Some(&format!("challenge={challenge}")));
    loop {
        let answer = client
            .get(address.clone())
            .timeout(READY_REQUEST)
            .send()
            .await;
        if let Ok(answer) = answer
            && answer.status().is_success()
            && answer.text().await.is_ok_and(|text| text == proof)
        {
            break;
        }
        sleep(READY_POLL).await;
    }
    loop {
        match access(&url, &sign_in, known.as_ref()).await {
            Ok(access) => return access,
            Err(error) => eprintln!("could not sign in to the local server: {error}"),
        }
        sleep(FIRST_RESTART_DELAY).await;
    }
}

async fn access(
    url: &Url,
    sign_in: &str,
    known: Option<&Access>,
) -> Result<Access, http::HttpRequestError> {
    let descriptor = http::fetch_descriptor(url).await?;
    let token = match known {
        Some(known) if http::auth_session(url, &known.token).await?.authenticated => {
            known.token.clone()
        }
        _ => {
            let window = crate::time::now_ms().div_euclid(TOKEN_WINDOW_MS);
            let token = hmac_hex(sign_in, &format!("t3-desktop-bootstrap:{window}"));
            http::pair(url, &token, Some("T3 Code Desktop"))
                .await?
                .access_token
        }
    };
    Ok(Access {
        url: url.clone(),
        token,
        environment_id: descriptor.environment_id,
        label: descriptor.label,
    })
}

fn describe_exit(status: &ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt as _;
    let signal = status
        .signal()
        .and_then(|signal| Signal::try_from(signal).ok());
    match (status.code(), signal) {
        (Some(code), _) => format!("code={code}"),
        (None, Some(signal)) => format!("killed by {signal}"),
        (None, None) => "ended".into(),
    }
}

/// How one run of the server went.
enum End {
    Exited(ExitStatus, String),
    NotStarted(String),
    Restart,
    Stop(std::sync::mpsc::Sender<()>),
}

struct Supervisor {
    launch: Launch,
    status: watch::Sender<Status>,
    commands: mpsc::UnboundedReceiver<Command>,
    client: reqwest::Client,
    secrets: Secrets,
    port: u16,
    url: Url,
    shell: Option<ShellEnvironment>,
    /// The login shell being asked beside the server.
    asking: Option<Work<Option<ShellEnvironment>>>,
    access: Option<Access>,
    /// Ends since a server was last ready.
    failed: u32,
    /// Kept while a server that was reached over SSH makes way for this one.
    launch_lock: Option<LaunchLock>,
}

/// Runs the server until it is told to stop.
pub async fn run(
    launch: Launch,
    status: watch::Sender<Status>,
    mut commands: mpsc::UnboundedReceiver<Command>,
) {
    orphan::recover(&launch.config_dir).await;
    let Some(port) = launch.port.or_else(free_port) else {
        let reason = format!(
            "No desktop backend port is available on hosts 127.0.0.1, 0.0.0.0, :: between {FIRST_PORT} and {}.",
            u16::MAX
        );
        status.send_replace(Status::Failing(StartFailure {
            reason,
            output: String::new(),
            managed_policy: false,
        }));
        return until_stopped(&mut commands).await;
    };
    let url = Url::parse(&format!("http://127.0.0.1:{port}/")).expect("a loopback address");
    let cwd = std::env::var_os("HOME").map_or_else(|| "/".into(), PathBuf::from);
    let supervisor = Supervisor {
        shell: ShellEnvironment::cached(&launch.home.state),
        asking: Some(Box::pin(ShellEnvironment::read(
            launch.program.clone(),
            cwd,
        ))),
        client: http::client(),
        secrets: Secrets {
            sign_in: secret(),
            ready: secret(),
        },
        launch,
        status,
        commands,
        port,
        url,
        access: None,
        failed: 0,
        launch_lock: None,
    };
    supervisor.supervise().await;
}

async fn until_stopped(commands: &mut mpsc::UnboundedReceiver<Command>) {
    while let Some(command) = commands.recv().await {
        if let Command::Stop(done) = command {
            let _ = done.send(());
            return;
        }
    }
}

/// Something done beside the server; dropping it ends it.
type Work<T> = Pin<Box<dyn Future<Output = T> + Send>>;

/// The result of `work`, once; never when there is none.
async fn result<T>(work: &mut Option<Work<T>>) -> T {
    let Some(future) = work else {
        return std::future::pending().await;
    };
    let result = future.await;
    *work = None;
    result
}

impl Supervisor {
    async fn supervise(mut self) {
        // Only the first start ever waits for the shell.
        if self.shell.is_none() && !self.first_answer().await {
            return;
        }
        let mut home_free_by: Option<Instant> = None;
        loop {
            let end = self.run_once(&mut home_free_by).await;
            let delay = match end {
                End::Stop(done) => {
                    let _ = done.send(());
                    return;
                }
                End::Restart => continue,
                End::Exited(status, _) if status.code() == Some(EXIT_HOME_OWNED) => {
                    let deadline =
                        *home_free_by.get_or_insert_with(|| Instant::now() + HOME_RELEASE);
                    if self.launch_lock.is_none() {
                        self.launch_lock =
                            home::reclaim(&self.launch.home, &self.launch.version).await;
                        if self.launch_lock.is_some() {
                            home_free_by = Some(Instant::now() + HOME_RELEASE);
                            continue;
                        }
                    }
                    if Instant::now() >= deadline {
                        self.launch_lock = None;
                        let owner = self.launch.home.owner();
                        let message = home::owned_message(owner.as_ref());
                        self.status.send_replace(Status::Unavailable(message));
                        return until_stopped(&mut self.commands).await;
                    }
                    HOME_POLL
                }
                End::Exited(status, output) => {
                    let reason = describe_exit(&status);
                    self.failed(&reason, output, status.code() == Some(EXIT_POLICY))
                }
                End::NotStarted(reason) => self.failed(&reason, String::new(), false),
            };
            if let Some(done) = self.pause(delay).await {
                let _ = done.send(());
                return;
            }
        }
    }

    /// Counts a start that failed or a server that ended, and says how long to wait.
    fn failed(&mut self, reason: &str, output: String, managed_policy: bool) -> Duration {
        self.log(reason, &output);
        let delay = FIRST_RESTART_DELAY * 2_u32.saturating_pow(self.failed.min(8));
        self.failed += 1;
        if managed_policy || self.failed >= FAILED_STARTS {
            self.status.send_replace(Status::Failing(StartFailure {
                reason: format!("The server could not start ({reason})."),
                output,
                managed_policy,
            }));
        } else {
            self.starting();
        }
        delay.min(LONGEST_RESTART_DELAY)
    }

    /// A failure stays shown until a server is ready.
    fn starting(&self) {
        self.status.send_if_modified(|status| {
            let changes = matches!(status, Status::Ready(_) | Status::Upgrading(_));
            if changes {
                *status = Status::Starting;
            }
            changes
        });
    }

    fn log(&self, reason: &str, output: &str) {
        eprintln!("the local server ended ({reason})");
        let path = self.launch.home.logs().join("server-child.log");
        let line = json!({
            "message": "backend child process failure",
            "level": "ERROR",
            "timestamp": crate::time::iso_from_ms(crate::time::now_ms()),
            "annotations": {"component": "desktop-backend-child", "details": reason, "output": output},
        });
        let write = || {
            std::fs::create_dir_all(self.launch.home.logs())?;
            if std::fs::metadata(&path).is_ok_and(|log| log.len() > LOG_BYTES) {
                std::fs::rename(&path, path.with_extension("log.1"))?;
            }
            let mut log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)?;
            std::io::Write::write_all(&mut log, format!("{line}\n").as_bytes())
        };
        if let Err(error) = write() {
            eprintln!("could not write {}: {error}", path.display());
        }
    }

    /// Waits before the next start, unless the user asks for it now.
    async fn pause(&mut self, delay: Duration) -> Option<std::sync::mpsc::Sender<()>> {
        let deadline = Instant::now() + delay;
        loop {
            tokio::select! {
                () = tokio::time::sleep_until(deadline) => return None,
                command = self.commands.recv() => match command {
                    Some(Command::Stop(done)) => return Some(done),
                    Some(Command::Restart) => return None,
                    Some(Command::Renew) => {}
                    None => std::future::pending().await,
                },
            }
        }
    }

    async fn first_answer(&mut self) -> bool {
        loop {
            tokio::select! {
                answer = result(&mut self.asking) => {
                    self.learn(answer);
                    return true;
                }
                command = self.commands.recv() => match command {
                    Some(Command::Stop(done)) => {
                        let _ = done.send(());
                        return false;
                    }
                    Some(_) => {}
                    None => return false,
                },
            }
        }
    }

    /// Keeps what the shell said; whether a server started before has to start again for it.
    fn learn(&mut self, answer: Option<ShellEnvironment>) -> bool {
        let Some(answer) = answer else {
            return false;
        };
        let new = ShellEnvironment::renewed(self.shell.as_ref(), answer);
        let outdated = (self.shell.as_ref()).is_some_and(|old| old.is_outdated_by(&new));
        new.save(&self.launch.home.state);
        self.shell = Some(new);
        outdated
    }

    async fn run_once(&mut self, home_free_by: &mut Option<Instant>) -> End {
        let settings = exposure::within_policy(self.launch.home.settings());
        let mut server = match Server::start(
            &self.launch,
            self.port,
            &settings,
            self.shell.as_ref(),
            &self.secrets,
        ) {
            Ok(server) => server,
            Err(reason) => return End::NotStarted(reason),
        };
        let mut signing_in = Some(self.sign_in());
        let mut late = Instant::now() + READY_TIMEOUT;
        let mut looks = tokio::time::interval(UPGRADE_POLL);
        loop {
            let pending = signing_in.is_some();
            tokio::select! {
                biased;
                command = self.commands.recv() => match command {
                    Some(Command::Stop(done)) => {
                        server.stop().await;
                        return End::Stop(done);
                    }
                    Some(Command::Restart) => {
                        self.starting();
                        server.stop().await;
                        return End::Restart;
                    }
                    Some(Command::Renew) => {
                        if signing_in.is_none() {
                            self.access = None;
                            let sign_in = self.sign_in();
                            signing_in = Some(Box::pin(async {
                                sleep(FIRST_RESTART_DELAY).await;
                                sign_in.await
                            }));
                        }
                    }
                    None => {
                        server.stop().await;
                        return std::future::pending().await;
                    }
                },
                status = server.child.wait() => {
                    let output = server.ended().await;
                    return match status {
                        Ok(status) => End::Exited(status, output),
                        Err(error) => End::NotStarted(error.to_string()),
                    };
                }
                access = result(&mut signing_in) => {
                    self.failed = 0;
                    *home_free_by = None;
                    self.launch_lock = None;
                    self.access = Some(access.clone());
                    home::remember_started_version(&self.launch.home.state, &self.launch.version);
                    self.status.send_replace(Status::Ready(access));
                }
                _ = looks.tick(), if pending => {
                    if let Some(count) = server.output.upgrade() {
                        self.status.send_if_modified(|status| {
                            let now = Status::Upgrading(count);
                            let changes = *status != now && !matches!(status, Status::Failing(_));
                            if changes {
                                *status = now;
                            }
                            changes
                        });
                    }
                }
                () = tokio::time::sleep_until(late), if pending => {
                    late = Instant::now() + READY_TIMEOUT;
                    // One step of a large database can take longer.
                    if server.output.upgrade().is_some() || server.output.is_reclaiming() {
                        continue;
                    }
                    self.status.send_replace(Status::Failing(StartFailure {
                        reason: "The server started but did not become ready in time.".into(),
                        output: server.output.take(),
                        managed_policy: false,
                    }));
                }
                answer = result(&mut self.asking) => {
                    if self.learn(answer) {
                        eprintln!("starting the local server again: the login shell's environment changed");
                        self.starting();
                        server.stop().await;
                        return End::Restart;
                    }
                }
            }
        }
    }

    fn sign_in(&self) -> Work<Access> {
        Box::pin(sign_in(
            self.client.clone(),
            self.url.clone(),
            self.secrets.ready.clone(),
            self.secrets.sign_in.clone(),
            self.access.clone(),
        ))
    }
}
