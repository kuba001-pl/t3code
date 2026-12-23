//! Tool arguments checked against the tool's advertised input schema, with the TS server's
//! `InvalidParams` wording: unknown top-level arguments first, then every decode issue as
//! `<message>\n  at ["key"][0]...`. Optional arguments accept `null` as absent, as the TS
//! parameter schemas do.

use super::string_rules::{StringRules, rule_path};

use serde_json::{Map, Value};

/// `Schema.isTrimmed`, as the advertised schemas spell it.
const TRIMMED: &str = r"^\S[\s\S]*\S$|^\S$|^$";

/// `Err(message)` for `Invalid parameters for tool '<name>': <message>`.
pub fn check(schema: &Value, args: &Map<String, Value>) -> Result<(), String> {
    check_with(schema, args, &StringRules::default())
}

/// [`check`], with the rules the TS schemas add beyond JSON Schema ([`super::string_rules`]).
pub fn check_with(
    schema: &Value,
    args: &Map<String, Value>,
    rules: &StringRules,
) -> Result<(), String> {
    let properties = schema["properties"].as_object();
    let unknown: Vec<&String> = args
        .keys()
        .filter(|key| properties.is_none_or(|props| !props.contains_key(*key)))
        .collect();
    if !unknown.is_empty() {
        let accepted = properties
            .map(|props| props.keys().cloned().collect::<Vec<_>>().join(", "))
            .unwrap_or_default();
        let names = unknown
            .iter()
            .map(|key| format!("\"{key}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let noun = if unknown.len() == 1 {
            "argument"
        } else {
            "arguments"
        };
        return Err(format!(
            "Unknown {noun} {names}. Accepted arguments: {accepted}."
        ));
    }
    let mut issues = Vec::new();
    object(schema, args, &mut String::new(), &mut issues, rules);
    if issues.is_empty() {
        Ok(())
    } else {
        Err(issues.join("\n"))
    }
}

fn push(issues: &mut Vec<String>, path: &str, message: String) {
    issues.push(format!("{message}\n  at {path}"));
}

fn object(
    schema: &Value,
    value: &Map<String, Value>,
    path: &mut String,
    issues: &mut Vec<String>,
    rules: &StringRules,
) {
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|names| names.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    if let Some(properties) = schema["properties"].as_object() {
        for (key, property) in properties {
            let at = path.len();
            path.push_str(&format!("[\"{key}\"]"));
            let is_required = required.contains(&key.as_str());
            match value.get(key) {
                None if is_required => push(issues, path, "Missing key".into()),
                None => {}
                Some(Value::Null) if !is_required => {}
                Some(item) => check_value(property, item, !is_required, path, issues, rules),
            }
            path.truncate(at);
        }
    }
    if let Some(extra) = schema.get("additionalProperties").filter(|s| s.is_object()) {
        let known = schema["properties"].as_object();
        for (key, item) in value {
            if known.is_some_and(|props| props.contains_key(key)) {
                continue;
            }
            let at = path.len();
            path.push_str(&format!("[\"{key}\"]"));
            check_value(extra, item, false, path, issues, rules);
            path.truncate(at);
        }
    }
}

/// Optional literal unions are not nullable in the TS schemas; optional scalars are.
fn expected(schema: &Value, optional: bool) -> String {
    if let Some(values) = schema["enum"].as_array() {
        let literals = values
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join(" | ");
        return format!("Expected {literals}");
    }
    let base = {
        match schema["type"].as_str() {
            Some("integer") => "number".to_owned(),
            Some(other) => other.to_owned(),
            None => "unknown".to_owned(),
        }
    };
    if optional {
        format!("Expected {base} | null")
    } else {
        format!("Expected {base}")
    }
}

fn number_bound(value: &Value) -> String {
    value
        .as_i64()
        .map(|n| n.to_string())
        .or_else(|| value.as_f64().map(|n| n.to_string()))
        .unwrap_or_default()
}

fn length(schema: &Value, len: usize, min_key: &str, max_key: &str) -> Option<String> {
    if let Some(min) = schema[min_key].as_u64()
        && (len as u64) < min
    {
        return Some(format!("Expected a value with a length of at least {min}"));
    }
    if let Some(max) = schema[max_key].as_u64()
        && (len as u64) > max
    {
        return Some(format!("Expected a value with a length of at most {max}"));
    }
    None
}

fn check_value(
    schema: &Value,
    value: &Value,
    optional: bool,
    path: &mut String,
    issues: &mut Vec<String>,
    rules: &StringRules,
) {
    if let Some(branches) = schema["anyOf"].as_array() {
        let mut first = None;
        for branch in branches {
            let mut found = Vec::new();
            check_value(branch, value, false, path, &mut found, rules);
            if found.is_empty() {
                return;
            }
            first.get_or_insert(found);
        }
        issues.extend(first.unwrap_or_default());
        return;
    }
    if let Some(values) = schema["enum"].as_array() {
        if !values.contains(value) {
            push(issues, path, expected(schema, optional));
        }
        return;
    }
    match schema["type"].as_str() {
        Some("string") => match value.as_str() {
            Some(text) => {
                if rules.mcp_server_name.contains(&rule_path(path)) {
                    for issue in crate::host::settings_patch::mcp_server_name_issues(text) {
                        push(issues, path, issue);
                    }
                } else if text.trim().is_empty()
                    && !rules.non_blank.is_empty()
                    && rules.non_blank.contains(&rule_path(path))
                {
                    push(issues, path, "Expected a non-blank string".into());
                } else if schema["pattern"] == TRIMMED && text.trim() != text {
                    push(
                        issues,
                        path,
                        "Expected a string with no leading or trailing whitespace".into(),
                    );
                } else if let Some(message) = length(
                    schema,
                    text.encode_utf16().count(),
                    "minLength",
                    "maxLength",
                ) {
                    push(issues, path, message);
                }
            }
            None => push(issues, path, expected(schema, optional)),
        },
        Some(kind @ ("integer" | "number")) => match value.as_f64() {
            Some(n) => {
                if kind == "integer" && n.fract() != 0.0 {
                    push(issues, path, "Expected an integer".into());
                } else if let Some(low) = schema["exclusiveMinimum"].as_f64()
                    && n <= low
                {
                    push(issues, path, format!("Expected a value greater than {low}"));
                } else if let Some(high) = schema["exclusiveMaximum"].as_f64()
                    && n >= high
                {
                    push(issues, path, format!("Expected a value less than {high}"));
                } else if let (Some(min), Some(max)) = (
                    schema.get("minimum").and_then(Value::as_f64),
                    schema.get("maximum").and_then(Value::as_f64),
                ) && (n < min || n > max)
                    && rules.between.contains(&rule_path(path))
                {
                    push(
                        issues,
                        path,
                        format!(
                            "Expected a value between {} and {}",
                            number_bound(&schema["minimum"]),
                            number_bound(&schema["maximum"])
                        ),
                    );
                } else if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
                    && n < min
                {
                    push(
                        issues,
                        path,
                        format!(
                            "Expected a value greater than or equal to {}",
                            number_bound(&schema["minimum"])
                        ),
                    );
                } else if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
                    && n > max
                {
                    push(
                        issues,
                        path,
                        format!(
                            "Expected a value less than or equal to {}",
                            number_bound(&schema["maximum"])
                        ),
                    );
                }
            }
            None => push(issues, path, expected(schema, optional)),
        },
        Some("boolean") => {
            if !value.is_boolean() {
                push(issues, path, expected(schema, optional));
            }
        }
        Some("array") => match value.as_array() {
            Some(items) => {
                if let Some(message) = length(schema, items.len(), "minItems", "maxItems") {
                    push(issues, path, message);
                    return;
                }
                if let Some(item_schema) = schema.get("items") {
                    for (index, item) in items.iter().enumerate() {
                        let at = path.len();
                        path.push_str(&format!("[{index}]"));
                        check_value(item_schema, item, false, path, issues, rules);
                        path.truncate(at);
                    }
                }
            }
            None => push(issues, path, expected(schema, optional)),
        },
        Some("object") => match value.as_object() {
            Some(fields) => {
                if let Some(message) = unmatched_union(schema, fields, path) {
                    push(issues, path, message);
                    return;
                }
                object(schema, fields, path, issues, rules);
            }
            None => push(issues, path, expected(schema, optional)),
        },
        _ => {}
    }
}

/// Arguments that are tagged unions in the TS schemas, advertised as one merged object, with
/// their tag: by the property's name.
const TAGGED_UNIONS: [(&str, &str); 8] = [
    ("schedule", "type"),
    ("attachments", "type"),
    ("upload", "type"),
    ("sourcePoint", "type"),
    ("workspaceStrategy", "type"),
    ("projectIcon", "kind"),
    ("sourceControlWritingStyle", "mode"),
    ("target", "kind"),
];

/// A tagged union's issue when no member's tag matches: Effect names every member by its tag,
/// `Expected { readonly "type": "a", ... } | { readonly "type": "b", ... }`.
fn unmatched_union(schema: &Value, fields: &Map<String, Value>, path: &str) -> Option<String> {
    let property = path
        .rsplit("[\"")
        .next()
        .filter(|_| path.contains("[\""))?
        .split("\"]")
        .next()?;
    let tag = TAGGED_UNIONS
        .iter()
        .find(|(name, _)| *name == property)
        .map(|(_, tag)| *tag)?;
    let tags = schema["properties"][tag]["enum"].as_array()?;
    if fields.get(tag).is_some_and(|value| tags.contains(value)) {
        return None;
    }
    let members = tags
        .iter()
        .map(|value| format!("{{ readonly \"{tag}\": {value}, ... }}"))
        .collect::<Vec<_>>()
        .join(" | ");
    Some(format!("Expected {members}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn read_schema() -> Value {
        super::super::catalog::find("t3_thread_read").unwrap().tool["inputSchema"].clone()
    }

    fn run(schema: &Value, args: Value) -> Result<(), String> {
        check(schema, args.as_object().unwrap())
    }

    #[test]
    fn words_issues_like_the_ts_server() {
        let schema = read_schema();
        assert_eq!(
            run(&schema, json!({})).unwrap_err(),
            "Missing key\n  at [\"threadId\"]"
        );
        assert_eq!(
            run(&schema, json!({"threadId": 5, "limit": "x"})).unwrap_err(),
            "Expected string\n  at [\"threadId\"]\nExpected number | null\n  at [\"limit\"]"
        );
        assert_eq!(
            run(&schema, json!({"threadId": "x", "limit": 0})).unwrap_err(),
            "Expected a value greater than or equal to 1\n  at [\"limit\"]"
        );
        assert_eq!(
            run(&schema, json!({"threadId": "x", "limit": 1.5})).unwrap_err(),
            "Expected an integer\n  at [\"limit\"]"
        );
        assert_eq!(
            run(&schema, json!({"threadId": "x", "view": "z"})).unwrap_err(),
            "Expected \"messages\" | \"activity\"\n  at [\"view\"]"
        );
        assert_eq!(
            run(&schema, json!({"threadId": "x", "extra": 1, "more": 2})).unwrap_err(),
            "Unknown arguments \"extra\", \"more\". Accepted arguments: environmentId, threadId, itemId, textOffset, view, afterPosition, beforePosition, limit, runLimit, maxCharsPerItem."
        );
        assert!(run(&schema, json!({"threadId": "x", "limit": null})).is_ok());
    }
}
