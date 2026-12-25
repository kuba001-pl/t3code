//! The edits of the price table and what they change on each machine (`usagePriceForm.ts`,
//! `usagePriceTable.ts`).

use crate::i18n::t;
use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};
use t3_client::t3_protocol::shell::ServerKey;

/// `USAGE_PRICE_FIELDS`: name, label, and whether a blank one falls back to the input rate.
pub const FIELDS: [(&str, &str, bool); 4] = [
    ("inputCostPerMillionTokens", "Input", false),
    ("outputCostPerMillionTokens", "Output", false),
    ("cacheReadCostPerMillionTokens", "Cache read", true),
    ("cacheWriteCostPerMillionTokens", "Cache write", true),
];

/// `UsagePriceTarget`. No prices or aliases: that machine has none to change.
#[derive(Clone)]
pub struct Target {
    pub key: ServerKey,
    pub label: String,
    pub prices: Option<Value>,
    pub aliases: Option<Value>,
    pub unavailable: Option<&'static str>,
}

impl Target {
    fn price(&self, model: &str) -> Option<&Value> {
        self.prices.as_ref()?.get(model)
    }

    fn alias(&self, model: &str) -> Option<&str> {
        self.aliases.as_ref()?.get(model)?.as_str()
    }

    pub fn models(&self) -> impl Iterator<Item = &String> {
        [&self.prices, &self.aliases]
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .flat_map(Map::keys)
    }
}

/// `UsagePriceDraft`: a row's edits.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Draft {
    pub id: String,
    pub model: String,
    pub is_new: bool,
    pub values: [Option<String>; 4],
    /// None keeps each machine's mapping, blank removes it.
    pub alias: Option<String>,
    pub removed: bool,
}

fn blank(text: &str) -> bool {
    text.trim().is_empty()
}

impl Draft {
    fn no_prices(&self) -> bool {
        self.values.iter().flatten().all(|value| blank(value))
    }

    /// A new row with a model ID at most, as "Set price" opens it.
    pub fn only_model(&self) -> bool {
        self.is_new && self.alias.as_deref().is_none_or(blank) && self.no_prices()
    }

    /// `isEmptyUsagePriceDraft`.
    pub fn is_empty(&self) -> bool {
        self.only_model() && blank(&self.model)
    }

    pub fn is_untouched(&self) -> bool {
        self.alias.is_none() && self.values.iter().all(Option::is_none)
    }
}

/// A number as JavaScript writes it.
fn number(value: &Value) -> String {
    let Some(number) = value.as_f64() else {
        return String::new();
    };
    if number != 0. && number.abs() < 1e-6 {
        format!("{number:e}")
    } else if number >= 1e21 {
        format!("{number:e}").replace('e', "e+")
    } else {
        number.to_string()
    }
}

/// `isUsagePriceEdit`: numbers on their way to being typed, and any deletion.
pub fn is_price_edit(previous: &str, next: &str) -> bool {
    static TYPED: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^\s*(?:[0-9]*[.,]?[0-9]*|(?:[0-9]+[.,]?[0-9]*|[.,][0-9]+)e[+-]?[0-9]*)\s*$",
        )
        .ok()
    });
    if TYPED.as_ref().is_some_and(|typed| typed.is_match(next)) {
        return true;
    }
    if next.len() >= previous.len() {
        return false;
    }
    let same = (next.bytes().zip(previous.bytes()))
        .take_while(|(a, b)| a == b)
        .count();
    previous.as_bytes().ends_with(&next.as_bytes()[same..])
}

/// A price as it was typed.
fn parse(raw: &str) -> Option<f64> {
    static NUMBER: LazyLock<Option<Regex>> = LazyLock::new(|| {
        Regex::new(r"(?i)^(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:e[+-]?[0-9]+)?$").ok()
    });
    if !NUMBER.as_ref()?.is_match(raw) {
        return None;
    }
    let value: f64 = raw.parse().ok()?;
    // Too small to hold, which is not what was asked for.
    let vanished = value == 0.
        && (raw.split(['e', 'E']).next().unwrap_or_default())
            .contains(|digit: char| ('1'..='9').contains(&digit));
    (value.is_finite() && !vanished).then_some(value)
}

/// What a cell shows: its value, or a placeholder where it has none.
pub struct Cell {
    pub value: String,
    pub placeholder: &'static str,
}

impl Cell {
    fn none(placeholder: &'static str) -> Self {
        Self {
            value: String::new(),
            placeholder,
        }
    }

    /// Whether an edit has brought the saved value back.
    pub fn is_saved(&self, value: &str) -> bool {
        self.placeholder != crate::i18n::meaning(0xbb45_f1f3_e73b_1a88, "Mixed")
            && self.placeholder != t("Unavailable")
            && self.value == value
    }
}

fn differ<T: PartialEq>(values: &[T]) -> bool {
    values.iter().any(|value| *value != values[0])
}

/// `usageAliasCell`.
pub fn alias_cell(targets: &[Target], model: &str) -> Cell {
    if targets.iter().any(|target| target.aliases.is_none()) {
        return Cell::none(t("Unavailable"));
    }
    let values: Vec<&str> = (targets.iter())
        .map(|target| target.alias(model).unwrap_or_default())
        .collect();
    if differ(&values) {
        return Cell::none(crate::i18n::meaning(0xbb45_f1f3_e73b_1a88, "Mixed"));
    }
    Cell {
        value: values.first().copied().unwrap_or_default().to_owned(),
        placeholder: crate::i18n::meaning(0xba30_0074_2703_0d21, "None"),
    }
}

/// `usagePriceCell`.
pub fn price_cell(targets: &[Target], model: &str, field: usize) -> Cell {
    let (name, _, optional) = FIELDS[field];
    if targets.iter().any(|target| target.prices.is_none()) {
        return Cell::none(t("Unavailable"));
    }
    let values: Vec<Option<String>> = (targets.iter())
        .map(|target| Some(number(&target.price(model)?[name])))
        .collect();
    if differ(&values) {
        return Cell::none(crate::i18n::meaning(0xbb45_f1f3_e73b_1a88, "Mixed"));
    }
    match values.into_iter().next().flatten() {
        None => Cell::none(crate::i18n::meaning(0x7649_181b_d217_3f19, "Automatic")),
        Some(value) => Cell {
            value,
            placeholder: if optional { t("Input rate") } else { "0.00" },
        },
    }
}

/// `usagePriceTableChanges`: a patch of prices and one of mappings, null removing an entry.
#[derive(Default, Clone)]
pub struct Changes {
    pub prices: Map<String, Value>,
    pub aliases: Map<String, Value>,
    /// By the row's id, in the rows' order.
    pub errors: Vec<(String, String)>,
}

/// What a row without a mapping prices its model at, if it says anything new.
fn priced(target: &Target, draft: &Draft, model: &str) -> Result<Option<Value>, String> {
    let known = target.price(model);
    let mut price = Map::new();
    let mut changed = false;
    let texts: Vec<(String, String)> = (FIELDS.iter().enumerate())
        .map(|(at, (name, ..))| {
            let saved = known.map_or_else(String::new, |known| number(&known[*name]));
            let text = draft.values[at].clone().unwrap_or_else(|| saved.clone());
            (saved, text)
        })
        .collect();
    let numbers: Option<Vec<Option<f64>>> = (texts.iter().zip(FIELDS))
        .map(|((_, text), (_, _, optional))| match text.trim() {
            "" => optional.then_some(None),
            text => parse(&text.replacen(',', ".", 1)).map(Some),
        })
        .collect();
    let Some(numbers) = numbers.filter(|_| !model.is_empty()) else {
        let missing = (texts.iter().zip(FIELDS))
            .find(|((_, text), (_, _, optional))| !optional && blank(text));
        return Err(match missing {
            _ if model.is_empty() => t("Enter a model ID.").into(),
            Some((_, (_, label, _))) => tr!(
                "{field} is required on {target}.",
                field = label,
                target = target.label
            ),
            None => t("Use non-negative numbers for prices.").into(),
        });
    };
    for ((value, (saved, _)), (name, ..)) in numbers.into_iter().zip(&texts).zip(FIELDS) {
        let value = value.map_or(Value::Null, Value::from);
        changed |= number(&value) != *saved;
        if !value.is_null() {
            price.insert(name.into(), value);
        }
    }
    Ok(changed.then_some(Value::Object(price)))
}

pub fn changes(target: &Target, drafts: &[Draft]) -> Changes {
    let mut out = Changes::default();
    for draft in drafts.iter().filter(|draft| !draft.is_empty()) {
        let model = draft.model.trim();
        let (priced_now, mapped) = (target.price(model).is_some(), target.alias(model));
        if draft.removed {
            if priced_now {
                out.prices.insert(model.into(), Value::Null);
            }
            if mapped.is_some() {
                out.aliases.insert(model.into(), Value::Null);
            }
            continue;
        }
        let mut fail = |error: String| out.errors.push((draft.id.clone(), error));
        let alias = draft.alias.as_deref().or(mapped).unwrap_or_default().trim();
        if !alias.is_empty() {
            if draft.alias.is_none() && draft.values.iter().any(Option::is_some) {
                fail(tr!(
                    "{target} maps this model. Remove it from \"Apply to\" or clear its mapping first.",
                    target = target.label
                ));
            } else if model.is_empty() {
                fail(t("Enter a model ID.").into());
            } else if alias == model {
                fail(t("Map to a different model.").into());
            } else {
                if mapped != Some(alias) {
                    out.aliases.insert(model.into(), alias.into());
                }
                if priced_now {
                    out.prices.insert(model.into(), Value::Null);
                }
            }
            continue;
        }
        if mapped.is_some() {
            out.aliases.insert(model.into(), Value::Null);
        }
        if (mapped.is_some() || !draft.is_new) && !priced_now && draft.no_prices() {
            continue;
        }
        match priced(target, draft, model) {
            Ok(Some(price)) => {
                out.prices.insert(model.into(), price);
            }
            Ok(None) => {}
            Err(error) => out.errors.push((draft.id.clone(), error)),
        }
    }
    cycles(target, drafts, &mut out);
    out
}

/// Checked on the whole batch, so a mapping can be cleared and reversed in one save.
fn cycles(target: &Target, drafts: &[Draft], out: &mut Changes) {
    let mut aliases: HashMap<&str, &str> = (target.aliases.as_ref())
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(model, alias)| Some((model.as_str(), alias.as_str()?)))
        .collect();
    for (model, alias) in &out.aliases {
        match alias.as_str() {
            Some(alias) => aliases.insert(model, alias),
            None => aliases.remove(model.as_str()),
        };
    }
    let mut errors = Vec::new();
    for draft in drafts {
        if draft.removed || out.errors.iter().any(|(id, _)| *id == draft.id) {
            continue;
        }
        let mut model = draft.model.trim();
        let mut seen = HashSet::new();
        while let Some(next) = aliases.get(model) {
            if !seen.insert(model) {
                let error = tr!(
                    "Model mappings cannot form a cycle on {target}.",
                    target = target.label
                );
                errors.push((draft.id.clone(), error));
                break;
            }
            model = next;
        }
    }
    out.errors.extend(errors);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn target() -> Target {
        Target {
            key: 1,
            label: "One".into(),
            prices: Some(json!({ "a": {
                "inputCostPerMillionTokens": 1, "outputCostPerMillionTokens": 2.5,
            } })),
            aliases: Some(json!({ "b": "a" })),
            unavailable: None,
        }
    }

    fn row(id: &str, model: &str, values: [Option<&str>; 4], alias: Option<&str>) -> Draft {
        Draft {
            id: id.into(),
            model: model.into(),
            is_new: id.starts_with("new"),
            values: values.map(|value| value.map(str::to_owned)),
            alias: alias.map(str::to_owned),
            removed: false,
        }
    }

    #[test]
    fn a_save_holds_only_what_changed() {
        let none = [None; 4];
        let rows = [
            row("model:a", "a", [None, Some("3,5"), Some("0"), None], None),
            row("model:b", "b", none, Some("")),
            row("new:0", "c", none, Some("a")),
            row("new:1", "d", [Some("1"), None, None, None], None),
            row("new:2", " ", none, None),
        ];
        let out = changes(&target(), &rows);
        let price = json!({ "inputCostPerMillionTokens": 1.0, "outputCostPerMillionTokens": 3.5,
            "cacheReadCostPerMillionTokens": 0.0 });
        assert_eq!(Value::Object(out.prices), json!({ "a": price }));
        assert_eq!(Value::Object(out.aliases), json!({ "b": null, "c": "a" }));
        let missing = "Output is required on One.".to_owned();
        assert_eq!(out.errors, [("new:1".to_owned(), missing)]);
        // The same number typed another way is no change.
        let same = [row("model:a", "a", [Some("1.0"), None, None, None], None)];
        assert!(changes(&target(), &same).prices.is_empty());
        let circle = [row("new:0", "a", none, Some("b"))];
        assert_eq!(
            changes(&target(), &circle).errors[0].1,
            "Model mappings cannot form a cycle on One."
        );
    }

    #[test]
    fn a_price_can_be_typed_and_corrected() {
        for (previous, next, takes) in [
            ("1", "1e", true),
            ("1e", "1e-7", true),
            ("1", "1x", false),
            ("1,5", "1,5.", false),
            ("abc", "ac", true),
        ] {
            assert_eq!(is_price_edit(previous, next), takes, "{next}");
        }
    }
}
