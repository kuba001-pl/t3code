//! Updates of this app (`DesktopUpdates.ts`): when it looks for one, and in which order checking,
//! downloading, installing and changing the track wait for each other or refuse.

mod helper;
mod notes;
mod remote;
mod sleep;
mod state;

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use gpui_kit::{
    App, AppContext as _, AsyncApp, Context, Entity, EventEmitter, Global, SharedString, Task,
    WeakEntity,
};
use serde::Deserialize;
use t3_client::t3_protocol::semver::compare_versions;

use crate::VERSION;
use crate::i18n::t;
use crate::local_server::{self, Home};
use crate::toast::{self, Kind, Toast};
pub use helper::{Line, ask};
pub use state::{Action, State, Status, Track, mismatch_text};

/// Given by the updater that started this version: the file that says it works.
const UPDATED: &str = "--updated";
const RECORD: &str = "desktop-update-install.json";
const RESTART_MARKER: &str = "desktop-update-restart";
const PROGRESS_MARKER: &str = "desktop-update-in-progress";
/// How long SSH launches wait for the server of the next version.
const PROGRESS_MARKER_MS: i64 = 60_000;
/// A restart without an outcome by then ended without one, as after a power loss.
const APPLY_GRACE_MS: i64 = 5 * 60_000;
const STARTUP_DELAY: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
const RETRY_DELAY: Duration = Duration::from_secs(2 * 60);
const CHECK_WAIT: Duration = Duration::from_secs(90);
const TRACK_WAIT: Duration = Duration::from_secs(30);
const WAIT_POLL: Duration = Duration::from_millis(100);
const RELEASES: &str = "https://github.com/pingdotgg/t3code/releases";

/// What the updater is at. One thing at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Work {
    Check,
    Download,
    Install,
    Track,
}

impl Work {
    fn name(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Download => "download",
            Self::Install => "install",
            Self::Track => "channel",
        }
    }
}

enum Admission {
    Admitted,
    Refused,
    /// A check may still change the answer.
    Wait,
}

/// `DesktopUpdateActionResult`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub accepted: bool,
    pub completed: bool,
}

const REFUSED: Outcome = Outcome {
    accepted: false,
    completed: false,
};
const FAILED: Outcome = Outcome {
    accepted: true,
    completed: false,
};
const DONE: Outcome = Outcome {
    accepted: true,
    completed: true,
};

/// Why a download or a restart did not happen, as the title and the text of a toast.
#[derive(Clone, Debug)]
pub struct Problem {
    pub title: &'static str,
    pub detail: String,
}

impl Problem {
    pub fn show(self, cx: &mut App) {
        toast::show(
            Toast::new(Kind::Error, self.title).description(self.detail),
            cx,
        );
    }
}

pub struct AppUpdate {
    pub state: State,
    home: Home,
    /// This copy of the app can update itself, whatever the policy says about its track.
    is_configured: bool,
    work: Option<Work>,
    /// The release whose database check a change of the track passed. Nothing older is offered,
    /// and nothing at all of another track than this build's without it: version order cannot
    /// tell whether one knows the other's migrations.
    floor: Option<String>,
    has_failed_check: bool,
    nightly_blocked: Option<String>,
    /// A button was pressed whose answer is not there yet.
    pub is_pending: bool,
    _polls: Task<()>,
}

/// The user has to agree to the restart.
pub struct ConfirmRestart;

impl EventEmitter<ConfirmRestart> for AppUpdate {}

struct Updates(Entity<AppUpdate>);

impl Global for Updates {}

pub fn of(cx: &App) -> Option<Entity<AppUpdate>> {
    cx.try_global::<Updates>().map(|updates| updates.0.clone())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    from_version: String,
    target_version: String,
    started_at: Option<i64>,
    /// The updater gave up on the new version and started this one again.
    #[serde(default)]
    went_back: bool,
}

/// The version the last restart was to start, if this is still the one before it, and how long
/// until that is certain.
fn not_applied(home: &Home) -> Option<(String, Duration)> {
    let path = home.base.join("runtime").join(RECORD);
    let record: Option<Record> = std::fs::read(&path)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok());
    let is_same =
        |record: &Record| record.from_version == VERSION && record.target_version != VERSION;
    let Some(record) = record.filter(is_same) else {
        let _ = std::fs::remove_file(path);
        return None;
    };
    let since = record
        .started_at
        .filter(|_| !record.went_back)
        .unwrap_or_default();
    let left = (since + APPLY_GRACE_MS - crate::time::now_ms()).clamp(0, APPLY_GRACE_MS);
    let left = Duration::from_millis(u64::try_from(left).unwrap_or_default());
    Some((record.target_version, left))
}

fn updated_flag() -> Option<PathBuf> {
    let mut args = std::env::args_os().skip_while(|arg| arg != UPDATED);
    args.nth(1).map(PathBuf::from)
}

pub fn start(cx: &mut App) {
    let Some(home) = Home::own() else {
        return;
    };
    let updates = cx.new(|cx| AppUpdate {
        state: State::new(home.settings().update_track, Some(String::new())),
        home,
        is_configured: false,
        work: None,
        floor: None,
        has_failed_check: false,
        nightly_blocked: None,
        is_pending: false,
        _polls: cx.spawn(async move |this, cx| {
            configure(&this, cx).await;
        }),
    });
    // The sidebar and the About page show it wherever they are.
    cx.observe(&updates, |_, cx| cx.refresh_windows()).detach();
    if let Some(wire) = local_server::take_wire(cx) {
        remote::listen(&updates, wire, cx);
    }
    cx.set_global(Updates(updates));
}

/// Tells the updater that started this version that it works: it has a window, and its server.
pub fn answer(cx: &mut App) {
    let Some(place) = updated_flag() else {
        return;
    };
    let done = place.clone();
    let status = local_server::status(cx);
    let ready = crate::bridge::spawn(async move {
        let Some(mut status) = status else {
            return true;
        };
        loop {
            let now = status.borrow_and_update().clone();
            match now {
                local_server::Status::Ready(_) => return true,
                // The updater gives a version that upgrades the database more time, for as long as
                // it goes on.
                local_server::Status::Upgrading(step) => {
                    let _ = std::fs::write(place.with_extension("upgrading"), format!("{step:?}"));
                }
                _ => {}
            }
            if status.changed().await.is_err() {
                return false;
            }
        }
    });
    cx.background_executor()
        .spawn(async move {
            if ready.await == Some(true)
                && let Err(error) = std::fs::write(&done, VERSION)
            {
                eprintln!("could not answer the updater: {error}");
            }
        })
        .detach();
}

async fn configure(this: &WeakEntity<AppUpdate>, cx: &mut AsyncApp) -> Option<()> {
    let home = this.read_with(cx, |this, _| this.home.clone()).ok()?;
    // The updater that started this version still needs its record.
    if updated_flag().is_none()
        && let Some((version, left)) = not_applied(&home)
    {
        let flags = this.clone();
        cx.spawn(async move |cx| {
            cx.background_executor().timer(left).await;
            let version = match left.is_zero() {
                true => Some(version),
                false => not_applied(&home)
                    .filter(|(_, left)| left.is_zero())
                    .map(|(version, _)| version),
            };
            if let Some(version) = version {
                let _ = flags.update(cx, |this, cx| this.did_not_apply(version, cx));
            }
        })
        .detach();
    }
    let home = this.read_with(cx, |this, _| this.home.clone()).ok()?;
    let answer = ask("support", &home, &[]).recv().await;
    let is_configured = this.update(cx, |this, cx| {
        let disabled = match answer {
            Some(Line::Supported { nightly_blocked }) => {
                this.is_configured = true;
                this.nightly_blocked = nightly_blocked;
                None
            }
            Some(Line::Failed { message }) => Some(message),
            _ => Some(String::new()),
        };
        this.resets(this.state.channel, disabled);
        cx.notify();
        this.is_configured
    });
    if !is_configured.ok()? {
        return None;
    }
    let mut resumes = sleep::resumes();
    let mut delay = STARTUP_DELAY;
    loop {
        let timer = cx.background_executor().timer(delay);
        tokio::select! {
            () = timer => delay = POLL_INTERVAL,
            // A machine that slept through releases looks when it wakes.
            Some(()) = resumes.recv() => {
                delay = STARTUP_DELAY;
                continue;
            }
        }
        for retry in [Some(RETRY_DELAY), None] {
            let checked = this.update(cx, |this, cx| this.check(false, cx)).ok()?;
            checked.await;
            let has_failed = this.read_with(cx, |this, _| this.has_failed_check).ok()?;
            if !has_failed {
                break;
            }
            // The network can still be away, as right after waking up.
            if let Some(delay) = retry {
                cx.background_executor().timer(delay).await;
            }
        }
    }
}

/// Waits until `admit` decides, which it does once no check runs any more.
async fn admitted(
    this: &WeakEntity<AppUpdate>,
    cx: &mut AsyncApp,
    admit: impl Fn(&mut AppUpdate) -> Admission,
) -> bool {
    let mut waited = Duration::ZERO;
    loop {
        match this.update(cx, |this, _| admit(this)) {
            Ok(Admission::Admitted) => return true,
            Ok(Admission::Wait) if waited < CHECK_WAIT => {}
            _ => return false,
        }
        cx.background_executor().timer(WAIT_POLL).await;
        waited += WAIT_POLL;
    }
}

/// Asks for the newest release and takes the answer into the state. `older`: a change of the
/// track passed the check for one that is older than this build.
async fn look(
    this: &WeakEntity<AppUpdate>,
    cx: &mut AsyncApp,
    older: bool,
) -> Option<Result<(), String>> {
    let mut answers = this
        .read_with(cx, |this, _| {
            let floor = this.floor.as_deref().unwrap_or_default();
            let order = if older { "older" } else { "newer" };
            ask(
                "check",
                &this.home,
                &[this.state.channel.channel(), floor, order],
            )
        })
        .ok()?;
    let answer = answers.recv().await;
    let taken = this.update(cx, |this, cx| {
        cx.notify();
        this.takes(answer)
    });
    taken.ok()
}

async fn check(this: &WeakEntity<AppUpdate>, cx: &mut AsyncApp, older: bool) -> Option<()> {
    let started = this.update(cx, |this, cx| {
        // An offer stays on screen meanwhile, so finding it again changes nothing.
        if !this.state.is_offered() {
            this.state.check_starts();
            cx.notify();
        }
    });
    started.ok()?;
    let found = look(this, cx, older).await?;
    let ended = this.update(cx, |this, cx| {
        this.has_failed_check = found.is_err();
        if let Err(message) = found {
            this.state.check_fails(message);
            cx.notify();
        }
    });
    ended.ok()
}

/// `downloadAvailableUpdate`. `least`: what a download that went missing has to come back as.
async fn download(
    this: &WeakEntity<AppUpdate>,
    cx: &mut AsyncApp,
    refresh: bool,
    least: Option<String>,
) -> Outcome {
    let admits = admitted(this, cx, |this| match this.work {
        _ if !this.is_configured || this.state.status != Status::Available => Admission::Refused,
        Some(Work::Check) => Admission::Wait,
        Some(_) => Admission::Refused,
        None => {
            this.work = Some(Work::Download);
            Admission::Admitted
        }
    });
    if !admits.await {
        return REFUSED;
    }
    let done = download_admitted(this, cx, refresh, least).await;
    let _ = this.update(cx, |this, cx| {
        this.work = None;
        cx.notify();
    });
    if done == Some(true) { DONE } else { FAILED }
}

async fn download_admitted(
    this: &WeakEntity<AppUpdate>,
    cx: &mut AsyncApp,
    refresh: bool,
    least: Option<String>,
) -> Option<bool> {
    let fails = |this: &WeakEntity<AppUpdate>, cx: &mut AsyncApp, message: String| {
        let _ = this.update(cx, |this, cx| {
            this.state.download_failed(message);
            cx.notify();
        });
        Some(false)
    };
    if refresh {
        // What the last check found can be hours old. When this one fails, that is still there.
        let older = this
            .read_with(cx, |this, _| this.state.channel != Track::own())
            .ok()?;
        let looked = look(this, cx, older).await?;
        if let (Err(_), Some(least)) = (looked, &least) {
            return fails(this, cx, format!("Could not check for {least} again."));
        }
    }
    let offered = this.read_with(cx, |this, _| {
        let is_available = this.state.status == Status::Available;
        this.state
            .available_version
            .clone()
            .filter(|_| is_available)
    });
    let offered = offered.ok()?;
    if let Some(least) = least
        && !offered
            .as_ref()
            .is_some_and(|offered| compare_versions(offered, &least).is_ge())
    {
        return fails(
            this,
            cx,
            format!("The update feed no longer offers {least}."),
        );
    }
    let Some(version) = offered else {
        return Some(false);
    };
    let mut answers = this
        .update(cx, |this, cx| {
            this.state.download_starts();
            cx.notify();
            let database = this.home.state.join("statev2.sqlite");
            let database = database.to_string_lossy();
            ask("install", &this.home, &[&version, &database])
        })
        .ok()?;
    while let Some(answer) = answers.recv().await {
        match answer {
            Line::Progress { percent } => {
                let shown = this.update(cx, |this, cx| {
                    this.state.download_percent = Some(percent);
                    cx.notify();
                });
                shown.ok()?;
            }
            Line::Installed { version } => {
                let done = this.update(cx, |this, cx| {
                    cx.notify();
                    this.state.downloaded(version);
                });
                return done.ok().map(|()| true);
            }
            Line::Failed { message } => return fails(this, cx, message),
            _ => {}
        }
    }
    fails(this, cx, t("Could not download update").to_owned())
}

/// `installWithExpectedVersion`: restarts into the download, or into a newer release that came
/// out since.
async fn install(
    this: &WeakEntity<AppUpdate>,
    cx: &mut AsyncApp,
    expected: Option<String>,
) -> Option<Outcome> {
    let here = this
        .read_with(cx, |this, _| this.state.downloaded_version.clone())
        .ok()?;
    let here = here.filter(|here| expected.as_ref().is_none_or(|expected| expected == here));
    let mut replaced = None;
    if let Some(here) = here {
        let (is_missing, retained) = this
            .read_with(cx, |this, _| (!this.has_files(&here), this.state.clone()))
            .ok()?;
        let older = retained.channel != Track::own();
        if is_missing {
            let lost = this.update(cx, |this, cx| {
                this.state.download_lost();
                cx.notify();
            });
            lost.ok()?;
            replaced = Some(download(this, cx, true, Some(here)).await);
        } else if this
            .update(cx, |this, cx| this.check(older, cx))
            .ok()?
            .await
        {
            let newer = this.update(cx, |this, _| {
                if this.state.status != Status::Available {
                    return false;
                }
                let offered = this.state.available_version.as_deref();
                let is_newer =
                    offered.is_some_and(|offered| compare_versions(offered, &here).is_gt());
                if !is_newer {
                    // A feed that lags behind takes nothing back.
                    this.state = retained;
                }
                is_newer
            });
            if newer.ok()? {
                replaced = Some(download(this, cx, false, None).await);
            }
        }
    }
    if let Some(outcome) = replaced.filter(|outcome| !outcome.completed) {
        return Some(outcome);
    }
    let expected = match (expected, replaced) {
        (Some(expected), Some(_)) => {
            let now = this.read_with(cx, |this, _| this.state.downloaded_version.clone());
            Some(now.ok()?.unwrap_or(expected))
        }
        (expected, _) => expected,
    };
    let admits = admitted(this, cx, move |this| {
        let here = this.state.downloaded_version.as_ref();
        let is_expected = expected
            .as_ref()
            .is_none_or(|expected| here == Some(expected));
        match this.work {
            _ if !this.is_configured || here.is_none() || !is_expected => Admission::Refused,
            Some(Work::Check) => Admission::Wait,
            Some(_) => Admission::Refused,
            None if !this.state.is_installable() => Admission::Refused,
            None => {
                this.work = Some(Work::Install);
                Admission::Admitted
            }
        }
    });
    if !admits.await {
        return Some(REFUSED);
    }
    let started = this.update(cx, AppUpdate::restart).ok()?;
    if let Err(error) = started {
        let failed = this.update(cx, |this, cx| {
            this.work = None;
            this.state.install_failed(error.to_string());
            cx.notify();
        });
        failed.ok()?;
        return Some(FAILED);
    }
    // The app is about to end. Whoever waits for this waits with it.
    std::future::pending().await
}

/// `setChannel`: saves the track and looks for a release on it that is at least `least`.
async fn change_track(
    this: &WeakEntity<AppUpdate>,
    cx: &mut AsyncApp,
    track: Track,
    least: Option<String>,
) -> Result<(), String> {
    let gone = |_| String::new();
    let mut waited = Duration::ZERO;
    loop {
        let claimed = this.update(cx, |this, _| {
            if let Some(reason) = this.blocked(track) {
                let policy = reason
                    .split_once(" Switch ")
                    .map_or(reason, |(policy, _)| policy);
                return Err(format!(
                    "{policy} The {} channel is not available.",
                    track.tag()
                ));
            }
            match this.work {
                None => {
                    this.work = Some(Work::Track);
                    Ok(true)
                }
                // Checks are short.
                Some(Work::Check) if waited < TRACK_WAIT => Ok(false),
                Some(work) => Err(format!(
                    "Cannot change the desktop update channel to {} while an update {} action is in progress.",
                    track.tag(),
                    work.name()
                )),
            }
        });
        if claimed.map_err(gone)?? {
            break;
        }
        cx.background_executor().timer(WAIT_POLL).await;
        waited += WAIT_POLL;
    }
    let changed = this.update(cx, |this, cx| this.saves_track(track, least, cx));
    let looks = changed.map_err(gone)?;
    if looks == Ok(true) {
        // Only leaving this build's track can need an older release.
        check(this, cx, track != Track::own()).await;
    }
    let _ = this.update(cx, |this, cx| {
        this.work = None;
        cx.notify();
    });
    looks.map(drop)
}

impl AppUpdate {
    /// Why this machine's policy leaves nothing on a track.
    fn blocked(&self, track: Track) -> Option<&str> {
        let reason = self.nightly_blocked.as_deref();
        reason.filter(|_| track == Track::Nightly)
    }

    /// `baseUpdateState`.
    fn resets(&mut self, track: Track, disabled: Option<String>) {
        let blocked = match disabled {
            None => self.blocked(track).map(str::to_owned),
            Some(_) => None,
        };
        let not_applied = self.state.not_applied.take();
        self.state = State::new(track, disabled.or_else(|| blocked.clone()));
        self.state.blocked_by_policy = blocked.is_some();
        self.state.not_applied = not_applied;
    }

    /// Saves the track; whether a check has to follow.
    fn saves_track(
        &mut self,
        track: Track,
        least: Option<String>,
        cx: &mut Context<Self>,
    ) -> Result<bool, String> {
        let floor = std::mem::replace(&mut self.floor, least);
        let retained = self.state.version().map(str::to_owned);
        // A build of another track looks again, so that trying a change once more finds an older
        // release; so does an offer below the new floor.
        let stays = track == self.state.channel
            && track == Track::own()
            && retained.is_none_or(|version| self.may_offer(&version));
        if stays {
            return Ok(false);
        }
        let changes = serde_json::json!({
            "updateChannel": track,
            "updateChannelConfiguredByUser": true,
        });
        if self.home.save_settings(changes).is_err() {
            self.floor = floor;
            return Err(format!(
                "Failed to persist the {} desktop update channel.",
                track.tag()
            ));
        }
        let disabled = match self.is_configured {
            true => None,
            false => Some(self.state.message.clone().unwrap_or_default()),
        };
        self.resets(track, disabled);
        cx.notify();
        Ok(self.is_configured)
    }

    fn may_offer(&self, version: &str) -> bool {
        Track::of(version) == self.state.channel
            && match &self.floor {
                Some(floor) => compare_versions(version, floor).is_ge(),
                None => Track::own() == self.state.channel,
            }
    }

    fn takes(&mut self, answer: Option<Line>) -> Result<(), String> {
        match answer {
            Some(Line::Found {
                version,
                release_date,
                notes,
            }) if self.may_offer(&version) => {
                let track = self.state.channel;
                let notes = notes::normalized(&notes, &version, track, release_date.as_deref());
                self.state.found(version, notes);
            }
            Some(Line::Failed { message }) => return Err(message),
            None => return Err(t("Update check failed.").to_owned()),
            Some(_) => self.has_no_offer(),
        }
        Ok(())
    }

    /// `noOfferState`: a build that is not on its saved track gets no offers without a change of
    /// the track, and says so.
    fn has_no_offer(&mut self) {
        let own = Track::own();
        if self.floor.is_some() || own == self.state.channel {
            self.state.found_nothing();
        } else if let Some(reason) = self.blocked(own) {
            let reason = reason.to_owned();
            self.state.check_failed(reason, None);
        } else {
            let message = state::mismatch_message(own, self.state.channel);
            self.state.check_failed(message, Some(own));
        }
    }

    fn did_not_apply(&mut self, version: String, cx: &mut Context<Self>) {
        let text = tr!(
            "T3 Code is still on {current}. Install {version} again from the update button.",
            current = VERSION,
            version
        );
        let toast = Toast::new(Kind::Error, t("Update did not apply"));
        toast::show(toast.description(text), cx);
        self.state.not_applied = Some(version);
        cx.notify();
    }

    /// Whether a downloaded release is still there; a cleaner may have taken it.
    fn has_files(&self, version: &str) -> bool {
        let folder = self.home.base.join("runtime/versions").join(version);
        folder.join("t3-desktop").is_file() && folder.join("t3").is_file()
    }

    pub fn is_busy(&self) -> bool {
        self.work.is_some()
    }

    pub fn is_installing(&self) -> bool {
        self.work == Some(Work::Install)
    }

    /// Looks for a release; false when it did not look, since it cannot now.
    pub fn check(&mut self, older: bool, cx: &mut Context<Self>) -> Task<bool> {
        let is_off = matches!(self.state.status, Status::Disabled | Status::Downloading);
        if !self.is_configured || is_off || self.work.is_some() {
            return Task::ready(false);
        }
        self.work = Some(Work::Check);
        cx.spawn(async move |this, cx| {
            check(&this, cx, older).await;
            let _ = this.update(cx, |this, cx| {
                this.work = None;
                cx.notify();
            });
            true
        })
    }

    pub fn download(&mut self, cx: &mut Context<Self>) -> Task<Outcome> {
        cx.spawn(async move |this, cx| download(&this, cx, true, None).await)
    }

    /// Never ends when it works, since the app does.
    pub fn install(&mut self, expected: Option<String>, cx: &mut Context<Self>) -> Task<Outcome> {
        cx.spawn(async move |this, cx| install(&this, cx, expected).await.unwrap_or(REFUSED))
    }

    pub fn change_track(
        &mut self,
        track: Track,
        least: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<(), String>> {
        cx.spawn(async move |this, cx| change_track(&this, cx, track, least).await)
    }

    /// `downloadLocalUpdate`: whether the release is here now.
    pub fn download_here(&mut self, cx: &mut Context<Self>) -> Task<Result<bool, Problem>> {
        let done = self.download(cx);
        cx.spawn(async move |this, cx| {
            let done = done.await;
            this.read_with(cx, |this, _| {
                this.result(done, t("Could not download update"))
            })
            .unwrap_or(Ok(false))
        })
    }

    /// `installLocalUpdate`: comes back only when the app does not restart.
    pub fn install_here(
        &mut self,
        expected: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<Result<bool, Problem>> {
        let done = self.install(expected, cx);
        cx.spawn(async move |this, cx| {
            let done = done.await;
            this.update(cx, |this, cx| {
                if !done.accepted {
                    this.tell(cx);
                    return Ok(false);
                }
                this.result(done, t("Could not install update"))
            })
            .unwrap_or(Ok(false))
        })
    }

    fn result(&self, done: Outcome, title: &'static str) -> Result<bool, Problem> {
        let message = self.state.message.as_deref().unwrap_or_default().trim();
        if done.accepted && !done.completed && !message.is_empty() {
            let detail = message.to_owned();
            return Err(Problem { title, detail });
        }
        Ok(done.completed)
    }

    /// Runs what a button asked for, and shows what went wrong. `tells`: also that it is done.
    fn answers(&mut self, done: Task<Result<bool, Problem>>, tells: bool, cx: &mut Context<Self>) {
        self.is_pending = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let done = done.await;
            let _ = this.update(cx, |this, cx| {
                this.is_pending = false;
                match done {
                    Ok(true) if tells => this.tell(cx),
                    Ok(_) => {}
                    Err(problem) => problem.show(cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The button beside the version, in the sidebar (`tells`) and in the settings. `managed`: why
    /// this machine's policy allows no updates.
    pub fn press(&mut self, tells: bool, managed: Option<SharedString>, cx: &mut Context<Self>) {
        if self.is_pending {
            return;
        }
        match self.state.action() {
            Action::Download => {
                let done = self.download_here(cx);
                self.answers(done, tells, cx);
            }
            Action::Install => cx.emit(ConfirmRestart),
            Action::None => {
                let checked = self.check(false, cx);
                cx.spawn(async move |this, cx| {
                    let checked = checked.await;
                    let _ = this.update(cx, |this, cx| {
                        if checked {
                            return;
                        }
                        let reason = managed
                            .or_else(|| this.state.message.clone().map(Into::into))
                            .unwrap_or_else(|| {
                                t("Automatic updates are not available in this build.").into()
                            });
                        let title = t("Could not check for updates");
                        toast::show(Toast::new(Kind::Error, title).description(reason), cx);
                    });
                })
                .detach();
            }
        }
    }

    /// The user agreed to the restart.
    pub fn confirmed(&mut self, cx: &mut Context<Self>) {
        if !self.is_pending {
            let done = self.install_here(None, cx);
            self.answers(done, false, cx);
        }
    }

    pub fn restart_dialog(&self) -> crate::dialog::Confirm {
        let version = self.state.version().unwrap_or_default();
        let text = tr!(
            "Install update {version} and restart T3 Code?\n\nAny running tasks will be interrupted. Make sure you're ready before continuing.",
            version
        );
        let (title, description) = text.split_once("\n\n").unwrap_or((&text, ""));
        crate::dialog::Confirm {
            title: title.to_owned().into(),
            description: Some(description.to_owned().into()),
            action: Some(crate::dialog::Action {
                label: t("Confirm"),
                destructive: false,
                small: false,
            }),
            other: None,
        }
    }

    /// Downloads what is on offer and restarts into it (the button of the failure window).
    pub fn update_now(&mut self, cx: &mut Context<Self>) {
        let action = self.state.action();
        if self.is_pending || action == Action::None {
            return;
        }
        let done = cx.spawn(async move |this, cx| {
            if action == Action::Download {
                let here = this.update(cx, Self::download_here);
                let Ok(here) = here else {
                    return Ok(false);
                };
                if !here.await? {
                    return Ok(false);
                }
            }
            match this.update(cx, |this, cx| this.install_here(None, cx)) {
                Ok(done) => done.await,
                Err(_) => Ok(false),
            }
        });
        self.answers(done, false, cx);
    }

    /// `showDesktopUpdateDownloadedToast`.
    fn tell(&self, cx: &mut Context<Self>) {
        let address = release_url(self.state.version());
        toast::show(
            Toast::new(Kind::Success, t("Update downloaded"))
                .description(t("Restart the app from the update button to install it."))
                .action(t("Read more"), move |cx| cx.open_url(&address)),
            cx,
        );
    }

    /// Leaves the rest to a process that outlives this one, and quits.
    fn restart(&mut self, cx: &mut Context<Self>) -> std::io::Result<()> {
        let version = self.state.downloaded_version.clone().unwrap_or_default();
        let runtime = self.home.base.join("runtime");
        let markers = [RESTART_MARKER, PROGRESS_MARKER].map(|name| runtime.join(name));
        let words = [helper::COMMAND, "switch"].map(OsString::from);
        // Both versions write to it, one after the other.
        let log = self.home.logs().join("app-update.log");
        let _ = std::fs::remove_file(&log);
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log);
        let started = std::process::Command::new(local_server::program())
            .args(words)
            .arg(&self.home.base)
            .args([VERSION, &version])
            .arg(std::process::id().to_string())
            // It ends when this app does, which is what the updater waits for.
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(log.map_or_else(|_| Stdio::null(), Stdio::from))
            .spawn()?;
        // Read by this computer's server, which keeps its tunnel, and by SSH launches, which wait.
        let now = crate::time::now_ms();
        let progress =
            serde_json::json!({ "startedAt": now, "expiresAt": now + PROGRESS_MARKER_MS });
        for (path, text) in markers.iter().zip([String::new(), progress.to_string()]) {
            if let Err(error) = replace(path, &text) {
                eprintln!("could not mark the update: {error}");
            }
        }
        cx.on_app_quit(move |_, _| {
            let _held = &started.stdin;
            async {}
        })
        .detach();
        cx.quit();
        Ok(())
    }
}

/// Renamed into place, so that nobody reads half of it.
fn replace(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let next = path.with_extension("tmp");
    std::fs::write(&next, text)?;
    std::fs::rename(next, path)
}

/// The page of a release, or of all.
pub fn release_url(version: Option<&str>) -> String {
    match version {
        Some(version) => format!("{RELEASES}/tag/v{version}"),
        None => RELEASES.to_owned(),
    }
}
