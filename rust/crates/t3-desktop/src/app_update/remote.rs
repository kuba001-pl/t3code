//! Updates of this app that a client on another machine asks this computer's server for
//! (`DesktopRemoteUpdates.ts`, `remoteUpdateFlow.ts`): a request finds and downloads the update,
//! and a second one restarts into it.

use std::time::Duration;

use gpui_kit::{App, AppContext as _, AsyncApp, Context, Entity, Subscription, WeakEntity};
use serde::Deserialize;
use serde_json::{Value, json};
use t3_client::t3_protocol::semver::compare_versions;
use tokio::sync::{broadcast, mpsc, oneshot};

use super::state::Step as Failed;
use super::{AppUpdate, State, Status, Track};
use crate::VERSION;
use crate::local_server::Wire;

const RETRY_DELAY: Duration = Duration::from_millis(250);
const PREPARED_MS: i64 = 5 * 60_000;
const MOST_CHECKS: u32 = 2;
const MOST_DOWNLOADS: u32 = 3;
const NOT_PREPARED: &str = "This desktop update is no longer prepared.";

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    #[serde(rename = "type")]
    kind: String,
    request_id: String,
    /// A change of the track, and the release its database check passed for.
    channel: Option<Track>,
    target_version: Option<String>,
}

enum Phase {
    Ready { until: i64 },
    Committing,
    Failed(String),
}

/// A download that waits for the word to restart.
struct Prepared {
    request: Request,
    version: String,
    phase: Phase,
}

struct Remote {
    updates: Entity<AppUpdate>,
    reports: broadcast::Sender<String>,
    /// The request the state's changes are reported for.
    reported: Option<String>,
    running: Option<(String, oneshot::Sender<()>)>,
    /// Taken back before their turn came.
    cancelled: Vec<String>,
    prepared: Option<Prepared>,
    last: Option<State>,
    _watch: Subscription,
}

pub fn listen(updates: &Entity<AppUpdate>, wire: Wire, cx: &mut App) {
    let Wire {
        mut requests,
        reports,
    } = wire;
    let remote = cx.new(|cx| Remote {
        reports,
        reported: None,
        running: None,
        cancelled: Vec::new(),
        prepared: None,
        last: None,
        _watch: cx.observe(updates, |this: &mut Remote, updates, cx| {
            this.changed(&updates.read(cx).state.clone());
        }),
        updates: updates.clone(),
    });
    cx.spawn(async move |cx: &mut AsyncApp| {
        let (next, mut turns) = mpsc::unbounded_channel::<Request>();
        let weak = remote.downgrade();
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Some(request) = turns.recv().await {
                prepare(&weak, request, cx).await;
            }
        })
        .detach();
        while let Some(request) = requests.recv().await {
            let Ok(request) = serde_json::from_value::<Request>(request) else {
                continue;
            };
            match request.kind.as_str() {
                "requestDesktopUpdate" => {
                    let _ = next.send(request);
                }
                "cancelDesktopUpdate" => {
                    remote.update(cx, |this, _| this.cancel(request.request_id));
                }
                "commitDesktopUpdate" => {
                    remote.update(cx, |this, cx| this.commit(request.request_id, cx));
                }
                _ => {}
            }
        }
    })
    .detach();
}

#[derive(Clone, Copy, Debug, Default)]
struct Attempts {
    checks: u32,
    downloads: u32,
}

#[derive(Debug, PartialEq)]
enum Next {
    Check,
    Download,
    Install,
    Wait,
    UpToDate,
    Fail(String),
}

/// `nextRemoteDesktopUpdateStep`: what the app found on its own is stale until this request
/// looked itself.
fn next(state: &State, tried: Attempts) -> Next {
    let or = |text: &str| Next::Fail(state.message.clone().unwrap_or_else(|| text.to_owned()));
    if !state.enabled || state.status == Status::Disabled {
        return or("Automatic updates are disabled on this machine.");
    }
    // To install once more what did not apply would interrupt threads for nothing.
    if let Some(version) = state
        .not_applied
        .as_ref()
        .filter(|_| state.offers_not_applied())
    {
        return match tried.checks {
            0 => Next::Check,
            _ => Next::Fail(format!(
                "Update {version} did not apply on this machine. Retry it from the desktop app there."
            )),
        };
    }
    if state.is_installable() {
        return Next::Install;
    }
    match state.status {
        Status::Downloading | Status::Checking => Next::Wait,
        Status::Available if tried.downloads >= MOST_DOWNLOADS => {
            or("The desktop app failed to download the update.")
        }
        Status::Available => Next::Download,
        Status::UpToDate | Status::Error if tried.checks == 0 => Next::Check,
        Status::UpToDate => Next::UpToDate,
        Status::Error => or("The desktop app update failed."),
        _ if tried.checks >= MOST_CHECKS => {
            Next::Fail("The desktop app did not report an update result.".into())
        }
        _ => Next::Check,
    }
}

impl Remote {
    fn report(&self, state: &State, request: &str, end: Option<Value>) {
        let mut report = json!({
            "version": 1,
            "type": "desktopUpdateStatus",
            "requestId": request,
            "state": state,
        });
        for (name, value) in end.iter().flat_map(|end| end.as_object()).flatten() {
            report[name] = value.clone();
        }
        // Nobody listens while the server starts again.
        let _ = self.reports.send(report.to_string());
    }

    fn fail(&self, state: &State, request: &str, reason: &str) {
        let mut end = json!({ "outcome": "failed" });
        if !reason.trim().is_empty() {
            end["reason"] = json!(reason.trim());
        }
        self.report(state, request, Some(end));
    }

    fn changed(&mut self, state: &State) {
        if self.last.as_ref() == Some(state) {
            return;
        }
        self.last = Some(state.clone());
        if let Some(request) = &self.reported {
            self.report(state, request, None);
        }
        if state.error_context == Some(Failed::Install) {
            let reason = state.message.clone();
            self.commit_failed(state, reason);
        }
    }

    /// Says once why a restart that was agreed to did not happen.
    fn commit_failed(&mut self, state: &State, reason: Option<String>) {
        let committing = self.prepared.as_mut();
        let Some(prepared) =
            committing.filter(|prepared| matches!(prepared.phase, Phase::Committing))
        else {
            return;
        };
        let reason = reason.filter(|reason| !reason.trim().is_empty());
        let reason =
            reason.unwrap_or_else(|| "The desktop app failed to install the update.".to_owned());
        prepared.phase = Phase::Failed(reason.clone());
        let request = prepared.request.request_id.clone();
        self.fail(state, &request, &reason);
    }

    fn cancel(&mut self, request: String) {
        let running = self.running.take_if(|(running, _)| *running == request);
        if let Some((_, stop)) = running {
            let _ = stop.send(());
            return;
        }
        let ours = |prepared: &Prepared| prepared.request.request_id == request;
        if self.prepared.as_ref().is_some_and(ours) {
            self.prepared
                .take_if(|prepared| matches!(prepared.phase, Phase::Ready { .. }));
            return;
        }
        self.cancelled.retain(|known| *known != request);
        self.cancelled.push(request);
    }

    /// Takes a request on, unless an update waits for its restart. Its cancellation, if it runs.
    fn begin(&mut self, request: &Request, cx: &App) -> Option<oneshot::Receiver<()>> {
        let id = &request.request_id;
        if let Some(at) = self.cancelled.iter().position(|known| known == id) {
            self.cancelled.remove(at);
            return None;
        }
        let state = self.updates.read(cx).state.clone();
        let here = state.downloaded_version.as_deref();
        let now = crate::time::now_ms();
        self.prepared.take_if(|prepared| {
            matches!(prepared.phase, Phase::Ready { until } if until <= now)
                || matches!(prepared.phase, Phase::Ready { .. })
                    && here != Some(prepared.version.as_str())
        });
        match &self.prepared {
            Some(Prepared {
                request: known,
                phase: Phase::Ready { .. },
                ..
            }) if known.channel == request.channel
                && known.target_version == request.target_version =>
            {
                let end = json!({
                    "outcome": "ready-to-install",
                    "preparedRequestId": known.request_id,
                });
                self.report(&state, id, Some(end));
                return None;
            }
            Some(Prepared {
                phase: Phase::Ready { .. } | Phase::Committing,
                ..
            }) => {
                self.fail(
                    &state,
                    id,
                    "A prepared desktop update is already in progress.",
                );
                return None;
            }
            _ => {}
        }
        let (stop, stopped) = oneshot::channel();
        self.running = Some((id.clone(), stop));
        self.reported = Some(id.clone());
        Some(stopped)
    }

    fn commit(&mut self, request: String, cx: &mut Context<Self>) {
        let state = self.updates.read(cx).state.clone();
        let now = crate::time::now_ms();
        let known = (self.prepared.as_mut())
            .filter(|prepared| prepared.request.request_id == request)
            .filter(|prepared| !matches!(prepared.phase, Phase::Ready { until } if until <= now));
        let Some(prepared) = known else {
            return self.fail(&state, &request, NOT_PREPARED);
        };
        match &prepared.phase {
            Phase::Committing => return,
            Phase::Failed(reason) => {
                let reason = reason.clone();
                return self.fail(&state, &request, &reason);
            }
            Phase::Ready { .. } => prepared.phase = Phase::Committing,
        }
        let version = prepared.version.clone();
        self.reported = Some(request.clone());
        if state.downloaded_version.as_ref() != Some(&version) {
            self.reported = None;
            return self.commit_failed(&state, Some(NOT_PREPARED.into()));
        }
        let installed = self
            .updates
            .update(cx, |updates, cx| updates.install(Some(version.clone()), cx));
        cx.spawn(async move |this, cx| {
            let done = installed.await;
            let _ = this.update(cx, |this, cx| {
                if this.reported.as_ref() == Some(&request) {
                    this.reported = None;
                }
                let updates = this.updates.read(cx);
                let state = updates.state.clone();
                // Somebody at that machine restarts it already.
                let joins = !done.accepted
                    && updates.is_installing()
                    && state.downloaded_version.as_ref() == Some(&version);
                if !joins {
                    let reason = state.message.clone();
                    let reason = reason
                        .or_else(|| Some("The desktop app could not start the install.".into()));
                    this.commit_failed(&state, reason);
                }
            });
        })
        .detach();
    }
}

async fn prepare(this: &WeakEntity<Remote>, request: Request, cx: &mut AsyncApp) {
    let begun = this.update(cx, |this, cx| this.begin(&request, cx));
    let Ok(Some(stopped)) = begun else {
        return;
    };
    let mut own = cx.clone();
    tokio::select! {
        _ = stopped => {}
        _ = work(this, &request, &mut own) => {}
    }
    let id = &request.request_id;
    let _ = this.update(cx, |this, _| {
        this.running.take_if(|(running, _)| running == id);
        this.reported.take_if(|reported| reported == id);
    });
}

async fn work(this: &WeakEntity<Remote>, request: &Request, cx: &mut AsyncApp) -> Option<()> {
    let id = request.request_id.as_str();
    let updates = this.read_with(cx, |this, _| this.updates.clone()).ok()?;
    let state = |cx: &mut AsyncApp| cx.update(|cx| updates.read(cx).state.clone());
    let ends = |outcome: &str, cx: &mut AsyncApp| {
        let state = state(cx);
        this.read_with(cx, |this, _| {
            this.report(&state, id, Some(json!({ "outcome": outcome })));
        })
        .ok()
    };
    let fails = |reason: &str, cx: &mut AsyncApp| {
        let state = state(cx);
        this.read_with(cx, |this, _| this.fail(&state, id, reason))
            .ok()
    };
    // The track is what the user wants, and stays when the rest fails: without a checked release
    // the other track offers nothing.
    if let Some(track) = request.channel {
        let least = request.target_version.clone();
        let changed = cx
            .update(|cx| updates.update(cx, |updates, cx| updates.change_track(track, least, cx)));
        if let Err(reason) = changed.await {
            return fails(&reason, cx);
        }
        // Only the track was missing. A newer build would restart the app unasked.
        if request.target_version.as_deref() == Some(VERSION) {
            return ends("up-to-date", cx);
        }
    }
    let crosses = request.target_version.is_some()
        && request.channel.is_some_and(|track| track != Track::own());
    let mut tried = Attempts::default();
    loop {
        let now = state(cx);
        let is_refused = match next(&now, tried) {
            Next::Wait => true,
            Next::Check => {
                let checked = cx
                    .update(|cx| updates.update(cx, |updates, cx| updates.check(crosses, cx)))
                    .await;
                tried.checks += u32::from(checked);
                !checked
            }
            Next::Download => {
                let done = cx.update(|cx| updates.update(cx, AppUpdate::download));
                let done = done.await;
                tried.downloads += u32::from(done.accepted);
                !done.accepted
            }
            Next::Install if cx.update(|cx| updates.read(cx).is_busy()) => true,
            Next::Install => {
                let Some(version) = now.downloaded_version.clone() else {
                    return fails("The desktop app lost the downloaded update.", cx);
                };
                let kept = this.update(cx, |this, _| {
                    this.prepared = Some(Prepared {
                        request: request.clone(),
                        version,
                        phase: Phase::Ready {
                            until: crate::time::now_ms() + PREPARED_MS,
                        },
                    });
                });
                kept.ok()?;
                return ends("ready-to-install", cx);
            }
            Next::UpToDate => {
                let target = request.target_version.as_deref();
                return match target {
                    Some(target) if crosses || compare_versions(VERSION, target).is_lt() => {
                        fails(&format!("The desktop app found no build of {target}."), cx)
                    }
                    _ => ends("up-to-date", cx),
                };
            }
            Next::Fail(reason) => return fails(&reason, cx),
        };
        if is_refused {
            cx.background_executor().timer(RETRY_DELAY).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_looks_itself_and_gives_up_in_the_end() {
        let tried = |checks, downloads| Attempts { checks, downloads };
        let mut state = State::new(Track::own(), None);
        assert_eq!(next(&state, tried(0, 0)), Next::Check);
        assert!(matches!(next(&state, tried(2, 0)), Next::Fail(_)));
        state.found_nothing();
        assert_eq!(next(&state, tried(0, 0)), Next::Check);
        assert_eq!(next(&state, tried(1, 0)), Next::UpToDate);
        state.found("99.0.0".into(), super::super::notes::Notes::default());
        assert_eq!(next(&state, tried(1, 2)), Next::Download);
        state.download_failed("No space left".into());
        assert_eq!(
            next(&state, tried(1, 3)),
            Next::Fail("No space left".into())
        );
        state.downloaded("99.0.0".into());
        assert_eq!(next(&state, tried(1, 1)), Next::Install);
        // It was installed once and this version came back.
        state.not_applied = Some("99.0.0".into());
        assert_eq!(next(&state, tried(0, 0)), Next::Check);
        assert!(matches!(next(&state, tried(1, 0)), Next::Fail(_)));
        let off = State::new(Track::own(), Some("Off here.".into()));
        assert_eq!(next(&off, tried(0, 0)), Next::Fail("Off here.".into()));
    }
}
