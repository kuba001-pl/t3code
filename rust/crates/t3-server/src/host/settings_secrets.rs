//! Settings credentials live in the secret store, never in `settings.json` or on the wire
//! (`apps/server/src/settingsSecrets.ts`, `mcpServerSecrets.ts`). A saved credential is written
//! to the file as the redacted marker; a typed value replaces the stored secret; an emptied one
//! removes it. Secret names are the Node server's, so both servers share one store.

use std::collections::{HashMap, HashSet};

use base64::Engine;
use serde_json::{Map, Value, json};

use crate::secrets::SecretStore;
use crate::settings_redaction::{
    EAS_DEVICE_HOST_SECRET_FIELDS, SECRET_REDACTED, SIMLOCK_DEVICE_HOST_SECRET_FIELDS,
    TEXT_GENERATOR_SECRET_FIELDS, USAGE_LIMIT_SECRET_FIELDS, VOICE_SECRET_FIELDS,
    is_secret_reference, provider_secret_fields, source_control_secret_fields,
};

fn encode(value: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value.as_bytes())
}

/// One credential slot: a field value (per server host for some fields) or a provider
/// environment variable.
pub struct Slot {
    pub name: String,
    /// A settings field rather than a provider environment variable.
    pub field: bool,
    pub value: String,
    pub redacted: bool,
    pub sensitive: bool,
}

/// What the visitor puts back in the slot.
pub struct SlotValue {
    pub value: String,
    pub redacted: bool,
}

type Visitor<'a> = dyn FnMut(&Slot) -> SlotValue + 'a;

/// `mapFields` for one object: each secret field's literal values, references left alone.
fn map_fields(
    fields: &mut Map<String, Value>,
    secret_fields: &[&str],
    name: &dyn Fn(&str, Option<&str>) -> String,
    visit: &mut Visitor<'_>,
) {
    for field in secret_fields {
        let Some(value) = fields.get_mut(*field) else {
            continue;
        };
        if is_secret_reference(value) {
            continue;
        }
        let mut apply = |host: Option<&str>, literal: &str| {
            let result = visit(&Slot {
                name: name(field, host),
                field: true,
                value: literal.to_owned(),
                redacted: literal == SECRET_REDACTED,
                sensitive: true,
            });
            if result.redacted {
                SECRET_REDACTED.to_owned()
            } else {
                result.value
            }
        };
        match value {
            Value::String(literal) => {
                let next = apply(None, literal);
                *value = Value::String(next);
            }
            Value::Object(per_host) => {
                let mut next = Map::new();
                for (host, entry) in per_host.iter() {
                    if is_secret_reference(entry) {
                        next.insert(host.trim().to_lowercase(), entry.clone());
                    }
                }
                for (host, entry) in per_host.iter() {
                    if let Value::String(literal) = entry {
                        let key = host.trim().to_lowercase();
                        let mapped = apply(Some(&key), literal);
                        next.insert(key, Value::String(mapped));
                    }
                }
                *per_host = next;
            }
            // Anything else holds no secret Node could read, and is not kept.
            _ => *value = json!({}),
        }
    }
}

fn host_suffix(host: Option<&str>) -> String {
    host.map(|h| format!("-{}", encode(h))).unwrap_or_default()
}

/// `hydrateSettingsSecrets`: each saved credential's marker replaced by the stored value, as the
/// server's own in-memory settings hold them (never sent to clients).
pub fn hydrate(settings: &mut Map<String, Value>, read: &dyn Fn(&str) -> Option<String>) {
    map_secrets(settings, &mut |slot| {
        if slot.redacted {
            SlotValue {
                value: read(&slot.name).unwrap_or_default(),
                redacted: false,
            }
        } else {
            SlotValue {
                value: slot.value.clone(),
                redacted: false,
            }
        }
    });
    // `materializeMcpServerSecrets`: a value typed into the file wins over a stored one, and the
    // variable keeps its redacted marker.
    map_mcp_variables(settings, &mut |site, variable| {
        let mut variable = variable.clone();
        if is_sensitive(&variable)
            && variable.get("valueRedacted") == Some(&json!(true))
            && value_of(&variable).is_empty()
            && let Some(value) = read(&site_secret_name(site))
        {
            variable.insert("value".into(), json!(value));
        }
        variable
    });
}

/// Empties the credentials marked as saved that the store does not hold.
pub fn clear_missing(settings: &mut Map<String, Value>, is_stored: &dyn Fn(&str) -> bool) {
    map_secrets(settings, &mut |slot| {
        let missing = slot.field && slot.redacted && !is_stored(&slot.name);
        SlotValue {
            value: if missing {
                String::new()
            } else {
                slot.value.clone()
            },
            redacted: slot.redacted && !missing,
        }
    });
}

/// `mapSettingsSecrets`: every credential slot in `settings`, mapped in place.
pub fn map_secrets(settings: &mut Map<String, Value>, visit: &mut Visitor<'_>) {
    if let Some(Value::Object(instances)) = settings.get_mut("providerInstances") {
        for (instance_id, instance) in instances.iter_mut() {
            let Some(instance) = instance.as_object_mut() else {
                continue;
            };
            let driver = instance
                .get("driver")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            if let Some(Value::Object(config)) = instance.get_mut("config") {
                let name = |field: &str, host: Option<&str>| {
                    format!(
                        "provider-config-{}-{}-{}{}",
                        encode(instance_id),
                        encode(&driver),
                        encode(field),
                        host_suffix(host)
                    )
                };
                map_fields(config, provider_secret_fields(&driver), &name, visit);
            }
            if let Some(Value::Array(environment)) = instance.get_mut("environment") {
                for variable in environment.iter_mut().filter_map(Value::as_object_mut) {
                    let had_redacted = variable.remove("valueRedacted") == Some(json!(true));
                    let Some(literal) = variable.get("value").and_then(Value::as_str) else {
                        // A secret reference is not itself secret; storage sees the value cleared.
                        let name = variable
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        visit(&Slot {
                            name: format!("provider-env-{}-{}", encode(instance_id), encode(name)),
                            field: false,
                            value: String::new(),
                            redacted: false,
                            sensitive: variable.get("sensitive") == Some(&json!(true)),
                        });
                        continue;
                    };
                    let name = variable
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let result = visit(&Slot {
                        name: format!("provider-env-{}-{}", encode(instance_id), encode(name)),
                        field: false,
                        value: literal.to_owned(),
                        redacted: had_redacted,
                        sensitive: variable.get("sensitive") == Some(&json!(true)),
                    });
                    variable.insert("value".into(), json!(result.value));
                    if result.redacted {
                        variable.insert("valueRedacted".into(), json!(true));
                    }
                }
            }
        }
    }
    if let Some(Value::Object(hosts)) = settings.get_mut("sourceControlHosts") {
        for (kind, fields) in hosts.iter_mut() {
            let Some(fields) = fields.as_object_mut() else {
                continue;
            };
            let name = |field: &str, host: Option<&str>| {
                format!(
                    "source-control-{}-{}{}",
                    encode(kind),
                    encode(field),
                    host_suffix(host.map(|h| h.trim().to_lowercase()).as_deref())
                )
            };
            map_fields(fields, source_control_secret_fields(kind), &name, visit);
        }
    }
    if let Some(Value::Object(sources)) = settings.get_mut("usageLimitSources") {
        for (id, source) in sources.iter_mut() {
            let Some(source) = source.as_object_mut() else {
                continue;
            };
            let name = |field: &str, host: Option<&str>| {
                if field == "managementKey" && host.is_none() {
                    format!("usage-limit-source-{}", encode(id))
                } else {
                    format!(
                        "usage-limit-source-{}-{}{}",
                        encode(id),
                        encode(field),
                        host_suffix(host)
                    )
                }
            };
            map_fields(source, USAGE_LIMIT_SECRET_FIELDS, &name, visit);
        }
    }
    if let Some(Value::Object(generators)) = settings.get_mut("textGenerators") {
        for (id, generator) in generators.iter_mut() {
            let Some(generator) = generator.as_object_mut() else {
                continue;
            };
            let name = |field: &str, host: Option<&str>| {
                format!(
                    "text-generator-{}-{}{}",
                    encode(id),
                    encode(field),
                    host_suffix(host)
                )
            };
            map_fields(generator, TEXT_GENERATOR_SECRET_FIELDS, &name, visit);
        }
    }
    for (key, prefix, fields) in [
        (
            "easDeviceHosts",
            "device-host",
            EAS_DEVICE_HOST_SECRET_FIELDS,
        ),
        (
            "simlockDeviceHosts",
            "simlock-device-host",
            SIMLOCK_DEVICE_HOST_SECRET_FIELDS,
        ),
    ] {
        if let Some(Value::Array(hosts)) = settings.get_mut(key) {
            for host in hosts.iter_mut().filter_map(Value::as_object_mut) {
                let id = host
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let name = |field: &str, server: Option<&str>| {
                    format!(
                        "{prefix}-{}-{}{}",
                        encode(&id),
                        encode(field),
                        host_suffix(server)
                    )
                };
                map_fields(host, fields, &name, visit);
            }
        }
    }
    if let Some(Value::Object(credentials)) = settings.get_mut("cloudSpeechCredentials") {
        let name = |field: &str, _host: Option<&str>| format!("voice-cloud-{field}");
        map_fields(credentials, VOICE_SECRET_FIELDS, &name, visit);
    }
}

/// `mapSettingsSecretValues` restricted to what echo handling needs: each field slot's raw value
/// (string or reference), by secret name, without changing anything.
fn field_values(settings: &Map<String, Value>) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let mut probe = settings.clone();
    // References are skipped by `map_secrets`, so they are read here by walking the same slots.
    collect_references(&mut probe, &mut out);
    out
}

fn collect_references(settings: &mut Map<String, Value>, out: &mut Vec<(String, Value)>) {
    // Replace each reference by a unique marker string, map, then read the slot names back.
    let mut references: Vec<Value> = Vec::new();
    mark_references(settings, &mut references);
    map_secrets(settings, &mut |slot| {
        if slot.field
            && let Some(index) = slot.value.strip_prefix("\u{0}ref:")
            && let Ok(index) = index.parse::<usize>()
        {
            out.push((slot.name.clone(), references[index].clone()));
        }
        SlotValue {
            value: slot.value.clone(),
            redacted: false,
        }
    });
}

fn mark_references(value: &mut Map<String, Value>, references: &mut Vec<Value>) {
    for entry in value.values_mut() {
        mark_value(entry, references);
    }
}

fn mark_value(value: &mut Value, references: &mut Vec<Value>) {
    if is_secret_reference(value) {
        references.push(value.clone());
        *value = Value::String(format!("\u{0}ref:{}", references.len() - 1));
        return;
    }
    match value {
        Value::Object(map) => mark_references(map, references),
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| mark_value(item, references)),
        _ => {}
    }
}

/// `withEchoedSecretReferences`: a client shown a reference as a saved secret sends the marker
/// back; the slot keeps its reference.
pub fn with_echoed_references(current: &Map<String, Value>, next: &mut Map<String, Value>) {
    let references: HashMap<String, Value> = field_values(current).into_iter().collect();
    if references.is_empty() {
        return;
    }
    let mut restore: Vec<(String, Value)> = Vec::new();
    map_secrets(next, &mut |slot| {
        if slot.field
            && slot.redacted
            && let Some(reference) = references.get(&slot.name)
        {
            restore.push((slot.name.clone(), reference.clone()));
        }
        SlotValue {
            value: slot.value.clone(),
            redacted: slot.redacted,
        }
    });
    if restore.is_empty() {
        return;
    }
    // Second pass: put each reference back into the slot that echoed the marker.
    let wanted: HashMap<String, Value> = restore.into_iter().collect();
    let mut placeholders: Vec<Value> = Vec::new();
    map_secrets(next, &mut |slot| match wanted.get(&slot.name) {
        Some(reference) if slot.field && slot.redacted => {
            placeholders.push(reference.clone());
            SlotValue {
                value: format!("\u{0}ref:{}", placeholders.len() - 1),
                redacted: false,
            }
        }
        _ => SlotValue {
            value: slot.value.clone(),
            redacted: slot.redacted,
        },
    });
    unmark(next, &placeholders);
}

fn unmark(settings: &mut Map<String, Value>, references: &[Value]) {
    fn walk(value: &mut Value, references: &[Value]) {
        match value {
            Value::String(text) => {
                if let Some(index) = text.strip_prefix("\u{0}ref:")
                    && let Ok(index) = index.parse::<usize>()
                    && let Some(reference) = references.get(index)
                {
                    *value = reference.clone();
                }
            }
            Value::Object(map) => map.values_mut().for_each(|v| walk(v, references)),
            Value::Array(items) => items.iter_mut().for_each(|v| walk(v, references)),
            _ => {}
        }
    }
    settings.values_mut().for_each(|v| walk(v, references));
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Write(String, Vec<u8>),
    Copy(String, String),
    Remove(String),
}

impl Change {
    fn name(&self) -> &str {
        match self {
            Change::Write(name, _) | Change::Copy(name, _) | Change::Remove(name) => name,
        }
    }
}

/// `persistSettingsSecrets`: the settings to write and the secret-store changes.
pub fn plan(
    current: &Map<String, Value>,
    next: &Map<String, Value>,
) -> (Map<String, Value>, Vec<Change>) {
    let mut previous: Vec<String> = Vec::new();
    let mut inline_values: HashMap<String, String> = HashMap::new();
    let mut probe = current.clone();
    map_secrets(&mut probe, &mut |slot| {
        if slot.sensitive {
            if !previous.contains(&slot.name) {
                previous.push(slot.name.clone());
            }
            if !slot.redacted && !slot.value.is_empty() {
                inline_values.insert(slot.name.clone(), slot.value.clone());
            }
        }
        SlotValue {
            value: slot.value.clone(),
            redacted: slot.redacted,
        }
    });
    let mut changes: Vec<Change> = Vec::new();
    let mut next_names: HashSet<String> = HashSet::new();
    let mut kept_names: HashSet<String> = HashSet::new();
    let mut written: HashSet<String> = HashSet::new();
    let mut inline_writes: Vec<(String, Change)> = Vec::new();
    let mut settings = next.clone();
    with_echoed_references(current, &mut settings);
    map_secrets(&mut settings, &mut |slot| {
        if !slot.sensitive {
            changes.push(Change::Remove(slot.name.clone()));
            return SlotValue {
                value: slot.value.clone(),
                redacted: false,
            };
        }
        if slot.redacted {
            kept_names.insert(slot.name.clone());
            next_names.insert(slot.name.clone());
            if let Some(value) = inline_values.get(&slot.name) {
                inline_writes.push((
                    slot.name.clone(),
                    Change::Write(slot.name.clone(), value.clone().into_bytes()),
                ));
            }
            return SlotValue {
                value: String::new(),
                redacted: true,
            };
        }
        if slot.value.is_empty() {
            changes.push(Change::Remove(slot.name.clone()));
            return SlotValue {
                value: String::new(),
                redacted: false,
            };
        }
        next_names.insert(slot.name.clone());
        written.insert(slot.name.clone());
        changes.push(Change::Write(
            slot.name.clone(),
            slot.value.clone().into_bytes(),
        ));
        SlotValue {
            value: String::new(),
            redacted: true,
        }
    });
    for (name, change) in inline_writes {
        if !written.contains(&name) {
            changes.push(change);
        }
    }
    for name in previous {
        if next_names.contains(&name) || changes.iter().any(|c| c.name() == name) {
            continue;
        }
        changes.push(Change::Remove(name));
    }
    let mut kept: Vec<Change> = changes
        .into_iter()
        .filter(|c| matches!(c, Change::Write(..)) || !kept_names.contains(c.name()))
        .collect();
    let (settings, mcp_changes) = plan_mcp(current, settings);
    kept.extend(mcp_changes);
    (settings, kept)
}

// MCP server variables (`mcpServerSecrets.ts`).

struct Site {
    owner: Option<String>,
    server: String,
    kind: &'static str,
    name: String,
}

fn site_secret_name(site: &Site) -> String {
    let owner = match &site.owner {
        None => "env".to_owned(),
        Some(id) => format!("project-{}", encode(id)),
    };
    format!(
        "mcp-{owner}-{}-{}-{}",
        encode(&site.server),
        site.kind,
        encode(&site.name)
    )
}

type VariableVisitor<'a> = dyn FnMut(&Site, &Map<String, Value>) -> Map<String, Value> + 'a;

/// Each variable of each server (environment and per-project), mapped in place. An OAuth client
/// secret is visited as a variable named `clientSecret`.
fn map_mcp_variables(settings: &mut Map<String, Value>, visit: &mut VariableVisitor<'_>) {
    fn map_entry(
        owner: Option<&str>,
        server: &str,
        entry: &mut Value,
        visit: &mut VariableVisitor<'_>,
    ) {
        let Some(transport) = entry.get_mut("transport").and_then(Value::as_object_mut) else {
            return;
        };
        let stdio = transport.get("type").and_then(Value::as_str) == Some("stdio");
        let (key, kind) = if stdio {
            ("env", "env")
        } else {
            ("headers", "header")
        };
        if let Some(Value::Array(variables)) = transport.get_mut(key) {
            for variable in variables.iter_mut() {
                let Some(object) = variable.as_object() else {
                    continue;
                };
                let site = Site {
                    owner: owner.map(str::to_owned),
                    server: server.to_owned(),
                    kind,
                    name: object
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                };
                *variable = Value::Object(visit(&site, object));
            }
        }
        if stdio {
            return;
        }
        if let Some(secret) = transport
            .get_mut("oauth")
            .and_then(|o| o.get_mut("clientSecret"))
            .and_then(Value::as_object_mut)
        {
            let mut as_variable = secret.clone();
            as_variable.insert("name".into(), json!("clientSecret"));
            if let Some(stored) = secret.get("storedAs").and_then(|s| s.get("server")) {
                as_variable.insert(
                    "storedAs".into(),
                    json!({"server": stored, "variable": "clientSecret"}),
                );
            }
            let site = Site {
                owner: owner.map(str::to_owned),
                server: server.to_owned(),
                kind: "oauth",
                name: "clientSecret".into(),
            };
            let mut mapped = visit(&site, &as_variable);
            mapped.remove("name");
            if let Some(stored) = mapped
                .get("storedAs")
                .and_then(|s| s.get("server"))
                .cloned()
            {
                mapped.insert("storedAs".into(), json!({"server": stored}));
            }
            *secret = mapped;
        }
    }
    if let Some(Value::Object(servers)) = settings.get_mut("mcpServers") {
        for (server, entry) in servers.iter_mut() {
            map_entry(None, server, entry, visit);
        }
    }
    if let Some(Value::Object(projects)) = settings.get_mut("projectSettingsOverrides") {
        for (id, overrides) in projects.iter_mut() {
            if let Some(Value::Object(servers)) = overrides.get_mut("mcpServers") {
                for (server, entry) in servers.iter_mut() {
                    map_entry(Some(id), server, entry, visit);
                }
            }
        }
    }
}

fn is_sensitive(variable: &Map<String, Value>) -> bool {
    variable.get("sensitive") == Some(&json!(true))
}

fn value_of(variable: &Map<String, Value>) -> String {
    variable
        .get("value")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// `moveInlineSettingsSecrets`: credentials typed into the file move to the store. An MCP server's
/// variable that claims a secret the store does not hold, as after renaming the server by hand,
/// shows as empty. Returns whether anything changed.
pub fn move_inline(settings: &mut Map<String, Value>, secrets: &SecretStore) -> bool {
    let mut changed = false;
    map_secrets(settings, &mut |slot| {
        let typed = slot.field && !slot.redacted && !slot.value.is_empty();
        let moved = typed && secrets.set(&slot.name, slot.value.as_bytes()).is_ok();
        changed |= moved;
        if typed && !moved {
            eprintln!("failed to move a settings secret into the secret store");
        }
        SlotValue {
            value: if moved {
                String::new()
            } else {
                slot.value.clone()
            },
            redacted: slot.redacted || moved,
        }
    });
    map_mcp_variables(settings, &mut |site, variable| {
        let claimed = is_sensitive(variable)
            && variable.get("valueRedacted") == Some(&json!(true))
            && value_of(variable).is_empty();
        let mut variable = variable.clone();
        if claimed && matches!(secrets.get(&site_secret_name(site)), Ok(None)) {
            variable.shift_remove("valueRedacted");
            changed = true;
        }
        variable
    });
    changed
}

/// `planMcpServerSecrets`.
fn plan_mcp(
    current: &Map<String, Value>,
    mut next: Map<String, Value>,
) -> (Map<String, Value>, Vec<Change>) {
    let mut stored: Vec<(String, Map<String, Value>)> = Vec::new();
    let mut probe = current.clone();
    map_mcp_variables(&mut probe, &mut |site, variable| {
        if is_sensitive(variable) {
            stored.push((site_secret_name(site), variable.clone()));
        }
        variable.clone()
    });
    let mut changes = Vec::new();
    let mut kept: HashSet<String> = HashSet::new();
    map_mcp_variables(&mut next, &mut |site, variable| {
        let secret_name = site_secret_name(site);
        let mut plain = variable.clone();
        let value_redacted = plain.remove("valueRedacted") == Some(json!(true));
        let stored_as = plain.remove("storedAs");
        if !is_sensitive(&plain) {
            return plain;
        }
        let mut redacted = plain.clone();
        redacted.insert("value".into(), json!(""));
        redacted.insert("valueRedacted".into(), json!(true));
        let value = value_of(&plain);
        if !value.is_empty() {
            kept.insert(secret_name.clone());
            changes.push(Change::Write(secret_name, value.into_bytes()));
            return redacted;
        }
        if !value_redacted {
            return plain;
        }
        let from = match &stored_as {
            Some(stored_as) => site_secret_name(&Site {
                owner: site.owner.clone(),
                server: stored_as
                    .get("server")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                kind: site.kind,
                name: stored_as
                    .get("variable")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            }),
            None => secret_name.clone(),
        };
        let Some((_, previous)) = stored.iter().find(|(name, _)| *name == from) else {
            return plain;
        };
        kept.insert(secret_name.clone());
        let previous_value = value_of(previous);
        if previous.get("valueRedacted") != Some(&json!(true)) && !previous_value.is_empty() {
            changes.push(Change::Write(secret_name, previous_value.into_bytes()));
        } else if from != secret_name {
            changes.push(Change::Copy(secret_name, from));
        }
        redacted
    });
    for (name, _) in &stored {
        if !kept.contains(name) {
            changes.push(Change::Remove(name.clone()));
        }
    }
    (next, changes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    #[test]
    fn typed_credentials_move_to_the_store_and_the_file_keeps_the_marker() {
        let current = map(json!({}));
        let next = map(json!({
            "textGenerators": {"g": {"apiKey": "sk-1", "baseUrl": "https://x"}},
            "cloudSpeechCredentials": {"openai": "sk-2", "xai": ""},
        }));
        let (settings, changes) = plan(&current, &next);
        assert_eq!(settings["textGenerators"]["g"]["apiKey"], SECRET_REDACTED);
        assert_eq!(
            settings["cloudSpeechCredentials"]["openai"],
            SECRET_REDACTED
        );
        assert!(changes.contains(&Change::Write(
            format!("text-generator-{}-{}", encode("g"), encode("apiKey")),
            b"sk-1".to_vec()
        )));
        assert!(changes.contains(&Change::Write(
            "voice-cloud-openai".into(),
            b"sk-2".to_vec()
        )));
        assert!(changes.contains(&Change::Remove("voice-cloud-xai".into())));
    }

    #[test]
    fn echoed_marker_keeps_the_secret_and_a_removed_entry_drops_it() {
        let current = map(json!({"textGenerators": {"g": {"apiKey": SECRET_REDACTED}}}));
        let (settings, changes) = plan(&current, &current);
        assert_eq!(settings["textGenerators"]["g"]["apiKey"], SECRET_REDACTED);
        assert!(changes.is_empty(), "{changes:?}");
        let (_, changes) = plan(&current, &map(json!({"textGenerators": {}})));
        assert_eq!(
            changes,
            vec![Change::Remove(format!(
                "text-generator-{}-{}",
                encode("g"),
                encode("apiKey")
            ))]
        );
    }

    #[test]
    fn echoed_marker_restores_a_reference() {
        let reference = json!({"provider": "op", "reference": "op://v/i"});
        let current = map(json!({"textGenerators": {"g": {"apiKey": reference}}}));
        let next = map(json!({"textGenerators": {"g": {"apiKey": SECRET_REDACTED}}}));
        let (settings, _) = plan(&current, &next);
        assert_eq!(settings["textGenerators"]["g"]["apiKey"], reference);
    }

    #[test]
    fn mcp_variables_are_stored_by_name() {
        let next = map(
            json!({"mcpServers": {"m": {"transport": {"type": "stdio", "env": [
            {"name": "KEY", "value": "s3cret", "sensitive": true},
            {"name": "MODE", "value": "x", "sensitive": false}]}}}}),
        );
        let (settings, changes) = plan(&map(json!({})), &next);
        let env = &settings["mcpServers"]["m"]["transport"]["env"];
        assert_eq!(env[0]["value"], "");
        assert_eq!(env[0]["valueRedacted"], true);
        assert_eq!(env[1]["value"], "x");
        assert_eq!(
            changes,
            vec![Change::Write(
                format!("mcp-env-{}-env-{}", encode("m"), encode("KEY")),
                b"s3cret".to_vec()
            )]
        );
    }
}
