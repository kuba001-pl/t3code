use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use tokio::process::Command;

use crate::{Error, Result};

pub(crate) fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(program);
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    cmd
}

fn program_name(cmd: &Command) -> String {
    let program = Path::new(cmd.as_std().get_program());
    program
        .file_name()
        .unwrap_or(program.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Runs `cmd` to completion, whatever its exit status.
pub(crate) async fn output_any(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    let name = program_name(cmd);
    let child = cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    match tokio::time::timeout(timeout, child).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(Error::Unavailable(format!("{name} is not installed")))
        }
        Ok(Err(err)) => Err(err.into()),
        Err(_) => Err(Error::Timeout(format!(
            "after {}s running {name}",
            timeout.as_secs()
        ))),
    }
}

/// Runs `cmd` and fails unless it exits 0.
pub(crate) async fn output(cmd: &mut Command, timeout: Duration) -> Result<Output> {
    let output = output_any(cmd, timeout).await?;
    if output.status.success() {
        return Ok(output);
    }
    Err(failure(&program_name(cmd), &output))
}

pub(crate) fn failure(program: &str, output: &Output) -> Error {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if stderr.trim().is_empty() {
        stdout
    } else {
        stderr
    };
    let detail: String = detail.trim().chars().take(600).collect();
    Error::Command {
        program: program.to_owned(),
        code: output.status.code(),
        detail,
    }
}

pub(crate) fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// `name` on `PATH`, if it is an executable file.
pub(crate) fn which(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&file))
        .find(|path| is_executable(path))
}

#[cfg(unix)]
pub(crate) fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
pub(crate) fn is_executable(path: &Path) -> bool {
    path.is_file()
}

pub(crate) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// `$XDG_DATA_HOME`, else `~/.local/share`.
pub(crate) fn data_home() -> Option<PathBuf> {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(home()?.join(".local/share")))
}

/// Where backends keep per-device state between CLI runs.
pub(crate) fn state_dir() -> PathBuf {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| Some(home()?.join(".local/state")))
        .unwrap_or_else(std::env::temp_dir)
        .join("t3-devices")
}
