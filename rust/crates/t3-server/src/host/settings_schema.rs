//! The encoded form of every setting, of a client's settings update and of a project mutation, generated from Node's
//! contracts by `rust/scripts/gen-settings-schema.mjs`, and its decoder: the settings file, updates
//! and a managed policy's values are checked against it as Node's schema checks them.

use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{Map, Value, json};

use crate::mcp_oauth::js_trim;

static SCHEMA: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("settings_schema.json")).expect("settings schema")
});

/// The type of a top-level setting.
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

/// What a value got wrong, and where, in the words of Node's schema.
#[derive(Debug, Clone, PartialEq)]
pub struct Issues(Vec<(String, String)>);

impl Issues {
    fn one(message: impl Into<String>) -> Self {
        Self(vec![(String::new(), message.into())])
    }

    fn under(mut self, step: &str) -> Self {
        for (path, _) in &mut self.0 {
            path.insert_str(0, step);
        }
        self
    }

    fn under_key(self, key: &str) -> Self {
        self.under(&format!("[{}]", json!(key)))
    }
}

impl std::fmt::Display for Issues {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (index, (path, message)) in self.0.iter().enumerate() {
            let line = if index == 0 { "" } else { "\n" };
            write!(f, "{line}{message}")?;
            if !path.is_empty() {
                write!(f, "\n  at {path}")?;
            }
        }
        Ok(())
    }
}

type Decoded = Result<Value, Issues>;

/// How much of a type is checked. Node reads a field that has a default in two passes, the first
/// of which looks at the types inside it and at the checks on values stored as they are.
#[derive(Clone, Copy, PartialEq)]
enum Pass {
    Types,
    Full,
}

/// `value` as the type `kind` stores it: trimmed, defaults filled, unknown keys dropped.
pub fn decode(kind: &'static Value, value: &Value) -> Decoded {
    decode_in(Pass::Full, kind, value)
}

fn other_type(kind: &'static Value, value: &Value) -> Issues {
    if let Some(says) = kind["says"].as_str() {
        match kind["is"].as_str() {
            // None of the options reads a value of a type they do take.
            Some("union") if has_type_of(kind, value) => {
                return Issues::one(says.trim_end_matches(" | undefined"));
            }
            Some("literals") if has_type_of(kind, value) => {}
            _ => return Issues::one(says),
        }
    }
    let expected = match kind["is"].as_str() {
        Some("literal") => kind["value"].to_string(),
        Some("literals") => {
            let options: Vec<String> = kind["values"]
                .as_array()
                .into_iter()
                .flatten()
                .map(Value::to_string)
                .collect();
            options.join(" | ")
        }
        name => name.unwrap_or_default().to_owned(),
    };
    Issues::one(format!("Expected {expected}"))
}

fn decode_in(pass: Pass, kind: &'static Value, value: &Value) -> Decoded {
    if let Some(from) = kind["from"].as_str() {
        return decode_rewritten(from, pass, kind, value);
    }
    decode_plain(pass, kind, value)
}

/// A type whose stored shape differs from the one the server works with, or once did.
fn decode_rewritten(from: &str, pass: Pass, kind: &'static Value, value: &Value) -> Decoded {
    match (from, value) {
        // Older files named the instance `provider`, and nulls stand for keys left out.
        ("modelSelection", Value::Object(source)) => {
            let model = source
                .get("model")
                .ok_or_else(|| Issues::one("Missing key").under_key("model"))?;
            let mut selection = json!({"model": model});
            let instance = source.get("instanceId").or_else(|| {
                source
                    .get("provider")
                    .filter(|provider| provider.is_string())
            });
            if pass == Pass::Full && instance.is_none() {
                return Err(Issues::one("Expected string").under_key("instanceId"));
            }
            selection["instanceId"] = json!(instance);
            if let Some(options) = source.get("options").filter(|options| !options.is_null()) {
                let field = fields(kind)
                    .iter()
                    .find(|field| name_of(field) == "options");
                if let Some(field) = field {
                    if !has_type_of(&field["type"], options) {
                        let says = kind["optionsSay"].as_str().unwrap_or_default();
                        return Err(Issues::one(says).under_key("options"));
                    }
                    decode_field_in(pass, field, options)
                        .map_err(|issues| issues.under_key("options"))?;
                }
                selection["options"] = options.clone();
            }
            if pass == Pass::Types {
                return Ok(selection);
            }
            decode_plain(pass, kind, &selection)
        }
        ("optionsById", Value::Object(options)) => {
            let listed = options.iter().filter_map(|(id, value)| {
                let id = js_trim(id);
                let value = match value {
                    Value::String(text) => Some(js_trim(text))
                        .filter(|text| !text.is_empty())
                        .map(|text| json!(text)),
                    Value::Bool(_) => Some(value.clone()),
                    _ => None,
                }?;
                (!id.is_empty()).then(|| json!({"id": id, "value": value}))
            });
            Ok(listed.collect())
        }
        ("writingStyle", Value::String(instructions)) => {
            let instructions = js_trim(instructions);
            let mode = if instructions.is_empty() {
                "repo_conventions"
            } else {
                "custom"
            };
            Ok(json!({
                "mode": mode,
                "customInstructions": instructions,
                "followChangeRequestTemplates": true,
            }))
        }
        ("environmentVariable", _) => {
            let mut variable = decode_plain(pass, kind, value)?;
            if variable.get("secret").is_some() {
                variable["value"] = json!("");
                variable["sensitive"] = json!(true);
            }
            Ok(variable)
        }
        _ => Err(other_type(kind, value)),
    }
}

fn decode_plain(pass: Pass, kind: &'static Value, value: &Value) -> Decoded {
    let refused = || other_type(kind, value);
    let same = |accepted: bool| accepted.then(|| value.clone()).ok_or_else(refused);
    match kind["is"].as_str().unwrap_or_default() {
        "null" => same(value.is_null()),
        "boolean" => same(value.is_boolean()),
        "literal" => same(same_json(value, &kind["value"])),
        "literals" => same(
            kind["values"]
                .as_array()
                .is_some_and(|options| options.iter().any(|option| same_json(value, option))),
        ),
        "union" => decode_union(pass, kind, value),
        "string" => {
            let text = value.as_str().ok_or_else(refused)?;
            decode_string(pass, kind, text).map(Value::String)
        }
        "number" => decode_number(pass, kind, value.as_f64().ok_or_else(refused)?),
        "array" => decode_array(pass, kind, value.as_array().ok_or_else(refused)?),
        "object" => decode_object(pass, kind, value.as_object().ok_or_else(refused)?),
        _ => Ok(value.clone()),
    }
}

/// Whether `value` has the JSON type `kind` is of, whatever it holds.
fn has_type_of(kind: &'static Value, value: &Value) -> bool {
    match kind["from"].as_str() {
        Some("writingStyle") => return value.is_string(),
        Some("optionsById") => return value.is_object(),
        _ => {}
    }
    let same_type = |other: &Value| std::mem::discriminant(other) == std::mem::discriminant(value);
    match kind["is"].as_str().unwrap_or_default() {
        "null" => value.is_null(),
        "boolean" => value.is_boolean(),
        "literal" => same_type(&kind["value"]),
        "literals" => kind["values"]
            .as_array()
            .is_some_and(|options| options.iter().any(same_type)),
        "string" => value.is_string(),
        "number" => value.is_number(),
        "array" => value.is_array(),
        "object" => value.is_object(),
        "union" => members(kind).iter().any(|kind| has_type_of(kind, value)),
        _ => true,
    }
}

/// Whether a union reads `value` as `kind`: by its type and, for objects, by their literal fields.
fn is_candidate(kind: &'static Value, value: &Value) -> bool {
    if kind.get("from").is_some() {
        return has_type_of(kind, value);
    }
    match kind["is"].as_str().unwrap_or_default() {
        "literal" => same_json(value, &kind["value"]),
        "object" => {
            let tags = || {
                fields(kind).iter().filter(|field| {
                    field["type"]["is"] == "literal" && field.get("default").is_none()
                })
            };
            value.is_object()
                && (tags().next().is_none()
                    || tags().any(|field| value.get(name_of(field)).is_some()))
                && tags().all(|field| {
                    value
                        .get(name_of(field))
                        .is_none_or(|value| same_json(value, &field["type"]["value"]))
                })
        }
        _ => has_type_of(kind, value),
    }
}

fn members(kind: &'static Value) -> &'static [Value] {
    kind["types"].as_array().map_or(&[], Vec::as_slice)
}

fn name_of(field: &'static Value) -> &'static str {
    field["name"].as_str().unwrap_or_default()
}

fn decode_union(pass: Pass, kind: &'static Value, value: &Value) -> Decoded {
    let mut issues = Vec::new();
    for member in members(kind) {
        if !is_candidate(member, value) {
            continue;
        }
        match decode_in(pass, member, value) {
            Ok(decoded) => return Ok(decoded),
            Err(found) => issues.extend(found.0),
        }
    }
    Err(if issues.is_empty() {
        other_type(kind, value)
    } else {
        Issues(issues)
    })
}

fn is_unchecked(pass: Pass, kind: &Value) -> bool {
    pass == Pass::Types && kind["early"] != true
}

fn check_size(kind: &Value, size: f64, noun: &str) -> Result<(), Issues> {
    let (min, max) = (kind["min"].as_f64(), kind["max"].as_f64());
    let show = write_number;
    if let (Some(min), Some(max), "a value") = (min, max, noun) {
        return if size >= min && size <= max {
            Ok(())
        } else {
            let (min, max) = (show(min), show(max));
            Err(Issues::one(format!(
                "Expected {noun} between {min} and {max}"
            )))
        };
    }
    if let Some(min) = min.filter(|min| size < *min) {
        let how = if noun == "a value" {
            "greater than or equal to"
        } else {
            "of at least"
        };
        return Err(Issues::one(format!("Expected {noun} {how} {}", show(min))));
    }
    if let Some(max) = max.filter(|max| size > *max) {
        let how = if noun == "a value" {
            "less than or equal to"
        } else {
            "of at most"
        };
        return Err(Issues::one(format!("Expected {noun} {how} {}", show(max))));
    }
    if let Some(above) = kind["above"].as_f64().filter(|above| size <= *above) {
        return Err(Issues::one(format!(
            "Expected {noun} greater than {}",
            show(above)
        )));
    }
    Ok(())
}

const LENGTH: &str = "a value with a length";

#[allow(clippy::cast_precision_loss)]
fn size(length: usize) -> f64 {
    length as f64
}

fn decode_string(pass: Pass, kind: &Value, raw: &str) -> Result<String, Issues> {
    if is_unchecked(pass, kind) {
        return Ok(raw.to_owned());
    }
    let text = if kind["trim"] == true {
        js_trim(raw)
    } else {
        raw
    };
    if kind["blank"] == false && js_trim(text).is_empty() {
        return Err(Issues::one("Expected a non-blank string"));
    }
    check_size(kind, size(text.encode_utf16().count()), LENGTH)?;
    for pattern in kind["match"].as_array().into_iter().flatten() {
        if !matches(pattern, text) {
            let pattern = pattern.as_str().unwrap_or_default();
            return Err(Issues::one(format!(
                "Expected a string matching the RegExp {pattern}"
            )));
        }
    }
    let refusal = match kind["filter"].as_str() {
        Some("httpUrl") if !is_plain_http_url(text) => "Expected <filter>".to_owned(),
        Some("notLocal") if text == "local" => "The local host id is reserved.".to_owned(),
        Some("notReserved") if matches!(text, "t3-code" | "t3-code-direct") => {
            format!("\"{text}\" is reserved for T3 Code.")
        }
        _ => return Ok(text.to_owned()),
    };
    Err(Issues::one(refusal))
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

fn decode_number(pass: Pass, kind: &Value, value: f64) -> Decoded {
    if is_unchecked(pass, kind) {
        return Ok(write_number(value));
    }
    if kind["int"] == true && (value.fract() != 0.0 || value.abs() > MAX_SAFE_INTEGER) {
        return Err(Issues::one("Expected an integer"));
    }
    let value = match kind["clamp"].as_array().map(Vec::as_slice) {
        Some([low, high]) => value.clamp(
            low.as_f64().unwrap_or(f64::MIN),
            high.as_f64().unwrap_or(f64::MAX),
        ),
        _ => value,
    };
    // Durations are whole nanoseconds, written in milliseconds.
    let value = if kind["duration"] == true {
        (value * 1e6).round() / 1e6
    } else {
        value
    };
    check_size(kind, value, "a value")?;
    Ok(write_number(value))
}

fn decode_array(pass: Pass, kind: &'static Value, items: &[Value]) -> Decoded {
    let drops = kind["drops"] == true;
    let mut decoded = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        match decode_in(pass, &kind["item"], item) {
            Ok(item) => decoded.push(item),
            Err(_) if drops => {}
            Err(issues) => return Err(issues.under(&format!("[{index}]"))),
        }
    }
    if !is_unchecked(pass, kind) {
        check_size(kind, size(decoded.len()), LENGTH)?;
        let refusal = match kind["filter"].as_str() {
            Some("uniqueIds") => {
                let ids: HashSet<_> = decoded.iter().map(|host| host["id"].as_str()).collect();
                (ids.len() != decoded.len()).then_some("Device host ids must be unique.")
            }
            Some("uniqueTerms") => (!unique_terms(&decoded))
                .then_some("Dictionary terms and aliases must be unique and nonempty."),
            _ => None,
        };
        if let Some(refusal) = refusal {
            return Err(Issues::one(refusal));
        }
    }
    Ok(Value::Array(decoded))
}

/// `SpeechCustomWords`: every term and alias is spelled once, whatever its case.
pub(crate) fn unique_terms(entries: &[Value]) -> bool {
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

/// A struct field's value, or `None` where the type leaves the key out.
pub fn decode_field(field: &'static Value, value: &Value) -> Result<Option<Value>, Issues> {
    decode_field_in(Pass::Full, field, value)
}

fn decode_field_in(
    pass: Pass,
    field: &'static Value,
    value: &Value,
) -> Result<Option<Value>, Issues> {
    if value.is_null() && field["omitsNull"] == true {
        return Ok(None);
    }
    let kind = &field["type"];
    let decoded = if pass == Pass::Full && field["twice"] == true {
        decode_in(Pass::Types, kind, value).and_then(|_| decode_in(pass, kind, value))
    } else {
        decode_in(pass, kind, value)
    };
    match (decoded, field["unknownAs"].as_str()) {
        (Ok(decoded), _) => Ok(Some(decoded)),
        (Err(_), Some("null")) => Ok(Some(Value::Null)),
        (Err(_), Some(_)) => Ok(None),
        (Err(issues), None) => Err(issues),
    }
}

fn decode_object(pass: Pass, kind: &'static Value, object: &Map<String, Value>) -> Decoded {
    let mut decoded = Map::new();
    for field in fields(kind) {
        let name = name_of(field);
        match object.get(name) {
            Some(value) => {
                if let Some(value) =
                    decode_field_in(pass, field, value).map_err(|issues| issues.under_key(name))?
                {
                    decoded.insert(name.to_owned(), value);
                }
            }
            None => match field.get("default") {
                Some(default) => {
                    decoded.insert(name.to_owned(), default.clone());
                }
                None if field["optional"] == true => {}
                None => return Err(Issues::one("Missing key").under_key(name)),
            },
        }
    }
    if let Some(entries) = kind.get("entries") {
        for (key, value) in object {
            if fields(kind).iter().any(|field| name_of(field) == key) {
                continue;
            }
            let name = decode_in(pass, &entries["key"], &json!(key))
                .map_err(|issues| issues.under_key(key))?;
            let value = decode_in(pass, &entries["value"], value)
                .map_err(|issues| issues.under_key(key))?;
            decoded.insert(name.as_str().unwrap_or(key).to_owned(), value);
        }
    }
    if !is_unchecked(pass, kind) && kind["filter"] == "idleBelowSession" {
        let minutes = |key: &str| decoded.get(key).and_then(Value::as_f64);
        if minutes("idleMinutes") >= minutes("maxSessionMinutes") {
            return Err(Issues::one(
                "Idle minutes must be smaller than session minutes.",
            ));
        }
    }
    Ok(Value::Object(decoded))
}

/// The settings file, whole: every field with its default filled in.
pub fn decode_file(file: &Value) -> Result<Map<String, Value>, Issues> {
    match decode(&SCHEMA, file)? {
        Value::Object(settings) => Ok(settings),
        _ => Ok(Map::new()),
    }
}

/// The `server.updateSettings` request.
pub fn decode_update(payload: &Value) -> Decoded {
    decode(&SCHEMA["update"], payload)
}

/// `ProjectMutation`.
pub fn decode_project_mutation(payload: &Value) -> Decoded {
    decode(&SCHEMA["projectMutation"], payload)
}
