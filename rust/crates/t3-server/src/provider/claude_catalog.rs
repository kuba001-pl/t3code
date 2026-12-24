//! Claude's models and what each can be asked for (`ClaudeModelCatalog.ts`, `claudeModelOptions.ts`).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::model_manifest;
use super::status_cursor::{custom_model_entries, models_with_custom};
use super::status_flavors::compare_versions;

const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const FAMILIES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

/// `resolveClaudeModelCatalog`: a manifest without Claude's catalogue leaves the bundled one.
fn catalog() -> Value {
    let own = |manifest: &Value| manifest["providers"]["claudeAgent"].clone();
    let current = own(&model_manifest::current());
    if current.is_null() {
        own(&model_manifest::bundled())
    } else {
        current
    }
}

fn models(catalog: &Value) -> impl Iterator<Item = &Value> {
    catalog["models"].as_array().into_iter().flatten()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

fn aliases(model: &Value) -> impl Iterator<Item = &str> {
    let aliases = model["aliases"].as_array().into_iter().flatten();
    aliases.filter_map(Value::as_str)
}

fn effort_rank(level: &str) -> Option<usize> {
    EFFORTS.iter().position(|known| *known == level)
}

/// `withUltracodeToggle`: Ultracode is its own switch, not a reasoning level. It ran at xhigh, so
/// a model that offered it keeps xhigh, and its default moves there.
fn with_ultracode_toggle(capabilities: &Value) -> Value {
    let Some(mut descriptors) = capabilities["optionDescriptors"].as_array().cloned() else {
        return capabilities.clone();
    };
    let is_ultracode = |option: &Value| option["id"] == "ultracode";
    let found = descriptors.iter_mut().enumerate().find(|(_, descriptor)| {
        let options = descriptor["options"].as_array();
        descriptor["id"] == "effort"
            && descriptor["type"] == "select"
            && options.is_some_and(|options| options.iter().any(is_ultracode))
    });
    let Some((index, effort)) = found else {
        return capabilities.clone();
    };
    let options = effort["options"].as_array().cloned().unwrap_or_default();
    let default = match effort["currentValue"].as_str() {
        Some(current) => Some(current),
        None => options
            .iter()
            .find(|option| option["isDefault"] == true)
            .and_then(|option| option["id"].as_str()),
    };
    let by_default = default == Some("ultracode");
    let has_xhigh = options.iter().any(|option| option["id"] == "xhigh");
    let mut kept = Vec::new();
    for mut option in options {
        if is_ultracode(&option) {
            if !has_xhigh {
                let mut xhigh = json!({"id": "xhigh", "label": "Extra High"});
                if option["isDefault"] == true {
                    xhigh["isDefault"] = json!(true);
                }
                kept.push(xhigh);
            }
            continue;
        }
        if by_default && let Some(option) = option.as_object_mut() {
            option.remove("isDefault");
            if option.get("id") == Some(&json!("xhigh")) {
                option.insert("isDefault".into(), json!(true));
            }
        }
        kept.push(option);
    }
    effort["options"] = json!(kept);
    if effort["currentValue"] == "ultracode" {
        effort["currentValue"] = json!("xhigh");
    }
    let mut toggle = json!({"id": "ultracode", "label": "Ultracode", "type": "boolean"});
    if by_default {
        toggle["currentValue"] = json!(true);
    }
    descriptors.insert(index + 1, toggle);
    json!({"optionDescriptors": descriptors})
}

/// `catalogServerModel` with Claude's toggle.
fn server_model(catalog: &Value, model: &Value) -> Value {
    let mut entry = json!({"slug": model["slug"], "name": model["name"]});
    for key in ["shortName", "subProvider", "aliases"] {
        if let Some(value) = model.get(key) {
            entry[key] = value.clone();
        }
    }
    if model_manifest::is_new(model) {
        entry["badge"] = json!("new");
    }
    entry["isCustom"] = json!(false);
    if model["slug"] == catalog["defaults"]["chat"] {
        entry["isDefault"] = json!(true);
    }
    if model["status"] == "legacy" {
        entry["isLegacy"] = json!(true);
    }
    entry["capabilities"] =
        with_ultracode_toggle(&catalog["profiles"][text(&model["profile"])]["capabilities"]);
    entry
}

/// `providerModelsFromSettings` for Claude: the user's models behind the catalogue's.
fn with_custom(models: Vec<Value>, config: &Value) -> Vec<Value> {
    let mut models = models_with_custom(models, config, &json!({"optionDescriptors": []}));
    for model in models.iter_mut().filter(|model| model["isCustom"] == true) {
        model["capabilities"] = with_ultracode_toggle(&model["capabilities"]);
    }
    models
}

/// Every model, for a Claude Code whose version is not known.
pub(super) fn all_models(config: &Value) -> Vec<Value> {
    let catalog = catalog();
    let listed = models(&catalog).map(|model| server_model(&catalog, model));
    with_custom(listed.collect(), config)
}

/// What the installed CLI offers, and whether it listed a gateway's models too.
pub(super) fn installed_models(
    version: Option<&str>,
    config: &Value,
    reported: &[Value],
    settings: Option<&Value>,
) -> (Vec<Value>, bool) {
    let catalog = catalog();
    let mut listed: Vec<Value> = models(&catalog)
        .filter(|model| runs_on(&model["adapter"]["claudeCode"], version))
        .map(|model| server_model(&catalog, model))
        .collect();
    let (extra, reports_gateway) = reported_models(&catalog, config, reported);
    listed.extend(extra);
    let mut listed = with_custom(listed, config);
    cap_efforts(&catalog, &mut listed, settings);
    (listed, reports_gateway)
}

/// `isVersionSupported`.
fn runs_on(range: &Value, version: Option<&str>) -> bool {
    let (min, max) = (
        range["minVersion"].as_str(),
        range["maxVersionExclusive"].as_str(),
    );
    if min.is_none() && max.is_none() {
        return true;
    }
    version.is_some_and(|version| {
        min.is_none_or(|min| compare_versions(version, min).is_ge())
            && max.is_none_or(|max| compare_versions(version, max).is_lt())
    })
}

/// `stripClaudeContextWindowSuffix`.
fn strip_window(id: &str) -> &str {
    let stripped = id
        .strip_suffix(']')
        .and_then(|rest| rest.rsplit_once('['))
        .map(|(model, _)| model);
    stripped.unwrap_or(id).trim()
}

/// `stripClaudeBackendDecoration`: Bedrock adds a region prefix and a version, Vertex a date.
fn strip_backend(model: &str) -> &str {
    let model = match model.split_once("anthropic.") {
        Some((region, rest))
            if region.is_empty()
                || region.strip_suffix('.').is_some_and(|region| {
                    !region.is_empty()
                        && region.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
                }) =>
        {
            rest
        }
        _ => model,
    };
    let is_version = |tail: &str| {
        let mut parts = tail.splitn(2, ':');
        parts.all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    };
    let model = match model.rsplit_once("-v") {
        Some((name, version)) if is_version(version) => name,
        _ => model,
    };
    model.rsplit_once('@').map_or(model, |(name, _)| name)
}

/// `claudeReportedModels`: the models the CLI lists that the catalogue and the user do not, and
/// whether it listed a gateway's.
fn reported_models(catalog: &Value, config: &Value, reported: &[Value]) -> (Vec<Value>, bool) {
    let id_of = |id: &str| strip_window(id).to_lowercase();
    let in_catalog: HashSet<String> = models(catalog)
        .flat_map(|model| aliases(model).chain([text(&model["slug"])]))
        .map(id_of)
        .collect();
    let custom: HashSet<String> = custom_model_entries(config)
        .iter()
        .map(|entry| id_of(&entry.slug))
        .collect();
    let mut known: HashSet<String> = in_catalog.union(&custom).cloned().collect();
    let mut reports_gateway = false;
    let mut found = Vec::new();
    for info in reported {
        let slug = text(&info["value"]).trim();
        // `default` points at Claude Code's own default model.
        if slug.is_empty() || slug == "default" {
            continue;
        }
        let resolved = strip_window(text(&info["resolvedModel"]));
        let (value_id, resolved_id) = (id_of(slug), resolved.to_lowercase());
        let is_family = FAMILIES.contains(&value_id.as_str());
        let resolves_outside = !resolved_id.is_empty()
            && !in_catalog.contains(&resolved_id)
            && !in_catalog.contains(strip_backend(&resolved_id));
        let from_gateway = if in_catalog.contains(&value_id) {
            resolves_outside && (custom.contains(&value_id) || custom.contains(&resolved_id))
        } else {
            custom.contains(&value_id) || !in_catalog.contains(&resolved_id)
        };
        // Claude Code can report family routes from environment settings even on a cache miss.
        reports_gateway |= from_gateway && !is_family;
        // It lists a model that `ANTHROPIC_DEFAULT_*_MODEL` names only as the family rows.
        let routed =
            is_family && resolves_outside && !in_catalog.contains(strip_date(&resolved_id));
        let ids: Vec<String> = if routed {
            vec![resolved_id]
        } else {
            [value_id, resolved_id]
                .into_iter()
                .filter(|id| !id.is_empty())
                .collect()
        };
        if ids.iter().any(|id| known.contains(id)) {
            continue;
        }
        known.extend(ids);
        let efforts = info["supportedEffortLevels"]
            .as_array()
            .filter(|efforts| info["supportsEffort"] == true && !efforts.is_empty());
        let mut descriptors = json!([]);
        if let Some(efforts) = efforts {
            // `default` is not an effort, so choosing it sends none and Claude Code picks.
            let mut options = vec![json!({"id": "default", "label": "Default", "isDefault": true})];
            options.extend(
                efforts
                    .iter()
                    .map(|id| json!({"id": id, "label": effort_label(text(id))})),
            );
            descriptors = json!([{"id": "effort", "label": "Reasoning", "type": "select", "options": options}]);
        }
        let shown = Some(text(&info["displayName"]).trim()).filter(|name| !name.is_empty());
        let (slug, name) = if routed {
            (resolved, resolved)
        } else {
            (slug, shown.unwrap_or(slug))
        };
        found.push(json!({"slug": slug, "name": name, "isCustom": false,
            "capabilities": {"optionDescriptors": descriptors}}));
    }
    (found, reports_gateway)
}

/// Without the `-YYYYMMDD` Claude's dated ids end in.
fn strip_date(id: &str) -> &str {
    match id.rsplit_once('-') {
        Some((name, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => id,
    }
}

fn effort_label(id: &str) -> &str {
    match id {
        "low" => "Low",
        "medium" => "Medium",
        "high" => "High",
        "xhigh" => "Extra High",
        "max" => "Max",
        other => other,
    }
}

/// `capClaudeCatalogEffort`: Claude Code clamps efforts above a `maxEffortLevel` setting, so those
/// options say so and stay selectable. Of several settings files the lowest cap wins.
fn cap_efforts(catalog: &Value, listed: &mut [Value], settings: Option<&Value>) {
    let Some(settings) = settings else {
        return;
    };
    let sources: Vec<&Value> = match settings["sources"].as_array() {
        Some(sources) => sources.iter().map(|source| &source["settings"]).collect(),
        None => vec![&settings["effective"]],
    };
    let level = |value: &Value| value["maxEffortLevel"].as_str().and_then(effort_rank);
    let caps: Vec<(Option<usize>, HashMap<String, usize>)> = sources
        .into_iter()
        .map(|source| {
            let mut own: HashMap<String, usize> = HashMap::new();
            for (key, settings) in source["modelSettings"].as_object().into_iter().flatten() {
                if let (Some(slug), Some(cap)) = (settings_model(catalog, key), level(settings)) {
                    own.entry(slug)
                        .and_modify(|held| *held = cap.min(*held))
                        .or_insert(cap);
                }
            }
            (level(source), own)
        })
        .collect();
    let uncapped = EFFORTS.len() - 1;
    for model in listed.iter_mut().filter(|model| model["isCustom"] != true) {
        let slug = text(&model["slug"]).to_owned();
        let cap = caps
            .iter()
            .filter_map(|(every, own)| own.get(&slug).copied().or(*every))
            .filter(|cap| *cap < uncapped)
            .min();
        let descriptors = model["capabilities"]["optionDescriptors"].as_array_mut();
        let (Some(cap), Some(descriptors)) = (cap, descriptors) else {
            continue;
        };
        let effort = descriptors
            .iter_mut()
            .find(|descriptor| descriptor["id"] == "effort" && descriptor["type"] == "select");
        let Some(options) = effort.and_then(|effort| effort["options"].as_array_mut()) else {
            continue;
        };
        let highest = options
            .iter()
            .filter_map(|option| {
                Some((
                    effort_rank(text(&option["id"]))?,
                    text(&option["label"]).to_owned(),
                ))
            })
            .filter(|(rank, _)| *rank <= cap)
            .max_by_key(|(rank, _)| *rank);
        let Some((highest, label)) = highest else {
            continue;
        };
        let runtime = Scope::default().entry(&slug).map(|entry| entry.runtime);
        for option in options {
            let id = text(&option["id"]);
            let sent = match runtime
                .as_ref()
                .and_then(|runtime| runtime["effortMap"].get(id))
            {
                Some(mapped) => mapped.as_str(),
                None => Some(id),
            };
            let (own, sent) = (effort_rank(id), sent.and_then(effort_rank));
            let is_above = |rank: Option<usize>| rank.is_some_and(|rank| rank > highest);
            if is_above(own.or(sent)) && is_above(sent.or(own)) {
                option["label"] = json!(format!("{} (capped to {label})", text(&option["label"])));
            }
        }
    }
}

/// `resolveClaudeModelSettingsKey`: a `modelSettings` key names a family, or the most specific
/// model id it contains.
fn settings_model(catalog: &Value, key: &str) -> Option<String> {
    let key = key.trim().to_lowercase();
    let family = key.strip_suffix("[1m]").unwrap_or(&key);
    let found = if FAMILIES.contains(&family) {
        models(catalog).find(|model| aliases(model).any(|alias| alias == family))
    } else {
        let named = models(catalog).filter(|model| key.contains(text(&model["slug"])));
        // The first of the longest, as Node's loop keeps it.
        named.min_by_key(|model| std::cmp::Reverse(text(&model["slug"]).len()))
    };
    Some(text(&found?["slug"]).to_owned())
}

/// `resolveClaudeUpdateRequiredModels`: current models the installed CLI is too old for.
pub(super) fn update_required_models(version: Option<&str>) -> Vec<Value> {
    let Some(version) = version else {
        return Vec::new();
    };
    models(&catalog())
        .filter(|model| model["status"] != "legacy")
        .filter_map(|model| {
            let min = model["adapter"]["claudeCode"]["minVersion"].as_str()?;
            compare_versions(version, min)
                .is_lt()
                .then(|| model_manifest::update_required(model, min))
        })
        .collect()
}

/// `formatClaudeVersionUpgradeMessage`: names the model the CLI needs the smallest update for.
/// `channel` is the newest version this install can reach, and how.
pub(super) fn upgrade_message(version: Option<&str>, channel: Option<&Value>) -> Option<String> {
    let catalog = catalog();
    let mut missing: Vec<(&Value, &str)> = models(&catalog)
        .filter_map(|model| {
            Some((
                model,
                model["adapter"]["claudeCode"]["minVersion"].as_str()?,
            ))
        })
        .filter(|(_, min)| version.is_none_or(|version| compare_versions(version, min).is_lt()))
        .collect();
    missing.sort_by(|(_, a), (_, b)| compare_versions(a, b));
    let (model, min) = *missing.first()?;
    let name = text(&model["name"]);
    let label = version.map_or("the installed version".to_owned(), |v| format!("v{v}"));
    let latest = channel
        .and_then(|channel| channel["latestVersion"].as_str())
        .filter(|latest| !latest.is_empty() && compare_versions(latest, min).is_lt());
    let Some(latest) = latest else {
        return Some(format!(
            "Claude Code {label} is too old for {name}. Upgrade to v{min} or newer to access it."
        ));
    };
    let too_old = format!("Claude Code {label} is too old for {name}, which needs v{min} or newer");
    let from_stable_cask = channel
        .is_some_and(|channel| channel["updateCommand"] == "brew upgrade --cask claude-code");
    Some(if from_stable_cask {
        format!(
            "{too_old}, but the claude-code Homebrew cask only has v{latest}. Switch to the claude-code@latest cask: brew uninstall --cask claude-code && brew install --cask claude-code@latest"
        )
    } else {
        format!(
            "{too_old}, but the newest version this install can update to is v{latest}. Install Claude Code another way or wait for a newer release."
        )
    })
}

/// `scopeClaudeUpgradeMessageToChannel`: the check words the upgrade before the newest version is
/// looked up.
pub(super) fn scope_upgrade_message(snapshot: &mut Value) {
    let channel = &snapshot["versionAdvisory"];
    let version = snapshot["version"].as_str();
    if channel["latestVersion"].as_str().is_none_or(str::is_empty)
        || snapshot["message"].as_str().is_none()
        || snapshot["message"].as_str() != upgrade_message(version, None).as_deref()
    {
        return;
    }
    if let Some(message) = upgrade_message(version, Some(channel)) {
        snapshot["message"] = json!(message);
    }
}

struct Entry {
    slug: String,
    capabilities: Value,
    /// How Claude Code takes the selection.
    runtime: Value,
}

/// The catalogue as one instance's turns use it.
#[derive(Clone, Default)]
pub(super) struct Scope {
    /// `scopeClaudeModelCatalog`: the user's own models, whose names win over the catalogue's
    /// aliases, with the options they were given.
    custom: Vec<(String, Option<Value>)>,
    /// `withClaudeCodeModelRoutes`: the id the backend takes, per catalogue slug.
    routes: HashMap<String, String>,
}

impl Scope {
    pub(super) fn of(config: &Value) -> Self {
        let custom = custom_model_entries(config).into_iter().map(|model| {
            let capabilities = model.capabilities.as_ref().map(with_ultracode_toggle);
            (model.slug, capabilities)
        });
        Self {
            custom: custom.collect(),
            routes: HashMap::new(),
        }
    }

    /// Takes the ids Claude Code listed for first-party models; whether there are any.
    pub(super) fn route(&mut self, reported: &[(String, String)]) -> bool {
        for (value, stands_for) in reported.iter().filter(|(value, _)| value != "default") {
            let wire = strip_window(stands_for);
            let first_party = strip_backend(wire);
            if first_party == wire {
                continue;
            }
            if let Some(entry) = self.entry(first_party) {
                self.routes
                    .entry(entry.slug)
                    .or_insert_with(|| strip_window(value).to_owned());
            }
        }
        !self.routes.is_empty()
    }

    pub(super) fn forget_routes(&mut self) {
        self.routes.clear();
    }

    /// `pinnedAlias`: a custom model named like one of Claude Code's aliases. One a built-in model
    /// is routed to is Claude Code's own.
    pub(super) fn pinned_alias(&self, model: &str, options: &Value) -> Option<String> {
        let api_model = self.api_model(model, options);
        let slug = self.model_slug(model).unwrap_or_else(|| model.to_owned());
        (matches!(api_model.as_str(), "opus" | "sonnet" | "haiku" | "fable") && slug == api_model)
            .then_some(api_model)
    }

    /// `resolveClaudeCatalogModel`: exact slugs first, then aliases ignoring case.
    fn entry(&self, model: &str) -> Option<Entry> {
        let wanted = model.trim();
        if wanted.is_empty() {
            return None;
        }
        let catalog = catalog();
        let is_hidden = |alias: &str| {
            self.custom
                .iter()
                .any(|(slug, _)| slug.eq_ignore_ascii_case(alias))
        };
        let custom = || {
            let (slug, capabilities) = self.custom.iter().find(|(slug, _)| slug == wanted)?;
            Some(Entry {
                slug: slug.clone(),
                capabilities: capabilities.clone()?,
                runtime: Value::Null,
            })
        };
        let listed = models(&catalog).find(|model| model["slug"] == wanted);
        if listed.is_none()
            && let Some(custom) = custom()
        {
            return Some(custom);
        }
        let found = listed.or_else(|| {
            models(&catalog).find(|model| {
                aliases(model).any(|alias| alias.eq_ignore_ascii_case(wanted) && !is_hidden(alias))
            })
        })?;
        let profile = &catalog["profiles"][text(&found["profile"])];
        Some(Entry {
            slug: text(&found["slug"]).to_owned(),
            capabilities: with_ultracode_toggle(&profile["capabilities"]),
            runtime: profile["adapter"]["claudeCode"].clone(),
        })
    }
}

impl Entry {
    fn descriptor(&self, id: &str) -> Option<&Value> {
        let descriptors = self.capabilities["optionDescriptors"].as_array()?;
        descriptors.iter().find(|descriptor| descriptor["id"] == id)
    }

    /// A select option's value: the selection when the model offers it, else its default.
    fn choice(&self, id: &str, selections: &Map<String, Value>) -> Option<String> {
        let descriptor = self
            .descriptor(id)
            .filter(|descriptor| descriptor["type"] == "select")?;
        let options = descriptor["options"].as_array()?;
        let has = |id: &str| options.iter().any(|option| option["id"] == id);
        let default = || {
            let default = options.iter().find(|option| option["isDefault"] == true)?;
            default["id"].as_str().map(str::to_owned)
        };
        let selected = selections.get(id).and_then(Value::as_str).map(str::trim);
        let injected = |value: &str| {
            let values = descriptor["promptInjectedValues"].as_array();
            values.is_some_and(|values| values.iter().any(|known| known == value))
        };
        match selected.filter(|value| !value.is_empty()) {
            Some(value) if options.is_empty() => Some(value.to_owned()),
            Some(value) if has(value) && injected(value) => default(),
            Some(value) if has(value) => Some(value.to_owned()),
            _ => {
                let current = descriptor["currentValue"].as_str().map(str::to_owned);
                current.or_else(default)
            }
        }
    }

    /// `withLegacyUltracodeEffort`: Ultracode was an effort level before it became a switch.
    fn selections(&self, options: &Value) -> Map<String, Value> {
        let mut selections = Map::new();
        for option in options.as_array().into_iter().flatten() {
            let id = text(&option["id"]);
            selections
                .entry(id)
                .or_insert_with(|| option["value"].clone());
        }
        let has_toggle = self
            .descriptor("ultracode")
            .is_some_and(|descriptor| descriptor["type"] == "boolean");
        if has_toggle && selections.get("effort") == Some(&json!("ultracode")) {
            selections.insert("effort".into(), json!("xhigh"));
            selections.entry("ultracode").or_insert(json!(true));
        }
        selections
    }
}

fn selected<'a>(options: &'a Value, id: &str) -> Option<&'a Value> {
    let selection = options
        .as_array()?
        .iter()
        .find(|option| option["id"] == id)?;
    selection.get("value")
}

impl Scope {
    /// `resolveClaudeCatalogModel(...).model.slug`.
    pub(super) fn model_slug(&self, model: &str) -> Option<String> {
        self.entry(model).map(|entry| entry.slug)
    }

    /// `resolveClaudeReportedModelSlug`: Claude reports dated ids that the catalogue may not list.
    pub(super) fn reported_slug(&self, reported: &str) -> String {
        self.model_slug(reported)
            .or_else(|| self.model_slug(strip_date(reported)))
            .unwrap_or_else(|| reported.to_owned())
    }

    /// Whether the model's select option `id` offers `value` (`claudeSubagentModelSelection`).
    pub(super) fn offers_option(&self, model: &str, id: &str, value: &str) -> bool {
        let Some(entry) = self.entry(model) else {
            return false;
        };
        let select = entry
            .descriptor(id)
            .filter(|descriptor| descriptor["type"] == "select");
        let options = select.and_then(|descriptor| descriptor["options"].as_array());
        options.is_some_and(|options| options.iter().any(|option| option["id"] == value))
    }

    /// `resolveClaudeCatalogContextWindowTokens`: the fixed window, else the selected window's size.
    pub(super) fn context_window(&self, model: &str, options: &Value) -> Option<i64> {
        let entry = self.entry(model)?;
        if let Some(fixed) = entry.runtime["fixedContextWindowTokens"]
            .as_i64()
            .filter(|size| *size != 0)
        {
            return Some(fixed);
        }
        let window = entry.choice("contextWindow", &entry.selections(options))?;
        entry.runtime["contextWindowTokens"][window.as_str()].as_i64()
    }

    /// `resolveClaudeCatalogEffort` then `normalizeClaudeCatalogEffort`: the effort Claude Code is
    /// launched with (the catalogue's `effortMap` renames or drops some levels).
    pub(super) fn effort(&self, model: &str, options: &Value) -> Option<String> {
        let Some(entry) = self.entry(model) else {
            let raw = selected(options, "effort")
                .and_then(Value::as_str)
                .map(str::trim);
            return raw.filter(|raw| EFFORTS.contains(raw)).map(str::to_owned);
        };
        let effort = entry.choice("effort", &entry.selections(options))?;
        match entry.runtime["effortMap"].get(&effort) {
            Some(mapped) => mapped.as_str().map(str::to_owned),
            None => Some(effort),
        }
    }

    /// `applyClaudePromptEffortPrefix`: an effort Claude Code only knows as a word in the prompt.
    pub(super) fn prompt_text(&self, selection: &Value, prompt: &str) -> String {
        let trimmed = super::opencode::trim_message_text(prompt);
        let effort = selected(&selection["options"], "effort")
            .and_then(Value::as_str)
            .map(str::trim);
        let injected = effort == Some("ultrathink")
            && self.entry(text(&selection["model"])).is_some_and(|entry| {
                let descriptors = entry.capabilities["optionDescriptors"].as_array();
                descriptors.into_iter().flatten().any(|descriptor| {
                    let values = descriptor["promptInjectedValues"].as_array();
                    values.is_some_and(|values| values.iter().any(|value| value == "ultrathink"))
                })
            });
        if !injected
            || trimmed.is_empty()
            || super::opencode::starts_with_command(&trimmed)
            || trimmed.trim_start().starts_with("Ultrathink:")
        {
            return trimmed;
        }
        format!("Ultrathink:\n{trimmed}")
    }

    /// `compileClaudeModelSelection(...).settings`: the selection's switches as Claude settings.
    pub(super) fn selection_settings(&self, model: &str, options: &Value) -> Map<String, Value> {
        let entry = self.entry(model);
        let has_switch = |id: &str| {
            let descriptor = entry.as_ref().and_then(|entry| entry.descriptor(id));
            descriptor.is_some_and(|descriptor| descriptor["type"] == "boolean")
        };
        let is_on = |id: &str| {
            selected(options, id)
                .filter(|value| value.is_boolean())
                .cloned()
        };
        let mut settings = Map::new();
        if (entry.is_none() || has_switch("thinking"))
            && let Some(thinking) = is_on("thinking")
        {
            settings.insert("alwaysThinkingEnabled".into(), thinking);
        }
        if has_switch("fastMode") {
            settings.insert("fastMode".into(), is_on("fastMode").unwrap_or(json!(false)));
        }
        if let Some(entry) = &entry
            && let Some(descriptor) = entry.descriptor("ultracode")
        {
            let selections = entry.selections(options);
            let chosen = selections
                .get("ultracode")
                .filter(|value| value.is_boolean());
            let value = chosen.unwrap_or(&descriptor["currentValue"]);
            if value.is_boolean() {
                settings.insert("ultracode".into(), value.clone());
            }
        }
        settings
    }

    /// `claudeLiveSelectionFlagSettings(compileClaudeModelSelection(...))`: what
    /// `apply_flag_settings` carries for a live selection change.
    pub(super) fn flag_settings(&self, model: &str, options: &Value) -> Value {
        let selection = self.selection_settings(model, options);
        let switch = |id: &str| selection.get(id).cloned().unwrap_or(Value::Null);
        let mut settings = Map::new();
        if let Some(effort) = self.effort(model, options) {
            settings.insert("effortLevel".into(), Value::String(effort));
        }
        settings.insert("fastMode".into(), switch("fastMode"));
        settings.insert("ultracode".into(), switch("ultracode"));
        Value::Object(settings)
    }

    /// `resolveClaudeCatalogApiModelId`: the canonical slug plus any option suffix (`[1m]`), or
    /// the id the backend takes for it.
    pub(super) fn api_model(&self, model: &str, options: &Value) -> String {
        self.named_model(model, options, &self.routes)
    }

    /// The model's id without any backend's.
    pub(super) fn own_model(&self, model: &str, options: &Value) -> String {
        self.named_model(model, options, &HashMap::new())
    }

    fn named_model(
        &self,
        model: &str,
        options: &Value,
        routes: &HashMap<String, String>,
    ) -> String {
        let Some(entry) = self.entry(model) else {
            return model.to_owned();
        };
        let selections = entry.selections(options);
        let suffixes = entry.runtime["modelSuffixes"].as_object();
        let suffix = suffixes.into_iter().flatten().find_map(|(option, values)| {
            let value = entry.choice(option, &selections)?;
            values[value.as_str()]
                .as_str()
                .filter(|suffix| !suffix.is_empty())
        });
        let slug = routes.get(&entry.slug).unwrap_or(&entry.slug);
        format!("{slug}{}", suffix.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ultracode_is_a_switch_that_runs_at_xhigh() {
        let models = all_models(&Value::Null);
        let opus = models
            .iter()
            .find(|m| m["slug"] == "claude-opus-5-5")
            .unwrap();
        assert_eq!(opus["isDefault"], true);
        let descriptors = &opus["capabilities"]["optionDescriptors"];
        assert_eq!(descriptors[1]["id"], "ultracode");
        let options = descriptors[0]["options"].as_array().unwrap();
        assert!(options.iter().all(|option| option["id"] != "ultracode"));

        let old = json!([{"id": "effort", "value": "ultracode"}]);
        assert_eq!(
            Scope::default().effort("opus", &old).as_deref(),
            Some("xhigh")
        );
        assert_eq!(
            Scope::default().selection_settings("opus", &old)["ultracode"],
            true
        );
    }

    #[test]
    fn a_cap_marks_the_efforts_above_it() {
        let settings = json!({"sources": [
            {"settings": {"maxEffortLevel": "high"}},
            {"settings": {"maxEffortLevel": "max", "modelSettings": {"claude-opus-5-5-20260101": {"maxEffortLevel": "medium"}}}},
        ]});
        let (models, _) = installed_models(Some("9.0.0"), &Value::Null, &[], Some(&settings));
        let label = |slug: &str, id: &str| {
            let model = models.iter().find(|m| m["slug"] == slug).unwrap();
            let options = model["capabilities"]["optionDescriptors"][0]["options"]
                .as_array()
                .unwrap();
            options.iter().find(|option| option["id"] == id).unwrap()["label"].clone()
        };
        assert_eq!(label("claude-opus-5-5", "high"), "High (capped to Medium)");
        assert_eq!(label("claude-opus-5-5", "medium"), "Medium");
        assert_eq!(label("claude-opus-5", "max"), "Max (capped to High)");
    }
}
