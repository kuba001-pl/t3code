//! `t3 __app-release`: the updates of the desktop app, which runs its own `t3` for them and reads
//! one line of JSON per step. An app that can update itself runs from
//! `<home>/runtime/versions/<version>`, where the service has its versions too, and the
//! application menu starts it through the link `<home>/runtime/app`.
//!
//! Nothing that works is given up before the new version has shown that it works: `switch` waits
//! for the old app to end, starts the new one from its own folder, and moves the link only when
//! that one says it is ready. Otherwise it starts the old one again, and after a power loss the
//! link still leads to it. A version that changes the database gets it only after a copy was made,
//! which the old version gets back ([`put_back_database`]).

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::{Pid, getppid, setsid};
use serde::Serialize;

use super::app_command::{AppCommand, CommandState};
use super::launcher::Machine;
use super::service::backup::Backup;
use super::service::manager::{compare_versions, is_exact_version};
use super::service::state::{replace_durably, sync_dir};
use super::update::{channel_of, refusal};
use super::{Failure, Outcome};
use crate::host::managed_policy;
use crate::host::release::{self, Note, Progress, Source};
use crate::ownership::Ownership;

pub const COMMAND: &str = "__app-release";

const APP: &str = "app";
const PREVIOUS: &str = "app-previous";
/// The version that was unpacked and waits for the app to restart, which can take days.
const NEXT: &str = "app-next";
/// `DESKTOP_UPDATE_INSTALL_RECORD_FILE`: how an app learns that its update did not apply.
const RECORD: &str = "desktop-update-install.json";
const READY_WITHIN: Duration = Duration::from_secs(90);
/// One step of an upgrade of the database, which can build an index over all of it.
const UPGRADE_STEP_WITHIN: Duration = Duration::from_secs(30 * 60);
/// Ends the name of the file in which the new app says how far that is.
const UPGRADING: &str = "upgrading";
/// The name of the copy of the database.
const BACKUP: &str = "app-update";
const QUIT_WITHIN: Duration = Duration::from_secs(12);
const POLL: Duration = Duration::from_millis(100);

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Line<'a> {
    #[serde(rename_all = "camelCase")]
    Supported {
        /// Why this machine gets no nightly releases.
        nightly_blocked: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Found {
        version: &'a str,
        release_date: Option<String>,
        notes: Vec<Note>,
    },
    UpToDate,
    Progress {
        percent: f64,
    },
    Installed {
        version: &'a str,
    },
    Command {
        state: CommandState,
    },
    Failed {
        message: String,
    },
}

fn say(line: &Line) {
    let mut out = std::io::stdout().lock();
    let text = serde_json::to_string(line).unwrap_or_default();
    let _ = writeln!(out, "{text}").and_then(|()| out.flush());
}

/// The versions the application menu starts and could go back to.
pub fn kept(runtime: &Path) -> Vec<String> {
    let version = |link: &str| {
        let target = std::fs::read_link(runtime.join(link)).ok()?;
        Some(target.file_name()?.to_string_lossy().into_owned())
    };
    [APP, PREVIOUS, NEXT]
        .into_iter()
        .filter_map(version)
        .collect()
}

/// Points a link at a version, at once and for good.
fn point(runtime: &Path, link: &str, version: &str) -> std::io::Result<()> {
    let next = runtime.join(format!(".{link}-{}", std::process::id()));
    let _ = std::fs::remove_file(&next);
    std::os::unix::fs::symlink(Path::new("versions").join(version), &next)?;
    std::fs::rename(&next, runtime.join(link))?;
    sync_dir(runtime)
}

/// Whether this program is the app the menu starts, or was before an update.
fn is_installed(runtime: &Path) -> bool {
    let own = std::env::current_exe().ok();
    let versions = super::launcher::real(&runtime.join("versions"));
    own.is_some_and(|own| versions.is_some_and(|dir| own.starts_with(dir)))
        && runtime.join(APP).exists()
}

/// Where updates come from, unless this machine or this copy of the app has none.
fn source(runtime: &Path, channel: &str) -> Result<Source, String> {
    let policy = managed_policy::load(&managed_policy::path()).map_err(|_| {
        let path = managed_policy::path();
        format!("Updates are off because T3 Code cannot use the managed policy at {path}. Contact your administrator.")
    })?;
    let refused = policy
        .as_ref()
        .and_then(|policy| refusal(&policy.document, channel));
    if let Some(reason) = refused {
        return Err(reason);
    }
    let source = Source::configured(policy.as_ref()).map_err(|error| match error {
        release::ReleaseError::NoAddress => {
            "Automatic updates are not available because no update feed is configured.".to_owned()
        }
        error => error.to_string(),
    })?;
    if std::env::var("T3CODE_DISABLE_AUTO_UPDATE")
        .is_ok_and(|value| value == "1" || value == "true")
    {
        return Err(
            "Automatic updates are disabled by the T3CODE_DISABLE_AUTO_UPDATE setting.".into(),
        );
    }
    if !is_installed(runtime) {
        return Err("Automatic updates need T3 Code to be installed. Run install.sh from the folder of this release once.".into());
    }
    Ok(source)
}

/// Whether the app of this version can update itself.
pub fn can_update(runtime: &Path) -> bool {
    source(runtime, "stable").is_ok()
}

/// Without nightly releases a nightly build stays as it is until its user picks Stable.
fn support(runtime: &Path) -> Result<(), String> {
    source(runtime, "stable")?;
    let policy = managed_policy::load(&managed_policy::path()).ok().flatten();
    let blocked = policy
        .filter(|policy| refusal(&policy.document, "nightly").is_some())
        .map(|policy| {
            let organization = policy.document["organization"].as_str().unwrap_or_default();
            format!("{organization} manages T3 Code updates. Switch to the stable channel to keep getting updates.")
        });
    say(&Line::Supported {
        nightly_blocked: blocked,
    });
    Ok(())
}

/// The track a build is on. A preview build has none of its own and counts as stable.
fn track_of(version: &str) -> &'static str {
    match channel_of(version) {
        "nightly" => "nightly",
        _ => "stable",
    }
}

/// `floor`: the release whose database check a change of the track passed. Version order cannot
/// tell whether a build of another track knows the database, so without one none is offered.
/// `older`: that change may lead to a release older than this one.
async fn check(runtime: &Path, channel: &str, floor: &str, older: bool) -> Result<(), String> {
    let newest = source(runtime, channel)?.newest(channel).await;
    let newest = newest.map_err(|error| error.to_string())?;
    let own = crate::server_version();
    let version = newest.version.as_str();
    let order = compare_versions(version, own);
    let is_offered = channel_of(version) == channel
        && (order.is_gt() || older && order.is_lt())
        && match is_exact_version(floor) {
            true => compare_versions(version, floor).is_ge(),
            false => track_of(own) == channel,
        };
    let says = |note: &Note| match channel {
        // One release of these is small, so the card shows what came since this build.
        "nightly" => compare_versions(&note.version, own).is_gt(),
        _ => note.version == version,
    };
    say(&match is_offered {
        true => Line::Found {
            version,
            release_date: newest.release_date.clone(),
            notes: newest
                .notes
                .iter()
                .filter(|note| says(note))
                .cloned()
                .collect(),
        },
        false => Line::UpToDate,
    });
    Ok(())
}

async fn install(runtime: &Path, version: &str, database: &Path) -> Result<(), String> {
    let source = source(runtime, channel_of(version))?;
    let manifest = source
        .exact(version)
        .await
        .map_err(|error| error.to_string())?;
    let shown = std::sync::Mutex::new(-1.0);
    let progress = |progress: Progress| {
        if let Progress::Download { received, total } = progress {
            let percent = (received as f64 * 100.0 / total.max(1) as f64).floor();
            let mut shown = shown.lock().unwrap_or_else(PoisonError::into_inner);
            if percent > *shown {
                *shown = percent;
                say(&Line::Progress { percent });
            }
        }
    };
    let database = database.exists().then_some(database);
    let changes = |known: i64| known > crate::persistence::MIGRATION_HEAD;
    if let Some(database) = database.filter(|_| manifest.database_migration.is_none_or(changes))
        && let Ok(Some(reason)) = backup(runtime, database).blocker()
    {
        return Err(reason);
    }
    let installed = source
        .install(&manifest, runtime, database, &progress)
        .await;
    installed.map_err(|error| error.to_string())?;
    point(runtime, NEXT, version)
        .map_err(|error| format!("t3@{version} could not be kept for the restart: {error}"))?;
    say(&Line::Installed { version });
    Ok(())
}

fn app(runtime: &Path, version: &str) -> Command {
    let mut command = Command::new(runtime.join("versions").join(version).join("t3-desktop"));
    command.stdin(Stdio::null()).stdout(Stdio::null());
    command
}

fn is_ready(new: &mut Child, answer: &Path) -> bool {
    let mut deadline = Instant::now() + READY_WITHIN;
    let mut step = None;
    while Instant::now() < deadline {
        if answer.exists() {
            return true;
        }
        let now = std::fs::read(answer.with_extension(UPGRADING)).ok();
        if now != step {
            step = now;
            deadline = Instant::now() + UPGRADE_STEP_WITHIN;
        }
        if !matches!(new.try_wait(), Ok(None)) {
            return false;
        }
        std::thread::sleep(POLL);
    }
    false
}

/// Asked first, so that it stops its server.
fn stop(app: &mut Child) {
    let pid = i32::try_from(app.id()).unwrap_or_default();
    let deadline = Instant::now() + QUIT_WITHIN;
    if matches!(app.try_wait(), Ok(None)) {
        let _ = kill(Pid::from_raw(pid), Signal::SIGTERM);
    }
    while matches!(app.try_wait(), Ok(None)) && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    let _ = app.kill();
    let _ = app.wait();
}

/// `old_app` is told and not looked up: an app that is already gone is no longer the parent.
fn switch(runtime: &Path, from: &str, to: &str, old_app: Pid) -> std::io::Result<()> {
    let _ = setsid();
    // The app holds the other end until it is gone.
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
    while getppid() == old_app {
        std::thread::sleep(POLL);
    }
    let mut record = serde_json::json!({
        "fromVersion": from,
        "targetVersion": to,
        "startedAt": crate::time::now_ms(),
    });
    // Whatever goes wrong from here on, as on a full disk, the user gets an app back.
    match try_version(runtime, from, to, &record) {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(error) => eprintln!("could not switch to {to}: {error}"),
    }
    // The old one says so at once instead of waiting for an outcome.
    record["wentBack"] = true.into();
    if let Err(error) = replace_durably(&runtime.join(RECORD), record.to_string().as_bytes()) {
        eprintln!("could not note that {to} did not start: {error}");
    }
    app(runtime, from).spawn().map(drop)
}

/// Starts a version and makes it the app of the menu if it works. Otherwise it is stopped again and
/// the database is as it was.
fn try_version(
    runtime: &Path,
    from: &str,
    to: &str,
    record: &serde_json::Value,
) -> std::io::Result<bool> {
    // After a power loss it says that the copy of the database is to be put back.
    replace_durably(&runtime.join(RECORD), record.to_string().as_bytes())?;
    let state = runtime.with_file_name("userdata");
    let database = state.join("statev2.sqlite");
    let backup = backup(runtime, &database);
    if changes_database(runtime, to) && database.exists() {
        copy_database(&backup, &state)?;
    }
    let answer = runtime.join(format!(".app-ready-{}", std::process::id()));
    let mut new = app(runtime, to).arg("--updated").arg(&answer).spawn()?;
    let works = is_ready(&mut new, &answer);
    let _ = std::fs::remove_file(answer.with_extension(UPGRADING));
    let _ = std::fs::remove_file(answer);
    // The version the menu starts is the one whose database it is.
    let works = works && point(runtime, APP, to).is_ok();
    if works {
        let _ = point(runtime, PREVIOUS, from);
        let _ = std::fs::remove_file(runtime.join(RECORD));
        let _ = std::fs::remove_file(runtime.join(NEXT));
        let _ = backup.discard();
        return Ok(true);
    }
    stop(&mut new);
    // Without the lock another app has the home already, and put it back when it started.
    if let Some(_owner) = own(&state) {
        put_back_database(runtime, from)?;
    }
    Ok(false)
}

fn backup<'a>(runtime: &Path, database: &'a Path) -> Backup<'a> {
    Backup::new(runtime.parent().unwrap_or(runtime), BACKUP, database)
}

/// Whether the version knows a newer database than this one, which it then makes of the user's.
fn changes_database(runtime: &Path, version: &str) -> bool {
    let known = release::known_migration(&runtime.join("versions").join(version));
    // A version that does not say is copied for too.
    known.is_none_or(|known| known > crate::persistence::MIGRATION_HEAD)
}

/// The home, once the old app's server let go of it.
fn own(state: &Path) -> Option<Ownership> {
    let deadline = Instant::now() + QUIT_WITHIN;
    loop {
        match Ownership::acquire(state) {
            Ok(owner) => return Some(owner),
            Err(_) if Instant::now() < deadline => std::thread::sleep(POLL),
            Err(_) => return None,
        }
    }
}

fn copy_database(backup: &Backup<'_>, state: &Path) -> std::io::Result<()> {
    let _owner = own(state).ok_or_else(|| std::io::Error::other("the home is in use"))?;
    backup.discard()?;
    if let Some(reason) = backup.blocker()? {
        return Err(std::io::Error::other(reason));
    }
    backup.make(&AtomicBool::new(false))
}

/// Gives the database back that a version left behind which did not come up, or whose trial a
/// power loss ended. For the owner of the home, before it opens the database. `version` is the one
/// that opens it: the version on trial does not take its own database back.
pub(crate) fn put_back_database(runtime: &Path, version: &str) -> std::io::Result<()> {
    let state = runtime.with_file_name("userdata");
    let database = state.join("statev2.sqlite");
    let backup = backup(runtime, &database);
    if !backup.exists() {
        return Ok(());
    }
    let record = std::fs::read(runtime.join(RECORD)).unwrap_or_default();
    let record: serde_json::Value = serde_json::from_slice(&record).unwrap_or_default();
    if record["targetVersion"] == version {
        // The menu starts it already: only the end of the update was cut short.
        if kept(runtime).first().is_some_and(|app| app == version) {
            let _ = std::fs::remove_file(runtime.join(RECORD));
            backup.discard()?;
        }
        return Ok(());
    }
    // Without a record the update was done, and only the copy is left.
    if !record.is_null() || backup.is_restoring() {
        backup.restore()?;
    }
    backup.discard()
}

/// Copies the release this program is part of to the home and makes it the app of the menu.
fn adopt(runtime: &Path) -> Result<(), String> {
    let copied = release::install_own(runtime)
        .ok_or("This t3 is not in the folder of a release, so there is nothing to install.")?;
    copied.map_err(|error| error.to_string())?;
    let version = crate::server_version();
    let before = kept(runtime)
        .into_iter()
        .next()
        .filter(|before| before != version);
    before
        .map_or(Ok(()), |before| point(runtime, PREVIOUS, &before))
        .and_then(|()| point(runtime, APP, version))
        .map_err(|error| format!("Could not install T3 Code: {error}."))
}

/// The `t3` command in the user's terminals: what to do about it, then how it is.
fn command(home: &Path, step: &str) -> Result<(), String> {
    let runtime = home.join("runtime");
    if !is_installed(&runtime) {
        return Err("The t3 command needs an installed app.".into());
    }
    let command = AppCommand {
        machine: &Machine::this(),
        runtime: &runtime,
        state: &home.join("userdata"),
    };
    match step {
        "install" => command.install()?,
        "uninstall" => command.uninstall()?,
        "add-to-path" => command.add_to_path()?,
        "first-launch" => command.first_launch(true)?,
        "launch" => command.first_launch(false)?,
        _ => {}
    }
    let state = command.state();
    say(&Line::Command { state });
    Ok(())
}

/// `t3 __app-release <step> <home> ...`.
pub async fn run(args: &[String]) -> Outcome {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let runtime = |home: &str| PathBuf::from(home).join("runtime");
    if !matches!(words.first(), Some(&("switch" | "adopt"))) {
        // The app holds the other end: what it no longer waits for ends with it.
        std::thread::spawn(|| {
            let _ = std::io::stdin().read_to_end(&mut Vec::new());
            std::process::exit(1);
        });
    }
    let result = match words[..] {
        ["support", home] => support(&runtime(home)),
        ["check", home, channel, floor, order] => {
            check(&runtime(home), channel, floor, order == "older").await
        }
        ["install", home, version, database] => {
            install(&runtime(home), version, Path::new(database)).await
        }
        ["switch", home, from, to, app] => match app.parse() {
            Ok(app) => switch(&runtime(home), from, to, Pid::from_raw(app))
                .map_err(|error| error.to_string()),
            Err(_) => Err("The app gave no process id.".to_owned()),
        },
        ["command", home, step] => command(Path::new(home), step),
        ["adopt", home] => adopt(&runtime(home)),
        _ => return Err(Failure::User(format!("Unknown step of {COMMAND}."))),
    };
    result.map_err(|message| {
        say(&Line::Failed {
            message: message.clone(),
        });
        Failure::Line { message, code: 1 }
    })
}
