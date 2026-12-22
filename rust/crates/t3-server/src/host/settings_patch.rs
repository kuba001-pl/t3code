//! `applyServerSettingsPatch` (`packages/shared/src/serverSettings.ts`) and the normalization
//! `normalizeServerSettings` runs after it (`apps/server/src/serverSettings.ts`), on settings as
//! encoded JSON (durations are milliseconds). Keys without special handling deep-merge.

use serde_json::{Map, Value, json};

fn is_object(value: &Value) -> bool {
    value.is_object()
}

/// `deepMerge`: objects merge per key, anything else replaces; `undefined` (absent) is skipped.
pub fn deep_merge(current: &Value, patch: &Value) -> Value {
    let (Some(current_map), Some(patch_map)) = (current.as_object(), patch.as_object()) else {
        return patch.clone();
    };
    let mut next = current_map.clone();
    for (key, value) in patch_map {
        let merged = match next.get(key) {
            Some(existing) if is_object(existing) && is_object(value) => {
                deep_merge(existing, value)
            }
            _ => value.clone(),
        };
        next.insert(key.clone(), merged);
    }
    Value::Object(next)
}

/// `mergeSettingsEntries`: per id, `null` removes and anything else replaces.
fn merge_entries(current: Option<&Value>, patch: &Map<String, Value>) -> Value {
    let mut next = current
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for (id, entry) in patch {
        if entry.is_null() {
            next.shift_remove(id);
        } else {
            next.insert(id.clone(), entry.clone());
        }
    }
    Value::Object(next)
}

/// `ProjectSettingsOverrides.fields`.
const PROJECT_OVERRIDE_KEYS: &[&str] = &[
    "worktreeCleanup",
    "defaultModelSelection",
    "defaultRuntimeMode",
    "defaultThreadEnvMode",
    "newWorktreesStartFromOrigin",
    "worktreeSubmodules",
    "defaultAutoPull",
    "defaultProjectScripts",
    "enableAgentBrowserAccess",
    "enableAgentDeviceAccess",
    "textGenerationModelSelection",
    "threadTitleInstructions",
    "sourceControlWriterModelSelection",
    "reviewGuideModelSelection",
    "reviewGuideInstructions",
    "sourceControlWritingStyle",
    "removeAgentCreditsOnMerge",
    "branchNamingMode",
    "branchNamePrefix",
    "branchNameInstructions",
    "pullRequestMergeMethod",
    "sidebarAutoSettleOnMerge",
    "sidebarAutoSettleAfterDays",
    "sidebarAutoSettleKeepPullRequests",
    "continueThreadsAfterServerUpdate",
    "responseStreamingMode",
    "speechProjectCustomWords",
    "providerInstances",
    "mcpServers",
    "disabledSkills",
];

/// `pickOverrideKeys`: the entry's known keys, or (for storage written by a newer build) its
/// unknown ones.
fn pick_override_keys(entry: Option<&Value>, known: bool) -> Map<String, Value> {
    let Some(entry) = entry.and_then(Value::as_object) else {
        return Map::new();
    };
    entry
        .iter()
        .filter(|(key, _)| PROJECT_OVERRIDE_KEYS.contains(&key.as_str()) == known)
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn merge_project_overrides(current: Option<&Value>, patch: &Map<String, Value>) -> Value {
    let current = current
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut next = current.clone();
    for (project_id, entry) in patch {
        if entry.is_null() {
            next.shift_remove(project_id);
            continue;
        }
        let stored = current.get(project_id);
        let mut merged = pick_override_keys(stored, false);
        merged.extend(pick_override_keys(Some(entry), true));
        let has_own = entry.get("providerInstances").is_some();
        if !has_own && let Some(instances) = stored.and_then(|s| s.get("providerInstances")) {
            merged.insert("providerInstances".into(), instances.clone());
        }
        next.insert(project_id.clone(), Value::Object(merged));
    }
    next.retain(|_, entry| entry.as_object().is_some_and(|e| !e.is_empty()));
    // Encoding writes the schema's fields in declaration order, then unknown keys.
    for entry in next.values_mut() {
        let fields: Vec<(&str, Option<Value>)> = PROJECT_OVERRIDE_KEYS
            .iter()
            .map(|key| (*key, None))
            .collect();
        decode_struct(entry, &fields);
    }
    Value::Object(next)
}

/// `translateLegacyProjectOverridePatch`: the legacy per-project maps become entries.
fn translate_legacy_project_patch(current: &Map<String, Value>, patch: &mut Map<String, Value>) {
    let legacy = [
        (
            "projectAgentBrowserAccessOverrides",
            "enableAgentBrowserAccess",
        ),
        ("projectAutoPullOverrides", "defaultAutoPull"),
        ("projectScriptOverrides", "defaultProjectScripts"),
    ];
    let maps: Vec<(Option<Value>, &str)> = legacy
        .iter()
        .map(|(key, field)| (patch.remove(*key), *field))
        .collect();
    if maps.iter().all(|(map, _)| map.is_none()) {
        return;
    }
    let canonical = patch
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let current_entries = current
        .get("projectSettingsOverrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut entries = canonical.clone();
    for (map, field) in maps {
        let Some(Value::Object(map)) = map else {
            continue;
        };
        for (project_id, value) in map {
            if canonical.contains_key(&project_id) {
                continue;
            }
            let base = match entries.get(&project_id) {
                Some(Value::Object(entry)) => entry.clone(),
                Some(_) => Map::new(),
                None => current_entries
                    .get(&project_id)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default(),
            };
            let mut entry = base;
            if value.is_null() {
                entry.shift_remove(field);
            } else {
                entry.insert(field.into(), value);
            }
            entries.insert(
                project_id,
                if entry.is_empty() {
                    Value::Null
                } else {
                    Value::Object(entry)
                },
            );
        }
    }
    patch.insert("projectSettingsOverrides".into(), Value::Object(entries));
}

/// `deriveLegacyProjectOverrides`: the legacy maps derived from the canonical entries.
pub fn derive_legacy_project_overrides(settings: &mut Map<String, Value>) {
    let mut browser = Map::new();
    let mut auto_pull = Map::new();
    let mut scripts = Map::new();
    if let Some(Value::Object(entries)) = settings.get("projectSettingsOverrides") {
        for (project_id, entry) in entries {
            if let Some(value) = entry.get("enableAgentBrowserAccess") {
                browser.insert(project_id.clone(), value.clone());
            }
            if let Some(value) = entry.get("defaultAutoPull") {
                auto_pull.insert(project_id.clone(), value.clone());
            }
            if let Some(value) = entry.get("defaultProjectScripts") {
                scripts.insert(project_id.clone(), value.clone());
            }
        }
    }
    settings.insert(
        "projectAgentBrowserAccessOverrides".into(),
        Value::Object(browser),
    );
    settings.insert("projectAutoPullOverrides".into(), Value::Object(auto_pull));
    settings.insert("projectScriptOverrides".into(), Value::Object(scripts));
}

/// `globalIdleCompaction`.
pub fn global_idle_compaction(settings: &Map<String, Value>) -> Value {
    if let Some(mode) = settings.get("idleCompaction").filter(|v| v.is_string()) {
        return mode.clone();
    }
    match settings.get("compactIdleThreads") {
        Some(Value::String(mode)) => json!(mode),
        Some(Value::Bool(true)) => json!("beforeCacheExpires"),
        _ => json!("onReturn"),
    }
}

/// `withIdleCompaction`: the mode, and the legacy switch shipped clients still read.
pub fn with_idle_compaction(settings: &mut Map<String, Value>, mode: Value) {
    let before = mode.as_str() == Some("beforeCacheExpires");
    settings.insert("idleCompaction".into(), mode);
    settings.insert("compactIdleThreads".into(), json!(before));
}

fn patched_idle_compaction(current: &Map<String, Value>, patch: &Map<String, Value>) -> Value {
    if let Some(mode) = patch.get("idleCompaction") {
        return mode.clone();
    }
    match patch.get("compactIdleThreads") {
        None => global_idle_compaction(current),
        Some(Value::String(mode)) => json!(mode),
        Some(Value::Bool(true)) => json!("beforeCacheExpires"),
        Some(_) => {
            if global_idle_compaction(current) == json!("off") {
                json!("off")
            } else {
                json!("onReturn")
            }
        }
    }
}

// Background activity (`packages/shared/src/backgroundActivitySettings.ts`), durations in ms.

struct Resolved {
    profile: &'static str,
    git_fetch: f64,
    health: f64,
    active: f64,
    idle: f64,
    locked: bool,
    low_power: bool,
    client_low_power: bool,
    battery: bool,
}

fn preset(profile: &str) -> Resolved {
    match profile {
        "performance" => Resolved {
            profile: "performance",
            git_fetch: 15_000.0,
            health: 60_000.0,
            active: 30_000.0,
            idle: 120_000.0,
            locked: true,
            low_power: false,
            client_low_power: false,
            battery: false,
        },
        "battery-saver" => Resolved {
            profile: "battery-saver",
            git_fetch: 0.0,
            health: 900_000.0,
            active: 60_000.0,
            idle: 600_000.0,
            locked: true,
            low_power: true,
            client_low_power: true,
            battery: true,
        },
        _ => Resolved {
            profile: "balanced",
            git_fetch: 30_000.0,
            health: 300_000.0,
            active: 30_000.0,
            idle: 300_000.0,
            locked: true,
            low_power: true,
            client_low_power: true,
            battery: false,
        },
    }
}

fn base_profile(activity: &Value) -> &str {
    let profile = activity
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("balanced");
    if profile == "custom" {
        activity
            .get("baseProfile")
            .and_then(Value::as_str)
            .unwrap_or("balanced")
    } else {
        profile
    }
}

fn resolve_activity(activity: &Value) -> Resolved {
    let base = preset(base_profile(activity));
    let custom = activity.get("profile").and_then(Value::as_str) == Some("custom");
    let empty = json!({});
    let overrides = if custom {
        activity.get("overrides").unwrap_or(&empty)
    } else {
        &empty
    };
    let num = |key: &str, fallback: f64| {
        overrides
            .get(key)
            .and_then(Value::as_f64)
            .unwrap_or(fallback)
    };
    let flag = |key: &str, fallback: bool| {
        overrides
            .get(key)
            .and_then(Value::as_bool)
            .unwrap_or(fallback)
    };
    Resolved {
        profile: base.profile,
        git_fetch: num("automaticGitFetchInterval", base.git_fetch),
        health: num("providerHealthRefreshInterval", base.health),
        active: num("hostPowerMonitorActiveInterval", base.active),
        idle: num("hostPowerMonitorIdleInterval", base.idle),
        locked: flag("pauseWhenHostLocked", base.locked),
        low_power: flag("pauseWhenHostLowPower", base.low_power),
        client_low_power: flag("pauseWhenClientLowPower", base.client_low_power),
        battery: flag("pauseWhenOnBattery", base.battery),
    }
}

fn same_resolved(a: &Resolved, b: &Resolved) -> bool {
    a.git_fetch == b.git_fetch
        && a.health == b.health
        && a.active == b.active
        && a.idle == b.idle
        && a.locked == b.locked
        && a.low_power == b.low_power
        && a.client_low_power == b.client_low_power
        && a.battery == b.battery
}

fn ms(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// `normalizeBackgroundActivitySettings`.
fn normalize_activity(activity: &Value) -> Value {
    let profile = activity
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("balanced");
    if profile != "custom" {
        return json!({"schemaVersion": 1, "profile": profile, "overrides": {}});
    }
    let resolved = resolve_activity(activity);
    let base = base_profile(activity).to_owned();
    for candidate in [base.as_str(), "balanced", "performance", "battery-saver"] {
        if same_resolved(&resolved, &preset(candidate)) {
            return json!({"schemaVersion": 1, "profile": candidate, "overrides": {}});
        }
    }
    let p = preset(&base);
    let mut overrides = Map::new();
    let mut put = |key: &str, differs: bool, value: Value| {
        if differs {
            overrides.insert(key.into(), value);
        }
    };
    put(
        "automaticGitFetchInterval",
        resolved.git_fetch != p.git_fetch,
        ms(resolved.git_fetch),
    );
    put(
        "providerHealthRefreshInterval",
        resolved.health != p.health,
        ms(resolved.health),
    );
    put(
        "hostPowerMonitorActiveInterval",
        resolved.active != p.active,
        ms(resolved.active),
    );
    put(
        "hostPowerMonitorIdleInterval",
        resolved.idle != p.idle,
        ms(resolved.idle),
    );
    put(
        "pauseWhenHostLocked",
        resolved.locked != p.locked,
        json!(resolved.locked),
    );
    put(
        "pauseWhenHostLowPower",
        resolved.low_power != p.low_power,
        json!(resolved.low_power),
    );
    put(
        "pauseWhenClientLowPower",
        resolved.client_low_power != p.client_low_power,
        json!(resolved.client_low_power),
    );
    put(
        "pauseWhenOnBattery",
        resolved.battery != p.battery,
        json!(resolved.battery),
    );
    json!({"schemaVersion": 1, "profile": "custom", "baseProfile": base, "overrides": overrides})
}

/// `resolveServerBackgroundActivitySettings`: legacy top-level fields win over a default object.
fn resolve_server_activity(settings: &Map<String, Value>) -> Resolved {
    let activity = settings
        .get("backgroundActivity")
        .cloned()
        .unwrap_or_else(|| json!({"schemaVersion": 1, "profile": "balanced", "overrides": {}}));
    let is_default = activity.get("profile").and_then(Value::as_str) == Some("balanced")
        && activity.get("baseProfile").is_none()
        && activity
            .get("overrides")
            .and_then(Value::as_object)
            .is_none_or(Map::is_empty);
    let legacy = settings
        .get("backgroundActivityProfile")
        .and_then(Value::as_str)
        .unwrap_or("balanced");
    let git = settings
        .get("automaticGitFetchInterval")
        .and_then(Value::as_f64)
        .unwrap_or(30_000.0);
    let health = settings
        .get("providerHealthRefreshInterval")
        .and_then(Value::as_f64)
        .unwrap_or(300_000.0);
    let legacy_overrides = legacy != "balanced" || git != 30_000.0 || health != 300_000.0;
    if is_default && legacy_overrides {
        let p = preset(legacy);
        let mut overrides = Map::new();
        if git != p.git_fetch {
            overrides.insert("automaticGitFetchInterval".into(), ms(git));
        }
        if health != p.health {
            overrides.insert("providerHealthRefreshInterval".into(), ms(health));
        }
        let profile = if git == p.git_fetch && health == p.health {
            legacy
        } else {
            "custom"
        };
        return resolve_activity(&json!({
            "schemaVersion": 1, "profile": profile, "baseProfile": legacy, "overrides": overrides,
        }));
    }
    resolve_activity(&activity)
}

/// `VcsAutomaticFetchInterval`: the resolved profile's fetch interval in ms (0 disables fetching).
pub(crate) fn automatic_git_fetch_interval_ms(settings: &Map<String, Value>) -> f64 {
    resolve_server_activity(settings).git_fetch
}

/// `providerHealthRefreshInterval`; `None` while it is off.
pub(crate) fn provider_health_interval(
    settings: &Map<String, Value>,
) -> Option<std::time::Duration> {
    let millis = resolve_server_activity(settings).health;
    (millis > 0.0).then(|| std::time::Duration::from_millis(millis as u64))
}

/// The resolved profile and `pauseWhenClientLowPower`, which client leases are judged by.
pub(crate) fn background_lease_policy(settings: &Map<String, Value>) -> (&'static str, bool) {
    let resolved = resolve_server_activity(settings);
    (resolved.profile, resolved.client_low_power)
}

/// `normalizeServerBackgroundActivitySettings`.
fn normalize_server_activity(settings: &Map<String, Value>) -> Value {
    let r = resolve_server_activity(settings);
    normalize_activity(&json!({
        "schemaVersion": 1,
        "profile": "custom",
        "baseProfile": r.profile,
        "overrides": {
            "automaticGitFetchInterval": ms(r.git_fetch),
            "providerHealthRefreshInterval": ms(r.health),
            "hostPowerMonitorActiveInterval": ms(r.active),
            "hostPowerMonitorIdleInterval": ms(r.idle),
            "pauseWhenHostLocked": r.locked,
            "pauseWhenHostLowPower": r.low_power,
            "pauseWhenClientLowPower": r.client_low_power,
            "pauseWhenOnBattery": r.battery,
        },
    }))
}

fn by_host(tokens: Option<&Value>) -> Map<String, Value> {
    tokens
        .and_then(Value::as_object)
        .map(|tokens| {
            tokens
                .iter()
                .map(|(host, token)| (host.trim().to_lowercase(), token.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn favorite_matches(favorite: &Value, change: &Value) -> bool {
    favorite.get("provider") == change.get("provider")
        && favorite.get("model") == change.get("model")
}

fn model_preferences_entry(preferences: &Map<String, Value>, provider: &str) -> Map<String, Value> {
    preferences
        .get(provider)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            let mut entry = Map::new();
            entry.insert("hiddenModels".into(), json!([]));
            entry.insert("modelOrder".into(), json!([]));
            entry
        })
}

/// `applyServerSettingsPatch`.
pub fn apply_patch(
    current: &Map<String, Value>,
    raw_patch: &Map<String, Value>,
) -> Map<String, Value> {
    let mut patch = raw_patch.clone();
    translate_legacy_project_patch(current, &mut patch);
    let take = |patch: &mut Map<String, Value>, key: &str| patch.remove(key);
    let selection_patch = take(&mut patch, "textGenerationModelSelection");
    let migrate = take(&mut patch, "migrateModelPreferences");
    let set_favorites = take(&mut patch, "setModelFavorites");
    let set_hidden = take(&mut patch, "setModelsHidden");
    let set_order = take(&mut patch, "setProviderModelOrder");
    let model_preferences = take(&mut patch, "providerModelPreferences");
    let git_fetch = take(&mut patch, "automaticGitFetchInterval");
    let health = take(&mut patch, "providerHealthRefreshInterval");
    let activity_profile = take(&mut patch, "backgroundActivityProfile");
    let activity = take(&mut patch, "backgroundActivity");
    let worktree_cleanup = take(&mut patch, "worktreeCleanup");
    let entry_maps: Vec<(&str, Option<Value>)> = [
        "usageLimitSources",
        "textGenerators",
        "secretProviders",
        "usagePriceOverrides",
        "usageModelAliases",
        "mcpServers",
    ]
    .into_iter()
    .map(|key| (key, take(&mut patch, key)))
    .collect();
    let source_control_hosts = take(&mut patch, "sourceControlHosts");
    let project_overrides = take(&mut patch, "projectSettingsOverrides");
    let raw = raw_patch;

    let current_activity = normalize_server_activity(current);
    let activity_patch = match (&activity_profile, git_fetch.is_some() || health.is_some()) {
        (Some(profile), interval) => {
            let mut overrides = Map::new();
            if let Some(v) = &git_fetch {
                overrides.insert("automaticGitFetchInterval".into(), v.clone());
            }
            if let Some(v) = &health {
                overrides.insert("providerHealthRefreshInterval".into(), v.clone());
            }
            let mut object = json!({
                "schemaVersion": 1,
                "profile": if interval { json!("custom") } else { profile.clone() },
            });
            if interval {
                object["baseProfile"] = profile.clone();
            }
            object["overrides"] = Value::Object(overrides);
            Some(object)
        }
        (None, true) => {
            let mut overrides =
                if current_activity.get("profile").and_then(Value::as_str) == Some("custom") {
                    current_activity["overrides"]
                        .as_object()
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Map::new()
                };
            if let Some(v) = &git_fetch {
                overrides.insert("automaticGitFetchInterval".into(), v.clone());
            }
            if let Some(v) = &health {
                overrides.insert("providerHealthRefreshInterval".into(), v.clone());
            }
            Some(json!({
                "schemaVersion": 1,
                "profile": "custom",
                "baseProfile": base_profile(&current_activity),
                "overrides": overrides,
            }))
        }
        (None, false) => None,
    };

    let initial_favorites = raw
        .get("favorites")
        .filter(|v| !v.is_null())
        .or_else(|| current.get("favorites").filter(|v| !v.is_null()))
        .or_else(|| {
            migrate
                .as_ref()
                .and_then(|m| m.get("favorites"))
                .filter(|v| !v.is_null())
        })
        .cloned()
        .unwrap_or(Value::Null);
    let favorites = match set_favorites.as_ref().and_then(Value::as_array) {
        Some(changes) => {
            let mut list: Vec<Value> = initial_favorites.as_array().cloned().unwrap_or_default();
            for change in changes {
                let exists = list.iter().any(|f| favorite_matches(f, change));
                if change.get("favorite") == Some(&json!(true)) {
                    if !exists {
                        list.push(
                            json!({"provider": change["provider"], "model": change["model"]}),
                        );
                    }
                } else {
                    list.retain(|f| !favorite_matches(f, change));
                }
            }
            Value::Array(list)
        }
        None => initial_favorites,
    };
    let initial_preferences = model_preferences
        .clone()
        .filter(|v| !v.is_null())
        .or_else(|| {
            current
                .get("providerModelPreferences")
                .filter(|v| !v.is_null())
                .cloned()
        })
        .or_else(|| {
            migrate
                .as_ref()
                .and_then(|m| m.get("providerModelPreferences"))
                .filter(|v| !v.is_null())
                .cloned()
        })
        .unwrap_or(Value::Null);
    let mut preferences = initial_preferences.clone();
    if let Some(changes) = set_hidden
        .as_ref()
        .and_then(Value::as_array)
        .filter(|c| !c.is_empty())
    {
        let mut updated = initial_preferences.as_object().cloned().unwrap_or_default();
        for change in changes {
            let provider = change["provider"].as_str().unwrap_or_default();
            let mut entry = model_preferences_entry(&updated, provider);
            let mut hidden: Vec<Value> = entry
                .get("hiddenModels")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            hidden.retain(|m| Some(m) != change.get("model"));
            if change.get("hidden") == Some(&json!(true)) {
                hidden.push(change["model"].clone());
            }
            entry.insert("hiddenModels".into(), Value::Array(hidden));
            updated.insert(provider.to_owned(), Value::Object(entry));
        }
        preferences = Value::Object(updated);
    }
    if let Some(order) = set_order.as_ref().filter(|v| v.is_object()) {
        let provider = order["provider"].as_str().unwrap_or_default();
        let mut updated = preferences.as_object().cloned().unwrap_or_default();
        let mut entry = model_preferences_entry(&updated, provider);
        entry.insert("modelOrder".into(), order["modelOrder"].clone());
        updated.insert(provider.to_owned(), Value::Object(entry));
        preferences = Value::Object(updated);
    }

    let merged = deep_merge(
        &Value::Object(current.clone()),
        &Value::Object(patch.clone()),
    );
    let mut next = merged.as_object().cloned().unwrap_or_default();
    next.insert("favorites".into(), favorites);
    next.insert("providerModelPreferences".into(), preferences);
    if let Some(cleanup) = worktree_cleanup {
        let value = if cleanup.get("mode").and_then(Value::as_str) == Some("custom") {
            let storage = next.get("storageCleanup").cloned().unwrap_or_default();
            let mut rules = Map::new();
            for key in [
                "worktreeKeepWhen",
                "worktreeAfterDays",
                "worktreeSettledAfterDays",
                "worktreeOnMerge",
                "worktreeOnDelete",
                "worktreeUnchanged",
            ] {
                rules.insert(key.into(), storage.get(key).cloned().unwrap_or(Value::Null));
            }
            if let Some(Value::Object(saved)) = current
                .get("worktreeCleanup")
                .filter(|c| c.get("mode").and_then(Value::as_str) == Some("custom"))
                .and_then(|c| c.get("rules"))
            {
                rules.extend(saved.clone());
            }
            if let Some(Value::Object(patched)) = cleanup.get("rules") {
                rules.extend(patched.clone());
            }
            json!({"mode": "custom", "rules": rules})
        } else {
            cleanup
        };
        next.insert("worktreeCleanup".into(), value);
    }
    match &activity {
        Some(activity) => {
            let mut object = deep_merge(&current_activity, activity)
                .as_object()
                .cloned()
                .unwrap_or_default();
            if let Some(overrides) = activity.get("overrides") {
                object.insert("overrides".into(), overrides.clone());
            }
            next.insert("backgroundActivity".into(), Value::Object(object));
        }
        None => {
            next.insert(
                "backgroundActivity".into(),
                activity_patch.clone().unwrap_or(current_activity.clone()),
            );
        }
    }
    if let Some(instances) = raw.get("providerInstances") {
        next.insert("providerInstances".into(), instances.clone());
    }
    if let Some(directory) = raw.get("worktreesDirectory")
        && Some(directory) != current.get("worktreesDirectory")
    {
        let current_dir = current
            .get("worktreesDirectory")
            .cloned()
            .unwrap_or(json!(""));
        let previous: Vec<Value> = current
            .get("previousWorktreesDirectories")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut list: Vec<Value> = previous
            .iter()
            .filter(|d| *d != directory)
            .cloned()
            .collect();
        if current_dir != json!("") && !previous.contains(&current_dir) {
            list.push(current_dir);
        }
        next.insert("previousWorktreesDirectories".into(), Value::Array(list));
    }
    if let Some(Value::Object(hosts_patch)) = &source_control_hosts {
        let saved_hosts = current
            .get("sourceControlHosts")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut hosts = saved_hosts.clone();
        for (kind, fields) in hosts_patch {
            let saved = saved_hosts.get(kind);
            let mut entry = saved
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if let Some(fields) = fields.as_object() {
                entry.extend(fields.clone());
                if let Some(tokens) = fields.get("tokens").and_then(Value::as_object)
                    && !tokens.is_empty()
                {
                    let mut merged = by_host(saved.and_then(|s| s.get("tokens")));
                    merged.extend(by_host(fields.get("tokens")));
                    entry.insert("tokens".into(), Value::Object(merged));
                }
            }
            hosts.insert(kind.clone(), Value::Object(entry));
        }
        next.insert("sourceControlHosts".into(), Value::Object(hosts));
    }
    if let Some(Value::Object(overrides)) = &project_overrides {
        next.insert(
            "projectSettingsOverrides".into(),
            merge_project_overrides(current.get("projectSettingsOverrides"), overrides),
        );
    }
    for key in [
        "defaultModelSelection",
        "fallbackModelSelection",
        "speechPostProcessingModelSelection",
        "defaultProjectScripts",
        "disabledSkills",
        "sourceControlWriterModelSelection",
        "reviewGuideModelSelection",
    ] {
        if let Some(value) = raw.get(key) {
            next.insert(key.into(), value.clone());
        }
    }
    for (key, value) in entry_maps {
        let Some(Value::Object(entries)) = value else {
            continue;
        };
        let entries = if key == "textGenerators" {
            let saved = current.get("textGenerators").and_then(Value::as_object);
            entries
                .into_iter()
                .filter_map(|(id, entry)| match entry.get("update") {
                    Some(update) if !entry.is_null() => saved
                        .is_some_and(|s| s.contains_key(&id))
                        .then(|| (id, update.clone())),
                    _ => Some((id, entry)),
                })
                .collect()
        } else {
            entries
        };
        next.insert(key.into(), merge_entries(current.get(key), &entries));
    }
    if let Some(v) = git_fetch {
        next.insert("automaticGitFetchInterval".into(), v);
    }
    if let Some(v) = health {
        next.insert("providerHealthRefreshInterval".into(), v);
    }

    let normalized_activity =
        normalize_activity(next.get("backgroundActivity").unwrap_or(&Value::Null));
    let resolved = resolve_activity(&normalized_activity);
    with_idle_compaction(&mut next, patched_idle_compaction(current, raw));
    derive_legacy_project_overrides(&mut next);
    next.insert("backgroundActivity".into(), normalized_activity);
    next.insert("automaticGitFetchInterval".into(), ms(resolved.git_fetch));
    next.insert("providerHealthRefreshInterval".into(), ms(resolved.health));
    next.insert("backgroundActivityProfile".into(), json!(resolved.profile));

    if let Some(selection) = selection_patch.filter(Value::is_object) {
        let saved = current
            .get("textGenerationModelSelection")
            .cloned()
            .unwrap_or_default();
        let instance_id = selection
            .get("instanceId")
            .cloned()
            .unwrap_or_else(|| saved.get("instanceId").cloned().unwrap_or(Value::Null));
        let model = selection
            .get("model")
            .cloned()
            .unwrap_or_else(|| saved.get("model").cloned().unwrap_or(Value::Null));
        let replace = selection.get("instanceId").is_some() || selection.get("model").is_some();
        let options: Option<Vec<Value>> = if replace {
            selection.get("options").and_then(Value::as_array).cloned()
        } else {
            match selection.get("options").and_then(Value::as_array) {
                None => saved.get("options").and_then(Value::as_array).cloned(),
                Some(patch) if patch.is_empty() => None,
                Some(patch) => {
                    let mut merged: Vec<(Value, Value)> = saved
                        .get("options")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .map(|o| (o["id"].clone(), o["value"].clone()))
                        .collect();
                    for option in patch {
                        match merged.iter_mut().find(|(id, _)| *id == option["id"]) {
                            Some(slot) => slot.1 = option["value"].clone(),
                            None => merged.push((option["id"].clone(), option["value"].clone())),
                        }
                    }
                    Some(
                        merged
                            .into_iter()
                            .map(|(id, value)| json!({"id": id, "value": value}))
                            .collect(),
                    )
                }
            }
        };
        let mut created = json!({"instanceId": instance_id, "model": model});
        if let Some(options) = options.filter(|o| !o.is_empty()) {
            created["options"] = Value::Array(options);
        }
        next.insert("textGenerationModelSelection".into(), created);
    }
    next
}

/// `normalizeProviderInstances`: a config's `enabled` flag moves to the instance; conflicting
/// flags resolve to false.
/// `ProviderInstanceConfig` field order, which decoding an instance yields.
const PROVIDER_INSTANCE_FIELDS: &[&str] = &[
    "driver",
    "displayName",
    "accentColor",
    "environment",
    "enabled",
    "usageAccess",
    "config",
];

/// Rebuilds the named provider instances (all when `only` is `None`) in schema field order.
pub fn order_provider_instances(settings: &mut Map<String, Value>, only: Option<&[String]>) {
    let Some(Value::Object(instances)) = settings.get_mut("providerInstances") else {
        return;
    };
    for (id, instance) in instances.iter_mut() {
        if only.is_some_and(|ids| !ids.contains(id)) {
            continue;
        }
        let Some(object) = instance.as_object_mut() else {
            continue;
        };
        let mut rest = std::mem::take(object);
        for key in PROVIDER_INSTANCE_FIELDS {
            if let Some(value) = rest.shift_remove(*key) {
                object.insert((*key).to_owned(), value);
            }
        }
        object.extend(rest);
    }
}

pub fn normalize_provider_instances(settings: &mut Map<String, Value>) {
    let Some(Value::Object(instances)) = settings.get_mut("providerInstances") else {
        return;
    };
    for instance in instances.values_mut() {
        let Some(instance) = instance.as_object_mut() else {
            continue;
        };
        let Some(config_enabled) = instance
            .get("config")
            .and_then(|c| c.get("enabled"))
            .and_then(Value::as_bool)
        else {
            continue;
        };
        if let Some(Value::Object(config)) = instance.get_mut("config") {
            config.remove("enabled");
        }
        let explicit = instance.get("enabled").and_then(Value::as_bool);
        let resolved = if explicit == Some(false) || !config_enabled {
            false
        } else {
            explicit.unwrap_or(config_enabled)
        };
        instance.insert("enabled".into(), json!(resolved));
    }
}

/// Rebuilds `object` in schema field order, filling decoding defaults for absent fields.
fn decode_struct(value: &mut Value, fields: &[(&str, Option<Value>)]) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    let mut rest = std::mem::take(object);
    for (key, default) in fields {
        match rest.shift_remove(*key) {
            Some(value) => {
                object.insert((*key).to_owned(), value);
            }
            None => {
                if let Some(default) = default {
                    object.insert((*key).to_owned(), default.clone());
                }
            }
        }
    }
    object.extend(rest);
}

/// `McpServerName` (`agentTools.ts`)'s checks on the trimmed name, in order: every one it fails
/// (a tool's parameters report them all; the settings patch, only the first).
pub fn mcp_server_name_issues(raw: &str) -> Vec<String> {
    let name = raw.trim();
    let mut issues = Vec::new();
    if name.is_empty() {
        issues.push("Expected a non-blank string".to_owned());
    }
    if name.encode_utf16().count() > 48 {
        issues.push("Expected a value with a length of at most 48".to_owned());
    }
    let mut chars = name.chars();
    let pattern = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
    if !pattern {
        issues.push("Expected a string matching the RegExp ^[a-z][a-z0-9_-]*$".to_owned());
    }
    if matches!(name, "t3-code" | "t3-code-direct") {
        issues.push(format!("\"{name}\" is reserved for T3 Code."));
    }
    issues
}

/// `McpServerName`: the trimmed name, or the first check it fails.
fn decode_mcp_server_name(raw: &str) -> Result<&str, String> {
    match mcp_server_name_issues(raw).into_iter().next() {
        Some(issue) => Err(issue),
        None => Ok(raw.trim()),
    }
}

/// The patch's server names as `ServerSettingsPatch` decodes them: `mcpServers` keys are trimmed
/// and a bad one fails the whole patch (the defect text Effect gives); a project's `mcpServers`
/// (`ForwardCompatibleOptional`) with a bad name is dropped and otherwise kept as sent.
pub fn decode_mcp_server_names(patch: &mut Map<String, Value>) -> Result<(), String> {
    if let Some(Value::Object(servers)) = patch.get_mut("mcpServers") {
        let mut decoded = Map::new();
        for (key, value) in std::mem::take(servers) {
            match decode_mcp_server_name(&key) {
                Ok(name) => {
                    decoded.insert(name.to_owned(), value);
                }
                Err(why) => {
                    let at = serde_json::to_string(&key).unwrap_or_default();
                    return Err(format!("{why}\n  at [\"patch\"][\"mcpServers\"][{at}]"));
                }
            }
        }
        *servers = decoded;
    }
    if let Some(Value::Object(projects)) = patch.get_mut("projectSettingsOverrides") {
        for entry in projects.values_mut().filter_map(Value::as_object_mut) {
            let readable = match entry.get("mcpServers") {
                None => continue,
                Some(Value::Object(servers)) => servers
                    .iter()
                    .all(|(key, value)| decode_mcp_server_name(key).is_ok() && value.is_object()),
                Some(_) => false,
            };
            if !readable {
                entry.remove("mcpServers");
            }
        }
    }
    Ok(())
}

fn decode_mcp_server(server: &mut Value) {
    decode_struct(
        server,
        &[("enabled", Some(json!(true))), ("transport", None)],
    );
    let Some(transport) = server.get_mut("transport") else {
        return;
    };
    let variable = |v: &mut Value| {
        decode_struct(
            v,
            &[
                ("name", None),
                ("value", Some(json!(""))),
                ("sensitive", Some(json!(false))),
                ("valueRedacted", None),
                ("storedAs", None),
            ],
        );
    };
    if transport["type"] == "http" {
        decode_struct(
            transport,
            &[
                ("type", None),
                ("url", None),
                ("headers", Some(json!([]))),
                ("oauth", None),
            ],
        );
        if let Some(Value::Array(headers)) = transport.get_mut("headers") {
            headers.iter_mut().for_each(variable);
        }
        if let Some(secret) = transport.pointer_mut("/oauth/clientSecret") {
            decode_struct(
                secret,
                &[
                    ("value", Some(json!(""))),
                    ("sensitive", Some(json!(false))),
                    ("valueRedacted", None),
                    ("storedAs", None),
                ],
            );
        }
    } else {
        decode_struct(
            transport,
            &[
                ("type", None),
                ("command", None),
                ("args", Some(json!([]))),
                ("env", Some(json!([]))),
            ],
        );
        if let Some(Value::Array(env)) = transport.get_mut("env") {
            env.iter_mut().for_each(variable);
        }
    }
}

/// `EnvironmentName` in a patch: a trimmed string of at most 64 characters.
pub fn decode_environment_name(patch: &mut Map<String, Value>) -> Result<(), String> {
    let Some(name) = patch.get_mut("environmentName") else {
        return Ok(());
    };
    let why = match name.as_str().map(super::telemetry::js_trim) {
        Some(text) if text.encode_utf16().count() <= 64 => {
            *name = json!(text);
            return Ok(());
        }
        Some(_) => "Expected a value with a length of at most 64",
        None => "Expected string",
    };
    Err(format!("{why}\n  at [\"patch\"][\"environmentName\"]"))
}

/// `UsageLimitSourceConfig` in a patch: the first field a client got wrong.
/// An optional one sent as null counts as left out.
pub fn check_usage_limit_sources(patch: &mut Map<String, Value>) -> Result<(), String> {
    let at = |path: &str, why: &str| {
        Err(format!(
            "{why}\n  at [\"patch\"][\"usageLimitSources\"]{path}"
        ))
    };
    let Some(sources) = patch.get_mut("usageLimitSources") else {
        return Ok(());
    };
    let Some(sources) = sources.as_object_mut() else {
        return at("", "Expected object");
    };
    for (id, source) in sources.iter_mut().filter(|(_, source)| !source.is_null()) {
        let id = json!(id);
        if let Some(fields) = source.as_object_mut() {
            fields.retain(|key, value| {
                !(value.is_null() && matches!(key.as_str(), "label" | "managementKey" | "enabled"))
            });
        }
        let Some(fields) = source.as_object() else {
            return at(&format!("[{id}]"), "Expected object | null");
        };
        let blank = |key: &str, optional: bool| match fields.get(key) {
            None if optional => None,
            None => Some("Missing key"),
            Some(Value::String(text)) if text.trim().is_empty() => {
                Some("Expected a non-blank string")
            }
            Some(Value::String(_)) => None,
            Some(_) if optional => Some("Expected string | null"),
            Some(_) => Some("Expected string"),
        };
        let kind = match fields.get("kind") {
            None => Some("Missing key"),
            Some(kind) if kind == "cliproxy" || kind == "http" => None,
            Some(_) => Some("Expected \"cliproxy\" | \"http\""),
        };
        let key = match fields.get("managementKey") {
            None | Some(Value::String(_)) => None,
            Some(Value::Object(_)) => None,
            Some(_) => Some("Expected string | object | null"),
        };
        if let Some(reference) = fields.get("managementKey").and_then(Value::as_object) {
            for part in ["provider", "reference"] {
                let why = match reference.get(part) {
                    None => "Missing key",
                    Some(Value::String(text)) if text.trim().is_empty() => {
                        "Expected a non-blank string"
                    }
                    Some(Value::String(_)) => continue,
                    Some(_) => "Expected string",
                };
                if kind.is_none() && blank("label", true).is_none() && blank("url", false).is_none()
                {
                    return at(&format!("[{id}][\"managementKey\"][\"{part}\"]"), why);
                }
            }
        }
        let enabled = match fields.get("enabled") {
            None | Some(Value::Bool(_)) => None,
            Some(_) => Some("Expected boolean | null"),
        };
        for (key, problem) in [
            ("kind", kind),
            ("label", blank("label", true)),
            ("url", blank("url", false)),
            ("managementKey", key),
            ("enabled", enabled),
        ] {
            if let Some(why) = problem {
                return at(&format!("[{id}][\"{key}\"]"), why);
            }
        }
    }
    Ok(())
}

/// The decoding defaults of record entries (`withDecodingDefault` inside entry structs), which
/// the top-level defaults merge cannot supply.
pub fn apply_entry_defaults(settings: &mut Map<String, Value>) {
    if let Some(Value::Object(servers)) = settings.get_mut("mcpServers") {
        servers.values_mut().for_each(decode_mcp_server);
    }
    if let Some(Value::Object(projects)) = settings.get_mut("projectSettingsOverrides") {
        for project in projects.values_mut() {
            if let Some(Value::Object(servers)) = project.get_mut("mcpServers") {
                servers.values_mut().for_each(decode_mcp_server);
            }
        }
    }
    if let Some(Value::Object(generators)) = settings.get_mut("textGenerators") {
        for generator in generators.values_mut() {
            decode_struct(
                generator,
                &[
                    ("kind", None),
                    ("label", None),
                    ("baseUrl", None),
                    ("apiKey", Some(json!(""))),
                    ("enabled", Some(json!(true))),
                ],
            );
        }
    }
    for (map, keys) in [
        ("usageLimitSources", ["label", "url"].as_slice()),
        ("textGenerators", &["label", "baseUrl"]),
        ("secretProviders", &["label"]),
    ] {
        for entry in settings
            .get_mut(map)
            .and_then(Value::as_object_mut)
            .into_iter()
            .flat_map(|entries| entries.values_mut())
        {
            for key in keys {
                if let Some(text) = entry.get(*key).and_then(Value::as_str)
                    && text.trim().len() != text.len()
                {
                    entry[*key] = json!(text.trim());
                }
            }
        }
    }
    if let Some(Value::Object(sources)) = settings.get_mut("usageLimitSources") {
        for source in sources.values_mut() {
            decode_struct(
                source,
                &[
                    ("kind", None),
                    ("label", None),
                    ("url", None),
                    ("managementKey", Some(json!(""))),
                    ("enabled", Some(json!(true))),
                ],
            );
        }
    }
}

/// `normalizeServerSettings` after decode: provider flags, idle compaction, legacy maps.
pub fn normalize(settings: &mut Map<String, Value>) {
    apply_entry_defaults(settings);
    normalize_provider_instances(settings);
    let mode = global_idle_compaction(settings);
    with_idle_compaction(settings, mode);
    derive_legacy_project_overrides(settings);
}

/// `applyProviderInstanceMutation`.
pub fn apply_provider_instance_mutation(settings: &mut Map<String, Value>, mutation: &Value) {
    let instance_id = mutation["instanceId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let operation = mutation["operation"].as_str().unwrap_or_default();
    let instances = settings
        .entry("providerInstances")
        .or_insert_with(|| json!({}));
    let Some(instances) = instances.as_object_mut() else {
        return;
    };
    if operation == "upsert" || operation == "create" {
        instances.insert(instance_id, mutation["instance"].clone());
        return;
    }
    let driver = instances
        .get(&instance_id)
        .and_then(|i| i.get("driver"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    instances.remove(&instance_id);
    // Default instances are named after their driver (`defaultInstanceIdForDriver`).
    let Some(driver) = driver else { return };
    if driver == instance_id {
        return;
    }
    if let Some(Value::Object(overrides)) = settings.get_mut("projectSettingsOverrides") {
        for entry in overrides.values_mut() {
            if let Some(Value::Object(instances)) = entry.get_mut("providerInstances") {
                instances.remove(&instance_id);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn patch_sets_idle_compaction_and_legacy_maps() {
        let current = map(json!({"compactIdleThreads": false, "projectSettingsOverrides": {}}));
        let next = apply_patch(&current, &map(json!({"defaultAutoPull": true})));
        assert_eq!(next["defaultAutoPull"], true);
        assert_eq!(next["idleCompaction"], "onReturn");
        assert_eq!(next["compactIdleThreads"], false);
        assert_eq!(next["projectAutoPullOverrides"], json!({}));
        assert_eq!(next["backgroundActivityProfile"], "balanced");
    }

    #[test]
    fn interval_patch_goes_custom_and_back_to_a_preset() {
        let current = map(json!({}));
        let next = apply_patch(&current, &map(json!({"automaticGitFetchInterval": 60000})));
        assert_eq!(next["backgroundActivity"]["profile"], "custom");
        assert_eq!(next["automaticGitFetchInterval"], 60000);
        let back = apply_patch(&next, &map(json!({"automaticGitFetchInterval": 30000})));
        assert_eq!(back["backgroundActivity"]["profile"], "balanced");
    }

    #[test]
    fn entries_merge_and_remove() {
        let current = map(json!({"usageLimitSources": {"a": {"x": 1}, "b": {"y": 2}}}));
        let next = apply_patch(
            &current,
            &map(json!({"usageLimitSources": {"a": null, "c": {"z": 3}}})),
        );
        assert_eq!(
            next["usageLimitSources"],
            json!({"b": {"y": 2}, "c": {"z": 3}})
        );
    }
}
