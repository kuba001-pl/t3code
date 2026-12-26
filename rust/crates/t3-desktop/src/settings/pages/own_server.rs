//! Who else reaches this computer's server: Network access, Tailscale HTTPS and the switch for the
//! server itself (`ConnectionsSettings`, `LocalEnvironmentSetting`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::{Value, json};

use super::{dialogs, wizard};
use crate::dialog::Action;
use crate::i18n::t;
use crate::local_server::{self, Endpoint, Exposure, Home, NETWORK, Status, TAILSCALE_HTTPS};
use crate::prefs::dp;
use crate::session::Machine;
use crate::settings::SettingsView;
use crate::settings::widgets::{self, Row};
use crate::theme::Theme;
use crate::ui::Tipped;

pub const DIALOG: &str = "tailscale-serve";
const PORT: &str = "dialog-tailscale-port";
/// "Default" as the badge of an address.
const DEFAULT_BADGE: u64 = 0xbfe2_6ebd_9eb9_7d4f;
const UNFOLDED: &str = "network-endpoints";

#[derive(Default)]
pub struct State {
    exposure: Option<Exposure>,
    error: Option<String>,
    /// The addresses were asked for since the server was last started.
    asked: bool,
}

/// Reads the addresses once the server is ready, and again after each start.
fn follow(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let status = local_server::status(cx).map(|status| status.borrow().clone());
    let Some(Status::Ready(access)) = status else {
        view.own_server.asked = false;
        return;
    };
    let Some(home) = local_server::home(cx).cloned() else {
        return;
    };
    if std::mem::replace(&mut view.own_server.asked, true) {
        return;
    }
    let port = access.url.port_or_known_default().unwrap_or_default();
    let read = crate::bridge::spawn(local_server::exposure(home, port, access.environment_id));
    cx.spawn(async move |this, cx| {
        let found = read.await;
        let _ = this.update(cx, |this, cx| {
            this.own_server.exposure = found.or(this.own_server.exposure.take());
            cx.notify();
        });
    })
    .detach();
}

/// Saves settings the server reads at its start, and starts it again.
fn change(view: &mut SettingsView, settings: Value, cx: &mut Context<SettingsView>) {
    let Some(home) = local_server::home(cx).cloned() else {
        return;
    };
    match home.save_settings(settings) {
        Ok(()) => {
            view.own_server.error = None;
            view.own_server.asked = false;
            local_server::restart(cx);
        }
        Err(error) => {
            view.own_server.error = Some(format!(
                "{} {error}",
                t("Failed to update network exposure.")
            ));
        }
    }
    cx.notify();
}

fn ask(
    title: &'static str,
    text: &'static str,
    answer: Action,
    then: impl Fn(&mut SettingsView, &mut Context<SettingsView>) + 'static,
    cx: &mut Context<SettingsView>,
) {
    cx.emit(crate::settings::SettingsEvent::Confirm {
        title: title.into(),
        description: text.into(),
        answer: Some(answer),
        action: crate::settings::ConfirmAction::Run(std::rc::Rc::new(then)),
    });
}

fn answer(label: &'static str, destructive: bool) -> Action {
    Action {
        label,
        destructive,
        small: false,
    }
}

fn ask_network(_: &mut SettingsView, on: bool, cx: &mut Context<SettingsView>) {
    let (title, text, label, mode) = if on {
        (
            t("Enable network access?"),
            t(
                "Let your other devices connect to T3 Code over the network. Pair devices to give them access. T3 Code will restart.",
            ),
            t("Restart and enable"),
            "network-accessible",
        )
    } else {
        (
            t("Disable network access?"),
            t(
                "Devices connected over your local network will disconnect. Existing tunnels, such as T3 Connect or Tailscale HTTPS, keep working. T3 Code will restart.",
            ),
            t("Restart and disable"),
            "local-only",
        )
    };
    let then = move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
        if on && !local_server::has_network_address() {
            let port = local_server::port(cx).unwrap_or_default();
            this.own_server.error = Some(format!(
                "No reachable network address is available for desktop network access on port {port}."
            ));
            return cx.notify();
        }
        change(this, json!({"serverExposureMode": mode}), cx);
    };
    ask(title, text, answer(label, false), then, cx);
}

fn ask_tailscale_off(cx: &mut Context<SettingsView>) {
    ask(
        t("Disable Tailscale HTTPS?"),
        t("T3 Code will restart the local backend without Tailscale Serve."),
        answer(t("Restart and disable"), true),
        |this, cx| change(this, json!({"tailscaleServeEnabled": false}), cx),
        cx,
    );
}

/// `managedCapabilityDenial(policy, "remoteClients")`.
fn denial(machine: &Machine) -> Option<String> {
    let policy = &machine.server_config["managedPolicy"];
    let clients = policy["limits"]["clients"].as_array()?;
    let organization = policy["organization"].as_str().unwrap_or_default();
    (!clients.iter().any(|client| client == "remote")).then(|| {
        tr!(
            "{organization}'s policy does not allow connecting from other devices.",
            organization
        )
    })
}

/// A switch that a policy may hold; what is on can always be turned off.
fn switch(
    id: &'static str,
    on: Option<bool>,
    denied: Option<&String>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
    turn: fn(&mut SettingsView, bool, &mut Context<SettingsView>),
) -> AnyElement {
    let checked = on == Some(true);
    let denied = denied.filter(|_| !checked);
    let disabled = on.is_none() || denied.is_some();
    let switch = widgets::switch(id, checked, disabled, theme).when(!disabled, |switch| {
        switch.on_click(cx.listener(move |this, _, _, cx| turn(this, !checked, cx)))
    });
    match denied {
        Some(reason) => switch.tip(reason.clone()).into_any_element(),
        None => switch.into_any_element(),
    }
}

/// The rows of "Sharing & access" about this computer's own server; none when it is not `machine`.
pub fn rows(
    view: &mut SettingsView,
    machine: &Machine,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<Vec<AnyElement>> {
    if !machine.saved.own {
        return None;
    }
    follow(view, cx);
    let denied = denial(machine);
    let state = &view.own_server;
    let exposure = state.exposure.clone();
    let on = exposure
        .as_ref()
        .map(|exposure| exposure.settings.network_access);
    let row = Row::new(t("Network access"))
        .status_when(state.error.clone())
        .control(switch(
            "network-access",
            on,
            denied.as_ref(),
            theme,
            cx,
            ask_network,
        ));
    let row = match &exposure {
        None => row.description(t("Loading…")),
        Some(exposure) if !exposure.settings.network_access => {
            row.description(t("Limited to this machine."))
        }
        Some(exposure) => row.description_element(reachable(view, exposure, theme, cx)),
    };
    let mut rows = vec![row.render(theme)];
    if let Some(exposure) = &exposure
        && view.unfolded.contains(UNFOLDED)
    {
        rows.extend(endpoints(exposure, theme, cx));
    }
    rows.push(tailscale_row(exposure.as_ref(), denied.as_ref(), theme, cx));
    Some(rows)
}

/// `NetworkAccessDescription`.
fn reachable(
    view: &SettingsView,
    exposure: &Exposure,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let network = exposure.network();
    let chosen = exposure.settings.endpoint.as_deref();
    let Some(endpoint) = local_server::select_endpoint(network.iter().copied(), chosen) else {
        return div()
            .child(t("Exposed on all interfaces."))
            .into_any_element();
    };
    let more = network.len() - 1;
    let open = view.unfolded.contains(UNFOLDED);
    let address = div().min_w_0().truncate().child(endpoint.url.clone());
    let summary = div()
        .id("network-endpoints-toggle")
        .flex()
        .min_w_0()
        .items_baseline()
        .gap_2()
        .child(address)
        .when(more > 0, |summary| {
            let (border, hover) = (theme.muted_foreground.opacity(0.6), theme.foreground);
            summary
                .border_b_1()
                .border_dashed()
                .border_color(border)
                .cursor_pointer()
                .hover(move |style| style.text_color(hover).border_color(hover))
                .child(
                    div()
                        .flex_none()
                        .font_weight(FontWeight::MEDIUM)
                        .child(if open {
                            SharedString::from(t("Hide"))
                        } else {
                            format!("+{more}").into()
                        }),
                )
                .on_click(cx.listener(|this, _, _, cx| this.toggle_fold(UNFOLDED, cx)))
        });
    div()
        .flex()
        .min_w_0()
        .items_baseline()
        .gap_1()
        .child(div().flex_none().child(t("Reachable at")))
        .child(summary)
        .into_any_element()
}

/// `AdvertisedEndpointListRow` of each network address.
fn endpoints(
    exposure: &Exposure,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let default = exposure.pairing().map(|endpoint| endpoint.key.clone());
    let rows = exposure
        .network()
        .into_iter()
        .enumerate()
        .map(|(index, endpoint)| {
            let is_default = default.as_ref() == Some(&endpoint.key);
            let key = endpoint.key.clone();
            let badge = || {
                div()
                    .flex()
                    .h(dp(24.))
                    .items_center()
                    .px(dp(6.))
                    .rounded(dp(6.))
                    .border_1()
                    .border_color(theme.primary.opacity(0.3))
                    .bg(theme.primary.opacity(0.1))
                    .text_size(dp(10.))
                    .text_color(theme.primary)
                    .child(crate::i18n::meaning(DEFAULT_BADGE, "Default"))
                    .into_any_element()
            };
            let choose = |cx: &mut Context<SettingsView>| {
                let id = ("endpoint-default", index);
                widgets::outline_button(id, None, t("Set as default"), true, theme)
                    .on_click(cx.listener(move |this, _, _, cx| choose_endpoint(this, &key, cx)))
                    .into_any_element()
            };
            div()
                .relative()
                .flex()
                .min_h(dp(52.))
                .items_center()
                .gap_3()
                .px_4()
                .py_3()
                .when(endpoint.is_public(), |row| {
                    row.bg(theme.muted.opacity(0.15))
                })
                .when(is_default, |row| {
                    row.child(
                        div()
                            .absolute()
                            .left_0()
                            .top_2()
                            .bottom_2()
                            .w(dp(4.))
                            .rounded_r_full()
                            .bg(theme.primary),
                    )
                })
                .child(
                    div()
                        .flex_none()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(endpoint.label),
                )
                .child(
                    div()
                        .id(("endpoint-url", index))
                        .tip(endpoint.url.clone())
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(endpoint.url.clone()),
                )
                // Nobody has looked whether it leads here.
                .children(endpoint.is_public().then(|| {
                    div()
                        .flex()
                        .flex_none()
                        .h(dp(24.))
                        .items_center()
                        .px(dp(6.))
                        .rounded(dp(6.))
                        .border_1()
                        .border_color(widgets::fade(theme.border, 0.7))
                        .text_size(dp(10.))
                        .text_color(theme.muted_foreground)
                        .child(t("Setup required"))
                }))
                .child(div().flex_1())
                .child(if is_default { badge() } else { choose(cx) })
                .into_any_element()
        });
    rows.collect()
}

fn choose_endpoint(view: &mut SettingsView, key: &str, cx: &mut Context<SettingsView>) {
    let saved = local_server::home(cx).map(|home: &Home| home.choose_endpoint(key));
    if let Some(Err(error)) = saved {
        view.own_server.error = Some(error.to_string());
    } else if let Some(exposure) = &mut view.own_server.exposure {
        exposure.settings.endpoint = Some(key.to_owned());
    }
    cx.notify();
}

fn tailscale_row(
    exposure: Option<&Exposure>,
    denied: Option<&String>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let endpoint = exposure.and_then(Exposure::tailscale);
    let unchecked = exposure.is_some_and(|exposure| {
        !exposure.settings.network_access && !exposure.settings.tailscale_serve
    });
    let row = Row::new(t("Tailscale HTTPS"));
    let Some(endpoint) = endpoint else {
        return row
            .description(if unchecked {
                t("Turn on Network access to detect Tailscale.")
            } else {
                t("Start Tailscale to set up HTTPS access through MagicDNS.")
            })
            .render(theme);
    };
    let turn = |this: &mut SettingsView, on: bool, cx: &mut Context<SettingsView>| {
        if on {
            wizard::open(this, DIALOG, cx);
        } else {
            ask_tailscale_off(cx);
        }
    };
    let on = Some(endpoint.available);
    row.description(if endpoint.available {
        endpoint.url.clone()
    } else {
        t("Use Tailscale Serve to expose this backend through a MagicDNS HTTPS URL.").into()
    })
    .control(switch("tailscale-https", on, denied, theme, cx, turn))
    .render(theme)
}

/// "Set up Tailscale HTTPS?": the port Tailscale serves the backend on.
pub fn dialog(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let exposure = view.own_server.exposure.as_ref();
    let saved = exposure.map_or(443, |exposure| exposure.settings.tailscale_port);
    let endpoint = exposure
        .and_then(|exposure| {
            let mut all = exposure.endpoints.iter();
            all.find(|endpoint| endpoint.key == TAILSCALE_HTTPS)
        })
        .map(|endpoint| endpoint.url.clone());
    let fresh = !view.inputs.contains_key(PORT);
    let input = dialogs::input(view, PORT, "", false, false, theme, window, cx);
    if fresh && let Some(state) = view.inputs.get(PORT).cloned() {
        state.update(cx, |state, cx| {
            state.set_value(saved.to_string(), window, cx);
        });
    }
    let typed = dialogs::text(view, PORT);
    let port = typed.trim().parse::<u16>().ok().filter(|port| *port > 0);
    let address = match (endpoint, port) {
        (Some(address), Some(port)) => url::Url::parse(&address).ok().map(|mut url| {
            let _ = url.set_port(Some(port));
            url.as_str().trim_end_matches('/').to_owned()
        }),
        (address, _) => address,
    };
    let muted = theme.muted_foreground;
    let body = div()
        .flex()
        .flex_col()
        .gap_2()
        .px_6()
        .pt_1()
        .pb_6()
        .child(dialogs::labeled(t("HTTPS port"), input, theme))
        .children(port.is_none().then(|| {
            div()
                .text_xs()
                .text_color(theme.error_foreground)
                .child(t("Enter a port from 1 to 65535."))
        }))
        .child(
            div()
                .rounded(dp(6.))
                .border_1()
                .border_color(widgets::fade(theme.border, 0.7))
                .bg(theme.muted.opacity(0.2))
                .px_3()
                .py_2()
                .child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(muted)
                        .child(t("HTTPS endpoint")),
                )
                .child(
                    div()
                        .mt_1()
                        .truncate()
                        .text_sm()
                        .text_color(theme.foreground)
                        .child(address.unwrap_or_else(|| t("Pending MagicDNS endpoint").into())),
                ),
        )
        .into_any_element();
    let description = div()
        .child(t("T3 Code will restart the local backend with Tailscale Serve enabled and ask Tailscale to proxy HTTPS traffic to this backend."))
        .into_any_element();
    let buttons = vec![
        dialogs::button("tailscale-cancel", t("Cancel"), false, false, theme)
            .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            .into_any_element(),
        dialogs::button("tailscale-enable", t("Enable"), true, port.is_none(), theme)
            .when_some(port, |button, port| {
                button.on_click(cx.listener(move |this, _, _, cx| {
                    wizard::close(this, cx);
                    let on = json!({"tailscaleServeEnabled": true, "tailscaleServePort": port});
                    change(this, on, cx);
                }))
            })
            .into_any_element(),
    ];
    wizard::card(
        "tailscale-serve-card",
        448.,
        vec![
            wizard::header(t("Set up Tailscale HTTPS?"), Some(description), None, theme),
            body,
            wizard::bordered_footer(buttons, theme),
        ],
        theme,
        cx,
    )
}

/// `LocalEnvironmentSetting`, in "This app" above the environments; nothing for an app that has
/// no home of its own.
pub fn section(theme: &Theme, cx: &mut Context<SettingsView>) -> Option<AnyElement> {
    Home::own()?;
    let on = local_server::home(cx).is_some();
    let turn = |_: &mut SettingsView, _: bool, cx: &mut Context<SettingsView>| {
        let on = local_server::home(cx).is_some();
        let (title, text, label) = if on {
            (
                t("Turn off local environment?"),
                t(
                    "T3 Code will restart without running a server on this computer. Any agents and terminals running here will stop, and other devices will no longer be able to connect to this computer. Your projects, history, and remote environments are unaffected.",
                ),
                t("Restart and turn off"),
            )
        } else {
            (
                t("Turn on local environment?"),
                t("T3 Code will restart and start running a server on this computer again."),
                t("Restart and turn on"),
            )
        };
        let then = move |_: &mut SettingsView, cx: &mut Context<SettingsView>| {
            let Some(home) = Home::own() else {
                return;
            };
            match home.save_settings(json!({"localEnvironmentEnabled": !on})) {
                Ok(()) => cx.restart(),
                Err(error) => crate::toast::show(
                    crate::toast::Toast::new(
                        crate::toast::Kind::Error,
                        t("Couldn't change this setting."),
                    )
                    .description(error.to_string()),
                    cx,
                ),
            }
        };
        ask(title, text, answer(label, on), then, cx);
    };
    let row = Row::new(t("Local environment"))
        .description(if on {
            t("Run agents on this computer. Turn off to use T3 Code only with remote environments.")
        } else {
            t("Turned off. Agents only run in remote environments.")
        })
        .control(switch("local-environment", Some(on), None, theme, cx, turn))
        .render(theme);
    let group = widgets::group(vec![row], theme);
    Some(widgets::section("this-app", t("This app"), None, None, group, theme).into_any_element())
}

/// One of the addresses that a pairing link can lead to (`endpointCopyOptions`).
pub struct ShareOption {
    pub key: String,
    pub label: &'static str,
    pub url: String,
    pub hint: &'static str,
    /// Another device that scans a link to itself would only find itself.
    pub has_code: bool,
}

pub fn share_options(view: &SettingsView, credential: &str) -> Vec<ShareOption> {
    let Some(exposure) = &view.own_server.exposure else {
        return Vec::new();
    };
    let shown = exposure.network().into_iter().chain(exposure.tailscale());
    let shown = shown.filter(|endpoint| endpoint.available);
    shown
        .filter_map(|endpoint| {
            Some(ShareOption {
                key: endpoint.key.clone(),
                label: endpoint.label,
                url: endpoint_link(endpoint, credential)?,
                hint: match endpoint.key.as_str() {
                    _ if endpoint.opens_hosted() => t("Opens the hosted app, no install needed"),
                    _ if endpoint.is_public() => t("Reachable from anywhere"),
                    NETWORK => t("Devices on the same network"),
                    _ if endpoint.is_loopback => t("Clients on this machine"),
                    _ => t("Devices on your private network"),
                },
                has_code: !endpoint.is_loopback,
            })
        })
        .collect()
}

/// `selectQrEndpointOption`: the picked one, else the default, else one another device can use.
pub fn picked_option<'a>(
    view: &SettingsView,
    options: &'a [ShareOption],
    picked: Option<&str>,
) -> Option<&'a ShareOption> {
    let default = (view.own_server.exposure.as_ref()).and_then(|exposure| exposure.pairing());
    let find = |key: Option<&str>| options.iter().find(|option| Some(&*option.key) == key);
    find(picked)
        .or_else(|| find(default.map(|endpoint| &*endpoint.key)))
        .or_else(|| options.iter().find(|option| option.has_code))
        .or(options.first())
}

/// The link another device opens to pair with this computer.
pub fn pairing_url(view: &SettingsView, credential: &str) -> Option<String> {
    endpoint_link(view.own_server.exposure.as_ref()?.pairing()?, credential)
}

/// Through the hosted app when the address is an HTTPS one it can reach
/// (`resolveAdvertisedEndpointPairingUrl`).
fn endpoint_link(endpoint: &Endpoint, credential: &str) -> Option<String> {
    let token: String = url::form_urlencoded::byte_serialize(credential.as_bytes()).collect();
    let mut url = if endpoint.opens_hosted() {
        let mut hosted = url::Url::parse("https://app.t3.codes/pair").ok()?;
        hosted.query_pairs_mut().append_pair("host", &endpoint.url);
        hosted
    } else {
        let mut url = url::Url::parse(&endpoint.url).ok()?;
        url.set_path("/pair");
        url
    };
    url.set_fragment(Some(&format!("token={token}")));
    Some(url.into())
}
