//! The repository hooks a push runs (`GitVcsDriverCore.readPushHooks`): the `pre-push` and
//! `reference-transaction` files Git would start, the configured `hook.<name>` sections on those
//! events, and a digest over all of it, so an approval names exactly what it lets run.

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::driver::{self, Opts};

/// `PUSH_HOOK_NAMES`: Git runs these around a push.
pub const PUSH_HOOK_NAMES: [&str; 2] = ["pre-push", "reference-transaction"];
/// What husky 9 and Vite+ install as every hook: it sources `h` beside it.
const SHIM_FOR_SCRIPT_ABOVE: &str = "#!/usr/bin/env sh\n. \"$(dirname \"$0\")/h\"";

/// A `hook.<name>` section of Git's configuration.
#[derive(Clone, Debug)]
pub struct ConfiguredHook {
    pub name: String,
    pub command: String,
    pub push_events: Vec<&'static str>,
}

/// What a push from a checkout would run.
#[derive(Clone, Debug)]
pub struct PushHooks {
    pub files: Vec<String>,
    pub commands: Vec<(String, String)>,
    pub digest: String,
}

impl PushHooks {
    /// `GitPushHooksUnapprovedError` for `branch`.
    pub fn unapproved(&self, branch: &str) -> Value {
        json!({
            "_tag": "GitPushHooksUnapprovedError",
            "branch": branch,
            "files": self.files,
            "commands": self
                .commands
                .iter()
                .map(|(name, command)| json!({"name": name, "command": command}))
                .collect::<Vec<_>>(),
            "digest": self.digest,
        })
    }
}

pub struct ReadHooks {
    pub hooks_dir: std::path::PathBuf,
    pub configured: Vec<ConfiguredHook>,
    pub run: Option<PushHooks>,
}

/// `path.resolve(cwd, answer)`: absolute, with `.` and `..` folded.
fn resolve(cwd: &str, answer: &str) -> std::path::PathBuf {
    use std::path::Component;
    let joined = std::path::Path::new(cwd).join(answer);
    let mut out = std::path::PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// `readConfiguredHooks`: every hook Git's configuration defines, with hooks on.
pub async fn read_configured(cwd: &str) -> Result<Vec<ConfiguredHook>, String> {
    let args = [
        "config",
        "--null",
        "--get-regexp",
        r"^hook\..+\.(command|event|enabled)$",
    ];
    let hooks_on = Opts {
        hooks_decided: true,
        ..Opts::lenient()
    };
    let listed = driver::exec("GitVcsDriver.configuredHooks", cwd, &args, hooks_on)
        .await
        .map_err(|e| e.detail)?;
    if listed.exit_code == 1 && listed.stdout.is_empty() {
        return Ok(Vec::new());
    }
    let unreadable = || "Could not read the hooks in Git's configuration.".to_owned();
    if listed.exit_code != 0 {
        return Err(unreadable());
    }
    let mut order: Vec<String> = Vec::new();
    let mut sections: std::collections::HashMap<String, (String, Vec<String>, bool)> =
        std::collections::HashMap::new();
    for record in listed.stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        let (key, value) = match record.find('\n') {
            Some(end) => (&record[..end], Some(&record[end + 1..])),
            None => (record, None),
        };
        let Some(rest) = key.strip_prefix("hook.") else {
            return Err(unreadable());
        };
        let Some((name, field)) = rest.rsplit_once('.') else {
            return Err(unreadable());
        };
        if name.is_empty() || !matches!(field, "command" | "event" | "enabled") {
            return Err(unreadable());
        }
        if !sections.contains_key(name) {
            order.push(name.to_owned());
        }
        let section = sections
            .entry(name.to_owned())
            .or_insert_with(|| (String::new(), Vec::new(), false));
        match field {
            "command" => section.0 = value.unwrap_or_default().to_owned(),
            "enabled" => {
                let v = value.unwrap_or("true").to_ascii_lowercase();
                section.2 = matches!(v.as_str(), "false" | "no" | "off" | "0" | "");
            }
            _ => match value {
                Some("") => section.1.clear(),
                Some(event) => section.1.push(event.to_owned()),
                None => section.1.push(PUSH_HOOK_NAMES[0].to_owned()),
            },
        }
    }
    let mut hooks = Vec::new();
    for name in order {
        let (command, events, off) = &sections[&name];
        if command.is_empty() && events.is_empty() {
            continue;
        }
        let push_events = if *off {
            Vec::new()
        } else {
            PUSH_HOOK_NAMES
                .into_iter()
                .filter(|event| events.iter().any(|e| e == event))
                .collect()
        };
        hooks.push(ConfiguredHook {
            name,
            command: command.clone(),
            push_events,
        });
    }
    Ok(hooks)
}

/// A file's contents; `None` when absent, or `runnable` and Git would skip it.
fn read_file(file: &std::path::Path, runnable: bool) -> Result<Option<Vec<u8>>, String> {
    let unreadable = || format!("Could not read the hook {}.", file.display());
    let meta = match std::fs::metadata(file) {
        Ok(meta) => meta,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.kind() == std::io::ErrorKind::NotADirectory =>
        {
            return Ok(None);
        }
        Err(_) => return Err(unreadable()),
    };
    use std::os::unix::fs::PermissionsExt as _;
    if !meta.is_file() || (runnable && meta.permissions().mode() & 0o111 == 0) {
        return Ok(None);
    }
    std::fs::read(file).map(Some).map_err(|_| unreadable())
}

/// `readPushHooks`: what a push from `cwd` would run, `run: None` for nothing.
pub async fn read(cwd: &str) -> Result<ReadHooks, String> {
    let located = driver::exec(
        "GitVcsDriver.pushHooks",
        cwd,
        &["rev-parse", "--git-path", "hooks"],
        Opts {
            hooks_decided: true,
            ..Opts::lenient()
        },
    )
    .await
    .map_err(|e| e.detail)?;
    let answer = located
        .stdout
        .strip_suffix('\n')
        .map(|s| s.strip_suffix('\r').unwrap_or(s))
        .unwrap_or(&located.stdout);
    if answer.is_empty() || located.exit_code != 0 {
        return Err("Could not find the repository's hooks directory.".into());
    }
    let hooks_dir = resolve(cwd, answer);
    let mut found = Vec::new();
    let mut covered: Vec<(String, Vec<u8>)> = Vec::new();
    for name in PUSH_HOOK_NAMES {
        let file = hooks_dir.join(name);
        let Some(contents) = read_file(&file, true)? else {
            continue;
        };
        found.push(name);
        let text = String::from_utf8_lossy(&contents).replace("\r\n", "\n");
        covered.push((file.display().to_string(), contents));
        if text.trim() != SHIM_FOR_SCRIPT_ABOVE {
            continue;
        }
        let parent = hooks_dir.parent().unwrap_or(&hooks_dir).join(name);
        for named in [hooks_dir.join("h"), parent] {
            if let Some(more) = read_file(&named, false)? {
                let key = named.display().to_string();
                match covered.iter_mut().find(|(file, _)| *file == key) {
                    Some(entry) => entry.1 = more,
                    None => covered.push((key, more)),
                }
            }
        }
    }
    let configured = read_configured(cwd).await?;
    let on_push: Vec<&ConfiguredHook> = configured
        .iter()
        .filter(|hook| !hook.push_events.is_empty())
        .collect();
    let commands: Vec<(String, String)> = on_push
        .iter()
        .map(|hook| (hook.name.clone(), hook.command.clone()))
        .collect();
    if found.is_empty() && commands.is_empty() {
        return Ok(ReadHooks {
            hooks_dir,
            configured,
            run: None,
        });
    }
    let mut parts: Vec<String> = covered
        .iter()
        .map(|(file, contents)| format!("{file}\0{}", sha256_hex(contents)))
        .collect();
    for hook in &on_push {
        parts.push(format!(
            "hook\0{}\0{}\0{}",
            hook.name,
            hook.command,
            hook.push_events.join(",")
        ));
    }
    let digest = sha256_hex(parts.join("\n").as_bytes());
    let files = covered.into_iter().map(|(file, _)| file).collect();
    Ok(ReadHooks {
        hooks_dir,
        configured,
        run: Some(PushHooks {
            files,
            commands,
            digest,
        }),
    })
}

/// `gitConfigEnv` entries that turn the named configured hooks off.
pub fn hooks_off_env(names: &[String], env: &mut Vec<(String, String)>) {
    let start = env
        .iter()
        .find(|(k, _)| k == "GIT_CONFIG_COUNT")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    env.retain(|(k, _)| k != "GIT_CONFIG_COUNT");
    for (offset, name) in names.iter().enumerate() {
        let index = start + offset;
        env.push((
            format!("GIT_CONFIG_KEY_{index}"),
            format!("hook.{name}.enabled"),
        ));
        env.push((format!("GIT_CONFIG_VALUE_{index}"), "false".to_owned()));
    }
    env.push((
        "GIT_CONFIG_COUNT".to_owned(),
        (start + names.len()).to_string(),
    ));
}
