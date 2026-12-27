//! Labs (`LabsSettingsPanel`), About (`AboutSettingsPanel`), Archive (`ArchivedThreadsPanel`)
//! and Open source licenses (`OpenSourceLicenses`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, Page, SettingsView, page_section, title};
use crate::theme::Theme;
use crate::ui::Tipped as _;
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

/// `WorkflowSkippedRunsRow`.
fn skipped_runs(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    const KEY: &str = "workflowSkippedRunsKept";
    const MOST: u64 = 10_000;
    let mixed = view.mixed(KEY, cx);
    let kept = view.value(KEY, cx).as_u64().unwrap_or_default();
    let (shown, placeholder) = if mixed {
        (String::new(), t("Mixed"))
    } else {
        (kept.to_string(), "")
    };
    let id = "workflow-skipped-runs";
    let field = view.unframed_field(
        id,
        &shown,
        placeholder,
        window,
        cx,
        move |this, text, cx| match text.trim().parse::<u64>() {
            Ok(next) if mixed || next != kept => {
                this.update(vec![(KEY, next.min(MOST).into())], cx);
            }
            _ => cx.notify(),
        },
    );
    Row::new(title(id))
        .description(t("How many skipped runs each workflow keeps in its history. Older skipped runs are deleted; runs that did something are always kept."))
        .reset(view.reset_for(id, KEY, theme, cx))
        .control(
            widgets::field(theme, Some(96.))
                .child(div().flex_1().min_w_0().child(field.text_center())),
        )
        .render(theme)
}

/// `AgentFeedbackRow`: only where every machine in scope honors it.
fn agent_feedback(
    view: &SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    const ID: &str = "agent-feedback";
    const KEY: &str = "agentFeedback";
    if view.targets(cx).is_empty()
        || !view.project_scope(cx).is_empty()
        || !super::storage::supported(view, KEY, cx)
    {
        return None;
    }
    let mixed = view.mixed(KEY, cx);
    let mode = view.value(KEY, cx)["mode"].clone();
    let about = if mixed {
        t("The selected machines use different agent feedback modes.")
    } else {
        match mode.as_str() {
            Some("on-request") => t(
                "When you ask, agents show you a short report about T3 Code and send it to the T3 team if you approve.",
            ),
            Some("auto") => t(
                "Agents also report T3 Code problems they hit on their own, such as a T3 tool that failed.",
            ),
            _ => t("Agents send no feedback to the T3 team."),
        }
    };
    let current = if mixed { t("Mixed").into() } else { mode };
    let modes = super::choices(&[
        ("off", "Off"),
        ("on-request", "When I ask"),
        ("auto", "Automatic"),
    ]);
    let select = view.select(ID, &current, modes, 160., theme, cx, |this, mode, cx| {
        this.update(vec![(KEY, serde_json::json!({ "mode": mode }))], cx);
    });
    let row = Row::new(title(ID))
        .description(about)
        .reset(view.reset_for(ID, KEY, theme, cx))
        .control(select)
        .render(theme);
    Some(row)
}

pub fn labs(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let access = link("labs-access-link", t("Sharing & access"), theme)
        .on_click(cx.listener(|this, _, _, cx| this.navigate(Page::Access, cx)));
    let [guest_before, _, guest_after] = crate::i18n::around(tr_pieces!(
        "Share a thread with a guest who watches it live in a browser and sends messages you approve. Needs T3 Connect: sign in and link this machine in Sharing & access. Turning it off stops every guest link."
    ));
    let guest = widgets::with_link(&guest_before, access, &guest_after);
    let devices = link("labs-devices-link", t("Devices"), theme)
        .on_click(cx.listener(|this, _, _, cx| this.navigate(Page::Devices, cx)));
    let pool = link("labs-simlock-link", "Simlock", theme)
        .on_click(|_, _, cx| cx.open_url("https://incubator.callstack.com/simlock/"));
    let (mut pool, mut devices) = (Some(pool), Some(devices));
    let simlock = tr_pieces!(
        "Let the Device panel lease simulators and emulators from your own Simlock pool, added in Devices. An alpha that may change or break. T3 Code never installs Simlock."
    );
    let simlock = widgets::with_links(simlock.into_iter().map(|piece| {
        let link = match piece.mark {
            Some(1) => pool.take(),
            Some(2) => devices.take(),
            _ => None,
        };
        link.map_or(widgets::Part::Words(piece.text), |link| {
            widgets::Part::Link(link.into_any_element())
        })
    }));
    let skipped_runs = view
        .bool("workflowsEnabled", cx)
        .then(|| skipped_runs(view, theme, window, cx));
    let folders = view.bool("boringSidebarEnabled", cx).then(|| {
        view.switch_settings(
            "boring-sidebar-multiline",
            t("Show folder threads on two lines: the title, then the items you place on the sidebar thread card in Appearance."),
            "boringSidebarMultilineRows",
            theme,
            cx,
        )
    });
    let sidebar = view.switch_settings(
        "boring-sidebar",
        t("Group sidebar threads into project folders. Pinned threads stay on top, and Snoozed and Settled stay below the folders."),
        "boringSidebarEnabled",
        theme,
        cx,
    );
    let sidebar = match folders {
        Some(folders) => sidebar.with_nested(folders, theme),
        None => sidebar,
    };
    let mut beta = vec![
        sidebar.render(theme),
        view.switch_row(
            "thread-groups",
            t("Keep this machine's related threads together in the sidebar, with threads from other projects and machines. Its agents can read and change groups. Turn it on for each machine. While off, its threads keep their groups but nothing shows them."),
            "threadGroupsEnabled",
            theme,
            cx,
        ),
        view.switch_row("guest-links", guest, "guestSharingEnabled", theme, cx),
        view.switch_row(
            "workflows-beta",
            t("Run multi-step workflows from files in the workflows folder of this server's T3 home. Open them from the command palette. While off, nothing in that folder runs; runs wait until it is on again."),
            "workflowsEnabled",
            theme,
            cx,
        ),
    ];
    beta.extend(skipped_runs);
    beta.extend([
        view.switch_row(
            "background-compaction-beta",
            tr!("Prepare context while the agent works with {providers}. In Codex tests, pauses fell from 7–8 seconds to about 20 ms. Codex requires remote compaction v2 and applies changes on the next turn.", providers = "Codex, Claude, Pi, OpenCode 1.x"),
            "backgroundCompactionEnabled",
            theme,
            cx,
        ),
        view.switch_row(
            "mcp-gateway-beta",
            t("Agents reach HTTP MCP servers through T3 Code, which signs them in and keeps the sign-in out of the agent's config. Servers signed in elsewhere sign in again here. Open threads switch over when their agent restarts."),
            "mcpGatewayEnabled",
            theme,
            cx,
        ),
        view.switch_row("simlock-hosts", simlock, "simlockDeviceHostsEnabled", theme, cx),
        view.switch_row(
            "x86sim-apple-devices",
            "Run iPhone, iPad and other Apple simulators in the Device panel on machines without Xcode, using this build's own simulator engine. Highly experimental: expect missing apps, crashes and breaking changes. On a Mac with Xcode, the Device panel uses Xcode's simulators either way. Turning it off shuts down these simulators and closes them in every thread.",
            "x86simEnabled",
            theme,
            cx,
        ),
    ]);
    beta.extend(agent_feedback(view, theme, cx));
    vec![page_section("beta", t("Beta"), beta, theme)]
}

pub fn about(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let version = crate::VERSION;
    let version_title = div()
        .flex()
        .items_center()
        .gap_2()
        .child(t("Version"))
        .child(
            div()
                .id("app-version-copy")
                .text_size(dp(11.))
                .line_height(dp(16.))
                .font_family(crate::prefs::mono_font())
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .cursor_pointer()
                .child(version)
                .tip(t("Copy version"))
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(version.to_owned()));
                }),
        );
    let open_url = |url: &'static str| {
        move |_: &gpui_kit::ClickEvent, _: &mut Window, cx: &mut gpui_kit::App| cx.open_url(url)
    };
    let command = crate::cli_command::row(title("cli-command"), theme, cx);
    let primary = view.host.read(cx).primary();
    let usage_data = match primary.telemetry_off() {
        None => t("How we handle your data, including the pseudonymous product usage data T3 Code collects.").to_owned(),
        Some(off) => tr!("How we handle your data. {telemetryOff}", telemetryOff = off),
    };
    let policy = &primary.server_config["managedPolicy"];
    let managed = policy["organization"].as_str().map(|organization| {
        let row = Row::new(t("Organization")).description(tr!(
            "This environment is managed by {organization}. Some settings and features follow its policy.",
            organization
        ));
        match policy["supportUrl"].as_str().map(str::to_owned) {
            Some(url) => row.control(
                widgets::outline_button("managed-support", None, t("Get help"), false, theme)
                    .on_click(move |_, _, cx| cx.open_url(&url)),
            ),
            None => row,
        }
        .render(theme)
    });
    let mut app: Vec<AnyElement> = managed.into_iter().collect();
    app.push(
        version_row(view, theme, cx)
            .title_element(version_title)
            .render(theme),
    );
    app.extend(crate::update_everything::track_row(view, theme, cx));
    app.extend(command);
    app.extend([
        Row::new(title("mobile-app"))
            .description(t("Connect to your server from your phone or tablet."))
            .control(
                div()
                    .flex()
                    .gap_2()
                    .child(store_button(
                        view,
                        "ios",
                        "apple",
                        t("iPhone and iPad"),
                        "App Store",
                        "https://apps.apple.com/us/app/t3-code-remote-claude-more/id6787819824",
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
                        theme,
                        cx,
                    )),
            )
            .render(theme),
        Row::new(title("welcome-page"))
            .description(t(
                "See your agents, import projects, and set up your phone.",
            ))
            .control(
                widgets::outline_button(
                    "welcome-open",
                    None,
                    crate::i18n::meaning(0x115c_69de_3202_f664, "Open"),
                    false,
                    theme,
                )
                .on_click(
                    cx.listener(|_, _, _, cx| cx.emit(super::super::SettingsEvent::OpenWelcome)),
                ),
            )
            .render(theme),
    ]);
    let legal = vec![
        Row::new(title("privacy-policy"))
            .description(usage_data)
            .control(
                widgets::outline_button("privacy-policy", None, t("View policy"), false, theme)
                    .on_click(open_url("https://t3.codes/privacy-policy")),
            )
            .render(theme),
        Row::new(title("open-source-licenses"))
            .description(t(
                "Notices for dependencies, assets, and optional tools used by T3 Code.",
            ))
            .control(
                widgets::outline_button("view-licenses", None, t("View licenses"), false, theme)
                    .on_click(cx.listener(|this, _, _, cx| this.navigate(Page::Licenses, cx))),
            )
            .render(theme),
    ];
    let _ = view;
    vec![
        page_section("about", t("App"), app, theme),
        page_section("legal", t("Legal"), legal, theme),
    ]
}

/// `AboutVersionSection`: the version, and the button for its updates.
fn version_row(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> Row {
    use crate::app_update::{Action, Status};
    use crate::update_everything::{check_providers, is_app_off_track, managed_denial};
    let current = t("Current version of the application.");
    let Some(updates) = crate::app_update::of(cx) else {
        return Row::new("").description(current);
    };
    let state = updates.read(cx).state.clone();
    let action = state.action();
    let label = match (action, state.status) {
        (Action::Download, _) => t("Download"),
        (Action::Install, _) => t("Install"),
        (_, Status::Checking) => t("Checking…"),
        (_, Status::Downloading) => t("Downloading…"),
        // Off its track, "up to date" only means that no change of it is pending.
        (_, Status::UpToDate) if !is_app_off_track(&state) => t("Up to Date"),
        _ => t("Check for Updates"),
    };
    let session = view.host.clone();
    let managed = managed_denial(session.read(cx));
    let reason = state.disabled_reason(managed.clone());
    let lock = super::super::lock::only_locked(managed.clone());
    let description = match (action, &reason) {
        (Action::None, Some(reason)) => reason.clone(),
        (Action::None, None) => current.into(),
        _ => t("Update available.").into(),
    };
    let is_locked = action == Action::None && !state.can_check();
    let button = widgets::outline_button("app-update-check", None, label, false, theme)
        .when(is_locked, |button| button.opacity(0.64).cursor_default())
        .when(!is_locked, |button| {
            button.on_click(move |_, _, cx| {
                if action == Action::None {
                    check_providers(&session, false, cx).detach();
                }
                let managed = managed.clone();
                updates.update(cx, |updates, cx| updates.press(false, managed, cx));
            })
        })
        .when(action != Action::None || reason.is_none(), |button| {
            button.tip(state.tooltip())
        });
    Row::new("")
        .description(description)
        .reset(lock)
        .control(button)
}

/// `PageEmptyTile`.
fn tile(icon_name: &'static str, heading: &str, description: &str, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .w(dp(204.))
        .p(dp(12.))
        .rounded(dp(12.))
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
                .line_height(dp(20.))
                .text_color(theme.foreground)
                .child(icon(icon_name, dp(14.), theme.muted_foreground))
                .child(heading.to_owned()),
        )
        .child(
            div()
                .text_xs()
                .line_height(dp(16.))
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
    div()
        .flex()
        .flex_col()
        .flex_1()
        .items_center()
        .justify_center()
        .pt(dp(80.))
        .child(crate::ui::empty_media(icon_name, theme))
        .child(
            div()
                .mt(dp(28.))
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(heading.to_owned()),
        )
        .child(
            div()
                .mt(dp(6.))
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(description.to_owned()),
        )
        .child(div().mt(dp(28.)).flex().gap_3().children(tiles))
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
            crate::i18n::meaning(0x3da7_3251_e71a_30f9, "Archive"),
            vec![
                Row::new(t("Loading archived threads"))
                    .description(t("Checking connected environments."))
                    .render(theme),
            ],
            theme,
        )],
        Some(Load::Failed(error)) => vec![page_section(
            "archive",
            crate::i18n::meaning(0x3da7_3251_e71a_30f9, "Archive"),
            vec![
                Row::new(t("Could not load archived threads"))
                    .description(error)
                    .render(theme),
            ],
            theme,
        )],
        Some(Load::Ready(snapshot)) => {
            let mut threads = snapshot["threads"].as_array().cloned().unwrap_or_default();
            let server = view.session.read(cx).key;
            threads.retain(|thread| {
                let project = thread["projectId"].as_str().unwrap_or_default();
                view.shows_project(server, project, cx)
            });
            if threads.is_empty() {
                return vec![page_empty(
                    "archive",
                    t("No archived threads"),
                    t("Threads you archive stay here and can be restored at any time."),
                    vec![
                        tile(
                            "archive",
                            t("Archive a thread"),
                            t("From its menu in the sidebar."),
                            theme,
                        ),
                        tile(
                            "check-check",
                            t("Settled threads"),
                            t("Cleared from Settled."),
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
                    .unwrap_or(t("Project"))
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
    let description = tr!(
        "Archived {} · Created {}",
        _ = crate::time::relative_ago(archived_at, now),
        _ = crate::time::relative_ago(created_at, now)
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
                .size(dp(28.))
                .rounded(dp(8.))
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
                    dp(14.),
                    if destructive {
                        theme.error_foreground
                    } else {
                        theme.foreground
                    },
                ))
                .tip(label)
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
                                                t("Failed to delete thread")
                                            } else {
                                                t("Failed to unarchive thread")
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
                .child(action(
                    "thread.unarchive",
                    "archive-x",
                    t("Unarchive"),
                    false,
                ))
                .child(action(
                    "thread.delete",
                    "trash-2",
                    crate::i18n::meaning(0xd632_71c7_d563_fbea, "Delete"),
                    true,
                )),
        )
        .render(theme)
}

/// `formatLicenseBundles`.
fn license_bundles(entry: &Value) -> String {
    let label = |bundle: &str| match bundle {
        "android" => "Android".to_owned(),
        "assets" => t("Assets").to_owned(),
        "desktop" => t("Desktop").to_owned(),
        "device-tools" => t("Device tools").to_owned(),
        "ios" => "iOS".to_owned(),
        "mobile" => crate::i18n::meaning(0xe7de_4d22_21b8_10ec, "Mobile").to_owned(),
        "server" => t("Server").to_owned(),
        "web" => t("Web").to_owned(),
        other => other.to_owned(),
    };
    entry["bundles"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(label)
        .collect::<Vec<_>>()
        .join(", ")
}

/// `filterThirdPartyLicenseEntries`: every whitespace-separated term in name, version, license or
/// bundles.
fn license_matches(entry: &Value, terms: &[String]) -> bool {
    let mut searchable = vec![
        entry["name"].as_str().unwrap_or_default().to_owned(),
        entry["version"].as_str().unwrap_or_default().to_owned(),
        entry["license"].as_str().unwrap_or_default().to_owned(),
    ];
    searchable.extend(
        entry["bundles"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    );
    searchable.push(license_bundles(entry));
    let searchable = searchable.join(" ").to_lowercase();
    terms.iter().all(|term| searchable.contains(term.as_str()))
}

/// `Button size="icon-micro" variant="ghost-muted"` around a 12px icon.
fn micro_icon_button(
    id: impl Into<SharedString>,
    name: &'static str,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let accent = theme.accent;
    div()
        .id(id.into())
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(20.))
        .rounded(dp(4.))
        .cursor_pointer()
        .hover(move |style| style.bg(accent))
        .child(icon(name, dp(12.), theme.muted_foreground))
}

const LICENSES_SEARCH: &str = "licenses-search";
pub const LICENSES_SEARCH_OPEN: &str = "licenses-search-open";
const LICENSES_OPEN_ENTRY: &str = "licenses-open-entry";

/// `LicenseNoticeRow`: one notice, opened one at a time.
fn license_row(
    index: usize,
    entry: &Value,
    open: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let name = entry["name"].as_str().unwrap_or_default().to_owned();
    let version = entry["version"].as_str().map(str::to_owned);
    let summary = format!(
        "{} · {}",
        entry["license"].as_str().unwrap_or_default(),
        license_bundles(entry)
    );
    let source = entry["sourceUrl"].as_str().map(str::to_owned);
    let key = json!([entry["kind"], entry["name"], entry["version"]]);
    let hover = widgets::fade(theme.muted, 0.35);
    let muted = theme.muted_foreground;
    let foreground = theme.foreground;
    div()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .items_center()
                .min_h(dp(36.))
                .hover(move |style| style.bg(hover))
                .child(
                    div()
                        .id(SharedString::from(format!("license-{index}")))
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_center()
                        .gap(dp(10.))
                        .min_h(dp(36.))
                        .px_4()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.scratch.get(LICENSES_OPEN_ENTRY) == Some(&key) {
                                this.scratch.remove(LICENSES_OPEN_ENTRY);
                            } else {
                                this.scratch.insert(LICENSES_OPEN_ENTRY.into(), key.clone());
                            }
                            cx.notify();
                        }))
                        .child(icon(
                            if open {
                                "chevron-down"
                            } else {
                                "chevron-right"
                            },
                            dp(14.),
                            muted,
                        ))
                        .child(
                            div()
                                .flex()
                                .flex_1()
                                .min_w_0()
                                .items_baseline()
                                .gap_2()
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(foreground)
                                        .child(name),
                                )
                                .children(version.map(|version| {
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .font_family(crate::prefs::mono_font())
                                        .text_color(muted)
                                        .child(version)
                                })),
                        )
                        .child(
                            div()
                                .flex_none()
                                .max_w(gpui_kit::relative(0.42))
                                .truncate()
                                .text_xs()
                                .text_color(muted)
                                .child(summary),
                        ),
                )
                .children(source.map(|url| {
                    micro_icon_button(format!("license-source-{index}"), "external-link", theme)
                        .mr_4()
                        .on_click(move |_, _, cx| cx.open_url(&url))
                })),
        )
        .when(open, |row| {
            row.child(
                div().px(dp(40.)).pt_1().pb_4().child(
                    div()
                        .max_w(dp(76. * 7.2))
                        .text_xs()
                        .line_height(dp(20.))
                        .font_family(crate::prefs::mono_font())
                        .text_color(widgets::fade(foreground, 0.8))
                        .child(entry["noticeText"].as_str().unwrap_or_default().to_owned()),
                ),
            )
        })
        .into_any_element()
}

pub fn licenses(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let searching = view.scratch.contains_key(LICENSES_SEARCH_OPEN);
    let search = searching.then(|| {
        view.bare_text_field(
            LICENSES_SEARCH,
            "",
            t("Search licenses"),
            window,
            cx,
            |_, _, cx| cx.notify(),
        )
    });
    let query = view
        .inputs
        .get(LICENSES_SEARCH)
        .map(|input| input.read(cx).value().to_string())
        .unwrap_or_default();
    if searching {
        // `onBlur`: an empty search closes once focus leaves it.
        let focused = view.inputs.get(LICENSES_SEARCH).is_some_and(|input| {
            gpui_kit::Focusable::focus_handle(input.read(cx), cx).is_focused(window)
        });
        if !focused && view.scratch.get(LICENSES_SEARCH_OPEN) == Some(&json!(false)) {
            // `autoFocus`: the field exists from this render on.
            if let Some(input) = view.inputs.get(LICENSES_SEARCH).cloned() {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
        } else if focused {
            view.scratch
                .insert(LICENSES_SEARCH_OPEN.into(), json!(true));
        } else if query.is_empty() && view.scratch.get(LICENSES_SEARCH_OPEN) == Some(&json!(true)) {
            view.scratch.remove(LICENSES_SEARCH_OPEN);
        }
    }
    let terms: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let (total, shown) = match view.loaded("licenses") {
        Some(Load::Ready(manifest)) => {
            let entries = manifest["entries"]
                .as_array()
                .map_or(&[][..], Vec::as_slice);
            (
                entries.len(),
                entries
                    .iter()
                    .filter(|entry| license_matches(entry, &terms))
                    .count(),
            )
        }
        _ => (0, 0),
    };
    let body: AnyElement = match view.loaded("licenses").cloned() {
        None | Some(Load::Loading) => div()
            .px_4()
            .py_5()
            .text_sm()
            .line_height(dp(24.))
            .text_color(theme.muted_foreground)
            .child(t("Loading open-source notices…"))
            .into_any_element(),
        Some(Load::Failed(error)) => div()
            .flex()
            .flex_col()
            .items_start()
            .gap_3()
            .px_4()
            .py_5()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(t("Open-source notices are unavailable")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(widgets::fade(theme.muted_foreground, 0.8))
                            .child(error),
                    ),
            )
            .child(
                widgets::outline_button("licenses-retry", None, t("Try again"), false, theme)
                    .w(dp(96.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.data.remove("licenses");
                        super::opened(this, cx);
                        cx.notify();
                    })),
            )
            .into_any_element(),
        Some(Load::Ready(manifest)) => {
            let open_key = view.scratch.get(LICENSES_OPEN_ENTRY).cloned();
            let rows: Vec<AnyElement> = manifest["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|entry| license_matches(entry, &terms))
                .enumerate()
                .map(|(index, entry)| {
                    let key = json!([entry["kind"], entry["name"], entry["version"]]);
                    license_row(index, entry, open_key.as_ref() == Some(&key), theme, cx)
                })
                .collect();
            if rows.is_empty() {
                div()
                    .px_4()
                    .py_8()
                    .text_center()
                    .text_sm()
                    .line_height(dp(24.))
                    .text_color(theme.muted_foreground)
                    .child(t("No licenses match that search."))
                    .into_any_element()
            } else {
                div().flex().flex_col().children(rows).into_any_element()
            }
        }
    };
    let search_focused = view.inputs.get(LICENSES_SEARCH).is_some_and(|input| {
        gpui_kit::Focusable::focus_handle(input.read(cx), cx).is_focused(window)
    });
    let count = div()
        .whitespace_nowrap()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(if shown == total {
            tr!("{count} notices", count = total)
        } else {
            tr!("{selected} of {total}", selected = shown, total)
        });
    let action = (total > 0).then(|| match search {
        None => div()
            .flex()
            .items_center()
            .gap(dp(6.))
            .child(count)
            .child(
                micro_icon_button("licenses-search-button", "search", theme).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.scratch
                            .insert(LICENSES_SEARCH_OPEN.into(), json!(false));
                        cx.notify();
                    },
                )),
            )
            .into_any_element(),
        Some(search) => div()
            .flex()
            .items_center()
            .gap_2()
            .child(count)
            .child(
                widgets::field(theme, Some(176.))
                    .h(dp(26.))
                    .px(dp(9.))
                    .gap(dp(5.))
                    // `has-focus-visible:border-ring ring-[3px] ring-inset ring-ring/24`.
                    .when(search_focused, |field| {
                        field
                            .border_color(theme.ring)
                            .shadow(vec![gpui_kit::BoxShadow {
                                color: theme.ring.opacity(0.24),
                                offset: gpui_kit::point(px(0.), px(0.)),
                                blur_radius: px(0.),
                                spread_radius: dp(4.),
                                inset: true,
                            }])
                    })
                    .child(icon(
                        "search",
                        dp(12.),
                        widgets::fade(theme.muted_foreground, 0.8),
                    ))
                    .child(div().flex_1().min_w_0().child(search)),
            )
            .into_any_element(),
    });
    vec![
        widgets::section(
            "open-source-licenses",
            t("Third-party notices"),
            action,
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
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let menu_id = SharedString::from(format!("mobile-{key}"));
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let popover = open.then(|| {
        gpui_kit::deferred(
            div().absolute().top(dp(32.)).right_0().child(
                crate::menu::popover(theme)
                    .id(SharedString::from(format!("mobile-{key}-popover")))
                    .p_4()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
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
                                    .line_height(dp(14.))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.foreground)
                                    .child(store),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .text_color(theme.muted_foreground)
                                    .child(t("Scan with your phone camera.")),
                            )
                            .child(
                                div()
                                    .p(dp(6.))
                                    .rounded(dp(10.))
                                    .bg(gpui_kit::white())
                                    .children(
                                        crate::qr::encode_text(url, crate::qr::Ecc::Medium).map(
                                            |code| {
                                                crate::qr::element(code, 128., 1, gpui_kit::black())
                                            },
                                        ),
                                    ),
                            )
                            .child(
                                widgets::outline_button(
                                    SharedString::from(format!("mobile-{key}-open")),
                                    None,
                                    tr!("Open {}", _ = store),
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
