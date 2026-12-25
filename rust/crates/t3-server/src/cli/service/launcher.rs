//! `t3 __service-launcher` (`serviceLauncher.ts`): what the unit starts. It runs the selected
//! version as its child and moves the service to another version and back.
//!
//! systemd and launchd restart a program that ends, but neither can tell a new version that never
//! gets ready from one that is slow, put a database back, or start another version than the unit
//! names. So a small process that outlives the server stays above it, from the same executable:
//!
//! - The server asks for an update over a socket it has as its standard input. The launcher checks
//!   the unpacked version and the room for a copy of the database, records the update as pending
//!   and stops the server, which hands over its running threads as at any restart.
//! - It copies the database, starts the new version as a trial and waits until that says it is
//!   prepared. Only then the version is selected; until then every start of the launcher tries
//!   again or goes back.
//! - A trial that ends or is not prepared in half an hour is stopped, the database comes back from
//!   the copy, and the version before runs again, with the reason in `service-state.json`.
//! - It waits for disk space and for a home that another server has, instead of being restarted by
//!   the service manager until that gives up, and it keeps the service's log short.
//!
//! Each step is on the disk before the next one starts, so a power cut at any point leaves either
//! the old selection, a pending update with its database copy, or a restore that starts over.

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;

use super::backup::{Backup, free_bytes};
use super::env_file;
use super::manager::{Service, compare_versions, is_exact_version};
use super::state::{CONTEXT_ENV, Context, PROTOCOL, Reply, Request, SelectionLock, State};
use super::state::{Update, UpdateStatus};
use crate::ownership::{EXIT_CODE_STATE_DIR_OWNED, HeldLock};

const STOP_MARKER: &str = ".service-stopping";
const RESTART_PENDING: &str = ".restart-pending";
const SERVING_LOCK: &str = "service-serving.lock";
const LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// How long the launcher waits for what; tests wait less.
#[derive(Clone, Copy)]
pub struct Waits {
    /// Between the answer to an update request and the stop, so that clients hear of it.
    pub handoff: Duration,
    pub prepared: Duration,
    pub terminate: Duration,
    pub disk_space: Duration,
    pub home: Duration,
    pub log: Duration,
}

impl Waits {
    pub const DEFAULT: Self = Self {
        handoff: Duration::from_secs(2),
        prepared: Duration::from_secs(30 * 60),
        terminate: Duration::from_secs(5),
        disk_space: Duration::from_secs(30),
        home: Duration::from_secs(30),
        log: Duration::from_secs(10 * 60),
    };
}

const MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;

pub fn version_dir(base_dir: &Path, version: &str) -> PathBuf {
    base_dir.join("runtime").join("versions").join(version)
}

/// Written into a version's folder last.
pub const INSTALL_COMPLETE: &str = ".install-complete";

/// Whether the version was unpacked to its end.
pub fn is_installed(base_dir: &Path, version: &str) -> bool {
    let dir = version_dir(base_dir, version);
    let marked = std::fs::read_to_string(dir.join(INSTALL_COMPLETE));
    dir.join("t3").is_file() && marked.is_ok_and(|marked| marked.trim() == version)
}

enum Event {
    Asked(u64, Request),
    Exited(u64, ExitStatus),
    Stop,
}

struct Child {
    /// Tells this child's events from those of one before it.
    id: u64,
    pid: Pid,
    version: String,
    is_trial: bool,
    socket: UnixStream,
}

/// What is done when the time comes.
enum Timer {
    /// The server heard that its update is accepted.
    Handoff,
    /// A trial has not said that it is prepared.
    Prepared,
    /// There may be disk space now.
    DiskSpace(Start),
    /// The server that has the home may be gone.
    HomeOwned { free: bool },
}

#[derive(Clone)]
enum Start {
    Active,
    Trial(Update),
    Return(Update, UpdateStatus, String),
}

type Failed = Box<dyn std::error::Error + Send + Sync>;

pub struct Launcher<'a> {
    base_dir: PathBuf,
    state: State,
    /// The unit, pointed at the version that was committed.
    service: Option<&'a Service<'a>>,
    environment: Vec<(String, String)>,
    waits: Waits,
    child: Option<Child>,
    timer: Option<(Instant, Timer)>,
    children: u64,
    events: Receiver<Event>,
    sender: Sender<Event>,
    stopping: Arc<AtomicBool>,
    /// Held while there is a server or one is about to start, for an SSH launch to wait on.
    serving: Option<HeldLock>,
}

/// Ends the launcher from another thread.
#[derive(Clone)]
pub struct Stopper {
    sender: Sender<Event>,
    stopping: Arc<AtomicBool>,
    marker: PathBuf,
}

impl Stopper {
    pub fn stop(&self) {
        // At once: the server reads it while it stops.
        let _ = std::fs::write(&self.marker, "");
        self.stopping.store(true, Ordering::Relaxed);
        let _ = self.sender.send(Event::Stop);
    }
}

fn say(text: &str) {
    // A full disk under the log must not end the launcher that waits for space.
    let _ = writeln!(std::io::stderr(), "[service-launcher] {text}");
}

impl<'a> Launcher<'a> {
    pub fn new(
        base_dir: &Path,
        state: State,
        service: Option<&'a Service<'a>>,
        environment: Vec<(String, String)>,
        waits: Waits,
    ) -> Self {
        let (sender, events) = channel();
        Self {
            base_dir: base_dir.to_owned(),
            state,
            service,
            environment,
            waits,
            child: None,
            timer: None,
            children: 0,
            events,
            sender,
            stopping: Arc::default(),
            serving: None,
        }
    }

    pub fn stopper(&self) -> Stopper {
        Stopper {
            sender: self.sender.clone(),
            stopping: self.stopping.clone(),
            marker: self.runtime(STOP_MARKER),
        }
    }

    fn runtime(&self, name: &str) -> PathBuf {
        self.base_dir.join("runtime").join(name)
    }

    fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::Relaxed)
    }

    /// Runs until it is stopped, or until its server ended, which the service manager answers by
    /// starting everything again.
    pub fn run(mut self) -> Result<(), Failed> {
        let result = self.recover().and_then(|()| self.supervise());
        if let Some(child) = self.child.take() {
            self.terminate(child);
        }
        result
    }

    fn supervise(&mut self) -> Result<(), Failed> {
        while !self.is_stopping() {
            let event = match &self.timer {
                Some((at, _)) => match self
                    .events
                    .recv_timeout(at.saturating_duration_since(Instant::now()))
                {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => {
                        let timer = self.timer.take().map(|(_, timer)| timer);
                        self.due(timer)?;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => return Ok(()),
                },
                None => self.events.recv()?,
            };
            match event {
                Event::Stop => return Ok(()),
                Event::Asked(id, request) => {
                    if self.child.as_ref().is_some_and(|child| child.id == id) {
                        self.asked(request)?;
                    }
                }
                Event::Exited(id, status) => {
                    if self.child.as_ref().is_some_and(|child| child.id == id) {
                        self.exited(status)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn due(&mut self, timer: Option<Timer>) -> Result<(), Failed> {
        match timer {
            None => Ok(()),
            Some(Timer::Handoff) => self.begin_trial(),
            Some(Timer::Prepared) => {
                let Some(pending) = self.pending() else {
                    return Ok(());
                };
                self.go_back(&pending, UpdateStatus::RolledBack, "prepared-timeout")
            }
            Some(Timer::DiskSpace(start)) => self.start(start),
            Some(Timer::HomeOwned { free }) => {
                let owned = crate::ownership::is_state_owned(&self.base_dir);
                // An app that restarts frees the home for some seconds; leave it that gap.
                if owned || !free {
                    self.wait(self.waits.home, Timer::HomeOwned { free: !owned });
                    return Ok(());
                }
                say("The T3 home is free again. Starting the server.");
                match self.pending() {
                    Some(pending) => self.start(Start::Trial(pending)),
                    None => self.start(Start::Active),
                }
            }
        }
    }

    fn wait(&mut self, time: Duration, timer: Timer) {
        self.timer = Some((Instant::now() + time, timer));
    }

    fn pending(&self) -> Option<Update> {
        self.state.update.clone().filter(Update::is_pending)
    }

    fn backup<'b>(&self, update: &'b Update) -> Backup<'b> {
        let database = update.db_path.as_deref().unwrap_or(Path::new(""));
        Backup::new(&self.base_dir, &update.id, database)
    }

    /// Writes the state, unless an install selected another version meanwhile.
    fn select(&mut self, next: State) -> Result<(), Failed> {
        let _lock = SelectionLock::acquire(&State::path(&self.base_dir))?;
        let selected = State::read(&self.base_dir)?;
        if !selected.is_some_and(|selected| selected.is_same_selection(&self.state)) {
            return Err("Service selection changed. Restart the service before updating.".into());
        }
        next.write(&self.base_dir)?;
        self.state = next;
        Ok(())
    }

    /// Goes on from where the last launcher ended.
    fn recover(&mut self) -> Result<(), Failed> {
        let _ = std::fs::remove_file(self.runtime(STOP_MARKER));
        if let Err(error) = self.clear_restart_pending() {
            say(&format!("Could not clear {RESTART_PENDING}: {error}"));
        }
        let Some(update) = self.state.update.clone() else {
            return self.start(Start::Active);
        };
        if !update.is_pending() {
            let _ = self.backup(&update).discard();
            let started = self.start(Start::Active);
            self.repoint_unit();
            return started;
        }
        if self.backup(&update).is_restoring() {
            return self.go_back(&update, UpdateStatus::Failed, "rollback-interrupted");
        }
        if !is_installed(&self.base_dir, &update.target_version) {
            return self.go_back(&update, UpdateStatus::Failed, "target-runtime-missing");
        }
        self.start(Start::Trial(update))
    }

    /// `t3 update` leaves it when the service still ran the version before.
    fn clear_restart_pending(&self) -> Result<(), Failed> {
        let path = self.runtime(RESTART_PENDING);
        let Ok(awaited) = std::fs::read_to_string(&path) else {
            return Ok(());
        };
        let awaited = awaited.trim();
        let _lock = SelectionLock::acquire(&State::path(&self.base_dir))?;
        let same = State::read(&self.base_dir)?
            .is_some_and(|selected| selected.is_same_selection(&self.state));
        if same
            && is_exact_version(awaited)
            && compare_versions(awaited, &self.state.active_version).is_le()
        {
            std::fs::remove_file(path)?;
        }
        Ok(())
    }

    fn disk_space_blocker(&self) -> Option<String> {
        let database = self.pending().and_then(|update| update.db_path);
        let database =
            database.unwrap_or_else(|| self.base_dir.join("userdata").join("statev2.sqlite"));
        let database = std::fs::canonicalize(&database).unwrap_or(database);
        let folders = [Some(self.base_dir.as_path()), database.parent()];
        let free = folders.into_iter().flatten().filter_map(free_bytes).min()?;
        (free < MIN_FREE_BYTES).then(|| {
            format!("T3 Code needs at least {MIN_FREE_BYTES} bytes free before starting the server; {free} bytes available.")
        })
    }

    /// Starts a server, or goes back to one; later when there is no room to run it in.
    fn start(&mut self, start: Start) -> Result<(), Failed> {
        if self.is_stopping() {
            return Ok(());
        }
        if let Some(blocker) = self.disk_space_blocker() {
            if self.serving.take().is_some() || self.children == 0 {
                say(&format!(
                    "{blocker} Waiting for free space before retrying."
                ));
            }
            self.wait(self.waits.disk_space, Timer::DiskSpace(start));
            return Ok(());
        }
        if self.serving.is_none() {
            self.serving = HeldLock::take(&self.runtime(SERVING_LOCK));
        }
        match start {
            Start::Active => {
                let version = self.state.active_version.clone();
                let update = self.state.update.clone();
                self.spawn(&version, false, update)
            }
            Start::Trial(pending) => {
                if let Err(error) = self.backup(&pending).make(&self.stopping) {
                    // A stop leaves the update pending for the next start.
                    if self.is_stopping() {
                        return Ok(());
                    }
                    say(&format!("Could not copy the database: {error}"));
                    return self.go_back(&pending, UpdateStatus::Failed, "db-backup-failed");
                }
                let version = pending.target_version.clone();
                if let Err(error) = self.spawn(&version, true, Some(pending.clone())) {
                    say(&format!("Could not start t3@{version}: {error}"));
                    return self.go_back(&pending, UpdateStatus::Failed, "candidate-start-failed");
                }
                self.wait(self.waits.prepared, Timer::Prepared);
                Ok(())
            }
            Start::Return(pending, status, reason) => self.go_back(&pending, status, &reason),
        }
    }

    fn spawn(
        &mut self,
        version: &str,
        is_trial: bool,
        update: Option<Update>,
    ) -> Result<(), Failed> {
        if !is_installed(&self.base_dir, version) {
            return Err(format!("Selected t3@{version} runtime is missing or incomplete.").into());
        }
        let context = serde_json::to_string(&Context {
            protocol: PROTOCOL,
            child_version: version.to_owned(),
            launcher: nix::unistd::getpid().as_raw(),
            update,
        })?;
        let (socket, theirs) = UnixStream::pair()?;
        let mut command = Command::new(version_dir(&self.base_dir, version).join("t3"));
        command
            .arg("serve")
            .env_clear()
            .envs(self.environment.iter().map(|(name, value)| (name, value)))
            .env(CONTEXT_ENV, context)
            .stdin(OwnedFd::from(theirs));
        let mut process = command.spawn()?;
        self.children += 1;
        let id = self.children;
        let pid = Pid::from_raw(i32::try_from(process.id())?);
        let asked = self.sender.clone();
        let lines = BufReader::new(socket.try_clone()?);
        std::thread::spawn(move || {
            for line in lines.lines().map_while(Result::ok) {
                if let Ok(request) = serde_json::from_str(&line) {
                    let _ = asked.send(Event::Asked(id, request));
                }
            }
        });
        let ended = self.sender.clone();
        std::thread::spawn(move || {
            if let Ok(status) = process.wait() {
                let _ = ended.send(Event::Exited(id, status));
            }
        });
        self.child = Some(Child {
            id,
            pid,
            version: version.to_owned(),
            is_trial,
            socket,
        });
        Ok(())
    }

    /// Stops a server and waits until it is gone.
    fn terminate(&mut self, child: Child) {
        let _ = kill(child.pid, Signal::SIGTERM);
        let mut force = Some(Instant::now() + self.waits.terminate);
        loop {
            let event = match force {
                Some(at) => self
                    .events
                    .recv_timeout(at.saturating_duration_since(Instant::now())),
                None => self.events.recv().map_err(RecvTimeoutError::from),
            };
            match event {
                Ok(Event::Exited(id, _)) if id == child.id => return,
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {
                    let _ = kill(child.pid, Signal::SIGKILL);
                    force = None;
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    fn reply(&self, reply: &Reply) -> std::io::Result<()> {
        let Some(child) = &self.child else {
            return Ok(());
        };
        let line = serde_json::to_string(reply)?;
        (&child.socket).write_all(format!("{line}\n").as_bytes())
    }

    fn asked(&mut self, request: Request) -> Result<(), Failed> {
        match request {
            Request::RequestUpdate {
                target_version,
                db_path,
            } => {
                let reply = match self.accept(&target_version, &db_path) {
                    Ok(update_id) => Reply::UpdateAccepted { update_id },
                    Err(reason) => Reply::UpdateRejected {
                        reason: reason.to_string(),
                    },
                };
                // Accepted or not, the state says so; a server that is gone needs no answer.
                let _ = self.reply(&reply);
                if matches!(reply, Reply::UpdateAccepted { .. }) {
                    self.wait(self.waits.handoff, Timer::Handoff);
                }
                Ok(())
            }
            Request::Prepared { update_id } => self.prepared(&update_id),
        }
    }

    fn accept(&mut self, target: &str, database: &Path) -> Result<String, Failed> {
        let Some(child) = self.child.as_ref().filter(|child| !child.is_trial) else {
            return Err("Only the active server can request an update.".into());
        };
        let from = child.version.clone();
        if from != self.state.active_version {
            return Err("The requesting server is not the selected active version.".into());
        }
        if self.pending().is_some() {
            return Err("Another server update is already pending.".into());
        }
        if !is_exact_version(target) {
            return Err("The requested target is not an exact version.".into());
        }
        if compare_versions(target, &from).is_le() {
            return Err("Remote updates must select a newer server version.".into());
        }
        if !database.is_absolute() {
            return Err("The requested database path is not absolute.".into());
        }
        if !is_installed(&self.base_dir, target) {
            return Err("The requested target runtime is missing or incomplete.".into());
        }
        let update = Update {
            id: uuid::Uuid::new_v4().to_string(),
            from_version: from,
            target_version: target.to_owned(),
            db_path: Some(database.to_owned()),
            status: UpdateStatus::Pending,
            reason: None,
        };
        let blocker = self.backup(&update).blocker().map_err(|error| {
            format!("Could not check that the database backup fits before updating: {error}. The server was not stopped.")
        })?;
        if let Some(blocker) = blocker {
            return Err(blocker.into());
        }
        let id = update.id.clone();
        self.select(State {
            update: Some(update),
            ..self.state.clone()
        })?;
        Ok(id)
    }

    fn begin_trial(&mut self) -> Result<(), Failed> {
        let Some(pending) = self.pending() else {
            return Ok(());
        };
        let backup = self.backup(&pending);
        let online = backup.start_online(&self.stopping);
        if let Some(child) = self.child.take() {
            self.terminate(child);
        }
        if let Some(online) = online {
            backup.finish(online, &self.stopping);
        }
        self.start(Start::Trial(pending))
    }

    fn prepared(&mut self, update_id: &str) -> Result<(), Failed> {
        let is_trial = self.child.as_ref().is_some_and(|child| child.is_trial);
        let Some(pending) = self.pending().filter(|_| is_trial) else {
            return Err("Trial child reported prepared for an unexpected update.".into());
        };
        if pending.id != update_id {
            return self.go_back(&pending, UpdateStatus::RolledBack, "invalid-prepared");
        }
        self.timer = None;
        self.select(State {
            active_version: pending.target_version.clone(),
            update: Some(pending.ended(UpdateStatus::Committed, None)),
            ..self.state.clone()
        })?;
        if let Some(child) = &mut self.child {
            child.is_trial = false;
        }
        // Before the cleanup, which can take longer than the server waits.
        let update_id = pending.id.clone();
        let _ = self.reply(&Reply::Committed { update_id });
        let _ = self.backup(&pending).discard();
        self.repoint_unit();
        Ok(())
    }

    fn exited(&mut self, status: ExitStatus) -> Result<(), Failed> {
        use std::os::unix::process::ExitStatusExt as _;
        let Some(child) = self.child.take() else {
            return Ok(());
        };
        self.timer = None;
        if status.code() == Some(EXIT_CODE_STATE_DIR_OWNED) {
            return self.idle_while_owned();
        }
        let how = match (status.code(), status.signal()) {
            (Some(code), _) => code.to_string(),
            (None, Some(signal)) => {
                Signal::try_from(signal).map_or_else(|_| signal.to_string(), |it| it.to_string())
            }
            (None, None) => "unknown".into(),
        };
        match self.pending() {
            Some(pending) if child.is_trial => {
                let reason = format!("candidate-exited:{how}");
                self.go_back(&pending, UpdateStatus::RolledBack, &reason)
            }
            // It ended between the answer to its request and the handoff.
            Some(pending) => self.start(Start::Trial(pending)),
            None if self.disk_space_blocker().is_some() => self.start(Start::Active),
            None => Err(format!("Active child exited unexpectedly ({how}).").into()),
        }
    }

    /// Another server has the home. A pending update stays pending only without its copy, so that
    /// no later trial puts that over what the other server wrote.
    fn idle_while_owned(&mut self) -> Result<(), Failed> {
        if let Some(pending) = self.pending()
            && self.backup(&pending).discard().is_err()
        {
            let reason = Some("state-dir-owned".to_owned());
            self.select(State {
                active_version: pending.from_version.clone(),
                update: Some(pending.ended(UpdateStatus::Failed, reason)),
                ..self.state.clone()
            })?;
            self.repoint_unit();
        }
        self.serving = None;
        say("Another T3 Code server owns this T3 home. This service starts again once it stops.");
        self.wait(self.waits.home, Timer::HomeOwned { free: false });
        Ok(())
    }

    /// Puts the database back, selects the version before and runs it.
    fn go_back(
        &mut self,
        pending: &Update,
        status: UpdateStatus,
        reason: &str,
    ) -> Result<(), Failed> {
        self.timer = None;
        if let Some(child) = self.child.take() {
            self.terminate(child);
        }
        if self.disk_space_blocker().is_some() {
            return self.start(Start::Return(pending.clone(), status, reason.to_owned()));
        }
        say(&format!(
            "The update to t3@{} did not work ({reason}). Going back to t3@{}.",
            pending.target_version, pending.from_version
        ));
        self.backup(pending).restore()?;
        self.select(State {
            active_version: pending.from_version.clone(),
            update: Some(pending.ended(status, Some(reason.to_owned()))),
            ..self.state.clone()
        })?;
        let _ = self.backup(pending).discard();
        let started = self.start(Start::Active);
        self.repoint_unit();
        started
    }

    /// Makes the unit start the launcher of the version that is selected. The state decides which
    /// server runs either way.
    fn repoint_unit(&self) {
        let Some(service) = self.service else {
            return;
        };
        let same = || {
            let selected = State::read(&self.base_dir).ok().flatten();
            selected.is_some_and(|selected| selected.is_same_selection(&self.state))
        };
        if let Err(error) = service.repoint(&self.state.active_version, same) {
            say(&format!(
                "Could not point the service at t3@{}: {error}",
                self.state.active_version
            ));
        }
    }
}

/// `boundServiceLog`: the service manager holds the log open, so it is copied and emptied.
fn bound_log(path: &Path) {
    if !std::fs::metadata(path).is_ok_and(|log| log.len() > LOG_MAX_BYTES) {
        return;
    }
    let mut kept = path.as_os_str().to_owned();
    kept.push(".1");
    let _ = std::fs::copy(path, &kept);
    let log = std::fs::OpenOptions::new().write(true).open(path);
    let _ = log.and_then(|log| log.set_len(0));
}

/// The environment of the server: what the service manager gave, and `service.env`.
fn environment(base_dir: &Path) -> std::io::Result<Vec<(String, String)>> {
    const MANAGED: [&str; 4] = ["PATH", "T3CODE_HOME", "T3_BOOT_SERVICE_UNIT", CONTEXT_ENV];
    let mut environment: std::collections::BTreeMap<String, String> = std::env::vars().collect();
    environment.insert(
        "T3CODE_HOME".into(),
        base_dir.to_string_lossy().into_owned(),
    );
    let own = match std::fs::read_to_string(base_dir.join(env_file::FILE)) {
        Ok(text) => env_file::parse(&text),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(error) => return Err(error),
    };
    let is_name = |name: &str| {
        !name.starts_with(|first: char| first.is_ascii_digit())
            && !name.is_empty()
            && (name.bytes()).all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    };
    environment.extend(own.into_iter().filter(|(name, _)| {
        is_name(name) && !MANAGED.contains(&name.to_ascii_uppercase().as_str())
    }));
    Ok(environment.into_iter().collect())
}

/// The state, or a new one for the version the unit or else the newest folder names.
fn read_state(base_dir: &Path, service: Option<&Service>) -> Result<State, Failed> {
    if let Some(state) = State::read(base_dir)? {
        return Ok(state);
    }
    let _lock = SelectionLock::acquire(&State::path(base_dir))?;
    if let Some(state) = State::read(base_dir)? {
        return Ok(state);
    }
    let of_unit = service.and_then(Service::unit_version);
    let folders = std::fs::read_dir(base_dir.join("runtime").join("versions"));
    let folders = folders.into_iter().flatten().flatten();
    let newest = folders
        .filter_map(|folder| folder.file_name().into_string().ok())
        .filter(|version| is_exact_version(version) && is_installed(base_dir, version))
        .max_by(|left, right| compare_versions(left, right));
    let version = of_unit
        .filter(|version| is_installed(base_dir, version))
        .or(newest)
        .ok_or("Service state is missing and no installed runtime was found.")?;
    let state = State::on(&version);
    state.write(base_dir)?;
    Ok(state)
}

fn stop_on_signals(stopper: Stopper) -> std::io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (mut terminate, mut interrupt) = {
        let _runtime = runtime.enter();
        (
            signal(SignalKind::terminate())?,
            signal(SignalKind::interrupt())?,
        )
    };
    std::thread::spawn(move || {
        runtime.block_on(async {
            loop {
                tokio::select! {
                    _ = terminate.recv() => {}
                    _ = interrupt.recv() => {}
                }
                stopper.stop();
            }
        });
    });
    Ok(())
}

pub fn run(base_dir: &Path, service: Option<&Service>) -> Result<(), Failed> {
    let environment = environment(base_dir)?;
    let state = read_state(base_dir, service)?;
    let launcher = Launcher::new(base_dir, state, service, environment, Waits::DEFAULT);
    stop_on_signals(launcher.stopper())?;
    if let Some(log) = service.and_then(Service::unit_log) {
        std::thread::spawn(move || {
            loop {
                bound_log(&log);
                std::thread::sleep(Waits::DEFAULT.log);
            }
        });
    }
    launcher.run()
}
