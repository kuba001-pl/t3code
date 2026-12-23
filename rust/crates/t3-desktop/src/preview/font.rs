//! `FontViewer`: a sample of the font's letters, drawn by the worker at the pane's width.

use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FocusHandle, InteractiveElement, IntoElement, ParentElement, Render,
    RenderImage, ScrollHandle, StatefulInteractiveElement, Styled, Task, Window, canvas, div, img,
    px,
};
use t3_preview::protocol::{Reply, Request};

use super::worker::{REQUEST_TIME, Worker};
use super::{explained, hex, loading, no_preview, scroll_key, texture};
use crate::i18n::t;
use crate::ui::theme;

/// What a sample was drawn for: its width in device pixels and its colour.
type Look = (u32, String);

pub struct FontView {
    worker: Rc<Worker>,
    sample: Option<(Look, Arc<RenderImage>)>,
    drawing: Option<Look>,
    failed: Option<String>,
    width: f32,
    scroll: ScrollHandle,
    focus: FocusHandle,
    task: Task<()>,
}

impl FontView {
    pub fn new(worker: Rc<Worker>, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            if let Some((_, image)) = this.sample.take() {
                cx.drop_image(image, None);
            }
        })
        .detach();
        Self {
            worker,
            sample: None,
            drawing: None,
            failed: None,
            width: 0.,
            scroll: ScrollHandle::new(),
            focus: cx.focus_handle(),
            task: Task::ready(()),
        }
    }

    fn draw(&mut self, color: String, window: &Window, cx: &Context<Self>) {
        let scale = window.scale_factor();
        let look = ((self.width * scale) as u32, color.clone());
        let drawn = self.sample.as_ref().is_some_and(|(at, _)| *at == look);
        if self.width < 1. || drawn || self.drawing.as_ref() == Some(&look) {
            return;
        }
        let request = Request::Sample {
            width: self.width,
            scale,
            color,
        };
        let answer = self.worker.ask(request, Arc::default(), REQUEST_TIME);
        self.drawing = Some(look.clone());
        self.task = cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let _ = this.update(cx, |this, cx| {
                match answer {
                    Ok((Reply::Picture { width, height, .. }, bytes)) => {
                        let image = texture(width, height, bytes).map(|image| (look, image));
                        if let Some((_, old)) = std::mem::replace(&mut this.sample, image) {
                            cx.drop_image(old, None);
                        }
                    }
                    Ok((Reply::Error { failure }, _)) => this.failed = Some(explained(&failure)),
                    _ => this.failed = Some(t("The font is damaged or unsupported.").into()),
                }
                cx.notify();
            });
        });
    }
}

impl Render for FontView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        if let Some(message) = &self.failed {
            let detail = tr!("{error} Save it to open in another app.", error = message);
            return no_preview(detail, &theme).into_any_element();
        }
        self.draw(hex(theme.foreground, theme.background), window, cx);
        let view = cx.entity().downgrade();
        let measure = canvas(
            move |bounds, window, cx| {
                let width = f32::from(bounds.size.width);
                let _ = view.update(cx, |this, cx| {
                    if (this.width - width).abs() > 0.5 {
                        this.width = width;
                        super::redraw(&cx.entity().downgrade(), window, cx);
                    }
                });
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full();
        let scale = window.scale_factor();
        let body: AnyElement = match &self.sample {
            Some((_, image)) => {
                let size = image.size(0);
                img(image.clone())
                    .flex_none()
                    .w(px(size.width.0 as f32 / scale))
                    .h(px(size.height.0 as f32 / scale))
                    .into_any_element()
            }
            None => loading(&theme).into_any_element(),
        };
        div()
            .id("font-preview")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event, _, cx| {
                if scroll_key(event, &this.scroll) {
                    cx.stop_propagation();
                    cx.notify();
                }
            }))
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .child(measure)
            .map(|view| view.child(body))
            .into_any_element()
    }
}
