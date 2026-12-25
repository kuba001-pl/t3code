//! `/api/voice/*` (`speech/http.ts`).

use std::collections::HashMap;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Map, Value, json};

use super::cloud::{Provider, Reason, SynthesisRequest, TranscribeError, is_api_key, is_model_id};
use super::local::InstallError;
use super::math::Formula;
use super::openrouter::SignInError;
use super::options::{bounded, decode_pcm, split_request};
use super::service::SpeechError;
use super::synthesis_streams::Voice;
use super::{js, post_processing};
use crate::SharedState;
use crate::auth::Session;
use crate::host::settings_update_scopes;
use crate::http::{
    authenticate, denied, internal_error, json_response, request_invalid, schema_error,
    scope_required, unsupported_media,
};
use crate::settings_redaction::is_secret_reference;

const OPERATE: &str = "orchestration:operate";
const SETTINGS_WRITE: &str = "settings:write";
const FILESYSTEM_READ: &str = "filesystem:read";

const JSON_LIMIT: usize = 1024 * 1024;
/// About 4.6 hours of 16 kHz samples, far past any dictation. The body is held in memory.
const AUDIO_LIMIT: usize = 1024 * 1024 * 1024;
const MAX_TEXT: usize = 32_000;
const CALLBACK_PATH: &str = "/api/voice/cloud/openrouter/callback";

type Answer = Result<Response, Response>;

pub(crate) fn routes() -> Router<SharedState> {
    Router::new()
        .route("/api/voice/synthesis/{provider}/models", get(voices))
        .route("/api/voice/synthesis/{provider}/stream", post(start_speech))
        .route("/api/voice/synthesis/timings", post(speech_timings))
        .route("/api/voice/synthesis/math", post(speak_math))
        .route("/api/voice/synthesis/local/prepare", post(prepare_voice))
        .route(
            "/api/voice/synthesis/local/models/{action}",
            post(change_voice),
        )
        .route("/api/voice/cloud/keys", get(cloud_keys))
        .route("/api/voice/cloud/{provider}/key", post(set_cloud_key))
        .route("/api/voice/cloud/openrouter/sign-in", post(start_sign_in))
        .route(
            "/api/voice/cloud/openrouter/sign-in/code",
            post(finish_sign_in),
        )
        .route(
            "/api/voice/cloud/openrouter/sign-in/status",
            post(sign_in_status),
        )
        .route("/api/voice/cloud/openrouter/models", get(cloud_models))
        .route("/api/voice/status", get(status))
        .route("/api/voice/models", get(models))
        .route("/api/voice/models/prepare", post(prepare_model))
        .route("/api/voice/models/unload", post(unload_model))
        .route("/api/voice/models/{action}", post(change_model))
        .route("/api/voice/acceleration", post(update_acceleration))
        .route(
            "/api/voice/model-unload-timeout",
            post(update_unload_timeout),
        )
        .route("/api/voice/post-process", post(post_process))
        .route("/api/voice/transcribe", post(transcribe))
        .route(
            "/api/voice/cloud/{provider}/transcribe",
            post(transcribe_in_cloud),
        )
        // Neither takes a session: the one-time state and the token are the proof.
        .route(CALLBACK_PATH, get(callback))
        .route("/api/voice/synthesis/audio", get(audio))
        .route("/ws/voice", get(super::stream::upgrade))
}

fn respond(answer: Answer) -> Response {
    answer.unwrap_or_else(|refused| refused)
}

async fn session(state: &SharedState, headers: &HeaderMap) -> Result<Session, Response> {
    authenticate(state, headers)
        .await
        .map_err(|failure| denied(headers, failure))
}

fn require(session: &Session, scope: &str) -> Result<(), Response> {
    if session.has_scope(scope) {
        Ok(())
    } else {
        Err(scope_required(scope))
    }
}

/// Node looks at the session, then at the request, then at the session's permissions.
async fn admit<T>(
    state: &SharedState,
    headers: &HeaderMap,
    scope: &str,
    decode: impl FnOnce() -> Option<T>,
) -> Result<(Session, T), Response> {
    let session = session(state, headers).await?;
    let request = decode().ok_or_else(schema_error)?;
    require(&session, scope)?;
    Ok((session, request))
}

/// The same for a request with a JSON body.
async fn admit_json<T>(
    state: &SharedState,
    request: Request,
    scope: &str,
    decode: impl FnOnce(&Value) -> Option<T>,
) -> Result<(Session, T), Response> {
    let (parts, body) = request.into_parts();
    let session = session(state, &parts.headers).await?;
    if let Some(refused) = unsupported_media(&parts.headers, "application/json") {
        return Err(refused);
    }
    let body = to_bytes(body, JSON_LIMIT)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE.into_response())?;
    let request = serde_json::from_slice(&body)
        .ok()
        .and_then(|body| decode(&body))
        .ok_or_else(schema_error)?;
    require(&session, scope)?;
    Ok((session, request))
}

fn ok(body: Value) -> Response {
    json_response(StatusCode::OK, body)
}

fn no_content() -> Response {
    StatusCode::NO_CONTENT.into_response()
}

/// A whole number that is not negative.
fn count(value: &Value) -> Option<usize> {
    let number = value.as_f64()?;
    (number >= 0.0 && number.fract() == 0.0 && number <= 9_007_199_254_740_991.0)
        .then_some(number as usize)
}

fn optional_count(value: Option<&Value>) -> Option<Option<usize>> {
    value.map_or(Some(None), |value| count(value).map(Some))
}

fn refuse(error: SpeechError) -> Response {
    match error {
        SpeechError::InvalidAudio(_) => request_invalid("invalid_audio"),
        SpeechError::Unsupported => request_invalid("speech_unavailable"),
        SpeechError::Busy(_) => request_invalid("speech_busy"),
        SpeechError::ModelNotFound(_) => request_invalid("invalid_command"),
        SpeechError::Operation { .. } => internal_error("internal_error", error),
    }
}

fn refuse_install(error: InstallError) -> Response {
    match error {
        InstallError::NotFound => request_invalid("invalid_command"),
        InstallError::Busy => request_invalid("speech_busy"),
        InstallError::Unsupported => request_invalid("speech_unavailable"),
        InstallError::Failed(cause) => internal_error("internal_error", cause),
    }
}

/// A refusal of a provider. Its cause can hold details of a key, so it stays here.
fn refuse_voice(tag: &str, provider: &str, reason: Reason) -> Response {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({ "_tag": tag, "provider": provider, "reason": reason.id() }),
    )
}

fn refuse_sign_in(error: SignInError) -> Response {
    json_response(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!({ "_tag": "OpenRouterSignInError", "reason": error.reason() }),
    )
}

/// The origin of a linked model is a path on this machine, which only filesystem readers see.
fn hide_origin(session: &Session, entry: &mut Value) {
    if !session.has_scope(FILESYSTEM_READ)
        && let Some(entry) = entry.as_object_mut()
    {
        entry.shift_remove("linkedFrom");
    }
}

fn model_id(body: &Value) -> Option<String> {
    bounded(body.get("modelId")?, 1, 160)
}

/// A file or folder on the environment's own disk.
fn link_path(body: &Value) -> Option<String> {
    bounded(body.get("path")?, 1, 4096).filter(|path| !js::trim(path).is_empty())
}

async fn status(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let answer = async {
        admit(&state, &headers, OPERATE, || Some(())).await?;
        Ok(ok(state.speech.service.status(&state.host.settings).await))
    };
    respond(answer.await)
}

async fn models(
    State(state): State<SharedState>,
    Query(query): Query<Vec<(String, String)>>,
    headers: HeaderMap,
) -> Response {
    let answer = async {
        let benchmarks = || match once(&query, "benchmarks")? {
            None => Some(false),
            Some("1") => Some(true),
            Some(_) => None,
        };
        let (session, benchmarks) = admit(&state, &headers, OPERATE, benchmarks).await?;
        Ok(ok(
            json!({ "models": model_list(&state, &session, benchmarks) }),
        ))
    };
    respond(answer.await)
}

/// A parameter that may be missing, but not given twice.
fn once<'a>(query: &'a [(String, String)], name: &str) -> Option<Option<&'a str>> {
    let mut given = query.iter().filter(|(key, _)| key == name);
    let first = given.next().map(|(_, value)| value.as_str());
    given.next().is_none().then_some(first)
}

fn model_list(state: &SharedState, session: &Session, benchmarks: bool) -> Vec<Value> {
    let mut models = state
        .speech
        .service
        .models(&state.host.settings, benchmarks);
    for model in &mut models {
        hide_origin(session, model);
    }
    models
}

async fn prepare_model(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let answer = async {
        admit(&state, &headers, OPERATE, || Some(())).await?;
        let prepared = state.speech.service.prepare(&state.host.settings).await;
        prepared
            .map(|()| StatusCode::OK.into_response())
            .map_err(refuse)
    };
    respond(answer.await)
}

async fn unload_model(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let answer = async {
        admit(&state, &headers, SETTINGS_WRITE, || Some(())).await?;
        let unloaded = state.speech.service.unload().await;
        unloaded
            .map(|()| StatusCode::OK.into_response())
            .map_err(refuse)
    };
    respond(answer.await)
}

async fn change_model(
    State(state): State<SharedState>,
    Path(action): Path<String>,
    request: Request,
) -> Response {
    let (speech, settings) = (&state.speech.service, &*state.host.settings);
    let answer = async {
        if action == "link" {
            let (session, path) = admit_json(&state, request, SETTINGS_WRITE, link_path).await?;
            // The request names a path of this machine and the answer shows what is there.
            require(&session, FILESYSTEM_READ)?;
            speech.link_models(settings, &path).await.map_err(refuse)?;
            return Ok(ok(json!({ "models": model_list(&state, &session, false) })));
        }
        if !matches!(&*action, "download" | "select" | "cancel" | "remove") {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        let (session, id) = admit_json(&state, request, SETTINGS_WRITE, model_id).await?;
        let mut cancelled = None;
        match &*action {
            "download" => cancelled = Some(speech.download(&id).await.map_err(refuse)?),
            "select" => speech.select_model(settings, &id).await.map_err(refuse)?,
            "cancel" => speech.cancel_download(&id).await,
            _ => speech.remove_model(settings, &id).await.map_err(refuse)?,
        }
        let mut answer = json!({ "models": model_list(&state, &session, false) });
        if let Some(cancelled) = cancelled {
            answer["cancelled"] = json!(cancelled);
        }
        Ok(ok(answer))
    };
    respond(answer.await)
}

async fn update_acceleration(State(state): State<SharedState>, request: Request) -> Response {
    let decode = |body: &Value| {
        let value = bounded(body.get("acceleration")?, 1, 500)?;
        // `.` of the pattern matches no line end.
        let is_gpu = value.strip_prefix("gpu:").is_some_and(|device| {
            !device.starts_with(['\n', '\r', '\u{2028}', '\u{2029}']) && !device.is_empty()
        });
        (is_gpu || matches!(&*value, "auto" | "cpu")).then_some(value)
    };
    let answer = async {
        let (_, value) = admit_json(&state, request, SETTINGS_WRITE, decode).await?;
        let (speech, settings) = (&state.speech.service, &*state.host.settings);
        let updated = speech.update_acceleration(settings, &value).await;
        updated.map_err(refuse)?;
        Ok(ok(speech.status(settings).await))
    };
    respond(answer.await)
}

async fn update_unload_timeout(State(state): State<SharedState>, request: Request) -> Response {
    const TIMEOUTS: [&str; 7] = [
        "never",
        "immediately",
        "min_2",
        "min_5",
        "min_10",
        "min_15",
        "hour_1",
    ];
    let decode = |body: &Value| {
        let timeout = body.get("timeout")?.as_str()?;
        TIMEOUTS.into_iter().find(|known| *known == timeout)
    };
    let answer = async {
        let (_, value) = admit_json(&state, request, SETTINGS_WRITE, decode).await?;
        let (speech, settings) = (&state.speech.service, &*state.host.settings);
        let updated = speech.update_unload_timeout(settings, value).await;
        updated.map_err(refuse)?;
        Ok(ok(speech.status(settings).await))
    };
    respond(answer.await)
}

/// The recording of an upload. Its length is looked at before the rest of the request.
async fn admit_audio(
    state: &SharedState,
    request: Request,
    check: impl FnOnce() -> bool,
) -> Result<Bytes, Response> {
    let (parts, body) = request.into_parts();
    let session = session(state, &parts.headers).await?;
    if let Some(refused) = unsupported_media(&parts.headers, "application/octet-stream") {
        return Err(refused);
    }
    let length = parts.headers.get(header::CONTENT_LENGTH);
    let length = length.and_then(|length| length.to_str().ok()?.parse::<u64>().ok());
    if length.is_some_and(|length| length > AUDIO_LIMIT as u64) {
        return Err(request_invalid("invalid_audio"));
    }
    let body = to_bytes(body, AUDIO_LIMIT).await;
    let body = body.map_err(|_| schema_error())?;
    if !check() {
        return Err(schema_error());
    }
    require(&session, OPERATE)?;
    Ok(body)
}

async fn transcribe(State(state): State<SharedState>, request: Request) -> Response {
    let answer = async {
        let body = admit_audio(&state, request, || true).await?;
        let (options, encoding, audio) =
            split_request(&body).ok_or_else(|| request_invalid("invalid_audio"))?;
        let text = state
            .speech
            .service
            .transcribe(&state.host.settings, audio, encoding, &options)
            .await
            .map_err(refuse)?;
        Ok(ok(json!({ "text": text })))
    };
    respond(answer.await)
}

async fn transcribe_in_cloud(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
    Query(query): Query<Vec<(String, String)>>,
    request: Request,
) -> Response {
    let answer = async {
        let model = once(&query, "model");
        let provider = Provider::parse(&provider);
        let check =
            || provider.is_some() && model.is_some_and(|model| model.is_none_or(is_model_id));
        let body = admit_audio(&state, request, check).await?;
        let model = model.flatten();
        let provider = provider.ok_or_else(schema_error)?;
        let (options, encoding, audio) =
            split_request(&body).ok_or_else(|| request_invalid("invalid_audio"))?;
        let samples = || decode_pcm(audio, encoding);
        let text = state
            .speech
            .cloud
            .transcribe(provider, samples, &options, model)
            .await
            .map_err(|error| match error {
                TranscribeError::InvalidAudio => request_invalid("invalid_audio"),
                TranscribeError::Refused(reason) => {
                    refuse_voice("CloudSpeechError", provider.id(), reason)
                }
            })?;
        Ok(ok(json!({ "text": text })))
    };
    respond(answer.await)
}

async fn post_process(State(state): State<SharedState>, request: Request) -> Response {
    let answer = async {
        let decode = post_processing::Request::decode;
        let (_, request) = admit_json(&state, request, OPERATE, decode).await?;
        match post_processing::process(&state, request).await {
            Ok(text) => Ok(ok(json!({ "text": text }))),
            Err(failure) => {
                let refused = internal_error("internal_error", &failure);
                Err(match failure {
                    post_processing::Failure::Generation(detail) => {
                        with_detail(refused, &detail).await
                    }
                    post_processing::Failure::Folder(_) => refused,
                })
            }
        }
    };
    respond(answer.await)
}

/// An internal error with a reason that is safe to show. It comes before the trace.
async fn with_detail(refused: Response, detail: &str) -> Response {
    let body = to_bytes(refused.into_body(), usize::MAX).await;
    let mut body: Map<String, Value> =
        serde_json::from_slice(&body.unwrap_or_default()).unwrap_or_default();
    let at = body.len().saturating_sub(1);
    body.shift_insert(at, "detail".into(), json!(detail));
    json_response(StatusCode::INTERNAL_SERVER_ERROR, Value::Object(body))
}

fn provider_of_voice(id: &str) -> Option<Voice> {
    if id == "local" {
        return Some(Voice::Local);
    }
    // OpenAI's voices end in January 2027, so T3 never offered them.
    Provider::parse(id)
        .filter(|provider| *provider != Provider::OpenAi)
        .map(Voice::Cloud)
}

/// Estimated words can be timed here once the word timing model is installed.
fn with_word_timing(state: &SharedState, catalog: Value) -> Value {
    if catalog["wordTimings"] == "provider" {
        return catalog;
    }
    let (Some(model), Value::Object(mut catalog)) = (state.speech.local.word_timing(), catalog)
    else {
        return Value::Null;
    };
    // Before `error` and `models`, as the schema has it.
    let at = catalog
        .keys()
        .position(|key| key == "error" || key == "models")
        .unwrap_or(catalog.len());
    catalog.shift_insert(at, "wordTimingModel".into(), model);
    Value::Object(catalog)
}

fn local_catalog(state: &SharedState, session: &Session) -> Value {
    let mut catalog = state.speech.local.catalog();
    for model in catalog["models"].as_array_mut().into_iter().flatten() {
        hide_origin(session, &mut model["install"]);
    }
    with_word_timing(state, catalog)
}

async fn voices(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
    headers: HeaderMap,
) -> Response {
    let answer = async {
        let decode = || provider_of_voice(&provider);
        let (session, voice) = admit(&state, &headers, OPERATE, decode).await?;
        Ok(ok(match voice {
            Voice::Local => local_catalog(&state, &session),
            Voice::Cloud(provider) => {
                let catalog = state.speech.cloud.synthesis_catalog(provider).await;
                with_word_timing(&state, catalog)
            }
        }))
    };
    respond(answer.await)
}

fn synthesis_request(body: &Value) -> Option<SynthesisRequest> {
    let speed = body.get("speed")?.as_f64()?;
    Some(SynthesisRequest {
        text: bounded(body.get("text")?, 1, MAX_TEXT)?,
        model: bounded(body.get("model")?, 0, 160)?,
        voice: bounded(body.get("voice")?, 0, 160)?,
        speed: (0.7..=1.5).contains(&speed).then_some(speed)?,
        language: bounded(body.get("language")?, 2, 16)?,
        from: optional_count(body.get("from"))?.unwrap_or(0),
    })
}

async fn start_speech(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let answer = async {
        let decode = |body: &Value| Some((provider_of_voice(&id)?, synthesis_request(body)?));
        let (_, (voice, request)) = admit_json(&state, request, OPERATE, decode).await?;
        let token = state.speech.streams.start(voice, request).await;
        let token = token.map_err(|reason| refuse_voice("SpeechSynthesisError", &id, reason))?;
        Ok(ok(json!({ "token": token })))
    };
    respond(answer.await)
}

async fn speech_timings(State(state): State<SharedState>, request: Request) -> Response {
    let answer = async {
        let decode = |body: &Value| {
            Some((
                body.get("token")?.as_str()?.to_owned(),
                count(body.get("after")?)?,
                optional_count(body.get("levelsAfter"))?,
            ))
        };
        let (_, (token, after, levels)) = admit_json(&state, request, OPERATE, decode).await?;
        let streams = &state.speech.streams;
        Ok(ok(streams.timings(&token, after, levels).await))
    };
    respond(answer.await)
}

async fn audio(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    // Where a player that cannot seek wants the audio to start.
    let at = query
        .get("at")
        .and_then(|at| js::trim(at).parse::<f64>().ok())
        .filter(|at| at.is_finite() && *at >= 0.0);
    let audio = query
        .get("token")
        .and_then(|token| state.speech.streams.read(token, at));
    let Some(audio) = audio else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        [
            // No transform, so that neither compression nor a proxy holds the live stream back.
            (header::CACHE_CONTROL, "no-store, no-transform"),
            (header::CONTENT_TYPE, "audio/mpeg"),
        ],
        Body::from_stream(audio),
    )
        .into_response()
}

async fn speak_math(State(state): State<SharedState>, request: Request) -> Response {
    let answer = async {
        let decode = |body: &Value| {
            let formulas = body.get("formulas")?.as_array()?;
            let formulas = formulas
                .iter()
                .map(|formula| {
                    Some(Formula {
                        tex: bounded(formula.get("tex")?, 0, MAX_TEXT)?,
                        display: formula.get("display")?.as_bool()?,
                    })
                })
                .collect::<Option<Vec<_>>>()
                .filter(|formulas| formulas.len() <= 1000)?;
            Some((formulas, bounded(body.get("language")?, 2, 16)?))
        };
        let (_, (formulas, language)) = admit_json(&state, request, OPERATE, decode).await?;
        let words = state.speech.math.speak(&formulas, &language).await;
        Ok(ok(json!({ "words": words })))
    };
    respond(answer.await)
}

async fn prepare_voice(State(state): State<SharedState>, request: Request) -> Response {
    let answer = async {
        let decode = |body: &Value| bounded(body.get("model")?, 0, 160);
        let (_, model) = admit_json(&state, request, OPERATE, decode).await?;
        state.speech.local.prepare(&model).await;
        Ok(no_content())
    };
    respond(answer.await)
}

async fn change_voice(
    State(state): State<SharedState>,
    Path(action): Path<String>,
    request: Request,
) -> Response {
    let local = &state.speech.local;
    let answer = async {
        if action == "link" {
            let (session, path) = admit_json(&state, request, SETTINGS_WRITE, link_path).await?;
            require(&session, FILESYSTEM_READ)?;
            local.link(&path).await.map_err(refuse_install)?;
            return Ok(ok(local.catalog()));
        }
        if !matches!(&*action, "download" | "cancel" | "remove") {
            return Ok(StatusCode::NOT_FOUND.into_response());
        }
        let (session, id) = admit_json(&state, request, SETTINGS_WRITE, model_id).await?;
        match &*action {
            "download" => local.download(&id).await.map_err(refuse_install)?,
            "cancel" => local.cancel(&id).await,
            _ => local.remove(&id).await.map_err(refuse_install)?,
        }
        Ok(ok(local_catalog(&state, &session)))
    };
    respond(answer.await)
}

async fn cloud_keys(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let answer = async {
        admit(&state, &headers, OPERATE, || Some(())).await?;
        Ok(ok(state.speech.cloud.configured()))
    };
    respond(answer.await)
}

/// A key is a setting, so saving it needs what the same change of the settings would.
fn require_key_scopes(session: &Session, provider: &str, value: &Value) -> Result<(), Response> {
    let patch = json!({ "patch": { "cloudSpeechCredentials": { provider: value } } });
    settings_update_scopes(&patch)
        .into_iter()
        .try_for_each(|scope| require(session, scope))
}

async fn set_cloud_key(
    State(state): State<SharedState>,
    Path(provider): Path<String>,
    request: Request,
) -> Response {
    let answer = async {
        let decode = |body: &Value| {
            let provider = Provider::parse(&provider)?;
            let key = body.get("key")?;
            let key = match key.as_str().map(js::trim) {
                Some(key) => is_api_key(key).then(|| json!(key))?,
                None if key.is_null() => json!(""),
                None => is_secret_reference(key).then(|| key.clone())?,
            };
            Some((provider, key))
        };
        let (session, (provider, key)) =
            admit_json(&state, request, SETTINGS_WRITE, decode).await?;
        let shown = if key.is_string() {
            json!("")
        } else {
            key.clone()
        };
        require_key_scopes(&session, provider.id(), &shown)?;
        let saved = state.speech.cloud.set_key(provider, key).await;
        saved.map_err(|error| internal_error("internal_error", format!("{error:?}")))?;
        Ok(no_content())
    };
    respond(answer.await)
}

/// OpenRouter returns only to https, or to this machine over http.
fn is_callback(address: &str) -> bool {
    reqwest::Url::parse(address).is_ok_and(|url| {
        url.path() == CALLBACK_PATH
            && url.username().is_empty()
            && url.password().is_none_or(str::is_empty)
            && match url.scheme() {
                "https" => true,
                "http" => url.host_str() == Some("localhost"),
                _ => false,
            }
    })
}

async fn start_sign_in(State(state): State<SharedState>, request: Request) -> Response {
    let answer = async {
        let decode = |body: &Value| {
            let callback = body.get("callbackUrl")?;
            if callback.is_null() {
                return Some(None);
            }
            bounded(callback, 0, 2048).map(Some)
        };
        let (session, callback) = admit_json(&state, request, SETTINGS_WRITE, decode).await?;
        require_key_scopes(&session, "openrouter", &json!("key"))?;
        if callback
            .as_deref()
            .is_some_and(|callback| !is_callback(callback))
        {
            return Err(request_invalid("invalid_command"));
        }
        let descriptor = state.descriptor();
        let label = descriptor["label"].as_str().unwrap_or_default();
        let label = format!("T3 Code ({label})");
        Ok(ok(state.speech.sign_in.start(callback.as_deref(), &label)))
    };
    respond(answer.await)
}

async fn finish_sign_in(State(state): State<SharedState>, request: Request) -> Response {
    let answer = async {
        let decode = |body: &Value| {
            let code = js::trim(body.get("code")?.as_str()?);
            let is_code = (1..=4096).contains(&js::length(code));
            Some((
                bounded(body.get("state")?, 1, 128)?,
                is_code.then(|| code.to_owned())?,
            ))
        };
        let (_, (attempt, code)) = admit_json(&state, request, SETTINGS_WRITE, decode).await?;
        let finished = state.speech.sign_in.finish(&attempt, &code).await;
        finished.map_err(refuse_sign_in)?;
        Ok(no_content())
    };
    respond(answer.await)
}

async fn sign_in_status(State(state): State<SharedState>, request: Request) -> Response {
    let answer = async {
        let decode = |body: &Value| bounded(body.get("state")?, 1, 128);
        let (_, attempt) = admit_json(&state, request, SETTINGS_WRITE, decode).await?;
        Ok(ok(
            json!({ "status": state.speech.sign_in.status(&attempt) }),
        ))
    };
    respond(answer.await)
}

fn sign_in_page(title: &str, detail: &str) -> String {
    format!(
        r#"<!doctype html><html><head><meta name="viewport" content="width=device-width,initial-scale=1"><meta name="color-scheme" content="light dark"><title>T3 Code</title><style>body{{font-family:system-ui;display:grid;place-items:center;min-height:90vh;margin:0}}main{{max-width:360px;padding:32px}}h1{{font-size:24px}}p{{line-height:1.6;opacity:.7}}</style></head><body><main><h1>{title}</h1><p>{detail}</p></main></body></html>"#
    )
}

async fn callback(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let sent = |name: &str| query.get(name).filter(|value| !value.is_empty());
    let outcome = match (sent("state"), sent("code")) {
        (Some(attempt), Some(code)) => Some(state.speech.sign_in.finish(attempt, code).await),
        _ => None,
    };
    let (status, title, detail) = match outcome {
        Some(Ok(())) => (
            StatusCode::OK,
            "Signed in to OpenRouter",
            "Return to T3 Code. You can close this tab.",
        ),
        Some(Err(error)) => (
            StatusCode::BAD_REQUEST,
            "OpenRouter sign-in didn’t finish",
            error.message(),
        ),
        None => (
            StatusCode::BAD_REQUEST,
            "OpenRouter sign-in didn’t finish",
            "OpenRouter didn’t send a sign-in. Return to T3 Code and sign in again.",
        ),
    };
    let headers = [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'",
        ),
        (header::CONTENT_TYPE, "text/html; charset=utf-8"),
    ];
    (status, headers, sign_in_page(title, detail)).into_response()
}

async fn cloud_models(State(state): State<SharedState>, headers: HeaderMap) -> Response {
    let answer = async {
        admit(&state, &headers, OPERATE, || Some(())).await?;
        let models = state.speech.cloud.models().await;
        let models = models.map_err(|reason| {
            refuse_voice("CloudSpeechError", Provider::OpenRouter.id(), reason)
        })?;
        Ok(ok(json!({ "models": models })))
    };
    respond(answer.await)
}
