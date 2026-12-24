//! A device's frames for the panel, as GPUI images at exactly the size they are drawn.
//!
//! On the server's own machine (how the desktop app ships) frames come through shared memory:
//! the server names a frame ring (`vendor/t3/api/local-frames`) and a reader thread copies each
//! new frame out and scales it once, with no encoding anywhere. A server on another machine is
//! read over its AVCC stream as JPEG no larger than the drawn size. Either way a frame is never
//! scaled up, so what is painted is pixel-exact.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gpui_kit::RenderImage;
use serde_json::Value;
use t3_devices::live::FrameRing;
use t3_devices::pixels::{Scaler, View, fit_size};
use t3_devices::{LiveFrame, PixelFormat};
use tokio::sync::watch;
use url::Url;

/// One frame ready to paint.
#[derive(Clone)]
pub struct VideoFrame {
    pub image: Arc<RenderImage>,
    /// The device's screen in its own pixels.
    pub screen: (u32, u32),
    /// When the device published it (CLOCK_REALTIME ns), where known; for tracing.
    pub published_ns: u64,
}

pub type Frames = watch::Sender<Option<Result<VideoFrame, String>>>;

/// The size, in device pixels, the panel draws the screen at; 0 until it has laid out.
#[derive(Default)]
pub struct Target(AtomicU64);

impl Target {
    pub fn set(&self, width: u32, height: u32) {
        self.0.store(
            (u64::from(width) << 32) | u64::from(height),
            Ordering::Relaxed,
        );
    }

    fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    /// The box frames must fit, or none yet.
    fn size(packed: u64) -> Option<(u32, u32)> {
        let (w, h) = ((packed >> 32) as u32, packed as u32);
        (w > 0 && h > 0).then_some((w, h))
    }
}

fn image(bgra: Vec<u8>, width: u32, height: u32) -> Option<Arc<RenderImage>> {
    // GPUI images are BGRA, carried in `image`'s RGBA buffer type.
    let buffer = image::RgbaImage::from_raw(width, height, bgra)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// `view` at the drawn size (never above its own), as an image.
fn fitted(view: View<'_>, target: u64, scaler: &mut Scaler) -> Option<VideoFrame> {
    let (width, height) = Target::size(target).map_or((view.width, view.height), |(w, h)| {
        fit_size(view.width, view.height, w, h)
    });
    let bgra = scaler.bgra(view, width, height)?;
    Some(VideoFrame {
        image: image(bgra, width, height)?,
        screen: (view.width, view.height),
        published_ns: 0,
    })
}

/// Sets the flag when dropped, which stops a reader thread when its task is aborted.
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

enum Local {
    /// The server is on another machine (or predates local frames).
    Unavailable,
    /// The server ended the local stream; try again.
    Ended,
}

/// Follows the device's frames until the panel drops them, preferring shared memory.
pub async fn run(base: Url, token: String, device: String, target: Arc<Target>, frames: Frames) {
    let client = t3_client::http::client();
    loop {
        if frames.is_closed() {
            return;
        }
        match read_local(&client, &base, &token, &device, &target, &frames).await {
            Local::Ended => {
                tokio::time::sleep(Duration::from_millis(500)).await;
                continue;
            }
            Local::Unavailable => {}
        }
        if !read_remote(&client, &base, &token, &device, &target, &frames).await {
            return;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

async fn read_local(
    client: &reqwest::Client,
    base: &Url,
    token: &str,
    device: &str,
    target: &Arc<Target>,
    frames: &Frames,
) -> Local {
    let Ok(mut url) = base.join(&format!(
        "{}/t3/api/local-frames",
        crate::device_stream::HUB
    )) else {
        return Local::Unavailable;
    };
    url.query_pairs_mut().append_pair("device", device);
    let mut response = match client.get(url).bearer_auth(token).send().await {
        Ok(response) if response.status().is_success() => response,
        _ => return Local::Unavailable,
    };
    let mut first = Vec::new();
    while !first.contains(&b'\n') {
        match response.chunk().await {
            Ok(Some(chunk)) => first.extend_from_slice(&chunk),
            _ => return Local::Unavailable,
        }
    }
    let line = first.split(|b| *b == b'\n').next().unwrap_or_default();
    let proof = serde_json::from_slice::<Value>(line)
        .ok()
        .and_then(|v| v.get("proof")?.as_str().map(str::to_owned));
    // Only a process on the server's machine can read the file it names.
    let Some(ring) = proof.and_then(|path| std::fs::read_to_string(path).ok()) else {
        return Local::Unavailable;
    };
    let stop = Arc::new(AtomicBool::new(false));
    let _stop = StopOnDrop(stop.clone());
    {
        let (target, frames, stop) = (target.clone(), frames.clone(), stop.clone());
        let spawned = std::thread::Builder::new()
            .name("t3-device-frames".into())
            .spawn(move || read_ring(ring.into(), &target, &frames, &stop));
        if spawned.is_err() {
            return Local::Unavailable;
        }
    }
    // The ring stays published while this response is open.
    while let Ok(Some(_)) = response.chunk().await {}
    Local::Ended
}

/// Copies each new frame out of the ring and scales it to the drawn size, also re-scaling the
/// current frame when that size changes. Sleeps a couple of milliseconds between looks while the
/// screen moves and longer once it is still.
fn read_ring(path: std::path::PathBuf, target: &Target, frames: &Frames, stop: &AtomicBool) {
    let mut ring: Option<FrameRing> = None;
    let mut seen = 0;
    let mut checked = Instant::now() - Duration::from_secs(10);
    let mut last_frame = Instant::now() - Duration::from_secs(10);
    let mut current: Option<LiveFrame> = None;
    let mut published_ns = 0;
    let mut drawn = u64::MAX;
    let mut scaler = Scaler::default();
    let trace = std::env::var_os("T3_DEVICE_TRACE").is_some();
    while !stop.load(Ordering::Relaxed) && !frames.is_closed() {
        if checked.elapsed() >= Duration::from_secs(1) {
            checked = Instant::now();
            if ring.as_mut().is_none_or(|r| r.replaced(&path)) {
                ring = FrameRing::open(&path);
                seen = 0;
            }
            if let Some(ring) = &ring {
                ring.want_frames();
            }
        }
        let mut fresh = false;
        if let Some(open) = &ring
            && open.has_new(seen)
        {
            // Handing the old frame back first lets the ring reuse its buffer.
            current = None;
            match open.latest_timed(seen) {
                Ok(Some((seq, published, frame))) => {
                    published_ns = published;
                    seen = seq;
                    current = Some(frame);
                    fresh = true;
                    last_frame = Instant::now();
                }
                Ok(None) => {}
                Err(_) => ring = None,
            }
        }
        let want = target.get();
        if let Some(LiveFrame::Raw {
            width,
            height,
            stride,
            format,
            data,
        }) = &current
            && (fresh || want != drawn)
        {
            drawn = want;
            let started = Instant::now();
            let view = View {
                width: *width,
                height: *height,
                stride: *stride,
                format: *format,
                data,
            };
            if let Some(mut frame) = fitted(view, want, &mut scaler) {
                frame.published_ns = published_ns;
                if trace {
                    let size = frame.image.size(0);
                    eprintln!(
                        "[device-trace] seq={seen} ring->image {:.2}ms {}x{} -> {}x{}",
                        started.elapsed().as_secs_f64() * 1000.0,
                        width,
                        height,
                        size.width.0,
                        size.height.0
                    );
                }
                frames.send_replace(Some(Ok(frame)));
            }
        }
        std::thread::sleep(t3_devices::ring_poll_interval(last_frame));
    }
}

/// Reads the AVCC stream as JPEG seeds no larger than the drawn size, until it drops or the
/// drawn size changes enough to ask again. Returns false once the panel is gone.
async fn read_remote(
    client: &reqwest::Client,
    base: &Url,
    token: &str,
    device: &str,
    target: &Arc<Target>,
    frames: &Frames,
) -> bool {
    let path = format!(
        "{}/serve-sim/helper/{}/stream.avcc",
        crate::device_stream::HUB,
        crate::device_stream::url_escape(device)
    );
    let Ok(mut url) = base.join(&path) else {
        frames.send_replace(Some(Err("invalid server URL".into())));
        return false;
    };
    let asked = target.get();
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("codec", "jpeg");
        if let Some((w, h)) = Target::size(asked) {
            query
                .append_pair("maxWidth", &w.to_string())
                .append_pair("maxHeight", &h.to_string());
        }
    }
    let mut response = match client.get(url).bearer_auth(token).send().await {
        Ok(response) if response.status().is_success() => response,
        Ok(response) => {
            let status = response.status();
            let body: Value = response.json().await.unwrap_or(Value::Null);
            let message = body
                .get("error")
                .and_then(Value::as_str)
                .map_or_else(|| format!("Stream failed (HTTP {status})."), str::to_owned);
            frames.send_replace(Some(Err(message)));
            tokio::time::sleep(Duration::from_secs(2)).await;
            return !frames.is_closed();
        }
        Err(error) => {
            frames.send_replace(Some(Err(format!("Stream failed: {error}"))));
            tokio::time::sleep(Duration::from_secs(2)).await;
            return !frames.is_closed();
        }
    };
    let mut buffer: Vec<u8> = Vec::new();
    let mut scaler = Scaler::default();
    loop {
        let chunk = tokio::select! {
            chunk = response.chunk() => chunk,
            () = tokio::time::sleep(Duration::from_millis(300)) => {
                if frames.is_closed() {
                    return false;
                }
                // A new drawn size asks the server for frames that size.
                if target.get() != asked {
                    return true;
                }
                continue;
            }
        };
        let Ok(Some(chunk)) = chunk else {
            return !frames.is_closed();
        };
        buffer.extend_from_slice(&chunk);
        let mut offset = 0;
        let mut newest: Option<(usize, usize)> = None;
        while buffer.len() - offset >= 4 {
            let len =
                u32::from_be_bytes(buffer[offset..offset + 4].try_into().expect("4")) as usize;
            if buffer.len() - offset - 4 < len {
                break;
            }
            if len >= 1 && buffer[offset + 4] == 4 {
                newest = Some((offset + 5, offset + 4 + len));
            }
            offset += 4 + len;
        }
        // Only the newest whole frame in this read is worth decoding.
        if let Some((start, end)) = newest {
            let jpeg = buffer[start..end].to_vec();
            let want = target.get();
            if let Some(frame) = decode_jpeg(&jpeg, want, &mut scaler) {
                frames.send_replace(Some(Ok(frame)));
            }
        }
        buffer.drain(..offset);
        if frames.is_closed() {
            return false;
        }
    }
}

fn decode_jpeg(jpeg: &[u8], target: u64, scaler: &mut Scaler) -> Option<VideoFrame> {
    let rgb = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .ok()?
        .into_rgb8();
    let (width, height) = rgb.dimensions();
    let view = View {
        width,
        height,
        stride: width * 3,
        format: PixelFormat::Rgb,
        data: rgb.as_raw(),
    };
    fitted(view, target, scaler)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_frames_to_the_drawn_size_without_upscaling() {
        let data = vec![200u8; 8 * 4 * 3];
        let view = View {
            width: 8,
            height: 4,
            stride: 24,
            format: PixelFormat::Rgb,
            data: &data,
        };
        let mut scaler = Scaler::default();
        let target = Target::default();
        let size = |t: &Target| {
            let frame = fitted(view, t.get(), &mut Scaler::default()).unwrap();
            let s = frame.image.size(0);
            (s.width.0, s.height.0)
        };
        assert_eq!(size(&target), (8, 4));
        target.set(4, 4);
        assert_eq!(size(&target), (4, 2));
        target.set(100, 100);
        assert_eq!(size(&target), (8, 4));
        assert!(fitted(view, 0, &mut scaler).is_some());
    }
}
