//! `policy/managedProviders.ts`: how a policy's `limits.providers` and `limits.maxRuntimeMode`
//! shape provider instances. Pinned fields are laid over instances on every read and never
//! written to the user's settings file. A ceiling takes each driver's launch fields and its whole
//! `environment`, which can carry `CLAUDE_CONFIG_DIR`, `PATH`, or `NODE_OPTIONS`; a deny list
//! would miss the next one.

use serde_json::{Map, Value, json};

use super::settings_schema::same_json;
use crate::server_config::instance_enabled;

/// A driver a policy may name (`KNOWN_DRIVERS`).
struct KnownDriver {
    driver: &'static str,
    label: &'static str,
    /// The fields deciding what the provider starts and reads on startup (`LAUNCH_CONFIG_FIELDS`).
    launch: &'static [&'static str],
    has_default_instance: bool,
    /// Fields that make an instance launch without what a pin sets, each held at the value given
    /// here, which clients still send when they add an instance (`PIN_BYPASS_FIELDS`).
    bypass: &'static [(&'static str, &'static str)],
    /// The driver's home variable, and the settings that rewrite it at launch.
    home: Option<(&'static str, &'static [&'static str])>,
}

const fn known(
    driver: &'static str,
    label: &'static str,
    launch: &'static [&'static str],
) -> KnownDriver {
    KnownDriver {
        driver,
        label,
        launch,
        has_default_instance: true,
        bypass: &[],
        home: None,
    }
}

const KNOWN_DRIVERS: [KnownDriver; 10] = [
    KnownDriver {
        bypass: &[("setupMode", "existing")],
        home: Some(("CODEX_HOME", &["homePath", "shadowHomePath"])),
        ..known(
            "codex",
            "Codex",
            &["binaryPath", "launchArgs", "homePath", "shadowHomePath"],
        )
    },
    KnownDriver {
        home: Some(("CLAUDE_CONFIG_DIR", &["homePath"])),
        ..known(
            "claudeAgent",
            "Claude",
            &["binaryPath", "launchArgs", "homePath"],
        )
    },
    known("antigravity", "Antigravity", &["binaryPath"]),
    known("cursor", "Grok Build", &["binaryPath"]),
    known("fx", "fx", &["binaryPath"]),
    known("kiro", "Kiro", &["binaryPath"]),
    known("muse", "Muse Code", &["binaryPath"]),
    KnownDriver {
        bypass: &[("serverUrl", "")],
        ..known("opencode", "OpenCode", &["binaryPath", "serverUrl"])
    },
    known("pi", "Pi", &["binaryPath", "launchArgs"]),
    KnownDriver {
        has_default_instance: false,
        ..known(
            "acpRegistry",
            "ACP Registry",
            &["commandPath", "commandArgs"],
        )
    },
];

/// Variables that replace a provider's launch arguments; an instance's own are ignored when the
/// policy locks them.
const LAUNCH_OVERRIDE_VARIABLE: &str = "T3CODE_CODEX_LAUNCH_ARGS";

const PINNED_CONFIG_FIELDS: [&str; 2] = ["binaryPath", "launchArgs"];

fn known_driver(driver: &str) -> Option<&'static KnownDriver> {
    KNOWN_DRIVERS.iter().find(|known| known.driver == driver)
}

fn label_for(driver: &str) -> &str {
    known_driver(driver).map_or(driver, |known| known.label)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnvironmentRule {
    /// The provider runs with only the pinned variables.
    All,
    /// Pinned variables win.
    Locked,
    /// Pinned variables fill gaps.
    Fill,
}

/// What the administrator owns on one driver's instances (`DriverRule`): `config` fields take the
/// pin or the default, `fill` fields the pin only where the user left them empty.
#[derive(Debug, Clone)]
struct Rule {
    driver: &'static str,
    pin: Option<Map<String, Value>>,
    config: Vec<&'static str>,
    fill: Vec<&'static str>,
    environment: EnvironmentRule,
}

/// A refused settings write (`ProviderWriteVerdict`).
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    Locked { path: String },
    Disallowed { instance_id: String, label: String },
}

/// `ManagedProviders`.
#[derive(Debug, Clone, Default)]
pub struct ManagedProviders {
    rules: Vec<Rule>,
    allowed: Option<Vec<String>>,
}

/// Windows reads a variable name without regard to case, so there a lock covers every spelling.
fn variable_key(name: &str) -> String {
    if cfg!(windows) {
        name.to_uppercase()
    } else {
        name.to_owned()
    }
}

fn name_of(variable: &Value) -> &str {
    variable["name"].as_str().unwrap_or_default()
}

fn key_of(variable: &Value) -> String {
    variable_key(name_of(variable))
}

fn environment(instance: Option<&Value>) -> &[Value] {
    instance
        .and_then(|instance| instance.get("environment"))
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn driver_of<'a>(instance: &'a Value, instance_id: &'a str) -> &'a str {
    instance["driver"].as_str().unwrap_or(instance_id)
}

/// A config field, where an empty string or list counts as unset: clients clear a field that way.
fn config_value<'a>(instance: Option<&'a Value>, field: &str) -> Option<&'a Value> {
    raw_config_value(instance, field)
        .filter(|value| *value != "" && !value.as_array().is_some_and(Vec::is_empty))
}

fn raw_config_value<'a>(instance: Option<&'a Value>, field: &str) -> Option<&'a Value> {
    instance?.get("config")?.as_object()?.get(field)
}

fn same_value(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => same_json(left, right),
        (None, None) => true,
        _ => false,
    }
}

fn is_sensitive(variable: &Value) -> bool {
    variable["sensitive"] == true
}

fn same_variable(left: Option<&Value>, right: Option<&Value>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => {
            same_json(&left["value"], &right["value"]) && is_sensitive(left) == is_sensitive(right)
        }
        (None, None) => true,
        _ => false,
    }
}

impl Rule {
    fn pinned(&self, field: &str) -> Option<&Value> {
        self.pin.as_ref()?.get(field)
    }

    fn pinned_environment(&self) -> &[Value] {
        self.pinned("environment")
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    /// `overlayInstance`.
    fn overlay(&self, instance: &mut Value) {
        let had_config = instance.get("config").is_some();
        let mut config = instance["config"].as_object().cloned().unwrap_or_default();
        for field in &self.config {
            match self.pinned(field) {
                Some(value) => {
                    config.insert((*field).to_owned(), value.clone());
                }
                None => {
                    config.shift_remove(*field);
                }
            }
        }
        for field in &self.fill {
            if config_value(Some(instance), field).is_none()
                && let Some(value) = self.pinned(field)
            {
                config.insert((*field).to_owned(), value.clone());
            }
        }
        let variables = self.overlaid_environment(environment(Some(instance)));
        let Some(envelope) = instance.as_object_mut() else {
            return;
        };
        envelope.shift_remove("config");
        envelope.shift_remove("environment");
        if had_config || !config.is_empty() {
            envelope.insert("config".into(), Value::Object(config));
        }
        if !variables.is_empty() {
            envelope.insert("environment".into(), Value::Array(variables));
        }
    }

    fn overlaid_environment(&self, own: &[Value]) -> Vec<Value> {
        let pinned: Vec<Value> = self
            .pinned_environment()
            .iter()
            .map(|variable| {
                json!({"name": variable["name"], "value": variable["value"], "sensitive": false})
            })
            .collect();
        if self.environment == EnvironmentRule::All {
            return pinned;
        }
        let mut variables = Vec::new();
        let mut seen = Vec::new();
        // The last entry for a name wins at launch, so a lock replaces every entry with that name.
        for variable in own {
            let key = key_of(variable);
            if self.hides(&key) {
                continue;
            }
            let lock = (self.environment == EnvironmentRule::Locked)
                .then(|| pinned.iter().find(|pin| key_of(pin) == key))
                .flatten();
            match lock {
                None => variables.push(variable.clone()),
                Some(pin) if !seen.contains(&key) => variables.push(pin.clone()),
                Some(_) => {}
            }
            seen.push(key);
        }
        variables.extend(
            pinned
                .into_iter()
                .filter(|variable| !seen.contains(&key_of(variable))),
        );
        variables
    }

    /// Whether the user's variable of this name would replace launch arguments the policy locks.
    fn hides(&self, key: &str) -> bool {
        self.config.contains(&"launchArgs") && key == variable_key(LAUNCH_OVERRIDE_VARIABLE)
    }

    /// `vetEnvironment`: the environment to store, with pinned values the client echoed dropped.
    fn vet_environment(
        &self,
        instance_id: &str,
        stored: Option<&Value>,
        next: &Value,
    ) -> Result<Vec<Value>, Refused> {
        let pinned = self.pinned_environment();
        let own = environment(stored);
        let echoed = |variable: &Value| {
            !is_sensitive(variable)
                && pinned.iter().any(|pin| {
                    pin["name"] == variable["name"] && same_json(&pin["value"], &variable["value"])
                })
        };
        if self.environment == EnvironmentRule::All {
            // Only the pinned variables were shown, so the user's own stay as stored.
            let kept = environment(Some(next)).iter().all(|variable| {
                echoed(variable)
                    || own
                        .iter()
                        .any(|existing| same_variable(Some(variable), Some(existing)))
            });
            return if kept {
                Ok(own.to_vec())
            } else {
                Err(Refused::Locked {
                    path: format!("providerInstances.{instance_id}.environment"),
                })
            };
        }
        let mut variables = environment(Some(next)).to_vec();
        for pin in pinned {
            let key = key_of(pin);
            let sent = variables.iter().find(|variable| key_of(variable) == key);
            let kept = own.iter().find(|variable| key_of(variable) == key);
            if sent.is_some_and(echoed) || same_variable(sent, kept) {
                // The user's own entries go back where it was sent; an echoed policy value goes.
                let mut stored_entries: Vec<Value> = own
                    .iter()
                    .filter(|variable| key_of(variable) == key)
                    .cloned()
                    .collect();
                variables = variables
                    .into_iter()
                    .flat_map(|variable| {
                        if key_of(&variable) == key {
                            std::mem::take(&mut stored_entries)
                        } else {
                            vec![variable]
                        }
                    })
                    .collect();
            } else if self.environment == EnvironmentRule::Locked {
                return Err(Refused::Locked {
                    path: format!(
                        "providerInstances.{instance_id}.environment.{}",
                        name_of(pin)
                    ),
                });
            }
        }
        // The client never saw a launch override the lock hides, so the stored one stays.
        variables.retain(|variable| !self.hides(&key_of(variable)));
        variables.extend(
            own.iter()
                .filter(|variable| self.hides(&key_of(variable)))
                .cloned(),
        );
        Ok(variables)
    }

    /// `vetInstance`: the instance to store; `None` for a default instance the client only echoed.
    fn vet_instance(
        &self,
        instance_id: &str,
        stored: Option<&Value>,
        next: &Value,
    ) -> Result<Option<Value>, Refused> {
        let mut config = next["config"].as_object().cloned().unwrap_or_default();
        let bypass = known_driver(self.driver).map_or(&[][..], |known| known.bypass);
        for field in self.config.iter().chain(&self.fill) {
            let value = config_value(Some(next), field);
            let stored_value = config_value(stored, field);
            // The value clients send for an instance without the bypass, which may be empty.
            let harmless = bypass.iter().any(|(name, harmless)| {
                name == field && value.is_some_and(|value| value == harmless)
            });
            if same_value(value, self.pinned(field)) || same_value(value, stored_value) || harmless
            {
                match (stored_value, raw_config_value(stored, field)) {
                    (Some(_), Some(raw)) => {
                        config.insert((*field).to_owned(), raw.clone());
                    }
                    _ => {
                        config.shift_remove(*field);
                    }
                }
            } else if self.config.contains(field) {
                return Err(Refused::Locked {
                    path: format!("providerInstances.{instance_id}.config.{field}"),
                });
            }
        }
        let variables = self.vet_environment(instance_id, stored, next)?;
        let mut kept = next.as_object().cloned().unwrap_or_default();
        kept.shift_remove("config");
        kept.shift_remove("environment");
        if !config.is_empty() || stored.is_some_and(|stored| stored.get("config").is_some()) {
            kept.insert("config".into(), Value::Object(config));
        }
        if !variables.is_empty() {
            kept.insert("environment".into(), Value::Array(variables));
        }
        let echoed_default =
            stored.is_none() && instance_id == driver_of(next, instance_id) && kept.len() == 1;
        Ok((!echoed_default).then_some(Value::Object(kept)))
    }

    fn locked_fields(&self) -> Vec<String> {
        let mut fields: Vec<String> = self
            .config
            .iter()
            .map(|field| format!("config.{field}"))
            .collect();
        match self.environment {
            EnvironmentRule::All => fields.push("environment".into()),
            EnvironmentRule::Locked => fields.extend(
                self.pinned_environment()
                    .iter()
                    .map(|variable| format!("environment.{}", name_of(variable))),
            ),
            EnvironmentRule::Fill => {}
        }
        fields
    }
}

impl ManagedProviders {
    /// `makeManagedProviders`, or why this server cannot enforce the limits.
    pub fn new(limits: Option<&Value>, max_runtime_mode: Option<&str>) -> Result<Self, String> {
        let allowed: Option<Vec<String>> = limits
            .and_then(|limits| limits["allowedDrivers"].as_array())
            .map(|drivers| {
                drivers
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        for driver in allowed.iter().flatten() {
            if driver != "grok" && known_driver(driver).is_none() {
                return Err(format!(
                    "\"{driver}\" in allowedDrivers is not a known provider"
                ));
            }
        }
        let mut pins = Vec::new();
        for (driver, pin) in limits
            .and_then(|limits| limits["instances"].as_object())
            .into_iter()
            .flatten()
        {
            // A policy from before the ACP driver was retired must still enforce its allowlist.
            if driver == "grok" {
                continue;
            }
            let Some(known) = known_driver(driver) else {
                return Err(format!("\"{driver}\" in instances is not a known provider"));
            };
            if let Some(field) = PINNED_CONFIG_FIELDS
                .iter()
                .find(|field| pin.get(**field).is_some() && !known.launch.contains(field))
            {
                return Err(format!(
                    "the {} provider has no {field} setting",
                    known.label
                ));
            }
            let mut names: Vec<String> = environment(Some(pin)).iter().map(key_of).collect();
            let sent = names.len();
            names.sort();
            names.dedup();
            if names.len() != sent {
                return Err(format!("instances.{driver}.environment repeats a variable"));
            }
            pins.push((known.driver, pin.as_object().cloned().unwrap_or_default()));
        }
        let rules = KNOWN_DRIVERS
            .iter()
            .filter_map(|known| {
                let pin = pins
                    .iter()
                    .find(|(driver, _)| *driver == known.driver)
                    .map(|(_, pin)| pin.clone());
                rule_for(known, pin, max_runtime_mode.is_some())
            })
            .collect();
        Ok(Self { rules, allowed })
    }

    fn rule(&self, driver: &str) -> Option<&Rule> {
        self.rules.iter().find(|rule| rule.driver == driver)
    }

    pub fn allows(&self, driver: &str) -> bool {
        self.allowed
            .as_ref()
            .is_none_or(|allowed| allowed.iter().any(|name| name == driver))
    }

    pub fn has_allow_list(&self) -> bool {
        self.allowed.is_some()
    }

    /// `disallowedDriverReason`.
    pub fn disallowed_reason(&self, organization: &str, driver: &str) -> Option<String> {
        (!self.allows(driver)).then(|| {
            format!(
                "{organization}'s policy does not allow the {} provider.",
                label_for(driver)
            )
        })
    }

    /// `applyLimits`, over full settings or the sparse form.
    pub fn apply(&self, settings: &mut Map<String, Value>) {
        let configured = settings.contains_key("providerInstances");
        let mut instances = match settings.get_mut("providerInstances").map(Value::take) {
            Some(Value::Object(instances)) => instances,
            _ => Map::new(),
        };
        // Default instances exist without a settings entry until the user edits one; pin them too.
        for rule in self.rules.iter().filter(|rule| rule.pin.is_some()) {
            if known_driver(rule.driver).is_some_and(|known| known.has_default_instance)
                && !instances.contains_key(rule.driver)
            {
                instances.insert(rule.driver.to_owned(), json!({"driver": rule.driver}));
            }
        }
        for instance in instances.values_mut() {
            if let Some(rule) = instance["driver"]
                .as_str()
                .and_then(|driver| self.rule(driver))
            {
                rule.overlay(instance);
            }
        }
        // A cleared selection falls back to the text generation model, resolved afterwards.
        for key in [
            "sourceControlWriterModelSelection",
            "reviewGuideModelSelection",
        ] {
            if let Some(instance_id) = settings
                .get(key)
                .and_then(|selection| selection["instanceId"].as_str())
                && !self.allows(
                    instances
                        .get(instance_id)
                        .map_or(instance_id, |instance| driver_of(instance, instance_id)),
                )
            {
                settings.insert(key.to_owned(), Value::Null);
            }
        }
        // An allow-list names agent drivers; text generators would send code to any other API.
        if self.has_allow_list() {
            settings.insert("textGenerators".into(), json!({}));
        }
        if configured || !instances.is_empty() {
            settings.insert("providerInstances".into(), Value::Object(instances));
        }
    }

    /// `vetWrite`: the settings to store for a write from `current` to `next`. Refuses enabling a
    /// disallowed driver and moving a locked field off its pinned value.
    pub fn vet_write(
        &self,
        current: &Map<String, Value>,
        mut next: Map<String, Value>,
    ) -> Result<Map<String, Value>, Refused> {
        let stored_instances = current.get("providerInstances");
        let next_instances = next
            .get("providerInstances")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut vetted = Map::new();
        for (instance_id, instance) in &next_instances {
            let driver = driver_of(instance, instance_id);
            let stored = stored_instances.and_then(|instances| instances.get(instance_id));
            let same_driver = stored.filter(|stored| driver_of(stored, instance_id) == driver);
            // A driver's default instance runs before it is configured.
            let was_enabled = match stored {
                Some(_) => {
                    same_driver.is_some_and(|stored| instance_enabled(instance_id, Some(stored)))
                }
                None => instance_id == driver,
            };
            if !self.allows(driver) && instance_enabled(instance_id, Some(instance)) && !was_enabled
            {
                return Err(Refused::Disallowed {
                    instance_id: instance_id.clone(),
                    label: label_for(driver).to_owned(),
                });
            }
            let kept = match self.rule(driver) {
                Some(rule) => rule.vet_instance(instance_id, same_driver, instance)?,
                None => Some(instance.clone()),
            };
            if let Some(kept) = kept {
                vetted.insert(instance_id.clone(), kept);
            }
        }
        self.vet_projects(current, &next, &next_instances)?;
        next.insert("providerInstances".into(), Value::Object(vetted));
        Ok(next)
    }

    /// A project can switch an instance on for itself; that is enabling it too.
    fn vet_projects(
        &self,
        current: &Map<String, Value>,
        next: &Map<String, Value>,
        instances: &Map<String, Value>,
    ) -> Result<(), Refused> {
        let projects = next
            .get("projectSettingsOverrides")
            .and_then(Value::as_object);
        for (project_id, overrides) in projects.into_iter().flatten() {
            let stored = current
                .get("projectSettingsOverrides")
                .and_then(|projects| projects.get(project_id))
                .and_then(|overrides| overrides.get("providerInstances"));
            for (instance_id, wanted) in overrides["providerInstances"]
                .as_object()
                .into_iter()
                .flatten()
            {
                let driver = instances
                    .get(instance_id)
                    .map_or(instance_id.as_str(), |instance| {
                        driver_of(instance, instance_id)
                    });
                let was_enabled = stored
                    .and_then(|instances| instances.get(instance_id))
                    .is_some_and(|stored| stored["enabled"] == true);
                if wanted["enabled"] == true && !was_enabled && !self.allows(driver) {
                    return Err(Refused::Disallowed {
                        instance_id: instance_id.clone(),
                        label: label_for(driver).to_owned(),
                    });
                }
            }
        }
        Ok(())
    }

    /// `limits.providers` as clients see it: the allow-list and the locked fields per driver.
    pub fn summary(&self) -> Option<Value> {
        let locked: Map<String, Value> = self
            .rules
            .iter()
            .map(|rule| (rule.driver.to_owned(), rule.locked_fields()))
            .filter(|(_, fields)| !fields.is_empty())
            .map(|(driver, fields)| (driver, json!(fields)))
            .collect();
        let mut summary = Map::new();
        if let Some(allowed) = &self.allowed {
            summary.insert("allowedDrivers".into(), json!(allowed));
        }
        if !locked.is_empty() {
            summary.insert("lockedInstanceFields".into(), Value::Object(locked));
        }
        (!summary.is_empty()).then_some(Value::Object(summary))
    }
}

fn rule_for(
    known: &KnownDriver,
    pin: Option<Map<String, Value>>,
    under_ceiling: bool,
) -> Option<Rule> {
    let bypasses = || known.bypass.iter().map(|(field, _)| *field);
    if under_ceiling {
        let mut config = known.launch.to_vec();
        if pin.is_some() {
            config.extend(bypasses());
        }
        return Some(Rule {
            driver: known.driver,
            pin,
            config,
            fill: Vec::new(),
            environment: EnvironmentRule::All,
        });
    }
    let pin = pin?;
    let pinned: Vec<&'static str> = PINNED_CONFIG_FIELDS
        .into_iter()
        .filter(|field| pin.contains_key(*field))
        .collect();
    let locked = pin.get("locked") == Some(&json!(true));
    let mut config = Vec::new();
    if locked {
        config.extend(&pinned);
        config.extend(bypasses());
        // A home path setting rewrites the provider's home variable at launch, so a lock on that
        // variable owns the setting too.
        if let Some((variable, fields)) = known.home
            && pin
                .get("environment")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|pinned| key_of(pinned) == variable_key(variable))
        {
            config.extend(fields);
        }
    }
    Some(Rule {
        driver: known.driver,
        pin: Some(pin),
        config,
        fill: if locked { Vec::new() } else { pinned },
        environment: if locked {
            EnvironmentRule::Locked
        } else {
            EnvironmentRule::Fill
        },
    })
}
