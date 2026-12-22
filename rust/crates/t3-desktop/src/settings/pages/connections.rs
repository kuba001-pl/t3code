//! Sharing & access (`ConnectionsSettings view="access"`), and what this app's own sessions may do.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;

use crate::session::Machine;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView};
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

/// `AUTH_SCOPE_OPTIONS`: scope, title, description.
pub(super) const SCOPES: [(&str, &str, &str); 17] = [
    (
        "orchestration:read",
        "View environment",
        "Read threads, status, checkpoints, and configuration.",
    ),
    (
        "orchestration:operate",
        "Operate tasks",
        "Start, update, and stop tasks.",
    ),
    (
        "settings:write",
        "Change environment settings",
        "Edit environment preferences and keybindings.",
    ),
    (
        "providers:manage",
        "Manage providers",
        "Configure, install, sign in to, and update providers and usage sources.",
    ),
    (
        "environment:maintain",
        "Maintain environment",
        "Update the server and control environment processes.",
    ),
    (
        "preview:operate",
        "Control previews",
        "Open browser previews and host browser automation.",
    ),
    (
        "diagnostics:read",
        "View diagnostics and usage",
        "Read process diagnostics, resource history, and usage totals.",
    ),
    (
        "terminal:read",
        "View terminals",
        "Read existing terminal output and status.",
    ),
    (
        "terminal:operate",
        "Use terminals",
        "Create terminals and send input to running shells.",
    ),
    (
        "source-control:write",
        "Change source control",
        "Commit, push, manage branches and repositories, and change pull requests.",
    ),
    (
        "filesystem:read",
        "Read files",
        "Browse host files, search workspaces, and inspect local changes.",
    ),
    (
        "filesystem:write",
        "Write files",
        "Edit workspace files and save plans to disk.",
    ),
    (
        "access:read",
        "View access",
        "Inspect pairing links and authorized clients.",
    ),
    (
        "access:write",
        "Manage access",
        "Issue and revoke credentials for other clients.",
    ),
    (
        "relay:read",
        "View relay",
        "Inspect managed relay connectivity.",
    ),
    (
        "relay:write",
        "Manage relay",
        "Update relay preferences or unlink T3 Connect.",
    ),
    (
        "relay:configure",
        "Configure relay (admin)",
        "Set up or replace T3 Connect, including its trusted pairing credential issuer.",
    ),
];

fn base_url(view: &SettingsView, cx: &gpui_kit::App) -> String {
    view.session
        .read(cx)
        .server_url()
        .map(|url| {
            let url = url.to_string();
            if url.ends_with('/') {
                url
            } else {
                format!("{url}/")
            }
        })
        .unwrap_or_default()
}

/// `GET /api/auth/session` of a machine, read again when its route changes.
pub(super) fn session_of<'a>(
    view: &'a SettingsView,
    key: ServerKey,
    cx: &gpui_kit::App,
) -> Option<&'a Load> {
    view.loaded(&session_key(view, key, cx)?)
}

fn session_key(view: &SettingsView, key: ServerKey, cx: &gpui_kit::App) -> Option<String> {
    let route = view.host.read(cx).machine(key).route_in_use()?;
    Some(format!("auth-session-{key}-{route}"))
}

/// Asks what this app's credential for a machine holds, once per route it is connected over.
pub(super) fn load_session(
    view: &mut SettingsView,
    key: ServerKey,
    cx: &mut Context<SettingsView>,
) {
    const RETRY: std::time::Duration = std::time::Duration::from_secs(5);
    let Some(id) = session_key(view, key, cx).filter(|id| !view.data.contains_key(id)) else {
        return;
    };
    let Some((base, token)) = view.host.read(cx).machine(key).media().cloned() else {
        return;
    };
    view.data.insert(id.clone(), Load::Loading);
    let request =
        crate::bridge::spawn(
            async move { t3_client::http::auth_session(&base, &token).await.ok() },
        );
    cx.spawn(async move |this, cx| {
        let state = request.await.flatten();
        let state = state.and_then(|state| serde_json::to_value(state).ok());
        let failed = state.is_none();
        let answer = state.map_or_else(|| Load::Failed(String::new()), Load::Ready);
        let shown = this.update(cx, |this, cx| {
            this.data.insert(id.clone(), answer);
            cx.notify();
        });
        if failed && shown.is_ok() {
            cx.background_executor().timer(RETRY).await;
            let _ = this.update(cx, |this, cx| {
                this.data.remove(&id);
                cx.notify();
            });
        }
    })
    .detach();
}

/// `sessionGrantsScope`: servers from before the finer scopes granted them with a broader one.
pub(super) fn grants(session: &Value, scope: &str) -> bool {
    let has = |list: &Value, scope: &str| {
        (list.as_array()).is_some_and(|held| held.iter().any(|held| held == scope))
    };
    if session["authenticated"] != Value::Bool(true) {
        return false;
    }
    if session["permissions"].is_array() {
        return has(&session["permissions"], scope);
    }
    if has(&session["scopes"], scope) {
        return true;
    }
    if !session["auth"]["serverUpdateScope"].is_null() {
        return false;
    }
    let parent = match scope {
        "filesystem:read" | "diagnostics:read" => "orchestration:read",
        "settings:write"
        | "providers:manage"
        | "environment:maintain"
        | "preview:operate"
        | "source-control:write"
        | "filesystem:write" => "orchestration:operate",
        "terminal:read" => "terminal:operate",
        _ => return false,
    };
    has(&session["scopes"], parent)
}

/// The scopes this app holds on the machine the page shows, which are all it may hand out.
pub(super) fn held_scopes(view: &SettingsView, cx: &gpui_kit::App) -> Vec<String> {
    let Some(Load::Ready(session)) = session_of(view, view.session.read(cx).key, cx) else {
        return Vec::new();
    };
    let held = SCOPES.iter().filter(|(scope, ..)| grants(session, scope));
    held.map(|(scope, ..)| (*scope).to_owned()).collect()
}

/// `SessionPermissions`: what this app may do on a machine.
pub(super) fn permissions(
    view: &mut SettingsView,
    key: ServerKey,
    route_context: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    load_session(view, key, cx);
    let muted = theme.muted_foreground;
    let connected = view.host.read(cx).machine(key).is_connected();
    let session = session_of(view, key, cx).filter(|_| connected);
    let panel = div().py_3().text_xs().line_height(px(16.));
    let session = match session {
        Some(Load::Ready(session)) if session["authenticated"] == Value::Bool(true) => session,
        state => {
            let message = match state {
                _ if !connected => {
                    "Connect to this environment to view this session’s permissions."
                }
                Some(Load::Ready(_)) => {
                    "This environment did not accept your session. Reconnect to try again."
                }
                Some(Load::Failed(_)) => {
                    "Could not verify your permissions. Retrying automatically."
                }
                _ => "Checking permissions…",
            };
            return panel.text_color(muted).child(message).into_any_element();
        }
    };
    let note = if route_context {
        "These permissions apply to your active route. Other routes may have different permissions."
    } else {
        "These permissions apply to this client’s current connection."
    };
    let scopes = SCOPES.iter().map(|(scope, title, _)| {
        let state = if grants(session, scope) {
            "Allowed"
        } else {
            "Not granted"
        };
        div()
            .flex()
            .justify_between()
            .gap_3()
            .child(div().text_color(theme.foreground).child(*title))
            .child(div().flex_none().text_color(muted).child(state))
    });
    panel
        .flex()
        .flex_col()
        .gap_3()
        .child(div().text_color(muted).child(note))
        .child(
            div()
                .grid()
                .grid_cols(2)
                .gap_x_6()
                .gap_y_2()
                .children(scopes),
        )
        .into_any_element()
}

/// Whether a machine lets other devices open its local servers.
fn preview_tunnel(
    key: ServerKey,
    machine: &Machine,
    can_write: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    const SETTING: &str = "enablePreviewTunnel";
    let policy = &machine.server_config["managedPolicy"];
    let organization = policy["organization"].as_str().unwrap_or_default();
    let denied = policy["limits"]["previewTunnel"] == false;
    let locked = (policy["lockedSettings"].as_array())
        .is_some_and(|locked| locked.iter().any(|path| path == SETTING));
    let managed = if denied {
        Some(format!(
            "{organization}'s policy does not allow opening this machine's local servers on other devices."
        ))
    } else {
        locked.then(|| format!("Managed by {organization}."))
    };
    let on = !denied && machine.server_settings[SETTING] != false;
    let disabled = !can_write || managed.is_some();
    let switch = widgets::switch("preview-tunnel", on, disabled, theme).when(!disabled, |switch| {
        switch.on_click(cx.listener(move |this, _, _, cx| {
            this.save_on(vec![key], json!({ SETTING: !on }), cx, |_, _, _| {});
        }))
    });
    let switch = match managed {
        Some(reason) => switch.tip(reason).into_any_element(),
        None => switch.into_any_element(),
    };
    Row::new("Preview tunnel")
        .description("Lets other devices open this machine's local servers: browser tabs loaded on the device, Open on this device, and port forwarding. Off: browser tabs stream from this machine.")
        .control(switch)
        .render(theme)
}

pub fn access(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let session = view.session.read(cx);
    let key = session.key;
    let machine = session.machine(key).clone();
    // `isPrimaryAccess`: these rows are about the server on this computer.
    let own = key == session.primary().key && machine.is_local();
    let version = machine.server_version().unwrap_or_default().to_owned();
    let base = base_url(view, cx);
    let auth = match session_of(view, key, cx).filter(|_| machine.is_connected()) {
        Some(Load::Ready(session)) => session.clone(),
        _ => Value::Null,
    };
    let (can_read, can_write) = (grants(&auth, "access:read"), grants(&auth, "access:write"));
    let maintains = own && grants(&auth, "environment:maintain");
    // `localEnvironmentMcpUrl`: agents only sign in over https or loopback.
    let mcp_url = format!("{base}mcp");
    let mcp_url = url::Url::parse(&mcp_url)
        .ok()
        .filter(|url| url.scheme() == "https" || crate::environments::is_loopback(url))
        .map(|_| mcp_url);
    let copy = |id: &'static str, label: &'static str, text: String| {
        widgets::outline_button(id, None, label, false, theme).on_click(move |_, _, cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.clone()));
            crate::toast::show(
                crate::toast::Toast::new(crate::toast::Kind::Success, "Copied"),
                cx,
            );
        })
    };
    let open = view.unfolded.contains("access-permissions");
    let permissions = open.then(|| permissions(view, key, false, theme, cx));
    let policy = auth["auth"]["policy"].as_str().unwrap_or_default();
    let network = match policy {
        "remote-reachable" => {
            "Remote access is already configured. Change network exposure where the server starts."
        }
        "loopback-browser" => {
            "Only this machine can connect. Restart with a non-loopback host for remote pairing."
        }
        _ => "Network exposure information is unavailable.",
    };
    let exposure = matches!(policy, "remote-reachable" | "loopback-browser").then(|| {
        widgets::switch("network-access", policy == "remote-reachable", true, theme).tip(
            "Network exposure changes restart the backend and must be controlled where the server process is launched.",
        )
    });
    let mut rows = Vec::new();
    if maintains {
        rows.push(
            Row::new("Version")
                .description(format!("{version} · {base}"))
                .control(
                    div()
                        .text_xs()
                        .line_height(px(16.))
                        .text_color(theme.muted_foreground)
                        .child("Up to date"),
                )
                .render(theme),
        );
        rows.push(
            Row::new("Network access")
                .description(network)
                .control(div().children(exposure))
                .render(theme),
        );
    }
    if let Some(mcp_url) = mcp_url.filter(|_| own) {
        rows.push(
            Row::new("MCP URL")
                .description(format!(
                    "Give this URL to an agent running on this machine: {mcp_url}"
                ))
                .control(copy("copy-mcp-url", "Copy", mcp_url))
                .render(theme),
        );
    }
    if machine.server_config["environment"]["capabilities"]["previewTunnelSetting"] == true {
        rows.push(preview_tunnel(key, &machine, can_write, theme, cx));
    }
    rows.push(
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("access-permissions-toggle")
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(px(44.))
                    .px_4()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .cursor_pointer()
                    .on_click(
                        cx.listener(|this, _, _, cx| this.toggle_fold("access-permissions", cx)),
                    )
                    .child("Permissions")
                    .child(icon(
                        if open {
                            "chevron-down"
                        } else {
                            "chevron-right"
                        },
                        px(12.),
                        theme.muted_foreground,
                    )),
            )
            .children(permissions.map(|panel| div().px_4().child(panel)))
            .into_any_element(),
    );
    let environment = widgets::section(
        "connections-environment",
        format!("icon:{}|{}", machine.icon(), machine.saved.label),
        Some(super::environments::more(view, &machine, false, theme, cx).into_any_element()),
        None,
        widgets::group(rows, theme),
        theme,
    )
    .into_any_element();
    let clients = match view.loaded("auth-access") {
        Some(Load::Ready(value)) => {
            let count = value["payload"]["clientSessions"]
                .as_array()
                .or_else(|| value["clientSessions"].as_array())
                .map_or(0, Vec::len);
            let links = visible_pairing_links(value).count();
            let mut summary = if count == 1 {
                "1 client".to_owned()
            } else {
                format!("{count} clients")
            };
            match links {
                0 => {}
                1 => summary.push_str(" · 1 pairing link"),
                n => summary.push_str(&format!(" · {n} pairing links")),
            }
            summary
        }
        _ => String::new(),
    };
    let clients_open = view.unfolded.contains("access-clients");
    let revoking_others = view.scratch.get("access-busy").and_then(Value::as_str) == Some("others");
    let header = div()
        .id("access-clients-toggle")
        .flex()
        .items_center()
        .gap_2()
        .h(px(44.))
        .px_4()
        .cursor_pointer()
        .on_click(cx.listener(|this, _, _, cx| this.toggle_fold("access-clients", cx)))
        .child(icon(
            if clients_open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            px(16.),
            theme.muted_foreground,
        ))
        .child(
            div()
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child("Authorized clients"),
        )
        .child(
            div()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(clients),
        )
        .child(div().flex_1());
    let actions = |header: gpui_kit::Stateful<gpui_kit::Div>| {
        header
            .child(
                widgets::outline_button(
                    "access-mcp",
                    Some("plug"),
                    "Use in another app (MCP)",
                    true,
                    theme,
                )
                .opacity(0.64),
            )
            .child(
                widgets::outline_button(
                    "access-revoke",
                    None,
                    if revoking_others {
                        "Revoking…"
                    } else {
                        "Revoke others"
                    },
                    true,
                    theme,
                )
                .text_color(theme.error_foreground)
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    auth_post(
                        this,
                        "/api/auth/clients/revoke-others",
                        json!({}),
                        "Could not revoke other clients",
                        "others".into(),
                        cx,
                    );
                })),
            )
            .child({
                let hover = theme.primary_hover;
                div()
                    .id("access-create-link")
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(px(24.))
                    .px_2()
                    .rounded(px(8.))
                    .bg(theme.primary)
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.primary_foreground)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .child(icon("plus", px(12.), theme.primary_foreground))
                    .child("Create link")
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.stop_propagation();
                        super::wizard::open(this, "create-pairing-link", cx);
                    }))
            })
    };
    let header = header.when(can_write, actions);
    let rows = if clients_open && !can_read {
        let note = "This connection can create access links but cannot view authorized clients.";
        vec![
            div()
                .px_4()
                .py_3()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(note)
                .into_any_element(),
        ]
    } else if clients_open {
        access_rows(view, theme, cx)
    } else {
        newest_link_row(view, theme, cx).into_iter().collect()
    };
    let authorized = div()
        .flex()
        .flex_col()
        .rounded(px(12.))
        .border_1()
        .border_color(widgets::fade(theme.border, 0.6))
        .bg(widgets::fade(theme.card, 0.4))
        .overflow_hidden()
        .child(header)
        .when(!rows.is_empty(), |card| {
            card.child(
                div()
                    .flex()
                    .flex_col()
                    .border_t_1()
                    .border_color(widgets::fade(theme.border, 0.6))
                    .children(rows),
            )
        })
        .into_any_element();
    tick_pairing_links(view, cx);
    let mut sections: Vec<AnyElement> = access_picker(view, key, theme, cx).into_iter().collect();
    sections.push(environment);
    if can_read || can_write {
        sections.push(authorized);
    }
    sections
}

/// "Showing access for [machine]", once there are several to choose from.
fn access_picker(
    view: &SettingsView,
    shown: ServerKey,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    const ID: &str = "access-environment";
    let host = view.host.read(cx);
    let machines = host.machines.iter();
    let machines: Vec<_> = machines
        .filter(|machine| machine.saved.enabled || machine.key == shown)
        .collect();
    if machines.len() < 2 {
        return None;
    }
    let muted = theme.muted_foreground;
    let label = host.distinct_label(host.machine(shown));
    let trigger = widgets::select_trigger(ID, None, label, 0., theme)
        .w_auto()
        .max_w(px(288.))
        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(ID, cx)));
    let open = view.open_menu.as_deref() == Some(ID);
    let popup = open.then(|| {
        let rows = machines.into_iter().map(|machine| {
            let key = machine.key;
            let lead = icon(machine.icon(), px(14.), theme.foreground).into_any_element();
            let label = host.distinct_label(machine);
            widgets::menu_item(
                ("access-of", key as usize),
                Some(lead),
                label,
                false,
                false,
                theme,
            )
            .when(key == shown, |row| row.bg(theme.accent))
            .children((!machine.is_connected()).then(|| {
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(muted)
                    .child("Offline")
            }))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_menu = None;
                this.show_access_of(key, cx);
            }))
        });
        gpui_kit::deferred(
            div().absolute().top(px(32.)).left_0().child(
                crate::ui::popup(theme)
                    .id("access-environment-popup")
                    .occlude()
                    .p_1()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.open_menu = None;
                        cx.notify();
                    }))
                    .children(rows),
            ),
        )
        .with_priority(1)
    });
    Some(
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .px_4()
            .text_sm()
            .text_color(muted)
            .child(div().flex_none().child("Showing access for"))
            .child(div().relative().child(trigger).children(popup))
            .into_any_element(),
    )
}

/// `POST /api/auth/...` with this client's credential, then re-reads the access snapshot.
fn auth_post(
    view: &mut SettingsView,
    path: &'static str,
    body: Value,
    failure: &'static str,
    busy: String,
    cx: &mut Context<SettingsView>,
) {
    let Some((base, token)) = view.session.read(cx).media().cloned() else {
        return;
    };
    view.scratch.insert("access-busy".into(), Value::from(busy));
    cx.notify();
    let request = crate::bridge::spawn(async move {
        t3_client::http::post_json(&base, &token, path, &body)
            .await
            .map_err(|error| error.to_string())
    });
    cx.spawn(async move |this, cx| {
        let result = request.await;
        let _ = this.update(cx, |this, cx| {
            this.scratch.remove("access-busy");
            if let Some(Err(error)) = result {
                crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, failure).description(error),
                    cx,
                );
            }
            // `subscribeAuthAccess` is read once per visit here; resubscribe for the change.
            this.data.remove("auth-access");
            super::opened(this, cx);
            cx.notify();
        });
    })
    .detach();
}

/// `AccessScopeSummary`'s label, counting `permissions ?? scopes` like `ConnectionsSettings.logic`.
fn scope_count(record: &Value, theme: &Theme) -> gpui_kit::Div {
    let scopes = if record["permissions"].is_array() {
        &record["permissions"]
    } else {
        &record["scopes"]
    };
    let label = match scopes.as_array().map_or(0, Vec::len) {
        1 => "1 scope".to_owned(),
        n => format!("{n} scopes"),
    };
    div()
        .underline()
        .text_decoration_color(theme.border)
        .child(label)
}

/// `ConnectionStatusDot` without its ping, which would repaint continuously.
fn status_dot(color: gpui_kit::Hsla) -> gpui_kit::Div {
    div()
        .flex()
        .flex_none()
        .size(px(12.))
        .items_center()
        .justify_center()
        .child(div().size(px(8.)).rounded_full().bg(color))
}

fn meta_line(bits: Vec<String>, record: &Value, theme: &Theme) -> gpui_kit::Div {
    let mut prefix = bits.join(" · ");
    if !prefix.is_empty() {
        prefix.push_str(" · ");
    }
    div()
        .flex()
        .flex_wrap()
        .child(prefix)
        .child(scope_count(record, theme))
}

/// `visibleDesktopPairingLinks`: links held for a device approval are listed elsewhere.
fn visible_pairing_links(value: &Value) -> impl Iterator<Item = &Value> {
    let snapshot = if value["payload"].is_object() {
        &value["payload"]
    } else {
        value
    };
    snapshot["pairingLinks"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|link| link["connectDeviceRequest"].is_null())
}

/// The credential of each link this visit created; only the creating client ever sees it.
const CREDENTIALS: &str = "pairing-credentials";
const NEWEST: &str = "pairing-newest";
const COPIED: &str = "pairing-copied";

/// `handlePairingLinkCreated`: keep the credential and open the new link's share panel.
pub(super) fn pairing_link_created(view: &mut SettingsView, created: &Value) {
    let (Some(id), Some(credential)) = (created["id"].as_str(), created["credential"].as_str())
    else {
        return;
    };
    let credentials = view
        .scratch
        .entry(CREDENTIALS.into())
        .or_insert_with(|| json!({}));
    credentials[id] = Value::from(credential);
    view.scratch.insert(NEWEST.into(), Value::from(id));
    view.unfolded.insert(format!("pairing-share-{id}"));
}

/// `resolveCurrentOriginPairingUrl` against the server this client talks to: no link when that
/// is a loopback address, which another device would resolve to itself.
fn pairing_url(server_url: &str, credential: &str) -> Option<String> {
    let mut url = url::Url::parse(server_url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.trim().to_ascii_lowercase();
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if matches!(host, "127.0.0.1" | "::1" | "localhost") {
        return None;
    }
    url.set_path("/pair");
    url.set_query(None);
    let token: String = url::form_urlencoded::byte_serialize(credential.as_bytes()).collect();
    url.set_fragment(Some(&format!("token={token}")));
    Some(url.into())
}

/// `formatExpiresInLabel`.
fn expires_in_label(diff_ms: i64) -> String {
    if diff_ms <= 0 {
        return "Expired".into();
    }
    let total = diff_ms / 1000;
    if total < 5 {
        return "Expires in a moment".into();
    }
    let (days, hours, minutes, seconds) = (
        total / 86_400,
        total % 86_400 / 3600,
        total % 3600 / 60,
        total % 60,
    );
    let parts: Vec<String> = [(days, "d"), (hours, "h"), (minutes, "m"), (seconds, "s")]
        .into_iter()
        .filter(|(value, _)| *value > 0)
        .map(|(value, unit)| format!("{value}{unit}"))
        .collect();
    format!("Expires in {}", parts.join(" "))
}

/// `useNowSecond` while a pairing link is listed: its countdown ticks and it drops at expiry.
fn tick_pairing_links(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    const TICK: &str = "pairing-tick";
    let Some(Load::Ready(value)) = view.loaded("auth-access") else {
        return;
    };
    let rows_shown = view.unfolded.contains("access-clients") || view.scratch.contains_key(NEWEST);
    if !rows_shown || visible_pairing_links(value).next().is_none() {
        return;
    }
    super::tick(view, TICK, cx);
}

/// `useCopyToClipboard`: "Copied" with a check for two seconds.
fn copy(view: &mut SettingsView, value: String, cx: &mut Context<SettingsView>) {
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(value.clone()));
    view.scratch
        .insert(COPIED.into(), Value::from(value.clone()));
    cx.notify();
    cx.spawn(async move |this, cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_secs(2))
            .await;
        let _ = this.update(cx, |this, cx| {
            if this.scratch.get(COPIED).and_then(Value::as_str) == Some(value.as_str()) {
                this.scratch.remove(COPIED);
                cx.notify();
            }
        });
    })
    .detach();
}

fn newest_link_row(
    view: &SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let Some(Load::Ready(value)) = view.loaded("auth-access") else {
        return None;
    };
    let newest = view.scratch.get(NEWEST)?.as_str()?;
    let link = visible_pairing_links(value).find(|link| link["id"].as_str() == Some(newest))?;
    let busy = view
        .scratch
        .get("access-busy")
        .and_then(Value::as_str)
        .map(str::to_owned);
    pairing_link_row(view, link, busy.as_deref(), theme, cx)
}

/// `PairingLinkListRow`: Share opens the link, its copy buttons and a QR code under the row.
fn pairing_link_row(
    view: &SettingsView,
    link: &Value,
    busy: Option<&str>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let now = crate::time::now_ms();
    let expires = link["expiresAt"]
        .as_str()
        .and_then(crate::time::parse_iso_ms);
    if expires.is_some_and(|at| at <= now) {
        return None;
    }
    let id = link["id"].as_str().unwrap_or_default().to_owned();
    let expires_in = expires_in_label(expires.map_or(0, |at| at - now));
    let revoking = busy == Some(id.as_str());
    let label = link["label"].as_str().unwrap_or("Pairing link").to_owned();
    let credential = view
        .scratch
        .get(CREDENTIALS)
        .and_then(|credentials| credentials[&id].as_str())
        .map(str::to_owned);
    let server_url = view.session.read(cx).server_url();
    let share_url = credential
        .as_deref()
        .zip(server_url.as_deref())
        .and_then(|(credential, server)| pairing_url(server, credential));
    let share_key = format!("pairing-share-{id}");
    let share_open = view.unfolded.contains(&share_key) && share_url.is_some();
    let copied = view.scratch.get(COPIED).and_then(Value::as_str);
    let note = |text: &'static str| {
        div()
            .text_size(px(11.))
            .line_height(px(16.))
            .text_color(theme.muted_foreground.opacity(0.7))
            .child(text)
    };
    let copied_icon = |is_copied: bool| is_copied.then_some("check");

    let mut controls = div().flex().items_center().gap_2();
    if share_url.is_some() {
        controls = controls.child(
            widgets::outline_button(
                SharedString::from(format!("access-link-share-{id}")),
                Some("qr-code"),
                "Share",
                true,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(&share_key, cx))),
        );
    } else if let Some(code) = credential.clone() {
        let is_copied = copied == Some(code.as_str());
        controls = controls.child(
            widgets::outline_button(
                SharedString::from(format!("access-link-code-{id}")),
                copied_icon(is_copied),
                if is_copied { "Copied" } else { "Copy code" },
                true,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| copy(this, code.clone(), cx))),
        );
    }
    let revoke_id = id.clone();
    controls = controls.child(
        widgets::outline_button(
            SharedString::from(format!("access-link-revoke-{id}")),
            None,
            if revoking { "Revoking…" } else { "Revoke" },
            true,
            theme,
        )
        .text_color(theme.error_foreground)
        .on_click(cx.listener(move |this, _, _, cx| {
            auth_post(
                this,
                "/api/auth/pairing-links/revoke",
                json!({ "id": revoke_id }),
                "Could not revoke the pairing link",
                revoke_id.clone(),
                cx,
            );
        })),
    );

    let mut row = Row::new(label.clone())
        .title_element(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(status_dot(theme.warning))
                .child(label),
        )
        .description_element(meta_line(vec![expires_in], link, theme))
        .control(controls);
    if credential.is_none() {
        row = row.status(note("Create a new link to share from this client."));
    } else if share_url.is_none() {
        row = row.status(note(
            "Copy the token and pair from another client using this backend's reachable host.",
        ));
    }
    let row = row.render(theme);
    let (Some(url), Some(code), true) = (share_url, credential, share_open) else {
        return Some(row);
    };

    let link_copied = copied == Some(url.as_str());
    let code_copied = copied == Some(code.as_str());
    let ghost = |id: String, copied: bool, label: &'static str| {
        widgets::ghost_button(
            SharedString::from(id),
            copied_icon(copied),
            Some(if copied { "Copied" } else { label }.into()),
            24.,
            theme,
        )
    };
    let link_value = url.clone();
    let qr = crate::qr::encode_text(&url, crate::qr::Ecc::Medium);
    let panel = div()
        .flex()
        .items_start()
        .gap_4()
        .mx_4()
        .pt_3()
        .mb_3()
        .border_t_1()
        .border_color(widgets::fade(theme.border, 0.5))
        .child(
            div()
                .flex()
                .flex_col()
                .items_start()
                .gap_3()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .w_full()
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(8.))
                        .border_1()
                        .border_color(widgets::fade(theme.border, 0.6))
                        .bg(theme.muted.opacity(0.3))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(crate::assets::MONO_FONT)
                                .text_size(px(11.))
                                .line_height(px(16.))
                                .text_color(theme.muted_foreground)
                                .child(url),
                        )
                        .child(
                            ghost(format!("access-link-copy-{id}"), link_copied, "Copy link")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    copy(this, link_value.clone(), cx);
                                })),
                        ),
                )
                .child(
                    ghost(
                        format!("access-link-copy-code-{id}"),
                        code_copied,
                        "Copy code only",
                    )
                    .on_click(cx.listener(move |this, _, _, cx| copy(this, code.clone(), cx))),
                ),
        )
        .children(qr.map(|code| {
            div()
                .flex_none()
                .p_3()
                .rounded(px(12.))
                .bg(gpui_kit::white())
                .child(crate::qr::element(code, 168., 1, gpui_kit::black()))
        }));
    Some(
        div()
            .flex()
            .flex_col()
            .child(row)
            .child(panel)
            .into_any_element(),
    )
}

/// `ConnectedClientListRow` and the pairing link rows under "Authorized clients".
fn access_rows(
    view: &SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let Some(Load::Ready(value)) = view.loaded("auth-access") else {
        return Vec::new();
    };
    let snapshot = if value["payload"].is_object() {
        &value["payload"]
    } else {
        value
    };
    let busy = view
        .scratch
        .get("access-busy")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let success = theme.success_foreground;
    let mut rows = Vec::new();
    for link in visible_pairing_links(value) {
        rows.extend(pairing_link_row(view, link, busy.as_deref(), theme, cx));
    }
    for client in snapshot["clientSessions"].as_array().into_iter().flatten() {
        let session_id = client["sessionId"].as_str().unwrap_or_default().to_owned();
        let current = client["current"].as_bool().unwrap_or(false);
        let live = current || client["connected"].as_bool().unwrap_or(false);
        let meta = &client["client"];
        let text = |key: &str| meta[key].as_str().filter(|value| !value.is_empty());
        let device = match text("deviceType") {
            Some("desktop") => Some("Desktop"),
            Some("mobile") => Some("Mobile"),
            Some("tablet") => Some("Tablet"),
            Some("bot") => Some("Bot"),
            _ => None,
        };
        let bits: Vec<String> = [device, text("os"), text("browser"), text("ipAddress")]
            .into_iter()
            .flatten()
            .map(str::to_owned)
            .collect();
        let label = text("label").map(str::to_owned).unwrap_or_else(|| {
            let joined = [text("os"), text("browser")]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
                .join(" · ");
            if joined.is_empty() {
                client["subject"].as_str().unwrap_or_default().to_owned()
            } else {
                joined
            }
        });
        let title = div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(status_dot(if live {
                success
            } else {
                theme.muted_foreground.opacity(0.3)
            }))
            .child(label.clone())
            .when(current, |title| {
                title.child(
                    div()
                        .px_1()
                        .py(px(2.))
                        .rounded(px(6.))
                        .border_1()
                        .border_color(widgets::fade(theme.border, 0.5))
                        .bg(theme.muted.opacity(0.5))
                        .text_size(px(10.))
                        .line_height(px(12.))
                        .font_weight(FontWeight::NORMAL)
                        .text_color(theme.muted_foreground.opacity(0.8))
                        .child("This device"),
                )
            });
        let mut row = Row::new(label)
            .title_element(title)
            .description_element(meta_line(bits, client, theme));
        if !current {
            let revoking = busy.as_deref() == Some(session_id.as_str());
            let revoke_id = session_id.clone();
            row = row.control(
                widgets::outline_button(
                    SharedString::from(format!("access-client-revoke-{session_id}")),
                    None,
                    if revoking { "Revoking…" } else { "Revoke" },
                    true,
                    theme,
                )
                .text_color(theme.error_foreground)
                .on_click(cx.listener(move |this, _, _, cx| {
                    auth_post(
                        this,
                        "/api/auth/clients/revoke",
                        json!({ "sessionId": revoke_id }),
                        "Could not revoke the client",
                        revoke_id.clone(),
                        cx,
                    );
                })),
            );
        }
        rows.push(row.render(theme));
    }
    if rows.is_empty() {
        rows.push(
            div()
                .px_4()
                .py_3()
                .text_xs()
                .text_color(theme.muted_foreground)
                .child("No pairing links or client sessions.")
                .into_any_element(),
        );
    }
    rows
}
