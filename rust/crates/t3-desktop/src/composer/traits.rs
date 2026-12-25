//! What a model offers besides its name, such as an effort level or a speed (`modelTraits.ts`,
//! `TraitsPicker.tsx`), and how the model trigger shows it (`EffortGlyph.tsx`).

use gpui_kit::{Hsla, ParentElement, Styled, div, px};
use t3_client::t3_protocol::common::{OptionSelection, OptionValue};
use t3_client::t3_protocol::config::{ProviderOptionDescriptor, ServerProviderModel};

use crate::i18n::meaning;
use crate::prefs::dp;

/// `REASONING_DESCRIPTOR_IDS`.
const REASONING: [&str; 7] = [
    "reasoningEffort",
    "effort",
    "reasoning",
    "variant",
    "reasoning_effort",
    "thinking_level",
    "thinking",
];
/// `DEFAULT_VARIANT_CHOICE_ID`: the variant choice that sends no variant.
const DEFAULT_VARIANT: &str = "t3:default";
pub const ULTRATHINK: &str = "ultrathink";

pub struct Choice {
    pub id: String,
    pub label: String,
    pub description: Option<String>,
    pub is_default: bool,
}

pub enum Kind {
    Select {
        choices: Vec<Choice>,
        /// Levels a word in the prompt selects; the picker does not offer them.
        injected: Vec<String>,
        value: Option<String>,
        explicit: bool,
    },
    Boolean(Option<bool>),
}

pub struct Trait {
    pub id: String,
    pub label: String,
    pub reasoning: bool,
    pub kind: Kind,
}

/// `PromptUltrathink`: the word at the start is what the picker wrote; elsewhere the user did.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Ultrathink {
    No,
    Prefix,
    Body,
}

fn says_ultrathink(prompt: &str) -> bool {
    let prompt = prompt.to_lowercase();
    prompt.match_indices(ULTRATHINK).any(|(at, word)| {
        let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let before = prompt[..at].chars().next_back();
        let after = prompt[at + word.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// The prompt without the prefix a picked Ultrathink put before it.
pub fn without_prefix(prompt: &str) -> Option<&str> {
    let head = prompt.get(..ULTRATHINK.len() + 1)?;
    head.eq_ignore_ascii_case("ultrathink:")
        .then(|| prompt[head.len()..].trim_start())
}

impl Ultrathink {
    pub fn of(prompt: &str) -> Self {
        if !says_ultrathink(prompt) {
            Self::No
        } else if says_ultrathink(without_prefix(prompt).unwrap_or(prompt)) {
            Self::Body
        } else {
            Self::Prefix
        }
    }
}

fn text(value: Option<&serde_json::Value>) -> Option<String> {
    let text = value?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// `getProviderOptionDescriptors`: the model's options with the values `picked` gives them.
pub fn of(model: &ServerProviderModel, picked: Option<&[OptionSelection]>) -> Vec<Trait> {
    let descriptors = (model.capabilities.as_ref())
        .and_then(|capabilities| capabilities.option_descriptors.as_deref())
        .unwrap_or_default();
    let picked = picked.unwrap_or_default();
    // Ultracode was a level of its own before it became a toggle; that level ran at xhigh.
    let toggles_ultracode = descriptors.iter().any(
        |descriptor| matches!(descriptor, ProviderOptionDescriptor::Boolean { id, .. } if id == "ultracode"),
    );
    let find = |id: &str| {
        picked
            .iter()
            .find(|option| option.id == id)
            .map(|option| &option.value)
    };
    let ultracode_level = toggles_ultracode
        && matches!(find("effort"), Some(OptionValue::String(level)) if level == "ultracode");
    let descriptors = descriptors.iter();
    descriptors
        .map(|descriptor| match descriptor {
            ProviderOptionDescriptor::Select {
                id,
                label,
                options,
                extra,
            } => {
                let injected: Vec<String> = (extra.get("promptInjectedValues"))
                    .and_then(|values| values.as_array())
                    .into_iter()
                    .flatten()
                    .filter_map(|value| value.as_str().map(str::to_owned))
                    .collect();
                let default = || {
                    let mut options = options.iter();
                    options
                        .find(|option| option.is_default == Some(true))
                        .map(|option| option.id.clone())
                };
                let own = text(extra.get("currentValue"));
                let picked = match find(id) {
                    Some(OptionValue::String(_)) if ultracode_level && id == "effort" => {
                        Some("xhigh".to_owned())
                    }
                    Some(OptionValue::String(value)) => Some(value.trim().to_owned()),
                    _ => None,
                };
                let explicit = picked.is_some();
                let offered = |value: &String| options.iter().any(|option| option.id == *value);
                let value = match picked.or_else(|| own.clone()) {
                    Some(value) if options.is_empty() => Some(value),
                    Some(value) if injected.contains(&value) && offered(&value) => default(),
                    Some(value) if offered(&value) => Some(value),
                    _ => own.or_else(default),
                };
                Trait {
                    id: id.clone(),
                    label: label.clone(),
                    reasoning: REASONING.contains(&id.as_str())
                        || extra.get("role").and_then(|role| role.as_str()) == Some("reasoning"),
                    kind: Kind::Select {
                        choices: options
                            .iter()
                            .map(|option| Choice {
                                id: option.id.clone(),
                                label: option.label.clone(),
                                description: text(option.extra.get("description")),
                                is_default: option.is_default == Some(true),
                            })
                            .collect(),
                        injected,
                        value,
                        explicit,
                    },
                }
            }
            ProviderOptionDescriptor::Boolean { id, label, extra } => {
                let own = extra
                    .get("currentValue")
                    .and_then(serde_json::Value::as_bool);
                Trait {
                    id: id.clone(),
                    label: label.clone(),
                    reasoning: REASONING.contains(&id.as_str()),
                    kind: Kind::Boolean(match find(id) {
                        Some(OptionValue::Bool(on)) => Some(*on),
                        _ if ultracode_level && id == "ultracode" => Some(true),
                        // Fast is only ever the user's choice (`withImplicitFastModeDefault`).
                        _ if id == "fastMode" => Some(false),
                        _ => own,
                    }),
                }
            }
        })
        .collect()
}

/// `buildProviderOptionSelectionsFromDescriptors`: what a change of one option saves.
pub fn selections(traits: &[Trait], changed: &str, to: &OptionValue) -> Vec<OptionSelection> {
    traits
        .iter()
        .filter_map(|option| {
            let value = match &option.kind {
                _ if option.id == changed => to.clone(),
                Kind::Boolean(on) => OptionValue::Bool((*on)?),
                Kind::Select { value, .. } => OptionValue::String(value.clone()?),
            };
            Some(OptionSelection {
                id: option.id.clone(),
                value,
            })
        })
        .collect()
}

impl Trait {
    /// The id a select shows as picked.
    pub fn shown(&self) -> Option<&str> {
        let Kind::Select {
            value,
            explicit,
            choices,
            ..
        } = &self.kind
        else {
            return None;
        };
        if self.id == "variant" && !explicit {
            let mut ids = choices.iter().map(|choice| choice.id.as_str());
            return ids.find(|id| *id == DEFAULT_VARIANT);
        }
        value.as_deref()
    }

    /// `selectableProviderOptionChoices`.
    pub fn offered(&self) -> impl Iterator<Item = &Choice> {
        let (choices, injected) = match &self.kind {
            Kind::Select {
                choices, injected, ..
            } => (choices.as_slice(), injected.as_slice()),
            Kind::Boolean(_) => (&[][..], &[][..]),
        };
        choices
            .iter()
            .filter(move |choice| !injected.contains(&choice.id))
    }

    fn is_select(&self) -> bool {
        matches!(self.kind, Kind::Select { .. })
    }

    /// `getProviderOptionCurrentLabel`.
    pub fn value_label(&self) -> Option<String> {
        match &self.kind {
            Kind::Boolean(on) => on.map(|on| state(on).to_owned()),
            Kind::Select { choices, .. } => {
                let shown = self.shown();
                let choice = choices
                    .iter()
                    .find(|choice| Some(choice.id.as_str()) == shown);
                choice
                    .map(|choice| choice.label.clone())
                    .or_else(|| (self.id == "variant").then(|| "Unknown".to_owned()))
            }
        }
    }
}

pub fn state(on: bool) -> &'static str {
    if on {
        meaning(0xec8f_6465_6b3d_83a8, "On")
    } else {
        meaning(0x5247_616d_c4bf_5c38, "Off")
    }
}

/// Where the picker shows each option (`splitSpeed`, `columnControls`).
pub struct Layout<'a> {
    /// The levels under the column's header.
    pub effort: Option<&'a Trait>,
    /// One row each below them.
    pub others: Vec<&'a Trait>,
    /// The footer's segments: a service tier, else Fast mode.
    pub speed: Option<&'a Trait>,
    pub ultracode: Option<&'a Trait>,
}

pub fn layout(traits: &[Trait]) -> Layout<'_> {
    let find = |id: &str, select: bool| {
        let mut traits = traits.iter();
        traits.find(|option| option.id == id && option.is_select() == select)
    };
    let (tier, fast) = (find("serviceTier", true), find("fastMode", false));
    let ultracode = find("ultracode", false);
    let in_footer = |option: &&Trait| {
        [tier, fast, ultracode]
            .iter()
            .flatten()
            .any(|footer| std::ptr::eq(*footer, *option))
    };
    let (selects, toggles): (Vec<_>, Vec<_>) = traits
        .iter()
        .filter(|option| !in_footer(option))
        .partition(|option| option.is_select());
    let mut others: Vec<&Trait> = selects.into_iter().chain(toggles).collect();
    let effort = (others.iter().position(|option| option.reasoning)).map(|at| others.remove(at));
    Layout {
        effort,
        others,
        speed: tier.or(fast),
        ultracode,
    }
}

/// Whether the prompt picks the level of `option`, the model's first select.
pub fn by_prompt(traits: &[Trait], option: &Trait, prompt: Ultrathink) -> bool {
    let first = traits.iter().find(|option| option.is_select());
    prompt != Ultrathink::No
        && first.is_some_and(|first| std::ptr::eq(first, option))
        && matches!(&option.kind, Kind::Select { injected, .. } if !injected.is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Speed {
    Fast,
    Ultrafast,
}

/// What stands after the model's name (`describeComposerEffort`).
#[derive(Default)]
pub struct Suffix {
    pub word: Option<String>,
    pub bars: Option<EffortBars>,
    pub speed: Option<Speed>,
    pub ultracode: bool,
    pub context: Option<String>,
    /// Every option in words, for the tooltip.
    pub detail: String,
}

impl Suffix {
    pub fn shown(&self) -> bool {
        let icons = self.bars.is_some() || self.speed.is_some() || self.ultracode;
        icons || self.word.is_some() || self.context.is_some()
    }
}

/// `buildTraitsTriggerDisplay` and `describeComposerEffort`.
pub fn suffix(traits: &[Trait], prompt: Ultrathink, in_bars: bool) -> Suffix {
    let effort = layout(traits).effort;
    let mut speed = None;
    let mut speed_word = None;
    let mut ultracode = false;
    let mut words: Vec<String> = Vec::new();
    let mut level = None;
    for option in traits {
        match (&option.kind, option.id.as_str()) {
            (Kind::Boolean(on), "fastMode") => {
                speed = (*on == Some(true)).then_some(Speed::Fast);
                speed_word = Some(if speed.is_some() {
                    "Fast".to_owned()
                } else {
                    meaning(0xecc6_d302_7eee_509d, "Normal").to_owned()
                });
                continue;
            }
            (Kind::Boolean(on), "ultracode") => {
                if *on == Some(true) {
                    ultracode = true;
                    words.push(option.label.clone());
                }
                continue;
            }
            (Kind::Select { choices, value, .. }, "serviceTier") => {
                let tier = |label: &str| {
                    let mut choices = choices.iter();
                    choices
                        .find(|choice| choice.label == label)
                        .map(|choice| &choice.id)
                };
                let (fast, ultrafast) = (tier("Fast"), tier("Ultrafast"));
                let value = value.as_ref();
                let standard = value.is_some_and(|value| value == "default");
                let is = |tier: Option<&String>| tier.is_some() && tier == value;
                if standard && (fast.is_some() || ultrafast.is_some()) || is(fast) || is(ultrafast)
                {
                    speed = if is(ultrafast) {
                        Some(Speed::Ultrafast)
                    } else {
                        is(fast).then_some(Speed::Fast)
                    };
                    let mut choices = choices.iter();
                    let chosen = choices.find(|choice| Some(&choice.id) == value);
                    speed_word = Some(chosen.map_or_else(
                        || meaning(0xecc6_d302_7eee_509d, "Normal").to_owned(),
                        |choice| choice.label.clone(),
                    ));
                    continue;
                }
            }
            _ => {}
        }
        let word = if by_prompt(traits, option, prompt) {
            Some("Ultrathink".to_owned())
        } else {
            match &option.kind {
                Kind::Boolean(on) => Some(switched(&option.label, *on == Some(true))),
                Kind::Select { .. } => option
                    .value_label()
                    .or_else(|| (option.id == "thinking").then(|| option.label.clone())),
            }
        };
        if let Some(word) = word.filter(|word| !word.is_empty()) {
            if level.is_none() && option.reasoning && option.is_select() {
                level = Some(words.len());
            }
            words.push(word);
        }
    }
    let detail = match (speed, speed_word) {
        (_, Some(word)) if words.is_empty() => word,
        (Some(speed), _) => {
            let speed = match speed {
                Speed::Fast => "Fast",
                Speed::Ultrafast => "Ultrafast",
            };
            match level {
                Some(at) => words[at] = format!("{} {speed}", words[at]),
                None => words.push(speed.to_owned()),
            }
            words.join(" · ")
        }
        _ => words.join(" · "),
    };
    let glyph = effort.and_then(|effort| glyph(effort, by_prompt(traits, effort, prompt)));
    let word = match (&glyph, effort) {
        (Some(glyph), _) => (!in_bars || glyph.named).then(|| glyph.label.clone()),
        (None, None) => None,
        (None, Some(effort)) => match &effort.kind {
            Kind::Boolean(on) => Some(switched(&effort.label, *on == Some(true))),
            Kind::Select { .. } if by_prompt(traits, effort, prompt) => {
                Some("Ultrathink".to_owned())
            }
            Kind::Select { .. } => effort
                .value_label()
                .or_else(|| (effort.id == "thinking").then(|| effort.label.clone())),
        },
    };
    Suffix {
        bars: glyph.filter(|_| word.is_none()).map(|glyph| glyph.bars),
        word,
        speed,
        ultracode,
        context: (traits.iter().find(|option| option.id == "contextWindow"))
            .and_then(Trait::value_label),
        detail,
    }
}

fn switched(label: &str, on: bool) -> String {
    if on {
        tr!("{option} On", option = label)
    } else {
        tr!("{option} Off", option = label)
    }
}

/// The effort as rising bars.
#[derive(Clone, Copy)]
pub struct EffortBars {
    count: usize,
    filled: usize,
}

struct Glyph {
    bars: EffortBars,
    label: String,
    /// Off the bar scale, so it keeps its name.
    named: bool,
}

/// `resolveEffortGlyph`: one bar per ordinary level, an off level as none filled.
fn glyph(option: &Trait, ultrathink: bool) -> Option<Glyph> {
    let Kind::Select {
        choices, injected, ..
    } = &option.kind
    else {
        return None;
    };
    let special = |id: &str| {
        matches!(id, "ultracode" | "max" | "default" | "ultra")
            || injected.iter().any(|value| value == id)
    };
    let off = |id: &str| matches!(id, "off" | "none");
    let current = if ultrathink {
        ULTRATHINK
    } else {
        option.shown()?
    };
    let mut levels: Vec<&Choice> = choices
        .iter()
        .filter(|choice| !special(&choice.id))
        .collect();
    if !(2..=7).contains(&levels.len()) {
        return None;
    }
    if levels.last().is_some_and(|choice| off(&choice.id)) {
        levels.reverse();
    }
    let from_off = off(&levels[0].id);
    let count = levels.len() - usize::from(from_off);
    if special(current) {
        let choice = choices.iter().find(|choice| choice.id == current);
        return Some(Glyph {
            bars: EffortBars {
                count,
                filled: count,
            },
            label: choice.map_or_else(|| current.to_owned(), |choice| choice.label.clone()),
            named: true,
        });
    }
    let index = levels.iter().position(|choice| choice.id == current)?;
    Some(Glyph {
        bars: EffortBars {
            count,
            filled: index + usize::from(!from_off),
        },
        label: levels[index].label.clone(),
        named: false,
    })
}

impl EffortBars {
    const HIGHEST: f32 = 12.;

    pub fn width(self) -> f32 {
        4. * self.count as f32 - 2.
    }

    pub fn draw(self, color: Hsla) -> gpui_kit::Div {
        let step = (Self::HIGHEST / 2. / self.count.saturating_sub(1).max(1) as f32)
            .round()
            .max(1.);
        div()
            .flex()
            .flex_none()
            .items_end()
            .self_center()
            .gap(dp(2.))
            .h(dp(14.))
            .pb(dp(2.))
            .children((0..self.count).map(|index| {
                let below = (self.count - 1 - index) as f32;
                div()
                    .w(dp(2.))
                    .h(dp(Self::HIGHEST - below * step))
                    .bg(color.opacity(if index < self.filled { 1. } else { 0.4 }))
            }))
    }
}

/// `FastBolt`; Ultrafast has a second bolt behind the first, parted by the surface's colour.
pub fn bolt(ultra: bool, ink: Hsla, surface: Hsla) -> gpui_kit::Div {
    let size = dp(12.);
    if !ultra {
        return div()
            .flex_none()
            .child(crate::ui::icon("zap-filled", size, ink));
    }
    div()
        .relative()
        .flex_none()
        .w(dp(15.))
        .h(size)
        .child(
            div()
                .absolute()
                .top_0()
                .left(dp(3.))
                .child(crate::ui::icon("zap", size, ink)),
        )
        .child(
            div()
                .absolute()
                .top(px(0.))
                .left(dp(1.))
                .child(crate::ui::icon("zap-filled", size, surface)),
        )
        .child(
            div()
                .absolute()
                .top_0()
                .left_0()
                .child(crate::ui::icon("zap-filled", size, ink)),
        )
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use t3_client::t3_protocol::common::{OptionSelection, OptionValue};
    use t3_client::t3_protocol::config::ServerProviderModel;

    use super::{Speed, Ultrathink, layout, of, selections, suffix};

    fn model() -> ServerProviderModel {
        serde_json::from_value(json!({
            "slug": "m", "name": "M", "isCustom": false,
            "capabilities": { "optionDescriptors": [
                { "type": "select", "id": "effort", "label": "Effort",
                  "promptInjectedValues": ["ultrathink"],
                  "options": [
                    { "id": "low", "label": "Low" },
                    { "id": "high", "label": "High", "isDefault": true },
                    { "id": "max", "label": "Max" },
                    { "id": "ultrathink", "label": "Ultrathink" }
                  ] },
                { "type": "boolean", "id": "fastMode", "label": "Fast Mode", "currentValue": true },
                { "type": "select", "id": "contextWindow", "label": "Context Window",
                  "options": [{ "id": "200k", "label": "200k", "isDefault": true },
                              { "id": "1m", "label": "1M" }] }
            ] }
        }))
        .unwrap()
    }

    #[test]
    fn a_change_saves_every_option() {
        let model = model();
        let traits = of(&model, None);
        let saved = selections(&traits, "fastMode", &OptionValue::Bool(true));
        let saved = serde_json::to_value(saved).unwrap();
        assert_eq!(
            saved,
            json!([{ "id": "effort", "value": "high" }, { "id": "fastMode", "value": true },
                { "id": "contextWindow", "value": "200k" }])
        );
        let parts = layout(&traits);
        assert_eq!(parts.effort.unwrap().id, "effort");
        assert_eq!(parts.speed.unwrap().id, "fastMode");
        assert_eq!(parts.others.len(), 1);
    }

    #[test]
    fn the_trigger_names_what_is_on() {
        let model = model();
        let picked = [
            OptionSelection {
                id: "effort".into(),
                value: OptionValue::String("max".into()),
            },
            OptionSelection {
                id: "fastMode".into(),
                value: OptionValue::Bool(true),
            },
        ];
        let shown = suffix(&of(&model, Some(&picked)), Ultrathink::No, true);
        assert_eq!(shown.word.as_deref(), Some("Max"));
        assert!(shown.speed == Some(Speed::Fast));
        assert_eq!(shown.detail, "Max Fast · 200k");
        let plain = suffix(&of(&model, None), Ultrathink::No, true);
        assert!(plain.word.is_none() && plain.bars.is_some());
        let typed = suffix(&of(&model, None), Ultrathink::of("ultrathink it"), false);
        assert_eq!(typed.word.as_deref(), Some("Ultrathink"));
        assert!(Ultrathink::of("Ultrathink: go") == Ultrathink::Prefix);
        assert!(Ultrathink::of("ultrathinking") == Ultrathink::No);
    }
}
