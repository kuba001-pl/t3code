//! `DeviceHostEditor` (SSH) and `EasDeviceHostEditor` (Expo Simulators).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div,
};
use serde_json::{Value, json};

use super::dialogs::{button, input, put};
use super::{devices, wizard};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets::{self, fade};
use crate::theme::{Theme, radius};
use crate::ui::icon;

const FROM_THREAD_PROJECT: &str = "thread-project";

/// A field's text as typed: scratch keys update only on blur or Enter.
fn text(view: &SettingsView, key: &str, cx: &gpui_kit::App) -> String {
    match view.inputs.get(key) {
        Some(state) => state.read(cx).value().to_string(),
        None => super::dialogs::text(view, key),
    }
}

/// `Button variant="ghost"` (default size, 32px).
fn ghost(id: &str, label: &str, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(SharedString::from(id.to_owned()))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(dp(32.))
        .px(dp(11.))
        .rounded(radius())
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(label.to_owned())
}

/// `autoFocus`.
fn focus(view: &SettingsView, key: &str, window: &mut Window, cx: &mut Context<SettingsView>) {
    if let Some(state) = view.inputs.get(key).cloned() {
        state.update(cx, |state, cx| state.focus(window, cx));
    }
}

/// `<label className="block space-y-1.5 text-sm"><span>…</span>…</label>`.
fn field(label: &str, control: AnyElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .child(
            div()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.foreground)
                .child(label.to_owned()),
        )
        .child(control)
        .into_any_element()
}

fn note(content: impl Into<SharedString>, destructive: bool, theme: &Theme) -> AnyElement {
    div()
        .text_xs()
        .line_height(dp(16.))
        .text_color(if destructive {
            theme.destructive
        } else {
            theme.muted_foreground
        })
        .child(content.into())
        .into_any_element()
}

/// The `<details>` marker and summary.
fn disclosure(
    id: &str,
    label: &str,
    open: bool,
    small: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let key = id.to_owned();
    div()
        .id(SharedString::from(id.to_owned()))
        .flex()
        .items_center()
        .cursor_pointer()
        .when(small, |row| row.text_xs().line_height(dp(16.)))
        .when(!small, |row| row.text_sm().line_height(dp(20.)))
        .text_color(theme.muted_foreground)
        .child(
            div()
                .w(dp(if small { 12. } else { 15. }))
                .flex_none()
                .child(icon(
                    if open {
                        "disclosure-open"
                    } else {
                        "disclosure-closed"
                    },
                    dp(if small { 6. } else { 8. }),
                    theme.muted_foreground,
                )),
        )
        .child(label.to_owned())
        .on_click(cx.listener(move |this, _, _, cx| {
            let open = this.scratch.get(&key).and_then(Value::as_bool) == Some(true);
            put(this, &key, !open);
            cx.notify();
        }))
        .into_any_element()
}

/// `rounded-lg border border-border/60` around a status line and its button.
fn check_box(
    status: impl Into<SharedString>,
    action: AnyElement,
    results: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .rounded(dp(10.))
        .border_1()
        .border_color(fade(theme.border, 0.6))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .px_3()
                .py(dp(10.))
                .child(
                    div()
                        .min_w_0()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(status.into()),
                )
                .child(action),
        )
        .children(results)
        .into_any_element()
}

fn ssh_options_open(view: &SettingsView) -> bool {
    view.scratch
        .get("dialog-ssh-options")
        .and_then(Value::as_bool)
        == Some(true)
}

/// The draft as `SshDeviceHostConfig` when `parseDeviceHostDraft` accepts it (the label falls
/// back to the target), and its `deviceHostConnectionKey`.
fn ssh_draft(view: &SettingsView, cx: &gpui_kit::App) -> (Option<Value>, String) {
    let target = text(view, "dialog-target", cx).trim().to_owned();
    let identity = text(view, "dialog-identity", cx).trim().to_owned();
    let port_text = text(view, "dialog-port", cx).trim().to_owned();
    let port = (!port_text.is_empty()).then(|| port_text.parse::<i64>().ok());
    let key = json!([
        target,
        port.flatten(),
        (!identity.is_empty()).then_some(&identity)
    ])
    .to_string();
    let label = text(view, "dialog-name", cx).trim().to_owned();
    let target_ok = target
        .chars()
        .next()
        .is_some_and(|first| first != '-' && !first.is_whitespace())
        && !target.chars().any(char::is_whitespace);
    let port_ok = match port {
        None => true,
        Some(Some(port)) => (1..=65_535).contains(&port),
        Some(None) => false,
    };
    if !target_ok || !port_ok {
        return (None, key);
    }
    let mut host = json!({
        "kind": "ssh",
        "id": text(view, "dialog-host-id", cx),
        "label": if label.is_empty() { target.clone() } else { label },
        "target": target,
    });
    if !identity.is_empty() {
        host["identityFile"] = json!(identity);
    }
    if let Some(Some(port)) = port {
        host["port"] = json!(port);
    }
    (Some(host), key)
}

/// `deviceHostRemoved`: the edited host is gone (by id, or by name and destination).
fn ssh_removed(view: &SettingsView, cx: &mut Context<SettingsView>) -> bool {
    let Some(original) = view.scratch.get("dialog-host-original") else {
        return false;
    };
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
    !view
        .value("deviceHosts", cx)
        .as_array()
        .is_some_and(|hosts| {
            hosts.iter().any(|host| {
                host["id"] == original["id"]
                    || (host["label"] == original["label"]
                        && destination(host) == destination(original))
            })
        })
}

/// `DeviceHostAvailability`.
fn availability(platforms: &[Value], theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_wrap()
        .gap_x_4()
        .gap_y_1()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .children(platforms.iter().map(|platform| {
            let name = if platform["platform"] == "ios" {
                "iOS"
            } else {
                "Android"
            };
            let available = platform["available"].as_bool() == Some(true);
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(icon(
                    if available { "check" } else { "minus" },
                    dp(12.),
                    theme.muted_foreground,
                ))
                .child(if available {
                    tr!("{available} available", available = name)
                } else {
                    tr!("{platform} unavailable", platform = name)
                })
        }))
        .into_any_element()
}

pub fn ssh(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let environment = view.session.read(cx).environment_label().to_owned();
    let is_new = !view.scratch.contains_key("dialog-host-original");
    let removed = ssh_removed(view, cx);
    let (draft, key) = ssh_draft(view, cx);
    let valid = draft.is_some();
    let check = view
        .scratch
        .get("dialog-check")
        .filter(|check| check["key"] == key.as_str())
        .cloned();
    let status = check
        .as_ref()
        .map(|check| check["status"].as_str().unwrap_or_default().to_owned());
    let checking = status.as_deref() == Some("pending");
    let summary = match status.as_deref() {
        Some("pending") => t("Checking environments…"),
        Some(_) => t("Connection checks passed"),
        None => t("Check access before saving"),
    };
    // One target: a failure reads "1 of 1 failed".
    let summary = if status.as_deref() == Some("failed") {
        "1 of 1 failed"
    } else {
        summary
    };
    let can_save =
        valid && !text(view, "dialog-name", cx).trim().is_empty() && !checking && !removed;

    let fresh = !view.inputs.contains_key("dialog-name");
    let name = input(
        view,
        "dialog-name",
        "Mac mini",
        false,
        false,
        theme,
        window,
        cx,
    );
    if fresh {
        focus(view, "dialog-name", window, cx);
    }
    let target = input(
        view,
        "dialog-target",
        t("user@host or SSH alias"),
        false,
        false,
        theme,
        window,
        cx,
    );
    let options_open = ssh_options_open(view);
    let options = options_open.then(|| {
        let identity = input(
            view,
            "dialog-identity",
            t("SSH config default"),
            false,
            false,
            theme,
            window,
            cx,
        );
        let port = input(
            view,
            "dialog-port",
            crate::i18n::meaning(0xe16c_2dd3_9013_fc32, "Default"),
            false,
            false,
            theme,
            window,
            cx,
        );
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .mt_3()
                    .flex()
                    .gap_3()
                    .child(div().flex_1().min_w_0().child(field(
                        t("Identity file"),
                        identity,
                        theme,
                    )))
                    .child(
                        div()
                            .w(dp(112.))
                            .flex_none()
                            .child(field(t("Port"), port, theme)),
                    ),
            )
            .child(div().mt_2().child(note(
                t("Optional. Resolved separately on each environment."),
                false,
                theme,
            )))
    });

    let test =
        widgets::outline_button("device-host-test", None, t("Test connection"), false, theme)
            .when(checking, |button| {
                button.child(icon("loader-circle", dp(12.), theme.foreground))
            })
            .when(!valid || checking, |button| button.opacity(0.64))
            .when(valid && !checking, |button| {
                button.on_click(cx.listener(|this, _, _, cx| test_draft(this, cx)))
            })
            .into_any_element();
    let error_open = view
        .scratch
        .get("dialog-error-open")
        .and_then(Value::as_bool)
        == Some(true);
    let results = check.map(|check| {
        let status = check["status"].as_str().unwrap_or_default();
        let failed = status == "failed";
        let (glyph, label) = match status {
            "pending" => ("loader-circle", t("Checking…")),
            "local" => ("monitor", t("Already available locally")),
            "failed" => ("x", t("Failed")),
            _ => ("check", t("Connected")),
        };
        let color = if failed {
            theme.destructive
        } else {
            theme.muted_foreground
        };
        div()
            .border_t_1()
            .border_color(fade(theme.border, 0.6))
            .px_3()
            .py(dp(10.))
            .text_xs()
            .line_height(dp(16.))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(environment.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap(dp(6.))
                            .text_color(color)
                            .child(icon(glyph, dp(12.), color))
                            .child(label),
                    ),
            )
            .when(status == "connected", |item| {
                let platforms = check["platforms"].as_array().cloned().unwrap_or_default();
                item.child(div().mt(dp(6.)).child(availability(&platforms, theme)))
            })
            .when(failed, |item| {
                item.child(
                    div()
                        .mt(dp(6.))
                        .flex()
                        .flex_col()
                        .child(disclosure(
                            "dialog-error-open",
                            t("Show error"),
                            error_open,
                            true,
                            theme,
                            cx,
                        ))
                        .when(error_open, |details| {
                            details.child(
                                div()
                                    .mt_1()
                                    .text_color(theme.muted_foreground)
                                    .child(check["error"].as_str().unwrap_or_default().to_owned()),
                            )
                        }),
                )
            })
            .into_any_element()
    });

    let header = wizard::header(
        if is_new {
            t("Add device host")
        } else {
            t("Edit device host")
        },
        Some(
            div()
                .child(format!(
                    "{} {}",
                    tr!("Connect from {environment}.", environment),
                    t("Hosts on the same machine are skipped.")
                ))
                .into_any_element(),
        ),
        None,
        theme,
    );
    let panel = div()
        .flex()
        .flex_col()
        .gap_4()
        .px_6()
        .pt_1()
        .pb_6()
        .child(field(t("Name"), name, theme))
        .child(field(t("SSH target"), target, theme))
        .child(
            div()
                .flex()
                .flex_col()
                .child(disclosure(
                    "dialog-ssh-options",
                    t("SSH options"),
                    options_open,
                    false,
                    theme,
                    cx,
                ))
                .children(options),
        )
        .child(check_box(summary, test, results, theme))
        .when(removed, |panel| {
            panel.child(note(t("This device host no longer exists."), true, theme))
        })
        .into_any_element();
    let footer = wizard::bordered_footer(
        vec![
            ghost("device-host-cancel", t("Cancel"), theme)
                .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
                .into_any_element(),
            button("device-host-save", t("Save host"), true, !can_save, theme)
                .when(can_save, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| save_draft(this, cx)))
                })
                .into_any_element(),
        ],
        theme,
    );
    wizard::card(
        "device-host-ssh-dialog",
        512.,
        vec![header, panel, footer],
        theme,
        cx,
    )
}

/// `testConnection` for the draft: `device.testHost` on this environment.
fn test_draft(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let (Some(host), key) = ssh_draft(view, cx) else {
        return;
    };
    put(
        view,
        "dialog-check",
        json!({ "key": key, "status": "pending" }),
    );
    view.scratch.remove("dialog-error-open");
    cx.notify();
    devices::call(
        view,
        "device.testHost",
        host,
        cx,
        move |this, result, cx| {
            // A closed or reopened editor drops a late answer.
            if wizard::kind(this).as_deref() != Some("device-host-ssh") {
                return;
            }
            let check = match result {
                Ok(summary) if summary["kind"] == "local" => {
                    json!({ "key": key, "status": "local" })
                }
                Ok(summary) => json!({
                    "key": key,
                    "status": "connected",
                    "platforms": summary["platforms"].clone(),
                }),
                Err(error) => json!({ "key": key, "status": "failed", "error": error }),
            };
            put(this, "dialog-check", check);
            cx.notify();
        },
    );
}

fn save_draft(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let (Some(mut host), _) = ssh_draft(view, cx) else {
        return;
    };
    host["label"] = json!(text(view, "dialog-name", cx).trim());
    let original = view.scratch.get("dialog-host-original").cloned();
    if devices::save_ssh_hosts(view, &host, false, original.as_ref(), cx) {
        wizard::close(view, cx);
    }
}

/// `SIGNED_IN_MESSAGES`.
fn signed_in(account: &Value) -> String {
    let name = account["signedInAs"].as_str().unwrap_or_default();
    match account["credentialSource"].as_str() {
        Some("env") => tr!(
            "Signed in as {account} with EXPO_TOKEN on the server.",
            account = name
        ),
        Some("eas-login") => tr!(
            "Signed in as {account} with the server's eas login.",
            account = name
        ),
        _ => tr!(
            "Signed in as {account} with the access token saved here.",
            account = name
        ),
    }
}

/// `requestCheck`: `device.easAccount` for the saved, new or cleared token.
fn check_account(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let host = view.scratch.get("dialog-host").cloned().unwrap_or_default();
    let is_new = host["new"].as_bool() == Some(true);
    let token = text(view, "dialog-token", cx).trim().to_owned();
    let input = match text(view, "dialog-token-state", cx).as_str() {
        _ if !token.is_empty() => json!({ "accessToken": token }),
        "cleared" => json!({ "accessToken": "" }),
        _ if is_new => json!({}),
        _ => json!({ "hostId": host["id"] }),
    };
    let run = view
        .scratch
        .get("dialog-account-run")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    put(view, "dialog-account-run", run);
    put(view, "dialog-account", json!({ "status": "checking" }));
    cx.notify();
    call_account(view, input, run, cx);
}

fn call_account(view: &mut SettingsView, input: Value, run: u64, cx: &mut Context<SettingsView>) {
    devices::call(
        view,
        "device.easAccount",
        input,
        cx,
        move |this, result, cx| {
            if wizard::kind(this).as_deref() != Some("device-host-eas")
                || this
                    .scratch
                    .get("dialog-account-run")
                    .and_then(Value::as_u64)
                    != Some(run)
            {
                return;
            }
            let account = match result {
                Ok(account) => json!({ "status": "signed-in", "account": account }),
                Err(error) => json!({ "status": "failed", "error": error }),
            };
            put(this, "dialog-account", account);
            cx.notify();
        },
    );
}

/// Checking on open names the saved project and shows a rejected credential before anything
/// is changed.
pub fn check_on_open(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let host = view.scratch.get("dialog-host").cloned().unwrap_or_default();
    let saved = host["accessToken"]
        .as_str()
        .is_some_and(|token| !token.is_empty())
        || host["accessToken"].is_object();
    let input = match (saved, host["new"].as_bool() == Some(true)) {
        (false, _) => json!({ "accessToken": "" }),
        (true, true) => json!({}),
        (true, false) => json!({ "hostId": host["id"] }),
    };
    put(view, "dialog-account-run", 1u64);
    put(view, "dialog-account", json!({ "status": "checking" }));
    call_account(view, input, 1, cx);
}

/// A token edit or a clear makes an earlier account answer stale.
fn reset_account(view: &mut SettingsView) {
    let run = view
        .scratch
        .get("dialog-account-run")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    put(view, "dialog-account-run", run);
    put(view, "dialog-account", json!({ "status": "idle" }));
}

fn number(view: &SettingsView, key: &str, cx: &gpui_kit::App) -> Option<i64> {
    text(view, key, cx).trim().parse().ok()
}

pub fn eas(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let host = view.scratch.get("dialog-host").cloned().unwrap_or_default();
    let is_new = host["new"].as_bool() == Some(true);
    let removed = !is_new
        && !view
            .value("easDeviceHosts", cx)
            .as_array()
            .is_some_and(|hosts| hosts.iter().any(|saved| saved["id"] == host["id"]));
    let label = text(view, "dialog-name", cx).trim().to_owned();
    let sessions = number(view, "dialog-sessions", cx);
    let session_minutes = number(view, "dialog-session-minutes", cx);
    let idle_minutes = number(view, "dialog-idle-minutes", cx);
    let in_range =
        |value: Option<i64>, max: i64| value.is_some_and(|value| (1..=max).contains(&value));
    let limits_ok = in_range(sessions, 20)
        && in_range(session_minutes, 115)
        && in_range(idle_minutes, 60)
        && idle_minutes < session_minutes;
    let valid = !label.is_empty() && limits_ok;
    let problem = (!valid).then(|| {
        if session_minutes.is_some_and(|minutes| minutes > 0)
            && idle_minutes.is_some_and(|idle| Some(idle) >= session_minutes)
        {
            t("Idle minutes must be smaller than session minutes.")
        } else {
            t("Give the host a label and limits within the ranges shown.")
        }
    });
    let account = view
        .scratch
        .get("dialog-account")
        .cloned()
        .unwrap_or_default();
    let account_status = account["status"].as_str().unwrap_or("idle").to_owned();
    let account_text = match account_status.as_str() {
        "signed-in" => signed_in(&account["account"]),
        "failed" => account["error"].as_str().unwrap_or_default().to_owned(),
        "checking" => t("Checking the Expo account…").to_owned(),
        _ => t("Check the Expo account before choosing a project.").to_owned(),
    };
    let apps = account["account"]["apps"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let token_cleared = text(view, "dialog-token-state", cx) == "cleared"
        && text(view, "dialog-token", cx).trim().is_empty();

    let fresh = !view.inputs.contains_key("dialog-name");
    let name = input(view, "dialog-name", "", false, false, theme, window, cx);
    if fresh {
        focus(view, "dialog-name", window, cx);
    }
    let fresh_token = !view.inputs.contains_key("dialog-token");
    let token_field = view.bare_text_field(
        "dialog-token",
        "",
        t("Optional"),
        window,
        cx,
        |this, next, cx| {
            put(this, "dialog-token", next);
            reset_account(this);
            cx.notify();
        },
    );
    if fresh_token && let Some(state) = view.inputs.get("dialog-token").cloned() {
        state.update(cx, |state, cx| state.set_masked(true, window, cx));
    }
    let token = widgets::field(theme, None)
        .flex_1()
        .min_w_0()
        .h(dp(32.))
        .px(dp(11.))
        .child(div().flex_1().min_w_0().child(token_field));
    let clear = (!token_cleared).then(|| {
        let hover = fade(theme.destructive, 0.1);
        div()
            .id("device-eas-clear-token")
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(dp(28.))
            .rounded(radius())
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(icon("x", dp(14.), theme.destructive))
            .on_click(cx.listener(|this, _, _, cx| {
                put(this, "dialog-token-state", "cleared");
                this.scratch.remove("dialog-token");
                this.inputs.remove("dialog-token");
                reset_account(this);
                cx.notify();
            }))
    });
    let limit = |view: &mut SettingsView,
                 key: &str,
                 label: &str,
                 window: &mut Window,
                 cx: &mut Context<SettingsView>| {
        let control = input(view, key, "", false, false, theme, window, cx);
        div().flex_1().min_w_0().child(field(label, control, theme))
    };
    let sessions_field = limit(view, "dialog-sessions", t("Sessions at once"), window, cx);
    let minutes_field = limit(
        view,
        "dialog-session-minutes",
        t("Session minutes"),
        window,
        cx,
    );
    let idle_field = limit(view, "dialog-idle-minutes", t("Idle minutes"), window, cx);

    let app = view
        .scratch
        .get("dialog-app")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let app_label = match &app {
        None => t("From the thread's project").to_owned(),
        Some(id) => apps
            .iter()
            .find(|candidate| candidate["id"] == id.as_str())
            .and_then(|candidate| candidate["fullName"].as_str())
            .unwrap_or(id)
            .to_owned(),
    };
    let menu_id = SharedString::from("device-eas-project");
    let menu_open = view.open_menu.as_ref() == Some(&menu_id);
    let mut options: Vec<(String, String)> = vec![(
        FROM_THREAD_PROJECT.to_owned(),
        t("From the thread's project").to_owned(),
    )];
    if let Some(id) = &app
        && !apps.iter().any(|candidate| candidate["id"] == id.as_str())
    {
        options.push((id.clone(), id.clone()));
    }
    options.extend(apps.iter().map(|candidate| {
        (
            candidate["id"].as_str().unwrap_or_default().to_owned(),
            candidate["fullName"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
        )
    }));
    let selected = app
        .clone()
        .unwrap_or_else(|| FROM_THREAD_PROJECT.to_owned());
    let project_popup = menu_open.then(|| {
        deferred(
            div().absolute().top(dp(32.)).left_0().right_0().child(
                crate::menu::surface(theme)
                    .id("device-eas-project-popup")
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .children(options.into_iter().enumerate().map(|(index, (id, label))| {
                        let checked = id == selected;
                        widgets::menu_item(
                            SharedString::from(format!("device-eas-project-{index}")),
                            None,
                            label,
                            checked,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_menu = None;
                            if id == FROM_THREAD_PROJECT {
                                this.scratch.remove("dialog-app");
                            } else {
                                put(this, "dialog-app", id.clone());
                            }
                            cx.notify();
                        }))
                    })),
            ),
        )
        .with_priority(1)
    });
    let project = div()
        .relative()
        .child(
            widgets::select_trigger(menu_id.clone(), None, app_label, 0., theme)
                .w_full()
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx))),
        )
        .children(project_popup);

    let check_button =
        widgets::outline_button("device-eas-check", None, t("Check account"), false, theme)
            .when(account_status == "checking", |button| {
                button
                    .opacity(0.64)
                    .child(icon("loader-circle", dp(12.), theme.foreground))
            })
            .when(account_status != "checking", |button| {
                button.on_click(cx.listener(|this, _, _, cx| check_account(this, cx)))
            })
            .into_any_element();
    let mut limits_note = t("Expo Simulators needs a paid Expo account. A session runs for up to 115 minutes and stops early when it is idle for the idle minutes, so idle minutes must be less than session minutes.").to_owned();
    if !is_new {
        limits_note.push(' ');
        limits_note.push_str(t(
            "Saving restarts this host and stops its running sessions.",
        ));
    }
    let can_save = valid && !removed;

    let header = wizard::header(
        if is_new { t("Add Expo host") } else { t("Edit Expo host") },
        Some(
            div()
                .child(t("The environment's server signs in to Expo and starts the sessions. Without a token here it uses EXPO_TOKEN, then its eas login."))
                .into_any_element(),
        ),
        None,
        theme,
    );
    let panel = div()
        .flex()
        .flex_col()
        .gap_4()
        .px_6()
        .pt_1()
        .pb_6()
        .child(field(t("Name"), name, theme))
        .child(field(
            t("Expo access token"),
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(token)
                .children(clear)
                .into_any_element(),
            theme,
        ))
        .child(check_box(account_text, check_button, None, theme))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(dp(6.))
                .child(div().text_sm().line_height(dp(20.)).text_color(theme.foreground).child(t("Expo project")))
                .child(project)
                .child(note(
                    t("Sessions bill the project's Expo account. \"From the thread's project\" reads extra.eas.projectId from the project's app config."),
                    false,
                    theme,
                )),
        )
        .child(
            div()
                .flex()
                .gap_3()
                .child(sessions_field)
                .child(minutes_field)
                .child(idle_field),
        )
        .child(note(limits_note, false, theme))
        .children(problem.map(|problem| note(problem, true, theme)))
        .when(removed, |panel| {
            panel.child(note(t("This device host no longer exists."), true, theme))
        })
        .into_any_element();
    let footer = wizard::bordered_footer(
        vec![
            ghost("device-eas-cancel", t("Cancel"), theme)
                .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
                .into_any_element(),
            button("device-eas-save", t("Save host"), true, !can_save, theme)
                .when(can_save, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| save_eas(this, cx)))
                })
                .into_any_element(),
        ],
        theme,
    );
    wizard::card(
        "device-host-eas-dialog",
        512.,
        vec![header, panel, footer],
        theme,
        cx,
    )
}

fn save_eas(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let host = view.scratch.get("dialog-host").cloned().unwrap_or_default();
    let token = text(view, "dialog-token", cx).trim().to_owned();
    let cleared = text(view, "dialog-token-state", cx) == "cleared";
    let mut next = json!({
        "kind": "eas",
        "id": host["id"],
        "label": text(view, "dialog-name", cx).trim(),
        "accessToken": if token.is_empty() { json!("") } else { json!(token) },
        "maxConcurrentSessions": number(view, "dialog-sessions", cx),
        "maxSessionMinutes": number(view, "dialog-session-minutes", cx),
        "idleMinutes": number(view, "dialog-idle-minutes", cx),
    });
    if let Some(app) = view.scratch.get("dialog-app").and_then(Value::as_str) {
        next["appId"] = json!(app);
    }
    // A saved token arrives redacted; only a replacement or a clear changes it.
    let keep_token = token.is_empty() && !cleared;
    devices::save_eas_hosts(view, &next, false, keep_token, cx);
    wizard::close(view, cx);
}
