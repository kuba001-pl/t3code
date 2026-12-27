//! Media from a source control host, fetched with the credential the server holds for it
//! (`sourceControlMediaResponse.ts`).

use axum::body::Body;
use axum::http::HeaderMap;
use axum::response::Response;

use super::mime::mime_get_type;
use super::serve::{SVG_CSP, build, empty_chunked};
use crate::SharedState;
use crate::forge::github::media;

const NO_STORE: &str = "private, no-store";
const ASKED: [&str; 4] = ["range", "if-range", "if-none-match", "if-modified-since"];
const ANSWERED: [&str; 6] = [
    "content-type",
    "content-length",
    "content-range",
    "accept-ranges",
    "etag",
    "last-modified",
];

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// `upstreamFreshSeconds`: how long the host still lets its bytes be reused.
fn fresh_seconds(headers: &HeaderMap, immutable: bool, elapsed: f64) -> f64 {
    let control = text(headers, "cache-control")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let directives: Vec<&str> = control.split(',').map(str::trim).collect();
    if directives
        .iter()
        .any(|part| matches!(*part, "no-store" | "no-cache"))
    {
        return 0.0;
    }
    if immutable {
        return f64::INFINITY;
    }
    let max_age = directives.iter().find_map(|part| {
        let digits = part.strip_prefix("max-age=")?;
        (!digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            .then(|| digits.parse::<f64>().ok())
            .flatten()
    });
    // An age that cannot be read is unknown, so nothing is fresh.
    let age = match text(headers, "age").map(str::trim) {
        None | Some("") => Some(0.0),
        Some(age) => age.parse::<f64>().ok().filter(|age| age.is_finite()),
    };
    match (max_age, age) {
        (Some(max_age), Some(age)) if age >= 0.0 => max_age - age - elapsed,
        _ => 0.0,
    }
}

fn refuse(status: u16) -> Response {
    build(
        status,
        &[
            ("cache-control", NO_STORE.to_owned()),
            ("x-content-type-options", "nosniff".to_owned()),
        ],
        empty_chunked(),
    )
}

async fn checked_out_repository(cwd: &str) -> Option<String> {
    let identity = crate::forge::identity::resolve(cwd).await?;
    let (owner, name) = (identity["owner"].as_str()?, identity["name"].as_str()?);
    (identity["provider"] == "github" && !owner.is_empty() && !name.is_empty())
        .then(|| format!("{owner}/{name}"))
}

pub async fn respond(
    state: &SharedState,
    url: &str,
    cwd: &str,
    repository: Option<String>,
    expires_at: f64,
    asked: &HeaderMap,
) -> Response {
    let requested_at = crate::time::now_ms();
    let Some(media) = media::media_url(url) else {
        return refuse(404);
    };
    let mut forwarded = HeaderMap::new();
    for name in ASKED {
        if let Some(value) = asked.get(name) {
            forwarded.insert(name, value.clone());
        }
    }
    let repository = match repository {
        Some(repository) => Some(repository),
        None => checked_out_repository(cwd).await,
    };
    let settings = crate::forge::settings(state);
    let upstream = match media::fetch(&settings, url, &forwarded, repository.as_deref()).await {
        Ok(Some(upstream)) => upstream,
        Ok(None) => return refuse(502),
        Err(error) => {
            // The address can carry a token; what failed is enough to go on.
            eprintln!(
                "Failed to fetch source control media: {}",
                error.without_url()
            );
            return refuse(502);
        }
    };
    let status = upstream.status().as_u16();
    if status >= 400 {
        return refuse(if status >= 500 { 502 } else { status });
    }
    let received_at = crate::time::now_ms();
    let elapsed = ((received_at - requested_at) as f64 / 1000.0).ceil();
    let left = (expires_at - received_at as f64) / 1000.0;
    let max_age = left
        .min(fresh_seconds(upstream.headers(), media.immutable, elapsed))
        .floor();
    let mut headers = vec![
        (
            "cache-control",
            if max_age > 0.0 {
                format!("private, max-age={max_age}")
            } else {
                NO_STORE.to_owned()
            },
        ),
        ("x-content-type-options", "nosniff".to_owned()),
    ];
    let mut pass = |names: &[&'static str]| {
        for name in names.iter().copied() {
            if let Some(value) = text(upstream.headers(), name) {
                headers.push((name, value.to_owned()));
            }
        }
    };
    if status == 304 {
        pass(&["etag", "last-modified"]);
        return build(304, &headers, Body::empty());
    }
    let kind = text(upstream.headers(), "content-type")
        .and_then(|value| value.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let kind = if media::is_media_type(&kind) {
        kind
    } else {
        mime_get_type(&media.file_name)
            .unwrap_or_default()
            .to_owned()
    };
    if !media::is_media_type(&kind) {
        return refuse(415);
    }
    pass(&ANSWERED[1..]);
    // An SVG is a document: it must not run a script against this origin.
    if kind == "image/svg+xml" {
        headers.push(("content-security-policy", SVG_CSP.to_owned()));
    }
    headers.push(("content-type", kind));
    let chunks = futures_util::stream::try_unfold(upstream, |mut upstream| async {
        let chunk = upstream.chunk().await?;
        Ok::<_, reqwest::Error>(chunk.map(|chunk| (chunk, upstream)))
    });
    build(status, &headers, Body::from_stream(chunks))
}
