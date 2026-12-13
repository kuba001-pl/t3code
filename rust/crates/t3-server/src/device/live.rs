//! One live view per watched device: frames from the backend's source, encoded once as JPEG and
//! shared by every viewer. It exists only while a viewer holds it; dropping the last one stops
//! the source, so an unwatched device costs nothing.

use std::sync::Arc;

use t3_devices::{DeviceBackend, PixelFormat};
use tokio::sync::watch;
use tokio::task::AbortHandle;

/// Frames are scaled down by a whole factor to fit this, which keeps a phone sharp in a panel.
pub const MAX_SIDE: u32 = 1400;
const JPEG_QUALITY: u8 = 78;

#[derive(Debug)]
pub struct LiveFrame {
    pub jpeg: Vec<u8>,
    /// The device's screen in its own pixels (what input coordinates map onto).
    pub screen_width: u32,
    pub screen_height: u32,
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
                let encoded = match next {
                    Ok(frame) => tokio::task::spawn_blocking(move || encode(frame))
                        .await
                        .unwrap_or_else(|_| Err("frame encoder panicked".into())),
                    Err(error) => Err(error.to_string()),
                };
                match encoded {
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

/// Scales by a whole factor (box filter) and encodes as JPEG. The source size is kept, since
/// emulators may already have scaled; `screen_*` is then corrected by the caller's screen size.
fn encode(frame: t3_devices::LiveFrame) -> Result<LiveFrame, String> {
    let (width, height, stride, format, data) = match frame {
        t3_devices::LiveFrame::Raw {
            width,
            height,
            stride,
            format,
            data,
        } => (width, height, stride, format, data),
        t3_devices::LiveFrame::Png(png) => {
            let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
                .map_err(|e| format!("screenshot: {e}"))?
                .into_rgb8();
            let (width, height) = image.dimensions();
            (
                width,
                height,
                width * 3,
                PixelFormat::Rgb,
                image.into_raw().into(),
            )
        }
    };
    let jpeg = scale_and_encode(width, height, stride, format, &data)?;
    Ok(LiveFrame {
        jpeg,
        screen_width: width,
        screen_height: height,
    })
}

pub fn scale_and_encode(
    width: u32,
    height: u32,
    stride: u32,
    format: PixelFormat,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let factor = width.max(height).div_ceil(MAX_SIDE).max(1);
    let (out_w, out_h) = (width / factor, height / factor);
    let bpp = match format {
        PixelFormat::Bgra => 4,
        PixelFormat::Rgb => 3,
    };
    // A stride narrower than a row would read into the next row and past the end on the last.
    if (stride as usize) < (width as usize) * bpp as usize
        || (stride as usize) * (height as usize) > data.len()
        || out_w == 0
        || out_h == 0
    {
        return Err("frame is smaller than its header says".into());
    }
    let (r, b) = match format {
        PixelFormat::Bgra => (2, 0),
        PixelFormat::Rgb => (0, 2),
    };
    let mut rgb = Vec::with_capacity((out_w * out_h * 3) as usize);
    let area = factor * factor;
    for oy in 0..out_h {
        for ox in 0..out_w {
            let mut sum = [0u32; 3];
            for dy in 0..factor {
                let row = ((oy * factor + dy) * stride) as usize;
                for dx in 0..factor {
                    let px = row + ((ox * factor + dx) * bpp) as usize;
                    sum[0] += u32::from(data[px + r]);
                    sum[1] += u32::from(data[px + 1]);
                    sum[2] += u32::from(data[px + b]);
                }
            }
            rgb.extend(sum.map(|s| (s / area) as u8));
        }
    }
    let mut jpeg = Vec::with_capacity(rgb.len() / 8);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, JPEG_QUALITY)
        .encode(&rgb, out_w, out_h, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("jpeg: {e}"))?;
    Ok(jpeg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_bgra_to_fit_and_encodes_jpeg() {
        // 2800 x 4 BGRA with padding: halves to 1400 x 2.
        let (width, height, stride) = (2800u32, 4u32, 2800 * 4 + 64);
        let mut data = vec![0u8; (stride * height) as usize];
        for px in data.chunks_mut(4) {
            px.copy_from_slice(&[255, 0, 0, 255]); // blue in BGRA
        }
        let jpeg = scale_and_encode(width, height, stride, PixelFormat::Bgra, &data).unwrap();
        let decoded = image::load_from_memory(&jpeg).unwrap().into_rgb8();
        assert_eq!(decoded.dimensions(), (1400, 2));
        let pixel = decoded.get_pixel(10, 1);
        assert!(pixel[2] > 200 && pixel[0] < 60, "{pixel:?}");
    }

    #[test]
    fn refuses_frames_whose_stride_is_narrower_than_a_row() {
        let data = vec![0u8; 16 * 4];
        assert!(scale_and_encode(16, 4, 16, PixelFormat::Bgra, &data).is_err());
        assert!(scale_and_encode(4, 4, 16, PixelFormat::Bgra, &data).is_ok());
    }
}
