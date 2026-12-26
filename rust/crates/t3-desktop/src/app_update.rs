//! Updates of this app (`DesktopUpdates.ts`, `desktopUpdate.logic.ts`). Its own `t3` finds,
//! checks, unpacks and starts releases (`cli/app_release.rs`); this is what the user sees of it.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, AsyncApp, Bounds, Context, Entity, EventEmitter, Global,
    InteractiveElement as _, IntoElement, ParentElement as _, PathBuilder, Pixels, SharedString,
    StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, canvas, div, point,
};
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, BufReader};
use tokio::sync::mpsc;

use crate::VERSION;
use crate::cli_command::CommandState;
use crate::i18n::t;
use crate::local_server::{self, Home};
use crate::prefs::dp;
use crate::theme::Theme;
use crate::toast::{self, Kind, Toast};
use crate::ui::{Tipped as _, icon};

const COMMAND: &str = "__app-release";
/// Given by the updater that started this version: the file that says it works.
const UPDATED: &str = "--updated";
const RECORD: &str = "desktop-update-install.json";
const STARTUP_DELAY: Duration = Duration::from_secs(15);
const POLL_INTERVAL: Duration = Duration::from_secs(60 * 60);
const RETRY_DELAY: Duration = Duration::from_secs(2 * 60);
const RELEASES: &str = "https://github.com/pingdotgg/t3code/releases";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Line {
    Supported,
    Found { version: String },
    UpToDate,
    Progress { percent: f64 },
    Installed { version: String },
    Command { state: CommandState },
    Failed { message: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Disabled,
    Idle,
    Checking,
    UpToDate,
    Available,
    Downloading,
    Downloaded,
    Error,
}

/// What failed last (`errorContext`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Check,
    Download,
    Install,
}

/// `DesktopUpdateButtonAction`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Download,
    Install,
    None,
}

/// `DesktopUpdateState`.
#[derive(Clone, Debug)]
pub struct State {
    pub status: Status,
    /// The release that is offered, downloading or downloaded.
    pub version: Option<String>,
    pub percent: Option<f64>,
    message: Option<String>,
    failed: Option<Step>,
    /// The last restart into this version ended here again.
    pub not_applied: Option<String>,
}

impl State {
    pub fn action(&self) -> Action {
        match self.status {
            Status::Available => Action::Download,
            Status::Downloaded => Action::Install,
            _ => Action::None,
        }
    }

    pub fn can_check(&self) -> bool {
        !matches!(
            self.status,
            Status::Disabled | Status::Checking | Status::Downloading
        )
    }

    /// `getDesktopUpdateDisabledReason`.
    pub fn disabled_reason(&self) -> Option<SharedString> {
        (self.status == Status::Disabled).then(|| {
            let known = self.message.clone().map(SharedString::from);
            known.unwrap_or_else(|| t("Automatic updates are not available in this build.").into())
        })
    }

    /// `getDesktopUpdateButtonTooltip`.
    pub fn tooltip(&self) -> SharedString {
        let offered = matches!(self.status, Status::Available | Status::Downloaded);
        let version = self.version.as_deref().unwrap_or_default();
        if offered && self.not_applied.is_some() && self.not_applied == self.version {
            return tr!("Update {version} did not apply. Click to retry.", version).into();
        }
        match (self.status, self.failed) {
            (Status::Available, Some(Step::Download)) => {
                tr!("Download failed for {version}. Click to retry.", version).into()
            }
            (Status::Available, _) => tr!("Update {version} ready to download", version).into(),
            (Status::Downloading, _) => match self.percent {
                Some(percent) => {
                    let percent = percent.floor().to_string();
                    tr!("Downloading update ({percent}%)", percent).into()
                }
                None => t("Downloading update").into(),
            },
            (Status::Downloaded, Some(Step::Install)) => {
                tr!("Install failed for {version}. Click to retry.", version).into()
            }
            (Status::Downloaded, _) => tr!(
                "Update {version} downloaded. Click to restart and install.",
                version
            )
            .into(),
            (Status::Error, _) => {
                let message = self.message.clone().map(SharedString::from);
                message.unwrap_or_else(|| t("Update failed").into())
            }
            (Status::Checking, _) => t("Checking for updates…").into(),
            _ => self
                .disabled_reason()
                .unwrap_or_else(|| t("Up to date").into()),
        }
    }

    fn fails(&mut self, step: Step, message: String) {
        // A check that failed takes no offer back.
        let has_offer = self.version.is_some();
        match step {
            Step::Check if has_offer => return,
            Step::Check => self.status = Status::Error,
            Step::Download => self.status = Status::Available,
            Step::Install => self.status = Status::Downloaded,
        }
        self.percent = None;
        self.message = Some(message);
        self.failed = Some(step);
    }

    fn becomes(&mut self, status: Status) {
        self.status = status;
        self.percent = None;
        self.message = None;
        self.failed = None;
    }

    fn found(&mut self, version: String) {
        if self.version.as_ref() == Some(&version) {
            return;
        }
        self.becomes(Status::Available);
        self.version = Some(version);
    }
}

pub struct AppUpdate {
    pub state: State,
    home: Home,
    busy: bool,
    /// Who asked for the running download wants to hear when it is done, or restarts then.
    after: After,
    _polls: Task<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum After {
    Nothing,
    Tell,
    Restart,
}

/// The user has to agree to the restart.
pub struct ConfirmRestart;

impl EventEmitter<ConfirmRestart> for AppUpdate {}

struct Updates(Entity<AppUpdate>);

impl Global for Updates {}

pub fn of(cx: &App) -> Option<Entity<AppUpdate>> {
    cx.try_global::<Updates>().map(|updates| updates.0.clone())
}

/// `cliReleaseChannelOf`.
fn channel() -> &'static str {
    crate::session::release_channel(VERSION)
}

/// Asks this app's own `t3`; the lines end after one that is an answer.
pub fn ask(step: &str, home: &Home, args: &[&str]) -> mpsc::UnboundedReceiver<Line> {
    let mut command = tokio::process::Command::new(local_server::program());
    command
        .args([COMMAND, step])
        .arg(&home.base)
        .args(args)
        // Closed when this app ends, which ends the updater too.
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let (lines, receiver) = mpsc::unbounded_channel();
    drop(crate::bridge::spawn(async move {
        let failed = |message: String| Line::Failed { message };
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                let _ = lines.send(failed(error.to_string()));
                return;
            }
        };
        let (Some(out), Some(mut errors)) = (child.stdout.take(), child.stderr.take()) else {
            return;
        };
        let mut out = BufReader::new(out).lines();
        let read = async {
            while let Ok(Some(line)) = out.next_line().await {
                let Ok(line) = serde_json::from_str::<Line>(&line) else {
                    continue;
                };
                let is_answer = !matches!(line, Line::Progress { .. });
                if lines.send(line).is_err() || is_answer {
                    return true;
                }
            }
            false
        };
        let mut said = String::new();
        let (answered, _) = tokio::join!(read, errors.read_to_string(&mut said));
        if !answered {
            let _ = lines.send(failed(said.trim().to_owned()));
        }
    }));
    receiver
}

/// The version the last restart was to start, if this is still the one before it.
fn not_applied(home: &Home) -> Option<String> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Record {
        from_version: String,
        target_version: String,
    }
    let path = home.base.join("runtime").join(RECORD);
    let text = std::fs::read(&path).ok()?;
    let _ = std::fs::remove_file(path);
    let record: Record = serde_json::from_slice(&text).ok()?;
    let is_same = record.from_version == VERSION && record.target_version != VERSION;
    is_same.then_some(record.target_version)
}

fn updated_flag() -> Option<PathBuf> {
    let mut args = std::env::args_os().skip_while(|arg| arg != UPDATED);
    args.nth(1).map(PathBuf::from)
}

pub fn start(cx: &mut App) {
    let Some(home) = Home::own() else {
        return;
    };
    let state = State {
        status: Status::Disabled,
        version: None,
        percent: None,
        message: None,
        failed: None,
        not_applied: updated_flag()
            .is_none()
            .then(|| not_applied(&home))
            .flatten(),
    };
    let updates = cx.new(|cx| AppUpdate {
        state,
        home,
        busy: false,
        after: After::Nothing,
        _polls: cx.spawn(async move |this, cx| poll(this, cx).await),
    });
    // The sidebar and the About page show it wherever they are.
    cx.observe(&updates, |_, cx| cx.refresh_windows()).detach();
    cx.set_global(Updates(updates));
}

/// Tells the updater that started this version that it works: it has a window, and its server.
pub fn answer(cx: &mut App) {
    let Some(place) = updated_flag() else {
        return;
    };
    let status = local_server::status(cx);
    let ready = crate::bridge::spawn(async move {
        let Some(mut status) = status else {
            return true;
        };
        let ready =
            |status: &local_server::Status| matches!(status, local_server::Status::Ready(_));
        status.wait_for(ready).await.is_ok()
    });
    cx.background_executor()
        .spawn(async move {
            if ready.await == Some(true)
                && let Err(error) = std::fs::write(&place, VERSION)
            {
                eprintln!("could not answer the updater: {error}");
            }
        })
        .detach();
}

async fn poll(this: WeakEntity<AppUpdate>, cx: &mut AsyncApp) {
    let Ok(home) = this.read_with(cx, |this, _| this.home.clone()) else {
        return;
    };
    let answer = ask("support", &home, &[channel()]).recv().await;
    let supported = this.update(cx, |this, cx| {
        let supported = matches!(answer, Some(Line::Supported));
        if supported {
            this.state.becomes(Status::Idle);
        } else if let Some(Line::Failed { message }) = answer {
            this.state.message = Some(message);
        }
        cx.notify();
        supported
    });
    if !supported.unwrap_or(false) {
        return;
    }
    let mut delay = STARTUP_DELAY;
    loop {
        cx.background_executor().timer(delay).await;
        delay = POLL_INTERVAL;
        for retry in [Some(RETRY_DELAY), None] {
            let Ok(checked) = this.update(cx, AppUpdate::check) else {
                return;
            };
            if checked.await {
                break;
            }
            if let Some(delay) = retry {
                cx.background_executor().timer(delay).await;
            }
        }
    }
}

impl AppUpdate {
    /// Looks for a newer release; false when that failed.
    pub fn check(&mut self, cx: &mut Context<Self>) -> Task<bool> {
        if !self.state.can_check() || self.busy {
            return Task::ready(true);
        }
        self.busy = true;
        // An offer stays on screen meanwhile.
        if self.state.version.is_none() {
            self.state.becomes(Status::Checking);
            cx.notify();
        }
        let mut answers = ask("check", &self.home, &[channel()]);
        cx.spawn(async move |this, cx| {
            let answer = answers.recv().await;
            let checked = this.update(cx, |this, cx| {
                this.busy = false;
                cx.notify();
                match answer {
                    Some(Line::Found { version }) => this.state.found(version),
                    Some(Line::UpToDate) if this.state.version.is_none() => {
                        this.state.becomes(Status::UpToDate);
                    }
                    Some(Line::Failed { message }) => {
                        this.state.fails(Step::Check, message);
                        return false;
                    }
                    _ => {}
                }
                true
            });
            checked.unwrap_or(true)
        })
    }

    /// The button beside the version, in the sidebar and in the settings (`tells`: with a toast
    /// once the update is there).
    pub fn press(&mut self, tells: bool, cx: &mut Context<Self>) {
        match self.state.action() {
            Action::Download => {
                self.download(if tells { After::Tell } else { After::Nothing }, cx);
            }
            Action::Install => cx.emit(ConfirmRestart),
            Action::None => {
                if let Some(reason) = self.state.disabled_reason() {
                    let title = t("Could not check for updates");
                    toast::show(Toast::new(Kind::Error, title).description(reason), cx);
                }
                self.check(cx).detach();
            }
        }
    }

    pub fn restart_dialog(&self) -> crate::dialog::Confirm {
        let version = self.state.version.as_deref().unwrap_or_default();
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
        match self.state.action() {
            Action::Download => self.download(After::Restart, cx),
            Action::Install => self.restart(cx),
            Action::None => {}
        }
    }

    fn download(&mut self, after: After, cx: &mut Context<Self>) {
        let Some(version) = self.state.version.clone().filter(|_| !self.busy) else {
            return;
        };
        self.busy = true;
        self.after = after;
        self.state.becomes(Status::Downloading);
        self.state.percent = Some(0.);
        cx.notify();
        let database = self.home.state.join("statev2.sqlite");
        let database = database.to_string_lossy().into_owned();
        let mut answers = ask("install", &self.home, &[&version, &database]);
        cx.spawn(async move |this, cx| {
            while let Some(answer) = answers.recv().await {
                let told = this.update(cx, |this, cx| this.downloads(answer, cx));
                if told.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    fn downloads(&mut self, answer: Line, cx: &mut Context<Self>) {
        cx.notify();
        match answer {
            Line::Progress { percent } => {
                self.state.percent = Some(percent);
                return;
            }
            Line::Installed { version } => {
                self.state.becomes(Status::Downloaded);
                self.state.version = Some(version);
                self.busy = false;
                match self.after {
                    After::Restart => self.restart(cx),
                    After::Tell => self.tell(cx),
                    After::Nothing => {}
                }
                return;
            }
            Line::Failed { message } => {
                let toast = Toast::new(Kind::Error, t("Could not download update"));
                toast::show(toast.description(message.clone()), cx);
                self.state.fails(Step::Download, message);
            }
            _ => {}
        }
        self.busy = false;
    }

    /// `showDesktopUpdateDownloadedToast`.
    fn tell(&self, cx: &mut Context<Self>) {
        let version = self.state.version.as_deref().unwrap_or_default();
        let address = format!("{RELEASES}/tag/v{version}");
        toast::show(
            Toast::new(Kind::Success, t("Update downloaded"))
                .description(t("Restart the app from the update button to install it."))
                .action(t("Read more"), move |cx| cx.open_url(&address)),
            cx,
        );
    }

    /// Leaves the rest to a process that outlives this one, and quits.
    pub fn restart(&mut self, cx: &mut Context<Self>) {
        let Some(version) = self.state.version.clone() else {
            return;
        };
        let words = [COMMAND, "switch"].map(OsString::from);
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
            .spawn();
        match started {
            Ok(updater) => {
                cx.on_app_quit(move |_, _| {
                    let _held = &updater.stdin;
                    async {}
                })
                .detach();
                cx.quit();
            }
            Err(error) => {
                let toast = Toast::new(Kind::Error, t("Could not install update"));
                toast::show(toast.description(error.to_string()), cx);
                self.state.fails(Step::Install, error.to_string());
                cx.notify();
            }
        }
    }
}

/// `DesktopUpdateDownloadingIcon`'s ring.
fn ring(percent: f64, theme: &Theme) -> impl IntoElement {
    let ink = theme.sidebar_foreground;
    let part = (percent / 100.).clamp(0., 1.) as f32;
    let paint = move |bounds: Bounds<Pixels>, _: (), window: &mut gpui_kit::Window, _: &mut App| {
        let (center, radius) = (bounds.center(), dp(14.));
        for (part, ink) in [(1., ink.opacity(0.22)), (part, ink)] {
            if part <= 0. {
                continue;
            }
            let mut line = PathBuilder::stroke(dp(1.5));
            let steps = (part * 64.).ceil().max(2.) as usize;
            for step in 0..=steps {
                let angle = part * std::f32::consts::TAU * step as f32 / steps as f32;
                let at = point(
                    center.x + radius * angle.sin(),
                    center.y - radius * angle.cos(),
                );
                if step == 0 {
                    line.move_to(at);
                } else {
                    line.line_to(at);
                }
            }
            if let Ok(line) = line.build() {
                window.paint_path(line, ink);
            }
        }
    };
    canvas(|_, _, _| (), paint).absolute().inset_0().size_full()
}

/// The update button at the end of the sidebar's footer (`SidebarUpdatePill`); a build that
/// cannot update has none.
pub fn pill(theme: &Theme, cx: &App) -> Option<AnyElement> {
    let updates = of(cx)?;
    let state = updates.read(cx).state.clone();
    if state.status == Status::Disabled {
        return None;
    }
    let shows = state.action() != Action::None || state.status == Status::Downloading;
    let locked = matches!(state.status, Status::Checking | Status::Downloading);
    let ink = if shows {
        theme.sidebar_foreground
    } else {
        theme.sidebar_icon
    };
    let hover = theme.sidebar_row_hover;
    let surface = theme.muted;
    let glyph = |name: &'static str| icon(name, dp(16.), ink);
    let badge = |size: f32| div().absolute().size(dp(size)).rounded_full().bg(ink);
    let mark = match state.status {
        Status::Available => div()
            .relative()
            .size(dp(16.))
            .child(glyph("download"))
            .child(badge(6.).top(dp(-2.)).right(dp(-2.)))
            .into_any_element(),
        Status::Downloading => div()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .size(dp(32.))
            .child(ring(state.percent.unwrap_or_default(), theme))
            .child(glyph("download"))
            .into_any_element(),
        Status::Downloaded => div()
            .relative()
            .size(dp(16.))
            .child(glyph("rotate-cw"))
            .child(
                badge(10.)
                    .right(dp(-4.))
                    .bottom(dp(-4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon("check", dp(8.), theme.sidebar)),
            )
            .into_any_element(),
        _ => glyph("refresh-cw").into_any_element(),
    };
    let tip = match (shows, state.status) {
        (true, _) | (_, Status::Checking) => state.tooltip(),
        (_, Status::Error) => format!("{}\n{}", t("Check for updates"), state.tooltip()).into(),
        _ => t("Check for updates").into(),
    };
    let button = div()
        .id("app-update")
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .ml_auto()
        .size(dp(32.))
        .rounded_full()
        .when(shows, |button| button.bg(surface))
        .when(locked && !shows, |button| button.opacity(0.6))
        .when(!locked, |button| {
            button
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(move |_, _, cx| updates.update(cx, |updates, cx| updates.press(true, cx)))
        })
        .tip(tip)
        .child(mark);
    Some(button.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_check_or_download_keeps_the_offer() {
        let mut state = State {
            status: Status::Idle,
            version: None,
            percent: None,
            message: None,
            failed: None,
            not_applied: Some("1.3.0".into()),
        };
        state.fails(Step::Check, "no network".into());
        assert_eq!(
            (state.status, state.action()),
            (Status::Error, Action::None)
        );
        assert_eq!(state.tooltip(), "no network");
        state.found("1.2.0".into());
        state.fails(Step::Check, "no network".into());
        assert_eq!(state.tooltip(), "Update 1.2.0 ready to download");
        state.becomes(Status::Downloading);
        state.fails(Step::Download, "no space".into());
        assert_eq!(state.action(), Action::Download);
        assert_eq!(
            state.tooltip(),
            "Download failed for 1.2.0. Click to retry."
        );
        state.becomes(Status::Downloaded);
        state.found("1.2.0".into());
        assert_eq!(state.action(), Action::Install);
        state.found("1.3.0".into());
        assert_eq!(
            state.tooltip(),
            "Update 1.3.0 did not apply. Click to retry."
        );
    }
}
