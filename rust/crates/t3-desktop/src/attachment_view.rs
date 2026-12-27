//! Attachments opened from the composer or a message: images in the expanded viewer
//! (`ExpandedImageDialog.tsx`, `ZoomableImage.tsx`), files in their preview
//! (`AttachmentFilePreview.tsx`), which a draft shows as a dialog and a message in the right panel.

use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, BoxShadow, ClipboardItem, Context, Entity, EventEmitter,
    FocusHandle, Focusable, FontWeight, InteractiveElement, IntoElement, KeyDownEvent,
    ListAlignment, ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, Render, RenderImage, ScrollEvent, StatefulInteractiveElement,
    Styled, Task, Window, div, img, point, px,
};
use serde_json::json;

use crate::attachments::{self, Attachment, Sent, Source};
use crate::bridge;
use crate::files::Text;
use crate::files::table::TablePreview;
use crate::files::view::{self as files_view, Rendered};
use crate::i18n::t;
use crate::prefs::dp;
use crate::preview::{self, DocumentPreview};
use crate::settings::widgets::outline_button;
use crate::theme::{Theme, radius};
use crate::ui::Tipped as _;
use crate::ui::{icon, theme};

const MAX_ZOOM: f32 = 8.;
/// The viewer's longest side in memory; it is shown at most this sharp when zoomed in.
const VIEWER_EDGE: u32 = 4096;
/// Text past this is cut (`Preview limited to the first 1 MB`).
const TEXT_LIMIT: usize = 1024 * 1024;

#[derive(Clone)]
pub enum Origin {
    /// An unsent attachment, by its id in the composer.
    Draft(String, Source),
    Sent(Sent),
    /// A picture a preview already drew, with the size it counts as.
    Shown(Arc<RenderImage>, [f32; 2]),
    /// A picture a message or a tool call points at.
    Linked(crate::pictures::Source),
}

#[derive(Clone)]
pub struct Item {
    pub image: bool,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub origin: Origin,
}

impl From<&Attachment> for Item {
    fn from(attachment: &Attachment) -> Self {
        Self {
            image: attachment.image,
            name: attachment.name.clone(),
            mime: attachment.mime.clone(),
            size: attachment.size,
            origin: Origin::Draft(attachment.id.clone(), attachment.source.clone()),
        }
    }
}

impl Item {
    pub fn sent(image: bool, sent: Sent) -> Self {
        Self {
            image,
            name: sent.name.clone(),
            mime: sent.mime.clone(),
            size: sent.size,
            origin: Origin::Sent(sent),
        }
    }

    pub fn shown(name: String, image: Arc<RenderImage>, natural: [f32; 2]) -> Self {
        Self {
            image: true,
            name,
            mime: String::new(),
            size: 0,
            origin: Origin::Shown(image, natural),
        }
    }

    pub fn linked(source: crate::pictures::Source, name: String) -> Self {
        Self {
            image: true,
            name,
            mime: String::new(),
            size: 0,
            origin: Origin::Linked(source),
        }
    }

    /// The file's preview, for the kinds that have one.
    pub fn document(&self, cx: &App) -> Option<preview::Source> {
        let kind = preview::kind_of(&self.name, Some(&self.mime))?;
        let session = cx.global::<crate::session::SessionHandle>().0.read(cx);
        let (local, key) = match &self.origin {
            Origin::Draft(id, _) => (true, id.clone()),
            Origin::Sent(sent) => (session.on_this_machine(), sent.id.clone()),
            Origin::Shown(..) | Origin::Linked(_) => return None,
        };
        let item = self.clone();
        Some(preview::Source {
            name: self.name.clone(),
            kind,
            local,
            unavailable: None,
            save: (kind == t3_preview::protocol::Kind::Sound).then(|| {
                let item = self.clone();
                std::rc::Rc::new(move |cx: &mut App| save(&item, cx)) as preview::Save
            }),
            key,
            read: std::rc::Rc::new(move |limit, cx| {
                let size = item.size;
                let read = (size <= limit).then(|| item.read(cx));
                Box::pin(async move {
                    let bytes = match read {
                        Some(read) => read.await.ok_or(preview::ReadError::Unavailable)?,
                        None => return Err(preview::ReadError::TooLarge(Some(size))),
                    };
                    if bytes.len() as u64 > limit {
                        return Err(preview::ReadError::TooLarge(Some(bytes.len() as u64)));
                    }
                    Ok(bytes)
                })
            }),
        })
    }

    fn read(&self, cx: &App) -> impl Future<Output = Option<Arc<[u8]>>> + use<> {
        let origin = self.origin.clone();
        let session = cx.global::<crate::session::SessionHandle>().0.read(cx);
        let access = session
            .client()
            .cloned()
            .zip(session.media().map(|(base, _)| base.clone()));
        let linked = match &origin {
            Origin::Linked(source) => Some(source.bytes(cx)),
            _ => None,
        };
        let read = bridge::spawn(async move {
            match origin {
                Origin::Linked(_) => linked?.await.map(Into::into),
                Origin::Draft(_, source) => source.read().await,
                Origin::Sent(sent) => {
                    let (client, base) = access?;
                    attachments::fetch(client, base, sent).await.map(Into::into)
                }
                Origin::Shown(..) => None,
            }
        });
        async move { read.await.flatten() }
    }
}

/// Emitted by the session: the workspace shows these, starting at `index`.
pub struct OpenAttachments {
    pub items: Vec<Item>,
    pub index: usize,
}

/// Emitted by the session: a previewed file joins the composer's draft.
pub struct AttachFile {
    pub name: String,
    pub mime: String,
    pub bytes: Arc<[u8]>,
}

/// Saves an attachment where the user picks (`onFileDownload`).
pub fn save(item: &Item, cx: &mut App) {
    let downloads = std::env::var_os("HOME")
        .map(|home| std::path::PathBuf::from(home).join("Downloads"))
        .unwrap_or_default();
    let name = item.name.replace(['/', '\\'], "_");
    let prompt = cx.prompt_for_new_path(&downloads, Some(&name));
    let read = item.read(cx);
    cx.spawn(async move |cx| {
        let bytes = read.await;
        let Ok(Ok(Some(target))) = prompt.await else {
            return;
        };
        let saved = cx
            .background_spawn(async move {
                bytes.is_some_and(|bytes| std::fs::write(target, bytes).is_ok())
            })
            .await;
        if !saved {
            cx.update(|cx| {
                crate::toast::show(
                    crate::toast::Toast::new(crate::toast::Kind::Error, t("Could not save file"))
                        .description(t("Please try again.")),
                    cx,
                );
            });
        }
    })
    .detach();
}

/// `onAttachFile`: the sent file joins the draft again.
fn attach(item: &Item, cx: &mut App) {
    let read = item.read(cx);
    let (name, mime) = (item.name.clone(), item.mime.clone());
    cx.spawn(async move |cx| {
        let bytes = read.await;
        cx.update(|cx| match bytes {
            Some(bytes) => {
                let session = cx.global::<crate::session::SessionHandle>().0.clone();
                session.update(cx, |_, cx| cx.emit(AttachFile { name, mime, bytes }));
            }
            None => crate::toast::show(
                crate::toast::Toast::new(
                    crate::toast::Kind::Error,
                    tr!("Could not download {name}", name),
                )
                .description(t("The file could not be loaded. Try again.")),
                cx,
            ),
        });
    })
    .detach();
}

enum Picture {
    Loading,
    Ready(Arc<RenderImage>),
    Failed,
}

pub struct Lightbox {
    items: Vec<Item>,
    index: usize,
    picture: Picture,
    /// The size the picture counts as, where that is not its pixels.
    natural: Option<[f32; 2]>,
    zoom: f32,
    /// How far the zoomed image is scrolled under its viewport.
    pan: Point<Pixels>,
    drag: Option<(Point<Pixels>, Point<Pixels>)>,
    /// The press moved: its release is not a click.
    dragged: bool,
    /// The viewport as last laid out, to zoom about the pointer.
    viewport: std::rc::Rc<std::cell::Cell<gpui_kit::Bounds<Pixels>>>,
    focus: FocusHandle,
    task: Option<Task<()>>,
}

pub struct Closed;
impl EventEmitter<Closed> for Lightbox {}

impl Focusable for Lightbox {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl Lightbox {
    pub fn new(event: &OpenAttachments, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        cx.on_release(|this, cx| this.discard(None, cx)).detach();
        let mut view = Self {
            items: event.items.clone(),
            index: event.index,
            picture: Picture::Loading,
            natural: None,
            zoom: 1.,
            pan: Point::default(),
            drag: None,
            dragged: false,
            viewport: std::rc::Rc::default(),
            focus,
            task: None,
        };
        view.load(cx);
        view
    }

    /// Lets go of the picture's texture, unless a preview still shows it.
    fn discard(&mut self, window: Option<&mut Window>, cx: &mut App) {
        let shown = matches!(self.items[self.index].origin, Origin::Shown(..));
        if let Picture::Ready(image) = std::mem::replace(&mut self.picture, Picture::Loading)
            && Arc::strong_count(&image) <= 1 + usize::from(shown)
        {
            cx.drop_image(image, window);
        }
    }

    fn load(&mut self, cx: &mut Context<Self>) {
        self.zoom = 1.;
        self.pan = Point::default();
        if let Origin::Shown(image, _) = &self.items[self.index].origin {
            self.picture = Picture::Ready(image.clone());
            cx.notify();
            return;
        }
        let read = self.items[self.index].read(cx);
        let svg = cx.svg_renderer();
        self.natural = None;
        self.task = Some(cx.spawn(async move |this, cx| {
            let bytes = read.await;
            let picture = cx
                .background_spawn(
                    async move { crate::pictures::decode(&bytes?, VIEWER_EDGE, &svg) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                this.natural = picture.as_ref().map(|picture| picture.natural);
                this.picture =
                    picture.map_or(Picture::Failed, |picture| Picture::Ready(picture.image));
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn step(&mut self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.items.len() as isize;
        if count > 1 {
            self.discard(Some(window), cx);
            self.index = (self.index as isize + by).rem_euclid(count) as usize;
            self.load(cx);
        }
    }

    /// The image's size at zoom 1 and the box it is shown in.
    fn fitted(&self, image: &RenderImage, window: &Window) -> (f32, f32, f32, f32) {
        let pixels = image.size(0);
        let [width, height] = match &self.items[self.index].origin {
            Origin::Shown(_, natural) => *natural,
            // What was scaled down for memory shows as large as that.
            _ => match self.natural {
                Some(natural) if natural[0] < pixels.width.0 as f32 => natural,
                _ => [pixels.width.0 as f32, pixels.height.0 as f32],
            },
        };
        let view = window.viewport_size();
        let (view_w, view_h) = (f32::from(view.width), f32::from(view.height));
        let max_w = view_w * 0.92 - if view_w >= 640. { 96. } else { 0. };
        let max_h = (view_h * 0.86).min(view_h - 160.).max(1.);
        let fit = (max_w / width).min(max_h / height).min(1.);
        (width * fit, height * fit, max_w, max_h)
    }

    /// Zooms about `at` (the viewport's middle without one), keeping that spot still.
    fn zoom_to(
        &mut self,
        zoom: f32,
        at: Option<Point<Pixels>>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let Picture::Ready(image) = &self.picture else {
            return;
        };
        let zoom = zoom.clamp(1., MAX_ZOOM);
        if (zoom - self.zoom).abs() < f32::EPSILON {
            return;
        }
        let (width, height, max_w, max_h) = self.fitted(image, window);
        let size = |zoom: f32| ((width * zoom).min(max_w), (height * zoom).min(max_h));
        let (old, new) = (size(self.zoom), size(zoom));
        let bounds = self.viewport.get();
        let center = bounds.center();
        let at = at.unwrap_or(center);
        // The box grows about its middle, so a spot's distance from the middle stays.
        let anchor = |at: Pixels, center: Pixels, pan: Pixels, old: f32, new: f32| {
            let from_center = f32::from(at - center);
            let content = (f32::from(pan) + from_center + old / 2.) / self.zoom;
            px(content * zoom - from_center - new / 2.)
        };
        self.pan = point(
            anchor(at.x, center.x, self.pan.x, old.0, new.0),
            anchor(at.y, center.y, self.pan.y, old.1, new.1),
        );
        self.zoom = zoom;
        self.clamp_pan(window);
        cx.notify();
    }

    fn clamp_pan(&mut self, window: &Window) {
        let Picture::Ready(image) = &self.picture else {
            return;
        };
        let (width, height, max_w, max_h) = self.fitted(image, window);
        let over = |full: f32, max: f32| px((full * self.zoom - max).max(0.));
        self.pan = point(
            self.pan.x.clamp(px(0.), over(width, max_w)),
            self.pan.y.clamp(px(0.), over(height, max_h)),
        );
    }

    fn pan_by(&mut self, dx: f32, dy: f32, window: &Window, cx: &mut Context<Self>) {
        let before = self.pan;
        self.pan = point(self.pan.x + px(dx), self.pan.y + px(dy));
        self.clamp_pan(window);
        if self.pan != before {
            cx.notify();
        }
    }

    pub fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        if modifiers.control || modifiers.alt || modifiers.platform {
            return;
        }
        let zoomed = self.zoom > 1.;
        match event.keystroke.key.as_str() {
            "escape" => cx.emit(Closed),
            "left" if !zoomed => self.step(-1, window, cx),
            "right" if !zoomed => self.step(1, window, cx),
            "left" => self.pan_by(-40., 0., window, cx),
            "right" => self.pan_by(40., 0., window, cx),
            "up" => self.pan_by(0., -40., window, cx),
            "down" => self.pan_by(0., 40., window, cx),
            "enter" | "space" => {
                self.zoom_to(if zoomed { 1. } else { 2. }, None, window, cx);
            }
            "+" | "=" => self.zoom_to(self.zoom * 1.5, None, window, cx),
            "-" => self.zoom_to(self.zoom / 1.5, None, window, cx),
            "0" => self.zoom_to(1., None, window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    fn image(
        &self,
        image: &Arc<RenderImage>,
        theme: &Theme,
        window: &Window,
        cx: &Context<Self>,
    ) -> AnyElement {
        let (width, height, max_w, max_h) = self.fitted(image, window);
        let (full_w, full_h) = (width * self.zoom, height * self.zoom);
        let viewport = self.viewport.clone();
        div()
            .id("lightbox-image")
            .relative()
            .w(px(full_w.min(max_w)))
            .h(px(full_h.min(max_h)))
            .overflow_hidden()
            .rounded(radius())
            .bg(theme.background)
            .shadow(vec![
                BoxShadow {
                    color: theme.border.opacity(0.7),
                    offset: Point::default(),
                    blur_radius: px(0.),
                    spread_radius: px(1.),
                    inset: false,
                },
                crate::ui::css_shadow(gpui_kit::black().opacity(0.25), 25., 50., -12.),
            ])
            .map(|view| {
                if self.zoom <= 1. {
                    view.cursor(gpui_kit::CursorStyle::PointingHand)
                } else if self.drag.is_some() {
                    view.cursor_grabbing()
                } else {
                    view.cursor_grab()
                }
            })
            .child(
                gpui_kit::canvas(move |bounds, _, _| viewport.set(bounds), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .child(
                img(image.clone())
                    .absolute()
                    .rounded(if self.zoom <= 1. { radius() } else { px(0.) })
                    .left(-self.pan.x)
                    .top(-self.pan.y)
                    .w(px(full_w))
                    .h(px(full_h)),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.dragged = false;
                    this.drag = Some((event.position, this.pan));
                }),
            )
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                cx.stop_propagation();
                let delta = event.delta.pixel_delta(dp(16.));
                if event.modifiers.control {
                    let zoom = this.zoom * (f32::from(delta.y) * 0.01).exp();
                    this.zoom_to(zoom, Some(event.position), window, cx);
                } else {
                    this.pan_by(-f32::from(delta.x), -f32::from(delta.y), window, cx);
                }
            }))
            .into_any_element()
    }
}

/// `variant="media-close"` and `variant="media-navigation"` at `size="icon"`.
fn media_button(
    id: &'static str,
    glyph: &'static str,
    size: f32,
    filled: bool,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    div()
        .id(id)
        .absolute()
        .flex()
        .items_center()
        .justify_center()
        .size(dp(32.))
        .rounded(radius())
        .cursor_pointer()
        .map(|button| {
            if filled {
                button
                    .border_1()
                    .border_color(gpui_kit::white().opacity(0.2))
                    .bg(gpui_kit::black().opacity(0.65))
                    .hover(|style| style.bg(gpui_kit::black().opacity(0.8)))
            } else {
                button.hover(|style| style.bg(gpui_kit::white().opacity(0.1)))
            }
        })
        .child(icon(
            glyph,
            dp(size),
            gpui_kit::white().opacity(if filled { 1. } else { 0.9 }),
        ))
}

impl Render for Lightbox {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let item = &self.items[self.index];
        let caption = if self.items.len() > 1 {
            format!("{} ({}/{})", item.name, self.index + 1, self.items.len())
        } else {
            item.name.clone()
        };
        let body = match &self.picture {
            Picture::Loading => div().into_any_element(),
            Picture::Ready(image) => self.image(image, &theme, window, cx),
            Picture::Failed => div()
                .flex()
                .items_center()
                .justify_center()
                .w(dp(384.))
                .min_h(dp(160.))
                .p_6()
                .rounded(radius())
                .bg(theme.background)
                .text_sm()
                .text_color(theme.muted_foreground)
                .child(t(
                    "Image unavailable. The file may have been moved or deleted.",
                ))
                .into_any_element(),
        };
        let several = self.items.len() > 1;
        let failed = matches!(self.picture, Picture::Failed);
        let attach_button = matches!(item.origin, Origin::Sent(_)).then(|| {
            // `size="icon-micro" variant="overlay"`.
            div()
                .id("lightbox-attach")
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(dp(20.))
                .rounded(dp(6.))
                .bg(gpui_kit::black().opacity(0.7))
                .child(icon(
                    "message-square-plus",
                    dp(12.),
                    gpui_kit::white().opacity(0.65),
                ))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .tip(t("Add to chat"))
                .map(|button| {
                    if failed {
                        return button.opacity(0.64);
                    }
                    button
                        .cursor_pointer()
                        .hover(|style| style.bg(gpui_kit::black().opacity(0.9)))
                        .on_click(cx.listener(|this, _, _, cx| attach(&this.items[this.index], cx)))
                })
        });
        div()
            .id("lightbox")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui_kit::black().opacity(0.75))
            .occlude()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::key))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(Closed)),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                let Some((from, pan)) = this.drag else {
                    return;
                };
                let moved = event.position - from;
                if moved.magnitude() > 4. {
                    this.dragged = true;
                }
                if this.zoom > 1. {
                    this.pan = pan;
                    this.pan_by(-f32::from(moved.x), -f32::from(moved.y), window, cx);
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, event: &MouseUpEvent, window, cx| {
                    if this.drag.take().is_some() && !this.dragged {
                        let zoom = if this.zoom > 1. { 1. } else { 2. };
                        this.zoom_to(zoom, Some(event.position), window, cx);
                    }
                    cx.notify();
                }),
            )
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(gpui_kit::relative(0.92))
                    .h(gpui_kit::relative(0.92))
                    .child(
                        div().flex().flex_col().items_center().child(body).child(
                            div()
                                .mt_2()
                                .max_w(dp(640.))
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .text_xs()
                                .line_height(dp(16.))
                                .text_color(gpui_kit::white().opacity(0.8))
                                .child(div().min_w_0().truncate().child(caption))
                                .children(attach_button),
                        ),
                    )
                    .child(
                        media_button("lightbox-close", "x", 16., true)
                            .right_0()
                            .top_0()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Closed))),
                    )
                    .when(several, |frame| {
                        frame
                            .child(
                                div()
                                    .absolute()
                                    .left_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(dp(32.))
                                    .flex()
                                    .items_center()
                                    .child(
                                        media_button(
                                            "lightbox-previous",
                                            "chevron-left",
                                            20.,
                                            false,
                                        )
                                        .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                            cx.stop_propagation();
                                        })
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.step(-1, window, cx);
                                            }),
                                        ),
                                    ),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .right_0()
                                    .top_0()
                                    .bottom_0()
                                    .w(dp(32.))
                                    .flex()
                                    .items_center()
                                    .child(
                                        media_button("lightbox-next", "chevron-right", 20., false)
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation();
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.step(1, window, cx);
                                            })),
                                    ),
                            )
                    }),
            )
    }
}

enum Contents {
    Loading,
    Text(Arc<Text>),
    Document(Entity<DocumentPreview>),
    /// A format this app does not show.
    Unsupported,
    Failed,
}

pub enum PreviewEvent {
    Close,
    /// "Remove from draft", with the attachment's id.
    Remove(String),
}

/// `AttachmentFilePreview`: the subheader and the file's text, image or notice.
pub struct FilePreview {
    pub item: Item,
    contents: Contents,
    mode: Option<Rendered>,
    rendered: bool,
    table: Option<Entity<TablePreview>>,
    /// The preview's own word wrap, over the setting.
    wrap: Option<bool>,
    scroll_x: f32,
    copied: bool,
    lines: ListState,
    focus: FocusHandle,
    _task: Task<()>,
    copy_task: Option<Task<()>>,
}

impl EventEmitter<PreviewEvent> for FilePreview {}

impl Focusable for FilePreview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

fn contents(name: &str, bytes: &[u8]) -> Contents {
    let mut end = bytes.len().min(TEXT_LIMIT);
    // A cut inside a character would make the text look binary.
    while end < bytes.len() && end > 0 && bytes[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    match std::str::from_utf8(&bytes[..end]) {
        Ok(text) if !text.contains('\0') => Contents::Text(Arc::new(Text::new(
            name,
            &json!({"contents": text, "truncated": end < bytes.len()}),
        ))),
        _ => Contents::Unsupported,
    }
}

impl FilePreview {
    pub fn new(item: Item, cx: &mut Context<Self>) -> Self {
        let name = item.name.clone();
        let mode = Rendered::of(&name, Some(&item.mime));
        let shown = match item.document(cx) {
            Some(source) => Contents::Document(cx.new(|cx| DocumentPreview::new(source, cx))),
            None if preview::unsupported(&name) => Contents::Unsupported,
            None => Contents::Loading,
        };
        let read = matches!(shown, Contents::Loading).then(|| item.read(cx));
        let task = cx.spawn(async move |this, cx| {
            let Some(read) = read else {
                return;
            };
            let bytes = read.await;
            let contents = cx
                .background_spawn(async move {
                    bytes.map_or(Contents::Failed, |bytes| contents(&name, &bytes))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Contents::Text(text) = &contents {
                    this.lines.reset(text.lines.len());
                    if let Some(Rendered::Table(delimiter)) = this.mode {
                        let text = text.clone();
                        this.table = Some(cx.new(|cx| TablePreview::new(text, delimiter, cx)));
                    }
                }
                this.contents = contents;
                cx.notify();
            });
        });
        Self {
            item,
            contents: shown,
            mode,
            rendered: mode.is_some(),
            table: None,
            wrap: None,
            scroll_x: 0.,
            copied: false,
            lines: ListState::new(0, ListAlignment::Top, dp(400.)),
            focus: cx.focus_handle(),
            _task: task,
            copy_task: None,
        }
    }

    fn copy(&mut self, cx: &mut Context<Self>) {
        let Contents::Text(text) = &self.contents else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text.contents.clone()));
        self.copied = true;
        self.copy_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(2))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.copied = false;
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn word_wrap(&self, cx: &mut App) -> bool {
        self.wrap.unwrap_or_else(|| files_view::word_wrap(cx))
    }

    fn subheader(&self, wrap: bool, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let item = &self.item;
        let draft = match &item.origin {
            Origin::Draft(id, _) => Some(id.clone()),
            Origin::Sent(_) | Origin::Shown(..) | Origin::Linked(_) => None,
        };
        // `in-data-[preview-panel-mode=inline]`: sent files show in the right panel.
        let inline = draft.is_none();
        let text = match &self.contents {
            Contents::Text(text) => Some(text),
            _ => None,
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap_2()
            .px_3()
            .map(|row| {
                if inline {
                    row.h(dp(28.)).mb_3()
                } else {
                    row.h(dp(40.))
                        .border_b_1()
                        .border_color(theme.border.opacity(0.6))
                }
            })
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .text_xs()
                    .child(
                        div()
                            .flex_none()
                            .px(dp(2.))
                            .text_color(theme.muted_foreground)
                            .child(if draft.is_some() {
                                crate::i18n::meaning(0xb253_66e1_da67_a99e, "Draft")
                            } else {
                                t("Attachment")
                            }),
                    )
                    .child(
                        icon(
                            "chevron-right",
                            dp(14.),
                            theme.muted_foreground.opacity(0.6),
                        )
                        .mx_1(),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .px(dp(2.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child(item.name.clone()),
                    )
                    .child(
                        div()
                            .ml_2()
                            .flex_none()
                            .text_color(theme.muted_foreground)
                            .child(attachments::size_label(item.size)),
                    ),
            )
            .when(text.is_some() && !self.rendered, |row| {
                row.child(
                    files_view::wrap_action("preview-wrap", wrap, theme).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.wrap = Some(!wrap);
                            cx.notify();
                        },
                    )),
                )
            })
            .children(self.mode.filter(|_| text.is_some()).map(|mode| {
                mode.toggle("preview-rendered", self.rendered, theme)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.rendered = !this.rendered;
                        cx.notify();
                    }))
            }))
            .children(text.map(|text| {
                files_view::action(
                    "preview-copy",
                    if self.copied { "check" } else { "copy" },
                    if self.copied {
                        t("Copied")
                    } else if text.truncated {
                        t("Copy preview")
                    } else {
                        t("Copy contents")
                    },
                    None,
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| this.copy(cx)))
            }))
            .child(
                files_view::action("preview-save", "download", t("Save file"), None, theme)
                    .on_click(cx.listener(|this, _, _, cx| save(&this.item, cx))),
            )
            .when(inline, |row| {
                row.child(
                    files_view::action(
                        "preview-attach",
                        "message-square-plus",
                        t("Add to chat"),
                        None,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| attach(&this.item, cx))),
                )
            })
            .children(draft.map(|id| {
                files_view::action(
                    "preview-remove",
                    "trash-2",
                    t("Remove from draft"),
                    None,
                    theme,
                )
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(PreviewEvent::Remove(id.clone()));
                }))
            }))
            .when(matches!(item.origin, Origin::Draft(..)), |row| {
                row.child(
                    files_view::action("preview-close", "x", t("Close"), None, theme)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(PreviewEvent::Close))),
                )
            })
            .into_any_element()
    }

    fn notice(&self, title: &'static str, detail: String, theme: &Theme) -> gpui_kit::Div {
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap_1()
            .px_6()
            .text_center()
            .child(
                div()
                    .text_sm()
                    .line_height(dp(20.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(title),
            )
            .child(
                div()
                    .max_w(dp(384.))
                    .text_xs()
                    .line_height(dp(19.5))
                    .text_color(theme.muted_foreground)
                    .child(detail),
            )
    }
}

impl Render for FilePreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let wrap = self.word_wrap(cx);
        let body = match &self.contents {
            Contents::Loading => div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .child(icon("loader-circle", dp(24.), theme.muted_foreground))
                .into_any_element(),
            Contents::Text(text) if self.rendered => match &self.table {
                Some(table) => table.clone().into_any_element(),
                None if self.mode == Some(Rendered::Mermaid) => {
                    preview::diagram::file_view(&text.contents, window, &theme, cx)
                }
                None => files_view::rendered_markdown(text, 0., &theme),
            },
            Contents::Text(text) => {
                let view = cx.entity().downgrade();
                files_view::source_preview(
                    text.clone(),
                    self.lines.clone(),
                    (!wrap).then_some(self.scroll_x),
                    [0; 2],
                    |_, _| {},
                    move |scroll_x, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.scroll_x = scroll_x;
                            cx.notify();
                        });
                    },
                    &theme,
                )
            }
            Contents::Document(document) => document.clone().into_any_element(),
            Contents::Unsupported => {
                preview::unsupported_view(&self.item.name, &theme).into_any_element()
            }
            Contents::Failed => self
                .notice(
                    "Unable to load file.",
                    "The file may have been moved or deleted.".into(),
                    &theme,
                )
                .child(
                    outline_button("preview-retry", None, t("Try again"), false, &theme)
                        .mt_3()
                        .on_click(cx.listener(|this, _, _, cx| {
                            let focus = this.focus.clone();
                            *this = Self::new(this.item.clone(), cx);
                            this.focus = focus;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        };
        let cut = matches!(&self.contents, Contents::Text(text) if text.truncated);
        div()
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .size_full()
            .overflow_hidden()
            .bg(theme.background)
            .child(self.subheader(wrap, &theme, cx))
            .when(cut, |view| {
                view.child(
                    div()
                        .flex_none()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(theme.border.opacity(0.6))
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(tr!("Preview limited to the first 1 MB of a {size} byte file. Save the file to read it in full.", size = crate::locale::number(self.item.size))),
                )
            })
            .child(body)
    }
}

/// The draft file's preview as a dialog (`max-w-4xl`, `h-[min(85vh,52rem)]`).
pub fn dialog(preview: &Entity<FilePreview>, window: &Window, theme: &Theme) -> AnyElement {
    let close = preview.downgrade();
    let escape = preview.downgrade();
    let height = (f32::from(window.viewport_size().height) * 0.85).min(832.);
    div()
        .id("attachment-dialog")
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .p_4()
        .bg(crate::ui::backdrop(theme))
        .child(crate::ui::frost())
        .occlude()
        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
            let _ = close.update(cx, |_, cx| cx.emit(PreviewEvent::Close));
        })
        .on_key_down(move |event, _, cx| {
            if event.keystroke.key == "escape" {
                let _ = escape.update(cx, |_, cx| cx.emit(PreviewEvent::Close));
                cx.stop_propagation();
            }
        })
        .child(
            crate::dialog::card(theme)
                .max_w(dp(896.))
                .h(px(height))
                .overflow_hidden()
                .child(preview.clone()),
        )
        .into_any_element()
}
