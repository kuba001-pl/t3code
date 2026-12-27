//! `DesktopUpdateState` and how it moves (`updateMachine.ts`), and what the user reads of it
//! (`desktopUpdate.logic.ts`). Its JSON is also what a server hears about an update it asked for.

use gpui_kit::SharedString;
use serde::{Deserialize, Serialize};

use super::notes::{Notes, ReleaseNote};
use crate::i18n::t;
use crate::session::release_channel;

/// `DesktopUpdateChannel`: a track of releases.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Track {
    #[serde(rename = "latest")]
    Stable,
    Nightly,
}

impl Track {
    /// `desktopUpdateChannelOf`: preview builds have no track and count as Stable.
    pub fn of(version: &str) -> Self {
        match release_channel(version) {
            "nightly" => Self::Nightly,
            _ => Self::Stable,
        }
    }

    pub fn own() -> Self {
        Self::of(crate::VERSION)
    }

    /// As `t3` names it.
    pub fn channel(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Nightly => "nightly",
        }
    }

    /// As the settings file and npm name it.
    pub fn tag(self) -> &'static str {
        match self {
            Self::Stable => "latest",
            Self::Nightly => "nightly",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::Stable => Self::Nightly,
            Self::Nightly => Self::Stable,
        }
    }

    /// `channelSwitchLabel`.
    pub fn label(self) -> &'static str {
        match self {
            Self::Stable => t("Stable"),
            Self::Nightly => t("Nightly"),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Step {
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Mismatch {
    build_channel: Track,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct State {
    pub enabled: bool,
    pub status: Status,
    pub channel: Track,
    current_version: &'static str,
    host_arch: &'static str,
    app_arch: &'static str,
    running_under_arm64_translation: bool,
    pub available_version: Option<String>,
    pub downloaded_version: Option<String>,
    pub release_notes: Vec<ReleaseNote>,
    pub omitted_release_count: usize,
    pub download_percent: Option<f64>,
    pub checked_at: Option<String>,
    pub message: Option<String>,
    pub error_context: Option<Step>,
    can_retry: bool,
    /// The last restart into this version ended here again.
    #[serde(rename = "notAppliedVersion", skip_serializing_if = "Option::is_none")]
    pub not_applied: Option<String>,
    /// Off only because the machine's policy allows no nightly releases.
    #[serde(
        rename = "channelBlockedByPolicy",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub blocked_by_policy: bool,
    /// The check failed only because this build's track is not the saved one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub track_mismatch: Option<Mismatch>,
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        _ => "other",
    }
}

fn now() -> Option<String> {
    Some(crate::time::iso_from_ms(crate::time::now_ms()))
}

impl State {
    /// `createBaseUpdateState`; `disabled` says why there are no updates.
    pub fn new(channel: Track, disabled: Option<String>) -> Self {
        Self {
            enabled: disabled.is_none(),
            status: match disabled {
                Some(_) => Status::Disabled,
                None => Status::Idle,
            },
            channel,
            current_version: crate::VERSION,
            host_arch: arch(),
            app_arch: arch(),
            running_under_arm64_translation: false,
            available_version: None,
            downloaded_version: None,
            release_notes: Vec::new(),
            omitted_release_count: 0,
            download_percent: None,
            checked_at: None,
            message: disabled,
            error_context: None,
            can_retry: false,
            not_applied: None,
            blocked_by_policy: false,
            track_mismatch: None,
        }
    }

    /// `getDesktopUpdateDownloadedVersion`: the release on offer, downloading or downloaded.
    pub fn version(&self) -> Option<&str> {
        let version = self.downloaded_version.as_ref();
        version
            .or(self.available_version.as_ref())
            .map(String::as_str)
    }

    pub fn is_offered(&self) -> bool {
        matches!(self.status, Status::Available | Status::Downloaded)
    }

    /// Whether a downloaded release can be installed now.
    pub fn is_installable(&self) -> bool {
        self.downloaded_version.is_some()
            && match self.status {
                Status::Downloaded => true,
                Status::Error => matches!(self.error_context, None | Some(Step::Install)),
                _ => false,
            }
    }

    /// `offersNotAppliedVersion`.
    pub fn offers_not_applied(&self) -> bool {
        self.not_applied.is_some() && self.not_applied.as_deref() == self.version()
    }

    /// `resolveDesktopUpdateButtonAction`.
    pub fn action(&self) -> Action {
        let failed_download = self.status == Status::Error
            && self.error_context == Some(Step::Download)
            && self.available_version.is_some();
        if self.is_installable() {
            Action::Install
        } else if self.status == Status::Available || failed_download {
            Action::Download
        } else {
            Action::None
        }
    }

    /// `canCheckForUpdate`.
    pub fn can_check(&self) -> bool {
        self.enabled
            && !matches!(
                self.status,
                Status::Disabled | Status::Checking | Status::Downloading
            )
    }

    fn settles(&mut self, status: Status) {
        self.status = status;
        self.message = None;
        self.error_context = None;
        self.track_mismatch = None;
        self.can_retry = false;
        self.download_percent = None;
    }

    /// The download made before stays installable whatever a later check says.
    fn keeps_download(&mut self) {
        self.settles(Status::Downloaded);
        self.download_percent = Some(100.);
        self.can_retry = true;
    }

    pub fn check_starts(&mut self) {
        let has_download = self.downloaded_version.is_some();
        self.settles(Status::Checking);
        self.checked_at = now();
        if has_download {
            self.download_percent = Some(100.);
        } else {
            self.release_notes.clear();
            self.omitted_release_count = 0;
        }
    }

    pub fn check_failed(&mut self, message: String, mismatch: Option<Track>) {
        self.checked_at = now();
        if self.downloaded_version.is_some() {
            self.keeps_download();
            return;
        }
        self.settles(Status::Error);
        self.message = Some(message);
        self.error_context = Some(Step::Check);
        self.can_retry = true;
        self.track_mismatch = mismatch.map(|build_channel| Mismatch { build_channel });
    }

    /// A failed check does not take back what an earlier one found.
    pub fn check_fails(&mut self, message: String) {
        match self.status {
            Status::Available => self.checked_at = now(),
            _ => self.check_failed(message, None),
        }
    }

    pub fn found(&mut self, version: String, notes: Notes) {
        if self.is_offered() && self.available_version.as_ref() == Some(&version) {
            return;
        }
        let is_here = self.downloaded_version.as_ref() == Some(&version);
        if is_here {
            self.keeps_download();
        } else {
            self.settles(Status::Available);
            self.downloaded_version = None;
        }
        if !is_here || !notes.releases.is_empty() {
            self.release_notes = notes.releases;
            self.omitted_release_count = notes.omitted;
        }
        self.available_version = Some(version);
        self.checked_at = now();
    }

    pub fn found_nothing(&mut self) {
        self.checked_at = now();
        if self.downloaded_version.is_some() {
            self.keeps_download();
            self.available_version.clone_from(&self.downloaded_version);
            return;
        }
        self.settles(Status::UpToDate);
        self.available_version = None;
        self.release_notes.clear();
        self.omitted_release_count = 0;
    }

    pub fn download_starts(&mut self) {
        self.settles(Status::Downloading);
        self.download_percent = Some(0.);
    }

    pub fn download_failed(&mut self, message: String) {
        let can_retry = self.available_version.is_some();
        self.settles(if can_retry {
            Status::Available
        } else {
            Status::Error
        });
        self.message = Some(message);
        self.error_context = Some(Step::Download);
        self.can_retry = can_retry;
    }

    pub fn downloaded(&mut self, version: String) {
        self.keeps_download();
        self.available_version = Some(version.clone());
        self.downloaded_version = Some(version);
    }

    pub fn download_lost(&mut self) {
        if let Some(version) = self.downloaded_version.take() {
            self.settles(Status::Available);
            self.available_version = Some(version);
        }
    }

    pub fn install_failed(&mut self, message: String) {
        self.status = Status::Downloaded;
        self.track_mismatch = None;
        self.message = Some(message);
        self.error_context = Some(Step::Install);
        self.can_retry = true;
    }

    /// `getDesktopUpdateDisabledReason`; the policy of the machine (`managed`) wins.
    pub fn disabled_reason(&self, managed: Option<SharedString>) -> Option<SharedString> {
        let own = || {
            let is_off = !self.enabled || self.status == Status::Disabled;
            let known = self.message.as_deref().map(str::trim);
            let known = known.filter(|message| !message.is_empty());
            is_off.then(|| match known {
                Some(message) => message.to_owned().into(),
                None => t("Automatic updates are not available in this build.").into(),
            })
        };
        managed.or_else(own)
    }

    /// `getDesktopUpdateButtonTooltip`.
    pub fn tooltip(&self) -> SharedString {
        let offered = self.available_version.as_deref();
        let here = self.downloaded_version.as_deref();
        if self.is_offered()
            && self.offers_not_applied()
            && let Some(version) = self.version()
        {
            return tr!("Update {version} did not apply. Click to retry.", version).into();
        }
        let ready = |version: &str| {
            tr!(
                "Update {version} downloaded. Click to restart and install.",
                version
            )
        };
        let failed = |version: &str| tr!("Install failed for {version}. Click to retry.", version);
        match (self.status, self.error_context) {
            (Status::Available | Status::Error, Some(Step::Download)) if offered.is_some() => {
                let version = offered.unwrap_or_default();
                tr!("Download failed for {version}. Click to retry.", version).into()
            }
            (Status::Available, _) => match offered {
                Some(version) => tr!("Update {version} ready to download", version).into(),
                None => t("Update available ready to download").into(),
            },
            (Status::Downloading, _) => match self.download_percent {
                Some(percent) => {
                    let percent = percent.floor();
                    tr!("Downloading update ({percent}%)", percent).into()
                }
                None => t("Downloading update").into(),
            },
            (Status::Downloaded | Status::Error, Some(Step::Install)) if here.is_some() => {
                failed(here.unwrap_or_default()).into()
            }
            (Status::Downloaded, _) => match self.version() {
                Some(version) => ready(version).into(),
                None => t("Update ready downloaded. Click to restart and install.").into(),
            },
            (Status::Error, _) => match (here, self.track_mismatch, &self.message) {
                (Some(version), ..) => ready(version).into(),
                (_, Some(mismatch), _) => {
                    mismatch_text(mismatch.build_channel, self.channel).into()
                }
                (_, _, Some(message)) => message.clone().into(),
                _ => t("Update failed").into(),
            },
            // It takes none of the other track's releases, so "up to date" would be wrong.
            (Status::UpToDate, _) if self.channel != Track::own() => tr!(
                "This {build} build ignores {track} releases. Review the update track in Settings to finish the switch.",
                build = Track::own().label(),
                track = self.channel.label()
            )
            .into(),
            _ => self
                .disabled_reason(None)
                .unwrap_or_else(|| t("Up to date").into()),
        }
    }

    /// `getDesktopUpdateCardTitle`.
    pub fn card_title(&self) -> SharedString {
        if self.error_context.is_none() && !self.offers_not_applied() {
            match self.status {
                Status::Available => return t("Update ready to download").into(),
                Status::Downloaded => return t("Update ready to install").into(),
                _ => {}
            }
        }
        self.tooltip()
    }
}

/// `desktopTrackMismatchText`.
pub fn mismatch_text(build: Track, saved: Track) -> String {
    let branch = |track: Track| match track {
        Track::Nightly => "nightly",
        Track::Stable => "other",
    };
    let values = [
        ("build", branch(build).to_owned()),
        ("saved", branch(saved).to_owned()),
    ];
    let english = "This Stable build can't update from the Stable track on its own. Switch the update track back to Stable, or use Review beside Update track to retry the switch to Stable.";
    crate::i18n::chosen(english, &values).unwrap_or_else(|| mismatch_message(build, saved))
}

/// `trackMismatchMessage`: for a server that reports it.
pub fn mismatch_message(build: Track, saved: Track) -> String {
    let name = |track: Track| match track {
        Track::Nightly => "Nightly",
        Track::Stable => "Stable",
    };
    let (build, saved) = (name(build), name(saved));
    format!(
        "This {build} build can't update from the {saved} track on its own. Switch the update track back to {build}, or use Review beside Update track to retry the switch to {saved}."
    )
}
