//! The provider editor's Setup rows: `ProviderSetupSection` (environment, runtime install,
//! account) and `ProviderAuthenticationSection` (account sign-in), from the server's
//! `provider.install.subscribe` / `provider.auth.subscribe` snapshots.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, IntoElement, ParentElement, SharedString, StatefulInteractiveElement,
    Styled, Window, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::config::ServerProvider;

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView};
use crate::theme::Theme;

/// What `useEnvironmentQuery` shows for a failed request.
const REQUEST_FAILED: &str = "The environment request failed.";

fn setup(live: Option<&ServerProvider>) -> &Value {
    live.and_then(|live| live.extra.get("setup"))
        .unwrap_or(&Value::Null)
}

/// The snapshot of a setup subscription: `Ok(None)` while loading, `Err` when it failed.
fn snapshot(
    view: &mut SettingsView,
    method: &'static str,
    id: &str,
    cx: &mut Context<SettingsView>,
) -> Result<Option<Value>, ()> {
    match super::providers::subscription(view, method, id, cx) {
        Some(Load::Ready(value)) => Ok(Some(value.clone())),
        Some(Load::Failed(_)) => Err(()),
        _ => Ok(None),
    }
}

fn retry(view: &mut SettingsView, id: &str, cx: &mut Context<SettingsView>) {
    view.data.remove(&format!("provider.auth.subscribe:{id}"));
    view.data
        .remove(&format!("provider.install.subscribe:{id}"));
    cx.notify();
}

#[allow(clippy::too_many_arguments)]
pub fn rows(
    view: &mut SettingsView,
    id: &str,
    driver: &str,
    instance: &Value,
    live: Option<&ServerProvider>,
    enabled: bool,
    environment: &str,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let setup_info = setup(live).clone();
    let label = super::providers::driver_label(driver);
    if driver == "antigravity"
        || (driver == "codex" && instance["config"]["setupMode"] == "managed")
    {
        let name = if driver == "antigravity" {
            "Antigravity".to_owned()
        } else {
            label
        };
        return setup_section(
            view,
            id,
            driver,
            instance,
            live,
            enabled,
            environment,
            &name,
            true,
            theme,
            window,
            cx,
        );
    }
    if setup_info["canInstall"].as_bool() == Some(true) {
        let name = live
            .and_then(|live| live.display_name.clone())
            .filter(|_| super::providers::driver_label(driver) == driver)
            .unwrap_or(label);
        return setup_section(
            view,
            id,
            driver,
            instance,
            live,
            enabled,
            environment,
            &name,
            false,
            theme,
            window,
            cx,
        );
    }
    if let Some(live) = live
        && (setup_info["canAuthenticate"].as_bool() == Some(true)
            || (live.driver == "acpRegistry" && live.installed))
    {
        return authentication(view, id, live, environment, theme, cx);
    }
    if driver == "cursor" && setup_info["canAuthenticate"].as_bool() == Some(false) {
        return vec![
            Row::new(t("Grok Build account"))
                .description(
                    t("Using CURSOR_API_KEY. Remove it from this provider's environment to use browser sign-in."),
                )
                .render(theme),
        ];
    }
    Vec::new()
}

/// `ProviderSetupSection`.
#[allow(clippy::too_many_arguments)]
fn setup_section(
    view: &mut SettingsView,
    id: &str,
    driver: &str,
    instance: &Value,
    live: Option<&ServerProvider>,
    enabled: bool,
    environment: &str,
    name: &str,
    managed_runtime: bool,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let enable = (!enabled).then(|| {
        let id = id.to_owned();
        let instance = instance.clone();
        widgets::outline_button(
            SharedString::from(format!("provider-{id}-enable")),
            None,
            tr!("Enable {name}", name),
            false,
            theme,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            let mut next = instance.clone();
            next["enabled"] = Value::Bool(true);
            super::providers::persist(this, &id, next, cx);
        }))
    });
    let mut rows = vec![
        Row::new(t("Environment"))
            .description(t("Device that runs this provider."))
            .control(
                div()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap_2()
                    .text_xs()
                    .line_height(dp(16.))
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(environment.to_owned()),
                    )
                    .children(enable),
            )
            .render(theme),
    ];
    let Some(live) = live.filter(|live| live.extra.contains_key("setup")) else {
        rows.push(
            Row::new(t("Update required"))
                .description(tr!("Update this environment to manage {name}.", name))
                .render(theme),
        );
        return rows;
    };
    let auth = snapshot(view, "provider.auth.subscribe", id, cx);
    let install = snapshot(view, "provider.install.subscribe", id, cx);
    let query_error = auth.is_err() || install.is_err();
    let installation = install.clone().ok().flatten();
    let auth_state = auth.clone().ok().flatten();
    let phase = installation
        .as_ref()
        .and_then(|state| state["phase"].as_str())
        .unwrap_or_default()
        .to_owned();
    let install_active = matches!(phase.as_str(), "downloading" | "extracting" | "verifying");
    let auth_active = matches!(
        auth_state
            .as_ref()
            .and_then(|state| state["phase"].as_str()),
        Some("starting" | "waiting" | "verifying")
    );
    let binary = instance["config"]["binaryPath"]
        .as_str()
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let custom_binary = !binary.is_empty();
    let installed_version = installation
        .as_ref()
        .and_then(|state| state["installedVersion"].as_str())
        .map(str::to_owned);
    let installed = live.installed || (!custom_binary && installed_version.is_some());
    let mb = |bytes: f64| format!("{:.1}", bytes / 1_000_000.);
    let total = installation
        .as_ref()
        .and_then(|state| state["totalBytes"].as_f64());
    let downloaded = installation
        .as_ref()
        .and_then(|state| state["downloadedBytes"].as_f64())
        .unwrap_or(0.);
    let message = match installation.as_ref() {
        None => tr!("Checking {name}.", name),
        Some(_) if phase == "downloading" => match total {
            None => tr!("Downloading {downloaded} MB.", downloaded = mb(downloaded)),
            Some(total) => tr!(
                "Downloading {downloaded} MB of {total} MB.",
                downloaded = mb(downloaded),
                total = mb(total)
            ),
        },
        Some(_) if phase == "extracting" => tr!("Extracting {name}.", name),
        Some(_) if phase == "verifying" => tr!("Checking {name}.", name),
        Some(_) if installed => t("Installed.").into(),
        Some(_) if custom_binary => {
            if enabled {
                tr!("The configured {name} binary is unavailable.", name)
            } else {
                tr!("The configured {name} binary has not been checked.", name)
            }
        }
        Some(_) => match total.filter(|total| *total > 0.) {
            Some(total) => tr!("{size} MB download.", size = (total / 1_000_000.).ceil()),
            None => t("Not installed.").into(),
        },
    };
    let can_install = setup(Some(live))["canInstall"].as_bool() == Some(true);
    let pending = view
        .scratch
        .contains_key(&format!("provider-{id}-setup-pending"));
    let disabled = pending || query_error;
    let install_label = if let Some(version) = &installed_version {
        let latest = installation
            .as_ref()
            .and_then(|state| state["version"].as_str());
        if latest.is_some_and(|latest| latest != version) {
            tr!("Update {name}", name)
        } else {
            tr!("Reinstall {name}", name)
        }
    } else if phase == "failed" || phase == "cancelled" {
        t("Retry installation").into()
    } else if installed {
        t("Install managed runtime").into()
    } else {
        tr!("Install {name}", name)
    };
    let show_install = !install_active
        && can_install
        && !custom_binary
        && (managed_runtime
            || !installed
            || (installed_version.is_some() && driver != "claudeAgent" && driver != "codex"));
    let operation = installation
        .as_ref()
        .and_then(|state| state["operationId"].as_str())
        .map(str::to_owned);
    let action: Option<AnyElement> = if install_active && operation.is_some() {
        let id = id.to_owned();
        let operation = operation.clone().unwrap_or_default();
        Some(
            wide_button(
                format!("provider-{id}-cancel-install"),
                t("Cancel installation"),
                disabled,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                run_setup(
                    this,
                    &id,
                    "provider.install.cancel",
                    json!({ "instanceId": id, "operationId": operation }),
                    cx,
                );
            }))
            .into_any_element(),
        )
    } else if show_install {
        let id = id.to_owned();
        Some(
            wide_button(
                format!("provider-{id}-install"),
                &install_label,
                disabled || auth_active,
                theme,
            )
            .when(!(disabled || auth_active), |button| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    run_setup(
                        this,
                        &id,
                        "provider.install.start",
                        json!({ "instanceId": id }),
                        cx,
                    );
                }))
            })
            .into_any_element(),
        )
    } else {
        None
    };
    let mut status = div().flex().flex_col().gap_2();
    if custom_binary {
        status = status.child(t(
            "Uses the custom binary path below. Installation keeps that path.",
        ));
    }
    if !installed && !can_install && !custom_binary {
        status = status.child(t(
            "Automatic installation unavailable. Set a binary path or use another environment.",
        ));
    }
    let detail_message = installation
        .as_ref()
        .and_then(|state| state["message"].as_str())
        .filter(|text| !install_active && *text != message)
        .map(str::to_owned);
    let progress = (phase == "downloading" && total.is_some_and(|total| total > 0.)).then(|| {
        let fraction = (downloaded / total.unwrap_or(1.)).clamp(0., 1.) as f32;
        div()
            .w_full()
            .h(dp(4.))
            .rounded_full()
            .bg(theme.muted)
            .child(
                div()
                    .h_full()
                    .w(gpui_kit::relative(fraction))
                    .rounded_full()
                    .bg(theme.primary),
            )
    });
    let runtime = Row::new(t("Runtime"))
        .description(tr!("Install and manage {name}.", name))
        // Always present, so an empty status still adds its 6px like the web's.
        .status(status)
        .control(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .map(|control| {
                    if widgets::is_narrow() {
                        control.w_full()
                    } else {
                        control.w(dp(224.)).text_right()
                    }
                })
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(div().min_h(dp(16.)).child(message))
                .child(div().h(dp(4.)).children(progress))
                .children(detail_message)
                .child(
                    div()
                        .flex()
                        .min_h(dp(28.))
                        .gap_2()
                        .child(div().w(dp(28.)).flex_none())
                        .child(div().flex_1().min_w_0().children(action)),
                ),
        );
    rows.push(runtime.render(theme));
    rows.extend(authentication(view, id, live, environment, theme, cx));
    let error = view
        .scratch
        .get(&format!("provider-{id}-setup-error"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| query_error.then(|| t(REQUEST_FAILED).to_owned()));
    if let Some(error) = error {
        let id = id.to_owned();
        rows.push(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .px_4()
                .py_3()
                .text_xs()
                .line_height(dp(16.))
                .child(div().text_color(theme.destructive).child(error))
                .when(query_error, |block| {
                    block.child(
                        div().flex().child(
                            widgets::outline_button(
                                SharedString::from(format!("provider-{id}-retry-setup")),
                                None,
                                t("Retry setup status"),
                                false,
                                theme,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| retry(this, &id, cx))),
                        ),
                    )
                })
                .into_any_element(),
        );
    }
    rows
}

/// `Button size="sm" variant="outline"` filling its cell.
fn wide_button(
    id: String,
    label: &str,
    disabled: bool,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    widgets::outline_button(SharedString::from(id), None, label.to_owned(), false, theme)
        .w_full()
        .when(disabled, |button| button.opacity(0.64).cursor_default())
}

fn run_setup(
    view: &mut SettingsView,
    id: &str,
    method: &'static str,
    payload: Value,
    cx: &mut Context<SettingsView>,
) {
    let pending = format!("provider-{id}-setup-pending");
    let error_key = format!("provider-{id}-setup-error");
    if view.scratch.contains_key(&pending) {
        return;
    }
    view.scratch.insert(pending.clone(), Value::Bool(true));
    view.scratch.remove(&error_key);
    let weak = cx.entity().downgrade();
    let id = id.to_owned();
    view.session.update(cx, |session, cx| {
        session.rpc(method, payload, cx, move |_, result, cx| {
            cx.defer(move |cx| {
                let _ = weak.update(cx, |view, cx| {
                    view.scratch.remove(&pending);
                    if let Err(error) = result {
                        view.scratch.insert(error_key, Value::from(error));
                    }
                    retry(view, &id, cx);
                });
            });
        });
    });
    cx.notify();
}

/// `ProviderAuthenticationSection`: the Account row.
fn authentication(
    view: &mut SettingsView,
    id: &str,
    live: &ServerProvider,
    environment: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let query = snapshot(view, "provider.auth.subscribe", id, cx);
    let auth = query.clone().ok().flatten().unwrap_or(Value::Null);
    let query_error = query.is_err();
    let phase = auth["phase"].as_str().unwrap_or_default().to_owned();
    let active = matches!(phase.as_str(), "starting" | "waiting" | "verifying");
    let signed_in = live.auth.status == "authenticated"
        || (live.auth.status == "unknown" && phase == "succeeded");
    let methods = auth["methods"].as_array().cloned();
    let discovering =
        live.driver == "acpRegistry" && !active && !signed_in && !query_error && methods.is_none();
    let setup_info = setup(Some(live));
    let needs_external = !active
        && !signed_in
        && (setup_info["canAuthenticate"].as_bool() == Some(false)
            || (live.driver == "acpRegistry" && methods.as_ref().is_some_and(Vec::is_empty)));
    let auth_type = live.auth.extra.get("type").and_then(Value::as_str);
    let credentials = live.driver == "antigravity"
        && matches!(auth_type, Some("gemini-api-key" | "agent-platform"));
    let interaction = auth["interaction"]["type"].as_str();
    let description = if active {
        match phase.as_str() {
            "starting" => auth["message"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if credentials {
                        t("Connecting…").into()
                    } else {
                        t("Starting sign-in…").into()
                    }
                }),
            "verifying" if credentials => t("Checking credentials and loading models…").into(),
            "verifying" => t("Checking your account…").into(),
            _ => match interaction {
                Some("terminal") => t("Complete sign-in in the terminal below.").into(),
                Some("credentials") => t("Enter your credentials below.").into(),
                _ => t("Finish signing in in your browser.").into(),
            },
        }
    } else if signed_in {
        match live
            .auth
            .extra
            .get("email")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|email| !email.is_empty())
        {
            Some(email) => tr!("Signed in as {}", _ = email),
            None => t("Signed in.").into(),
        }
    } else if discovering {
        t("Discovering sign-in methods…").into()
    } else if needs_external {
        t("No in-app sign-in advertised. Follow the provider's docs to finish setup.").into()
    } else if credentials {
        tr!("Connect on {environment} to load models.", environment)
    } else {
        tr!("Sign in on {environment}.", environment)
    };
    let pending = view
        .scratch
        .contains_key(&format!("provider-{id}-auth-pending"));
    let disabled = pending || query_error || discovering;
    let mut controls = div().flex().flex_wrap().items_center().gap(dp(6.));
    let url = auth["interaction"]["url"]
        .as_str()
        .or(auth["authorizationUrl"].as_str())
        .map(str::to_owned);
    if let Some(url) = url.clone() {
        controls = controls.child(
            widgets::outline_button(
                SharedString::from(format!("provider-{id}-open-browser")),
                None,
                t("Open browser"),
                false,
                theme,
            )
            .when(disabled, |button| button.opacity(0.64))
            .on_click(move |_, _, cx| cx.open_url(&url)),
        );
    }
    let docs = setup_info["documentationUrl"].as_str().map(str::to_owned);
    if needs_external && let Some(docs) = docs {
        controls = controls.child(
            widgets::outline_button(
                SharedString::from(format!("provider-{id}-docs")),
                None,
                t("Open docs"),
                false,
                theme,
            )
            .on_click(move |_, _, cx| cx.open_url(&docs)),
        );
    } else if active && let Some(flow) = auth["flowId"].as_str().map(str::to_owned) {
        let id = id.to_owned();
        controls = controls.child(
            widgets::ghost_button(
                SharedString::from(format!("provider-{id}-auth-cancel")),
                None,
                Some(t("Cancel").into()),
                28.,
                theme,
            )
            .text_sm()
            .text_color(theme.muted_foreground)
            .on_click(cx.listener(move |this, _, _, cx| {
                run_auth(
                    this,
                    &id,
                    "provider.auth.cancel",
                    json!({ "instanceId": id, "flowId": flow }),
                    cx,
                );
            })),
        );
    } else if !active && !needs_external && setup_info["canAuthenticate"].as_bool() != Some(false) {
        let label = if signed_in {
            t("Change account")
        } else if phase == "failed" || phase == "cancelled" {
            if credentials {
                t("Retry connection")
            } else {
                t("Retry sign-in")
            }
        } else if credentials {
            crate::i18n::meaning(0x5469_6ff0_d5fe_1b8e, "Connect")
        } else {
            crate::i18n::meaning(0xd2c6_0c72_dce5_6502, "Sign in")
        };
        let blocked = disabled || !live.enabled || !live.installed || auth.is_null();
        let id = id.to_owned();
        controls = controls.child(
            widgets::outline_button(
                SharedString::from(format!("provider-{id}-sign-in")),
                None,
                label,
                false,
                theme,
            )
            .when(blocked, |button| button.opacity(0.64).cursor_default())
            .when(!blocked, |button| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    run_auth(
                        this,
                        &id,
                        "provider.auth.start",
                        json!({ "instanceId": id, "callbackMode": "loopback" }),
                        cx,
                    );
                }))
            }),
        );
    }
    let can_logout = live
        .auth
        .extra
        .get("canLogout")
        .and_then(Value::as_bool)
        .or_else(|| setup_info["canAuthenticate"].as_bool())
        .unwrap_or(false);
    if !active && signed_in && can_logout {
        let id_owned = id.to_owned();
        let name = live
            .display_name
            .clone()
            .unwrap_or_else(|| live.driver.clone());
        let environment = environment.to_owned();
        controls = controls.child(
            widgets::ghost_button(
                SharedString::from(format!("provider-{id}-sign-out")),
                None,
                Some(t("Sign out").into()),
                28.,
                theme,
            )
            .text_sm()
            .on_click(cx.listener(move |this, _, _, cx| {
                let id = id_owned.clone();
                let (title, text) = crate::i18n::question(&tr!("Sign out of {provider} on {environment}? This stops running threads that share this sign-in. Thread history is kept.", provider = name, environment));
                this.confirm(
                    title,
                    text,
                    move |this, cx| {
                        run_auth(
                            this,
                            &id,
                            "provider.auth.logout",
                            json!({ "instanceId": id }),
                            cx,
                        );
                    },
                    cx,
                );
            })),
        );
    }
    let error = view
        .scratch
        .get(&format!("provider-{id}-auth-error"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| query_error.then(|| t(REQUEST_FAILED).to_owned()));
    let mut row = Row::new(t("Account"))
        .description(description)
        .control(controls);
    if phase == "failed"
        && let Some(message) = auth["message"].as_str()
    {
        row = row.children(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(message.to_owned()),
        );
    }
    let user_code = (interaction == Some("deviceCode"))
        .then(|| auth["interaction"]["userCode"].as_str().map(str::to_owned))
        .flatten();
    if error.is_some() || user_code.is_some() {
        row = row.children(
            div()
                .flex()
                .flex_col()
                .pb_2()
                .children(user_code.map(|code| {
                    div()
                        .py_2()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(tr!("Enter code {} in your browser.", _ = code))
                }))
                .children(error.map(|error| {
                    div()
                        .pt_2()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.destructive)
                        .child(error)
                })),
        );
    }
    vec![row.render(theme)]
}

fn run_auth(
    view: &mut SettingsView,
    id: &str,
    method: &'static str,
    payload: Value,
    cx: &mut Context<SettingsView>,
) {
    let pending = format!("provider-{id}-auth-pending");
    let error_key = format!("provider-{id}-auth-error");
    if view.scratch.contains_key(&pending) {
        return;
    }
    view.scratch.insert(pending.clone(), Value::Bool(true));
    view.scratch.remove(&error_key);
    let weak = cx.entity().downgrade();
    let id = id.to_owned();
    view.session.update(cx, |session, cx| {
        session.rpc(method, payload, cx, move |_, result, cx| {
            let _ = weak.update(cx, |view, cx| {
                view.scratch.remove(&pending);
                if let Err(error) = result {
                    view.scratch.insert(error_key, Value::from(error));
                }
                view.data.remove(&format!("provider.auth.subscribe:{id}"));
                cx.notify();
            });
        });
    });
    cx.notify();
}
