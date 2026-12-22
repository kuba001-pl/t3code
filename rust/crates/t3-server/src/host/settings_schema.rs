//! The encoded form of every setting a managed policy may set, generated from Node's
//! `ServerSettings` by `rust/scripts/gen-settings-schema.mjs`, and its decoder: a policy's values
//! are checked against it as Node's schema checks them.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::mcp_oauth::js_trim;

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("settings_schema.json")).expect("settings schema")
});

/// The type of a top-level setting; `None` for one a policy cannot manage.
pub fn field(name: &str) -> Option<&'static Value> {
    fields(&SCHEMA).iter().find(|field| field["name"] == name)
}

/// Whether a project's overrides can hold this top-level setting (`ProjectSettingsOverrides`).
pub fn is_project_key(name: &str) -> bool {
    SCHEMA["projectKeys"]
        .as_array()
        .is_some_and(|keys| keys.iter().any(|key| key == name))
}

fn fields(kind: &'static Value) -> &'static [Value] {
    kind["fields"].as_array().map_or(&[], Vec::as_slice)
}

/// Whether two JSON values are the same to JavaScript, where `1` and `1.0` are one number.
pub fn same_json(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => left.as_f64() == right.as_f64(),
        (Value::Array(left), Value::Array(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_json(left, right))
        }
        (Value::Object(left), Value::Object(right)) => {
            left.len() == right.len()
                && left
                    .iter()
                    .all(|(key, value)| right.get(key).is_some_and(|other| same_json(value, other)))
        }
        _ => left == right,
    }
}

/// `value` with whole numbers written as integers, as JavaScript writes them.
pub fn canonical_numbers(value: &Value) -> Value {
    match value {
        Value::Number(number) => match number.as_f64() {
            Some(float) => write_number(float),
            None => value.clone(),
        },
        Value::Array(items) => items.iter().map(canonical_numbers).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(key, item)| (key.clone(), canonical_numbers(item)))
            .collect(),
        _ => value.clone(),
    }
}

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

#[allow(clippy::cast_possible_truncation)]
fn write_number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() <= MAX_SAFE_INTEGER {
        json!(value as i64)
    } else {
        json!(value)
    }
}

/// `value` as the type `kind` stores it (trimmed, defaults filled, unknown keys dropped), or
/// `None` when the type refuses it.
pub fn decode(kind: &'static Value, value: &Value) -> Option<Value> {
    match kind["is"].as_str()? {
        "any" => Some(value.clone()),
        "null" => value.is_null().then_some(Value::Null),
        "boolean" => value.is_boolean().then(|| value.clone()),
        "literal" => same_json(value, &kind["value"]).then(|| value.clone()),
        "literals" => kind["values"]
            .as_array()?
            .iter()
            .any(|option| same_json(value, option))
            .then(|| value.clone()),
        "union" => kind["types"]
            .as_array()?
            .iter()
            .find_map(|member| decode(member, value)),
        "string" => decode_string(kind, value.as_str()?).map(Value::String),
        "number" => decode_number(kind, value.as_f64()?),
        "array" => decode_array(kind, value.as_array()?),
        "object" => decode_object(kind, value.as_object()?),
        _ => None,
    }
}

fn within(kind: &Value, size: f64) -> bool {
    kind["min"].as_f64().is_none_or(|min| size >= min)
        && kind["max"].as_f64().is_none_or(|max| size <= max)
        && kind["above"].as_f64().is_none_or(|above| size > above)
}

#[allow(clippy::cast_precision_loss)]
fn size(length: usize) -> f64 {
    length as f64
}

fn decode_string(kind: &Value, raw: &str) -> Option<String> {
    let text = if kind["trim"] == true {
        js_trim(raw)
    } else {
        raw
    };
    let accepted = !(kind["blank"] == false && js_trim(text).is_empty())
        && within(kind, size(text.encode_utf16().count()))
        && kind["match"]
            .as_array()
            .is_none_or(|patterns| patterns.iter().all(|pattern| matches(pattern, text)))
        && match kind["filter"].as_str() {
            Some("httpUrl") => is_plain_http_url(text),
            Some("notLocal") => text != "local",
            Some("notReserved") => !matches!(text, "t3-code" | "t3-code-direct"),
            _ => true,
        };
    accepted.then(|| text.to_owned())
}

/// Tests one of the schema's JavaScript patterns, whose `\d` is ASCII only.
fn matches(pattern: &Value, text: &str) -> bool {
    static COMPILED: LazyLock<Mutex<HashMap<String, Regex>>> = LazyLock::new(Mutex::default);
    let Some(source) = pattern.as_str() else {
        return false;
    };
    let mut compiled = COMPILED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    compiled
        .entry(source.to_owned())
        .or_insert_with(|| {
            Regex::new(&source.replace(r"\d", "[0-9]")).expect("settings schema pattern")
        })
        .is_match(text)
}

/// A generator's base URL: http or https, without credentials, a query or a fragment.
fn is_plain_http_url(text: &str) -> bool {
    url::Url::parse(text).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none_or(str::is_empty)
            && url.query().is_none_or(str::is_empty)
            && url.fragment().is_none_or(str::is_empty)
    })
}

fn decode_number(kind: &Value, value: f64) -> Option<Value> {
    if kind["int"] == true && (value.fract() != 0.0 || value.abs() > MAX_SAFE_INTEGER) {
        return None;
    }
    let value = match kind["clamp"].as_array().map(Vec::as_slice) {
        Some([low, high]) => value.clamp(low.as_f64()?, high.as_f64()?),
        _ => value,
    };
    // Durations are whole nanoseconds, written in milliseconds.
    let value = if kind["duration"] == true {
        (value * 1e6).round() / 1e6
    } else {
        value
    };
    within(kind, value).then(|| write_number(value))
}

fn decode_array(kind: &'static Value, items: &[Value]) -> Option<Value> {
    let decoded = items
        .iter()
        .map(|item| decode(&kind["item"], item))
        .filter(|item| item.is_some() || kind["drops"] != true)
        .collect::<Option<Vec<_>>>()?;
    let accepted = within(kind, size(decoded.len()))
        && match kind["filter"].as_str() {
            Some("uniqueIds") => {
                let ids: HashSet<_> = decoded.iter().map(|host| host["id"].as_str()).collect();
                ids.len() == decoded.len()
            }
            Some("uniqueTerms") => unique_terms(&decoded),
            _ => true,
        };
    accepted.then_some(Value::Array(decoded))
}

/// `SpeechCustomWords`: every term and alias is spelled once, whatever its case.
fn unique_terms(entries: &[Value]) -> bool {
    let nfc = icu_normalizer::ComposingNormalizerBorrowed::new_nfc();
    let mut seen = HashSet::new();
    entries
        .iter()
        .flat_map(|entry| {
            std::iter::once(&entry["term"]).chain(entry["aliases"].as_array().into_iter().flatten())
        })
        .all(|spelling| {
            let key = nfc
                .normalize(js_trim(spelling.as_str().unwrap_or_default()))
                .to_lowercase();
            !key.is_empty() && seen.insert(key)
        })
}

/// A struct field's value, or `Some(None)` where the type leaves the key out.
pub fn decode_field(field: &'static Value, value: &Value) -> Option<Option<Value>> {
    match decode(&field["type"], value) {
        _ if value.is_null() && field["omitsNull"] == true => Some(None),
        Some(decoded) => Some(Some(decoded)),
        None => match field["unknownAs"].as_str()? {
            "null" => Some(Some(Value::Null)),
            _ => Some(None),
        },
    }
}

fn decode_object(kind: &'static Value, object: &Map<String, Value>) -> Option<Value> {
    let mut decoded = Map::new();
    for field in fields(kind) {
        let name = field["name"].as_str()?;
        match object.get(name) {
            Some(value) => {
                if let Some(value) = decode_field(field, value)? {
                    decoded.insert(name.to_owned(), value);
                }
            }
            None => match field.get("default") {
                Some(default) => {
                    decoded.insert(name.to_owned(), default.clone());
                }
                None if field["optional"] == true => {}
                None => return None,
            },
        }
    }
    if let Some(entries) = kind.get("entries") {
        for (key, value) in object {
            let key = decode(&entries["key"], &json!(key))?;
            decoded.insert(key.as_str()?.to_owned(), decode(&entries["value"], value)?);
        }
    }
    let accepted = match kind["filter"].as_str() {
        Some("idleBelowSession") => {
            decoded.get("idleMinutes")?.as_f64()? < decoded.get("maxSessionMinutes")?.as_f64()?
        }
        _ => true,
    };
    accepted.then_some(Value::Object(decoded))
}
