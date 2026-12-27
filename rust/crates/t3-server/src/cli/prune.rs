//! Removes the versions of a T3 home that nothing needs (`prunePinnedRuntimes`). A version stays
//! while the service's state, its unit, a launcher or a running process names it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::launcher::{self, Machine};
use super::service::launcher::INSTALL_COMPLETE;
use super::service::manager::is_exact_version;
use super::service::state::{State, UpdateStatus};

/// Another process may have just unpacked a version that nothing names yet.
const GRACE: Duration = Duration::from_secs(60 * 60);
const PRUNED: &str = ".pruned-";
const STAGING: &str = ".staging-";

/// What the processes of this machine run; `None` when that is not known.
fn running() -> Option<Vec<PathBuf>> {
    if cfg!(target_os = "linux") {
        let processes = std::fs::read_dir("/proc").ok()?.flatten();
        // Other users' processes cannot be read; they do not run this home's versions.
        let programs = processes.filter_map(|process| {
            let is_process = process.file_name().to_string_lossy().parse::<u32>().is_ok();
            let link = || std::fs::read_link(process.path().join("exe")).ok();
            is_process.then(link).flatten()
        });
        return Some(programs.collect()).filter(|programs: &Vec<_>| !programs.is_empty());
    }
    let shown = std::process::Command::new("lsof")
        .args(["-nP", "-w", "-d", "txt", "-F", "n"])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&shown.stdout);
    let programs = text.lines().filter_map(|line| line.strip_prefix('n'));
    let programs: Vec<PathBuf> = programs.map(PathBuf::from).collect();
    (!programs.is_empty()).then_some(programs)
}

/// Where the launchers known or found run to. One found on PATH is recorded, since a service sees
/// another PATH.
fn launcher_targets(machine: &Machine, runtime: &Path) -> Vec<PathBuf> {
    let versions = runtime.join("versions");
    let found = std::iter::once(machine.bin_dir())
        .chain(machine.search_path().map(PathBuf::from))
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("t3"));
    let mut targets = Vec::new();
    for path in launcher::recorded(runtime).into_iter().chain(found) {
        let Some(resolved) = launcher::real(&path) else {
            continue;
        };
        // A version's own program, on the PATH of a macOS service, is no launcher.
        if launcher::is_version_executable(&versions, &path) {
            continue;
        }
        let target = launcher::script_target(&resolved).unwrap_or(resolved);
        if launcher::owns(&path, &versions) {
            let _ = launcher::record(runtime, &path);
        }
        targets.push(launcher::real_or_same(&target));
        targets.push(target);
    }
    targets
}

fn age(path: &Path) -> Option<Duration> {
    let changed = std::fs::metadata(path).ok()?.modified().ok()?;
    changed.elapsed().ok()
}

/// Returns the versions it removed. `unit_program` is what the service's unit starts.
pub fn prune(
    machine: &Machine,
    base_dir: &Path,
    keep: &[&str],
    unit_program: Option<&str>,
) -> Vec<String> {
    let runtime = base_dir.join("runtime");
    let versions = runtime.join("versions");
    let mut keep: Vec<String> = keep.iter().map(|&version| version.to_owned()).collect();
    keep.extend(super::app_release::kept(&runtime));
    let mut finished = Vec::new();
    for entry in std::fs::read_dir(&versions).into_iter().flatten().flatten() {
        let (path, name) = (entry.path(), entry.file_name());
        let name = name.to_string_lossy().into_owned();
        let is_left = name.starts_with(STAGING)
            && age(&path).is_some_and(|age| age > GRACE)
            && !crate::host::release::is_staging_in_use(&name);
        // An interrupted prune had already moved it out of the way.
        if is_left || name.starts_with(PRUNED) {
            let _ = std::fs::remove_dir_all(&path);
            continue;
        }
        let marker = path.join(INSTALL_COMPLETE);
        let marked = std::fs::read_to_string(&marker).is_ok_and(|marked| marked.trim() == name);
        if is_exact_version(&name)
            && !path.is_symlink()
            && marked
            && age(&marker).is_some_and(|age| age > GRACE)
        {
            finished.push(name);
        }
    }
    // A state this version cannot read may need versions in ways it does not know.
    let (Ok(state), Some(running)) = (State::read(base_dir), running()) else {
        return Vec::new();
    };
    if let Some(state) = state {
        keep.push(state.active_version);
        if let Some(update) = state.update {
            // A committed update never returns to the version before it.
            if update.status != UpdateStatus::Committed {
                keep.push(update.from_version);
            }
            keep.push(update.target_version);
        }
    }
    let mut used = running;
    used.extend(launcher_targets(machine, &runtime));
    used.extend(unit_program.map(PathBuf::from));
    let real_versions = launcher::real_or_same(&versions);
    finished.retain(|version| {
        let folders = [versions.join(version), real_versions.join(version)];
        let is_used = |path: &PathBuf| folders.iter().any(|folder| path.starts_with(folder));
        if keep.contains(version) || used.iter().any(is_used) {
            return false;
        }
        // Moved first: a removal that is cut short must not leave a folder that looks finished.
        let away = versions.join(format!("{PRUNED}{version}"));
        std::fs::rename(versions.join(version), &away).is_ok_and(|()| {
            let _ = std::fs::remove_dir_all(away);
            true
        })
    });
    finished
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_version_stays_while_something_names_it() {
        let base = std::env::temp_dir().join(format!("t3-prune-{}", uuid::Uuid::new_v4()));
        let versions = base.join("runtime/versions");
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let old = std::time::SystemTime::now() - 2 * GRACE;
        for version in ["1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0"] {
            let folder = versions.join(version);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join("t3"), "").unwrap();
            std::fs::write(folder.join(INSTALL_COMPLETE), format!("{version}\n")).unwrap();
            if version != "1.5.0" {
                let marker = std::fs::File::options()
                    .write(true)
                    .open(folder.join(INSTALL_COMPLETE))
                    .unwrap();
                marker.set_modified(old).unwrap();
            }
        }
        State::on("1.1.0").write(&base).unwrap();
        launcher::write_script(&bin.join("t3"), &versions.join("1.2.0/t3"), true).unwrap();
        let machine = Machine {
            executable: PathBuf::new(),
            invoked_as: String::new(),
            home: base.clone(),
            path: bin.to_string_lossy().into_owned(),
            install_bin_dir: String::new(),
            shell: String::new(),
            config_home: String::new(),
            zdotdir: String::new(),
            mac: false,
        };
        let unit = versions.join("1.3.0/t3");
        let removed = prune(&machine, &base, &["1.4.0"], unit.to_str());
        assert_eq!(removed, ["1.0.0"]);
        assert!(!versions.join("1.0.0").exists());
        assert_eq!(launcher::recorded(&base.join("runtime")), [bin.join("t3")]);
        std::fs::remove_dir_all(base).unwrap();
    }
}
