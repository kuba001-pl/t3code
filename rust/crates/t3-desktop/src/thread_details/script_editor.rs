//! "Add Action" / "Edit Action" (`projectScriptEditor.tsx`).

use gpui_kit::component::Sizable as _;
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, Focusable as _, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, div,
};
use serde_json::{Value, json};

use super::commit::textarea_box;
use super::scripts::{ICONS, command_of, glyph};
use crate::dialog::{self, Dismissed};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::Session;
use crate::settings::pages::keybindings::recorded_key;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::{icon, theme};

/// Asks whether to delete the script: the project, its id and its name.
pub struct DeleteScript {
    pub project: String,
    pub id: String,
    pub name: String,
}

const RUN_ON_CREATE: usize = 0;
const WAIT: usize = 1;
const RUN_ON_SETTLE: usize = 2;
const STOP_ON_SETTLE: usize = 3;
const OPEN_PREVIEW: usize = 4;

const SWITCHES: [&str; 5] = [
    "Run automatically on worktree creation",
    "Wait for it to finish before the agent starts",
    "Run in the thread's worktree when the thread settles",
    "Stop this action when the thread settles",
    "Open preview automatically when this action runs",
];

pub struct ScriptEditor {
    session: Entity<Session>,
    project: String,
    /// The script being edited, or the one a first try already saved.
    id: Option<String>,
    editing: bool,
    initial_key: Option<String>,
    name: Entity<InputState>,
    command: Entity<TextareaState>,
    preview: Entity<InputState>,
    icon: &'static str,
    key: Option<String>,
    switches: [bool; 5],
    picker_open: bool,
    over_picker: bool,
    saving: bool,
    error: Option<String>,
    key_focus: FocusHandle,
    icon_focus: FocusHandle,
    /// Delete, Cancel and Save.
    stops: [FocusHandle; 3],
    _events: Vec<Subscription>,
}

impl EventEmitter<Dismissed> for ScriptEditor {}
impl EventEmitter<DeleteScript> for ScriptEditor {}

impl ScriptEditor {
    pub fn new(
        session: Entity<Session>,
        project: String,
        script: Option<&Value>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let none = Value::Null;
        let from = script.unwrap_or(&none);
        let text = |key: &str| from[key].as_str().unwrap_or_default().to_owned();
        let flag = |key: &str| from[key].as_bool() == Some(true);
        let id = from["id"].as_str().map(str::to_owned);
        let name = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder(crate::i18n::meaning(0xbeb8_7ea1_e0d7_28a0, "Test"))
                .default_value(text("name"))
        });
        let preview = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("http://localhost:5173")
                .default_value(text("previewUrl"))
        });
        let command = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 12)
                .default_value(text("command"))
        });
        name.update(cx, |name, cx| name.focus(window, cx));
        let submits =
            |this: &mut Self, _: Entity<InputState>, event: &InputEvent, cx: &mut Context<Self>| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit(cx);
                }
                cx.notify();
            };
        let events = vec![
            cx.subscribe(&name, submits),
            cx.subscribe(&preview, submits),
            cx.subscribe(&command, |_, _, _: &InputEvent, cx| cx.notify()),
        ];
        let key = id
            .as_deref()
            .and_then(|id| crate::keybindings::shortcut_of(&command_of(id), cx));
        let icon = from["icon"].as_str();
        Self {
            session,
            project,
            editing: id.is_some(),
            id,
            initial_key: key.clone(),
            name,
            command,
            preview,
            icon: ICONS
                .iter()
                .find(|(kind, _)| Some(*kind) == icon)
                .map_or("play", |(kind, _)| kind),
            key,
            switches: [
                flag("runOnWorktreeCreate"),
                flag("runOnWorktreeCreate") && from["async"] == false,
                flag("runOnSettle"),
                flag("stopOnSettle"),
                flag("autoOpenPreview"),
            ],
            picker_open: false,
            over_picker: false,
            saving: false,
            error: None,
            key_focus: cx.focus_handle(),
            icon_focus: cx.focus_handle(),
            stops: [cx.focus_handle(), cx.focus_handle(), cx.focus_handle()],
            _events: events,
        }
    }

    fn preview_url(&self, cx: &gpui_kit::App) -> String {
        self.preview.read(cx).value().trim().to_owned()
    }

    fn record(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let keys = &event.keystroke;
        let bare = !keys.modifiers.modified() && !keys.modifiers.shift;
        // Tab moves on and a bare Escape closes the dialog.
        if keys.key == "tab" || (bare && keys.key == "escape") {
            return;
        }
        cx.stop_propagation();
        if bare && matches!(keys.key.as_str(), "backspace" | "delete") {
            self.key = None;
        } else if let Some(key) = recorded_key(event) {
            self.key = Some(key);
        }
        cx.notify();
    }

    fn locked(&self, cx: &gpui_kit::App) -> bool {
        let session = self.session.read(cx);
        session
            .grants
            .deny(if self.project == super::scripts::DEFAULTS {
                "settings:write"
            } else {
                "orchestration:operate"
            })
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.locked(cx) {
            return;
        }
        if self.saving {
            return;
        }
        let name = self.name.read(cx).value().trim().to_owned();
        let command = self.command.read(cx).value().trim().to_owned();
        let missing = if name.is_empty() {
            Some(t("Name is required."))
        } else if command.is_empty() {
            Some(t("Command is required."))
        } else if self.editing && !self.exists(cx) {
            Some(t("Script not found."))
        } else {
            None
        };
        self.error = missing.map(str::to_owned);
        cx.notify();
        if missing.is_some() {
            return;
        }
        let on = self.switches;
        let mut script = json!({
            "name": name,
            "command": command,
            "icon": self.icon,
            "runOnWorktreeCreate": on[RUN_ON_CREATE],
        });
        if on[RUN_ON_CREATE] && on[WAIT] {
            script["async"] = json!(false);
        }
        if on[RUN_ON_SETTLE] {
            script["runOnSettle"] = json!(true);
        }
        if on[STOP_ON_SETTLE] {
            script["stopOnSettle"] = json!(true);
        }
        let url = self.preview_url(cx);
        if !url.is_empty() {
            script["previewUrl"] = json!(url);
            script["autoOpenPreview"] = json!(on[OPEN_PREVIEW]);
        }
        self.saving = true;
        self.picker_open = false;
        let this = cx.weak_entity();
        let project = self.project.clone();
        let key = self.key.clone();
        let previous = self.initial_key.clone();
        let id = self.id.clone();
        self.session.update(cx, |session, cx| {
            let saved = this.clone();
            let owner = project.clone();
            session.save_script(
                &owner,
                id.as_deref(),
                script,
                cx,
                move |session, result, cx| {
                    let id = match result {
                        Ok(id) => id,
                        Err(error) => {
                            let _ = saved.update(cx, |this, cx| this.finished(Err(error), cx));
                            return;
                        }
                    };
                    // A retry after a failed shortcut write updates this script.
                    let _ = saved.update(cx, |this, _| this.id = Some(id.clone()));
                    session.save_script_key(
                        &project,
                        &id,
                        previous,
                        key,
                        cx,
                        move |_, result, cx| {
                            let _ = saved.update(cx, |this, cx| this.finished(result, cx));
                        },
                    );
                },
            );
        });
    }

    fn exists(&self, cx: &gpui_kit::App) -> bool {
        let scripts = self.session.read(cx).project_scripts(&self.project);
        scripts
            .iter()
            .any(|script| script["id"].as_str() == self.id.as_deref())
    }

    fn finished(&mut self, result: Result<(), String>, cx: &mut Context<Self>) {
        self.saving = false;
        match result {
            Ok(()) => cx.emit(Dismissed),
            Err(error) => self.error = Some(error),
        }
        cx.notify();
    }

    fn icon_picker(&self, theme: &Theme, cx: &mut Context<Self>) -> Div {
        let button = widgets::outline_button_with("script-icon", None, "", false, theme)
            .w(dp(36.))
            .h(dp(32.))
            .px_0()
            .child(icon(glyph(Some(self.icon)), dp(18.), theme.foreground))
            .on_hover(cx.listener(|this, hovered: &bool, _, _| this.over_picker = *hovered))
            .on_click(cx.listener(|this, _, _, cx| {
                this.picker_open = !this.picker_open;
                cx.notify();
            }));
        let button = dialog::focusable(button, &self.icon_focus, theme);
        let dark = theme.is_dark();
        let choice = |&(kind, label): &(&'static str, &'static str)| {
            let picked = kind == self.icon;
            let hover = theme.accent.opacity(0.6);
            let clear = gpui_kit::transparent_black();
            let (border, fill) = match (picked, dark) {
                (true, true) => (theme.primary.opacity(0.3), theme.primary.opacity(0.1)),
                (true, false) => (theme.primary.opacity(0.7), theme.primary.opacity(0.1)),
                (false, true) => (clear, gpui_kit::white().opacity(0.035)),
                (false, false) => (theme.border.opacity(0.7), clear),
            };
            let tile = div()
                .id(kind)
                .flex()
                .flex_1()
                .flex_col()
                .items_center()
                .gap_2()
                .p_2()
                .rounded(dp(6.))
                .border_1()
                .border_color(border)
                .bg(fill)
                .text_xs()
                .line_height(dp(16.))
                .cursor_pointer()
                .when(!picked, |tile| tile.hover(move |style| style.bg(hover)))
                .child(icon(glyph(Some(kind)), dp(16.), theme.foreground))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.icon = kind;
                    this.picker_open = false;
                    cx.notify();
                }));
            widgets::tabbed(tile, theme)
        };
        let tiles: Vec<Div> = ICONS
            .chunks(3)
            .map(|row| div().flex().gap_2().children(row.iter().map(&choice)))
            .collect();
        div()
            .relative()
            .flex_none()
            .child(button)
            .when(self.picker_open, |anchor| {
                anchor.child(
                    gpui_kit::deferred(
                        crate::menu::popover(theme)
                            .on_escape(cx.listener(|this, (): &(), _, cx| {
                                this.picker_open = false;
                                cx.notify();
                            }))
                            .id("script-icons")
                            .absolute()
                            .top(dp(40.))
                            .left_0()
                            .w(dp(256.))
                            .p(dp(15.))
                            .flex()
                            .flex_col()
                            .gap_2()
                            .text_color(theme.foreground)
                            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                if !this.over_picker {
                                    this.picker_open = false;
                                    cx.notify();
                                }
                            }))
                            .children(tiles),
                    )
                    .with_priority(2),
                )
            })
    }

    fn switch_row(
        &self,
        index: usize,
        enabled: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let on = self.switches[index];
        let live = enabled && !self.saving;
        div()
            .id(("script-switch-row", index))
            .flex()
            .items_center()
            .justify_between()
            .gap_3()
            .px_3()
            .py_2()
            .rounded(dp(6.))
            .border_1()
            .map(|row| {
                if theme.is_dark() {
                    row.border_color(gpui_kit::transparent_black())
                        .bg(gpui_kit::white().opacity(0.035))
                } else {
                    row.border_color(theme.border.opacity(0.7))
                }
            })
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.foreground)
            .when(!enabled, |row| row.opacity(0.6))
            .child(t(SWITCHES[index]))
            .child(widgets::switch(
                ("script-switch", index),
                on,
                !enabled,
                theme,
            ))
            .when(live, |row| {
                row.on_click(cx.listener(move |this, _, _, cx| {
                    this.switches[index] = !on;
                    cx.notify();
                }))
            })
    }
}

fn group(label: &'static str, control: impl IntoElement, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        // An inline `Label` in a 24px line, with its own 6px margin.
        .child(
            div()
                .h(dp(27.5))
                .pt(dp(5.5))
                .text_sm()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(label),
        )
        .child(control)
}

fn hint(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .mt(dp(6.))
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(text.into())
}

/// `Input` at its default size (32px).
pub fn input_box(
    state: &Entity<InputState>,
    window: &Window,
    theme: &Theme,
    cx: &gpui_kit::App,
) -> Div {
    let focused = state.read(cx).focus_handle(cx).is_focused(window);
    let field = widgets::field(theme, None)
        .h(dp(32.))
        .flex_1()
        .min_w_0()
        .px(dp(2.))
        .child(Input::new(state).appearance(false).small().text_sm());
    if focused {
        widgets::focus_ring(field, theme)
    } else {
        field
    }
}

impl Render for ScriptEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let recording = self.key_focus.is_focused(window);
        let key_field = widgets::field(&theme, None).h(dp(32.)).px(dp(11.));
        let key_field = if recording {
            widgets::focus_ring(key_field, &theme)
        } else {
            key_field
        };
        let key_text = match &self.key {
            Some(key) => div().child(key.clone()),
            None => div()
                .text_color(theme.foreground.opacity(0.5))
                .child(t("Press shortcut")),
        };
        let key_focus = self.key_focus.clone();
        let key_field = key_field
            .id("script-key")
            .track_focus(&self.key_focus)
            .child(key_text)
            .on_click(move |_, window, cx| window.focus(&key_focus, cx))
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.record(event, cx)));
        let command = self.command.read(cx);
        let command_focus = command.focus_handle(cx);
        let state = self.command.clone();
        let command_field = textarea_box(command_focus.is_focused(window), &theme)
            .when(command.value().is_empty(), |field| {
                field.child(crate::ui::textarea_hint("bun test", 11., 5., &theme))
            })
            .child(crate::ui::resizable(
                "script-command-resize",
                (70., 400.),
                move |height| {
                    Textarea::new(&state)
                        .appearance(false)
                        .small()
                        .px(dp(3.))
                        .py(dp(3.))
                        .min_h(dp(70.))
                        .when_some(height, Textarea::h)
                        .into_any_element()
                },
            ));
        let has_url = !self.preview_url(cx).is_empty();
        let body = div()
            .flex()
            .flex_col()
            .gap_4()
            .when(self.saving, |body| body.opacity(0.64))
            .child(group(
                "Name",
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(self.icon_picker(&theme, cx))
                    .child(input_box(&self.name, window, &theme, cx)),
                &theme,
            ))
            .child(
                group("Keybinding", key_field, &theme).child(hint(
                    t("Press a shortcut. Use Backspace to clear. Shortcuts are environment-wide. Projects using the same action share its shortcut."),
                    &theme,
                )),
            )
            .child(group("Command", command_field, &theme))
            .child(
                group(
                    "Preview URL (optional)",
                    div().flex().child(input_box(&self.preview, window, &theme, cx)),
                    &theme,
                )
                .child(hint(
                    t("Open this URL in the in-app preview when this action runs."),
                    &theme,
                )),
            )
            .children((0..SWITCHES.len()).map(|index| {
                let enabled = match index {
                    WAIT => self.switches[RUN_ON_CREATE],
                    OPEN_PREVIEW => has_url,
                    _ => true,
                };
                self.switch_row(index, enabled, &theme, cx)
            }))
            .children(self.error.clone().map(|error| {
                div()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.destructive)
                    .child(error)
            }));
        let label = match (self.saving, self.editing) {
            (true, _) => t("Saving…"),
            (_, true) => t("Save changes"),
            _ => t("Save action"),
        };
        let saving = self.saving || self.locked(cx);
        let body = crate::settings::lock::area("script-body", body, self.locked(cx), true);
        let [delete, cancel, save] = &self.stops;
        let mut stops = vec![
            self.icon_focus.clone(),
            self.name.read(cx).focus_handle(cx),
            self.key_focus.clone(),
            command_focus,
            self.preview.read(cx).focus_handle(cx),
        ];
        if self.editing {
            stops.push(delete.clone());
        }
        stops.extend([cancel.clone(), save.clone()]);
        let footer = dialog::bare_footer()
            .when(self.editing, |footer| {
                footer.child(
                    dialog::outline_button(
                        false,
                        "script-delete",
                        crate::i18n::meaning(0xf02c_b349_294e_714e, "Delete"),
                        delete,
                        &theme,
                    )
                    .mr_auto()
                    .text_color(theme.destructive)
                    .when(saving, |button| button.opacity(0.64))
                    .when(!saving, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| {
                            if let Some(id) = this.id.clone() {
                                cx.emit(DeleteScript {
                                    project: this.project.clone(),
                                    name: this.name.read(cx).value().to_string(),
                                    id,
                                });
                            }
                        }))
                    }),
                )
            })
            .child(
                dialog::cancel_button(false, cancel, &theme)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Dismissed))),
            )
            .child(
                dialog::submit_button(false, label, saving, save, &theme).when(!saving, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| this.submit(cx)))
                }),
            );
        let close = cx.entity().downgrade();
        dialog::Frame {
            id: "script-editor",
            width: 512.,
            title: if self.editing {
                t("Edit Action")
            } else {
                t("Add Action")
            }
            .into(),
            description: Some(
                t("Actions are project-scoped commands you can run from the top bar or keybindings.")
                    .into(),
            ),
            stops,
            keep_open: true,
            bare_footer: true,
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = close.update(cx, |_, cx| cx.emit(Dismissed));
        })
    }
}

impl Session {
    /// Writes a script's shortcut when it changed (`persistProjectScripts`).
    pub fn save_script_key(
        &mut self,
        project: &str,
        id: &str,
        previous: Option<String>,
        key: Option<String>,
        cx: &mut Context<Self>,
        on_done: impl FnOnce(&mut Self, Result<(), String>, &mut Context<Self>) + 'static,
    ) {
        if previous == key {
            on_done(self, Ok(()), cx);
            return;
        }
        let command = command_of(id);
        let (method, input) = match (key, previous) {
            (Some(key), previous) => {
                let mut input = json!({"key": key, "command": command});
                if let Some(previous) = previous {
                    input["replace"] = json!({"key": previous, "command": command});
                }
                ("server.upsertKeybinding", input)
            }
            (None, Some(previous)) if !self.used_elsewhere(project, id) => (
                "server.removeKeybinding",
                json!({"key": previous, "command": command}),
            ),
            _ => {
                on_done(self, Ok(()), cx);
                return;
            }
        };
        self.rpc(method, input, cx, move |session, result, cx| {
            on_done(session, result.map(|_| ()), cx);
        });
    }

    /// Another project still has the script, and with it the shortcut.
    fn used_elsewhere(&self, project: &str, id: &str) -> bool {
        let has = |scripts: Vec<Value>| scripts.iter().any(|script| script["id"] == id);
        let defaults = self.server_settings["defaultProjectScripts"].as_array();
        has(defaults.cloned().unwrap_or_default())
            || self
                .shell
                .projects
                .iter()
                .filter(|other| other.id != project)
                .any(|other| has(self.project_scripts(&other.id)))
    }

    /// Removes a script from the project's list, and its shortcut unless another project uses it.
    pub fn delete_script(&mut self, project: &str, id: &str, cx: &mut Context<Self>) {
        let mut scripts = self.project_scripts(project);
        let name = scripts
            .iter()
            .find(|script| script["id"] == id)
            .and_then(|script| script["name"].as_str())
            .unwrap_or(t("Unknown"))
            .to_owned();
        scripts.retain(|script| script["id"] != id);
        let key = crate::keybindings::shortcut_of(&command_of(id), cx);
        let (owner, id) = (project.to_owned(), id.to_owned());
        self.save_scripts(project, scripts, cx, move |session, result, cx| {
            let done = move |_: &mut Self, result: Result<(), String>, cx: &mut Context<Self>| {
                use crate::toast::{Kind, Toast};
                let toast = match result {
                    Ok(()) => Toast::new(Kind::Success, tr!("Deleted action \"{name}\"", name)),
                    Err(error) => {
                        Toast::new(Kind::Error, t("Could not delete action")).description(error)
                    }
                };
                crate::toast::show(toast, cx);
            };
            match result {
                Ok(()) => session.save_script_key(&owner, &id, key, None, cx, done),
                Err(error) => done(session, Err(error), cx),
            }
        });
    }
}
