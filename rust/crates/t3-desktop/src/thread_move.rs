//! The dialogs that take a thread elsewhere: "Move thread to project"
//! (`ThreadWorkspaceDialog.tsx`) and "Continue on another machine" (`ThreadHandoffDialog.tsx`).

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, FontWeight,
    InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Window, deferred, div,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::{ProjectId, ThreadId};
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey, ThreadShell};

use crate::add_to_machine::{AddToMachineDialog, Cloned};
use crate::composer::radio;
use crate::dialog::{self, Dismissed};
use crate::i18n::t;
use crate::prefs::dp;
use crate::session::machine::Machine;
use crate::session::{Session, Whereto};
use crate::settings::widgets::{fade, field, focus_ring, menu_item, select_trigger};
use crate::theme::{Theme, radius};
use crate::toast::{Kind, Toast};
use crate::ui::{icon, theme};

/// `threadCanStartHandoff`: no move under way or done.
fn can_leave(thread: &ThreadShell) -> bool {
    match thread.extra.get("handoff") {
        None | Some(Value::Null) => true,
        Some(handoff) => handoff["state"] == "failed",
    }
}

/// "Move to project…" is offered (`canMoveThreadWorkspace`).
pub fn can_move(session: &Session, thread: &ThreadShell) -> bool {
    session
        .machine(thread.server)
        .supports("threadWorkspaceMoves")
        && thread.lineage.relationship_to_parent.as_deref() != Some("subagent")
        && can_leave(thread)
}

/// "Continue on another machine…" is offered (`readCanMoveThreads`).
pub fn can_continue_elsewhere(session: &Session, thread: &ThreadShell) -> bool {
    session.machine(thread.server).offers_linked_environments() && can_leave(thread)
}

/// "Turn into project" is offered: a No project thread with its own folder
/// (`canTurnThreadIntoProject`).
pub fn can_become_project(session: &Session, thread: &ThreadShell) -> bool {
    let machine = session.machine(thread.server);
    machine.supports("threadProjectFromScratch")
        && thread.worktree_path.as_ref().is_some_and(|p| !p.is_empty())
        && session
            .project_root(&thread.project_id)
            .is_some_and(|root| is_scratch(machine, &root))
}

fn is_scratch(machine: &Machine, root: &str) -> bool {
    machine
        .scratch_root()
        .is_some_and(|scratch| scratch.trim_end_matches('/') == root.trim_end_matches('/'))
}

/// `turnThreadIntoProject`.
pub fn turn_into_project(session: &mut Session, thread: &ThreadId, cx: &mut Context<Session>) {
    let title = session
        .shell
        .threads
        .get(thread)
        .map(|thread| thread.title.clone())
        .unwrap_or_default();
    let server = session.machine_of_thread(thread).key;
    session.rpc_on(
        server,
        "projects.createFromThread",
        json!({"threadId": thread}),
        cx,
        |_, result, cx| {
            let toast = match result {
                Ok(_) => Toast::new(Kind::Success, t("Project created")).description(title),
                Err(error) => Toast::new(Kind::Error, t("Could not turn thread into a project"))
                    .description(error),
            };
            crate::toast::show(toast, cx);
        },
    );
}

fn notice(text: impl Into<SharedString>, theme: &Theme) -> gpui_kit::Div {
    plain_notice(theme).child(text.into())
}

fn plain_notice(theme: &Theme) -> gpui_kit::Div {
    div()
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.muted_foreground)
}

/// What a thread can move to: its title, and the folder under it.
type Row = (Target, String, Option<String>);

#[derive(Clone, PartialEq)]
enum Target {
    Project(String),
    Scratch,
}

pub struct MoveDialog {
    session: Entity<Session>,
    thread: ThreadId,
    /// `mode="scratch"`: asks only whether the thread goes on without a project.
    scratch: bool,
    search: Entity<InputState>,
    picked: Option<Target>,
    pending: bool,
    error: Option<String>,
    /// Cancel and the primary button.
    stops: [FocusHandle; 2],
    _events: Subscription,
}

impl EventEmitter<Dismissed> for MoveDialog {}

impl MoveDialog {
    pub fn new(
        session: Entity<Session>,
        thread: ThreadId,
        to: Whereto,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (scratch, picked) = match to {
            Whereto::Project(project) => (false, project.map(Target::Project)),
            _ => (true, Some(Target::Scratch)),
        };
        let stops = [cx.focus_handle(), cx.focus_handle()];
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t("Search projects")));
        if scratch {
            window.focus(&stops[0], cx);
        } else {
            search.update(cx, |search, cx| search.focus(window, cx));
        }
        let events = cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        Self {
            session,
            thread,
            scratch,
            search,
            picked,
            pending: false,
            error: None,
            stops,
            _events: events,
        }
    }

    /// The thread's folder, and what it can move to that the search matches.
    fn targets(&self, cx: &App) -> (Option<String>, Vec<Row>) {
        let session = self.session.read(cx);
        let Some(thread) = session.shell.threads.get(&self.thread) else {
            return (None, Vec::new());
        };
        let machine = session.machine(thread.server);
        let query = self.search.read(cx).value().trim().to_lowercase();
        let root = session.project_root(&thread.project_id);
        let mut targets: Vec<_> = session
            .shell
            .projects
            .iter()
            .filter(|project| {
                project.server == thread.server
                    && project.extra.get("archivedAt").is_none_or(Value::is_null)
                    && !is_scratch(machine, &project.workspace_root)
                    && (project.id != thread.project_id || thread.worktree_path.is_some())
                    && (project.title.to_lowercase().contains(&query)
                        || project.workspace_root.to_lowercase().contains(&query))
            })
            .map(|project| {
                (
                    Target::Project(project.id.clone()),
                    project.title.clone(),
                    Some(project.workspace_root.clone()),
                )
            })
            .collect();
        if query.is_empty() && !root.as_ref().is_some_and(|root| is_scratch(machine, root)) {
            targets.push((Target::Scratch, t("No project").into(), None));
        }
        (thread.worktree_path.clone().or(root), targets)
    }

    fn close(&self, cx: &mut Context<Self>) {
        if !self.pending {
            cx.emit(Dismissed);
        }
    }

    fn submit(&mut self, target: Target, cx: &mut Context<Self>) {
        if self.pending {
            return;
        }
        self.pending = true;
        self.error = None;
        cx.notify();
        let target = match target {
            Target::Project(id) => json!({"type": "project", "projectId": id}),
            Target::Scratch => json!({"type": "scratch"}),
        };
        let input = json!({"threadId": self.thread, "target": target});
        let thread = self.thread.clone();
        let this = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            let server = session.machine_of_thread(&thread).key;
            session.rpc_on(
                server,
                "threads.moveWorkspace",
                input,
                cx,
                move |_, result, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.pending = false;
                        match result {
                            Ok(_) => {
                                crate::toast::show(
                                    Toast::new(Kind::Success, t("Thread workspace updated")),
                                    cx,
                                );
                                cx.emit(Dismissed);
                            }
                            Err(error) => this.error = Some(error),
                        }
                        cx.notify();
                    });
                },
            );
        });
    }
}

impl Render for MoveDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let (source, targets) = self.targets(cx);
        let target = self
            .picked
            .clone()
            .filter(|picked| self.scratch || targets.iter().any(|(target, ..)| target == picked));
        let search_focus = gpui_kit::Focusable::focus_handle(self.search.read(cx), cx);
        let search = field(&theme, None)
            .h(dp(32.))
            .w_full()
            .px(dp(11.))
            .gap_2()
            .when(search_focus.is_focused(window), |frame| {
                focus_ring(frame, &theme)
            })
            .child(icon("search", dp(16.), theme.muted_foreground.opacity(0.8)).mx(dp(-2.)))
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.search)
                        .appearance(false)
                        .disabled(self.pending)
                        .px_0()
                        .h(dp(30.)),
                ),
            )
            // Escape clears a search before it closes the dialog.
            .capture_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" && !this.search.read(cx).value().is_empty() {
                        cx.stop_propagation();
                        this.search
                            .update(cx, |search, cx| search.set_value("", window, cx));
                        cx.notify();
                    }
                }),
            );
        let scratch = self.scratch;
        let empty = targets.is_empty();
        let cards = targets
            .into_iter()
            .enumerate()
            .map(|(index, (value, title, root))| {
                let checked = target.as_ref() == Some(&value);
                div()
                    .id(("move-target", index))
                    .flex()
                    .items_center()
                    .gap_3()
                    .p(dp(12.))
                    .rounded(radius())
                    .border_1()
                    .border_color(theme.border)
                    .cursor_pointer()
                    .child(radio(checked, false, &theme))
                    .child(
                        div()
                            .min_w_0()
                            .child(
                                div()
                                    .text_sm()
                                    .line_height(dp(20.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(title),
                            )
                            .children(root.map(|root| {
                                div()
                                    .font_family(crate::prefs::mono_font())
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .text_color(theme.muted_foreground)
                                    .child(root)
                            })),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.pending {
                            this.picked = Some(value.clone());
                            cx.notify();
                        }
                    }))
            });
        let body = div()
            .flex()
            .flex_col()
            .gap_4()
            .text_color(theme.foreground)
            .children(source.filter(|_| !scratch).map(|source| {
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .text_sm()
                    .line_height(dp(20.))
                    .child(
                        div()
                            .font_weight(FontWeight::MEDIUM)
                            .child(t("Current folder")),
                    )
                    .child(
                        div()
                            .font_family(crate::prefs::mono_font())
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(theme.muted_foreground)
                            .child(source),
                    )
            }))
            .when(!empty && !scratch, |body| {
                body.child(div().flex().flex_col().gap_3().children(cards))
            })
            .when(empty && !scratch, |body| {
                body.child(notice(t("No matching projects."), &theme))
            })
            .children(
                self.error
                    .clone()
                    .map(|error| notice(error, &theme).text_color(theme.destructive)),
            );
        let [cancel, submit] = &self.stops;
        let disabled = self.pending || target.is_none();
        let footer = dialog::footer(&theme)
            .child(
                dialog::cancel_button(false, cancel, &theme)
                    .when(self.pending, |button| button.opacity(0.64))
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                dialog::submit_button(
                    false,
                    if self.pending {
                        t("Saving…")
                    } else if scratch {
                        t("Continue")
                    } else {
                        t("Move thread")
                    },
                    disabled,
                    submit,
                    &theme,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(target) = target.clone() {
                        this.submit(target, cx);
                    }
                })),
            );
        let mut stops = vec![cancel.clone()];
        if !scratch {
            stops.insert(0, search_focus);
        }
        if !disabled {
            stops.push(submit.clone());
        }
        let (title, about) = if scratch {
            (
                t("Continue without project"),
                t("This thread will continue in an empty folder. Its conversation stays here."),
            )
        } else {
            (
                t("Move thread to project"),
                t("The conversation stays with the thread. Files stay in their current folder."),
            )
        };
        let close = cx.weak_entity();
        dialog::Frame {
            id: "thread-move-dialog",
            width: 512.,
            title: title.into(),
            description: Some(about.into()),
            header: (!scratch).then(|| search.into_any_element()),
            max_height: Some((f32::from(window.viewport_size().height) * 0.8).min(576.)),
            stops,
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = close.update(cx, |this, cx| this.close(cx));
        })
    }
}

pub struct HandoffDialog {
    session: Entity<Session>,
    thread: ThreadId,
    /// `threadHandoff.options`, while it is asked for or once it answered.
    options: Option<Result<Vec<Value>, String>>,
    machine: Option<String>,
    project: Option<String>,
    project_open: bool,
    /// Clones the project onto the chosen machine first.
    adding: Option<Entity<AddToMachineDialog>>,
    /// Cancel and the primary button.
    stops: [FocusHandle; 2],
}

impl EventEmitter<Dismissed> for HandoffDialog {}

/// A project on another machine that a thread can move to.
struct Destination {
    id: String,
    title: String,
    folder: String,
}

/// The machine can take the thread, perhaps after a project is chosen on it.
fn movable(option: &Value) -> bool {
    option["reason"].is_null() || option["projectSelectionRequired"] == true
}

impl HandoffDialog {
    pub fn new(
        session: Entity<Session>,
        thread: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let stops = [cx.focus_handle(), cx.focus_handle()];
        window.focus(&stops[0], cx);
        let input = json!({"threadId": thread});
        let asked = thread.clone();
        let this = cx.weak_entity();
        session.update(cx, |session, cx| {
            let server = session.machine_of_thread(&asked).key;
            session.rpc_on(
                server,
                "threadHandoff.options",
                input,
                cx,
                move |_, result, cx| {
                    let _ = this.update(cx, |this: &mut Self, cx| {
                        this.options = Some(result.map(|answer| {
                            answer["options"].as_array().cloned().unwrap_or_default()
                        }));
                        cx.notify();
                    });
                },
            );
        });
        Self {
            session,
            thread,
            options: None,
            machine: None,
            project: None,
            project_open: false,
            adding: None,
            stops,
        }
    }

    /// `defaultHandoffTarget`: the picked machine, else the only one that can take the thread.
    fn chosen(&self) -> Option<&Value> {
        let options = self.options.as_ref()?.as_ref().ok()?;
        let mut able = options.iter().filter(|option| movable(option));
        match &self.machine {
            Some(machine) => able.find(|o| o["environmentId"].as_str() == Some(machine)),
            None => able.next().filter(|_| able.next().is_none()),
        }
    }

    /// The projects the thread can go to there, when the move needs one named: those the server
    /// offers, then the others this app knows on that machine (`useHandoffProject`).
    fn candidates(&self, cx: &App) -> Vec<Destination> {
        let Some(chosen) = self
            .chosen()
            .filter(|it| it["projectSelectionRequired"] == true)
        else {
            return Vec::new();
        };
        let session = self.session.read(cx);
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let offered = chosen["projectChoices"].as_array().into_iter().flatten();
        let mut found: Vec<Destination> = offered
            .map(|choice| Destination {
                id: text(&choice["id"]),
                title: text(&choice["title"]),
                folder: text(&choice["workspaceRoot"]),
            })
            .collect();
        let machine = session.machine_by_id(chosen["environmentId"].as_str().unwrap_or_default());
        for project in &session.shell.projects {
            let there = machine.is_some_and(|machine| machine.key == project.server);
            if there && !found.iter().any(|known| known.id == project.id) {
                found.push(Destination {
                    id: project.id.clone(),
                    title: project.title.clone(),
                    folder: project.workspace_root.clone(),
                });
            }
        }
        found
    }

    /// The picked project, else the only one there of the same repository.
    fn destination(&self, cx: &App) -> Option<Destination> {
        let candidates = self.candidates(cx);
        let id = match &self.project {
            Some(id) => id.clone(),
            None if self.chosen()?["projectChoices"].is_array() => return None,
            None => {
                let session = self.session.read(cx);
                let from = &session.shell.threads.get(&self.thread)?.project_id;
                let projects = &session.shell.projects;
                let source = projects.iter().find(|project| project.id == *from)?;
                let mut same = projects.iter().filter(|project| {
                    crate::project_groups::same_repository(project, source)
                        && candidates.iter().any(|known| known.id == project.id)
                });
                let only = same.next()?;
                if same.next().is_some() {
                    return None;
                }
                only.id.clone()
            }
        };
        candidates.into_iter().find(|known| known.id == id)
    }

    /// The thread's project, when the chosen machine needs one and can clone it.
    fn clonable(&self, cx: &App) -> Option<(ProjectShell, ServerKey)> {
        let chosen = self.chosen()?;
        if chosen["projectSelectionRequired"] != true || self.destination(cx).is_some() {
            return None;
        }
        let session = self.session.read(cx);
        let from = &session.shell.threads.get(&self.thread)?.project_id;
        let project = session.shell.projects.iter().find(|p| p.id == *from)?;
        let there = session
            .machine_by_id(chosen["environmentId"].as_str()?)?
            .key;
        let able = crate::add_to_machine::targets(session, project, cx).contains(&there);
        able.then(|| (project.clone(), there))
    }

    /// Moves the thread, after its project was cloned there when that is needed.
    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((project, there)) = self.clonable(cx) else {
            return self.start(None, cx);
        };
        let session = self.session.clone();
        let dialog = cx
            .new(|cx| AddToMachineDialog::new(session, project, Some(there), window, cx).waiting());
        cx.subscribe_in(&dialog, window, |this, _, _: &Dismissed, window, cx| {
            this.adding = None;
            window.focus(&this.stops[1], cx);
            cx.notify();
        })
        .detach();
        cx.subscribe(&dialog, |this, _, Cloned(project), cx| {
            this.start(Some(project.clone()), cx);
        })
        .detach();
        self.adding = Some(dialog);
        cx.notify();
    }

    /// The move outlasts the dialog: the thread's own notice shows how it goes.
    fn start(&mut self, cloned: Option<ProjectId>, cx: &mut Context<Self>) {
        let Some(chosen) = self.chosen() else {
            return;
        };
        let mut input = json!({
            "threadId": self.thread,
            "environmentId": chosen["environmentId"],
        });
        if chosen["projectSelectionRequired"] == true {
            let project = cloned.or_else(|| Some(self.destination(cx)?.id));
            let Some(project) = project else {
                return;
            };
            input["projectId"] = json!(project);
        }
        let failure = tr!(
            "Could not move the thread to {machine}",
            machine = chosen["label"].as_str().unwrap_or_default()
        );
        let thread = self.thread.clone();
        self.session.update(cx, |session, cx| {
            let server = session.machine_of_thread(&thread).key;
            session.rpc_on(
                server,
                "threadHandoff.start",
                input,
                cx,
                move |_, result, cx| {
                    if let Err(error) = result {
                        crate::toast::show(Toast::new(Kind::Error, failure).description(error), cx);
                    }
                },
            );
        });
        cx.emit(Dismissed);
    }

    fn machines(&self, options: &[Value], theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let chosen = self.chosen().map(|option| &option["environmentId"]);
        let rows = options.iter().enumerate().map(|(index, option)| {
            let able = movable(option);
            let ink = if able {
                theme.foreground
            } else {
                theme.muted_foreground
            };
            let id = option["environmentId"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            let glyph = (self.session.read(cx).machine_by_id(&id))
                .map_or("server", |machine| machine.icon());
            div()
                .id(("handoff-machine", index))
                .flex()
                .items_start()
                .gap(dp(10.))
                .text_sm()
                .line_height(dp(20.))
                .text_color(ink)
                .child(
                    radio(chosen == Some(&option["environmentId"]), false, theme)
                        .mt(dp(2.))
                        .when(!able, |radio| radio.opacity(0.64)),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .gap(dp(2.))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(dp(6.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(icon(glyph, dp(14.), ink))
                                .child(div().truncate().child(
                                    option["label"].as_str().unwrap_or_default().to_owned(),
                                )),
                        )
                        .children(option["reason"].as_str().map(|reason| {
                            div()
                                .text_xs()
                                .line_height(dp(16.))
                                .text_color(theme.muted_foreground)
                                .child(reason.to_owned())
                        })),
                )
                .when(able, |row| {
                    row.cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.machine = Some(id.clone());
                            this.project = None;
                            cx.notify();
                        }))
                })
        });
        div()
            .flex()
            .flex_col()
            .gap_3()
            .children(rows)
            .into_any_element()
    }

    /// The project on the chosen machine, when the move needs one named.
    fn project_picker(&self, theme: &Theme, cx: &Context<Self>) -> Option<AnyElement> {
        let candidates = self.candidates(cx);
        if candidates.is_empty() {
            return None;
        }
        let picked = self.destination(cx);
        let label = match &picked {
            Some(project) => project.title.clone(),
            None => t("Choose a project").to_owned(),
        };
        let rows = candidates.into_iter().enumerate().map(|(index, project)| {
            let selected = picked
                .as_ref()
                .is_some_and(|picked| picked.id == project.id);
            let label = format!("{} · {}", project.title, project.folder);
            let row = menu_item(
                ("handoff-project", index),
                None,
                label.clone(),
                selected,
                false,
                theme,
            );
            crate::menu::reachable(row, label, theme.accent)
                .when(selected, |row| row.bg(fade(theme.foreground, 0.08)))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.project = Some(project.id.clone());
                    this.project_open = false;
                    cx.notify();
                }))
        });
        let popup = self.project_open.then(|| {
            deferred(
                div().absolute().top(dp(32.)).left_0().child(
                    crate::menu::surface(theme)
                        .id("handoff-projects")
                        .min_w(dp(462.))
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.project_open = false;
                            cx.notify();
                        }))
                        .children(rows),
                ),
            )
            .with_priority(1)
        });
        Some(
            // The web's select ends in a hidden input, which the panel spaces from it.
            div()
                .relative()
                .mb_4()
                .child(
                    select_trigger("handoff-project-trigger", None, label, 462., theme)
                        .when(picked.is_none(), |trigger| {
                            trigger.text_color(theme.muted_foreground)
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.project_open = !this.project_open;
                            cx.notify();
                        })),
                )
                .children(popup)
                .into_any_element(),
        )
    }
}

impl Render for HandoffDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let state = match &self.options {
            None => plain_notice(&theme)
                .flex()
                .items_center()
                .gap_2()
                .child(icon("loader-circle", dp(14.), theme.muted_foreground))
                .child(t("Asking linked machines…"))
                .into_any_element(),
            Some(Err(error)) => notice(error.clone(), &theme)
                .text_color(theme.destructive)
                .into_any_element(),
            Some(Ok(options)) if options.is_empty() => plain_notice(&theme)
                .flex()
                .gap_1()
                .child(t("This machine has no linked machines."))
                .child(
                    div()
                        .id("handoff-link-machine")
                        .underline()
                        .cursor_pointer()
                        .child(t("Link one in Settings"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            cx.emit(Dismissed);
                            this.session.update(cx, |_, cx| {
                                cx.emit(crate::session::OpenSettings("/settings/connections"));
                            });
                        })),
                )
                .into_any_element(),
            Some(Ok(options)) => self.machines(options, &theme, cx),
        };
        let body = div()
            .flex()
            .flex_col()
            .gap_4()
            .child(state)
            .children(self.project_picker(&theme, cx));
        let chosen = self.chosen();
        let clones = self.clonable(cx).is_some();
        let label = match chosen {
            Some(_) if clones => t("Add project and move").to_owned(),
            Some(chosen) => tr!(
                "Move to {machine}",
                machine = chosen["label"].as_str().unwrap_or_default()
            ),
            None => t("Move thread").to_owned(),
        };
        let disabled = chosen.is_none_or(|chosen| {
            chosen["projectSelectionRequired"] == true && !clones && self.destination(cx).is_none()
        });
        let [cancel, submit] = &self.stops;
        let footer = dialog::footer(&theme)
            .child(
                dialog::cancel_button(true, cancel, &theme)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Dismissed))),
            )
            .child(
                dialog::submit_button(true, label, disabled, submit, &theme)
                    .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
            );
        let mut stops = vec![cancel.clone()];
        if !disabled {
            stops.push(submit.clone());
        }
        let close = cx.weak_entity();
        let frame = dialog::Frame {
            id: "thread-handoff-dialog",
            width: 512.,
            title: t("Continue on another machine").into(),
            description: Some(t("The thread moves with its conversation and its code, including commits you have not pushed and uncommitted changes. This copy becomes read-only.").into()),
            stops,
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = close.update(cx, |_, cx| cx.emit(Dismissed));
        });
        div()
            .absolute()
            .inset_0()
            .child(frame)
            .children(self.adding.clone())
    }
}
