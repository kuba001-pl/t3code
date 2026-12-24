//! Traces: browsers upload theirs (`layerOtlpTracesProxyRoute`), and the server records them in
//! its trace file and passes them on to a configured collector. This server makes no spans,
//! metrics or logs of its own yet.

mod config;
pub mod event_loop;
mod otlp;
pub(crate) mod sink;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::Value;

pub use config::{DesktopUrls, Endpoint, Observability, Protocol};
use sink::TraceSink;

use crate::SharedState;
use crate::settings_redaction::redact_url;

/// `API_MAX_BODY_BYTES`, which this route applies to what a compressed body unpacks to.
const MAX_UNPACKED: usize = 1024 * 1024;

/// The trace file and the client that forwards to the collector.
pub struct Traces {
    sink: TraceSink,
    client: Option<reqwest::Client>,
}

impl Traces {
    /// Opens the trace file and says what of the configuration this server cannot serve.
    pub fn start(config: &Observability) -> Self {
        for warning in &config.warnings {
            eprintln!("{warning}");
        }
        for (name, endpoint) in [("Metrics", &config.metrics), ("Logs", &config.logs)] {
            if let Some(endpoint) = endpoint {
                eprintln!(
                    "{name} are not exported to {}: this server does not produce them yet.",
                    redact_url(&endpoint.url)
                );
            }
        }
        if let Some(endpoint) = &config.traces {
            eprintln!(
                "Only the traces of connected apps are exported to {}: this server does not trace itself yet.",
                redact_url(&endpoint.url)
            );
        }
        Self {
            sink: TraceSink::start(
                config.trace_path.clone(),
                config.trace_max_bytes,
                config.trace_max_files,
                config.trace_batch_window,
            ),
            client: crate::http_client::builder()
                .build()
                .inspect_err(|error| eprintln!("Cannot forward traces: {error}"))
                .ok(),
        }
    }

    /// Writes what is buffered, before the process exits.
    pub fn flush(&self) {
        self.sink.flush();
    }

    async fn forward(&self, endpoint: &Endpoint, kind: &str, body: Vec<u8>) -> Result<(), String> {
        let client = self.client.as_ref().ok_or("no HTTP client")?;
        let url = url::Url::parse(&endpoint.url).map_err(|error| error.to_string())?;
        // As `fetch` does, which takes no address with credentials.
        if !url.username().is_empty() || url.password().is_some() {
            return Err("its address includes credentials".into());
        }
        let mut request = client.post(url);
        for (name, value) in &endpoint.headers {
            request = request.header(name, value);
        }
        let response = request
            .header(header::CONTENT_TYPE, kind)
            .body(body)
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(format!("it answered {}", response.status().as_u16()))
        }
    }
}

pub fn routes() -> Router<SharedState> {
    Router::new().route("/api/observability/v1/traces", post(upload))
}

async fn upload(State(state): State<SharedState>, request: Request) -> Response {
    let (parts, body) = request.into_parts();
    let Some(codings) = codings(&parts.headers) else {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            [(header::ACCEPT_ENCODING, "gzip, deflate")],
        )
            .into_response();
    };
    let session = match crate::http::authenticate(&state, &parts.headers).await {
        Ok(session) => session,
        Err(failure) => return crate::http::untraced(crate::http::auth_failure(failure)).await,
    };
    if !session.has_scope("orchestration:operate") {
        return crate::http::untraced(crate::http::scope_required("orchestration:operate")).await;
    }
    let payload = match read_body(&codings, body).await {
        Ok(payload) => payload,
        Err(status) => return status.into_response(),
    };
    let config = &state.config.observability;
    match otlp::decode_records(&payload) {
        Ok(records) => {
            for record in records {
                if !(config.sample_routine_spans && otlp::is_droppable(&record)) {
                    state.traces.sink.push(&record);
                }
            }
        }
        Err(_) => eprintln!("Failed to decode browser OTLP traces"),
    }
    if let Some(endpoint) = &config.traces {
        let (kind, body) = match endpoint.protocol {
            Protocol::Json => (
                "application/json",
                crate::host::usage::js_json(&payload).into_bytes(),
            ),
            Protocol::Protobuf => match otlp::encode_traces(&payload) {
                Ok(body) => ("application/x-protobuf", body),
                Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
            },
        };
        // The spans are recorded already: a refusal here would pause the browser's exporter.
        if let Err(reason) = state.traces.forward(endpoint, kind, body).await {
            eprintln!(
                "Failed to export browser OTLP traces to {}: {reason}",
                redact_url(&endpoint.url)
            );
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

#[derive(Clone, Copy)]
enum Coding {
    Gzip,
    Deflate,
}

/// The codings a body was packed with, in that order, or `None` with one this route cannot undo.
fn codings(headers: &HeaderMap) -> Option<Vec<Coding>> {
    let mut codings = Vec::new();
    for value in headers.get_all(header::CONTENT_ENCODING) {
        for coding in value.to_str().ok()?.split(',') {
            match coding.trim().to_ascii_lowercase().as_str() {
                "" | "identity" => {}
                "gzip" => codings.push(Coding::Gzip),
                "deflate" => codings.push(Coding::Deflate),
                _ => return None,
            }
        }
    }
    Some(codings)
}

/// `HttpMiddleware.decompression` and `request.json`: an empty body reads as null.
async fn read_body(codings: &[Coding], body: Body) -> Result<Value, StatusCode> {
    let limit = if codings.is_empty() {
        usize::MAX
    } else {
        MAX_UNPACKED
    };
    let packed = axum::body::to_bytes(body, limit)
        .await
        .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
    if codings.is_empty() {
        return parse(&packed);
    }
    let mut reader: Box<dyn std::io::Read + Send> = Box::new(std::io::Cursor::new(packed));
    for coding in codings.iter().rev() {
        reader = match coding {
            Coding::Gzip => Box::new(flate2::read::GzDecoder::new(reader)),
            Coding::Deflate => Box::new(flate2::read::ZlibDecoder::new(reader)),
        };
    }
    let mut text = Vec::new();
    std::io::Read::read_to_end(
        &mut std::io::Read::take(reader, MAX_UNPACKED as u64 + 1),
        &mut text,
    )
    .map_err(|_| StatusCode::BAD_REQUEST)?;
    if text.len() > MAX_UNPACKED {
        return Err(StatusCode::PAYLOAD_TOO_LARGE);
    }
    parse(&text)
}

fn parse(text: &[u8]) -> Result<Value, StatusCode> {
    if text.is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_slice(text).map_err(|_| StatusCode::BAD_REQUEST)
}
