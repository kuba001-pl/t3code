//! Forms ACP agents ask the user to fill in, as questions, and the typed answers they take back
//! (`elicitationForm.ts`).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use super::acp_forms::NativeForm;

#[derive(Clone, Debug)]
enum Field {
    Text {
        allows_empty: bool,
    },
    Number {
        integer: bool,
    },
    Boolean,
    Choice {
        values: Vec<String>,
    },
    MultiChoice {
        values: Vec<String>,
        min: usize,
        max: usize,
    },
}

/// `ElicitationForm`.
#[derive(Clone, Debug)]
pub struct Form {
    pub questions: Vec<Value>,
    fields: Vec<(String, Field)>,
    required: HashSet<String>,
    /// Free-text fields that answer "other" for a single choice, by that choice.
    companions: HashMap<String, String>,
    allow_other: bool,
    /// An agent's own form, asked and answered its way.
    native: Option<Box<NativeForm>>,
}

struct Choice {
    label: String,
    description: String,
    value: String,
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn quoted(value: &str) -> String {
    json!(value).to_string()
}

fn distinct(choices: &[Choice]) -> bool {
    let labels: HashSet<&str> = choices.iter().map(|choice| choice.label.as_str()).collect();
    labels.len() == choices.len()
}

fn quote(choice: &mut Choice) {
    let label = quoted(&choice.value);
    if choice.description == choice.label {
        choice.description.clone_from(&label);
    }
    choice.label = label;
}

/// `distinctLabels`: colliding labels show their quoted values, every label if those collide too.
fn distinct_labels(mut choices: Vec<Choice>) -> Vec<Choice> {
    if distinct(&choices) {
        return choices;
    }
    let mut counts: HashMap<String, usize> = HashMap::new();
    for choice in &choices {
        *counts.entry(choice.label.clone()).or_default() += 1;
    }
    let collides: Vec<bool> = choices
        .iter()
        .map(|choice| counts[&choice.label] > 1)
        .collect();
    for (choice, _) in choices
        .iter_mut()
        .zip(&collides)
        .filter(|(_, collides)| **collides)
    {
        quote(choice);
    }
    if !distinct(&choices) {
        for (choice, _) in choices
            .iter_mut()
            .zip(&collides)
            .filter(|(_, collides)| !**collides)
        {
            quote(choice);
        }
    }
    choices
}

/// `titledOption`: `oneOf` on strings and `anyOf` on array items give their `const` a title.
fn titled_choices(entries: &Value) -> Option<Vec<Choice>> {
    let choices = entries
        .as_array()
        .filter(|entries| !entries.is_empty())?
        .iter()
        .map(|entry| {
            let value = entry["const"].as_str()?;
            let label = text(&entry["title"])
                .or_else(|| text(&entry["const"]))
                .unwrap_or_else(|| quoted(value));
            Some(Choice {
                description: text(&entry["description"]).unwrap_or_else(|| label.clone()),
                label,
                value: value.to_owned(),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(distinct_labels(choices))
}

/// `enumOptions`.
fn enum_choices(entries: &Value) -> Option<Vec<Choice>> {
    let values = entries
        .as_array()
        .filter(|entries| !entries.is_empty())?
        .iter()
        .map(Value::as_str)
        .collect::<Option<Vec<_>>>()?;
    let mut choices: Vec<Choice> = values
        .iter()
        .map(|value| {
            let plain = value.trim();
            let unique = values.iter().filter(|other| other.trim() == plain).count() == 1;
            let label = if !plain.is_empty() && unique {
                plain.to_owned()
            } else {
                quoted(value)
            };
            Choice {
                description: label.clone(),
                label,
                value: (*value).to_owned(),
            }
        })
        .collect();
    if !distinct(&choices) {
        for choice in &mut choices {
            choice.label = quoted(&choice.value);
            choice.description.clone_from(&choice.label);
        }
    }
    Some(choices)
}

fn values_of(choices: &[Choice]) -> Vec<String> {
    let mut values: Vec<String> = Vec::new();
    for choice in choices {
        if !values.contains(&choice.value) {
            values.push(choice.value.clone());
        }
    }
    values
}

fn count(value: &Value) -> Option<usize> {
    value.as_u64().and_then(|value| usize::try_from(value).ok())
}

/// `parseField`: `None` for a field that cannot be asked.
fn parse_field(property: &Value) -> Option<(Field, Vec<Choice>)> {
    match property["type"].as_str()? {
        "string" => {
            if property["enum"].is_null() && property["oneOf"].is_null() {
                let allows_empty = property["minLength"].as_f64().is_none_or(|min| min <= 0.0);
                return Some((Field::Text { allows_empty }, Vec::new()));
            }
            let choices = if property["oneOf"].is_array() {
                titled_choices(&property["oneOf"])
            } else {
                enum_choices(&property["enum"])
            }?;
            let values = values_of(&choices);
            Some((Field::Choice { values }, choices))
        }
        "array" => {
            let items = property["items"].as_object()?;
            let choices = match items.get("type") {
                Some(kind) if kind == "string" => enum_choices(&property["items"]["enum"]),
                Some(_) => None,
                None => titled_choices(&property["items"]["anyOf"]),
            }?;
            let values = values_of(&choices);
            let min = count(&property["minItems"]).unwrap_or(0);
            let max = count(&property["maxItems"]).unwrap_or(usize::MAX);
            // A question that only takes no answer carries no choice worth asking.
            if max == 0 || min > max || min > values.len() {
                return None;
            }
            Some((Field::MultiChoice { values, min, max }, choices))
        }
        "boolean" => {
            let choice = |value: &str, description: &str| Choice {
                label: value.into(),
                description: description.into(),
                value: value.into(),
            };
            Some((
                Field::Boolean,
                vec![choice("true", "Yes"), choice("false", "No")],
            ))
        }
        "number" => Some((Field::Number { integer: false }, Vec::new())),
        "integer" => Some((Field::Number { integer: true }, Vec::new())),
        _ => None,
    }
}

impl Field {
    /// `typedAnswer`.
    fn typed(&self, answer: &Value) -> Option<Value> {
        match self {
            Self::Text { allows_empty } => answer
                .as_str()
                .filter(|answer| *allows_empty || !answer.is_empty())
                .map(|answer| json!(answer)),
            Self::Boolean => match answer {
                Value::Bool(_) => Some(answer.clone()),
                _ if answer == "true" => Some(json!(true)),
                _ if answer == "false" => Some(json!(false)),
                _ => None,
            },
            Self::Number { integer } => {
                let number = answer
                    .as_f64()
                    .or_else(|| answer.as_str()?.trim().parse().ok())
                    .filter(|number| number.is_finite())?;
                if number.fract() == 0.0 && number.abs() < 9_007_199_254_740_992.0 {
                    #[allow(clippy::cast_possible_truncation)]
                    return Some(json!(number as i64));
                }
                (!integer || number.fract() == 0.0).then(|| json!(number))
            }
            Self::Choice { values } => answer
                .as_str()
                .filter(|answer| values.iter().any(|value| value == answer))
                .map(|answer| json!(answer)),
            Self::MultiChoice { values, min, max } => {
                let answer = answer.as_array()?;
                let mut selected: Vec<&str> = Vec::new();
                for entry in answer.iter().filter_map(Value::as_str) {
                    if values.iter().any(|value| value == entry) && !selected.contains(&entry) {
                        selected.push(entry);
                    }
                }
                // Nothing picked is an answer; only unknown options is not one.
                if selected.is_empty() && !answer.is_empty() {
                    return None;
                }
                (selected.len() >= *min && selected.len() <= *max).then(|| json!(selected))
            }
        }
    }
}

impl Form {
    /// `parseElicitationForm`: `None` for a form T3 declines because it cannot ask it.
    pub fn parse(params: &Value) -> Option<Self> {
        let schema = params.get("requestedSchema")?;
        if params["mode"] != "form" {
            return None;
        }
        let message = params["message"].as_str().unwrap_or_default();
        let allow_other = params["_meta"]["cognition.ai/allowOther"] == true;
        let required: HashSet<String> = schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| id.as_str().map(str::to_owned))
            .collect();
        let mut fields: Vec<(String, Field)> = Vec::new();
        let mut parsed = Vec::new();
        for (id, property) in schema["properties"].as_object().into_iter().flatten() {
            let (field, choices) = parse_field(property)?;
            // Question ids must survive the contract's trim to round-trip answers.
            if id.is_empty() || id.trim() != id {
                return None;
            }
            fields.push((id.clone(), field));
            parsed.push((property, choices));
        }
        let mut companions = HashMap::new();
        for (id, field) in &fields {
            if !matches!(field, Field::Choice { .. }) || required.contains(id) {
                continue;
            }
            let companion = [format!("{id}__other"), format!("{id}_other")]
                .into_iter()
                .find(|candidate| {
                    !required.contains(candidate)
                        && fields.iter().any(|(id, field)| {
                            id == candidate && matches!(field, Field::Text { .. })
                        })
                });
            if let Some(companion) = companion {
                companions.insert(id.clone(), companion);
            }
        }
        let mut questions = Vec::new();
        for ((id, field), (property, choices)) in fields.iter().zip(parsed) {
            if companions.values().any(|companion| companion == id) {
                continue;
            }
            let options: Vec<Value> = choices
                .into_iter()
                .map(|choice| {
                    json!({"label": choice.label, "description": choice.description,
                        "value": choice.value})
                })
                .collect();
            let mut question = json!({
                "id": id,
                "header": text(&property["title"])
                    .unwrap_or_else(|| format!("Question {}", questions.len() + 1)),
                "question": text(&property["description"]).unwrap_or_else(|| message.to_owned()),
                "options": options,
            });
            let takes_text = matches!(field, Field::Text { .. } | Field::Number { .. })
                || companions.contains_key(id)
                || (allow_other && matches!(field, Field::Choice { .. }));
            if !takes_text {
                question["allowCustomAnswer"] = json!(false);
            }
            if let Field::MultiChoice { min, .. } = field {
                question["multiSelect"] = json!(true);
                if *min > 1 {
                    question["minSelections"] = json!(min);
                }
                if *min > 0 && required.contains(id) {
                    question["required"] = json!(true);
                }
            } else if !required.contains(id) {
                question["required"] = json!(false);
            }
            questions.push(question);
        }
        Some(Self {
            questions,
            fields,
            required,
            companions,
            allow_other,
            native: None,
        })
    }

    /// The form as `agent` means it (`extractElicitationForm`), or as its schema says.
    pub fn of(agent: &str, params: &Value) -> Option<Self> {
        let Some(native) = NativeForm::parse(agent, params) else {
            return Self::parse(params);
        };
        Some(Self {
            questions: native.questions.clone(),
            fields: Vec::new(),
            required: HashSet::new(),
            companions: HashMap::new(),
            allow_other: false,
            native: Some(Box::new(native)),
        })
    }

    /// The elicitation response the answers make; one that leaves a required field open cancels.
    pub fn respond(&self, answers: &Map<String, Value>) -> Value {
        if let Some(native) = &self.native {
            return native.respond(answers);
        }
        let mut content = Map::new();
        for (id, field) in &self.fields {
            if self.companions.values().any(|companion| companion == id) {
                continue;
            }
            let answer = answers.get(id);
            if let Some(typed) = answer.and_then(|answer| field.typed(answer)) {
                content.insert(id.clone(), typed);
            } else if let Some(companion) = self.companions.get(id) {
                let typed = self
                    .fields
                    .iter()
                    .find(|(id, _)| id == companion)
                    .and_then(|(_, field)| field.typed(answer?));
                if let Some(typed) = typed {
                    content.insert(companion.clone(), typed);
                }
            } else if self.allow_other
                && matches!(field, Field::Choice { .. })
                && let Some(other) = answer
                    .and_then(Value::as_str)
                    .filter(|answer| !answer.trim().is_empty())
            {
                content.insert(id.clone(), json!(other));
            } else if self.required.contains(id) {
                return json!({"action": "cancel"});
            }
        }
        json!({"action": "accept", "content": content})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_take_the_types_the_schema_declares() {
        let form = Form::parse(&json!({"mode": "form", "message": "m", "requestedSchema": {
        "required": ["areas", "count"],
        "properties": {
            "areas": {"type": "array", "minItems": 1, "items": {"anyOf": [
                {"const": "a", "title": "Same"}, {"const": "b", "title": "Same"}]}},
            "count": {"type": "integer"},
            "pick": {"type": "string", "enum": ["x", "y"]},
            "pick_other": {"type": "string"},
        }}}))
        .unwrap();
        assert_eq!(form.questions.len(), 3);
        assert_eq!(form.questions[0]["options"][1]["label"], "\"b\"");
        let answers = |value: Value| form.respond(value.as_object().unwrap());
        assert_eq!(
            answers(json!({"areas": ["b", "zz"], "count": "3", "pick": "other text"})),
            json!({"action": "accept",
                "content": {"areas": ["b"], "count": 3, "pick_other": "other text"}})
        );
        assert_eq!(
            answers(json!({"areas": ["b"]})),
            json!({"action": "cancel"})
        );
    }
}
