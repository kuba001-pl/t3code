//! The signed-URL routes (`layerAssetRoute`, `layerAttachmentUploadRoute`, `assetFileResponse`
//! in `apps/server/src/http.ts`). The signature is the credential: no session is read.

use std::io::{Read, Seek, SeekFrom};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::MetadataExt;

use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use sha2::{Digest, Sha256};

use super::mime::{host_preview_mime_type_from_extension, mime_get_type};
use super::resolve::{Resolved, resolve, tool_image_for, verified_claims};
use super::upload::{self, MAX_FILE_BYTES, UPLOAD_ROUTE_PREFIX};
use super::{ASSET_ROUTE_PREFIX, signer, store};
use crate::SharedState;
use crate::auth::{UploadRoute, header};

pub(super) const SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";
// Opaque origin blocks cookies, storage and API access while allowing scripts.
const HTML_CSP: &str = "sandbox allow-scripts allow-forms allow-popups allow-downloads";
/// `MCP_APP_MAX_HTML_BYTES`.
const PREVIEW_HASH_MAX_BYTES: u64 = 5 * 1024 * 1024;
const HTML_PREVIEW_MAX_BYTES: u64 = PREVIEW_HASH_MAX_BYTES + 128 * 1024;
const FULLSCREEN_PARAM: &str = "t3-fullscreen";

const FILE_PREVIEW_SCROLL_SCRIPT: &str = r#"<script>(function(){var p=window.parent,f=0;if(p===window)return;addEventListener("scroll",function(){if(!f)f=requestAnimationFrame(function(){f=0;p.postMessage({jsonrpc:"2.0",method:"t3/notifications/file-preview-scroll",params:{x:scrollX,y:scrollY}},"*");});},{passive:true});addEventListener("message",function(e){var d=e.data,q=d&&d.params;if(e.source!==p||!d||d.jsonrpc!=="2.0"||d.method!=="t3/file-preview/restore-scroll"||!q||typeof q.x!=="number"||typeof q.y!=="number")return;scrollTo({left:q.x,top:q.y,behavior:"instant"});p.postMessage({jsonrpc:"2.0",method:"t3/notifications/file-preview-scroll-restored"},"*");});})();</script>"#;

const HTML_RENDER_ESCAPE_SCRIPT: &str = r#"<script>
if (window.parent !== window) {
  window.addEventListener("keydown", (event) => {
    if (!event.isTrusted || event.key !== "Escape" || event.isComposing || event.repeat ||
        document.fullscreenElement || document.querySelector(":modal")) return;
    // Register during capture to run after the page's existing bubble listeners.
    const forward = (bubbled) => {
      if (bubbled !== event || event.defaultPrevented || event.cancelBubble) return;
      window.parent.postMessage({
        jsonrpc: "2.0",
        method: "t3/notifications/keydown",
        params: { key: event.key, code: event.code },
      }, "*");
    };
    window.addEventListener("keydown", forward);
    setTimeout(() => window.removeEventListener("keydown", forward));
  }, true);
}
</script>"#;

fn text(status: u16, body: &str) -> Response {
    Response::builder()
        .status(status)
        .header("content-type", "text/plain")
        .body(Body::from(body.to_owned()))
        .expect("static response")
}

fn not_found() -> Response {
    text(404, "Not Found")
}

/// WHATWG URL path parsing: `\` is a separator and `.`/`..` segments (also `%2e`) collapse.
fn normalize_url_path(raw: &str) -> String {
    let unified = raw.replace('\\', "/");
    let mut out: Vec<&str> = Vec::new();
    let segments: Vec<&str> = unified.split('/').skip(1).collect();
    let count = segments.len();
    for (index, segment) in segments.into_iter().enumerate() {
        let lower = segment.to_ascii_lowercase();
        let last = index + 1 == count;
        if matches!(lower.as_str(), ".." | ".%2e" | "%2e." | "%2e%2e") {
            out.pop();
            if last {
                out.push("");
            }
        } else if matches!(lower.as_str(), "." | "%2e") {
            if last {
                out.push("");
            }
        } else {
            out.push(segment);
        }
    }
    format!("/{}", out.join("/"))
}

/// `matchesIfNoneMatch`.
pub(crate) fn matches_if_none_match(if_none_match: Option<&str>, etag: Option<&str>) -> bool {
    let (Some(if_none_match), Some(etag)) = (if_none_match, etag) else {
        return false;
    };
    let strip = |value: &str| {
        let value = value.trim();
        if value.len() >= 2 && value[..2].eq_ignore_ascii_case("w/") {
            value[2..].to_owned()
        } else {
            value.to_owned()
        }
    };
    let target = strip(etag);
    !target.is_empty()
        && if_none_match
            .split(',')
            .any(|candidate| candidate.trim() == "*" || strip(candidate) == target)
}

/// `weakFileEtag`.
pub(crate) fn weak_file_etag(size: u64, mtime_ms: i64) -> String {
    format!("W/\"{size:x}-{mtime_ms:x}\"")
}

/// JS `Date.prototype.toUTCString`.
pub(crate) fn http_date(seconds: i64) -> String {
    let days = seconds.div_euclid(86_400);
    let secs = seconds.rem_euclid(86_400);
    let (year, month, day) = {
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        (yoe + era * 400 + i64::from(m <= 2), m, d)
    };
    const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    format!(
        "{}, {day:02} {} {year:04} {:02}:{:02}:{:02} GMT",
        WEEKDAYS[days.rem_euclid(7) as usize],
        MONTHS[(month - 1) as usize],
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    )
}

fn is_xml_document(mime: &str) -> bool {
    let lower = mime.to_ascii_lowercase();
    lower.contains("/xml") && (lower.ends_with("/xml") || lower.contains("/xml-"))
        || lower.ends_with("+xml")
}

fn is_token_mime(mime: &str) -> bool {
    let token = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_!#$&^.+-".contains(&b))
    };
    mime.split_once('/')
        .is_some_and(|(a, b)| token(a) && token(b))
}

/// `downloadContentDisposition`.
fn download_disposition(file_name: Option<&str>) -> String {
    let Some(name) = file_name else {
        return "attachment".into();
    };
    let sanitized: String = name
        .chars()
        .map(|c| {
            if c.is_control() || c == '"' || c == '\\' {
                '_'
            } else {
                c
            }
        })
        .collect();
    let ascii: String = sanitized
        .chars()
        .map(|c| if (' '..='~').contains(&c) { c } else { '_' })
        .collect();
    if ascii == sanitized {
        return format!("attachment; filename=\"{ascii}\"");
    }
    let extended = crate::auth::encode_uri_component(&sanitized)
        .replace('\'', "%27")
        .replace('(', "%28")
        .replace(')', "%29")
        .replace('*', "%2A");
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{extended}")
}

/// `assetResponseHeaders`, in order.
fn asset_headers(
    path: &str,
    download: bool,
    file_name: Option<&str>,
    mime_type: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut headers = vec![
        ("cache-control", "private, max-age=3600".to_owned()),
        ("x-content-type-options", "nosniff".to_owned()),
    ];
    if download {
        let safe = mime_type.filter(|m| {
            is_token_mime(m)
                && !m.trim().eq_ignore_ascii_case("text/html")
                && !is_xml_document(m.trim())
        });
        headers.push(("content-disposition", download_disposition(file_name)));
        headers.push((
            "content-security-policy",
            "default-src 'none'; sandbox".into(),
        ));
        headers.push((
            "content-type",
            safe.unwrap_or("application/octet-stream").to_owned(),
        ));
        return headers;
    }
    let claimed = mime_type.map(|m| {
        m.split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_lowercase()
    });
    let mime = match claimed {
        Some(claimed) if is_token_mime(&claimed) => claimed,
        _ => {
            let extension = path
                .rfind('.')
                .map(|i| &path[i..])
                .filter(|e| e.len() > 1 && !e[1..].contains(['/', '\\']))
                .unwrap_or("");
            host_preview_mime_type_from_extension(extension)
                .or_else(|| mime_get_type(path))
                .unwrap_or("application/octet-stream")
                .to_owned()
        }
    };
    if mime == "text/html" {
        headers.push(("content-type", "text/html; charset=utf-8".into()));
        headers.push(("content-security-policy", HTML_CSP.into()));
        return headers;
    }
    let xml = is_xml_document(&mime);
    headers.push(("content-type", mime));
    if xml {
        headers.push(("content-security-policy", SVG_CSP.into()));
    }
    headers
}

fn set(headers: &mut Vec<(&'static str, String)>, name: &'static str, value: impl Into<String>) {
    let value = value.into();
    match headers.iter_mut().find(|(n, _)| *n == name) {
        Some(entry) => entry.1 = value,
        None => headers.push((name, value)),
    }
}

fn get<'a>(headers: &'a [(&'static str, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, v)| v.as_str())
}

pub(super) fn build(status: u16, headers: &[(&'static str, String)], body: Body) -> Response {
    let mut builder = Response::builder().status(status);
    for (name, value) in headers {
        if let Ok(value) = HeaderValue::from_str(value) {
            builder = builder.header(*name, value);
        }
    }
    builder.body(body).expect("valid response")
}

enum Range {
    Unsatisfiable,
    Bytes {
        offset: u64,
        length: u64,
        content_range: String,
    },
}

/// `assetByteRange`: one `bytes=` range; anything else is ignored (full response).
fn byte_range(header: &str, size: u64) -> Option<Range> {
    let spec = header.trim();
    let rest = spec
        .get(..6)
        .filter(|p| p.eq_ignore_ascii_case("bytes="))
        .map(|_| &spec[6..])?;
    let (first, last) = rest.split_once('-')?;
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if !digits(first) || !digits(last) || (first.is_empty() && last.is_empty()) {
        return None;
    }
    let first: Option<u64> = (!first.is_empty()).then(|| first.parse().unwrap_or(u64::MAX));
    let last: Option<u64> = (!last.is_empty()).then(|| last.parse().unwrap_or(u64::MAX));
    if let (Some(first), Some(last)) = (first, last)
        && last < first
    {
        return None;
    }
    if size == 0 || first.is_some_and(|f| f >= size) || (first.is_none() && last == Some(0)) {
        return Some(Range::Unsatisfiable);
    }
    let start = first.unwrap_or_else(|| {
        let last = last.expect("one side is set");
        size.saturating_sub(last)
    });
    let end = match (first, last) {
        (Some(_), Some(last)) if last < size => last,
        _ => size - 1,
    };
    Some(Range::Bytes {
        offset: start,
        length: end - start + 1,
        content_range: format!("bytes {start}-{end}/{size}"),
    })
}

/// An empty body sent chunked, as Node sends `HttpServerResponse.empty` with a status.
pub(super) fn empty_chunked() -> Body {
    Body::from_stream(futures_util::stream::empty::<std::io::Result<Vec<u8>>>())
}

fn read_bounded(path: &str, limit: u64) -> std::io::Result<Option<Vec<u8>>> {
    if std::fs::metadata(path)?.len() > limit {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(limit + 1)
        .read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= limit).then_some(bytes))
}

fn sha256_hex(bytes: &[u8]) -> String {
    store::hex(&Sha256::digest(bytes))
}

fn bytes_or_head(
    status: u16,
    mut headers: Vec<(&'static str, String)>,
    body: Vec<u8>,
    head: bool,
) -> Response {
    set(&mut headers, "content-length", body.len().to_string());
    build(
        status,
        &headers,
        if head {
            Body::empty()
        } else {
            Body::from(body)
        },
    )
}

struct Request<'a> {
    head: bool,
    range: Option<&'a str>,
    if_range: Option<&'a str>,
    if_none_match: Option<&'a str>,
    fullscreen: bool,
}

/// `filePreviewHashedResponse`: workspace files keep one signed URL across edits, so they are
/// validated by a hash of their bytes.
fn hashed(
    body: Vec<u8>,
    mut headers: Vec<(&'static str, String)>,
    request: &Request,
    accept_ranges: bool,
    range: Option<&str>,
) -> Response {
    let etag = format!("W/\"fp-{}\"", &sha256_hex(&body)[..32]);
    if matches_if_none_match(request.if_none_match, Some(&etag)) {
        set(&mut headers, "etag", etag);
        set(&mut headers, "vary", "Accept-Encoding");
        return build(304, &headers, Body::empty());
    }
    if accept_ranges {
        set(&mut headers, "accept-ranges", "bytes");
    }
    if let Some(range) = range {
        match byte_range(range, body.len() as u64) {
            Some(Range::Unsatisfiable) => {
                set(
                    &mut headers,
                    "content-range",
                    format!("bytes */{}", body.len()),
                );
                return build(416, &headers, empty_chunked());
            }
            Some(Range::Bytes {
                offset,
                length,
                content_range,
            }) => {
                set(&mut headers, "content-range", content_range);
                let slice = body[offset as usize..(offset + length) as usize].to_vec();
                return bytes_or_head(206, headers, slice, false);
            }
            None => {}
        }
    }
    set(&mut headers, "etag", etag);
    bytes_or_head(200, headers, body, request.head)
}

fn file_stream(mut file: std::fs::File, offset: u64, length: u64) -> Body {
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(4);
    tokio::task::spawn_blocking(move || {
        if let Err(error) = file.seek(SeekFrom::Start(offset)) {
            let _ = tx.blocking_send(Err(error));
            return;
        }
        let mut remaining = length;
        let mut buffer = vec![0u8; 64 * 1024];
        while remaining > 0 {
            let want = buffer
                .len()
                .min(usize::try_from(remaining).unwrap_or(usize::MAX));
            match file.read(&mut buffer[..want]) {
                Ok(0) => break,
                Ok(read) => {
                    remaining -= read as u64;
                    if tx.blocking_send(Ok(buffer[..read].to_vec())).is_err() {
                        return;
                    }
                }
                Err(error) => {
                    let _ = tx.blocking_send(Err(error));
                    return;
                }
            }
        }
    });
    Body::from_stream(futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|chunk| (chunk, rx))
    }))
}

/// `assetFileResponse`, on a blocking thread.
fn file_response(asset: Resolved, request: &Request) -> std::io::Result<Response> {
    let Resolved::File {
        path,
        download,
        file_name,
        mime_type,
        media,
        file_preview,
    } = asset
    else {
        unreachable!("bytes are answered by the caller");
    };
    let mut headers = asset_headers(&path, download, file_name.as_deref(), mime_type.as_deref());
    if file_preview {
        // The signed URL stays the same while the workspace file changes, so a reload must revalidate.
        set(&mut headers, "cache-control", "private, no-cache");
    }
    let is_html = get(&headers, "content-type") == Some("text/html; charset=utf-8");
    let preview_html = file_preview && !download && is_html;
    if preview_html && let Some(mut bytes) = read_bounded(&path, HTML_PREVIEW_MAX_BYTES)? {
        bytes.extend_from_slice(FILE_PREVIEW_SCROLL_SCRIPT.as_bytes());
        return Ok(hashed(bytes, headers, request, false, None));
    }
    if request.fullscreen && !download && is_html {
        if request.head {
            return Ok(build(200, &headers, Body::empty()));
        }
        let mut bytes = std::fs::read(&path)?;
        bytes.extend_from_slice(HTML_RENDER_ESCAPE_SCRIPT.as_bytes());
        return Ok(build(200, &headers, Body::from(bytes)));
    }
    let media_info = media.as_ref().map(|m| m.file.metadata()).transpose()?;
    let is_media = mime_type.as_deref().is_some_and(|m| {
        let lower = m.to_ascii_lowercase();
        lower.starts_with("audio/") || lower.starts_with("video/")
    });
    if is_media {
        // Without file identity, validators cannot guarantee byte equality.
        set(&mut headers, "cache-control", "private, no-store");
    }
    let has_range = !request.head && request.range.is_some() && request.if_range.is_none();
    let audio_or_video = is_media
        || get(&headers, "content-type").is_some_and(|c| {
            let lower = c.to_ascii_lowercase();
            lower.starts_with("audio/") || lower.starts_with("video/")
        });
    if file_preview
        && !preview_html
        && media.is_none()
        && !audio_or_video
        && (!has_range || request.if_none_match.is_some())
        && let Some(bytes) = read_bounded(&path, PREVIEW_HASH_MAX_BYTES)?
    {
        return Ok(hashed(
            bytes,
            headers,
            request,
            true,
            request.range.filter(|_| has_range),
        ));
    }
    let info = match &media_info {
        Some(info) => info.clone(),
        None => std::fs::metadata(&path)?,
    };
    let mut etag = None;
    if !is_media && !file_preview {
        let mtime_ms = info.mtime() * 1000 + info.mtime_nsec() / 1_000_000;
        set(&mut headers, "last-modified", http_date(info.mtime()));
        let tag = weak_file_etag(info.size(), mtime_ms);
        set(&mut headers, "etag", tag.clone());
        if matches_if_none_match(request.if_none_match, Some(&tag)) {
            set(&mut headers, "vary", "Accept-Encoding");
            return Ok(build(304, &headers, Body::empty()));
        }
        etag = Some(tag);
    }
    set(&mut headers, "accept-ranges", "bytes");
    let mut status = 200;
    let mut offset = 0;
    let mut length = info.size();
    if has_range {
        match byte_range(request.range.unwrap_or_default(), info.size()) {
            Some(Range::Unsatisfiable) => {
                set(
                    &mut headers,
                    "content-range",
                    format!("bytes */{}", info.size()),
                );
                return Ok(build(416, &headers, empty_chunked()));
            }
            Some(Range::Bytes {
                offset: start,
                length: len,
                content_range,
            }) => {
                status = 206;
                offset = start;
                length = len;
                set(&mut headers, "content-range", content_range);
            }
            None => {}
        }
    }
    if etag.is_none() {
        headers.retain(|(name, _)| *name != "etag" && *name != "last-modified");
    }
    set(&mut headers, "content-length", length.to_string());
    if request.head || length == 0 {
        return Ok(build(status, &headers, Body::empty()));
    }
    let file = match media {
        Some(media) => media.file,
        None => std::fs::File::open(&path)?,
    };
    Ok(build(status, &headers, file_stream(file, offset, length)))
}

/// `HttpServerResponse.file` with the headers of an asset to save.
pub(crate) async fn file_download(path: &std::path::Path, name: &str) -> std::io::Result<Response> {
    let file = tokio::fs::File::open(path).await?.into_std().await;
    let info = file.metadata()?;
    let mut headers = asset_headers(&path.to_string_lossy(), true, Some(name), None);
    let mtime_ms = info.mtime() * 1000 + info.mtime_nsec() / 1_000_000;
    set(&mut headers, "last-modified", http_date(info.mtime()));
    // Effect's own tag for a file is a strong one, unlike the assets'.
    let etag = weak_file_etag(info.size(), mtime_ms);
    set(
        &mut headers,
        "etag",
        etag.trim_start_matches("W/").to_owned(),
    );
    set(&mut headers, "content-length", info.size().to_string());
    let body = if info.size() == 0 {
        Body::empty()
    } else {
        file_stream(file, 0, info.size())
    };
    Ok(build(200, &headers, body))
}

fn bytes_response(bytes: Vec<u8>, mime_type: String, request: &Request) -> Response {
    let etag = format!("W/\"b-{}\"", &sha256_hex(&bytes)[..32]);
    let mut headers = vec![
        ("cache-control", "private, max-age=3600".to_owned()),
        ("x-content-type-options", "nosniff".to_owned()),
        ("etag", etag.clone()),
    ];
    if matches_if_none_match(request.if_none_match, Some(&etag)) {
        headers.push(("vary", "Accept-Encoding".into()));
        return build(304, &headers, Body::empty());
    }
    headers.push(("content-type", mime_type));
    bytes_or_head(200, headers, bytes, request.head)
}

/// `GET|HEAD /api/assets/<token>/<name>`.
pub async fn asset(
    State(state): State<SharedState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = normalize_url_path(uri.path());
    let Some(suffix) = path.strip_prefix(&format!("{ASSET_ROUTE_PREFIX}/")) else {
        return not_found();
    };
    let Some(separator) = suffix.find('/').filter(|i| *i > 0) else {
        return not_found();
    };
    let (token, relative) = (&suffix[..separator], suffix[separator + 1..].to_owned());
    let Ok(key) = signer::load_key(&state.config.secrets_dir()) else {
        return not_found();
    };
    let Some(claims) = verified_claims(&key, token) else {
        return not_found();
    };
    let tool_image = tool_image_for(&state, &claims).await;
    let now = crate::time::now_ms();
    let resolver = state.clone();
    let resolved = tokio::task::spawn_blocking(move || {
        resolve(&resolver, &claims, &relative, now, tool_image)
    })
    .await
    .ok()
    .flatten();
    let Some(asset) = resolved else {
        return not_found();
    };
    if let Resolved::HostMedia {
        url,
        cwd,
        repository,
        expires_at,
    } = asset
    {
        return super::host_media::respond(&state, &url, &cwd, repository, expires_at, &headers)
            .await;
    }
    let fullscreen = uri.query().is_some_and(|q| {
        q.split('&')
            .any(|pair| pair.split('=').next() == Some(FULLSCREEN_PARAM))
    });
    let owned = (
        method == Method::HEAD,
        header(&headers, "range").map(str::to_owned),
        header(&headers, "if-range").map(str::to_owned),
        header(&headers, "if-none-match").map(str::to_owned),
    );
    tokio::task::spawn_blocking(move || {
        let request = Request {
            head: owned.0,
            range: owned.1.as_deref().filter(|_| !owned.0),
            if_range: owned.2.as_deref(),
            if_none_match: owned.3.as_deref(),
            fullscreen,
        };
        match asset {
            Resolved::Bytes { bytes, mime_type } => bytes_response(bytes, mime_type, &request),
            file => {
                file_response(file, &request).unwrap_or_else(|_| text(500, "Internal Server Error"))
            }
        }
    })
    .await
    .unwrap_or_else(|_| text(500, "Internal Server Error"))
}

fn unmapped(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

fn is_tailscale(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 100 && (64..=127).contains(&b)
        }
        IpAddr::V6(v6) => v6.segments()[..3] == [0xfd7a, 0x115c, 0xa1e0],
    }
}

/// `isDirectRouteRequest` (this machine or Tailscale, with no tunnel in between) and
/// `isTailscalePeerRequest`.
pub fn upload_route(headers: &HeaderMap, peer: SocketAddr) -> UploadRoute {
    let peer_ip = unmapped(peer.ip());
    if headers.contains_key("cf-ray") {
        return UploadRoute::Capped;
    }
    if is_tailscale(peer_ip)
        && !headers.contains_key("x-forwarded-for")
        && !headers.contains_key("forwarded")
    {
        return UploadRoute::Tailscale;
    }
    // A loopback peer is a local reverse proxy (Tailscale Serve); trust only the entry it appended.
    let address = if peer_ip.is_loopback() {
        header(headers, "x-forwarded-for")
            .and_then(|value| value.rsplit(',').next())
            .and_then(|value| value.trim().parse::<IpAddr>().ok())
            .map_or(peer_ip, unmapped)
    } else {
        peer_ip
    };
    if address.is_loopback() || is_tailscale(address) {
        UploadRoute::Direct
    } else {
        UploadRoute::Capped
    }
}

/// `POST /api/attachments/upload/<token>`.
pub async fn upload(
    State(state): State<SharedState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    uri: Uri,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let path = normalize_url_path(uri.path());
    let token = path
        .strip_prefix(&format!("{UPLOAD_ROUTE_PREFIX}/"))
        .unwrap_or_default();
    if token.is_empty() {
        return not_found();
    }
    let Some(claims) = upload::validate(&state, token, crate::time::now_ms()) else {
        return not_found();
    };
    if let Some(length) = headers.get("content-length") {
        let matches = length
            .to_str()
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            == Some(claims.size_bytes);
        if !matches {
            return text(400, "Content-Length must match the upload size.");
        }
    }
    if claims.size_bytes > MAX_FILE_BYTES && upload_route(&headers, peer) == UploadRoute::Capped {
        return text(413, "This connection accepts files up to 50 MB.");
    }
    match upload::store_upload(&state, &claims, body).await {
        Ok(()) => Response::builder()
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .expect("static response"),
        Err((status, detail)) => text(status, &detail),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_paths_collapse_dot_segments_like_whatwg() {
        assert_eq!(
            normalize_url_path("/api/assets/t/a/../b.css"),
            "/api/assets/t/b.css"
        );
        assert_eq!(
            normalize_url_path("/api/assets/t/%2E%2e/x"),
            "/api/assets/x"
        );
        assert_eq!(normalize_url_path("/api/assets/t\\..\\..\\x"), "/api/x");
        assert_eq!(normalize_url_path("/a/./b/."), "/a/b/");
    }

    #[test]
    fn ranges_and_validators_follow_node() {
        assert!(matches!(
            byte_range("bytes=0-1", 10),
            Some(Range::Bytes {
                offset: 0,
                length: 2,
                ..
            })
        ));
        assert!(matches!(
            byte_range("bytes=-3", 10),
            Some(Range::Bytes {
                offset: 7,
                length: 3,
                ..
            })
        ));
        assert!(matches!(
            byte_range("bytes=20-", 10),
            Some(Range::Unsatisfiable)
        ));
        assert!(byte_range("bytes=5-1", 10).is_none());
        assert!(byte_range("items=0-1", 10).is_none());
        assert!(matches_if_none_match(Some("W/\"a\", \"b\""), Some("\"b\"")));
        assert!(!matches_if_none_match(Some("\"c\""), Some("W/\"b\"")));
        assert_eq!(http_date(0), "Thu, 01 Jan 1970 00:00:00 GMT");
        assert_eq!(http_date(1_797_202_197), "Sun, 13 Dec 2026 22:49:57 GMT");
        assert_eq!(
            download_disposition(Some("na\"me ż.txt")),
            "attachment; filename=\"na_me _.txt\"; filename*=UTF-8''na_me%20%C5%BC.txt"
        );
    }

    #[test]
    fn documents_never_render_from_a_download() {
        let headers = asset_headers("/x/a.html", true, Some("a.html"), Some("text/html"));
        assert_eq!(
            get(&headers, "content-type"),
            Some("application/octet-stream")
        );
        let headers = asset_headers("/x/a.svg", false, None, None);
        assert_eq!(get(&headers, "content-security-policy"), Some(SVG_CSP));
        let headers = asset_headers("/x/a.html", false, None, None);
        assert_eq!(get(&headers, "content-security-policy"), Some(HTML_CSP));
    }
}
