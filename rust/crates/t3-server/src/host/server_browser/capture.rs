//! Pictures of a page and what they weigh: screenshots shrunk inside the page, since the server
//! has no image library.

use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use super::failure::{Failure, Result, execution};
use super::scripts;
use crate::browser::{Session, Size};

pub const TIMEOUT: Duration = Duration::from_secs(3);
const SHRINK_LIMIT: Duration = Duration::from_millis(500);
const FINAL_FRAME: Duration = Duration::from_secs(1);
/// Captures the end of finite transitions, not their first, still transparent frame.
const SETTLED: &str = "(async () => {
  const paint = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  await paint();
  await Promise.allSettled(document.getAnimations()
    .filter(animation => animation.playState === \"running\" && animation.effect?.getComputedTiming().iterations !== Infinity)
    .map(animation => animation.finished));
  await paint();
})()";

/// Chromium sizes the capture, so the size reported is the picture's own.
pub fn png_size(encoded: &str) -> Result<Size> {
    let header = encoded.get(..32).and_then(|head| STANDARD.decode(head).ok());
    let side = |at: usize| {
        let bytes = header.as_ref()?.get(at..at + 4)?;
        Some(u32::from_be_bytes(bytes.try_into().ok()?))
    };
    side(16)
        .zip(side(20))
        .map(|(width, height)| Size { width, height })
        .ok_or_else(|| Failure::Other("Invalid PNG screenshot.".into()))
}

fn jpeg_dimensions(bytes: &[u8]) -> Option<Size> {
    let word = |at: usize| {
        let pair = bytes.get(at..at + 2)?;
        Some(u16::from_be_bytes([pair[0], pair[1]]))
    };
    if word(0)? != 0xffd8 {
        return None;
    }
    let mut at = 2;
    while at < bytes.len() {
        if bytes[at] != 0xff {
            return None;
        }
        while *bytes.get(at)? == 0xff {
            at += 1;
        }
        let marker = bytes[at];
        at += 1;
        match marker {
            0xd9 | 0xda => return None,
            0x01 | 0xd0..=0xd7 => continue,
            _ => {}
        }
        let length = usize::from(word(at)?);
        if length < 2 || at + length > bytes.len() {
            return None;
        }
        if matches!(marker, 0xc0..=0xcf) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            let (height, width) = (word(at + 3)?, word(at + 5)?);
            return (length >= 7 && width > 0 && height > 0).then_some(Size {
                width: width.into(),
                height: height.into(),
            });
        }
        at += length;
    }
    None
}

pub fn jpeg_size(encoded: &str) -> Result<Size> {
    STANDARD
        .decode(encoded)
        .ok()
        .and_then(|bytes| jpeg_dimensions(&bytes))
        .ok_or_else(|| Failure::Other("Invalid JPEG screenshot.".into()))
}

pub async fn shrink(
    session: &Session,
    encoded: &str,
    mime_type: &str,
    size: Size,
    quality: Option<f64>,
) -> Result<String> {
    let world = scripts::isolated_world(session, None, "t3-preview-screenshot").await?;
    let mut arguments = vec![
        json!({"value": encoded}),
        json!({"value": mime_type}),
        json!({"value": size.width}),
        json!({"value": size.height}),
    ];
    arguments.extend(quality.map(|quality| json!({"value": quality})));
    let mut answer = session
        .send(
            "Runtime.callFunctionOn",
            json!({
                "functionDeclaration": scripts::SHRINK_IMAGE,
                "executionContextId": world,
                "arguments": arguments,
                "awaitPromise": true,
                "returnByValue": true,
            }),
        )
        .await?;
    match answer["result"]["value"].take() {
        Value::String(shrunk) if answer["exceptionDetails"].is_null() => Ok(shrunk),
        _ => Err(Failure::Other(
            "The snapshot could not shrink its screenshot.".into(),
        )),
    }
}

async fn capture(session: &Session, params: Value, timeout: Duration) -> Result<String> {
    // A hidden page can leave a capture pending forever, and others wait for its turn to end.
    let captured = session.send("Page.captureScreenshot", params);
    let mut answer = tokio::time::timeout(timeout, captured)
        .await
        .map_err(|_| {
            execution(
                "The browser is not producing screenshot frames. For a desktop tab, show or \
                 restore the T3 Code window and try again.",
            )
        })??;
    match answer["data"].take() {
        Value::String(data) => Ok(data),
        _ => Err(Failure::Other("The browser sent no screenshot.".into())),
    }
}

pub async fn png(session: &Session) -> Result<String> {
    capture(session, json!({"format": "png"}), TIMEOUT).await
}

pub async fn jpeg(session: &Session, quality: u32, timeout: Duration) -> Result<String> {
    let params = json!({"format": "jpeg", "quality": quality});
    capture(session, params, timeout).await
}

/// A picture no larger than `limit`. Chromium mirrors the page's top left into a
/// `backdrop-filter` in any capture it shrinks itself, so it never gets a clip scale.
pub async fn jpeg_within(
    session: &Session,
    quality: u32,
    limit: Size,
    timeout: Duration,
) -> Result<String> {
    let deadline = Instant::now() + timeout;
    let data = jpeg(session, quality, timeout).await?;
    let Ok(size) = jpeg_size(&data) else {
        return Ok(data);
    };
    if size.width <= limit.width && size.height <= limit.height {
        return Ok(data);
    }
    let budget = SHRINK_LIMIT.min(deadline.saturating_duration_since(Instant::now()));
    if budget.is_zero() {
        return Ok(data);
    }
    let scale = (f64::from(limit.width) / f64::from(size.width))
        .min(f64::from(limit.height) / f64::from(size.height));
    let quality = (f64::from(quality) / 100.0).clamp(0.01, 1.0);
    let shrunk = shrink(
        session,
        &data,
        "image/jpeg",
        scaled(size, scale),
        Some(quality),
    );
    Ok(match tokio::time::timeout(budget, shrunk).await {
        Ok(Ok(shrunk)) => shrunk,
        _ => data,
    })
}

pub fn scaled(size: Size, scale: f64) -> Size {
    let side = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    Size {
        width: side(size.width),
        height: side(size.height),
    }
}

/// The page once its transitions ended, or nothing when it does not answer in time.
pub async fn last_frame(session: &Session, quality: u32) -> Option<String> {
    let captured = async {
        let settled = json!({"expression": SETTLED, "awaitPromise": true});
        session.send("Runtime.evaluate", settled).await?;
        jpeg(session, quality, TIMEOUT).await
    };
    tokio::time::timeout(FINAL_FRAME, captured)
        .await
        .ok()?
        .ok()
}
