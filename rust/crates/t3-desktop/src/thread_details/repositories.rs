//! The other repositories a thread works in (`ThreadRepositorySections.tsx`): the tracked ones it
//! changed or the user added, or the worktrees in its task folder, each with its git actions.

use std::collections::HashMap;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, FontWeight, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Task, div, relative,
};
use serde_json::{Value, json};
use t3_client::StreamEvent;
use t3_client::t3_protocol::shell::ServerKey;

use super::git_logic::Status;
use super::{Menu, ThreadDetails, rows};
use crate::branch_toolbar::VcsStatus;
use crate::bridge;
use crate::diff::view::{addition_foreground, compact_count, deletion_foreground};
use crate::i18n::t;
use crate::menu;
use crate::prefs::dp;
use crate::session::Selection;
use crate::theme::Theme;
use crate::toast::{Kind, Toast};
use crate::ui::icon;

/// `THREAD_REPOSITORY_SECTIONS_VISIBLE`.
const VISIBLE: usize = 4;

/// `PinnedThreadRepository`.
#[derive(Clone)]
struct Repository {
    path: String,
    name: String,
}

impl Repository {
    /// The Git repositories among `listFolders`' answer.
    fn read(folders: &Value) -> Vec<Self> {
        (folders["folders"].as_array().into_iter().flatten())
            .filter(|folder| folder["state"] == "git")
            .filter_map(|folder| {
                Some(Self {
                    path: folder["path"].as_str()?.to_owned(),
                    name: folder["name"].as_str()?.to_owned(),
                })
            })
            .collect()
    }
}

/// `ThreadRepositorySection`.
struct Section {
    /// The repository's path.
    key: String,
    name: String,
    folder: String,
    pinned: bool,
}

struct Follow {
    /// With the remote half, which the unfolded repository's actions need.
    remote: bool,
    status: VcsStatus,
    error: Option<String>,
    _task: Task<()>,
}

#[derive(Default)]
pub(super) struct Repositories {
    follows: HashMap<String, Follow>,
    /// The machine `follows` read from.
    machine: Option<ServerKey>,
    /// Kept until the app quits, as the web keeps them until a reload.
    pins: HashMap<Selection, Vec<Repository>>,
    show_all: bool,
    /// The unfolded repository's key and folder.
    unfolded: Option<(String, String)>,
    /// `workspace.taskFolder` of the worktree it was asked for.
    task_folder: Option<(ServerKey, String, Value)>,
    /// `workspace.listFolders`, read each time the menu opens.
    folders: Option<Result<Vec<Repository>, String>>,
    adding: Option<String>,
}

impl Repositories {
    pub fn fold(&mut self) {
        self.show_all = false;
        self.unfolded = None;
    }

    pub fn unfollow(&mut self) {
        self.follows.clear();
    }

    pub fn status(&self, folder: &str) -> Option<&VcsStatus> {
        self.follows.get(folder).map(|follow| &follow.status)
    }

    /// The folder whose git actions show.
    pub fn unfolded(&self) -> Option<String> {
        self.unfolded.as_ref().map(|(_, folder)| folder.clone())
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn is_inside(folder: &str, root: &str) -> bool {
    let [folder, root] = [folder, root].map(|path| path.replace('\\', "/"));
    let rest = folder.strip_prefix(root.trim_end_matches('/'));
    rest.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `threadChangedRepositories`: the last changed one first, then by name.
fn changed(scopes: &[Value], checkpoints: &[Value]) -> Vec<Section> {
    let last_change = |scope: &Value| {
        (checkpoints.iter())
            .filter(|checkpoint| checkpoint["scopeId"] == scope["id"])
            .filter(|checkpoint| !checkpoint["runId"].is_null())
            .filter_map(|checkpoint| checkpoint["ordinalWithinScope"].as_i64())
            .max()
    };
    let mut found: Vec<_> = (scopes.iter())
        .filter_map(|scope| {
            let folder = text(&scope["cwd"]);
            let base = folder.rsplit(['/', '\\']).next().unwrap_or(&folder);
            let section = Section {
                key: scope["repositoryPath"].as_str()?.to_owned(),
                name: scope["label"].as_str().unwrap_or(base).to_owned(),
                folder,
                pinned: false,
            };
            Some((last_change(scope), section))
        })
        .collect();
    found.sort_by(|(left_change, left), (right_change, right)| {
        (right_change.cmp(left_change))
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.key.cmp(&right.key))
    });
    found.into_iter().map(|(_, section)| section).collect()
}

/// `taskFolderSections`: every worktree, changed ones first, then changed repositories inside one.
fn of_task_folder(task: &Value, changed: Vec<Section>) -> Vec<Section> {
    let repositories: Vec<&Value> = task["repositories"]
        .as_array()
        .into_iter()
        .flatten()
        .collect();
    let (own, others): (Vec<_>, Vec<_>) = (changed.into_iter()).partition(|section| {
        repositories
            .iter()
            .any(|r| r["repositoryPath"] == section.key)
    });
    let mut ordered = repositories;
    ordered.sort_by_key(|repository| {
        let at = own
            .iter()
            .position(|section| repository["repositoryPath"] == section.key);
        at.unwrap_or(usize::MAX)
    });
    let root = text(&task["root"]);
    (ordered.into_iter())
        .map(|repository| Section {
            key: text(&repository["repositoryPath"]),
            name: text(&repository["name"]),
            folder: text(&repository["worktreePath"]),
            pinned: false,
        })
        .chain((others.into_iter()).filter(|section| is_inside(&section.folder, &root)))
        .collect()
}

impl ThreadDetails {
    /// Asks for the open thread's task folder, once per worktree.
    pub(super) fn follow_task_folder(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let machine = session.key;
        let worktree = match &session.selection {
            Selection::Thread(id) => (session.shell.threads.get(id))
                .and_then(|thread| thread.worktree_path.clone())
                .filter(|path| !path.is_empty()),
            _ => None,
        };
        let Some(worktree) = worktree else {
            self.repositories.task_folder = None;
            return;
        };
        if (self.repositories.task_folder.as_ref())
            .is_some_and(|(on, of, _)| *on == machine && *of == worktree)
            || !session.is_connected()
        {
            return;
        }
        let answer = session.call_on(
            machine,
            "workspace.taskFolder",
            json!({"worktreePath": worktree}),
        );
        self.repositories.task_folder = Some((machine, worktree.clone(), Value::Null));
        cx.spawn(async move |this, cx| {
            let Ok(answer) = answer.await else { return };
            let _ = this.update(cx, |this, cx| {
                if let Some((on, of, task)) = &mut this.repositories.task_folder
                    && *on == machine
                    && *of == worktree
                {
                    *task = answer["taskFolder"].clone();
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(super) fn task_folder(&self) -> Option<&Value> {
        let (_, _, task) = self.repositories.task_folder.as_ref()?;
        task.is_object().then_some(task)
    }

    /// The thread's folder is a repository of its own; a task folder's plain project directory
    /// can sit inside someone else's.
    pub(super) fn folder_is_repo(&self, cx: &App) -> bool {
        self.toolbar.read(cx).is_repo()
            && (self.task_folder()).is_none_or(|task| task["projectIsWorktree"] != false)
    }

    /// The project tracks repositories besides its own folder.
    pub(super) fn tracks_folders(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        let project = session.current_project(cx);
        let mut projects = session.shell.projects.iter();
        projects
            .find(|candidate| Some(&candidate.id) == project.as_ref())
            .and_then(|project| project.extra.get("trackedFolders")?.as_array())
            .is_some_and(|folders| !folders.is_empty())
    }

    /// `reachesTracked`: a worktree reaches tracked repositories only through its task folder.
    fn reaches_tracked(&self, cx: &App) -> bool {
        match &self.repositories.task_folder {
            Some((_, _, task)) => task.is_object(),
            None => self.tracks_folders(cx),
        }
    }

    /// `threadRepositorySections`, before the rest folds away.
    fn sections(&self, cx: &App) -> Vec<Section> {
        let session = self.session.read(cx);
        let thread = session.thread.read(cx);
        let changed = match (&session.selection, &thread.detail) {
            (Selection::Thread(_), Some(detail)) => {
                changed(&detail.checkpoint_scopes, &detail.checkpoints)
            }
            _ => Vec::new(),
        };
        if let Some(task) = self.task_folder() {
            return of_task_folder(task, changed);
        }
        let own = self.toolbar.read(cx).folder().unwrap_or_default();
        let pins = (self.repositories.pins.get(&session.selection))
            .filter(|_| self.reaches_tracked(cx))
            .into_iter()
            .flatten()
            .map(|pin| Section {
                key: pin.path.clone(),
                name: pin.name.clone(),
                folder: pin.path.clone(),
                pinned: true,
            });
        let mut sections: Vec<Section> = Vec::new();
        for section in pins.chain(changed) {
            if section.key != own && !sections.iter().any(|other| other.key == section.key) {
                sections.push(section);
            }
        }
        sections
    }

    pub fn repository_name(&self, folder: &str, cx: &App) -> Option<String> {
        let mut sections = self.sections(cx).into_iter();
        Some(sections.find(|section| section.folder == folder)?.name)
    }

    /// Follows each listed repository's status; only the unfolded one reads its remote.
    fn follow_repositories(&mut self, sections: &[Section], cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let machine = Some(session.key);
        if self.repositories.machine != machine {
            self.repositories.machine = machine;
            self.repositories.follows.clear();
        }
        let listed = |folder: &String| sections.iter().any(|section| section.folder == *folder);
        self.repositories.follows.retain(|folder, _| listed(folder));
        let Some(client) = session.client().cloned() else {
            return;
        };
        for section in sections {
            let folder = &section.folder;
            let remote = (self.repositories.unfolded.as_ref()).is_some_and(|(_, at)| at == folder);
            let current = self.repositories.follows.get(folder);
            if current.is_some_and(|follow| follow.remote || !remote) {
                continue;
            }
            let input = json!({
                "cwd": folder,
                "includeRemote": remote,
                "omitWorkingTreeFiles": true,
            });
            let Ok(stream) = client.stream::<Value>("subscribeVcsStatus", input) else {
                continue;
            };
            let (pump, mut batches) = bridge::pump(stream);
            let key = folder.clone();
            let task = cx.spawn(async move |this, cx| {
                let _pump = pump;
                while let Some(batch) = batches.recv().await {
                    let alive = this.update(cx, |this, cx| {
                        let Some(follow) = this.repositories.follows.get_mut(&key) else {
                            return;
                        };
                        for event in batch {
                            match event {
                                Ok(StreamEvent::Item(event)) => {
                                    follow.status.apply(&event);
                                    follow.error = None;
                                }
                                Ok(StreamEvent::Resubscribed) => {}
                                Err(error) => follow.error = Some(error.to_string()),
                            }
                        }
                        cx.notify();
                    });
                    if alive.is_err() {
                        return;
                    }
                }
            });
            let known = self.repositories.follows.remove(folder);
            let follow = Follow {
                remote,
                status: known.map(|follow| follow.status).unwrap_or_default(),
                error: None,
                _task: task,
            };
            self.repositories.follows.insert(folder.clone(), follow);
        }
    }

    pub(super) fn repository_rows(
        &mut self,
        show_actions: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let toolbar = self.toolbar.read(cx);
        if toolbar.folder().is_none() || toolbar.is_scratch(cx) {
            return None;
        }
        let mut sections = self.sections(cx);
        let total = sections.len();
        let show_all = self.repositories.show_all;
        if !show_all {
            sections.truncate(VISIBLE);
        }
        self.follow_repositories(&sections, cx);
        let reaches = self.reaches_tracked(cx);
        let in_task_folder = self.task_folder().is_some();
        let empty = (sections.is_empty() && reaches && !self.folder_is_repo(cx)).then(|| {
            div()
                .px(dp(10.))
                .py_2()
                .text_xs()
                .line_height(dp(20.))
                .text_color(theme.muted_foreground)
                .child(if in_task_folder {
                    t("This thread has no repository worktrees yet.")
                } else {
                    t("Repositories appear here once this thread changes them.")
                })
        });
        let rows: Vec<_> = (sections.iter().enumerate())
            .map(|(index, section)| self.section(index, section, show_actions, theme, cx))
            .collect();
        let more = (total > VISIBLE).then(|| {
            rows::muted("details-repositories-more", theme)
                .child(
                    rows::label(if show_all {
                        t("Show fewer").to_owned()
                    } else {
                        tr!("Show {} more", _ = total - VISIBLE)
                    })
                    .ml(dp(26.)),
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.repositories.show_all = !this.repositories.show_all;
                    cx.notify();
                }))
        });
        let picker = reaches.then(|| self.picker(theme, cx));
        if empty.is_none() && rows.is_empty() && picker.is_none() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .children(empty)
                .children(rows)
                .children(more)
                .children(picker)
                .into_any_element(),
        )
    }

    fn section(
        &self,
        index: usize,
        section: &Section,
        show_actions: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let muted = theme.muted_foreground;
        let follow = self.repositories.follows.get(&section.folder);
        let local = follow.and_then(|follow| follow.status.local.as_ref());
        let is_repo = local.is_some_and(|local| local["isRepo"] == true);
        let about = match local {
            None => follow
                .and_then(|follow| follow.error.clone())
                .unwrap_or_default(),
            Some(_) if !is_repo => t("Not a Git repository").to_owned(),
            Some(local) => {
                let branch = local["refName"].as_str();
                branch.unwrap_or(t("Detached HEAD")).to_owned()
            }
        };
        let tree = local.map(|local| &local["workingTree"]).filter(|_| is_repo);
        let count = |sign: &str, value: &Value, ink| {
            let value = usize::try_from(value.as_u64().unwrap_or_default()).unwrap_or(usize::MAX);
            div()
                .text_color(ink)
                .child(format!("{sign}{}", compact_count(value)))
        };
        let changes = tree
            .filter(|tree| {
                let files = tree["files"]
                    .as_array()
                    .map_or(0, |files| files.len() as u64);
                tree["fileCount"].as_u64().unwrap_or(files) > 0
            })
            .map(|tree| {
                div()
                    .flex()
                    .gap_2()
                    .child(count("+", &tree["insertions"], addition_foreground(theme)))
                    .child(count("-", &tree["deletions"], deletion_foreground(theme)))
            });
        let number = (follow.and_then(|follow| follow.status.remote.as_ref()))
            .and_then(|remote| remote["pr"]["number"].as_u64())
            .filter(|_| is_repo)
            .map(|number| {
                div()
                    .font_family(crate::prefs::ui_font())
                    .font_weight(FontWeight::NORMAL)
                    .text_color(muted)
                    .child(format!("#{number}"))
            });
        let expandable = show_actions || section.pinned;
        let unfolded = expandable
            && (self.repositories.unfolded.as_ref()).is_some_and(|(key, _)| *key == section.key);
        let chevron = if unfolded {
            "chevron-down"
        } else {
            "chevron-right"
        };
        let content = |row: gpui_kit::Stateful<gpui_kit::Div>| {
            row.child(icon(chevron, dp(16.), muted).when(!expandable, Styled::invisible))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .items_baseline()
                        .gap(dp(6.))
                        .child(
                            div()
                                .flex_none()
                                .max_w(relative(2. / 3.))
                                .truncate()
                                .child(section.name.clone()),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_weight(FontWeight::NORMAL)
                                .text_color(muted)
                                .child(about),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_none()
                                .items_baseline()
                                .ml_auto()
                                .pl_2()
                                .gap_2()
                                .font_family(crate::prefs::mono_font())
                                .children(number)
                                .children(changes),
                        ),
                )
        };
        let id = ("details-repository", index);
        let row = if expandable {
            let target = (section.key.clone(), section.folder.clone());
            content(rows::row(id, theme)).on_click(cx.listener(move |this, _, _, cx| {
                this.close_menu(cx);
                let open = this.repositories.unfolded.as_ref() == Some(&target);
                this.repositories.unfolded = (!open).then(|| target.clone());
                cx.notify();
            }))
        } else {
            content(rows::plain(id, theme))
        };
        let actions = (unfolded && show_actions).then(|| {
            if local.is_some() && !is_repo {
                return self.init_row(&section.folder, theme, cx);
            }
            let status = follow.and_then(|follow| {
                Status::of(follow.status.local.as_ref(), follow.status.remote.as_ref())
            });
            let menu = Menu::RepositoryGit;
            self.actions(status.as_ref(), &section.folder, menu, theme, cx)
        });
        let key = section.key.clone();
        let remove = (unfolded && section.pinned).then(|| {
            rows::muted("details-repository-remove", theme)
                .child(icon("pin-off", dp(16.), muted))
                .child(rows::label(t("Remove from this thread")))
                .on_click(cx.listener(move |this, _, _, cx| {
                    let selection = this.session.read(cx).selection.clone();
                    if let Some(pins) = this.repositories.pins.get_mut(&selection) {
                        pins.retain(|pin| pin.path != key);
                    }
                    cx.notify();
                }))
        });
        div()
            .id(("details-repository-group", index))
            .flex()
            .flex_col()
            .child(row)
            .when(unfolded, |group| {
                group.child(
                    div()
                        .flex()
                        .flex_col()
                        .pl_4()
                        .children(actions)
                        .children(remove),
                )
            })
            .into_any_element()
    }

    /// "Other repositories...": one to show here, or to add a worktree of to the task folder.
    fn picker(&self, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let adding = self.repositories.adding.as_ref();
        let label = match adding {
            Some(name) => tr!("Adding a worktree of {name}...", name),
            None => t("Other repositories...").to_owned(),
        };
        let open = self.menu == Some(Menu::Repositories);
        let trigger = rows::muted("details-repositories-add", theme)
            .child(icon("plus", dp(16.), theme.muted_foreground))
            .child(rows::label(label))
            .when(adding.is_some(), |row| row.opacity(0.64))
            .when(adding.is_none(), |row| {
                row.on_hover(cx.listener(|this, hovered: &bool, _, _| this.over_trigger = *hovered))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_menu(Menu::Repositories, window, cx);
                    }))
            });
        div()
            .relative()
            .child(trigger)
            .when(open, |anchor| {
                let body = self.other_repositories(theme, cx);
                anchor.child(self.row_menu(body, theme, cx))
            })
            .into_any_element()
    }

    fn other_repositories(&self, theme: &Theme, cx: &mut Context<Self>) -> gpui_kit::Div {
        let note = |text: String| {
            let row = menu::row("details-repositories-note", theme).child(text);
            div().child(row.opacity(0.64).cursor_default())
        };
        let folders = match &self.repositories.folders {
            None => return note(t("Loading repositories...").into()),
            Some(Err(error)) => return note(error.clone()),
            Some(Ok(folders)) => folders,
        };
        let shown: Vec<String> = match self.task_folder() {
            Some(task) => (task["repositories"].as_array().into_iter().flatten())
                .map(|repository| text(&repository["repositoryPath"]))
                .chain([text(&task["projectRoot"])])
                .collect(),
            None => (self.sections(cx).into_iter())
                .map(|section| section.key)
                .chain(self.toolbar.read(cx).folder().map(str::to_owned))
                .collect(),
        };
        let mut offered = folders
            .iter()
            .filter(|r| !shown.contains(&r.path))
            .peekable();
        if offered.peek().is_none() {
            return note(t("No other repositories").into());
        }
        div().children(offered.enumerate().map(|(index, repository)| {
            let repository = repository.clone();
            menu::row(("details-other-repository", index), theme)
                .child(menu::glyph("folder-git", theme.muted_foreground))
                .child(menu::Name(repository.name.clone().into()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.close_menu(cx);
                    this.pick_repository(repository.clone(), cx);
                }))
        }))
    }

    pub(super) fn load_folders(&mut self, cx: &mut Context<Self>) {
        self.repositories.folders = None;
        let session = self.session.read(cx);
        let project = session.current_project(cx);
        let method = "workspace.listFolders";
        let answer = session.call_on(session.key, method, json!({"projectId": project}));
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.repositories.folders = Some(match answer {
                    Ok(folders) => Ok(Repository::read(&folders)),
                    Err(failure) => Err(failure.message),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn pick_repository(&mut self, repository: Repository, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let selection = session.selection.clone();
        if self.task_folder().is_none() {
            let pins = self.repositories.pins.entry(selection).or_default();
            // Pins beyond the visible few would land folded away, out of sight.
            if pins.len() >= VISIBLE {
                self.repositories.show_all = true;
            }
            self.repositories.unfolded = Some((repository.path.clone(), repository.path.clone()));
            pins.push(repository);
            cx.notify();
            return;
        }
        let Selection::Thread(thread) = &selection else {
            return;
        };
        let machine = session.key;
        let answer = session.call_on(
            machine,
            "workspace.addTaskFolderRepository",
            json!({"threadId": thread, "repositoryPath": repository.path}),
        );
        self.repositories.adding = Some(repository.name.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                this.repositories.adding = None;
                cx.notify();
                let task = match answer {
                    Ok(task) => task,
                    Err(failure) => {
                        let title = tr!("Could not add {name}", name = repository.name);
                        let toast = Toast::new(Kind::Error, title).description(failure.message);
                        return crate::toast::show(toast, cx);
                    }
                };
                if this.session.read(cx).selection != selection {
                    return;
                }
                let mut added = task["repositories"].as_array().into_iter().flatten();
                let folder = added
                    .find(|added| added["repositoryPath"] == repository.path)
                    .map(|added| text(&added["worktreePath"]));
                if let Some((_, _, known)) = &mut this.repositories.task_folder {
                    *known = task.clone();
                }
                this.repositories.show_all = true;
                this.repositories.unfolded = folder.map(|folder| (repository.path, folder));
            });
        })
        .detach();
    }
}
