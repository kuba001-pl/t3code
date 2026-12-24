//! Hosted speech to text and read-aloud voices, with the keys of this environment
//! (`CloudSpeech.ts`).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use futures_util::FutureExt as _;
use futures_util::future::Shared;
use regex::Regex;
use reqwest::{RequestBuilder, Response};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};

use super::options::TranscriptionOptions;
use super::read_aloud::{Span, split_spans};
use super::synthesis_audio::{MAX_SYNTHESIS_BYTES, Mp3Encoder, PcmReader, is_encodable};
use super::synthesis_timings::{self as timings, AlignedWords, CharacterAlignment, Word};
use super::{js, words};
use crate::host::checks::read_secret_reference;
use crate::host::settings::{SettingsError, SettingsStore};
use crate::settings_redaction::is_secret_reference;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(10);
const CATALOG_LIFETIME: Duration = Duration::from_secs(600);
const CATALOG_BYTES: usize = 1024 * 1024;
/// The request's timeout ends with its headers; a body that stalls must fail too.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
/// gpt-4o-mini-tts takes 2,000 tokens, which Chinese reaches near 2,000 characters, and Seed
/// Audio takes 3,000 characters. Pieces play back to back, so small ones cost nothing.
const TEXT_LIMIT: usize = 1000;
const XAI_RATE: u32 = 24_000;

const LANGUAGES: &str = "ar bg ca cs da de el en es fa fi fr hi hr hu id it ja ko mk ms nl pl pt ro ru sk sv th tr uk ur vi zh";
const OPENROUTER_TRANSCRIPTION: &str =
    "https://openrouter.ai/api/v1/models?output_modalities=transcription&zdr=true";
const OPENROUTER_SYNTHESIS: &str = "https://openrouter.ai/api/v1/models?output_modalities=speech";
const OPENROUTER_DEFAULT_VOICE_MODEL: &str = "qwen/qwen-audio-3.0-tts-flash";
const ELEVENLABS: &str = "https://api.elevenlabs.io";
const ELEVENLABS_DEFAULT_MODEL: &str = "eleven_multilingual_v2";
/// George, a voice every account has, as in the examples of ElevenLabs.
const ELEVENLABS_DEFAULT_VOICE: &str = "JBFqnCBsd6RMkjVDRZzb";

static MODEL_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^[a-z\d][a-z\d.-]*/[a-z\d][a-z\d._-]*$").expect("a valid expression")
});
static URL_SCHEME: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i-u)^[a-z][a-z\d+.-]*://").expect("a valid expression"));

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Provider {
    OpenAi,
    Xai,
    OpenRouter,
    ElevenLabs,
}

pub(crate) const PROVIDERS: [Provider; 4] = [
    Provider::OpenAi,
    Provider::Xai,
    Provider::OpenRouter,
    Provider::ElevenLabs,
];

impl Provider {
    pub fn id(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Xai => "xai",
            Self::OpenRouter => "openrouter",
            Self::ElevenLabs => "elevenlabs",
        }
    }

    pub fn parse(id: &str) -> Option<Self> {
        PROVIDERS.into_iter().find(|provider| provider.id() == id)
    }

    /// ElevenLabs has a header of its own.
    fn authorize(self, request: RequestBuilder, key: &str) -> RequestBuilder {
        if self == Self::ElevenLabs {
            request.header("xi-api-key", key)
        } else {
            request.bearer_auth(key)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reason {
    MissingKey,
    KeyChanged,
    UnreadableKey,
    RejectedKey,
    RateLimit,
    ModelUnavailable,
    /// No model is downloaded.
    MissingModel,
    Unavailable,
}

impl Reason {
    pub fn id(self) -> &'static str {
        match self {
            Self::MissingKey => "missing-key",
            Self::KeyChanged => "key-changed",
            Self::UnreadableKey => "unreadable-key",
            Self::RejectedKey => "rejected-key",
            Self::RateLimit => "rate-limit",
            Self::ModelUnavailable => "model-unavailable",
            Self::MissingModel => "missing-model",
            Self::Unavailable => "unavailable",
        }
    }

    /// Why a request for a voice was refused.
    fn of_synthesis(status: u16) -> Self {
        match status {
            401 | 403 => Self::RejectedKey,
            429 => Self::RateLimit,
            _ => Self::Unavailable,
        }
    }

    /// `SpeechSynthesisError.message`, which a catalog shows.
    fn synthesis_message(self, provider: Provider) -> String {
        let name = match provider {
            Provider::OpenAi => "OpenAI",
            Provider::Xai => "Grok TTS",
            Provider::OpenRouter => "OpenRouter",
            Provider::ElevenLabs => "ElevenLabs",
        };
        match self {
            Self::MissingKey => format!("Add your {name} API key in Settings → Voice."),
            Self::UnreadableKey => format!(
                "Unlock the API key vault on the selected environment. No text was sent to {name}."
            ),
            Self::KeyChanged => format!("The {name} API key changed. Start reading again."),
            Self::RejectedKey => {
                format!("{name} rejected the API key. Check its permissions and billing.")
            }
            Self::RateLimit => format!("{name} reached a usage limit. Try again later."),
            Self::ModelUnavailable => {
                format!("Choose an available {name} speech model in Settings → Voice.")
            }
            Self::MissingModel => "Download a local speech model in Settings → Voice.".into(),
            Self::Unavailable => format!("{name} could not generate speech. Try again later."),
        }
    }
}

type Outcome<T> = Result<T, Reason>;

/// Why a recording was not transcribed.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TranscribeError {
    InvalidAudio,
    Refused(Reason),
}

impl From<Reason> for TranscribeError {
    fn from(reason: Reason) -> Self {
        Self::Refused(reason)
    }
}

/// What spoken text consists of as it arrives.
#[derive(Debug)]
pub(crate) enum Part {
    Mp3(Vec<u8>),
    /// Words the audio so far speaks.
    Words(Vec<Word>),
    /// The samples the following MP3 was made from, for timing the words it lacks.
    Pcm(SpokenPcm),
}

#[derive(Clone, Debug)]
pub(crate) struct SpokenPcm {
    pub pcm: Vec<i16>,
    pub rate: u32,
    pub start_seconds: f64,
    /// The part of the request's text that is spoken, in UTF-16 units.
    pub start: usize,
    pub end: usize,
}

/// What to read aloud, and how.
#[derive(Clone, Debug)]
pub(crate) struct SynthesisRequest {
    pub text: String,
    pub model: String,
    pub voice: String,
    pub speed: f64,
    pub language: String,
    /// The word the audio starts at. The text before it is spoken for context and cut off.
    pub from: usize,
}

#[derive(Clone, Debug)]
struct VoiceModel {
    id: String,
    name: String,
    voices: Vec<String>,
    voice_names: Option<Value>,
}

impl VoiceModel {
    fn to_wire(&self) -> Value {
        let mut model = json!({ "id": self.id, "name": self.name, "voices": self.voices });
        if let Some(names) = &self.voice_names {
            model["voiceNames"] = names.clone();
        }
        model
    }
}

type Fetch<T> = Shared<Pin<Box<dyn Future<Output = (Outcome<T>, Instant)> + Send>>>;

/// A public catalog, fetched once for all who ask and kept for ten minutes.
struct Cached<T: Clone>(Mutex<Option<Fetch<T>>>);

impl<T: Clone + Send + Sync + 'static> Cached<T> {
    fn new() -> Self {
        Self(Mutex::new(None))
    }

    async fn get(&self, fetch: impl Future<Output = Outcome<T>> + Send + 'static) -> Outcome<T> {
        let current = {
            let mut cached = self.0.lock().expect("speech catalog");
            let usable = cached.as_ref().filter(|fetch| match fetch.peek() {
                Some((result, at)) => result.is_ok() && at.elapsed() < CATALOG_LIFETIME,
                None => true,
            });
            match usable {
                Some(fetch) => fetch.clone(),
                None => cached
                    .insert(
                        async move {
                            let result = timeout(CATALOG_TIMEOUT, fetch).await;
                            (result.unwrap_or(Err(Reason::Unavailable)), Instant::now())
                        }
                        .boxed()
                        .shared(),
                    )
                    .clone(),
            }
        };
        current.await.0
    }
}

pub(crate) struct CloudSpeech {
    http: reqwest::Client,
    settings: Arc<SettingsStore>,
    transcription_models: Cached<Arc<[(String, String)]>>,
    voice_models: Cached<Arc<[VoiceModel]>>,
}

fn unavailable<E>(_: E) -> Reason {
    Reason::Unavailable
}

pub(crate) fn is_api_key(key: &str) -> bool {
    (1..=4096).contains(&key.len())
        && key.bytes().all(|b| b.is_ascii_graphic())
        && !URL_SCHEME.is_match(key)
}

pub(crate) fn is_model_id(id: &str) -> bool {
    (3..=160).contains(&id.len())
        && MODEL_ID.is_match(id)
        && !id
            .get(..11)
            .is_some_and(|start| start.eq_ignore_ascii_case("openrouter/"))
}

fn language_for(intent: &str) -> &str {
    if intent != "auto" && LANGUAGES.split(' ').any(|language| language == intent) {
        intent
    } else {
        "auto"
    }
}

/// 16 kHz mono 16-bit WAV.
fn wave(samples: &[f32]) -> Vec<u8> {
    let data = samples.len() as u32 * 2;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend(b"RIFF");
    bytes.extend((36 + data).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16_u32.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes());
    bytes.extend(1_u16.to_le_bytes());
    bytes.extend(16_000_u32.to_le_bytes());
    bytes.extend(32_000_u32.to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend(16_u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(data.to_le_bytes());
    for sample in samples {
        let sample = f64::from(*sample);
        let scale = if sample < 0.0 { 32768.0 } else { 32767.0 };
        bytes.extend((js::round(sample * scale) as i16).to_le_bytes());
    }
    bytes
}

/// A `multipart/form-data` body.
#[derive(Default)]
struct Form(Vec<u8>);

const BOUNDARY: &str = "----formdata-t3code-5d1c8a7e0b4f";

impl Form {
    fn text(&mut self, name: &str, value: &str) {
        let value = value.replace("\r\n", "\n").replace('\r', "\n");
        let value = value.replace('\n', "\r\n");
        self.0.extend(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .into_bytes(),
        );
    }

    fn send(mut self, request: RequestBuilder, audio: &[u8]) -> RequestBuilder {
        self.0.extend(
            format!(
                "--{BOUNDARY}\r\nContent-Disposition: form-data; name=\"file\"; \
                 filename=\"dictation.wav\"\r\nContent-Type: audio/wav\r\n\r\n"
            )
            .into_bytes(),
        );
        self.0.extend(audio);
        self.0
            .extend(format!("\r\n--{BOUNDARY}--\r\n").into_bytes());
        request
            .header(
                "content-type",
                format!("multipart/form-data; boundary={BOUNDARY}"),
            )
            .body(self.0)
    }
}

fn flag(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

async fn read_text(mut response: Response) -> Outcome<String> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(unavailable)? {
        if bytes.len() + chunk.len() > CATALOG_BYTES {
            return Err(Reason::Unavailable);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn parse<T: serde::de::DeserializeOwned>(text: &str) -> Outcome<T> {
    serde_json::from_str(text).map_err(unavailable)
}

/// The rate and channels of a raw audio answer. An encoded answer plays as it is.
fn pcm_format(provider: Provider, response: &Response) -> Option<(f64, f64)> {
    match provider {
        Provider::Xai => Some((f64::from(XAI_RATE), 1.0)),
        Provider::OpenRouter => {
            let kind = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default();
            static PCM: LazyLock<Regex> = LazyLock::new(|| {
                Regex::new(r"(?i-u)^audio/(?:pcm|l16)\b").expect("a valid expression")
            });
            if !PCM.is_match(kind) {
                return None;
            }
            let parameter = |name: &str, default: f64| {
                kind.split(';')
                    .skip(1)
                    .find_map(|part| {
                        let (key, value) = part.split_once('=')?;
                        js::trim(key).eq_ignore_ascii_case(name).then_some(value)
                    })
                    .map_or(default, |value| js::trim(value).parse().unwrap_or(f64::NAN))
            };
            Some((parameter("rate", 24_000.0), parameter("channels", 1.0)))
        }
        _ => None,
    }
}

/// The text of a request in one piece, with its place in the whole.
struct Piece {
    span: Span,
    response: Response,
    pcm: Option<(u32, usize)>,
}

#[derive(Deserialize)]
struct TimedChunk {
    audio_base64: Option<String>,
    #[serde(default)]
    alignment: Option<CharacterAlignment>,
}

impl CloudSpeech {
    pub fn new(settings: Arc<SettingsStore>) -> Self {
        Self {
            http: crate::http_client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("http client"),
            settings,
            transcription_models: Cached::new(),
            voice_models: Cached::new(),
        }
    }

    /// The key of a provider, or where it is kept.
    fn credential(&self, provider: Provider) -> Option<Value> {
        let mut settings = self.settings.get_hydrated();
        let source = settings
            .get_mut("cloudSpeechCredentials")?
            .get_mut(provider.id())?
            .take();
        (is_secret_reference(&source) || source.as_str().is_some_and(|key| !key.is_empty()))
            .then_some(source)
    }

    /// Which providers have a key.
    pub fn configured(&self) -> Value {
        PROVIDERS
            .into_iter()
            .map(|provider| {
                (
                    provider.id().to_owned(),
                    json!(self.credential(provider).is_some()),
                )
            })
            .collect::<Map<_, _>>()
            .into()
    }

    async fn resolve_key(&self, source: Option<&Value>) -> Outcome<String> {
        let source = source.ok_or(Reason::MissingKey)?;
        let key = if is_secret_reference(source) {
            read_secret_reference(&self.settings.get(), source).await
        } else {
            source.as_str().map(str::to_owned)
        };
        key.filter(|key| is_api_key(key))
            .ok_or(Reason::UnreadableKey)
    }

    /// Saves a key, or where it is kept; an empty text removes it.
    pub async fn set_key(&self, provider: Provider, key: Value) -> Result<(), SettingsError> {
        let mut patch = Map::new();
        patch.insert(
            "cloudSpeechCredentials".into(),
            json!({ provider.id(): key }),
        );
        self.settings.update(&patch, None).await?;
        Ok(())
    }

    async fn transcription_models(&self) -> Outcome<Arc<[(String, String)]>> {
        let request = self.http.get(OPENROUTER_TRANSCRIPTION);
        self.transcription_models
            .get(async move {
                #[derive(Deserialize)]
                struct Entry {
                    id: String,
                    name: Option<String>,
                }
                #[derive(Deserialize)]
                struct Catalog {
                    data: Vec<Entry>,
                }
                let response = request.send().await.map_err(unavailable)?;
                if !response.status().is_success() {
                    return Err(Reason::Unavailable);
                }
                let catalog: Catalog = response.json().await.map_err(unavailable)?;
                Ok(catalog
                    .data
                    .into_iter()
                    .filter(|entry| is_model_id(&entry.id))
                    .map(|Entry { id, name }| {
                        let name = name
                            .map(|name| js::trim(&name).to_owned())
                            .filter(|name| !name.is_empty())
                            .unwrap_or_else(|| id.clone());
                        (id, name)
                    })
                    .collect())
            })
            .await
    }

    /// OpenRouter's public catalog of models that transcribe.
    pub async fn models(&self) -> Outcome<Value> {
        let models = self.transcription_models().await?;
        Ok(models
            .iter()
            .map(|(id, name)| json!({ "id": id, "name": name }))
            .collect())
    }

    /// Fails when the key was changed or removed since `source` was read.
    fn unchanged(&self, provider: Provider, source: Option<&Value>) -> Outcome<()> {
        match self.credential(provider) {
            None => Err(Reason::MissingKey),
            current if current.as_ref() == source => Ok(()),
            _ => Err(Reason::KeyChanged),
        }
    }

    pub async fn transcribe(
        &self,
        provider: Provider,
        samples: impl FnOnce() -> Option<Vec<f32>>,
        options: &TranscriptionOptions,
        model: Option<&str>,
    ) -> Result<String, TranscribeError> {
        timeout(
            REQUEST_TIMEOUT,
            self.transcribe_once(provider, samples, options, model),
        )
        .await
        .unwrap_or(Err(TranscribeError::Refused(Reason::Unavailable)))
    }

    async fn transcribe_once(
        &self,
        provider: Provider,
        samples: impl FnOnce() -> Option<Vec<f32>>,
        options: &TranscriptionOptions,
        model: Option<&str>,
    ) -> Result<String, TranscribeError> {
        let source = self.credential(provider).ok_or(Reason::MissingKey)?;
        let model = model.unwrap_or_default();
        if provider == Provider::OpenRouter && !is_model_id(model) {
            return Err(Reason::ModelUnavailable.into());
        }
        let samples = samples().ok_or(TranscribeError::InvalidAudio)?;
        let language = language_for(&options.language);
        if provider == Provider::OpenRouter
            && !self
                .transcription_models()
                .await?
                .iter()
                .any(|(id, _)| id == model)
        {
            return Err(Reason::ModelUnavailable.into());
        }
        let key = self.resolve_key(Some(&source)).await?;
        let request = self.transcription(provider, model, language, options, &wave(&samples));
        // A catalog or a vault may have taken longer than the key it started with lasted.
        self.unchanged(provider, Some(&source))?;
        let response = provider
            .authorize(request, &key)
            .send()
            .await
            .map_err(unavailable)?;
        let status = response.status();
        if !status.is_success() {
            return Err(match status.as_u16() {
                429 => Reason::RateLimit,
                401..=403 => Reason::RejectedKey,
                404 if provider == Provider::OpenRouter => Reason::ModelUnavailable,
                _ => Reason::Unavailable,
            }
            .into());
        }
        let answer: Value = response.json().await.map_err(unavailable)?;
        let text = answer["text"].as_str().ok_or(Reason::Unavailable)?;
        let text = words::apply_aliases(text, &options.custom_words);
        let text = if options.remove_filler_words {
            words::remove_fillers(&text, Some(language), options.correction_word.as_deref())
        } else {
            text
        };
        Ok(js::trim(&text).to_owned())
    }

    fn transcription(
        &self,
        provider: Provider,
        model: &str,
        language: &str,
        options: &TranscriptionOptions,
        audio: &[u8],
    ) -> RequestBuilder {
        let spoken = (language != "auto").then_some(language);
        let terms: Vec<_> = options
            .custom_words
            .iter()
            .map(|word| word.term.clone())
            .collect();
        let terms = words::recognition_words(&options.hints, &terms);
        let mut form = Form::default();
        match provider {
            Provider::OpenRouter => {
                let mut body = json!({
                    "model": model,
                    "input_audio": { "data": BASE64.encode(audio), "format": "wav" },
                });
                if let Some(language) = spoken {
                    body["language"] = json!(language);
                }
                body["provider"] = json!({ "zdr": true });
                return self
                    .http
                    .post("https://openrouter.ai/api/v1/audio/transcriptions")
                    .json(&body);
            }
            Provider::ElevenLabs => {
                form.text("model_id", "scribe_v3");
                if let Some(language) = spoken {
                    form.text("language_code", language);
                }
                // Scribe takes terms of up to 50 characters and five words.
                for term in &terms {
                    if js::length(term) <= 50 && js::words(term).count() <= 5 {
                        form.text("keyterms", term);
                    }
                }
                form.text("tag_audio_events", "false");
                form.send(
                    self.http.post(format!("{ELEVENLABS}/v1/speech-to-text")),
                    audio,
                )
            }
            Provider::OpenAi => {
                form.text("model", "gpt-transcribe");
                if let Some(language) = spoken {
                    form.text("languages[]", language);
                }
                for term in terms
                    .iter()
                    .filter(|term| !term.contains(['<', '>', '\r', '\n']))
                {
                    form.text("keywords[]", term);
                }
                form.send(
                    self.http
                        .post("https://api.openai.com/v1/audio/transcriptions"),
                    audio,
                )
            }
            Provider::Xai => {
                form.text("model", "grok-voice-transcribe-2.0");
                if let Some(language) = spoken {
                    form.text("language", language);
                }
                for term in &terms {
                    form.text("keyterm", term);
                }
                if spoken.is_some() {
                    form.text("format", "true");
                }
                let cue = options
                    .correction_word
                    .as_ref()
                    .is_some_and(|word| !word.is_empty());
                form.text("filler_words", flag(!options.remove_filler_words || cue));
                if !options.silence_filtering {
                    form.text("vad_threshold", "0");
                }
                // xAI ignores what follows the file.
                form.send(self.http.post("https://api.x.ai/v1/stt"), audio)
            }
        }
    }

    /// The voices of a provider, with what went wrong when they could not be read.
    pub async fn synthesis_catalog(&self, provider: Provider) -> Value {
        let models = match provider {
            Provider::OpenRouter => self.openrouter_voices().await.map(|models| models.to_vec()),
            _ => timeout(CATALOG_TIMEOUT, self.account_voices(provider))
                .await
                .unwrap_or(Err(Reason::Unavailable)),
        };
        let mut catalog = json!({
            "defaultModel": match provider {
                Provider::Xai => "grok-tts",
                Provider::ElevenLabs => ELEVENLABS_DEFAULT_MODEL,
                _ => "",
            },
            "apiKeyProvider": provider.id(),
            "supportsModelSelection": true,
            "supportsVoiceSelection": true,
            // Eleven v4 has no speed, so players speed up every model alike.
            "speedAppliedByProvider": provider == Provider::Xai,
        });
        if provider == Provider::ElevenLabs {
            catalog["wordTimings"] = json!("provider");
        }
        match models {
            Ok(models) => {
                if provider == Provider::OpenRouter {
                    let preferred = models
                        .iter()
                        .find(|model| model.id == OPENROUTER_DEFAULT_VOICE_MODEL)
                        .or(models.first());
                    catalog["defaultModel"] = json!(preferred.map_or("", |model| &model.id));
                }
                catalog["models"] = models.iter().map(VoiceModel::to_wire).collect();
            }
            Err(reason) => {
                catalog["error"] = json!(reason.synthesis_message(provider));
                catalog["models"] = json!([]);
            }
        }
        catalog
    }

    async fn openrouter_voices(&self) -> Outcome<Arc<[VoiceModel]>> {
        let request = self.http.get(OPENROUTER_SYNTHESIS);
        self.voice_models
            .get(async move {
                #[derive(Deserialize)]
                struct Entry {
                    id: String,
                    name: Option<String>,
                    supported_voices: Option<Vec<String>>,
                }
                #[derive(Deserialize)]
                struct Catalog {
                    data: Vec<Entry>,
                }
                let response = request.send().await.map_err(unavailable)?;
                if response.status() != 200 {
                    return Err(Reason::Unavailable);
                }
                let catalog: Catalog = parse(&read_text(response).await?)?;
                Ok(catalog
                    .data
                    .into_iter()
                    .map(|entry| VoiceModel {
                        name: entry
                            .name
                            .filter(|name| !name.is_empty())
                            .unwrap_or_else(|| entry.id.clone()),
                        id: entry.id,
                        voices: entry.supported_voices.unwrap_or_default(),
                        voice_names: None,
                    })
                    .collect())
            })
            .await
    }

    /// The voices that need a key to be read.
    async fn account_voices(&self, provider: Provider) -> Outcome<Vec<VoiceModel>> {
        #[derive(Deserialize)]
        struct Voice {
            voice_id: String,
            name: Option<String>,
        }
        #[derive(Deserialize)]
        struct Voices {
            voices: Vec<Voice>,
        }
        #[derive(Deserialize)]
        struct Model {
            model_id: String,
            name: Option<String>,
            can_do_text_to_speech: Option<bool>,
        }
        let source = self.credential(provider);
        let key = self.resolve_key(source.as_ref()).await?;
        self.unchanged(provider, source.as_ref())
            .map_err(|_| Reason::KeyChanged)?;
        let get = async |url: String| {
            let request = provider.authorize(self.http.get(url), &key);
            let response = request.send().await.map_err(unavailable)?;
            match response.status().as_u16() {
                200 => read_text(response).await,
                _ if provider == Provider::Xai => Err(Reason::Unavailable),
                status => Err(Reason::of_synthesis(status)),
            }
        };
        if provider == Provider::Xai {
            let voices: Voices = parse(&get("https://api.x.ai/v1/tts/voices".into()).await?)?;
            return Ok(vec![VoiceModel {
                id: "grok-tts".into(),
                name: "Grok TTS".into(),
                voices: voices.voices.into_iter().map(|v| v.voice_id).collect(),
                voice_names: None,
            }]);
        }
        let models: Vec<Model> = parse(&get(format!("{ELEVENLABS}/v1/models")).await?)?;
        let voices: Voices = parse(&get(format!("{ELEVENLABS}/v2/voices?page_size=100")).await?)?;
        let names = voices
            .voices
            .iter()
            .map(|voice| Some((voice.voice_id.clone(), json!(voice.name.as_ref()?))))
            .collect::<Option<Map<_, _>>>()
            .ok_or(Reason::Unavailable)?;
        let ids: Vec<_> = voices.voices.into_iter().map(|v| v.voice_id).collect();
        Ok(models
            .into_iter()
            .filter(|model| model.can_do_text_to_speech != Some(false))
            .map(|model| VoiceModel {
                name: model
                    .name
                    .filter(|name| !name.is_empty())
                    .unwrap_or_else(|| model.model_id.clone()),
                id: model.model_id,
                voices: ids.clone(),
                voice_names: Some(Value::Object(names.clone())),
            })
            .collect())
    }

    async fn synthesis(
        &self,
        provider: Provider,
        request: &SynthesisRequest,
        text: &str,
    ) -> Outcome<RequestBuilder> {
        let given =
            |value: &str, default: &str| if value.is_empty() { default } else { value }.to_owned();
        Ok(match provider {
            Provider::OpenAi => return Err(Reason::Unavailable),
            Provider::Xai => self.http.post("https://api.x.ai/v1/tts").json(&json!({
                "text": text,
                "voice_id": given(&request.voice, "eve"),
                "language": request.language,
                "speed": js::number(request.speed),
                // Raw, so that the words can be timed from it.
                "output_format": { "codec": "pcm", "sample_rate": XAI_RATE },
            })),
            Provider::OpenRouter => {
                if request.model.is_empty() {
                    return Err(Reason::ModelUnavailable);
                }
                let voice = if request.voice.is_empty() {
                    self.openrouter_voices()
                        .await?
                        .iter()
                        .find(|model| model.id == request.model)
                        .and_then(|model| model.voices.first().cloned())
                        .unwrap_or_default()
                } else {
                    request.voice.clone()
                };
                let mut body = json!({ "input": text, "model": request.model });
                if !voice.is_empty() {
                    body["voice"] = json!(voice);
                }
                body["response_format"] = json!("pcm");
                self.http
                    .post("https://openrouter.ai/api/v1/audio/speech")
                    .json(&body)
            }
            Provider::ElevenLabs => {
                let voice = given(&request.voice, ELEVENLABS_DEFAULT_VOICE);
                self.http
                    .post(format!(
                        "{ELEVENLABS}/v1/text-to-speech/{}/stream/with-timestamps?output_format=mp3_44100_64",
                        encode_uri_component(&voice)
                    ))
                    .json(&json!({
                        "text": text,
                        "model_id": given(&request.model, ELEVENLABS_DEFAULT_MODEL),
                    }))
            }
        })
    }

    async fn request_piece(
        &self,
        provider: Provider,
        request: &SynthesisRequest,
        span: Span,
    ) -> Outcome<Piece> {
        let source = self.credential(provider);
        let http = self.synthesis(provider, request, &span.text).await?;
        // Read after the request is built, which may fetch a catalog, so that it is current.
        let key = self.resolve_key(source.as_ref()).await?;
        self.unchanged(provider, source.as_ref())
            .map_err(|_| Reason::KeyChanged)?;
        let response = provider
            .authorize(http, &key)
            .send()
            .await
            .map_err(unavailable)?;
        if !response.status().is_success() {
            return Err(Reason::of_synthesis(response.status().as_u16()));
        }
        let pcm = pcm_format(provider, &response)
            .map(|(rate, channels)| {
                let (rate, channels) = (rate as u32, channels as usize);
                is_encodable(rate, channels)
                    .then_some((rate, channels))
                    .ok_or(Reason::Unavailable)
            })
            .transpose()?;
        Ok(Piece {
            span,
            response,
            pcm,
        })
    }

    /// Speaks a text and hands over each part as it arrives. A long text is spoken in pieces
    /// that play one after another; the next two are requested while one plays, because some
    /// providers answer only once a piece is spoken.
    pub async fn synthesize(
        self: &Arc<Self>,
        provider: Provider,
        request: &SynthesisRequest,
        mut emit: impl FnMut(Part),
    ) -> Outcome<()> {
        let spans = split_spans(&request.text, TEXT_LIMIT);
        let count = spans.len();
        let mut spans = spans.into_iter().enumerate();
        let mut requests = JoinSet::new();
        let (answers, mut answered) = mpsc::unbounded_channel();
        let mut request_next = || {
            let Some((index, span)) = spans.next() else {
                return;
            };
            let (cloud, request, answers) = (self.clone(), request.clone(), answers.clone());
            requests.spawn(async move {
                let piece = cloud.request_piece(provider, &request, span);
                let piece = timeout(REQUEST_TIMEOUT, piece)
                    .await
                    .unwrap_or(Err(Reason::Unavailable));
                let _ = answers.send((index, piece));
            });
        };
        request_next();
        request_next();
        let mut ready = HashMap::new();
        let mut elapsed = 0.0;
        for index in 0..count {
            let piece = loop {
                if let Some(piece) = ready.remove(&index) {
                    break piece;
                }
                let (arrived, piece) = answered.recv().await.ok_or(Reason::Unavailable)?;
                ready.insert(arrived, piece?);
            };
            request_next();
            elapsed += play(provider, piece, elapsed, &mut emit).await?;
        }
        Ok(())
    }
}

/// Hands over the parts of one piece, moved to its place in the text and in the audio. Returns
/// how long it plays.
async fn play(
    provider: Provider,
    piece: Piece,
    offset: f64,
    emit: &mut impl FnMut(Part),
) -> Outcome<f64> {
    let Piece {
        span,
        mut response,
        pcm,
    } = piece;
    let mut size = 0;
    let mut admit = move |length: usize| {
        size += length;
        if size > MAX_SYNTHESIS_BYTES {
            Err(Reason::Unavailable)
        } else {
            Ok(())
        }
    };
    let mut played = timings::Duration::default();
    let mut audio = |bytes: Vec<u8>, emit: &mut dyn FnMut(Part)| {
        played.push(&bytes);
        emit(Part::Mp3(bytes));
    };
    let next = async |response: &mut Response| {
        timeout(STALL_TIMEOUT, response.chunk())
            .await
            .map_err(unavailable)?
            .map_err(unavailable)
    };
    if let Some((rate, channels)) = pcm {
        let mut encoder = Mp3Encoder::new(rate).ok_or(Reason::Unavailable)?;
        let mut reader = PcmReader::new(channels);
        let mut seconds = 0.0;
        while let Some(chunk) = next(&mut response).await? {
            admit(chunk.len())?;
            let pcm = reader.push(&chunk);
            if pcm.is_empty() {
                continue;
            }
            let mp3 = encoder.push(&pcm);
            let length = pcm.len() as f64 / f64::from(rate);
            emit(Part::Pcm(SpokenPcm {
                pcm,
                rate,
                start_seconds: seconds + offset,
                start: span.start,
                end: span.start + js::length(&span.text),
            }));
            seconds += length;
            if !mp3.is_empty() {
                audio(mp3, emit);
            }
        }
        let tail = encoder.finish();
        if !tail.is_empty() {
            audio(tail, emit);
        }
    } else if provider == Provider::ElevenLabs {
        let moved = |words: Vec<Word>| {
            Part::Words(
                words
                    .into_iter()
                    .map(|word| Word {
                        start: word.start + span.start,
                        end: word.end + span.start,
                        start_seconds: word.start_seconds + offset,
                        end_seconds: word.end_seconds + offset,
                    })
                    .collect(),
            )
        };
        let mut words = AlignedWords::new(&span.text);
        let mut lines = Lines::default();
        while let Some(line) = timeout(STALL_TIMEOUT, lines.next(&mut response))
            .await
            .map_err(unavailable)??
        {
            let chunk: TimedChunk = parse(&line)?;
            let spoken = chunk
                .alignment
                .map(|alignment| words.push(&alignment))
                .unwrap_or_default();
            if !spoken.is_empty() {
                emit(moved(spoken));
            }
            let bytes = decode_base64(chunk.audio_base64.as_deref().unwrap_or_default());
            admit(bytes.len())?;
            audio(bytes, emit);
        }
        let last = words.end();
        if !last.is_empty() {
            emit(moved(last));
        }
    } else {
        while let Some(chunk) = next(&mut response).await? {
            admit(chunk.len())?;
            audio(chunk.to_vec(), emit);
        }
    }
    Ok(played.seconds)
}

/// The lines of a response that are not blank.
#[derive(Default)]
struct Lines {
    buffer: Vec<u8>,
    /// How much of the buffer has no end of a line.
    searched: usize,
    ended: bool,
}

impl Lines {
    async fn next(&mut self, response: &mut Response) -> Outcome<Option<String>> {
        loop {
            let end = self.buffer[self.searched..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map(|at| self.searched + at);
            let line: Vec<u8> = match end {
                Some(end) => self.buffer.drain(..=end).collect(),
                None if self.ended && self.buffer.is_empty() => return Ok(None),
                None if self.ended => std::mem::take(&mut self.buffer),
                None => {
                    self.searched = self.buffer.len();
                    match response.chunk().await.map_err(unavailable)? {
                        Some(chunk) => self.buffer.extend_from_slice(&chunk),
                        None => self.ended = true,
                    }
                    continue;
                }
            };
            self.searched = 0;
            let line = String::from_utf8_lossy(&line);
            if !js::trim(&line).is_empty() {
                return Ok(Some(js::trim(&line).to_owned()));
            }
        }
    }
}

/// `Buffer.from(text, "base64")`, which stops at what it cannot read instead of failing.
fn decode_base64(text: &str) -> Vec<u8> {
    use base64::alphabet::STANDARD;
    use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
    static LENIENT: LazyLock<GeneralPurpose> = LazyLock::new(|| {
        let config = GeneralPurposeConfig::new()
            .with_decode_padding_mode(DecodePaddingMode::Indifferent)
            .with_decode_allow_trailing_bits(true);
        GeneralPurpose::new(&STANDARD, config)
    });
    let mut text: String = text
        .chars()
        .take_while(|c| *c != '=')
        .filter_map(|c| match c {
            '-' => Some('+'),
            '_' => Some('/'),
            _ => (c.is_ascii_alphanumeric() || matches!(c, '+' | '/')).then_some(c),
        })
        .collect();
    if text.len() % 4 == 1 {
        text.pop();
    }
    LENIENT.decode(text).unwrap_or_default()
}

fn encode_uri_component(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}
