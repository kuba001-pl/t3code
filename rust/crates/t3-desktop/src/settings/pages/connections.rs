//! Environments (`ConnectionsSettings view="environments"`) and Sharing & access
//! (`view="access"`) for this client's one environment.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};

use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView};
use crate::theme::Theme;
use crate::ui::icon;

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
        .server_url
        .clone()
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

pub fn environments(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let label = view
        .session
        .read(cx)
        .environment_label
        .clone()
        .unwrap_or_default();
    let list = view.unfolded.contains("environments-list");
    let toggle = |id: &'static str, text: &'static str, active: bool| {
        div()
            .id(id)
            .flex()
            .items_center()
            .h(px(24.))
            .px(px(10.))
            .rounded(px(6.))
            .text_sm()
            .line_height(px(20.))
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .when(active, |toggle| {
                toggle
                    .bg(crate::diff::header::segmented_active(theme))
                    .shadow(widgets::shadow_xs(theme))
                    .text_color(theme.foreground)
            })
            .when(!active, |toggle| toggle.text_color(theme.muted_foreground))
            .child(text)
    };
    let header = div()
        .flex()
        .items_center()
        .justify_between()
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
                        .child("Environments"),
                )
                .child(
                    div()
                        .flex()
                        .gap(px(2.))
                        .p(px(2.))
                        .rounded(px(8.))
                        .bg(widgets::fade(theme.input, 0.4))
                        .child(
                            toggle("environments-map", "Map", !list).on_click(cx.listener(
                                |this, _, _, cx| {
                                    this.unfolded.remove("environments-list");
                                    cx.notify();
                                },
                            )),
                        )
                        .child(toggle("environments-list-toggle", "List", list).on_click(
                            cx.listener(|this, _, _, cx| {
                                this.unfolded.insert("environments-list".into());
                                cx.notify();
                            }),
                        )),
                ),
        )
        .child(
            widgets::ghost_button(
                "add-environment",
                Some("plus"),
                Some("Add environment".into()),
                24.,
                theme,
            )
            .text_color(theme.muted_foreground)
            .opacity(0.64),
        );
    let surface = widgets::fade(theme.background, 0.5);
    let body = if list {
        div()
            .border_t_1()
            .border_color(widgets::fade(theme.border, 0.6))
            .child(
                Row::new(label.clone())
                    .description("This device · Linked environments is off")
                    .render(theme),
            )
            .into_any_element()
    } else {
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(41.))
                    .px_3()
                    .bg(surface)
                    .border_b_1()
                    .border_color(widgets::fade(theme.border, 0.6))
                    .child(
                        widgets::field(theme, Some(192.))
                            .gap_1()
                            .child(icon(
                                "search",
                                px(16.),
                                widgets::fade(theme.muted_foreground, 0.8),
                            ))
                            .child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child("Find a machine"),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        widgets::ghost_button("environments-map-help", None, None, 24., theme)
                            .child(icon(
                                "circle-question-mark",
                                px(14.),
                                theme.muted_foreground,
                            )),
                    ),
            )
            .child(map_canvas(view, &label, theme, cx))
            .child(map_footer(view, theme, cx))
            .child(
                // The machine list under its count: one row per machine past this one.
                div()
                    .px_4()
                    .pt_3()
                    .pb(px(45.))
                    .border_t_1()
                    .border_color(widgets::fade(theme.border, 0.5))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child("1 machine"),
                    ),
            )
            .into_any_element()
    };
    vec![
        div()
            .flex()
            .flex_col()
            .gap(px(10.))
            .child(header)
            .child(widgets::group(vec![body], theme))
            .into_any_element(),
    ]
}

/// What this client's credential holds (`GET /api/auth/session`), once known.
pub(super) fn session_permissions(view: &SettingsView) -> Option<Vec<String>> {
    match view.loaded("auth-session") {
        Some(Load::Ready(value)) => value["permissions"]
            .as_array()
            .or_else(|| value["scopes"].as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            }),
        _ => None,
    }
}

pub fn access(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let session = view.session.read(cx);
    let label = session.environment_label.clone().unwrap_or_default();
    let version = session.server_config["environment"]["serverVersion"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let base = base_url(view, cx);
    // `localEnvironmentMcpUrl`: agents only sign in over https or loopback.
    let mcp_url = format!("{base}mcp");
    let mcp_url = url::Url::parse(&mcp_url)
        .ok()
        .filter(|url| url.scheme() == "https" || url.host_str().is_some_and(is_local_loopback))
        .map(|_| mcp_url);
    let permissions = session_permissions(view);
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
    let permission_grid = div()
        .grid()
        .grid_cols(2)
        .gap_x_6()
        .gap_y_2()
        .px_4()
        .pb_3()
        .children(SCOPES.iter().map(|(scope, title, _)| {
            let allowed = permissions
                .as_ref()
                .is_none_or(|granted| granted.iter().any(|granted| granted == scope));
            div()
                .flex()
                .justify_between()
                .text_xs()
                .line_height(px(16.))
                .child(div().text_color(theme.foreground).child(*title))
                .child(div().text_color(theme.muted_foreground).child(if allowed {
                    "Allowed"
                } else {
                    "Not allowed"
                }))
        }));
    let mut rows = vec![
        Row::new("Version")
            .description(format!("{version} · {base}"))
            .control(
                widgets::outline_button("copy-relaunch", None, "Copy relaunch command", false, theme)
                    .opacity(0.64),
            )
            .render(theme),
        Row::new("Network access")
            .description(
                "Only this machine can connect. Restart with a non-loopback host for remote pairing.",
            )
            .control(widgets::switch("network-access", false, true, theme))
            .render(theme),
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
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_fold("access-permissions", cx)))
                    .child("Permissions")
                    .child(icon(
                        if open { "chevron-down" } else { "chevron-right" },
                        px(12.),
                        theme.muted_foreground,
                    )),
            )
            .when(open, |details| {
                details
                    .child(
                        div()
                            .px_4()
                            .pb_3()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("These permissions apply to this client’s current connection."),
                    )
                    .child(permission_grid)
            })
            .into_any_element(),
    ];
    if let Some(mcp_url) = mcp_url {
        rows.insert(
            2,
            Row::new("MCP URL")
                .description(format!(
                    "Give this URL to an agent running on this machine: {mcp_url}"
                ))
                .control(copy("copy-mcp-url", "Copy", mcp_url))
                .render(theme),
        );
    }
    let environment = widgets::section(
        "connections-environment",
        format!("icon:monitor|{label}"),
        Some(
            widgets::ghost_button("access-more", Some("ellipsis"), None, 24., theme)
                .opacity(0.64)
                .into_any_element(),
        ),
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
        .child(div().flex_1())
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
        });
    let rows = if clients_open {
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
    vec![environment, authorized]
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

/// `isLocalLoopbackHost`: `localhost`, `::1` or 127.0.0.0/8, ignoring brackets and trailing dots.
pub(crate) fn is_local_loopback(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let host = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.');
    host == "localhost"
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.octets()[0] == 127)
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
    if !rows_shown
        || visible_pairing_links(value).next().is_none()
        || view.scratch.contains_key(TICK)
    {
        return;
    }
    view.scratch.insert(TICK.into(), Value::Bool(true));
    let wait = 1000 - crate::time::now_ms().rem_euclid(1000) as u64;
    cx.spawn(async move |this, cx| {
        cx.background_executor()
            .timer(std::time::Duration::from_millis(wait))
            .await;
        let _ = this.update(cx, |this, cx| {
            this.scratch.remove(TICK);
            cx.notify();
        });
    })
    .detach();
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
    let server_url = view.session.read(cx).server_url.clone();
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

/// The map's view: `scale` relative to the fit, then `x`/`y` in canvas pixels (`FleetViewTransform`).
#[derive(Clone, Copy)]
struct MapView {
    scale: f32,
    x: f32,
    y: f32,
}

const MAP_VIEW: &str = "environments-map-view";
/// The canvas the fitted scene below is laid out in, and the web's fit scale for one machine.
const MAP_WIDTH: f32 = 816.;
const MAP_HEIGHT: f32 = 180.;
const FIT_SCALE: f32 = 1.15;

fn map_view(view: &SettingsView) -> Option<MapView> {
    let held = view.scratch.get(MAP_VIEW)?;
    Some(MapView {
        scale: held["scale"].as_f64()? as f32,
        x: held["x"].as_f64()? as f32,
        y: held["y"].as_f64()? as f32,
    })
}

const MAP_DRAG: &str = "environments-map-drag";

/// A pan in progress: where the press was (window px), the view then, and whether it has moved
/// past the web's 4px slop.
#[derive(Clone, Copy)]
struct MapDrag {
    x: f32,
    y: f32,
    origin: MapView,
    moved: bool,
}

fn map_drag(view: &SettingsView) -> Option<MapDrag> {
    let drag = view.scratch.get(MAP_DRAG)?;
    let number = |key: &str| drag[key].as_f64().map(|value| value as f32);
    Some(MapDrag {
        x: number("x")?,
        y: number("y")?,
        origin: MapView {
            scale: number("scale")?,
            x: number("ox")?,
            y: number("oy")?,
        },
        moved: drag["moved"].as_bool()?,
    })
}

fn put_drag(view: &mut SettingsView, drag: MapDrag) {
    view.scratch.insert(
        MAP_DRAG.into(),
        json!({
            "x": drag.x, "y": drag.y, "scale": drag.origin.scale,
            "ox": drag.origin.x, "oy": drag.origin.y, "moved": drag.moved,
        }),
    );
}

/// `onPointerMove` while panning: nothing until the pointer leaves the 4px slop, then the view
/// follows it. No bounds, like the web.
fn drag_to(view: &mut SettingsView, x: f32, y: f32, cx: &mut Context<SettingsView>) {
    let Some(mut drag) = map_drag(view) else {
        return;
    };
    let (dx, dy) = (x - drag.x, y - drag.y);
    if !drag.moved && dx.hypot(dy) < 4. {
        return;
    }
    if !drag.moved {
        drag.moved = true;
        put_drag(view, drag);
    }
    view.scratch.insert(
        MAP_VIEW.into(),
        json!({
            "scale": drag.origin.scale,
            "x": drag.origin.x + dx,
            "y": drag.origin.y + dy,
        }),
    );
    cx.notify();
}

fn end_drag(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    if view.scratch.remove(MAP_DRAG).is_some() {
        cx.notify();
    }
}

/// `zoomFleetView` about the canvas center, within the web's 0.3x to 2x.
fn zoom_map(view: &mut SettingsView, factor: f32, cx: &mut Context<SettingsView>) {
    let shown = map_view(view).unwrap_or(MapView {
        scale: 1.,
        x: 0.,
        y: 0.,
    });
    let scale = (shown.scale * factor).clamp(0.3 / FIT_SCALE, 2. / FIT_SCALE);
    let factor = scale / shown.scale;
    let (ax, ay) = (MAP_WIDTH / 2., MAP_HEIGHT / 2.);
    view.scratch.insert(
        MAP_VIEW.into(),
        json!({
            "scale": scale,
            "x": ax - (ax - shown.x) * factor,
            "y": ay - (ay - shown.y) * factor,
        }),
    );
    cx.notify();
}

/// `FleetScene` for this app and its one environment, drawn through the view.
fn map_canvas(
    view: &SettingsView,
    label: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let (session_settings, session_config) = {
        let session = view.session.read(cx);
        (
            session.server_settings.clone(),
            session.server_config.clone(),
        )
    };
    let shown = map_view(view).unwrap_or(MapView {
        scale: 1.,
        x: 0.,
        y: 0.,
    });
    let s = shown.scale;
    let at = |x: f32, y: f32| (px(x * s + shown.x), px(y * s + shown.y));
    let n = |value: f32| px(value * s);
    let link = gpui_kit::Hsla::from(gpui_kit::rgb(0x00_bc_7c));
    let place = |x: f32, y: f32| {
        let (left, top) = at(x, y);
        div().absolute().left(left).top(top)
    };
    let group_label = |x: f32, text: &'static str| {
        place(x, 43.)
            .text_size(n(12.65))
            .line_height(n(18.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(text)
    };
    let dot = widgets::fade(theme.border, 0.7);
    let drag = map_drag(view);
    let dragging = drag.is_some_and(|drag| drag.moved);
    let entity = cx.entity();
    let dots = gpui_kit::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            // Pointer capture: while a pan is held, moves and the release anywhere in the window
            // belong to it. Registered only then, so an idle map adds no listeners.
            if drag.is_some() {
                let mover = entity.clone();
                window.on_mouse_event(move |event: &gpui_kit::MouseMoveEvent, phase, _, cx| {
                    if phase != gpui_kit::DispatchPhase::Capture {
                        return;
                    }
                    if event.pressed_button != Some(gpui_kit::MouseButton::Left) {
                        mover.update(cx, end_drag);
                        return;
                    }
                    let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                    mover.update(cx, |view, cx| drag_to(view, x, y, cx));
                });
                let ender = entity.clone();
                window.on_mouse_event(move |_: &gpui_kit::MouseUpEvent, phase, _, cx| {
                    if phase == gpui_kit::DispatchPhase::Capture {
                        ender.update(cx, end_drag);
                    }
                });
            }
            let step = 27.6 * s;
            if step < 4. {
                return;
            }
            let first = |phase: f32, offset: f32| {
                let start = phase * s + offset;
                start - (start / step).floor() * step
            };
            let (x0, y0) = (first(19.7, shown.x), first(2., shown.y));
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            let mut y = y0;
            while y < height {
                let mut x = x0;
                while x < width {
                    window.paint_quad(
                        gpui_kit::fill(
                            gpui_kit::Bounds {
                                origin: gpui_kit::point(
                                    bounds.origin.x + px(x - 1.),
                                    bounds.origin.y + px(y - 1.),
                                ),
                                size: gpui_kit::size(px(2.), px(2.)),
                            },
                            dot,
                        )
                        .corner_radii(px(1.)),
                    );
                    x += step;
                }
                y += step;
            }
        },
    )
    .absolute()
    .inset_0();
    // A node (`data-fleet-item`) is a button: a press there never starts a pan.
    let node = |element: gpui_kit::Div| {
        element
            .cursor_pointer()
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
    };
    let machine = node(place(520., 75.))
        .flex()
        .items_center()
        .gap(n(8.))
        .w(n(207.))
        .h(n(64.))
        .px(n(12.))
        .rounded(n(8.))
        .border_1()
        .border_color(theme.foreground.opacity(0.2))
        .bg(theme.card)
        .child(
            div()
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(n(28.))
                .rounded(n(6.))
                .bg(theme.foreground.opacity(0.031))
                .child(icon(
                    crate::settings::machine_icon(&session_settings, &session_config),
                    n(16.),
                    theme.foreground,
                ))
                .child(
                    div()
                        .absolute()
                        .right(n(-4.))
                        .bottom(n(-4.))
                        .size(n(12.))
                        .rounded_full()
                        .border_2()
                        .border_color(theme.card)
                        .bg(gpui_kit::rgb(0x00_bc_7d)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_size(n(13.8))
                        .line_height(n(18.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(label.to_owned()),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(n(12.65))
                        .line_height(n(18.))
                        .text_color(theme.muted_foreground)
                        .child("Linked environments is off"),
                ),
        );
    div()
        .id("environments-map-canvas")
        .relative()
        .h(px(MAP_HEIGHT))
        .overflow_hidden()
        .bg(widgets::fade(theme.background, 0.5))
        .child(dots)
        .child(group_label(89., "This app"))
        .child(group_label(520., "Environments"))
        // The link between this app and its environment.
        .child(place(259., 107.).w(n(261.)).h(n(2.)).bg(link.opacity(0.7)))
        .child(
            place(385., 96.5)
                .flex()
                .items_center()
                .h(n(22.))
                .px(n(16.))
                .rounded_full()
                .border_1()
                .border_color(link.opacity(0.7))
                .bg(theme.background)
                .text_size(n(12.65))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child("This device"),
        )
        .child(
            node(place(89., 82.))
                .flex()
                .items_center()
                .gap(n(9.))
                .w(n(170.))
                .h(n(51.))
                .px(n(18.))
                .rounded_full()
                .border_1()
                .border_color(theme.foreground.opacity(0.251))
                .bg(theme.card)
                .child(icon("app-window", n(18.), theme.foreground))
                .child(
                    div()
                        .text_size(n(13.8))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("This app"),
                ),
        )
        .child(machine)
        // `cursor-grab`, `cursor-grabbing` while panning; a press on empty canvas starts a pan.
        .cursor(if dragging {
            gpui_kit::CursorStyle::ClosedHand
        } else {
            gpui_kit::CursorStyle::OpenHand
        })
        .on_mouse_down(
            gpui_kit::MouseButton::Left,
            cx.listener(|this, event: &gpui_kit::MouseDownEvent, _, cx| {
                let origin = map_view(this).unwrap_or(MapView {
                    scale: 1.,
                    x: 0.,
                    y: 0.,
                });
                put_drag(
                    this,
                    MapDrag {
                        x: f32::from(event.position.x),
                        y: f32::from(event.position.y),
                        origin,
                        moved: false,
                    },
                );
                cx.notify();
            }),
        )
        // A pinch or Ctrl + wheel zooms the map; plain scrolling stays the page's.
        .on_scroll(cx.listener(|this, event: &gpui_kit::ScrollEvent, _, cx| {
            if !event.modifiers.control {
                return;
            }
            let dy = f32::from(event.delta.pixel_delta(px(20.)).y);
            zoom_map(this, (dy * 0.01).exp(), cx);
            cx.stop_propagation();
        }))
        .into_any_element()
}

/// `FleetLegend` and the zoom buttons under the canvas.
fn map_footer(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let muted = theme.muted_foreground.opacity(0.6);
    let line = |width: f32, color: gpui_kit::Hsla| {
        div().w(px(18.)).h(px(width)).bg(color).into_any_element()
    };
    let dashed = div()
        .flex()
        .w(px(18.))
        .gap(px(4.))
        .children((0..3).map(|_| div().w(px(4.)).h(px(1.25)).bg(muted)))
        .into_any_element();
    let entry = |sample: AnyElement, text: &'static str| {
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(sample)
            .child(text)
    };
    let held = map_view(view).is_some_and(|shown| {
        (shown.scale - 1.).abs() > f32::EPSILON || shown.x != 0. || shown.y != 0.
    });
    let control = |id: &'static str, name: &'static str, enabled: bool| {
        let hover = theme.accent;
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .size(px(24.))
            .rounded(px(6.))
            .when(!enabled, |button| button.opacity(0.64))
            .when(enabled, |button| {
                button.cursor_pointer().hover(move |style| style.bg(hover))
            })
            .child(icon(name, px(14.), theme.muted_foreground))
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .h(px(39.))
        .px_3()
        .bg(widgets::fade(theme.background, 0.5))
        .border_t_1()
        .border_color(widgets::fade(theme.border, 0.5))
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child(entry(line(2., gpui_kit::rgb(0x00_bc_7c).into()), "In use"))
                .child(entry(line(1.25, muted), "Standby"))
                .child(entry(dashed, "Offline"))
                .child(entry(
                    gpui_kit::svg()
                        .path("icons/legend-link.svg")
                        .w(px(22.))
                        .h(px(6.))
                        .text_color(theme.foreground.opacity(0.7))
                        .into_any_element(),
                    "Link",
                )),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .p(px(2.))
                .rounded(px(10.))
                .border_1()
                .border_color(widgets::fade(theme.border, 0.6))
                .bg(theme.popover.opacity(0.9))
                .shadow(widgets::shadow_xs(theme))
                .child(
                    control("environments-map-zoom-out", "minus", true)
                        .on_click(cx.listener(|this, _, _, cx| zoom_map(this, 0.8, cx))),
                )
                .child(
                    control("environments-map-zoom-in", "plus", true)
                        .on_click(cx.listener(|this, _, _, cx| zoom_map(this, 1.25, cx))),
                )
                .child(
                    control("environments-map-fit", "maximize", held).when(held, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| {
                            this.scratch.remove(MAP_VIEW);
                            cx.notify();
                        }))
                    }),
                ),
        )
        .into_any_element()
}
