//! The secrets provider instances point at (`ProviderInstanceRegistry.readInstanceSecrets` over
//! `SecretResolver`): read through the configured secret provider and held for the server's life,
//! so nothing asks for another unlock. An instance that misses one does not start: a blank
//! credential would fail later with a less useful error, or fall back to an inherited one.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

use serde_json::{Map, Value, json};

use crate::settings_redaction::is_secret_reference;

/// Every read so far, failed ones included.
static HELD: LazyLock<Mutex<HashMap<String, Option<String>>>> = LazyLock::new(Mutex::default);
/// Reads queue up behind one unlock.
static READING: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(tokio::sync::Mutex::default);

/// A provider whose settings changed, such as another account, reads again.
fn key(settings: &Map<String, Value>, reference: &Value) -> String {
    let provider = reference["provider"].as_str().unwrap_or_default();
    let config = settings
        .get("secretProviders")
        .map_or(&Value::Null, |providers| &providers[provider]["config"]);
    json!([provider, reference["reference"], config]).to_string()
}

/// The places of an instance that hold a reference, with the name shown for each.
fn slots(instance: &mut Value) -> Vec<(String, &mut Value)> {
    let Some(instance) = instance.as_object_mut() else {
        return Vec::new();
    };
    let (mut slots, mut fields) = (Vec::new(), Vec::new());
    for (key, value) in instance.iter_mut() {
        match (key.as_str(), value) {
            ("environment", Value::Array(variables)) => {
                for variable in variables {
                    let name = variable["name"].as_str().unwrap_or_default().to_owned();
                    // A variable stores its reference beside a blank value.
                    let secret = variable.as_object_mut().and_then(|v| v.remove("secret"));
                    if let Some(secret) = secret.filter(is_secret_reference) {
                        variable["value"] = secret;
                        slots.push((name, &mut variable["value"]));
                    }
                }
            }
            ("config", Value::Object(config)) => {
                for (field, value) in config {
                    if is_secret_reference(value) {
                        fields.push((field.clone(), value));
                    } else if let Value::Object(by_host) = value {
                        let hosts = by_host.values_mut().filter(|v| is_secret_reference(v));
                        fields.extend(hosts.map(|value| (field.clone(), value)));
                    }
                }
            }
            _ => {}
        }
    }
    slots.append(&mut fields);
    slots
}

/// Reads the references of the enabled instances (of `only`, if given) that were not read yet, or
/// all of them again with `fresh`; a failed new read keeps the value held.
pub(super) async fn read(settings: &Map<String, Value>, only: Option<&str>, fresh: bool) {
    let mut wanted: Vec<Value> = Vec::new();
    let instances = settings.get("providerInstances").and_then(Value::as_object);
    for (id, instance) in instances.into_iter().flatten() {
        if only.is_none_or(|only| only == id)
            && crate::server_config::instance_enabled(id, Some(instance))
        {
            let mut instance = instance.clone();
            for (_, reference) in slots(&mut instance) {
                if !wanted.contains(reference) {
                    wanted.push(reference.take());
                }
            }
        }
    }
    let missing =
        |reference: &Value| fresh || !super::lock(&HELD).contains_key(&key(settings, reference));
    if !wanted.iter().any(missing) {
        return;
    }
    let _reading = READING.lock().await;
    let wanted: Vec<&Value> = wanted
        .iter()
        .filter(|reference| missing(reference))
        .collect();
    let values = crate::host::checks::read_secret_references(settings, &wanted).await;
    let mut held = super::lock(&HELD);
    for (reference, value) in wanted.iter().zip(values) {
        let slot = held.entry(key(settings, reference)).or_default();
        if value.is_some() {
            *slot = value;
        }
    }
}

/// `SecretCheck.check`: reads one reference again and holds what it answered; whether it did.
pub(super) async fn read_one(settings: &Map<String, Value>, reference: &Value) -> bool {
    let _reading = READING.lock().await;
    let value = crate::host::checks::read_secret_reference(settings, reference).await;
    let answered = value.is_some();
    if answered {
        super::lock(&HELD).insert(key(settings, reference), value);
    }
    answered
}

/// Every instance with its secrets in place, by id.
pub(super) fn resolved(settings: &Map<String, Value>) -> HashMap<String, Value> {
    let instances = settings.get("providerInstances").and_then(Value::as_object);
    let resolved = instances.into_iter().flatten().map(|(id, instance)| {
        let mut instance = instance.clone();
        resolve(settings, &mut instance);
        (id.clone(), instance)
    });
    resolved.collect()
}

/// Whether an instance points at this secret.
pub(super) fn uses(instance: &Value, reference: &Value) -> bool {
    let mut instance = instance.clone();
    slots(&mut instance).iter().any(|(_, held)| {
        held["provider"] == reference["provider"] && held["reference"] == reference["reference"]
    })
}

/// Why an instance cannot run for want of its secrets.
pub(crate) fn blocked(settings: &Map<String, Value>, instance: &Value) -> Option<String> {
    let mut instance = instance.clone();
    let slots = slots(&mut instance);
    let held = super::lock(&HELD);
    let mut unreadable: Vec<String> = Vec::new();
    for (name, reference) in slots {
        match held.get(&key(settings, reference)) {
            None => return Some("Reading secrets…".to_owned()),
            Some(None) => unreadable.push(name),
            Some(Some(_)) => {}
        }
    }
    (!unreadable.is_empty()).then(|| {
        format!(
            "Could not read {} from its secret provider. Unlock it, then refresh.",
            unreadable.join(", ")
        )
    })
}

/// Puts the values held in place of an instance's references. One without a value becomes blank,
/// so an inherited variable of that name cannot stand in for it.
pub(super) fn resolve(settings: &Map<String, Value>, instance: &mut Value) {
    let held = super::lock(&HELD);
    for (_, value) in slots(instance) {
        let secret = held.get(&key(settings, value)).cloned().flatten();
        *value = json!(secret.unwrap_or_default());
    }
}
