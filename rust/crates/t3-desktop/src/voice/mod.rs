//! Voice input (`speech/voiceInputSession.ts`, `client-runtime/voice-input/controller.ts`,
//! `useEnvironmentSpeechInput.ts`). There is one microphone, so there is one [`Voice`]: editors
//! lend it a draft, and it records, has the machine someone chose transcribe, and puts the words
//! into that draft.

pub mod consent;
pub mod microphone;
mod setup;
pub mod setup_dialog;
mod take;
pub mod text;
pub mod ui;

use std::collections::VecDeque;
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui_kit::{App, AppContext as _, Context, Entity, Global, SharedString, Subscription, Task};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ProjectId;
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::voice::{Endpoint, LiveText, SHORT, VoiceError};

use crate::i18n::t;
use crate::session::{Machine, Session};
use crate::settings::store::client_read;
use consent::{Choice, Consent, Destination};
pub use setup::{Setup, install};
pub use text::Draft;

/// More levels than any meter draws at once.
const HISTORY: usize = 512;
/// A press that allowed this machine is dropped when recording cannot start this soon.
const GRANT_WINDOW: Duration = Duration::from_secs(5);
const PREWARM_INTERVAL: Duration = Duration::from_secs(120);

/// `CLOUD_SPEECH_LABELS`.
pub fn cloud_label(provider: &str) -> &'static str {
    match provider {
        "openai" => "OpenAI",
        "xai" => "Grok Voice Transcribe",
        "elevenlabs" => "ElevenLabs",
        _ => "OpenRouter",
    }
}

/// `CLOUD_SPEECH_PROVIDER_NAMES`.
pub fn cloud_name(provider: &str) -> &'static str {
    match provider {
        "xai" => "xAI",
        other => cloud_label(other),
    }
}

/// `CloudSpeechError.message`, which the web shows in English too.
fn cloud_message(error: &Value) -> String {
    let name = cloud_name(error["provider"].as_str().unwrap_or_default());
    match error["reason"].as_str().unwrap_or_default() {
        "missing-key" => format!("Add your {name} API key in Settings → Voice."),
        "key-changed" => {
            format!("The {name} key changed before your recording was sent. Try again.")
        }
        "unreadable-key" => format!(
            "Couldn’t read the {name} API key. Unlock the vault on the selected environment or update the key in Settings → Voice. No audio was sent to {name}."
        ),
        "rejected-key" => format!(
            "{name} rejected this API key. Check its permissions and billing in Settings → Voice."
        ),
        "rate-limit" => {
            format!("{name} reached a usage limit. Check the account's quota or try again later.")
        }
        "model-unavailable" => format!(
            "The chosen model isn’t available on {name}. Choose another model in Settings → Voice."
        ),
        _ => format!("{name} couldn’t transcribe this recording. Try again later."),
    }
}

/// Runs `future` on the network runtime and ends it when the answer is no longer awaited.
pub fn fetch<F>(future: F) -> impl Future<Output = Result<F::Output, VoiceError>> + use<F>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let (done, answer) = tokio::sync::oneshot::channel();
    let pump = crate::bridge::spawn_task(async move {
        let _ = done.send(future.await);
    });
    async move {
        let answer = answer.await;
        drop(pump);
        answer.map_err(|_| VoiceError::Transport("The request ended early.".into()))
    }
}

/// `GET` or, with a body, `POST` of a voice endpoint.
pub async fn call(
    endpoint: Endpoint,
    path: String,
    body: Option<Value>,
    limit: Duration,
) -> Result<Value, VoiceError> {
    fetch(async move {
        match body {
            Some(body) => t3_client::voice::post(&endpoint, &path, body, limit).await,
            None => t3_client::voice::get(&endpoint, &path).await,
        }
    })
    .await?
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Preparing,
    Recording,
    Transcribing,
    PostProcessing,
    Error,
}

impl Phase {
    /// `voiceInputBlocksSubmission`.
    pub fn is_busy(self) -> bool {
        !matches!(self, Self::Idle | Self::Error)
    }
}

/// `VoiceInputErrorCode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    MicrophoneBlocked,
    MicrophoneMissing,
    DraftUnavailable,
    Unavailable,
    StartFailed,
    FinishFailed,
    TranscriptionFailed,
    DraftChanged,
    NoSpeech,
    MicrophoneFailed,
    MicrophoneDisconnected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Recovery {
    Retry,
    Settings,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Failure {
    pub message: SharedString,
    pub code: Option<Code>,
    pub recovery: Option<Recovery>,
}

impl Failure {
    fn new(message: impl Into<SharedString>, code: Code) -> Self {
        Self {
            message: message.into(),
            code: Some(code),
            recovery: Some(Recovery::Retry),
        }
    }

    /// One that only its own words describe.
    fn said(message: impl Into<SharedString>) -> Self {
        Self {
            message: message.into(),
            code: None,
            recovery: Some(Recovery::Retry),
        }
    }
}

/// The draft someone dictates into.
#[derive(Clone)]
pub struct Editor {
    pub owner: SharedString,
    /// Names the draft in the pill shown while it is off screen.
    pub label: Option<SharedString>,
    /// The draft's own machine: its vocabulary, and where a transcript is cleaned up.
    pub server: ServerKey,
    pub project: Option<ProjectId>,
    /// Whether a recording goes on once the draft is off screen.
    pub persistent: bool,
    /// Whether the first press may lead to the Voice settings.
    pub offers_setup: bool,
    /// Whether a first model download reports beside the mic rather than in the dialog.
    pub inline_setup: bool,
    pub cleanup: bool,
    pub live_text: bool,
    pub is_shown: Rc<dyn Fn(&App) -> bool>,
    pub open: Option<Rc<dyn Fn(&mut App)>>,
    /// `None` once the draft is gone.
    pub read: Rc<dyn Fn(&mut App) -> Option<Draft>>,
    /// Puts the text in, with the caret at the offset.
    pub write: Rc<dyn Fn(String, usize, &mut App)>,
}

/// Runs with the text once it is in the draft.
type Submit = Box<dyn FnOnce(String, &mut App)>;

/// Where recordings go now.
#[derive(Clone, Debug, PartialEq)]
struct Key {
    grant: String,
    endpoint: Endpoint,
    /// The provider and, for OpenRouter, its model.
    cloud: Option<(String, Option<String>)>,
    /// The server reads 16-bit recordings.
    narrow: bool,
}

/// What `useVoiceTranscriptionDestination` tells the interface.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Place {
    pub grant: Option<String>,
    pub environment: Option<String>,
    pub label: Option<SharedString>,
    pub cloud: Option<String>,
    /// The chosen machine is this computer.
    pub is_here: bool,
    /// Nobody has chosen yet.
    pub is_unset: bool,
    /// Nobody has chosen, and this computer could transcribe.
    pub here: Option<String>,
}

fn supports(machine: &Machine, cloud: bool) -> bool {
    machine.supports(if cloud {
        "cloudVoiceTranscription"
    } else {
        "voiceTranscription"
    })
}

/// How to reach a machine, while it is connected.
pub fn endpoint(machine: &Machine) -> Option<Endpoint> {
    let (base, token) = machine.media().filter(|_| machine.is_connected())?.clone();
    Some(Endpoint { base, token })
}

fn place(session: &Session, choice: &Choice) -> (Place, Option<Key>) {
    let Choice::Granted(grant) = choice else {
        let is_unset = *choice == Choice::Unset;
        let primary = session.primary();
        let here = is_unset && primary.is_local() && supports(primary, false);
        let place = Place {
            is_unset,
            here: (primary.environment_id().filter(|_| here)).map(str::to_owned),
            ..Place::default()
        };
        return (place, None);
    };
    let environment = grant.destination.environment_id();
    let cloud = match &grant.destination {
        Destination::Environment { .. } => None,
        Destination::Cloud {
            provider, model, ..
        } => {
            let model = model.clone().filter(|_| provider == "openrouter");
            Some((provider.clone(), model))
        }
    };
    let machine = session.machine_by_id(environment);
    let label = machine.map(|machine| {
        let label = machine.environment_label();
        match &cloud {
            Some((provider, _)) => crate::tr!(
                "{provider} via {environment}",
                provider = cloud_label(provider),
                environment = label
            ),
            None => label.to_owned(),
        }
    });
    let key = machine
        .filter(|machine| supports(machine, cloud.is_some()) && machine.may_operate())
        .and_then(|machine| {
            Some(Key {
                grant: grant.id.clone(),
                endpoint: endpoint(machine)?,
                cloud: cloud.clone(),
                narrow: machine.supports("voicePcm16"),
            })
        });
    let place = Place {
        grant: Some(grant.id.clone()),
        environment: Some(environment.to_owned()),
        label: label.map(Into::into),
        cloud: cloud.map(|(provider, _)| provider),
        is_here: machine.is_some_and(Machine::is_local),
        ..Place::default()
    };
    (place, key)
}

/// The recording's loudness so far, newest last, and the words heard until now. Apart from
/// [`Voice`], which would otherwise redraw every editor twenty times a second.
pub struct Levels {
    pub history: VecDeque<f32>,
    pub preview: Option<LiveText>,
}

impl Levels {
    pub fn silent() -> Self {
        Self {
            history: std::iter::repeat_n(0., HISTORY).collect(),
            preview: None,
        }
    }

    pub fn push(&mut self, level: f32) {
        self.history.pop_front();
        self.history.push_back(level);
    }
}

/// The audio of a transcription that failed, for the next press to send again.
struct Retry {
    owner: SharedString,
    samples: Rc<Vec<f32>>,
    ready: take::Ready,
    cleanup: take::Cleanup,
}

pub struct Voice {
    session: Entity<Session>,
    place: Place,
    key: Option<Key>,
    /// What the destination says of itself: unanswered, no answer, or its status.
    status: Option<Option<Value>>,
    probe: Option<Task<()>>,
    prewarmed: Option<Instant>,
    phase: Phase,
    failure: Option<Failure>,
    editor: Option<Editor>,
    draft_had_text: bool,
    /// Ends the current recording and has it transcribed.
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    /// The key was let go before the recording began: it ends as it begins.
    stops_at_once: bool,
    /// Ends the clean-up, which leaves the transcript as it was heard.
    skip: Option<tokio::sync::oneshot::Sender<()>>,
    run: Option<Task<()>>,
    retry: Option<Retry>,
    submission: Option<Submit>,
    /// The press that allowed this machine, until its first recording starts.
    press: Option<(Editor, Task<()>)>,
    setup: Option<Setup>,
    quiet: Option<Task<()>>,
    /// Whether a dialog lies over the chat, which then has Escape and the focus.
    pub covered: Option<Rc<dyn Fn(&App) -> bool>>,
    /// The shortcut is down: since when, and whether letting go may end its recording.
    chord: Option<Chord>,
    pub levels: Entity<Levels>,
    _subscriptions: Vec<Subscription>,
}

struct Chord {
    since: Instant,
    started: bool,
}

gpui_kit::actions!(
    voice,
    [
        /// `composer.dictation`.
        Dictate
    ]
);

/// A press this long is a hold, which ends when the shortcut is let go.
const HOLD: Duration = Duration::from_millis(300);

struct VoiceHandle(Entity<Voice>);

impl Global for VoiceHandle {}

/// Starts to follow the chosen destination. Opens no device.
pub fn init(session: &Entity<Session>, cx: &mut App) -> Entity<Voice> {
    consent::load(cx);
    let voice = cx.new(|cx| {
        let subscriptions = vec![
            cx.observe(session, |this: &mut Voice, _, cx| this.follow(cx)),
            cx.observe_global::<Consent>(|this, cx| this.follow(cx)),
        ];
        let mut voice = Voice {
            levels: cx.new(|_| Levels::silent()),
            session: session.clone(),
            place: Place::default(),
            key: None,
            status: None,
            probe: None,
            prewarmed: None,
            phase: Phase::Idle,
            failure: None,
            editor: None,
            draft_had_text: false,
            stop: None,
            stops_at_once: false,
            skip: None,
            run: None,
            retry: None,
            submission: None,
            press: None,
            setup: None,
            quiet: None,
            covered: None,
            chord: None,
            _subscriptions: subscriptions,
        };
        voice.follow(cx);
        voice
    });
    cx.set_global(VoiceHandle(voice.clone()));
    voice
}

thread_local! {
    /// Escape was for the recording: whoever else looks at that key leaves it alone.
    static TOOK_KEY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn took_key() -> bool {
    TOOK_KEY.get()
}

/// Looks at every key before the text boxes do.
pub fn watch_keys(cx: &mut App) -> Subscription {
    cx.intercept_keystrokes(|event, _, cx| {
        TOOK_KEY.set(false);
        let Some(voice) = handle(cx).filter(|_| event.keystroke.key == "escape") else {
            return;
        };
        if !voice.read(cx).is_covered(cx) && voice.update(cx, |voice, cx| voice.escape(cx)) {
            TOOK_KEY.set(true);
            cx.stop_propagation();
        }
    })
}

pub fn handle(cx: &App) -> Option<Entity<Voice>> {
    cx.try_global::<VoiceHandle>().map(|voice| voice.0.clone())
}

/// What one editor shows of [`Voice`].
pub struct View<'a> {
    pub phase: Phase,
    pub failure: Option<&'a Failure>,
    /// Whether the mic is offered at all.
    pub available: bool,
    /// Another draft holds the microphone.
    pub busy_elsewhere: bool,
    /// The draft held text when the recording began, so its meter must not cover it.
    pub had_text: bool,
    /// Bytes so far and in all of a first model download beside the mic.
    pub download: Option<(f64, f64)>,
}

impl View<'_> {
    pub fn none() -> Self {
        Self {
            phase: Phase::Idle,
            failure: None,
            available: false,
            busy_elsewhere: false,
            had_text: false,
            download: None,
        }
    }

    /// The level row stands in for an empty draft until the transcript lands.
    pub fn covers_draft(&self) -> bool {
        let shows = Phase::Recording as u8..=Phase::PostProcessing as u8;
        !self.had_text && shows.contains(&(self.phase as u8))
    }

    pub fn level_floats(&self) -> bool {
        self.had_text && matches!(self.phase, Phase::Recording | Phase::Transcribing)
    }
}

impl Voice {
    fn owns(&self, owner: &str) -> bool {
        self.editor.as_ref().is_some_and(|e| e.owner == owner)
    }

    pub fn view(&self, owner: &str, offers_setup: bool) -> View<'_> {
        let owns = self.owns(owner);
        let busy_elsewhere = !owns && self.phase.is_busy();
        let ready = match &self.place.grant {
            None => self.place.here.is_some() || self.place.is_unset && offers_setup,
            Some(_) => {
                let answered = matches!(&self.status, Some(status)
                    if status.as_ref().is_none_or(|status| status["supported"] != false));
                self.key
                    .as_ref()
                    .is_some_and(|key| key.cloud.is_some() || answered)
            }
        };
        let download = self
            .setup
            .as_ref()
            .filter(|setup| setup.inline && setup.downloading && setup.editor.owner == owner);
        View {
            phase: if owns { self.phase } else { Phase::Idle },
            failure: self.failure.as_ref().filter(|_| owns),
            available: ready && !busy_elsewhere,
            busy_elsewhere,
            had_text: owns && self.draft_had_text,
            download: download.map(Setup::progress),
        }
    }

    pub fn place(&self) -> &Place {
        &self.place
    }

    pub fn setup(&self) -> Option<&Setup> {
        self.setup.as_ref()
    }

    pub fn status(&self) -> Option<&Value> {
        self.status.as_ref()?.as_ref()
    }

    pub fn is_busy(&self) -> bool {
        self.phase.is_busy()
    }

    /// The draft that records, or has something to say, and its phase.
    pub fn current(&self) -> Option<(&Editor, Phase, Option<&Failure>)> {
        let editor = self.editor.as_ref().filter(|_| self.phase != Phase::Idle)?;
        Some((editor, self.phase, self.failure.as_ref()))
    }

    /// Takes over a changed destination: a recording for another one is dropped.
    fn follow(&mut self, cx: &mut Context<Self>) {
        let (place, key) = place(self.session.read(cx), &consent::audio(cx));
        if place != self.place {
            self.place = place;
            cx.notify();
        }
        if key != self.key {
            if self.phase != Phase::Idle {
                self.reset(cx);
            }
            self.setup = None;
            self.status = None;
            self.probe = None;
            self.prewarmed = None;
            self.key = key;
            self.look(cx);
        }
    }

    /// Asks the destination how it is.
    fn look(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let Some(key) = self.key.clone().filter(|key| key.cloud.is_none()) else {
            self.go_on(cx);
            return;
        };
        self.probe = Some(cx.spawn(async move |this, cx| {
            let status = call(key.endpoint, "/api/voice/status".into(), None, SHORT).await;
            let _ = this.update(cx, |this, cx| {
                this.status = Some(status.ok());
                this.go_on(cx);
                cx.notify();
            });
        }));
    }

    /// Continues the press that allowed this machine.
    fn go_on(&mut self, cx: &mut Context<Self>) {
        if self.key.is_some()
            && let Some((editor, _)) = self.press.take()
        {
            self.begin(editor, cx);
        }
    }

    fn set_phase(&mut self, phase: Phase, cx: &mut Context<Self>) {
        self.phase = phase;
        if !matches!(phase, Phase::Recording | Phase::Transcribing) {
            self.levels.update(cx, |levels, cx| {
                *levels = Levels::silent();
                cx.notify();
            });
        }
        cx.notify();
    }

    /// Drops whatever is going on, with its microphone and its audio.
    fn reset(&mut self, cx: &mut Context<Self>) {
        self.run = None;
        self.stop = None;
        self.skip = None;
        self.stops_at_once = false;
        self.retry = None;
        self.submission = None;
        self.failure = None;
        self.quiet = None;
        self.set_phase(Phase::Idle, cx);
    }

    fn fail(&mut self, failure: Failure, cx: &mut Context<Self>) {
        self.stop = None;
        self.skip = None;
        self.stops_at_once = false;
        self.submission = None;
        // Silence is no failure: its note clears itself.
        self.quiet = (failure.code == Some(Code::NoSpeech)).then(|| {
            cx.spawn(async move |this, cx| {
                let wait = Duration::from_millis(2_500);
                cx.background_executor().timer(wait).await;
                let _ = this.update(cx, |this, cx| {
                    if this.phase == Phase::Error {
                        this.reset(cx);
                    }
                });
            })
        });
        self.failure = Some(failure);
        self.set_phase(Phase::Error, cx);
    }

    /// The mic was pressed for `editor`.
    pub fn start(&mut self, editor: Editor, cx: &mut Context<Self>) {
        if !self.phase.is_busy() {
            self.stops_at_once = false;
            self.begin(editor, cx);
        }
    }

    fn begin(&mut self, editor: Editor, cx: &mut Context<Self>) {
        if self.phase.is_busy() {
            return;
        }
        if let Some(setup) = &mut self.setup
            && setup.downloading
        {
            // One beside the mic reports there already.
            if !setup.inline {
                setup.open = true;
                cx.notify();
            }
            return;
        }
        let Some(_) = &self.place.grant else {
            if let Some(environment_id) = self.place.here.clone() {
                // This press is the consent: the audio stays on this machine.
                let expiry = cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(GRANT_WINDOW).await;
                    let _ = this.update(cx, |this, _| this.press = None);
                });
                self.press = Some((editor, expiry));
                consent::choose(Some(Destination::Environment { environment_id }), cx);
            } else if self.place.is_unset && editor.offers_setup {
                self.session.update(cx, |_, cx| {
                    let page = "/settings/voice#voice-transcription-destination";
                    cx.emit(crate::session::OpenSettings(page));
                });
            }
            return;
        };
        let Some(key) = self.key.clone() else {
            return;
        };
        self.setup = None;
        if self.status().is_some_and(|s| s["state"] == "missing-model") {
            // Setting it up must not open the microphone.
            self.recheck(key, editor, cx);
            return;
        }
        self.record(key, editor, cx);
    }

    /// A model may have been chosen elsewhere since the last look.
    fn recheck(&mut self, key: Key, editor: Editor, cx: &mut Context<Self>) {
        let endpoint = key.endpoint.clone();
        self.probe = Some(cx.spawn(async move |this, cx| {
            let status = call(endpoint, "/api/voice/status".into(), None, SHORT).await;
            let _ = this.update(cx, |this, cx| match status {
                Ok(status) => {
                    if !this.answered(&status, &editor, cx) {
                        this.record(key, editor, cx);
                    }
                }
                Err(error) => {
                    let toast = crate::toast::Toast::new(
                        crate::toast::Kind::Error,
                        t("Could not start voice input"),
                    );
                    crate::toast::show(toast.description(error.to_string()), cx);
                }
            });
        }));
    }

    /// Takes a fresh status over; true when it rules a recording out.
    fn answered(&mut self, status: &Value, editor: &Editor, cx: &mut Context<Self>) -> bool {
        self.status = Some(Some(status.clone()));
        cx.notify();
        if status["supported"] == false {
            let reason = status["reason"].as_str().unwrap_or_default().to_owned();
            let title = t("Voice input is not available");
            let toast = crate::toast::Toast::new(crate::toast::Kind::Error, title);
            crate::toast::show(toast.description(reason), cx);
            true
        } else if status["state"] == "missing-model" {
            self.offer_setup(editor.clone(), cx);
            true
        } else {
            false
        }
    }

    fn record(&mut self, key: Key, editor: Editor, cx: &mut Context<Self>) {
        self.quiet = None;
        self.submission = None;
        self.failure = None;
        let retry = self
            .retry
            .take()
            .filter(|retry| retry.owner == editor.owner);
        self.editor = Some(editor.clone());
        self.draft_had_text = false;
        self.set_phase(Phase::Preparing, cx);
        self.run = Some(cx.spawn(async move |this, cx| {
            let ended = take::run(&this, key, editor.clone(), retry, cx).await;
            let _ = this.update(cx, |this, cx| match ended {
                Ok(text) => {
                    let submission = this.submission.take();
                    this.failure = None;
                    this.set_phase(Phase::Idle, cx);
                    if let Some(submit) = submission {
                        cx.defer(move |cx| submit(text, cx));
                    }
                }
                Err(take::End::Failed(failure)) => this.fail(failure, cx),
                Err(take::End::Refused(status)) => {
                    this.reset(cx);
                    this.answered(&status, &editor, cx);
                }
            });
        }));
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        match self.stop.take() {
            Some(stop) if self.phase == Phase::Recording => {
                let _ = stop.send(());
                self.set_phase(Phase::Transcribing, cx);
            }
            stop => {
                self.stop = stop;
                self.stops_at_once = self.phase == Phase::Preparing || self.press.is_some();
            }
        }
    }

    /// The shortcut went down, with the draft it may start in. Its repeats do nothing.
    pub fn chord(&mut self, editor: Option<Editor>, cx: &mut Context<Self>) {
        if self.chord.is_some() {
            return;
        }
        let editor = editor.filter(|_| !self.phase.is_busy());
        self.chord = Some(Chord {
            since: Instant::now(),
            started: editor.is_some(),
        });
        if let Some(editor) = editor {
            self.start(editor, cx);
        } else if self.phase == Phase::Recording {
            self.stop(cx);
        }
    }

    pub fn is_covered(&self, cx: &App) -> bool {
        self.setup.as_ref().is_some_and(|setup| setup.open)
            || self.covered.as_ref().is_some_and(|covered| covered(cx))
    }

    pub fn is_held(&self) -> bool {
        self.chord.is_some()
    }

    /// A key of the shortcut was let go, or the window lost the keyboard.
    pub fn chord_released(&mut self, cx: &mut Context<Self>) {
        let Some(chord) = self.chord.take().filter(|chord| chord.started) else {
            return;
        };
        let ends = match client_read("voiceShortcutMode", cx).as_str() {
            Some("hold") => true,
            Some("toggle") => false,
            _ => chord.since.elapsed() >= HOLD,
        };
        if ends {
            self.stop(cx);
        }
    }

    /// Escape discards what is being said; false when nothing is.
    pub fn escape(&mut self, cx: &mut Context<Self>) -> bool {
        let held = self
            .chord
            .as_mut()
            .is_some_and(|c| std::mem::take(&mut c.started));
        let busy = self.phase.is_busy();
        if let Some(owner) = self
            .editor
            .as_ref()
            .filter(|_| busy)
            .map(|e| e.owner.clone())
        {
            self.cancel(&owner, cx);
        }
        if held {
            self.press = None;
        }
        held || busy
    }

    /// Escape, or the draft can no longer take the words.
    pub fn cancel(&mut self, owner: &str, cx: &mut Context<Self>) {
        self.press.take_if(|(editor, _)| editor.owner == owner);
        self.setup.take_if(|setup| setup.editor.owner == owner);
        if self.owns(owner) && self.phase != Phase::Idle {
            self.reset(cx);
        }
    }

    /// The draft went off screen. A thread's keeps recording; the words go where it is stored.
    pub fn leave(&mut self, owner: &str, cx: &mut Context<Self>) {
        let stays = self.editor.as_ref().is_some_and(|e| e.persistent);
        if !(self.owns(owner) && stays) {
            self.cancel(owner, cx);
        }
    }

    pub fn skip_cleanup(&mut self) {
        if let Some(skip) = self.skip.take() {
            let _ = skip.send(());
        }
    }

    /// Sends the draft once what is being said is in it. False when nothing is.
    pub fn submit_after(&mut self, owner: &str, submit: Submit, cx: &mut Context<Self>) -> bool {
        if !self.owns(owner) || !self.phase.is_busy() {
            return false;
        }
        self.submission = Some(submit);
        if self.phase == Phase::Recording {
            self.stop(cx);
        }
        true
    }

    /// The pointer or focus reached the mic: loads the model ahead of the press.
    pub fn prewarm(&mut self, cx: &mut Context<Self>) {
        let recent = self
            .prewarmed
            .is_some_and(|at| at.elapsed() < PREWARM_INTERVAL);
        let local = self.key.as_ref().filter(|key| key.cloud.is_none());
        let Some(key) = local.filter(|_| !recent && self.phase == Phase::Idle) else {
            return;
        };
        if self
            .status()
            .is_some_and(|status| status["supported"] == false)
        {
            return;
        }
        let at = Instant::now();
        self.prewarmed = Some(at);
        let endpoint = key.endpoint.clone();
        cx.spawn(async move |this, cx| {
            let status = call(endpoint.clone(), "/api/voice/status".into(), None, SHORT).await;
            // Preparing alone would refuse a recording started while the model loads.
            let warms = |status: &Value| {
                status["supportsConcurrentPreparation"] == true
                    && status["modelUnloadTimeout"] != "immediately"
                    && status["state"] != "missing-model"
            };
            let done = match status {
                Ok(status) if status["supportsConcurrentPreparation"] != true => true,
                Ok(status) if warms(&status) => {
                    let current = this.update(cx, |this, _| this.prewarmed == Some(at));
                    let path = "/api/voice/models/prepare".into();
                    let limit = Duration::from_secs(120);
                    current.unwrap_or(false)
                        && call(endpoint, path, Some(json!({})), limit).await.is_ok()
                }
                _ => false,
            };
            let _ = this.update(cx, |this, _| {
                this.prewarmed.take_if(|begun| !done && *begun == at);
            });
        })
        .detach();
    }

    /// The model was changed or unloaded: the next hover loads it again, and the mic asks anew.
    pub fn models_changed(&mut self, cx: &mut Context<Self>) {
        self.prewarmed = None;
        if !self.phase.is_busy() {
            self.look(cx);
        }
    }
}

/// `chooseRecordingMicrophone`: notes the microphones seen for the first time, and tells which one
/// to record from, empty for the system's own.
fn choose_microphone(devices: &[Value], cx: &mut App) -> String {
    let order = microphones(cx);
    let next = consent::order::remember(&order, devices);
    let chosen = consent::order::preferred(&next, devices).map(consent::order::key);
    let chosen = chosen.unwrap_or_default().to_owned();
    if next != order {
        save_microphones(next, cx);
    }
    chosen
}

pub fn microphones(cx: &App) -> Vec<Value> {
    consent::order::of(
        &client_read("voiceMicrophones", cx),
        &client_read("voiceMicrophone", cx),
    )
}

pub fn save_microphones(order: Vec<Value>, cx: &mut App) {
    let entry = ("voiceMicrophones".to_owned(), Value::Array(order));
    crate::settings::store::set_client(vec![entry], cx);
}

/// The microphones plugged in now, asked for off the main thread.
pub async fn list_microphones(cx: &gpui_kit::AsyncApp) -> Option<Vec<Value>> {
    let list = async { microphone::list() };
    cx.background_executor().spawn(list).await
}
