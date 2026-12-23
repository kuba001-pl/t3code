//! Repositories being cloned into new projects (`projectClones.ts`), and the toasts that follow
//! them (`ProjectCloneToastCoordinator`).

use std::time::Duration;

use gpui_kit::{App, Context};
use serde_json::{Value, json};
use t3_client::StreamEvent;
use t3_client::t3_protocol::common::{ProjectId, new_id};
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey};

use super::{Selection, Session};
use crate::bridge;
use crate::i18n::t;
use crate::toast::{Kind, Toast};

const DONE_TIMEOUT: Duration = Duration::from_secs(8);

/// A project to clone onto another machine (`AddProjectToMachineInput`).
pub struct AddToMachine {
    pub source: ProjectShell,
    pub target: ServerKey,
    pub remote: String,
    pub destination: String,
    /// Ignored files to bring along, relative to the project.
    pub files: Vec<String>,
    /// Answers once the clone and its files are there, and leaves the open thread open.
    pub waits: bool,
}

type Ready = Box<dyn FnOnce(&mut Session, Result<ProjectId, String>, &mut Context<Session>)>;

/// Who waits for a clone started at another time than `after` (`waitForClone`).
pub(super) struct Waiting {
    server: ServerKey,
    project: ProjectId,
    after: Option<String>,
    seen: bool,
    cloned: bool,
    ready: Ready,
}

/// Files a cloned project still gets, or what became of them (`ProjectFileCopy`).
pub(super) enum Copy {
    /// Read already, and written once the clone started at another time than `after` is done.
    Owed {
        server: ServerKey,
        cwd: String,
        folder: String,
        after: Option<String>,
        seen: bool,
        files: Vec<(String, Result<String, String>)>,
    },
    Writing,
    Failed {
        title: String,
        failures: Vec<String>,
    },
}

/// What the last toast for a clone said.
pub(super) struct Told {
    started: String,
    said: String,
    phase: String,
}

fn text<'a>(clone: &'a Value, field: &str) -> &'a str {
    clone[field].as_str().unwrap_or_default()
}

/// `projectCloneDisplayName`.
pub fn name(clone: &Value) -> &str {
    let repository = clone["repository"]["nameWithOwner"].as_str();
    let path = text(clone, "destinationPath");
    repository
        .or_else(|| path.rsplit('/').find(|part| !part.is_empty()))
        .unwrap_or(path)
}

/// `projectCloneProgressSummary`.
pub fn progress(clone: &Value) -> String {
    let stage = match text(clone, "stage") {
        "counting" => t("Counting objects"),
        "receiving" => t("Receiving objects"),
        "resolving" => t("Resolving deltas"),
        "checkout" => t("Checking out files"),
        _ => crate::i18n::meaning(0x85d9_7723_49b6_9d25, "Connecting"),
    };
    let percent = clone["percent"].as_i64().map(|at| format!("{at}%"));
    let detail = if clone["stalled"] == true {
        Some(t("Stalled").to_owned())
    } else {
        clone["detail"].as_str().map(str::to_owned)
    };
    [Some(stage.to_owned()), percent, detail]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ")
}

/// `withDecodedBom`: reading a file drops its byte order mark, which leaves it 3 bytes short.
fn whole_text(file: &Value) -> String {
    let contents = text(file, "contents");
    let short = file["byteLength"].as_u64() == Some(contents.len() as u64 + 3);
    format!("{}{contents}", if short { "\u{feff}" } else { "" })
}

fn toast_id(project: &str) -> String {
    format!("project-clone:{project}")
}

impl Session {
    /// The clone behind a project, until the server forgets it.
    pub fn clone_of(&self, project: &str) -> Option<&Value> {
        (self.machine_of_project(project).clones.iter())
            .find(|clone| text(clone, "projectId") == project)
    }

    /// The project of the open draft or thread.
    fn open_project_id(&self) -> Option<&ProjectId> {
        match &self.selection {
            Selection::Draft { project, .. } => Some(project),
            Selection::Thread(id) => Some(&self.shell.threads.get(id)?.project_id),
            Selection::None => None,
        }
    }

    /// The clone of the open project, unless it is done.
    pub fn open_clone(&self) -> Option<&Value> {
        self.clone_of(self.open_project_id()?)
            .filter(|clone| text(clone, "phase") != "done")
    }

    pub(super) fn follow_clones(&mut self, key: ServerKey, cx: &mut Context<Self>) {
        if !self.machine(key).supports("projectCloneTracking") {
            return;
        }
        let Some(link) = (self.links.get_mut(&key)).filter(|link| link.clones.is_none()) else {
            return;
        };
        let feed = link
            .client
            .stream::<Vec<Value>>("subscribeProjectClones", json!({}));
        let Ok(feed) = feed else {
            return;
        };
        let (pump, mut batches) = bridge::pump(feed);
        let task = cx.spawn(async move |this, cx| {
            while let Some(batch) = batches.recv().await {
                let mut lists = batch.into_iter().filter_map(|event| match event {
                    Ok(StreamEvent::Item(list)) => Some(list),
                    _ => None,
                });
                let Some(clones) = lists.next_back() else {
                    continue;
                };
                let applied = this.update(cx, |this, cx| {
                    this.machine_mut(key).clones = clones;
                    this.tell_clones(cx);
                    this.copy_owed(cx);
                    this.answer_waiting(cx);
                    cx.notify();
                });
                if applied.is_err() {
                    break;
                }
            }
        });
        link.clones = Some((pump, task));
    }

    /// Follows each clone in a toast, except the one whose composer shows it.
    pub(super) fn tell_clones(&mut self, cx: &mut Context<Self>) {
        let open = match &self.selection {
            Selection::Draft { project, .. } => Some(project.clone()),
            _ => None,
        };
        let clones: Vec<(ServerKey, Value)> = (self.machines.iter())
            .flat_map(|machine| {
                machine
                    .clones
                    .iter()
                    .map(|clone| (machine.key, clone.clone()))
            })
            .collect();
        for (server, clone) in &clones {
            let project = text(clone, "projectId");
            let id = toast_id(project);
            let phase = text(clone, "phase");
            if open.as_deref() == Some(project) {
                self.quiet_clones.insert(project.to_owned());
                self.told_clones.remove(project);
                crate::toast::dismiss(&id, cx);
                continue;
            }
            let settled_well = matches!(phase, "running" | "done");
            let quiet = self.quiet_clones.contains(project) || self.held_clones.contains(project);
            if settled_well && quiet {
                continue;
            }
            let said = format!("{phase}:{}:{}", progress(clone), text(clone, "error"));
            let started = text(clone, "startedAt");
            if let Some(told) = self.told_clones.get(project)
                && told.started == started
            {
                let closed = !crate::toast::is_up(&id, cx);
                let news = told.phase == "running" && phase == "failed";
                if told.said == said || (closed && !news) {
                    continue;
                }
            }
            let told = Told {
                started: started.to_owned(),
                said,
                phase: phase.to_owned(),
            };
            self.told_clones.insert(project.to_owned(), told);
            let toast = self.clone_toast(*server, clone, cx);
            crate::toast::show(toast.id(id).stays(), cx);
        }
        let gone: Vec<(String, bool)> = (self.told_clones.iter())
            .filter(|(project, _)| {
                !(clones.iter()).any(|(_, clone)| text(clone, "projectId") == project.as_str())
            })
            .map(|(project, told)| (project.clone(), told.phase == "done"))
            .collect();
        for (project, done) in gone {
            self.told_clones.remove(&project);
            // The toast of a finished clone stays for its time.
            if !done {
                crate::toast::dismiss(&toast_id(&project), cx);
            }
        }
    }

    fn clone_toast(&self, server: ServerKey, clone: &Value, cx: &Context<Self>) -> Toast {
        let name = name(clone);
        let project = text(clone, "projectId").to_owned();
        let path = text(clone, "destinationPath").to_owned();
        let session = cx.weak_entity();
        let on = |act: fn(&mut Self, ServerKey, String, &mut Context<Self>)| {
            let (session, project) = (session.clone(), project.clone());
            move |cx: &mut App| {
                let project = project.clone();
                let _ = session.update(cx, |this, cx| act(this, server, project, cx));
            }
        };
        match text(clone, "phase") {
            "running" => Toast::new(Kind::Loading, tr!("Cloning {name}", name))
                .description(progress(clone))
                .timeout(Duration::ZERO)
                .action(t("Cancel"), on(Self::cancel_clone)),
            "done" => Toast::new(Kind::Success, tr!("Cloned {name}", name))
                .description(path)
                .timeout(DONE_TIMEOUT)
                .action(
                    t("Open project"),
                    on(|this, server, project, cx| {
                        this.quiet_clones.insert(project.clone());
                        crate::toast::dismiss(&toast_id(&project), cx);
                        this.start_draft_on(server, project, cx);
                    }),
                ),
            phase => {
                let cancelled = phase == "cancelled";
                let error = clone["error"].as_str().unwrap_or(t("The clone failed."));
                let toast = if cancelled {
                    Toast::new(Kind::Info, tr!("Cancelled cloning {name}", name)).description(path)
                } else {
                    Toast::new(Kind::Error, tr!("Failed to clone {name}", name))
                        .description(error.to_owned())
                };
                toast
                    .timeout(Duration::ZERO)
                    .second_action(t("Remove project"), on(Self::remove_cloned))
                    .action(t("Retry"), on(Self::retry_clone))
            }
        }
    }

    /// Starts cloning into a new project. The answer names the project, which may be one that
    /// already owns the empty folder.
    pub fn start_clone(
        &mut self,
        server: ServerKey,
        remote: &str,
        destination: &str,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Result<Value, String>, &mut Context<Self>) + 'static,
    ) {
        let input = json!({
            "projectId": new_id(),
            "title": crate::add_project::title_from_path(destination),
            "createdAt": crate::time::iso_from_ms(crate::time::now_ms()),
            "remoteUrl": remote,
            "destinationPath": destination,
        });
        self.rpc_on(server, "projectClone.start", input, cx, done);
    }

    /// `addProjectToMachine`: clones the project there and opens it. The files are read first, so
    /// they are copied as they were when this was asked. `done` gets the new project.
    pub fn add_to_machine(
        &mut self,
        request: AddToMachine,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, Result<ProjectId, String>, &mut Context<Self>) + 'static,
    ) {
        let AddToMachine {
            source,
            target,
            remote,
            destination,
            files,
            waits,
        } = request;
        let reads: Vec<_> = (files.into_iter())
            .map(|path| {
                let input = json!({ "cwd": source.workspace_root, "relativePath": path });
                (
                    path,
                    self.send_request(source.server, "projects.readFile", input),
                )
            })
            .collect();
        let folder = crate::project_groups::path_in_repository(&source)
            .unwrap_or_default()
            .to_owned();
        // The clone can be listed before its start is answered.
        let held = new_id();
        self.held_clones.insert(held.clone());
        let mut input = json!({
            "projectId": held,
            "title": source.title,
            "createdAt": crate::time::iso_from_ms(crate::time::now_ms()),
            "remoteUrl": remote,
            "destinationPath": destination,
        });
        if !folder.is_empty() {
            input["subdirectory"] = json!(folder);
        }
        cx.spawn(async move |this, cx| {
            let mut files = Vec::with_capacity(reads.len());
            for (path, read) in reads {
                let contents = match read.await {
                    Ok(file) if file["truncated"] == true => Err(t("Too large to copy.").to_owned()),
                    Ok(file) => Ok(whole_text(&file)),
                    Err(error) => Err(error),
                };
                files.push((path, contents));
            }
            // Whoever owns the empty folder already may have been cloned into before.
            let Ok((before, start)) = this.update(cx, |this, _| {
                let before = this.machine(target).clones.clone();
                (before, this.send_request(target, "projectClone.start", input))
            }) else {
                return;
            };
            let started = start.await;
            let _ = this.update(cx, |this, cx| {
                let started = match started {
                    Ok(started) => started,
                    Err(error) => {
                        this.held_clones.remove(&held);
                        return done(this, Err(error), cx);
                    }
                };
                let project = text(&started, "projectId").to_owned();
                let earlier = before.iter().find(|clone| text(clone, "projectId") == project);
                let after = earlier.map(|clone| text(clone, "startedAt").to_owned());
                if !files.is_empty() {
                    let owed = Copy::Owed {
                        server: target,
                        cwd: text(&started, "cwd").to_owned(),
                        folder,
                        after: after.clone(),
                        seen: false,
                        files,
                    };
                    this.copies.insert(project.clone(), owed);
                    this.copy_owed(cx);
                }
                if waits {
                    let ready = move |this: &mut Self, result, cx: &mut Context<Self>| {
                        this.held_clones.remove(&held);
                        done(this, result, cx);
                        this.tell_clones(cx);
                    };
                    this.waiting.push(Waiting {
                        server: target,
                        project,
                        after,
                        seen: false,
                        cloned: false,
                        ready: Box::new(ready),
                    });
                    return this.answer_waiting(cx);
                }
                this.held_clones.remove(&held);
                this.quiet_clones.insert(project.clone());
                let on_source = matches!(&this.selection, Selection::Draft { project, .. } if *project == source.id);
                if on_source {
                    this.move_draft_to(target, Some(project.clone()), cx);
                } else {
                    this.start_draft_on(target, project.clone(), cx);
                }
                done(this, Ok(project), cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Tells those who wait for a clone that it and its files are there, or what went wrong.
    fn answer_waiting(&mut self, cx: &mut Context<Self>) {
        for mut wait in std::mem::take(&mut self.waiting) {
            let machine = (self.machines.iter()).find(|machine| machine.key == wait.server);
            let clone = machine.and_then(|machine| {
                (machine.clones.iter()).find(|clone| {
                    text(clone, "projectId") == wait.project
                        && wait.after.as_deref() != Some(text(clone, "startedAt"))
                })
            });
            wait.seen |= clone.is_some();
            wait.cloned |= clone.is_some_and(|clone| text(clone, "phase") == "done");
            let answer = if wait.cloned {
                match self.copies.get(&wait.project) {
                    None => Some(Ok(wait.project.clone())),
                    Some(Copy::Failed { failures, .. }) => Some(Err(failures.join("\n"))),
                    Some(_) => None,
                }
            } else {
                let error = clone.and_then(|clone| clone["error"].as_str());
                let running = clone.is_some_and(|clone| text(clone, "phase") == "running");
                (wait.seen && !running)
                    .then(|| Err(error.unwrap_or(t("Could not start the clone.")).to_owned()))
            };
            match answer {
                Some(answer) => (wait.ready)(self, answer, cx),
                None => self.waiting.push(wait),
            }
        }
    }

    /// Writes the files of the clones that are done; a clone that is gone needs none.
    fn copy_owed(&mut self, cx: &mut Context<Self>) {
        let mut ready = Vec::new();
        for (project, copy) in &mut self.copies {
            let Copy::Owed {
                server,
                after,
                seen,
                ..
            } = copy
            else {
                continue;
            };
            let machine = self.machines.iter().find(|machine| machine.key == *server);
            let clone = machine.and_then(|machine| {
                (machine.clones.iter()).find(|clone| {
                    text(clone, "projectId") == project
                        && after.as_deref() != Some(text(clone, "startedAt"))
                })
            });
            match clone {
                Some(clone) => {
                    *seen = true;
                    if text(clone, "phase") == "done" {
                        ready.push((project.clone(), true));
                    }
                }
                None if *seen => ready.push((project.clone(), false)),
                None => {}
            }
        }
        for (project, done) in ready {
            let Some(Copy::Owed {
                server,
                cwd,
                folder,
                files,
                ..
            }) = self.copies.remove(&project)
            else {
                continue;
            };
            if done {
                self.copies.insert(project.clone(), Copy::Writing);
                self.write_copies(project, server, cwd, folder, files, cx);
            }
        }
    }

    fn write_copies(
        &mut self,
        project: ProjectId,
        server: ServerKey,
        cwd: String,
        folder: String,
        files: Vec<(String, Result<String, String>)>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            let mut failures = Vec::new();
            for (path, contents) in files {
                let written = match contents {
                    Err(error) => Err(error),
                    Ok(contents) => {
                        let to = if folder.is_empty() {
                            path.clone()
                        } else {
                            format!("{folder}/{path}")
                        };
                        let input = json!({ "cwd": cwd, "relativePath": to, "contents": contents });
                        let write = this.update(cx, |this, _| {
                            this.send_request(server, "projects.writeFile", input)
                        });
                        let Ok(write) = write else { return };
                        write.await.map(|_| ())
                    }
                };
                if let Err(error) = written {
                    failures.push(format!("{path}: {error}"));
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.copies.remove(&project);
                if !failures.is_empty() {
                    let machine = &this.machine(server).saved.label;
                    let title = tr!(
                        "Could not copy {count} files to {target}",
                        count = failures.len(),
                        target = machine
                    );
                    this.copies
                        .insert(project, Copy::Failed { title, failures });
                }
                this.answer_waiting(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Why the open project takes no messages yet (`projectCloneSendBlockReason`).
    pub fn clone_block(&self) -> Option<&'static str> {
        if let Some(clone) = self.open_clone() {
            let running = text(clone, "phase") == "running";
            return Some(if running {
                t("Cloning repository")
            } else {
                t("Repository not cloned")
            });
        }
        let copy = self.copies.get(self.open_project_id()?)?;
        (!matches!(copy, Copy::Failed { .. })).then_some(t("Copying files"))
    }

    /// The files that did not reach the open project: a title and a line for each.
    pub fn failed_copy(&self) -> Option<(&str, &[String])> {
        match self.copies.get(self.open_project_id()?)? {
            Copy::Failed { title, failures } => Some((title, failures)),
            _ => None,
        }
    }

    pub fn dismiss_failed_copy(&mut self, cx: &mut Context<Self>) {
        if let Some(project) = self.open_project_id().cloned() {
            self.copies.remove(&project);
            cx.notify();
        }
    }

    fn clone_action(
        &mut self,
        server: ServerKey,
        method: &'static str,
        project: String,
        failure: &'static str,
        cx: &mut Context<Self>,
    ) {
        let input = json!({ "projectId": project });
        self.rpc_on(server, method, input, cx, move |_, result, cx| {
            if let Err(error) = result {
                crate::toast::show(Toast::new(Kind::Error, failure).description(error), cx);
            }
        });
    }

    pub fn cancel_clone(&mut self, server: ServerKey, project: String, cx: &mut Context<Self>) {
        let method = "projectClone.cancel";
        self.clone_action(server, method, project, t("Failed to cancel clone"), cx);
    }

    pub fn retry_clone(&mut self, server: ServerKey, project: String, cx: &mut Context<Self>) {
        self.quiet_clones.remove(&project);
        let method = "projectClone.retry";
        self.clone_action(server, method, project, t("Failed to retry clone"), cx);
    }

    /// `useRemoveClonedProject`. Not forced: a thread started since must not go with it.
    pub fn remove_cloned(&mut self, server: ServerKey, project: String, cx: &mut Context<Self>) {
        let input = json!({
            "type": "project.delete",
            "commandId": new_id(),
            "projectId": project,
        });
        self.rpc_on(
            server,
            "projects.mutate",
            input,
            cx,
            move |this, result, cx| {
                if let Err(error) = result {
                    let toast = Toast::new(Kind::Error, t("Failed to remove project"));
                    crate::toast::show(toast.description(error), cx);
                    return;
                }
                if this.open_project_id() == Some(&project) {
                    this.close_open(cx);
                }
                let projects = [project].into();
                cx.defer(move |cx| {
                    crate::composer::SavedDrafts::forget(&Default::default(), &projects, cx);
                });
            },
        );
    }
}
