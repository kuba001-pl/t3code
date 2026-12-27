//! One recording from the open microphone to the words in the draft
//! (`VoiceInputController.start`, `browserVoiceInput.ts`). Dropping it ends everything it started.

use std::rc::Rc;
use std::time::Duration;

use futures_util::future::{Fuse, FusedFuture as _};
use futures_util::{FutureExt as _, select_biased};
use gpui_kit::{App, AsyncApp, WeakEntity};
use reqwest::Method;
use serde_json::{Value, json};
use t3_client::voice::{Body, CLOUD, Endpoint, Feed, LONG, LiveText, SHORT, StreamFailure};
use tokio::sync::{mpsc, oneshot};

use super::microphone::{self, Heard, Loss, OpenError};
use super::{
    Code, Draft, Editor, Failure, Key, Phase, Recovery, Retry, Voice, call, choose_microphone,
    cloud_message, consent, fetch, text,
};
use crate::i18n::t;
use crate::session::SessionHandle;
use crate::settings::store::client_read;

const STOP_TIME: Duration = Duration::from_secs(5);

pub enum End {
    Failed(Failure),
    /// The destination said it cannot transcribe now, in its status.
    Refused(Value),
}

impl From<Failure> for End {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

/// The destination, ready to transcribe this recording.
#[derive(Clone)]
pub struct Ready {
    /// The language of the transcript, or `auto`.
    language: String,
    options: Value,
    /// The live socket and its first message.
    live: Option<(url::Url, Value)>,
}

/// How the transcript is cleaned up, as it was allowed when the recording began.
#[derive(Clone)]
pub struct Cleanup {
    /// The consent, where there is one.
    grant: Option<String>,
    /// The draft's own machine, while it can.
    endpoint: Option<Endpoint>,
    options: Value,
}

/// What travels with a recording (`getTranscriptionOptions`).
fn preferences(editor: &Editor, cx: &App) -> (Value, Cleanup) {
    let session = cx.global::<SessionHandle>().0.read(cx);
    let machine = session.machine(editor.server);
    let offers = |capability| machine.supports(capability);
    let endpoint = super::endpoint(machine).filter(|_| {
        machine.may_operate() && (offers("voiceTranscription") || offers("cloudVoiceTranscription"))
    });
    let grant = consent::cleanup(cx).filter(|_| editor.cleanup);
    let cue = client_read("speechCorrectionWord", cx);
    let cue = cue.as_str().unwrap_or_default();
    let cue =
        Some(cue).filter(|cue| grant.is_some() && endpoint.is_some() && !cue.trim().is_empty());
    let settings = &machine.server_settings;
    let project = editor.project.as_ref();
    let own = project.map_or(&Value::Null, |project| {
        &settings["projectSettingsOverrides"][project]["speechProjectCustomWords"]
    });
    let shared = &settings["speechProjectCustomWords"];
    let name = project
        .and_then(|id| session.shell.projects.iter().find(|p| p.id == *id))
        .map_or("", |project| project.title.as_str());
    let (words, hints) = text::vocabulary(
        &client_read("speechCustomWords", cx),
        if own.is_array() { own } else { shared },
        &[cue.unwrap_or_default(), name],
    );
    let mut options = json!({"speechCustomWords": words});
    for key in [
        "speechLanguage",
        "speechTranslateToEnglish",
        "speechRemoveFillerWords",
        "speechSilenceFiltering",
    ] {
        options[key] = client_read(key, cx);
    }
    let mut cleanup = json!({
        "speechCustomWords": words,
        "speechPostProcessingPrompt": client_read("speechPostProcessingPrompt", cx),
    });
    if !hints.is_empty() {
        options["speechHints"] = json!(hints);
    }
    if let Some(cue) = cue {
        options["speechCorrectionWord"] = json!(cue);
        cleanup["speechCorrectionWord"] = json!(cue);
    }
    let cleanup = Cleanup {
        grant,
        endpoint,
        options: cleanup,
    };
    (options, cleanup)
}

/// Finds out how this recording will be transcribed, while it is being made.
async fn prepare(key: Key, options: Value, streams: bool, live_text: bool) -> Result<Ready, End> {
    let not_ready = || Failure::said(t("Could not prepare voice transcription."));
    let intent = options["speechLanguage"]
        .as_str()
        .unwrap_or("auto")
        .to_owned();
    if let Some((provider, model)) = &key.cloud {
        if provider == "openrouter" && model.is_none() {
            let message = t("Choose an OpenRouter model in Settings → Voice.");
            return Err(Failure::said(message).into());
        }
        let keys = call(key.endpoint, "/api/voice/cloud/keys".into(), None, SHORT).await;
        let keys = keys.map_err(|_| not_ready())?;
        if keys[provider] != true {
            let missing = json!({"provider": provider, "reason": "missing-key"});
            return Err(Failure::said(cloud_message(&missing)).into());
        }
        let language = text::effective_language(&text::CLOUD_LANGUAGES, true, &intent);
        return Ok(Ready {
            language: language.to_owned(),
            options,
            live: None,
        });
    }
    let endpoint = key.endpoint;
    let status = call(endpoint.clone(), "/api/voice/status".into(), None, SHORT).await;
    let status = status.map_err(|_| not_ready())?;
    if status["supported"] == false || status["state"] == "missing-model" {
        return Err(End::Refused(status));
    }
    let language = if status["languages"].is_array() {
        text::model_language(&status, &intent).to_owned()
    } else {
        "auto".into()
    };
    let supports = |what: &str| status[what] == true;
    let native = supports("supportsStreaming") && streams;
    let translates = supports("supportsTranslation") && options["speechTranslateToEnglish"] == true;
    let written = if translates {
        "en".into()
    } else {
        language.clone()
    };
    let streaming = if supports("supportsStreaming") {
        native
    } else {
        supports("supportsBufferedStreaming")
    };
    let live = if streaming {
        let url = fetch(async move { t3_client::voice::stream_url(&endpoint).await }).await;
        let url = url.and_then(|url| url).map_err(|_| not_ready())?;
        let mut start = json!({"type": "start", "options": options});
        if supports("supportsStreamPcm16") {
            start["audioEncoding"] = json!("pcm16");
        }
        if !live_text {
            start["partialText"] = json!(false);
        }
        Some((url, start))
    } else {
        None
    };
    Ok(Ready {
        language: if native { language } else { written },
        options,
        live,
    })
}

fn stream_message(failure: StreamFailure) -> String {
    match failure {
        StreamFailure::Server(message) => message,
        StreamFailure::NoAnswer => t("Live transcription stopped responding.").into(),
        StreamFailure::Closed => t("The voice connection closed. Please record again.").into(),
        StreamFailure::Connect => t("Could not connect to live transcription.").into(),
        StreamFailure::Unexpected => t("Unexpected speech stream response.").into(),
        StreamFailure::Invalid => t("Invalid speech stream response.").into(),
        StreamFailure::Send => t("Could not send microphone audio.").into(),
    }
}

fn open_failure(error: OpenError) -> Failure {
    match error {
        OpenError::Blocked => Failure::new(
            t(
                "Microphone access is required for voice input. Allow access in your browser or system settings and try again.",
            ),
            Code::MicrophoneBlocked,
        ),
        OpenError::Missing => Failure {
            recovery: Some(Recovery::Settings),
            ..Failure::new(t("No microphone found."), Code::MicrophoneMissing)
        },
        OpenError::Failed => start_failure(),
    }
}

fn start_failure() -> Failure {
    Failure::new(t("Could not start voice recording."), Code::StartFailed)
}

fn lost_failure(loss: Loss) -> Failure {
    match loss {
        Loss::Disconnected => Failure::new(
            t("The microphone disconnected."),
            Code::MicrophoneDisconnected,
        ),
        Loss::Failed => Failure::new(t("Microphone processing failed."), Code::MicrophoneFailed),
    }
}

fn unfinished() -> Failure {
    Failure::new(t("Could not finish voice recording."), Code::FinishFailed)
}

fn gone() -> Failure {
    Failure::new(
        t("This draft is no longer available."),
        Code::DraftUnavailable,
    )
}

/// What a recording left behind.
enum Recorded {
    Said(String),
    Samples(Vec<f32>),
}

type Live = Fuse<std::pin::Pin<Box<dyn Future<Output = Result<String, StreamFailure>>>>>;

/// Records until it is stopped, streaming as soon as the destination is ready for it.
async fn record(
    this: &WeakEntity<Voice>,
    key: Key,
    editor: &Editor,
    options: Value,
    cx: &mut AsyncApp,
) -> Result<(Draft, Ready, Recorded), End> {
    let streams = cx.update(|cx| client_read("speechStreaming", cx) != false);
    let mut preparing = Box::pin(prepare(key, options, streams, editor.live_text)).fuse();
    let devices = super::list_microphones(cx).await.unwrap_or_default();
    let chosen = cx.update(|cx| choose_microphone(&devices, cx));
    let opened = microphone::open(chosen, true).await;
    let (microphone, mut heard) = opened.map_err(|_| start_failure())?.map_err(open_failure)?;
    let captured = cx.update(|cx| (editor.read)(cx)).ok_or_else(gone)?;

    let (stop, stopped) = oneshot::channel();
    let ended = this.update(cx, |this, cx| {
        this.draft_had_text = !captured.text.trim().is_empty();
        this.stop = Some(stop);
        this.set_phase(Phase::Recording, cx);
        if std::mem::take(&mut this.stops_at_once) {
            this.stop(cx);
        }
    });
    ended.map_err(|_| gone())?;
    let levels = this.read_with(cx, |this, _| this.levels.clone());
    let levels = levels.map_err(|_| gone())?;

    let mut stopped = stopped.fuse();
    let mut late = Fuse::terminated();
    let mut live: Live = Fuse::terminated();
    let mut feed: Option<mpsc::UnboundedSender<Feed>> = None;
    let mut ready: Option<Ready> = None;
    let mut held: Vec<f32> = Vec::new();
    let mut is_stopping = false;
    loop {
        select_biased! {
            _ = stopped => {
                is_stopping = true;
                microphone.stop();
                late = cx.background_executor().timer(STOP_TIME).fuse();
            }
            () = late => return Err(unfinished().into()),
            answer = preparing => {
                let answer = answer?;
                if let Some((url, start)) = answer.live.clone().filter(|_| !is_stopping) {
                    let (samples, fed) = mpsc::unbounded_channel();
                    let _ = samples.send(Feed::Samples(std::mem::take(&mut held)));
                    feed = Some(samples);
                    live = stream(url, start, fed, &levels, cx).fuse();
                }
                ready = Some(answer);
            }
            // While recording only a failure ends it.
            answer = live => {
                let failure = answer.err().unwrap_or(StreamFailure::Unexpected);
                return Err(Failure::said(stream_message(failure)).into());
            }
            next = heard.recv().fuse() => match next {
                Some(Heard::Level(level)) => levels.update(cx, |levels, cx| {
                    levels.push(level);
                    cx.notify();
                }),
                Some(Heard::Samples(samples)) => match &feed {
                    Some(feed) => drop(feed.send(Feed::Samples(samples))),
                    None => held.extend(samples),
                },
                Some(Heard::Lost(loss)) => return Err(lost_failure(loss).into()),
                Some(Heard::Ended) | None if is_stopping => break,
                Some(Heard::Ended) | None => return Err(lost_failure(Loss::Failed).into()),
            },
        }
    }
    drop(microphone);
    if let Some(feed) = feed {
        let _ = feed.send(Feed::Finish);
        let said = live.await.map_err(|_| transcription_failure())?;
        let ready = ready.ok_or_else(unfinished)?;
        return Ok((captured, ready, Recorded::Said(said)));
    }
    let ready = match ready {
        Some(ready) => ready,
        None if preparing.is_terminated() => return Err(unfinished().into()),
        None => preparing.await?,
    };
    Ok((captured, ready, Recorded::Samples(held)))
}

/// Runs the live socket on the network threads; the words heard so far show as they come.
fn stream(
    url: url::Url,
    start: Value,
    fed: mpsc::UnboundedReceiver<Feed>,
    levels: &gpui_kit::Entity<super::Levels>,
    cx: &mut AsyncApp,
) -> std::pin::Pin<Box<dyn Future<Output = Result<String, StreamFailure>>>> {
    let (said, mut words) = mpsc::unbounded_channel::<LiveText>();
    let levels = levels.downgrade();
    let shown = cx.spawn(async move |cx| {
        while let Some(text) = words.recv().await {
            let shown = levels.update(cx, |levels, cx| {
                levels.preview = Some(text);
                cx.notify();
            });
            if shown.is_err() {
                return;
            }
        }
    });
    let answer = fetch(t3_client::voice::stream(url, start, fed, move |text| {
        let _ = said.send(text);
    }));
    Box::pin(async move {
        let answer = answer.await;
        drop(shown);
        answer.unwrap_or(Err(StreamFailure::Closed))
    })
}

fn transcription_failure() -> Failure {
    Failure::new(
        t("Could not transcribe this recording."),
        Code::TranscriptionFailed,
    )
}

/// Has a whole recording transcribed.
async fn transcribe(key: &Key, samples: &[f32], options: &Value) -> Result<String, Failure> {
    let body = t3_client::voice::recording(samples, options, key.narrow);
    let endpoint = key.endpoint.clone();
    let cloud = key.cloud.clone();
    let answer = fetch(async move {
        let (path, model, limit) = match &cloud {
            Some((provider, model)) => (
                format!("/api/voice/cloud/{provider}/transcribe"),
                model.as_deref(),
                CLOUD,
            ),
            None => ("/api/voice/transcribe".into(), None, LONG),
        };
        let query: Vec<_> = model.map(|model| ("model", model)).into_iter().collect();
        let body = Body::Bytes(body);
        t3_client::voice::request(&endpoint, Method::POST, &path, &query, body, limit).await
    });
    match answer.await.and_then(|answer| answer) {
        Ok(answer) => Ok(answer["text"].as_str().unwrap_or_default().to_owned()),
        Err(error) => {
            let message = match error.tagged("CloudSpeechError") {
                Some(error) => cloud_message(error),
                None => t("Voice transcription failed. Check the destination in Settings → Voice.")
                    .into(),
            };
            Err(Failure::new(message, Code::TranscriptionFailed))
        }
    }
}

/// The transcript as a model of the draft's own machine wrote it, or as it was heard.
async fn clean_up(
    this: &WeakEntity<Voice>,
    cleanup: &Cleanup,
    draft: &Draft,
    said: String,
    cx: &mut AsyncApp,
) -> String {
    let allowed = |cx: &mut AsyncApp| {
        cleanup.grant.is_some() && cx.update(|cx| consent::cleanup(cx)) == cleanup.grant
    };
    if said.trim().is_empty() || !allowed(cx) {
        return said;
    }
    let failed = |detail: Option<String>, cx: &mut AsyncApp| {
        let added = t("The original transcript was added.");
        let title = t("Transcript cleanup failed");
        let toast = crate::toast::Toast::new(crate::toast::Kind::Warning, title);
        let toast = toast.description(match detail {
            Some(detail) => format!("{detail} {added}"),
            None => added.to_owned(),
        });
        cx.update(|cx| crate::toast::show(toast, cx));
    };
    let Some(endpoint) = cleanup.endpoint.clone() else {
        failed(None, cx);
        return said;
    };
    let (skip, skipped) = oneshot::channel();
    let begun = this.update(cx, |this, cx| {
        this.skip = Some(skip);
        this.set_phase(Phase::PostProcessing, cx);
    });
    if begun.is_err() {
        return said;
    }
    let body = json!({
        "transcript": said,
        "draft": text::cleanup_context(draft),
        "options": cleanup.options,
    });
    let path = "/api/voice/post-process".to_owned();
    let mut answer = Box::pin(call(endpoint, path, Some(body), LONG)).fuse();
    select_biased! {
        _ = skipped.fuse() => said,
        answer = answer => match answer {
            Ok(answer) => answer["text"].as_str().map_or(said, str::to_owned),
            Err(error) => {
                let internal = error.tagged("EnvironmentInternalError");
                let detail = internal.and_then(|error| error["detail"].as_str());
                failed(detail.map(str::to_owned), cx);
                said
            }
        },
    }
}

/// Records, transcribes and writes; returns the draft's text with the words in it.
pub(super) async fn run(
    this: &WeakEntity<Voice>,
    key: Key,
    editor: Editor,
    retry: Option<Retry>,
    cx: &mut AsyncApp,
) -> Result<String, End> {
    let (captured, ready, recorded, cleanup) = match retry {
        Some(retry) => {
            let captured = cx.update(|cx| (editor.read)(cx)).ok_or_else(gone)?;
            (captured, retry.ready, Err(retry.samples), retry.cleanup)
        }
        None => {
            let (options, cleanup) = cx.update(|cx| preferences(&editor, cx));
            let recorded = record(this, key.clone(), &editor, options, cx).await?;
            let (captured, ready, recorded) = recorded;
            let recorded = match recorded {
                Recorded::Said(said) => Ok(said),
                Recorded::Samples(samples) => Err(Rc::new(samples)),
            };
            (captured, ready, recorded, cleanup)
        }
    };
    let said = match recorded {
        Ok(said) => said,
        Err(samples) => {
            let _ = this.update(cx, |this, cx| this.set_phase(Phase::Transcribing, cx));
            match transcribe(&key, &samples, &ready.options).await {
                Ok(said) => said,
                Err(failure) => {
                    let _ = this.update(cx, |this, _| {
                        this.retry = Some(Retry {
                            owner: editor.owner.clone(),
                            samples,
                            ready,
                            cleanup,
                        });
                    });
                    return Err(failure.into());
                }
            }
        }
    };
    let said = clean_up(this, &cleanup, &captured, said, cx).await;
    let Some(current) = cx.update(|cx| (editor.read)(cx)) else {
        let message =
            t("The draft changed while voice input was running. The transcript was not added.");
        return Err(Failure::new(message, Code::DraftChanged).into());
    };
    let committed = text::commit(&captured, &current.text, &said, &ready.language);
    let Some((text, caret)) = committed else {
        return Err(Failure::new(t("No speech was detected."), Code::NoSpeech).into());
    };
    cx.update(|cx| (editor.write)(text.clone(), caret, cx));
    Ok(text)
}
