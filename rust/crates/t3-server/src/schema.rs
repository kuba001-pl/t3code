//! Decoding of request payloads as Effect's schemas do: known keys only, or the first issue as the
//! defect clients see.

use serde_json::{Map, Value, json};

pub type Decoded = Result<Value, String>;
pub type Field<'a> = (&'a str, Presence, &'a dyn Fn(&Value) -> Decoded);

#[derive(Clone, Copy, PartialEq)]
pub enum Presence {
    Required,
    /// `Schema.optional`. The wire has no `undefined`; clients send null for it.
    Optional,
    /// `Schema.optionalKey`: left out or a value, never null.
    OptionalKey,
}

/// Prefixes an issue's path with one more step.
pub fn under(step: &str, issue: String) -> String {
    match issue.split_once("\n  at ") {
        Some((message, path)) => format!("{message}\n  at {step}{path}"),
        None => format!("{issue}\n  at {step}"),
    }
}

/// Whether an issue is about the value's type, which an optional field then also names null for.
fn is_other_type(issue: &str, value: &Value) -> bool {
    let Some(expected) = issue
        .strip_prefix("Expected ")
        .filter(|expected| !expected.contains("\n  at "))
    else {
        return false;
    };
    match expected.as_bytes().first() {
        Some(b'"') => !value.is_string(),
        Some(b'{') => !value.is_object(),
        Some(b'0'..=b'9') => !value.is_number(),
        _ => !expected.starts_with("a ") && !expected.starts_with("an "),
    }
}

/// A struct with the given `(key, presence, schema)` fields.
pub fn object(value: &Value, expected: &str, fields: &[Field<'_>]) -> Decoded {
    let Some(source) = value.as_object() else {
        return Err(format!("Expected {expected}"));
    };
    let mut decoded = Map::new();
    for (key, presence, decode) in fields {
        let step = format!("[\"{key}\"]");
        match source.get(*key) {
            None if *presence == Presence::Required => {
                return Err(under(&step, "Missing key".into()));
            }
            None => {}
            Some(Value::Null) if *presence == Presence::Optional => {}
            Some(field) => {
                let field = decode(field).map_err(|mut issue| {
                    if *presence == Presence::Optional && is_other_type(&issue, field) {
                        issue.push_str(" | null");
                    }
                    under(&step, issue)
                })?;
                decoded.insert((*key).to_owned(), field);
            }
        }
    }
    Ok(Value::Object(decoded))
}

pub fn text(max: usize) -> impl Fn(&Value) -> Decoded {
    move |value| {
        let text = value.as_str().ok_or("Expected string")?;
        if text.encode_utf16().count() > max {
            return Err(format!("Expected a value with a length of at most {max}"));
        }
        Ok(value.clone())
    }
}

/// `TrimmedNonEmptyString`, bounded.
pub fn trimmed(max: usize) -> impl Fn(&Value) -> Decoded {
    move |value| {
        let text = crate::mcp_oauth::js_trim(value.as_str().ok_or("Expected string")?);
        if text.is_empty() {
            return Err("Expected a non-blank string".into());
        }
        if text.encode_utf16().count() > max {
            return Err(format!("Expected a value with a length of at most {max}"));
        }
        Ok(json!(text))
    }
}

pub fn flag(value: &Value) -> Decoded {
    match value {
        Value::Bool(_) => Ok(value.clone()),
        _ => Err("Expected boolean".into()),
    }
}

pub fn integer(value: &Value) -> Decoded {
    let number = value.as_f64().ok_or("Expected number")?;
    if number.fract() != 0.0 || number.abs() > 9_007_199_254_740_991.0 {
        return Err("Expected an integer".into());
    }
    Ok(value.clone())
}

/// `PositiveInt`.
pub fn positive(value: &Value) -> Decoded {
    let decoded = integer(value)?;
    if decoded.as_f64().is_some_and(|number| number < 1.0) {
        return Err("Expected a value greater than or equal to 1".into());
    }
    Ok(decoded)
}

pub fn literal(options: &'static [&'static str]) -> impl Fn(&Value) -> Decoded {
    move |value| {
        if value.as_str().is_some_and(|text| options.contains(&text)) {
            return Ok(value.clone());
        }
        let options: Vec<String> = options.iter().map(|option| format!("{option:?}")).collect();
        Err(format!("Expected {}", options.join(" | ")))
    }
}

/// A list of at most `max` items.
pub fn array(value: &Value, max: usize, decode: &dyn Fn(&Value) -> Decoded) -> Decoded {
    let items = value.as_array().ok_or("Expected array")?;
    let mut decoded = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        decoded.push(decode(item).map_err(|issue| under(&format!("[{index}]"), issue))?);
    }
    if decoded.len() > max {
        return Err(format!("Expected a value with a length of at most {max}"));
    }
    Ok(Value::Array(decoded))
}
