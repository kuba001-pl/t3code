//! How this `t3` was started, to name a command the user can paste (`cli/invocation.ts`).

use std::path::{Path, PathBuf};

const ROOT_PATH_DIRECTORIES: [&str; 6] = [
    "/usr/local/sbin",
    "/usr/local/bin",
    "/usr/sbin",
    "/usr/bin",
    "/sbin",
    "/bin",
];

/// The package runner whose cache `entry` lies in.
pub(super) fn runner(entry: &str) -> Option<&'static str> {
    let entry = entry.replace('\\', "/");
    if entry.contains("/_npx/") {
        Some("npx")
    } else if ["/pnpm/dlx/", "/.pnpm/dlx/", "/pnpm-cache/dlx/"]
        .iter()
        .any(|part| entry.contains(part))
    {
        Some("pnpm dlx")
    } else if entry.contains("/.bun/install/cache/") || entry.contains("/bunx-") {
        Some("bunx")
    } else {
        None
    }
}

fn environment(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// `resolveEntryPath`: the npm package's launcher when it started this very version, else the
/// executable. Child shells inherit the variable, so another version's launcher does not count.
pub fn entry_path() -> PathBuf {
    if let Some(launcher) = environment("T3CODE_NPM_LAUNCHER_PATH") {
        let manifest = Path::new(&launcher)
            .parent()
            .and_then(|bin| std::fs::read_to_string(bin.join("../package.json")).ok())
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
        if manifest.is_some_and(|manifest| {
            manifest["name"] == "t3" && manifest["version"] == crate::server_version()
        }) {
            return launcher.into();
        }
    }
    std::env::current_exe().unwrap_or_default()
}

/// `resolveServerInstallation`: how this server was installed, for a client that shows the
/// command that updates it.
pub fn installation() -> Option<serde_json::Value> {
    use super::launcher::{self, Machine};
    let entry = std::fs::canonicalize(entry_path()).ok()?;
    let parts: Vec<_> = entry.iter().rev().take(4).collect();
    let is_version = matches!(&parts[..], [name, _, versions, runtime]
        if *name == "t3" && *versions == "versions" && *runtime == "runtime");
    if is_version {
        let versions = entry.parent()?.parent()?;
        let launcher = launcher::started_from(&Machine::this(), versions)?;
        let target = std::fs::read_link(&launcher).map_or_else(
            |_| launcher::script_target(&launcher),
            |link| Some(crate::config::absolute(&launcher.parent()?.join(link))),
        )?;
        // The home as the launcher spells it, which is what `t3 update` looks for.
        let base_dir = target.ancestors().nth(4)?;
        let is_same = std::fs::canonicalize(base_dir).ok()? == *entry.ancestors().nth(4)?;
        return is_same.then(|| {
            serde_json::json!({
                "kind": "t3-launcher",
                "launcher": launcher,
                "baseDir": base_dir,
            })
        });
    }
    let entry = entry.to_string_lossy();
    let kind = runner(&entry)?.replace(' ', "-");
    Some(serde_json::json!({ "kind": kind }))
}

/// `shellWord`: `value` as one word of a shell command.
pub fn shell_word(value: &str) -> String {
    if cfg!(windows) {
        let value = value.replace('`', "``").replace('$', "`$");
        let mut quoted = String::from("\"");
        for c in value.chars() {
            if matches!(c, '"' | '\u{201C}' | '\u{201D}' | '\u{201E}') {
                quoted.push(c);
            }
            quoted.push(c);
        }
        quoted.push('"');
        return quoted;
    }
    let plain = !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_@%+=:,./-".contains(&byte));
    if plain {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', "'\"'\"'"))
    }
}

/// The command a package runner starts this version with, when one started it.
fn runner_command(entry: &Path, subcommand: &str) -> Option<String> {
    let runner = runner(&entry.to_string_lossy())?;
    let version = crate::server_version();
    let channel = version
        .split_once('-')
        .and_then(|(_, rest)| rest.split_once('.'))
        .map(|(channel, _)| channel)
        .filter(|channel| matches!(*channel, "nightly" | "preview"));
    let package = channel.map_or("t3".to_owned(), |channel| format!("t3@{channel}"));
    Some(format!("{runner} {package} {subcommand}"))
}

/// `resolveCliCommand`: how this `t3` was started, whatever PATH holds.
pub fn cli_command(subcommand: &str) -> String {
    runner_command(&entry_path(), subcommand).unwrap_or_else(|| format!("t3 {subcommand}"))
}

/// `resolveHostCliCommand`: the command that runs this same `t3` again, and whether it had to be
/// the launcher's full path.
fn host_command(subcommand: &str, args: &[&str], system_path_only: bool) -> (String, bool) {
    let with_args = |prefix: String| {
        let mut words = vec![prefix.trim_end().to_owned()];
        words.extend(args.iter().map(|arg| shell_word(arg)));
        words.join(" ")
    };
    let entry = entry_path();
    if let Some(command) = runner_command(&entry, subcommand) {
        return (with_args(command), false);
    }
    let plain = format!("t3 {subcommand}");
    let shim = environment("T3CODE_CLI_PATH");
    let real = |path: &Path| std::fs::canonicalize(path).ok();
    if let Some(on_path) = crate::workspace::editor::which("t3") {
        let own = match &shim {
            Some(shim) => real(Path::new(shim)),
            None if cfg!(windows) => None,
            None => Some(real(&entry).unwrap_or(entry)),
        };
        if own.is_none() || own == real(Path::new(&on_path)) {
            let search = std::env::var("PATH").unwrap_or_default();
            // With an empty or relative PATH entry, plain `t3` depends on the folder it runs from.
            let depends_on_folder = !cfg!(windows)
                && !search.is_empty()
                && search.split(':').any(|entry| !entry.starts_with('/'));
            let outside = system_path_only
                && !Path::new(&on_path)
                    .parent()
                    .and_then(Path::to_str)
                    .is_some_and(|dir| ROOT_PATH_DIRECTORIES.contains(&dir));
            if !depends_on_folder && !outside {
                return (with_args(plain), false);
            }
            let absolute = std::path::absolute(&on_path).unwrap_or_else(|_| on_path.into());
            let quoted = shell_word(&absolute.to_string_lossy());
            return (with_args(format!("{quoted} {subcommand}")), false);
        }
    }
    let launcher = shim
        .filter(|shim| Path::new(shim).exists())
        .or_else(|| Some(std::env::current_exe().ok()?.to_string_lossy().into_owned()));
    let Some(launcher) = launcher else {
        return (with_args(plain), false);
    };
    let call = if cfg!(windows) { "& " } else { "" };
    let launcher = shell_word(&launcher);
    (with_args(format!("{call}{launcher} {subcommand}")), true)
}

pub fn host_cli_command(subcommand: &str, args: &[&str]) -> String {
    host_command(subcommand, args, false).0
}

/// `resolveHostCliHint`: a hint's command, against the caller's `--base-dir` when it gave one.
pub fn host_cli_hint(subcommand: &str, base_dir: Option<&str>, args: &[&str]) -> String {
    let mut words: Vec<&str> = base_dir
        .map(|dir| vec!["--base-dir", dir])
        .unwrap_or_default();
    words.extend(args);
    host_cli_command(subcommand, &words)
}

/// `resolveRootCliCommand`: the command through `sudo`, which resets PATH on most systems; a full
/// path needs none.
pub fn root_cli_command(subcommand: &str, args: &[&str]) -> String {
    let executable = std::env::current_exe().unwrap_or_default();
    let system = ROOT_PATH_DIRECTORIES
        .iter()
        .any(|dir| executable.starts_with(dir));
    let (command, launcher) = host_command(subcommand, args, system);
    if launcher || system {
        format!("sudo {command}")
    } else {
        format!("sudo env \"PATH=$PATH\" {command}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_survive_a_shell() {
        assert_eq!(shell_word("/tmp/a-b_c"), "/tmp/a-b_c");
        assert_eq!(shell_word("it's here"), "'it'\"'\"'s here'");
        assert_eq!(shell_word(""), "''");
    }
}
