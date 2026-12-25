//! Projects (`ProjectsSettings` with no project chosen), Scheduled tasks
//! (`ScheduledTasksSettings`) and Tools (`ToolsSettingsPanel`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsEvent;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView, page_section};
use crate::theme::Theme;
use crate::thread_details::scripts::{DEFAULTS, command_of, glyph};
use crate::ui::icon;

/// `formatEnvironmentQueryError` for a failed request.
const REQUEST_FAILED: &str = "The environment request failed.";

pub fn projects(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let chosen = view.selected_project.clone().and_then(|id| {
        // The checkout the page reads from: the picked one where it is in scope.
        let member = view.project_scope(cx).into_iter().next();
        let id = member.map_or(id, |(_, member)| member);
        let host = view.host.read(cx);
        let mut projects = host.shell.projects.iter();
        projects.find(|project| project.id == id).cloned()
    });
    if let Some(project) = chosen {
        return super::project::page(view, &project, theme, window, cx);
    }
    let session = view.session.read(cx);
    let environment = session.environment_label().to_owned();
    let projects = view.project_choices(cx);
    let choose = div()
        .flex()
        .flex_col()
        .items_center()
        .pt_1()
        .child(crate::ui::empty_media("folder-open", theme))
        .child(
            div()
                .mt(dp(28.))
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(t("Choose a project")),
        )
        .child(
            div()
                .mt(dp(6.))
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(t(
                    "Choose a project to manage its name, icon, checkouts and actions.",
                )),
        )
        .child(
            div().mt(dp(28.)).child(
                widgets::outline_button(
                    "projects-add",
                    Some("folder-plus"),
                    t("Add project"),
                    false,
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.session
                        .update(cx, |_, cx| cx.emit(crate::session::OpenAddProject));
                })),
            ),
        )
        .into_any_element();
    let import = widgets::group(
        vec![
            Row::new(t("Import projects and their threads"))
                .description(environment)
                .control(
                    widgets::outline_button(
                        "projects-import",
                        None,
                        crate::i18n::meaning(0x115c_69de_3202_f664, "Open"),
                        false,
                        theme,
                    )
                    .opacity(0.64),
                )
                .render(theme),
        ],
        theme,
    )
    .into_any_element();
    let rows: Vec<AnyElement> = projects
        .into_iter()
        .map(|choice| {
            let project = choice.project;
            let (id, title, root) = (
                project.id.clone(),
                choice.label,
                project.workspace_root.clone(),
            );
            let root = if choice.archived {
                let archived = t("Archived");
                format!("{archived} · {root}")
            } else {
                root
            };
            let hover = theme.accent;
            let select_id = id.clone();
            div()
                .id(SharedString::from(format!("project-row-{id}")))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.pick_project(Some(select_id.clone()), cx);
                }))
                .flex()
                .items_center()
                .gap_3()
                .h(dp(44.))
                .px_4()
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(crate::project_icon::project_icon(
                    Some(&project),
                    &title,
                    dp(16.),
                    theme,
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
                                .text_sm()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.foreground)
                                .child(title),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(root),
                        ),
                )
                .child(icon("chevron-right", dp(16.), theme.muted_foreground))
                .into_any_element()
        })
        .collect();
    let actions = widgets::group(action_rows(view, DEFAULTS, theme, cx), theme);
    // One centred block with its own `gap-4`, where other pages have 32px between sections.
    vec![
        div()
            .flex()
            .flex_col()
            .gap_4()
            .children(vec![
                choose,
                import,
                page_section("projects-list", t("Your projects"), rows, theme),
                widgets::section(
                    "project-actions",
                    t("Default actions"),
                    None,
                    Some(
                        t("Inherited by every project on this environment unless overridden.")
                            .into(),
                    ),
                    actions,
                    theme,
                )
                .into_any_element(),
            ])
            .into_any_element(),
    ]
}

/// `ProjectActionsList` and the row that adds an action.
pub(super) fn action_rows(
    view: &SettingsView,
    project: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let session = view.session.read(cx);
    let locked = session.grants.deny("settings:write");
    let scripts = session.project_scripts(project);
    let edit = |script: Option<Value>| {
        let project = project.to_owned();
        move |_: &mut SettingsView,
              _: &gpui_kit::ClickEvent,
              _: &mut Window,
              cx: &mut Context<SettingsView>| {
            if !locked {
                cx.emit(SettingsEvent::EditScript {
                    project: project.clone(),
                    script: script.clone(),
                });
            }
        }
    };
    let none = scripts.is_empty().then(|| {
        div()
            .px_4()
            .py_2()
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.muted_foreground)
            .child(t("No actions configured."))
            .into_any_element()
    });
    let mut rows: Vec<AnyElement> = none.into_iter().collect();
    for script in scripts {
        let text = |key: &str| script[key].as_str().unwrap_or_default().to_owned();
        let id = text("id");
        let marks = [
            (
                script["runOnWorktreeCreate"] == true,
                crate::i18n::meaning(0x1a63_f216_3cf1_22a4, "setup"),
            ),
            (script["runOnSettle"] == true, t("on settle")),
            (!text("previewUrl").is_empty(), t("preview · desktop only")),
        ];
        let marks = marks.into_iter().filter(|(on, _)| *on).map(|(_, label)| {
            div()
                .flex_none()
                .rounded(dp(4.))
                .border_1()
                .border_color(widgets::fade(theme.border, 0.6))
                .px(dp(6.))
                .py(px(1.))
                .text_size(dp(11.))
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(label)
        });
        let key = crate::keybindings::shortcut_of(&command_of(&id), cx);
        let group = SharedString::from(format!("action-{id}"));
        let hover = theme.accent;
        let gear = div()
            .id(SharedString::from(format!("edit-{id}")))
            .flex()
            .items_center()
            .justify_center()
            .size(dp(24.))
            .rounded(dp(6.))
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(icon("settings", dp(14.), theme.muted_foreground))
            .when(locked, |gear| gear.opacity(0.64))
            .on_click(cx.listener(edit(Some(script.clone()))));
        let gear = widgets::tabbed(gear, theme);
        rows.push(
            div()
                .group(group.clone())
                .flex()
                .items_center()
                .gap_8()
                .px_4()
                .py_2()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .min_h(dp(20.))
                                .child(icon(
                                    glyph(script["icon"].as_str()),
                                    dp(16.),
                                    theme.muted_foreground,
                                ))
                                .child(
                                    div()
                                        .min_w_0()
                                        .truncate()
                                        .text_sm()
                                        .line_height(dp(20.))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(text("name")),
                                )
                                .children(marks),
                        )
                        .child(
                            div()
                                .truncate()
                                .font_family(crate::prefs::mono_font())
                                .text_xs()
                                .line_height(dp(18.))
                                .text_color(theme.muted_foreground)
                                .child(text("command")),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .children(key.map(|key| {
                            div()
                                .text_xs()
                                .line_height(dp(16.))
                                .text_color(theme.muted_foreground)
                                .child(crate::keybindings::label(&key))
                        }))
                        .child(
                            div()
                                .opacity(0.)
                                .group_hover(group, |style| style.opacity(1.))
                                .child(gear),
                        ),
                )
                .into_any_element(),
        );
    }
    let description = if project == DEFAULTS {
        t("Runs in each project's checkout or worktree, with an optional shortcut.")
    } else {
        t("Runs in this checkout or its worktree, with an optional shortcut.")
    };
    rows.push(
        Row::new(t("Add action"))
            .title_element(
                div()
                    .flex()
                    .items_center()
                    .gap(dp(8.))
                    // An `inline-flex` in its line box is 2px taller than its text.
                    .pb(dp(2.))
                    .child(icon("plus", dp(14.), theme.muted_foreground))
                    .child(t("Add action")),
            )
            .description(description)
            .reset(if project == DEFAULTS {
                crate::settings::lock::Saved::from(None)
            } else {
                view.reset_for("project-actions", "defaultProjectScripts", theme, cx)
            })
            .control(
                widgets::outline_button_with(
                    "project-add-action",
                    Some(icon("plus", dp(14.), theme.muted_foreground).into_any_element()),
                    crate::i18n::meaning(0x35d8_256c_1b3e_02ba, "Add"),
                    false,
                    theme,
                )
                .when(locked, |add| add.opacity(0.64))
                .on_click(cx.listener(edit(None))),
            )
            .render(theme),
    );
    rows
}

pub fn tools(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let gateway = match view.loaded("mcp-gateway") {
        Some(Load::Failed(_)) => Row::new(t("Couldn't check your MCP servers"))
            .description(t(REQUEST_FAILED))
            .control(
                widgets::outline_button("mcp-retry", None, t("Try again"), false, theme).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.reload("mcp-gateway", "mcpGateway.servers", json!({}), cx);
                    }),
                ),
            )
            .render(theme),
        Some(Load::Ready(value)) => {
            let servers = value["servers"].as_array().cloned().unwrap_or_default();
            if servers.is_empty() {
                div().into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .children(servers.iter().map(|server| {
                        Row::new(server["name"].as_str().unwrap_or_default().to_owned())
                            .render(theme)
                    }))
                    .into_any_element()
            }
        }
        _ => div().h(dp(66.)).into_any_element(),
    };
    let add = widgets::outline_button(
        "mcp-add-server",
        Some("plus"),
        t("Add server"),
        false,
        theme,
    )
    .opacity(0.64)
    .into_any_element();
    let found: Vec<AnyElement> = match view.loaded("agent-mcp") {
        Some(Load::Ready(value)) => {
            let servers = value["servers"].as_array().cloned().unwrap_or_default();
            let mut rows = vec![
                div()
                    .flex()
                    .items_center()
                    .h(dp(33.))
                    .px_4()
                    .text_xs()
                    .text_color(widgets::fade(theme.muted_foreground, 0.75))
                    .child(div().w(dp(200.)).child(t("Server")))
                    .child(div().w(dp(352.)).child(t("Address or command")))
                    .child(div().child(crate::i18n::meaning(0xe9f4_c03a_60bb_16e0, "From")))
                    .into_any_element(),
            ];
            rows.extend(servers.iter().map(|server| {
                let transport = &server["transport"];
                let http = transport["type"] == "http";
                let summary = if http {
                    transport["url"].as_str().unwrap_or_default().to_owned()
                } else {
                    let mut parts =
                        vec![transport["command"].as_str().unwrap_or_default().to_owned()];
                    if let Some(args) = transport["args"].as_array() {
                        parts.extend(args.iter().filter_map(Value::as_str).map(str::to_owned));
                    }
                    parts.join(" ")
                };
                let agents: Vec<String> = server["sources"]
                    .as_array()
                    .map(|sources| {
                        let mut agents: Vec<String> = sources
                            .iter()
                            .filter_map(|source| source["agent"].as_str().map(str::to_owned))
                            .collect();
                        agents.dedup();
                        agents
                    })
                    .unwrap_or_default();
                div()
                    .flex()
                    .items_center()
                    .h(dp(43.))
                    .px_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .w(dp(200.))
                            .child(icon(
                                if http { "globe" } else { "terminal" },
                                dp(16.),
                                theme.foreground,
                            ))
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.foreground)
                                    .child(server["name"].as_str().unwrap_or_default().to_owned()),
                            ),
                    )
                    .child(
                        div()
                            .w(dp(336.))
                            .mr_4()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_xs()
                            .font_family(crate::prefs::mono_font())
                            .text_color(theme.muted_foreground)
                            .child(summary),
                    )
                    .child(
                        div()
                            .flex_1()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(agents.join(", ")),
                    )
                    .child(
                        widgets::outline_button(
                            SharedString::from(format!(
                                "mcp-add-{}",
                                server["name"].as_str().unwrap_or_default()
                            )),
                            None,
                            t("Add"),
                            false,
                            theme,
                        )
                        .opacity(0.64),
                    )
                    .into_any_element()
            }));
            rows
        }
        Some(Load::Failed(error)) => vec![
            Row::new(t("Found in your agents"))
                .description(error.clone())
                .render(theme),
        ],
        _ => vec![div().h(dp(66.)).into_any_element()],
    };
    let source = view.select(
        "agent-mcp-source",
        &Value::from("all"),
        super::choices(&[("all", t("All agents"))]),
        160.,
        theme,
        cx,
        |_, _, _| {},
    );
    vec![
        widgets::section(
            "mcp-servers",
            t("MCP servers"),
            Some(add),
            None,
            widgets::group(vec![gateway], theme),
            theme,
        )
        .into_any_element(),
        widgets::section(
            "agent-mcp-servers",
            t("Found in your agents"),
            Some(source),
            Some(t("Servers from your agents' own configs. Adding one copies it to T3 Code without changing their files.").into()),
            widgets::group(found, theme),
            theme,
        )
        .into_any_element(),
    ]
}
