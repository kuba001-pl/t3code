//! Message attachments: the draft's files and images (`composerAttachmentFiles.ts`,
//! `imageCompression.ts`), their uploads (`attachmentUploadQueue.ts`), and the pictures of sent
//! ones, fetched through signed asset URLs.

use crate::i18n::t;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gpui_kit::{App, Asset, ImageCacheError, RenderImage, Window};
use image::{DynamicImage, ImageDecoder as _, ImageReader};
use serde_json::{Value, json};
use t3_client::Client;
use t3_client::t3_protocol::common::{AttachmentFields, ChatAttachment};
use tokio::io::{AsyncRead, AsyncReadExt as _};
use tokio::sync::{Semaphore, watch};
use url::Url;

const MIB: u64 = 1024 * 1024;
/// `PROVIDER_SEND_TURN_MAX_ATTACHMENTS`, `_MAX_FILE_BYTES`, `_MAX_IMAGE_BYTES` and
/// `MAX_COMPRESSIBLE_SOURCE_BYTES`.
pub const MAX_ATTACHMENTS: usize = 100;
pub const MAX_FILE_BYTES: u64 = 50 * MIB;
const MAX_IMAGE_BYTES: u64 = 10 * MIB;
pub const MAX_SOURCE_IMAGE_BYTES: u64 = 50 * MIB;
/// `IMAGE_ATTACHMENT_MAX_EDGE`.
const MAX_EDGE: u32 = 2000;
const QUALITY_STEPS: [u8; 4] = [92, 85, 78, 68];
const FALLBACK_SCALES: [f32; 2] = [0.75, 0.55];
const UPLOAD_STALL: Duration = Duration::from_secs(5 * 60);
/// A composer tile's picture: 64px at twice the scale.
const TILE_EDGE: u32 = 128;
/// `ATTACHMENT_ONLY_BOOTSTRAP_PROMPT`: the text of a message that is only attachments.
pub const BOOTSTRAP_PROMPT: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";

#[derive(Clone)]
pub enum Source {
    Path(PathBuf),
    Bytes(Arc<[u8]>),
}

impl Source {
    pub async fn read(self) -> Option<Arc<[u8]>> {
        match self {
            Source::Bytes(bytes) => Some(bytes),
            Source::Path(path) => tokio::fs::read(path).await.ok().map(Into::into),
        }
    }
}

#[derive(Clone, PartialEq)]
pub enum Upload {
    /// An image being read and compressed.
    Preparing,
    Sending(u8),
    Ready(String),
    Failed(String),
}

#[derive(Clone)]
pub struct Attachment {
    pub id: String,
    pub image: bool,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub source: Source,
    pub thumbnail: Option<Arc<RenderImage>>,
    pub pasted_text: bool,
    pub upload: Upload,
}

impl Attachment {
    pub fn new(image: bool, name: String, mime: String, size: u64, source: Source) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            image,
            name,
            mime,
            size,
            source,
            thumbnail: None,
            pasted_text: false,
            upload: Upload::Preparing,
        }
    }

    fn kind(&self) -> &'static str {
        if self.image { "image" } else { "file" }
    }

    pub fn context_id(&self) -> String {
        format!("{}_{}", self.kind(), self.id)
    }

    /// The inline reference its chip is drawn from.
    pub fn reference(&self) -> String {
        format!(
            "[{}](t3-context://v1/{}/{})",
            self.label(),
            self.kind(),
            self.context_id()
        )
    }

    fn label(&self) -> String {
        crate::mentions::context_label(&self.name, self.kind())
    }

    pub fn is_video(&self) -> bool {
        !self.image && self.mime.starts_with("video/")
    }

    pub fn wire(&self) -> Option<ChatAttachment> {
        let Upload::Ready(id) = &self.upload else {
            return None;
        };
        let mut fields = AttachmentFields {
            id: id.clone(),
            name: self.name.clone(),
            mime_type: self.mime.clone(),
            size_bytes: self.size,
            extra: serde_json::Map::new(),
        };
        if self.pasted_text {
            fields
                .extra
                .insert("source".into(), json!({"_tag": "pasted-text"}));
        }
        Some(if self.image {
            ChatAttachment::Image(fields)
        } else {
            ChatAttachment::File(fields)
        })
    }

    /// `attachmentContextRecord`.
    pub fn context_record(&self) -> Option<Value> {
        let Upload::Ready(id) = &self.upload else {
            return None;
        };
        Some(json!({
            "version": 1,
            "contextId": self.context_id(),
            "label": self.label(),
            "attachmentId": id,
            "name": self.name,
            "mimeType": self.mime,
            "sizeBytes": self.size,
            "kind": self.kind(),
        }))
    }

    /// `attachmentTooltip`.
    pub fn tooltip(&self) -> String {
        let mut text = format!("{}\n{}", self.name, size_label(self.size));
        if let Upload::Failed(reason) = &self.upload {
            text.push_str("\n\n");
            text.push_str(reason);
        }
        text
    }
}

/// `formatAttachmentSize`.
pub fn size_label(bytes: u64) -> String {
    if bytes == 0 {
        return t("0 bytes").into();
    }
    let kilobytes = bytes.div_ceil(1024);
    if kilobytes < 1024 {
        return tr!("{size} KB", size = kilobytes);
    }
    tr!(
        "{size} MB",
        size = crate::locale::tenths(bytes as f64 / MIB as f64)
    )
}

/// `fileAttachmentTooLargeMessage`.
pub fn too_large(name: &str, limit: u64) -> String {
    let size = if limit >= MIB && limit.is_multiple_of(MIB) {
        tr!("{size} MB", size = limit / MIB)
    } else if limit >= 1024 && limit.is_multiple_of(1024) {
        tr!("{size} KB", size = limit / 1024)
    } else {
        tr!("{count} bytes", count = limit)
    };
    tr!("'{name}' exceeds the {size} attachment limit.", name, size)
}

pub fn unreadable_image(name: &str) -> String {
    tr!("'{name}' could not be read as an image.", name)
}

pub fn incompressible(name: &str) -> String {
    tr!(
        "'{name}' is too large to attach, even after compression.",
        name
    )
}

/// The type a browser gives a file, from its name.
pub fn mime_for_name(name: &str) -> String {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase());
    match extension.as_deref() {
        // `mime_guess` calls TypeScript an MPEG transport stream, which would make it a video.
        Some("ts" | "mts" | "cts" | "tsx") => "text/plain".into(),
        Some("dng") => "image/x-adobe-dng".into(),
        _ => mime_guess::from_path(name)
            .first_raw()
            .unwrap_or("application/octet-stream")
            .into(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Image,
    File,
    UnsupportedImage,
}

/// `classifyComposerAttachmentFile`.
pub fn classify(name: &str, mime: &str) -> Kind {
    let extension = name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_ascii_lowercase())
        .unwrap_or_default();
    match mime {
        "image/svg+xml" | "image/x-adobe-dng" => Kind::File,
        "image/gif" | "image/heic" | "image/heif" | "image/jpeg" | "image/png" | "image/webp" => {
            Kind::Image
        }
        // `isWorkspaceImagePreviewPath`: previewed as files, never sent as images.
        _ if mime.starts_with("image/") => {
            if matches!(extension.as_str(), "avif" | "bmp" | "ico") {
                Kind::File
            } else {
                Kind::UnsupportedImage
            }
        }
        _ => Kind::File,
    }
}

/// The image upright (`Orientation` applied), as a browser shows it.
pub fn decode(bytes: &[u8]) -> Option<DynamicImage> {
    let mut decoder = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?
        .into_decoder()
        .ok()?;
    let orientation = decoder.orientation().ok()?;
    let mut image = DynamicImage::from_decoder(decoder).ok()?;
    image.apply_orientation(orientation);
    Some(image)
}

pub fn render_image(image: &DynamicImage) -> Arc<RenderImage> {
    let mut data = image.to_rgba8();
    for pixel in data.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    Arc::new(RenderImage::new(vec![image::Frame::new(data)]))
}

/// `image` scaled down until its shorter side is `edge`, so it still covers a box of that size.
fn cover(image: &DynamicImage, edge: u32) -> Arc<RenderImage> {
    let short = image.width().min(image.height());
    if short <= edge {
        return render_image(image);
    }
    let scale = f64::from(edge) / f64::from(short);
    let side = |length: u32| ((f64::from(length) * scale).round() as u32).max(1);
    render_image(&image.thumbnail_exact(side(image.width()), side(image.height())))
}

/// A small picture of a stored image, for a row of the stash.
pub fn thumbnail(source: Source) -> Option<Arc<RenderImage>> {
    let bytes = match source {
        Source::Bytes(bytes) => bytes,
        Source::Path(path) => std::fs::read(path).ok()?.into(),
    };
    Some(cover(&decode(&bytes)?, 32))
}

pub struct Prepared {
    pub name: String,
    pub mime: String,
    pub bytes: Arc<[u8]>,
    pub thumbnail: Arc<RenderImage>,
}

/// `prepareImageForAttachment`: PNG and JPEG fit 2000px when `resize` is on, and anything over
/// 10 MiB is encoded again until it fits.
pub fn prepare_image(
    name: &str,
    mime: &str,
    bytes: Arc<[u8]>,
    resize: bool,
) -> Result<Prepared, String> {
    let image = decode(&bytes).ok_or_else(|| unreadable_image(name))?;
    let thumbnail = cover(&image, TILE_EDGE);
    let longest = image.width().max(image.height());
    let resizable = matches!(mime, "image/png" | "image/jpeg");
    let prepared = |name: String, mime: &str, bytes: Arc<[u8]>| Prepared {
        name,
        mime: mime.to_owned(),
        bytes,
        thumbnail: thumbnail.clone(),
    };
    let fitted = if resize && resizable && longest > MAX_EDGE {
        let fitted = image.resize(MAX_EDGE, MAX_EDGE, image::imageops::FilterType::CatmullRom);
        let encoded = if mime == "image/png" {
            let mut out = Cursor::new(Vec::new());
            fitted
                .write_to(&mut out, image::ImageFormat::Png)
                .ok()
                .map(|()| out.into_inner())
        } else {
            jpeg(&fitted, QUALITY_STEPS[0])
        }
        .ok_or_else(|| unreadable_image(name))?;
        if encoded.len() as u64 <= MAX_IMAGE_BYTES {
            return Ok(prepared(name.to_owned(), mime, encoded.into()));
        }
        fitted
    } else if bytes.len() as u64 <= MAX_IMAGE_BYTES {
        return Ok(prepared(name.to_owned(), mime, bytes));
    } else {
        image
    };
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    let stem: String = stem.chars().take(251).collect();
    let mut attempts = QUALITY_STEPS
        .iter()
        .map(|quality| (1., *quality))
        .chain(FALLBACK_SCALES.iter().map(|scale| (*scale, 68)));
    attempts
        .find_map(|(scale, quality)| {
            let side = |length: u32| ((length as f32 * scale).round() as u32).max(1);
            let encoded = if scale < 1. {
                jpeg(
                    &fitted.thumbnail_exact(side(fitted.width()), side(fitted.height())),
                    quality,
                )
            } else {
                jpeg(&fitted, quality)
            }?;
            (encoded.len() as u64 <= MAX_IMAGE_BYTES)
                .then(|| prepared(format!("{stem}.jpg"), "image/jpeg", encoded.into()))
        })
        .ok_or_else(|| incompressible(name))
}

fn jpeg(image: &DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(&image.to_rgb8())
        .ok()?;
    Some(out)
}

/// Runs one upload: `attachments.createUploadUrl`, then the bytes to the URL it signs. `minted`
/// is the pending id, for whoever cancels.
pub async fn upload(
    client: Client,
    base: Url,
    attachment: Attachment,
    state: watch::Sender<Upload>,
    minted: Arc<std::sync::OnceLock<String>>,
) {
    /// `MAX_CONCURRENT_UPLOADS`.
    static SLOTS: Semaphore = Semaphore::const_new(3);
    let Ok(_slot) = SLOTS.acquire().await else {
        return;
    };
    let result = send(&client, &base, &attachment, &state, &minted).await;
    let _ = state.send(match result {
        Ok(id) => Upload::Ready(id),
        Err(reason) => Upload::Failed(reason),
    });
}

async fn send(
    client: &Client,
    base: &Url,
    attachment: &Attachment,
    state: &watch::Sender<Upload>,
    minted: &std::sync::OnceLock<String>,
) -> Result<String, String> {
    let ticket = client
        .call::<Value>(
            "attachments.createUploadUrl",
            json!({
                "type": attachment.kind(),
                "name": attachment.name,
                "mimeType": attachment.mime,
                "sizeBytes": attachment.size,
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
    let (Some(id), Some(url)) = (
        ticket["attachmentId"].as_str().map(str::to_owned),
        ticket["relativeUrl"]
            .as_str()
            .and_then(|url| base.join(url).ok()),
    ) else {
        return Err(t("Upload could not start").into());
    };
    let _ = minted.set(id.clone());
    let reader: Box<dyn AsyncRead + Send + Unpin> = match &attachment.source {
        Source::Bytes(bytes) => Box::new(Cursor::new(bytes.clone())),
        Source::Path(path) => Box::new(
            tokio::fs::File::open(path)
                .await
                .map_err(|_| "Upload could not start")?,
        ),
    };
    let sent = Arc::new(AtomicU64::new(0));
    let total = attachment.size.max(1);
    let progress = (sent.clone(), state.clone());
    let chunks = futures_util::stream::unfold(reader, move |mut reader| {
        let (sent, state) = progress.clone();
        async move {
            let mut chunk = vec![0; 256 * 1024];
            match reader.read(&mut chunk).await {
                Ok(0) => None,
                Ok(read) => {
                    chunk.truncate(read);
                    let done = sent.fetch_add(read as u64, Ordering::Relaxed) + read as u64;
                    let percent = Upload::Sending((done * 100 / total).min(99) as u8);
                    state.send_if_modified(|state| {
                        let moved = *state != percent;
                        *state = percent;
                        moved
                    });
                    Some((Ok(chunk), reader))
                }
                Err(error) => Some((Err(error), reader)),
            }
        }
    });
    let request = t3_client::http::client()
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, &attachment.mime)
        .header(reqwest::header::CONTENT_LENGTH, attachment.size)
        .body(reqwest::Body::wrap_stream(chunks))
        .send();
    tokio::pin!(request);
    let response = loop {
        let before = sent.load(Ordering::Relaxed);
        tokio::select! {
            response = &mut request => break response,
            () = tokio::time::sleep(UPLOAD_STALL) => {
                if sent.load(Ordering::Relaxed) == before {
                    return Err(t("Upload timed out").into());
                }
            }
        }
    }
    .map_err(|_| "Upload failed")?;
    if response.status().is_success() {
        Ok(id)
    } else {
        Err(tr!(
            "Upload rejected ({status})",
            status = response.status().as_u16()
        ))
    }
}

/// Why a sent attachment could not be fetched: gone for good, or worth another try.
enum FetchError {
    Gone,
    Retry,
}

async fn fetch_once(client: &Client, base: &Url, resource: &Value) -> Result<Vec<u8>, FetchError> {
    let answer = client
        .call::<Value>("assets.createUrl", json!({"resource": resource}))
        .await
        .map_err(|_| FetchError::Retry)?;
    let url = answer["relativeUrl"]
        .as_str()
        .and_then(|url| base.join(url).ok())
        .ok_or(FetchError::Gone)?;
    let response = reqwest::get(url).await.map_err(|_| FetchError::Retry)?;
    if response.status().is_client_error() {
        return Err(FetchError::Gone);
    }
    if !response.status().is_success() {
        return Err(FetchError::Retry);
    }
    Ok(response
        .bytes()
        .await
        .map_err(|_| FetchError::Retry)?
        .to_vec())
}

/// A sent attachment's bytes. A dropped connection is tried again for about half a minute.
pub async fn fetch(client: Client, base: Url, sent: Sent) -> Option<Vec<u8>> {
    let resource = json!({
        "_tag": "attachment",
        "attachmentId": sent.id,
        "fileName": sent.name,
        "mimeType": sent.mime,
    });
    for wait in [1, 2, 4, 8, 16, 0] {
        match fetch_once(&client, &base, &resource).await {
            Ok(bytes) => return Some(bytes),
            Err(FetchError::Gone) => return None,
            Err(FetchError::Retry) => tokio::time::sleep(Duration::from_secs(wait)).await,
        }
    }
    None
}

/// A sent attachment, by the id the server stores it under.
#[derive(Clone)]
pub struct Sent {
    pub id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
}

impl From<&AttachmentFields> for Sent {
    fn from(fields: &AttachmentFields) -> Self {
        Self {
            id: fields.id.clone(),
            name: fields.name.clone(),
            mime: fields.mime_type.clone(),
            size: fields
                .extra
                .get("fullSizeBytes")
                .and_then(Value::as_u64)
                .unwrap_or(fields.size_bytes),
        }
    }
}

impl Hash for Sent {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.id.hash(state);
    }
}

/// The timeline's picture of a sent image, no larger than it is drawn.
struct Picture;

/// Twice the 192px a sent image is drawn at.
const PICTURE_EDGE: u32 = 384;
/// Pictures kept decoded; older ones load again when they scroll back into view.
const PICTURES: usize = 48;

impl Asset for Picture {
    type Source = Sent;
    type Output = Result<Arc<RenderImage>, ImageCacheError>;

    fn load(source: Sent, cx: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        let session = cx.global::<crate::session::SessionHandle>().0.read(cx);
        let access = session
            .client()
            .cloned()
            .zip(session.media().map(|(base, _)| base.clone()));
        let loaded = access.map(|(client, base)| {
            crate::bridge::spawn(async move {
                let bytes = fetch(client, base, source).await?;
                tokio::task::spawn_blocking(move || {
                    decode(&bytes).map(|image| cover(&image, PICTURE_EDGE))
                })
                .await
                .ok()?
            })
        });
        async move {
            match loaded {
                Some(loaded) => loaded.await.flatten(),
                None => None,
            }
            .ok_or_else(|| ImageCacheError::Asset("image unavailable".into()))
        }
    }
}

#[derive(Default)]
struct PictureOrder(VecDeque<Sent>);

impl gpui_kit::Global for PictureOrder {}

/// The picture of a sent image, as an `ImageSource::Custom` loads it.
pub fn picture(
    sent: &Sent,
    window: &mut Window,
    cx: &mut App,
) -> Option<Result<Arc<RenderImage>, ImageCacheError>> {
    let order = &mut cx.default_global::<PictureOrder>().0;
    if order.back().is_none_or(|last| last.id != sent.id) {
        order.retain(|held| held.id != sent.id);
        order.push_back(sent.clone());
        if order.len() > PICTURES
            && let Some(oldest) = order.pop_front()
        {
            if let Some(Ok(image)) = cx.fetch_asset::<Picture>(&oldest) {
                cx.drop_image(image, Some(window));
            }
            cx.remove_asset::<Picture>(&oldest);
        }
    }
    window.use_asset::<Picture>(sent, cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Arc<[u8]> {
        let mut out = Cursor::new(Vec::new());
        DynamicImage::new_rgba8(width, height)
            .write_to(&mut out, image::ImageFormat::Png)
            .unwrap();
        out.into_inner().into()
    }

    #[test]
    fn classifies_like_the_web() {
        let kind = |name: &str| classify(name, &mime_for_name(name));
        assert_eq!(kind("a.PNG"), Kind::Image);
        assert_eq!(kind("photo.heic"), Kind::Image);
        assert_eq!(kind("logo.svg"), Kind::File);
        assert_eq!(kind("raw.dng"), Kind::File);
        assert_eq!(kind("scan.tiff"), Kind::UnsupportedImage);
        assert_eq!(kind("index.ts"), Kind::File);
        assert!(!mime_for_name("index.ts").starts_with("video/"));
    }

    #[test]
    fn large_images_fit_the_edge_unless_resizing_is_off() {
        let source = png(3000, 1500);
        let size = |bytes: &[u8]| {
            let image = decode(bytes).unwrap();
            (image.width(), image.height())
        };
        let fitted = prepare_image("a.png", "image/png", source.clone(), true).unwrap();
        assert_eq!(size(&fitted.bytes), (2000, 1000));
        let kept = prepare_image("a.png", "image/png", source.clone(), false).unwrap();
        assert_eq!(kept.bytes, source);
        assert!(prepare_image("a.png", "image/png", [1, 2, 3].as_slice().into(), true).is_err());
    }
}
