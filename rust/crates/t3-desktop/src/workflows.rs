//! The Workflows page (`WorkflowsPage.tsx`, `WorkflowDefinitionEditor.tsx`): the run list's empty
//! states, the definition files and the editor for one.
//!
//! The runs themselves are in `workflows/runs.rs` and `workflows/feed.rs`.

mod about;
mod feed;
mod model;
mod runs;

pub use about::RunsAbout;
pub use model::Subject;

use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Context, Entity, EventEmitter, Focusable, FontWeight,
    InteractiveElement, IntoElement, KeyDownEvent, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, StyledText, Task, Window, deferred, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{ConnectionStatus, StreamEvent};

use crate::bridge::{self, Pump};
use crate::i18n::t;
use crate::prefs::dp;
use crate::prefs::{mono_font, ui_font};
use crate::session::Session;
use crate::session::machine::Machine;
use crate::settings::widgets::{self, fade, field, focus_ring, ghost_button, outline_button};
use crate::theme::{TOPBAR_HEIGHT, Theme, radius};
use crate::ui::{ButtonKind, button, icon, text_width, theme};

const GUIDE_URL: &str = "https://github.com/pingdotgg/t3code/blob/main/docs/user/workflows.md";

/// `NEW_FILE`: what a file that is not on disk yet starts as.
const NEW_FILE: &str = r#"const { workflow, step, agent, ask, stop } = T3;

workflow(
  "my-workflow",
  { version: 1, payload: Schema.Struct({}) },
  Effect.fn(function* () {
    // yield* agent("first", { project: "/path/to/project", brief: "What to do." });
  }),
);
"#;

pub enum WorkflowsEvent {
    /// Ask before doing something that loses work.
    Confirm {
        title: SharedString,
        description: SharedString,
        action: Pending,
    },
    OpenSettings(&'static str),
    /// Shows a linked issue or pull request on its own page.
    OpenPage(Subject),
}

/// What a confirmed question does.
#[derive(Clone)]
pub enum Pending {
    Delete(String),
    /// Leave the open file, dropping its draft, for the list or the runs.
    Leave(Place),
    /// Cancel a run.
    Cancel(String),
}

/// Where on the page (`WorkflowsSearch`).
#[derive(Clone, Debug, PartialEq)]
pub enum Place {
    Runs,
    Definitions,
    File(String),
}

/// The open file's editor (`Surface`).
struct Draft {
    name: String,
    /// The file is on disk.
    exists: bool,
    baseline: String,
    editor: Entity<EditorState>,
    problems: Vec<Value>,
    /// The last save wrote the file.
    written: bool,
    failure: Option<String>,
    saving: bool,
    saved_once: bool,
}

/// What the page can show, by the machine it is about.
#[derive(PartialEq)]
enum Standing {
    On(ServerKey),
    Starting,
    /// The machine picked is not connected.
    Away(String),
    /// Connected, with workflows off in Labs.
    Off,
    None,
}

struct Refusal {
    at: Option<String>,
    problems: Vec<Value>,
    deleted: bool,
}

pub struct WorkflowsView {
    session: Entity<Session>,
    /// The machine picked, or the one the open run or file is on.
    asked: Option<ServerKey>,
    /// The machine whose runs and files are read.
    server: Option<ServerKey>,
    standing: Standing,
    /// The machines to pick from, by name.
    choices: Vec<(ServerKey, String)>,
    /// The list of machines is open.
    picking: bool,
    /// The highlighted machine, and the focus that hears the keys while the list is open.
    picking_at: Option<usize>,
    picking_focus: gpui_kit::FocusHandle,
    place: Place,
    /// "Needs you" rather than "All runs".
    queue: bool,
    runs: runs::Runs,
    /// This client's own session on the server, which its answers are kept under.
    own_session: Option<String>,
    list_error: Option<String>,
    definitions: Option<Value>,
    definitions_error: Option<String>,
    draft: Option<Draft>,
    /// The new file's name while it is typed.
    naming: Option<Entity<InputState>>,
    refusal: Option<Refusal>,
    /// The threads sidebar shows, so the header needs no button for it.
    pub sidebar_open: bool,
    feed: Option<Pump>,
    feed_task: Option<Task<()>>,
}

impl EventEmitter<WorkflowsEvent> for WorkflowsView {}

fn strings(value: &Value) -> Vec<Value> {
    value.as_array().cloned().unwrap_or_default()
}

/// `normalizeLineBreaks`, so an editor that rewrites line endings is not an edit.
fn same_text(a: &str, b: &str) -> bool {
    a.replace("\r\n", "\n") == b.replace("\r\n", "\n")
}

/// A typed name as a definition file's (`begin`).
fn file_name(typed: &str) -> Option<String> {
    let typed = typed.trim();
    let has_extension = [".ts", ".mts", ".js", ".mjs"]
        .iter()
        .any(|extension| typed.ends_with(extension));
    match typed {
        "" => None,
        _ if has_extension => Some(typed.to_owned()),
        _ => Some(format!("{typed}.ts")),
    }
}

impl WorkflowsView {
    pub fn new(session: Entity<Session>, cx: &mut Context<Self>) -> Self {
        cx.observe(&session, |this, _, cx| this.follow_machines(cx))
            .detach();
        let mut this = Self {
            session,
            asked: None,
            server: None,
            standing: Standing::Starting,
            choices: Vec::new(),
            picking: false,
            picking_at: None,
            picking_focus: cx.focus_handle(),
            place: Place::Runs,
            queue: false,
            runs: runs::Runs::new(cx),
            own_session: None,
            list_error: None,
            definitions: None,
            definitions_error: None,
            draft: None,
            naming: None,
            refusal: None,
            sidebar_open: true,
            feed: None,
            feed_task: None,
        };
        this.follow_machines(cx);
        this
    }

    fn find_standing(&self, cx: &App) -> Standing {
        let session = self.session.read(cx);
        let starting = |machine: &Machine| {
            machine.saved.enabled
                && !session.shell.is_synchronized(machine.key)
                && matches!(
                    machine.status,
                    ConnectionStatus::Connecting | ConnectionStatus::Connected { .. }
                )
        };
        if let Some(machine) = self.asked.map(|key| session.machine(key)) {
            return if session.workflow_machines().any(|on| on.key == machine.key) {
                Standing::On(machine.key)
            } else if starting(machine) {
                Standing::Starting
            } else if machine.is_connected() {
                Standing::Off
            } else {
                Standing::Away(machine.saved.label.clone())
            };
        }
        let primary = session.primary().key;
        let on = session.workflow_machines().map(|machine| machine.key);
        if let Some(key) = on.min_by_key(|key| *key != primary) {
            return Standing::On(key);
        }
        if session.machines.iter().any(|machine| starting(machine)) {
            Standing::Starting
        } else if session
            .machines
            .iter()
            .any(|machine| machine.is_connected())
        {
            Standing::Off
        } else {
            Standing::None
        }
    }

    /// Reads from the machine shown, only while workflows are on there.
    fn follow_machines(&mut self, cx: &mut Context<Self>) {
        let standing = self.find_standing(cx);
        let choices: Vec<_> = (self.session.read(cx).workflow_machines())
            .map(|machine| (machine.key, machine.saved.label.clone()))
            .collect();
        let reading = self.feed.is_some() || !matches!(standing, Standing::On(_));
        if reading && standing == self.standing && choices == self.choices {
            return;
        }
        match standing {
            Standing::On(key) => {
                if self.server != Some(key) {
                    self.server = Some(key);
                    self.feed = None;
                    self.runs = runs::Runs::new(cx);
                    self.place = Place::Runs;
                    self.draft = None;
                    self.definitions = None;
                    self.definitions_error = None;
                    self.refusal = None;
                    self.own_session = None;
                    self.list_error = None;
                }
                if self.feed.is_none() {
                    self.subscribe(cx);
                    self.read_definitions(cx);
                    self.read_own_session(cx);
                }
            }
            Standing::Off => {
                self.feed = None;
                self.feed_task = None;
            }
            _ => {}
        }
        self.standing = standing;
        self.choices = choices;
        cx.notify();
    }

    fn machine<'a>(&self, cx: &'a App) -> Option<&'a Machine> {
        Some(self.session.read(cx).machine(self.server?))
    }

    fn read_own_session(&mut self, cx: &mut Context<Self>) {
        let Some((base, token)) = self
            .machine(cx)
            .and_then(|machine| machine.media().cloned())
        else {
            return;
        };
        let request =
            bridge::spawn(async move { t3_client::http::auth_session(&base, &token).await });
        cx.spawn(async move |this, cx| {
            if let Some(Ok(state)) = request.await {
                let _ = this.update(cx, |this, cx| {
                    this.own_session = state.session_id;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn subscribe(&mut self, cx: &mut Context<Self>) {
        let Some(client) = self
            .machine(cx)
            .and_then(|machine| machine.client().cloned())
        else {
            return;
        };
        let subscription = match client.stream::<Value>("workflows.subscribe", json!({})) {
            Ok(subscription) => subscription,
            Err(error) => {
                self.list_error = Some(error.to_string());
                return;
            }
        };
        let (pump, mut batches) = bridge::pump(subscription);
        self.feed = Some(pump);
        self.feed_task = Some(cx.spawn(async move |this, cx| {
            while let Some(batch) = batches.recv().await {
                let alive = this.update(cx, |this, cx| {
                    for event in batch {
                        match event {
                            Ok(StreamEvent::Item(list)) => {
                                this.list_error = this.runs.apply(list).err();
                            }
                            Ok(StreamEvent::Resubscribed) => {}
                            Err(error) => this.list_error = Some(error.to_string()),
                        }
                    }
                    this.read_definitions(cx);
                    this.runs_changed(cx);
                });
                if alive.is_err() {
                    return;
                }
            }
            // The machine was switched off; its next connection starts a new feed.
            let _ = this.update(cx, |this, _| this.feed = None);
        }));
    }

    fn rpc(
        &mut self,
        method: &'static str,
        payload: Value,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Result<Value, String>, &mut Context<Self>) + 'static,
    ) {
        let Some(server) = self.server else {
            return;
        };
        let this = cx.entity().downgrade();
        self.session.update(cx, |session, cx| {
            // Deferred: an answer may send the next request, and the session is still borrowed here.
            session.rpc_on(server, method, payload, cx, move |_, result, cx| {
                cx.defer(move |cx| {
                    let _ = this.update(cx, |this, cx| {
                        done(this, result, cx);
                        cx.notify();
                    });
                });
            });
        });
    }

    fn read_definitions(&mut self, cx: &mut Context<Self>) {
        self.rpc(
            "workflows.getDefinition",
            json!({}),
            cx,
            |this, result, _| match result {
                Ok(definitions) => {
                    this.definitions = Some(definitions);
                    this.definitions_error = None;
                }
                Err(error) => this.definitions_error = Some(error),
            },
        );
    }

    fn file(&self, name: &str) -> Option<Value> {
        self.definitions.as_ref()?["files"]
            .as_array()?
            .iter()
            .find(|file| file["name"] == name)
            .cloned()
    }

    fn dirty(&self, cx: &App) -> bool {
        self.draft.as_ref().is_some_and(|draft| {
            let text = draft.editor.read(cx).value();
            !draft.exists || !same_text(&text, &draft.baseline)
        })
    }

    /// Goes to `place`; an unsaved draft asks first.
    pub fn go(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        if self.dirty(cx) {
            let (title, description) = crate::i18n::question(t(
                "Leave without saving? Your changes to this file are lost.",
            ));
            cx.emit(WorkflowsEvent::Confirm {
                title: title.into(),
                description: description.into(),
                action: Pending::Leave(place),
            });
            return;
        }
        self.enter(place, window, cx);
    }

    fn enter(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        self.naming = None;
        self.draft = None;
        if !matches!(&self.refusal, Some(refusal) if refusal.at.is_none() && refusal.deleted) {
            self.refusal = None;
        }
        if let Place::File(name) = &place {
            let file = self.file(name);
            let baseline = file
                .as_ref()
                .and_then(|file| file["source"].as_str())
                .unwrap_or_default()
                .to_owned();
            let shown = if file.is_some() {
                baseline.clone()
            } else {
                NEW_FILE.to_owned()
            };
            let language = if name.ends_with("js") {
                "javascript"
            } else {
                "typescript"
            };
            let editor = cx.new(|cx| {
                EditorState::new(window, cx)
                    .language(language)
                    .folding(false)
                    .line_number(false)
                    .indent_guides(false)
                    .active_line_only_when_focused(true)
                    .soft_wrap(false)
                    .default_value(shown)
            });
            let path = name.clone();
            editor.update(cx, |editor, cx| {
                editor.set_highlighter_factory(
                    std::rc::Rc::new(move |_| {
                        crate::highlight::syntax_for_path(&path).map(|syntax| {
                            Box::new(crate::highlight::FileHighlighter::new(&path, syntax)) as _
                        })
                    }),
                    cx,
                );
            });
            cx.subscribe(&editor, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
            .detach();
            self.draft = Some(Draft {
                name: name.clone(),
                exists: file.is_some(),
                baseline,
                editor,
                problems: Vec::new(),
                written: false,
                failure: None,
                saving: false,
                saved_once: false,
            });
        } else {
            self.read_definitions(cx);
        }
        if place != Place::Runs {
            self.asked = self.server;
        }
        self.place = place;
        self.runs.opened();
        cx.notify();
    }

    fn pick_machine(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        self.picking = false;
        self.asked = Some(key);
        self.follow_machines(cx);
    }

    fn machine_key(&mut self, key: &str, cx: &mut Context<Self>) {
        let picked = self.picking_at.and_then(|at| self.choices.get(at));
        match (key, picked) {
            _ if !self.picking => {
                if !matches!(key, "down" | "up" | "enter" | "space") {
                    return;
                }
                self.picking = true;
            }
            ("escape", _) => self.picking = false,
            ("enter" | "space", Some((server, _))) => self.pick_machine(*server, cx),
            _ => {
                let rows: Vec<usize> = (0..self.choices.len()).collect();
                let Some(at) = widgets::select_step(&rows, self.picking_at, key) else {
                    return;
                };
                self.picking_at = Some(at);
            }
        }
        cx.stop_propagation();
        cx.notify();
    }

    /// The machines to pick from, when there is a choice (`Select` in the header).
    fn machine_select(
        &self,
        theme: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> Option<AnyElement> {
        let (shown, label) = match &self.standing {
            Standing::On(key) if self.choices.len() > 1 => {
                (Some(*key), self.machine(cx)?.saved.label.clone())
            }
            Standing::Away(label) if !self.choices.is_empty() => (None, label.clone()),
            Standing::Off if !self.choices.is_empty() => {
                let machine = self.session.read(cx).machine(self.asked?);
                (None, machine.saved.label.clone())
            }
            _ => return None,
        };
        let open = self.picking;
        let width = f32::from(text_width(&label, dp(14.), window)) + 36.;
        let trigger =
            widgets::select_trigger("workflows-machine", None, label, width.min(288.), theme)
                // On press, as the press also closes the open list from outside it.
                .on_mouse_down(
                    gpui_kit::MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        this.picking = !open;
                        this.picking_at = this.choices.iter().position(|row| shown == Some(row.0));
                        // Kept from the press, which would move focus elsewhere.
                        window.prevent_default();
                        window.focus(&this.picking_focus, cx);
                        cx.notify();
                    }),
                );
        let popup = self.picking.then(|| {
            let rows = self
                .choices
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, (key, label))| {
                    let picked = shown == Some(key);
                    let highlighted = self.picking_at == Some(index);
                    let id = SharedString::from(format!("workflows-machine-{label}"));
                    let row = widgets::menu_item(id, None, label, picked, false, theme);
                    widgets::select_row_fill(row, highlighted, picked, theme)
                        .on_hover(cx.listener(move |this, over: &bool, _, cx| {
                            if *over && this.picking_at.replace(index) != Some(index) {
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, _, cx| this.pick_machine(key, cx)))
                });
            deferred(
                div().absolute().top(dp(32.)).right_0().child(
                    crate::ui::popup(theme)
                        .id("workflows-machines")
                        .min_w(px(width.min(288.)))
                        .p_1()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.picking = false;
                            cx.notify();
                        }))
                        .children(rows),
                ),
            )
            .with_priority(1)
        });
        Some(
            div()
                .relative()
                .flex_none()
                .track_focus(&self.picking_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    this.machine_key(&event.keystroke.key, cx);
                }))
                .child(trigger)
                .children(popup)
                .into_any_element(),
        )
    }

    /// The user confirmed a question from `WorkflowsEvent::Confirm`.
    pub fn confirmed(&mut self, action: Pending, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            Pending::Leave(place) => self.enter(place, window, cx),
            Pending::Cancel(run_id) => {
                self.act_on_run(
                    "workflows.cancel",
                    run_id,
                    t("Could not cancel the run"),
                    cx,
                );
            }
            Pending::Delete(name) => {
                let target = name.clone();
                let view = cx.entity().downgrade();
                let handle = window.window_handle();
                self.rpc(
                    "workflows.deleteDefinition",
                    json!({"name": name}),
                    cx,
                    move |this, result, cx| {
                        let (gone, problems) = match result {
                            Ok(answer) => (answer["changed"] == true, strings(&answer["problems"])),
                            Err(error) => (false, vec![json!({"message": error})]),
                        };
                        this.refusal = (!problems.is_empty()).then(|| Refusal {
                            at: (!gone).then(|| target.clone()),
                            problems,
                            deleted: gone,
                        });
                        if gone && this.place == Place::File(target) {
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.enter(Place::Definitions, window, cx);
                                    });
                                });
                            });
                        }
                    },
                );
            }
        }
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if !self.dirty(cx) {
            return;
        }
        let Some(draft) = self.draft.as_mut().filter(|draft| !draft.saving) else {
            return;
        };
        let name = draft.name.clone();
        let source = draft.editor.read(cx).value().to_string();
        draft.saving = true;
        draft.failure = None;
        cx.notify();
        let written = source.clone();
        self.rpc(
            "workflows.saveDefinition",
            json!({"name": name, "source": source}),
            cx,
            move |this, result, cx| {
                let Some(draft) = this.draft.as_mut().filter(|draft| draft.name == name) else {
                    return;
                };
                draft.saving = false;
                match result {
                    Ok(answer) => {
                        draft.problems = strings(&answer["problems"]);
                        draft.written = answer["changed"] == true;
                        if draft.written {
                            draft.baseline = written;
                            draft.exists = true;
                            draft.saved_once = true;
                            this.read_definitions(cx);
                        }
                    }
                    Err(error) => draft.failure = Some(error),
                }
            },
        );
    }

    fn header(&self, theme: &Theme, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let crumb = |label: SharedString, current: bool, id: &'static str| {
            let hover = theme.foreground;
            div()
                .id(id)
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if current {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .when(!current, |crumb| {
                    crumb
                        .cursor_pointer()
                        .hover(move |style| style.text_color(hover))
                })
                .child(label)
        };
        let slash = || div().text_sm().text_color(theme.icon_muted).child("/");
        let editing = self.place != Place::Runs;
        let mut crumbs = div()
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_3()
            .child(
                crumb(t("Workflows").into(), !editing, "workflows-crumb").when(editing, |crumb| {
                    crumb.on_click(
                        cx.listener(|this, _, window, cx| this.go(Place::Runs, window, cx)),
                    )
                }),
            );
        if editing {
            let list = self.place == Place::Definitions;
            crumbs = crumbs.child(slash()).child(
                crumb(t("Definitions").into(), list, "definitions-crumb").when(!list, |crumb| {
                    crumb.on_click(
                        cx.listener(|this, _, window, cx| this.go(Place::Definitions, window, cx)),
                    )
                }),
            );
        }
        if let (true, Place::File(name)) = (editing, &self.place) {
            crumbs = crumbs.child(slash()).child(
                crumb(name.clone().into(), true, "file-crumb")
                    .font_family(mono_font())
                    .min_w_0()
                    .truncate(),
            );
        }
        let mut header = div()
            .flex()
            .flex_none()
            .items_center()
            .gap_3()
            .h(TOPBAR_HEIGHT)
            .px(dp(20.))
            .border_b_1()
            .border_color(theme.border)
            .when(!self.sidebar_open, |header| {
                let hover = theme.accent;
                header.pl(dp(10.)).child(
                    div()
                        .id("workflows-show-sidebar")
                        .mr(dp(-2.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .size(dp(28.))
                        .rounded(dp(6.))
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .child(icon("panel-left", dp(16.), theme.muted_foreground))
                        .on_click(|_, window, cx| {
                            window.dispatch_action(Box::new(crate::ToggleSidebar), cx);
                        }),
                )
            })
            .child(crumbs)
            .children(self.machine_select(theme, window, cx));
        if let Some(draft) = self.draft.as_ref().filter(|_| editing) {
            let dirty = self.dirty(cx);
            let on_disk = self
                .file(&draft.name)
                .is_some_and(|file| !strings(&file["problems"]).is_empty());
            let status = if draft.saving {
                Some(t("Checking…"))
            } else if dirty {
                Some(t("Unsaved changes"))
            } else if draft.saved_once
                && draft.problems.is_empty()
                && !on_disk
                && draft.failure.is_none()
            {
                Some(t("Saved and running"))
            } else {
                None
            };
            let single = self.single();
            let name = draft.name.clone();
            let can_save = dirty && !draft.saving;
            let save_kind = if can_save {
                ButtonKind::Primary
            } else {
                ButtonKind::PrimaryDisabled
            };
            header = header.child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .children(status.map(|status| {
                        div()
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(theme.muted_foreground)
                            .child(status)
                    }))
                    .when(draft.exists && !single, |actions| {
                        actions.child(
                            ghost_button(
                                "workflow-delete",
                                None,
                                Some(t("Delete").into()),
                                28.,
                                theme,
                            )
                            .text_sm()
                            .line_height(dp(20.))
                            .px(dp(10.))
                            .on_click(cx.listener(
                                move |_, _, _, cx| {
                                        let (title, description) = crate::i18n::question(&tr!(
                                            "Delete {file}? The workflows it defines can no longer be started.",
                                            file = name
                                        ));
                                        cx.emit(WorkflowsEvent::Confirm {
                                            title: title.into(),
                                            description: description.into(),
                                        action: Pending::Delete(name.clone()),
                                    });
                                },
                            )),
                        )
                    })
                    .child(
                        button("workflow-save", t("Save"), save_kind, theme)
                            .when(can_save, |save| {
                                save.on_click(cx.listener(|this, _, _, cx| this.save(cx)))
                            }),
                    ),
            );
        }
        if matches!(self.standing, Standing::On(_)) && !editing {
            let (dark, ink) = (theme.is_dark(), theme.foreground);
            // `Toggle variant="segmented"`.
            let hover = if dark {
                fade(theme.input, 0.32)
            } else {
                theme.background.opacity(0.55)
            };
            let toggle = |id: &'static str, label: &'static str, on: bool| {
                div()
                    .id(id)
                    .flex()
                    .items_center()
                    .justify_center()
                    .h(dp(28.))
                    .min_w(dp(28.))
                    .px(dp(6.))
                    .rounded(radius())
                    .text_sm()
                    .line_height(dp(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .when(on, |toggle| {
                        toggle.text_color(theme.foreground).map(|toggle| {
                            if dark {
                                toggle.bg(fade(theme.input, 0.72))
                            } else {
                                toggle
                                    .bg(theme.background)
                                    .shadow_xs()
                                    .map(crate::ui::css_blur)
                            }
                        })
                    })
                    .when(!on, |toggle| {
                        toggle
                            .text_color(theme.muted_foreground)
                            .hover(move |style| style.bg(hover).text_color(ink))
                    })
                    .child(label)
            };
            header = header
                .child(
                    div()
                        .flex()
                        .gap(dp(2.))
                        .p(dp(2.))
                        .rounded(radius())
                        .bg(fade(theme.input, 0.4))
                        .child(
                            toggle("workflows-queue", t("Needs you"), self.queue).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.show_queue(true, cx);
                                }),
                            ),
                        )
                        .child(
                            toggle("workflows-all", t("All runs"), !self.queue).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.show_queue(false, cx);
                                }),
                            ),
                        ),
                )
                .child(
                    outline_button(
                        "workflows-definitions",
                        Some("file-code-2"),
                        t("Definitions"),
                        false,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.go(Place::Definitions, window, cx);
                    })),
                );
        }
        header.into_any_element()
    }

    /// Between "Needs you" and "All runs"; the pick follows to the other list.
    pub fn show_queue(&mut self, queue: bool, cx: &mut Context<Self>) {
        self.queue = queue;
        self.runs.opened();
        self.runs_changed(cx);
    }

    /// The page came into view.
    pub fn opened(&mut self) {
        self.runs.opened();
    }

    fn single(&self) -> bool {
        self.definitions
            .as_ref()
            .is_some_and(|definitions| definitions["single"] == true)
    }

    fn runs_view(
        &mut self,
        theme: &Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if let Some(error) = &self.list_error {
            return empty(
                t("Could not load workflow runs"),
                div().child(error.clone()).into_any_element(),
                theme,
            );
        }
        let Some(list) = &self.runs.snapshot else {
            return loading(t("Loading workflow runs…"), theme);
        };
        let nothing = list.runs.is_empty() && list.workflows.is_empty();
        let problem = !list.definition["problem"].is_null();
        let notice = problem.then(|| {
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_3()
                .border_b_1()
                .border_color(theme.border)
                .bg(theme.destructive.opacity(0.04))
                .px_4()
                .py_2()
                .text_xs()
                .line_height(dp(16.))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .text_color(theme.muted_foreground)
                        .child(
                            div()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(theme.error_foreground)
                                .child("A workflow file has a problem."),
                        )
                        .child("The last version that did keeps running."),
                )
                .child(
                    outline_button("workflows-open-file", None, t("Open the file"), true, theme)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.go(Place::Definitions, window, cx);
                        })),
                )
                .into_any_element()
        });
        if !nothing {
            return self.runs_page(notice, theme, window, cx);
        }
        let link = |id: &'static str, label: &'static str| {
            let hover = theme.foreground;
            div()
                .id(id)
                .underline()
                .cursor_pointer()
                .hover(move |style| style.text_color(hover))
                .child(label)
        };
        // Laid out as words so the two links sit in the running text.
        let words = |text: &str| {
            text.split_inclusive(' ')
                .map(|word| {
                    div()
                        .whitespace_nowrap()
                        .child(word.to_owned())
                        .into_any_element()
                })
                .collect::<Vec<_>>()
        };
        let intro = tr_pieces!(
            "A workflow ties agents, code, schedules and questions to you into one run that survives restarts. Write one under Definitions, or ask an agent to. Read the guide"
        );
        let part = |mark: Option<u8>, nth: usize| {
            let mut parts = intro.iter().filter(|piece| piece.mark == mark);
            parts
                .nth(nth)
                .map_or(String::new(), |piece| piece.text.clone())
        };
        let (before, between) = (part(None, 0), part(None, 1));
        let guide = crate::i18n::once(part(Some(2), 0));
        let description = div()
            .flex()
            .flex_wrap()
            .justify_center()
            .children(words(&before))
            .child(link("workflows-write", t("Definitions")).on_click(
                cx.listener(|this, _, window, cx| this.go(Place::Definitions, window, cx)),
            ))
            .children(words(&between))
            .child(link("workflows-guide", guide).on_click(|_, _, cx| cx.open_url(GUIDE_URL)))
            .into_any_element();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(notice)
            .child(empty(t("No workflow runs yet"), description, theme))
            .into_any_element()
    }

    /// The notices above the list or the file (`between`).
    fn between(&self, theme: &Theme) -> Vec<AnyElement> {
        let mut notices = Vec::new();
        if let Some(error) = &self.definitions_error {
            notices.push(problem_list(
                t("Could not read the workflow files"),
                &[json!({"message": error})],
                theme,
            ));
        }
        let at = match &self.place {
            Place::File(name) => Some(name),
            _ => None,
        };
        let refused = self.refusal.as_ref().filter(|r| r.at.as_ref() == at);
        let problems = self
            .definitions
            .as_ref()
            .map(|definitions| strings(&definitions["problems"]))
            .unwrap_or_default();
        if let Some(refusal) = refused {
            notices.push(problem_list(
                if refusal.deleted {
                    t("Deleted, but what runs has not caught up yet.")
                } else {
                    t("Not deleted. Nothing changed on the server.")
                },
                &refusal.problems,
                theme,
            ));
        } else if !problems.is_empty() {
            notices.push(problem_list(
                t("These files do not fit together. What ran before keeps running."),
                &problems,
                theme,
            ));
        }
        notices
    }

    fn definition_list(
        &self,
        definitions: &Value,
        theme: &Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let directory = definitions["directory"].as_str().unwrap_or_default();
        let before = "Every file in ";
        let about = format!(
            "{before}{directory} defines workflows. A change to one is picked up without a restart."
        );
        let path = before.len()..before.len() + directory.len();
        let about =
            StyledText::new(about).with_font_family_overrides(vec![(path.clone(), mono_font())]);
        let about = about.with_highlights(vec![(
            path,
            gpui_kit::HighlightStyle {
                color: Some(theme.foreground),
                ..Default::default()
            },
        )]);
        let action = if self.single() {
            None
        } else if let Some(naming) = &self.naming {
            let focused = naming.read(cx).focus_handle(cx).is_focused(window);
            Some(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_1()
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                        if event.keystroke.key == "escape" {
                            this.naming = None;
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }))
                    .child(
                        field(theme, Some(230.))
                            .when(focused, |field| focus_ring(field, theme))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(naming)
                                        .appearance(false)
                                        .px_0()
                                        .h(dp(26.))
                                        .text_sm(),
                                ),
                            ),
                    )
                    .child(
                        outline_button("workflow-create", None, t("Create"), false, theme)
                            .on_click(cx.listener(|this, _, window, cx| this.begin(window, cx))),
                    )
                    .into_any_element(),
            )
        } else {
            Some(
                outline_button("workflow-new", Some("plus"), t("New file"), false, theme)
                    .on_click(cx.listener(|this, _, window, cx| {
                        let naming =
                            cx.new(|cx| InputState::new(window, cx).placeholder("release.ts"));
                        cx.subscribe_in(
                            &naming,
                            window,
                            |this, _, event: &InputEvent, window, cx| {
                                if matches!(event, InputEvent::PressEnter { .. }) {
                                    this.begin(window, cx);
                                }
                            },
                        )
                        .detach();
                        let focus = naming.read(cx).focus_handle(cx);
                        window.focus(&focus, cx);
                        this.naming = Some(naming);
                        cx.notify();
                    }))
                    .into_any_element(),
            )
        };
        let files = strings(&definitions["files"]);
        let last = files.len().saturating_sub(1);
        let list = if files.is_empty() {
            div()
                .rounded(radius())
                .border_1()
                .border_dashed()
                .border_color(theme.border)
                .p_6()
                .text_center()
                .text_sm()
.line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(t("No workflows yet. Make the first file here, or ask an agent to write one in that folder."))
                .into_any_element()
        } else {
            div()
                .rounded(radius())
                .border_1()
                .border_color(theme.border)
                .overflow_hidden()
                .children(files.iter().enumerate().map(|(index, file)| {
                    let name = file["name"].as_str().unwrap_or_default().to_owned();
                    let workflows: Vec<String> = strings(&file["workflows"])
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|tag| match tag.rsplit_once('@') {
                            Some((name, version))
                                if !version.is_empty()
                                    && version.bytes().all(|b| b.is_ascii_digit()) =>
                            {
                                name.to_owned()
                            }
                            _ => tag.to_owned(),
                        })
                        .collect();
                    let broken = !strings(&file["problems"]).is_empty();
                    let hover = theme.accent.opacity(0.5);
                    let open = name.clone();
                    div()
                        .id(SharedString::from(format!("workflow-file-{name}")))
                        .flex()
                        .w_full()
                        .items_center()
                        .gap_3()
                        .px_3()
                        .py(dp(10.))
                        .cursor_pointer()
                        .when(index != last, |row| {
                            row.border_b_1().border_color(theme.border)
                        })
                        .hover(move |style| style.bg(hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.go(Place::File(open.clone()), window, cx);
                        }))
                        .child(icon("file-code-2", dp(16.), theme.muted_foreground))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .truncate()
                                        .font_family(mono_font())
                                        .text_sm()
                                        .line_height(dp(20.))
                                        .child(name),
                                )
                                .child(
                                    div()
                                        .truncate()
                                        .text_xs()
                                        .line_height(dp(16.))
                                        .text_color(theme.muted_foreground)
                                        .child(if workflows.is_empty() {
                                            t("Defines no workflows").to_owned()
                                        } else {
                                            workflows.join(", ")
                                        }),
                                ),
                        )
                        .when(broken, |row| {
                            row.child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.error_foreground)
                                    .child(t("Does not load")),
                            )
                        })
                }))
                .into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(self.between(theme))
            .child(
                div()
                    .id("workflow-definitions")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .w_full()
                            .max_w(dp(768.))
                            .mx_auto()
                            .p_6()
                            .child(
                                div()
                                    .flex()
                                    .items_start()
                                    .gap_3()
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_xs()
                                            .line_height(dp(16.))
                                            .text_color(theme.muted_foreground)
                                            .child(about),
                                    )
                                    .children(action),
                            )
                            .child(list),
                    ),
            )
            .into_any_element()
    }

    fn begin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = self
            .naming
            .as_ref()
            .map(|naming| naming.read(cx).value().to_string())
            .unwrap_or_default();
        if let Some(name) = file_name(&typed) {
            self.go(Place::File(name), window, cx);
        }
    }

    fn file_page(&self, draft: &Draft, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let on_disk = self
            .file(&draft.name)
            .map(|file| strings(&file["problems"]))
            .unwrap_or_default();
        div()
            .id("workflow-file")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                let keys = &event.keystroke;
                if keys.key == "s"
                    && keys.modifiers.secondary(cx)
                    && !keys.modifiers.shift
                    && !keys.modifiers.alt
                {
                    cx.stop_propagation();
                    this.save(cx);
                }
            }))
            .children(self.between(theme))
            .when(!on_disk.is_empty() && draft.problems.is_empty(), |page| {
                page.child(problem_list(
                    t("The file on disk does not load. The last version that did keeps running."),
                    &on_disk,
                    theme,
                ))
            })
            .when(!draft.problems.is_empty(), |page| {
                page.child(problem_list(
                    if draft.written {
                        t("Saved, but it does not run yet.")
                    } else {
                        t("Not saved. Nothing changed on the server.")
                    },
                    &draft.problems,
                    theme,
                ))
            })
            .children(draft.failure.as_ref().map(|failure| {
                problem_list(t("Could not save"), &[json!({"message": failure})], theme)
            }))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(code_editor(&draft.editor, theme, cx)),
            )
            .into_any_element()
    }
}

/// Pierre's editor: as tall as its lines until they fill the page, numbers on the left.
fn code_editor(editor: &Entity<EditorState>, theme: &Theme, cx: &App) -> AnyElement {
    use crate::files::{CodeGutter, LINE_HEIGHT};
    use gpui_kit::component::RopeExt as _;

    // The library's own left padding of a code editor.
    const EDITOR_PAD: f32 = 6.;
    const PAD_Y: f32 = 8.;
    let lines = editor.read(cx).text().lines_len();
    let gutter = CodeGutter::new(theme, lines);
    let state = editor.clone();
    let numbers = gpui_kit::canvas(
        |_, _, _| {},
        move |bounds, (), window, cx| {
            let state = state.read(cx);
            let scroll = f32::from(state.scroll_offset().y);
            let active = state
                .focus_handle(cx)
                .is_focused(window)
                .then(|| state.cursor_position().line as usize);
            let first = ((-scroll - PAD_Y) / LINE_HEIGHT).max(0.) as usize;
            let shown = (f32::from(bounds.size.height) / LINE_HEIGHT) as usize + 2;
            for line in first..(first + shown).min(lines) {
                let y = bounds.top() + px(PAD_Y + scroll + line as f32 * LINE_HEIGHT);
                gutter.paint_number(line, active == Some(line), bounds, y, window, cx);
            }
        },
    )
    .absolute()
    .left_0()
    .top_0()
    .h_full()
    .w(px(gutter.width));
    div()
        .relative()
        .flex_shrink(1.)
        .min_h_0()
        .h(px(lines as f32 * LINE_HEIGHT + 2. * PAD_Y))
        .overflow_hidden()
        // Pierre's own theme background: the web gives this editor no `--code-background`.
        .bg(gpui_kit::rgb(if theme.is_dark() {
            0x0a_0a_0a
        } else {
            0xff_ff_ff
        }))
        .font_family(mono_font())
        .text_size(crate::prefs::code_size())
        .line_height(px(LINE_HEIGHT))
        .pl(px(gutter.text_start() - EDITOR_PAD))
        .child(
            Editor::new(editor)
                .appearance(false)
                .h(gpui_kit::relative(1.)),
        )
        .child(numbers)
        .into_any_element()
}

fn loading(text: &'static str, theme: &Theme) -> AnyElement {
    div()
        .p_6()
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.muted_foreground)
        .child(text)
        .into_any_element()
}

/// `ProblemList`.
fn problem_list(title: &'static str, problems: &[Value], theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .border_b_1()
        .border_color(theme.border)
        .bg(theme.destructive.opacity(0.04))
        .px_4()
        .py_2()
        .text_xs()
        .line_height(dp(16.))
        .child(
            div()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.error_foreground)
                .child(title),
        )
        .child(
            div()
                .id(title)
                .mt_1()
                .flex()
                .flex_col()
                .gap_1()
                .max_h(dp(128.))
                .overflow_y_scroll()
                .text_color(theme.muted_foreground)
                .children(problems.iter().map(|problem| {
                    let message = problem["message"].as_str().unwrap_or_default().to_owned();
                    div()
                        .flex()
                        .gap_1()
                        .children(problem["line"].as_u64().map(|line| {
                            div()
                                .flex_none()
                                .font_family(mono_font())
                                .text_color(theme.foreground)
                                .child(tr!("Line {}:", _ = line))
                        }))
                        .child(div().min_w_0().child(message))
                })),
        )
        .into_any_element()
}

/// `WorkflowsEmpty`: the icon card over two tilted ones, a title and a line of text.
fn empty(title: impl Into<SharedString>, description: AnyElement, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .p_6()
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .max_w(dp(384.))
                .text_center()
                .child(crate::ui::empty_media("workflow", theme))
                .child(
                    div()
                        .text_xl()
                        .line_height(dp(28.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(title.into()),
                )
                .child(
                    div()
                        .mt_1()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(description),
                ),
        )
        .into_any_element()
}

impl Render for WorkflowsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let text = |text: &'static str| div().child(text).into_any_element();
        let body = if self.place == Place::Runs {
            match &self.standing {
                Standing::On(_) => self.runs_view(&theme, window, cx),
                Standing::Starting => loading(t("Loading workflow runs…"), &theme),
                Standing::Away(name) => empty(
                    tr!("{name} is not connected", name),
                    text(t(
                        "Its workflows show again when it reconnects. Pick another environment to see its runs.",
                    )),
                    &theme,
                ),
                Standing::Off => {
                    let [before, place, after] = crate::i18n::around(tr_pieces!(
                        "Turn them on for this server in Settings → Labs."
                    ));
                    let settings = div()
                        .flex()
                        .flex_wrap()
                        .justify_center()
                        .child(before.replace(' ', "\u{a0}"))
                        .child(
                            div()
                                .id("workflows-labs")
                                .underline()
                                .cursor_pointer()
                                .child(place)
                                .on_click(cx.listener(|_, _, _, cx| {
                                    cx.emit(WorkflowsEvent::OpenSettings("/settings/labs"));
                                })),
                        )
                        .child(after)
                        .into_any_element();
                    empty(t("Workflows are off"), settings, &theme)
                }
                Standing::None => empty(
                    t("No environment connected"),
                    text(t("Connect an environment to see its workflow runs.")),
                    &theme,
                ),
            }
        } else if let Some(definitions) = self.definitions.clone() {
            match &self.draft {
                Some(draft) => self.file_page(draft, &theme, cx),
                None => self.definition_list(&definitions, &theme, window, cx),
            }
        } else if let Some(error) = &self.definitions_error {
            empty(
                t("Could not read the workflow files"),
                div().child(error.clone()).into_any_element(),
                &theme,
            )
        } else {
            loading(t("Loading the workflow files…"), &theme)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .h_full()
            .bg(theme.background)
            .font_family(ui_font())
            .text_color(theme.foreground)
            .child(self.header(&theme, window, cx))
            .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_files_name_gets_an_extension() {
        assert_eq!(file_name("  "), None);
        assert_eq!(file_name("release"), Some("release.ts".into()));
        assert_eq!(file_name("release.mjs "), Some("release.mjs".into()));
    }
}
