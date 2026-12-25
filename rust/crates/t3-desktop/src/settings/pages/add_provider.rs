//! `AddProviderInstanceDialog`: Provider (featured drivers, Show more with the ACP Registry),
//! Identity (label, instance ID, accent colour) and Config (the driver's runtime fields), then
//! `providerInstanceMutation` `create`.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};

use super::wizard;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView};
use crate::theme::Theme;
use crate::ui::icon;

/// `FEATURED_DRIVER_OPTIONS` and `MORE_DRIVER_OPTIONS` (`featured: false`).
const FEATURED: [&str; 7] = [
    "codex",
    "claudeAgent",
    "cursor",
    "opencode",
    "antigravity",
    "muse",
    "pi",
];
const MORE: [&str; 2] = ["fx", "kiro"];
const STEPS: [&str; 3] = ["Provider", "Identity", "Config"];

pub fn open(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    wizard::open(view, "add-provider", cx);
}

fn get(view: &SettingsView, key: &str) -> Value {
    view.scratch.get(key).cloned().unwrap_or(Value::Null)
}

fn set(view: &mut SettingsView, key: &str, value: Value) {
    view.scratch.insert(key.to_owned(), value);
}

fn driver(view: &SettingsView) -> String {
    get(view, "dialog-driver")
        .as_str()
        .unwrap_or("codex")
        .to_owned()
}

fn input_text(view: &SettingsView, id: &str, cx: &Context<SettingsView>) -> Option<String> {
    view.inputs
        .get(id)
        .map(|input| input.read(cx).value().to_string())
}

/// `slugifyLabel`.
fn slug(label: &str) -> String {
    let mut out = String::new();
    let mut gap = false;
    for c in label.trim().to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if gap && !out.is_empty() {
                out.push('_');
            }
            gap = false;
            out.push(c);
        } else {
            gap = true;
        }
    }
    out.chars().take(48).collect()
}

fn existing_ids(view: &SettingsView, cx: &Context<SettingsView>) -> Vec<String> {
    let mut ids = vec!["codex".to_owned(), "claudeAgent".to_owned()];
    if let Some(instances) = view.session.read(cx).server_settings["providerInstances"].as_object()
    {
        ids.extend(instances.keys().cloned());
    }
    ids
}

/// The label typed in Identity (the driver's name until edited).
fn label(view: &SettingsView, cx: &Context<SettingsView>) -> String {
    let driver = driver(view);
    match get(view, &format!("dialog-label:{driver}")).as_str() {
        Some(label) => label.to_owned(),
        None => input_text(view, &format!("dialog-label-{driver}"), cx)
            .unwrap_or_else(|| super::providers::driver_label(&driver)),
    }
}

/// `deriveAvailableInstanceId` over the label, unless the ID was typed.
fn instance_id(view: &SettingsView, cx: &Context<SettingsView>) -> String {
    let driver = driver(view);
    if let Some(typed) = get(view, &format!("dialog-id:{driver}")).as_str() {
        return typed.to_owned();
    }
    let label = label(view, cx);
    let base = if label == super::providers::driver_label(&driver) {
        driver.clone()
    } else {
        let slug = slug(&label);
        if slug.is_empty() {
            driver.clone()
        } else {
            format!("{driver}_{slug}")
        }
    };
    let existing = existing_ids(view, cx);
    if !existing.contains(&base) {
        return base;
    }
    (2..)
        .map(|suffix| {
            let text = format!("_{suffix}");
            format!("{}{text}", &base[..base.len().min(64 - text.len())])
        })
        .find(|candidate| !existing.contains(candidate))
        .unwrap_or(base)
}

/// `validateInstanceId`.
fn instance_id_error(id: &str, existing: &[String]) -> Option<String> {
    if id.is_empty() {
        return Some(t("Instance ID is required.").into());
    }
    if id.len() > 64 {
        return Some(t("Instance ID must be 64 characters or fewer.").into());
    }
    let mut chars = id.chars();
    let valid = chars.next().is_some_and(|c| c.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid {
        return Some(
            t("Instance ID must start with a letter and use only letters, digits, '-', or '_'.")
                .into(),
        );
    }
    if existing.iter().any(|existing| existing == id) {
        return Some(tr!("An instance named '{id}' already exists.", id));
    }
    None
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let step = get(view, "dialog-step").as_u64().unwrap_or(0) as usize;
    let driver = driver(view);
    let environment = view.session.read(cx).environment_label().to_owned();
    let id = instance_id(view, cx);
    let existing = existing_ids(view, cx);
    let id_error = instance_id_error(&id, &existing);
    let attempted = get(view, "dialog-attempted").as_bool() == Some(true);

    let on_step: wizard::OnStep = std::rc::Rc::new(navigate);
    let steps = wizard::steps(
        "add-provider",
        &STEPS.map(t),
        step,
        Some(on_step),
        theme,
        cx,
    );
    let header = wizard::header(
        "Add provider",
        Some(
            div()
                .child(tr!(
                    "Add an account or configure a provider on {}.",
                    _ = environment
                ))
                .into_any_element(),
        ),
        Some(steps),
        theme,
    );

    let body: AnyElement = match step {
        0 => provider_step(view, &driver, theme, window, cx),
        1 => identity_step(
            view,
            &driver,
            &id,
            id_error.filter(|_| attempted),
            theme,
            window,
            cx,
        ),
        _ => config_step(view, &driver, theme, window, cx),
    };
    let saving = view.scratch.contains_key("dialog-saving");
    let mut buttons: Vec<AnyElement> = Vec::new();
    buttons.push(if step == 0 {
        wizard::muted_button("add-provider-cancel", t("Cancel"), theme)
            .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            .into_any_element()
    } else {
        widgets::outline_button("add-provider-back", None, t("Back"), false, theme)
            .on_click(cx.listener(move |this, _, _, cx| {
                set(this, "dialog-step", Value::from(step.saturating_sub(1)));
                cx.notify();
            }))
            .into_any_element()
    });
    if step == 0 && driver == "codex" {
        buttons.push(
            widgets::outline_button(
                "add-provider-manual",
                None,
                t("Configure manually"),
                false,
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| navigate(this, 1, cx)))
            .into_any_element(),
        );
        buttons.push(
            wizard::primary_button(
                "add-provider-sign-in",
                if saving {
                    t("Adding...")
                } else {
                    t("Sign in to Codex")
                },
                saving,
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| save(this, cx)))
            .into_any_element(),
        );
    } else if step < 2 {
        buttons.push(
            wizard::primary_button(
                "add-provider-next",
                crate::i18n::meaning(0x77b5_f98f_1f9a_4ca7, "Next"),
                false,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| navigate(this, step + 1, cx)))
            .into_any_element(),
        );
    } else {
        buttons.push(
            wizard::primary_button(
                "add-provider-save",
                if saving {
                    t("Adding...")
                } else {
                    t("Add instance")
                },
                saving,
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| save(this, cx)))
            .into_any_element(),
        );
    }
    wizard::card(
        "add-provider-dialog",
        768.,
        vec![
            header,
            wizard::panel("add-provider", body, theme),
            wizard::footer(buttons),
        ],
        theme,
        cx,
    )
}

/// `resolveWizardNavigation`: leaving Identity forward needs a valid instance ID.
fn navigate(view: &mut SettingsView, target: usize, cx: &mut Context<SettingsView>) {
    let current = get(view, "dialog-step").as_u64().unwrap_or(0) as usize;
    let target = target.min(2);
    let error = instance_id_error(&instance_id(view, cx), &existing_ids(view, cx));
    if current <= 1 && target > 1 && error.is_some() {
        set(view, "dialog-attempted", Value::Bool(true));
        set(view, "dialog-step", Value::from(1));
    } else {
        set(view, "dialog-step", Value::from(target));
    }
    cx.notify();
}

fn save(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    if view.scratch.contains_key("dialog-saving") {
        return;
    }
    set(view, "dialog-attempted", Value::Bool(true));
    let driver = driver(view);
    let id = instance_id(view, cx);
    if instance_id_error(&id, &existing_ids(view, cx)).is_some() {
        set(view, "dialog-step", Value::from(1));
        cx.notify();
        return;
    }
    let label = label(view, cx);
    let mut config = get(view, &format!("dialog-config:{driver}"));
    if !config.is_object() {
        config = json!({});
    }
    if driver == "codex" {
        config["setupMode"] = Value::from("existing");
    }
    let mut instance = json!({ "driver": driver, "enabled": true });
    if !label.trim().is_empty() {
        instance["displayName"] = Value::from(label.trim());
    }
    if let Some(accent) = get(view, &format!("dialog-accent:{driver}"))
        .as_str()
        .filter(|accent| !accent.is_empty())
    {
        instance["accentColor"] = Value::from(accent);
    }
    if config.as_object().is_some_and(|config| !config.is_empty()) {
        instance["config"] = config;
    }
    set(view, "dialog-saving", Value::Bool(true));
    let weak = cx.entity().downgrade();
    let label_for_toast = super::providers::driver_label(&driver);
    view.session.update(cx, |session, cx| {
        session.rpc(
            "server.updateSettings",
            json!({ "patch": {}, "providerInstanceMutation": {
                "operation": "create", "instanceId": id, "instance": instance,
            } }),
            cx,
            move |_, result, cx| {
                let _ = weak.update(cx, |view, cx| {
                    view.scratch.remove("dialog-saving");
                    match result {
                        Err(error) => crate::toast::show(
                            crate::toast::Toast::new(
                                crate::toast::Kind::Error,
                                t("Could not add provider instance"),
                            )
                            .description(error),
                            cx,
                        ),
                        Ok(_) => {
                            view.selected_provider = Some(id.clone());
                            crate::toast::show(
                                crate::toast::Toast::new(
                                    crate::toast::Kind::Success,
                                    t("Provider instance added"),
                                )
                                .description(tr!(
                                    "{provider} instance '{instanceId}' was added.",
                                    provider = label_for_toast,
                                    instanceId = id
                                )),
                                cx,
                            );
                            wizard::close(view, cx);
                        }
                    }
                    cx.notify();
                });
            },
        );
    });
    cx.notify();
}

fn option_grid(
    view: &mut SettingsView,
    drivers: &[&str],
    selected: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let dark = theme.is_dark();
    let ring = if dark {
        gpui_kit::white().opacity(0.05)
    } else {
        gpui_kit::black().opacity(0.05)
    };
    let cells: Vec<AnyElement> = drivers
        .iter()
        .map(|driver| {
            let checked = *driver == selected;
            let label = super::providers::driver_label(driver);
            let badge = (*driver == "kiro").then(|| {
                widgets::badge(
                    "Early Access",
                    theme.warning_foreground,
                    widgets::fade(theme.warning, if theme.is_dark() { 0.16 } else { 0.08 }),
                )
            });
            let hover = if dark {
                gpui_kit::white().opacity(0.05)
            } else {
                theme.muted
            };
            let pick = (*driver).to_owned();
            div()
                .id(SharedString::from(format!("add-provider-{driver}")))
                .flex()
                .items_center()
                .gap_3()
                .px_3()
                .py_3()
                .rounded(dp(8.))
                .cursor_pointer()
                .map(|cell| {
                    if checked {
                        cell.bg(widgets::fade(theme.primary, if dark { 0.15 } else { 0.08 }))
                            .border_2()
                            .border_color(theme.primary)
                            .px(dp(10.))
                            .py(dp(10.))
                    } else {
                        cell.bg(if dark {
                            gpui_kit::white().opacity(0.03)
                        } else {
                            theme.card
                        })
                        // `ring-1` lies outside the box.
                        .m(px(-1.))
                        .border_1()
                        .border_color(ring)
                        .hover(move |style| style.bg(hover))
                    }
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    set(this, "dialog-driver", Value::from(pick.clone()));
                    this.scratch.remove("dialog-attempted");
                    cx.notify();
                }))
                .child(crate::ui::driver_icon(driver, dp(16.), theme))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(label),
                )
                .when(checked, |cell| {
                    cell.child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_center()
                            .size(dp(20.))
                            .rounded_full()
                            .bg(theme.primary)
                            .child(icon("check", dp(14.), theme.primary_foreground)),
                    )
                })
                .children(badge)
                .into_any_element()
        })
        .collect();
    let _ = view;
    let mut grid = div().flex().flex_col().gap_3();
    let mut cells = cells.into_iter();
    while let Some(first) = cells.next() {
        let second = cells.next();
        grid = grid.child(
            div()
                .flex()
                .gap_3()
                .child(div().flex_1().min_w_0().child(first))
                .child(div().flex_1().min_w_0().children(second)),
        );
    }
    grid.into_any_element()
}

fn provider_step(
    view: &mut SettingsView,
    driver: &str,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let more = get(view, "dialog-more").as_bool() == Some(true);
    let ghost = |id: &'static str, label: &str, trailing: Option<&'static str>| {
        let hover = theme.accent;
        let foreground = theme.foreground;
        div()
            .id(id)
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
            .child(label.to_owned())
            .children(trailing.map(|name| icon(name, dp(14.), theme.muted_foreground)))
    };
    let mut column = div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(t("Provider")),
        )
        .child(option_grid(view, &FEATURED, driver, theme, cx));
    if driver == "codex" {
        column = column.child(
            div().flex().child(
                ghost(
                    "add-provider-chatgpt",
                    t("Connect a ChatGPT account instead"),
                    None,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    set(this, "dialog-driver", Value::from("codex"));
                    save(this, cx);
                })),
            ),
        );
    }
    column = column.child(
        div().flex().child(
            ghost(
                "add-provider-more",
                if more { t("Show less") } else { t("Show more") },
                Some(if more { "chevron-up" } else { "chevron-down" }),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                set(this, "dialog-more", Value::Bool(!more));
                cx.notify();
            })),
        ),
    );
    if more {
        let registry_key = "dialog-acp-registry";
        if !view.data.contains_key(registry_key) {
            view.reload(
                registry_key,
                "server.listAcpRegistryProviders",
                json!({}),
                cx,
            );
        }
        let search = view.wide_text_field(
            "dialog-acp-search",
            "",
            t("Search agents…"),
            false,
            false,
            window,
            cx,
            |_, _, cx| cx.notify(),
        );
        let registry: AnyElement = match view.loaded(registry_key) {
            Some(Load::Failed(_)) => div()
                .px_4()
                .py_3()
                .rounded(dp(8.))
                .border_1()
                .border_color(widgets::fade(theme.destructive, 0.32))
                .bg(widgets::fade(theme.destructive, 0.08))
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.error_foreground)
                .child(t("The environment request failed."))
                .into_any_element(),
            Some(Load::Ready(value)) => {
                let query = view
                    .inputs
                    .get("dialog-acp-search")
                    .map(|input| input.read(cx).value().to_lowercase())
                    .unwrap_or_default();
                let agents: Vec<Value> = value["agents"]
                    .as_array()
                    .or(value.as_array())
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|agent| {
                        query.is_empty()
                            || agent["name"]
                                .as_str()
                                .unwrap_or_default()
                                .to_lowercase()
                                .contains(&query)
                    })
                    .collect();
                div()
                    .flex()
                    .flex_col()
                    .children(agents.iter().take(20).map(|agent| {
                        div()
                            .px_2()
                            .py(dp(6.))
                            .text_sm()
                            .text_color(theme.foreground)
                            .child(agent["name"].as_str().unwrap_or_default().to_owned())
                    }))
                    .into_any_element()
            }
            _ => div().into_any_element(),
        };
        let local = widgets::outline_button(
            "add-provider-local-acp",
            None,
            t("Local ACP command"),
            false,
            theme,
        );
        column = column.child(
            div()
                .flex()
                .flex_col()
                .gap_4()
                .pt_4()
                .child(option_grid(view, &MORE, driver, theme, cx))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(
                            div()
                                .flex_1()
                                .h(px(1.))
                                .bg(widgets::fade(theme.border, 0.7)),
                        )
                        .child(t("Or choose from ACP Registry"))
                        .child(
                            div()
                                .flex_1()
                                .h(px(1.))
                                .bg(widgets::fade(theme.border, 0.7)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().flex_1().min_w_0().child(search))
                        .child(wizard::muted_button(
                            "add-provider-manual-acp",
                            t("Enter manually"),
                            theme,
                        ))
                        .child(local),
                )
                .child(registry),
        );
    }
    column.into_any_element()
}

fn identity_step(
    view: &mut SettingsView,
    driver: &str,
    id: &str,
    error: Option<String>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let label_key = format!("dialog-label:{driver}");
    let label_now = label(view, cx);
    let label_field = view.wide_text_field(
        &format!("dialog-label-{driver}"),
        &label_now,
        t("e.g. Work"),
        false,
        false,
        window,
        cx,
        move |this, text, cx| {
            set(this, &label_key, Value::from(text));
            cx.notify();
        },
    );
    let id_key = format!("dialog-id:{driver}");
    let id_field = view.wide_text_field(
        &format!("dialog-instance-id-{driver}"),
        id,
        &format!("{driver}_work"),
        false,
        false,
        window,
        cx,
        move |this, text, cx| {
            set(this, &id_key, Value::from(text));
            cx.notify();
        },
    );
    let accent_key = format!("dialog-accent:{driver}");
    let accent = get(view, &accent_key)
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let picker = super::color_picker::accent_button(
        view,
        "dialog-accent",
        &label_now,
        &accent,
        move |this, color, cx| {
            set(this, &accent_key, Value::from(color));
            cx.notify();
        },
        theme,
        window,
        cx,
    );
    let mut id_row = Row::new(t("Instance ID"))
        .description(t("Letters, digits, '-', or '_'."))
        .control(div().w(dp(224.)).child(id_field));
    if let Some(error) = error {
        id_row.status = Some(
            div()
                .text_color(theme.destructive)
                .child(error)
                .into_any_element(),
        );
    }
    div()
        .flex()
        .flex_col()
        .mx(dp(-16.))
        .child(
            Row::new(t("Label"))
                .description(t("Shown in the provider list."))
                .control(div().w(dp(224.)).child(label_field))
                .render(theme),
        )
        .child(id_row.render(theme))
        .child(
            Row::new(t("Accent color"))
                .description(t("Optional marker shown in the picker."))
                .control(picker)
                .render(theme),
        )
        .into_any_element()
}

fn config_step(
    view: &mut SettingsView,
    driver: &str,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let fields = super::providers::fields_of(driver);
    if fields.is_empty() {
        return div()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(t(
                "This driver has no required configuration. You can add the instance now.",
            ))
            .into_any_element();
    }
    let config_key = format!("dialog-config:{driver}");
    let config = get(view, &config_key);
    let rows: Vec<AnyElement> = fields
        .iter()
        .map(|field| {
            super::providers::field_row(
                view,
                &format!("dialog-{driver}"),
                &config,
                field,
                false,
                {
                    let config_key = config_key.clone();
                    move |this: &mut SettingsView, next: Value, cx: &mut Context<SettingsView>| {
                        set(this, &config_key, next);
                        cx.notify();
                    }
                },
                theme,
                window,
                cx,
            )
        })
        .collect();
    div()
        .flex()
        .flex_col()
        .mx(dp(-16.))
        .children(rows)
        .into_any_element()
}
