//! The string arguments each tool's TS parameter schema decodes as `TrimmedString` (trimmed) or
//! checks with `isNonBlank` ("Expected a non-blank string"), and the numbers checked with
//! `isBetween`, and the `McpServerName` strings. Tool lists can't say any of this in JSON schema, so `string_rules.json` is
//! generated from the TS toolkits' parameter schemas
//! (`string-rules.ts`, kept with the MCP parity evidence). Paths are `["key"]` segments, with
//! `[]` for any array item.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use serde_json::Value;

#[derive(Default)]
pub struct StringRules {
    pub non_blank: HashSet<String>,
    pub trim: Vec<String>,
    /// Numbers checked with `isBetween`, refused as "Expected a value between <min> and <max>".
    pub between: HashSet<String>,
    /// Strings decoded as `McpServerName`, refused with every check they fail.
    pub mcp_server_name: HashSet<String>,
}

static RULES: LazyLock<HashMap<String, StringRules>> = LazyLock::new(|| {
    let table: HashMap<String, Value> = serde_json::from_str(include_str!("string_rules.json"))
        .expect("string_rules.json is valid JSON");
    let paths = |value: &Value| -> Vec<String> {
        value
            .as_array()
            .map(|paths| {
                paths
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    table
        .into_iter()
        .map(|(name, rules)| {
            (
                name,
                StringRules {
                    non_blank: paths(&rules["nonBlank"]).into_iter().collect(),
                    trim: paths(&rules["trim"]),
                    between: paths(&rules["between"]).into_iter().collect(),
                    mcp_server_name: paths(&rules["mcpServerName"]).into_iter().collect(),
                },
            )
        })
        .collect()
});

static NONE: LazyLock<StringRules> = LazyLock::new(StringRules::default);

pub fn for_tool(name: &str) -> &'static StringRules {
    RULES.get(name).unwrap_or(&NONE)
}

/// An issue path (`["threads"][0]["title"]`) as the rules spell it (`["threads"][]["title"]`).
pub fn rule_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut chars = path.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c == '[' && chars.peek().is_some_and(char::is_ascii_digit) {
            while chars.peek().is_some_and(char::is_ascii_digit) {
                chars.next();
            }
        }
    }
    out
}

/// Trims every string the tool's schema decodes trimmed.
pub fn trim(name: &str, fields: &mut serde_json::Map<String, Value>) {
    for path in &for_tool(name).trim {
        let keys: Vec<Option<String>> = segments(path);
        if let Some((Some(first), rest)) = keys.split_first()
            && let Some(value) = fields.get_mut(first)
        {
            trim_at(value, rest);
        }
    }
}

fn segments(path: &str) -> Vec<Option<String>> {
    path.split('[')
        .filter(|segment| !segment.is_empty())
        .map(|segment| {
            let inner = segment.trim_end_matches(']');
            (!inner.is_empty()).then(|| inner.trim_matches('"').to_owned())
        })
        .collect()
}

fn trim_at(value: &mut Value, rest: &[Option<String>]) {
    match rest.split_first() {
        None => {
            if let Value::String(text) = value {
                let trimmed = text.trim();
                if trimmed.len() != text.len() {
                    *text = trimmed.to_owned();
                }
            }
        }
        Some((None, rest)) => {
            if let Value::Array(items) = value {
                for item in items {
                    trim_at(item, rest);
                }
            }
        }
        Some((Some(key), rest)) => {
            if let Some(inner) = value.get_mut(key) {
                trim_at(inner, rest);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trims_nested_paths_and_spells_issue_paths_like_rules() {
        assert_eq!(
            rule_path("[\"threads\"][12][\"title\"]"),
            "[\"threads\"][][\"title\"]"
        );
        let mut fields =
            json!({"threads": [{"title": " a ", "prompt": "b "}], "clientRequestId": " c"})
                .as_object()
                .cloned()
                .unwrap();
        trim("create_threads", &mut fields);
        assert_eq!(
            Value::Object(fields),
            json!({"threads": [{"title": "a", "prompt": "b"}], "clientRequestId": "c"})
        );
        assert!(
            for_tool("t3_thread_read")
                .non_blank
                .contains("[\"threadId\"]")
        );
    }
}
