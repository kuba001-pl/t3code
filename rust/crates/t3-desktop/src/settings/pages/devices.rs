//! `DevicesSettingsPanel` (`DeviceIntegrationSettings`, `DeviceSourcesSettings`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div, px,
};
use serde_json::{Value, json};

use crate::settings::widgets::{self, Row};
use crate::settings::{SettingsView, title};
use crate::theme::Theme;
use crate::ui::icon;

fn version_link(label: &str, theme: &Theme) -> impl IntoElement {
    div()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .underline()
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
                                "Device settings not saved on all environments",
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
                .child("Open simulators and emulators in the Device panel. Hub:")
                .child(version_link("Version unknown", theme)),
        )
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
                .child("New agent sessions can open and drive these devices. agent-device:")
                .child(version_link("Version unknown", theme)),
        )
        .control(if enabled {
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
    let devices = crate::settings::page_section("devices", "Devices", vec![hub, agent_row], theme);

    let menu_id = SharedString::from("device-add-source");
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let add = widgets::outline_button(menu_id.clone(), Some("plus"), "Add source", false, theme)
        .child(icon("chevron-down", px(14.), theme.foreground))
        .on_click(cx.listener({
            let menu_id = menu_id.clone();
            move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
        }));
    let popup = open.then(|| {
        deferred(
            div().absolute().top(px(32.)).right_0().child(
                crate::ui::popup(theme)
                    .id("device-add-source-popup")
                    .min_w(px(192.))
                    .p_1()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.open_menu = None;
                        cx.notify();
                    }))
                    // Adding a host opens `DeviceHostEditor`, which this client doesn't have.
                    .child(
                        widgets::menu_item(
                            "device-add-ssh",
                            None,
                            "Machine over SSH",
                            false,
                            false,
                            theme,
                        )
                        .opacity(0.64),
                    ),
            ),
        )
        .with_priority(1)
    });
    let hosts: Vec<AnyElement> = view
        .value("deviceHosts", cx)
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|host| {
            source_card(
                host["label"]
                    .as_str()
                    .or(host["host"].as_str())
                    .unwrap_or("Machine"),
                host["host"].as_str().unwrap_or_default(),
                theme,
            )
        })
        .collect();
    let mut cards = vec![source_card(
        "Local simulators",
        "Simulators and emulators installed on this environment's machine.",
        theme,
    )];
    cards.extend(hosts);
    let sources = widgets::section(
        "device-sources",
        "Device sources",
        Some(
            div()
                .relative()
                .child(add)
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

fn source_card(title: &str, description: &str, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .px_4()
        .py(px(13.))
        .child(
            div()
                .text_sm()
                .line_height(px(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title.to_owned()),
        )
        .when(!description.is_empty(), |card| {
            card.child(
                div()
                    .text_xs()
                    .line_height(px(16.))
                    .text_color(theme.muted_foreground)
                    .child(description.to_owned()),
            )
        })
        .into_any_element()
}
