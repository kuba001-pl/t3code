//! File-type classification for previews and uploads: `@t3tools/shared` `filePreview`,
//! `mediaPreview`, `video`, `image`, `projectFavicon` and `imageDimensions`, `imageMime.ts`, and
//! Effect's `Mime.getType` / `Mime.getExtension`.

use super::mime_db::{EXTENSION_TO_TYPE, TYPE_TO_EXTENSION};

const IMAGE_PREVIEW_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".ico", ".heic", ".heif", ".jfif", ".jpeg", ".jpg", ".png", ".svg",
    ".tif", ".tiff", ".webp",
];

const GENERIC_MIME_TYPES: &[&str] = &[
    "application/octet-stream",
    "binary/octet-stream",
    "application/unknown",
    "video/mp2t",
    "video/vnd.dlna.mpeg-tts",
];

const OFFICE_KINDS: &[(&str, &str)] = &[
    (
        "docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (
        "xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (
        "pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    ("odt", "application/vnd.oasis.opendocument.text"),
    ("ods", "application/vnd.oasis.opendocument.spreadsheet"),
    ("odp", "application/vnd.oasis.opendocument.presentation"),
    ("rtf", "application/rtf"),
    ("epub", "application/epub+zip"),
    ("ipynb", "application/x-ipynb+json"),
];

fn image_mime(extension: &str) -> Option<&'static str> {
    Some(match extension {
        ".avif" => "image/avif",
        ".bmp" => "image/bmp",
        ".heic" => "image/heic",
        ".heif" => "image/heif",
        ".gif" => "image/gif",
        ".ico" => "image/x-icon",
        ".jfif" | ".jpeg" | ".jpg" => "image/jpeg",
        ".png" => "image/png",
        ".svg" => "image/svg+xml",
        ".tif" | ".tiff" => "image/tiff",
        ".webp" => "image/webp",
        _ => return None,
    })
}

fn video_mime(extension_without_dot: &str) -> Option<&'static str> {
    Some(match extension_without_dot {
        "avi" => "video/x-msvideo",
        "m4v" | "mp4" => "video/mp4",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "ogv" => "video/ogg",
        "webm" => "video/webm",
        _ => return None,
    })
}

fn audio_mime(extension: &str) -> Option<&'static str> {
    Some(match extension {
        ".mp3" => "audio/mpeg",
        ".wav" => "audio/wav",
        ".ogg" | ".oga" | ".opus" => "audio/ogg",
        ".flac" => "audio/flac",
        ".aac" => "audio/aac",
        ".m4a" => "audio/mp4",
        ".aiff" => "audio/aiff",
        ".webm-audio" | ".weba" => "audio/webm",
        _ => return None,
    })
}

fn binary_mime(extension: &str) -> Option<&'static str> {
    Some(match extension {
        ".zip" => "application/zip",
        ".jar" => "application/java-archive",
        ".tar" => "application/x-tar",
        ".gz" | ".tgz" => "application/gzip",
        ".dmg" => "application/x-apple-diskimage",
        ".sqlite" | ".sqlite3" | ".db" => "application/vnd.sqlite3",
        _ => return None,
    })
}

/// `/^\.[a-z0-9<extra>]+$/i`.
fn is_extension(value: &str, allow_dash: bool) -> bool {
    value.len() > 1
        && value.starts_with('.')
        && value[1..]
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || (allow_dash && b == b'-'))
}

/// JS `name.slice(name.lastIndexOf("."))`: the whole name's last char when there is no dot.
fn js_slice_from_last_dot(name: &str) -> &str {
    match name.rfind('.') {
        Some(index) => &name[index..],
        None => name
            .char_indices()
            .last()
            .map_or("", |(index, _)| &name[index..]),
    }
}

/// `videoMimeType({ name, mimeType: "" })`.
fn video_mime_for_name(name: &str) -> Option<&'static str> {
    let index = name.rfind('.')?;
    video_mime(&name[index + 1..].to_lowercase())
}

/// `mediaMimeTypeFromExtension`.
pub fn media_mime_type_from_extension(extension: &str) -> Option<&'static str> {
    if !is_extension(extension, false) {
        return None;
    }
    image_mime(&extension.to_lowercase())
        .or_else(|| video_mime_for_name(&format!("media{extension}")))
}

/// `audioMimeTypeFromExtension`.
pub fn audio_mime_type_from_extension(extension: &str) -> Option<&'static str> {
    if !is_extension(extension, true) {
        return None;
    }
    audio_mime(&extension.to_lowercase())
}

/// `hostPreviewMimeTypeFromExtension`.
pub fn host_preview_mime_type_from_extension(extension: &str) -> Option<&'static str> {
    if !is_extension(extension, true) {
        return None;
    }
    let lower = extension.to_lowercase();
    media_mime_type_from_extension(extension)
        .or_else(|| audio_mime_type_from_extension(extension))
        .or(match lower.as_str() {
            ".htm" | ".html" => Some("text/html"),
            ".pdf" => Some("application/pdf"),
            ".ttf" => Some("font/ttf"),
            ".otf" => Some("font/otf"),
            ".woff" => Some("font/woff"),
            ".woff2" => Some("font/woff2"),
            _ => None,
        })
        .or_else(|| binary_mime(&lower))
        .or_else(|| {
            OFFICE_KINDS
                .iter()
                .find(|(kind, _)| lower[1..] == **kind)
                .map(|(_, mime)| *mime)
        })
}

fn ends_with_any(path: &str, extensions: &[&str]) -> bool {
    let lower = path.to_lowercase();
    extensions
        .iter()
        .any(|extension| lower.ends_with(extension))
}

pub fn is_workspace_image_preview_path(path: &str) -> bool {
    ends_with_any(path, IMAGE_PREVIEW_EXTENSIONS)
}

/// `isProjectFaviconPath`.
pub fn is_project_favicon_path(path: &str) -> bool {
    is_workspace_image_preview_path(path) || path.to_lowercase().ends_with(".icns")
}

fn is_workspace_font_preview_path(path: &str) -> bool {
    ends_with_any(path, &[".ttf", ".otf", ".woff", ".woff2"])
}

pub fn is_workspace_video_preview_path(path: &str) -> bool {
    video_mime_for_name(path).is_some()
}

pub fn is_workspace_audio_preview_path(path: &str) -> bool {
    path.rfind('.')
        .is_some_and(|index| audio_mime_type_from_extension(&path[index..]).is_some())
}

/// `isWorkspacePreviewEntryPath`.
pub fn is_workspace_preview_entry_path(path: &str) -> bool {
    let lower = path.to_lowercase();
    ends_with_any(path, &[".htm", ".html", ".pdf"])
        || is_workspace_image_preview_path(path)
        || is_workspace_font_preview_path(path)
        || OFFICE_KINDS
            .iter()
            .any(|(kind, _)| lower.ends_with(&format!(".{kind}")))
        || binary_mime(&js_slice_from_last_dot(path).to_lowercase()).is_some()
}

/// `isSvgAttachment`.
pub fn is_svg_attachment(name: &str, mime_type: &str) -> bool {
    let mime = mime_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    mime == "image/svg+xml"
        || ((mime.is_empty() || GENERIC_MIME_TYPES.contains(&mime.as_str()))
            && name.to_lowercase().ends_with(".svg"))
}

/// Effect `Mime.getType`.
pub fn mime_get_type(path: &str) -> Option<&'static str> {
    let last = path
        .rfind(['/', '\\'])
        .map_or(path, |index| &path[index + 1..])
        .to_lowercase();
    let extension = last.rfind('.').map_or(last.as_str(), |i| &last[i + 1..]);
    let has_path = last.len() < path.len();
    let has_dot = extension.len() + 1 < last.len();
    if !has_dot && has_path {
        return None;
    }
    EXTENSION_TO_TYPE
        .binary_search_by(|(key, _)| (*key).cmp(extension))
        .ok()
        .map(|index| EXTENSION_TO_TYPE[index].1)
}

/// Effect `Mime.getExtension`.
pub fn mime_get_extension(mime_type: &str) -> Option<&'static str> {
    let lower = mime_type.to_lowercase();
    let normalized = lower.trim();
    let normalized = normalized
        .split_once(';')
        .map_or(normalized, |(head, _)| head.trim());
    TYPE_TO_EXTENSION
        .binary_search_by(|(key, _)| (*key).cmp(normalized))
        .ok()
        .map(|index| TYPE_TO_EXTENSION[index].1)
}

const SAFE_IMAGE_FILE_EXTENSIONS: &[&str] = &[
    ".avif", ".bmp", ".gif", ".heic", ".heif", ".ico", ".jpeg", ".jpg", ".png", ".svg", ".tiff",
    ".webp",
];

/// `inferImageExtension` (`imageMime.ts`).
pub fn infer_image_extension(mime_type: &str, file_name: Option<&str>) -> String {
    let from_mime = match mime_type.to_lowercase().as_str() {
        "image/avif" => Some(".avif"),
        "image/bmp" => Some(".bmp"),
        "image/gif" => Some(".gif"),
        "image/heic" => Some(".heic"),
        "image/heif" => Some(".heif"),
        "image/jpeg" | "image/jpg" => Some(".jpg"),
        "image/png" => Some(".png"),
        "image/svg+xml" => Some(".svg"),
        "image/tiff" => Some(".tiff"),
        "image/webp" => Some(".webp"),
        _ => None,
    };
    if let Some(extension) = from_mime {
        return extension.to_owned();
    }
    if let Some(extension) = mime_get_extension(mime_type).map(|ext| format!(".{ext}"))
        && SAFE_IMAGE_FILE_EXTENSIONS.contains(&extension.as_str())
    {
        return extension;
    }
    let name = file_name.unwrap_or_default().trim();
    if let Some(index) = name.rfind('.') {
        let extension = &name[index + 1..];
        if (1..=8).contains(&extension.len())
            && extension.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            let extension = format!(".{}", extension.to_lowercase());
            if SAFE_IMAGE_FILE_EXTENSIONS.contains(&extension.as_str()) {
                return extension;
            }
        }
    }
    ".bin".into()
}

/// `IMAGE_DIMENSIONS_HEADER_BYTES`.
pub const IMAGE_DIMENSIONS_HEADER_BYTES: usize = 256 * 1024;

/// `readImageDimensions`: `(width, height)` as displayed.
pub fn read_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let (width, height) = read_png(bytes)
        .or_else(|| read_gif(bytes))
        .or_else(|| read_webp(bytes))
        .or_else(|| read_jpeg(bytes))?;
    (width > 0 && height > 0).then_some((width, height))
}

fn u16_be(bytes: &[u8], at: usize) -> u32 {
    u32::from(u16::from_be_bytes([bytes[at], bytes[at + 1]]))
}

fn u16_le(bytes: &[u8], at: usize) -> u32 {
    u32::from(u16::from_le_bytes([bytes[at], bytes[at + 1]]))
}

fn u32_be(bytes: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u16_endian(bytes: &[u8], at: usize, little: bool) -> u32 {
    if little {
        u16_le(bytes, at)
    } else {
        u16_be(bytes, at)
    }
}

fn read_png(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || bytes[..4] != [0x89, 0x50, 0x4e, 0x47] || &bytes[12..16] != b"IHDR" {
        return None;
    }
    let dimensions = (u32_be(bytes, 16), u32_be(bytes, 20));
    let mut offset = 8usize;
    while offset + 8 <= bytes.len() {
        let end = offset + 12 + u32_be(bytes, offset) as usize;
        let kind = &bytes[offset + 4..offset + 8];
        if end > bytes.len() || kind == b"IDAT" {
            break;
        }
        if kind == b"eXIf" {
            if !tiff_orientation_swaps_axes(bytes, offset + 8, end - 4) {
                break;
            }
            return Some((dimensions.1, dimensions.0));
        }
        offset = end;
    }
    Some(dimensions)
}

fn read_gif(bytes: &[u8]) -> Option<(u32, u32)> {
    (bytes.len() >= 10 && &bytes[..4] == b"GIF8").then(|| (u16_le(bytes, 6), u16_le(bytes, 8)))
}

fn read_webp(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 16 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        return None;
    }
    match &bytes[12..16] {
        b"VP8 " if bytes.len() >= 30 => {
            Some((u16_le(bytes, 26) & 0x3fff, u16_le(bytes, 28) & 0x3fff))
        }
        b"VP8L" if bytes.len() >= 25 => {
            let packed = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
            Some(((packed & 0x3fff) + 1, ((packed >> 14) & 0x3fff) + 1))
        }
        b"VP8X" if bytes.len() >= 30 => {
            let triple = |at: usize| {
                u32::from(bytes[at])
                    | (u32::from(bytes[at + 1]) << 8)
                    | (u32::from(bytes[at + 2]) << 16)
            };
            Some((triple(24) + 1, triple(27) + 1))
        }
        _ => None,
    }
}

fn read_jpeg(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 4 || bytes[0] != 0xff || bytes[1] != 0xd8 {
        return None;
    }
    let mut offset = 2usize;
    let mut rotated = false;
    let mut frame: Option<(u32, u32)> = None;
    while offset + 9 <= bytes.len() {
        if bytes[offset] != 0xff {
            break;
        }
        let marker = bytes[offset + 1];
        if marker == 0xff {
            offset += 1;
            continue;
        }
        if (0xc0..=0xcf).contains(&marker) && ![0xc4, 0xc8, 0xcc].contains(&marker) {
            let height = u16_be(bytes, offset + 5);
            let width = u16_be(bytes, offset + 7);
            frame.get_or_insert((width, height));
        }
        if marker == 0xd9 || marker == 0xda {
            break;
        }
        if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            offset += 2;
            continue;
        }
        let length = u16_be(bytes, offset + 2) as usize;
        if marker == 0xe1 && !rotated {
            rotated = exif_orientation_swaps_axes(bytes, offset + 4, offset + 2 + length);
        }
        if let (Some((width, height)), true) = (frame, rotated) {
            return Some((height, width));
        }
        if length < 2 {
            break;
        }
        offset += 2 + length;
    }
    frame
}

fn exif_orientation_swaps_axes(bytes: &[u8], start: usize, end: usize) -> bool {
    let end = end.min(bytes.len());
    if end < start + 14 || &bytes[start..start + 4] != b"Exif" {
        return false;
    }
    tiff_orientation_swaps_axes(bytes, start + 6, end)
}

fn tiff_orientation_swaps_axes(bytes: &[u8], tiff: usize, end: usize) -> bool {
    let end = end.min(bytes.len());
    if end < tiff + 8 {
        return false;
    }
    let little = bytes[tiff] == 0x49 && bytes[tiff + 1] == 0x49;
    if !little && !(bytes[tiff] == 0x4d && bytes[tiff + 1] == 0x4d) {
        return false;
    }
    let offset = if little {
        u32::from_le_bytes([
            bytes[tiff + 4],
            bytes[tiff + 5],
            bytes[tiff + 6],
            bytes[tiff + 7],
        ])
    } else {
        u32_be(bytes, tiff + 4)
    };
    let ifd = tiff + offset as usize;
    if ifd + 2 > end {
        return false;
    }
    let entries = u16_endian(bytes, ifd, little) as usize;
    for index in 0..entries {
        let entry = ifd + 2 + index * 12;
        if entry + 12 > end {
            return false;
        }
        if u16_endian(bytes, entry, little) == 0x0112 {
            let orientation = u16_endian(bytes, entry + 8, little);
            return (5..=8).contains(&orientation);
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_like_shared_file_preview() {
        assert_eq!(
            host_preview_mime_type_from_extension(".PNG"),
            Some("image/png")
        );
        assert_eq!(
            host_preview_mime_type_from_extension(".mp4"),
            Some("video/mp4")
        );
        assert_eq!(
            host_preview_mime_type_from_extension(".EPUB"),
            Some("application/epub+zip")
        );
        assert_eq!(host_preview_mime_type_from_extension(".txt"), None);
        assert_eq!(host_preview_mime_type_from_extension(""), None);
        assert!(is_workspace_preview_entry_path("a/b.HTML"));
        assert!(is_workspace_preview_entry_path("x.zip"));
        assert!(!is_workspace_preview_entry_path("notes.txt"));
        assert!(!is_workspace_preview_entry_path("video.mp4"));
        assert!(is_project_favicon_path("Resources/AppIcon.icns"));
        assert_eq!(mime_get_type("a/b.css"), Some("text/css"));
        assert_eq!(mime_get_type("a/b.mjs"), Some("text/javascript"));
        assert_eq!(mime_get_type("dir/noext"), None);
        assert_eq!(infer_image_extension("image/png", Some("x.bin")), ".png");
        assert_eq!(
            infer_image_extension("application/x", Some("pic.JPEG")),
            ".jpeg"
        );
        assert_eq!(infer_image_extension("application/x", None), ".bin");
    }

    #[test]
    fn reads_png_and_gif_dimensions() {
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 0, 0, 13];
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&3u32.to_be_bytes());
        png.extend_from_slice(&2u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(read_image_dimensions(&png), Some((3, 2)));
        let gif = b"GIF89a\x05\x00\x07\x00";
        assert_eq!(read_image_dimensions(gif), Some((5, 7)));
        assert_eq!(read_image_dimensions(b"nope"), None);
    }
}
