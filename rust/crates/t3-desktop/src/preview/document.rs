//! `DocumentPages`: the text and pictures of a document, a page or slide at a time.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::base::TextView;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AsyncApp, Context, FocusHandle, ImageCacheError, ImageSource,
    InteractiveElement, IntoElement, KeyDownEvent, ListAlignment, ListState, ParentElement, Pixels,
    Render, RenderImage, SharedString, SharedUri, Size, StatefulInteractiveElement, Styled, Task,
    Window, canvas, div, list, px,
};
use t3_preview::protocol::{DocumentPage, Reply, Request};

use super::notebook::html_style;
use super::worker::{REQUEST_TIME, Worker};
use super::{border, notice, pager, plural, redraw, scroll_list, texture, tool};
use crate::attachments::size_label;
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::theme;

/// What one page's pictures may take decoded.
const MAX_PIXELS: u64 = 64 * 1024 * 1024;

pub type Pictures = Arc<HashMap<String, Arc<RenderImage>>>;

pub struct DocumentView {
    slides: bool,
    /// The pieces of a page are one paragraph.
    joined: bool,
    pages: Vec<DocumentPage>,
    page: usize,
    zoom: f32,
    size: u64,
    pictures: Pictures,
    worker: Rc<Worker>,
    list: ListState,
    /// The size a page is laid out for.
    room: Rc<Cell<Option<Size<Pixels>>>>,
    font: SharedString,
    focus: FocusHandle,
    task: Task<()>,
}

/// The families a desktop's `system-ui` is, as far as they are known by name.
pub const SYSTEM_FONTS: [&str; 9] = [
    ".AppleSystemUIFont",
    "Segoe UI",
    "Noto Sans",
    "Adwaita Sans",
    "Cantarell",
    "Ubuntu",
    "DejaVu Sans",
    "Liberation Sans",
    "Inter",
];

/// The first of these families this machine has.
pub fn installed(families: &[&'static str], cx: &App) -> SharedString {
    let known = cx.text_system().all_font_names();
    let has = |family: &&&str| known.iter().any(|known| known == **family);
    let found = families.iter().find(has).copied();
    found.unwrap_or("Inter").into()
}

/// The pictures some pieces name, in order.
pub fn named_pictures(pieces: &[String]) -> Vec<usize> {
    let mut found = Vec::new();
    for piece in pieces {
        for (_, after) in piece.match_indices("src=\"picture:").map(|(at, mark)| {
            let after = &piece[at + mark.len()..];
            (at, after)
        }) {
            let index = after.split('"').next().and_then(|n| n.parse().ok());
            found.extend(index.filter(|index| !found.contains(index)));
        }
    }
    found
}

impl DocumentView {
    pub fn new(
        pages: Vec<DocumentPage>,
        [slides, joined]: [bool; 2],
        size: u64,
        worker: Rc<Worker>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|this, cx| {
            for picture in this.pictures.values() {
                cx.drop_image(picture.clone(), None);
            }
        })
        .detach();
        let mut this = Self {
            slides,
            joined,
            pages,
            page: 0,
            zoom: 1.,
            size,
            pictures: Arc::default(),
            worker,
            list: ListState::new(0, ListAlignment::Top, dp(400.)),
            room: Rc::default(),
            font: installed(&SYSTEM_FONTS, cx),
            focus: cx.focus_handle(),
            task: Task::ready(()),
        };
        this.show(0, cx);
        this
    }

    fn show(&mut self, page: usize, cx: &mut Context<Self>) {
        let Some(shown) = self.pages.get(page) else {
            return;
        };
        self.page = page;
        self.list.reset(shown.pieces.len().max(1));
        for picture in std::mem::take(&mut self.pictures).values() {
            cx.drop_image(picture.clone(), None);
        }
        let wanted = named_pictures(&shown.pieces);
        let worker = self.worker.clone();
        self.task = cx.spawn(async move |this, cx| {
            load_pictures(&worker, wanted, cx, |name, picture, cx| {
                let _ = this.update(cx, |this, cx| {
                    Arc::make_mut(&mut this.pictures).insert(name, picture);
                    this.list.remeasure();
                    cx.notify();
                });
            })
            .await;
        });
        cx.notify();
    }

    fn resize(&mut self, zoom: f32, cx: &mut Context<Self>) {
        self.zoom = zoom.clamp(0.5, 2.);
        self.list.remeasure();
        cx.notify();
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        if scroll_list(event, &self.list) {
            cx.stop_propagation();
            cx.notify();
        }
    }
}

/// Asks for a page's pictures one after another, as far as they fit in memory.
pub async fn load_pictures(
    worker: &Worker,
    wanted: Vec<usize>,
    cx: &mut AsyncApp,
    mut shown: impl FnMut(String, Arc<RenderImage>, &mut AsyncApp),
) {
    let mut room = MAX_PIXELS;
    for index in wanted {
        let request = Request::Image { index };
        let answer = worker.ask(request, Arc::default(), REQUEST_TIME).await;
        let picture = match answer {
            Ok((Reply::Picture { width, height, .. }, mut bytes)) => {
                let pixels = u64::from(width) * u64::from(height);
                let Some(left) = room.checked_sub(pixels) else {
                    continue;
                };
                room = left;
                // An animated picture stands still.
                bytes.truncate(pixels as usize * 4);
                texture(width, height, bytes)
            }
            Ok(_) => None,
            Err(_) => return,
        };
        if let Some(picture) = picture {
            shown(format!("picture:{index}"), picture, cx);
        }
    }
}

/// Keeps the size of the element it is in, and draws the view again when that changes.
pub fn measured<V: 'static>(
    room: &Rc<Cell<Option<Size<Pixels>>>>,
    cx: &Context<V>,
) -> impl IntoElement + use<V> {
    let room = room.clone();
    let view = cx.entity().downgrade();
    canvas(
        move |bounds, window, cx| {
            if room.replace(Some(bounds.size)) != Some(bounds.size) {
                redraw(&view, window, cx);
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .size_full()
}

/// Where a page's text finds its pictures; one that has not come yet takes no room.
pub fn picture_source(
    pictures: Pictures,
) -> impl Fn(&SharedUri) -> ImageSource + Send + Sync + 'static {
    move |uri| {
        let picture = pictures.get(uri.as_ref()).cloned();
        ImageSource::Custom(Arc::new(move |_, _| {
            Some(picture.clone().ok_or(ImageCacheError::Asset("".into())))
        }))
    }
}

/// The row with what is open and the size it is read at.
pub fn reading_tools<V: 'static>(
    details: String,
    zoom: f32,
    theme: &Theme,
    cx: &Context<V>,
    resize: fn(&mut V, f32, &mut Context<V>),
) -> AnyElement {
    let step = |id, glyph, label, enabled: bool, to: f32| {
        tool(id, glyph, label, enabled, theme).when(enabled, |button| {
            button.on_click(cx.listener(move |this, _, _, cx| resize(this, to, cx)))
        })
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .min_h(dp(40.))
        .px_3()
        .py_1()
        .border_b_1()
        .border_color(border(theme))
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
        .child(div().flex_1().min_w_0().child(details))
        .child(step(
            "document-smaller",
            "minus",
            t("Decrease reading size"),
            zoom > 0.5,
            zoom - 0.25,
        ))
        .child(
            div()
                .min_w(dp(40.))
                .text_center()
                .child(format!("{}%", (zoom * 100.).round())),
        )
        .child(step(
            "document-larger",
            "plus",
            t("Increase reading size"),
            zoom < 2.,
            zoom + 0.25,
        ))
        .child(step(
            "document-size-reset",
            "rotate-ccw",
            t("Reset reading size"),
            zoom != 1.,
            1.,
        ))
        .into_any_element()
}

impl Render for DocumentView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let count = self.pages.len();
        let pages = if self.slides {
            plural(count, "slide", "slides")
        } else {
            plural(count, "page", "pages")
        };
        let details = format!("{pages} · {}", size_label(self.size));
        let pager = (count > 1).then(|| {
            let page = self.page + 1;
            let label = if self.slides {
                tr!("Slide {number} of {count}", number = page, count)
            } else {
                tr!("Page {page} of {count}", page, count)
            };
            let label = div().flex_1().text_center().child(label);
            let titles = if self.slides {
                [t("Previous slide"), t("Next slide")]
            } else {
                [t("Previous page"), t("Next page")]
            };
            let ends = [self.page > 0, self.page + 1 < count];
            let turn = |this: &mut Self, by: isize, cx: &mut Context<Self>| {
                this.show(this.page.saturating_add_signed(by), cx);
            };
            pager(titles, ends, label, &theme, cx, turn)
        });
        let pieces = self.pages.get(self.page).map(|page| page.pieces.clone());
        let pieces = pieces.unwrap_or_default();
        let (page, zoom, joined) = (self.page, self.zoom, self.joined);
        let pictures = self.pictures.clone();
        let bounds = self.room.get().unwrap_or_default();
        let style = html_style(&theme, 15. * zoom, !self.joined);
        let shades = theme.clone();
        let body = list(self.list.clone(), move |index, _, _| {
            let last = index + 1 >= pieces.len();
            let narrow = bounds.width <= px(420.);
            let (margin, side, inset) = if narrow {
                (dp(12.), dp(12.), dp(20.))
            } else {
                (dp(20.), dp(20.), dp(32.))
            };
            // The margin of the first and the last paragraph.
            let block = dp(15. * zoom);
            let html = pieces.get(index).cloned().unwrap_or_default();
            let apart = index > 0 && (!joined || html.starts_with("<hr>"));
            let pictures = pictures.clone();
            let id = SharedString::from(format!("document-{page}-{index}"));
            let text = TextView::html(id, html)
                .style(style.clone())
                .link(|_, _| None)
                .image_source(picture_source(pictures));
            div()
                .flex()
                .w_full()
                .justify_center()
                .px(side)
                .when(index == 0, |row| row.pt(margin))
                .when(last, |row| row.pb(margin))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .max_w(dp(860. * zoom))
                        .px(inset)
                        .when(index == 0, |card| card.pt(inset + block))
                        .when(apart, |card| card.pt(dp(15. * zoom)))
                        .when(last, |card| card.pb(inset + block))
                        .when(pieces.len() <= 1, |card| {
                            card.min_h(bounds.height - margin * 2.)
                        })
                        .bg(shades.card)
                        .text_size(dp(15. * zoom))
                        .line_height(dp(24.75 * zoom))
                        .text_color(shades.foreground)
                        .child(text),
                )
                .into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(pager)
            .child(notice(
                t("Text and images. Layout and embedded objects may differ from the original."),
                &theme,
            ))
            .child(reading_tools(details, self.zoom, &theme, cx, Self::resize))
            .child(
                div()
                    .id("document")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::key))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .font_family(self.font.clone())
                    .bg(theme.background)
                    .child(measured(&self.room, cx))
                    .child(body.flex_1().min_h_0()),
            )
    }
}
