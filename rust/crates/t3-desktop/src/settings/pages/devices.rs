//! `DevicesSettingsPanel` (`DeviceIntegrationSettings`, `DeviceSourcesSettings`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div,
};
use serde_json::{Value, json};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView, title};
use crate::theme::Theme;
use crate::ui::icon;

/// `InlineButton` (muted): underlined only on hover.
fn version_link(id: &'static str, label: &str, theme: &Theme) -> impl IntoElement {
    div()
        .id(id)
        .cursor_pointer()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .hover(Styled::underline)
        .child(label.to_owned())
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let enabled = view.bool("enableDeviceSupport", cx);
    let agent = view.bool("enableAgentDeviceAccess", cx);
    // The hub and its sources are the machine's; a project only says whether its agents use them.
    let project = view.in_project();
    // `deviceEnvironment.configure`: the switches change the hub through `device.configure`,
    // which saves the settings and starts or stops it.
    let configure = |input: Value| {
        move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
            let input = input.clone();
            this.session.update(cx, |session, cx| {
                session.rpc("device.configure", input, cx, |_, result, cx| {
                    if let Err(error) = result {
                        crate::toast::show(
                            crate::toast::Toast::new(
                                crate::toast::Kind::Error,
                                t("Device settings not saved on all environments"),
                            )
                            .description(error),
                            cx,
                        );
                    }
                });
            });
        }
    };
    let hub = Row::new(title("device-hub"))
        .description_element(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .child(
                    tr!(
                        "Open simulators and emulators in the Device panel. Hub: {}",
                        _ = ""
                    )
                    .trim_end()
                    .to_owned(),
                )
                .child(version_link(
                    "device-hub-version",
                    t("Version unknown"),
                    theme,
                )),
        )
        .reset(view.reset_for("device-hub", "enableDeviceSupport", theme, cx))
        .control(view.switch(
            "device-hub",
            enabled,
            configure(if enabled {
                json!({ "enabled": false })
            } else {
                json!({ "enabled": true, "onboardingCompleted": true })
            }),
            theme,
            cx,
        ))
        .render(theme);
    let agent_row = Row::new(title("agent-device-access"))
        .description_element(
            div()
                .flex()
                .flex_wrap()
                .gap_1()
                .child(
                    tr!(
                        "New agent sessions can open and drive these devices. agent-device: {}",
                        _ = ""
                    )
                    .trim_end()
                    .to_owned(),
                )
                .child(version_link(
                    "agent-device-version",
                    t("Version unknown"),
                    theme,
                )),
        )
        .reset(view.reset_for("agent-device-access", "enableAgentDeviceAccess", theme, cx))
        .control(if project {
            let set = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
                this.update(vec![("enableAgentDeviceAccess", (!agent).into())], cx);
            };
            view.switch("agent-device-access", agent, set, theme, cx)
        } else if enabled {
            view.switch(
                "agent-device-access",
                agent,
                configure(json!({ "agentAccessEnabled": !agent })),
                theme,
                cx,
            )
        } else {
            widgets::switch("agent-device-access-switch", agent, true, theme).into_any_element()
        })
        .render(theme);
    let devices =
        crate::settings::page_section("devices", t("Devices"), vec![hub, agent_row], theme);

    let state = match view.loaded("device-state") {
        Some(Load::Ready(value)) => value.clone(),
        _ => Value::Null,
    };
    let supports_eas = state["supportsEasHosts"].as_bool() == Some(true);
    let menu_id = SharedString::from("device-add-source");
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let add = add_source_button(menu_id.clone(), theme).on_click(cx.listener({
        let menu_id = menu_id.clone();
        move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
    }));
    let popup = open.then(|| {
        deferred(
            div().absolute().top(dp(32.)).right_0().child(
                crate::menu::surface(theme)
                    .id("device-add-source-popup")
                    .min_w(dp(160.))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .child(
                        widgets::menu_item(
                            "device-add-ssh",
                            None,
                            t("Machine over SSH"),
                            false,
                            false,
                            theme,
                        )
                        .h(dp(28.))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.open_menu = None;
                            open_ssh_editor(this, None, cx);
                        })),
                    )
                    .when(supports_eas, |menu| {
                        menu.child(
                            widgets::menu_item(
                                "device-add-eas",
                                None,
                                t("Expo Simulators"),
                                false,
                                false,
                                theme,
                            )
                            .h(dp(28.))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_menu = None;
                                open_eas_editor(this, None, cx);
                            })),
                        )
                    }),
            ),
        )
        .with_priority(1)
    });
    let mut cards = vec![source_row(
        t("Local simulators"),
        None,
        t("Simulators and emulators installed on this environment's machine."),
        platform_icons(&state, theme),
        theme,
    )];
    let ssh_hosts = view
        .value("deviceHosts", cx)
        .as_array()
        .cloned()
        .unwrap_or_default();
    for host in ssh_hosts {
        let id = host["id"].as_str().unwrap_or_default().to_owned();
        let label = host["label"].as_str().unwrap_or_default().to_owned();
        let edit_host = host.clone();
        let test_host = host.clone();
        let remove_host = host.clone();
        let actions = row_actions(
            view,
            &format!("ssh-{id}"),
            theme,
            cx,
            move |this, cx| open_ssh_editor(this, Some(&edit_host), cx),
            Some((
                t("Test connection"),
                std::rc::Rc::new(
                    move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
                        test_saved_host(this, test_host.clone(), cx);
                    },
                ) as Action,
            )),
            move |this, cx| {
                save_ssh_hosts(this, &remove_host, true, None, cx);
            },
        );
        cards.push(source_row(
            &label,
            Some("SSH"),
            host["target"].as_str().unwrap_or_default(),
            Some(widgets::usable("ssh-actions-held", actions, !project)),
            theme,
        ));
    }
    if supports_eas {
        let eas_hosts = view
            .value("easDeviceHosts", cx)
            .as_array()
            .cloned()
            .unwrap_or_default();
        for host in eas_hosts {
            let id = host["id"].as_str().unwrap_or_default().to_owned();
            let edit_host = host.clone();
            let remove_host = host.clone();
            let actions = row_actions(
                view,
                &format!("eas-{id}"),
                theme,
                cx,
                move |this, cx| open_eas_editor(this, Some(&edit_host), cx),
                None,
                move |this, cx| save_eas_hosts(this, &remove_host, true, false, cx),
            );
            cards.push(source_row(
                host["label"].as_str().unwrap_or_default(),
                Some("Expo"),
                &eas_limits(&host),
                Some(widgets::usable("eas-actions-held", actions, !project)),
                theme,
            ));
        }
    }
    let sources = widgets::section(
        "device-sources",
        t("Device sources"),
        Some(
            div()
                .relative()
                .child(widgets::usable(
                    "device-add-source-held",
                    add.into_any_element(),
                    !project,
                ))
                .children(popup)
                .into_any_element(),
        ),
        None,
        widgets::group(cards, theme),
        theme,
    )
    .into_any_element();
    vec![devices, sources]
}

/// `MenuTrigger` as `Button size="sm" variant="outline"` with `size-3.5` icons, which the
/// button pulls in by `-mx-0.5`.
fn add_source_button(id: SharedString, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = if theme.is_dark() {
        widgets::fade(theme.input, 0.64)
    } else {
        theme.accent
    };
    let glyph = |name| {
        div()
            .mx(dp(-2.))
            .child(icon(name, dp(14.), theme.muted_foreground))
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(6.))
        .h(dp(28.))
        .px(dp(9.))
        .rounded(crate::theme::radius())
        .border_1()
        .border_color(theme.input)
        .bg(widgets::outline_bg(theme))
        .shadow(widgets::shadow_xs(theme))
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(glyph("plus"))
        .child(t("Add source"))
        .child(glyph("chevron-down"))
}

/// `PlatformIcon`: the platforms this machine's simulators offer, faded where they cannot run.
fn platform_icons(state: &Value, theme: &Theme) -> Option<AnyElement> {
    let local = state["hosts"]
        .as_array()?
        .iter()
        .find(|host| host["kind"] == "local")?;
    let platforms = local["platforms"].as_array()?;
    let icons = [("ios", "apple"), ("android", "android")]
        .into_iter()
        .filter_map(|(platform, glyph)| {
            let entry = platforms
                .iter()
                .find(|entry| entry["platform"] == platform)?;
            let ink = if entry["available"] == Value::Bool(true) {
                theme.foreground
            } else {
                theme.muted_foreground.opacity(0.45)
            };
            let glyph = icon(glyph, dp(14.), ink);
            Some(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(dp(24.))
                    .child(
                        div()
                            .when(platform == "ios", |lift| lift.mt(dp(-2.)))
                            .child(glyph),
                    ),
            )
        });
    Some(div().flex().flex_none().children(icons).into_any_element())
}

/// `easSessionLimits`.
pub fn eas_limits(host: &Value) -> String {
    let sessions = host["maxConcurrentSessions"].as_i64().unwrap_or(0);
    tr!(
        "Up to {sessions} sessions at once, each stopped after {maxMinutes} min or {idleMinutes} idle min",
        sessions,
        maxMinutes = host["maxSessionMinutes"].as_i64().unwrap_or(0),
        idleMinutes = host["idleMinutes"].as_i64().unwrap_or(0),
    )
}

/// Opens `DeviceHostEditor` for a new host or a saved one.
pub fn open_ssh_editor(
    view: &mut SettingsView,
    host: Option<&Value>,
    cx: &mut Context<SettingsView>,
) {
    super::wizard::close(view, cx);
    let text = |key: &str| {
        host.and_then(|host| host[key].as_str())
            .unwrap_or_default()
            .to_owned()
    };
    let id = host
        .and_then(|host| host["id"].as_str())
        .map_or_else(t3_client::t3_protocol::common::new_id, str::to_owned);
    view.scratch.insert("dialog-host-id".into(), json!(id));
    view.scratch
        .insert("dialog-name".into(), json!(text("label")));
    view.scratch
        .insert("dialog-target".into(), json!(text("target")));
    view.scratch
        .insert("dialog-identity".into(), json!(text("identityFile")));
    let port = host.and_then(|host| host["port"].as_i64());
    view.scratch.insert(
        "dialog-port".into(),
        json!(port.map(|port| port.to_string()).unwrap_or_default()),
    );
    if port.is_some() || host.is_some_and(|host| host["identityFile"].is_string()) {
        view.scratch
            .insert("dialog-ssh-options".into(), json!(true));
    }
    if let Some(host) = host {
        view.scratch
            .insert("dialog-host-original".into(), host.clone());
    }
    super::wizard::open(view, "device-host-ssh", cx);
}

/// Opens `EasDeviceHostEditor` (`newEasDeviceHost` defaults for a new one).
pub fn open_eas_editor(
    view: &mut SettingsView,
    host: Option<&Value>,
    cx: &mut Context<SettingsView>,
) {
    super::wizard::close(view, cx);
    let host = host.cloned().unwrap_or_else(|| {
        json!({
            "kind": "eas",
            "id": t3_client::t3_protocol::common::new_id(),
            "label": "Expo Simulators",
            "accessToken": "",
            "maxSessionMinutes": 30,
            "idleMinutes": 10,
            "maxConcurrentSessions": 2,
            "new": true,
        })
    });
    let number = |key: &str| {
        host[key]
            .as_i64()
            .map(|value| value.to_string())
            .unwrap_or_default()
    };
    view.scratch
        .insert("dialog-name".into(), host["label"].clone());
    view.scratch.insert(
        "dialog-sessions".into(),
        json!(number("maxConcurrentSessions")),
    );
    view.scratch.insert(
        "dialog-session-minutes".into(),
        json!(number("maxSessionMinutes")),
    );
    view.scratch
        .insert("dialog-idle-minutes".into(), json!(number("idleMinutes")));
    view.scratch.insert(
        "dialog-token-state".into(),
        json!(if host["accessToken"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
            || host["accessToken"].is_object()
        {
            "saved"
        } else {
            "cleared"
        }),
    );
    if let Some(app) = host["appId"].as_str() {
        view.scratch.insert("dialog-app".into(), json!(app));
    }
    view.scratch.insert("dialog-host".into(), host);
    super::wizard::open(view, "device-host-eas", cx);
    super::device_host_editor::check_on_open(view, cx);
}

/// `saveSsh`: one `deviceHosts` patch (`updateDeviceHosts`).
pub fn save_ssh_hosts(
    view: &mut SettingsView,
    host: &Value,
    remove: bool,
    original: Option<&Value>,
    cx: &mut Context<SettingsView>,
) -> bool {
    let hosts = view
        .value("deviceHosts", cx)
        .as_array()
        .cloned()
        .unwrap_or_default();
    let edited = original.is_some();
    let original = original.unwrap_or(host);
    let destination = |host: &Value| {
        (
            host["target"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_owned(),
            host["port"].as_i64(),
            host["identityFile"]
                .as_str()
                .map(str::trim)
                .filter(|file| !file.is_empty())
                .map(str::to_owned),
        )
    };
    let find = |candidate: &Value| -> Result<Option<usize>, String> {
        let matches: Vec<usize> = hosts
            .iter()
            .enumerate()
            .filter(|(_, saved)| destination(saved) == destination(candidate))
            .map(|(index, _)| index)
            .collect();
        if matches.len() > 1 {
            return Err(t("Multiple hosts match this SSH destination. Select the environment to edit its hosts.").into());
        }
        Ok(matches.first().copied())
    };
    let result = (|| -> Result<Vec<Value>, String> {
        let by_id = hosts.iter().position(|saved| saved["id"] == original["id"]);
        let by_destination = if by_id.is_some() {
            None
        } else {
            find(original)?
        };
        if edited
            && let Some(index) = by_destination
            && hosts[index]["label"] != original["label"]
        {
            return Err(t("This device host no longer exists.").into());
        }
        let existing = match (by_id, by_destination) {
            (Some(index), _) | (None, Some(index)) => Some(index),
            _ if remove => None,
            _ => find(host)?,
        };
        let mut next = hosts.clone();
        if remove {
            if let Some(index) = existing {
                next.remove(index);
            }
        } else if let Some(index) = existing {
            let mut replaced = host.clone();
            replaced["id"] = hosts[index]["id"].clone();
            next[index] = replaced;
        } else {
            next.push(host.clone());
        }
        Ok(next)
    })();
    match result {
        Ok(next) => {
            view.update_server(json!({ "deviceHosts": next }), cx);
            true
        }
        Err(error) => {
            crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Error,
                    if remove {
                        t("Device host not removed everywhere")
                    } else {
                        t("Device host not saved everywhere")
                    },
                )
                .description(error),
                cx,
            );
            false
        }
    }
}

/// `saveEas`: one `easDeviceHosts` patch (`updateEasDeviceHosts`).
pub fn save_eas_hosts(
    view: &mut SettingsView,
    host: &Value,
    remove: bool,
    keep_token: bool,
    cx: &mut Context<SettingsView>,
) {
    let hosts = view
        .value("easDeviceHosts", cx)
        .as_array()
        .cloned()
        .unwrap_or_default();
    let next: Vec<Value> = if remove {
        hosts
            .into_iter()
            .filter(|saved| saved["id"] != host["id"])
            .collect()
    } else {
        let existing = hosts.iter().position(|saved| saved["id"] == host["id"]);
        let mut entry = host.clone();
        if keep_token {
            entry["accessToken"] = existing
                .map(|index| hosts[index]["accessToken"].clone())
                .unwrap_or_else(|| json!(""));
        }
        let mut hosts = hosts;
        match existing {
            Some(index) => hosts[index] = entry,
            None => hosts.push(entry),
        }
        hosts
    };
    view.update_server(json!({ "easDeviceHosts": next }), cx);
}

/// `testSsh` from a row's menu: `device.testHost`, then a toast with the outcome.
fn test_saved_host(view: &mut SettingsView, host: Value, cx: &mut Context<SettingsView>) {
    let label = host["label"].as_str().unwrap_or_default().to_owned();
    let environment = view.session.read(cx).environment_label().to_owned();
    call(view, "device.testHost", host, cx, move |_, result, cx| {
        let toast = match result {
            Ok(_) => crate::toast::Toast::new(
                crate::toast::Kind::Success,
                tr!("{host}: connection checks passed", host = label),
            )
            .description(t(
                "Connected or already available locally on each selected environment.",
            )),
            Err(error) => crate::toast::Toast::new(
                crate::toast::Kind::Error,
                tr!(
                    "{host}: {count} of {total} environments failed",
                    host = label,
                    count = 1,
                    total = 1
                ),
            )
            .description(format!("{environment}: {error}")),
        };
        crate::toast::show(toast, cx);
    });
}

/// A `device.*` call whose failure reads like `DeviceError.message`.
pub fn call(
    view: &mut SettingsView,
    method: &'static str,
    input: Value,
    cx: &mut Context<SettingsView>,
    on_done: impl FnOnce(&mut SettingsView, Result<Value, String>, &mut Context<SettingsView>) + 'static,
) {
    let Some(client) = view.session.read(cx).client().cloned() else {
        on_done(view, Err(t("Not connected yet.").into()), cx);
        return;
    };
    let request = crate::bridge::spawn(async move { client.call::<Value>(method, input).await });
    cx.spawn(async move |this, cx| {
        let result = match request.await {
            Some(Ok(value)) => Ok(value),
            Some(Err(error)) => Err(crate::device_panel::error_message(&error).to_string()),
            None => Err("The request was cancelled.".into()),
        };
        let _ = this.update(cx, |this, cx| on_done(this, result, cx));
    })
    .detach();
}

use crate::settings::Action;

/// `rowActions`: Edit, then a ⋮ menu with an extra item and Remove.
fn row_actions(
    view: &SettingsView,
    key: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
    on_edit: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
    extra: Option<(&'static str, Action)>,
    on_remove: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
) -> AnyElement {
    let menu_id = SharedString::from(format!("device-row-menu-{key}"));
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let hover = theme.accent;
    let popup = open.then(|| {
        deferred(
            div().absolute().top(dp(32.)).right_0().child(
                crate::menu::surface(theme)
                    .id(SharedString::from(format!("device-row-popup-{key}")))
                    .min_w(dp(160.))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .children(extra.map(|(label, action)| {
                        widgets::menu_item(
                            SharedString::from(format!("device-row-extra-{key}")),
                            None,
                            label,
                            false,
                            false,
                            theme,
                        )
                        .h(dp(28.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_menu = None;
                            action(this, cx);
                            cx.notify();
                        }))
                    }))
                    .child(
                        widgets::menu_item(
                            SharedString::from(format!("device-row-remove-{key}")),
                            None,
                            t("Remove"),
                            false,
                            false,
                            theme,
                        )
                        .h(dp(28.))
                        .text_color(theme.destructive)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_menu = None;
                            on_remove(this, cx);
                            cx.notify();
                        })),
                    ),
            ),
        )
        .with_priority(1)
    });
    div()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .child(
            widgets::outline_button(
                SharedString::from(format!("device-row-edit-{key}")),
                None,
                crate::i18n::meaning(0xb0d6_a54d_a63a_a886, "Edit"),
                false,
                theme,
            )
            .px(dp(9.))
            .on_click(cx.listener(move |this, _, _, cx| on_edit(this, cx))),
        )
        .child(
            div()
                .id(menu_id.clone())
                .flex()
                .size(dp(28.))
                .items_center()
                .justify_center()
                .rounded(dp(8.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .when(open, |trigger| trigger.bg(hover))
                .child(icon("ellipsis-vertical", dp(16.), theme.muted_foreground))
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx))),
        )
        .children(popup)
        .into_any_element()
}

/// `DeviceSourceRow` without per-environment status (the platforms come from device state).
fn source_row(
    title: &str,
    kind: Option<&str>,
    description: &str,
    actions: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap_3()
        .px_4()
        .py_3()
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
                        .gap(dp(6.))
                        .min_w_0()
                        .child(
                            div()
                                .truncate()
                                .text_sm()
                                .line_height(dp(20.))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(title.to_owned()),
                        )
                        .children(kind.map(|kind| {
                            div()
                                .flex_none()
                                .px_1()
                                .rounded(dp(4.))
                                .border_1()
                                .border_color(theme.border)
                                .text_size(dp(10.))
                                .line_height(dp(14.))
                                .text_color(theme.muted_foreground)
                                .child(kind.to_uppercase())
                        })),
                )
                .child(
                    div()
                        .truncate()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(description.to_owned()),
                ),
        )
        .children(actions)
        .into_any_element()
}
