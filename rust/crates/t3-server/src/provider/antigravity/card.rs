//! What clients see of an Antigravity instance (`AntigravityProvider.ts`). Its health check never
//! opens a session, so the account, the models and the commands are what sessions reported last.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{Map, Value, json};

use super::super::acp_flavor::ConfigState;
use super::super::lock;
use super::profile::Auth;
use crate::time::now_iso;

pub(crate) const DEFAULT_MODEL: &str = "antigravity-default";
const MAX_WORKSPACES: usize = 32;
const MODES: [&str; 3] = ["approval-required", "auto-accept-edits", "full-access"];
/// Auto is offered only where the session has agy's own Auto; elsewhere it runs supervised.
const MODES_WITH_AUTO: [&str; 4] = [
    "approval-required",
    "auto-accept-edits",
    "auto",
    "full-access",
];

/// How a health check ended.
pub(super) enum Checked {
    Ready {
        /// `None` for an executable that does not tell.
        version: Option<String>,
        /// The version an executable had that is another one now.
        invalidated: Option<String>,
        generates_text: bool,
    },
    Failed {
        version: Option<String>,
        message: String,
        missing: bool,
    },
}

struct State {
    draft: Value,
    /// Moves with every sign-in and sign-out, so that a check from before does not undo it.
    account: u64,
    /// The thinking option each model reported when it was selected; `None` when it has none. It
    /// has no `currentValue` until a new session told the model's own default.
    thinking: HashMap<String, Option<Value>>,
    default_model: Option<String>,
    /// What the registry's last scan found by folder.
    skills: HashMap<String, Value>,
    /// The commands of folders whose entry a scan dropped.
    commands: HashMap<String, Value>,
}

pub(super) struct Card {
    enabled: bool,
    auth_type: String,
    auth_label: &'static str,
    uses_key: bool,
    modes_file: PathBuf,
    state: Mutex<State>,
}

/// A session's own setup, or what a running one reports.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Seen {
    /// A new session has every model's own default.
    Fresh,
    /// A thread chose what it runs with.
    Chosen,
}

pub(super) fn select_options(option: &Value) -> Vec<&Value> {
    option["options"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| match entry["options"].as_array() {
            Some(group) if entry.get("value").is_none() => group.iter().collect(),
            _ => vec![entry],
        })
        .collect()
}

pub(super) fn thinking_option(options: &[Value]) -> Option<&Value> {
    options
        .iter()
        .find(|option| option["category"] == "thought_level")
        .filter(|option| option["type"] == "select")
}

fn model_option(options: &[Value]) -> Option<&Value> {
    options
        .iter()
        .find(|option| option["id"] == "model" || option["category"] == "model")
}

/// `legacyAntigravityFamily`: the listed model a runtime 1.3 id belongs to; 1.4 lists
/// `gemini-3.8-flash` where 1.3 listed `gemini-3.8-flash-high`.
pub(super) fn legacy_family<'a>(listed: &[&'a str], model: &str) -> Option<&'a str> {
    listed
        .iter()
        .filter(|family| {
            model
                .strip_prefix(**family)
                .is_some_and(|rest| rest.starts_with('-'))
        })
        // The first of equally long ones.
        .rev()
        .max_by_key(|family| family.len())
        .copied()
}

fn thinking_capabilities(thinking: Option<&Value>) -> Value {
    let descriptor = thinking.and_then(|option| {
        let mut asked = option.clone();
        let chosen = option.get("currentValue").cloned();
        asked["currentValue"] = chosen.clone().unwrap_or_else(|| json!(""));
        let mut descriptor = super::super::status_acp::option_descriptors(&[asked], None)
            .into_iter()
            .next()?;
        if descriptor["type"] != "select" {
            return None;
        }
        if chosen.is_none() {
            descriptor.as_object_mut()?.shift_remove("currentValue");
        }
        Some(descriptor)
    });
    json!({"optionDescriptors": descriptor.into_iter().collect::<Vec<_>>()})
}

/// `mergeLiveThinkingConfig`.
fn chosen_thinking(known: Option<&Option<Value>>, next: Option<&Value>) -> Option<Value> {
    let mut next = next?.clone();
    let default = known
        .and_then(Option::as_ref)
        .and_then(|known| known.get("currentValue"));
    match default {
        Some(default) => {
            if select_options(&next)
                .iter()
                .any(|option| option["value"] == *default)
            {
                next["currentValue"] = default.clone();
            }
        }
        // The value is the thread's choice, not the model's default.
        None => {
            next.as_object_mut()?.shift_remove("currentValue");
        }
    }
    Some(next)
}

fn is_other_account(known: &Value, next: Option<&str>) -> bool {
    matches!((known["email"].as_str(), next), (Some(known), Some(next)) if known != next)
}

/// The account a session started with.
#[derive(Clone, Copy, Default)]
pub(super) struct Account<'a> {
    /// What [`Card::account`] said before anything was read.
    pub count: u64,
    pub email: Option<&'a str>,
}

impl State {
    fn observe(&mut self, options: &[Value], seen: Seen) {
        let Some(model) = model_option(options)
            .filter(|option| option["type"] == "select")
            .and_then(|option| option["currentValue"].as_str())
            .filter(|model| !model.is_empty())
        else {
            return;
        };
        let next = thinking_option(options);
        let next = match seen {
            Seen::Fresh => next.cloned(),
            Seen::Chosen => chosen_thinking(self.thinking.get(model), next),
        };
        self.thinking.insert(model.to_owned(), next);
    }

    /// `buildAntigravityModelsFromSession`.
    fn models(&self, setup: &ConfigState, seen: Seen) -> Vec<Value> {
        let config = model_option(&setup.config_options);
        let select = config.filter(|option| option["type"] == "select");
        let current = match (select, &setup.models) {
            (Some(option), _) => option["currentValue"].as_str(),
            (None, Some(models)) => models["currentModelId"].as_str(),
            _ => None,
        };
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let entries: Vec<(String, String)> = match (select, config, &setup.models) {
            (Some(option), ..) => select_options(option)
                .iter()
                .map(|entry| (text(&entry["value"]), text(&entry["name"])))
                .collect(),
            (None, None, Some(models)) => models["availableModels"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|model| (text(&model["modelId"]), text(&model["name"])))
                .collect(),
            _ => Vec::new(),
        };
        let default = match &self.default_model {
            Some(default) if entries.iter().any(|(value, _)| value == default) => {
                Some(default.as_str())
            }
            None if seen == Seen::Chosen => None,
            _ => current,
        };
        let own_thinking = thinking_option(&setup.config_options);
        let mut seen_ids: Vec<&str> = Vec::new();
        // The agent can list two ids under one name.
        let mut names: Vec<String> = Vec::new();
        let mut models = Vec::new();
        for (value, name) in &entries {
            if value.trim().is_empty() || seen_ids.contains(&value.as_str()) {
                continue;
            }
            seen_ids.push(value);
            let base = if name.trim().is_empty() { value } else { name };
            let name = if names.contains(base) {
                format!("{base} ({value})")
            } else {
                base.clone()
            };
            names.push(base.clone());
            let thinking = if seen == Seen::Fresh && Some(value.as_str()) == current {
                own_thinking
            } else {
                self.thinking.get(value).and_then(Option::as_ref)
            };
            let mut model = json!({"slug": value, "name": name, "isCustom": false});
            if Some(value.as_str()) == default {
                model["isDefault"] = json!(true);
                model["aliases"] = json!([DEFAULT_MODEL]);
            }
            model["capabilities"] = thinking_capabilities(thinking);
            models.push(model);
        }
        models
    }

    fn workspace(&self, cwd: &str) -> Option<&Value> {
        self.draft["workspaceSnapshots"]
            .as_array()?
            .iter()
            .find(|entry| entry["cwd"] == cwd)
    }

    fn set_workspace(&mut self, cwd: &str, commands: Value, checked_at: &str) {
        let scanned = self.skills.get(cwd).cloned();
        let known = self.workspace(cwd).map(|entry| entry["skills"].clone());
        let mut entry = json!({"cwd": cwd, "checkedAt": checked_at, "slashCommands": commands,
            "skills": scanned.clone().or(known).unwrap_or_else(|| json!([]))});
        if scanned.is_none() {
            entry["slashCommandsPending"] = json!(true);
        }
        let mut entries = self.draft["workspaceSnapshots"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        entries.retain(|known| known["cwd"] != cwd);
        entries.push(entry);
        let excess = entries.len().saturating_sub(MAX_WORKSPACES);
        entries.drain(..excess);
        self.draft["workspaceSnapshots"] = json!(entries);
    }

    fn set(&mut self, key: &str, value: Option<Value>) {
        if let Some(draft) = self.draft.as_object_mut() {
            match value {
                Some(value) => {
                    draft.insert(key.to_owned(), value);
                }
                None => {
                    draft.shift_remove(key);
                }
            }
        }
    }

    fn set_email(&mut self, email: Option<&str>) {
        if let Some(auth) = self.draft["auth"].as_object_mut() {
            auth.shift_remove("email");
            if let Some(email) = email {
                auth.insert("email".into(), json!(email));
            }
        }
    }
}

impl Card {
    pub(super) fn new(enabled: bool, auth: &Auth, modes_file: PathBuf, cached: &Value) -> Self {
        let saved = std::fs::read_to_string(&modes_file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .filter(|saved| saved["authMethod"] == auth.method.as_str())
            .map(|saved| saved["modes"].clone())
            .filter(|modes| {
                modes.as_array().is_some_and(|modes| {
                    modes
                        .iter()
                        .all(|mode| MODES_WITH_AUTO.iter().any(|known| mode == known))
                })
            });
        // The health check does not run a session, so the version and commands start as last known.
        let known = cached["driver"] == "antigravity" && cached["auth"]["type"] == auth.method;
        let known = if known { cached } else { &Value::Null };
        let message = if enabled {
            "Checking Antigravity availability."
        } else {
            "Antigravity is disabled in T3 Code settings."
        };
        let list = |value: &Value| value.as_array().cloned().unwrap_or_default();
        let draft = json!({
            "installed": false,
            "version": known["version"],
            "status": if enabled { "warning" } else { "disabled" },
            "auth": {"status": "unknown", "type": auth.method},
            "checkedAt": now_iso(),
            "message": message,
            "models": [],
            "slashCommands": list(&known["slashCommands"]),
            "skills": [],
            "supportedRuntimeModes": saved.unwrap_or_else(|| json!(MODES)),
            "supportsTextGeneration": false,
            "workspaceSnapshots": [],
        });
        Self {
            enabled,
            auth_type: auth.method.clone(),
            auth_label: auth.label(),
            uses_key: !auth.uses_browser(),
            modes_file,
            state: Mutex::new(State {
                draft,
                account: 0,
                thinking: HashMap::new(),
                default_model: None,
                skills: HashMap::new(),
                commands: HashMap::new(),
            }),
        }
    }

    pub(super) fn draft(&self) -> Value {
        lock(&self.state).draft.clone()
    }

    pub(super) fn account(&self) -> u64 {
        lock(&self.state).account
    }

    pub(super) fn is_other_account(&self, email: Option<&str>) -> bool {
        is_other_account(&lock(&self.state).draft["auth"], email)
    }

    fn sign_in_message(&self) -> String {
        if self.uses_key {
            format!(
                "Connect with {} to use Antigravity and load models.",
                self.auth_label
            )
        } else {
            "Sign in with Google to use Antigravity.".to_owned()
        }
    }

    fn unchecked_message(&self) -> String {
        if self.uses_key {
            format!(
                "Antigravity is installed. Connect with {} to load models.",
                self.auth_label
            )
        } else {
            "Antigravity is installed. Google account access is not checked yet.".to_owned()
        }
    }

    /// `applyCheck`: `account` is what [`Self::account`] said before the check. With `keep_ready` a
    /// failure over a ready card is told but not remembered.
    pub(super) fn check(
        &self,
        checked: &Checked,
        account: u64,
        email: Option<&str>,
        keep_ready: bool,
    ) -> Value {
        let mut held = lock(&self.state);
        if held.account != account {
            return held.draft.clone();
        }
        let before = held.draft.clone();
        let auth_status = before["auth"]["status"].as_str().unwrap_or_default();
        let is_signed_in = auth_status == "authenticated";
        let is_signed_out = auth_status == "unauthenticated";
        let usage_denied = before["usageLimits"]["needsUsageAccess"] == true;
        let (error, missing) = match checked {
            Checked::Ready { .. } => (None, false),
            Checked::Failed {
                message, missing, ..
            } => (Some(message.clone()), *missing),
        };
        let version = match checked {
            Checked::Ready {
                version: Some(version),
                ..
            }
            | Checked::Failed {
                version: Some(version),
                ..
            } => json!(version),
            Checked::Ready {
                invalidated: Some(old),
                ..
            } if before["version"] == old.as_str() => Value::Null,
            _ => before["version"].clone(),
        };
        let message = error.clone().or_else(|| {
            if is_signed_in {
                None
            } else if is_signed_out {
                Some(self.sign_in_message())
            } else {
                Some(self.unchecked_message())
            }
        });
        let status = match (&error, is_signed_in) {
            (Some(_), _) => "error",
            (None, true) => "ready",
            (None, false) => "warning",
        };
        held.set_email(email.filter(|_| !is_signed_out && !usage_denied));
        held.set("installed", Some(json!(!missing)));
        held.set("version", Some(version));
        held.set("status", Some(json!(status)));
        held.set("checkedAt", Some(json!(now_iso())));
        // Node sends limits it knows to be unknown as null.
        if missing || is_other_account(&before["auth"], email) || before["usageLimits"].is_null() {
            held.set("usageLimits", Some(Value::Null));
        }
        if missing {
            for key in ["models", "slashCommands", "skills", "workspaceSnapshots"] {
                held.set(key, Some(json!([])));
            }
            held.set("supportsTextGeneration", Some(json!(false)));
        }
        if let Checked::Ready { generates_text, .. } = checked {
            let generates = *generates_text && !is_signed_out;
            held.set("supportsTextGeneration", Some(json!(generates)));
        }
        held.set("message", message.map(Value::String));
        let next = held.draft.clone();
        if keep_ready && error.is_some() && before["status"] == "ready" {
            held.draft = before;
        }
        next
    }

    /// `onSessionStarted`: whether the account's limits are to be read.
    pub(super) fn session_started(
        &self,
        version: Option<&str>,
        setup: &ConfigState,
        cwd: Option<&str>,
        seen: Seen,
        account: Account<'_>,
        generates_text: bool,
    ) -> bool {
        let mut held = lock(&self.state);
        if !self.enabled {
            return false;
        }
        let model = match model_option(&setup.config_options) {
            Some(option) if option["type"] == "select" => option["currentValue"].as_str(),
            _ => setup
                .models
                .as_ref()
                .and_then(|models| models["currentModelId"].as_str()),
        };
        if let (Seen::Fresh, Some(model)) = (seen, model.filter(|model| !model.is_empty())) {
            held.default_model = Some(model.to_owned());
        }
        held.observe(&setup.config_options, seen);
        let usage = &held.draft["usageLimits"];
        let no_usage = usage.is_null() || !usage["unavailable"].is_null();
        let usage_denied = usage["needsUsageAccess"] == true;
        let other_account = is_other_account(&held.draft["auth"], account.email);
        let reads_usage = other_account || no_usage;
        if held.account != account.count && held.draft["auth"]["status"] == "unauthenticated" {
            return reads_usage;
        }
        let now = now_iso();
        let has_auto = setup
            .mode_state()
            .is_some_and(|(_, modes)| modes.iter().any(|mode| mode == "auto"));
        let modes = if has_auto {
            json!(MODES_WITH_AUTO)
        } else {
            json!(MODES)
        };
        let previous_modes = held.draft["supportedRuntimeModes"].clone();
        let models = held.models(setup, seen);
        held.account += 1;
        held.set("message", None);
        held.set("installed", Some(json!(true)));
        held.set("status", Some(json!("ready")));
        if let Some(version) = version.filter(|version| !version.is_empty()) {
            held.set("version", Some(json!(version)));
        }
        let auth = json!({"status": "authenticated", "type": self.auth_type,
            "label": self.auth_label});
        held.set("auth", Some(auth));
        held.set_email(account.email.filter(|_| !usage_denied));
        held.set("checkedAt", Some(json!(now)));
        held.set("models", Some(json!(models)));
        held.set("supportedRuntimeModes", Some(modes.clone()));
        held.set("supportsTextGeneration", Some(json!(generates_text)));
        if other_account {
            held.set("usageLimits", Some(Value::Null));
        }
        if let Some(cwd) = cwd {
            let commands = held
                .workspace(cwd)
                .map(|entry| entry["slashCommands"].clone())
                .or_else(|| held.commands.get(cwd).cloned())
                .unwrap_or_else(|| held.draft["slashCommands"].clone());
            held.set_workspace(cwd, commands, &now);
        }
        drop(held);
        self.remember_modes(&previous_modes, &modes);
        reads_usage
    }

    fn remember_modes(&self, previous: &Value, next: &Value) {
        if previous == next {
            return;
        }
        let saved = json!({"authMethod": self.auth_type, "modes": next}).to_string();
        let saved = crate::ownership::write_atomically(&self.modes_file, saved.as_bytes());
        if saved.is_err() {
            eprintln!("antigravity: Could not save Antigravity permission modes.");
        }
    }

    /// `onConfigOptionsUpdated`: whether the models changed.
    pub(super) fn options_changed(&self, options: &[Value], seen: Seen) -> bool {
        let mut held = lock(&self.state);
        held.observe(options, seen);
        let setup = ConfigState::from_setup(&json!({"configOptions": options}));
        let models = json!(held.models(&setup, seen));
        if held.draft["auth"]["status"] != "authenticated" || held.draft["models"] == models {
            return false;
        }
        held.set("models", Some(models));
        true
    }

    /// `onAvailableCommands`.
    pub(super) fn commands_changed(&self, commands: &[Value], cwd: Option<&str>) {
        let mut held = lock(&self.state);
        if !self.enabled || held.draft["auth"]["status"] == "unauthenticated" {
            return;
        }
        let mut names: Vec<&str> = Vec::new();
        let mut listed = Vec::new();
        for command in commands {
            let name = command["name"].as_str().unwrap_or_default();
            if name.trim().is_empty() || names.contains(&name) {
                continue;
            }
            names.push(name);
            let text = |value: &Value| {
                let text = value.as_str().unwrap_or_default().trim();
                (!text.is_empty()).then(|| json!(text))
            };
            let mut entry = json!({"name": name});
            if let Some(description) = text(&command["description"]) {
                entry["description"] = description;
            }
            if let Some(hint) = text(&command["input"]["hint"]) {
                entry["input"] = json!({"hint": hint});
            }
            listed.push(entry);
        }
        let listed = json!(listed);
        held.set("slashCommands", Some(listed.clone()));
        if let Some(cwd) = cwd {
            held.set_workspace(cwd, listed, &now_iso());
        }
    }

    /// `clearAccountMetadata`: signed out, here or by Google.
    pub(super) fn signed_out(&self) {
        if !self.enabled {
            return;
        }
        let mut held = lock(&self.state);
        let previous_modes = held.draft["supportedRuntimeModes"].clone();
        held.account += 1;
        let mut auth = Map::from_iter([("status".to_owned(), json!("unauthenticated"))]);
        if self.uses_key {
            auth.insert("type".into(), json!(self.auth_type));
            auth.insert("label".into(), json!(self.auth_label));
        }
        held.set("auth", Some(Value::Object(auth)));
        held.set("status", Some(json!("warning")));
        held.set("message", Some(json!(self.sign_in_message())));
        held.set("checkedAt", Some(json!(now_iso())));
        for key in ["models", "slashCommands", "skills", "workspaceSnapshots"] {
            held.set(key, Some(json!([])));
        }
        held.set("supportedRuntimeModes", Some(json!(MODES)));
        held.set("supportsTextGeneration", Some(json!(false)));
        held.set("usageLimits", Some(Value::Null));
        held.skills.clear();
        held.commands.clear();
        held.thinking.clear();
        held.default_model = None;
        drop(held);
        self.remember_modes(&previous_modes, &json!(MODES));
    }

    /// The new sign-in may be another account's, whose limits are not known.
    pub(super) fn forget_usage(&self) {
        lock(&self.state).set("usageLimits", None);
    }

    /// A finished quota read.
    pub(super) fn usage_read(&self, probed: Value) {
        let mut held = lock(&self.state);
        let known = held.draft["usageLimits"].clone();
        let usage = super::super::status_merge::resolve_usage(&known, probed);
        held.set("usageLimits", Some(usage));
    }

    /// `denyUsage`: the limits to publish, `None` when they are already denied. The address is read
    /// with the same access, so it goes with it.
    pub(super) fn deny_usage(&self) -> Option<Value> {
        let mut held = lock(&self.state);
        if held.draft["usageLimits"]["needsUsageAccess"] == true {
            return None;
        }
        let denied = json!({"checkedAt": now_iso(), "windows": [], "needsUsageAccess": true});
        held.set_email(None);
        held.set("usageLimits", Some(denied.clone()));
        Some(denied)
    }

    /// `snapshotForCwd`: the commands of a folder a scan found `skills` in, `None` for the ones the
    /// instance has.
    pub(super) fn scanned(&self, cwd: &str, skills: &Value) -> Option<Value> {
        let mut held = lock(&self.state);
        held.skills.insert(cwd.to_owned(), skills.clone());
        let own = held
            .workspace(cwd)
            .map(|entry| entry["slashCommands"].clone());
        if let Some(own) = &own {
            held.commands.insert(cwd.to_owned(), own.clone());
            let mut entries = held.draft["workspaceSnapshots"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            entries.retain(|entry| entry["cwd"] != cwd);
            held.set("workspaceSnapshots", Some(json!(entries)));
        }
        own.or_else(|| held.commands.get(cwd).cloned())
    }

    pub(super) fn has_goals(&self) -> bool {
        lock(&self.state).draft["slashCommands"]
            .as_array()
            .is_some_and(|commands| commands.iter().any(|command| command["name"] == "goal"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(model: &str, thinking: &str) -> ConfigState {
        ConfigState::from_setup(&json!({"configOptions": [
            {"id": "model", "category": "model", "type": "select", "currentValue": model,
                "options": [{"value": "gemini-3.8-flash", "name": "Flash"},
                    {"value": "gemini-4-argon", "name": "Flash"}]},
            {"id": "thinking", "name": "Thinking", "category": "thought_level", "type": "select",
                "currentValue": thinking,
                "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]}]}))
    }

    #[test]
    fn a_threads_own_choice_is_not_shown_as_the_models_default() {
        let folder = tempfile::tempdir().expect("a folder");
        let auth = Auth::of(&json!({}));
        let card = Card::new(true, &auth, folder.path().join("modes.json"), &Value::Null);
        let flash = setup("gemini-3.8-flash", "low");
        card.session_started(
            Some("1.5.2"),
            &flash,
            None,
            Seen::Fresh,
            Account::default(),
            true,
        );
        let chosen = setup("gemini-4-argon", "high");
        card.options_changed(&chosen.config_options, Seen::Chosen);
        let models = card.draft()["models"].clone();
        assert_eq!(models[0]["isDefault"], true);
        assert_eq!(models[1]["name"], "Flash (gemini-4-argon)");
        let level =
            |model: usize| &models[model]["capabilities"]["optionDescriptors"][0]["currentValue"];
        assert_eq!((level(0), level(1)), (&json!("low"), &Value::Null));
    }

    #[test]
    fn a_check_from_before_a_sign_out_does_not_undo_it() {
        let folder = tempfile::tempdir().expect("a folder");
        let auth = Auth::of(&json!({}));
        let card = Card::new(true, &auth, folder.path().join("modes.json"), &Value::Null);
        let account = card.account();
        card.signed_out();
        let ready = Checked::Ready {
            version: Some("1.5.2".into()),
            invalidated: None,
            generates_text: true,
        };
        let shown = card.check(&ready, account, None, false);
        assert_eq!(shown["message"], "Sign in with Google to use Antigravity.");
        assert_eq!(shown["installed"], false);
    }

    #[test]
    fn an_old_id_belongs_to_the_longest_listed_family() {
        let listed = ["gemini-3.8", "gemini-3.8-flash", "gemini-4"];
        assert_eq!(
            legacy_family(&listed, "gemini-3.8-flash-high"),
            Some("gemini-3.8-flash")
        );
        assert_eq!(
            legacy_family(&listed, "gemini-3.8-flash"),
            Some("gemini-3.8")
        );
        assert_eq!(legacy_family(&listed, "gemini-40"), None);
    }
}
