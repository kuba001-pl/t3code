//! The `t3` command of the desktop app (`DesktopCliCommand.ts`): a link in the user's own folder
//! for programs to `<home>/runtime/app/t3`, so it follows the app's updates.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::install::{PathSetup, path_setup};
use super::launcher::{self, Machine};
use crate::config::absolute;

#[derive(Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandState {
    pub installed_path: Option<PathBuf>,
    pub on_path: bool,
    /// Another `t3` that a new terminal runs instead.
    pub shadowed_by: Option<PathBuf>,
    /// The start-up file that would put the folder on PATH, and whether it does already.
    pub setup_file: Option<String>,
    pub setup_added: bool,
}

pub struct AppCommand<'a> {
    pub machine: &'a Machine,
    pub runtime: &'a Path,
    /// `<home>/userdata`.
    pub state: &'a Path,
}

impl AppCommand<'_> {
    fn program(&self) -> PathBuf {
        self.runtime.join("app").join("t3")
    }

    fn folders(&self) -> [PathBuf; 2] {
        [
            self.machine.home.join(".local").join("bin"),
            self.machine.home.join("bin"),
        ]
    }

    fn is_ours(&self, link: &Path) -> bool {
        std::fs::read_link(link).is_ok_and(|target| target == self.program())
            || launcher::owns(link, &self.runtime.join("versions"))
    }

    fn installed(&self) -> Option<PathBuf> {
        let links = self.folders().map(|folder| folder.join("t3"));
        links.into_iter().find(|link| self.is_ours(link))
    }

    fn is_on_path(&self, folder: &Path) -> bool {
        let mut entries = self.machine.search_path();
        entries.any(|entry| !entry.is_empty() && absolute(Path::new(entry)) == folder)
    }

    fn first_on_path(&self) -> Option<PathBuf> {
        let entries = self.machine.search_path().filter(|entry| !entry.is_empty());
        entries
            .map(|entry| Path::new(entry).join("t3"))
            .find(|candidate| launcher::is_executable(candidate))
    }

    fn shadowed_by(&self) -> Option<PathBuf> {
        self.first_on_path().filter(|first| !self.is_ours(first))
    }

    fn setup(&self, installed: &Path) -> Option<PathSetup> {
        path_setup(self.machine, &installed.parent()?.to_string_lossy())
    }

    fn setup_path(&self, setup: &PathSetup) -> PathBuf {
        match setup.file.strip_prefix("~/") {
            Some(rest) => self.machine.home.join(rest),
            None => PathBuf::from(&setup.file),
        }
    }

    fn is_added(&self, setup: &PathSetup) -> bool {
        std::fs::read_to_string(self.setup_path(setup))
            .is_ok_and(|text| text.lines().any(|line| line.trim() == setup.line))
    }

    pub fn state(&self) -> CommandState {
        let installed = self.installed();
        let shadowed_by = self.shadowed_by();
        // With another `t3` first, a folder added at the end of PATH would change nothing.
        let setup = installed
            .as_deref()
            .filter(|_| self.first_on_path().is_none())
            .filter(|link| !link.parent().is_some_and(|folder| self.is_on_path(folder)))
            .and_then(|link| self.setup(link));
        CommandState {
            on_path: shadowed_by.is_none() && self.first_on_path().is_some(),
            setup_added: setup.as_ref().is_some_and(|setup| self.is_added(setup)),
            setup_file: setup.map(|setup| setup.file),
            installed_path: installed,
            shadowed_by,
        }
    }

    pub fn install(&self) -> Result<(), String> {
        let program = self.program();
        let old = self.installed();
        if let Some(old) = &old
            && std::fs::read_link(old).is_ok_and(|target| target == program)
        {
            return Ok(());
        }
        if let Some(other) = self.shadowed_by() {
            return Err(format!(
                "Another t3 at {} runs first in a new terminal. Remove it, or run the launcher directly at {}.",
                other.display(),
                program.display()
            ));
        }
        let mut folders = self.folders();
        folders.sort_by_key(|folder| {
            let has_old = old.as_deref().and_then(Path::parent) == Some(folder);
            (!has_old, !self.is_on_path(folder))
        });
        for folder in folders {
            let link = folder.join("t3");
            let _ = std::fs::create_dir_all(&folder);
            let linked = if old.as_ref() == Some(&link) {
                let staging = folder.join(format!(".t3-{}", uuid::Uuid::new_v4().simple()));
                std::os::unix::fs::symlink(&program, &staging)
                    .and_then(|()| std::fs::rename(&staging, &link))
            } else {
                // Fails on whatever is there, which stays.
                std::os::unix::fs::symlink(&program, &link)
            };
            if linked.is_ok() {
                return Ok(());
            }
        }
        Err(format!(
            "Another t3 command is already in ~/.local/bin and ~/bin, or neither is writable. Run the launcher directly at {}.",
            program.display()
        ))
    }

    fn first_launch_marker(&self) -> PathBuf {
        self.state.join("cli-command-first-launch")
    }

    pub fn uninstall(&self) -> Result<(), String> {
        let _ = std::fs::write(self.first_launch_marker(), "");
        for link in self.folders().map(|folder| folder.join("t3")) {
            if self.is_ours(&link) {
                std::fs::remove_file(&link)
                    .map_err(|_| format!("Could not remove {}.", link.display()))?;
            }
        }
        Ok(())
    }

    pub fn add_to_path(&self) -> Result<(), String> {
        let installed = self.installed().ok_or("Install the t3 command first.")?;
        let setup = self
            .setup(&installed)
            .ok_or("T3 Code cannot add t3 to this shell's PATH.")?;
        if let Some(other) = self.shadowed_by() {
            return Err(format!(
                "Another t3 at {} runs first; T3 Code leaves it in place.",
                other.display()
            ));
        }
        let is_on_path = installed
            .parent()
            .is_some_and(|folder| self.is_on_path(folder));
        if is_on_path || self.is_added(&setup) {
            return Ok(());
        }
        let file = self.setup_path(&setup);
        file.parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| {
                std::fs::OpenOptions::new()
                    .append(true)
                    .create(true)
                    .open(&file)
            })
            .and_then(|mut file| write!(file, "\n# Added by T3 Code\n{}\n", setup.line))
            .map_err(|_| format!("Could not add t3 to {}.", setup.file))
    }

    /// Once per home. Whoever used T3 Code here before may have removed the command, or has
    /// another one, so only the settings install it there.
    pub fn first_launch(&self, is_fresh: bool) -> Result<(), String> {
        let marker = self.first_launch_marker();
        if marker.exists() {
            return Ok(());
        }
        // Marked first: one that failed is never tried again behind the user's back.
        std::fs::write(marker, "").map_err(|error| error.to_string())?;
        let has_other = |folder: PathBuf| {
            let link = folder.join("t3");
            std::fs::symlink_metadata(&link).is_ok() && !self.is_ours(&link)
        };
        if !is_fresh || self.folders().into_iter().any(has_other) {
            return Ok(());
        }
        self.install()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_command_follows_the_app_and_leaves_what_the_user_has() {
        let dir = std::env::temp_dir().join(format!("t3-command-{}", uuid::Uuid::new_v4()));
        let runtime = dir.join("t3/runtime");
        let version = runtime.join("versions/1.0.0");
        std::fs::create_dir_all(&version).unwrap();
        crate::cli::launcher::write_script(&version.join("t3"), Path::new("/bin/true"), true)
            .unwrap();
        std::os::unix::fs::symlink("versions/1.0.0", runtime.join("app")).unwrap();
        let mut machine = Machine {
            executable: version.join("t3"),
            invoked_as: String::new(),
            home: dir.clone(),
            path: String::new(),
            install_bin_dir: String::new(),
            shell: "/bin/bash".into(),
            config_home: String::new(),
            zdotdir: String::new(),
            mac: false,
        };
        let link = dir.join(".local/bin/t3");
        let on = |machine: &Machine, run: &dyn Fn(&AppCommand) -> Result<(), String>| {
            let command = AppCommand {
                machine,
                runtime: &runtime,
                state: &dir,
            };
            let done = run(&command);
            (done, command.state())
        };

        let (done, state) = on(&machine, &|it| it.first_launch(true));
        done.unwrap();
        assert_eq!(state.installed_path.as_ref(), Some(&link));
        assert_eq!(state.setup_file.as_deref(), Some("~/.bashrc"));
        for _ in 0..2 {
            let (done, state) = on(&machine, &AppCommand::add_to_path);
            done.unwrap();
            assert!(state.setup_added);
        }
        let text = std::fs::read_to_string(dir.join(".bashrc")).unwrap();
        assert_eq!(text.matches("export PATH").count(), 1);

        machine.path = link.parent().unwrap().to_string_lossy().into_owned();
        assert!(on(&machine, &AppCommand::install).1.on_path);
        let (_, state) = on(&machine, &AppCommand::uninstall);
        assert_eq!(state, CommandState::default());
        // What was removed stays removed.
        assert_eq!(on(&machine, &|it| it.first_launch(true)).1, state);

        crate::cli::launcher::write_script(&link, Path::new("/bin/false"), true).unwrap();
        let (done, state) = on(&machine, &AppCommand::install);
        assert!(done.is_err());
        assert_eq!(state.shadowed_by.as_ref(), Some(&link));
        on(&machine, &AppCommand::uninstall).0.unwrap();
        assert!(link.exists());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
