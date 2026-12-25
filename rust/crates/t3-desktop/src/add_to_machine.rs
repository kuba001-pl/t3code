//! "Add to another machine" (`AddProjectToMachineDialog.tsx`): clones a project onto another
//! connected machine, with the local files git ignores.

use std::collections::BTreeMap;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Div, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Subscription, Task, Window, deferred, div, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ProjectId;
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey};

use crate::clone_url::{self, Protocol};
use crate::dialog::{self, Dismissed};
use crate::i18n::t;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::project_groups;
use crate::session::Session;
use crate::settings::bytes_text;
use crate::settings::pages::pairing_link::checkbox;
use crate::settings::widgets::{field, focus_ring, select_trigger, shadow_xs};
use crate::theme::Theme;
use crate::ui::{icon, middle_truncate, theme};

/// `COPYABLE_FILE_MAX_BYTES`: a server cuts a longer read short.
const FILE_LIMIT: u64 = 1024 * 1024;
/// `COPIED_FILES_MAX_COUNT`.
const COUNT_LIMIT: usize = 200;
const SEARCH_DELAY: std::time::Duration = std::time::Duration::from_millis(120);

/// `useAddProjectTargets`: connected machines without the project, which can clone it.
pub fn targets(session: &Session, project: &ProjectShell, cx: &App) -> Vec<ServerKey> {
    if project_groups::remote(project).is_none() {
        return Vec::new();
    }
    let has = project_groups::on_machines(session, project, cx);
    let mut machines: Vec<_> = (session.connected_machines().into_iter())
        .filter(|machine| machine.supports("projectCloneTracking"))
        .filter(|machine| machine.may("source-control:write"))
        .filter(|machine| !has.iter().any(|(key, _)| *key == machine.key))
        .collect();
    machines
        .sort_by_cached_key(|machine| (!machine.saved.pinned, machine.saved.label.to_lowercase()));
    machines.into_iter().map(|machine| machine.key).collect()
}

/// `isDefaultCopiedFile`: the ignored files people almost always want on a new machine.
fn is_default(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(name, ".env" | ".envrc" | ".dev.vars")
        || name
            .strip_prefix(".env.")
            .is_some_and(|rest| !rest.is_empty())
}

struct Listing {
    files: Vec<(String, u64)>,
    truncated: bool,
}

impl Listing {
    fn read(answer: &Value) -> Self {
        let files = answer["files"].as_array().into_iter().flatten();
        Self {
            files: files
                .filter_map(|file| {
                    Some((
                        file["path"].as_str()?.to_owned(),
                        file["byteLength"].as_u64()?,
                    ))
                })
                .collect(),
            truncated: answer["truncated"] == true,
        }
    }
}

pub struct AddToMachineDialog {
    session: Entity<Session>,
    project: ProjectShell,
    /// The remote it was cloned from, without a login.
    remote: String,
    target: Option<ServerKey>,
    /// Only `target` will do: [`Cloned`] comes once the project is ready there (`onReady`).
    waits: bool,
    targets_open: bool,
    protocol: Option<Protocol>,
    path: Entity<InputState>,
    /// The folder was typed, so another machine does not change it.
    path_typed: bool,
    search: Entity<InputState>,
    /// Every ignored file, once listed; `None` with `lists` while it is asked for.
    all: Option<Result<Listing, String>>,
    found: Option<Listing>,
    lists: bool,
    searches: bool,
    looking: Option<Task<()>>,
    /// Path and size of the files to copy.
    picked: BTreeMap<String, u64>,
    busy: bool,
    error: Option<SharedString>,
    /// Holds the focus until Tab moves it to a control.
    start: FocusHandle,
    stops: [FocusHandle; 2],
    _subscriptions: [Subscription; 2],
}

impl EventEmitter<Dismissed> for AddToMachineDialog {}

/// The project a waiting dialog cloned.
pub struct Cloned(pub ProjectId);

impl EventEmitter<Cloned> for AddToMachineDialog {}

impl AddToMachineDialog {
    pub fn new(
        session: Entity<Session>,
        project: ProjectShell,
        target: Option<ServerKey>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let remote = project_groups::remote(&project).unwrap_or_default();
        let remote = clone_url::without_credentials(remote);
        let path = cx.new(|cx| InputState::new(window, cx));
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder(t("Search ignored files")));
        let subscriptions = [
            cx.subscribe(&path, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.error = None;
                    cx.notify();
                }
            }),
            cx.subscribe(&search, |this: &mut Self, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.look(cx);
                }
            }),
        ];
        let source = session.read(cx).machine(project.server);
        let lists = source.supports("ignoredFileListing");
        let mut this = Self {
            protocol: clone_url::protocol(&remote),
            lists,
            searches: lists && source.supports("ignoredFileSearch"),
            session,
            project,
            remote,
            target,
            waits: false,
            targets_open: false,
            path,
            path_typed: false,
            search,
            all: None,
            found: None,
            looking: None,
            picked: BTreeMap::new(),
            busy: false,
            error: None,
            start: cx.focus_handle(),
            stops: [cx.focus_handle(), cx.focus_handle()],
            _subscriptions: subscriptions,
        };
        window.focus(&this.start, cx);
        this.suggest(window, cx);
        if lists {
            this.list(cx);
        }
        this
    }

    pub fn waiting(mut self) -> Self {
        self.waits = true;
        self
    }

    fn targets(&self, cx: &App) -> Vec<ServerKey> {
        let mut targets = targets(self.session.read(cx), &self.project, cx);
        targets.retain(|key| !self.waits || self.target == Some(*key));
        targets
    }

    fn target(&self, cx: &App) -> Option<ServerKey> {
        let targets = self.targets(cx);
        let picked = self.target.filter(|key| targets.contains(key));
        let session = self.session.read(cx);
        let label = |key: &ServerKey| session.machine(*key).saved.label.to_lowercase();
        picked.or_else(|| targets.into_iter().min_by_key(label))
    }

    /// Fills in the clone's usual folder on the chosen machine.
    fn suggest(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.target(cx).filter(|_| !self.path_typed) else {
            return;
        };
        let machine = self.session.read(cx).machine(target);
        let base = machine.add_project_base_directory.as_deref();
        let base = crate::add_project::initial_query(base);
        let ghq = machine.server_settings["ghqCloneLayout"] == true;
        let folder = clone_url::directory(&self.remote, ghq, &self.remote);
        self.path.update(cx, |input, cx| {
            input.set_value(format!("{base}{folder}"), window, cx);
        });
    }

    fn list(&mut self, cx: &mut Context<Self>) {
        let answer = self.ask(None, cx);
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                let listing = answer.map(|answer| Listing::read(&answer));
                if let Ok(listing) = &listing {
                    this.picked = (listing.files.iter())
                        .filter(|(path, size)| *size <= FILE_LIMIT && is_default(path))
                        .cloned()
                        .collect();
                }
                this.all = Some(listing);
                cx.notify();
            });
        })
        .detach();
    }

    fn ask(
        &self,
        query: Option<&str>,
        cx: &App,
    ) -> impl Future<Output = Result<Value, String>> + use<> {
        let mut input = json!({ "cwd": self.project.workspace_root });
        if let Some(query) = query {
            input["query"] = json!(query);
        }
        let method = "projects.listIgnoredFiles";
        (self.session.read(cx)).send_request(self.project.server, method, input)
    }

    /// Searches past what the first list holds, a moment after the last key.
    fn look(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_owned();
        if query.is_empty() {
            (self.found, self.looking) = (None, None);
            cx.notify();
            return;
        }
        self.looking = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_DELAY).await;
            let Ok(answer) = this.update(cx, |this, cx| this.ask(Some(&query), cx)) else {
                return;
            };
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.found = answer.ok().map(|answer| Listing::read(&answer));
                cx.notify();
            });
        }));
    }

    fn remote_url(&self) -> String {
        let swapped = self
            .protocol
            .and_then(|protocol| clone_url::for_protocol(&self.remote, protocol));
        swapped.unwrap_or_else(|| self.remote.clone())
    }

    /// The target is there, and the files to copy by default are known.
    fn ready(&self, cx: &App) -> bool {
        !self.busy && self.target(cx).is_some() && !(self.lists && self.all.is_none())
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let Some(target) = self.target(cx).filter(|_| self.ready(cx)) else {
            return;
        };
        let destination = self.path.read(cx).value().trim().to_owned();
        if destination.is_empty() {
            self.error = Some(t("Choose a folder on the other machine.").into());
            cx.notify();
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let request = crate::session::clones::AddToMachine {
            source: self.project.clone(),
            target,
            remote: self.remote_url(),
            destination,
            files: self.picked.keys().cloned().collect(),
            waits: self.waits,
        };
        let dialog = cx.weak_entity();
        self.session.update(cx, |session, cx| {
            session.add_to_machine(request, cx, move |_, result, cx| {
                let _ = dialog.update(cx, |this: &mut Self, cx| {
                    this.busy = false;
                    match result {
                        Ok(project) if this.waits => cx.emit(Cloned(project)),
                        Ok(_) => cx.emit(Dismissed),
                        Err(error) => this.error = Some(error.into()),
                    }
                    cx.notify();
                });
            });
        });
    }

    fn place(glyph: &'static str, name: String, theme: &Theme) -> Div {
        div()
            .flex()
            .min_w_0()
            .items_center()
            .gap(dp(6.))
            .text_sm()
            .line_height(dp(20.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .child(icon(glyph, dp(14.), theme.foreground))
            .child(div().min_w_0().truncate().child(name))
    }

    /// From this machine, over git, to that one.
    fn route(&self, target: Option<ServerKey>, theme: &Theme, cx: &Context<Self>) -> Div {
        let session = self.session.read(cx);
        let source = session.machine(self.project.server);
        let muted = theme.muted_foreground;
        let path = |path: String| {
            div()
                .flex()
                .min_w_0()
                .font_family(mono_font())
                .text_xs()
                .line_height(dp(16.))
                .text_color(muted)
                .child(middle_truncate(path))
        };
        let end = |place: AnyElement, folder: String| {
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .flex_col()
                .gap_1()
                .child(place)
                .child(path(folder))
        };
        let files = match self.picked.len() {
            0 => t("no files").to_owned(),
            count => tr!("+ {count} files", count),
        };
        let middle = div()
            .flex()
            .flex_none()
            .w(dp(112.))
            .flex_col()
            .items_center()
            .gap(dp(2.))
            .text_xs()
            .line_height(dp(16.))
            .text_color(muted)
            .child("git clone")
            .child(
                div()
                    .flex()
                    .w_full()
                    .items_center()
                    .child(div().h(px(1.)).flex_1().bg(theme.border))
                    .child(div().ml(dp(-4.)).child(icon("arrow-right", dp(14.), muted))),
            )
            .child(files);
        let targets = self.targets(cx);
        let there = match target.map(|key| session.machine(key)) {
            None => {
                Self::place("server", t("No machine available").into(), theme).into_any_element()
            }
            Some(machine) if targets.len() < 2 => {
                Self::place(machine.icon(), machine.saved.label.clone(), theme).into_any_element()
            }
            Some(machine) => {
                let lead = icon(machine.icon(), dp(14.), theme.muted_foreground);
                let label = machine.saved.label.clone();
                let rows = targets.iter().map(|key| {
                    let (key, machine) = (*key, session.machine(*key));
                    crate::menu::radio(
                        ("add-to-machine", key),
                        Some(
                            icon(machine.icon(), dp(12.), theme.muted_foreground)
                                .into_any_element(),
                        ),
                        machine.saved.label.clone(),
                        target == Some(key),
                        theme,
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.target = Some(key);
                        this.targets_open = false;
                        this.error = None;
                        this.suggest(window, cx);
                        cx.notify();
                    }))
                });
                let menu = self.targets_open.then(|| {
                    let menu = crate::menu::surface(theme)
                        .id("add-to-machines")
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.targets_open = false;
                            cx.notify();
                        }))
                        .children(rows);
                    deferred(div().absolute().top(dp(32.)).left_0().w_full().child(menu))
                        .with_priority(1)
                });
                let trigger = "add-to-machine-trigger";
                div()
                    .relative()
                    .child(
                        select_trigger(trigger, Some(lead.into_any_element()), label, 0., theme)
                            .w_full()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.targets_open = !this.targets_open;
                                cx.notify();
                            })),
                    )
                    .children(menu)
                    .into_any_element()
            }
        };
        let here = Self::place(source.icon(), source.saved.label.clone(), theme);
        let destination = self.path.read(cx).value().to_string();
        div()
            .flex()
            .items_center()
            .gap_3()
            .child(end(
                here.into_any_element(),
                self.project.workspace_root.clone(),
            ))
            .child(middle)
            .child(end(there, destination))
    }

    fn protocols(&self, theme: &Theme, cx: &Context<Self>) -> Option<Div> {
        let both = [Protocol::Ssh, Protocol::Https]
            .iter()
            .all(|protocol| clone_url::for_protocol(&self.remote, *protocol).is_some());
        let hover = theme.accent;
        let toggle = |protocol, id, label| {
            let on = self.protocol == Some(protocol);
            div()
                .id(id)
                .flex()
                .items_center()
                .h(dp(24.))
                .px(dp(11.))
                .rounded(dp(6.))
                .text_sm()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if on {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .when(on, |toggle| {
                    toggle
                        .bg(crate::diff::header::segmented_active(theme))
                        .shadow(shadow_xs(theme))
                })
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.protocol = Some(protocol);
                    this.error = None;
                    cx.notify();
                }))
                .child(label)
        };
        both.then(|| {
            div().flex().child(
                div()
                    .flex()
                    .gap(dp(2.))
                    .p(dp(2.))
                    .rounded(dp(8.))
                    .bg(crate::diff::header::segmented_track(theme))
                    .child(toggle(Protocol::Ssh, "clone-over-ssh", "SSH"))
                    .child(toggle(Protocol::Https, "clone-over-https", "HTTPS")),
            )
        })
    }

    /// "Copy ignored files": the picked count, the search, the list and what is left out.
    fn files(&self, theme: &Theme, window: &Window, cx: &Context<Self>) -> Div {
        let muted = theme.muted_foreground;
        let note = |text: String| {
            div()
                .text_xs()
                .line_height(dp(16.))
                .text_color(muted)
                .child(text)
        };
        let all = self.all.as_ref().and_then(|all| all.as_ref().ok());
        let typed = !self.search.read(cx).value().trim().is_empty();
        let shown = if typed { self.found.as_ref() } else { all };
        let files = shown.map_or(&[][..], |listing| &listing.files);
        let copyable = files.iter().filter(|(_, size)| *size <= FILE_LIMIT);
        let whole = copyable
            .clone()
            .all(|(path, _)| self.picked.contains_key(path));
        let full = self.picked.len() >= COUNT_LIMIT;
        let size: u64 = self.picked.values().sum();
        let total = all.map_or(0, |all| all.files.len());
        let mut count = tr!("{selected} of {total}", selected = self.picked.len(), total);
        if size > 0 {
            count.push_str(&format!(" · {}", bytes_text(size as f64)));
        }
        let hover = theme.accent;
        let every: Vec<(String, u64)> = copyable.clone().cloned().collect();
        let toggle_all = div()
            .id("ignored-files-all")
            .flex()
            .items_center()
            .h(dp(24.))
            .px(dp(8.))
            .rounded(dp(6.))
            .text_xs()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .child(if whole {
                crate::i18n::meaning(0x9af8_c46d_1137_0074, "None")
            } else {
                crate::i18n::meaning(0xcbc3_14e7_7b79_f760, "All")
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                for (path, size) in &every {
                    if whole {
                        this.picked.remove(path);
                    } else if this.picked.len() < COUNT_LIMIT {
                        this.picked.insert(path.clone(), *size);
                    }
                }
                cx.notify();
            }));
        let head = div()
            .flex()
            .items_center()
            .gap_2()
            .child(label(t("Copy ignored files"), theme).flex_1())
            .when(copyable.clone().next().is_some(), |head| {
                head.child(note(count)).child(toggle_all)
            });
        let searchable = self.searches && (typed || all.is_some_and(|all| all.truncated));
        let search = searchable.then(|| boxed(&self.search, false, theme, window, cx));
        let error = self.all.as_ref().and_then(|all| all.as_ref().err());
        let list = if let Some(error) = error {
            note(error.clone())
                .text_color(theme.destructive)
                .into_any_element()
        } else if files.is_empty() {
            let text = match (shown.is_some(), typed) {
                (false, _) => t("Finding ignored files…"),
                (true, true) => t("No ignored files match."),
                (true, false) => t("No ignored files to copy."),
            };
            note(text.to_owned()).into_any_element()
        } else {
            let last = files.len() - 1;
            let rows = files.iter().enumerate().map(|(index, (path, size))| {
                let on = self.picked.contains_key(path);
                let large = *size > FILE_LIMIT;
                let off = large || (full && !on);
                let (file, bytes) = (path.clone(), *size);
                div()
                    .id(("ignored-file", index))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap_2()
                    .px(dp(10.))
                    .py(dp(6.))
                    .when(index < last, |row| {
                        row.border_b_1().border_color(theme.border)
                    })
                    .when(off, |row| row.opacity(0.64))
                    .when(!off, |row| {
                        row.cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.picked.remove(&file).is_none() {
                                    this.picked.insert(file.clone(), bytes);
                                }
                                cx.notify();
                            }))
                    })
                    .child(checkbox(on, false, theme))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(mono_font())
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(theme.foreground)
                            .child(path.clone()),
                    )
                    .child(note(if large {
                        t("Over 1 MB").into()
                    } else {
                        bytes_text(*size as f64)
                    }))
            });
            div()
                .id("ignored-files")
                .flex()
                .flex_col()
                .max_h(dp(208.))
                .overflow_y_scroll()
                .rounded(dp(6.))
                .border_1()
                .border_color(theme.border)
                .children(rows)
                .into_any_element()
        };
        let cut = shown.filter(|listing| listing.truncated).map(|listing| {
            note(if self.searches {
                tr!(
                    "Showing the first {count} files. Search to find the rest.",
                    count = listing.files.len()
                )
            } else {
                tr!(
                    "Showing the first {count} files.",
                    count = listing.files.len()
                )
            })
        });
        stack()
            .child(head)
            .children(search)
            .child(list)
            .children(cut)
            .child(note(
                t("Files are copied after the clone finishes. Folders git ignores whole, like node_modules, are left out.").into(),
            ))
    }
}

fn stack() -> Div {
    div().flex().flex_col().gap(dp(6.))
}

fn label(text: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .text_sm()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .child(text.into())
}

/// `Input`, 32 px high, or 28 px small.
fn boxed(input: &Entity<InputState>, tall: bool, theme: &Theme, window: &Window, cx: &App) -> Div {
    let height = if tall { 32. } else { 28. };
    let focused = input.focus_handle(cx).is_focused(window);
    field(theme, None)
        .w_full()
        .h(dp(height))
        .when(tall, |frame| frame.px(dp(11.)))
        .when(focused, |frame| focus_ring(frame, theme))
        .child(
            div().flex_1().min_w_0().child(
                Input::new(input)
                    .appearance(false)
                    .px_0()
                    .h(px(height - 2.)),
            ),
        )
}

impl Render for AddToMachineDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let target = self.target(cx);
        let there = target.map(|key| self.session.read(cx).machine(key).saved.label.clone());
        let folder = match &there {
            Some(machine) => tr!("Folder on {machine}", machine),
            None => t("Folder on the other machine").into(),
        };
        let body = div()
            .track_focus(&self.start)
            .flex()
            .flex_col()
            .gap_4()
            .child(self.route(target, &theme, cx))
            .child(
                stack()
                    .child(label(t("Clone over"), &theme))
                    .children(self.protocols(&theme, cx))
                    .child(
                        div()
                            .truncate()
                            .font_family(mono_font())
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(theme.muted_foreground)
                            .child(self.remote_url()),
                    ),
            )
            .child(
                stack().child(label(folder, &theme)).child(
                    div()
                        .on_key_down(cx.listener(|this, event: &gpui_kit::KeyDownEvent, _, cx| {
                            this.path_typed = true;
                            if event.keystroke.key == "enter" {
                                this.submit(cx);
                            }
                        }))
                        .child(boxed(&self.path, true, &theme, window, cx)),
                ),
            )
            .when(self.lists, |body| {
                body.child(self.files(&theme, window, cx))
            })
            .children(self.error.clone().map(|error| {
                div()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.destructive)
                    .child(error)
            }));
        let ready = self.ready(cx);
        let action = match there {
            _ if self.busy => t("Starting…").to_owned(),
            Some(machine) => tr!("Clone to {machine}", machine),
            None => t("Clone to machine").into(),
        };
        let [cancel, submit] = &self.stops;
        let footer = dialog::footer(&theme)
            .child(
                dialog::cancel_button(false, cancel, &theme)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Dismissed))),
            )
            .child(
                dialog::submit_button(false, action, !ready, submit, &theme)
                    .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
            );
        let mut stops = vec![
            self.start.clone(),
            self.path.focus_handle(cx),
            cancel.clone(),
        ];
        if ready {
            stops.push(submit.clone());
        }
        let name = project_groups::display_name(&self.project);
        let close = cx.weak_entity();
        dialog::Frame {
            id: "add-to-machine-dialog",
            width: 576.,
            title: t("Add to another machine").into(),
            description: Some(
                tr!(
                    "Clone {} and bring the local files git does not track.",
                    _ = name
                )
                .into(),
            ),
            stops,
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = close.update(cx, |this, cx| {
                if std::mem::take(&mut this.targets_open) {
                    cx.notify();
                } else {
                    cx.emit(Dismissed);
                }
            });
        })
    }
}
