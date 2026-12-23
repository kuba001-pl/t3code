//! Question forms some agents pair with their own field for a typed answer. T3 asks each pair as
//! one question and puts the answer back into the right field (`droidAcp.ts`, `ompAcp.ts`,
//! `opencodeAcp.ts`); any other form is asked as its schema says.

use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};

/// The reference T3 appends to an answer that has files.
static ATTACHED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"^\n\nAttached (?:image|file) "(?:\\.|[^"\\\r\n])*": ""#).expect("valid pattern")
});

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dialect {
    Droid,
    Omp,
    OpenCode,
}

impl Dialect {
    fn companion(self, id: &str) -> String {
        let suffix = match self {
            Self::Droid => "_other",
            Self::Omp => "__other",
            Self::OpenCode => "_custom",
        };
        format!("{id}{suffix}")
    }

    /// `question_N` for Droid, `qN` for the others.
    fn is_question(self, id: &str) -> bool {
        let number = match self {
            Self::Droid => id.strip_prefix("question_").filter(|n| !n.starts_with('0')),
            Self::Omp | Self::OpenCode => id.strip_prefix('q'),
        };
        number.is_some_and(|n| !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()))
    }
}

#[derive(Clone, Debug)]
pub struct NativeForm {
    dialect: Dialect,
    pub questions: Vec<Value>,
    /// Questions with a field for a typed answer.
    typed: HashSet<String>,
    /// Questions the agent wants answered.
    required: HashSet<String>,
}

/// `TrimmedNonEmptyString`: the schema decodes to the trimmed text.
fn trimmed(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|text| !text.is_empty() && text.trim() == *text)
}

fn optional_text(value: Option<&Value>) -> Option<Option<&str>> {
    match value {
        None => Some(None),
        Some(value) => value
            .as_str()
            .map(|text| Some(text.trim()).filter(|text| !text.is_empty())),
    }
}

/// The choices of `oneOf`, each with a title, or `None` when one is not such a choice.
fn choices(field: &Value) -> Option<Vec<(&str, &str, Option<&str>)>> {
    field["oneOf"]
        .as_array()?
        .iter()
        .map(|choice| {
            Some((
                choice["const"].as_str()?,
                trimmed(&choice["title"])?,
                optional_text(choice.get("description"))?,
            ))
        })
        .collect()
}

fn options(choices: &[(&str, &str, Option<&str>)]) -> Vec<Value> {
    choices
        .iter()
        .map(|(value, title, description)| {
            json!({"label": title, "description": description.unwrap_or(title), "value": value})
        })
        .collect()
}

fn is_droid_choice(value: &str) -> bool {
    value == "other"
        || value
            .strip_prefix("option_")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit()))
}

impl NativeForm {
    /// `extractElicitationForm`: `None` leaves the form to the generic mapping.
    pub fn parse(agent: &str, params: &Value) -> Option<Self> {
        let dialect = match agent {
            "factory-droid" => Dialect::Droid,
            "omp" => Dialect::Omp,
            "opencode" | "opencode-v2" => Dialect::OpenCode,
            _ => return None,
        };
        if params["mode"] != "form" {
            return None;
        }
        let schema = &params["requestedSchema"];
        let properties = schema["properties"].as_object()?;
        let mut form = Self {
            dialect,
            questions: Vec::new(),
            typed: HashSet::new(),
            required: HashSet::new(),
        };
        for (id, field) in properties {
            if !dialect.is_question(id) {
                if dialect == Dialect::OpenCode {
                    let owner = id.strip_suffix("_custom")?;
                    if !dialect.is_question(owner) || !properties.contains_key(owner) {
                        return None;
                    }
                }
                continue;
            }
            let companion = properties.get(&dialect.companion(id));
            if companion.is_some_and(|companion| companion["type"] != "string")
                || (companion.is_none() && dialect != Dialect::OpenCode)
                || field["type"] != "string"
            {
                return None;
            }
            let title = trimmed(&field["title"])?;
            let number = form.questions.len() + 1;
            let question = match dialect {
                Dialect::Droid => {
                    let choices = choices(field)?;
                    let named: Vec<_> = choices
                        .iter()
                        .filter(|(value, ..)| *value != "other")
                        .map(|(value, title, _)| (*value, *title, None))
                        .collect();
                    if named.is_empty()
                        || named.len() == choices.len()
                        || !choices.iter().all(|(value, ..)| is_droid_choice(value))
                    {
                        return None;
                    }
                    json!({"id": id, "header": title, "question": trimmed(&field["description"])?,
                        "options": options(&named)})
                }
                Dialect::Omp => {
                    let choices = choices(field)?;
                    if choices.is_empty()
                        || companion.is_some_and(|c| c["title"] != "Other (type your own)")
                        || choices
                            .iter()
                            .any(|(value, ..)| trimmed(&json!(value)).is_none())
                    {
                        return None;
                    }
                    let header = optional_text(field.get("description"))?;
                    json!({"id": id, "question": title, "options": options(&choices),
                        "header": header.map_or_else(|| format!("Question {number}"), str::to_owned)})
                }
                Dialect::OpenCode => {
                    if companion.is_some_and(|companion| {
                        !matches!(
                            companion["description"].as_str(),
                            Some("Type your own answer" | "Add your own answer")
                        )
                    }) {
                        return None;
                    }
                    let choices = match field.get("oneOf") {
                        Some(_) => choices(field)?,
                        None if ["enum", "anyOf", "items"]
                            .iter()
                            .any(|key| field.get(*key).is_some()) =>
                        {
                            return None;
                        }
                        None => Vec::new(),
                    };
                    let description = optional_text(field.get("description"))?;
                    json!({"id": id, "header": title, "question": description.unwrap_or(title),
                        "options": options(&choices),
                        "allowCustomAnswer": companion.is_some() || choices.is_empty()})
                }
            };
            if companion.is_some() {
                form.typed.insert(id.clone());
            }
            form.questions.push(question);
        }
        let known = match dialect {
            Dialect::OpenCode => form
                .questions
                .iter()
                .any(|question| question["options"] != json!([])),
            Dialect::Omp => properties.len() == form.questions.len() * 2,
            Dialect::Droid => {
                let required: HashSet<&str> = schema["required"]
                    .as_array()?
                    .iter()
                    .map(Value::as_str)
                    .collect::<Option<_>>()?;
                properties.len() == form.questions.len() * 2
                    && required.len() == form.questions.len()
                    && form.questions.iter().all(|question| {
                        question["id"]
                            .as_str()
                            .is_some_and(|id| required.contains(id))
                    })
            }
        };
        if !known || form.questions.is_empty() {
            return None;
        }
        // `withOptionalChoices`: a choice the schema leaves optional can be skipped.
        for question in &mut form.questions {
            if schema["required"]
                .as_array()
                .is_some_and(|required| required.contains(&question["id"]))
            {
                form.required
                    .extend(question["id"].as_str().map(str::to_owned));
            } else if question["options"] != json!([]) {
                question["required"] = json!(false);
            }
        }
        Some(form)
    }

    pub fn respond(&self, answers: &Map<String, Value>) -> Value {
        self.content(answers).map_or_else(
            || json!({"action": "cancel"}),
            |content| json!({"action": "accept", "content": content}),
        )
    }

    fn content(&self, answers: &Map<String, Value>) -> Option<Map<String, Value>> {
        let mut content = Map::new();
        for question in &self.questions {
            let id = question["id"].as_str()?;
            let Some(answer) = answers.get(id) else {
                if self.dialect == Dialect::Droid || self.required.contains(id) {
                    return None;
                }
                continue;
            };
            let answer = answer.as_str()?;
            let label = |value: &str| {
                question["options"]
                    .as_array()?
                    .iter()
                    .find(|option| option["value"] == value)?["label"]
                    .as_str()
            };
            if answer.trim().is_empty()
                && (self.dialect != Dialect::OpenCode || label(answer).is_none())
            {
                return None;
            }
            if label(answer).is_some() {
                content.insert(id.to_owned(), json!(answer));
                continue;
            }
            let picked = answer
                .find("\n\n")
                .map(|at| answer.split_at(at))
                .filter(|(_, files)| self.dialect != Dialect::Omp && ATTACHED.is_match(files))
                .and_then(|(value, files)| Some((value, format!("{}{files}", label(value)?))));
            if !self.typed.contains(id) {
                if question["options"] != json!([]) {
                    return None;
                }
                content.insert(id.to_owned(), json!(answer));
                continue;
            }
            match self.dialect {
                Dialect::Droid => {
                    content.insert(id.to_owned(), json!("other"));
                }
                Dialect::OpenCode => {
                    if let Some((value, _)) = &picked {
                        content.insert(id.to_owned(), json!(value));
                    }
                }
                Dialect::Omp => {}
            }
            let typed = picked.map_or_else(|| answer.to_owned(), |(_, text)| text);
            content.insert(self.dialect.companion(id), json!(typed));
        }
        Some(content)
    }
}
