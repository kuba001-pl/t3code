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

/// `AUTH_SCOPE_OPTIONS`.
const SCOPES: [(&str, &str); 17] = [
    ("orchestration:read", "View environment"),
    ("orchestration:operate", "Operate tasks"),
    ("settings:write", "Change environment settings"),
    ("providers:manage", "Manage providers"),
    ("environment:maintain", "Maintain environment"),
    ("preview:operate", "Control previews"),
    ("diagnostics:read", "View diagnostics and usage"),
    ("terminal:read", "View terminals"),
    ("terminal:operate", "Use terminals"),
    ("source-control:write", "Change source control"),
    ("filesystem:read", "Read files"),
    ("filesystem:write", "Write files"),
    ("access:read", "View access"),
    ("access:write", "Manage access"),
    ("relay:read", "View relay"),
    ("relay:write", "Manage relay"),
    ("relay:configure", "Configure relay (admin)"),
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
            .px_2()
            .rounded(px(6.))
            .text_sm()
            .font_weight(FontWeight::MEDIUM)
            .cursor_pointer()
            .when(active, |toggle| {
                toggle
                    .bg(theme.foreground.opacity(0.078))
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
                        .p(px(2.))
                        .rounded(px(8.))
                        .bg(theme.foreground.opacity(0.043))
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
    let machine_card = |subtitle: &str| {
        div()
            .flex()
            .items_center()
            .gap_2()
            .w(px(207.))
            .h(px(64.))
            .px_3()
            .rounded(px(8.))
            .border_1()
            .border_color(theme.foreground.opacity(0.2))
            .bg(theme.card)
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(28.))
                    .rounded(px(6.))
                    .bg(theme.foreground.opacity(0.031))
                    .child(icon("monitor", px(16.), theme.foreground))
                    .child(
                        div()
                            .absolute()
                            .right(px(-4.))
                            .bottom(px(-4.))
                            .size(px(12.))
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
                    .child(
                        div()
                            .text_xs()
                            .line_height(px(18.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.foreground)
                            .child(label.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(18.))
                            .text_color(theme.muted_foreground)
                            .child(subtitle.to_owned()),
                    ),
            )
    };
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
                            .gap_2()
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
                    ),
            )
            .child(
                div()
                    .relative()
                    .h(px(180.))
                    .bg(surface)
                    .child(
                        div()
                            .absolute()
                            .left(px(89.))
                            .top(px(43.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("This app"),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(520.))
                            .top(px(43.))
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.muted_foreground)
                            .child("Environments"),
                    )
                    // The link between this app and its environment.
                    .child(
                        div()
                            .absolute()
                            .left(px(259.))
                            .top(px(107.))
                            .w(px(261.))
                            .h(px(2.))
                            .bg(gpui_kit::Hsla::from(gpui_kit::rgb(0x00_bc_7c)).opacity(0.7)),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(388.))
                            .top(px(97.))
                            .flex()
                            .items_center()
                            .h(px(21.))
                            .px(px(16.))
                            .rounded_full()
                            .border_1()
                            .border_color(
                                gpui_kit::Hsla::from(gpui_kit::rgb(0x00_bc_7c)).opacity(0.7),
                            )
                            .bg(theme.background)
                            .text_size(px(11.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child("This device"),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(89.))
                            .top(px(82.))
                            .flex()
                            .items_center()
                            .gap_2()
                            .w(px(170.))
                            .h(px(51.))
                            .px(px(18.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.foreground.opacity(0.251))
                            .bg(theme.card)
                            .child(icon("app-window", px(18.), theme.foreground))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child("This app"),
                            ),
                    )
                    .child(
                        div()
                            .absolute()
                            .left(px(520.))
                            .top(px(75.))
                            .child(machine_card("Linked environments is off")),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .h(px(39.))
                    .px_3()
                    .bg(surface)
                    .border_t_1()
                    .border_color(widgets::fade(theme.border, 0.5))
                    .text_size(px(11.))
                    .text_color(theme.muted_foreground)
                    .child("In use")
                    .child("Standby")
                    .child("Offline")
                    .child("Link"),
            )
            .child(
                div()
                    .px_4()
                    .py_3()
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
    let mcp_url = format!("{base}mcp");
    let permissions: Option<Vec<String>> = match view.loaded("auth-session") {
        Some(Load::Ready(value)) => value["permissions"]
            .as_array()
            .or_else(|| value["scopes"].as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|s| s.as_str().map(str::to_owned))
                    .collect()
            }),
        _ => None,
    };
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
        .children(SCOPES.iter().map(|(scope, title)| {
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
    let rows = vec![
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
        Row::new("MCP URL")
            .description(format!(
                "Give this URL to an agent running on this machine: {mcp_url}"
            ))
            .control(copy("copy-mcp-url", "Copy", mcp_url.clone()))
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
            if count == 1 {
                "1 client".to_owned()
            } else {
                format!("{count} clients")
            }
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
        .child(
            div()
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
                .opacity(0.64)
                .child(icon("plus", px(12.), theme.primary_foreground))
                .child("Create link"),
        );
    let rows = if clients_open {
        access_rows(view, theme, cx)
    } else {
        Vec::new()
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
    let _ = SharedString::default();
    let _ = Value::Null;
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
    let now = crate::time::now_ms();
    for link in snapshot["pairingLinks"].as_array().into_iter().flatten() {
        let expires = link["expiresAt"]
            .as_str()
            .and_then(crate::time::parse_iso_ms);
        if expires.is_some_and(|at| at <= now) {
            continue;
        }
        let id = link["id"].as_str().unwrap_or_default().to_owned();
        let minutes = expires.map_or(0, |at| ((at - now) as f64 / 60_000.).ceil() as i64);
        let revoking = busy.as_deref() == Some(id.as_str());
        let revoke_id = id.clone();
        let label = link["label"].as_str().unwrap_or("Pairing link").to_owned();
        rows.push(
            Row::new(label.clone())
                .title_element(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(status_dot(theme.warning))
                        .child(label),
                )
                .description_element(meta_line(
                    vec![format!("Expires in {minutes}m")],
                    link,
                    theme,
                ))
                .control(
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
                )
                .render(theme),
        );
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
