//! One live view per watched device: the backend's frames at the device's own resolution, shared
//! by every viewer, each of which encodes them the way its transport needs (H.264, JPEG, or a
//! shared-memory ring for a viewer on this machine). It exists only while a viewer holds it;
//! dropping the last one stops the source, so an unwatched device costs nothing.

use std::sync::{Arc, OnceLock};

use t3_devices::pixels::{Scaler, View};
use t3_devices::{DeviceBackend, PixelFormat};
use tokio::sync::watch;
use tokio::task::AbortHandle;

/// Sources that can scale (the emulator's gRPC stream) are asked for their native size.
pub const MAX_SIDE: u32 = 0;
/// JPEG quality for viewers without a video decoder: high enough that text shows no artifacts.
const JPEG_QUALITY: u8 = 92;

/// A frame at the device's resolution.
pub struct LiveFrame {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub data: t3_devices::live::FrameData,
    /// The native-size JPEG, made once by the first viewer that needs it.
    jpeg: OnceLock<Result<Vec<u8>, String>>,
}

impl std::fmt::Debug for LiveFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "LiveFrame({}x{})", self.width, self.height)
    }
}

impl LiveFrame {
    pub fn new(
        width: u32,
        height: u32,
        stride: u32,
        format: PixelFormat,
        data: t3_devices::live::FrameData,
    ) -> Self {
        Self {
            width,
            height,
            stride,
            format,
            data,
            jpeg: OnceLock::new(),
        }
    }

    pub fn view(&self) -> View<'_> {
        View {
            width: self.width,
            height: self.height,
            stride: self.stride,
            format: self.format,
            data: &self.data,
        }
    }

    /// The frame as a JPEG at its own size. Blocking: call off the async runtime.
    pub fn jpeg(&self) -> Result<&[u8], String> {
        self.jpeg
            .get_or_init(|| jpeg(self.view(), self.width, self.height, &mut Scaler::default()))
            .as_ref()
            .map(Vec::as_slice)
            .map_err(Clone::clone)
    }
}

/// `view` scaled to fit `max_width` x `max_height` (never up) and encoded as JPEG.
pub fn jpeg(
    view: View<'_>,
    max_width: u32,
    max_height: u32,
    scaler: &mut Scaler,
) -> Result<Vec<u8>, String> {
    let (width, height) =
        t3_devices::pixels::fit_size(view.width, view.height, max_width, max_height);
    let bgra = scaler
        .bgra(view, width, height)
        .ok_or("frame is smaller than its header says")?;
    let (w, h) = (
        u16::try_from(width).map_err(|_| "frame too wide")?,
        u16::try_from(height).map_err(|_| "frame too tall")?,
    );
    let mut out = Vec::with_capacity(bgra.len() / 10);
    jpeg_encoder::Encoder::new(&mut out, JPEG_QUALITY)
        .encode(&bgra, w, h, jpeg_encoder::ColorType::Bgra)
        .map_err(|e| format!("jpeg: {e}"))?;
    Ok(out)
}

#[derive(Clone, Debug, Default)]
pub struct LiveState {
    pub frame: Option<Arc<LiveFrame>>,
    /// The source failed; viewers show it and may reconnect.
    pub error: Option<String>,
}

pub struct LiveHub {
    state: watch::Receiver<LiveState>,
    task: AbortHandle,
}

impl Drop for LiveHub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LiveHub {
    pub fn start(backend: Arc<dyn DeviceBackend>, device: String) -> Arc<Self> {
        let (tx, state) = watch::channel(LiveState::default());
        let task = tokio::spawn(async move {
            let mut frames = match backend.live(&device, MAX_SIDE).await {
                Ok(frames) => frames,
                Err(error) => {
                    tx.send_replace(LiveState {
                        frame: None,
                        error: Some(error.to_string()),
                    });
                    return;
                }
            };
            while let Some(next) = frames.recv().await {
                let frame = match next {
                    Ok(t3_devices::LiveFrame::Png(png)) => {
                        tokio::task::spawn_blocking(move || decode_png(&png))
                            .await
                            .unwrap_or_else(|_| Err("screenshot decoder panicked".into()))
                    }
                    Ok(t3_devices::LiveFrame::Raw {
                        width,
                        height,
                        stride,
                        format,
                        data,
                    }) => Ok(LiveFrame {
                        width,
                        height,
                        stride,
                        format,
                        data,
                        jpeg: OnceLock::new(),
                    }),
                    Err(error) => Err(error.to_string()),
                };
                match frame {
                    Ok(frame) => {
                        tx.send_replace(LiveState {
                            frame: Some(Arc::new(frame)),
                            error: None,
                        });
                    }
                    Err(error) => {
                        tx.send_modify(|state| state.error = Some(error));
                        return;
                    }
                }
            }
        });
        Arc::new(Self {
            state,
            task: task.abort_handle(),
        })
    }

    pub fn state(&self) -> watch::Receiver<LiveState> {
        self.state.clone()
    }
}

fn decode_png(png: &[u8]) -> Result<LiveFrame, String> {
    let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .map_err(|e| format!("screenshot: {e}"))?
        .into_rgb8();
    let (width, height) = image.dimensions();
    Ok(LiveFrame {
        width,
        height,
        stride: width * 3,
        format: PixelFormat::Rgb,
        data: image.into_raw().into(),
        jpeg: OnceLock::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_padded_bgra_as_jpeg_at_the_size_asked() {
        let (width, height, stride) = (64u32, 8u32, 64 * 4 + 16);
        let mut data = vec![0u8; (stride * height) as usize];
        for px in data.chunks_mut(4) {
            px.copy_from_slice(&[255, 0, 0, 255]); // blue in BGRA
        }
        let view = View {
            width,
            height,
            stride,
            format: PixelFormat::Bgra,
            data: &data,
        };
        let full = jpeg(view, 4096, 4096, &mut Scaler::default()).unwrap();
        assert_eq!(
            image::load_from_memory(&full)
                .unwrap()
                .into_rgb8()
                .dimensions(),
            (64, 8)
        );
        let half = jpeg(view, 32, 32, &mut Scaler::default()).unwrap();
        let decoded = image::load_from_memory(&half).unwrap().into_rgb8();
        assert_eq!(decoded.dimensions(), (32, 4));
        let pixel = decoded.get_pixel(10, 1);
        assert!(pixel[2] > 200 && pixel[0] < 60, "{pixel:?}");
    }
}
