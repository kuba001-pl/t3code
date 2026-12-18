//! The catch-all GET route (`handleStaticAndDevRequest`, `apps/server/src/http.ts`): the dev
//! redirect to Vite, then the built web client from the static directory with the SPA fallback.

use std::collections::HashSet;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde_json::Value;

use crate::SharedState;
use crate::host::assets::mime::mime_get_type;
use crate::host::assets::serve::{http_date, matches_if_none_match, weak_file_etag};

/// `DEV_PROXIED_PATH_PREFIXES` (`packages/shared/src/devProxy.ts`).
const DEV_PROXIED_PATH_PREFIXES: [&str; 5] = ["/api", "/oauth", "/.well-known", "/ws", "/mcp"];
const LOOPBACK_HOSTNAMES: [&str; 3] = ["127.0.0.1", "::1", "localhost"];

/// An empty body of no declared size, so a HEAD answer carries no `content-length: 0`.
fn empty_unsized() -> Body {
    Body::from_stream(futures_util::stream::empty::<std::io::Result<Vec<u8>>>())
}

fn text(status: StatusCode, body: &'static str) -> Response {
    (status, [(header::CONTENT_TYPE, "text/plain")], body).into_response()
}

/// `ServerConfig.resolveStaticDir`: a client bundled next to the binary, else the monorepo's
/// `apps/web/dist`, each only once it has an `index.html`.
fn resolve_static_dir() -> Option<PathBuf> {
    let bundled = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("client")));
    let monorepo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../apps/web/dist");
    bundled
        .into_iter()
        .chain([monorepo])
        .find(|dir| dir.join("index.html").is_file())
        .map(|dir| dir.canonicalize().unwrap_or(dir))
}

/// `loadImmutableBuildAssets`: every file the Vite manifest names, read once.
fn immutable_build_assets(static_root: &Path) -> &'static HashSet<String> {
    static ASSETS: OnceLock<HashSet<String>> = OnceLock::new();
    ASSETS.get_or_init(|| {
        let Ok(text) = std::fs::read_to_string(static_root.join(".vite/manifest.json")) else {
            return HashSet::new();
        };
        let Ok(Value::Object(manifest)) = serde_json::from_str::<Value>(&text) else {
            return HashSet::new();
        };
        let mut files = HashSet::new();
        for entry in manifest.values() {
            files.extend(entry["file"].as_str().map(str::to_owned));
            for key in ["css", "assets"] {
                for file in entry[key].as_array().into_iter().flatten() {
                    files.extend(file.as_str().map(str::to_owned));
                }
            }
        }
        files
    })
}

/// Node `path.normalize` on a relative POSIX path.
fn normalize(relative: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." if out.last().is_some_and(|last| *last != "..") => {
                out.pop();
            }
            _ => out.push(segment),
        }
    }
    if out.is_empty() {
        ".".to_owned()
    } else {
        out.join("/")
    }
}

/// Node `path.extname`.
fn has_extension(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    name.rfind('.').is_some_and(|index| index > 0)
}

/// `^assets/.+-[\w-]{8}\.[^/]+$`: a hash-like name, which alone is not enough.
fn looks_hashed(relative: &str) -> bool {
    static PATTERN: OnceLock<regex::Regex> = OnceLock::new();
    PATTERN
        .get_or_init(|| regex::Regex::new(r"^assets/.+-[\w-]{8}\.[^/]+$").expect("valid pattern"))
        .is_match(relative)
}

/// `Date.parse` for the IMF-fixdate form browsers send (`Sun, 06 Nov 1994 08:49:37 GMT`).
fn parse_http_date(value: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let parts: Vec<&str> = value.split_whitespace().collect();
    let [_, day, month, year, time, "GMT"] = parts.as_slice() else {
        return None;
    };
    let day: i64 = day.parse().ok()?;
    let month = MONTHS.iter().position(|m| m == month)? as i64 + 1;
    let year: i64 = year.parse().ok()?;
    let hms: Vec<i64> = time
        .split(':')
        .map(str::parse)
        .collect::<Result<_, _>>()
        .ok()?;
    let [h, m, sec] = hms.as_slice() else {
        return None;
    };
    let (y, mo) = if month <= 2 {
        (year - 1, month + 9)
    } else {
        (year, month - 3)
    };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * mo + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(((days * 86_400) + h * 3600 + m * 60 + sec) * 1000)
}

/// `matchesConditionalHeaders`: If-None-Match first, else If-Modified-Since by whole seconds.
fn unchanged(headers: &HeaderMap, etag: Option<&str>, modified_secs: Option<i64>) -> bool {
    let get = |name: header::HeaderName| headers.get(name).and_then(|v| v.to_str().ok());
    if let Some(if_none_match) = get(header::IF_NONE_MATCH) {
        return matches_if_none_match(Some(if_none_match), etag);
    }
    match (
        get(header::IF_MODIFIED_SINCE).and_then(parse_http_date),
        modified_secs,
    ) {
        (Some(since_ms), Some(modified)) => modified * 1000 <= since_ms,
        _ => false,
    }
}

pub async fn handle(State(state): State<SharedState>, request: Request) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        // Node's router answers an unmatched route with an empty body sent chunked.
        return (StatusCode::NOT_FOUND, empty_unsized()).into_response();
    }
    // `requestUrl` parses as a WHATWG URL, which resolves `.`/`..` (and `%2e`) segments first.
    let pathname = url::Url::parse(&format!("http://x{}", request.uri().path())).map_or_else(
        |_| request.uri().path().to_owned(),
        |url| url.path().to_owned(),
    );
    if let Some(dev_url) = state.config.dev_url.as_deref() {
        if DEV_PROXIED_PATH_PREFIXES
            .iter()
            .any(|prefix| pathname == *prefix || pathname.starts_with(&format!("{prefix}/")))
        {
            return text(StatusCode::NOT_FOUND, "Not Found");
        }
        let hostname = request
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .and_then(|host| url::Url::parse(&format!("http://{host}")).ok())
            .and_then(|url| {
                url.host().map(|host| match host {
                    url::Host::Ipv6(ip) => ip.to_string(),
                    other => other.to_string(),
                })
            })
            .unwrap_or_default();
        if LOOPBACK_HOSTNAMES.contains(&hostname.as_str())
            && let Ok(mut target) = url::Url::parse(dev_url)
        {
            target.set_path(&pathname);
            target.set_query(request.uri().query());
            return Response::builder()
                .status(StatusCode::FOUND)
                .header(header::LOCATION, target.as_str())
                .body(Body::empty())
                .expect("static response");
        }
    }
    let Some(static_root) = resolve_static_dir() else {
        if state.config.dev_url.is_some() {
            // `vp run dev --share --built` prints the pairing URL before the first web build lands.
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "text/html")
                .header(header::RETRY_AFTER, "2")
                .body(Body::from(
                    "<!doctype html><meta http-equiv=\"refresh\" content=\"2\"><p>Waiting for the first web build. This page reloads by itself.</p>",
                ))
                .expect("static response");
        }
        return text(
            StatusCode::SERVICE_UNAVAILABLE,
            "No static directory configured and no dev URL set.",
        );
    };
    let request_path = if pathname == "/" {
        "/index.html"
    } else {
        pathname.as_str()
    };
    let raw_relative = request_path.trim_start_matches(['/', '\\']);
    let relative = normalize(raw_relative);
    let relative = relative.trim_start_matches(['/', '\\']);
    if relative.is_empty()
        || raw_relative.starts_with("..")
        || relative.starts_with("..")
        || relative.contains('\0')
    {
        return text(StatusCode::BAD_REQUEST, "Invalid static file path");
    }
    let mut file_path = if relative == "." {
        static_root.clone()
    } else {
        static_root.join(relative)
    };
    if !has_extension(&file_path) {
        file_path = file_path.join("index.html");
    }
    let mut metadata = std::fs::metadata(&file_path)
        .ok()
        .filter(std::fs::Metadata::is_file);
    if metadata.is_none() {
        file_path = static_root.join("index.html");
        metadata = std::fs::metadata(&file_path)
            .ok()
            .filter(std::fs::Metadata::is_file);
    }
    let Some(info) = metadata else {
        return text(StatusCode::NOT_FOUND, "Not Found");
    };
    let mime = mime_get_type(&file_path.to_string_lossy()).unwrap_or("application/octet-stream");
    let is_html = mime == "text/html";
    let relative_path = file_path
        .strip_prefix(&static_root)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let immutable = !is_html
        && looks_hashed(&relative_path)
        && immutable_build_assets(&static_root).contains(&relative_path);
    let mut builder = Response::builder().header(
        header::CACHE_CONTROL,
        if immutable {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        },
    );
    if is_html {
        // The app can approve agents and start threads in one click, so no other site may frame it.
        builder = builder
            .header("content-security-policy", "frame-ancestors 'none'")
            .header("x-frame-options", "DENY");
    }
    // Deployments can preserve HTML size and mtime while changing its bundle URLs.
    let etag = (!is_html).then(|| {
        let mtime_ms = info.mtime() * 1000 + info.mtime_nsec() / 1_000_000;
        weak_file_etag(info.size(), mtime_ms)
    });
    if let Some(etag) = &etag {
        builder = builder
            .header(header::ETAG, etag)
            .header(header::LAST_MODIFIED, http_date(info.mtime()));
    }
    if !is_html && unchanged(request.headers(), etag.as_deref(), Some(info.mtime())) {
        return builder
            .status(StatusCode::NOT_MODIFIED)
            .header(header::VARY, "Accept-Encoding")
            .body(empty_unsized())
            .expect("static response");
    }
    let content_type = if is_html {
        "text/html; charset=utf-8"
    } else {
        mime
    };
    let body = if request.method() == Method::HEAD {
        Body::empty()
    } else {
        match tokio::fs::read(&file_path).await {
            Ok(bytes) => Body::from(bytes),
            Err(_) => return text(StatusCode::INTERNAL_SERVER_ERROR, "Internal Server Error"),
        }
    };
    builder
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, info.size())
        .body(body)
        .expect("static response")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_like_node_path() {
        assert_eq!(normalize("a/./b//c"), "a/b/c");
        assert_eq!(normalize("a/../../b"), "../b");
        assert_eq!(normalize(""), ".");
    }

    #[test]
    fn parses_http_dates() {
        assert_eq!(
            parse_http_date(&http_date(1_781_270_412)),
            Some(1_781_270_412_000)
        );
    }

    #[test]
    fn hashed_asset_names() {
        assert!(looks_hashed("assets/index-AbCd_12-.js"));
        assert!(!looks_hashed("assets/index.js"));
        assert!(!looks_hashed("third-party-licenses.json"));
    }
}
