//! Runs a plan (`runUpdateEverything`, `updateEverythingRun.tsx`): the agents' programs before the
//! servers, which restart, and this app last. What is still running then is followed by the next
//! start of the app.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use futures_util::future::join_all;
use gpui_kit::{AsyncApp, Context, Task, WeakEntity};
use serde::{Deserialize, Serialize};
use t3_client::t3_protocol::semver::compare_versions;
use t3_client::t3_protocol::shell::ServerKey;
use tokio::sync::oneshot;

use super::plan::{Counts, Release, joined, updated_sentence};
use super::progress::{Again, Phase, Run, Step};
use super::providers::{self, Candidate};
use super::{Everything, Plan};
use crate::VERSION;
use crate::app_update::{self, Problem, Track};
use crate::i18n::t;
use crate::local_server::Home;
use crate::session::release_channel;
use crate::session::server_update::{Outcome, Progress, Stage, Target, Update};
use crate::toast::{self, Kind, Toast};

const RESTART_DELAY_MS: i64 = 5_000;
const HAND_OVER_POLL: Duration = Duration::from_millis(200);
const SAVED: &str = "update-everything-result.json";
const SAVED_FOR_MS: i64 = 10 * 60 * 1000;

/// `UpdateEverythingResult`.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct Totals {
    local_version: Option<String>,
    updated_servers: usize,
    updated_providers: usize,
    failures: Vec<String>,
}

/// What the next start of the app says, and which servers it follows.
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Saved {
    saved_at: i64,
    #[serde(flatten)]
    totals: Totals,
    handed_off: Vec<HandedOff>,
    track_switch: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct HandedOff {
    environment_id: String,
    label: String,
    target_version: String,
    started_at: i64,
    update_id: Option<String>,
}

impl Totals {
    /// `getUpdateEverythingToastView`.
    fn show(&self, restarting: &[String], cx: &mut gpui_kit::App) {
        let updated = updated_sentence(Counts {
            app: self.local_version.as_deref() == Some(VERSION),
            servers: self.updated_servers,
            providers: self.updated_providers,
            provider_machines: 0,
        });
        let mut lines = self.failures.clone();
        if !restarting.is_empty() {
            lines.push(tr!(
                "{machines} are still restarting.",
                count = restarting.len(),
                machines = joined(restarting)
            ));
        }
        let (kind, title) = match (self.failures.is_empty(), updated) {
            (true, None) => return,
            (true, Some(updated)) => (Kind::Success, updated),
            (false, updated) => {
                let title = updated.unwrap_or_else(|| t("Update failed").to_owned());
                (Kind::Error, title)
            }
        };
        let mut toast = Toast::new(kind, title);
        if !lines.is_empty() {
            toast = toast.description(lines.join("\n"));
        }
        toast::show(toast, cx);
    }

    fn count(&mut self, label: &str, outcome: &Outcome) {
        match outcome {
            Outcome::Updated(_) => self.updated_servers += 1,
            Outcome::Failed(message) => self.failures.push(format!("{label}: {message}")),
            Outcome::Skipped => {}
        }
    }

    fn miss(&mut self, problem: &Problem) {
        let failure = format!("{}: {}", problem.title, problem.detail);
        self.failures.push(tr!("This app: {failure}", failure));
    }
}

fn saved_path() -> Option<std::path::PathBuf> {
    Some(Home::own()?.state.join(SAVED))
}

fn forget() {
    if let Some(path) = saved_path() {
        let _ = std::fs::remove_file(path);
    }
}

fn take_saved() -> Option<Saved> {
    let path = saved_path()?;
    let text = std::fs::read(&path).ok()?;
    let _ = std::fs::remove_file(path);
    let saved: Saved = serde_json::from_slice(&text).ok()?;
    (crate::time::now_ms() - saved.saved_at < SAVED_FOR_MS).then_some(saved)
}

/// `acceptsTrackSwitchRelease`: a build of the track that is at least the one whose database
/// check passed, since later ones only add migrations.
pub fn is_covered(found: &str, release: &Release) -> bool {
    let channel = match release.track {
        Track::Stable => "stable",
        Track::Nightly => "nightly",
    };
    release_channel(found) == channel && compare_versions(found, &release.version).is_ge()
}

/// Downloads this app's update and says whether it is there.
async fn download(cx: &mut AsyncApp) -> Result<bool, Problem> {
    let updates = cx.update(|cx| app_update::of(cx));
    let Some(updates) = updates else {
        return Ok(false);
    };
    cx.update(|cx| updates.update(cx, app_update::AppUpdate::download_here))
        .await
}

/// Restarts into this app's update; comes back only when that did not happen.
async fn install(release: Option<Release>, cx: &mut AsyncApp) -> Result<bool, Problem> {
    let updates = cx.update(|cx| app_update::of(cx));
    let Some(updates) = updates else {
        return Ok(false);
    };
    let here = cx.update(|cx| updates.read(cx).state.downloaded_version.clone());
    // Only a build the database check covers, and by name, so that nothing replaces it.
    let expected = match release {
        None => None,
        Some(release) => {
            let version = &release.version;
            match here {
                Some(here) if is_covered(&here, &release) => Some(here),
                here => {
                    let detail = match here {
                        None => tr!(
                            "This app downloaded nothing, not {version} or newer.",
                            version
                        ),
                        Some(downloaded) => tr!(
                            "This app downloaded {downloaded}, not {version} or newer.",
                            downloaded,
                            version
                        ),
                    };
                    let title = t("Could not install update");
                    return Err(Problem { title, detail });
                }
            }
        }
    };
    cx.update(|cx| updates.update(cx, |updates, cx| updates.install_here(expected, cx)))
        .await
}

impl Everything {
    pub fn start(&mut self, plan: Plan, cx: &mut Context<Self>) {
        let now = crate::time::now_ms();
        let session = self.session.read(cx);
        let mut steps: Vec<Step> = Vec::new();
        for (key, _) in &plan.providers {
            let mut step = Step::new(*key, session.machine(*key).saved.label.clone(), now);
            step.updates_providers = true;
            steps.push(step);
        }
        for target in &plan.servers.targets {
            let at = steps.iter().position(|step| step.key == target.key);
            let at = at.unwrap_or_else(|| {
                steps.push(Step::new(target.key, target.label.clone(), now));
                steps.len() - 1
            });
            steps[at].server = Some(target.clone());
        }
        self.run = Some(Run {
            is_switch: plan.release.is_some(),
            app_version: plan.app_version.clone(),
            phase: Phase::Providers,
            steps,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            execute(&this, plan, cx).await;
        })
        .detach();
    }

    fn change(&mut self, change: impl FnOnce(&mut Run), cx: &mut Context<Self>) {
        if let Some(run) = &mut self.run {
            change(run);
            if run.is_over() {
                self.run = None;
            }
            cx.notify();
        }
    }

    /// `settleUpdateRunMachine`.
    fn settle(
        &mut self,
        key: ServerKey,
        failure: Option<String>,
        change: impl FnOnce(&mut Step),
        cx: &mut Context<Self>,
    ) {
        self.change(
            |run| {
                if let Some(step) = run.steps.iter_mut().find(|step| step.key == key) {
                    step.is_done = failure.is_none();
                    step.failure = failure.map(Into::into);
                    change(step);
                }
            },
            cx,
        );
    }

    /// The user wants to go on working.
    pub fn postpone(&mut self) {
        if let Some(restart) = self.restart.take() {
            let _ = restart.send(false);
        }
    }

    pub fn dismiss_settled(&mut self, cx: &mut Context<Self>) {
        self.change(|run| run.steps.retain(|step| !step.is_settled()), cx);
    }

    /// `retryFailedUpdateRunServers`.
    pub fn retry(&mut self, cx: &mut Context<Self>) {
        let Some(run) = &self.run else {
            return;
        };
        let views = run.views(self.session.read(cx));
        let session = self.session.clone();
        for (step, again) in views
            .into_iter()
            .filter_map(|view| Some((view.step, view.again?)))
        {
            let key = step.key;
            let version = match &again {
                Again::Update(target) => Some(target.version.clone()),
                Again::Current => None,
            };
            let runs = session.read(cx).machine(key).server_version();
            // A server that came back with it all the same refuses it a second time.
            let is_there = version.is_none_or(|version| {
                runs.is_some_and(|runs| !crate::session::server_update::is_behind(runs, &version))
            });
            let provider_failure = step.provider_failure.map(|failure| failure.to_string());
            let target = match again {
                Again::Update(target) if !is_there => target,
                _ => {
                    self.settle(key, provider_failure, |step| step.server = None, cx);
                    continue;
                }
            };
            self.change(
                |run| {
                    if let Some(step) = run.steps.iter_mut().find(|step| step.key == key) {
                        step.server = Some(target.clone());
                        step.handed_off = None;
                        step.failure = None;
                        step.is_done = false;
                        step.started_at = crate::time::now_ms();
                    }
                },
                cx,
            );
            let done = session.update(cx, |session, cx| session.start_update(target, cx));
            cx.spawn(async move |this, cx| {
                let done = done.await;
                let _ = this.update(cx, |this, cx| {
                    let is_updated = matches!(done, Outcome::Updated(_));
                    let failure = match done {
                        Outcome::Updated(_) => provider_failure,
                        Outcome::Failed(message) => Some(message),
                        Outcome::Skipped => Some(t("Could not start the update").to_owned()),
                    };
                    let clear = |step: &mut Step| {
                        if is_updated {
                            step.server = None;
                        }
                    };
                    this.settle(key, failure, clear, cx);
                });
            })
            .detach();
        }
    }

    /// The download that is ready restarts the app on its own.
    pub fn restart_now(&mut self, cx: &mut Context<Self>) {
        let updates = app_update::of(cx);
        let version =
            updates.and_then(|updates| updates.read(cx).state.version().map(str::to_owned));
        self.save(
            &Totals {
                local_version: version,
                ..Default::default()
            },
            cx,
        );
        cx.spawn(async move |_, cx| {
            let done = install(None, cx).await;
            forget();
            if let Err(problem) = done {
                cx.update(|cx| problem.show(cx));
            }
        })
        .detach();
    }

    /// `saveUpdateEverythingResult`.
    fn save(&self, totals: &Totals, cx: &gpui_kit::App) {
        let session = self.session.read(cx);
        let steps = self.run.iter().flat_map(|run| &run.steps);
        let handed_off = steps
            .filter(|step| !step.is_settled())
            .filter_map(|step| {
                let progress = match session.server_update(step.key) {
                    Some(Update::Running(progress)) => Some(progress),
                    _ => None,
                };
                // Only the update itself knows what a desktop app found on its own.
                let version = (step.handed_off.as_ref())
                    .or(progress.map(|progress| &progress.version))
                    .or(step.server.as_ref().map(|target| &target.version))?;
                Some(HandedOff {
                    environment_id: session.machine(step.key).environment_id()?.to_owned(),
                    label: step.label.to_string(),
                    target_version: version.clone(),
                    started_at: step.started_at,
                    update_id: progress.and_then(|progress| progress.id.clone()),
                })
            })
            .collect();
        let saved = Saved {
            saved_at: crate::time::now_ms(),
            totals: totals.clone(),
            handed_off,
            track_switch: self.run.as_ref().is_some_and(|run| run.is_switch),
        };
        if let Some(path) = saved_path()
            && let Ok(text) = serde_json::to_vec(&saved)
            && let Err(error) = crate::credentials::write_private(&path, &text)
        {
            eprintln!("could not keep the outcome of the update: {error}");
        }
    }

    /// `startDesktopUpdateLaunchNotice`: says how the run ended that restarted the app, and
    /// follows the servers that were still at it.
    pub(super) fn resume(&mut self, cx: &mut Context<Self>) {
        let Some(saved) = take_saved() else {
            return;
        };
        let labels: Vec<String> = saved
            .handed_off
            .iter()
            .map(|one| one.label.clone())
            .collect();
        saved.totals.show(&labels, cx);
        let session = self.session.clone();
        let followed: Vec<(ServerKey, HandedOff)> = saved
            .handed_off
            .into_iter()
            .filter_map(|one| {
                let machine = session.read(cx).machine_by_id(&one.environment_id)?;
                Some((machine.key, one))
            })
            .collect();
        if followed.is_empty() {
            return;
        }
        let steps = followed.iter().map(|(key, one)| {
            let mut step = Step::new(*key, one.label.clone(), one.started_at);
            step.handed_off = Some(one.target_version.clone());
            step
        });
        self.run = Some(Run {
            is_switch: saved.track_switch,
            app_version: None,
            phase: Phase::Servers,
            steps: steps.collect(),
        });
        cx.notify();
        let ends = followed.into_iter().map(|(key, one)| {
            let progress = Progress {
                stage: Stage::Restarting,
                version: one.target_version,
                id: one.update_id,
            };
            let end = session.update(cx, |session, cx| {
                session.follow_update(key, progress, one.started_at, cx)
            });
            (key, one.label, end)
        });
        let ends: Vec<(ServerKey, String, Task<Outcome>)> = ends.collect();
        cx.spawn(async move |this, cx| {
            let mut totals = Totals::default();
            let ends = ends.into_iter().map(|(key, label, end)| {
                let (this, mut cx) = (this.clone(), cx.clone());
                async move {
                    let end = end.await;
                    let failure = match &end {
                        Outcome::Failed(message) => Some(message.clone()),
                        _ => None,
                    };
                    let _ = this.update(&mut cx, |this, cx| this.settle(key, failure, |_| {}, cx));
                    (label, end)
                }
            });
            for (label, end) in join_all(ends).await {
                totals.count(&label, &end);
            }
            cx.update(|cx| totals.show(&[], cx));
        })
        .detach();
    }
}

/// Updates the agents' programs everywhere, and what failed by machine.
async fn update_providers(
    this: &WeakEntity<Everything>,
    asked: Vec<(ServerKey, Vec<Candidate>)>,
    cx: &mut AsyncApp,
) -> Option<(
    Vec<(ServerKey, providers::Outcome)>,
    HashMap<ServerKey, String>,
)> {
    let started = this.read_with(cx, |this, cx| {
        let session = this.session.read(cx);
        let mut started = Vec::new();
        for (key, candidates) in asked {
            let machine = session.machine(key);
            let (Some(client), label) = (machine.client(), &machine.saved.label) else {
                continue;
            };
            for candidate in candidates {
                let done = providers::update(client.clone(), label.clone(), candidate);
                started.push((key, crate::bridge::spawn(done)));
            }
        }
        started
    });
    let done = started.ok()?.into_iter().map(|(key, done)| async move {
        let done = done.await.unwrap_or(providers::Outcome::Interrupted);
        (key, done)
    });
    let outcomes = join_all(done).await;
    let mut failures = HashMap::new();
    for (key, outcome) in &outcomes {
        let failure = match outcome {
            providers::Outcome::Updated { .. } => continue,
            providers::Outcome::Failed(line) => line.clone(),
            providers::Outcome::Interrupted => t("Provider update interrupted").to_owned(),
        };
        failures.insert(*key, failure);
    }
    Some((outcomes, failures))
}

async fn execute(this: &WeakEntity<Everything>, plan: Plan, cx: &mut AsyncApp) -> Option<()> {
    let session = this.read_with(cx, |this, _| this.session.clone()).ok()?;
    let mut totals = Totals::default();
    let targets = plan.servers.targets;
    let updates_providers = !plan.providers.is_empty();
    let staged: Vec<_> = cx.update(|cx| {
        let session = session.read(cx);
        let stage = |target: &Target| {
            let staged = updates_providers.then(|| session.stage_update(target));
            cx.background_executor().spawn(async move {
                if let Some(staged) = staged {
                    staged.await;
                }
            })
        };
        targets.iter().map(stage).collect()
    });

    let finished = Rc::new(RefCell::new(Vec::<(ServerKey, String, Outcome)>::new()));
    let servers = {
        let (finished, mut cx) = (finished.clone(), cx.clone());
        async move {
            let cx = &mut cx;
            let (outcomes, failures) = update_providers(this, plan.providers, cx).await?;
            let now = crate::time::now_ms();
            let changed = this.update(cx, |this, cx| {
                let steps = this.run.as_ref().map(|run| run.steps.clone());
                for step in steps.unwrap_or_default() {
                    if step.server.is_none() {
                        this.settle(step.key, failures.get(&step.key).cloned(), |_| {}, cx);
                    }
                }
                this.change(
                    |run| {
                        run.phase = Phase::Servers;
                        for step in run.steps.iter_mut().filter(|step| step.server.is_some()) {
                            step.started_at = now;
                        }
                    },
                    cx,
                );
            });
            changed.ok()?;
            let updates: Vec<Task<()>> = targets
                .iter()
                .zip(staged)
                .map(|(target, staged)| {
                    let (this, session) = (this.clone(), session.clone());
                    let (target, finished) = (target.clone(), finished.clone());
                    let failure = failures.get(&target.key).cloned();
                    cx.spawn(async move |cx| {
                        staged.await;
                        let label = target.label.clone();
                        let key = target.key;
                        let done = cx.update(|cx| {
                            session.update(cx, |session, cx| session.start_update(target, cx))
                        });
                        let done = done.await;
                        let _ = this.update(cx, |this, cx| {
                            let is_updated = !matches!(done, Outcome::Failed(_));
                            let shown = match &done {
                                Outcome::Failed(message) => Some(message.clone()),
                                _ => failure.clone(),
                            };
                            let change = |step: &mut Step| {
                                step.provider_failure = failure.map(Into::into);
                                if is_updated {
                                    step.server = None;
                                }
                            };
                            this.settle(key, shown, change, cx);
                        });
                        finished.borrow_mut().push((key, label, done));
                    })
                })
                .collect();
            // This app can restart while a server does: the next start follows that one.
            loop {
                let is_waiting = cx.update(|cx| {
                    let session = session.read(cx);
                    let finished = finished.borrow();
                    targets.iter().any(|target| {
                        let is_finished = finished.iter().any(|(key, ..)| *key == target.key);
                        let is_restarting = matches!(
                            session.server_update(target.key),
                            Some(Update::Running(progress)) if progress.stage == Stage::Restarting
                        );
                        !is_finished && !is_restarting
                    })
                });
                if !is_waiting {
                    return Some((outcomes, updates));
                }
                cx.background_executor().timer(HAND_OVER_POLL).await;
            }
        }
    };
    let downloads = async {
        match plan.downloads_app {
            true => download(&mut cx.clone()).await,
            false => Ok(true),
        }
    };
    let (is_here, servers) = tokio::join!(downloads, servers);
    let (outcomes, updates) = servers?;
    totals.updated_providers = providers::count_updated(&outcomes);
    let is_here = is_here.unwrap_or_else(|problem| {
        totals.miss(&problem);
        false
    });
    let provider_lines = outcomes
        .into_iter()
        .filter_map(|(_, outcome)| match outcome {
            providers::Outcome::Failed(line) => Some(line),
            _ => None,
        });
    let provider_lines: Vec<String> = provider_lines.collect();
    let sum = |app: &Totals| {
        let mut sum = app.clone();
        for (_, label, outcome) in finished.borrow().iter() {
            sum.count(label, outcome);
        }
        sum.failures.extend(provider_lines.iter().cloned());
        sum
    };
    if is_here && plan.app_version.is_some() && wants_restart(this, cx).await {
        let installs = this.update(cx, |this, cx| {
            this.change(|run| run.phase = Phase::Installing, cx);
            let saved = Totals {
                local_version: plan.app_version,
                ..sum(&totals)
            };
            this.save(&saved, cx);
        });
        installs.ok()?;
        let done = install(plan.release, cx).await;
        forget();
        if let Err(problem) = done {
            totals.miss(&problem);
        }
    }
    let closed = this.update(cx, |this, cx| {
        let close = |run: &mut Run| {
            run.phase = Phase::Servers;
            run.app_version = None;
        };
        this.change(close, cx);
    });
    closed.ok()?;
    join_all(updates).await;
    let totals = sum(&totals);
    cx.update(|cx| totals.show(&[], cx));
    Some(())
}

/// Counts down, which the user can stop (`waitForUpdateRestart`).
async fn wants_restart(this: &WeakEntity<Everything>, cx: &mut AsyncApp) -> bool {
    let (decide, decided) = oneshot::channel();
    let shown = this.update(cx, |this, cx| {
        this.restart = Some(decide);
        let at = crate::time::now_ms() + RESTART_DELAY_MS;
        this.change(|run| run.phase = Phase::Countdown(at), cx);
    });
    let delay = Duration::from_millis(RESTART_DELAY_MS as u64);
    let restarts = tokio::select! {
        () = cx.background_executor().timer(delay) => true,
        decided = decided => decided.unwrap_or(false),
    };
    let _ = this.update(cx, |this, _| this.restart = None);
    shown.is_ok() && restarts
}
