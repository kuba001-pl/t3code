//! The project's scripts (`ProjectScriptsControl.tsx` in the card, `projectScripts.ts`): the row
//! that runs one, its menu, and the rules that save them.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, div,
};
use serde_json::{Value, json};

use super::{Menu, Request, ThreadDetails, rows};
use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::session::{Session, request};
use crate::settings::store;
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

/// `MAX_SCRIPT_ID_LENGTH`.
const MAX_ID: usize = 24;
/// `LAST_INVOKED_SCRIPT_BY_PROJECT_KEY`: the script each project ran last.
const LAST_KEY: &str = "lastInvokedScriptByProjectId";

/// `SCRIPT_ICONS`.
pub const ICONS: [(&str, &str); 6] = [
    ("play", "Play"),
    ("test", "Test"),
    ("lint", "Lint"),
    ("configure", "Configure"),
    ("build", "Build"),
    ("debug", "Debug"),
];

/// `ScriptIcon`.
pub fn glyph(kind: Option<&str>) -> &'static str {
    match kind {
        Some("test") => "flask-conical",
        Some("lint") => "list-checks",
        Some("configure") => "wrench",
        Some("build") => "hammer",
        Some("debug") => "bug",
        _ => "play",
    }
}

/// The keybinding command that runs a script.
pub fn command_of(id: &str) -> String {
    format!("script.{id}.run")
}

fn flag(script: &Value, key: &str) -> bool {
    script[key].as_bool() == Some(true)
}

fn name(script: &Value) -> &str {
    script["name"].as_str().unwrap_or_default()
}

/// `projectScriptMenuLabel`.
fn menu_label(script: &Value) -> String {
    let name = name(script);
    match (
        flag(script, "runOnWorktreeCreate"),
        flag(script, "runOnSettle"),
    ) {
        (true, true) => tr!("{name} (setup, on settle)", name),
        (true, false) => tr!("{name} (setup)", name),
        (false, true) => tr!("{name} (on settle)", name),
        (false, false) => name.to_owned(),
    }
}

/// In place of a project: the actions every project of the environment starts with.
pub const DEFAULTS: &str = "";

/// `resolveProjectScripts`: the project's own list, else the environment's defaults.
pub fn resolve(settings: &Value, project: &str, project_scripts: Option<&Value>) -> Vec<Value> {
    let defaults = &settings["defaultProjectScripts"];
    let own = &settings["projectSettingsOverrides"][project]["defaultProjectScripts"];
    let list = if own.is_array() {
        own
    } else if flag(settings, "projectSettingsFolded") {
        defaults
    } else {
        match settings["projectScriptOverrides"].get(project) {
            Some(Value::Null) => defaults,
            Some(legacy) => legacy,
            None => project_scripts
                .filter(|scripts| scripts.as_array().is_some_and(|list| !list.is_empty()))
                .unwrap_or(defaults),
        }
    };
    list.as_array().cloned().unwrap_or_default()
}

/// `nextProjectScriptId`: the name as a slug no other script in the environment has.
pub fn next_id(name: &str, taken: &[String]) -> String {
    let slug: String = name
        .trim()
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let cut = |text: &str, max: usize| {
        text.chars()
            .take(max)
            .collect::<String>()
            .trim_end_matches('-')
            .to_owned()
    };
    let base = match cut(&slug, MAX_ID) {
        slug if slug.is_empty() => "script".to_owned(),
        slug => slug,
    };
    let free = |id: &String| !taken.contains(id);
    std::iter::once(base.clone())
        .chain((2..).map(|n: u32| {
            let suffix = format!("-{n}");
            format!("{}{suffix}", cut(&base, MAX_ID - suffix.len()))
        }))
        .find(free)
        .unwrap_or(base)
}

/// `releaseClaimedRoles`: only one script sets worktrees up, and one runs on settle.
pub fn release_roles(script: &mut Value, saved: &Value) {
    for role in ["runOnWorktreeCreate", "runOnSettle"] {
        if flag(saved, role) && flag(script, role) {
            script[role] = json!(false);
        }
    }
}

impl Session {
    /// The shown project's scripts.
    pub fn project_scripts(&self, project: &str) -> Vec<Value> {
        let own = self
            .shell
            .projects
            .iter()
            .find(|candidate| candidate.id == project)
            .and_then(|project| project.extra.get("scripts"));
        resolve(&self.server_settings, project, own)
    }

    /// `projectScriptIdsInEnvironment`: shortcuts are shared, so ids are unique across projects.
    pub fn script_ids(&self) -> Vec<String> {
        let settings = &self.server_settings;
        let defaults = settings["defaultProjectScripts"].as_array().cloned();
        self.shell
            .projects
            .iter()
            .flat_map(|project| self.project_scripts(&project.id))
            .chain(defaults.unwrap_or_default())
            .filter_map(|script| script["id"].as_str().map(str::to_owned))
            .collect()
    }
}

impl ThreadDetails {
    fn project(&self, cx: &Context<Self>) -> Option<String> {
        self.session.read(cx).current_project(cx)
    }

    /// `t3.json`'s scripts the project doesn't have yet.
    fn importable(&self, scripts: &[Value], cx: &Context<Self>) -> Vec<Value> {
        let folder = self.session.read(cx).workspace_folder();
        let listed = folder.and_then(|folder| self.file_scripts.get(&folder));
        listed
            .into_iter()
            .flatten()
            .filter(|file| {
                !scripts.iter().any(|script| {
                    script["command"] == file["command"] || script["name"] == file["name"]
                })
            })
            .cloned()
            .collect()
    }

    /// Reads `t3.json` in the thread's folder.
    pub(super) fn load_file_scripts(&mut self, cx: &mut Context<Self>) {
        let Some(folder) = self.session.read(cx).workspace_folder() else {
            return;
        };
        let input = json!({"cwd": folder, "relativePath": "t3.json"});
        let method = "projects.readFile";
        request(
            &self.session,
            method,
            input,
            cx,
            move |this: &mut Self, result, cx| {
                let scripts = result
                    .ok()
                    .filter(|file| !flag(file, "truncated"))
                    .and_then(|file| serde_json::from_str::<Value>(file["contents"].as_str()?).ok())
                    .and_then(|file| file["scripts"].as_array().cloned())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|script| script["name"].is_string() && script["command"].is_string())
                    .collect();
                if this.file_scripts.get(&folder) != Some(&scripts) {
                    this.file_scripts.insert(folder, scripts);
                    cx.notify();
                }
            },
        );
    }

    /// Runs a script in the drawer and remembers it as the project's last.
    pub fn run_script(&mut self, script: Value, cx: &mut Context<Self>) {
        if self.session.read(cx).grants.deny("terminal:operate") {
            return;
        }
        self.close_menu(cx);
        if let Some(project) = self.project(cx) {
            let mut last = store::client_value(LAST_KEY, cx);
            if !last.is_object() {
                last = json!({});
            }
            last[project] = script["id"].clone();
            store::set_client(vec![(LAST_KEY.into(), last)], cx);
        }
        cx.emit(Request::RunScript(script));
        cx.notify();
    }

    /// A script's own shortcut.
    pub fn run_script_id(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(project) = self.project(cx) else {
            return;
        };
        let scripts = self.session.read(cx).project_scripts(&project);
        if let Some(script) = scripts.into_iter().find(|script| script["id"] == id) {
            self.run_script(script, cx);
        }
    }

    fn edit_script(&mut self, script: Option<Value>, cx: &mut Context<Self>) {
        self.close_menu(cx);
        cx.emit(Request::Script(script));
    }

    pub(super) fn scripts(&mut self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let project = self.project(cx)?;
        let folder = self.session.read(cx).workspace_folder()?;
        if let std::collections::hash_map::Entry::Vacant(e) = self.file_scripts.entry(folder) {
            // Marked read, so a render before the answer asks once.
            e.insert(Vec::new());
            self.load_file_scripts(cx);
        }
        let scripts = self.session.read(cx).project_scripts(&project);
        let imports = self.importable(&scripts, cx);
        let last = store::client_value(LAST_KEY, cx);
        let primary = scripts
            .iter()
            .find(|script| script["id"].is_string() && script["id"] == last[&project])
            .or_else(|| {
                scripts
                    .iter()
                    .find(|s| !flag(s, "runOnWorktreeCreate") && !flag(s, "runOnSettle"))
            })
            .or_else(|| scripts.iter().find(|s| !flag(s, "runOnSettle")))
            .cloned();
        if scripts.is_empty() && imports.is_empty() {
            return Some(
                rows::row("details-add-script", theme)
                    .child(icon("plus", dp(14.), theme.foreground.opacity(0.64)))
                    .child(rows::label(t("Add project script")).ml(dp(2.)))
                    .tip(t("Add project script"))
                    .on_click(cx.listener(|this, _, _, cx| this.edit_script(None, cx)))
                    .into_any_element(),
            );
        }
        let open = self.menu == Some(Menu::Scripts);
        let ink = theme.muted_foreground;
        let watches = self.session.read(cx).grants.deny("terminal:operate");
        let (half, hint) = match primary {
            Some(script) => (
                rows::primary("details-run-script", theme)
                    .child(icon(glyph(script["icon"].as_str()), dp(16.), ink))
                    .child(rows::label(name(&script).to_owned()))
                    .tip(tr!("Run {name}", name = name(&script)))
                    .when_else(
                        watches,
                        |half| half.opacity(0.64).cursor_not_allowed(),
                        |half| {
                            half.on_click(cx.listener(move |this, _, _, cx| {
                                this.run_script(script.clone(), cx);
                            }))
                        },
                    ),
                t("Script actions"),
            ),
            None => (
                rows::primary("details-run-script", theme)
                    .child(icon("wrench", dp(16.), ink))
                    .child(rows::label(crate::i18n::meaning(
                        0xb611_78c8_78fa_19de,
                        "Actions",
                    )))
                    .on_hover(
                        cx.listener(|this, hovered: &bool, _, _| this.over_trigger = *hovered),
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_menu(Menu::Scripts, window, cx);
                    })),
                t("Choose project action"),
            ),
        };
        let row = self.split(half, Menu::Scripts, hint, true, theme, cx);
        Some(
            row.when(open, |anchor| {
                let body = self.script_rows(&scripts, &imports, theme, cx);
                anchor.child(self.row_menu(body, theme, cx))
            })
            .into_any_element(),
        )
    }

    fn script_rows(
        &self,
        scripts: &[Value],
        imports: &[Value],
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let ink = theme.muted_foreground.opacity(0.8);
        let lead = |kind: &'static str| {
            div()
                .mx(dp(-2.))
                .child(icon(kind, dp(16.), ink))
                .into_any_element()
        };
        let label = |text: String| div().flex_1().min_w_0().child(menu::Name(text.into()));
        let mut body = div();
        for (index, script) in scripts.iter().enumerate() {
            let id = script["id"].as_str().unwrap_or_default();
            let chord = crate::keybindings::shortcut_of(&command_of(id), cx);
            let (run, edit) = (script.clone(), script.clone());
            let hover = theme.accent;
            let group = format!("script-row-{index}");
            body = body.child(
                menu::row(("details-script", index), theme)
                    .group(group.clone())
                    .child(lead(glyph(script["icon"].as_str())))
                    .child(label(menu_label(script)))
                    .child(
                        div()
                            .relative()
                            .flex()
                            .flex_none()
                            .items_center()
                            .justify_end()
                            .h(dp(24.))
                            .min_w(dp(24.))
                            .my(dp(-2.))
                            .children(chord.map(|spec| {
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .group_hover(group.clone(), |style| style.opacity(0.))
                                    .child(crate::keybindings::label(&spec))
                            }))
                            .child(
                                div()
                                    .id("edit")
                                    .absolute()
                                    .right_0()
                                    .top_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .size(dp(24.))
                                    .rounded(dp(6.))
                                    .opacity(0.)
                                    .group_hover(group, |style| style.opacity(1.))
                                    .hover(move |style| style.bg(hover))
                                    .child(icon("settings", dp(14.), theme.foreground))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        cx.stop_propagation();
                                        this.edit_script(Some(edit.clone()), cx);
                                    })),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| this.run_script(run.clone(), cx))),
            );
        }
        if !imports.is_empty() {
            body = body
                .when(!scripts.is_empty(), |body| {
                    body.child(menu::separator(theme))
                })
                .child(menu::group_label(t("Import from t3.json"), theme));
            for (index, script) in imports.iter().enumerate() {
                let script = script.clone();
                body = body.child(
                    menu::row(("details-import", index), theme)
                        .child(lead(glyph(script["icon"].as_str())))
                        .child(label(name(&script).to_owned()))
                        .child(icon("download", dp(14.), theme.muted_foreground))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.import_script(&script, cx);
                        })),
                );
            }
        }
        body.child(
            menu::row("details-new-script", theme)
                .child(lead("plus"))
                .child(label(t("Add project script").into()))
                .on_click(cx.listener(|this, _, _, cx| this.edit_script(None, cx))),
        )
    }

    /// Adds a `t3.json` script to the project's own list.
    fn import_script(&mut self, file: &Value, cx: &mut Context<Self>) {
        self.close_menu(cx);
        let mut script = json!({
            "name": file["name"],
            "command": file["command"],
            "icon": file["icon"].as_str().unwrap_or("play"),
            "runOnWorktreeCreate": flag(file, "runOnWorktreeCreate"),
        });
        if flag(file, "runOnWorktreeCreate") && file["async"] == false {
            script["async"] = json!(false);
        }
        for role in ["runOnSettle", "stopOnSettle"] {
            if flag(file, role) {
                script[role] = json!(true);
            }
        }
        if let Some(url) = file["previewUrl"].as_str() {
            script["previewUrl"] = json!(url);
            script["autoOpenPreview"] = json!(flag(file, "autoOpenPreview"));
        }
        let Some(project) = self.project(cx) else {
            return;
        };
        let title = tr!("Failed to import {name}.", name = name(file));
        self.session.update(cx, |session, cx| {
            session.save_script(&project, None, script, cx, move |_, result, cx| {
                if let Err(error) = result {
                    crate::toast::show(
                        crate::toast::Toast::new(crate::toast::Kind::Error, title)
                            .description(error),
                        cx,
                    );
                }
            });
        });
    }
}

impl Session {
    /// `saveProjectScript` / `updateProjectScript`: `id` is the script it replaces. `on_done`
    /// gets the saved script's id.
    pub fn save_script(
        &mut self,
        project: &str,
        id: Option<&str>,
        mut script: Value,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<String, String>, &mut Context<Self>) + 'static,
    ) {
        let mut scripts = self.project_scripts(project);
        let id = match id {
            Some(id) => id.to_owned(),
            None => next_id(name(&script), &self.script_ids()),
        };
        script["id"] = json!(id);
        for other in scripts
            .iter_mut()
            .filter(|other| other["id"] != id.as_str())
        {
            release_roles(other, &script);
        }
        match scripts.iter_mut().find(|other| other["id"] == id.as_str()) {
            Some(slot) => *slot = script,
            None => scripts.push(script),
        }
        self.save_scripts(project, scripts, cx, move |session, result, cx| {
            on_done(session, result.map(|()| id), cx);
        });
    }

    /// Writes the project's own list (`persistProjectScripts`).
    pub fn save_scripts(
        &mut self,
        project: &str,
        scripts: Vec<Value>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        let server = self.machine_of_project(project).key;
        let machine = self.machine(server);
        let patch = if project == DEFAULTS {
            json!({"defaultProjectScripts": scripts})
        } else if machine.supports("projectSettingsOverrides") {
            let mut own = machine.server_settings["projectSettingsOverrides"][project].clone();
            if !own.is_object() {
                own = json!({});
            }
            own["defaultProjectScripts"] = json!(scripts);
            json!({"projectSettingsOverrides": {project: own}})
        } else {
            json!({"projectScriptOverrides": {project: scripts}})
        };
        self.rpc_on(
            server,
            "server.updateSettings",
            json!({ "patch": patch }),
            cx,
            move |session, result, cx| {
                let result = result.map(|settings| {
                    // The reply is the whole settings; the config stream repeats it.
                    if settings.is_object() {
                        session.machine_mut(server).server_settings = settings;
                    }
                });
                on_done(session, result, cx);
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_projects_own_scripts_replace_the_defaults() {
        let settings = json!({
            "defaultProjectScripts": [{"id": "shared"}],
            "projectScriptOverrides": {"legacy": [{"id": "old"}], "reset": null},
            "projectSettingsOverrides": {"own": {"defaultProjectScripts": []}},
        });
        let ids = |project: &str, scripts: Option<&Value>| -> Vec<Value> {
            resolve(&settings, project, scripts)
                .iter()
                .map(|script| script["id"].clone())
                .collect()
        };
        assert!(ids("own", None).is_empty());
        assert_eq!(ids("legacy", None), ["old"]);
        let checked_in = json!([{"id": "repo"}]);
        assert_eq!(ids("reset", Some(&checked_in)), ["shared"]);
        assert_eq!(ids("new", Some(&checked_in)), ["repo"]);
        assert_eq!(ids("new", Some(&json!([]))), ["shared"]);
    }

    #[test]
    fn script_ids_stay_unique_within_the_length_limit() {
        assert_eq!(next_id("  Dev Server! ", &[]), "dev-server");
        assert_eq!(next_id("!!", &[]), "script");
        let long = next_id("a very long script name indeed", &[]);
        assert!(long.len() <= MAX_ID);
        let second = next_id(
            "a very long script name indeed",
            std::slice::from_ref(&long),
        );
        assert!(second.len() <= MAX_ID && second.ends_with("-2") && second != long);
    }
}
