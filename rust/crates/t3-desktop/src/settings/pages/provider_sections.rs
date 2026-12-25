//! The Providers page below the instance card: Usage providers (`UsageProviderSettings`),
//! Text generators (`TextGeneratorsSettings`) and Advanced (health check interval, compact idle
//! threads).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets::{self, Row};
use crate::theme::Theme;
use crate::ui::Tipped as _;
use crate::ui::icon;

const CLI_PROXY_NAME: &str = "CLIProxyAPI";

/// `PRESET_SETTINGS[profile].providerHealthRefreshInterval`, in seconds.
fn preset_health_seconds(profile: &str) -> i64 {
    match profile {
        "performance" => 60,
        "battery-saver" => 900,
        _ => 300,
    }
}

/// Every interval the shared policy resolves, per preset (`PRESET_SETTINGS`), in ms / bools.
fn preset(profile: &str) -> Value {
    match profile {
        "performance" => json!({
            "automaticGitFetchInterval": 15_000, "providerHealthRefreshInterval": 60_000,
            "hostPowerMonitorActiveInterval": 30_000, "hostPowerMonitorIdleInterval": 120_000,
            "pauseWhenHostLocked": true, "pauseWhenHostLowPower": false,
            "pauseWhenClientLowPower": false, "pauseWhenOnBattery": false,
        }),
        "battery-saver" => json!({
            "automaticGitFetchInterval": 0, "providerHealthRefreshInterval": 900_000,
            "hostPowerMonitorActiveInterval": 60_000, "hostPowerMonitorIdleInterval": 600_000,
            "pauseWhenHostLocked": true, "pauseWhenHostLowPower": true,
            "pauseWhenClientLowPower": true, "pauseWhenOnBattery": true,
        }),
        _ => json!({
            "automaticGitFetchInterval": 30_000, "providerHealthRefreshInterval": 300_000,
            "hostPowerMonitorActiveInterval": 30_000, "hostPowerMonitorIdleInterval": 300_000,
            "pauseWhenHostLocked": true, "pauseWhenHostLowPower": true,
            "pauseWhenClientLowPower": true, "pauseWhenOnBattery": false,
        }),
    }
}

/// `getBackgroundActivityBaseProfile`.
fn base_profile(activity: &Value) -> String {
    match activity["profile"].as_str() {
        Some("custom") => activity["baseProfile"]
            .as_str()
            .unwrap_or("balanced")
            .to_owned(),
        Some(profile) => profile.to_owned(),
        None => "balanced".into(),
    }
}

/// `resolveBackgroundActivitySettings`: the preset with the custom overrides on top.
fn resolved(activity: &Value) -> Value {
    let mut resolved = preset(&base_profile(activity));
    if activity["profile"].as_str() == Some("custom")
        && let Some(overrides) = activity["overrides"].as_object()
    {
        for (key, value) in overrides {
            resolved[key] = value.clone();
        }
    }
    resolved
}

/// `backgroundActivityOverrideSettings`: a custom profile holding every resolved value.
fn override_patch(activity: &Value, key: &str, value: Option<Value>) -> Value {
    let mut overrides = resolved(activity);
    match value {
        Some(value) => overrides[key] = value,
        None => {
            if let Some(map) = overrides.as_object_mut() {
                map.remove(key);
            }
        }
    }
    json!({ "backgroundActivity": {
        "schemaVersion": 1,
        "profile": "custom",
        "baseProfile": base_profile(activity),
        "overrides": overrides,
    } })
}

pub fn render(
    view: &mut SettingsView,
    settings: &Value,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    vec![
        usage_providers(view, settings, theme, cx),
        text_generators(view, settings, theme, cx),
        advanced(view, settings, theme, window, cx),
    ]
}

fn usage_providers(
    view: &mut SettingsView,
    settings: &Value,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let entries: Vec<(String, Value)> = settings["usageLimitSources"]
        .as_object()
        .map(|sources| {
            sources
                .iter()
                .filter(|(_, source)| !source.is_null())
                .map(|(id, source)| (id.clone(), source.clone()))
                .collect()
        })
        .unwrap_or_default();
    let actions = div()
        .flex()
        .gap_2()
        .child(
            widgets::outline_button("usage-add-hub", Some("plus"), t("Add hub"), true, theme)
                .on_click(cx.listener(|this, _, _, cx| {
                    super::wizard::open(this, "usage-source:cliproxy", cx);
                })),
        )
        .child(
            widgets::outline_button(
                "usage-add-http",
                Some("plus"),
                t("Add HTTP source"),
                true,
                theme,
            )
            .on_click(
                cx.listener(|this, _, _, cx| super::wizard::open(this, "usage-source:http", cx)),
            ),
        );
    let rows: Vec<AnyElement> = if entries.is_empty() {
        vec![Row::new(t("No usage sources configured.")).render(theme)]
    } else {
        entries
            .into_iter()
            .map(|(id, source)| {
                let url = source["url"].as_str().unwrap_or_default().to_owned();
                let label = source["label"]
                    .as_str()
                    .map(str::trim)
                    .filter(|label| !label.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| url.clone());
                let kind = if source["kind"].as_str() == Some("http") {
                    t("HTTP quota source")
                } else {
                    CLI_PROXY_NAME
                };
                let mut description = if source["enabled"].as_bool() == Some(false) {
                    tr!("{name} · Disabled", name = kind)
                } else {
                    kind.to_owned()
                };
                if label != url {
                    description.push_str(&format!(" · {url}"));
                }
                let remove_label = label.clone();
                Row::new(label)
                    .description(description)
                    .control(
                        widgets::ghost_button(
                            SharedString::from(format!("usage-remove-{id}")),
                            None,
                            Some(t("Remove").into()),
                            24.,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let id = id.clone();
                            this.confirm(
                                tr!("Remove {}?", _ = remove_label),
                                t("The saved connection and its credentials are removed from this environment."),
                                move |this, cx| {
                                    this.update_machines(
                                        json!({ "usageLimitSources": { id.clone(): null } }),
                                        cx,
                                    );
                                },
                                cx,
                            );
                        })),
                    )
                    .render(theme)
            })
            .collect()
    };
    let _ = view;
    widgets::section(
        "usage-providers",
        t("Usage providers"),
        Some(actions.into_any_element()),
        None,
        widgets::group(rows, theme),
        theme,
    )
    .into_any_element()
}

/// `ProviderInstanceIcon` for a generator: the service's mark, or a custom endpoint's initials
/// tile with the OpenAI protocol badge.
fn generator_icon(config: &Value, name: &str, theme: &Theme) -> AnyElement {
    let brand = super::dialogs::generator_brand(
        config["kind"].as_str().unwrap_or_default(),
        config["baseUrl"].as_str().unwrap_or_default(),
    );
    match super::dialogs::brand_mark(brand, theme) {
        Some(mark) => mark,
        _ => div()
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(20.))
            .rounded(dp(6.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.card)
            .text_size(dp(8.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.foreground)
            .child(super::providers::initials(name))
            .child(
                div()
                    .absolute()
                    .right(dp(-5.))
                    .bottom(dp(-5.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(dp(12.))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.card)
                    .bg(theme.card)
                    .child(crate::ui::driver_icon("openai", dp(8.), theme)),
            )
            .into_any_element(),
    }
}

fn text_generators(
    view: &mut SettingsView,
    settings: &Value,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let generators: Vec<(String, Value)> = settings["textGenerators"]
        .as_object()
        .map(|generators| {
            generators
                .iter()
                .filter(|(_, config)| config.is_object())
                .map(|(id, config)| (id.clone(), config.clone()))
                .collect()
        })
        .unwrap_or_default();
    let accepts_updates = view.capability("textGeneratorUpdates", cx);
    let mut rows: Vec<AnyElement> = Vec::new();
    if generators.is_empty() {
        rows.push(
            Row::new(t("No text generators yet"))
                .description(t("Add a model API to write thread titles, commit messages, and other short text without starting a coding agent."))
                .render(theme),
        );
    }
    for (id, config) in generators {
        let name = super::dialogs::generator_name(&config);
        let enabled = config["enabled"].as_bool() == Some(true);
        let url = config["baseUrl"]
            .as_str()
            .unwrap_or_default()
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .to_owned();
        let menu_id = SharedString::from(format!("text-generator-{id}-menu"));
        let open = view.open_menu.as_ref() == Some(&menu_id);
        let hover = theme.accent;
        let menu_button = div()
            .id(menu_id.clone())
            .flex()
            .items_center()
            .justify_center()
            .size(dp(28.))
            .rounded(crate::theme::radius())
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(icon("ellipsis-vertical", dp(16.), theme.muted_foreground))
            .on_click(cx.listener({
                let menu_id = menu_id.clone();
                move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
            }));
        let menu = open.then(|| {
            let item = |suffix: &str, label: &str, destructive: bool, disabled: bool| {
                let hover = if destructive {
                    widgets::fade(theme.destructive, 0.1)
                } else {
                    theme.accent
                };
                div()
                    .id(SharedString::from(format!("text-generator-{id}-{suffix}")))
                    .flex()
                    .items_center()
                    .h(dp(32.))
                    .px_2()
                    .rounded(dp(6.))
                    .text_sm()
                    .text_color(if destructive {
                        theme.error_foreground
                    } else {
                        theme.foreground
                    })
                    .when(disabled, |item| item.opacity(0.64))
                    .when(!disabled, |item| {
                        item.cursor_pointer().hover(move |style| style.bg(hover))
                    })
                    .child(label.to_owned())
            };
            let remove_id = id.clone();
            let remove_name = name.clone();
            let environment = view
                .session
                .read(cx)
                .environment_label()
                .to_owned();
            let edit_id = id.clone();
            let models_id = id.clone();
            let content = div()
                .flex()
                .flex_col()
                .min_w(dp(128.))
                .child(item("edit", crate::i18n::meaning(0xb0d6_a54d_a63a_a886, "Edit"), false, false).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.open_menu = None;
                        this.scratch
                            .insert("dialog-generator".into(), Value::from(edit_id.clone()));
                        super::wizard::open(this, "text-generator", cx);
                    },
                )))
                .child(
                    item("models", t("Show models"), false, !enabled).when(enabled, |item| {
                        item.on_click(cx.listener(move |this, _, _, cx| {
                            this.open_menu = None;
                            this.scratch
                                .insert("dialog-generator".into(), Value::from(models_id.clone()));
                            super::wizard::open(this, "text-generator-models", cx);
                        }))
                    }),
                )
                .child(item("remove", t("Remove"), true, false).on_click(cx.listener(
                    move |this, _, _, cx| {
                        this.open_menu = None;
                        let id = remove_id.clone();
                        this.confirm(
                            tr!("Remove {}?", _ = remove_name),
                            tr!("This deletes the API key stored on {}. Anything set to use this generator falls back to the text generation model.", _ = environment),
                            move |this, cx| {
                                this.update_machines(
                                    json!({ "textGenerators": { id.clone(): null } }),
                                    cx,
                                );
                            },
                            cx,
                        );
                    },
                )));
            super::providers::popover(
                format!("text-generator-{id}-popup"),
                32.,
                true,
                div().p_1().child(content),
                theme,
                cx,
            )
        });
        let switch = view.switch(
            &format!("text-generator-{id}"),
            enabled,
            {
                let id = id.clone();
                let config = config.clone();
                move |this, cx| {
                    let mut next = config.clone();
                    next["enabled"] = Value::Bool(!enabled);
                    let entry = if accepts_updates {
                        json!({ "update": next })
                    } else {
                        next
                    };
                    this.update_machines(json!({ "textGenerators": { id.clone(): entry } }), cx);
                }
            },
            theme,
            cx,
        );
        rows.push(
            Row::new(name.clone())
                // An `inline-flex` title sits on the h3's baseline: 2px down, 22px tall.
                .title_element(
                    div()
                        .flex()
                        .items_center()
                        .gap(dp(10.))
                        .pt(dp(2.))
                        .child(generator_icon(&config, &name, theme))
                        .child(name.clone()),
                )
                .description_element(
                    div()
                        .pl(dp(30.))
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(format!("{}{url}", if enabled { "" } else { t("Off · ") })),
                )
                .control(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().relative().child(menu_button).children(menu))
                        .child(switch),
                )
                .render(theme),
        );
    }
    widgets::section(
        "text-generators",
        t("Text generators"),
        Some(
            widgets::outline_button(
                "text-generator-add",
                Some("plus"),
                t("Add generator"),
                true,
                theme,
            )
            .on_click(cx.listener(|this, _, _, cx| {
                this.scratch.remove("dialog-generator");
                super::wizard::open(this, "text-generator", cx);
            }))
            .into_any_element(),
        ),
        None,
        widgets::group(rows, theme),
        theme,
    )
    .into_any_element()
}

fn advanced(
    view: &mut SettingsView,
    settings: &Value,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let activity = settings["backgroundActivity"].clone();
    let seconds = resolved(&activity)["providerHealthRefreshInterval"]
        .as_i64()
        .unwrap_or(300_000)
        / 1000;
    let default = preset_health_seconds(&base_profile(&activity));
    let reset = (seconds != default).then(|| {
        let activity = activity.clone();
        widgets::reset_button("provider-health-reset", theme)
            .tip(t("Reset to default"))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.update_server(
                    override_patch(&activity, "providerHealthRefreshInterval", None),
                    cx,
                );
            }))
            .into_any_element()
    });
    let locked = |view: &SettingsView, key: &str, marks: Option<AnyElement>, cx: &gpui_kit::App| {
        let locked = view.lock(key, cx);
        crate::settings::lock::Saved {
            marks: marks.filter(|_| locked.is_none()),
            locked,
        }
    };
    let reset = locked(view, "backgroundActivity", reset, cx);
    let stepper = view.number_stepper("provider-health-interval", seconds, 0, 30, window, cx, {
        let activity = activity.clone();
        move |this, next, cx| {
            this.update_server(
                override_patch(
                    &activity,
                    "providerHealthRefreshInterval",
                    Some(Value::from(next * 1000)),
                ),
                cx,
            );
        }
    });
    let info = div()
        .id("provider-health-info")
        .flex()
        .items_center()
        .justify_center()
        .size(dp(16.))
        .child(icon("info", dp(14.), theme.muted_foreground))
        .tip(
            t("This interval is configured here, then the shared Background activity policy decides whether provider probes may run when the timer fires. Custom intervals appear as Advanced in Maintenance settings."),
        );
    let health = Row::new(crate::settings::title("provider-health-check-interval"))
        .title_element(
            div()
                .flex()
                .items_center()
                .gap(dp(6.))
                .child(crate::settings::title("provider-health-check-interval"))
                .child(info),
        )
        .description(t(
            "Refresh provider status, versions, and models in the background. Set to 0 to disable.",
        ))
        .reset(reset)
        .control(
            div().flex().items_center().gap_2().child(stepper).child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(crate::i18n::counted(
                        usize::try_from(seconds).unwrap_or_default(),
                        "second",
                        "seconds",
                    )),
            ),
        )
        .render(theme);
    // `globalIdleCompaction`: the explicit mode, else the legacy switch.
    let mode = settings["idleCompaction"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if settings["compactIdleThreads"].as_bool() == Some(true) {
                "beforeCacheExpires".into()
            } else {
                "onReturn".into()
            }
        });
    let compact_reset = (mode != "onReturn").then(|| {
        widgets::reset_button("compact-idle-reset", theme)
            .tip(t("Reset to default"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.update_server(json!({ "idleCompaction": "onReturn" }), cx);
            }))
            .into_any_element()
    });
    let compact_reset = locked(view, "idleCompaction", compact_reset, cx);
    let compact = Row::new(crate::settings::title("compact-idle-threads"))
        .description(t("When to compact an idle Claude thread over 200,000 tokens: after you return, just before its prompt cache expires, or never. Each Claude provider can override this."))
        .reset(compact_reset)
        .control(view.select(
            "compact-idle-threads",
            &Value::from(mode),
            super::choices(&[
                ("onReturn", t("When you return")),
                ("beforeCacheExpires", t("Before the cache expires (beta)")),
                ("off", t("Never")),
            ]),
            224.,
            theme,
            cx,
            |this, value, cx| this.update_server(json!({ "idleCompaction": value }), cx),
        ))
        .render(theme);
    crate::settings::page_section(
        "providers-advanced",
        t("Advanced"),
        vec![health, compact],
        theme,
    )
}
