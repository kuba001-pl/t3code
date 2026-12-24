//! The machine an unsent thread starts on when the user leaves the choice to the app
//! (`useDraftEnvironmentRouting.ts`, `load-balancing.ts`): the one with the most free CPU and
//! memory among those that have the project and the picked provider.

use std::time::Duration;

use futures_util::future::{Either, select};
use gpui_kit::{App, AppContext as _, Context, Task};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::{ModelSelection, ProjectId, ThreadId};
use t3_client::t3_protocol::config::ProviderStatus;
use t3_client::t3_protocol::shell::ServerKey;

use super::{Machine, Selection, Session};
use crate::i18n::t;
use crate::settings::store;
use crate::toast::{self, Kind, Toast};

const ANSWER_TIME: Duration = Duration::from_secs(5);
/// How long an answer counts, and so when a draft without a machine asks again.
const FRESH: Duration = Duration::from_secs(15);
pub const NORMAL: i64 = 50;

/// `environmentSelection` and `loadBalancedEnvironmentId`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Placement {
    /// The app chooses, and has chosen once `settled`.
    Auto {
        settled: bool,
    },
    Manual,
}

/// The check of the open draft.
#[derive(Default)]
pub struct Balance {
    draft: Option<ThreadId>,
    pending: bool,
    failed: bool,
    _task: Option<Task<()>>,
}

pub enum BeforeSend {
    Ready,
    /// Why was said.
    Refused,
    /// Whether the draft can go once it is on the best machine.
    Wait(Task<bool>),
}

pub fn enabled(cx: &App) -> bool {
    store::client_read("loadBalancingEnabled", cx) == true
}

/// How much a machine is preferred, 0 to 100.
pub fn weight(environment: &str, cx: &App) -> i64 {
    let weights = store::client_read("loadBalancingWeights", cx);
    weights[environment].as_i64().unwrap_or(NORMAL)
}

struct Candidate {
    server: ServerKey,
    weight: i64,
    /// A machine that is often offline can leave in the middle of the work it is given.
    stays: bool,
    resources: Option<Value>,
}

/// `chooseLoadBalancedEnvironment`.
fn choose(candidates: &[Candidate]) -> Option<ServerKey> {
    let mut best: Option<(ServerKey, bool, f64)> = None;
    for candidate in candidates {
        let Some(resources) = &candidate.resources else {
            continue;
        };
        let number = |name: &str| resources[name].as_f64().unwrap_or_default();
        let Some(used) = resources["cpuUtilization"].as_f64() else {
            continue;
        };
        let (total, cpus) = (number("totalMemoryBytes"), number("cpuCount"));
        if candidate.weight <= 0 || used >= 0.95 || total <= 0. || cpus <= 0. {
            continue;
        }
        let memory = number("availableMemoryBytes") / total;
        if memory <= 0.05 {
            continue;
        }
        let score = candidate.weight as f64 * cpus * (1. - used) * memory;
        let stays = candidate.stays;
        let (kept, most) = best.map_or((false, 0.), |(_, stays, score)| (stays, score));
        if if stays == kept { score > most } else { stays } {
            best = Some((candidate.server, stays, score));
        }
    }
    best.map(|(server, ..)| server)
}

/// Whether new work with this model can run on the machine.
fn runs(machine: &Machine, project: &ProjectId, model: &ModelSelection, driver: &str) -> bool {
    let settings = &machine.server_settings;
    let own = &settings["projectSettingsOverrides"][project]["providerInstances"];
    machine.providers.iter().any(|provider| {
        provider.instance_id == model.instance_id
            && provider.driver == driver
            && (own[&provider.instance_id]["enabled"].as_bool()).unwrap_or(provider.enabled)
            && provider.installed
            && provider.status != ProviderStatus::Error
            && provider.auth.status != "unauthenticated"
            && provider.availability.as_deref() != Some("unavailable")
    })
}

impl Session {
    /// The machines the open draft's project is on.
    fn draft_machines(&self, cx: &App) -> Vec<(ServerKey, Option<ProjectId>)> {
        let Selection::Draft { project, .. } = &self.selection else {
            return Vec::new();
        };
        if !self.has_several_machines() {
            return Vec::new();
        }
        let mut projects = self.shell.projects.iter();
        let project = projects.find(|candidate| candidate.id == *project);
        project.map_or_else(Vec::new, |project| {
            crate::project_groups::on_machines(self, project, cx)
        })
    }

    /// The machines the app chooses from for the open draft, when it does.
    pub fn balanced_machines(&self, cx: &App) -> Vec<ServerKey> {
        if self.balances(cx).is_none() {
            return Vec::new();
        }
        let machines = self.draft_machines(cx).into_iter();
        machines.map(|(server, _)| server).collect()
    }

    /// Whether the machine menu offers "Auto balance".
    pub fn offers_balance(&self, cx: &App) -> bool {
        let Selection::Draft { project, .. } = &self.selection else {
            return false;
        };
        let scratch = (self.shell.projects.iter())
            .find(|candidate| candidate.id == *project)
            .is_none_or(|project| self.machine(project.server).is_scratch_project(project));
        !scratch && enabled(cx) && self.draft_machines(cx).len() > 1
    }

    /// Whether the app chooses the open draft's machine, and whether it has.
    fn balances(&self, cx: &App) -> Option<bool> {
        if !self.offers_balance(cx) {
            return None;
        }
        let picks = self.picks(cx);
        let placement = picks.and_then(|picks| picks.placement);
        let workspace = picks.and_then(|picks| picks.workspace.as_ref());
        let (branch, worktree) = workspace.map_or((false, false), |workspace| {
            let branch = workspace.chosen.is_some() || workspace.picked.is_some();
            (branch, workspace.worktree_path.is_some())
        });
        let settled = placement == Some(Placement::Auto { settled: true });
        let attached = self.surface_thread_id();
        let attached = attached.is_some_and(|id| crate::composer::has_attachments(&id, cx));
        let chosen_by_hand = placement == Some(Placement::Manual)
            || (attached && !settled)
            || (branch && placement.is_none())
            || worktree;
        (!chosen_by_hand).then_some(settled)
    }

    /// What the machine control says instead of a machine's name (`autoEnvironmentLabel`).
    pub fn balance_label(&self, cx: &App) -> Option<&'static str> {
        let settled = self.balances(cx)?;
        Some(if settled {
            t("Auto balance")
        } else if self.balance.pending {
            t("Checking machines…")
        } else if self.balance.failed {
            t("Auto balance unavailable")
        } else {
            t("Auto balance")
        })
    }

    /// Looks for a machine while the open draft has none. Called whenever the session changes.
    pub fn follow_balance(&mut self, cx: &mut Context<Self>) {
        if self.balances(cx) != Some(false) {
            if self.balance.draft.is_some() {
                self.balance = Balance::default();
            }
            return;
        }
        let draft = self.surface_thread_id();
        if self.balance.draft == draft {
            return;
        }
        self.balance = Balance {
            draft: draft.clone(),
            pending: true,
            failed: false,
            _task: Some(cx.spawn(async move |this, cx| {
                loop {
                    let Ok(check) = this.update(cx, |this, cx| this.check_machines(cx)) else {
                        return;
                    };
                    let answers = check.await;
                    let failed = answers.iter().any(|answer| answer.resources.is_none());
                    let best = choose(&answers);
                    let done = this.update(cx, |this, cx| {
                        if this.balance.draft != draft || this.balances(cx) != Some(false) {
                            return true;
                        }
                        this.balance.pending = false;
                        this.balance.failed = failed && best.is_none();
                        cx.notify();
                        best.is_some_and(|best| this.place(best, cx))
                    });
                    if done.unwrap_or(true) {
                        return;
                    }
                    cx.background_executor().timer(FRESH).await;
                }
            })),
        };
        cx.notify();
    }

    /// Asks every machine the draft can go to for its load.
    fn check_machines(&self, cx: &mut Context<Self>) -> Task<Vec<Candidate>> {
        let model = self.picks(cx).and_then(|picks| picks.model.clone());
        let model = model.and_then(|model| {
            let mut providers = self.providers.iter();
            let provider = providers.find(|one| one.instance_id == model.instance_id)?;
            Some((model, provider.driver.clone()))
        });
        let draft = self.surface_thread_id().unwrap_or_default();
        let bound = crate::composer::names_threads(&draft, cx);
        let mut asked = Vec::new();
        for (server, project) in self.draft_machines(cx) {
            let machine = self.machine(server);
            let (Some(project), Some(id)) = (project, machine.environment_id()) else {
                continue;
            };
            let weight = weight(id, cx);
            if !machine.is_connected()
                || weight <= 0
                || (bound && server != self.key)
                || !(model.as_ref())
                    .is_none_or(|(model, driver)| runs(machine, &project, model, driver))
            {
                continue;
            }
            let stays = machine.server_config["environment"]["alwaysOn"] != false;
            let answer = self.call_on(server, "server.getHostResources", json!({}));
            asked.push((server, weight, stays, cx.background_spawn(answer)));
        }
        let limit = cx.background_executor().timer(ANSWER_TIME);
        cx.spawn(async move |_, _| {
            let mut limit = std::pin::pin!(limit);
            let mut candidates = Vec::new();
            for (server, weight, stays, answer) in asked {
                let answer = std::pin::pin!(answer);
                let resources = match select(answer, limit.as_mut()).await {
                    Either::Left((answer, _)) => answer.ok(),
                    Either::Right(_) => None,
                };
                candidates.push(Candidate {
                    server,
                    weight,
                    stays,
                    resources,
                });
            }
            candidates
        })
    }

    /// Moves the open draft to the machine the app chose.
    fn place(&mut self, server: ServerKey, cx: &mut Context<Self>) -> bool {
        let mut machines = self.draft_machines(cx).into_iter();
        let Some((_, Some(project))) = machines.find(|(key, _)| *key == server) else {
            return false;
        };
        self.edit_picks(cx, |picks| {
            picks.placement = Some(Placement::Auto { settled: true });
        });
        if server != self.key {
            self.move_draft_to(server, Some(project), cx);
        }
        cx.notify();
        true
    }

    /// "Auto balance" in the machine menu, which also asks anew.
    pub fn balance_draft(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.surface_thread_id() else {
            return;
        };
        if crate::composer::has_attachments(&id, cx) {
            let toast = Toast::new(Kind::Warning, t("Keep attachments on this machine"));
            let detail = t(
                "Remove attachments before choosing automatic routing, then attach them on the selected machine.",
            );
            toast::show(toast.description(detail), cx);
            return;
        }
        self.balance = Balance::default();
        self.edit_picks(cx, |picks| {
            picks.placement = Some(Placement::Auto { settled: false });
            if let Some(workspace) = &mut picks.workspace {
                workspace.worktree_path = None;
                workspace.picked = None;
                if !workspace.new_worktree {
                    workspace.chosen = None;
                }
            }
        });
        self.follow_balance(cx);
    }

    /// Loads change while someone types, so a send looks again (`refreshBeforeSend`).
    pub fn balance_before_send(&mut self, cx: &mut Context<Self>) -> BeforeSend {
        let Some(id) = self.surface_thread_id() else {
            return BeforeSend::Ready;
        };
        match self.balances(cx) {
            None => return BeforeSend::Ready,
            Some(false) => {
                self.refuse(self.balance.pending, cx);
                return BeforeSend::Refused;
            }
            Some(true) if crate::composer::has_attachments(&id, cx) => return BeforeSend::Ready,
            Some(true) => {}
        }
        let check = self.check_machines(cx);
        BeforeSend::Wait(cx.spawn(async move |this, cx| {
            let best = choose(&check.await);
            let placed = this.update(cx, |this, cx| {
                if this.surface_thread_id().as_ref() != Some(&id) || this.balances(cx).is_none() {
                    return false;
                }
                let placed = best.is_some_and(|best| this.place(best, cx));
                if !placed {
                    this.refuse(false, cx);
                }
                placed
            });
            placed.unwrap_or(false)
        }))
    }

    /// `loadBalancingSendWarning`.
    fn refuse(&self, pending: bool, cx: &mut Context<Self>) {
        let (title, detail) = if pending {
            (
                t("Checking machine resources"),
                t("Resource checks are still running. You can choose a machine in the composer."),
            )
        } else {
            (
                t("Choose a machine to continue"),
                t(
                    "No eligible machine has available resources. Choose a machine in the composer to override.",
                ),
            )
        };
        toast::show(Toast::new(Kind::Warning, title).description(detail), cx);
    }

    /// A machine picked by hand stays.
    pub fn placed_by_hand(&mut self, cx: &mut Context<Self>) {
        self.edit_picks(cx, |picks| picks.placement = Some(Placement::Manual));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(server: ServerKey, weight: i64, stays: bool, used: f64, free: f64) -> Candidate {
        Candidate {
            server,
            weight,
            stays,
            resources: Some(json!({
                "cpuCount": 8,
                "cpuUtilization": used,
                "totalMemoryBytes": 100,
                "availableMemoryBytes": free,
            })),
        }
    }

    #[test]
    fn the_freest_machine_that_stays_wins() {
        let best = |candidates: &[Candidate]| choose(candidates);
        let (one, two) = (1, 2);
        let idle = machine(1, 50, true, 0.1, 50.);
        assert_eq!(best(&[idle, machine(2, 50, true, 0.8, 50.)]), Some(one));
        // Preferred, but so busy that it still loses.
        let busy = machine(1, 100, true, 0.9, 50.);
        assert_eq!(best(&[busy, machine(2, 25, true, 0., 90.)]), Some(two));
        // One that comes and goes only gets the work when nobody else can.
        let leaves = machine(1, 100, false, 0., 90.);
        assert_eq!(best(&[leaves, machine(2, 25, true, 0.9, 10.)]), Some(two));
        assert_eq!(best(&[machine(1, 50, false, 0.5, 50.)]), Some(one));
        let full = [
            machine(1, 50, true, 0.96, 50.),
            machine(2, 50, true, 0., 5.),
        ];
        assert_eq!(best(&full), None);
    }
}
