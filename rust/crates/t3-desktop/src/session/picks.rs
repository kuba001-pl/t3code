//! What an unsent message keeps besides its text: the model, the mode and the workspace picked for
//! it, by the thread it goes to or becomes (`composerDraftStore`).

use std::collections::HashMap;

use gpui_kit::{App, Context, Global};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::{
    ModelSelection, OptionSelection, ProjectId, RuntimeMode, ThreadId,
};

use super::{Selection, Session};
use crate::i18n::t;
use crate::settings::store;
use crate::toast::{self, Kind, Toast};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Picks {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelSelection>,
    /// The user picked the model; otherwise it is the one a new thread starts with.
    pub explicit: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub runtime_mode: Option<RuntimeMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Workspace>,
    /// How a new thread's machine was chosen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<super::balance::Placement>,
}

/// `stickyModelSelection`: the model picked last on this device, in any thread.
const LAST_MODEL: &str = "stickyModelSelection";

/// `stickyOptionsByModelByProvider`: the options last used with each model of each provider.
const LAST_OPTIONS: &str = "stickyOptionsByModelByProvider";

fn last_model(cx: &mut App) -> Option<ModelSelection> {
    serde_json::from_value(store::client_value(LAST_MODEL, cx)).ok()
}

/// Where a new thread starts (`DraftThreadState`'s branch and environment mode).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Workspace {
    /// "New worktree" instead of the current checkout.
    pub new_worktree: bool,
    pub start_from_origin: bool,
    /// The user chose between the two; otherwise it is the project's default.
    pub explicit: bool,
    /// The branch a pick on the checkout set.
    pub picked: Option<String>,
    /// The worktree base, or the branch an existing worktree holds.
    pub chosen: Option<String>,
    pub worktree_path: Option<String>,
}

#[derive(Default)]
struct AllPicks(HashMap<ThreadId, Picks>);

impl Global for AllPicks {}

pub fn of<'a>(thread: &str, cx: &'a App) -> Option<&'a Picks> {
    cx.try_global::<AllPicks>()?.0.get(thread)
}

/// Whether anything changed.
pub fn edit(thread: &str, cx: &mut App, change: impl FnOnce(&mut Picks)) -> bool {
    let before = of(thread, cx).cloned().unwrap_or_default();
    let mut after = before.clone();
    change(&mut after);
    if after == before {
        return false;
    }
    let all = &mut cx.default_global::<AllPicks>().0;
    if after == Picks::default() {
        all.remove(thread);
    } else {
        all.insert(thread.to_owned(), after);
    }
    true
}

pub fn forget(thread: &str, cx: &mut App) {
    edit(thread, cx, |picks| *picks = Picks::default());
}

impl Session {
    /// The open thread's or draft's.
    pub fn picks<'a>(&self, cx: &'a App) -> Option<&'a Picks> {
        of(&self.surface_thread_id()?, cx)
    }

    pub fn edit_picks(&mut self, cx: &mut Context<Self>, change: impl FnOnce(&mut Picks)) {
        if let Some(thread) = self.surface_thread_id()
            && edit(&thread, cx, change)
        {
            cx.notify();
        }
    }

    /// The composer's model pick. A started thread takes it right away, unless it would replace
    /// the live session, which may hold an open question (`useApplyThreadModelPick`).
    pub fn pick_model(&mut self, model: ModelSelection, cx: &mut Context<Self>) {
        let mut remembered = store::client_value(LAST_OPTIONS, cx);
        if !remembered.is_object() {
            remembered = json!({});
        }
        remembered[&model.instance_id][&model.model] = json!(model.options);
        let changes = vec![
            (LAST_MODEL.into(), json!(model)),
            (LAST_OPTIONS.into(), remembered),
        ];
        store::set_client(changes, cx);
        self.edit_picks(cx, |picks| {
            picks.model = Some(model.clone());
            picks.explicit = true;
        });
        let Selection::Thread(id) = self.selection.clone() else {
            return;
        };
        let same = (self.shell.threads.get(&id))
            .is_some_and(|thread| thread.model_selection.instance_id == model.instance_id);
        if !same {
            return;
        }
        let fields = json!({"modelSelection": model});
        let kind = "thread.model-selection.set";
        self.thread_command(kind, &id.clone(), fields, cx, move |_, error, cx| {
            if let Some(error) = error {
                let detail = tr!("This model pick was not saved. {detail}", detail = error);
                let title = t("Could not apply model selection");
                toast::show(Toast::new(Kind::Error, title).description(detail), cx);
                return;
            }
            // A newer pick still waits for its own reply.
            edit(&id, cx, |picks| {
                if picks.model.as_ref() == Some(&model) {
                    picks.model = None;
                    picks.explicit = false;
                }
            });
            cx.notify();
        });
    }

    /// Another model with the options it was last used with, else those the thread has for it.
    pub fn with_last_options(&self, provider: &str, model: &str, cx: &mut App) -> ModelSelection {
        let remembered = store::client_value(LAST_OPTIONS, cx)[provider][model].take();
        let options: Option<Vec<OptionSelection>> = serde_json::from_value(remembered).ok();
        let own = || {
            let Selection::Thread(id) = &self.selection else {
                return None;
            };
            let own = &self.shell.threads.get(id)?.model_selection;
            (own.instance_id == provider && own.model == model).then(|| own.options.clone())?
        };
        let options = options.filter(|options| !options.is_empty()).or_else(own);
        let mut selection = ModelSelection::new(provider, model);
        selection.options = options;
        selection
    }

    /// Asks the server for newly released models, without probing every provider.
    pub fn refresh_model_catalog(&mut self, cx: &mut Context<Self>) {
        if self.supports("modelCatalogRefresh") {
            let input = json!({"modelCatalogOnly": true});
            let server = self.current;
            self.rpc_on(server, "server.refreshProviders", input, cx, |_, _, _| {});
        }
    }

    /// Drops the picks the open thread has taken on.
    pub fn settle_picks(&mut self, cx: &mut Context<Self>) {
        let Selection::Thread(id) = &self.selection else {
            return;
        };
        if of(id, cx).is_none() {
            return;
        }
        let Some(detail) = &self.thread.read(cx).detail else {
            return;
        };
        if detail.thread.id != *id {
            return;
        }
        let (model, mode) = (
            detail.thread.model_selection.clone(),
            detail.thread.runtime_mode,
        );
        self.edit_picks(cx, |picks| {
            if picks.model.as_ref() == Some(&model) {
                picks.model = None;
                picks.explicit = false;
            }
            picks.runtime_mode = picks.runtime_mode.filter(|picked| *picked != mode);
        });
    }

    /// The model a new thread takes along from what is open now.
    fn carried_model(&self, cx: &App) -> Option<ModelSelection> {
        let picks = self.picks(cx);
        let own = match &self.selection {
            Selection::Thread(id) => {
                let thread = self.shell.threads.get(id)?;
                Some(thread.model_selection.clone())
            }
            _ => None,
        };
        picks
            .filter(|picks| own.is_none() || picks.explicit)
            .and_then(|picks| picks.model.clone())
            .or(own)
    }

    /// What a new draft in `project` starts with (`useNewThreadHandler`).
    pub(super) fn seed_draft(&self, draft: &str, project: &ProjectId, cx: &mut Context<Self>) {
        let model = self
            .starting_model(project)
            .or_else(|| self.carried_model(cx))
            .or_else(|| last_model(cx));
        let workspace = self.default_workspace(project, None);
        edit(draft, cx, |picks| {
            picks.model = model;
            picks.workspace = Some(workspace);
        });
        self.consult_project_file(draft.to_owned(), project.clone(), cx);
    }

    /// A draft that moves takes what was picked for it, and the new project's defaults for the
    /// rest (`seedDraftModelSelection`, `retargetDraftWorkspace`).
    pub(super) fn retarget_draft(&self, draft: &str, project: &ProjectId, cx: &mut Context<Self>) {
        let model = self.starting_model(project).or_else(|| last_model(cx));
        let default = self.default_workspace(project, None);
        let mut consult = false;
        let mut base = None;
        edit(draft, cx, |picks| {
            if !picks.explicit {
                picks.model = model;
            }
            let held = picks.workspace.take().unwrap_or_default();
            consult = !held.explicit && held.worktree_path.is_none();
            base =
                (held.chosen.clone()).filter(|_| held.new_worktree && held.worktree_path.is_none());
            picks.workspace = Some(if consult {
                default
            } else {
                Workspace {
                    new_worktree: held.new_worktree,
                    start_from_origin: held.start_from_origin,
                    explicit: held.explicit,
                    ..Workspace::default()
                }
            });
        });
        if consult {
            self.consult_project_file(draft.to_owned(), project.clone(), cx);
        }
        if let Some(base) = base {
            self.keep_base(draft.to_owned(), project, base, cx);
        }
    }

    /// The branch a new worktree starts from follows the draft to a machine that has it too
    /// (`readWorktreeBase`).
    fn keep_base(
        &self,
        draft: ThreadId,
        project: &ProjectId,
        base: String,
        cx: &mut Context<Self>,
    ) {
        let Some(root) = self.project_root(project) else {
            return;
        };
        let server = self.machine_of_project(project).key;
        let query: String = base.chars().take(256).collect();
        let input = json!({
            "cwd": root,
            "query": query,
            "includeMatchingRemoteRefs": true,
            "refresh": true,
        });
        let read = self.call_on(server, "vcs.listRefs", input);
        let project = project.clone();
        cx.spawn(async move |this, cx| {
            let Ok(page) = read.await else { return };
            let mut refs = page["refs"].as_array().into_iter().flatten();
            if !refs.any(|entry| entry["name"] == base.as_str()) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let home = this.open_draft_home();
                if !home.is_some_and(|(id, home)| id == draft && home.project == project) {
                    return;
                }
                let kept = edit(&draft, cx, |picks| {
                    if let Some(workspace) = &mut picks.workspace
                        && workspace.new_worktree
                        && workspace.chosen.is_none()
                    {
                        workspace.chosen = Some(base);
                    }
                });
                if kept {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The project's own value of a server setting, and the machine's.
    fn project_setting(&self, project: &ProjectId, key: &str) -> (Value, Value) {
        let settings = &self.machine_of_project(project).server_settings;
        let own = &settings["projectSettingsOverrides"][project][key];
        (own.clone(), settings[key].clone())
    }

    /// The project's default model, or the one chosen for when that is out of usage.
    fn starting_model(&self, project: &ProjectId) -> Option<ModelSelection> {
        let default = self.default_model(project)?;
        let fallback = self.fallback_for(project, default.clone());
        Some(fallback.map_or(default, |fallback| fallback.selection))
    }

    pub(super) fn default_model(&self, project: &ProjectId) -> Option<ModelSelection> {
        let machine = self.machine_of_project(project);
        let (own, general) = self.project_setting(project, "defaultModelSelection");
        [own, general]
            .into_iter()
            .filter_map(|value| serde_json::from_value::<ModelSelection>(value).ok())
            .find(|model| {
                machine.providers.iter().any(|provider| {
                    provider.instance_id == model.instance_id
                        && machine.has_on(provider, Some(project))
                        && provider.installed
                        && !provider.models.is_empty()
                })
            })
    }

    /// `resolveNewThreadEnvMode`, with what the project's `t3.json` says once it was read.
    fn default_workspace(&self, project: &ProjectId, file: Option<&Value>) -> Workspace {
        let machine = self.machine_of_project(project);
        let (own, general) = self.project_setting(project, "defaultThreadEnvMode");
        let of_file = file.map_or(&Value::Null, |file| &file["defaultThreadEnvMode"]);
        let of_project = own
            .as_str()
            .or_else(|| of_file.as_str().filter(|_| !general.is_string()));
        let mode = of_project.or_else(|| general.as_str()).unwrap_or("local");
        let used = || {
            let mut threads = self.shell.threads.values();
            threads.any(|thread| thread.project_id == *project)
        };
        // A project just made in the projects folder uses its checkout until its first thread.
        let fresh = || {
            let root = self.project_root(project).unwrap_or_default();
            let folder = std::path::Path::new(root.trim_end_matches('/')).parent();
            machine.new_projects_root.as_deref().is_some_and(|home| {
                folder == Some(std::path::Path::new(home.trim_end_matches('/')))
            })
        };
        let new_worktree = mode == "worktree" && (of_project.is_some() || used() || !fresh());
        let (own, general) = self.project_setting(project, "newWorktreesStartFromOrigin");
        let from_origin = own.as_bool().or_else(|| general.as_bool()).unwrap_or(true);
        Workspace {
            new_worktree,
            start_from_origin: new_worktree && from_origin,
            ..Workspace::default()
        }
    }

    /// Whether a new worktree in the open project starts from the remote's branch.
    pub fn starts_from_origin(&self, cx: &App) -> bool {
        let Some(project) = self.current_project(cx) else {
            return true;
        };
        let (own, general) = self.project_setting(&project, "newWorktreesStartFromOrigin");
        own.as_bool().or_else(|| general.as_bool()).unwrap_or(true)
    }

    /// The draft opens without waiting for `t3.json`; its workspace lands afterwards, unless one
    /// was picked by then (`trackPendingWorkspaceDefault`).
    fn consult_project_file(&self, draft: ThreadId, project: ProjectId, cx: &mut Context<Self>) {
        let (own, general) = self.project_setting(&project, "defaultThreadEnvMode");
        if own.is_string() || general.is_string() {
            return;
        }
        let Some(root) = self.project_root(&project) else {
            return;
        };
        let server = self.machine_of_project(&project).key;
        let input = json!({"cwd": root, "relativePath": "t3.json"});
        let read = self.call_on(server, "projects.readFile", input);
        cx.spawn(async move |this, cx| {
            let file = read
                .await
                .ok()
                .filter(|file| file["truncated"] != true)
                .and_then(|file| serde_json::from_str::<Value>(file["contents"].as_str()?).ok());
            let Some(file) = file else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let assumed = this.default_workspace(&project, None);
                let workspace = this.default_workspace(&project, Some(&file));
                let changed = edit(&draft, cx, |picks| {
                    if picks.workspace.as_ref() == Some(&assumed) {
                        picks.workspace = Some(workspace);
                    }
                });
                if changed {
                    cx.notify();
                }
            });
        })
        .detach();
    }
}
