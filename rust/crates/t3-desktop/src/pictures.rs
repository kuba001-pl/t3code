//! Pictures that messages, tool calls and icons point at: a file of the server's machine through
//! a signed URL, a web address, or a `data:` URL. Fetched and decoded away from the window's
//! thread, scaled down to the size they are drawn at, and kept only while they are of use.

use std::collections::VecDeque;
use std::hash::Hash;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Asset, Div, Global, ImageCacheError, ImageSource, InteractiveElement as _,
    IntoElement, ObjectFit, ParentElement, Pixels, RenderImage, SharedString,
    StatefulInteractiveElement as _, Styled, StyledImage as _, SvgRenderer, Window, div, img, px,
};
use serde_json::{Value, json};
use t3_client::Client;
use t3_client::t3_protocol::shell::ServerKey;
use url::Url;

use crate::attachment_view::Item;
use crate::attachments;
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::icon;

/// What an icon may weigh, and any other picture.
const ICON_BYTES: usize = 2 * 1024 * 1024;
const PICTURE_BYTES: usize = 50 * 1024 * 1024;
/// Icons and pictures kept decoded; older ones load again when they are drawn again.
const KEPT_ICONS: usize = 256;
const KEPT_PICTURES: usize = 48;
/// Twice the 480px (`30rem`) a message shows a picture at.
const PICTURE_EDGE: u32 = 960;
/// Four times the 16px of an icon.
const ICON_EDGE: u32 = 64;
const PATIENCE: Duration = Duration::from_secs(30);

/// Where a picture comes from.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Source {
    /// An `http(s):` or `data:` address.
    Address(String),
    /// An `AssetResource` of a server, as JSON.
    Asset(ServerKey, String),
}

impl Source {
    /// `explicitFaviconUrl`: only addresses a browser would load a picture from.
    pub fn address(url: &str) -> Option<Self> {
        let data = url.starts_with("data:image/");
        if !data && url.len() > 4096 {
            return None;
        }
        let scheme = Url::parse(url).ok()?.scheme().to_owned();
        (data || matches!(scheme.as_str(), "http" | "https")).then(|| Self::Address(url.to_owned()))
    }

    pub fn asset(server: ServerKey, resource: &Value) -> Self {
        Self::Asset(server, resource.to_string())
    }

    /// A file on the machine a thread runs on.
    pub fn file(server: ServerKey, thread: &str, path: &str) -> Self {
        Self::asset(
            server,
            &json!({"_tag": "media-file", "threadId": thread, "path": path}),
        )
    }

    fn access(&self, cx: &App) -> Option<(Client, Url)> {
        let Self::Asset(server, _) = self else {
            return None;
        };
        let session = cx.global::<crate::session::SessionHandle>().0.read(cx);
        let machine = session.machine(*server);
        machine
            .client()
            .cloned()
            .zip(machine.media().map(|(base, _)| base.clone()))
    }

    /// The file itself.
    pub fn bytes(&self, cx: &App) -> impl Future<Output = Option<Vec<u8>>> + Send + use<> {
        self.limited(PICTURE_BYTES, cx)
    }

    pub fn limited(
        &self,
        limit: usize,
        cx: &App,
    ) -> impl Future<Output = Option<Vec<u8>>> + Send + use<> {
        let (source, access) = (self.clone(), self.access(cx));
        let read = crate::bridge::spawn(async move {
            match source {
                Self::Address(url) => match url.strip_prefix("data:") {
                    Some(data) => embedded(data).filter(|bytes| bytes.len() <= limit),
                    None => {
                        let request = download(&url, limit);
                        tokio::time::timeout(PATIENCE, request).await.ok()?.ok()?
                    }
                },
                Self::Asset(_, resource) => {
                    let (client, base) = access?;
                    let resource: Value = serde_json::from_str(&resource).ok()?;
                    signed(&client, &base, &resource, limit).await
                }
            }
        });
        async move { read.await.flatten() }
    }
}

/// The bytes a `data:` URL carries, after its scheme.
fn embedded(data: &str) -> Option<Vec<u8>> {
    let (about, body) = data.split_once(',')?;
    if about.ends_with(";base64") {
        let body: String = body.chars().filter(|c| !c.is_whitespace()).collect();
        return base64::engine::general_purpose::STANDARD.decode(body).ok();
    }
    let mut bytes = Vec::with_capacity(body.len());
    let mut rest = body.bytes();
    while let Some(byte) = rest.next() {
        if byte != b'%' {
            bytes.push(byte);
            continue;
        }
        let digit = |byte: Option<u8>| char::from(byte?).to_digit(16);
        bytes.push((digit(rest.next())? * 16 + digit(rest.next())?) as u8);
    }
    Some(bytes)
}

/// The body at `url`; `None` when it is gone or too large, `Err` when another try may do.
async fn download(url: &str, limit: usize) -> Result<Option<Vec<u8>>, reqwest::Error> {
    let mut response = reqwest::get(url).await?;
    let status = response.status();
    let too_large = |size: u64| size > limit as u64;
    if status.is_client_error() || response.content_length().is_some_and(too_large) {
        return Ok(None);
    }
    if !status.is_success() {
        return response.error_for_status().map(|_| None);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes.len() + chunk.len() > limit {
            return Ok(None);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(bytes))
}

/// A server's file. A dropped connection is tried again for about half a minute.
async fn signed(client: &Client, base: &Url, resource: &Value, limit: usize) -> Option<Vec<u8>> {
    for wait in [1, 2, 4, 8, 16, 0] {
        let answer = client
            .call::<Value>("assets.createUrl", json!({"resource": resource}))
            .await;
        if let Ok(answer) = answer {
            let path = answer["relativeUrl"].as_str()?;
            let address = path.split(['?', '#']).next().unwrap_or_default();
            if address.ends_with("-missing") {
                return None;
            }
            if let Ok(bytes) = download(base.join(path).ok()?.as_str(), limit).await {
                return bytes;
            }
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
    }
    None
}

/// A picture and the size it counts as.
#[derive(Clone)]
pub struct Decoded {
    pub image: Arc<RenderImage>,
    pub natural: [f32; 2],
}

/// A picture no larger than `edge` on its longer side.
pub fn decode(bytes: &[u8], edge: u32, svg: &SvgRenderer) -> Option<Decoded> {
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]).to_lowercase();
    let head = head.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    if head.starts_with("<svg")
        || ((head.starts_with("<?xml") || head.starts_with("<!")) && head.contains("<svg"))
    {
        let drawing = svg.parse_svg(bytes).ok()?;
        let image = svg.render_parsed(&drawing, 1.).ok()?;
        // Drawn at twice its size.
        let size = image.size(0);
        let natural = [size.width.0 as f32 / 2., size.height.0 as f32 / 2.];
        return Some(Decoded { image, natural });
    }
    let image = attachments::decode(bytes)?;
    let natural = [image.width() as f32, image.height() as f32];
    let image = if image.width().max(image.height()) > edge {
        attachments::render_image(&image.thumbnail(edge, edge))
    } else {
        attachments::render_image(&image)
    };
    Some(Decoded { image, natural })
}

/// What is asked for: icons are smaller, and dimmed in light mode.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Wanted {
    source: Source,
    icon: bool,
    /// `light:brightness-70`.
    dim: bool,
}

struct Picture;

impl Asset for Picture {
    type Source = Wanted;
    type Output = Result<Decoded, ImageCacheError>;

    fn load(wanted: Wanted, cx: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        let (limit, edge) = if wanted.icon {
            (ICON_BYTES, ICON_EDGE)
        } else {
            (PICTURE_BYTES, PICTURE_EDGE)
        };
        let bytes = wanted.source.limited(limit, cx);
        let svg = cx.svg_renderer();
        async move {
            let decoded = async {
                let bytes = bytes.await?;
                let work = move || {
                    let mut decoded = decode(&bytes, edge, &svg)?;
                    if wanted.dim {
                        decoded.image = dimmed(&decoded.image);
                    }
                    Some(decoded)
                };
                crate::bridge::spawn(async move { tokio::task::spawn_blocking(work).await.ok()? })
                    .await
                    .flatten()
            };
            decoded
                .await
                .ok_or_else(|| ImageCacheError::Asset("image unavailable".into()))
        }
    }
}

fn dimmed(image: &RenderImage) -> Arc<RenderImage> {
    let size = image.size(0);
    let mut pixels = image.as_bytes(0).unwrap_or_default().to_vec();
    for pixel in pixels.as_chunks_mut::<4>().0 {
        for channel in &mut pixel[..3] {
            *channel = (f32::from(*channel) * 0.7) as u8;
        }
    }
    let (width, height) = (size.width.0 as u32, size.height.0 as u32);
    let buffer = image::RgbaImage::from_raw(width, height, pixels).unwrap_or_default();
    Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]))
}

/// What is decoded, the latest used last.
#[derive(Default)]
struct Kept {
    icons: VecDeque<Wanted>,
    pictures: VecDeque<Wanted>,
}

impl Global for Kept {}

type Loaded = Option<Result<Decoded, ImageCacheError>>;

fn load(wanted: &Wanted, window: &mut Window, cx: &mut App) -> Loaded {
    let kept = cx.default_global::<Kept>();
    let (order, most) = if wanted.icon {
        (&mut kept.icons, KEPT_ICONS)
    } else {
        (&mut kept.pictures, KEPT_PICTURES)
    };
    if order.back() != Some(wanted) {
        order.retain(|held| held != wanted);
        order.push_back(wanted.clone());
        if order.len() > most
            && let Some(oldest) = order.pop_front()
        {
            if let Some(Ok(decoded)) = cx.fetch_asset::<Picture>(&oldest) {
                cx.drop_image(decoded.image, Some(window));
            }
            cx.remove_asset::<Picture>(&oldest);
        }
    }
    window.use_asset::<Picture>(wanted, cx)
}

/// A picture as an [`ImageSource`], for the Markdown view.
pub fn image_source(source: Source) -> ImageSource {
    let wanted = Wanted {
        source,
        icon: false,
        dim: false,
    };
    ImageSource::Custom(Arc::new(move |window, cx| {
        load(&wanted, window, cx).map(|loaded| loaded.map(|decoded| decoded.image))
    }))
}

/// An icon of `size`, or `None` until it is there.
pub fn small(
    source: &Source,
    size: Pixels,
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let wanted = Wanted {
        source: source.clone(),
        icon: true,
        dim: !theme.is_dark(),
    };
    let image = load(&wanted, window, cx)?.ok()?.image;
    Some(
        img(ImageSource::Render(image))
            .size(size)
            .flex_none()
            .object_fit(ObjectFit::Contain)
            .rounded(dp(2.))
            .bg(theme.background)
            .when(theme.is_dark(), |icon| icon.opacity(0.7))
            .into_any_element(),
    )
}

/// The favicon of a site: its room while it loads, `None` when there is none.
pub fn favicon(
    source: &Source,
    size: Pixels,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let wanted = Wanted {
        source: source.clone(),
        icon: true,
        dim: false,
    };
    let frame = div().size(size).flex_none();
    Some(match load(&wanted, window, cx) {
        None => frame.into_any_element(),
        Some(loaded) => frame
            .child(
                img(ImageSource::Render(loaded.ok()?.image))
                    .size(size)
                    .rounded(dp(2.)),
            )
            .into_any_element(),
    })
}

/// `ChatMarkdownImage` standing alone: the picture within `most_high`, a 16:9 frame until it is
/// there, and why it is not. `gallery` is what a click leafs through.
#[allow(clippy::too_many_arguments)]
pub fn framed(
    id: SharedString,
    source: Option<&Source>,
    alt: &str,
    most_high: f32,
    gallery: impl Fn(&mut App) + 'static,
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let edge = theme.border.opacity(0.4);
    let loaded = source.and_then(|source| {
        let wanted = Wanted {
            source: source.clone(),
            icon: false,
            dim: false,
        };
        load(&wanted, window, cx)
    });
    if let Some(Ok(Decoded { image, natural })) = &loaded {
        let [width, height] = natural.map(|side| side.max(1.));
        let fit = (480. / width).min(most_high / height).min(1.);
        // The frame's line takes its room from the picture.
        let picture = img(ImageSource::Render(image.clone()))
            .size_full()
            .object_fit(ObjectFit::Contain)
            .rounded(crate::theme::radius() - px(1.));
        return div()
            .id(id)
            .w(dp(width * fit))
            .h(dp(height * fit))
            .max_w_full()
            .rounded(crate::theme::radius())
            .border_1()
            .border_color(edge)
            .child(picture)
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                cx.stop_propagation();
                gallery(cx);
            })
            .into_any_element();
    }
    let wide = (most_high * 16. / 9.).min(480.);
    div()
        .flex()
        .items_center()
        .justify_center()
        .w(dp(wide))
        .h(dp(wide * 9. / 16.))
        .max_w_full()
        .overflow_hidden()
        .rounded(crate::theme::radius())
        .border_1()
        .border_color(edge)
        .bg(theme.muted.opacity(0.6))
        .when(matches!(loaded, Some(Err(_))), |frame| {
            frame.child(unavailable(alt, theme).p_2())
        })
        .into_any_element()
}

/// `ChatMarkdownMediaUnavailableLabel`.
fn unavailable(alt: &str, theme: &Theme) -> Div {
    let label = if alt.is_empty() {
        t("Image unavailable").to_owned()
    } else {
        format!("{} · {alt}", t("Image unavailable"))
    };
    div()
        .flex()
        .items_center()
        .gap(dp(6.))
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(icon("triangle-alert", dp(14.), theme.muted_foreground))
        .child(div().min_w_0().child(label))
}

/// Opens `items` in the viewer, at the one from `source`.
pub fn open(items: Vec<(Source, String)>, source: &Source, cx: &mut App) {
    let index = items.iter().position(|(of, _)| of == source).unwrap_or(0);
    let items = items
        .into_iter()
        .map(|(source, name)| Item::linked(source, name))
        .collect();
    let session = cx.global::<crate::session::SessionHandle>().0.clone();
    session.update(cx, |_, cx| {
        cx.emit(crate::attachment_view::OpenAttachments { items, index });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_urls_are_read_like_a_browser_reads_them() {
        assert_eq!(
            embedded("image/png;base64,aGk=").as_deref(),
            Some(&b"hi"[..])
        );
        assert_eq!(
            embedded("image/svg+xml,%3Csvg/%3E").as_deref(),
            Some(&b"<svg/>"[..])
        );
        assert_eq!(embedded("image/png,%4"), None);
        assert!(Source::address("file:///etc/passwd").is_none());
        assert!(Source::address("javascript:alert(1)").is_none());
        assert!(Source::address("https://example.com/a.png").is_some());
    }
}
