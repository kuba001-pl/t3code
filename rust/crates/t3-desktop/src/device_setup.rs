//! "Set up devices" (`DeviceSetup.tsx`): what has to run before the Device panel opens.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Div, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    Stateful, StatefulInteractiveElement, Styled, Window, div, px, rgb,
};
use serde_json::{Value, json};

use crate::device_panel::{DevicePanel, DeviceState, Host};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::settings::pages::wizard;
use crate::settings::widgets::{ghost_button, outline_button, switch};

use crate::theme::Theme;
use crate::ui::{icon, theme};

pub enum DeviceSetupEvent {
    Close,
    /// `onComplete`: the panel can open now.
    Complete,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pending {
    Hub,
    Check,
    Agent,
    Complete,
}

pub struct DeviceSetup {
    session: Entity<Session>,
    panel: Entity<DevicePanel>,
    focus: FocusHandle,
    step: usize,
    pending: Option<Pending>,
    probed: bool,
}

impl EventEmitter<DeviceSetupEvent> for DeviceSetup {}

impl Focusable for DeviceSetup {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// `needsDeviceSetup`: the loaded state decides, and the saved settings until there is one.
pub fn needed(state: Option<&DeviceState>, settings: &Value) -> bool {
    match state {
        Some(state) => !state.onboarding_completed || state.host_status == "disabled",
        None => {
            settings["enableDeviceSupport"] != Value::Bool(true)
                || settings["deviceOnboardingCompleted"] != Value::Bool(true)
        }
    }
}

fn status<'a>(state: &'a DeviceState, host: &str) -> &'a str {
    state
        .host_statuses
        .get(host)
        .and_then(|status| status["status"].as_str())
        .unwrap_or_default()
}

/// `deviceHubReadiness`.
fn readiness(state: &DeviceState) -> (bool, bool) {
    let statuses = || {
        std::iter::once(state.host_status.as_str()).chain(
            state
                .host_statuses
                .values()
                .filter_map(|status| status["status"].as_str()),
        )
    };
    let ready = statuses().any(|status| status == "ready");
    let busy = !ready && statuses().any(|status| matches!(status, "installing" | "starting"));
    (ready, busy)
}

fn incomplete(state: &DeviceState, host: &str, platform: &str) -> bool {
    let Some(status) = state.host_statuses.get(host) else {
        return false;
    };
    status["status"] == "ready"
        && (status["incompletePlatforms"]
            .as_array()
            .is_some_and(|list| list.iter().any(|entry| entry == platform))
            || platform == "android" && status["androidDiscoveryIncomplete"] == Value::Bool(true))
}

/// `platformSetupStatus`.
fn platform_status(state: &DeviceState, platform: &str) -> (bool, String) {
    let name = if platform == "ios" { "iOS" } else { "Android" };
    let has_devices = state.devices.iter().any(|d| d.platform == platform);
    if platform == "android"
        && !has_devices
        && state
            .host_statuses
            .keys()
            .any(|host| incomplete(state, host, platform))
    {
        return (
            false,
            t("The Android device list may be incomplete. Check the device host and try again.")
                .into(),
        );
    }
    let entries: Vec<_> = state
        .hosts
        .iter()
        .flat_map(|host| host.platforms.iter().map(move |entry| (host, entry)))
        .filter(|(_, entry)| entry.platform == platform)
        .collect();
    let supporting: Vec<&Host> = entries
        .iter()
        .filter(|(_, entry)| entry.available)
        .map(|(host, _)| *host)
        .collect();
    if supporting.is_empty() {
        let reason = entries.first().and_then(|(_, entry)| entry.reason.clone());
        return (
            false,
            reason.unwrap_or_else(|| tr!("{platform} support was not detected.", platform = name)),
        );
    }
    let ready: Vec<&&Host> = supporting
        .iter()
        .filter(|host| {
            status(state, &host.id) == "ready"
                || host.kind == "local" && state.host_status == "ready"
        })
        .collect();
    if !ready.is_empty() && !has_devices {
        if ready
            .iter()
            .any(|host| incomplete(state, &host.id, platform))
        {
            return (
                false,
                tr!(
                    "No {platform} devices were listed because device discovery reported a problem.",
                    platform = name
                ),
            );
        }
        let message = if platform == "ios" {
            t(
                "Xcode is installed, but no iOS Simulator is available. Install a runtime in Xcode \
             Settings → Components.",
            )
        } else {
            t(
                "The Android SDK is installed, but no Android device was found. Connect a phone with \
             USB debugging on, or create a virtual device in Android Studio → Device Manager.",
            )
        };
        return (false, message.into());
    }
    let remote = supporting
        .iter()
        .all(|host| host.kind != "local")
        .then(|| supporting[0]);
    let message = match (remote, platform) {
        (Some(host), "ios") if host.kind == "eas" => tr!(
            "{host} starts iOS Simulators in the cloud with Expo Simulators.",
            host = host.label
        ),
        (Some(host), _) if host.kind == "eas" => tr!(
            "{host} starts Android emulators in the cloud with Expo Simulators.",
            host = host.label
        ),
        (Some(host), "ios") => {
            tr!(
                "Xcode and iOS Simulator are available on {host}.",
                host = host.label
            )
        }
        (Some(host), _) => tr!(
            "The Android SDK and Emulator are available on {host}.",
            host = host.label
        ),
        (None, "ios") => t("Xcode and iOS Simulator are available.").into(),
        (None, _) => t("The Android SDK is available.").into(),
    };
    (true, message)
}

/// `--success`: emerald-500.
pub fn success() -> Hsla {
    rgb(0x00_bc_7d).into()
}

fn heading(text: &'static str, theme: &Theme) -> Div {
    div()
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(text)
}

fn note(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(text.into())
}

fn status_line(pending: bool, text: &'static str, theme: &Theme) -> Div {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .flex()
        .items_center()
        .gap_2()
        .child(if pending {
            icon("loader-circle", dp(12.), theme.muted_foreground)
        } else {
            icon("check", dp(12.), success())
        })
        .child(text)
}

/// `Button` at its default size: 32px tall.
fn tall(button: Stateful<Div>, pad: f32, disabled: bool) -> Stateful<Div> {
    button
        .h(dp(32.))
        .px(px(pad))
        .when(disabled, |button| button.opacity(0.64).cursor_default())
}

impl DeviceSetup {
    pub fn new(
        session: Entity<Session>,
        panel: Entity<DevicePanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        cx.observe(&panel, |this, _, cx| {
            this.probe(cx);
            cx.notify();
        })
        .detach();
        panel.update(cx, |panel, cx| panel.set_setup(true, cx));
        Self {
            session,
            panel,
            focus,
            step: 0,
            pending: None,
            probed: false,
        }
    }

    /// `deviceHostProbeAtom`: remote hosts report their platforms only after a listing.
    fn probe(&mut self, cx: &mut Context<Self>) {
        let enabled = self
            .panel
            .read(cx)
            .state()
            .is_some_and(|state| state.host_status != "disabled");
        if enabled && !self.probed {
            self.session.update(cx, |session, cx| {
                session.rpc("device.list", json!({}), cx, |_, _, _| {});
            });
        }
        self.probed = enabled;
    }

    fn close(&self, cx: &mut Context<Self>) {
        cx.emit(DeviceSetupEvent::Close);
    }

    fn request(&mut self, kind: Pending, input: Value, cx: &mut Context<Self>) {
        if self.pending.is_some() {
            return;
        }
        self.pending = Some(kind);
        cx.notify();
        let method = if kind == Pending::Check {
            "device.list"
        } else {
            "device.configure"
        };
        let this = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            session.rpc(method, input, cx, move |_, result, cx| {
                let done = result.is_ok();
                if let Err(error) = result
                    && kind != Pending::Check
                {
                    crate::toast::show(
                        crate::toast::Toast::new(
                            crate::toast::Kind::Error,
                            "Could not save device settings",
                        )
                        .description(error),
                        cx,
                    );
                }
                let _ = this.update(cx, |this, cx| {
                    this.pending = None;
                    if done && kind == Pending::Complete {
                        cx.emit(DeviceSetupEvent::Complete);
                    }
                    cx.notify();
                });
            });
        });
    }

    fn go(&mut self, step: usize, cx: &mut Context<Self>) {
        self.step = step;
        cx.notify();
    }

    /// The automation's `next | back | done | check | hub | agent | close`.
    #[cfg(automation)]
    pub fn automate(&mut self, command: &str, cx: &mut Context<Self>) {
        match command {
            "next" => self.go((self.step + 1).min(2), cx),
            "back" => self.go(self.step.saturating_sub(1), cx),
            "done" => self.complete(cx),
            "check" => self.request(Pending::Check, json!({}), cx),
            "hub" => self.toggle_hub(cx),
            "agent" => self.toggle_agent(cx),
            "close" => self.close(cx),
            _ => {}
        }
    }

    fn complete(&mut self, cx: &mut Context<Self>) {
        self.request(
            Pending::Complete,
            json!({ "onboardingCompleted": true }),
            cx,
        );
    }

    fn toggle_hub(&mut self, cx: &mut Context<Self>) {
        let enabled = self
            .panel
            .read(cx)
            .state()
            .is_some_and(|state| state.host_status != "disabled");
        let input = if enabled {
            json!({ "enabled": false, "agentAccessEnabled": false })
        } else {
            json!({ "enabled": true })
        };
        self.request(Pending::Hub, input, cx);
    }

    fn toggle_agent(&mut self, cx: &mut Context<Self>) {
        let on = self
            .panel
            .read(cx)
            .state()
            .is_some_and(|state| state.agent_access_enabled);
        self.request(Pending::Agent, json!({ "agentAccessEnabled": !on }), cx);
    }

    /// `DeviceHostUpdates`: hosts still installing or starting, and those that failed.
    fn host_updates(state: &DeviceState, theme: &Theme) -> Vec<AnyElement> {
        if state.host_status == "disabled" {
            return Vec::new();
        }
        state
            .hosts
            .iter()
            .filter_map(|host| {
                let status = state.host_statuses.get(&host.id)?;
                let fallback = match status["status"].as_str()? {
                    "failed" => t("Device support could not start."),
                    "installing" => t("Installing device tools…"),
                    "starting" => t("Starting device tools…"),
                    _ => return None,
                };
                let detail = status["detail"].as_str().unwrap_or(fallback).to_owned();
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .mb_2()
                        .px(dp(11.))
                        .py(dp(7.))
                        .rounded(dp(8.))
                        .border_1()
                        .border_color(theme.border.opacity(0.6))
                        .text_xs()
                        .line_height(dp(16.))
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(host.label.clone()),
                        )
                        .child(note(detail, theme))
                        .when(status["status"] == "failed", |card| {
                            card.child(
                                note(
                                    t("Check the host connection and network access, then retry. \
                                     Your device settings are saved."),
                                    theme,
                                )
                                .mt_1(),
                            )
                        })
                        .into_any_element(),
                )
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn switch_row(
        &self,
        id: &'static str,
        text: &'static str,
        on: bool,
        disabled: bool,
        toggle: fn(&mut Self, &mut Context<Self>),
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .flex()
            .items_start()
            .justify_between()
            .gap_4()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.muted_foreground)
                    .child(text),
            )
            .child(switch(id, on, disabled, theme).when(!disabled, |control| {
                control.on_click(cx.listener(move |this, _: &ClickEvent, _, cx| toggle(this, cx)))
            }))
    }

    fn platforms(
        &self,
        state: &DeviceState,
        disabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let checking = self.pending == Some(Pending::Check);
        let diagnostics: Vec<String> = state
            .hosts
            .iter()
            .filter(|host| status(state, &host.id) == "ready")
            .filter_map(|host| {
                let detail = state.host_statuses[&host.id]["detail"].as_str()?;
                Some(format!("{}: {detail}", host.label))
            })
            .collect();
        div()
            .flex()
            .flex_col()
            .items_start()
            .gap_3()
            .child(heading(t("Check simulator support"), theme))
            .children(
                [("iOS", "ios"), ("Android", "android")].map(|(name, platform)| {
                    let (ready, message) = platform_status(state, platform);
                    div()
                        .flex()
                        .w_full()
                        .gap_2()
                        .px(dp(11.))
                        .py(dp(7.))
                        .rounded(dp(8.))
                        .border_1()
                        .border_color(theme.border.opacity(0.6))
                        .child(div().flex_none().mt(dp(2.)).child(if ready {
                            icon("check", dp(16.), success())
                        } else {
                            icon("circle-alert", dp(16.), theme.muted_foreground)
                        }))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .text_sm()
                                        .line_height(dp(20.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(name),
                                )
                                .child(note(message, theme)),
                        )
                }),
            )
            .when(!diagnostics.is_empty(), |section| {
                section.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .children(diagnostics.into_iter().map(|line| note(line, theme))),
                )
            })
            .child(note(
                t("You can use either platform. Fixing a missing platform does not block the other \
                 one."),
                theme,
            ))
            .child(
                outline_button(
                    "device-setup-check",
                    checking.then_some("loader-circle"),
                    if checking {
                        t("Checking…")
                    } else {
                        t("Check again")
                    },
                    true,
                    theme,
                )
                .h(dp(28.))
                .gap(dp(6.))
                .text_sm()
                .line_height(dp(20.))
                .when(disabled, |button| button.opacity(0.64).cursor_default())
                .when(!disabled, |button| {
                    button.on_click(
                        cx.listener(|this, _, _, cx| this.request(Pending::Check, json!({}), cx)),
                    )
                }),
            )
    }

    fn body(&self, state: &DeviceState, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let enabled = state.host_status != "disabled";
        let (ready, busy) = readiness(state);
        let blocked = busy || self.pending.is_some();
        let no_local_platform = state
            .hosts
            .iter()
            .any(|host| host.kind == "local" && !host.platforms.iter().any(|p| p.available));
        let section = || div().flex().flex_col().gap_3();
        let mut body = div()
            .flex()
            .flex_col()
            .children(Self::host_updates(state, theme));
        if self.step == 0 {
            let pending =
                self.pending == Some(Pending::Hub) || busy && self.pending != Some(Pending::Agent);
            body = body.child(
                section()
                    .child(heading(t("Enable the device hub"), theme))
                    .child(self.switch_row(
                        "device-setup-hub",
                        t("Enable this environment to open simulators and emulators, whether they \
                         run here or on a remote device host."),
                        enabled,
                        blocked,
                        Self::toggle_hub,
                        theme,
                        cx,
                    ))
                    .when(pending || ready, |section| {
                        section.child(status_line(
                            pending,
                            match (pending, state.host_status.as_str()) {
                                (false, _) => t("Device hub is ready."),
                                (true, "installing") => t("Installing device hub…"),
                                (true, "starting") => t("Starting device hub…"),
                                (true, _) => t("Updating device hub…"),
                            },
                            theme,
                        ))
                    }),
            );
        }
        if self.step == 1 || self.step == 0 && enabled && no_local_platform {
            body = body.child(
                self.platforms(state, !enabled || blocked, theme, cx)
                    .when(self.step == 0, Styled::mt_4),
            );
        }
        if self.step == 2 {
            let pending = self.pending == Some(Pending::Agent);
            let tools = state.agent_access_enabled
                && ready
                && state.hosts.iter().any(|host| host.agent_device_installed);
            body = body.child(
                section()
                    .child(heading(t("Allow agent control"), theme))
                    .child(self.switch_row(
                        "device-setup-agent",
                        t("Allow new agent sessions in this environment to start and control local \
                         and remote devices, with required tools set up automatically."),
                        state.agent_access_enabled,
                        !enabled || blocked,
                        Self::toggle_agent,
                        theme,
                        cx,
                    ))
                    .when(pending || tools, |section| {
                        section.child(status_line(
                            pending,
                            match (pending, state.host_status.as_str()) {
                                (false, _) => t("Agent tools are ready."),
                                (true, "installing") => t("Installing agent tools…"),
                                (true, "starting") => t("Starting agent tools…"),
                                (true, _) => t("Updating agent access…"),
                            },
                            theme,
                        ))
                    })
                    .child(note(
                        t("Leave this off to keep manual device controls without giving agents \
                         access."),
                        theme,
                    )),
            );
        }
        if state.host_status == "failed"
            && let Some(detail) = &state.host_status_detail
        {
            body = body.child(
                note(detail.clone(), theme)
                    .mt_3()
                    .text_color(theme.destructive),
            );
        }
        body.into_any_element()
    }
}

impl Render for DeviceSetup {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let theme = &theme;
        let state = self.panel.read(cx).state().cloned().unwrap_or_default();
        let (ready, busy) = readiness(&state);
        let step = self.step;
        let waiting = self.pending.is_some();
        let on_step: wizard::OnStep<Self> = std::rc::Rc::new(move |this, requested, cx| {
            if !busy && this.pending.is_none() && requested <= this.step {
                this.go(requested, cx);
            }
        });
        let steps = wizard::steps(
            "device-setup",
            &[t("Device hub"), t("Simulators"), t("Agent access")],
            step,
            Some(on_step),
            theme,
            cx,
        );
        let leave = if step == 0 {
            tall(
                outline_button("device-setup-cancel", None, t("Cancel"), false, theme),
                11.,
                false,
            )
            .on_click(cx.listener(|this, _, _, cx| this.close(cx)))
        } else {
            let blocked = busy || waiting;
            tall(
                outline_button("device-setup-back", None, t("Back"), false, theme),
                11.,
                blocked,
            )
            .when(!blocked, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| this.go(step - 1, cx)))
            })
        };
        let blocked = !ready || waiting;
        let label = match (step, self.pending) {
            (0 | 1, _) => t("Continue"),
            (_, Some(Pending::Complete)) => t("Saving…"),
            _ => t("Done"),
        };
        let advance = tall(
            wizard::primary_button("device-setup-next", label, blocked, theme),
            12.,
            false,
        )
        .when(!blocked, |button| {
            button.on_click(cx.listener(move |this, _, _, cx| {
                if step < 2 {
                    this.go(step + 1, cx);
                } else {
                    this.complete(cx);
                }
            }))
        });
        let children = vec![
            wizard::header(
                "Set up devices",
                Some(
                    div()
                        .child(t(
                            "Review what runs on this environment before using simulators and \
                             emulators.",
                        ))
                        .into_any_element(),
                ),
                Some(steps),
                theme,
            ),
            wizard::panel("device-setup", self.body(&state, theme, cx), theme),
            wizard::footer(vec![leave.into_any_element(), advance.into_any_element()]),
        ];
        div()
            .id("device-setup")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .bg(crate::ui::backdrop(theme))
            .child(crate::ui::frost())
            .occlude()
            .track_focus(&self.focus)
            .on_mouse_down(
                gpui_kit::MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close(cx)),
            )
            .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape" {
                    this.close(cx);
                    cx.stop_propagation();
                }
            }))
            .child(
                wizard::alert_card("device-setup-card", 576., children, theme).child(
                    div().absolute().top_2().right_2().child(
                        ghost_button("device-setup-close", Some("x"), None, 32., theme)
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    ),
                ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(value: Value) -> DeviceState {
        serde_json::from_value(value).expect("state decodes")
    }

    #[test]
    fn the_loaded_state_decides_over_saved_settings() {
        let saved = json!({ "enableDeviceSupport": true, "deviceOnboardingCompleted": true });
        assert!(!needed(None, &saved));
        assert!(needed(None, &json!({ "enableDeviceSupport": true })));
        let off = state(json!({ "hostStatus": "disabled", "onboardingCompleted": true }));
        assert!(needed(Some(&off), &saved));
        let ready = state(json!({ "hostStatus": "ready", "onboardingCompleted": true }));
        assert!(!needed(Some(&ready), &json!({})));
    }

    #[test]
    fn a_platform_without_devices_says_what_is_missing() {
        let ready = state(json!({
            "hostStatus": "ready",
            "hosts": [{ "id": "local", "kind": "local", "label": "This machine", "platforms": [
                { "platform": "ios", "available": false, "reason": "Needs a Mac." },
                { "platform": "android", "available": true },
            ]}],
        }));
        assert_eq!(
            platform_status(&ready, "ios"),
            (false, "Needs a Mac.".into())
        );
        assert!(
            platform_status(&ready, "android")
                .1
                .starts_with("The Android SDK is installed")
        );
    }
}
