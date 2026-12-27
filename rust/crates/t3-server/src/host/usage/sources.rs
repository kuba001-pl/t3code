//! Which provider instances may be read and where their transcripts live
//! (`UsageService.usageInstances`, `claudeUsage.ts` and `codexUsage.ts` directories).

use std::collections::HashMap;
use std::os::unix::fs::MetadataExt;

use serde_json::{Map, Value, json};

use super::record::Provider;
use crate::provider::pi_launch;
use crate::workspace::paths::{expand_home, home_dir, join, resolve};

/// A built-in driver with a usage reader, in `BUILT_IN_USAGE_DRIVERS` order.
pub struct Driver {
    pub kind: &'static str,
    pub provider: &'static str,
    transcripts: Option<Provider>,
}

pub const DRIVERS: [Driver; 7] = [
    Driver {
        kind: "claudeAgent",
        provider: "claude",
        transcripts: Some(Provider::Claude),
    },
    Driver {
        kind: "codex",
        provider: "codex",
        transcripts: Some(Provider::Codex),
    },
    Driver {
        kind: "pi",
        provider: "pi",
        transcripts: Some(Provider::Pi),
    },
    Driver {
        kind: "opencode",
        provider: "opencode",
        transcripts: None,
    },
    Driver {
        kind: "muse",
        provider: "muse",
        transcripts: Some(Provider::Muse),
    },
    Driver {
        kind: "antigravity",
        provider: "antigravity",
        transcripts: None,
    },
    Driver {
        kind: "cursor",
        provider: "cursor",
        transcripts: None,
    },
];

const DEFAULT_DISABLED: [&str; 7] = [
    "cursor",
    "fx",
    "kiro",
    "muse",
    "pi",
    "opencode",
    "antigravity",
];

fn config_enabled_flag(config: Option<&Value>) -> Option<bool> {
    config?.as_object()?.get("enabled")?.as_bool()
}

/// `resolveProviderInstanceEnabled`.
pub(in crate::host) fn instance_enabled(
    driver: &str,
    enabled: Option<bool>,
    config: Option<&Value>,
) -> bool {
    if driver == "grok" {
        return false;
    }
    let from_config = config_enabled_flag(config);
    if enabled == Some(false) || from_config == Some(false) {
        return false;
    }
    enabled
        .or(from_config)
        .unwrap_or(!DEFAULT_DISABLED.contains(&driver))
}

#[derive(Debug)]
pub struct Instance {
    pub id: String,
    pub config: Option<Value>,
    pub environment: HashMap<String, String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Allowed,
    Unasked,
}

/// Enabled instances of a driver that the user allowed (or has not answered for yet); the
/// default instance stands in when settings have no entry for it.
pub fn instances(settings: &Map<String, Value>, driver: &Driver, access: Access) -> Vec<Instance> {
    let empty = Map::new();
    let configured = settings
        .get("providerInstances")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let mut entries: Vec<(&str, Value)> = configured
        .iter()
        .filter(|(_, instance)| instance.get("driver").and_then(Value::as_str) == Some(driver.kind))
        .map(|(id, instance)| (id.as_str(), instance.clone()))
        .collect();
    if !configured.contains_key(driver.kind) {
        entries.push((driver.kind, json!({"driver": driver.kind})));
    }
    entries
        .into_iter()
        .filter(|(_, instance)| {
            let enabled = instance.get("enabled").and_then(Value::as_bool);
            let usage_access = instance.get("usageAccess").and_then(Value::as_str);
            instance_enabled(driver.kind, enabled, instance.get("config"))
                && match access {
                    Access::Allowed => usage_access == Some("allowed"),
                    Access::Unasked => usage_access.is_none(),
                }
        })
        .map(|(id, instance)| Instance {
            id: id.to_owned(),
            environment: merged_environment(instance.get("environment")),
            config: instance.get("config").cloned(),
        })
        .collect()
}

const HOME_PATH_VARIABLES: [&str; 3] = ["CODEX_HOME", "CLAUDE_CONFIG_DIR", "GROK_HOME"];

/// The host environment with the instance's variables laid over it; an unresolved secret
/// reference unsets its name.
pub(in crate::host) fn merged_environment(variables: Option<&Value>) -> HashMap<String, String> {
    let mut environment: HashMap<String, String> = std::env::vars().collect();
    for variable in variables.and_then(Value::as_array).into_iter().flatten() {
        let Some(name) = variable.get("name").and_then(Value::as_str) else {
            continue;
        };
        match variable.get("value").and_then(Value::as_str) {
            Some(value) if HOME_PATH_VARIABLES.contains(&name) => {
                environment.insert(name.to_owned(), expand_home(value));
            }
            Some(value) => {
                environment.insert(name.to_owned(), value.to_owned());
            }
            None => {
                environment.remove(name);
            }
        }
    }
    environment
}

fn trimmed_setting(config: &Value, key: &str) -> Result<String, ()> {
    match config.get(key) {
        None => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.trim().to_owned()),
        Some(_) => Err(()),
    }
}

/// The transcript folder an instance reads, or none when its stored config does not decode.
fn transcript_dir(provider: Provider, instance: &Instance) -> Option<String> {
    let empty = json!({});
    let config = instance.config.as_ref().unwrap_or(&empty);
    if !config.is_object() {
        return None;
    }
    let env = |name: &str| {
        instance
            .environment
            .get(name)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
    };
    match provider {
        Provider::Claude => {
            let configured = trimmed_setting(config, "homePath").ok()?;
            let home = if configured.is_empty() {
                env("CLAUDE_CONFIG_DIR").unwrap_or_else(|| join(&[&home_dir(), ".claude"]))
            } else {
                expand_home(&configured)
            };
            Some(resolve(&[&home, "projects"]))
        }
        // What Muse and OpenCode read depends on more than the settings.
        Provider::Muse | Provider::OpenCode => None,
        Provider::Pi => Some(pi_sessions_dir(instance)),
        Provider::Codex => {
            let mut home_path = trimmed_setting(config, "homePath").ok()?;
            trimmed_setting(config, "shadowHomePath").ok()?;
            let managed = match config.get("setupMode") {
                None => false,
                Some(Value::String(mode)) if mode == "managed" => true,
                Some(Value::String(mode)) if mode == "existing" => false,
                Some(_) => return None,
            };
            if !managed
                && home_path.is_empty()
                && let Some(home) = env("CODEX_HOME")
            {
                home_path = home;
            }
            let shared = if home_path.is_empty() {
                join(&[&home_dir(), ".codex"])
            } else {
                resolve(&[&expand_home(&home_path)])
            };
            Some(resolve(&[&shared, "sessions"]))
        }
    }
}

fn pi_home(instance: &Instance) -> String {
    let home = instance.environment.get("HOME");
    home.filter(|home| !home.is_empty())
        .cloned()
        .unwrap_or_else(home_dir)
}

fn expand_in(home: &str, value: &str) -> String {
    if value == "~" {
        home.to_owned()
    } else if let Some(rest) = value.strip_prefix("~/") {
        join(&[home, rest])
    } else {
        value.to_owned()
    }
}

/// `piLaunchSessionDir`: the folder the instance's launch arguments send T3's sessions to. Those
/// of a terminal stay where Pi keeps its own.
fn pi_launch_dir(instance: &Instance) -> Option<String> {
    let launch = instance.config.as_ref()?["launchArgs"].as_str()?;
    let args = pi_launch::resolve_launch_args(launch).ok()?;
    let (mut found, mut index) = (None, 0);
    while index < args.len() {
        if pi_launch::WITH_VALUES.contains(&args[index].as_str()) {
            if args[index] == "--session-dir" {
                found = args.get(index + 1).filter(|dir| !dir.is_empty());
            }
            index += 1;
        }
        index += 1;
    }
    let dir = expand_in(&pi_home(instance), found?);
    crate::workspace::paths::is_absolute(&dir).then(|| resolve(&[&dir]))
}

/// Where Pi keeps session files for an instance, matching Pi's own lookup (`resolvePiSessionsDir`).
pub(in crate::host) fn pi_sessions_dir(instance: &Instance) -> String {
    let home = pi_home(instance);
    let expand = |value: &str| expand_in(&home, value);
    let env = |name: &str| {
        instance
            .environment
            .get(name)
            .filter(|value| !value.is_empty())
    };
    if let Some(dir) = env("PI_CODING_AGENT_SESSION_DIR") {
        return resolve(&[&expand(dir)]);
    }
    let agent_dir = resolve(&[&env("PI_CODING_AGENT_DIR")
        .map_or_else(|| join(&[&home, ".pi", "agent"]), |dir| expand(dir))]);
    let configured = std::fs::read_to_string(join(&[&agent_dir, "settings.json"]))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|settings| settings.get("sessionDir")?.as_str().map(expand))
        .filter(|dir| !dir.is_empty() && crate::workspace::paths::is_absolute(dir));
    match configured {
        Some(dir) => resolve(&[&dir]),
        None => join(&[&agent_dir, "sessions"]),
    }
}

pub struct Dir {
    pub provider: Provider,
    pub dir: String,
    pub volume_id: String,
}

/// A folder under its real path, unless `dirs` has it already.
fn add_dir(dirs: &mut Vec<Dir>, provider: Provider, directory: String) {
    let dir = std::fs::canonicalize(&directory)
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
        .unwrap_or(directory);
    if dirs
        .iter()
        .any(|seen| seen.provider == provider && seen.dir == dir)
    {
        return;
    }
    let volume_id = std::fs::metadata(&dir)
        .map(|meta| format!("{}:{}", meta.dev(), meta.ino()))
        .unwrap_or_default();
    dirs.push(Dir {
        provider,
        dir,
        volume_id,
    });
}

/// Transcript folders to scan. Muse's come from outside, since only its CLI knows them.
pub fn transcript_dirs(settings: &Map<String, Value>, muse_dirs: &[String]) -> Vec<Dir> {
    let mut dirs: Vec<Dir> = Vec::new();
    for driver in &DRIVERS {
        match driver.transcripts {
            None => {}
            Some(Provider::Muse) => {
                for dir in muse_dirs {
                    add_dir(&mut dirs, Provider::Muse, dir.clone());
                }
            }
            Some(provider) => {
                for instance in instances(settings, driver, Access::Allowed) {
                    if provider == Provider::Pi
                        && let Some(dir) = pi_launch_dir(&instance)
                    {
                        add_dir(&mut dirs, provider, dir);
                    }
                    if let Some(dir) = transcript_dir(provider, &instance) {
                        add_dir(&mut dirs, provider, dir);
                    }
                }
            }
        }
    }
    dirs
}

fn allowed(settings: &Map<String, Value>, kind: &str) -> Vec<Instance> {
    DRIVERS
        .iter()
        .find(|driver| driver.kind == kind)
        .map(|driver| instances(settings, driver, Access::Allowed))
        .unwrap_or_default()
}

pub fn muse_instances(settings: &Map<String, Value>) -> Vec<Instance> {
    allowed(settings, "muse")
}

pub fn opencode_dirs(settings: &Map<String, Value>) -> Vec<Dir> {
    let mut dirs = Vec::new();
    for instance in allowed(settings, "opencode") {
        for dir in super::opencode::data_dirs(&instance) {
            add_dir(&mut dirs, Provider::OpenCode, dir);
        }
    }
    dirs
}

/// Enabled instances nobody has answered for yet. Finding a folder only resolves paths.
pub fn access_requests(settings: &Map<String, Value>) -> Vec<Value> {
    let mut requests = Vec::new();
    for driver in &DRIVERS {
        for instance in instances(settings, driver, Access::Unasked) {
            let paths: Vec<String> = match driver.kind {
                "pi" => pi_launch_dir(&instance)
                    .into_iter()
                    .chain([pi_sessions_dir(&instance)])
                    .collect(),
                _ => driver
                    .transcripts
                    .and_then(|provider| transcript_dir(provider, &instance))
                    .into_iter()
                    .collect(),
            };
            requests.push(json!({
                "instanceId": instance.id,
                "driver": driver.kind,
                "provider": driver.provider,
                "paths": paths,
            }));
        }
    }
    requests
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(value: Value) -> Map<String, Value> {
        value.as_object().cloned().expect("object")
    }

    #[test]
    fn only_allowed_enabled_instances_are_read() {
        let settings = settings(json!({"providerInstances": {
            "claudeAgent": {"driver": "claudeAgent", "usageAccess": "allowed"},
            "codex": {"driver": "codex", "enabled": false, "usageAccess": "allowed"},
            "work": {"driver": "claudeAgent", "usageAccess": "denied"},
        }}));
        let claude = instances(&settings, &DRIVERS[0], Access::Allowed);
        assert_eq!(claude.len(), 1);
        assert_eq!(claude[0].id, "claudeAgent");
        assert!(instances(&settings, &DRIVERS[1], Access::Allowed).is_empty());
        assert!(instances(&settings, &DRIVERS[1], Access::Unasked).is_empty());
    }

    #[test]
    fn default_instances_without_an_answer_are_access_requests() {
        let settings = settings(json!({"providerInstances": {}}));
        let requests = access_requests(&settings);
        let drivers: Vec<_> = requests
            .iter()
            .map(|request| request["driver"].as_str().expect("driver").to_owned())
            .collect();
        assert_eq!(drivers, ["claudeAgent", "codex"]);
        assert!(
            requests[0]["paths"][0]
                .as_str()
                .expect("path")
                .ends_with("/projects")
        );
        assert!(
            requests[1]["paths"][0]
                .as_str()
                .expect("path")
                .ends_with("/sessions")
        );
    }

    #[test]
    fn homes_come_from_config_then_environment() {
        let instance = |config: Value, environment: &[(&str, &str)]| Instance {
            id: "x".into(),
            config: Some(config),
            environment: environment
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        };
        let claude = instance(json!({}), &[("CLAUDE_CONFIG_DIR", " /srv/claude ")]);
        assert_eq!(
            transcript_dir(Provider::Claude, &claude).as_deref(),
            Some("/srv/claude/projects")
        );
        let configured = instance(
            json!({"homePath": "/opt/c"}),
            &[("CLAUDE_CONFIG_DIR", "/srv/claude")],
        );
        assert_eq!(
            transcript_dir(Provider::Claude, &configured).as_deref(),
            Some("/opt/c/projects")
        );
        let codex = instance(json!({}), &[("CODEX_HOME", "/srv/codex")]);
        assert_eq!(
            transcript_dir(Provider::Codex, &codex).as_deref(),
            Some("/srv/codex/sessions")
        );
        let managed = instance(
            json!({"setupMode": "managed"}),
            &[("CODEX_HOME", "/srv/codex")],
        );
        assert!(
            transcript_dir(Provider::Codex, &managed)
                .expect("dir")
                .ends_with("/.codex/sessions")
        );
        assert!(transcript_dir(Provider::Codex, &instance(json!({"homePath": 3}), &[])).is_none());
    }
}
