//! Effect's `HttpMiddleware.logger`, for `--log-websocket-events`: one entry per answered request,
//! and for a WebSocket when it ends.

use std::sync::Arc;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::time::Instant;

use axum::extract::Request;
use axum::middleware::Next;
use axum::response::Response;

/// Logs itself once whoever answers the request is done with it.
pub struct Entry {
    number: u64,
    started: Instant,
    method: axum::http::Method,
    path: String,
    status: AtomicU16,
}

pub async fn log(mut request: Request, next: Next) -> Response {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let entry = Arc::new(Entry {
        number: COUNT.fetch_add(1, Ordering::Relaxed) + 1,
        started: Instant::now(),
        method: request.method().clone(),
        path: redacted(request.uri().path()),
        status: AtomicU16::new(0),
    });
    request.extensions_mut().insert(entry.clone());
    let response = next.run(request).await;
    entry
        .status
        .store(response.status().as_u16(), Ordering::Relaxed);
    response
}

impl Drop for Entry {
    fn drop(&mut self) {
        let status = self.status.load(Ordering::Relaxed);
        if status == 0 {
            return;
        }
        let now = jiff::Zoned::now();
        println!(
            "[{}] INFO (#{}) http.span.{}={}ms: Sent HTTP response\n  http.method: {}\n  \
             http.url: {}\n  http.status: {status}",
            now.strftime("%H:%M:%S%.3f"),
            self.number,
            self.number,
            self.started.elapsed().as_millis(),
            self.method,
            self.path,
        );
    }
}

/// Signed addresses and webhook tokens are credentials.
fn redacted(path: &str) -> String {
    use crate::host::assets::{ASSET_ROUTE_PREFIX, upload::UPLOAD_ROUTE_PREFIX};
    for prefix in [ASSET_ROUTE_PREFIX, UPLOAD_ROUTE_PREFIX] {
        if let Some(rest) = path.strip_prefix(prefix)
            && rest.len() > 1
        {
            return format!("{prefix}/REDACTED");
        }
    }
    let hook = path.strip_prefix("/api/hooks/");
    if let Some((hook, _)) = hook.and_then(|rest| rest.split_once('/')) {
        return format!("/api/hooks/{hook}/REDACTED");
    }
    path.to_owned()
}
