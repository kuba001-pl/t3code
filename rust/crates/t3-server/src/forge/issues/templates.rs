//! GitHub issue templates (`gitHubIssueTemplates.ts`): the markdown templates GitHub parses
//! itself, and the YAML issue forms in `.github/ISSUE_TEMPLATE`, flattened to one body each.

use serde_json::{Map, Value, json};

use super::tracker::{TrackerError, TrackerResult, nodes};

fn failed(detail: &str) -> TrackerError {
    TrackerError::new("github", "listTemplates", "failed", detail)
}

/// `toIssueTemplates`.
fn markdown_templates(repository: &Value) -> Vec<Value> {
    repository["issueTemplates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|t| t.is_object() && t["filename"].as_str().is_some_and(|f| !f.trim().is_empty()))
        .map(|t| {
            json!({
                "key": t["filename"],
                "name": t["name"],
                "about": t["about"].as_str().unwrap_or_default(),
                "title": t["title"].as_str().unwrap_or_default(),
                "body": t["body"].as_str().unwrap_or_default(),
                "labels": nodes(&t["labels"]).into_iter().filter_map(|n| n["name"].as_str()).collect::<Vec<_>>(),
                "assignees": nodes(&t["assignees"]).into_iter().filter_map(|n| n["login"].as_str()).collect::<Vec<_>>(),
            })
        })
        .collect()
}

/// Empty YAML keys parse as null; T3 drops them from mappings so optional keys stay optional.
fn without_null_keys(value: Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.into_iter()
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k, without_null_keys(v)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.into_iter().map(without_null_keys).collect()),
        other => other,
    }
}

/// `String(number)` for the finite numbers YAML yields.
fn js_number(number: &serde_json::Number) -> Option<String> {
    if let Some(i) = number.as_i64() {
        return Some(i.to_string());
    }
    if let Some(u) = number.as_u64() {
        return Some(u.to_string());
    }
    let f = number.as_f64()?;
    if !f.is_finite() {
        return None;
    }
    if f.fract() == 0.0 && f.abs() < 1e21 {
        return Some(format!("{f:.0}"));
    }
    Some(f.to_string())
}

/// `YamlScalar`: a string, finite number or boolean, as a string.
fn scalar(value: &Value) -> Result<String, ()> {
    match value {
        Value::String(s) => Ok(s.clone()),
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => js_number(n).ok_or(()),
        _ => Err(()),
    }
}

fn optional<'a>(map: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    map.get(key)
}

fn optional_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    match optional(map, key) {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(()),
    }
}

fn optional_bool(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, ()> {
    match optional(map, key) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(()),
    }
}

fn optional_scalar(map: &Map<String, Value>, key: &str) -> Result<Option<String>, ()> {
    optional(map, key).map(scalar).transpose()
}

/// `Names` through `names()`: a comma-separated string or a list, trimmed, blanks dropped.
fn names(map: &Map<String, Value>, key: &str) -> Result<Vec<String>, ()> {
    let raw: Vec<String> = match optional(map, key) {
        None => Vec::new(),
        Some(Value::Array(items)) => items.iter().map(scalar).collect::<Result<_, _>>()?,
        Some(value) => scalar(value)?.split(',').map(str::to_owned).collect(),
    };
    Ok(raw
        .into_iter()
        .map(|n| n.trim().to_owned())
        .filter(|n| !n.is_empty())
        .collect())
}

fn is_int(value: &Value) -> bool {
    value.as_i64().is_some()
        || value
            .as_f64()
            .is_some_and(|f| f.fract() == 0.0 && f.is_finite())
}

/// `FormField` decoded and rendered by `fieldMarkdown`.
fn field_markdown(field: &Value) -> Result<String, ()> {
    let field = field.as_object().ok_or(())?;
    let kind = match field.get("type") {
        Some(Value::String(kind)) => kind.clone(),
        _ => return Err(()),
    };
    let id = optional_string(field, "id")?;
    let empty = Map::new();
    let attributes = match field.get("attributes") {
        None => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => return Err(()),
    };
    let validations = match field.get("validations") {
        None => &empty,
        Some(Value::Object(map)) => map,
        Some(_) => return Err(()),
    };
    let attrs = attributes.unwrap_or(&empty);
    let label = optional_string(attrs, "label")?;
    let description = optional_string(attrs, "description")?;
    let value = optional_scalar(attrs, "value")?;
    let placeholder = optional_scalar(attrs, "placeholder")?;
    let render = optional_string(attrs, "render")?;
    let multiple = optional_bool(attrs, "multiple")?;
    let defaults: Vec<i64> = match attrs.get("default") {
        None => Vec::new(),
        Some(Value::Array(items)) => {
            if !items.iter().all(is_int) {
                return Err(());
            }
            items
                .iter()
                .filter_map(|i| i.as_f64())
                .map(|f| f as i64)
                .collect()
        }
        Some(v) if is_int(v) => vec![v.as_f64().unwrap_or_default() as i64],
        Some(_) => return Err(()),
    };
    let options: Vec<(String, bool)> = match attrs.get("options") {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(|option| -> Result<(String, bool), ()> {
                match option {
                    Value::Object(map) => {
                        let label = map.get("label").ok_or(()).and_then(scalar)?;
                        Ok((label, optional_bool(map, "required")?.unwrap_or(false)))
                    }
                    other => Ok((scalar(other)?, false)),
                }
            })
            .collect::<Result<_, _>>()?,
        Some(_) => return Err(()),
    };
    let required = optional_bool(validations, "required")?;
    let accept = optional_string(validations, "accept")?;

    if kind == "markdown" {
        return Ok(value.unwrap_or_default());
    }
    let mut sections = vec![format!(
        "### {}",
        label.or(id).unwrap_or_else(|| kind.clone())
    )];
    if let Some(description) = description.filter(|d| !d.is_empty()) {
        sections.push(description);
    }
    if required == Some(true) {
        sections.push("Required.".into());
    }
    if let Some(placeholder) = placeholder.filter(|p| !p.is_empty()) {
        sections.push(format!(
            "Example:\n> {}",
            placeholder.trim().replace('\n', "\n> ")
        ));
    }
    if let Some(render) = render.filter(|r| !r.is_empty()) {
        sections.push(format!("Format: {render}"));
    }
    if let Some(accept) = accept.filter(|a| !a.is_empty()) {
        sections.push(format!("Accepted files: {accept}"));
    }
    if kind == "checkboxes" {
        sections.push(
            options
                .iter()
                .map(|(label, required)| {
                    format!(
                        "- [ ] {label}{}",
                        if *required { " (required)" } else { "" }
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    } else if kind == "dropdown" {
        sections.push(
            if multiple == Some(true) {
                "Choose one or more:"
            } else {
                "Choose one:"
            }
            .into(),
        );
        sections.push(
            options
                .iter()
                .enumerate()
                .map(|(index, (label, _))| {
                    let default = defaults.contains(&(index as i64));
                    format!("- {label}{}", if default { " (default)" } else { "" })
                })
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    if let Some(value) = value.filter(|v| !v.is_empty()) {
        sections.push(value);
    }
    Ok(sections
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n"))
}

/// `decodeForm` and the template it makes.
fn form_template(key: &str, document: &Value) -> Result<Value, ()> {
    let form = document.as_object().ok_or(())?;
    let name = match form.get("name") {
        Some(Value::String(name)) if !name.trim().is_empty() => name.trim().to_owned(),
        _ => return Err(()),
    };
    let about = match form.get("description") {
        Some(Value::String(about)) => about.clone(),
        _ => return Err(()),
    };
    let title = optional_string(form, "title")?;
    let labels = names(form, "labels")?;
    let assignees = names(form, "assignees")?;
    let Some(Value::Array(body)) = form.get("body") else {
        return Err(());
    };
    let body = body
        .iter()
        .map(field_markdown)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(json!({
        "key": key,
        "name": name,
        "about": about,
        "title": title.unwrap_or_default(),
        "labels": labels,
        "assignees": assignees,
        "body": body,
    }))
}

fn parse_yaml(text: &str) -> Result<Value, String> {
    serde_saphyr::from_str::<Value>(text)
        .map(without_null_keys)
        .map_err(|error| error.to_string())
}

fn ends_with_yaml(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.ends_with(".yml") || lower.ends_with(".yaml")
}

/// `readIssueTemplates`.
pub fn read_issue_templates(repository: &Value) -> TrackerResult {
    let mut templates: Vec<(String, Value)> = Vec::new();
    let put = |templates: &mut Vec<(String, Value)>, key: String, template: Value| match templates
        .iter_mut()
        .find(|(k, _)| *k == key)
    {
        Some(entry) => entry.1 = template,
        None => templates.push((key, template)),
    };
    for template in markdown_templates(repository) {
        let key = template["key"].as_str().unwrap_or_default();
        let tail = key.rsplit('/').next().unwrap_or(key).to_owned();
        put(&mut templates, tail, template);
    }
    let mut blank_issues_enabled = true;
    let directory = &repository["templateDirectory"];
    let entries = if directory["__typename"] == "Tree" {
        directory["entries"].as_array().cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    for entry in entries {
        let name = entry["name"].as_str().unwrap_or_default().to_owned();
        if !ends_with_yaml(&name) {
            continue;
        }
        let blob = &entry["object"];
        let Some(text) = blob["text"]
            .as_str()
            .filter(|_| blob["__typename"] == "Blob" && blob["isTruncated"] != true)
        else {
            return Err(failed(
                "GitHub returned incomplete issue template contents.",
            ));
        };
        let lower = name.to_lowercase();
        let is_config = lower == "config.yml" || lower == "config.yaml";
        let parsed = parse_yaml(text);
        if is_config {
            let document = match parsed {
                Ok(Value::Null) => json!({}),
                Ok(document) => document,
                Err(message) => {
                    return Err(failed(
                        "The repository has an unreadable issue template or configuration.",
                    )
                    .with_cause(json!({"name": "YAMLParseError", "message": message})));
                }
            };
            let enabled = document
                .as_object()
                .map(|config| optional_bool(config, "blank_issues_enabled"));
            match enabled {
                Some(Ok(enabled)) => blank_issues_enabled = enabled.unwrap_or(true),
                _ => {
                    return Err(failed(
                        "The repository has an unreadable issue template or configuration.",
                    )
                    .with_cause(json!({"name": "SchemaError", "message": "Expected an object"})));
                }
            }
            continue;
        }
        let Ok(document) = parsed else {
            continue;
        };
        if let Ok(template) = form_template(&name, &document) {
            put(&mut templates, name, template);
        }
    }
    Ok(json!({
        "templates": templates.into_iter().map(|(_, t)| t).collect::<Vec<_>>(),
        "blankIssuesEnabled": blank_issues_enabled,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flattens_a_form_like_node() {
        let repository = json!({
            "issueTemplates": [],
            "templateDirectory": {"__typename": "Tree", "entries": [
                {"name": "bug.yml", "object": {"__typename": "Blob", "isTruncated": false, "text":
                    "name: Bug\ndescription: File a bug\nlabels: bug, triage\nbody:\n  - type: markdown\n    attributes:\n      value: Thanks!\n  - type: dropdown\n    id: v\n    attributes:\n      label: Version\n      options: [1.0, 2]\n      default: 1\n    validations:\n      required: true\n"}},
                {"name": "config.yml", "object": {"__typename": "Blob", "isTruncated": false, "text": "blank_issues_enabled: false\n"}},
            ]},
        });
        let out = read_issue_templates(&repository).expect("templates");
        assert_eq!(out["blankIssuesEnabled"], false);
        assert_eq!(out["templates"][0]["labels"], json!(["bug", "triage"]));
        assert_eq!(
            out["templates"][0]["body"],
            "Thanks!\n\n### Version\n\nRequired.\n\nChoose one:\n\n- 1\n- 2 (default)"
        );
    }
}
