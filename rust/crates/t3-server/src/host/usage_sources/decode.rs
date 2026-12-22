//! Strict reads of a hub's or quota server's JSON. The clients are told only that an answer was
//! unreadable, never why, so a failure carries nothing.

use serde_json::Value;

pub type Decoded<T> = Result<T, ()>;

pub fn parse(text: &str) -> Decoded<Value> {
    serde_json::from_str(text).map_err(|_| ())
}

pub fn object(value: &Value) -> Decoded<&Value> {
    value.is_object().then_some(value).ok_or(())
}

pub fn required<'a>(value: &'a Value, key: &str) -> Decoded<&'a Value> {
    value.get(key).ok_or(())
}

pub fn string(value: &Value) -> Decoded<&str> {
    value.as_str().ok_or(())
}

pub fn number(value: &Value) -> Decoded<f64> {
    value.as_f64().ok_or(())
}

/// `Schema.optional(Schema.String)`: absent or a string, never null.
pub fn optional_str<'a>(value: &'a Value, key: &str) -> Decoded<Option<&'a str>> {
    value.get(key).map(string).transpose()
}

pub fn nullable_number(value: &Value, key: &str) -> Decoded<Option<f64>> {
    match &value[key] {
        Value::Null => Ok(None),
        value => number(value).map(Some),
    }
}

pub fn optional_array<'a>(value: &'a Value, key: &str) -> Decoded<&'a [Value]> {
    match value.get(key) {
        None => Ok(&[]),
        Some(value) => value.as_array().map(Vec::as_slice).ok_or(()),
    }
}

/// `TrimmedNonEmptyString`.
pub fn trimmed(value: &Value) -> Decoded<String> {
    let text = string(value)?.trim();
    (!text.is_empty()).then(|| text.to_owned()).ok_or(())
}
