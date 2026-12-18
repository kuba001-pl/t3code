//! `layerHttpCompression` (Effect's `HttpMiddleware.compression` with zstd, br, gzip and deflate,
//! levels 5/5/6 and a 512 B minimum): every HTTP response the client lets us compress and whose
//! type is text-like. Streamed bodies are flushed chunk by chunk so long-lived ones still arrive
//! incrementally.

use std::io::Write as _;

use axum::body::HttpBody as _;
use axum::body::{Body, Bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use futures_util::StreamExt as _;

const MIN_SIZE: u64 = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Algorithm {
    Zstd,
    Br,
    Gzip,
    Deflate,
}

/// Server preference order.
const PREFERRED: [(Algorithm, &str); 4] = [
    (Algorithm::Zstd, "zstd"),
    (Algorithm::Br, "br"),
    (Algorithm::Gzip, "gzip"),
    (Algorithm::Deflate, "deflate"),
];

/// `parseAcceptEncoding`: a malformed member makes the whole header unusable.
fn parse_accept_encoding(value: &str) -> Option<Vec<(String, f64)>> {
    let mut accepted = Vec::new();
    for part in value.split(',') {
        let member: String = part.trim().to_lowercase();
        if member.is_empty() {
            continue;
        }
        let (name, params) = match member.split_once(';') {
            Some((name, params)) => (
                name.trim_end_matches([' ', '\t']),
                Some(params.trim_start_matches([' ', '\t'])),
            ),
            None => (member.as_str(), None),
        };
        let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+.^_`|~-".contains(c);
        if name.is_empty() || !name.chars().all(token) {
            return None;
        }
        let quality = match params {
            None => 1.0,
            Some(params) => {
                let q = params.strip_prefix("q=")?;
                let valid = match q.split_once('.') {
                    None => q == "0" || q == "1",
                    Some((whole, fraction)) => {
                        fraction.len() <= 3
                            && ((whole == "0" && fraction.chars().all(|c| c.is_ascii_digit()))
                                || (whole == "1" && fraction.chars().all(|c| c == '0')))
                    }
                };
                if !valid {
                    return None;
                }
                q.parse().ok()?
            }
        };
        accepted.retain(|(existing, _): &(String, f64)| existing != name);
        accepted.push((name.to_owned(), quality));
    }
    Some(accepted)
}

/// `negotiate`: the first algorithm in server order the client accepts with a positive q-value.
fn negotiate(header: Option<&str>) -> Option<Algorithm> {
    let accepted = parse_accept_encoding(header?)?;
    let quality = |name: &str| {
        accepted
            .iter()
            .find(|(member, _)| member == name)
            .or_else(|| accepted.iter().find(|(member, _)| member == "*"))
            .map(|(_, q)| *q)
    };
    PREFERRED
        .iter()
        .find(|(_, name)| quality(name).is_some_and(|q| q > 0.0))
        .map(|(algorithm, _)| *algorithm)
}

/// `defaultCompressible`.
fn compressible(content_type: &str) -> bool {
    let media = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    media.starts_with("text/")
        || matches!(
            media.as_str(),
            "application/json"
                | "application/javascript"
                | "application/xml"
                | "image/svg+xml"
                | "application/wasm"
        )
        || media.ends_with("+json")
        || media.ends_with("+xml")
}

/// `varyWith(headers, "Accept-Encoding")`.
fn with_vary(headers: &mut HeaderMap) {
    let existing: Vec<String> = headers
        .get_all(header::VARY)
        .iter()
        .filter_map(|value| value.to_str().ok().map(str::to_owned))
        .collect();
    let value = if existing.is_empty() {
        "Accept-Encoding".to_owned()
    } else {
        let joined = existing.join(", ");
        let members: Vec<String> = joined
            .split(',')
            .map(|member| member.trim().to_lowercase())
            .collect();
        if members.iter().any(|m| m == "*" || m == "accept-encoding") {
            joined
        } else {
            format!("{joined}, Accept-Encoding")
        }
    };
    if let Ok(value) = HeaderValue::from_str(&value) {
        headers.insert(header::VARY, value);
    }
}

enum Encoder {
    Zstd(zstd::stream::write::Encoder<'static, Vec<u8>>),
    Br(Box<brotli::CompressorWriter<Vec<u8>>>),
    Gzip(flate2::write::GzEncoder<Vec<u8>>),
    Deflate(flate2::write::ZlibEncoder<Vec<u8>>),
}

impl Encoder {
    fn new(algorithm: Algorithm) -> std::io::Result<Self> {
        Ok(match algorithm {
            Algorithm::Zstd => Self::Zstd(zstd::stream::write::Encoder::new(Vec::new(), 5)?),
            Algorithm::Br => Self::Br(Box::new(brotli::CompressorWriter::new(
                Vec::new(),
                4096,
                5,
                22,
            ))),
            Algorithm::Gzip => Self::Gzip(flate2::write::GzEncoder::new(
                Vec::new(),
                flate2::Compression::new(6),
            )),
            Algorithm::Deflate => Self::Deflate(flate2::write::ZlibEncoder::new(
                Vec::new(),
                flate2::Compression::default(),
            )),
        })
    }

    /// Compresses and flushes one chunk, so a reader sees it before the body ends.
    fn chunk(&mut self, data: &[u8]) -> std::io::Result<Vec<u8>> {
        let out = match self {
            Self::Zstd(encoder) => {
                encoder.write_all(data)?;
                encoder.flush()?;
                encoder.get_mut()
            }
            Self::Br(encoder) => {
                encoder.write_all(data)?;
                encoder.flush()?;
                encoder.get_mut()
            }
            Self::Gzip(encoder) => {
                encoder.write_all(data)?;
                encoder.flush()?;
                encoder.get_mut()
            }
            Self::Deflate(encoder) => {
                encoder.write_all(data)?;
                encoder.flush()?;
                encoder.get_mut()
            }
        };
        Ok(std::mem::take(out))
    }

    /// Byte bodies compress in one shot and keep an exact `Content-Length` (`NodeHttpCompression.make`).
    fn whole(mut self, data: &[u8]) -> std::io::Result<Vec<u8>> {
        match &mut self {
            Self::Zstd(encoder) => encoder.write_all(data)?,
            Self::Br(encoder) => encoder.write_all(data)?,
            Self::Gzip(encoder) => encoder.write_all(data)?,
            Self::Deflate(encoder) => encoder.write_all(data)?,
        }
        self.finish()
    }

    fn finish(self) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Zstd(encoder) => encoder.finish(),
            Self::Br(encoder) => Ok(encoder.into_inner()),
            Self::Gzip(encoder) => encoder.finish(),
            Self::Deflate(encoder) => encoder.finish(),
        }
    }
}

fn compressed_body(body: Body, encoder: Encoder) -> Body {
    let stream = futures_util::stream::unfold(
        (body.into_data_stream(), Some(encoder)),
        |(mut data, mut encoder)| async move {
            loop {
                let active = encoder.as_mut()?;
                match data.next().await {
                    Some(Ok(bytes)) => match active.chunk(&bytes) {
                        Ok(out) if out.is_empty() => {}
                        Ok(out) => return Some((Ok(Bytes::from(out)), (data, encoder))),
                        Err(error) => return Some((Err(error), (data, None))),
                    },
                    Some(Err(error)) => {
                        return Some((Err(std::io::Error::other(error)), (data, None)));
                    }
                    None => {
                        let finished = encoder.take()?.finish().map(Bytes::from);
                        return Some((finished, (data, None)));
                    }
                }
            }
        },
    );
    Body::from_stream(stream)
}

pub async fn compress(request: Request, next: Next) -> Response {
    let accept = request
        .headers()
        .get(header::ACCEPT_ENCODING)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let response = next.run(request).await;
    transform(accept.as_deref(), response).await
}

async fn transform(accept: Option<&str>, mut response: Response) -> Response {
    let status = response.status();
    if status.as_u16() < 200
        || matches!(
            status,
            StatusCode::NO_CONTENT | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
        )
    {
        return response;
    }
    let headers = response.headers_mut();
    if let Some(encoding) = headers.get(header::CONTENT_ENCODING) {
        if encoding
            .to_str()
            .is_ok_and(|e| e.trim().eq_ignore_ascii_case("identity"))
        {
            headers.remove(header::CONTENT_ENCODING);
        }
        return response;
    }
    let size = response.body().size_hint().exact();
    if size == Some(0) && response.headers().get(header::CONTENT_TYPE).is_none() {
        return response;
    }
    let headers = response.headers_mut();
    let no_transform = headers
        .get_all(header::CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|directive| directive.trim().eq_ignore_ascii_case("no-transform"));
    if no_transform {
        return response;
    }
    let Some(content_type) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
    else {
        return response;
    };
    if !compressible(content_type) {
        return response;
    }
    let Some(algorithm) = negotiate(accept) else {
        with_vary(headers);
        return response;
    };
    let length = size.or_else(|| {
        headers
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse().ok())
    });
    if length.is_some_and(|length| length < MIN_SIZE) {
        with_vary(headers);
        return response;
    }
    let Ok(encoder) = Encoder::new(algorithm) else {
        return response;
    };
    let name = PREFERRED
        .iter()
        .find(|(candidate, _)| *candidate == algorithm)
        .map_or("gzip", |(_, name)| name);
    let (mut parts, body) = response.into_parts();
    let body = if size.is_some() {
        let Ok(data) = axum::body::to_bytes(body, usize::MAX).await else {
            return Response::from_parts(parts, Body::empty());
        };
        match encoder.whole(&data) {
            Ok(out) => {
                parts
                    .headers
                    .insert(header::CONTENT_LENGTH, HeaderValue::from(out.len()));
                Body::from(out)
            }
            Err(_) => return Response::from_parts(parts, Body::from(data)),
        }
    } else {
        parts.headers.remove(header::CONTENT_LENGTH);
        compressed_body(body, encoder)
    };
    let headers = &mut parts.headers;
    headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(name));
    with_vary(headers);
    if let Some(etag) = headers
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
        .filter(|etag| !etag.starts_with("W/"))
        .and_then(|etag| HeaderValue::from_str(&format!("W/{etag}")).ok())
    {
        headers.insert(header::ETAG, etag);
    }
    Response::from_parts(parts, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiation_follows_server_order_and_q_values() {
        assert_eq!(
            negotiate(Some("gzip, deflate, br, zstd")),
            Some(Algorithm::Zstd)
        );
        assert_eq!(negotiate(Some("br;q=0, gzip;q=0.5")), Some(Algorithm::Gzip));
        assert_eq!(negotiate(Some("*")), Some(Algorithm::Zstd));
        assert_eq!(negotiate(Some("identity")), None);
        assert_eq!(negotiate(Some("gzip;q=0")), None);
        assert_eq!(negotiate(Some("bogus value;;")), None);
        assert_eq!(negotiate(None), None);
    }

    #[tokio::test]
    async fn streamed_bodies_flush_each_chunk_and_round_trip() {
        use std::io::Read as _;
        let chunks = ["data: first\n\n", "data: second\n\n"];
        let stream = futures_util::stream::iter(chunks.map(|c| Ok::<_, std::io::Error>(c)));
        let body = compressed_body(
            Body::from_stream(stream),
            Encoder::new(Algorithm::Gzip).unwrap(),
        );
        let mut frames = body.into_data_stream();
        let mut all = Vec::new();
        let mut count = 0;
        while let Some(frame) = frames.next().await {
            all.extend_from_slice(&frame.unwrap());
            count += 1;
        }
        assert!(count >= 3, "one flushed frame per chunk plus the trailer");
        let mut out = String::new();
        flate2::read::GzDecoder::new(&all[..])
            .read_to_string(&mut out)
            .unwrap();
        assert_eq!(out, chunks.concat());

        let zstd = Encoder::new(Algorithm::Zstd)
            .unwrap()
            .whole(b"payload")
            .unwrap();
        assert_eq!(zstd::decode_all(&zstd[..]).unwrap(), b"payload");
    }
}
