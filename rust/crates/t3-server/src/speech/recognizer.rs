//! Speech to text inside the worker process (the inlined `entry` of `native.ts`).

use std::path::Path;

use serde_json::{Value, json};
use t3_speech_native::transcribe::{
    Device, DeviceType, Error, Feature, Model, Placement, RunOptions, Stream, Transcribe,
    VadSession, Window,
};

use super::audio::{AudioConfig, FRAME, SpeechAudio};
use super::libraries;
use super::worker::{Message, bytes_to_samples};

/// A smaller window finalizes sooner but costs several times the compute, which only a dedicated
/// GPU absorbs; CPUs and integrated GPUs keep the model's own window.
const LOW_LATENCY: Window = Window {
    chunk_ms: 560,
    right_ms: 560,
};

#[derive(Default)]
pub(crate) struct Recognizer {
    library: Option<Transcribe>,
    loaded: Option<Loaded>,
    recording: Option<Recording>,
}

struct Loaded {
    library: Transcribe,
    model: Model,
    threads: i32,
    low_latency: Option<Window>,
    vad: Option<VadSession>,
}

/// One recording, whole or live.
struct Recording {
    options: RunOptions,
    native_streaming: bool,
    use_vad: bool,
    texts: Vec<String>,
    scored: usize,
    revision: u64,
    heard_audio: bool,
    stream: Option<Stream>,
    audio: SpeechAudio,
}

struct Preview {
    committed: String,
    tentative: String,
}

fn failed(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn warn_vad() {
    eprintln!(
        "Silero silence filtering unavailable; preserving raw recording and using bounded ASR \
         chunks."
    );
}

fn is_gpu(device: &Device) -> bool {
    matches!(device.device_type, DeviceType::Gpu | DeviceType::Igpu)
}

fn device_id(device: &Device) -> String {
    json!([
        device.kind,
        device.device_id.as_ref().unwrap_or(&device.name)
    ])
    .to_string()
}

impl Loaded {
    fn supports_streaming(&self) -> Result<bool, String> {
        Ok(self.model.capabilities().map_err(failed)?.supports_streaming)
    }

    fn is_long_form(&self) -> bool {
        self.model.supports(Feature::LongForm)
    }

    fn new_audio(
        &self,
        filter_silence: bool,
        native_streaming: bool,
    ) -> Result<SpeechAudio, String> {
        Ok(SpeechAudio::new(AudioConfig {
            filter_silence,
            native_streaming,
            long_form: self.is_long_form(),
            max_audio_ms: self.model.capabilities().map_err(failed)?.max_audio_ms,
        }))
    }

    fn open_stream(&self, options: &RunOptions) -> Result<Stream, String> {
        self.model
            .session(self.threads)
            .and_then(|session| session.stream(options, self.low_latency))
            .map_err(failed)
    }

    fn begin(&mut self, request: &Value, live: bool) -> Result<Recording, String> {
        let options = RunOptions {
            language: request["language"].as_str().map(str::to_owned),
            translate_to: request["translateTo"].as_str().map(str::to_owned),
            vocabulary: request["vocabulary"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|term| Some(term.as_str()?.to_owned()))
                .collect(),
        };
        let filter_silence = request["filterSilence"] == true;
        let native_streaming = live && self.supports_streaming()?;
        let vad_path = request["vadPath"].as_str().filter(|path| !path.is_empty());
        let mut use_vad = false;
        if let Some(path) =
            vad_path.filter(|_| filter_silence || (!native_streaming && !self.is_long_form()))
        {
            if self.vad.is_none() {
                self.vad = load_vad(&self.library, path);
            }
            use_vad = self.vad.is_some();
            match &mut self.vad {
                Some(vad) => vad.reset(),
                None => warn_vad(),
            }
        }
        Ok(Recording {
            audio: self.new_audio(use_vad && filter_silence, native_streaming)?,
            stream: native_streaming
                .then(|| self.open_stream(&options))
                .transpose()?,
            options,
            native_streaming,
            use_vad,
            texts: Vec::new(),
            scored: 0,
            revision: 0,
            heard_audio: false,
        })
    }
}

/// Silero, if it scores the frames the chunker works with.
fn load_vad(library: &Transcribe, path: &str) -> Option<VadSession> {
    let model = library.load_model(Path::new(path), &Placement::Cpu).ok()?;
    let info = model.vad_info().ok()?;
    (info.sample_rate == 16_000 && usize::try_from(info.frame_samples) == Ok(FRAME))
        .then(|| model.vad_session(1).ok())
        .flatten()
}

impl Recording {
    fn joined(&self) -> String {
        super::js::trim(&self.texts.join(" ")).to_owned()
    }

    fn transcribe(&mut self, loaded: &Loaded, pcm: &[f32]) -> Result<(), Error> {
        let result = loaded
            .model
            .session(loaded.threads)?
            .run(pcm, &self.options);
        match result {
            Ok(text) => self.texts.push(text),
            Err(error) if error.is_over_limit() && pcm.len() > 4000 => {
                let (left, right) = pcm.split_at(pcm.len() / 2);
                self.transcribe(loaded, left)?;
                self.transcribe(loaded, right)?;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn decode(&mut self, loaded: &Loaded, is_final: bool) -> Result<Option<Preview>, String> {
        let mut preview = None;
        for pcm in self.audio.take(is_final) {
            self.heard_audio = true;
            if let Some(stream) = &mut self.stream {
                if stream.feed(&pcm).map_err(failed)? {
                    let text = stream.text().map_err(failed)?;
                    preview = Some(Preview {
                        committed: text.committed,
                        tentative: text.tentative,
                    });
                }
            } else {
                self.transcribe(loaded, &pcm).map_err(failed)?;
                preview = Some(Preview {
                    committed: self.joined(),
                    tentative: String::new(),
                });
            }
        }
        Ok(preview)
    }

    /// Scores the new audio with Silero; none when its answer does not fit the recording.
    fn score(&mut self, vad: &mut VadSession, pcm: Option<&[f32]>, is_final: bool) -> Option<()> {
        let mut take = |scores: t3_speech_native::transcribe::VadScores, frames: usize| {
            let probs: Vec<f64> = scores.probs.iter().map(|p| f64::from(*p)).collect();
            let end = usize::try_from(scores.first_frame).ok()? + probs.len();
            (self.audio.score(scores.first_frame, &probs) && end == frames).then_some(())
        };
        if let Some(pcm) = pcm {
            let scores = vad.feed(pcm).ok()?;
            let samples = self.audio.samples();
            take(scores, samples / FRAME)?;
        }
        if is_final {
            let scores = vad.flush().ok()?;
            let samples = self.audio.samples();
            take(scores, samples.div_ceil(FRAME))?;
        }
        Some(())
    }

    fn feed(
        &mut self,
        loaded: &mut Loaded,
        pcm: Option<Vec<f32>>,
        is_final: bool,
    ) -> Result<Option<Preview>, String> {
        if let Some(pcm) = &pcm {
            self.audio.append(pcm.clone());
        }
        let frames = |samples: usize| {
            if is_final {
                samples.div_ceil(FRAME)
            } else {
                samples / FRAME
            }
        };
        if self.use_vad {
            let scored = match &mut loaded.vad {
                Some(vad) => self.score(vad, pcm.as_deref(), is_final),
                None => None,
            };
            if scored.is_none() {
                // Replays the audio Silero withheld; errors of the speech model stay apart.
                let raw = self.audio.audio();
                self.use_vad = false;
                warn_vad();
                self.stream = None;
                self.texts.clear();
                self.heard_audio = false;
                self.audio = loaded.new_audio(false, self.native_streaming)?;
                self.scored = frames(raw.len());
                self.audio.append(raw);
                let _ = self.audio.score(0, &vec![1.0; self.scored]);
                if self.native_streaming {
                    self.stream = Some(loaded.open_stream(&self.options)?);
                }
            }
        } else {
            let count = frames(self.audio.samples());
            let new = vec![1.0; count - self.scored];
            let _ = self.audio.score(self.scored as i64, &new);
            self.scored = count;
        }
        self.decode(loaded, is_final)
    }
}

impl Recognizer {
    pub fn answer(&mut self, request: Message) -> Result<Message, String> {
        let Message { header, data } = request;
        let kind = header["kind"].as_str().unwrap_or_default();
        match kind {
            "discover" => self.discover(),
            "load" => self.load(&header),
            "begin" => {
                self.recording = None;
                self.recording = Some(self.loaded()?.begin(&header, true)?);
                Ok(Message::default())
            }
            "feed" => {
                let (loaded, recording) = self.running()?;
                let preview = recording.feed(loaded, Some(bytes_to_samples(&data)), false)?;
                recording.revision += 1;
                Ok(Message::new(json!({
                    "revision": recording.revision,
                    "preview": preview.map(|preview| json!({
                        "committed": preview.committed,
                        "tentative": preview.tentative,
                    })),
                })))
            }
            "finish" => {
                let (loaded, recording) = self.running()?;
                recording.feed(loaded, None, true)?;
                let text = match &mut recording.stream {
                    Some(_) if !recording.heard_audio => String::new(),
                    Some(stream) => {
                        stream.finalize().map_err(failed)?;
                        stream.text().map_err(failed)?.full
                    }
                    None => recording.joined(),
                };
                self.recording = None;
                Ok(Message::new(json!({ "text": text })))
            }
            "reset" => {
                self.recording = None;
                if let Some(vad) = self.loaded.as_mut().and_then(|loaded| loaded.vad.as_mut()) {
                    vad.reset();
                }
                Ok(Message::default())
            }
            "transcribe" => {
                self.recording = None;
                let loaded = self.loaded()?;
                let mut recording = loaded.begin(&header, false)?;
                recording.feed(loaded, Some(bytes_to_samples(&data)), true)?;
                Ok(Message::new(json!({ "text": recording.joined() })))
            }
            other => Err(format!("unknown speech request {other}")),
        }
    }

    fn loaded(&mut self) -> Result<&mut Loaded, String> {
        self.loaded
            .as_mut()
            .ok_or_else(|| "no speech model is loaded".to_owned())
    }

    fn running(&mut self) -> Result<(&mut Loaded, &mut Recording), String> {
        match (&mut self.loaded, &mut self.recording) {
            (Some(loaded), Some(recording)) => Ok((loaded, recording)),
            _ => Err("no speech stream is running".to_owned()),
        }
    }

    fn library(&mut self) -> Result<Transcribe, String> {
        if let Some(library) = &self.library {
            return Ok(library.clone());
        }
        let folder = libraries::directory().ok_or("The native speech package is unavailable.")?;
        let library = Transcribe::load(&folder).map_err(failed)?;
        self.library = Some(library.clone());
        Ok(library)
    }

    fn discover(&mut self) -> Result<Message, String> {
        let devices = self.library()?.devices().map_err(failed)?;
        let devices: Vec<Value> = devices
            .iter()
            .filter(|device| is_gpu(device))
            .map(|device| {
                let name = if device.description.is_empty() {
                    &device.name
                } else {
                    &device.description
                };
                json!({ "id": device_id(device), "name": name })
            })
            .collect();
        Ok(Message::new(json!({ "devices": devices })))
    }

    fn load(&mut self, request: &Value) -> Result<Message, String> {
        let library = self.library()?;
        let acceleration = request["acceleration"].as_str().unwrap_or("auto");
        let chosen = match acceleration.strip_prefix("gpu:") {
            Some(id) => Some(
                library
                    .devices()
                    .map_err(failed)?
                    .into_iter()
                    .find(|device| is_gpu(device) && device_id(device) == id)
                    .ok_or("The selected speech GPU is unavailable.")?,
            ),
            None => None,
        };
        let placement = match (&chosen, acceleration) {
            (Some(device), _) => Placement::Device(device),
            (None, "cpu") => Placement::Cpu,
            (None, _) => Placement::Auto,
        };
        let path = request["path"].as_str().unwrap_or_default();
        let model = library
            .load_model(Path::new(path), &placement)
            .map_err(failed)?;
        let capabilities = model.capabilities().map_err(failed)?;
        let is_dedicated_gpu = model.device().map_err(failed)?.device_type == DeviceType::Gpu;
        let low_latency =
            (is_dedicated_gpu && capabilities.supports_streaming && model.accepts_window())
                .then_some(LOW_LATENCY);
        // Loading Silero with the model keeps the first recording from waiting on it.
        let vad = request["vadPath"]
            .as_str()
            .and_then(|path| load_vad(&library, path));
        let reply = json!({
            "backend": model.backend(),
            "languages": capabilities.languages,
            "supportsStreaming": capabilities.supports_streaming,
            "supportsLongForm": model.supports(Feature::LongForm),
            "supportsTranslation": capabilities.supports_translate,
            "supportsVocabulary": model.supports(Feature::Vocabulary),
        });
        self.loaded = Some(Loaded {
            library,
            model,
            threads: i32::try_from(request["nThreads"].as_i64().unwrap_or(2)).unwrap_or(2),
            low_latency,
            vad,
        });
        Ok(Message::new(reply))
    }
}
