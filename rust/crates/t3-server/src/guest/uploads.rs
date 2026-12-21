//! `guestAttachments.ts`: what a guest's files may become, and which host images a guest may load.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use super::Access;
use crate::host::assets::{mime, store};
use crate::orchestration::str_field;

pub const GUEST_MESSAGE_MAX_ATTACHMENTS: usize = 4;
pub const GUEST_MESSAGE_MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
const HEADER_BYTES: usize = 12;
const SUPPORTED_IMAGES: &[&str] = &["image/gif", "image/jpeg", "image/png", "image/webp"];

/// A file from a guest's message request.
pub struct Upload {
    pub name: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// `matchesImageSignature`: an image must be what its type says.
pub fn matches_image_signature(mime_type: &str, header: &[u8]) -> bool {
    match mime_type {
        "image/png" => header.starts_with(&[0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
        "image/jpeg" => header.starts_with(&[0xff, 0xd8, 0xff]),
        "image/gif" => header.starts_with(b"GIF8"),
        "image/webp" => header.starts_with(b"RIFF") && header.get(8..12) == Some(b"WEBP"),
        _ => false,
    }
}

/// `guestHostImageType`: the type of a host image a guest may ask for by path. A network path
/// never qualifies: it would make the host reach out to another machine.
pub fn host_image_type(path: &str) -> Option<&'static str> {
    let windows_drive = path.len() >= 3
        && path.as_bytes()[0].is_ascii_alphabetic()
        && path.as_bytes()[1] == b':'
        && matches!(path.as_bytes()[2], b'\\' | b'/');
    let network = path.starts_with("//")
        || path.starts_with("\\\\")
        || path.starts_with("/\\")
        || path.starts_with("\\/");
    if !(path.starts_with('/') || windows_drive || network) || network {
        return None;
    }
    match path.rsplit('.').next()?.to_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

static HTML_IMAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"(?i)<img\b[^>]*?\bsrc\s*=\s*(?:"([^"]*)"|'([^']*)')"#).expect("img")
});

/// The image sources a reply's markdown shows (`chatMarkdownImageSources`): markdown images and
/// `<img src>`, never ones in code.
pub fn image_sources(text: &str) -> Vec<String> {
    use markdown::mdast::Node;
    fn definitions<'a>(node: &'a Node, found: &mut Vec<(&'a str, &'a str)>) {
        if let Node::Definition(definition) = node {
            found.push((&definition.identifier, &definition.url));
        }
        for child in node.children().into_iter().flatten() {
            definitions(child, found);
        }
    }
    fn visit(node: &Node, defined: &[(&str, &str)], sources: &mut Vec<String>) {
        match node {
            Node::Image(image) => sources.push(image.url.clone()),
            Node::ImageReference(image) => sources.extend(
                defined
                    .iter()
                    .find(|(identifier, _)| *identifier == image.identifier)
                    .map(|(_, url)| (*url).to_owned()),
            ),
            Node::Html(html) => sources.extend(
                HTML_IMAGE
                    .captures_iter(&html.value)
                    .filter_map(|c| c.get(1).or_else(|| c.get(2)))
                    .map(|m| m.as_str().to_owned()),
            ),
            _ => {}
        }
        for child in node.children().into_iter().flatten() {
            visit(child, defined, sources);
        }
    }
    let Ok(tree) = markdown::to_mdast(text, &markdown::ParseOptions::gfm()) else {
        return Vec::new();
    };
    let mut defined = Vec::new();
    definitions(&tree, &mut defined);
    let mut sources = Vec::new();
    visit(&tree, &defined, &mut sources);
    sources
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&text[i + 1..i + 3], 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// `markdownDestinationHostPath`: the host path a markdown destination names.
pub fn destination_host_path(source: &str) -> Option<String> {
    let lower = source.to_lowercase();
    let path = if lower.starts_with("file:") {
        let rest = &source[5..];
        let rest = rest.strip_prefix("//").map_or(rest, |after| {
            // `file://host/path`: only an empty or localhost host names this machine.
            let (host, path) = after.split_at(after.find('/').unwrap_or(after.len()));
            if host.is_empty() || host.eq_ignore_ascii_case("localhost") {
                path
            } else {
                ""
            }
        });
        if rest.is_empty() {
            return None;
        }
        rest.split(['?', '#']).next().unwrap_or_default().to_owned()
    } else {
        source
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    let decoded = percent_decode(&path);
    // `/C:/x` is the Windows drive path `C:/x`.
    let b = decoded.as_bytes();
    if b.len() >= 4
        && b[0] == b'/'
        && b[1].is_ascii_alphabetic()
        && b[2] == b':'
        && matches!(b[3], b'/' | b'\\')
    {
        return Some(decoded[1..].to_owned());
    }
    Some(decoded)
}

pub fn read_header(path: &Path) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let mut header = vec![0u8; HEADER_BYTES];
    let mut read = 0;
    while read < HEADER_BYTES {
        match file.read(&mut header[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(_) => return None,
        }
    }
    header.truncate(read);
    Some(header)
}

/// Control characters and separators would break the name in headers and on disk, and
/// direction overrides would let `invoice\u202Efdp.exe` show as a PDF.
fn safe_name(name: &str, fallback: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_control()
                || matches!(c, '\\' | '/' | '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
            {
                '_'
            } else {
                c
            }
        })
        .collect();
    let cleaned = cleaned.trim();
    // 255 UTF-16 units, without splitting a surrogate pair.
    let mut out = String::new();
    let mut units = 0;
    for c in cleaned.chars() {
        let width = c.len_utf16();
        if units + width > 255 {
            break;
        }
        units += width;
        out.push(c);
    }
    if out.is_empty() {
        fallback.to_owned()
    } else {
        out
    }
}

/// `classifyGuestUploads`: supported images as images, anything else that is not an image as a
/// file. Other image types and empty files are refused, as are too many files or bytes.
fn classify(uploads: &[Upload]) -> Result<Vec<Value>, Access> {
    if uploads.len() > GUEST_MESSAGE_MAX_ATTACHMENTS {
        return Err(Access::TooManyFiles);
    }
    let total: usize = uploads.iter().map(|u| u.bytes.len()).sum();
    if total > GUEST_MESSAGE_MAX_ATTACHMENT_BYTES {
        return Err(Access::TooLarge);
    }
    let mut drafts = Vec::new();
    for upload in uploads {
        let raw = upload
            .content_type
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let mime_type = if raw.is_empty() {
            "application/octet-stream".to_owned()
        } else {
            raw
        };
        if upload.bytes.is_empty() {
            return Err(Access::UnsupportedFile);
        }
        if mime_type.starts_with("image/") {
            if !SUPPORTED_IMAGES.contains(&mime_type.as_str())
                || !matches_image_signature(
                    &mime_type,
                    &upload.bytes[..HEADER_BYTES.min(upload.bytes.len())],
                )
            {
                return Err(Access::UnsupportedFile);
            }
            drafts.push(json!({"type": "image", "name": safe_name(&upload.name, "image"), "mimeType": mime_type, "sizeBytes": upload.bytes.len()}));
            continue;
        }
        let mime_type = if mime_type.len() <= 100 {
            mime_type
        } else {
            "application/octet-stream".into()
        };
        drafts.push(json!({"type": "file", "name": safe_name(&upload.name, "file"), "mimeType": mime_type, "sizeBytes": upload.bytes.len()}));
    }
    Ok(drafts)
}

/// `resolveAttachmentPath`.
pub fn attachment_path(dir: &Path, attachment: &Value) -> Option<PathBuf> {
    let id = str_field(attachment, "id")?;
    let name = str_field(attachment, "name").unwrap_or_default();
    let relative = match str_field(attachment, "type")? {
        "image" => format!(
            "{id}{}",
            mime::infer_image_extension(
                str_field(attachment, "mimeType").unwrap_or_default(),
                Some(name)
            )
        ),
        "file" => format!("{id}{}", store::attachment_file_extension(name)),
        _ => return None,
    };
    store::resolve_relative(dir, &relative)
}

pub fn remove(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
        let mut sidecar = path.as_os_str().to_owned();
        sidecar.push(".txt");
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

/// `storeUploads`: checks the files and stores them as the thread's attachments, so a message can
/// wait longer than the day the pending-upload sweep allows.
pub async fn store(
    dir: &Path,
    thread_id: &str,
    uploads: &[Upload],
) -> Result<(Vec<Value>, Vec<PathBuf>), Access> {
    let drafts = classify(uploads)?;
    let mut attachments = Vec::new();
    let mut stored = Vec::new();
    for (mut draft, upload) in drafts.into_iter().zip(uploads) {
        let extension = (draft["type"] == json!("file")).then(|| {
            store::attachment_file_extension(str_field(&draft, "name").unwrap_or_default())
        });
        let Some(id) = store::create_id(thread_id, extension.as_deref()) else {
            remove(&stored);
            return Err(Access::Rejected);
        };
        // `ChatAttachment` key order: type, id, name, mimeType, sizeBytes.
        let object = draft.as_object_mut().expect("draft");
        let mut ordered = serde_json::Map::new();
        ordered.insert("type".into(), object.remove("type").unwrap_or_default());
        ordered.insert("id".into(), json!(id));
        for (key, value) in std::mem::take(object) {
            ordered.insert(key, value);
        }
        let attachment = Value::Object(ordered);
        let Some(path) = attachment_path(dir, &attachment) else {
            remove(&stored);
            return Err(Access::Rejected);
        };
        if std::fs::create_dir_all(dir).is_err() || std::fs::write(&path, &upload.bytes).is_err() {
            remove(&stored);
            return Err(Access::Rejected);
        }
        stored.push(path.clone());
        let _ = crate::provider::document_text::ensure(&path).await;
        attachments.push(attachment);
    }
    Ok((attachments, stored))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_paths_name_images_only_on_this_machine() {
        assert_eq!(host_image_type("/tmp/a.PNG"), Some("image/png"));
        assert_eq!(host_image_type("//server/share/a.png"), None);
        assert_eq!(host_image_type("a.png"), None);
        assert_eq!(
            destination_host_path("file:///tmp/a%20b.png").as_deref(),
            Some("/tmp/a b.png")
        );
        assert_eq!(
            destination_host_path("/tmp/x.png?v=1").as_deref(),
            Some("/tmp/x.png")
        );
        assert_eq!(
            image_sources("see ![x](/tmp/a.png) and <img src='/tmp/b.png'>"),
            vec!["/tmp/a.png", "/tmp/b.png"]
        );
    }
}
