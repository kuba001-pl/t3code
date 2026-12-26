//! `t3 __app-release`: the updates of the desktop app, which runs its own `t3` for them and reads
//! one line of JSON per step. An app that can update itself runs from
//! `<home>/runtime/versions/<version>`, where the service has its versions too, and the
//! application menu starts it through the link `<home>/runtime/app`.
//!
//! Nothing that works is given up before the new version has shown that it works: `switch` waits
//! for the old app to end, starts the new one from its own folder, and moves the link only when
//! that one says it is ready. Otherwise it starts the old one again, and after a power loss the
//! link still leads to it.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::{Pid, getppid, setsid};
use serde::Serialize;

use super::app_command::{AppCommand, CommandState};
use super::launcher::Machine;
use super::service::manager::{compare_versions, is_exact_version};
use super::service::state::{replace_durably, sync_dir};
use super::update::{channel_of, refusal};
use super::{Failure, Outcome};
use crate::host::managed_policy;
use crate::host::release::{self, Progress, Source};

pub const COMMAND: &str = "__app-release";

const APP: &str = "app";
const PREVIOUS: &str = "app-previous";
/// `DESKTOP_UPDATE_INSTALL_RECORD_FILE`: how an app learns that its update did not apply.
const RECORD: &str = "desktop-update-install.json";
const READY_WITHIN: Duration = Duration::from_secs(90);
const QUIT_WITHIN: Duration = Duration::from_secs(12);
const POLL: Duration = Duration::from_millis(100);

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
enum Line<'a> {
    Supported,
    Found { version: &'a str },
    UpToDate,
    Progress { percent: f64 },
    Installed { version: &'a str },
    Command { state: CommandState },
    Failed { message: String },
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
    [APP, PREVIOUS].into_iter().filter_map(version).collect()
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
    let policy = managed_policy::load(&managed_policy::path())?;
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

async fn check(runtime: &Path, channel: &str) -> Result<(), String> {
    let newest = source(runtime, channel)?.newest(channel).await;
    let newest = newest.map_err(|error| error.to_string())?.version;
    let is_newer = compare_versions(&newest, crate::server_version()).is_gt();
    // Another track is reached only by choosing it: version order cannot tell whether that build
    // knows the database.
    let is_offered = is_newer && is_exact_version(&newest) && channel_of(&newest) == channel;
    say(&match is_offered {
        true => Line::Found { version: &newest },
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
    let installed = source
        .install(&manifest, runtime, database, &progress)
        .await;
    installed.map_err(|error| error.to_string())?;
    say(&Line::Installed { version });
    Ok(())
}

fn app(runtime: &Path, version: &str) -> Command {
    let mut command = Command::new(runtime.join("versions").join(version).join("t3-desktop"));
    command.stdin(Stdio::null()).stdout(Stdio::null());
    command
}

fn is_ready(new: &mut Child, answer: &Path) -> bool {
    let deadline = Instant::now() + READY_WITHIN;
    while Instant::now() < deadline {
        if answer.exists() {
            return true;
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
    let started_at = crate::time::now_ms();
    let record =
        serde_json::json!({ "fromVersion": from, "targetVersion": to, "startedAt": started_at });
    replace_durably(&runtime.join(RECORD), record.to_string().as_bytes())?;
    let answer = runtime.join(format!(".app-ready-{}", std::process::id()));
    let mut new = app(runtime, to).arg("--updated").arg(&answer).spawn();
    let works = new.as_mut().is_ok_and(|new| is_ready(new, &answer));
    let _ = std::fs::remove_file(answer);
    if works {
        point(runtime, PREVIOUS, from)?;
        point(runtime, APP, to)?;
        return std::fs::remove_file(runtime.join(RECORD));
    }
    if let Ok(new) = &mut new {
        stop(new);
    }
    app(runtime, from).spawn().map(drop)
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
        ["support", home, channel] => {
            source(&runtime(home), channel).map(|_| say(&Line::Supported))
        }
        ["check", home, channel] => check(&runtime(home), channel).await,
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
