//! `DictionaryEditor`: words with their spelling, each with the misspellings it replaces.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement as _, KeyDownEvent,
    ParentElement as _, SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
};
use icu_normalizer::ComposingNormalizerBorrowed;
use serde_json::{Value, json};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets::{self, fade};
use crate::theme::Theme;

const WORDS: usize = 100;
const LETTERS: usize = 50;
const ALIASES: usize = 8;

type Save = fn(&mut SettingsView, Value, &mut Context<SettingsView>);

fn normalized(text: &str) -> String {
    let spaced = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let nfc = ComposingNormalizerBorrowed::new_nfc();
    nfc.normalize(&spaced).into_owned()
}

fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

fn aliases(entry: &Value) -> impl Iterator<Item = &str> {
    let aliases = entry["aliases"].as_array().into_iter().flatten();
    aliases.filter_map(Value::as_str)
}

fn spellings(words: &[Value]) -> Vec<String> {
    let spellings = words.iter().flat_map(|entry| {
        let term = entry["term"].as_str();
        term.into_iter().chain(aliases(entry))
    });
    spellings.map(str::to_lowercase).collect()
}

/// The new words in what was typed; empty when they cannot be added.
fn added(typed: &str, words: &[Value]) -> Vec<String> {
    let mut seen = spellings(words);
    let mut terms = Vec::new();
    for term in typed.split([',', '\n']).map(normalized) {
        let key = term.to_lowercase();
        if !key.is_empty() && !seen.contains(&key) {
            seen.push(key);
            terms.push(term);
        }
    }
    let fits = terms.iter().all(|term| length(term) <= LETTERS);
    if fits && words.len() + terms.len() <= WORDS {
        terms
    } else {
        Vec::new()
    }
}

fn add(
    view: &mut SettingsView,
    id: &str,
    words: &[Value],
    save: Save,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) {
    let Some(area) = view.areas.get(id).cloned() else {
        return;
    };
    let terms = added(&area.read(cx).value(), words);
    if terms.is_empty() {
        return;
    }
    area.update(cx, |area, cx| area.set_value("", window, cx));
    let terms = terms
        .into_iter()
        .map(|term| json!({"term": term, "aliases": []}));
    let words: Vec<Value> = words.iter().cloned().chain(terms).collect();
    save(view, Value::Array(words), cx);
    cx.notify();
}

/// Adds the misspelling that was typed for `term`.
fn add_alias(
    view: &mut SettingsView,
    field: &str,
    term: &str,
    words: &[Value],
    save: Save,
    cx: &mut Context<SettingsView>,
) {
    let typed = view.inputs.get(field).map(|input| input.read(cx).value());
    let alias = normalized(&typed.unwrap_or_default());
    if alias.is_empty()
        || length(&alias) > LETTERS
        || spellings(words).contains(&alias.to_lowercase())
    {
        return;
    }
    let mut words = words.to_vec();
    for entry in &mut words {
        if entry["term"] == term && aliases(entry).count() < ALIASES {
            let mut next: Vec<String> = aliases(entry).map(str::to_owned).collect();
            next.push(alias.clone());
            *entry = json!({"term": term, "aliases": next});
        }
    }
    view.voice.alias = None;
    view.inputs.remove(field);
    save(view, Value::Array(words), cx);
    cx.notify();
}

#[allow(clippy::too_many_arguments)]
pub fn editor(
    view: &mut SettingsView,
    id: &'static str,
    words: &Value,
    disabled: bool,
    save: Save,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let words = words.as_array().cloned().unwrap_or_default();
    let area = super::area(view, id, 1, "", window, cx, |_, _, cx| cx.notify());
    let can_add = !disabled && !added(&area.read(cx).value(), &words).is_empty();
    let field = super::area_frame(
        &area,
        id,
        t("Add words, separated by commas"),
        32.,
        disabled,
        theme,
        window,
        cx,
    );
    let by_key = words.clone();
    let field = div()
        .flex_1()
        .min_w_0()
        .capture_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
            let keys = &event.keystroke;
            if keys.key == "enter" && !keys.modifiers.shift {
                window.prevent_default();
                cx.stop_propagation();
                if !disabled {
                    add(this, id, &by_key, save, window, cx);
                }
            }
        }))
        .child(field);
    let by_click = words.clone();
    let button = widgets::full_size(widgets::outline_button(
        SharedString::from(format!("{id}-add")),
        Some("plus"),
        t("Add"),
        false,
        theme,
    ));
    let button = if can_add {
        button.on_click(cx.listener(move |this, _, window, cx| {
            add(this, id, &by_click, save, window, cx);
        }))
    } else {
        button.opacity(0.64).cursor_default()
    };
    let stacked = widgets::is_narrow();
    let chips: Vec<AnyElement> = (0..words.len())
        .map(|index| chip(view, id, index, &words, disabled, save, theme, window, cx))
        .collect();
    div()
        .mt_3()
        .pb_2()
        .child(
            div()
                .flex()
                .items_start()
                .gap_2()
                .child(field)
                .child(button),
        )
        .when(!chips.is_empty(), |editor| {
            editor.child(
                div()
                    .mt(dp(10.))
                    .flex()
                    .gap(dp(6.))
                    .when(stacked, gpui_kit::Styled::flex_col)
                    .when(!stacked, gpui_kit::Styled::flex_wrap)
                    .children(chips),
            )
        })
        .into_any_element()
}

#[allow(clippy::too_many_arguments)]
fn chip(
    view: &mut SettingsView,
    id: &'static str,
    index: usize,
    words: &[Value],
    disabled: bool,
    save: Save,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let entry = &words[index];
    let term = entry["term"].as_str().unwrap_or_default().to_owned();
    let replaced = aliases(entry).collect::<Vec<_>>().join(", ");
    let full = aliases(entry).count() >= ALIASES;
    let key = (id, term.clone());
    let editing = view.voice.alias.as_ref() == Some(&key);
    let field_id = format!("{id}-alias");
    let alias = if editing {
        let input = view.input(&field_id, t("Misspelling"), "", window, cx);
        let focus = gpui_kit::Focusable::focus_handle(input.read(cx), cx);
        let focused = focus.is_focused(window);
        if !view.voice.alias_focused {
            view.voice.alias_focused = true;
            window.focus(&focus, cx);
        }
        let blurred = cx.listener(move |this, _: &gpui_kit::MouseDownEvent, _, cx| {
            this.voice.alias = None;
            this.inputs.remove(&format!("{id}-alias"));
            cx.notify();
        });
        let words = words.to_vec();
        let text = gpui_kit::component::input::Input::new(&input)
            .appearance(false)
            .px_0()
            .h(dp(30.))
            .text_sm();
        widgets::field(theme, Some(128.))
            .h(dp(32.))
            .px(dp(11.))
            .when(focused, |field| widgets::focus_ring(field, theme))
            .capture_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
                match event.keystroke.key.as_str() {
                    "escape" => {
                        this.voice.alias = None;
                        this.inputs.remove(&field_id);
                        window.focus(&this.focus_handle_of(), cx);
                        cx.notify();
                    }
                    "tab" => {
                        this.voice.alias = None;
                        this.inputs.remove(&field_id);
                        cx.notify();
                        return;
                    }
                    "enter" => add_alias(this, &field_id, &term, &words, save, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }))
            .on_mouse_down_out(blurred)
            .child(div().flex_1().min_w_0().child(text))
            .into_any_element()
    } else {
        let button = widgets::ghost_muted_button(
            SharedString::from(format!("{id}-alias-{index}")),
            None,
            Some(t("Alias").into()),
            24.,
            theme,
        );
        if disabled || full {
            button.opacity(0.64).cursor_default().into_any_element()
        } else {
            button
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.inputs.remove(&field_id);
                    this.voice.alias = Some(key.clone());
                    this.voice.alias_focused = false;
                    cx.notify();
                }))
                .into_any_element()
        }
    };
    let rest: Vec<Value> = words
        .iter()
        .enumerate()
        .filter(|(at, _)| *at != index)
        .map(|(_, entry)| entry.clone())
        .collect();
    let remove = widgets::ghost_muted_button(
        SharedString::from(format!("{id}-remove-{index}")),
        Some("x"),
        None,
        24.,
        theme,
    );
    let remove = if disabled {
        remove.opacity(0.64).cursor_default()
    } else {
        remove.on_click(cx.listener(move |this, _, _, cx| {
            save(this, Value::Array(rest.clone()), cx);
            cx.notify();
        }))
    };
    div()
        .flex()
        .max_w_full()
        .items_center()
        .gap_1()
        .py(dp(2.))
        .pl_2()
        .pr(dp(2.))
        .rounded(dp(6.))
        .border_1()
        .border_color(fade(theme.border, 0.6))
        .bg(fade(theme.muted, 0.3))
        .text_xs()
        .line_height(dp(16.))
        .child(
            div()
                .min_w_0()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(entry["term"].as_str().unwrap_or_default().to_owned()),
        )
        .when(!replaced.is_empty(), |chip| {
            chip.child(
                div()
                    .min_w_0()
                    .text_color(theme.muted_foreground)
                    .child(format!("← {replaced}")),
            )
        })
        .child(div().ml_auto().flex_none().child(alias))
        .child(remove)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_are_added_once_and_only_if_all_of_them_fit() {
        let words = [json!({"term": "Effect", "aliases": ["a fact"]})];
        let typed = " T3  Code, effect,A Fact\nt3 code, Zed ";
        assert_eq!(added(typed, &words), ["T3 Code", "Zed"]);
        let long = format!("Zed, {}", "x".repeat(LETTERS + 1));
        assert!(added(&long, &words).is_empty());
        let full = vec![json!({"term": "x", "aliases": []}); WORDS];
        assert!(added("Zed", &full).is_empty());
    }
}
