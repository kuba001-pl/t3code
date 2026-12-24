//! The ids a backend such as Bedrock or a gateway takes for Claude's models
//! (`ClaudeCodeModelRoutes.ts`): the last check's model list names them. A turn uses them only
//! where its folder resolves the same model settings as the check's did, because project settings
//! can point an alias at another model.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::watch;

use super::claude_catalog::Scope;
use super::claude_launch::local_settings_directory;

/// Leaves room for the version and capability checks before the first turn goes without.
const FIRST_CHECK_WAIT: Duration = Duration::from_secs(120);
/// Env names that pick the backend, its region, or the model a family alias resolves to.
const ENV_PREFIXES: [&str; 5] = [
    "ANTHROPIC_",
    "CLAUDE_CODE_USE_",
    "AWS_",
    "CLOUD_ML_",
    "VERTEX_",
];

/// `claudeModelSettingsKey`: equal keys resolve model ids the same way.
#[derive(Clone, Debug, Default, PartialEq)]
struct SettingsKey {
    available: Option<Vec<String>>,
    overrides: BTreeMap<String, String>,
    env: BTreeMap<String, String>,
}

impl SettingsKey {
    /// Applies one settings file over those before it, as Claude Code merges them. It ignores a
    /// file with a value of the wrong type.
    fn read(&mut self, settings: &Map<String, Value>) {
        let texts = |key: &str| match settings.get(key) {
            None => Some(Vec::new()),
            Some(value) => {
                let entries = value.as_object()?.iter();
                Some(entries.map(|(name, value)| (name.clone(), value)).collect())
            }
        };
        let available = match settings.get("availableModels") {
            None => None,
            Some(Value::Array(models)) => {
                let models = models.iter().map(|model| model.as_str().map(str::to_owned));
                let Some(models) = models.collect::<Option<Vec<String>>>() else {
                    return;
                };
                Some(models)
            }
            Some(_) => return,
        };
        let (Some(env), Some(overrides)) = (texts("env"), texts("modelOverrides")) else {
            return;
        };
        if overrides.iter().any(|(_, value)| !value.is_string()) {
            return;
        }
        if let Some(available) = available {
            let known = self.available.get_or_insert_default();
            for model in available {
                if !known.contains(&model) {
                    known.push(model);
                }
            }
        }
        let text = |value: &Value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        self.overrides.extend(
            overrides
                .into_iter()
                .map(|(name, value)| (name, text(value))),
        );
        self.env.extend(
            env.into_iter()
                .filter(|(name, _)| ENV_PREFIXES.iter().any(|prefix| name.starts_with(prefix)))
                .map(|(name, value)| (name, text(value))),
        );
    }

    fn read_file(&mut self, path: &Path) {
        let settings = std::fs::read_to_string(path).ok().and_then(|text| {
            serde_json::from_str::<Map<String, Value>>(text.trim_start_matches('\u{feff}')).ok()
        });
        if let Some(settings) = settings {
            self.read(&settings);
        }
    }

    /// `resolveClaudeModelSettingsKey`. The SDK reads the local file from the folder, Claude Code
    /// from the main checkout's root; `None` when that root file touches model settings.
    fn of(user: Option<&Path>, cwd: &Path) -> Option<Self> {
        const LOCAL: &str = ".claude/settings.local.json";
        let root = local_settings_directory(cwd);
        if root != cwd {
            let mut local = Self::default();
            local.read_file(&root.join(LOCAL));
            if local != Self::default() {
                return None;
            }
        }
        let mut key = Self::default();
        if let Some(user) = user {
            key.read_file(user);
        }
        key.read_file(&cwd.join(".claude/settings.json"));
        key.read_file(&cwd.join(LOCAL));
        key.read_file(&super::claude_modes::managed_settings());
        Some(key)
    }
}

struct Instance {
    checked: watch::Sender<bool>,
    /// The id Claude Code lists and the one it stands for, from the last check that answered.
    reported: Vec<(String, String)>,
    key: Option<SettingsKey>,
}

impl Default for Instance {
    fn default() -> Self {
        Self {
            checked: watch::channel(false).0,
            reported: Vec::new(),
            key: None,
        }
    }
}

static INSTANCES: LazyLock<Mutex<HashMap<String, Instance>>> = LazyLock::new(Mutex::default);

fn on_instance<T>(instance_id: &str, work: impl FnOnce(&mut Instance) -> T) -> T {
    work(
        super::lock(&INSTANCES)
            .entry(instance_id.to_owned())
            .or_default(),
    )
}

/// The user's own settings file, which the SDK reads from this server's Claude home: an instance
/// with a home of its own has none.
fn user_settings(instance: &Value) -> Option<PathBuf> {
    let host = std::env::var("CLAUDE_CONFIG_DIR").ok();
    let has_home = instance["config"]["homePath"]
        .as_str()
        .is_some_and(|path| !path.trim().is_empty());
    let own = super::acp_flavor::instance_env(instance)
        .into_iter()
        .rev()
        .find(|(name, _)| name == "CLAUDE_CONFIG_DIR")
        .map(|(_, dir)| dir);
    if has_home || (own.is_some() && own != host) {
        return None;
    }
    let home = match host.filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".claude"),
    };
    Some(home.join("settings.json"))
}

/// The models a check in `cwd` listed.
pub(super) fn record(instance_id: &str, instance: &Value, cwd: &Path, listed: &[Value]) {
    let reported = listed.iter().filter_map(|model| {
        let value = model["value"].as_str()?;
        let stands_for = model["resolvedModel"].as_str().unwrap_or(value);
        Some((value.to_owned(), stands_for.to_owned()))
    });
    let (reported, key) = (
        reported.collect(),
        SettingsKey::of(user_settings(instance).as_deref(), cwd),
    );
    on_instance(instance_id, |known| {
        known.reported = reported;
        known.key = key;
    });
}

/// Releases the turns that wait for the first check, however that one ends.
pub(super) struct Check(String);

impl Check {
    pub(super) fn of(instance_id: &str) -> Self {
        Self(instance_id.to_owned())
    }
}

impl Drop for Check {
    fn drop(&mut self) {
        on_instance(&self.0, |known| known.checked.send_replace(true));
    }
}

/// A rebuilt instance waits for a check of its own.
pub(super) fn forget(instance_id: &str) {
    super::lock(&INSTANCES).remove(instance_id);
}

/// The model catalogue a turn in `cwd` uses, with the ids its backend takes.
pub(super) async fn scope(
    instance_id: &str,
    instance: &Value,
    cwd: &Path,
    launch: Option<&Map<String, Value>>,
) -> Arc<Scope> {
    let mut scope = Scope::of(&instance["config"]);
    let mut checked = on_instance(instance_id, |known| known.checked.subscribe());
    let waited = tokio::time::timeout(FIRST_CHECK_WAIT, checked.wait_for(|checked| *checked)).await;
    if waited.is_err() {
        // An expired wait counts as a check, so later turns do not wait again.
        drop(Check::of(instance_id));
    }
    let mut own = SettingsKey::default();
    if let Some(launch) = launch {
        own.read(launch);
    }
    let (reported, key) = on_instance(instance_id, |known| {
        (known.reported.clone(), known.key.clone())
    });
    if own == SettingsKey::default()
        && let Some(key) = key
        && scope.route(&reported)
        && SettingsKey::of(user_settings(instance).as_deref(), cwd).as_ref() != Some(&key)
    {
        scope.forget_routes();
    } else if own != SettingsKey::default() {
        scope.forget_routes();
    }
    Arc::new(scope)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn key(files: &[Value]) -> SettingsKey {
        let mut key = SettingsKey::default();
        for file in files {
            key.read(file.as_object().unwrap());
        }
        key
    }

    #[test]
    fn settings_merge_as_claude_code_merges_them() {
        // Recorded from the Agent SDK's `resolveSettings` 0.3.321.
        let merged = key(&[
            json!({"availableModels": ["opus", "sonnet"], "env": {"AWS_A": 1, "AWS_B": "1", "PATH": "x"}, "modelOverrides": {"x": "1"}}),
            json!({"availableModels": ["sonnet", "haiku"], "env": {"AWS_B": "2"}, "modelOverrides": {"x": "2"}}),
            json!({"availableModels": "opus", "env": {"AWS_B": "ignored"}}),
        ]);
        assert_eq!(
            merged,
            key(&[
                json!({"availableModels": ["opus", "sonnet", "haiku"], "env": {"AWS_A": "1", "AWS_B": "2"}, "modelOverrides": {"x": "2"}})
            ])
        );
        assert_ne!(merged, SettingsKey::default());
        assert_eq!(key(&[json!({"model": "opus"})]), SettingsKey::default());
    }
}
