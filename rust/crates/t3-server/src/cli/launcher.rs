//! Where a standalone `t3` lives and what starts it (`cloud/pinnedRuntime.ts`):
//! `<T3 home>/runtime/versions/<version>/t3`, launcher scripts in a folder on PATH, and
//! `runtime/launchers`, which names them.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::config::absolute;

/// What these commands may know of the machine, so a test brings its own.
pub struct Machine {
    pub executable: PathBuf,
    /// The first word this process was started with.
    pub invoked_as: String,
    pub home: PathBuf,
    pub path: String,
    pub install_bin_dir: String,
    pub shell: String,
    pub config_home: String,
    pub zdotdir: String,
    pub mac: bool,
}

impl Machine {
    pub fn this() -> Self {
        let variable = |name: &str| std::env::var(name).unwrap_or_default();
        Self {
            executable: std::env::current_exe().unwrap_or_default(),
            invoked_as: std::env::args().next().unwrap_or_default(),
            home: crate::config::home_dir().unwrap_or_default(),
            path: variable("PATH"),
            install_bin_dir: variable("T3CODE_INSTALL_BIN_DIR"),
            shell: variable("SHELL"),
            config_home: variable("XDG_CONFIG_HOME"),
            zdotdir: variable("ZDOTDIR"),
            mac: cfg!(target_os = "macos"),
        }
    }

    /// The folder `t3 install` puts the launcher in.
    pub fn bin_dir(&self) -> PathBuf {
        match self.install_bin_dir.trim() {
            "" => self.home.join(".local").join("bin"),
            dir => absolute(Path::new(dir)),
        }
    }

    pub fn search_path(&self) -> impl Iterator<Item = &str> {
        let entries = (!self.path.is_empty()).then(|| self.path.split(':'));
        entries.into_iter().flatten()
    }

    /// `resolveLauncherPath`: the file the shell started, found on PATH by its bare name.
    fn launched_as(&self) -> Option<PathBuf> {
        if self.invoked_as.contains('/') {
            return Some(absolute(Path::new(&self.invoked_as)));
        }
        self.search_path()
            // The shell searches the working directory for an empty entry.
            .map(|dir| {
                absolute(&Path::new(if dir.is_empty() { "." } else { dir }).join(&self.invoked_as))
            })
            .find(|candidate| is_executable(candidate))
    }
}

pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|it| it.is_file() && it.permissions().mode() & 0o111 != 0)
}

pub fn real(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path).ok()
}

pub fn real_or_same(path: &Path) -> PathBuf {
    real(path).unwrap_or_else(|| path.to_owned())
}

/// Whether `candidate` is a version's own executable, `<versions>/<version>/t3`.
pub fn is_version_executable(versions: &Path, candidate: &Path) -> bool {
    let candidate = absolute(candidate);
    let Ok(relative) = candidate.strip_prefix(versions) else {
        return false;
    };
    let words: Vec<_> = relative.iter().map(|word| word.to_string_lossy()).collect();
    matches!(&words[..], [version, name]
        if !version.starts_with("..") && matches!(&*name.to_lowercase(), "t3" | "t3.exe"))
}

/// The script the install scripts, `t3 install` and `t3 update` write. It runs an absolute path:
/// through a symlink the first argument would be the link.
fn script(executable: &Path) -> String {
    let quoted = executable.to_string_lossy().replace('\'', "'\\''");
    format!("#!/bin/sh\nexec '{quoted}' \"$@\"\n")
}

/// The executable such a script runs, if it is exactly as written; never a user's own wrapper.
pub fn script_target(launcher: &Path) -> Option<PathBuf> {
    static SCRIPT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"\A#!/bin/sh\nexec '((?:[^']|'\\'')*)' "\$@"\n\z"#).expect("script pattern")
    });
    // Looked at first, so a runtime found the same way is never read whole.
    let info = std::fs::metadata(launcher).ok()?;
    if !info.is_file() || info.len() > 4096 {
        return None;
    }
    let text = std::fs::read(launcher).ok()?;
    let text = String::from_utf8_lossy(&text);
    let quoted = &SCRIPT.captures(&text)?[1];
    Some(quoted.replace("'\\''", "'").into())
}

/// Writes the script in one step, replacing a link rather than writing through it. `exclusive`
/// fails on a file that is there, even one made after the caller looked.
pub fn write_script(launcher: &Path, executable: &Path, exclusive: bool) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let staging = launcher.with_file_name(format!(".t3-{}", uuid::Uuid::new_v4().simple()));
    let written = std::fs::write(&staging, script(executable))
        .and_then(|()| std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755)))
        .and_then(|()| {
            if exclusive {
                std::fs::hard_link(&staging, launcher)
            } else {
                std::fs::rename(&staging, launcher)
            }
        });
    if exclusive || written.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    written
}

pub fn recorded(runtime: &Path) -> Vec<PathBuf> {
    let text = std::fs::read_to_string(runtime.join("launchers")).unwrap_or_default();
    let lines = text.lines().filter(|line| !line.is_empty());
    lines.map(PathBuf::from).collect()
}

/// Names `launcher` in `runtime/launchers`, which keeps the version it runs from being pruned.
pub fn record(runtime: &Path, launcher: &Path) -> std::io::Result<()> {
    use std::io::Write as _;
    if recorded(runtime).iter().any(|known| known == launcher) {
        return Ok(());
    }
    // A line of its own, whatever another process's cut-short append left at the end.
    let line = format!("\n{}\n", launcher.display());
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(runtime.join("launchers"))?
        .write_all(line.as_bytes())
}

/// Whether `launcher` is a link or an unedited script into `versions`.
pub fn owns(launcher: &Path, versions: &Path) -> bool {
    let link = std::fs::read_link(launcher)
        .ok()
        .and_then(|target| Some(absolute(&launcher.parent()?.join(target))));
    let target = script_target(launcher);
    let real_target = target.as_deref().and_then(real);
    let real_versions = real_or_same(versions);
    // The link or script keeps the path of a pruned version; the real path sees through a
    // symlinked T3 home.
    [link, real(launcher), target, real_target]
        .into_iter()
        .flatten()
        .any(|target| {
            is_version_executable(versions, &target)
                || is_version_executable(&real_versions, &target)
        })
}

/// `findPosixLauncher`: the launcher the user most likely ran to start this process.
pub fn started_from(machine: &Machine, versions: &Path) -> Option<PathBuf> {
    all_started_from(machine, versions).into_iter().next()
}

/// `findPosixLaunchers`: the link this process was started through, if any, then every unedited
/// script that runs this program, the ones on PATH first.
pub fn all_started_from(machine: &Machine, versions: &Path) -> Vec<PathBuf> {
    let mut launchers = Vec::new();
    let Some(launched_as) = machine.launched_as() else {
        return launchers;
    };
    let real_versions = real(versions);
    if let Ok(link) = std::fs::read_link(&launched_as) {
        let folder = launched_as.parent().unwrap_or(Path::new("/"));
        let target = absolute(&folder.join(link));
        // The link and the T3 home may name the same folder through different links.
        let through_links = || {
            let folder = real(target.parent()?)?;
            let versions = real_versions.as_ref()?;
            Some(is_version_executable(
                versions,
                &folder.join(target.file_name()?),
            ))
        };
        if !is_version_executable(versions, &target) && through_links() != Some(true) {
            return launchers;
        }
        launchers.push(launched_as.clone());
    }
    let (Some(executable), Some(real_versions)) = (real(&launched_as), real_versions) else {
        return launchers;
    };
    if !is_version_executable(&real_versions, &executable) {
        return launchers;
    }
    let on_path = machine
        .search_path()
        .map(|dir| absolute(&Path::new(if dir.is_empty() { "." } else { dir }).join("t3")));
    let recorded = versions.parent().map(recorded).unwrap_or_default();
    let candidates = on_path
        .chain([machine.bin_dir().join("t3")])
        .chain(recorded)
        .filter(|candidate| candidate.is_absolute())
        // The script itself, so an alias that links to it keeps working.
        .filter_map(|candidate| real(&candidate));
    for script in candidates {
        let target = script_target(&script).and_then(|target| real(&target));
        if is_executable(&script)
            && target.as_ref() == Some(&executable)
            && !launchers.contains(&script)
        {
            launchers.push(script);
        }
    }
    launchers
}
