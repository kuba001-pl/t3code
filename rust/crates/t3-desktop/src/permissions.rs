//! The permission mode a turn runs in, and the menu that picks it (`ComposerPermissionsSection`):
//! the draft's context strip, the composer's chip and the model picker's footer all open it.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    App, Context, Entity, EventEmitter, FocusHandle, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, ParentElement, Render, StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::RuntimeMode;

use crate::i18n::t;
use crate::prefs::dp;
use crate::session::{Selection, Session};
use crate::theme::radius;
use crate::ui::{icon, popup, runtime_mode_label, theme};

/// `runtimeModeOptions`, from the least to the most access.
pub const MODES: [RuntimeMode; 4] = [
    RuntimeMode::ApprovalRequired,
    RuntimeMode::AutoAcceptEdits,
    RuntimeMode::Auto,
    RuntimeMode::FullAccess,
];

/// `runtimeModeConfig[mode].description`.
pub fn description(mode: RuntimeMode) -> &'static str {
    match mode {
        RuntimeMode::ApprovalRequired => t("Ask before commands and file changes."),
        RuntimeMode::AutoAcceptEdits => t("Auto-approve edits, ask before other actions."),
        RuntimeMode::Auto => t("Supported providers approve routine actions; others still ask."),
        RuntimeMode::FullAccess => t("Allow commands and edits without prompts."),
    }
}

fn parse(value: &Value) -> Option<RuntimeMode> {
    serde_json::from_value(value.clone()).ok()
}

/// `providerRuntimeModeLimitMessage`.
fn limit_message(limits: &[Value], mode: RuntimeMode) -> Option<&'static str> {
    let limit = limits
        .iter()
        .find(|limit| parse(&limit["mode"]) == Some(mode))?;
    Some(match limit["reason"].as_str()? {
        "managed-settings" => t("Your organization's Claude settings turn auto mode off."),
        "user-settings" => t("Your Claude settings turn auto mode off."),
        "project-settings" => t("This project's Claude settings turn auto mode off."),
        _ => t("Claude's settings turn auto mode off."),
    })
}

/// `runtimeModeDenial`: the administrator's ceiling.
fn denial(policy: &Value, mode: RuntimeMode) -> Option<String> {
    let ceiling = parse(&policy["limits"]["maxRuntimeMode"])?;
    let rank = |mode| MODES.iter().position(|other| *other == mode);
    (rank(mode) > rank(ceiling)).then(|| {
        tr!(
            "{organization} limits threads to {mode}.",
            organization = policy["organization"].as_str().unwrap_or_default(),
            mode = runtime_mode_label(ceiling).0
        )
    })
}

impl Session {
    /// `resolveProjectSettings(...).defaultRuntimeMode` for the open thread's or draft's project.
    pub fn default_runtime_mode(&self, cx: &App) -> RuntimeMode {
        let project = self.current_project(cx);
        project
            .and_then(|id| {
                parse(&self.server_settings["projectSettingsOverrides"][&id]["defaultRuntimeMode"])
            })
            .or_else(|| parse(&self.server_settings["defaultRuntimeMode"]))
            .unwrap_or(RuntimeMode::FullAccess)
    }

    /// The mode the next turn runs in: the composer's pick, else the thread's, else the default.
    pub fn runtime_mode(&self, cx: &App) -> RuntimeMode {
        self.picks(cx)
            .and_then(|picks| picks.runtime_mode)
            .or_else(|| match self.selection {
                Selection::Thread(_) => self.thread_runtime_mode(cx),
                _ => None,
            })
            .unwrap_or_else(|| self.default_runtime_mode(cx))
    }

    pub fn thread_runtime_mode(&self, cx: &App) -> Option<RuntimeMode> {
        let detail = self.thread.read(cx).detail.as_ref()?;
        Some(detail.thread.runtime_mode)
    }

    pub fn pick_runtime_mode(&mut self, mode: RuntimeMode, cx: &mut Context<Self>) {
        self.edit_picks(cx, |picks| picks.runtime_mode = Some(mode));
    }

    /// `resolveCompatibleRuntimeMode`: the modes `provider` supports (all when it reports none)
    /// and the one the next turn really runs in.
    pub fn compatible_runtime_mode(
        &self,
        provider: Option<&str>,
        cx: &App,
    ) -> (Vec<RuntimeMode>, RuntimeMode) {
        let supported: Vec<RuntimeMode> = self
            .providers
            .iter()
            .find(|candidate| Some(candidate.instance_id.as_str()) == provider)
            .and_then(|provider| provider.extra.get("supportedRuntimeModes")?.as_array())
            .map(|modes| modes.iter().filter_map(parse).collect())
            .unwrap_or_default();
        let modes: Vec<RuntimeMode> = MODES
            .into_iter()
            .filter(|mode| supported.is_empty() || supported.contains(mode))
            .collect();
        let mode = self.runtime_mode(cx);
        let mode = if modes.contains(&mode) {
            mode
        } else {
            modes.first().copied().unwrap_or(mode)
        };
        (modes, mode)
    }
}

/// A mode was picked, or the menu closed from the keyboard: the composer takes the focus back.
pub struct Closed;

impl EventEmitter<Closed> for PermissionsMenu {}

pub struct PermissionsMenu {
    session: Entity<Session>,
    pub open: bool,
    /// The provider the next turn goes to.
    provider: Option<String>,
    /// Hover or the arrow keys preview a mode's name and description before a pick.
    preview: Option<RuntimeMode>,
    /// The arrow keys chose the preview, which shows the focus ring.
    by_key: bool,
    /// `server.getProviderRuntimeModeLimits` for the provider in the thread's folder.
    limits: Vec<Value>,
    focus: FocusHandle,
    /// The pointer is over the trigger, so its click (not the outside press) closes the menu.
    pub over_trigger: bool,
}

impl PermissionsMenu {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        Self {
            session,
            open: false,
            provider: None,
            preview: None,
            by_key: false,
            limits: Vec::new(),
            focus: cx.focus_handle(),
            over_trigger: false,
        }
    }

    pub fn close(&mut self, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.open) {
            cx.notify();
        }
    }

    pub fn toggle(
        &mut self,
        provider: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open = !self.open;
        self.preview = None;
        self.by_key = false;
        self.provider = provider;
        self.limits.clear();
        if self.open {
            window.focus(&self.focus, cx);
            self.load_limits(cx);
        }
        cx.notify();
    }

    fn load_limits(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let cwd = session.workspace_folder();
        let (Some(instance), Some(cwd)) = (self.provider.clone(), cwd) else {
            return;
        };
        let this = cx.entity().downgrade();
        self.session.update(cx, |session, cx| {
            session.rpc(
                "server.getProviderRuntimeModeLimits",
                json!({"instanceId": instance, "cwd": cwd}),
                cx,
                move |_, result, cx| {
                    let limits = result
                        .ok()
                        .and_then(|value| value["limits"].as_array().cloned());
                    let _ = this.update(cx, |this, cx| {
                        this.limits = limits.unwrap_or_default();
                        cx.notify();
                    });
                },
            );
        });
    }

    fn disabled(&self, mode: RuntimeMode, cx: &App) -> Option<String> {
        denial(&self.session.read(cx).server_config["managedPolicy"], mode)
            .or_else(|| limit_message(&self.limits, mode).map(str::to_owned))
    }

    fn pick(&mut self, mode: RuntimeMode, cx: &mut Context<Self>) {
        if self.disabled(mode, cx).is_some() {
            return;
        }
        self.session
            .update(cx, |session, cx| session.pick_runtime_mode(mode, cx));
        self.close(cx);
        cx.emit(Closed);
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let (modes, current) = self
            .session
            .read(cx)
            .compatible_runtime_mode(self.provider.as_deref(), cx);
        let at = modes
            .iter()
            .position(|mode| *mode == self.preview.unwrap_or(current))
            .unwrap_or(0);
        match event.keystroke.key.as_str() {
            "left" | "up" => {
                self.by_key = true;
                self.preview = modes.get((at + modes.len() - 1) % modes.len()).copied();
            }
            "right" | "down" => {
                self.by_key = true;
                self.preview = modes.get((at + 1) % modes.len()).copied();
            }
            "enter" | "space" => {
                let mode = self.preview.unwrap_or(current);
                self.pick(mode, cx);
            }
            "escape" | "tab" => {
                self.close(cx);
                cx.emit(Closed);
            }
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }
}

impl Render for PermissionsMenu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().into_any_element();
        }
        let theme = theme(cx).clone();
        let (modes, current) = self
            .session
            .read(cx)
            .compatible_runtime_mode(self.provider.as_deref(), cx);
        let shown = self.preview.unwrap_or(current);
        let detail = self
            .disabled(shown, cx)
            .unwrap_or_else(|| description(shown).to_owned());
        let last = modes.len().saturating_sub(1);
        let options: Vec<_> = modes
            .into_iter()
            .enumerate()
            .map(|(index, mode)| {
                let checked = mode == current;
                let disabled = self.disabled(mode, cx).is_some();
                let (label, glyph) = runtime_mode_label(mode);
                let ink = if checked || self.preview == Some(mode) {
                    theme.foreground
                } else {
                    theme.muted_foreground
                };
                div()
                    .id(("runtime-mode", index))
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .h(dp(24.))
                    .when(index == 0, |item| item.rounded_l(dp(6.)))
                    .when(index == last, |item| item.rounded_r(dp(6.)))
                    .when(checked, |item| item.bg(theme.input.opacity(0.72)))
                    .when(!checked && self.preview == Some(mode), |item| {
                        item.bg(theme.accent)
                    })
                    .map(|item| {
                        if disabled {
                            item.opacity(0.4)
                        } else {
                            item.cursor_pointer()
                        }
                    })
                    .aria_label(label)
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.preview = hovered.then_some(mode);
                        this.by_key = false;
                        cx.notify();
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick(mode, cx)))
                    .child(icon(glyph, dp(14.), ink))
                    .when(self.by_key && self.preview == Some(mode), |item| {
                        item.relative().child(
                            div()
                                .absolute()
                                .inset_0()
                                .when(index == 0, |ring| ring.rounded_l(dp(6.)))
                                .when(index == last, |ring| ring.rounded_r(dp(6.)))
                                .border_2()
                                .border_color(theme.ring),
                        )
                    })
            })
            .collect();
        popup(&theme)
            .id("permissions-menu")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.on_key(event, cx)))
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                if !this.over_trigger {
                    this.close(cx);
                }
            }))
            .occlude()
            .p_1()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w(dp(288.))
                    .gap(dp(6.))
                    .px_2()
                    .py(dp(6.))
                    .child(
                        div()
                            .text_xs()
                            .line_height(dp(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child(t("Permissions")),
                    )
                    .child(
                        div()
                            .flex()
                            .p(dp(2.))
                            .rounded(radius())
                            .bg(theme.input.opacity(0.4))
                            .children(options),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(dp(2.))
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .text_color(if shown == current {
                                        theme.foreground
                                    } else {
                                        theme.muted_foreground
                                    })
                                    .child(runtime_mode_label(shown).0),
                            )
                            .child(
                                div()
                                    .min_h(dp(32.))
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .text_color(theme.muted_foreground)
                                    .child(detail),
                            ),
                    ),
            )
            .into_any_element()
    }
}
