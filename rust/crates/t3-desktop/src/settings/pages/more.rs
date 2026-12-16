//! Labs (`LabsSettingsPanel`), About (`AboutSettingsPanel`), Archive (`ArchivedThreadsPanel`)
//! and Open source licenses (`OpenSourceLicenses`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};

use crate::settings::widgets::{self, Row};
use crate::settings::{Load, Page, SettingsView, page_section, title};
use crate::theme::Theme;
use crate::ui::icon;

/// A muted inline link inside a description (`<a className="underline">`).
fn link(id: &str, label: &str, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    let foreground = theme.foreground;
    div()
        .id(SharedString::from(id.to_owned()))
        .underline()
        .cursor_pointer()
        .hover(move |style| style.text_color(foreground))
        .child(label.to_owned())
}

pub fn labs(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let guest = Row::new(title("guest-links"))
        .description_element(
            div()
                .flex()
                .flex_wrap()
                .child("Share a thread with a guest who watches it live in a browser and sends messages you approve. Needs T3 Connect: sign in and link this machine in\u{a0}")
                .child(
                    link("labs-access-link", "Sharing & access", theme)
                        .on_click(cx.listener(|this, _, _, cx| this.navigate(Page::Access, cx))),
                )
                .child(". Turning it off stops every guest link."),
        )
        .control({
            let on = view.bool("guestSharingEnabled", cx);
            view.switch(
                "guest-links",
                on,
                move |this, cx| this.update(vec![("guestSharingEnabled", Value::Bool(!on))], cx),
                theme,
                cx,
            )
        })
        .render(theme);
    let simlock = Row::new(title("simlock-hosts"))
        .description_element(
            div()
                .flex()
                .flex_wrap()
                .child("Let the Device panel lease simulators and emulators from your own pool, added in\u{a0}")
                .child(
                    link("labs-devices-link", "Devices", theme)
                        .on_click(cx.listener(|this, _, _, cx| this.navigate(Page::Devices, cx))),
                )
                .child(". An alpha that may change or break. T3 Code never installs Simlock."),
        )
        .control({
            let on = view.bool("simlockDeviceHostsEnabled", cx);
            view.switch(
                "simlock-hosts",
                on,
                move |this, cx| {
                    this.update(vec![("simlockDeviceHostsEnabled", Value::Bool(!on))], cx);
                },
                theme,
                cx,
            )
        })
        .render(theme);
    let beta = vec![
        view.switch_row(
            "boring-sidebar",
            "Group sidebar threads into project folders. Pinned threads stay on top, and Snoozed and Settled stay below the folders.",
            "boringSidebarEnabled",
            theme,
            cx,
        ),
        view.switch_row(
            "thread-groups",
            "Keep this machine's related threads together in the sidebar, with threads from other projects and machines. Its agents can read and change groups. Turn it on for each machine. While off, its threads keep their groups but nothing shows them.",
            "threadGroupsEnabled",
            theme,
            cx,
        ),
        guest,
        view.switch_row(
            "workflows-beta",
            "Run multi-step workflows from files in the workflows folder of this server's T3 home. Open them from the command palette. While off, nothing in that folder runs; runs wait until it is on again.",
            "workflowsEnabled",
            theme,
            cx,
        ),
        view.switch_row(
            "background-compaction-beta",
            "Prepare context while the agent works with Codex, Claude, Pi, OpenCode 1.x. In Codex tests, pauses fell from 7–8 seconds to about 20 ms. Codex requires remote compaction v2 and applies changes on the next turn.",
            "backgroundCompactionEnabled",
            theme,
            cx,
        ),
        view.switch_row(
            "mcp-gateway-beta",
            "Agents reach HTTP MCP servers through T3 Code, which signs them in and keeps the sign-in out of the agent's config. Servers signed in elsewhere sign in again here. Open threads switch over when their agent restarts.",
            "mcpGatewayEnabled",
            theme,
            cx,
        ),
        simlock,
    ];
    vec![page_section("beta", "Beta", beta, theme)]
}

pub fn about(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let version = env!("CARGO_PKG_VERSION");
    let version_title = div().flex().items_center().gap_2().child("Version").child(
        div()
            .id("app-version-copy")
            .px_1()
            .rounded(px(4.))
            .text_size(px(11.))
            .line_height(px(16.))
            .font_family(crate::assets::MONO_FONT)
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .child(version)
            .tooltip(crate::ui::tip("Copy version"))
            .on_click(move |_, _, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(version.to_owned()));
                crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Success, "Version copied"),
                    cx,
                );
            }),
    );
    let open_url = |url: &'static str| {
        move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| cx.open_url(url)
    };
    let app = vec![
        Row::new("")
            .title_element(version_title)
            .description("Current version of the application.")
            .render(theme),
        Row::new(title("mobile-app"))
            .description("Connect to your server from your phone or tablet.")
            .control(
                div()
                    .flex()
                    .gap_2()
                    .child(store_button(
                        view,
                        "ios",
                        "apple",
                        "iPhone and iPad",
                        "App Store",
                        "https://apps.apple.com/us/app/t3-code-remote-claude-more/id6787819824",
                        &super::store_qr::APP_STORE,
                        theme,
                        cx,
                    ))
                    .child(store_button(
                        view,
                        "android",
                        "android",
                        "Android",
                        "Google Play",
                        "https://play.google.com/store/apps/details?id=com.t3tools.t3code",
                        &super::store_qr::GOOGLE_PLAY,
                        theme,
                        cx,
                    )),
            )
            .render(theme),
        Row::new(title("welcome-page"))
            .description("See your agents, import projects, and set up your phone.")
            .control(
                widgets::outline_button("welcome-open", None, "Open", false, theme).opacity(0.64),
            )
            .render(theme),
    ];
    let legal = vec![
        Row::new(title("privacy-policy"))
            .description(
                "How we handle your data, including the pseudonymous product usage data T3 Code collects.",
            )
            .control(
                widgets::outline_button("privacy-policy", None, "View policy", false, theme)
                    .on_click(open_url("https://t3.codes/privacy-policy")),
            )
            .render(theme),
        Row::new(title("open-source-licenses"))
            .description("Notices for dependencies, assets, and optional tools used by T3 Code.")
            .control(
                widgets::outline_button("view-licenses", None, "View licenses", false, theme)
                    .on_click(cx.listener(|this, _, _, cx| this.navigate(Page::Licenses, cx))),
            )
            .render(theme),
    ];
    let _ = view;
    vec![
        page_section("about", "App", app, theme),
        page_section("legal", "Legal", legal, theme),
    ]
}

/// `PageEmptyTile`.
fn tile(icon_name: &'static str, heading: &str, description: &str, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .w(px(204.))
        .p(px(12.))
        .rounded(px(12.))
        .border_1()
        .border_color(widgets::fade(theme.border, 0.6))
        .bg(if theme.is_dark() {
            widgets::fade(theme.card, 0.4)
        } else {
            widgets::over(widgets::fade(theme.card, 0.4), theme.background)
        })
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_sm()
                .line_height(px(20.))
                .text_color(theme.foreground)
                .child(icon(icon_name, px(14.), theme.muted_foreground))
                .child(heading.to_owned()),
        )
        .child(
            div()
                .text_xs()
                .line_height(px(16.))
                .text_color(theme.muted_foreground)
                .child(description.to_owned()),
        )
        .into_any_element()
}

/// `PageEmptyState`: stacked icon tiles, title, description and tiles.
fn page_empty(
    icon_name: &'static str,
    heading: &str,
    description: &str,
    tiles: Vec<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    let card = |offset: f32, rotate: bool| {
        div()
            .absolute()
            .left(px(offset))
            .top_0()
            .size(px(35.))
            .rounded(px(6.))
            .border_1()
            .border_color(theme.border)
            .bg(theme.card)
            .when(rotate, |card| card.opacity(0.8))
    };
    div()
        .flex()
        .flex_col()
        .items_center()
        .pt(px(207.))
        .child(
            div()
                .relative()
                .size(px(36.))
                .child(card(-7., true))
                .child(card(8., true))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(6.))
                        .border_1()
                        .border_color(theme.border)
                        .bg(theme.card)
                        .child(icon(icon_name, px(18.), theme.foreground)),
                ),
        )
        .child(
            div()
                .mt(px(28.))
                .text_sm()
                .line_height(px(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(heading.to_owned()),
        )
        .child(
            div()
                .mt(px(6.))
                .text_sm()
                .line_height(px(20.))
                .text_color(theme.muted_foreground)
                .child(description.to_owned()),
        )
        .child(div().mt(px(28.)).flex().gap_3().children(tiles))
        .into_any_element()
}

pub fn archived(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    match view.loaded("archived").cloned() {
        None | Some(Load::Loading) => vec![page_section(
            "archive",
            "Archive",
            vec![
                Row::new("Loading archived threads")
                    .description("Checking connected environments.")
                    .render(theme),
            ],
            theme,
        )],
        Some(Load::Failed(error)) => vec![page_section(
            "archive",
            "Archive",
            vec![
                Row::new("Could not load archived threads")
                    .description(error)
                    .render(theme),
            ],
            theme,
        )],
        Some(Load::Ready(snapshot)) => {
            let threads = snapshot["threads"].as_array().cloned().unwrap_or_default();
            if threads.is_empty() {
                return vec![page_empty(
                    "archive",
                    "No archived threads",
                    "Threads you archive stay here and can be restored at any time.",
                    vec![
                        tile(
                            "archive",
                            "Archive a thread",
                            "From its menu in the sidebar.",
                            theme,
                        ),
                        tile(
                            "check-check",
                            "Settled threads",
                            "Cleared from Settled.",
                            theme,
                        ),
                    ],
                    theme,
                )];
            }
            let projects = snapshot["projects"].as_array().cloned().unwrap_or_default();
            let now = crate::time::now();
            let mut sections = Vec::new();
            let mut order: Vec<String> = Vec::new();
            for thread in &threads {
                let project = thread["projectId"].as_str().unwrap_or_default().to_owned();
                if !order.contains(&project) {
                    order.push(project);
                }
            }
            for project_id in order {
                let project_title = projects
                    .iter()
                    .find(|project| project["id"].as_str() == Some(&project_id))
                    .and_then(|project| project["title"].as_str())
                    .unwrap_or("Project")
                    .to_owned();
                let rows = threads
                    .iter()
                    .filter(|thread| thread["projectId"].as_str() == Some(&project_id))
                    .map(|thread| archived_row(thread, now, theme, cx))
                    .collect();
                sections.push(page_section(&project_id, &project_title, rows, theme));
            }
            sections
        }
    }
}

fn archived_row(
    thread: &Value,
    now: i64,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let id = thread["id"].as_str().unwrap_or_default().to_owned();
    let title_text = thread["title"].as_str().unwrap_or_default().to_owned();
    let archived_at = thread["archivedAt"]
        .as_str()
        .or(thread["createdAt"].as_str())
        .unwrap_or_default();
    let created_at = thread["createdAt"].as_str().unwrap_or_default();
    let description = format!(
        "Archived {} · Created {}",
        crate::time::relative_ago(archived_at, now),
        crate::time::relative_ago(created_at, now)
    );
    let action =
        |kind: &'static str, icon_name: &'static str, label: &'static str, destructive: bool| {
            let id = id.clone();
            let hover = theme.accent;
            div()
                .id(SharedString::from(format!("archived-{kind}-{id}")))
                .flex()
                .items_center()
                .justify_center()
                .size(px(28.))
                .rounded(px(8.))
                .border_1()
                .border_color(if destructive {
                    widgets::fade(theme.destructive, 0.32)
                } else {
                    theme.input
                })
                .bg(widgets::field_bg(theme))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(icon(
                    icon_name,
                    px(14.),
                    if destructive {
                        theme.error_foreground
                    } else {
                        theme.foreground
                    },
                ))
                .tooltip(crate::ui::tip(label))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let payload = json!({
                        "type": kind,
                        "commandId": uuid::Uuid::new_v4().to_string(),
                        "threadId": id,
                    });
                    let view = cx.entity().downgrade();
                    this.session.update(cx, |session, cx| {
                        session.rpc(
                            t3_client::t3_protocol::methods::DISPATCH_COMMAND,
                            payload,
                            cx,
                            move |_, result, cx| {
                                if let Err(error) = result {
                                    crate::toast::show(
                                        crate::toast::Toast::new(
                                            crate::toast::Kind::Error,
                                            if kind == "thread.delete" {
                                                "Failed to delete thread"
                                            } else {
                                                "Failed to unarchive thread"
                                            },
                                        )
                                        .description(error),
                                        cx,
                                    );
                                }
                                let _ = view.update(cx, |view, cx| {
                                    view.reload(
                                        "archived",
                                        "orchestration.getArchivedShellSnapshot",
                                        json!({}),
                                        cx,
                                    );
                                });
                            },
                        );
                    });
                }))
        };
    Row::new(title_text)
        .description(description)
        .control(
            div()
                .flex()
                .gap_2()
                .child(action("thread.unarchive", "archive-x", "Unarchive", false))
                .child(action("thread.delete", "trash-2", "Delete", true)),
        )
        .render(theme)
}

pub fn licenses(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let body: AnyElement = match view.loaded("licenses").cloned() {
        None | Some(Load::Loading) => div()
            .px_4()
            .py_3()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child("Loading open-source notices…")
            .into_any_element(),
        Some(Load::Failed(error)) => div()
            .flex()
            .flex_col()
            .gap_2()
            .px_4()
            .py_3()
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child("Open-source notices are unavailable"),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(error),
            )
            .child(
                widgets::outline_button("licenses-retry", None, "Try again", false, theme)
                    .w(px(96.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.data.remove("licenses");
                        super::opened(this, cx);
                        cx.notify();
                    })),
            )
            .into_any_element(),
        Some(Load::Ready(manifest)) => {
            let entries = manifest["entries"].as_array().cloned().unwrap_or_default();
            div()
                .flex()
                .flex_col()
                .children(entries.iter().take(500).enumerate().map(|(index, entry)| {
                    let id = format!("license-{index}");
                    let open = view.unfolded.contains(&id);
                    let name = entry["name"].as_str().unwrap_or_default().to_owned();
                    let license = entry["license"].as_str().unwrap_or_default().to_owned();
                    div()
                        .flex()
                        .flex_col()
                        .when(index > 0, |row| {
                            row.border_t_1()
                                .border_color(widgets::fade(theme.border, 0.5))
                        })
                        .child(
                            div()
                                .id(SharedString::from(id.clone()))
                                .flex()
                                .items_center()
                                .gap(px(10.))
                                .h(px(36.))
                                .px_4()
                                .cursor_pointer()
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.toggle_fold(&id, cx)),
                                )
                                .child(icon(
                                    if open {
                                        "chevron-down"
                                    } else {
                                        "chevron-right"
                                    },
                                    px(14.),
                                    theme.muted_foreground,
                                ))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(license),
                                ),
                        )
                        .when(open, |row| {
                            row.child(
                                div()
                                    .px_4()
                                    .pb_3()
                                    .text_xs()
                                    .font_family(crate::assets::MONO_FONT)
                                    .text_color(theme.muted_foreground)
                                    .child(
                                        entry["noticeText"].as_str().unwrap_or_default().to_owned(),
                                    ),
                            )
                        })
                }))
                .into_any_element()
        }
    };
    let count = match view.loaded("licenses") {
        Some(Load::Ready(manifest)) => manifest["entries"].as_array().map_or(0, Vec::len),
        _ => 0,
    };
    vec![
        widgets::section(
            "open-source-licenses",
            "Third-party notices",
            (count > 0).then(|| {
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{count} notices"))
                    .into_any_element()
            }),
            None,
            widgets::group(vec![body], theme),
            theme,
        )
        .into_any_element(),
    ]
}

/// A store button and its popover: the store, a QR code of its link and a button that opens it.
#[allow(clippy::too_many_arguments)]
fn store_button(
    view: &SettingsView,
    key: &str,
    glyph: &'static str,
    label: &'static str,
    store: &'static str,
    url: &'static str,
    code: &'static [&'static str],
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let menu_id = SharedString::from(format!("mobile-{key}"));
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let popover = open.then(|| {
        gpui_kit::deferred(
            div().absolute().top(px(32.)).right_0().child(
                crate::ui::popup(theme)
                    .id(SharedString::from(format!("mobile-{key}-popover")))
                    .p_4()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                        this.open_menu = None;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap_3()
                            .whitespace_nowrap()
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(px(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(store),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .line_height(px(16.))
                                    .text_color(theme.muted_foreground)
                                    .child("Scan with your phone camera."),
                            )
                            .child(
                                div()
                                    .p(px(6.))
                                    .rounded(px(10.))
                                    .bg(gpui_kit::white())
                                    .child(super::store_qr::code(code, 128., 1, gpui_kit::black())),
                            )
                            .child(
                                widgets::outline_button(
                                    SharedString::from(format!("mobile-{key}-open")),
                                    None,
                                    format!("Open {store}"),
                                    false,
                                    theme,
                                )
                                .on_click(move |_, _, cx| cx.open_url(url)),
                            ),
                    ),
            ),
        )
        .with_priority(1)
    });
    div()
        .relative()
        .child(
            widgets::outline_button(menu_id.clone(), Some(glyph), label, false, theme)
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx))),
        )
        .children(popover)
        .into_any_element()
}
