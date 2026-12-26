//! `t3 update` (`cli/update.ts`): unpacks a release beside this one, points the `t3` launchers at
//! it and has the background service take it on.

use std::io::IsTerminal as _;

use serde_json::Value;

use super::home;
use super::invocation::shell_word;
use super::launcher::{self, Machine};
use super::parser::Args;
use super::prompt::confirm;
use super::prune::prune;
use super::service::launcher::{is_installed, version_dir};
use super::service::manager::{self, Host, InstallOptions, Installed, Problem, Service};
use super::service::manager::{compare_versions, is_exact_version};
use super::service::service_of;
use super::update_progress::UpdateProgress;
use super::{Failure, Outcome};
use crate::host::managed_policy;
use crate::host::release::{ReleaseError, Source};

pub fn channel_of(version: &str) -> &'static str {
    static NAMED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^[^-+]+-(nightly|preview)\.\d{8}\.\d+$").expect("channel pattern")
    });
    match NAMED.captures(version).map(|found| found[1] == *"nightly") {
        Some(true) => "nightly",
        Some(false) => "preview",
        None => "stable",
    }
}

/// `managedUpdateRefusal`.
pub fn refusal(document: &Value, channel: &str) -> Option<String> {
    let updates = document["limits"].get("updates")?;
    let organization = document["organization"].as_str().unwrap_or_default();
    let managed = format!("{organization} manages T3 Code updates.");
    if updates["mode"] == "off" {
        return Some(managed);
    }
    (updates["allowNightly"] == false && channel != "stable")
        .then(|| format!("{managed} Only stable releases can be installed."))
}

fn failed(reason: impl std::fmt::Display) -> Failure {
    Failure::error("CliUpdateError", reason)
}

/// A server somebody started by hand, which goes on with the version it has.
fn foreground_server(config: &crate::config::ServerConfig, has_service: bool) -> Option<Value> {
    let state = super::running_server::live_runtime_state(&config.state_dir)?;
    let of_service = has_service
        && std::fs::read_to_string(format!("/proc/{}/cgroup", state["pid"]))
            .is_ok_and(|group| group.contains("/t3code.service"));
    (state["serviceManaged"] != true && !of_service).then_some(state)
}

/// `repointLauncher`: only launchers that already run a version of this home.
fn repoint_launchers(
    machine: &Machine,
    base_dir: &std::path::Path,
    program: &std::path::Path,
) -> Result<bool, Failure> {
    let runtime = base_dir.join("runtime");
    let launchers = launcher::all_started_from(machine, &runtime.join("versions"));
    for path in &launchers {
        // Before it moves, so that no prune meets a launcher it does not know.
        launcher::record(&runtime, path).map_err(|_| {
            failed(format!(
                "Could not record the t3 launcher at {}.",
                path.display()
            ))
        })?;
        launcher::write_script(path, program, false).map_err(|_| {
            failed(format!(
                "Could not repoint the t3 launcher at {}.",
                path.display()
            ))
        })?;
    }
    Ok(!launchers.is_empty())
}

pub async fn run(args: &Args) -> Outcome {
    let config = home::config(args)?;
    let policy = managed_policy::load(&managed_policy::path())
        .map_err(|message| Failure::error("ManagedPolicyFileError", message))?;
    let current = crate::server_version();
    let requested = args.argument("version");
    let channel = match requested {
        Some(version) => channel_of(version),
        None => args.text("channel").unwrap_or(channel_of(current)),
    };
    let refused = policy.as_ref();
    if let Some(reason) = refused.and_then(|policy| refusal(&policy.document, channel)) {
        return Err(failed(reason));
    }
    if let Some(version) = requested.filter(|version| !is_exact_version(version)) {
        return Err(failed(format!("'{version}' is not an exact t3 version.")));
    }
    let source = Source::configured(policy.as_ref()).map_err(failed);
    let progress = UpdateProgress::new();
    progress.status("Checking for updates...");
    let (target, newest) = match requested {
        Some(version) => {
            progress.finish();
            (version.to_owned(), None)
        }
        None => {
            let newest = source.as_ref().map_err(|error| failed(error.shown()));
            let newest = match newest {
                Ok(source) => source.newest(channel).await.map_err(|error| match error {
                    ReleaseError::NotFound(_) => {
                        failed(format!("No published {channel} release was found."))
                    }
                    error => failed(error),
                }),
                Err(error) => Err(error),
            };
            progress.finish();
            let newest = newest?;
            (newest.version.clone(), Some(newest))
        }
    };
    let channel = channel_of(&target);
    let is_terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    if channel == "preview" && channel_of(current) != "preview" {
        let own = channel_of(current);
        println!(
            "t3@{target} is a preview build.
  Preview builds are cut by maintainers from unreleased branches to exercise the release
  pipeline. They can be broken, receive no fixes, and are never offered as updates; you
  will have to switch back to {own} yourself with `t3 update --channel {own} --allow-downgrade`."
        );
        if !is_terminal {
            return Err(failed(
                "Refusing to install a preview build without confirmation. Run this from a terminal to confirm, or pass --channel preview from an interactive shell.",
            ));
        }
        if confirm("Install the preview build anyway?", false) != Some(true) {
            println!("Left as is.");
            return Ok(());
        }
    }

    let host = Host::this();
    let service = service_of(&config, &host);
    let status = service.status();
    let serves_this_home = status.installed_base_dir.is_some() && status.other_base_dir.is_none();
    let has_service = status.supported && status.installed && serves_this_home;
    let foreground = foreground_server(&config, has_service);
    let service_version = status.installed_version.clone().filter(|_| has_service);
    let is_current = target == current;
    let restart_pending = status.problems.contains(&Problem::RestartPending);
    let service_is_current = !has_service
        || (service_version.as_deref() == Some(&target)
            && if is_current {
                status.current
            } else {
                status.problems.is_empty()
            });
    if is_current && service_is_current {
        let and_service = match service_version {
            Some(_) => "and its background service are",
            None => "is",
        };
        println!("t3 {and_service} already on {target} ({channel}).");
        return Ok(());
    }
    let allow_downgrade = args.flag("allow-downgrade");
    let newest_installed = service_version
        .as_deref()
        .filter(|service| compare_versions(service, current).is_gt())
        .unwrap_or(current);
    if !allow_downgrade && compare_versions(&target, newest_installed).is_lt() {
        return Err(failed(format!(
            "t3@{target} is older than the installed {newest_installed}. Pass --allow-downgrade to install it anyway."
        )));
    }

    let on_disk = is_installed(&config.base_dir, &target);
    if is_current {
        progress.heading(
            &if restart_pending {
                format!("The background service is still running the version before {target} ({channel}).")
            } else {
                let from = service_version.as_deref().unwrap_or("(unknown version)");
                format!("Updating the background service {from} -> {target} ({channel}).")
            },
            "",
        );
    } else {
        let label = match channel {
            "stable" => String::new(),
            channel => format!(" ({channel})"),
        };
        progress.heading(
            if on_disk {
                "Switching T3 Code"
            } else {
                "Updating T3 Code"
            },
            &format!("{current} → {target}{label}"),
        );
    }
    let mut restart = false;
    if has_service && !service_is_current {
        println!(
            "  A background service is installed for this T3 home. Restarting it interrupts anything running in it: agent turns, terminals, remote clients."
        );
        if args.flag("yes") {
            restart = true;
        } else if is_terminal {
            let question = "Restart the background service once the download is verified?";
            restart = confirm(question, true) == Some(true);
        } else {
            println!(
                "  Not a terminal, so the service keeps running its current version. Rerun with --yes to restart it now, or run `t3 service restart` later."
            );
        }
    }

    let database = config.db_path();
    let runtime = config.base_dir.join("runtime");
    let unpacked = async {
        // One that is there needs no address to come from.
        if on_disk {
            let folder = version_dir(&config.base_dir, &target);
            progress.report(crate::host::release::Progress::Cached);
            crate::host::release::preflight(&folder, &target, Some(&database)).await?;
            return Ok(());
        }
        let source = source.map_err(|error| ReleaseError::Blocked(error.shown()))?;
        let manifest = match newest {
            Some(newest) => newest,
            None => source.exact(&target).await?,
        };
        let report = |step| progress.report(step);
        source
            .install(&manifest, &runtime, Some(&database), &report)
            .await
            .map(drop)
    }
    .await;
    progress.finish();
    unpacked.map_err(|error| match error {
        ReleaseError::NotFound(_) => {
            failed(format!("No release archive was found for t3@{target}."))
        }
        error => failed(error),
    })?;

    let machine = Machine::this();
    let program = version_dir(&config.base_dir, &target).join("t3");
    let repointed = repoint_launchers(&machine, &config.base_dir, &program)?;

    let mut installed = None;
    if has_service && !service_is_current {
        println!(
            "{}",
            if restart {
                "Restarting the background service..."
            } else {
                "Updating the background service..."
            }
        );
        let of_target = Service::new(
            &host,
            &manager::System,
            &config.base_dir,
            &config.logs_dir(),
            target.clone(),
        );
        let options = InstallOptions {
            allow_downgrade,
            start: restart,
        };
        let result = of_target
            .ready_to_install()
            .and_then(|service| service.install(options));
        installed = Some(result.map_err(|error| {
            let what = if restart { "updated" } else { "pointed at it" };
            failed(format!(
                "t3@{target} is installed but the background service could not be {what}: {}",
                error.shown()
            ))
        })?);
    }
    // An install that was handed over rewrites the unit later.
    if installed != Some(Installed::HandedOff) {
        let unit = service.unit_program();
        prune(
            &machine,
            &config.base_dir,
            &[current, &target],
            unit.as_deref(),
        );
    }

    progress.success(&format!("Installed T3 Code {target}"));
    if repointed {
        println!("  Run t3 to get started.\n");
    } else {
        println!("  Run {}\n", shell_word(&program.to_string_lossy()));
    }
    match installed {
        Some(Installed::HandedOff) => println!(
            "  Background service switching to {target} outside this session, since this session runs inside it and disconnects when it restarts. Result: {}",
            status.log_path
        ),
        Some(Installed::Done) if restart => {
            println!("  Background service restarted on {target}");
        }
        _ if has_service && service_is_current => {
            println!("  Background service already on {target}");
        }
        _ if has_service => {
            // Pending means that the service already names its version but runs one before it.
            let running = match service_version {
                None => "an unknown version".into(),
                Some(version) if restart_pending => format!("the version before {version}"),
                Some(version) => version,
            };
            println!(
                "  Background service still running {running}. Run `t3 service restart` when you are ready to switch it to {target}."
            );
        }
        _ if status.installed => match &status.installed_base_dir {
            None => println!(
                "  A background service definition was found, but its T3 home could not be determined, so it was left unchanged. Check {}.",
                status.unit_path
            ),
            Some(home) => {
                println!("  The background service serves {home} and was left unchanged.");
            }
        },
        _ => {}
    }
    if let Some(server) = foreground {
        println!(
            "  A server started by hand is still running at {} (pid {}). Stop it and start it again to pick up {target}.",
            server["origin"].as_str().unwrap_or_default(),
            server["pid"]
        );
    }
    Ok(())
}
