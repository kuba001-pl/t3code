//! Pictures, as straight BGRA pixels: what GPUI's images hold.

use std::io::Cursor;

use heifer::Options;
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::metadata::Orientation;
use image::{AnimationDecoder, DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits};

use crate::binary::{le16, le32};
use crate::protocol::{Failure, Reply, Request};
use crate::{Answer, Document, Opened, svg};

/// `IMAGE_MAX_PIXELS`; a browser's own formats may be larger and are shown scaled down.
const MAX_PIXELS: u64 = 32_000_000;
/// The longest side a texture may have on every GPU.
const MAX_SIDE: u32 = 8192;
/// All frames of an animation together; a longer one stays on its first frame.
const MAX_FRAMES_BYTES: u64 = 256 * 1024 * 1024;

struct Shown;

impl Document for Shown {
    fn answer(&mut self, _: Request) -> Answer {
        Err(Failure::PreviewFailed)
    }
}

pub fn open(name: &str, bytes: Vec<u8>, fonts: &'static [&'static [u8]]) -> Opened {
    let format = image::guess_format(&bytes).ok();
    if format.is_none() && (is_svg(name) || looks_like_svg(&bytes)) {
        return svg::open(&bytes, fonts);
    }
    let (picture, pixels) = decode(&bytes, format)?;
    Ok((Box::new(Shown), picture, pixels))
}

fn is_svg(name: &str) -> bool {
    name.to_ascii_lowercase().ends_with(".svg")
}

fn looks_like_svg(bytes: &[u8]) -> bool {
    let start = String::from_utf8_lossy(&bytes[..bytes.len().min(1024)]);
    let start = start.trim_start_matches('\u{feff}').trim_start();
    start.starts_with("<svg") || (start.starts_with("<?xml") && start.contains("<svg"))
}

/// `ftyp`, the first box of every HEIF and AVIF file.
fn is_heif(bytes: &[u8]) -> bool {
    bytes.get(4..8) == Some(b"ftyp")
}

fn decode(bytes: &[u8], format: Option<ImageFormat>) -> Answer {
    if is_heif(bytes) {
        return heif(bytes);
    }
    let format = format.ok_or(Failure::ImageDecodeFailed)?;
    match format {
        ImageFormat::Gif => {
            let decoder = GifDecoder::new(Cursor::new(bytes)).map_err(damaged)?;
            if let Some(animation) = animation(decoder) {
                return Ok(animation);
            }
        }
        ImageFormat::WebP => {
            let decoder = WebPDecoder::new(Cursor::new(bytes)).map_err(damaged)?;
            if decoder.has_animation()
                && let Some(animation) = animation(decoder)
            {
                return Ok(animation);
            }
        }
        ImageFormat::Ico => {
            if let Some(png) = icon_png(bytes) {
                return decode(png, Some(ImageFormat::Png));
            }
        }
        _ => {}
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), format);
    reader.limits(Limits::no_limits());
    let mut decoder = reader.into_decoder().map_err(damaged)?;
    let (width, height) = decoder.dimensions();
    let tiff = format == ImageFormat::Tiff;
    if tiff && (over_pixels(width, height) || width.max(height) > 16_384) {
        return Err(Failure::ImageTooLarge);
    }
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut picture = DynamicImage::from_decoder(decoder).map_err(damaged)?;
    picture.apply_orientation(orientation);
    Ok(still(picture))
}

/// The largest picture of an icon file where that is a PNG. `image` takes only those with an
/// alpha channel; a browser takes all.
fn icon_png(bytes: &[u8]) -> Option<&[u8]> {
    let count = usize::from(le16(bytes, 4)?);
    let entry = (0..count)
        .filter_map(|index| bytes.get(6 + index * 16..)?.first_chunk::<16>())
        .max_by_key(|entry| match entry[0] {
            0 => 256,
            width => u32::from(width),
        })?;
    let (size, start) = (le32(entry, 8)? as usize, le32(entry, 12)? as usize);
    let picture = bytes.get(start..start.checked_add(size)?)?;
    picture.starts_with(b"\x89PNG\r\n").then_some(picture)
}

fn damaged(_: image::ImageError) -> Failure {
    Failure::ImageDecodeFailed
}

fn over_pixels(width: u32, height: u32) -> bool {
    u64::from(width) * u64::from(height) > MAX_PIXELS
}

/// The size a picture is shown at: its own, unless that is more than a texture holds.
pub fn fitted(width: u32, height: u32) -> (u32, u32) {
    let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let scale = (MAX_PIXELS as f64 / (w * h))
        .sqrt()
        .min(f64::from(MAX_SIDE) / w.max(h))
        .min(1.);
    (((w * scale) as u32).max(1), ((h * scale) as u32).max(1))
}

fn still(picture: DynamicImage) -> (Reply, Vec<u8>) {
    let natural = [picture.width(), picture.height()];
    let (width, height) = fitted(natural[0], natural[1]);
    let picture = if [width, height] == natural {
        picture
    } else {
        picture.thumbnail_exact(width, height)
    };
    let mut pixels = picture.into_rgba8().into_raw();
    swap_red_blue(&mut pixels);
    let reply = Reply::Picture {
        width,
        height,
        natural,
        delays: Vec::new(),
    };
    (reply, pixels)
}

pub fn swap_red_blue(pixels: &mut [u8]) {
    for pixel in pixels.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
}

fn animation<'a>(decoder: impl AnimationDecoder<'a> + ImageDecoder) -> Option<(Reply, Vec<u8>)> {
    let (width, height) = decoder.dimensions();
    let size = u64::from(width) * u64::from(height) * 4;
    if fitted(width, height) != (width, height) {
        return None;
    }
    let mut delays = Vec::new();
    let mut pixels = Vec::new();
    for frame in decoder.into_frames() {
        // A file cut short plays as far as it goes, as in a browser.
        let Ok(frame) = frame else { break };
        if (delays.len() as u64 + 1) * size > MAX_FRAMES_BYTES {
            pixels.truncate(size as usize);
            delays.truncate(1);
            break;
        }
        let (numerator, denominator) = frame.delay().numer_denom_ms();
        // Browsers show a frame with no time, or almost none, for 100 ms.
        let delay = numerator / denominator.max(1);
        delays.push(if delay <= 10 { 100 } else { delay });
        pixels.extend_from_slice(frame.buffer().as_raw());
    }
    match delays.len() {
        0 => return None,
        1 => delays.clear(),
        _ => {}
    }
    swap_red_blue(&mut pixels);
    let reply = Reply::Picture {
        width,
        height,
        natural: [width, height],
        delays,
    };
    Some((reply, pixels))
}

fn heif(bytes: &[u8]) -> Answer {
    let info = heifer::read_info(bytes).map_err(|_| Failure::ImageDecodeFailed)?;
    if over_pixels(info.width, info.height) || info.width.max(info.height) > 16_384 {
        return Err(Failure::ImageTooLarge);
    }
    let options = Options::new().with_max_pixels(MAX_PIXELS);
    let picture =
        heifer::decode_srgb_rgba8(bytes, &options).map_err(|_| Failure::ImageDecodeFailed)?;
    let picture = image::RgbaImage::from_raw(picture.width, picture.height, picture.data)
        .ok_or(Failure::ImageDecodeFailed)?;
    Ok(still(DynamicImage::ImageRgba8(picture)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_icon_of_pictures_without_alpha_shows_its_largest() {
        let png = |side: u32| {
            let mut png = Vec::new();
            let picture = image::RgbImage::from_pixel(side, side, image::Rgb([10, 20, 30]));
            let written = picture.write_to(&mut Cursor::new(&mut png), ImageFormat::Png);
            written.expect("a PNG");
            png
        };
        let pictures = [png(16), png(48)];
        let mut icon = vec![0, 0, 1, 0, 2, 0];
        let mut start = 6 + 16 * pictures.len() as u32;
        for (picture, side) in pictures.iter().zip([16, 48]) {
            icon.extend([side, side, 0, 0, 1, 0, 24, 0]);
            icon.extend((picture.len() as u32).to_le_bytes());
            icon.extend(start.to_le_bytes());
            start += picture.len() as u32;
        }
        icon.extend(pictures.concat());
        let (_, reply, pixels) = open("app.ico", icon, &[]).expect("a picture");
        assert!(matches!(reply, Reply::Picture { width: 48, .. }));
        assert_eq!(pixels[..4], [30, 20, 10, 255]);
    }
}
