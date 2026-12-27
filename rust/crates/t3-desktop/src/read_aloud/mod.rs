//! Read aloud (`client-runtime/src/readAloud.ts`, `apps/web/src/speech/readAloud.ts`): one reply at
//! a time is made into speech by the environment chosen in Settings, played here, and followed
//! word by word.

mod bar;
mod follow;
mod playback;
mod speech;

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui_kit::{
    App, AppContext as _, AsyncApp, Context, Entity, Global, SharedString, Task, WeakEntity,
};
use serde_json::{Value, json};
use t3_client::voice::{CLOUD, Endpoint, LONG, SHORT, VoiceError};

pub use bar::{Bar, button, shown, speed_label};
pub use follow::{Follower, Marks, colors, on_page, reply_id, scroll_watch};
use playback::{Playback, State as Sound};
pub use speech::Reading;
use speech::{Speech, Words};

use crate::i18n::t;
use crate::session::SessionHandle;
use crate::settings::store::client_read;
use crate::voice::{Levels, call, cloud_name, endpoint};

/// `READ_ALOUD_LEVEL_INTERVAL_MS`: how often the meter and the clock move.
const TICK: Duration = Duration::from_millis(50);
const WARM_INTERVAL: Duration = Duration::from_secs(4 * 60);
/// A jump to a word's start can land a frame before it; that still counts as the word.
const WORD_TOLERANCE: f64 = 0.06;
/// The sample of the settings page.
pub const PREVIEW: &str = "read-aloud-preview";
pub const SPEEDS: [f64; 4] = [0.75, 1., 1.25, 1.5];

/// `READ_ALOUD_LABELS`.
pub fn provider_label(provider: &str) -> &'static str {
    match provider {
        "off" => "Off",
        "system" => "System voices",
        "local" => "Local model",
        "xai" => "Grok TTS",
        "elevenlabs" => "ElevenLabs",
        _ => "OpenRouter",
    }
}

/// `ReadAloudSettings`.
#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub provider: String,
    pub environment: Option<String>,
    pub model: String,
    pub voice: String,
    pub speed: f64,
    pub language: String,
    pub skip_code: bool,
}

impl Settings {
    pub fn read(cx: &App) -> Self {
        let value = client_read("readAloud", cx);
        let text = |key: &str| value[key].as_str().unwrap_or_default().to_owned();
        let provider = match value["provider"].as_str() {
            // OpenAI's speech models are gone.
            None | Some("openai" | "chatgpt") => "off".to_owned(),
            Some(provider) => provider.to_owned(),
        };
        Self {
            provider,
            environment: value["environmentId"].as_str().map(str::to_owned),
            model: text("model"),
            voice: text("voice"),
            speed: value["speed"].as_f64().unwrap_or(1.),
            language: Some(text("language"))
                .filter(|language| !language.is_empty())
                .unwrap_or_else(|| "auto".into()),
            skip_code: value["skipCodeBlocks"] != false,
        }
    }

    pub fn is_off(&self) -> bool {
        self.provider == "off"
    }
}

/// Changes some of the read-aloud settings, in the shape they are stored in.
pub fn save(patch: &Value, cx: &mut App) {
    let settings = Settings::read(cx);
    let mut value = json!({
        "provider": settings.provider,
        "environmentId": settings.environment,
        "model": settings.model,
        "voice": settings.voice,
        "speed": settings.speed,
        "language": settings.language,
        "skipCodeBlocks": settings.skip_code,
        "backgroundPlayback": client_read("readAloud", cx)["backgroundPlayback"] != false,
    });
    for (key, new) in patch.as_object().into_iter().flatten() {
        value[key] = new.clone();
    }
    crate::settings::store::set_client(vec![("readAloud".into(), value)], cx);
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Idle,
    Loading,
    Playing,
    Paused,
    Failed,
}

/// Where a reading starts, as an offset in the reply's markdown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
    Top,
    Block(usize),
    Word(usize),
}

/// What a reply's button does now (`readAloudButtonAction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Read,
    Resume,
    Stop,
    Cancel,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Away {
    Above,
    Below,
}

/// The reply that is read: kept, so that a jump within it reads it again with the same settings.
#[derive(Clone)]
struct Job {
    id: SharedString,
    source: SharedString,
    settings: Settings,
    speech: Arc<Speech>,
}

/// A word of the current piece and when it is heard.
struct Timed {
    /// In the spoken text.
    spoken: Range<usize>,
    at: f64,
}

/// The piece of the text the environment speaks now.
struct Piece {
    endpoint: Endpoint,
    token: String,
    playback: Playback,
    /// The speed the audio was made with: later ones are relative to it.
    made_with: f64,
    /// The piece, and where its audio begins after a lead-in that was spoken only for context.
    spoken: Range<usize>,
    audible: usize,
    words: Vec<Timed>,
    /// The words' times are only spread over the audio.
    estimated: bool,
    current: Option<usize>,
    _timings: Task<()>,
}

pub struct ReadAloud {
    status: Status,
    id: Option<SharedString>,
    error: Option<SharedString>,
    job: Option<Job>,
    piece: Option<Piece>,
    reading: Option<Reading>,
    /// The spoken offset last heard, to read on from at another speed.
    spoken_at: usize,
    paused: bool,
    resumed: Arc<tokio::sync::Notify>,
    /// Where the word being read is while it is scrolled out of view.
    pub away: Option<Away>,
    pub levels: Entity<Levels>,
    level: f32,
    /// A start that still prepares its words, and the reading itself.
    pending: Option<Task<()>>,
    run: Option<Task<()>>,
    warmed: HashMap<(String, String), Instant>,
}

struct Handle(Entity<ReadAloud>);

impl Global for Handle {}

pub fn init(cx: &mut App) {
    let levels = cx.new(|_| Levels::silent());
    let entity = cx.new(|_| ReadAloud {
        status: Status::Idle,
        id: None,
        error: None,
        job: None,
        piece: None,
        reading: None,
        spoken_at: 0,
        paused: false,
        resumed: Arc::default(),
        away: None,
        levels,
        level: 0.,
        pending: None,
        run: None,
        warmed: HashMap::new(),
    });
    cx.set_global(Handle(entity));
}

pub fn handle(cx: &App) -> Option<Entity<ReadAloud>> {
    cx.try_global::<Handle>().map(|handle| handle.0.clone())
}

/// Another sound of the app starts.
pub fn pause_for_media(cx: &mut App) {
    if let Some(reader) = handle(cx) {
        reader.update(cx, ReadAloud::pause);
    }
}

/// The player for a composer.
pub fn bar(cx: &mut App) -> Option<Entity<Bar>> {
    let reader = handle(cx)?;
    Some(cx.new(|cx| Bar::new(reader, cx)))
}

fn connection(environment: Option<&str>, cx: &App) -> Option<Endpoint> {
    let session = cx.global::<SessionHandle>().0.read(cx);
    endpoint(session.machine_by_id(environment?)?)
}

/// Finds the word at `seconds`: the last one that started.
fn word_index(words: &[Timed], seconds: f64) -> Option<usize> {
    words
        .partition_point(|word| word.at <= seconds + WORD_TOLERANCE)
        .checked_sub(1)
}

/// Spreads the words of `text` over its audio by length, with longer pauses after punctuation.
fn estimate(text: &str, starts: usize, duration: f64) -> Vec<Timed> {
    let mut words = Vec::new();
    let mut at = 0;
    loop {
        let word = speech::word_at(text, at);
        // Past the last word it is found again.
        if word.is_empty() || word.end == at {
            break;
        }
        at = word.end;
        words.push(word);
    }
    let weight = |word: &Range<usize>| {
        let word = &text[word.clone()];
        let pause = match word.chars().last() {
            Some(last) if ".!?。！？".contains(last) => 4,
            Some(last) if ",;:，、；：".contains(last) => 2,
            _ => 0,
        };
        (speech::units(word) + 1 + pause) as f64
    };
    let total: f64 = words.iter().map(weight).sum();
    let mut elapsed = 0.;
    words
        .into_iter()
        .map(|word| {
            let at = elapsed / total * duration;
            elapsed += weight(&word);
            Timed {
                spoken: starts + word.start..starts + word.end,
                at,
            }
        })
        .collect()
}

/// `SpeechSynthesisError.message`, which the web shows in English too.
fn refusal(error: &VoiceError) -> String {
    let Some(body) = error.tagged("SpeechSynthesisError") else {
        return error.to_string();
    };
    let name = provider_label(body["provider"].as_str().unwrap_or_default());
    match body["reason"].as_str().unwrap_or_default() {
        "missing-key" => format!("Add your {name} API key in Settings → Voice."),
        "unreadable-key" => format!(
            "Unlock the API key vault on the selected environment. No text was sent to {name}."
        ),
        "key-changed" => format!("The {name} API key changed. Start reading again."),
        "rejected-key" => {
            format!("{name} rejected the API key. Check its permissions and billing.")
        }
        "rate-limit" => format!("{name} reached a usage limit. Try again later."),
        "model-unavailable" => {
            format!("Choose an available {name} speech model in Settings → Voice.")
        }
        "missing-model" => "Download a local speech model in Settings → Voice.".into(),
        _ => format!("{name} could not generate speech. Try again later."),
    }
}

/// `CLOUD_SPEECH_PROVIDER_NAMES`, for the settings page.
pub fn company(provider: &str) -> &'static str {
    cloud_name(provider)
}

/// What a voice says for `source`, with the environment's words for its formulas.
async fn prepare(
    source: SharedString,
    skip_code: bool,
    math: Option<Option<Endpoint>>,
    cx: &AsyncApp,
) -> Arc<Speech> {
    let mut words = Words::default();
    if let Some(endpoint) = math {
        let found = source.clone();
        let formulas = async move { speech::formulas(&found) };
        let formulas = cx.background_executor().spawn(formulas).await;
        let mut spoken = HashMap::new();
        if let Some(endpoint) = endpoint.filter(|_| !formulas.is_empty()) {
            let asked: Vec<_> = formulas
                .iter()
                .take(1_000)
                .map(|formula| json!({ "tex": formula.tex, "display": formula.display }))
                .collect();
            let language = crate::i18n::language();
            let language = language.split('-').next().unwrap_or("en");
            let body = json!({ "formulas": asked, "language": language });
            let path = "/api/voice/synthesis/math".to_owned();
            // Without an answer a formula is read as its source.
            let answer = call(endpoint, path, Some(body), SHORT).await;
            let said = answer.ok().unwrap_or_default();
            let said = said["words"].as_array().into_iter().flatten();
            for (formula, words) in formulas.into_iter().zip(said) {
                if let Some(words) = words.as_str() {
                    spoken.insert(formula.tex, words.to_owned());
                }
            }
        }
        words.math = Some(spoken);
    }
    let speech = async move { Arc::new(speech::speech(&source, skip_code, &words)) };
    cx.background_executor().spawn(speech).await
}

impl ReadAloud {
    pub fn status(&self) -> Status {
        self.status
    }

    pub fn is_shown(&self) -> bool {
        matches!(
            self.status,
            Status::Loading | Status::Playing | Status::Paused
        )
    }

    /// Whether reply `id` is read, paused, or made into speech.
    pub fn reads(&self, id: &str) -> bool {
        self.is_shown() && self.id.as_deref() == Some(id)
    }

    pub fn id(&self) -> Option<&SharedString> {
        self.id.as_ref()
    }

    pub fn error_of(&self, id: &str) -> Option<&SharedString> {
        self.error
            .as_ref()
            .filter(|_| self.id.as_deref() == Some(id))
    }

    fn job_of(&self, id: &str) -> Option<&Job> {
        self.job.as_ref().filter(|job| job.id == id)
    }

    /// The markdown of reply `id`, which every offset is in.
    pub fn source(&self, id: &str) -> Option<&SharedString> {
        self.job_of(id).map(|job| &job.source)
    }

    /// The block and word reply `id` is at.
    pub fn reading(&self, id: &str) -> Option<&Reading> {
        self.job_of(id)?;
        self.reading.as_ref()
    }

    /// The spoken word around `at` of reply `id`'s markdown, unless it belongs to a link.
    pub fn word_under(&self, id: &str, at: usize) -> Option<Range<usize>> {
        let speech = &self.job_of(id)?.speech;
        if speech.is_link(at) {
            return None;
        }
        // The end of a word belongs to it too.
        let near = |at: usize| {
            let spoken = speech.word_from(at)?;
            let word = speech.reading(speech::word_at(&speech.text, spoken))?.word;
            (word.start <= at && at <= word.end).then_some(word)
        };
        near(at).or_else(|| near(at.checked_sub(1)?))
    }

    pub fn is_link(&self, id: &str, at: usize) -> bool {
        self.job_of(id).is_some_and(|job| job.speech.is_link(at))
    }

    pub fn action(&self, id: &str) -> Action {
        if self.id.as_deref() != Some(id) {
            return Action::Read;
        }
        match self.status {
            Status::Loading => Action::Cancel,
            Status::Playing => Action::Stop,
            Status::Paused => Action::Resume,
            Status::Idle | Status::Failed => Action::Read,
        }
    }

    fn set_status(&mut self, status: Status, cx: &mut Context<Self>) {
        self.status = status;
        // A paused reading keeps its bars.
        if !matches!(status, Status::Playing | Status::Paused) {
            self.quiet(cx);
        }
        cx.notify();
    }

    fn quiet(&mut self, cx: &mut Context<Self>) {
        self.level = 0.;
        self.levels.update(cx, |levels, cx| {
            *levels = Levels::silent();
            cx.notify();
        });
    }

    fn release(&mut self, cx: &mut Context<Self>) {
        self.run = None;
        self.job = None;
        self.piece = None;
        self.reading = None;
        self.away = None;
        self.paused = false;
        self.id = None;
        self.error = None;
        self.set_status(Status::Idle, cx);
    }

    pub fn stop(&mut self, cx: &mut Context<Self>) {
        self.pending = None;
        self.release(cx);
    }

    fn fail(&mut self, id: SharedString, error: SharedString, cx: &mut Context<Self>) {
        self.release(cx);
        // The settings page shows the error in its own row.
        if id != PREVIEW {
            let toast =
                crate::toast::Toast::new(crate::toast::Kind::Error, t("Could not read aloud"));
            crate::toast::show(toast.description(error.clone()), cx);
        }
        self.id = Some(id);
        self.error = Some(error);
        self.set_status(Status::Failed, cx);
    }

    /// Loads the environment's local model ahead of the first click, at most every few minutes.
    pub fn warm(&mut self, cx: &mut Context<Self>) {
        let settings = Settings::read(cx);
        let Some(environment) = settings
            .environment
            .filter(|_| settings.provider == "local")
        else {
            return;
        };
        let key = (environment, settings.model);
        if (self.warmed.get(&key)).is_some_and(|at| at.elapsed() < WARM_INTERVAL) {
            return;
        }
        let Some(endpoint) = connection(Some(&key.0), cx) else {
            return;
        };
        self.warmed.insert(key.clone(), Instant::now());
        cx.spawn(async move |this, cx| {
            let path = "/api/voice/synthesis/local/prepare".to_owned();
            let body = json!({ "model": key.1 });
            if call(endpoint, path, Some(body), CLOUD).await.is_err() {
                let _ = this.update(cx, |this, _| this.warmed.remove(&key));
            }
        })
        .detach();
    }

    /// Reads `source` aloud. What is read now goes on until the new words are known; with
    /// `keeps_pause` a paused reading stays paused.
    pub fn start(
        &mut self,
        id: SharedString,
        source: SharedString,
        settings: Settings,
        from: Start,
        keeps_pause: bool,
        cx: &mut Context<Self>,
    ) {
        let known = self.job.as_ref().filter(|job| {
            job.id == id && job.source == source && job.settings.skip_code == settings.skip_code
        });
        if let Some(speech) = known.map(|job| job.speech.clone()) {
            self.pending = None;
            let job = Job {
                id,
                source,
                settings,
                speech,
            };
            self.begin(job, from, keeps_pause, cx);
            return;
        }
        let math = crate::prefs::math().then(|| connection(settings.environment.as_deref(), cx));
        self.pending = Some(cx.spawn(async move |this, cx| {
            let speech = prepare(source.clone(), settings.skip_code, math, cx).await;
            let _ = this.update(cx, |this, cx| {
                let job = Job {
                    id,
                    source,
                    settings,
                    speech,
                };
                this.begin(job, from, keeps_pause, cx);
            });
        }));
    }

    fn begin(&mut self, job: Job, from: Start, keeps_pause: bool, cx: &mut Context<Self>) {
        let speech = job.speech.clone();
        let offset = match from {
            Start::Top => Some(0),
            Start::Block(at) => speech.block_from(at).map(|block| block.spoken.start),
            Start::Word(at) => speech.word_from(at),
        };
        // Nothing is read after that place, such as in a skipped closing code block.
        let Some(offset) = offset else {
            return;
        };
        let paused = keeps_pause && self.paused;
        self.release(cx);
        if job.settings.is_off() {
            return;
        }
        // Speech picked up inside a sentence is made from its start, for context.
        let lead_in = match from {
            Start::Word(_) => speech.sentence_start(offset),
            _ => offset,
        };
        let pieces: Vec<_> = speech::split(&speech.text[lead_in..], speech::MAX_TEXT)
            .into_iter()
            .map(|piece| lead_in + piece.start..lead_in + piece.end)
            .collect();
        if pieces.is_empty() {
            return;
        }
        self.paused = paused;
        self.id = Some(job.id.clone());
        self.job = Some(job);
        self.set_status(
            if paused {
                Status::Paused
            } else {
                Status::Loading
            },
            cx,
        );
        self.run = Some(cx.spawn(async move |this, cx| {
            let read = read(&this, pieces, offset, cx).await;
            let _ = this.update(cx, |this, cx| {
                // The task that runs this is `run` itself, which must not be dropped here.
                let run = this.run.take();
                match (read, this.id.clone()) {
                    (Err(Broken::Gone(at)), _) => this.restart(at, cx),
                    (Err(Broken::Said(error)), Some(id)) => this.fail(id, error, cx),
                    _ => this.release(cx),
                }
                if let Some(run) = run {
                    run.detach();
                }
            });
        }));
    }

    /// Reads again from the spoken offset `at`.
    fn restart(&mut self, at: usize, cx: &mut Context<Self>) {
        let Some(job) = self.job.clone() else {
            return;
        };
        match job.speech.source_from(at) {
            Some(from) => self.begin(job, Start::Word(from), true, cx),
            None => self.release(cx),
        }
    }

    pub fn pause(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.status, Status::Playing | Status::Loading) {
            return;
        }
        self.paused = true;
        if let Some(piece) = &self.piece {
            piece.playback.set_paused(true);
        }
        self.levels.update(cx, |levels, cx| {
            levels.push(0.);
            cx.notify();
        });
        self.set_status(Status::Paused, cx);
    }

    pub fn resume(&mut self, cx: &mut Context<Self>) {
        if self.status != Status::Paused {
            return;
        }
        self.paused = false;
        let mut status = Status::Loading;
        if let Some(piece) = &self.piece {
            piece.playback.set_paused(false);
            if piece.playback.state() == Sound::Playing {
                status = Status::Playing;
            }
        }
        self.set_status(status, cx);
        self.resumed.notify_one();
    }

    pub fn toggle(&mut self, id: SharedString, source: SharedString, cx: &mut Context<Self>) {
        match self.action(&id) {
            Action::Stop | Action::Cancel => self.stop(cx),
            Action::Resume => self.resume(cx),
            Action::Read => {
                let settings = Settings::read(cx);
                self.start(id, source, settings, Start::Top, false, cx);
            }
        }
    }

    /// Reads reply `id`, while it is read, again from the block at `from` of its markdown.
    pub fn jump(&mut self, id: &str, from: usize, cx: &mut Context<Self>) {
        if let Some(job) = self.job.clone().filter(|_| self.reads(id)) {
            self.begin(job, Start::Block(from), false, cx);
        }
    }

    /// Moves reply `id`, while it is read, to the word at `from` of its markdown: within the
    /// audio when the word's time is known, else by reading again from it.
    pub fn seek(&mut self, id: &str, from: usize, cx: &mut Context<Self>) {
        let Some(job) = self.job.clone().filter(|_| self.reads(id)) else {
            return;
        };
        let Some(at) = job.speech.word_from(from) else {
            return;
        };
        let paused = self.paused;
        let piece = self
            .piece
            .as_mut()
            .filter(|piece| (piece.audible..piece.spoken.end).contains(&at) && !piece.estimated);
        let time = piece.as_ref().and_then(|piece| {
            let mut words = piece.words.iter();
            words.find(|word| word.spoken.end > at).map(|word| word.at)
        });
        if let Some((piece, time)) = piece.zip(time) {
            let speed = job.settings.speed / piece.made_with;
            piece.playback = Playback::open(
                piece.endpoint.clone(),
                piece.token.clone(),
                time,
                speed,
                paused,
            );
            piece.current = None;
            self.spoken_at = at;
            self.reading = job.speech.reading(speech::word_at(&job.speech.text, at));
            self.resumed.notify_one();
            cx.notify();
            return;
        }
        self.begin(job, Start::Word(from), false, cx);
    }

    /// Reads on at `speed`.
    pub fn set_speed(&mut self, speed: f64) {
        if let Some(job) = &mut self.job {
            job.settings.speed = speed;
        }
        if let Some(piece) = &self.piece {
            piece.playback.set_speed(speed / piece.made_with);
        }
    }

    /// Takes over where the sound is; returns how long until something can change.
    fn tick(&mut self, cx: &mut Context<Self>) -> Duration {
        let Some((piece, job)) = self.piece.as_mut().zip(self.job.as_ref()) else {
            return TICK;
        };
        let sound = piece.playback.state();
        if sound == Sound::Waiting {
            return TICK;
        }
        let seconds = piece.playback.position();
        let index = word_index(&piece.words, seconds);
        if index != piece.current {
            piece.current = index;
            let word = index.map(|index| piece.words[index].spoken.clone());
            if let Some(word) = &word {
                self.spoken_at = word.start;
            }
            self.reading = word.and_then(|word| job.speech.reading(word));
            cx.notify();
        }
        let next = index.map_or(0, |index| index + 1);
        let rate = (job.settings.speed / piece.made_with).max(0.1);
        let until = piece.words.get(next).map_or(TICK, |word| {
            Duration::from_secs_f64(((word.at - WORD_TOLERANCE - seconds) / rate).max(0.005))
        });
        let mean_square = piece.playback.loudness();
        let target = ((mean_square.sqrt() * 8.) as f32).min(1.);
        // Quick to rise, slower to fall.
        let ease: f32 = if target > self.level { 75. } else { 200. };
        self.level = target + (self.level - target) * (-50. / ease).exp();
        let level = self.level;
        // The bars stand still while it is paused.
        if !self.paused {
            self.levels.update(cx, |levels, cx| {
                levels.push(level);
                cx.notify();
            });
        }
        if self.status == Status::Loading {
            self.set_status(Status::Playing, cx);
        }
        until.min(TICK)
    }
}

enum Broken {
    Said(SharedString),
    /// The environment let go of the speech while it was paused; this is the word it was at.
    Gone(usize),
}

impl From<VoiceError> for Broken {
    fn from(error: VoiceError) -> Self {
        Self::Said(refusal(&error).into())
    }
}

fn said(text: &'static str) -> Broken {
    Broken::Said(text.into())
}

/// Reads the pieces one after another, the first from `offset`.
async fn read(
    this: &WeakEntity<ReadAloud>,
    pieces: Vec<Range<usize>>,
    offset: usize,
    cx: &mut AsyncApp,
) -> Result<(), Broken> {
    let gone = |_| Broken::Said(SharedString::default());
    let place = this
        .read_with(cx, |this, cx| {
            let settings = this.job.as_ref().map(|job| job.settings.clone())?;
            Some((connection(settings.environment.as_deref(), cx), settings))
        })
        .map_err(gone)?;
    let Some((endpoint, settings)) = place else {
        return Ok(());
    };
    if settings.provider == "system" {
        return Err(Broken::Said(
            "The system voice could not read this response.".into(),
        ));
    }
    let endpoint = endpoint.ok_or_else(|| {
        Broken::Said("Connect to the read-aloud environment selected in Settings → Voice.".into())
    })?;
    let base = format!("/api/voice/synthesis/{}", settings.provider);
    let catalog = call(endpoint.clone(), format!("{base}/models"), None, SHORT).await?;
    if let Some(error) = catalog["error"].as_str().filter(|error| !error.is_empty()) {
        return Err(Broken::Said(error.to_owned().into()));
    }
    let model = if settings.model.is_empty() {
        catalog["defaultModel"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    } else {
        settings.model.clone()
    };
    let mut models = catalog["models"].as_array().into_iter().flatten();
    let own = models
        .find(|entry| entry["id"] == model.as_str())
        .and_then(|entry| entry["speedAppliedByProvider"].as_bool());
    let applies_speed = own.unwrap_or(catalog["speedAppliedByProvider"] == true);
    for spoken in pieces {
        let audible = offset.clamp(spoken.start, spoken.end);
        let request = this
            .update(cx, |this, cx| {
                this.set_status(
                    if this.paused {
                        Status::Paused
                    } else {
                        Status::Loading
                    },
                    cx,
                );
                this.spoken_at = audible;
                let job = this.job.as_ref()?;
                let text = &job.speech.text[spoken.clone()];
                let mut body = json!({
                    "text": text,
                    "model": model,
                    "voice": job.settings.voice,
                    // A speed picked during the reading applies to the pieces after it too.
                    "speed": job.settings.speed,
                    "language": job.settings.language,
                });
                if audible > spoken.start {
                    let before = &job.speech.text[spoken.start..audible];
                    body["from"] = speech::units(before).into();
                }
                Some((body, job.settings.speed))
            })
            .map_err(gone)?;
        let Some((body, speed)) = request else {
            return Ok(());
        };
        let started = call(endpoint.clone(), format!("{base}/stream"), Some(body), LONG).await?;
        let token = started["token"].as_str().unwrap_or_default().to_owned();
        let made_with = if applies_speed { speed } else { 1. };
        this.update(cx, |this, cx| {
            let Some(job) = &this.job else {
                return;
            };
            let speed = job.settings.speed / made_with;
            let timings = {
                let (endpoint, token, spoken) = (endpoint.clone(), token.clone(), spoken.clone());
                cx.spawn(async move |this, cx| time(&this, endpoint, token, spoken, cx).await)
            };
            this.piece = Some(Piece {
                playback: Playback::open(endpoint.clone(), token.clone(), 0., speed, this.paused),
                endpoint: endpoint.clone(),
                token,
                made_with,
                spoken: spoken.clone(),
                audible,
                words: Vec::new(),
                estimated: false,
                current: None,
                _timings: timings,
            });
        })
        .map_err(gone)?;
        play(this, cx).await?;
        this.update(cx, |this, cx| {
            this.piece = None;
            this.reading = None;
            cx.notify();
        })
        .map_err(gone)?;
    }
    Ok(())
}

/// Follows the piece's sound to its end. Sleeps while it is paused.
async fn play(this: &WeakEntity<ReadAloud>, cx: &mut AsyncApp) -> Result<(), Broken> {
    loop {
        let look = this.update(cx, |this, cx| {
            let sound = this.piece.as_ref().map(|piece| piece.playback.state());
            let wait = match sound {
                Some(Sound::Waiting | Sound::Playing) if this.paused => None,
                Some(Sound::Waiting | Sound::Playing) => Some(this.tick(cx)),
                _ => None,
            };
            (sound, wait, this.resumed.clone(), this.spoken_at)
        });
        let Ok((sound, wait, resumed, spoken_at)) = look else {
            return Ok(());
        };
        match sound {
            None | Some(Sound::Finished) => return Ok(()),
            Some(Sound::Gone) => return Err(Broken::Gone(spoken_at)),
            Some(Sound::Failed) => return Err(said("Could not play the generated speech.")),
            Some(Sound::Waiting | Sound::Playing) => {}
        }
        match wait {
            Some(wait) => cx.background_executor().timer(wait).await,
            None => resumed.notified().await,
        }
    }
}

/// Collects when each word of a piece is heard. Best effort: the audio plays on without it.
async fn time(
    this: &WeakEntity<ReadAloud>,
    endpoint: Endpoint,
    token: String,
    spoken: Range<usize>,
    cx: &mut AsyncApp,
) {
    let mut after = 0;
    // The environment counts UTF-16 units: where the last word ended, in both.
    let mut last = (0, 0);
    loop {
        let path = "/api/voice/synthesis/timings".to_owned();
        let body = json!({ "token": token, "after": after });
        let Ok(answer) = call(endpoint.clone(), path, Some(body), CLOUD).await else {
            return;
        };
        let done = answer["done"] == true;
        let empty = answer["words"].as_array().is_none_or(Vec::is_empty);
        let kept = this.update(cx, |this, _| {
            let ReadAloud {
                piece: Some(piece),
                job: Some(job),
                ..
            } = this
            else {
                return;
            };
            let text = &job.speech.text[spoken.clone()];
            let mut place = |units: u64| {
                let units = units as usize;
                if units < last.0 {
                    last = (0, 0);
                }
                let byte = last.1 + speech::byte_at(&text[last.1..], units - last.0);
                last = (units, byte);
                spoken.start + byte
            };
            for word in answer["words"].as_array().into_iter().flatten() {
                let number = |key: &str| word[key].as_u64().unwrap_or(0);
                piece.words.push(Timed {
                    spoken: place(number("start"))..place(number("end")),
                    at: word["startSeconds"].as_f64().unwrap_or(0.),
                });
                after += 1;
            }
            let duration = answer["durationSeconds"]
                .as_f64()
                .filter(|length| *length > 0.);
            if let Some(duration) = duration.filter(|_| done && piece.words.is_empty()) {
                // Without times the audio is not cut to the word asked for either.
                piece.words = estimate(text, spoken.start, duration);
                piece.estimated = true;
            }
        });
        if done || kept.is_err() {
            return;
        }
        if empty {
            // An environment that answers at once with nothing is not asked in a loop.
            cx.background_executor().timer(TICK).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{estimate, word_index};

    #[test]
    fn words_without_times_are_spread_over_the_audio() {
        let words = estimate("One, two three.", 10, 10.);
        let starts: Vec<_> = words.iter().map(|word| word.spoken.start).collect();
        assert_eq!(starts, [10, 15, 19]);
        assert_eq!(words[0].at, 0.);
        assert!(words[2].at > words[1].at && words[2].at < 10.);
        assert_eq!(word_index(&words, words[1].at - 0.05), Some(1));
        assert_eq!(word_index(&words, 0.), Some(0));
        assert_eq!(word_index(&[], 1.), None);
    }
}
