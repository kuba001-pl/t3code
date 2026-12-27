//! How far an update of everything is, and what the sidebar says of it (`updateEverything.logic.ts`).

use gpui_kit::SharedString;
use t3_client::t3_protocol::shell::ServerKey;

use super::plan::{Host, servers_to_update};
use crate::i18n::{meaning, t};
use crate::session::Session;
use crate::session::server_update::{Stage, Target, Update, is_behind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Providers,
    Servers,
    /// The app restarts at this time.
    Countdown(i64),
    Installing,
}

/// `UpdateRunMachine`.
#[derive(Clone, Debug)]
pub struct Step {
    pub key: ServerKey,
    pub label: SharedString,
    pub updates_providers: bool,
    pub server: Option<Target>,
    /// The version it was on its way to when this app restarted.
    pub handed_off: Option<String>,
    pub started_at: i64,
    pub is_done: bool,
    pub failure: Option<SharedString>,
    pub provider_failure: Option<SharedString>,
}

impl Step {
    pub fn new(key: ServerKey, label: impl Into<SharedString>, now: i64) -> Self {
        Self {
            key,
            label: label.into(),
            updates_providers: false,
            server: None,
            handed_off: None,
            started_at: now,
            is_done: false,
            failure: None,
            provider_failure: None,
        }
    }

    pub fn is_settled(&self) -> bool {
        self.is_done || self.failure.is_some()
    }

    fn status(&self, phase: Phase, session: &Session) -> StepStatus {
        if self.failure.is_some() {
            StepStatus::Failed
        } else if self.is_done {
            StepStatus::Done
        } else if self.handed_off.is_some() {
            StepStatus::Restarting
        } else if phase == Phase::Providers && self.updates_providers {
            StepStatus::Providers
        } else {
            match session
                .server_update(self.key)
                .filter(|_| self.server.is_some())
            {
                Some(Update::Running(progress)) => match progress.stage {
                    Stage::Restarting => StepStatus::Restarting,
                    Stage::Downloading => StepStatus::Downloading,
                },
                _ => StepStatus::Waiting,
            }
        }
    }
}

/// `UpdateEverythingRun`.
#[derive(Clone, Debug)]
pub struct Run {
    /// Trying a change of the track again takes its plan, which checks each database again.
    pub is_switch: bool,
    /// The version this app restarts into at the end.
    pub app_version: Option<String>,
    pub phase: Phase,
    pub steps: Vec<Step>,
}

impl Run {
    /// Nothing is left to show.
    pub fn is_over(&self) -> bool {
        self.phase == Phase::Servers
            && self.app_version.is_none()
            && self.steps.iter().all(|step| step.is_done)
    }

    pub fn views(&self, session: &Session) -> Vec<StepView> {
        let hosts = Host::all(session);
        let view = |step: &Step| StepView {
            status: step.status(self.phase, session),
            again: again(step, &hosts),
            step: step.clone(),
        };
        self.steps.iter().map(view).collect()
    }

    pub fn seconds_left(&self, now: i64) -> Option<i64> {
        match self.phase {
            Phase::Countdown(at) => Some(((at - now) as f64 / 1000.).ceil().max(0.) as i64),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepStatus {
    Providers,
    Waiting,
    Downloading,
    Restarting,
    Done,
    Failed,
}

impl StepStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Providers => t("updating providers"),
            Self::Waiting => meaning(0x7029_91d0_0430_4b1c, "waiting"),
            Self::Downloading => t("downloading"),
            Self::Restarting => t("restarting"),
            Self::Done => meaning(0xff69_810d_e534_0bfb, "done"),
            Self::Failed => meaning(0x165a_1c9c_cc2c_cb64, "failed"),
        }
    }

    fn is_active(self) -> bool {
        !matches!(self, Self::Done | Self::Failed)
    }

    pub fn is_at_work(self) -> bool {
        self.is_active() && self != Self::Waiting
    }
}

/// How a machine that failed is tried again.
#[derive(Clone, Debug)]
pub enum Again {
    /// It runs that version by now, so only its row is settled.
    Current,
    Update(Target),
}

/// `resolveRestoredRetry`: what this app knew of a machine before it restarted is gone, so the
/// plan is made anew.
fn again(step: &Step, hosts: &[Host]) -> Option<Again> {
    step.failure.as_ref()?;
    if let Some(target) = &step.server {
        return Some(Again::Update(target.clone()));
    }
    let version = step.handed_off.as_deref()?;
    let at = hosts.iter().position(|host| host.key == step.key)?;
    let host = &hosts[at];
    let runs = host.config.filter(|_| host.is_connected);
    let runs = runs.and_then(|config| config["environment"]["serverVersion"].as_str());
    if runs.is_some_and(|runs| !is_behind(runs, version)) {
        return Some(Again::Current);
    }
    let mut servers = servers_to_update(&hosts[at..=at], version);
    servers.targets.pop().map(Again::Update)
}

pub struct StepView {
    pub step: Step,
    pub status: StepStatus,
    pub again: Option<Again>,
}

/// `UpdateRunLocalState` while this app's own update still runs.
#[derive(Clone, Copy)]
pub enum AppPart {
    Downloading(Option<f64>),
    Waiting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Slow,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Offer {
    Later,
    Retry,
    Dismiss,
}

impl Offer {
    pub fn label(self) -> &'static str {
        match self {
            Self::Later => t("Later"),
            Self::Retry => t("Retry"),
            Self::Dismiss => meaning(0xa9c0_09dd_c444_e832, "Dismiss"),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Capsule {
    pub tone: Tone,
    pub label: String,
    /// For how long a machine has been slow.
    pub elapsed: Option<String>,
    pub offer: Option<Offer>,
}

const SLOW_AFTER_MS: i64 = 3 * 60 * 1000;

/// `formatUpdateElapsed`.
pub fn elapsed(ms: i64) -> String {
    let minutes = ms / 60_000;
    match (minutes, minutes / 60) {
        (..1, _) => t("<1m").to_owned(),
        (minutes, 0) => tr!("{minutes}m", minutes),
        (minutes, hours) => tr!("{hours}h {minutes}m", hours, minutes = minutes % 60),
    }
}

/// `describeUpdateCapsule`.
pub fn capsule(run: &Run, steps: &[StepView], app: Option<AppPart>, now: i64) -> Capsule {
    let plain = |label: String| Capsule {
        tone: Tone::Plain,
        label,
        elapsed: None,
        offer: None,
    };
    if let Some(seconds) = run.seconds_left(now) {
        return Capsule {
            offer: Some(Offer::Later),
            ..plain(tr!("Restart in {seconds}s", seconds))
        };
    }
    if run.phase == Phase::Installing {
        return plain(t("Restarting…").to_owned());
    }
    let at_work = steps.iter().filter(|view| view.status.is_at_work());
    let slowest = at_work.min_by_key(|view| view.step.started_at);
    if let Some(slowest) = slowest {
        let spent = now - slowest.step.started_at;
        if spent >= SLOW_AFTER_MS {
            return Capsule {
                tone: Tone::Slow,
                elapsed: Some(elapsed(spent)),
                ..plain(slowest.step.label.to_string())
            };
        }
    }
    let count = |status| steps.iter().filter(|view| view.status == status).count();
    let done = || {
        let (done, total) = (count(StepStatus::Done), steps.len());
        plain(tr!("{done} of {total} updated", done, total))
    };
    if steps.iter().any(|view| view.status.is_active()) {
        return done();
    }
    if let Some(AppPart::Downloading(percent)) = app {
        return plain(match percent {
            None => t("Downloading").to_owned(),
            Some(percent) => tr!("Downloading {percent}%", percent = percent.floor()),
        });
    }
    let mut failed = steps
        .iter()
        .filter(|view| view.status == StepStatus::Failed);
    let label = match (count(StepStatus::Failed), failed.clone().next()) {
        (1, Some(one)) => tr!("{machine} failed", machine = one.step.label),
        (count, Some(_)) => tr!("{count} failed", count),
        _ => return done(),
    };
    let retries = !run.is_switch && failed.any(|view| view.again.is_some());
    Capsule {
        tone: Tone::Failed,
        offer: Some(if retries {
            Offer::Retry
        } else {
            Offer::Dismiss
        }),
        ..plain(label)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(label: &str, status: StepStatus, started_at: i64) -> StepView {
        StepView {
            step: Step::new(1, label.to_owned(), started_at),
            status,
            again: None,
        }
    }

    #[test]
    fn the_capsule_says_the_most_pressing_thing() {
        let now = 10_000_000;
        let mut run = Run {
            is_switch: false,
            app_version: Some("1.0.0".into()),
            phase: Phase::Servers,
            steps: Vec::new(),
        };
        let mut steps = vec![
            view("Desk", StepStatus::Failed, now),
            view("Laptop", StepStatus::Downloading, now - 60_000),
        ];
        let label = |run: &Run, steps: &[StepView], app| capsule(run, steps, app, now);
        assert_eq!(label(&run, &steps, None).label, "0 of 2 updated");
        steps[1].step.started_at = now - 200_000;
        let slow = label(&run, &steps, None);
        assert_eq!(
            (slow.tone, slow.elapsed.as_deref()),
            (Tone::Slow, Some("3m"))
        );
        steps[1].status = StepStatus::Done;
        let app = Some(AppPart::Downloading(Some(41.7)));
        assert_eq!(label(&run, &steps, app).label, "Downloading 41%");
        let failed = label(&run, &steps, None);
        assert_eq!(failed.label, "Desk failed");
        assert_eq!(failed.offer, Some(Offer::Dismiss));
        steps[0].again = Some(Again::Current);
        assert_eq!(label(&run, &steps, None).offer, Some(Offer::Retry));
        run.phase = Phase::Countdown(now + 4_100);
        assert_eq!(label(&run, &steps, None).label, "Restart in 5s");
    }
}
