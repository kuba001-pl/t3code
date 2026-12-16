//! `ProviderSettingsPanel`: the environment's provider instances (list) and the selected one's
//! basics (status, display name, usage access, the environment it runs on).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::config::{ProviderStatus, ServerProvider};

use crate::settings::SettingsView;
use crate::settings::widgets::{self, Row};
use crate::theme::Theme;

/// `PROVIDER_DISPLAY_NAMES` for the drivers the server lists.
fn driver_label(driver: &str) -> &str {
    match driver {
        "codex" => "Codex",
        "claudeAgent" => "Claude",
        "cursor" => "Cursor",
        "grok" => "Grok Build",
        "fx" => "fx",
        "opencode" => "OpenCode",
        "antigravity" => "Antigravity",
        "kiro" => "Kiro",
        "muse" => "Muse Code",
        "pi" => "Pi",
        other => other,
    }
}

fn name(provider: &ServerProvider) -> String {
    provider
        .display_name
        .clone()
        .unwrap_or_else(|| driver_label(&provider.driver).to_owned())
}

/// `providerStatusLabel`.
fn status_label(provider: &ServerProvider) -> &'static str {
    if !provider.enabled {
        return "Disabled";
    }
    if !provider.installed {
        return "Not installed";
    }
    match provider.status {
        ProviderStatus::Ready => "Available",
        ProviderStatus::Warning => "Needs attention",
        ProviderStatus::Error => "Unavailable",
        ProviderStatus::Disabled => "Disabled",
    }
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let session = view.session.read(cx);
    // `sortProviderInstances`: built-in drivers in the picker's order, then the rest.
    const ORDER: [&str; 10] = [
        "codex",
        "claudeAgent",
        "grok",
        "fx",
        "opencode",
        "antigravity",
        "kiro",
        "muse",
        "pi",
        "cursor",
    ];
    let mut providers: Vec<ServerProvider> = session.providers.clone();
    providers.sort_by_key(|provider| {
        ORDER
            .iter()
            .position(|driver| *driver == provider.driver)
            .unwrap_or(ORDER.len())
    });
    let instances = session.server_settings["providerInstances"].clone();
    let checked = providers
        .iter()
        .map(|provider| provider.checked_at.clone())
        .max();
    let now = crate::time::now();
    let selected_id = view
        .selected_provider
        .clone()
        .filter(|id| {
            providers
                .iter()
                .any(|provider| *provider.instance_id == *id)
        })
        .or_else(|| {
            providers
                .first()
                .map(|provider| provider.instance_id.clone())
        });

    let mut list: Vec<AnyElement> = Vec::new();
    for provider in &providers {
        let id = provider.instance_id.clone();
        let selected = selected_id.as_deref() == Some(id.as_str());
        let enabled = provider.enabled;
        let instance = instances[&id].clone();
        let toggle_id = id.clone();
        let hover = theme.accent;
        let select_id = id.clone();
        list.push(
            div()
                .id(SharedString::from(format!("provider-{id}")))
                .flex()
                .flex_none()
                .items_center()
                .gap_3()
                .h(px(72.))
                .pl(px(18.))
                .pr_4()
                .border_b_1()
                .border_color(widgets::fade(theme.border, 0.5))
                .cursor_pointer()
                .when(selected, |row| {
                    row.bg(widgets::fade(
                        gpui_kit::rgb(0xee_ee_ee).into(),
                        if theme.is_dark() { 0.059 } else { 0.5 },
                    ))
                })
                .when(!selected, |row| row.hover(move |style| style.bg(hover)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.selected_provider = Some(select_id.clone());
                    cx.notify();
                }))
                .child(crate::ui::provider_icon(
                    &id,
                    view.session.read(cx),
                    px(16.),
                    theme,
                ))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(px(20.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(name(provider)),
                                )
                                .children(provider.version.clone().filter(|_| enabled).map(
                                    |version| {
                                        div()
                                            .text_xs()
                                            .font_family(crate::assets::MONO_FONT)
                                            .text_color(theme.muted_foreground)
                                            .child(format!("v{}", version.trim_start_matches('v')))
                                    },
                                )),
                        )
                        .child(
                            div()
                                .text_xs()
                                .line_height(px(18.))
                                .text_color(widgets::fade(theme.muted_foreground, 0.8))
                                .child(status_label(provider)),
                        ),
                )
                .child(view.switch(
                    &format!("provider-enable-{id}"),
                    enabled,
                    move |this, cx| {
                        let mut instance = if instance.is_object() {
                            instance.clone()
                        } else {
                            json!({})
                        };
                        instance["enabled"] = Value::Bool(!enabled);
                        if instance.get("driver").is_none() {
                            instance["driver"] = Value::from(toggle_id.clone());
                        }
                        let payload = json!({
                            "patch": {},
                            "providerInstanceMutation": {
                                "operation": "upsert",
                                "instanceId": toggle_id,
                                "instance": instance,
                            },
                        });
                        this.session.update(cx, |session, cx| {
                            session.rpc("server.updateSettings", payload, cx, |_, result, cx| {
                                if let Err(error) = result {
                                    crate::toast::show(
                                        crate::toast::Toast::new(
                                            crate::toast::Kind::Error,
                                            "Setting not saved",
                                        )
                                        .description(error),
                                        cx,
                                    );
                                }
                            });
                        });
                    },
                    theme,
                    cx,
                ))
                .into_any_element(),
        );
    }
    let muted = theme.muted_foreground;
    list.push(
        div()
            .flex()
            .items_center()
            .gap_3()
            .h(px(44.))
            .px_4()
            .text_sm()
            .text_color(muted)
            .opacity(0.64)
            .child(crate::ui::icon("plus", px(16.), muted))
            .child("Add provider")
            .into_any_element(),
    );

    let detail = selected_id
        .and_then(|id| {
            providers
                .iter()
                .find(|provider| *provider.instance_id == *id)
        })
        .map(|provider| provider_detail(view, provider, theme, window, cx));

    let refresh = widgets::ghost_button(
        "providers-refresh",
        Some("refresh-cw"),
        Some(
            checked
                .map(|checked| {
                    let ago = crate::time::relative_ago(&checked, now);
                    if ago.contains("now") || ago.is_empty() {
                        "Checked just now".to_owned()
                    } else {
                        format!("Checked {ago}")
                    }
                })
                .unwrap_or_else(|| "Checked unavailable".to_owned())
                .into(),
        ),
        24.,
        theme,
    )
    .text_color(theme.muted_foreground)
    .on_click(cx.listener(|this, _, _, cx| {
        this.session.update(cx, |session, cx| {
            session.rpc("server.refreshProviders", json!({}), cx, |_, _, _| {});
        });
    }));
    let header = div()
        .flex()
        .items_center()
        .justify_between()
        .min_h(px(28.))
        .px_4()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(
                    div()
                        .text_base()
                        .line_height(px(24.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("Providers"),
                )
                .child(
                    widgets::ghost_button("providers-add", Some("plus"), None, 24., theme)
                        .opacity(0.64),
                ),
        )
        .child(refresh);
    let group = div()
        .flex()
        .h(px(622.))
        .rounded(px(12.))
        .border_1()
        .border_color(widgets::fade(theme.border, 0.6))
        .bg(if theme.is_dark() {
            widgets::fade(theme.card, 0.4)
        } else {
            widgets::over(widgets::fade(theme.card, 0.4), theme.background)
        })
        .overflow_hidden()
        .child(
            div()
                .id("providers-list")
                .flex()
                .flex_col()
                .w(px(272.))
                .h_full()
                .flex_none()
                .border_r_1()
                .border_color(widgets::fade(theme.border, 0.5))
                .overflow_y_scroll()
                .children(list),
        )
        .child(
            div()
                .id("provider-detail")
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .h_full()
                .overflow_y_scroll()
                .pt_4()
                .children(detail),
        );
    vec![
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(header)
            .child(group)
            .into_any_element(),
    ]
}

fn provider_detail(
    view: &mut SettingsView,
    provider: &ServerProvider,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = provider.instance_id.clone();
    let instance = view.session.read(cx).server_settings["providerInstances"][&id].clone();
    let display = instance["displayName"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let field = view.text_field(
        &format!("provider-{id}-display-name"),
        &display,
        &name(provider),
        None,
        window,
        cx,
        {
            let id = id.clone();
            let instance = instance.clone();
            move |this, text, cx| {
                let mut next = if instance.is_object() {
                    instance.clone()
                } else {
                    json!({})
                };
                if text.trim().is_empty() {
                    if let Some(object) = next.as_object_mut() {
                        object.remove("displayName");
                    }
                } else {
                    next["displayName"] = Value::from(text.trim());
                }
                save_instance(this, &id, next, cx);
            }
        },
    );
    let usage = instance["usageAccess"].as_bool() == Some(true);
    let status = Row::new("Status")
        .description(status_label(provider))
        .render(theme);
    let display_row = Row::new("Display name")
        .children(div().pt_3().pb_2().child(field))
        .render(theme);
    let usage_row = Row::new("Usage access")
        .description("Reads its session history.")
        .children(div().pt_3().pb_2().child({
            let id = id.clone();
            let instance = instance.clone();
            view.switch(
                &format!("provider-{id}-usage"),
                usage,
                move |this, cx| {
                    let mut next = if instance.is_object() {
                        instance.clone()
                    } else {
                        json!({})
                    };
                    next["usageAccess"] = Value::Bool(!usage);
                    save_instance(this, &id, next, cx);
                },
                theme,
                cx,
            )
        }))
        .render(theme);
    let environment = view
        .session
        .read(cx)
        .environment_label
        .clone()
        .unwrap_or_default();
    let setup = Row::new("Environment")
        .description("Device that runs this provider.")
        .children(
            div().flex().flex_col().gap_2().pt_3().pb_2().child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(crate::ui::icon("monitor", px(14.), theme.muted_foreground))
                    .child(environment),
            ),
        )
        .render(theme);
    let flat = |rows: Vec<AnyElement>| {
        div()
            .flex()
            .flex_col()
            .children(rows.into_iter().enumerate().map(|(index, row)| {
                div()
                    .when(index > 0, |row| {
                        row.border_t_1()
                            .border_color(widgets::fade(theme.border, 0.5))
                    })
                    .child(row)
            }))
    };
    let heading = |text: String, with_icon: bool| {
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_4()
            .min_h(px(28.))
            .text_base()
            .line_height(px(24.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.foreground)
            .when(with_icon, |heading| {
                heading.child(crate::ui::provider_icon(
                    &id,
                    view.session.read(cx),
                    px(16.),
                    theme,
                ))
            })
            .child(text)
    };
    div()
        .flex()
        .flex_col()
        .gap_6()
        .pb_6()
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(heading(name(provider), true))
                .child(flat(vec![status, display_row, usage_row])),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(heading("Setup".into(), false))
                .child(flat(vec![setup])),
        )
        .into_any_element()
}

/// Writes one instance back into the whole `providerInstances` map, so the page shows the
/// others while the server confirms.
fn save_instance(
    view: &mut SettingsView,
    id: &str,
    instance: Value,
    cx: &mut Context<SettingsView>,
) {
    let mut instances = view.session.read(cx).server_settings["providerInstances"].clone();
    if !instances.is_object() {
        instances = json!({});
    }
    instances[id] = instance;
    view.update_server(json!({ "providerInstances": instances }), cx);
}
