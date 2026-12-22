//! `policy/managedSettings.ts`: how a policy's `settings` shape the server's settings. Policy
//! values are never written to the user's settings file: defaults fill keys the file leaves out,
//! and locks are laid over the result on every read, so removing the policy brings the user's own
//! settings back.

use serde_json::{Map, Value, json};

use super::settings::{defaults, is_atomic};
use super::settings_patch::with_idle_compaction;
use super::settings_schema::{self, canonical_numbers, same_json};
use super::settings_secrets::{self, SlotValue};
use crate::mcp::tools::access::runtime_mode_above;

/// Per-project stores; a lock on the top-level key reaches every project.
const UNMANAGEABLE_KEYS: [&str; 4] = [
    "projectSettingsOverrides",
    "projectAgentBrowserAccessOverrides",
    "projectAutoPullOverrides",
    "projectScriptOverrides",
];
/// Settings another one overrides when it is set, so a lock on the first alone would not hold.
const OVERRIDDEN_BY: [(&str, &str); 1] = [("storageCleanup.worktree", "worktreeCleanup")];

#[derive(Debug, Clone)]
struct Entry {
    path: String,
    segments: Vec<String>,
    value: Value,
}

/// `ManagedSettings`.
#[derive(Debug, Clone)]
pub struct ManagedSettings {
    defaults: Vec<Entry>,
    locks: Vec<Entry>,
    max_runtime_mode: Option<String>,
    /// Built-in defaults with the policy's applied; the settings file omits values equal to these.
    pub built_in: Map<String, Value>,
}

fn get<'a, S: AsRef<str>>(tree: &'a Value, segments: &[S]) -> Option<&'a Value> {
    segments.iter().try_fold(tree, |current, segment| {
        current.as_object()?.get(segment.as_ref())
    })
}

/// `setPath`: objects missing on the way are made; `None` removes the last key.
fn set(tree: &mut Value, segments: &[String], value: Option<Value>) {
    let Some((head, rest)) = segments.split_first() else {
        *tree = value.unwrap_or(Value::Null);
        return;
    };
    if !tree.is_object() {
        *tree = json!({});
    }
    let Some(record) = tree.as_object_mut() else {
        return;
    };
    if value.is_none() && rest.is_empty() {
        record.shift_remove(head);
        return;
    }
    set(
        record.entry(head.clone()).or_insert_with(|| json!({})),
        rest,
        value,
    );
}

/// `fillMissing`: fills keys `target` lacks, recursing into objects both sides hold.
fn fill_missing(target: &mut Map<String, Value>, defaults: &Map<String, Value>) {
    for (key, value) in defaults {
        match (target.get_mut(key), value) {
            (Some(Value::Object(inner)), Value::Object(fallback)) => fill_missing(inner, fallback),
            (Some(_), _) => {}
            (None, _) => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

/// `matchesLock`: `value` agrees with a lock on every key it holds; patches carry only some.
fn matches_lock(value: &Value, lock: Option<&Value>) -> bool {
    match (value, lock) {
        (Value::Object(value), Some(Value::Object(lock))) => value
            .iter()
            .all(|(key, child)| matches_lock(child, lock.get(key))),
        (_, Some(lock)) => same_json(value, lock),
        (_, None) => false,
    }
}

/// `addsKeys`: `value` holds a key `existing` does not, at any depth.
fn adds_keys(existing: &Value, value: &Value) -> bool {
    match (existing, value) {
        (Value::Object(existing), Value::Object(value)) => value.iter().any(|(key, child)| {
            existing
                .get(key)
                .is_none_or(|current| adds_keys(current, child))
        }),
        _ => false,
    }
}

/// `lockTargets`: a locked path at the top level and in each project's overrides of it.
fn lock_targets(tree: &Value, entry: &Entry) -> Vec<Vec<String>> {
    let head = &entry.segments[0];
    let mut targets = vec![entry.segments.clone()];
    if settings_schema::is_project_key(head)
        && let Some(projects) = tree
            .get("projectSettingsOverrides")
            .and_then(Value::as_object)
    {
        targets.extend(
            projects
                .iter()
                .filter(|(_, overrides)| overrides.get(head).is_some())
                .map(|(project, _)| {
                    let mut target = vec!["projectSettingsOverrides".to_owned(), project.clone()];
                    target.extend(entry.segments.iter().cloned());
                    target
                }),
        );
    }
    targets
}

fn head_problem(path: &str, head: &str) -> Option<String> {
    match head {
        "observability" => Some(format!(
            "\"{path}\" is resolved at startup from each user's environment, settings file and desktop bootstrap input, which a policy cannot override"
        )),
        "compactIdleThreads" => Some(
            "\"compactIdleThreads\" follows \"idleCompaction\"; manage \"idleCompaction\" instead"
                .into(),
        ),
        _ if UNMANAGEABLE_KEYS.contains(&head) || settings_schema::field(head).is_none() => Some(
            format!("\"{path}\" is not a setting this version can manage"),
        ),
        _ => None,
    }
}

/// A lock another setting, or another field of the same provider instance, would get around.
fn lock_problem(lock: &Entry, locks: &[Entry]) -> Option<String> {
    let path = &lock.path;
    if let Some((_, by)) = OVERRIDDEN_BY.iter().find(|(overridden, by)| {
        (path.starts_with(overridden) || overridden.starts_with(&format!("{path}.")))
            && !locks.iter().any(|other| other.path == *by)
    }) {
        return Some(format!(
            "\"{path}\" can be overridden by \"{by}\"; lock \"{by}\" too"
        ));
    }
    match lock.segments.as_slice() {
        [head, instance, _, ..] if head == "providerInstances" => Some(format!(
            "\"{path}\" is one field of a provider instance whose fields override each other; lock \"providerInstances.{instance}\" as a whole, or pin fields with limits.providers.instances"
        )),
        _ => None,
    }
}

/// Every managed setting in `tree` as Node's schema decodes it; `None` when one is refused.
fn decode<'a>(tree: &Value, heads: impl Iterator<Item = &'a str>) -> Option<Value> {
    let mut decoded = tree.clone();
    for head in heads {
        if let Some(value) = tree.get(head) {
            let value = settings_schema::decode_field(settings_schema::field(head)?, value).ok()?;
            set(&mut decoded, &[head.to_owned()], value);
        }
    }
    Some(decoded)
}

impl ManagedSettings {
    /// `makeManagedSettings`: the overlay for a policy's `settings`, or why this server cannot
    /// apply them.
    pub fn new(
        settings: Option<&Map<String, Value>>,
        max_runtime_mode: Option<&str>,
    ) -> Result<Self, String> {
        let mut managed_defaults = Vec::new();
        let mut locks = Vec::new();
        for (path, setting) in settings.into_iter().flatten() {
            let segments: Vec<String> = path.split('.').map(str::to_owned).collect();
            if segments.iter().any(String::is_empty) {
                return Err(format!("\"{path}\" is not a settings path"));
            }
            if let Some(problem) = head_problem(path, &segments[0]) {
                return Err(problem);
            }
            let entry = Entry {
                path: path.clone(),
                segments,
                value: canonical_numbers(&setting["value"]),
            };
            if setting["locked"] == true {
                locks.push(entry);
            } else {
                managed_defaults.push(entry);
            }
        }
        if let Some(problem) = locks.iter().find_map(|lock| lock_problem(lock, &locks)) {
            return Err(problem);
        }
        let mut built_in = Value::Object(defaults().clone());
        let all = || managed_defaults.iter().chain(&locks);
        let heads = || all().map(|entry| entry.segments[0].as_str());
        // A user's stored null would leave a nested lock building a partial object.
        if let Some(entry) = all().find(|entry| {
            (1..entry.segments.len()).any(|length| {
                let mut nulled = built_in.clone();
                set(&mut nulled, &entry.segments[..length], Some(Value::Null));
                decode(&nulled, std::iter::once(entry.segments[0].as_str())).is_some()
            })
        }) {
            return Err(format!(
                "\"{}\" is inside a setting that can be empty; manage \"{}\" as a whole",
                entry.path, entry.segments[0]
            ));
        }
        let mut applied = built_in.clone();
        for entry in all() {
            set(&mut applied, &entry.segments, Some(entry.value.clone()));
        }
        let decoded = decode(&applied, heads())
            .ok_or_else(|| "a managed setting has a value of the wrong type".to_owned())?;
        if let Some(lost) = all().find(|entry| {
            !get(&decoded, &entry.segments).is_some_and(|value| same_json(value, &entry.value))
        }) {
            return Err(format!(
                "\"{}\" is not a setting this version can manage, or its value is invalid",
                lost.path
            ));
        }
        // A credential would be moved into the user's secret store, where it outlives the policy.
        let mut holds_credential = false;
        if let Value::Object(mut decoded) = decoded.clone() {
            settings_secrets::map_secrets(&mut decoded, &mut |slot| {
                holds_credential |= slot.sensitive && !slot.redacted && !slot.value.is_empty();
                SlotValue {
                    value: slot.value.clone(),
                    redacted: slot.redacted,
                }
            });
        }
        if holds_credential {
            return Err("a managed setting holds a credential, which every user can read in the policy; deploy credentials another way".into());
        }
        // An entry a default adds to a record would come back each time the user removed it.
        if let Some(entry) = managed_defaults.iter().find(|entry| {
            get(&built_in, &entry.segments).map_or(entry.segments.len() > 1, |existing| {
                adds_keys(existing, &entry.value)
            })
        }) {
            return Err(format!(
                "\"{}\" adds entries users could not remove; lock it instead",
                entry.path
            ));
        }
        if all().any(|entry| entry.path == "defaultRuntimeMode")
            && max_runtime_mode.is_some_and(|ceiling| {
                runtime_mode_above(
                    decoded["defaultRuntimeMode"].as_str().unwrap_or_default(),
                    ceiling,
                )
            })
        {
            return Err("\"defaultRuntimeMode\" is above \"limits.maxRuntimeMode\"".into());
        }
        for entry in &managed_defaults {
            set(&mut built_in, &entry.segments, Some(entry.value.clone()));
        }
        let mut built_in = match built_in {
            Value::Object(built_in) => built_in,
            _ => Map::new(),
        };
        if let Some(mode) = built_in.get("idleCompaction").cloned() {
            with_idle_compaction(&mut built_in, mode);
        }
        Ok(Self {
            defaults: managed_defaults,
            locks,
            max_runtime_mode: max_runtime_mode.map(str::to_owned),
            built_in,
        })
    }

    pub fn locked_paths(&self) -> Vec<&str> {
        self.locks.iter().map(|lock| lock.path.as_str()).collect()
    }

    /// `withDefaults`: fills the policy's defaults into a parsed settings file.
    pub fn with_defaults(&self, stored: &mut Map<String, Value>) {
        // A file from before `idleCompaction` holds the user's choice in the key it replaced.
        let legacy_choice =
            stored.contains_key("compactIdleThreads") && !stored.contains_key("idleCompaction");
        let mut tree = json!({});
        for entry in &self.defaults {
            if !(legacy_choice && entry.segments[0] == "idleCompaction") {
                set(&mut tree, &entry.segments, Some(entry.value.clone()));
            }
        }
        if let Value::Object(tree) = &tree {
            fill_missing(stored, tree);
        }
    }

    /// `applyLocks`, over full settings or the sparse form: locked values, also inside each
    /// project's overrides, and default runtime modes lowered to the ceiling.
    pub fn apply_locks(&self, settings: &mut Map<String, Value>) {
        if !self.locks.is_empty() {
            let mut tree = Value::Object(std::mem::take(settings));
            for lock in &self.locks {
                for target in lock_targets(&tree, lock) {
                    set(&mut tree, &target, Some(lock.value.clone()));
                }
            }
            if let Value::Object(tree) = tree {
                *settings = tree;
            }
            normalize_project_overrides(settings);
            if self.locks.iter().any(|lock| lock.path == "idleCompaction")
                && let Some(mode) = settings.get("idleCompaction").cloned()
            {
                with_idle_compaction(settings, mode);
            }
        }
        if let Some(ceiling) = &self.max_runtime_mode {
            clamp_default_runtime_modes(settings, ceiling);
        }
    }

    /// `vetWrite`: the settings to store for a write from `current` to `next`, or the locked path
    /// it tries to move. The user's stored values at locked paths stay, so a client re-sending
    /// the locked value does not overwrite what applies once the policy is gone.
    pub fn vet_write(
        &self,
        current: &Map<String, Value>,
        next: Map<String, Value>,
        patch: &Map<String, Value>,
    ) -> Result<Map<String, Value>, String> {
        if self.locks.is_empty() {
            return Ok(next);
        }
        let before = Value::Object(current.clone());
        let mut after = Value::Object(next);
        let patch = Value::Object(patch.clone());
        let moved = self.locks.iter().find(|lock| {
            lock_targets(&patch, lock).iter().any(|target| {
                get(&patch, target).is_some_and(|value| !matches_lock(value, Some(&lock.value)))
            }) || lock_targets(&after, lock).iter().any(|target| {
                get(&after, target).is_some_and(|value| {
                    !get(&before, target).is_some_and(|previous| same_json(value, previous))
                        && !matches_lock(value, Some(&lock.value))
                })
            })
        });
        if let Some(lock) = moved {
            return Err(lock.path.clone());
        }
        for lock in &self.locks {
            for target in lock_targets(&after, lock) {
                // A parent the write adds holds the locked value already; removing only the
                // locked key inside it would leave a partial object.
                let added =
                    (1..target.len()).any(|length| get(&before, &target[..length]).is_none());
                if !added {
                    set(&mut after, &target, get(&before, &target).cloned());
                }
            }
        }
        match after {
            Value::Object(after) => Ok(after),
            _ => Ok(Map::new()),
        }
    }

    /// `keepStored`: puts back into a stripped settings file the values the file already held at
    /// or under defaulted paths; equal to the policy's default, they are still the user's choice.
    pub fn keep_stored(
        &self,
        stripped: &mut Value,
        settings: &Map<String, Value>,
        read_stored: impl FnOnce() -> Option<Value>,
    ) {
        if self.defaults.is_empty() {
            return;
        }
        let Some(stored) = read_stored() else {
            return;
        };
        let settings = Value::Object(settings.clone());
        for entry in &self.defaults {
            let cut = entry
                .segments
                .iter()
                .position(|segment| is_atomic(segment))
                .map_or(entry.segments.len(), |index| index + 1);
            restore(stripped, &settings, &stored, &entry.segments[..cut]);
        }
        if self
            .defaults
            .iter()
            .any(|entry| entry.path == "idleCompaction")
        {
            restore(
                stripped,
                &settings,
                &stored,
                &["compactIdleThreads".to_owned()],
            );
        }
    }
}

fn restore(stripped: &mut Value, settings: &Value, stored: &Value, segments: &[String]) {
    let Some(previous) = get(stored, segments) else {
        return;
    };
    if let Value::Object(entries) = previous
        && !segments.last().is_some_and(|last| is_atomic(last))
    {
        for key in entries.keys() {
            let mut inner = segments.to_vec();
            inner.push(key.clone());
            restore(stripped, settings, stored, &inner);
        }
        return;
    }
    if get(stripped, segments).is_none()
        && let Some(value) = get(settings, segments)
        && same_json(previous, value)
    {
        set(stripped, segments, Some(value.clone()));
    }
}

/// What decoding drops from a lock laid over a project's overrides: they only switch provider
/// instances on or off, and have no null submodule choice.
fn normalize_project_overrides(settings: &mut Map<String, Value>) {
    let projects = settings
        .get_mut("projectSettingsOverrides")
        .and_then(Value::as_object_mut);
    for overrides in projects.into_iter().flat_map(|all| all.values_mut()) {
        if overrides["worktreeSubmodules"].is_null()
            && let Some(overrides) = overrides.as_object_mut()
        {
            overrides.shift_remove("worktreeSubmodules");
        }
        if let Some(Value::Object(instances)) = overrides.get_mut("providerInstances") {
            for instance in instances.values_mut().filter_map(Value::as_object_mut) {
                instance.retain(|key, _| key == "enabled");
            }
        }
    }
}

/// `clampDefaultRuntimeModes`: a default above the ceiling would have every new thread refused.
fn clamp_default_runtime_modes(settings: &mut Map<String, Value>, ceiling: &str) {
    let above = |mode: Option<&Value>| {
        mode.and_then(Value::as_str)
            .is_some_and(|mode| runtime_mode_above(mode, ceiling))
    };
    let default = settings
        .get("defaultRuntimeMode")
        .or_else(|| defaults().get("defaultRuntimeMode"));
    if above(default) {
        settings.insert("defaultRuntimeMode".into(), json!(ceiling));
    }
    if let Some(Value::Object(projects)) = settings.get_mut("projectSettingsOverrides") {
        for overrides in projects.values_mut() {
            if above(overrides.get("defaultRuntimeMode")) {
                overrides["defaultRuntimeMode"] = json!(ceiling);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    /// The policy's values must never replace the user's own in the file, or removing the policy
    /// would not bring them back.
    #[test]
    fn a_write_under_a_policy_keeps_the_users_own_values() {
        let policy = map(json!({
            "defaultAutoPull": {"value": true, "locked": true},
            "branchNamePrefix": {"value": "corp", "locked": false},
        }));
        let managed = ManagedSettings::new(Some(&policy), None).unwrap();
        let current = map(json!({"defaultAutoPull": false, "branchNamePrefix": "corp"}));
        let mut shown = current.clone();
        managed.apply_locks(&mut shown);
        assert_eq!(shown["defaultAutoPull"], true);

        // A client saving what it was shown, with one change of its own.
        let mut next = shown.clone();
        next.insert("defaultTheme".into(), json!("mine"));
        let stored = managed.vet_write(&current, next, &shown).unwrap();
        assert_eq!(stored["defaultAutoPull"], false);
        assert_eq!(stored["defaultTheme"], "mine");
        // The user's own choice of the policy's default stays in the file, though it is stripped.
        let mut file = json!({"defaultTheme": "mine"});
        managed.keep_stored(&mut file, &stored, || {
            Some(json!({"branchNamePrefix": "corp"}))
        });
        assert_eq!(file["branchNamePrefix"], "corp");

        let moved = map(json!({"defaultAutoPull": false}));
        assert_eq!(
            managed.vet_write(&current, current.clone(), &moved),
            Err("defaultAutoPull".to_owned())
        );
    }
}
