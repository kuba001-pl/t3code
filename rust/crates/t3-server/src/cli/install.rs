//! `t3 install` (`cli/install.ts`): makes a standalone runtime the `t3` command, the way the
//! install scripts do, replacing only our own launcher.

use std::path::{Path, PathBuf};

use crate::config::absolute;

use super::invocation::{runner, shell_word};
use super::launcher::{self, Machine};
use super::{Failure, Outcome};

fn refuse(reason: String) -> Failure {
    Failure::error("CliInstallError", reason)
}

/// The `runtime` folder this executable was unpacked in, with its `versions`.
fn standalone(executable: &Path) -> Option<(&Path, &Path)> {
    let versions = executable.parent()?.parent()?;
    let runtime = versions.parent()?;
    let named = |path: &Path, name: &str| path.file_name().is_some_and(|it| it == name);
    (named(versions, "versions") && named(runtime, "runtime")).then_some((versions, runtime))
}

/// A line for a shell's start-up file.
pub struct PathSetup {
    pub file: String,
    pub line: String,
}

impl PathSetup {
    /// `pathSetupCommand`: the same as a command to paste.
    fn command(&self) -> String {
        let Self { file, line } = self;
        let append = format!("printf '\\n%s\\n' '{line}' >> {file}");
        match file.strip_suffix("/config.fish") {
            Some(folder) => format!("mkdir -p {folder} && {append}"),
            None => append,
        }
    }
}

/// `pathSetup`: what puts `directory` on PATH; `None` when no start-up file is safe to name.
pub fn path_setup(machine: &Machine, directory: &str) -> Option<PathSetup> {
    let plain = |text: &str| {
        !text.is_empty()
            && text
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"_./-".contains(&byte))
    };
    // A relative folder on PATH would follow the working directory into any checkout.
    if !directory.starts_with('/') {
        return None;
    }
    let home = machine.home.to_string_lossy();
    let under_home = directory
        .strip_prefix(&*home)
        .filter(|rest| rest.starts_with('/'));
    let rest = under_home.unwrap_or(directory);
    if !plain(rest) {
        return None;
    }
    let directory = if under_home.is_some() {
        format!("$HOME{rest}")
    } else {
        rest.to_owned()
    };
    // A set folder the shell reads from replaces the default; one unsafe to write means no setup,
    // since the default file would never be read.
    let read_from = |value: &str, default: &str| match value {
        "" => Some(default.to_owned()),
        value => (value.starts_with('/') && plain(value)).then(|| value.to_owned()),
    };
    let export = |file: String| PathSetup {
        file,
        line: format!("export PATH=\"$PATH:{directory}\""),
    };
    match machine.shell.rsplit('/').next()? {
        "fish" => {
            let folder = read_from(&machine.config_home, "~/.config")?;
            // `--path` changes $PATH itself; fish_user_paths would go ahead of the system folders.
            Some(PathSetup {
                file: format!("{folder}/fish/config.fish"),
                line: format!("fish_add_path --append --path {directory}"),
            })
        }
        "zsh" => {
            let folder = read_from(&machine.zdotdir, "~")?;
            Some(export(format!("{folder}/.zshrc")))
        }
        // macOS bash reads only the first of three files, so none is safe.
        "bash" if !machine.mac => Some(export("~/.bashrc".to_owned())),
        _ => None,
    }
}

/// Which `t3` a shell runs once the launcher is written.
#[derive(Debug, PartialEq)]
enum OnPath {
    Ours,
    Other(PathBuf),
    None,
}

fn first_on_path(machine: &Machine, bin_dir: &Path, ours: &Path) -> OnPath {
    let mut cwd = std::env::current_dir().ok();
    for entry in machine.search_path() {
        let is_absolute = entry.starts_with('/');
        if is_absolute && absolute(Path::new(entry)) == bin_dir {
            return OnPath::Ours;
        }
        let dir = match &cwd {
            _ if is_absolute => PathBuf::from(entry),
            Some(cwd) => absolute(&cwd.join(entry)),
            None => continue,
        };
        // A package runner's cache is not an install.
        if runner(&format!("{}/", dir.display())).is_some() {
            continue;
        }
        let candidate = absolute(&dir.join("t3"));
        if !launcher::is_executable(&candidate) {
            continue;
        }
        if launcher::real_or_same(&candidate) != ours {
            return OnPath::Other(candidate);
        }
        if is_absolute {
            return OnPath::Ours;
        }
        // Ours already won in the working directory; later relative entries lose.
        cwd = None;
    }
    OnPath::None
}

fn install(machine: &Machine) -> Outcome {
    let Some((versions, runtime)) = standalone(&machine.executable) else {
        return Err(refuse(
            "Only the standalone t3 can install itself. Use `curl -fsSL https://t3.codes/install.sh | sh`, or Settings in the desktop app.".into(),
        ));
    };
    let bin_dir = machine.bin_dir();
    let link = bin_dir.join("t3");
    let real_versions = launcher::real_or_same(versions);

    let current = match std::fs::read_link(&link) {
        // A dangling link falls back to its own text.
        Ok(target) => {
            Some(launcher::real(&link).unwrap_or_else(|| absolute(&bin_dir.join(target))))
        }
        Err(_) => launcher::script_target(&link).map(|target| launcher::real_or_same(&target)),
    };
    let occupied = std::fs::symlink_metadata(&link).is_ok();
    let replaceable = current.is_some_and(|current| {
        launcher::is_version_executable(versions, &current)
            || launcher::is_version_executable(&real_versions, &current)
            // This home's desktop launcher, which install.sh also replaces.
            || runtime.parent().is_some_and(|home| current == home.join("bin").join("t3"))
    });
    if occupied && !replaceable {
        return Err(refuse(format!(
            "Another t3 is already at {}. Remove it, then run this again.",
            link.display()
        )));
    }
    std::fs::create_dir_all(&bin_dir)
        .map_err(|_| refuse(format!("Could not create {}.", bin_dir.display())))?;
    launcher::write_script(&link, &machine.executable, !occupied)
        .map_err(|_| refuse(format!("Could not write {}.", link.display())))?;

    let recorded = launcher::real_or_same(&bin_dir).join("t3");
    if launcher::record(runtime, &recorded).is_err() {
        eprintln!(
            "Warning: could not record {} in {}. Cleanup may remove the version it runs.",
            recorded.display(),
            runtime.join("launchers").display()
        );
    }

    println!(
        "Installed t3 {} at {}.",
        crate::server_version(),
        link.display()
    );
    match first_on_path(machine, &bin_dir, &recorded) {
        OnPath::Other(other) => println!(
            "Another t3 at {} runs first, so run {} to use this one.",
            other.display(),
            shell_word(&link.to_string_lossy())
        ),
        OnPath::Ours => println!("Run `t3` to get started."),
        OnPath::None => match path_setup(machine, &bin_dir.to_string_lossy()) {
            None => println!("Add {} to your PATH, then run `t3`.", bin_dir.display()),
            Some(setup) => println!(
                "{} is not on your PATH yet. Add it with:\n  {}\nThen open a new terminal and run `t3`.",
                bin_dir.display(),
                setup.command()
            ),
        },
    }
    Ok(())
}

pub fn run() -> Outcome {
    install(&Machine::this())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_foreign_t3_is_never_replaced() {
        let dir = std::env::temp_dir().join(format!("t3-install-{}", uuid::Uuid::new_v4()));
        let version = dir.join("it's/runtime/versions/1.0.0");
        let bin = dir.join("bin");
        std::fs::create_dir_all(&version).unwrap();
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(version.join("t3"), "").unwrap();
        let machine = Machine {
            executable: version.join("t3"),
            invoked_as: String::new(),
            home: dir.clone(),
            path: String::new(),
            install_bin_dir: bin.to_string_lossy().into_owned(),
            shell: "/bin/zsh".into(),
            config_home: String::new(),
            zdotdir: String::new(),
            mac: false,
        };
        let link = bin.join("t3");
        std::fs::write(&link, "#!/bin/sh\necho mine\n").unwrap();
        assert!(install(&machine).is_err());
        assert_eq!(
            std::fs::read_to_string(&link).unwrap(),
            "#!/bin/sh\necho mine\n"
        );
        std::fs::remove_file(&link).unwrap();
        // Twice: the second run finds its own launcher.
        for _ in 0..2 {
            install(&machine).unwrap();
            assert_eq!(launcher::script_target(&link), Some(version.join("t3")));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }
}
