//! MCP elicitations shown as an approval card (`CodexMcpElicitation.ts`). The card collects
//! consent only, so a form is answered from its own accept option and defaults, or cancelled.

use serde_json::{Map, Value, json};

use super::str_field;

/// `mcpElicitationPersistenceDecision`.
fn persistence(value: &str) -> Option<&'static str> {
    let value = value.to_lowercase();
    if value.contains("session") {
        return Some("acceptForSession");
    }
    ["always", "permanent", "forever", "persistent"]
        .iter()
        .any(|word| value.contains(word))
        .then_some("acceptAlways")
}

fn text_or_null(value: &Value) -> bool {
    value.is_null() || value.is_string()
}

fn strings_or_null(value: &Value) -> bool {
    value.is_null()
        || value
            .as_array()
            .is_some_and(|values| values.iter().all(Value::is_string))
}

fn is_field(field: &Value) -> bool {
    field.is_object()
        && ["type", "title", "description"]
            .iter()
            .all(|key| text_or_null(&field[*key]))
        && strings_or_null(&field["enum"])
        && strings_or_null(&field["enumNames"])
        && (field["oneOf"].is_null()
            || field["oneOf"].as_array().is_some_and(|options| {
                options
                    .iter()
                    .all(|option| option["const"].is_string() && text_or_null(&option["title"]))
            }))
}

/// `mcpElicitationFormFields`: the requested form, when it is one the card can answer.
fn form(payload: &Value) -> Option<&Value> {
    let form = &payload["requestedSchema"];
    let fields = match form.get("properties") {
        None => true,
        Some(Value::Object(fields)) => fields.values().all(is_field),
        Some(_) => false,
    };
    (payload["mode"] != "url" && form.is_object() && fields && strings_or_null(&form["required"]))
        .then_some(form)
}

fn fields(form: Option<&Value>) -> impl Iterator<Item = (&String, &Value)> {
    form.and_then(|form| form["properties"].as_object())
        .into_iter()
        .flatten()
}

/// `mcpElicitationFieldOptions`: a field's values and their labels.
fn options(field: &Value) -> Vec<(&str, Option<&str>)> {
    if let Some(options) = field["oneOf"].as_array() {
        return options
            .iter()
            .filter_map(|option| Some((option["const"].as_str()?, option["title"].as_str())))
            .collect();
    }
    field["enum"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(at, value)| Some((value.as_str()?, field["enumNames"][at].as_str())))
        .collect()
}

fn is_persistence_field(key: &str, field: &Value) -> bool {
    persistence(key).is_some()
        || key.eq_ignore_ascii_case("persist")
        || ["title", "description"]
            .iter()
            .any(|name| field[*name].as_str().and_then(persistence).is_some())
}

/// An option that accepts this once.
fn accepts_once(value: &str) -> bool {
    static ONCE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    ONCE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)^(?:once|accept|approve|allow)(?:[_\s-]*(?:once(?:[_\s-]*only)?|this[_\s-]*time))?$",
        )
        .expect("a valid pattern")
    })
    .is_match(value.trim())
        && persistence(value).is_none()
}

/// `toMcpElicitationResponse`.
pub fn response(payload: &Value, decision: &str) -> Value {
    if matches!(decision, "decline" | "cancel") {
        return json!({"action": decision});
    }
    // T3 cannot open these. "decline" would read as the user's refusal, which Codex's browser
    // plugin saves as a site denial; "cancel" leaves no saved decision.
    if payload["mode"] == "url" {
        return json!({"action": "cancel"});
    }
    let persist = match decision {
        "acceptForSession" => Some("session"),
        "acceptAlways" => Some("always"),
        _ => None,
    };
    let form = form(payload);
    let mut content = Map::new();
    for (key, field) in fields(form) {
        let chosen = options(field).into_iter().find(|(value, _)| {
            if persist.is_some() {
                persistence(value) == Some(decision)
            } else {
                accepts_once(value)
            }
        });
        if let Some((value, _)) = chosen {
            content.insert(key.clone(), json!(value));
        } else if field["type"] == "boolean" && is_persistence_field(key, field) {
            content.insert(key.clone(), json!(decision == "acceptAlways"));
        } else if !field["default"].is_null() {
            content.insert(key.clone(), field["default"].clone());
        }
    }
    let unanswered = form
        .and_then(|form| form["required"].as_array())
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .any(|key| !content.contains_key(key));
    if unanswered {
        return json!({"action": "cancel"});
    }
    let mut answer = json!({"action": "accept"});
    if let Some(persist) = persist {
        answer["_meta"] = json!({"persist": persist});
    }
    if form.is_some() {
        answer["content"] = Value::Object(content);
    }
    answer
}

fn is_metadata(meta: &Value) -> bool {
    let texts = |value: &Value, keys: &[&str]| keys.iter().all(|key| text_or_null(&value[*key]));
    let named =
        |value: &Value, keys: &[&str]| value.is_null() || value.is_object() && texts(value, keys);
    meta.is_object()
        && texts(
            meta,
            &[
                "app",
                "app_name",
                "appName",
                "connector_name",
                "connectorName",
            ],
        )
        && (meta["allowPersistentApproval"].is_null()
            || meta["allowPersistentApproval"].is_boolean())
        && (meta["persist"].is_string() || strings_or_null(&meta["persist"]))
        && named(&meta["target"], &["app", "name"])
        && named(&meta["tool_params"], &["app", "app_name"])
}

/// `describeMcpElicitation`: the app that asks and the card's options.
pub fn describe(payload: &Value) -> (String, Value) {
    let meta = Some(&payload["_meta"])
        .filter(|meta| is_metadata(meta))
        .unwrap_or(&Value::Null);
    let message = str_field(payload, "message").unwrap_or_default();
    let named = message
        .get(..21)
        .filter(|start| start.eq_ignore_ascii_case("Allow ChatGPT to use "))
        .and_then(|_| message[21..].strip_suffix('?'))
        .filter(|app| !app.is_empty() && !app.contains('\n'));
    let app = [
        &meta["app_name"],
        &meta["appName"],
        &meta["app"],
        &meta["target"]["app"],
        &meta["target"]["name"],
        &meta["tool_params"]["app_name"],
        &meta["tool_params"]["app"],
    ]
    .into_iter()
    .find_map(Value::as_str)
    .or(named)
    .or_else(|| meta["connector_name"].as_str())
    .or_else(|| meta["connectorName"].as_str())
    .or_else(|| str_field(payload, "serverName"))
    .unwrap_or_default();

    let mut labels: Map<String, Value> = Map::new();
    let persist = match &meta["persist"] {
        Value::String(one) => vec![one.as_str()],
        Value::Array(all) => all.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    for decision in persist.into_iter().filter_map(persistence) {
        labels.insert(decision.to_owned(), json!(""));
    }
    if meta["allowPersistentApproval"] == true {
        labels.insert("acceptAlways".to_owned(), json!(""));
    }
    for (key, field) in fields(form(payload)) {
        for (value, label) in options(field) {
            if let Some(decision) = persistence(value) {
                labels.insert(decision.to_owned(), json!(label.unwrap_or_default()));
            }
        }
        if field["type"] == "boolean" && is_persistence_field(key, field) {
            labels.insert(
                "acceptAlways".to_owned(),
                json!(field["title"].as_str().unwrap_or_default()),
            );
        }
    }
    let mut options = vec![
        json!({"decision": "cancel", "label": "Cancel"}),
        json!({"decision": "decline", "label": "Decline"}),
    ];
    for (decision, fallback) in [
        ("acceptForSession", "Always allow this session"),
        ("acceptAlways", "Always allow"),
    ] {
        if let Some(label) = labels.get(decision).and_then(Value::as_str)
            && response(payload, decision)["action"] == "accept"
        {
            let label = if label.is_empty() { fallback } else { label };
            options.push(json!({"decision": decision, "label": label}));
        }
    }
    options.push(json!({"decision": "accept", "label": "Approve"}));
    (app.to_owned(), Value::Array(options))
}

/// `claudeMcpElicitationAcceptance`: what accepting answers. Schema defaults never count, since
/// the card does not show them.
pub fn acceptance_without_defaults(payload: &Value) -> Option<Value> {
    let mut payload = payload.clone();
    if payload["mode"] == "url" || payload["requestedSchema"].is_null() {
        return None;
    }
    if let Some(fields) = payload["requestedSchema"]["properties"].as_object_mut() {
        for field in fields.values_mut().filter_map(Value::as_object_mut) {
            field.shift_remove("default");
        }
    }
    let answer = response(&payload, "accept");
    (answer["action"] == "accept" && answer["content"].is_object()).then_some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_form_is_accepted_only_when_the_card_can_answer_it() {
        let payload = json!({"mode": "form", "serverName": "files", "message": "Allow?",
            "requestedSchema": {"required": ["scope"], "properties": {
                "scope": {"type": "string", "oneOf": [
                    {"const": "allow_once", "title": "Once"},
                    {"const": "allow_session", "title": "For this session"}]},
                "note": {"type": "string", "default": "none"}}}});
        assert_eq!(
            response(&payload, "accept"),
            json!({"action": "accept", "content": {"scope": "allow_once", "note": "none"}})
        );
        assert_eq!(
            acceptance_without_defaults(&payload),
            Some(json!({"action": "accept", "content": {"scope": "allow_once"}}))
        );
        let (app, options) = describe(&payload);
        assert_eq!(app, "files");
        assert_eq!(
            options[2],
            json!({"decision": "acceptForSession", "label": "For this session"})
        );
        let name = json!({"mode": "form", "requestedSchema": {"required": ["name"],
            "properties": {"name": {"type": "string", "default": "me"}}}});
        assert_eq!(acceptance_without_defaults(&name), None);
        assert_eq!(response(&name, "accept")["content"]["name"], "me");
    }
}
