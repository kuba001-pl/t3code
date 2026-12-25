//! `t3 service` (`cli/service.ts`).

pub mod backup;
pub mod env_file;
pub mod launcher;
pub mod manager;
pub mod protection;
pub mod state;

use std::path::{Path, PathBuf};

use manager::{Host, InstallOptions, Installed, Platform, Restarted, Service, Status};
use protection::{DropIn, State, System};

use crate::config::{ServeFlags, ServerConfig};
use crate::host::{managed_policy, release};

use super::invocation::host_cli_hint;
use super::parser::Args;
use super::{Failure, Outcome, prompt};

const MEMORY_CONTROLLER_DISABLED: &str = "the kernel's memory cgroup controller is disabled. Add `cgroup_enable=memory` to the kernel command line and reboot.";
const UNSUPPORTED: &str = "Service protection needs Linux with systemd.";

/// `formatBootServiceBaseDirOption`.
pub fn base_dir_option(base_dir: &str) -> String {
    format!("--base-dir '{}'", base_dir.replace('\'', "'\"'\"'"))
}

pub fn service_of<'a>(config: &ServerConfig, host: &'a Host) -> Service<'a> {
    let version = crate::server_version().to_owned();
    Service::new(
        host,
        &manager::System,
        &config.base_dir,
        &config.logs_dir(),
        version,
    )
}

/// Runs `command` with this home's service.
pub fn with_service<T>(
    base_dir: Option<String>,
    host: &Host,
    command: impl FnOnce(&Service, &ServerConfig) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let config = ServerConfig::resolve(ServeFlags {
        base_dir,
        ..Default::default()
    })?;
    config
        .prepare_directories()
        .map_err(|error| Failure::error("PlatformError", error))?;
    command(&service_of(&config, host), &config)
}

fn system(privileged: &dyn Fn(&str) -> Option<i32>) -> System<'_> {
    System {
        runner: &manager::System,
        unit_dir: PathBuf::from("/etc/systemd/system"),
        cgroups: PathBuf::from("/sys/fs/cgroup"),
        proc: PathBuf::from("/proc"),
        privileged,
    }
}

fn protection_lines(state: &State) -> Vec<String> {
    let memory = match &state.unprotected {
        _ if !state.memory_controller => {
            format!("  Memory protection: unavailable, {MEMORY_CONTROLLER_DISABLED}")
        }
        None if state.set_by_protect => "  Memory protection: on (t3 service protect)".into(),
        None => "  Memory protection: on".into(),
        Some(group) => {
            format!("  Memory protection: off, {group} grants none. Run `t3 service protect`.")
        }
    };
    let score = state.oom_score.as_ref();
    let score = score.map(|score| format!("  OOM score: {score}"));
    std::iter::once(memory).chain(score).collect()
}

fn format_status(status: &Status, base_dir: Option<&str>, state: Option<&State>) -> String {
    let version = crate::server_version();
    let hint = |subcommand: &str, args: &[&str]| host_cli_hint(subcommand, base_dir, args);
    let install = hint("service install", &[]);
    let mut lines = vec!["T3 Code service".to_owned()];
    if !status.supported {
        lines.push("  Status: unavailable on this machine".into());
        lines.push(
            "  Supported on: Linux with systemd, macOS with launchd, Windows with Task Scheduler"
                .into(),
        );
        return lines.join("\n");
    }
    if !status.installed {
        lines.push("  Status: not installed".into());
        lines.push(format!("  Next: Run `{install}`."));
        return lines.join("\n");
    }
    if let Some(other) = &status.other_base_dir {
        lines.push("  Status: installed for another T3 home".into());
        lines.push(format!("  Base dir: {other}"));
        lines.push(format!(
            "  Next: Pass `{}` to manage it.",
            base_dir_option(other)
        ));
        return lines.join("\n");
    }
    let installed = status.installed_version.as_deref().unwrap_or(version);
    let newer = !status.current && manager::compare_versions(installed, version).is_gt();
    lines.push(if newer {
        format!("  Status: installed · t3@{installed} (newer than this t3@{version} CLI)")
    } else if status.current {
        format!("  Status: installed · t3@{installed}")
    } else {
        "  Status: needs an update or repair".into()
    });
    lines.push(format!("  Unit: {}", status.unit_path));
    lines.push(format!("  Logs: {}", status.log_path));
    lines.extend(state.map(protection_lines).unwrap_or_default());
    let restart = hint("service restart", &[]);
    lines.extend(status.problems.iter().map(|problem| {
        let advice = problem.advice(&install, &restart);
        format!("  [{}] {advice}", problem.name())
    }));
    if newer {
        let update = hint("update", &[installed]);
        lines.push(format!("  Next: Run `{update}` to match it, or pass `--allow-downgrade` to `{install}` explicitly."));
    } else if !status.current {
        lines.push(format!("  Next: Run `{install}` to repair it."));
    }
    lines.join("\n")
}

fn status(args: &Args, host: &Host) -> Outcome {
    let base_dir = args.owned("base-dir");
    with_service(base_dir.clone(), host, |service, _| {
        let status = service.status();
        let state = (status.installed && host.platform == Platform::Linux)
            .then(|| system(&protection::sudo).state(&parent(&status.unit_path)))
            .flatten();
        println!(
            "{}",
            format_status(&status, base_dir.as_deref(), state.as_ref())
        );
        Ok(())
    })
}

fn parent(path: &str) -> String {
    let parent = Path::new(path).parent().unwrap_or(Path::new(""));
    parent.to_string_lossy().into_owned()
}

fn restart(args: &Args, host: &Host) -> Outcome {
    with_service(args.owned("base-dir"), host, |service, _| {
        let status = service.status();
        let version = status.installed_version.as_ref();
        let on_version = version
            .map(|version| format!(" on t3@{version}"))
            .unwrap_or_default();
        println!(
            "{}",
            match service.restart()? {
                Restarted::Done => format!("Restarted the T3 Code service{on_version}."),
                Restarted::Queued => format!(
                    "Queued a restart of the T3 Code service{on_version}. This session runs inside the service and disconnects when it goes down.\nLogs: {}",
                    status.log_path
                ),
                Restarted::Skipped => match &status.other_base_dir {
                    Some(other) => format!(
                        "The T3 Code service serves {other}, so it was not restarted. Pass `{}` to restart it.",
                        base_dir_option(other)
                    ),
                    None if status.installed => format!(
                        "A T3 Code service definition was found, but its T3 home could not be determined, so it was not restarted. Check {}.",
                        status.unit_path
                    ),
                    None => "T3 Code service is not installed.".into(),
                },
            }
        );
        Ok(())
    })
}

fn uninstall(args: &Args, host: &Host) -> Outcome {
    with_service(args.owned("base-dir"), host, |service, _| {
        // An unreadable unit stays removable; only a unit known to serve another home is kept.
        if let Some(other) = service.status().other_base_dir {
            println!(
                "The T3 Code service serves {other}, so it was not removed. Pass `{}` to remove it.",
                base_dir_option(&other)
            );
            return Ok(());
        }
        println!(
            "{}",
            if service.uninstall()? {
                "Removed the T3 Code service."
            } else {
                "T3 Code service is not installed."
            }
        );
        Ok(())
    })
}

/// `BootServiceOtherBaseDirError`.
pub fn serves_other_home(other: &str, base_dir: &Path) -> Failure {
    let option = base_dir_option(other);
    Failure::User(format!(
        "The T3 Code service on this machine serves {other}, not {}. Pass {option} to manage it, or run `t3 service uninstall {option}` first to move it; both data directories are kept.",
        base_dir.display()
    ))
}

fn install(args: &Args, host: &Host, deprecated: bool) -> Outcome {
    let base_dir = args.owned("base-dir");
    with_service(base_dir.clone(), host, |service, config| {
        if deprecated {
            println!(
                "`t3 service update` is deprecated: run `t3 update` to move to a newer release, or `t3 service install` to repair the service. Repairing now."
            );
        }
        let version = crate::server_version();
        let options = InstallOptions {
            allow_downgrade: args.flag("allow-downgrade"),
            start: true,
        };
        let changed = super::wait(reconcile(service, config, options))?;
        let Some(change) = changed else {
            let state = if deprecated {
                "already using"
            } else {
                "already installed with"
            };
            println!(
                "T3 Code service is {state} t3@{version} ({}).",
                super::invocation::entry_path().display()
            );
            return Ok(());
        };
        println!("{}", change.shown(service));
        if !change.was_there && !deprecated {
            let up = host_cli_hint("up", base_dir.as_deref(), &[]);
            println!("Run `{up}` to choose how your other devices reach it.");
        }
        Ok(())
    })
}

fn refuse_downgrade(installed: &str, version: &str, allowed: bool) -> Outcome {
    if allowed || !manager::compare_versions(version, installed).is_lt() {
        return Ok(());
    }
    Err(Failure::error(
        "BootServiceDowngradeRefusedError",
        format!(
            "Refusing to replace t3@{installed} with older t3@{version}. Run the command again with --allow-downgrade to continue."
        ),
    ))
}

pub struct Change {
    pub was_there: bool,
    pub installed: Installed,
}

impl Change {
    /// `formatServiceChange`.
    pub fn shown(&self, service: &Service) -> String {
        let version = crate::server_version();
        let what = match (&self.installed, self.was_there) {
            (Installed::HandedOff, _) => {
                format!("Service update to t3@{version} queued. This session will disconnect.")
            }
            (Installed::Done, true) => format!("Service updated · t3@{version}"),
            (Installed::Done, false) => format!("Service installed · t3@{version}"),
        };
        format!("{what}\nLog: {}", service.status().log_path)
    }
}

/// `reconcileService`: nothing when this version is installed and current, otherwise an install.
pub async fn reconcile(
    service: &Service<'_>,
    config: &ServerConfig,
    options: InstallOptions,
) -> Result<Option<Change>, Failure> {
    let status = service.status();
    if let Some(other) = &status.other_base_dir {
        return Err(serves_other_home(other, &config.base_dir));
    }
    if status.installed && status.current {
        return Ok(None);
    }
    if status.supported && !status.installed {
        // A new service listens on this machine only, until `t3 up` opens the local network.
        let mut env = env_file::ServiceEnv::read(&config.base_dir)?;
        if env.get("T3CODE_LAN").is_none() && env.get("T3CODE_HOST").is_none() {
            env.set("T3CODE_LAN", Some("false"))?;
        }
    }
    let version = crate::server_version();
    if let Some(installed) = &status.installed_version {
        refuse_downgrade(installed, version, options.allow_downgrade)?;
    }
    let service = service.ready_to_install()?;
    ensure_runtime(config).await?;
    let installed = service.install(options)?;
    Ok(Some(Change {
        was_there: status.installed,
        installed,
    }))
}

/// Puts this version into the home: a copy of the release this program runs from, or else a
/// download.
async fn ensure_runtime(config: &ServerConfig) -> Outcome {
    let root = config.base_dir.join("runtime");
    let unpacked = match release::install_own(&root) {
        Some(copied) => copied.map(drop),
        None => async {
            let source = release::Source::configured(managed_policy::current())?;
            let manifest = source.exact(crate::server_version()).await?;
            source.install(&manifest, &root, None, &|_| {}).await
        }
        .await
        .map(drop),
    };
    unpacked.map_err(|error| Failure::User(error.to_string()))
}

/// Asks unless `yes`; leaving the question ends the command.
fn confirm(yes: bool, message: &str) -> Result<bool, Failure> {
    if yes {
        return Ok(true);
    }
    prompt::confirm(message, false).ok_or(Failure::Exit(130))
}

fn shown(drop_ins: &[DropIn]) -> String {
    let lines: Vec<String> = drop_ins.iter().map(DropIn::shown).collect();
    lines.join("\n")
}

fn protect(args: &Args, host: &Host) -> Outcome {
    if host.platform != Platform::Linux {
        println!("{UNSUPPORTED}");
        return Ok(());
    }
    // Before resolving the home, which creates T3 directories that root would then own.
    if host.uid == 0 {
        println!(
            "Run `t3 service protect` as the user that runs T3 Code, without sudo. It asks for sudo when it needs root."
        );
        return Ok(());
    }
    let system = system(&protection::sudo);
    let yes = args.flag("yes");
    let (remote, unit_path) = with_service(args.owned("base-dir"), host, |service, _| {
        Ok((system.remote_access_units(), service.status().unit_path))
    })?;
    let Some(remote) = remote.filter(|_| !unit_path.is_empty()) else {
        println!("{UNSUPPORTED}");
        return Ok(());
    };
    let user_units = parent(&unit_path);

    if args.flag("undo") {
        let full = protection::full_plan(&system.unit_dir, host.uid, &user_units);
        let Some(installed) = protection::installed(full) else {
            println!("T3 Code service protection is not set up.");
            return Ok(());
        };
        println!("Removes:");
        let defaults = std::iter::once(&installed.manager_defaults);
        for drop_in in installed
            .system
            .iter()
            .chain(&installed.user)
            .chain(defaults)
        {
            let note = if drop_in.shared {
                " (kept while another user is protected)"
            } else {
                ""
            };
            println!("  {}{note}", drop_in.path);
        }
        if !confirm(yes, "Remove T3 Code service protection?")? {
            return Ok(());
        }
        system.undo(&installed)?;
        println!(
            "Removed T3 Code service protection. The server's OOM score returns to normal after `t3 service restart`."
        );
        return Ok(());
    }

    println!(
        "Keeps T3 Code running when agents fill this machine's memory:
  - reserves memory for the T3 Code server, so the kernel takes memory from agents first
  - makes the out-of-memory killer pick agents before the server
It adds systemd drop-in files and changes nothing else. Undo with `t3 service protect --undo`."
    );
    let names: Vec<&str> = remote
        .iter()
        .map(|unit| unit.trim_end_matches(".service"))
        .collect();
    let question = format!(
        "Also protect {} so you can still reach this machine under memory pressure?",
        names.join(" and ")
    );
    let protect_remote = !remote.is_empty() && confirm(yes, &question)?;
    let remote = if protect_remote { remote } else { Vec::new() };
    let plan = protection::plan(&system.unit_dir, host.uid, &user_units, &remote);
    println!(
        "Drop-ins it writes, as root through sudo:\n{}\nAs you:\n{}\n{}",
        shown(&plan.system),
        plan.manager_defaults.shown(),
        shown(&plan.user)
    );
    let memory_controller = system.memory_controller();
    if !memory_controller {
        println!("Only the OOM scores can apply: {MEMORY_CONTROLLER_DISABLED}");
    }
    if !confirm(yes, "Apply these settings?")? {
        return Ok(());
    }
    system.apply(&plan)?;
    println!(
        "{}",
        if memory_controller {
            "Protected T3 Code. Memory protection applies now; the server takes its OOM score after `t3 service restart`. Undo with `t3 service protect --undo`."
        } else {
            "Protected T3 Code's OOM score; the server takes it after `t3 service restart`. Memory protection applies once the kernel's memory controller is enabled. Undo with `t3 service protect --undo`."
        }
    );
    Ok(())
}

pub fn run(command: &str, args: &Args) -> Outcome {
    let host = Host::this();
    match command {
        "status" => status(args, &host),
        "restart" => restart(args, &host),
        "uninstall" => uninstall(args, &host),
        "install" => install(args, &host, false),
        "update" => install(args, &host, true),
        _ => protect(args, &host),
    }
}
