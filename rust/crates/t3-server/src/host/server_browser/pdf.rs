//! `PdfDocumentNavigation`: a tab opened on one of T3's own PDFs, which the headless browser cannot
//! show, and the sign-ins servers ask for, which share the session's one interception.

use base64::Engine as _;
use serde_json::{Value, json};

use crate::browser::{Result, Session};

pub fn is_asset(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        url.path().starts_with("/api/assets/") && url.path().to_ascii_lowercase().ends_with(".pdf")
    })
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('"', "&quot;")
        .replace('<', "&lt;")
}

/// What a paused request goes on with, if not as it is.
fn answer(event: &Value, main: &Value) -> Option<(&'static str, Value)> {
    let request = &event["request"];
    let url = request["url"].as_str().unwrap_or_default();
    if request["method"] != "GET" || event["frameId"] != *main || !is_asset(url) {
        return None;
    }
    let status = event["responseStatusCode"].as_i64()?;
    if (300..400).contains(&status) {
        return None;
    }
    let content_type = event["responseHeaders"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|header| {
            header["name"]
                .as_str()
                .is_some_and(|name| name.eq_ignore_ascii_case("content-type"))
        })
        .and_then(|header| header["value"].as_str()?.split(';').next())
        .map(|kind| kind.trim().to_lowercase());
    if !(200..300).contains(&status) || content_type.as_deref() != Some("application/pdf") {
        // The tab then reports a failed load instead of a PDF.
        return Some(("Fetch.failRequest", json!({"errorReason": "Failed"})));
    }
    let path = url::Url::parse(url).ok()?;
    let name = path.path().rsplit('/').next().unwrap_or("PDF");
    let name = escape(&crate::forge::remote::decode_uri_component(name)?);
    let page = format!(
        "<!doctype html><html><head><title>{name}</title></head><body><h1>{name}</h1><p>This PDF \
         is displayed in the connected client.</p></body></html>"
    );
    Some((
        "Fetch.fulfillRequest",
        json!({
            "responseCode": 200,
            "responseHeaders": [
                {"name": "Content-Type", "value": "text/html; charset=utf-8"},
                {"name": "Cache-Control", "value": "no-store"},
                {"name": "Content-Security-Policy", "value": "default-src 'none'; sandbox"},
                {"name": "X-Content-Type-Options", "value": "nosniff"},
            ],
            "body": base64::engine::general_purpose::STANDARD.encode(page),
        }),
    ))
}

pub async fn install(session: &Session) -> Result<()> {
    let viewer = session
        .send(
            "Runtime.evaluate",
            json!({"expression": "navigator.pdfViewerEnabled", "returnByValue": true}),
        )
        .await?;
    let mut tree = session.send("Page.getFrameTree", json!({})).await?;
    let main = tree["frameTree"]["frame"]["id"].take();
    let without_viewer = viewer["result"]["value"] != true;
    let own = session.clone();
    // The document keeps its address, so a client can show the signed file in its place while Back
    // and Forward keep working.
    session.listen(move |method, event| {
        if method != "Fetch.requestPaused" {
            return;
        }
        let id = event["requestId"].clone();
        let answer = without_viewer.then(|| answer(event, &main)).flatten();
        let Some((method, mut params)) = answer else {
            drop(own.post("Fetch.continueRequest", json!({"requestId": id})));
            return;
        };
        params["requestId"] = id.clone();
        let answered = own.post(method, params);
        let own = own.clone();
        tokio::spawn(async move {
            if answered.await.is_err() {
                let _ = own
                    .send("Fetch.continueRequest", json!({"requestId": id}))
                    .await;
            }
        });
    });
    let mut patterns = Vec::new();
    if without_viewer {
        // Only documents pause; the client's own request for the file gets the original bytes.
        patterns.push(json!({
            "urlPattern": "*/api/assets/*",
            "resourceType": "Document",
            "requestStage": "Response",
        }));
    }
    patterns.push(json!({
        "urlPattern": "*",
        "resourceType": "Document",
        "requestStage": "Request",
    }));
    session
        .send(
            "Fetch.enable",
            json!({"patterns": patterns, "handleAuthRequests": true}),
        )
        .await?;
    Ok(())
}
