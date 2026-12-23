//! The provider editor's Environment (`ProviderEnvironmentSection`) and Models
//! (`ProviderModelsSection`) sections.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::config::{ServerProvider, ServerProviderModel};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets::{self, Row};
use crate::theme::Theme;
use crate::ui::Tipped as _;
use crate::ui::icon;

const NAME_PLACEHOLDER: &str = "VARIABLE_NAME";

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `environmentRowBlocksPublish`.
fn blocks_publish(row: &Value) -> bool {
    let name = row["name"].as_str().unwrap_or_default().trim();
    if valid_name(name) {
        return false;
    }
    !name.is_empty()
        || row["value"].as_str() != Some("")
        || row["sensitive"].as_bool() != Some(true)
        || row["valueRedacted"].as_bool() == Some(true)
}

fn draft_key(id: &str) -> String {
    format!("provider-{id}-env-rows")
}

/// The rows shown: the local draft while one exists, else the saved variables (minus the
/// provider's dedicated fields).
fn env_rows(view: &SettingsView, id: &str, instance: &Value, dedicated: &[String]) -> Vec<Value> {
    if let Some(rows) = view.scratch.get(&draft_key(id)).and_then(Value::as_array) {
        return rows.clone();
    }
    instance["environment"]
        .as_array()
        .map(|variables| {
            variables
                .iter()
                .filter(|variable| {
                    !dedicated
                        .iter()
                        .any(|name| variable["name"].as_str() == Some(name.as_str()))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// Keeps the draft and publishes it unless a row blocks (`publishRows`).
fn publish(
    view: &mut SettingsView,
    id: &str,
    instance: &Value,
    dedicated: &[String],
    rows: Vec<Value>,
    cx: &mut Context<SettingsView>,
) {
    view.scratch
        .insert(draft_key(id), Value::Array(rows.clone()));
    if rows.iter().any(blocks_publish) {
        cx.notify();
        return;
    }
    let mut published: Vec<Value> = instance["environment"]
        .as_array()
        .map(|variables| {
            variables
                .iter()
                .filter(|variable| {
                    dedicated
                        .iter()
                        .any(|name| variable["name"].as_str() == Some(name.as_str()))
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    for row in rows {
        let name = row["name"].as_str().unwrap_or_default().trim().to_owned();
        if !valid_name(&name) {
            continue;
        }
        let mut variable = row.clone();
        variable["name"] = Value::from(name);
        published.push(variable);
    }
    let mut next = instance.clone();
    if let Some(map) = next.as_object_mut() {
        if published.is_empty() {
            map.remove("environment");
        } else {
            map.insert("environment".into(), Value::Array(published));
        }
    }
    super::providers::persist(view, id, next, cx);
}

/// `ProviderEnvironmentSection`: the Variables row.
pub fn environment_row(
    view: &mut SettingsView,
    id: &str,
    instance: &Value,
    dedicated: &[String],
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let rows = env_rows(view, id, instance, dedicated);
    let add = {
        let id = id.to_owned();
        let instance = instance.clone();
        let dedicated = dedicated.to_vec();
        widgets::outline_button(
            SharedString::from(format!("provider-{id}-add-variable")),
            Some("plus"),
            t("Add variable"),
            false,
            theme,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            let mut rows = env_rows(this, &id, &instance, &dedicated);
            rows.push(json!({ "name": "", "value": "", "sensitive": true }));
            this.scratch.insert(draft_key(&id), Value::Array(rows));
            cx.notify();
        }))
    };
    let mut row = Row::new(t("Variables"))
        .stacked()
        .description(t(
            "API keys, base URLs, and other per-instance CLI settings.",
        ))
        .control(add);
    if !rows.is_empty() {
        let redacted = rows
            .iter()
            .any(|row| row["valueRedacted"].as_bool() == Some(true));
        let mut list = div().flex().flex_col().gap_2().mt_3().pb_2();
        for (index, variable) in rows.iter().enumerate() {
            let update = {
                let id = id.to_owned();
                let instance = instance.clone();
                let dedicated = dedicated.to_vec();
                move |this: &mut SettingsView, patch: Value, cx: &mut Context<SettingsView>| {
                    let mut rows = env_rows(this, &id, &instance, &dedicated);
                    if let (Some(row), Some(patch)) = (rows.get_mut(index), patch.as_object()) {
                        for (key, value) in patch {
                            row[key] = value.clone();
                        }
                        if patch.contains_key("value") {
                            row["valueRedacted"] = Value::Bool(false);
                        }
                    }
                    publish(this, &id, &instance, &dedicated, rows, cx);
                }
            };
            let sensitive = variable["sensitive"].as_bool() == Some(true);
            let value_redacted = variable["valueRedacted"].as_bool() == Some(true);
            let name_input = view.wide_text_field(
                &format!("provider-{id}-env-name-{index}"),
                variable["name"].as_str().unwrap_or_default(),
                NAME_PLACEHOLDER,
                false,
                true,
                window,
                cx,
                {
                    let update = update.clone();
                    move |this, text, cx| {
                        update(this, json!({ "name": text.trim() }), cx);
                    }
                },
            );
            let value_input = view.wide_text_field(
                &format!("provider-{id}-env-value-{index}"),
                if value_redacted {
                    ""
                } else {
                    variable["value"].as_str().unwrap_or_default()
                },
                if value_redacted { t("Saved") } else { "value" },
                sensitive,
                true,
                window,
                cx,
                {
                    let update = update.clone();
                    move |this, text, cx| {
                        update(this, json!({ "value": text }), cx);
                    }
                },
            );
            let remove = {
                let id = id.to_owned();
                let instance = instance.clone();
                let dedicated = dedicated.to_vec();
                micro_button(
                    format!("provider-{id}-env-remove-{index}"),
                    "x",
                    theme.destructive,
                    theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mut rows = env_rows(this, &id, &instance, &dedicated);
                    if index < rows.len() {
                        rows.remove(index);
                    }
                    publish(this, &id, &instance, &dedicated, rows, cx);
                }))
            };
            let lock = {
                let update = update.clone();
                micro_button(
                    format!("provider-{id}-env-lock-{index}"),
                    if sensitive { "lock" } else { "lock-open" },
                    theme.muted_foreground,
                    theme,
                )
                .tip(if sensitive {
                    t("Sensitive, stored separately")
                } else {
                    t("Plain text")
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    update(this, json!({ "sensitive": !sensitive }), cx);
                }))
            };
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(dp(6.))
                    .p_2()
                    .rounded(dp(8.))
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(dp(6.))
                            .child(name_input)
                            .child(remove),
                    )
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .gap(dp(6.))
                            .child(value_input)
                            .child(lock),
                    ),
            );
        }
        list = list.child(
            div()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(if redacted {
                    t("Sensitive values are stored separately and never returned to the app. Enter a new value to rename a saved one or make it plain text.")
                } else {
                    t("Sensitive values are stored separately and never returned to the app.")
                }),
        );
        row = row.children(list);
    }
    row.render(theme)
}

/// `Button size="icon-micro"`: a 20px square with a 12px icon.
fn micro_button(
    id: String,
    name: &'static str,
    color: gpui_kit::Hsla,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(SharedString::from(id))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(20.))
        .rounded(dp(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(icon(name, dp(12.), color))
}

/// `readCustomModelEntries` on `config.customModels`.
fn custom_models(instance: &Value) -> Vec<(String, String, Value)> {
    let mut seen = std::collections::HashSet::new();
    instance["config"]["customModels"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| {
                    let (slug, name, capabilities) = match entry {
                        Value::String(slug) => (slug.trim().to_owned(), None, Value::Null),
                        Value::Object(_) => (
                            entry["slug"].as_str().unwrap_or_default().trim().to_owned(),
                            entry["name"].as_str().map(str::trim).map(str::to_owned),
                            entry["capabilities"].clone(),
                        ),
                        _ => return None,
                    };
                    if slug.is_empty() || !seen.insert(slug.clone()) {
                        return None;
                    }
                    let name = name.filter(|name| !name.is_empty()).unwrap_or(slug.clone());
                    Some((slug, name, capabilities))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Clone)]
struct ModelItem {
    slug: String,
    name: String,
    is_custom: bool,
    labels: Vec<&'static str>,
}

fn reasoning_control(model: &ServerProviderModel) -> bool {
    model
        .capabilities
        .as_ref()
        .and_then(|caps| serde_json::to_value(caps).ok())
        .and_then(|caps| caps["optionDescriptors"].as_array().cloned())
        .is_some_and(|descriptors| {
            descriptors.iter().any(|descriptor| {
                matches!(
                    descriptor["id"].as_str(),
                    Some("reasoningEffort" | "effort" | "thinking" | "reasoning" | "thinkingLevel")
                )
            })
        })
}

fn fast_mode(model: &ServerProviderModel) -> bool {
    model
        .capabilities
        .as_ref()
        .and_then(|caps| serde_json::to_value(caps).ok())
        .and_then(|caps| caps["optionDescriptors"].as_array().cloned())
        .is_some_and(|descriptors| {
            descriptors.iter().any(|descriptor| {
                descriptor["id"] == "fastMode"
                    || (descriptor["id"] == "serviceTier"
                        && descriptor["type"] == "select"
                        && descriptor["options"].as_array().is_some_and(|options| {
                            options
                                .iter()
                                .any(|option| option["id"] == "fast" || option["label"] == "Fast")
                        }))
            })
        })
}

/// `ProviderModelsSection`.
#[allow(clippy::too_many_arguments)]
pub fn models(
    view: &mut SettingsView,
    id: &str,
    driver: &str,
    instance: &Value,
    live: Option<&ServerProvider>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let settings = view.session.read(cx).server_settings.clone();
    let prefs = &settings["providerModelPreferences"][id];
    let hidden: Vec<String> = string_list(&prefs["hiddenModels"]);
    let order: Vec<String> = string_list(&prefs["modelOrder"]);
    let favorites: Vec<String> = settings["favorites"]
        .as_array()
        .map(|favorites| {
            favorites
                .iter()
                .filter(|favorite| favorite["provider"].as_str() == Some(id))
                .filter_map(|favorite| favorite["model"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let live_models: Vec<ServerProviderModel> =
        live.map(|live| live.models.clone()).unwrap_or_default();
    let flag_missing = live_models.iter().any(reasoning_control);
    let mut models: Vec<ModelItem> = live_models
        .iter()
        .filter(|model| !model.is_custom)
        .map(|model| {
            let mut labels = Vec::new();
            if fast_mode(model) {
                labels.push(t("Fast mode"));
            }
            if flag_missing
                && model.capabilities.is_some()
                && model.slug != "default"
                && model.slug != "auto"
                && !reasoning_control(model)
            {
                labels.push(t("No reasoning"));
            }
            ModelItem {
                slug: model.slug.clone(),
                name: model.name.clone(),
                is_custom: false,
                labels,
            }
        })
        .collect();
    let custom = if driver == "antigravity" {
        Vec::new()
    } else {
        custom_models(instance)
    };
    let server_slugs: Vec<String> = models.iter().map(|model| model.slug.clone()).collect();
    for (slug, name, _) in &custom {
        if !server_slugs.contains(slug) {
            models.push(ModelItem {
                slug: slug.clone(),
                name: name.clone(),
                is_custom: true,
                labels: Vec::new(),
            });
        }
    }
    let model_count = models.len();
    let built_in: Vec<String> = models
        .iter()
        .filter(|model| !model.is_custom)
        .map(|model| model.slug.clone())
        .collect();
    let mut listed = models.clone();
    for favorite in &favorites {
        if !listed.iter().any(|model| &model.slug == favorite) {
            listed.push(ModelItem {
                slug: favorite.clone(),
                name: favorite.clone(),
                is_custom: false,
                labels: Vec::new(),
            });
        }
    }
    // `sortModelsForProviderInstance` + `groupModelsForDisplay`.
    let original: Vec<String> = listed.iter().map(|model| model.slug.clone()).collect();
    listed.sort_by_key(|model| {
        (
            !favorites.contains(&model.slug),
            order
                .iter()
                .position(|slug| slug == &model.slug)
                .unwrap_or(usize::MAX),
            original.iter().position(|slug| slug == &model.slug),
        )
    });
    let is_hidden = |model: &ModelItem| !model.is_custom && hidden.contains(&model.slug);
    let group_of = |model: &ModelItem| {
        if favorites.contains(&model.slug) {
            0
        } else if is_hidden(model) {
            2
        } else {
            1
        }
    };
    listed.sort_by_key(|model| group_of(model));
    let favorite_count = listed
        .iter()
        .filter(|model| favorites.contains(&model.slug))
        .count();
    let hidden_count = listed.iter().filter(|model| is_hidden(model)).count();
    let all_hidden = !built_in.is_empty() && built_in.iter().all(|slug| hidden.contains(slug));
    let filter_key = format!("provider-{id}-model-filter");
    let show_filter = model_count > 8;
    let filter = if show_filter {
        view.inputs
            .get(&filter_key)
            .map(|input| input.read(cx).value().trim().to_lowercase())
            .unwrap_or_default()
    } else {
        String::new()
    };
    let filtering = !filter.is_empty();
    let visible: Vec<ModelItem> = listed
        .iter()
        .filter(|model| {
            !filtering
                || model.name.to_lowercase().contains(&filter)
                || model.slug.to_lowercase().contains(&filter)
        })
        .cloned()
        .collect();

    let mut counts = format!(
        "{model_count} {}",
        if model_count == 1 { "model" } else { "models" }
    );
    if favorite_count > 0 {
        counts.push_str(&format!(
            " · {favorite_count} {}",
            if favorite_count == 1 {
                "favorite"
            } else {
                "favorites"
            }
        ));
    }
    if hidden_count > 0 {
        counts.push_str(" · ");
        counts.push_str(&tr!("{hidden} hidden", hidden = hidden_count));
    }
    let ghost = |id: String, lead: Option<&'static str>, label: &str| {
        let hover = theme.accent;
        let foreground = theme.foreground;
        div()
            .id(SharedString::from(id))
            .flex()
            .flex_none()
            .items_center()
            .gap_1()
            .h(dp(24.))
            .px_2()
            .rounded(crate::theme::radius())
            .text_xs()
            .line_height(dp(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(move |style| style.bg(hover).text_color(foreground))
            .children(lead.map(|name| icon(name, dp(12.), theme.muted_foreground)))
            .child(label.to_owned())
    };
    let adding_key = format!("provider-{id}-adding-model");
    let adding = view.scratch.contains_key(&adding_key);
    let mut toolbar = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2();
    if show_filter {
        toolbar = toolbar.child(div().w(dp(224.)).child(view.wide_text_field(
            &filter_key,
            "",
            t("Filter models"),
            false,
            false,
            window,
            cx,
            |_, _, cx| cx.notify(),
        )));
    }
    let mut counts_cell = div().flex().items_center().gap_2();
    if !built_in.is_empty() {
        let id_owned = id.to_owned();
        let built_in = built_in.clone();
        counts_cell = counts_cell.child(
            ghost(
                format!("provider-{id}-models-bulk"),
                None,
                if all_hidden { t("Enable all") } else { t("Disable all") },
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                // `nextHiddenModelsForBulkToggle`: all built-ins flip together.
                let ops: Vec<Value> = built_in
                    .iter()
                    .map(|slug| json!({ "provider": id_owned, "model": slug, "hidden": !all_hidden }))
                    .collect();
                update_prefs(this, json!({ "setModelsHidden": ops }), cx);
            })),
        );
    }
    counts_cell = counts_cell.child(
        div()
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(counts),
    );
    toolbar = toolbar.child(counts_cell);
    if driver != "antigravity" && !adding {
        let adding_key = adding_key.clone();
        toolbar = toolbar.child(
            div().ml_auto().mr(dp(-8.)).child(
                ghost(
                    format!("provider-{id}-add-model"),
                    Some("plus"),
                    t("Add custom model"),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.scratch.insert(adding_key.clone(), Value::Bool(true));
                    cx.notify();
                })),
            ),
        );
    }

    let mut list = div().flex().flex_col().mt_2().mx(dp(-8.));
    if visible.is_empty() {
        list = list.child(
            div()
                .px_2()
                .py_2()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(if filtering {
                    t("No models match.")
                } else {
                    t("No models reported for this provider yet.")
                }),
        );
    }
    let all_slugs: Vec<String> = listed.iter().map(|model| model.slug.clone()).collect();
    for (index, model) in visible.iter().enumerate() {
        let group = group_of(model);
        let starts = index == 0 || group_of(&visible[index - 1]) != group;
        if starts {
            let label = match group {
                0 if favorite_count > 0 => Some(t("Favorites")),
                1 if favorite_count > 0 => Some(t("All")),
                2 => Some(t("Hidden from picker")),
                _ => None,
            };
            if let Some(label) = label {
                list = list.child(
                    div()
                        .px_2()
                        .pb(dp(6.))
                        .pt(dp(if index == 0 { 4. } else { 20. }))
                        .text_size(dp(11.))
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(label),
                );
            }
        }
        let position = all_slugs.iter().position(|slug| slug == &model.slug);
        let can_up =
            !filtering && position.is_some_and(|at| at > 0 && group_of(&listed[at - 1]) == group);
        let can_down = !filtering
            && position
                .is_some_and(|at| at + 1 < listed.len() && group_of(&listed[at + 1]) == group);
        list = list.child(model_row(
            view, id, model, group, can_up, can_down, filtering, &all_slugs, instance, theme, cx,
        ));
    }
    let mut body = div().flex().flex_col().child(toolbar).child(list);
    if adding {
        let placeholder = match driver {
            "codex" => "gpt-6.7-codex-ultra-preview",
            "claudeAgent" => "claude-sonnet-5",
            "cursor" => "claude-sonnet-4-6",
            "opencode" => "openai/gpt-5",
            "pi" => "anthropic/claude-sonnet-5",
            _ => "model-slug",
        };
        let input_key = format!("provider-{id}-custom-model");
        let input = view.wide_text_field(&input_key, "", placeholder, false, false, window, cx, {
            let id = id.to_owned();
            let instance = instance.clone();
            let built_in = built_in.clone();
            move |this, text, cx| add_custom(this, &id, &instance, &built_in, &text, cx)
        });
        let add = {
            let id = id.to_owned();
            let instance = instance.clone();
            let built_in = built_in.clone();
            let input_key = input_key.clone();
            widgets::outline_button(
                SharedString::from(format!("provider-{id}-custom-add")),
                None,
                t("Add"),
                false,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                let text = this
                    .inputs
                    .get(&input_key)
                    .map(|input| input.read(cx).value().to_string())
                    .unwrap_or_default();
                add_custom(this, &id, &instance, &built_in, &text, cx);
            }))
        };
        let cancel = {
            let id = id.to_owned();
            widgets::ghost_button(
                SharedString::from(format!("provider-{id}-custom-cancel")),
                None,
                Some(t("Cancel").into()),
                28.,
                theme,
            )
            .text_sm()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.scratch.remove(&format!("provider-{id}-adding-model"));
                this.scratch.remove(&format!("provider-{id}-model-error"));
                this.inputs.remove(&format!("provider-{id}-custom-model"));
                cx.notify();
            }))
        };
        body = body.child(
            div()
                .flex()
                .mt_3()
                .gap_2()
                .child(input)
                .child(div().flex().flex_none().gap_2().child(add).child(cancel)),
        );
    }
    if let Some(error) = view
        .scratch
        .get(&format!("provider-{id}-model-error"))
        .and_then(Value::as_str)
    {
        body = body.child(
            div()
                .mt_2()
                .text_xs()
                .text_color(theme.destructive)
                .child(error.to_owned()),
        );
    }
    div()
        .px_4()
        .py_3()
        .child(
            div()
                .mb_3()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(t("Model preferences and custom models are saved on the selected environment and shared across connected devices.")),
        )
        .child(body)
        .into_any_element()
}

fn string_list(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn update_prefs(view: &mut SettingsView, patch: Value, cx: &mut Context<SettingsView>) {
    // Shown at once: the server's `settingsUpdated` confirms.
    view.session.update(cx, |session, cx| {
        session.rpc(
            "server.updateSettings",
            json!({ "patch": patch }),
            cx,
            |_, result, cx| {
                if let Err(error) = result {
                    crate::toast::show(
                        crate::toast::Toast::new(crate::toast::Kind::Error, t("Setting not saved"))
                            .description(error),
                        cx,
                    );
                }
            },
        );
    });
    cx.notify();
}

fn save_custom(
    view: &mut SettingsView,
    id: &str,
    instance: &Value,
    entries: Vec<Value>,
    cx: &mut Context<SettingsView>,
) {
    let mut next = instance.clone();
    if !next["config"].is_object() {
        next["config"] = json!({});
    }
    next["config"]["customModels"] = Value::Array(entries);
    super::providers::persist(view, id, next, cx);
}

fn add_custom(
    view: &mut SettingsView,
    id: &str,
    instance: &Value,
    built_in: &[String],
    text: &str,
    cx: &mut Context<SettingsView>,
) {
    let slug = text.trim().to_owned();
    let existing = custom_models(instance);
    let error = if slug.is_empty() {
        Some(t("Enter a model slug.").to_owned())
    } else if built_in.contains(&slug) {
        Some(t("That model is already built in.").to_owned())
    } else if slug.chars().count() > 256 {
        Some(tr!(
            "Model slugs must be {max} characters or less.",
            max = 256
        ))
    } else if existing.iter().any(|(existing, _, _)| *existing == slug) {
        Some(t("That custom model is already saved.").to_owned())
    } else {
        None
    };
    let error_key = format!("provider-{id}-model-error");
    if let Some(error) = error {
        view.scratch.insert(error_key, Value::from(error));
        cx.notify();
        return;
    }
    let mut entries: Vec<Value> = instance["config"]["customModels"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    entries.push(Value::from(slug));
    save_custom(view, id, instance, entries, cx);
    view.scratch.remove(&error_key);
    view.scratch.remove(&format!("provider-{id}-adding-model"));
    view.inputs.remove(&format!("provider-{id}-custom-model"));
    cx.notify();
}

/// `ProviderModelRow`: star, name and slug, capability labels, move, custom actions, switch.
#[allow(clippy::too_many_arguments)]
fn model_row(
    view: &mut SettingsView,
    id: &str,
    model: &ModelItem,
    group: u8,
    can_up: bool,
    can_down: bool,
    filtering: bool,
    order: &[String],
    instance: &Value,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let hidden = group == 2;
    let favorite = group == 0;
    let slug = model.slug.clone();
    let row_id = format!("provider-{id}-model-{slug}");
    let star = {
        let id = id.to_owned();
        let slug = slug.clone();
        micro_button(
            format!("{row_id}-star"),
            if favorite { "star-filled" } else { "star" },
            if favorite {
                theme.warning
            } else {
                theme.muted_foreground
            },
            theme,
        )
        .tip(if favorite {
            t("Remove from favorites")
        } else {
            t("Add to favorites")
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            update_prefs(
                this,
                json!({ "setModelFavorites": [{ "provider": id, "model": slug, "favorite": !favorite }] }),
                cx,
            );
        }))
    };
    let mover = |direction: i64, name: &'static str, enabled: bool| {
        let id = id.to_owned();
        let slug = slug.clone();
        let order = order.to_vec();
        micro_button(format!("{row_id}-{name}"), name, theme.muted_foreground, theme)
            .tip(if direction < 0 {
                t("Move up")
            } else {
                t("Move down")
            })
            .when(!enabled, |button| button.opacity(0.64).cursor_default())
            .when(enabled, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    let mut next = order.clone();
                    if let Some(at) = next.iter().position(|item| *item == slug) {
                        let other = (at as i64 + direction) as usize;
                        if other < next.len() {
                            next.swap(at, other);
                            update_prefs(
                                this,
                                json!({ "setProviderModelOrder": { "provider": id, "modelOrder": next } }),
                                cx,
                            );
                        }
                    }
                }))
            })
    };
    let mut actions = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_end()
        .gap(dp(2.));
    if !hidden && !filtering {
        actions =
            actions
                .child(mover(-1, "arrow-up", can_up))
                .child(mover(1, "arrow-down", can_down));
    }
    if model.is_custom {
        let id_owned = id.to_owned();
        let instance = instance.clone();
        let slug_remove = slug.clone();
        actions = actions.child(
            micro_button(
                format!("{row_id}-remove"),
                "x",
                theme.muted_foreground,
                theme,
            )
            .tip(t("Remove custom model"))
            .on_click(cx.listener(move |this, _, _, cx| {
                let entries: Vec<Value> = instance["config"]["customModels"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|entry| {
                        entry
                            .as_str()
                            .unwrap_or_else(|| entry["slug"].as_str().unwrap_or_default())
                            != slug_remove
                    })
                    .collect();
                save_custom(this, &id_owned, &instance, entries, cx);
            })),
        );
    }
    let switch = {
        let id = id.to_owned();
        let slug = slug.clone();
        let is_custom = model.is_custom;
        div()
            .flex()
            .flex_none()
            .items_center()
            .child(
                small_switch(format!("{row_id}-shown"), !hidden, is_custom, theme)
                    .tip(if is_custom {
                        t("Custom models are always shown in the picker")
                    } else if hidden {
                        t("Hidden from picker")
                    } else {
                        t("Shown in picker")
                    })
                    .when(!is_custom, |switch| {
                        switch.on_click(cx.listener(move |this, _, _, cx| {
                            update_prefs(
                                this,
                                json!({ "setModelsHidden": [{ "provider": id, "model": slug, "hidden": !hidden }] }),
                                cx,
                            );
                        }))
                    }),
            )
    };
    let _ = view;
    let hover = widgets::fade(theme.muted, 0.3);
    div()
        .id(SharedString::from(row_id.clone()))
        .flex()
        .items_center()
        .gap_2()
        .h(dp(28.))
        .px_2()
        .rounded(dp(6.))
        .hover(move |style| style.bg(hover))
        .when(hidden, |row| row.opacity(0.5))
        .child(div().w(dp(24.)).flex_none().child(star))
        .child(
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .items_baseline()
                .gap_2()
                .overflow_hidden()
                .child(
                    div()
                        .flex_none()
                        .max_w_full()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_xs()
                        .text_color(if hidden {
                            theme.muted_foreground
                        } else {
                            widgets::fade(theme.foreground, 0.9)
                        })
                        .child(model.name.clone()),
                )
                .when(model.name != model.slug, |line| {
                    line.child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_family(crate::prefs::mono_font())
                            .text_size(dp(11.))
                            .text_color(widgets::fade(theme.muted_foreground, 0.7))
                            .child(model.slug.clone()),
                    )
                })
                .when(model.is_custom, |line| {
                    line.child(
                        div()
                            .flex_none()
                            .text_size(dp(11.))
                            .text_color(widgets::fade(theme.muted_foreground, 0.7))
                            .child("custom"),
                    )
                }),
        )
        .child(
            div()
                .flex_none()
                .text_size(dp(11.))
                .text_color(widgets::fade(theme.muted_foreground, 0.7))
                .child(model.labels.join(" · ")),
        )
        .child(actions.min_w(dp(88.)))
        .child(switch)
        .into_any_element()
}

/// `Switch size="sm"`: 26x16 with a 12px thumb.
fn small_switch(
    id: String,
    checked: bool,
    disabled: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let thumb = if checked || !theme.is_dark() {
        theme.background
    } else {
        theme.muted_foreground
    };
    div()
        .id(SharedString::from(id))
        .flex()
        .flex_none()
        .items_center()
        .w(dp(26.))
        .h(dp(16.))
        .p(dp(2.))
        .rounded_full()
        .bg(if checked { theme.primary } else { theme.input })
        .when(checked, Styled::justify_end)
        .when(disabled, |track| track.opacity(0.64))
        .when(!disabled, Styled::cursor_pointer)
        .child(div().size(dp(12.)).rounded_full().bg(thumb))
}
