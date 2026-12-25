//! `PreviewImageContent`: the size and zoom row, then the picture fitted with 16px around it.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AppContext as _, Context, InteractiveElement, IntoElement, ObjectFit, ParentElement, Render,
    RenderImage, Size, StatefulInteractiveElement, Styled, StyledImage, Task, Window, canvas, div,
    img, px,
};
use image::{Delay, Frame, RgbaImage, imageops};
use t3_preview::protocol::{Reply, Request};

use super::worker::{REQUEST_TIME, Worker};
use super::{border, device_pixels, texture, tool};
use crate::attachment_view::{Item, OpenAttachments};
use crate::files::view::action;
use crate::i18n::t;
use crate::locale;
use crate::prefs::dp;
use crate::ui::theme;

/// The widest a drawing is drawn; more is stretched.
const DRAWING_EDGE: f32 = 8192.;

pub enum Pixels {
    /// A still picture, and the same pixels to make smaller copies from.
    Still(Arc<RgbaImage>, Arc<RenderImage>),
    Animated(Arc<RenderImage>),
    /// An SVG file, drawn at the size it shows at.
    Drawing(Rc<Worker>),
}

impl Pixels {
    pub fn new(width: u32, height: u32, delays: &[u32], bytes: Vec<u8>) -> Option<Self> {
        if delays.is_empty() {
            let pixels = RgbaImage::from_raw(width, height, bytes)?;
            let texture = RenderImage::new(vec![Frame::new(pixels.clone())]);
            return Some(Self::Still(Arc::new(pixels), Arc::new(texture)));
        }
        let size = width as usize * height as usize * 4;
        if size == 0 || bytes.len() != size * delays.len() {
            return None;
        }
        let frames = bytes.chunks_exact(size).zip(delays);
        let frames: Option<Vec<Frame>> = frames
            .map(|(pixels, delay)| {
                let pixels = RgbaImage::from_raw(width, height, pixels.to_vec())?;
                let delay = Delay::from_numer_denom_ms(*delay, 1);
                Some(Frame::from_parts(pixels, 0, 0, delay))
            })
            .collect();
        Some(Self::Animated(Arc::new(RenderImage::new(frames?))))
    }
}

pub struct PictureView {
    name: String,
    natural: [f32; 2],
    pixels: Pixels,
    /// A copy of a drawing or large picture at the width it shows at, in device pixels.
    fitted: Option<(u32, Arc<RenderImage>)>,
    /// The width a copy is being made for.
    fitting: Option<u32>,
    /// `None` fits the picture; else its scale.
    zoom: Option<f32>,
    viewport: Rc<Cell<Option<Size<gpui_kit::Pixels>>>>,
    task: Task<()>,
}

impl PictureView {
    pub fn new(name: String, natural: [f32; 2], pixels: Pixels, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            if let Some((_, image)) = this.fitted.take() {
                cx.drop_image(image, None);
            }
            if let Pixels::Still(_, image) | Pixels::Animated(image) = &this.pixels {
                cx.drop_image(image.clone(), None);
            }
        })
        .detach();
        Self {
            name,
            natural: natural.map(|side| side.max(1.)),
            pixels,
            fitted: None,
            fitting: None,
            zoom: None,
            viewport: Rc::default(),
            task: Task::ready(()),
        }
    }

    fn fit(&self) -> f32 {
        let Some(size) = self.viewport.get() else {
            return 1.;
        };
        let room = |length: gpui_kit::Pixels| (f32::from(length).floor() - 32.).max(1.);
        1f32.min(room(size.width) / self.natural[0])
            .min(room(size.height) / self.natural[1])
    }

    /// The texture for this width on screen. One made for another width shows until it is there.
    fn texture(
        &mut self,
        width: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<Arc<RenderImage>> {
        let height = width * self.natural[1] / self.natural[0];
        let limit = DRAWING_EDGE / (width.max(height) * window.scale_factor());
        let wanted = device_pixels(width * limit.min(1.), window);
        let ready = self.fitted.as_ref().is_some_and(|(at, _)| *at == wanted);
        match &self.pixels {
            Pixels::Animated(image) => return Some(image.clone()),
            // The GPU samples four pixels: a picture drawn much smaller would shimmer.
            Pixels::Still(pixels, image) if wanted * 3 > pixels.width() * 2 => {
                return Some(image.clone());
            }
            Pixels::Still(pixels, _) if !ready && self.fitting != Some(wanted) => {
                let pixels = pixels.clone();
                let height = u64::from(pixels.height()) * u64::from(wanted);
                let height = (height / u64::from(pixels.width())).max(1) as u32;
                let made = cx.background_spawn(async move {
                    let small = imageops::thumbnail(pixels.as_ref(), wanted, height);
                    texture(wanted, height, small.into_raw())
                });
                self.make(wanted, made, cx);
            }
            Pixels::Drawing(worker) if !ready && self.fitting != Some(wanted) => {
                let drawn = worker.ask(
                    Request::Draw { width: wanted },
                    Arc::default(),
                    REQUEST_TIME,
                );
                let made = async move {
                    let (Reply::Picture { width, height, .. }, bytes) = drawn.await.ok()? else {
                        return None;
                    };
                    texture(width, height, bytes)
                };
                self.make(wanted, made, cx);
            }
            _ => {}
        }
        match (&self.fitted, &self.pixels) {
            (Some((_, image)), _) | (None, Pixels::Still(_, image)) => Some(image.clone()),
            _ => None,
        }
    }

    fn make(
        &mut self,
        width: u32,
        made: impl Future<Output = Option<Arc<RenderImage>>> + 'static,
        cx: &Context<Self>,
    ) {
        self.fitting = Some(width);
        self.task = cx.spawn(async move |this, cx| {
            let made = made.await;
            let _ = this.update(cx, |this, cx| {
                if let Some(image) = made
                    && let Some((_, old)) = this.fitted.replace((width, image))
                {
                    cx.drop_image(old, None);
                }
                cx.notify();
            });
        });
    }

    fn expand(&self, cx: &mut Context<Self>) {
        let image = match (&self.pixels, &self.fitted) {
            (Pixels::Still(_, image) | Pixels::Animated(image), _)
            | (Pixels::Drawing(_), Some((_, image))) => image.clone(),
            _ => return,
        };
        let items = vec![Item::shown(self.name.clone(), image, self.natural)];
        let session = cx.global::<crate::session::SessionHandle>().0.clone();
        session.update(cx, |_, cx| cx.emit(OpenAttachments { items, index: 0 }));
    }
}

impl Render for PictureView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let scale = self.zoom.unwrap_or_else(|| self.fit());
        let (width, height) = (self.natural[0] * scale, self.natural[1] * scale);
        let measured = self.viewport.get().is_some();
        let image = measured.then(|| self.texture(width, window, cx)).flatten();
        let viewport = self.viewport.clone();
        let view = cx.entity().downgrade();
        let set = |zoom: Option<f32>| {
            cx.listener(move |this: &mut Self, _: &gpui_kit::ClickEvent, _, cx| {
                this.zoom = zoom;
                cx.notify();
            })
        };
        let tools = div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                tool("zoom-out", "minus", t("Zoom out"), scale > 0.05, &theme)
                    .on_click(set(Some((scale / 1.25).max(0.05)))),
            )
            .child(
                div()
                    .min_w(dp(40.))
                    .flex()
                    .justify_center()
                    .child(format!("{}%", (scale * 100.).round())),
            )
            .child(
                tool("zoom-in", "plus", t("Zoom in"), scale < 8., &theme)
                    .on_click(set(Some((scale * 1.25).min(8.)))),
            )
            .child(
                action(
                    "zoom-fit",
                    "scan",
                    t("Fit image"),
                    Some(self.zoom.is_none()),
                    &theme,
                )
                .on_click(set(None)),
            )
            .child(
                action(
                    "zoom-actual",
                    "maximize",
                    t("Actual image size"),
                    Some(self.zoom == Some(1.)),
                    &theme,
                )
                .on_click(set(Some(1.))),
            );
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .min_h(dp(40.))
                    .px_3()
                    .py_1()
                    .border_b_1()
                    .border_color(border(&theme))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!(
                        "{} × {}",
                        locale::number(self.natural[0].round()),
                        locale::number(self.natural[1].round())
                    ))
                    .child(tools),
            )
            .child(
                div()
                    .id("files-image")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .child(
                        canvas(
                            move |bounds, window, cx| {
                                // The pane's size, for the fit scale; a change re-renders once.
                                if viewport.get() != Some(bounds.size) {
                                    viewport.set(Some(bounds.size));
                                    super::redraw(&view, window, cx);
                                }
                            },
                            |_, (), _, _| {},
                        )
                        .absolute()
                        .size_full(),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .min_w_full()
                            .min_h_full()
                            .w(px(width + 32.))
                            .h(px(height + 32.))
                            .p_4()
                            .child(
                                div()
                                    .id("files-picture")
                                    .flex_none()
                                    .w(px(width))
                                    .h(px(height))
                                    .cursor(gpui_kit::CursorStyle::PointingHand)
                                    .on_click(cx.listener(|this, _, _, cx| this.expand(cx)))
                                    .when_some(image, |frame, image| {
                                        frame.child(
                                            img(image).size_full().object_fit(ObjectFit::Fill),
                                        )
                                    }),
                            ),
                    ),
            )
    }
}
