//! Projects (`ProjectsSettings` with no project chosen), Scheduled tasks
//! (`ScheduledTasksSettings`) and Tools (`ToolsSettingsPanel`).

use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px,
};
use serde_json::{Value, json};

use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsView, page_section};
use crate::theme::Theme;
use crate::ui::icon;

/// `formatEnvironmentQueryError` for a failed request.
const REQUEST_FAILED: &str = "The environment request failed.";

pub fn projects(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let session = view.session.read(cx);
    let environment = session.environment_label.clone().unwrap_or_default();
    let projects = session.shell.projects.clone();
    let choose = div()
        .flex()
        .flex_col()
        .items_center()
        .pt_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(36.))
                .rounded(px(6.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.card)
                .child(icon("folder-open", px(18.), theme.foreground)),
        )
        .child(
            div()
                .mt(px(28.))
                .text_sm()
                .line_height(px(20.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child("Choose a project"),
        )
        .child(
            div()
                .mt(px(6.))
                .text_sm()
                .line_height(px(20.))
                .text_color(theme.muted_foreground)
                .child("Choose a project to manage its name, icon, checkouts and actions."),
        )
        .child(
            div().mt(px(28.)).child(
                widgets::outline_button(
                    "projects-add",
                    Some("folder-plus"),
                    "Add project",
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
            Row::new("Import projects and their threads")
                .description(environment)
                .control(
                    widgets::outline_button("projects-import", None, "Open", false, theme)
                        .opacity(0.64),
                )
                .render(theme),
        ],
        theme,
    )
    .into_any_element();
    let rows: Vec<AnyElement> = projects
        .into_iter()
        .map(|project| {
            let (id, title, root) = (
                project.id.clone(),
                project.title.clone(),
                project.workspace_root.clone(),
            );
            let hover = theme.accent;
            div()
                .id(SharedString::from(format!("project-row-{id}")))
                .flex()
                .items_center()
                .gap_3()
                .h(px(44.))
                .px_4()
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(crate::project_icon::project_icon(
                    Some(&project),
                    &title,
                    px(16.),
                    theme,
                ))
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
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(root),
                )
                .child(icon("chevron-right", px(16.), theme.muted_foreground))
                .into_any_element()
        })
        .collect();
    let actions = widgets::group(
        vec![
            div()
                .px_4()
                .py_2()
                .text_sm()
                .line_height(px(20.))
                .text_color(theme.muted_foreground)
                .child("No actions configured.")
                .into_any_element(),
            Row::new("Add action")
                .description(
                    "Runs in each project's checkout or worktree, with an optional shortcut.",
                )
                .control(
                    widgets::outline_button(
                        "projects-add-action",
                        Some("plus"),
                        "Add",
                        false,
                        theme,
                    )
                    .opacity(0.64),
                )
                .render(theme),
        ],
        theme,
    );
    vec![
        choose,
        import,
        page_section("projects-list", "Your projects", rows, theme),
        widgets::section(
            "project-actions",
            "Default actions",
            None,
            Some("Inherited by every project on this environment unless overridden.".into()),
            actions,
            theme,
        )
        .into_any_element(),
    ]
}

pub fn scheduled_tasks(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let environment = view
        .session
        .read(cx)
        .environment_label
        .clone()
        .unwrap_or_default();
    let body = match view.loaded("scheduled-tasks") {
        Some(Load::Failed(_)) => Row::new("Could not load scheduled tasks")
            .description(REQUEST_FAILED)
            .render(theme),
        Some(Load::Ready(_)) => Row::new(format!("No tasks on {environment}")).render(theme),
        _ => Row::new(format!("Loading scheduled tasks on {environment}")).render(theme),
    };
    let new_task = widgets::ghost_button(
        "scheduled-new",
        Some("plus"),
        Some("New task".into()),
        24.,
        theme,
    )
    .text_color(theme.muted_foreground)
    .opacity(0.64)
    .into_any_element();
    let _ = cx;
    vec![
        widgets::section(
            "scheduled-tasks",
            "Scheduled tasks",
            Some(new_task),
            None,
            widgets::group(vec![body], theme),
            theme,
        )
        .into_any_element(),
    ]
}

pub fn tools(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let gateway = match view.loaded("mcp-gateway") {
        Some(Load::Failed(_)) => Row::new("Couldn't check your MCP servers")
            .description(REQUEST_FAILED)
            .control(
                widgets::outline_button("mcp-retry", None, "Try again", false, theme).on_click(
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
        _ => div().h(px(66.)).into_any_element(),
    };
    let add = widgets::outline_button("mcp-add-server", Some("plus"), "Add server", false, theme)
        .opacity(0.64)
        .into_any_element();
    let found: Vec<AnyElement> = match view.loaded("agent-mcp") {
        Some(Load::Ready(value)) => {
            let servers = value["servers"].as_array().cloned().unwrap_or_default();
            let mut rows = vec![
                div()
                    .flex()
                    .items_center()
                    .h(px(33.))
                    .px_4()
                    .text_xs()
                    .text_color(widgets::fade(theme.muted_foreground, 0.75))
                    .child(div().w(px(200.)).child("Server"))
                    .child(div().w(px(352.)).child("Address or command"))
                    .child(div().child("From"))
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
                    .h(px(43.))
                    .px_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .w(px(200.))
                            .child(icon(
                                if http { "globe" } else { "terminal" },
                                px(16.),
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
                            .w(px(336.))
                            .mr_4()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_xs()
                            .font_family(crate::assets::MONO_FONT)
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
                            "Add",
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
            Row::new("Found in your agents")
                .description(error.clone())
                .render(theme),
        ],
        _ => vec![div().h(px(66.)).into_any_element()],
    };
    let source = view.select(
        "agent-mcp-source",
        &Value::from("all"),
        super::choices(&[("all", "All agents")]),
        160.,
        theme,
        cx,
        |_, _, _| {},
    );
    vec![
        widgets::section(
            "mcp-servers",
            "MCP servers",
            Some(add),
            None,
            widgets::group(vec![gateway], theme),
            theme,
        )
        .into_any_element(),
        widgets::section(
            "agent-mcp-servers",
            "Found in your agents",
            Some(source),
            Some("Servers from your agents' own configs. Adding one copies it to T3 Code without changing their files.".into()),
            widgets::group(found, theme),
            theme,
        )
        .into_any_element(),
    ]
}
