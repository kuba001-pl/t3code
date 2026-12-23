//! `t3 uninstall` (`cli/uninstall.ts`): removes the background service, the launchers and every
//! downloaded version. Projects and threads stay.

use std::io::IsTerminal as _;
use std::path::{Path, PathBuf};

use super::launcher::{self, Machine};
use super::parser::Args;
use super::service::manager::{Host, Service};
use super::service::{base_dir_option, with_service};
use super::{Failure, Outcome, prompt};

struct Plan {
    service: bool,
    other_home_service: Option<String>,
    /// The unit of an installed service whose T3 home could not be read.
    unknown_home_service: Option<String>,
    versions: PathBuf,
    launchers: Vec<PathBuf>,
    runtime: Option<PathBuf>,
    userdata: PathBuf,
}

fn plan(machine: &Machine, service: &Service, base_dir: &Path) -> Plan {
    let status = service.status();
    let installed = status.supported && status.installed;
    let served = status.installed_base_dir.filter(|_| installed);
    let serves_this = served.is_some() && status.other_base_dir.is_none();
    let runtime = base_dir.join("runtime");
    let versions = runtime.join("versions");
    let search = machine.search_path().filter(|dir| dir.starts_with('/'));
    let unrecorded = std::iter::once(machine.bin_dir())
        .chain(search.map(PathBuf::from))
        .map(|dir| crate::config::absolute(&dir.join("t3")))
        // A version's own entry on PATH goes with the runtime folder.
        .filter(|launcher| !launcher.starts_with(&versions));
    let owned = launcher::recorded(&runtime)
        .into_iter()
        .chain(unrecorded)
        .filter(|launcher| launcher::owns(launcher, &versions));
    let mut launchers = Vec::new();
    for launcher in launcher::started_from(machine, &versions)
        .into_iter()
        .chain(owned)
    {
        if !launchers.contains(&launcher) {
            launchers.push(launcher);
        }
    }
    Plan {
        service: serves_this,
        unknown_home_service: (installed && served.is_none()).then_some(status.unit_path),
        other_home_service: served.filter(|_| !serves_this),
        versions,
        launchers,
        runtime: runtime.exists().then_some(runtime),
        userdata: base_dir.join("userdata"),
    }
}

fn report_left_service(plan: &Plan) {
    if let Some(unit) = &plan.unknown_home_service {
        println!(
            "A T3 Code service definition was found, but its T3 home could not be determined, so it was not removed. Check {unit}."
        );
    } else if let Some(other) = &plan.other_home_service {
        println!(
            "The T3 Code service serves {other}, so it was not removed. Pass `{}` to remove it.",
            base_dir_option(other)
        );
    }
}

fn uninstall(machine: &Machine, service: &Service, base_dir: &Path, yes: bool) -> Outcome {
    let plan = plan(machine, service, base_dir);
    if !plan.service && plan.launchers.is_empty() && plan.runtime.is_none() {
        println!(
            "Nothing to remove: t3 is not installed for {}.",
            base_dir.display()
        );
        report_left_service(&plan);
        return Ok(());
    }
    println!("This will remove:");
    if plan.service {
        println!("  the background service (stopping it first)");
    }
    for launcher in &plan.launchers {
        println!("  the launcher at {}", launcher.display());
    }
    if let Some(runtime) = &plan.runtime {
        println!("  every downloaded version under {}", runtime.display());
    }
    println!(
        "Your projects, threads, and settings under {} are kept. Delete that directory yourself if you want them gone too.",
        plan.userdata.display()
    );
    let refuse = |reason: String| Failure::error("CliUninstallError", reason);
    if !yes {
        if !(std::io::stdin().is_terminal() && std::io::stdout().is_terminal()) {
            return Err(refuse(
                "Not a terminal, so nothing was removed. Rerun with --yes to confirm from a script."
                    .into(),
            ));
        }
        if prompt::confirm("Remove t3 from this machine?", false) != Some(true) {
            println!("Left as is.");
            return Ok(());
        }
    }

    // The question can wait a long time; keep a service or launcher that changed hands meanwhile.
    if plan.service && service.status().other_base_dir.is_some() {
        println!("Left the background service: it now serves another T3 home.");
    } else if plan.service {
        service.uninstall()?;
        println!("Removed the background service.");
    }
    for launcher in &plan.launchers {
        let shown = launcher.display();
        if !launcher::owns(launcher, &plan.versions) {
            println!("Left {shown}: it no longer runs this t3.");
            continue;
        }
        std::fs::remove_file(launcher)
            .map_err(|_| refuse(format!("Could not remove the launcher at {shown}.")))?;
        println!("Removed {shown}.");
    }
    if let Some(runtime) = &plan.runtime {
        std::fs::remove_dir_all(runtime)
            .map_err(|_| refuse(format!("Could not remove {}.", runtime.display())))?;
        println!("Removed {}.", runtime.display());
    }
    println!("\nt3 is uninstalled. Thanks for trying T3 Code.");
    report_left_service(&plan);
    Ok(())
}

pub fn run(args: &Args) -> Outcome {
    with_service(args.owned("base-dir"), &Host::this(), |service, config| {
        uninstall(
            &Machine::this(),
            service,
            &config.base_dir,
            args.flag("yes"),
        )
    })
}
