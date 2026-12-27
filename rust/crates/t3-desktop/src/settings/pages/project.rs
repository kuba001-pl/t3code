//! One project's settings (`ProjectSettingsPanel.tsx`, `ProjectDefaultsSettings.tsx`,
//! `ProjectRepositoriesSettings.tsx`, `ProjectWorktreeLayoutSettings.tsx`): its checkouts on every
//! machine in scope share the name, icon, pin and archive; the rest is each checkout's own.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Window, div, rgb,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::{ProjectId, new_id};
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey};

use super::{Choice, FIT, choices, dialogs, wizard};
use crate::add_project::{self, Entry};
use crate::i18n::{meaning, t};
use crate::prefs::{dp, mono_font};
use crate::project_groups;
use crate::project_icon;
use crate::settings::widgets::{self, Row};
use crate::settings::{Load, SettingsEvent, SettingsView, page_section};
use crate::theme::Theme;
use crate::toast::{self, Kind, Toast};
use crate::ui::icon;

pub const FOLDER_DIALOG: &str = "project-folder";
pub const ICON_DIALOG: &str = "project-icon";

/// `PROJECT_TRACKED_FOLDERS_MAX` and `BROWSE_SUGGESTION_LIMIT`.
const FOLDERS_MAX: usize = 32;
const LISTED: usize = 100;
/// `SCRATCH_PROJECT_TITLE`: stored in English.
const SCRATCH_TITLE: &str = "No project";
const SCRATCH_ICON: &str = "message-square-dashed";

/// Scratch keys of the page and its dialogs.
const SAVING: &str = "project-folders-saving";
const PATH: &str = "dialog-folder-path";
const PLACE: &str = "dialog-folder-of";

/// One checkout of the project, with the machine it is on.
#[derive(Clone)]
struct Checkout {
    server: ServerKey,
    id: ProjectId,
    machine: String,
    connected: bool,
    project: ProjectShell,
}

impl Checkout {
    fn root(&self) -> &str {
        &self.project.workspace_root
    }

    fn scratch(&self) -> bool {
        self.project.extra.get("isScratch") == Some(&Value::Bool(true))
    }

    /// `hasDefaultProjectIcon`.
    fn has_default_icon(&self) -> bool {
        let field = |key: &str| self.project.extra.get(key).filter(|value| !value.is_null());
        if field("faviconPath").is_some() {
            return false;
        }
        match field("projectIcon") {
            None => !self.scratch(),
            Some(icon) => {
                self.scratch()
                    && icon["kind"] == "lucide"
                    && icon["name"] == SCRATCH_ICON
                    && icon["color"] == "gray"
            }
        }
    }
}

struct Shown {
    name: String,
    checkouts: Vec<Checkout>,
    pinned: bool,
    archived: bool,
    can_organize: bool,
    /// The project has checkouts out of the picked machine's scope.
    others: bool,
}

fn shown(view: &SettingsView, id: &ProjectId, cx: &App) -> Option<Shown> {
    let host = view.host.read(cx);
    let group = project_groups::groups(host, cx)
        .into_iter()
        .find(|group| group.contains(id))?;
    let checkouts: Vec<Checkout> = (group.members.iter())
        .filter(|member| view.scope.is_none_or(|scope| member.server == scope))
        .filter(|member| (view.checkout.as_ref()).is_none_or(|picked| member.id == *picked))
        .map(|member| {
            let machine = host.machine(member.server);
            Checkout {
                server: member.server,
                id: member.id.clone(),
                machine: machine.environment_label().to_owned(),
                connected: machine.is_connected(),
                project: (*member).clone(),
            }
        })
        .collect();
    let others = checkouts.len() < group.members.len();
    Some(Shown {
        name: match checkouts.as_slice() {
            [one] if others => one.project.title.clone(),
            _ => group.label.clone(),
        },
        pinned: group.is_pinned(),
        archived: group.is_archived(),
        can_organize: group.can_pin(host),
        others,
        checkouts,
    })
}

fn update_all(
    view: &SettingsView,
    checkouts: &[Checkout],
    patch: Value,
    failure: &'static str,
    cx: &mut App,
) {
    let members = (checkouts.iter())
        .map(|checkout| (checkout.server, checkout.id.clone()))
        .collect();
    project_groups::update(&view.host, members, patch, failure, cx);
}

/// The icon the project is given, on all its checkouts.
fn set_icon(view: &mut SettingsView, favicon: Value, mark: Value, cx: &mut Context<SettingsView>) {
    let Some(id) = view.selected_project.clone() else {
        return;
    };
    if let Some(shown) = shown(view, &id, cx) {
        let patch = json!({ "faviconPath": favicon, "projectIcon": mark });
        let failure = t("Failed to update project icon");
        update_all(view, &shown.checkouts, patch, failure, cx);
    }
}

pub(super) fn page(
    view: &mut SettingsView,
    project: &ProjectShell,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let Some(shown) = shown(view, &project.id, cx) else {
        return vec![
            div()
                .p_8()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(t("This project is no longer available."))
                .into_any_element(),
        ];
    };
    let mut sections = vec![
        find_setting(theme),
        overview(view, project, &shown, theme, window, cx),
    ];
    sections.push(page_section(
        "project-defaults",
        t("New threads"),
        new_threads(view, theme, cx),
        theme,
    ));
    let actions = super::agents::action_rows(view, &project.id, theme, cx);
    sections.push(page_section(
        "project-actions",
        t("Actions"),
        actions,
        theme,
    ));
    let folders: Vec<&Checkout> = shown.checkouts.iter().filter(|c| !c.scratch()).collect();
    if !folders.is_empty() {
        let rows = (folders.iter())
            .flat_map(|checkout| repositories(view, checkout, theme, cx))
            .collect();
        sections.push(page_section(
            "project-repositories",
            t("Repositories"),
            rows,
            theme,
        ));
        let several = folders.len() > 1;
        for checkout in folders {
            sections.extend(worktree_layout(view, checkout, several, theme, cx));
        }
    }
    sections.push(page_section(
        "project-checkouts",
        t("Checkouts"),
        checkouts(view, &shown, theme, cx),
        theme,
    ));
    sections.push(page_section(
        "project-danger",
        t("Danger"),
        vec![danger(&shown, theme, cx)],
        theme,
    ));
    // This page's sections stand 24px apart, not 32.
    let sections = div()
        .flex()
        .flex_col()
        .gap_6()
        .mt(dp(-8.))
        .children(sections);
    vec![sections.into_any_element()]
}

/// `Alert variant="info"`: the page's settings are not all a project has.
fn find_setting(theme: &Theme) -> AnyElement {
    let ink: gpui_kit::Hsla = rgb(crate::theme::INFO).into();
    div()
        .flex()
        .items_start()
        .gap_2()
        .px(dp(14.))
        .py(dp(12.))
        .rounded(crate::theme::radius_xl())
        .border_1()
        .border_color(ink.opacity(0.32))
        .bg(ink.opacity(0.04))
        .child(div().flex().h(dp(20.)).items_center().child(icon("info", dp(16.), ink)))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(t(
                    "Can't find a setting? Keep this project picked above and hop to any other settings page.",
                )),
        )
        .into_any_element()
}

fn overview(
    view: &mut SettingsView,
    project: &ProjectShell,
    shown: &Shown,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let all = shown.checkouts.clone();
    let mut rows = vec![name_row(view, project, shown, theme, window, cx)];
    let mark = project.extra.get("projectIcon").cloned();
    let mark = mark.filter(|mark| !mark.is_null());
    let text = |key: &str| {
        let mark = mark.as_ref();
        mark.and_then(|mark| mark[key].as_str()).unwrap_or_default()
    };
    let described = match text("kind") {
        "lucide" => format!("{} · {}", text("name"), text("color")),
        "monogram" => format!("{} · {}", text("text"), text("color")),
        "emoji" => text("emoji").to_owned(),
        _ => (project.extra.get("faviconPath").and_then(Value::as_str))
            .unwrap_or_else(|| meaning(0x7649_181b_d217_3f19, "Automatic"))
            .to_owned(),
    };
    let reset = all
        .iter()
        .any(|checkout| !checkout.has_default_icon())
        .then(|| {
            let scratch = all.iter().all(Checkout::scratch);
            widgets::reset_button("project-icon-reset", theme)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let mark = if scratch {
                        json!({ "kind": "lucide", "name": SCRATCH_ICON, "color": "gray" })
                    } else {
                        Value::Null
                    };
                    set_icon(this, Value::Null, mark, cx);
                }))
                .into_any_element()
        });
    let files = (shown.checkouts.iter())
        .find(|checkout| checkout.connected)
        .map(|checkout| (checkout.server, checkout.root().to_owned()));
    let connected = files.is_some();
    let file = widgets::outline_button("project-icon-file", None, t("Choose file"), false, theme)
        .on_click(cx.listener({
            let name = shown.name.clone();
            move |_, _, _, cx| {
                if let Some((server, cwd)) = files.clone() {
                    cx.emit(SettingsEvent::PickIconFile {
                        server,
                        cwd,
                        project: name.clone(),
                    });
                }
            }
        }));
    let title = shown.name.clone();
    rows.push(
        Row::new(t("Project icon"))
            .description(described)
            .reset(reset)
            .control(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(project_icon::project_icon(
                        Some(project),
                        &project.title,
                        dp(24.),
                        theme,
                    ))
                    .child(
                        widgets::outline_button(
                            "project-icon-choose",
                            None,
                            t("Choose icon"),
                            false,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            open_icons(this, &title, mark.as_ref(), cx);
                        })),
                    )
                    .child(widgets::usable(
                        "project-icon-file-held",
                        file.into_any_element(),
                        connected,
                    )),
            )
            .render(theme),
    );
    if shown.can_organize {
        rows.extend(organize_rows(shown, theme, cx));
    }
    widgets::group(rows, theme).into_any_element()
}

/// `Pin` and `Archive`, for the project as a whole.
fn organize_rows(shown: &Shown, theme: &Theme, cx: &mut Context<SettingsView>) -> [AnyElement; 2] {
    let (pinned, archived) = (shown.pinned, shown.archived);
    let organize = |patch: Value, failure: &'static str| {
        move |this: &mut SettingsView,
              _: &gpui_kit::ClickEvent,
              _: &mut Window,
              cx: &mut Context<SettingsView>| {
            let Some(id) = this.selected_project.clone() else {
                return;
            };
            let host = this.host.read(cx);
            let members = project_groups::groups(host, cx)
                .into_iter()
                .find(|group| group.contains(&id))
                .map(|group| {
                    let members = group.members.iter();
                    members.map(|m| (m.server, m.id.clone())).collect()
                });
            if let Some(members) = members {
                project_groups::update(&this.host, members, patch.clone(), failure, cx);
            }
        }
    };
    let pin = Row::new(t("Pin"))
        .description(t("Pinned projects come first in project pickers."))
        .control(
            widgets::switch("project-pin", pinned, false, theme).on_click(cx.listener(organize(
                json!({ "pinned": !pinned }),
                if pinned {
                    t("Failed to unpin project")
                } else {
                    t("Failed to pin project")
                },
            ))),
        )
        .render(theme);
    let archive = Row::new(t("Archive"))
        .description(if archived {
            t("Hidden from project pickers. Threads and files are kept.")
        } else {
            t("Hides the project from project pickers. Threads and files are kept.")
        })
        .control(
            widgets::outline_button(
                "project-archive",
                None,
                if archived {
                    t("Unarchive")
                } else {
                    meaning(0x1e88_6889_0c66_05c5, "Archive")
                },
                false,
                theme,
            )
            .on_click(cx.listener(organize(
                json!({ "archived": !archived }),
                if archived {
                    t("Failed to unarchive project")
                } else {
                    t("Failed to archive project")
                },
            ))),
        )
        .render(theme);
    [pin, archive]
}

fn name_row(
    view: &mut SettingsView,
    project: &ProjectShell,
    shown: &Shown,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let all = shown.checkouts.clone();
    let project_id = project.id.clone();
    let field = view.text_field(
        &format!("project-name-{project_id}"),
        &shown.name,
        "",
        Some(256.),
        window,
        cx,
        move |this, text, cx| {
            let title = text.trim();
            if title.is_empty() {
                this.inputs
                    .retain(|key, _| !key.starts_with("project-name-"));
                toast::show(
                    Toast::new(Kind::Warning, t("Project title cannot be empty")),
                    cx,
                );
                cx.notify();
                return;
            }
            let renamed = |checkout: &Checkout| {
                checkout.project.title == title
                    && checkout.project.extra.get("hasCustomTitle") == Some(&Value::Bool(true))
            };
            if !all.iter().all(renamed) {
                let failure = t("Failed to rename project");
                update_all(this, &all, json!({ "title": title }), failure, cx);
            }
        },
    );
    let scratch = shown.checkouts.iter().all(Checkout::scratch)
        && (shown.checkouts.iter()).any(|checkout| checkout.project.title != SCRATCH_TITLE);
    let reset = scratch.then(|| {
        let all = shown.checkouts.clone();
        widgets::reset_button("project-name-reset", theme)
            .on_click(cx.listener(move |this, _, _, cx| {
                let patch = json!({ "title": SCRATCH_TITLE });
                update_all(this, &all, patch, t("Failed to rename project"), cx);
            }))
            .into_any_element()
    });
    Row::new(t("Name"))
        .description(t(
            "The shared name for this project group in the sidebar and thread lists.",
        ))
        .reset(reset)
        .control(field)
        .render(theme)
}

/// `ProjectDefaultsSettings category="project"`: what this project sets for itself.
fn new_threads(
    view: &SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    vec![
        Row::new(t("Model"))
            .description(t("Model for new threads in this project."))
            .status_when(view.default_model_note(&view.value("defaultModelSelection", cx), cx))
            .reset(view.reset_for("project-model", "defaultModelSelection", theme, cx))
            .control(view.model_control("project-model", "defaultModelSelection", false, theme, cx))
            .render(theme),
        Row::new(t("Workspace"))
            .description(t("Where new threads in this project start."))
            .reset(view.reset_for("project-workspace", "defaultThreadEnvMode", theme, cx))
            .control(view.select(
                "project-workspace",
                &match view.value("defaultThreadEnvMode", cx) {
                    Value::Null => Value::from("local"),
                    mode => mode,
                },
                choices(&[
                    ("local", t("Current checkout")),
                    ("worktree", t("New worktree")),
                ]),
                FIT,
                theme,
                cx,
                |this, value, cx| this.update(vec![("defaultThreadEnvMode", value)], cx),
            ))
            .render(theme),
    ]
}

fn folders_key(checkout: &Checkout) -> String {
    format!("project-folders:{}", checkout.id)
}

fn list_folders(view: &mut SettingsView, checkout: &Checkout, cx: &mut Context<SettingsView>) {
    let payload = json!({ "projectId": checkout.id });
    let key = folders_key(checkout);
    view.reload_on(checkout.server, &key, "workspace.listFolders", payload, cx);
}

/// `trackedFolderDisplayPath`.
fn display_path<'a>(path: &'a str, root: &str) -> &'a str {
    path.strip_prefix(root.trim_end_matches('/'))
        .and_then(|rest| rest.strip_prefix('/'))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(path)
}

/// `CheckoutRepositories`.
fn repositories(
    view: &mut SettingsView,
    checkout: &Checkout,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let key = folders_key(checkout);
    let scan = format!("project-scan:{}", checkout.id);
    if checkout.connected {
        if view.loaded(&key).is_none() {
            list_folders(view, checkout, cx);
        }
        if view.loaded(&scan).is_none() {
            let payload = json!({ "workspaceRoot": checkout.root() });
            view.reload_on(checkout.server, &scan, "workspace.scanFolders", payload, cx);
        }
    }
    let list = |answer: Option<&Load>| match answer {
        Some(Load::Ready(answer)) => answer["folders"].as_array().cloned(),
        _ => None,
    };
    let failed = match view.loaded(&key) {
        Some(Load::Failed(error)) => Some(error.clone()),
        _ => None,
    };
    let folders = list(view.loaded(&key))
        .or_else(|| {
            let tracked = checkout.project.extra.get("trackedFolders")?;
            tracked.as_array().cloned()
        })
        .unwrap_or_default();
    let known = |path: &Value| folders.iter().any(|folder| folder["path"] == *path);
    // Only a workspace file's folders are offered: the rest is found without asking.
    let mut suggested: Vec<Value> = Vec::new();
    for folder in list(view.loaded(&scan)).unwrap_or_default() {
        let path = &folder["path"];
        let repeated = suggested.iter().any(|other| other["path"] == *path);
        if folder["source"] == "code-workspace" && !known(path) && !repeated {
            suggested.push(folder);
        }
    }
    let loading = matches!(view.loaded(&key), None | Some(Load::Loading));
    let disabled = !checkout.connected || loading || view.scratch.contains_key(SAVING);
    let mut rows =
        vec![{
            let (server, id, root) = (
                checkout.server,
                checkout.id.clone(),
                checkout.root().to_owned(),
            );
            let full = disabled || folders.len() >= FOLDERS_MAX;
            let add = small_button("project-add-folder", Some("plus"), t("Add folder"), theme)
                .when(!full, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        let start = add_project::parent_path(&root)
                            .unwrap_or_else(|| format!("{}/", root.trim_end_matches('/')));
                        let place = json!({ "server": server, "project": id, "root": root });
                        dialogs::put(this, PLACE, place);
                        dialogs::put(this, PATH, start);
                        wizard::open(this, FOLDER_DIALOG, cx);
                    }))
                });
            Row::new(checkout.machine.clone())
                .description(checkout.root().to_owned())
                .control(widgets::usable(
                    "project-add-folder-held",
                    add.into_any_element(),
                    !full,
                ))
                .render(theme)
        }];
    if folders.is_empty() {
        rows.push(
            div()
                .px_4()
                .py_2()
                .text_sm()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(t(
                    "Repositories inside this folder are part of the project as soon as they are there. Add a folder to bring in one from somewhere else.",
                ))
                .into_any_element(),
        );
    }
    for folder in &folders {
        let state = match folder["state"].as_str() {
            Some("git") => Some((t("Git repository"), false)),
            Some("plain") => Some((meaning(0xbf32_83f0_5a78_5a2d, "Folder"), false)),
            Some("missing") => Some((t("Missing"), true)),
            _ => None,
        };
        let badge = state.map(|(label, missing)| {
            if missing {
                warning_badge(label, theme)
            } else {
                outline_badge(label, theme)
            }
        });
        // A repository inside the project folder is there for as long as it is on disk.
        let remove = (folder["discovered"] != true).then(|| {
            let patch = json!({ "untrackFolders": [folder["path"]] });
            save_button(
                checkout,
                folder,
                t("Remove"),
                patch,
                t("Failed to remove folder"),
                disabled,
                theme,
                cx,
            )
        });
        rows.push(folder_row(checkout, folder, badge, false, remove, theme));
    }
    for folder in &suggested {
        let path = folder["path"].as_str().unwrap_or_default();
        let name: String = (folder["name"].as_str().unwrap_or_default())
            .chars()
            .take(128)
            .collect();
        let name = match name.trim() {
            "" => path,
            name => name,
        };
        let patch = json!({ "trackFolders": [{ "path": path, "name": name }] });
        let add = save_button(
            checkout,
            folder,
            t("Add"),
            patch,
            t("Failed to add folder"),
            disabled,
            theme,
            cx,
        );
        let badge = outline_badge(t("In workspace file"), theme);
        rows.push(folder_row(
            checkout,
            folder,
            Some(badge),
            true,
            Some(add),
            theme,
        ));
    }
    rows.extend(failed.map(|error| warning_line(error, theme)));
    rows
}

fn warning_line(text: String, theme: &Theme) -> AnyElement {
    div()
        .px_4()
        .py_2()
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.warning_foreground)
        .child(text)
        .into_any_element()
}

fn outline_badge(label: &str, theme: &Theme) -> AnyElement {
    let clear = gpui_kit::transparent_black();
    widgets::badge(label.to_owned(), theme.foreground, clear)
        .border_1()
        .border_color(theme.input)
        .into_any_element()
}

fn warning_badge(label: &str, theme: &Theme) -> AnyElement {
    let fill = theme
        .warning
        .opacity(if theme.is_dark() { 0.16 } else { 0.08 });
    widgets::badge(label.to_owned(), theme.warning_foreground, fill).into_any_element()
}

fn success_badge(label: &str, theme: &Theme) -> AnyElement {
    let fill = crate::device_setup::success().opacity(if theme.is_dark() { 0.16 } else { 0.08 });
    widgets::badge(label.to_owned(), theme.success_foreground, fill).into_any_element()
}

/// `Button size="xs" variant="outline"`.
fn small_button(
    id: impl Into<SharedString>,
    icon_name: Option<&'static str>,
    label: &str,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let glyph =
        icon_name.map(|name| icon(name, dp(14.), theme.muted_foreground).into_any_element());
    widgets::outline_button_with(id.into(), glyph, label.to_owned(), true, theme)
        .h(dp(24.))
        .px(dp(7.))
        .text_xs()
        .rounded(dp(6.))
}

fn folder_row(
    checkout: &Checkout,
    folder: &Value,
    badge: Option<AnyElement>,
    muted: bool,
    control: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    let path = folder["path"].as_str().unwrap_or_default();
    let name = folder["name"].as_str().unwrap_or_default().to_owned();
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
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
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(if muted {
                            theme.muted_foreground
                        } else {
                            theme.foreground
                        })
                        .child(div().min_w_0().truncate().child(name))
                        .children(badge),
                )
                .child(
                    div()
                        .truncate()
                        .font_family(mono_font())
                        .text_xs()
                        .line_height(dp(18.))
                        .text_color(theme.muted_foreground)
                        .child(display_path(path, checkout.root()).to_owned()),
                ),
        )
        .children(control)
        .into_any_element()
}

/// `Button size="xs" variant="ghost"` that adds or removes one folder.
#[allow(clippy::too_many_arguments)]
fn save_button(
    checkout: &Checkout,
    folder: &Value,
    label: &'static str,
    patch: Value,
    failure: &'static str,
    disabled: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let hover = theme.accent;
    let checkout = checkout.clone();
    let path = folder["path"].as_str().unwrap_or_default();
    let button = div()
        .id(SharedString::from(format!("folder-{label}-{path}")))
        .flex()
        .flex_none()
        .items_center()
        .h(dp(24.))
        .px(dp(8.))
        .rounded(dp(6.))
        .text_xs()
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(label)
        .when(!disabled, |button| {
            button
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    save_folder(
                        this,
                        checkout.clone(),
                        patch.clone(),
                        failure,
                        cx,
                        |_, _, _| {},
                    );
                }))
        });
    if disabled {
        button.opacity(0.64).into_any_element()
    } else {
        widgets::tabbed(button, theme).into_any_element()
    }
}

/// One folder in or out: the server applies it to its own list, which another client may have
/// changed since this one was read.
fn save_folder(
    view: &mut SettingsView,
    checkout: Checkout,
    patch: Value,
    failure: &'static str,
    cx: &mut Context<SettingsView>,
    done: impl FnOnce(&mut SettingsView, bool, &mut Context<SettingsView>) + 'static,
) {
    view.scratch.insert(SAVING.into(), Value::Bool(true));
    let mut payload = json!({
        "type": "project.update", "commandId": new_id(), "projectId": checkout.id,
    });
    for (key, value) in patch.as_object().into_iter().flatten() {
        payload[key] = value.clone();
    }
    let answer = view
        .host
        .read(cx)
        .call_on(checkout.server, "projects.mutate", payload);
    cx.spawn(async move |this, cx| {
        let answer = answer.await;
        let _ = this.update(cx, |this, cx| {
            this.scratch.remove(SAVING);
            let saved = answer.is_ok();
            match answer {
                Ok(_) => list_folders(this, &checkout, cx),
                Err(error) => toast::show(
                    Toast::new(Kind::Error, failure).description(error.message),
                    cx,
                ),
            }
            done(this, saved, cx);
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

/// `CheckoutWorktreeLayout`: the commands the checkout's `t3.json` declares, and whether they may
/// run. Most projects declare none, and then there is nothing to show.
fn worktree_layout(
    view: &mut SettingsView,
    checkout: &Checkout,
    several: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let key = format!("project-layout:{}", checkout.id);
    let load = {
        let (server, key, id) = (checkout.server, key.clone(), checkout.id.clone());
        move |view: &mut SettingsView, cx: &mut Context<SettingsView>| {
            let payload = json!({ "projectId": id });
            view.reload_on(server, &key, "workspace.layoutCommands", payload, cx);
        }
    };
    if checkout.connected && view.loaded(&key).is_none() {
        load(view, cx);
    }
    let commands = match view.loaded(&key)? {
        Load::Ready(answer) => answer["commands"].as_array().cloned().unwrap_or_default(),
        Load::Failed(error) => {
            let retry = small_button("project-layout-retry", None, t("Retry"), theme)
                .on_click(cx.listener(move |this, _, _, cx| load(this, cx)));
            let row = Row::new(t("Could not load the worktree layout commands"))
                .description(error.clone())
                .control(retry)
                .render(theme);
            return Some(page_section(
                "project-worktree-layout",
                t("Worktree layout"),
                vec![row],
                theme,
            ));
        }
        Load::Loading => return None,
    };
    if commands.is_empty() {
        return None;
    }
    let can_approve = !(view.host.read(cx).machine(checkout.server))
        .grants
        .deny("terminal:operate");
    let place = several.then(|| {
        div()
            .mt_1()
            .truncate()
            .child(format!("{} · {}", checkout.machine, checkout.root()))
    });
    let [before, file, after] = crate::i18n::around(tr_pieces!(
        "This project's t3.json sets up worktree threads with its own commands. They run on this environment's machine with your permissions, and only as approved here: a command whose text changes needs approval again."
    ));
    let code = before.len()..before.len() + file.len();
    let intro = StyledText::new(format!("{before}{file}{after}"))
        .with_font_family_overrides(vec![(code, mono_font())]);
    let mut rows = vec![
        div()
            .px_4()
            .py(dp(10.))
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(intro)
            .children(place)
            .into_any_element(),
    ];
    for command in &commands {
        rows.push(layout_command(checkout, command, can_approve, theme, cx));
    }
    if !can_approve {
        rows.push(
            div()
                .px_4()
                .py_2()
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(t(
                    "This connection cannot approve commands. Use a client that can use the terminal.",
                ))
                .into_any_element(),
        );
    }
    Some(page_section(
        "project-worktree-layout",
        t("Worktree layout"),
        rows,
        theme,
    ))
}

fn layout_command(
    checkout: &Checkout,
    command: &Value,
    can_approve: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let kind = command["kind"].as_str().unwrap_or_default().to_owned();
    let approved = command["approved"] == true;
    let text = command["command"].as_str().unwrap_or_default().to_owned();
    let (title, about) = if kind == "remove" {
        (
            t("Remove command"),
            t("Runs when a thread's worktree is removed"),
        )
    } else {
        (
            t("Create command"),
            t("Runs when a worktree thread starts, and when its folder is restored"),
        )
    };
    let badge = if approved {
        success_badge(meaning(0xf6a9_1589_456c_ca50, "Approved"), theme)
    } else {
        warning_badge(t("Needs approval"), theme)
    };
    // Approving sends the text on screen, so a file that changed since is not approved unseen.
    let approvals = json!([{ "kind": kind, "command": if approved { None } else { Some(&text) } }]);
    let (server, id) = (checkout.server, checkout.id.clone());
    let label = if approved { t("Revoke") } else { t("Approve") };
    let button = small_button(format!("layout-{kind}"), None, label, theme)
        .when(!can_approve, |button| button.opacity(0.64))
        .when(can_approve, |button| {
            button.on_click(cx.listener(move |this, _, _, cx| {
                let payload = json!({ "projectId": id, "approvals": approvals });
                let answer = (this.host.read(cx)).call_on(
                    server,
                    "workspace.approveLayoutCommands",
                    payload,
                );
                let key = format!("project-layout:{id}");
                let again = json!({ "projectId": id });
                cx.spawn(async move |this, cx| {
                    let answer = answer.await;
                    let _ = this.update(cx, |this, cx| {
                        if let Err(error) = answer {
                            let title = if approved {
                                t("Could not revoke the approval")
                            } else {
                                t("Could not approve the command")
                            };
                            toast::show(
                                Toast::new(Kind::Error, title).description(error.message),
                                cx,
                            );
                        }
                        this.reload_on(server, &key, "workspace.layoutCommands", again, cx);
                    });
                })
                .detach();
            }))
        });
    Row::new(title)
        .title_element(badge)
        .description(about)
        .control(button)
        .children(
            div()
                .id(SharedString::from(format!("layout-text-{kind}")))
                .mb_2()
                .max_h(dp(192.))
                .overflow_y_scroll()
                .rounded(dp(6.))
                .border_1()
                .border_color(theme.border)
                .bg(theme.muted.opacity(0.4))
                .px_3()
                .py_2()
                .font_family(mono_font())
                .text_xs()
                .line_height(dp(16.))
                .child(text),
        )
        .render(theme)
}

/// The rule that says how a checkout joins the projects in the sidebar, and its removal.
fn checkouts(
    view: &SettingsView,
    shown: &Shown,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let note = div()
        .px_4()
        .py(dp(10.))
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(t(
            "Grouping rule decides how each checkout joins project groups in the sidebar. Changing it can move a checkout to a different project.",
        ))
        .into_any_element();
    let general = view.value("sidebarProjectGroupingMode", cx);
    let label = |mode: &str| match mode {
        "separate" => t("Keep separate"),
        "repository_path" => t("Group by repository path"),
        _ => t("Group by repository"),
    };
    let several = shown.checkouts.len() > 1;
    let mut rows = vec![note];
    for checkout in &shown.checkouts {
        let rule = project_groups::rule_key(&checkout.project, view.host.read(cx));
        let rules = crate::settings::store::client_read(project_groups::RULES, cx);
        let current = match &rules[&rule] {
            Value::Null => Value::from("inherit"),
            own => own.clone(),
        };
        let mut options = vec![Choice {
            selected_label: Some(
                tr!(
                    "Default ({mode})",
                    mode = label(general.as_str().unwrap_or_default())
                )
                .into(),
            ),
            ..Choice::new("inherit", t("Use global default"))
        }];
        for mode in ["repository", "repository_path", "separate"] {
            options.push(Choice::new(mode, label(mode)));
        }
        let select = view.select(
            &format!("project-grouping-{}", checkout.id),
            &current,
            options,
            288.,
            theme,
            cx,
            move |this, value, cx| {
                let mut rules = crate::settings::store::client_read(project_groups::RULES, cx);
                if !rules.is_object() {
                    rules = json!({});
                }
                if let Some(rules) = rules.as_object_mut() {
                    if value == "inherit" {
                        rules.remove(&rule);
                    } else {
                        rules.insert(rule.clone(), value);
                    }
                }
                this.update(vec![(project_groups::RULES, rules)], cx);
            },
        );
        let remove = several.then(|| {
            let one = checkout.clone();
            widgets::outline_button(
                SharedString::from(format!("remove-checkout-{}", checkout.id)),
                None,
                meaning(0x4e7c_dd98_c961_0cee, "Remove"),
                false,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| remove(this, vec![one.clone()], cx)))
        });
        rows.push(
            Row::new(checkout.machine.clone())
                .description(checkout.root().to_owned())
                .control(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(select)
                        .children(remove),
                )
                .render(theme),
        );
    }
    rows
}

fn danger(shown: &Shown, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let count = shown.checkouts.len();
    let (title, about, label) = if shown.others {
        (
            t("Remove checkout"),
            t("Deletes the selected machine's checkout entries and their threads. Other machines and files on disk are not touched.").to_owned(),
            t("Remove checkout"),
        )
    } else if count > 1 {
        (
            t("Remove this project everywhere"),
            tr!(
                "Deletes all {count} checkout entries and their threads on every machine. Files on disk are not touched.",
                count
            ),
            t("Remove all entries"),
        )
    } else {
        (
            t("Remove project"),
            t("Deletes the project entry and its threads. Files on disk are not touched.")
                .to_owned(),
            t("Remove project"),
        )
    };
    let all = shown.checkouts.clone();
    Row::new(title)
        .description(about)
        .control(
            widgets::outline_button("project-remove", Some("trash-2"), label, false, theme)
                .text_color(theme.error_foreground)
                .on_click(cx.listener(move |this, _, _, cx| remove(this, all.clone(), cx))),
        )
        .render(theme)
}

/// `planProjectRemoval` and what it leads to once confirmed.
fn remove(view: &mut SettingsView, leaving: Vec<Checkout>, cx: &mut Context<SettingsView>) {
    let Some(shown) = view
        .selected_project
        .clone()
        .and_then(|id| shown(view, &id, cx))
    else {
        return;
    };
    let gone = |id: &ProjectId| leaving.iter().any(|checkout| checkout.id == *id);
    let threads = (view.host.read(cx).shell.threads.values())
        .filter(|thread| gone(&thread.project_id) && thread.is_listed())
        .count();
    let whole = leaving.len() == shown.checkouts.len();
    let one = (leaving.len() == 1).then(|| &leaving[0]);
    let label = one.map_or(shown.name.clone(), |one| one.project.title.clone());
    let heading = match (shown.others || !whole, threads) {
        (true, 0) => tr!("Remove checkout \"{label}\"?", label),
        (true, count) => {
            tr!(
                "Remove checkout \"{label}\" and delete its {count} threads?",
                label,
                count
            )
        }
        (false, 0) => tr!("Remove project \"{label}\"?", label),
        (false, count) => {
            tr!(
                "Remove project \"{label}\" and delete its {count} threads?",
                label,
                count
            )
        }
    };
    let mut lines = Vec::new();
    match one {
        Some(one) => {
            lines.push(tr!("Path: {path}", path = one.root()));
            if !one.machine.is_empty() {
                lines.push(tr!("Environment: {environment}", environment = one.machine));
            }
        }
        None => lines.push(tr!(
            "This removes {count} grouped project entries.",
            count = leaving.len()
        )),
    }
    lines.push(if threads > 0 {
        t("Those threads and any archived threads are deleted from T3 Code. Provider sessions are kept.").into()
    } else {
        t("Any archived threads are deleted from T3 Code. Provider sessions are kept.").into()
    });
    lines.push(if whole && !shown.others {
        t("This removes only the project entries, not the files on disk.").into()
    } else {
        t("Other entries in this grouped project are unaffected.").into()
    });
    lines.push(t("This action cannot be undone.").into());
    let stays = (shown.checkouts.iter()).find(|checkout| !gone(&checkout.id));
    let stays = stays.map(|checkout| checkout.id.clone());
    view.confirm(
        heading,
        lines.join("\n"),
        move |this, cx| {
            let host = this.host.downgrade();
            let (leaving, stays) = (leaving.clone(), stays.clone());
            cx.spawn(async move |this, cx| {
                for checkout in leaving {
                    let payload = json!({
                        "type": "project.delete", "commandId": new_id(),
                        "projectId": checkout.id, "force": true,
                    });
                    let Ok(answer) = host.read_with(cx, |host, _| {
                        host.call_on(checkout.server, "projects.mutate", payload)
                    }) else {
                        return;
                    };
                    if let Err(error) = answer.await {
                        let title = tr!(
                            "Failed to remove \"{title}\"",
                            title = checkout.project.title
                        );
                        cx.update(|cx| {
                            toast::show(
                                Toast::new(Kind::Error, title).description(error.message),
                                cx,
                            );
                        });
                        return;
                    }
                }
                let _ = this.update(cx, |this, cx| {
                    this.selected_project = stays;
                    this.checkout = None;
                    this.inputs.clear();
                    cx.notify();
                });
            })
            .detach();
        },
        cx,
    );
}

/// `resolveTrackedFolderInput`: the folder a typed path adds, with its name.
fn typed_folder(
    query: &str,
    listed: Option<&str>,
    exact: Option<&Entry>,
) -> Option<(String, String)> {
    let query = query.trim();
    let path = match (exact, listed) {
        (Some(entry), _) => entry.full_path.as_str(),
        (None, Some(listed)) if query.ends_with('/') => listed,
        _ if query.starts_with('/') => query,
        _ => return None,
    };
    let path = match path.trim_end_matches('/') {
        "" => return None,
        path => path.to_owned(),
    };
    let name: String = (path.rsplit('/').next()?.trim_start())
        .chars()
        .take(128)
        .collect();
    let name = name.trim_end().to_owned();
    (!name.is_empty()).then_some((path, name))
}

/// `AddTrackedFolderDialog`.
pub(super) fn folder_dialog(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let place = view.scratch.get(PLACE)?.clone();
    let id = ProjectId::from(place["project"].as_str()?);
    let root = place["root"].as_str()?.to_owned();
    let checkout = (view.selected_project.clone())
        .and_then(|selected| shown(view, &selected, cx))
        .and_then(|shown| shown.checkouts.into_iter().find(|one| one.id == id))?;
    let fresh = !view.inputs.contains_key(PATH);
    let hint = "/path/to/repository";
    let field = dialogs::input(view, PATH, hint, false, false, theme, window, cx);
    if fresh && let Some(state) = view.inputs.get(PATH).cloned() {
        state.update(cx, |state, cx| state.focus(window, cx));
        view.field_subscriptions.push(cx.subscribe_in(
            &state,
            window,
            |this, _, event: &gpui_kit::component::input::InputEvent, _, cx| {
                use gpui_kit::component::input::InputEvent;
                if matches!(event, InputEvent::PressEnter { .. }) {
                    add_folder(this, cx);
                }
            },
        ));
    }
    let query = dialogs::text(view, PATH);
    let browsing = add_project::is_browse_query(&query);
    let directory = add_project::directory_path(&query).to_owned();
    let key = browse_key(&checkout, &directory);
    if browsing && !directory.is_empty() && view.loaded(&key).is_none() {
        let payload = json!({ "partialPath": directory, "cwd": root });
        view.reload_on(checkout.server, &key, "filesystem.browse", payload, cx);
    }
    let (entries, note) = match view.loaded(&key).filter(|_| browsing) {
        Some(Load::Ready(answer)) => (listed(answer), None),
        Some(Load::Failed(error)) => (Vec::new(), Some(error.clone())),
        Some(Load::Loading) => (Vec::new(), Some(t("Loading folders…").to_owned())),
        None => (Vec::new(), None),
    };
    let (visible, _) = add_project::filter(&entries, add_project::leaf(&query));
    let more = visible.len().saturating_sub(LISTED);
    let hover = theme.muted.opacity(0.5);
    let row = |id: String, label: String, next: String, cx: &mut Context<SettingsView>| {
        let row = div()
            .id(SharedString::from(id))
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px_2()
            .py(dp(6.))
            .rounded(dp(6.))
            .text_sm()
            .line_height(dp(20.))
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(icon("folder", dp(16.), theme.muted_foreground))
            .child(div().min_w_0().truncate().child(label))
            .on_click(cx.listener(move |this, _, window, cx| {
                dialogs::put(this, PATH, next.clone());
                if let Some(state) = this.inputs.get(PATH).cloned() {
                    let next = next.clone();
                    state.update(cx, |state, cx| state.set_value(next, window, cx));
                }
                cx.notify();
            }));
        widgets::tabbed(row, theme).into_any_element()
    };
    let up = add_project::parent_path(&directory)
        .filter(|_| browsing && add_project::leaf(&query).is_empty());
    let mut rows: Vec<AnyElement> = Vec::new();
    rows.extend(up.map(|up| row("folder-up".into(), "..".into(), up, cx)));
    for entry in visible.iter().take(LISTED) {
        let next = format!("{directory}{}/", entry.name);
        let id = format!("folder-{}", entry.full_path);
        rows.push(row(id, entry.name.clone(), next, cx));
    }
    let note = note
        .or_else(|| (more > 0).then(|| tr!("{} more. Keep typing to narrow the list.", _ = more)));
    rows.extend(note.map(|note| {
        div()
            .px_2()
            .py(dp(6.))
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.muted_foreground)
            .child(note)
            .into_any_element()
    }));
    let busy = view.scratch.contains_key(SAVING);
    let ready = !busy && chosen_folder(view).is_some();
    let head = div()
        .flex()
        .flex_col()
        .child(wizard::header(
            t("Add folder"),
            Some(
                div()
                    .child(t(
                        "Track a repository or folder anywhere on this project's machine.",
                    ))
                    .into_any_element(),
            ),
            None,
            theme,
        ))
        .child(
            div()
                .px_6()
                .pb_3()
                .font_family(mono_font())
                .child(dialogs::labeled(t("Folder path"), field, theme)),
        )
        .into_any_element();
    let body = div()
        .id("project-folder-list")
        .flex()
        .flex_col()
        .min_h(dp(160.))
        .max_h(dp(360.))
        .overflow_y_scroll()
        .px_4()
        .pt_1()
        .pb_6()
        .children(rows)
        .into_any_element();
    let buttons = vec![
        dialogs::button("folder-cancel", t("Cancel"), false, false, theme)
            .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            .into_any_element(),
        dialogs::button("folder-add", t("Add folder"), true, !ready, theme)
            .on_click(cx.listener(|this, _, _, cx| add_folder(this, cx)))
            .into_any_element(),
    ];
    let children = vec![head, body, wizard::bordered_footer(buttons, theme)];
    Some(wizard::card("project-folder", 512., children, theme, cx))
}

fn browse_key(checkout: &Checkout, directory: &str) -> String {
    format!("browse:{}:{directory}", checkout.server)
}

fn listed(answer: &Value) -> Vec<Entry> {
    let entries = answer["entries"].as_array().into_iter().flatten();
    entries
        .filter_map(|entry| {
            Some(Entry {
                name: entry["name"].as_str()?.to_owned(),
                full_path: entry["fullPath"].as_str()?.to_owned(),
            })
        })
        .collect()
}

/// What the typed path stands for now, as `trackFolders` takes it.
fn chosen_folder(view: &SettingsView) -> Option<Value> {
    let query = dialogs::text(view, PATH);
    let place = view.scratch.get(PLACE)?;
    let directory = add_project::directory_path(&query);
    let key = format!("browse:{}:{directory}", place["server"]);
    let answer = match view.loaded(&key) {
        Some(Load::Ready(answer)) => Some(answer),
        _ => None,
    };
    let entries = answer.map(listed).unwrap_or_default();
    let (_, exact) = add_project::filter(&entries, add_project::leaf(&query));
    let parent = answer.and_then(|answer| answer["parentPath"].as_str());
    let (path, name) = typed_folder(&query, parent, exact)?;
    Some(json!({ "path": path, "name": name }))
}

fn add_folder(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    if view.scratch.contains_key(SAVING) {
        return;
    }
    let checkout = (view.scratch.get(PLACE))
        .and_then(|place| place["project"].as_str().map(ProjectId::from))
        .zip(view.selected_project.clone())
        .and_then(|(id, selected)| {
            let shown = shown(view, &selected, cx)?;
            shown.checkouts.into_iter().find(|one| one.id == id)
        });
    let (Some(folder), Some(checkout)) = (chosen_folder(view), checkout) else {
        return;
    };
    let patch = json!({ "trackFolders": [folder] });
    let failure = t("Failed to add folder");
    save_folder(view, checkout, patch, failure, cx, |this, saved, cx| {
        if saved {
            wizard::close(this, cx);
        }
    });
}

/// `POPULAR_PROJECT_ICONS`.
const POPULAR: [&str; 24] = [
    "folder-code",
    "code-2",
    "terminal",
    "globe-2",
    "server",
    "database",
    "bot",
    "sparkles",
    "smartphone",
    "monitor",
    "cloud-cog",
    "package",
    "book-open",
    "flask-conical",
    "shield-check",
    "rocket",
    "gamepad-2",
    "music",
    "image",
    "shopping-bag",
    "git-branch",
    "workflow",
    "wrench",
    "layers-3",
];

/// `PROJECT_EMOJIS`.
const EMOJIS: [&str; 30] = [
    "\u{1f4bb}",
    "\u{1f6e0}\u{fe0f}",
    "\u{1f680}",
    "\u{1f916}",
    "\u{2728}",
    "\u{26a1}",
    "\u{1f310}",
    "\u{1f4f1}",
    "\u{1f5a5}\u{fe0f}",
    "\u{2328}\u{fe0f}",
    "\u{2699}\u{fe0f}",
    "\u{1f5c4}\u{fe0f}",
    "\u{2601}\u{fe0f}",
    "\u{1f4e6}",
    "\u{1f4da}",
    "\u{1f9ea}",
    "\u{1f512}",
    "\u{1f3ae}",
    "\u{1f3b5}",
    "\u{1f3ac}",
    "\u{1f5bc}\u{fe0f}",
    "\u{1f6cd}\u{fe0f}",
    "\u{1f525}",
    "\u{1f4a1}",
    "\u{1f9e9}",
    "\u{1f4ca}",
    "\u{1f9e0}",
    "\u{1f984}",
    "\u{1f419}",
    "\u{1f331}",
];

const MODE: &str = "dialog-icon-kind";
const NAME: &str = "dialog-icon-name";
const COLOR: &str = "dialog-icon-color";
const LETTERS: &str = "dialog-icon-letters";
const EMOJI: &str = "dialog-icon-emoji";
const CUSTOM: &str = "dialog-icon-custom";
const SEARCH: &str = "dialog-icon-search";
const SAVED: &str = "dialog-icon-saved";

fn open_icons(
    view: &mut SettingsView,
    title: &str,
    current: Option<&Value>,
    cx: &mut Context<SettingsView>,
) {
    let field = |key: &str| current.and_then(|current| current[key].as_str());
    let kind = field("kind").unwrap_or("lucide");
    let emoji = field("emoji");
    let custom = emoji.filter(|emoji| !EMOJIS.contains(emoji));
    for (key, value) in [
        (MODE, kind),
        (NAME, field("name").unwrap_or("folder-code")),
        (SAVED, field("name").unwrap_or_default()),
        (
            COLOR,
            field("color").unwrap_or_else(|| project_icon::color_name(title)),
        ),
        (EMOJI, emoji.unwrap_or(EMOJIS[0])),
        (CUSTOM, custom.unwrap_or_default()),
        (SEARCH, ""),
    ] {
        dialogs::put(view, key, value);
    }
    let letters = field("text").map_or_else(|| project_icon::monogram(title), str::to_owned);
    dialogs::put(view, LETTERS, letters);
    wizard::open(view, ICON_DIALOG, cx);
}

/// `isValidProjectMonogram`: one or two letters or digits.
fn valid_letters(text: &str) -> bool {
    let count = text.chars().count();
    (1..=2).contains(&count) && text.chars().all(char::is_alphanumeric)
}

/// `firstEmoji`: the first emoji typed, as one grapheme.
fn first_emoji(text: &str) -> Option<String> {
    use unicode_segmentation::UnicodeSegmentation as _;
    let first = text.trim().graphemes(true).next()?;
    let keycap = first.ends_with('\u{20e3}');
    let pictures = |c: char| {
        matches!(
            u32::from(c),
            0xa9 | 0xae | 0x203c..=0x3299 | 0x1f000..=0x1faff
        )
    };
    let flag = first
        .chars()
        .all(|c| ('\u{1f1e6}'..='\u{1f1ff}').contains(&c));
    ((flag && first.chars().count() == 2) || keycap || first.chars().any(pictures))
        .then(|| first.to_owned())
}

/// What "Save icon" would save, if it can.
fn drafted_icon(view: &SettingsView) -> Option<Value> {
    let text = |key: &str| dialogs::text(view, key);
    match text(MODE).as_str() {
        "monogram" => {
            let letters = text(LETTERS).trim().to_uppercase();
            valid_letters(&letters)
                .then(|| json!({ "kind": "monogram", "text": letters, "color": text(COLOR) }))
        }
        "emoji" => {
            let custom = text(CUSTOM);
            let emoji = text(EMOJI);
            let chosen = if custom.trim().is_empty() {
                EMOJIS.contains(&emoji.as_str())
            } else {
                first_emoji(&custom).is_some()
            };
            chosen.then(|| json!({ "kind": "emoji", "emoji": emoji }))
        }
        _ => Some(json!({ "kind": "lucide", "name": text(NAME), "color": text(COLOR) })),
    }
}

fn save_icon(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    if let Some(icon) = drafted_icon(view) {
        set_icon(view, Value::Null, icon, cx);
        wizard::close(view, cx);
    }
}

/// A square of the picker's grid (`grid-cols-10 gap-1`).
fn cell(id: String, picked: bool, theme: &Theme) -> gpui_kit::Stateful<gpui_kit::Div> {
    let hover = theme.accent;
    div()
        .id(SharedString::from(id))
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(42.19))
        .rounded(dp(6.))
        .border_1()
        .border_color(if picked {
            theme.border
        } else {
            gpui_kit::transparent_black()
        })
        .when(picked, |cell| cell.bg(hover))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
}

/// `ProjectIconPickerDialog`.
pub(super) fn icon_dialog(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let mode = dialogs::text(view, MODE);
    let color_name = dialogs::text(view, COLOR);
    let color = project_icon::palette(&color_name, theme);
    let kinds = div().flex().child(
        div()
            .flex()
            .gap(dp(2.))
            .p(dp(2.))
            .rounded(dp(8.))
            .bg(crate::diff::header::segmented_track(theme))
            .children(
                [
                    ("lucide", t("Icons")),
                    ("emoji", t("Emoji")),
                    ("monogram", t("Monogram")),
                ]
                .map(|(kind, label)| {
                    let on = mode == kind;
                    let foreground = theme.foreground;
                    let toggle = div()
                        .id(kind)
                        .flex()
                        .items_center()
                        .h(dp(24.))
                        .px(dp(11.))
                        .rounded(dp(6.))
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .text_color(if on {
                            theme.foreground
                        } else {
                            theme.muted_foreground
                        })
                        .when(on, |toggle| {
                            toggle
                                .bg(crate::diff::header::segmented_active(theme))
                                .shadow(widgets::shadow_xs(theme))
                        })
                        .cursor_pointer()
                        .hover(move |style| style.text_color(foreground))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            dialogs::put(this, MODE, kind);
                            cx.notify();
                        }))
                        .child(label);
                    widgets::tabbed(toggle, theme)
                }),
            ),
    );
    let caption = |text: &'static str| {
        div()
            .mb_2()
            .text_xs()
            .line_height(dp(16.))
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(text)
    };
    let colors = (mode != "emoji").then(|| {
        let swatches = project_icon::SWATCHES.map(|(name, swatch)| {
            let picked = color_name == name;
            let swatch = div()
                .id(name)
                .flex()
                .items_center()
                .justify_center()
                .size(dp(24.))
                .rounded_full()
                .border_1()
                .border_color(if picked {
                    theme.foreground.opacity(0.64)
                } else {
                    gpui_kit::transparent_black()
                })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    dialogs::put(this, COLOR, name);
                    cx.notify();
                }))
                .child(div().size(dp(16.)).rounded_full().bg(rgb(swatch)));
            widgets::tabbed(swatch, theme)
        });
        div()
            .child(caption(t("Color")))
            .child(div().flex().flex_wrap().gap(dp(6.)).children(swatches))
    });
    let body: Vec<AnyElement> = match mode.as_str() {
        "monogram" => vec![letters(view, color, theme, window, cx)],
        "emoji" => emojis(view, caption(t("Or paste any emoji")), theme, window, cx),
        _ => icons(view, color, theme, window, cx),
    };
    let panel = div()
        .flex()
        .flex_col()
        .gap_4()
        .px_6()
        .pt_1()
        .pb_6()
        .child(kinds)
        .children(colors)
        .children(body)
        .into_any_element();
    let ready = drafted_icon(view).is_some();
    let buttons = vec![
        dialogs::button("icon-cancel", t("Cancel"), false, false, theme)
            .on_click(cx.listener(|this, _, _, cx| wizard::close(this, cx)))
            .into_any_element(),
        dialogs::button("icon-save", t("Save icon"), true, !ready, theme)
            .on_click(cx.listener(|this, _, _, cx| save_icon(this, cx)))
            .into_any_element(),
    ];
    let about = div()
        .child(t("Choose an icon, emoji, or monogram."))
        .into_any_element();
    let children = vec![
        wizard::header(t("Choose project icon"), Some(about), None, theme),
        panel,
        wizard::bordered_footer(buttons, theme),
    ];
    wizard::card("project-icon", 512., children, theme, cx)
}

fn icons(
    view: &mut SettingsView,
    color: gpui_kit::Hsla,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let hint = t("Search all Lucide icons");
    let search = dialogs::input(view, SEARCH, hint, false, false, theme, window, cx);
    let query: String = dialogs::text(view, SEARCH).trim().to_lowercase();
    let query = query.split_whitespace().collect::<Vec<_>>().join("-");
    let picked = dialogs::text(view, NAME);
    let mut names: Vec<String> = Vec::new();
    if query.is_empty() {
        // The chosen and the saved icon come first when they are not popular ones.
        for name in [picked.clone(), dialogs::text(view, SAVED)] {
            if !name.is_empty() && !POPULAR.contains(&name.as_str()) && !names.contains(&name) {
                names.push(name);
            }
        }
        names.extend(POPULAR.map(str::to_owned));
    } else {
        let found = crate::lucide::matching(&query).take(60);
        names.extend(found.map(str::to_owned));
    }
    let list = if names.is_empty() {
        div()
            .py_8()
            .text_center()
            .text_sm()
            .text_color(theme.muted_foreground)
            .child(t("No icons found."))
    } else {
        let cells: Vec<AnyElement> = names
            .into_iter()
            .map(|name| {
                let mark = project_icon::lucide(&name, dp(20.), color);
                let button = cell(format!("icon-{name}"), picked == name, theme)
                    .child(mark)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        dialogs::put(this, NAME, name.clone());
                        cx.notify();
                    }));
                widgets::tabbed(button, theme).into_any_element()
            })
            .collect();
        div().flex().flex_wrap().gap_1().p(dp(2.)).children(cells)
    };
    let list = div()
        .id("project-icon-list")
        .h(dp(256.))
        .overflow_y_scroll()
        .child(list)
        .into_any_element();
    vec![search, list]
}

fn letters(
    view: &mut SettingsView,
    color: gpui_kit::Hsla,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let field = dialogs::input(view, LETTERS, "", false, false, theme, window, cx);
    let typed = dialogs::text(view, LETTERS).trim().to_uppercase();
    let shown = if valid_letters(&typed) {
        typed
    } else {
        "??".to_owned()
    };
    div()
        .flex()
        .items_center()
        .gap_4()
        .py_2()
        .child(project_icon::tile(shown, color, dp(48.), false))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(gpui_kit::FontWeight::MEDIUM)
                        .child(t("Letters")),
                )
                .child(field)
                .child(
                    div()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(t("One or two letters or numbers.")),
                ),
        )
        .into_any_element()
}

fn emojis(
    view: &mut SettingsView,
    caption: gpui_kit::Div,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let hint = t("Paste an emoji");
    let field = dialogs::input(view, CUSTOM, hint, false, false, theme, window, cx);
    let custom = first_emoji(&dialogs::text(view, CUSTOM));
    if let Some(custom) = custom {
        dialogs::put(view, EMOJI, custom);
    }
    let picked = dialogs::text(view, EMOJI);
    let cells: Vec<AnyElement> = EMOJIS
        .iter()
        .map(|emoji| {
            let button = cell(format!("emoji-{emoji}"), picked == *emoji, theme)
                .text_size(dp(20.))
                .child(*emoji)
                .on_click(cx.listener(move |this, _, window, cx| {
                    dialogs::put(this, EMOJI, *emoji);
                    dialogs::put(this, CUSTOM, "");
                    if let Some(state) = this.inputs.get(CUSTOM).cloned() {
                        state.update(cx, |state, cx| state.set_value("", window, cx));
                    }
                    cx.notify();
                }));
            widgets::tabbed(button, theme).into_any_element()
        })
        .collect();
    vec![
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .p(dp(2.))
            .children(cells)
            .into_any_element(),
        div().child(caption).child(field).into_any_element(),
    ]
}

impl SettingsView {
    /// What the picker of the project's images answered.
    pub fn set_project_file(&mut self, path: &str, cx: &mut Context<Self>) {
        set_icon(self, Value::from(path), Value::Null, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_folders_resolve_like_the_web() {
        let entry = Entry {
            name: "repo".into(),
            full_path: "/home/me/repo".into(),
        };
        let folder = |query: &str, listed, exact| typed_folder(query, listed, exact);
        assert_eq!(
            folder("~/repo", Some("/home/me"), Some(&entry)),
            Some(("/home/me/repo".into(), "repo".into()))
        );
        assert_eq!(
            folder("~/", Some("/home/me"), None),
            Some(("/home/me".into(), "me".into()))
        );
        assert_eq!(folder("~/other", Some("/home/me"), None), None);
        assert_eq!(folder("/", Some("/"), None), None);
        assert_eq!(display_path("/work/app/lib", "/work/app"), "lib");
        assert_eq!(display_path("/work/app2", "/work/app"), "/work/app2");
    }

    #[test]
    fn emoji_are_told_from_text() {
        for emoji in [
            "\u{1f1f5}\u{1f1f1}",
            "1\u{fe0f}\u{20e3}",
            "\u{1f469}\u{200d}\u{1f4bb} x",
        ] {
            assert!(first_emoji(emoji).is_some(), "{emoji}");
        }
        assert_eq!(first_emoji("ab"), None);
        assert_eq!(first_emoji("1"), None);
    }
}
