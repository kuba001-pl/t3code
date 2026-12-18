//! `readLoginShellVariables` (`apps/server/src/os-jank.ts`, `@t3tools/shared/shell`): variables
//! from the user's login shell, where a desktop launch never saw their exports. Each value is
//! printed between markers by `printenv`, so profile output around it cannot be mistaken for it.

use std::collections::HashMap;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt as _;

/// `LOGIN_SHELL_TIMEOUT`.
const TIMEOUT: Duration = Duration::from_secs(5);
const DEBUG_TRAP_SHELLS: [&str; 5] = ["bash", "zsh", "sh", "ksh", "ksh93"];
/// Network PATH entries must be probed inside the shell's deadline.
const PRINTENV_LOOKUP: &str = "/bin/sh -c 'command -v printenv || { [ -n \"$1\" ] && PATH=\"$1\" command -v printenv; } || printf %s /usr/bin/printenv' t3";

fn trim_non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

/// `readUserLoginShell`: the account's shell from the password database.
fn user_login_shell() -> Option<String> {
    use std::os::unix::fs::MetadataExt as _;
    let uid = std::fs::metadata("/proc/self").ok()?.uid().to_string();
    let passwd = std::fs::read_to_string("/etc/passwd").ok()?;
    let fields: Vec<&str> = passwd
        .lines()
        .map(|line| line.split(':').collect::<Vec<_>>())
        .find(|fields| fields.get(2) == Some(&uid.as_str()))?;
    trim_non_empty(fields.get(6).copied())
}

/// `listLoginShellCandidates` on Linux: `$SHELL`, the account's shell, then `/bin/bash`.
fn candidates() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for candidate in [
        trim_non_empty(std::env::var("SHELL").ok().as_deref()),
        user_login_shell(),
        Some("/bin/bash".to_owned()),
    ]
    .into_iter()
    .flatten()
    {
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

fn start_marker(name: &str) -> String {
    format!("__T3CODE_ENV_{name}_START__")
}

fn end_marker(name: &str) -> String {
    format!("__T3CODE_ENV_{name}_END__")
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// `path.posix.resolve` of an absolute or relative PATH entry, against the working directory.
fn posix_resolve(entry: &str) -> String {
    let base = if entry.starts_with('/') {
        String::new()
    } else {
        std::env::current_dir()
            .map(|d| d.display().to_string())
            .unwrap_or_default()
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(entry.split('/')) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            part => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// `buildEnvironmentCaptureCommand` for a POSIX-like shell, fish or nushell.
fn capture_command(shell: &str, names: &[String]) -> String {
    let executable = std::path::Path::new(shell)
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let nushell = executable.starts_with("nu");
    let syntax = if executable == "fish" {
        Some(("set -l __T3CODE_PRINTENV (", "; or "))
    } else if DEBUG_TRAP_SHELLS.contains(&executable.as_str())
        || executable == "dash"
        || executable == "ash"
    {
        Some(("__T3CODE_PRINTENV=$(", " || "))
    } else {
        None
    };
    let inherited: Vec<String> = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .filter(|entry| !entry.is_empty())
        .map(posix_resolve)
        .collect();
    let inherited = inherited.join(":");
    let escaped = if executable == "fish" {
        inherited.replace('\\', "\\\\").replace('\'', "\\'")
    } else {
        inherited.replace('\'', "'\\''")
    };
    let (assignment, or_else) = syntax.unwrap_or(("__T3CODE_PRINTENV=$(", " || "));
    let resolve_printenv = format!("{assignment}{PRINTENV_LOOKUP} '{escaped}'); ");
    let capture: Vec<String> = names
        .iter()
        .map(|name| {
            if nushell {
                let default = if name == "PATH" {
                    "if ($env.PATH? | describe | str starts-with 'list') { $env.PATH | each {|p| if ($p | str starts-with '~') { $p | path expand --no-symlink } else { $p } } | str join (char esep) } else { $env.PATH? | default '' }".to_owned()
                } else {
                    format!("$env.{name}? | default ''")
                };
                let value = format!(
                    "if $env.{name}? == null {{ '' }} else if $env.ENV_CONVERSIONS?.{name}?.to_string? != null {{ $env.{name} | do $env.ENV_CONVERSIONS.{name}.to_string $env.{name} }} else {{ {default} }}"
                );
                return format!(
                    "print '{}'; print ({value}); print '{}'",
                    start_marker(name),
                    end_marker(name)
                );
            }
            let print = if syntax.is_some() {
                format!("printenv {name}{or_else}\"$__T3CODE_PRINTENV\" {name}{or_else}true")
            } else {
                format!("printenv {name} || true")
            };
            format!(
                "printf '%s\\n' '{}'; {print}; printf '%s\\n' '{}'",
                start_marker(name),
                end_marker(name)
            )
        })
        .collect();
    let capture = capture.join("; ");
    let command = if syntax.is_some() {
        format!("{resolve_printenv}{capture}")
    } else {
        capture
    };
    // A DEBUG trap that echoes each command would print the markers.
    if DEBUG_TRAP_SHELLS.contains(&executable.as_str()) {
        format!("(trap - DEBUG) 2>/dev/null && trap - DEBUG; {command}")
    } else {
        command
    }
}

/// `extractEnvironmentValue`: the end marker counts only as a line of its own.
fn extract_value(output: &str, name: &str) -> Option<String> {
    let start = start_marker(name);
    let end = end_marker(name);
    let value_start = output.find(&start)? + start.len();
    let rest = &output[value_start..];
    let mut search = 0;
    let end_at = loop {
        let found = rest[search..].find(&end)? + search;
        let before_newline = rest[..found].ends_with('\n');
        let after = &rest[found + end.len()..];
        if before_newline
            && (after.is_empty() || after.starts_with('\n') || after.starts_with("\r\n"))
        {
            let cut = if rest[..found].ends_with("\r\n") {
                found - 2
            } else {
                found - 1
            };
            break cut;
        }
        search = found + end.len();
    };
    let value = &rest[..end_at];
    let value = value
        .strip_prefix("\r\n")
        .or_else(|| value.strip_prefix('\n'))
        .unwrap_or(value);
    (!value.is_empty()).then(|| value.to_owned())
}

async fn read_output(shell: &str, names: &[String]) -> Option<String> {
    let mut child = tokio::process::Command::new(shell)
        .args(["-ilc", &capture_command(shell, names)])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let run = async {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text).await;
        let status = child.wait().await.ok()?;
        Some(if status.success() {
            text
        } else {
            String::new()
        })
    };
    tokio::time::timeout(TIMEOUT, run).await.ok().flatten()
}

/// `readLoginShellVariables`: the named variables the login shell sets; nothing when it can't be
/// read or a name is not one it could print.
pub async fn read_variables(names: &[String]) -> HashMap<String, String> {
    if names.is_empty() || !names.iter().all(|name| valid_name(name)) {
        return HashMap::new();
    }
    let Some(shell) = candidates().into_iter().next() else {
        return HashMap::new();
    };
    let Some(output) = read_output(&shell, names).await else {
        return HashMap::new();
    };
    names
        .iter()
        .filter_map(|name| extract_value(&output, name).map(|value| (name.clone(), value)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_come_from_between_their_markers() {
        let output = "noise\n__T3CODE_ENV_A_START__\nline1\n__T3CODE_ENV_A_END__ inside\nline2\n__T3CODE_ENV_A_END__\n__T3CODE_ENV_B_START__\n__T3CODE_ENV_B_END__\n";
        assert_eq!(
            extract_value(output, "A").as_deref(),
            Some("line1\n__T3CODE_ENV_A_END__ inside\nline2")
        );
        assert_eq!(extract_value(output, "B"), None);
        assert_eq!(extract_value(output, "C"), None);
    }
}
