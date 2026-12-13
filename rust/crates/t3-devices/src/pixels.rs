//! Turning a device frame into what a viewer paints: packed BGRA at exactly the size it is drawn.
//!
//! Downscaling uses a SIMD convolution (Catmull-Rom), so text stays sharp at any size; a frame is
//! never scaled up, since that would only blur it twice.

use fast_image_resize as fr;

use crate::live::PixelFormat;

/// A borrowed frame: rows of `stride` bytes.
#[derive(Clone, Copy, Debug)]
pub struct View<'a> {
    pub width: u32,
    pub height: u32,
    pub stride: u32,
    pub format: PixelFormat,
    pub data: &'a [u8],
}

impl View<'_> {
    fn bpp(&self) -> u32 {
        match self.format {
            PixelFormat::Bgra => 4,
            PixelFormat::Rgb => 3,
        }
    }

    fn valid(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.stride >= self.width * self.bpp()
            && self.data.len() >= self.stride as usize * self.height as usize
    }
}

/// The largest size with the source's aspect ratio that fits `max` (each side at least 1), and
/// never larger than the source.
pub fn fit_size(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    if width == 0 || height == 0 || (width <= max_width && height <= max_height) {
        return (width, height);
    }
    let scale =
        (f64::from(max_width) / f64::from(width)).min(f64::from(max_height) / f64::from(height));
    (
        ((f64::from(width) * scale).round() as u32).clamp(1, width),
        ((f64::from(height) * scale).round() as u32).clamp(1, height),
    )
}

/// The threads frames are scaled on. Rayon's global pool would put every core to work, and its
/// idle threads spin between jobs: at 60 frames a second that alone kept more than a core busy.
fn pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(3)
            .thread_name(|i| format!("t3-scale-{i}"))
            .build()
            .expect("frame scaling threads")
    })
}

/// Reuses its scratch buffers between frames.
#[derive(Default)]
pub struct Scaler {
    resizer: fr::Resizer,
    packed: Vec<u8>,
}

impl Scaler {
    /// `view` as packed BGRA (alpha opaque) of `width` x `height`, which must not exceed the
    /// source. `None` when the frame is malformed.
    pub fn bgra(&mut self, view: View<'_>, width: u32, height: u32) -> Option<Vec<u8>> {
        if !view.valid() || width == 0 || height == 0 {
            return None;
        }
        let (width, height) = (width.min(view.width), height.min(view.height));
        let bpp = view.bpp();
        if (width, height) == (view.width, view.height) {
            return Some(match view.format {
                PixelFormat::Bgra => pack_rows(view),
                PixelFormat::Rgb => rgb_to_bgra(view),
            });
        }
        // Rows padded to a whole number of pixels are read as a wider image, cropped back.
        let (source, columns): (&[u8], u32) = if view.stride.is_multiple_of(bpp) {
            (view.data, view.stride / bpp)
        } else {
            self.packed = pack_rows_into(view, std::mem::take(&mut self.packed));
            (&self.packed, view.width)
        };
        let pixel = match view.format {
            PixelFormat::Bgra => fr::PixelType::U8x4,
            PixelFormat::Rgb => fr::PixelType::U8x3,
        };
        let rows = (columns * bpp) as usize * view.height as usize;
        let src = fr::images::ImageRef::new(columns, view.height, &source[..rows], pixel).ok()?;
        let mut dst = fr::images::Image::new(width, height, pixel);
        let options = fr::ResizeOptions::new()
            .resize_alg(fr::ResizeAlg::Convolution(fr::FilterType::CatmullRom))
            .use_alpha(false)
            .crop(0.0, 0.0, f64::from(view.width), f64::from(view.height));
        let resizer = &mut self.resizer;
        pool()
            .install(|| resizer.resize(&src, &mut dst, &options))
            .ok()?;
        let out = dst.into_vec();
        Some(match view.format {
            PixelFormat::Bgra => out,
            PixelFormat::Rgb => rgb_to_bgra(View {
                width,
                height,
                stride: width * 3,
                format: PixelFormat::Rgb,
                data: &out,
            }),
        })
    }
}

fn pack_rows(view: View<'_>) -> Vec<u8> {
    pack_rows_into(view, Vec::new())
}

fn pack_rows_into(view: View<'_>, mut out: Vec<u8>) -> Vec<u8> {
    let row = (view.width * view.bpp()) as usize;
    out.clear();
    if view.stride as usize == row {
        out.extend_from_slice(&view.data[..row * view.height as usize]);
        return out;
    }
    out.reserve(row * view.height as usize);
    for line in view
        .data
        .chunks(view.stride as usize)
        .take(view.height as usize)
    {
        out.extend_from_slice(&line[..row]);
    }
    out
}

fn rgb_to_bgra(view: View<'_>) -> Vec<u8> {
    let row = (view.width * 3) as usize;
    let mut out = Vec::with_capacity(view.width as usize * view.height as usize * 4);
    for line in view
        .data
        .chunks(view.stride as usize)
        .take(view.height as usize)
    {
        for px in line[..row].as_chunks::<3>().0 {
            out.extend_from_slice(&[px[2], px[1], px[0], 255]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fits_without_upscaling() {
        assert_eq!(fit_size(1206, 2622, 4000, 4000), (1206, 2622));
        assert_eq!(fit_size(1206, 2622, 603, 2000), (603, 1311));
        assert_eq!(fit_size(1206, 2622, 2000, 1311), (603, 1311));
    }

    #[test]
    fn crops_padded_rows_and_scales_down() {
        // 8 x 2 BGRA, rows padded to 10 pixels; a blue left half and a red right half.
        let (width, height, stride) = (8u32, 2u32, 40u32);
        let mut data = vec![0u8; (stride * height) as usize];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let px = if x < 4 {
                    [255, 0, 0, 255]
                } else {
                    [0, 0, 255, 255]
                };
                data[y * stride as usize + x * 4..][..4].copy_from_slice(&px);
            }
        }
        let view = View {
            width,
            height,
            stride,
            format: PixelFormat::Bgra,
            data: &data,
        };
        let mut scaler = Scaler::default();
        let same = scaler.bgra(view, 8, 2).unwrap();
        assert_eq!(same.len(), 8 * 2 * 4);
        assert_eq!(&same[28..32], &[0, 0, 255, 255]);
        let half = scaler.bgra(view, 4, 1).unwrap();
        assert_eq!(half.len(), 4 * 4);
        assert!(half[0] > 200 && half[2] < 60, "{half:?}");
        assert!(half[14] > 200 && half[12] < 60, "{half:?}");
        assert_eq!(half[3], 255);
    }

    #[test]
    fn converts_rgb_to_opaque_bgra() {
        let data = [10u8, 20, 30, 40, 50, 60];
        let view = View {
            width: 2,
            height: 1,
            stride: 6,
            format: PixelFormat::Rgb,
            data: &data,
        };
        let out = Scaler::default().bgra(view, 2, 1).unwrap();
        assert_eq!(out, vec![30, 20, 10, 255, 60, 50, 40, 255]);
    }
}
