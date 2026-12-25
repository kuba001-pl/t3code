//! `OfficePages`, `WordDocument` and `Presentation`: Word pages and PowerPoint slides drawn by
//! the worker, one under the other at the width of the view.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Bounds, Context, CursorStyle, EventEmitter, FocusHandle, InteractiveElement,
    IntoElement, KeyDownEvent, ListAlignment, ListOffset, ListState, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, RenderImage,
    StatefulInteractiveElement, Styled, StyledImage, Task, WeakEntity, Window, canvas, div, fill,
    img, list, point, px, size,
};
use t3_preview::protocol::{LinkTarget, OfficePage, PageText, Reply, Request};

use super::document::measured;
use super::pdf::Failed;
use super::text_layer::{Spot, TextLayer};
use super::worker::{REQUEST_TIME, Worker};
use super::{device_pixels, explained, pager, plural, scroll_list, stopped_text, texture};
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::{css_shadow, theme};

const SETTLE: Duration = Duration::from_millis(150);

struct Drawn {
    /// The width it is drawn for, in device pixels.
    width: u32,
    image: Arc<RenderImage>,
}

pub struct PagesView {
    slides: bool,
    pages: Rc<Vec<OfficePage>>,
    worker: Rc<Worker>,
    drawn: HashMap<usize, Drawn>,
    drawing: HashMap<usize, (u32, Task<()>)>,
    failed: HashSet<usize>,
    layer: TextLayer,
    reading: HashMap<usize, Task<()>>,
    /// Where the pages in view are in the window.
    places: Rc<RefCell<HashMap<usize, Bounds<Pixels>>>>,
    room: Rc<Cell<Option<gpui_kit::Size<Pixels>>>>,
    list: ListState,
    /// The slide the row above the slides names, and the place its buttons scrolled to.
    page: usize,
    turned: Option<(usize, Pixels)>,
    following: Task<()>,
    focus: FocusHandle,
}

impl EventEmitter<Failed> for PagesView {}

/// The room above a page: `py-6` before the first, `gap-4` between them.
fn above(index: usize) -> Pixels {
    if index == 0 { dp(24.) } else { dp(16.) }
}

fn scale_of(page: &OfficePage, room: Pixels) -> f32 {
    ((room - px(48.)).max(px(1.)) / px(page.size[0].max(1.))).min(1.)
}

impl PagesView {
    pub fn new(
        slides: bool,
        pages: Vec<OfficePage>,
        worker: Rc<Worker>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|this, cx| {
            for (_, page) in this.drawn.drain() {
                cx.drop_image(page.image, None);
            }
        })
        .detach();
        Self {
            slides,
            list: ListState::new(pages.len(), ListAlignment::Top, dp(400.)),
            pages: Rc::new(pages),
            worker,
            drawn: HashMap::new(),
            drawing: HashMap::new(),
            failed: HashSet::new(),
            layer: TextLayer::default(),
            reading: HashMap::new(),
            places: Rc::default(),
            room: Rc::default(),
            page: 0,
            turned: None,
            following: Task::ready(()),
            focus: cx.focus_handle(),
        }
    }

    /// How tall a page and the room above it are, without a slide's notes.
    fn height(&self, index: usize, room: Pixels) -> Pixels {
        let page = &self.pages[index];
        above(index) + px(page.size[1]) * scale_of(page, room)
    }

    /// Draws the pages in view and a view further each way, and forgets the others.
    fn follow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(room) = self.room.get() else {
            return;
        };
        let top = self.list.logical_scroll_top();
        let (mut first, mut back) = (top.item_ix.min(self.pages.len()), top.offset_in_item);
        while first > 0 && back < room.height {
            first -= 1;
            back += self.height(first, room.width);
        }
        let (mut last, mut ahead) = (top.item_ix, -top.offset_in_item);
        while last < self.pages.len() && ahead < room.height * 2. {
            ahead += self.height(last, room.width);
            last += 1;
        }
        let near = |page: usize| (first..last).contains(&page);
        let gone: Vec<usize> = (self.drawn.keys().copied())
            .filter(|page| !near(*page))
            .collect();
        for page in gone {
            if let Some(page) = self.drawn.remove(&page) {
                cx.drop_image(page.image, Some(window));
            }
        }
        self.drawing.retain(|page, _| near(*page));
        self.reading.retain(|page, _| near(*page));
        self.places.borrow_mut().retain(|page, _| near(*page));
        self.layer.keep(near);
        // What shows comes first.
        for page in (top.item_ix.max(first)..last).chain(first..top.item_ix.min(last)) {
            let shown = &self.pages[page];
            let length = shown.size[0] * scale_of(shown, room.width);
            let wanted = device_pixels(length, window);
            let drawn = self.drawn.get(&page).map(|page| page.width);
            let drawing = self.drawing.get(&page).map(|(width, _)| *width);
            if drawn != Some(wanted) && drawing != Some(wanted) {
                let task = self.draw(page, wanted, drawn.is_some(), cx);
                self.drawing.insert(page, (wanted, task));
            }
            let read = self.layer.texts.contains_key(&page) || self.reading.contains_key(&page);
            if !self.slides && !read {
                let task = self.read(page, cx);
                self.reading.insert(page, task);
            }
        }
    }

    fn draw(&self, index: usize, width: u32, settle: bool, cx: &Context<Self>) -> Task<()> {
        let worker = self.worker.clone();
        cx.spawn(async move |this, cx| {
            if settle {
                cx.background_executor().timer(SETTLE).await;
            }
            let request = Request::Page { index, width };
            let answer = worker.ask(request, Arc::default(), REQUEST_TIME).await;
            let _ = this.update(cx, |this, cx| {
                let failure = match answer {
                    Ok((
                        Reply::Picture {
                            width: w,
                            height: h,
                            ..
                        },
                        bytes,
                    )) => {
                        let Some(image) = texture(w, h, bytes) else {
                            return;
                        };
                        this.failed.remove(&index);
                        if let Some(old) = this.drawn.insert(index, Drawn { width, image }) {
                            cx.drop_image(old.image, None);
                        }
                        cx.notify();
                        return;
                    }
                    Ok((Reply::Error { .. }, _)) if this.slides => {
                        this.failed.insert(index);
                        cx.notify();
                        return;
                    }
                    Ok((Reply::Error { failure }, _)) => explained(&failure),
                    Ok(_) => t("Could not render this Office document.").into(),
                    Err(stopped) => stopped_text(stopped, t3_preview::protocol::Kind::Office),
                };
                cx.emit(Failed(failure));
            });
        })
    }

    fn read(&self, index: usize, cx: &Context<Self>) -> Task<()> {
        let request = Request::PageText { index };
        let answer = self.worker.ask(request, Arc::default(), REQUEST_TIME);
        cx.spawn(async move |this, cx| {
            // A page whose text cannot be read still shows.
            let text = match answer.await {
                Ok((Reply::PageText(text), _)) => text,
                _ => PageText::default(),
            };
            let _ = this.update(cx, |this, cx| {
                this.layer.texts.insert(index, Rc::new(text));
                cx.notify();
            });
        })
    }

    /// Scrolls to a page, or to a height on it in the page's own pixels.
    fn show(&mut self, index: usize, down: f32) {
        let (Some(room), Some(page)) = (self.room.get(), self.pages.get(index)) else {
            return;
        };
        let within = above(index) - px(24.) + px(down * scale_of(page, room.width));
        // Before the page itself is the end of the one above it.
        self.list.scroll_to(ListOffset {
            item_ix: index,
            offset_in_item: within.max(px(0.)),
        });
        if within < px(0.) {
            self.list.scroll_by(within);
        }
    }

    fn open(&mut self, link: &LinkTarget, cx: &mut Context<Self>) {
        let name = match link {
            LinkTarget::Url(url) => return cx.open_url(url),
            LinkTarget::Page(page) => {
                self.show(*page, 0.);
                return cx.notify();
            }
            LinkTarget::Bookmark(name) => name.clone(),
        };
        let from = self.list.logical_scroll_top();
        let request = Request::Bookmark { name };
        let answer = self.worker.ask(request, Arc::default(), REQUEST_TIME);
        self.following = cx.spawn(async move |this, cx| {
            let Ok((Reply::Place { place: Some(place) }, _)) = answer.await else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                let now = this.list.logical_scroll_top();
                // Someone who scrolled on meanwhile stays where they are.
                if (now.item_ix, now.offset_in_item) == (from.item_ix, from.offset_in_item) {
                    this.show(place.0, place.1);
                    cx.notify();
                }
            });
        });
    }

    fn turn(&mut self, by: isize, cx: &mut Context<Self>) {
        self.page = (self.page.saturating_add_signed(by)).min(self.pages.len() - 1);
        self.show(self.page, 0.);
        let place = self.list.logical_scroll_top();
        self.turned = Some((place.item_ix, place.offset_in_item));
        cx.notify();
    }

    /// The slide in view, unless a button chose it and nothing has scrolled since.
    fn current(&mut self) -> usize {
        let top = self.list.logical_scroll_top();
        if self.turned == Some((top.item_ix, top.offset_in_item)) {
            return self.page;
        }
        self.turned = None;
        let last = self.pages.len() - 1;
        if self.list.is_scrolled_to_end() == Some(true) && top.item_ix + top_offset(top) > 0 {
            return last;
        }
        let view = self.list.viewport_bounds();
        let past = |index: usize| {
            let bounds = self.list.bounds_for_item(index);
            bounds.is_none_or(|bounds| bounds.bottom() > view.top() + px(24.))
        };
        (top.item_ix..=last)
            .find(|index| past(*index))
            .unwrap_or(last)
    }

    fn spot(&self, at: Point<Pixels>) -> Option<Spot> {
        let places = self.places.borrow();
        let away = |bounds: &Bounds<Pixels>| {
            let (above, below) = (bounds.top() - at.y, at.y - bounds.bottom());
            above.max(below).max(px(0.))
        };
        let (page, bounds) = places
            .iter()
            .min_by(|a, b| away(a.1).as_f32().total_cmp(&away(b.1).as_f32()))?;
        let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
        Some(Spot {
            page: *page,
            x: f32::from(at.x - bounds.left()) / width,
            y: f32::from(at.y - bounds.top()) / height,
            width,
            height,
        })
    }

    fn press(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.layer
            .press(self.spot(event.position), event.click_count);
        cx.notify();
    }

    fn drag(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.layer.drag(self.spot(event.position)) {
            cx.notify();
        }
    }

    fn release(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.layer.release() {
            cx.notify();
        }
    }

    fn key(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let command = modifiers.secondary(cx) && !modifiers.alt && !modifiers.shift;
        let handled = match event.keystroke.key.as_str() {
            "a" if command => {
                self.layer.select_all();
                true
            }
            "c" if command && self.layer.has_selection() => {
                self.layer.copy(cx);
                true
            }
            _ => scroll_list(event, &self.list),
        };
        if handled {
            cx.stop_propagation();
            cx.notify();
        }
    }
}

fn top_offset(top: ListOffset) -> usize {
    usize::from(top.offset_in_item > px(0.))
}

/// What a page shows, taken from the view for the list to draw.
struct Row {
    image: Option<Arc<RenderImage>>,
    marks: Vec<[f32; 4]>,
    text: Option<Rc<PageText>>,
    failed: bool,
}

#[allow(clippy::too_many_arguments)]
fn row(
    index: usize,
    row: Row,
    page: &OfficePage,
    room: Pixels,
    places: &Rc<RefCell<HashMap<usize, Bounds<Pixels>>>>,
    view: &WeakEntity<PagesView>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut gpui_kit::App,
) -> AnyElement {
    let scale = scale_of(page, room);
    let [width, height] = page.size.map(|side| px(side * scale));
    let links = row.text.iter().flat_map(|text| text.links.iter());
    let links = links.enumerate().map(|(at, link)| {
        let [x, y, w, h] = link.bounds;
        let (view, target) = (view.clone(), link.target.clone());
        div()
            .id(("page-link", index * 10_000 + at))
            .absolute()
            .left(width * x)
            .top(height * y)
            .w(width * w)
            .h(height * h)
            .cursor_pointer()
            .on_click(move |_, _, cx| {
                let _ = view.update(cx, |view, cx| {
                    if !view.layer.has_selection() {
                        view.open(&target, cx);
                    }
                });
            })
    });
    let (marks, paint) = (row.marks, theme.primary.opacity(0.3));
    let places = places.clone();
    let layer = canvas(
        move |bounds, _, _| {
            places.borrow_mut().insert(index, bounds);
        },
        move |bounds, (), window, _| {
            for [x, y, w, h] in marks {
                let mark = Bounds {
                    origin: bounds.origin + point(width * x, height * y),
                    size: size(width * w, height * h),
                };
                window.paint_quad(fill(mark, paint));
            }
        },
    );
    let sheet = div()
        .relative()
        .w(width)
        .h(height)
        .bg(gpui_kit::white())
        .shadow(vec![
            css_shadow(gpui_kit::black().opacity(0.1), 4., 6., -1.),
            css_shadow(gpui_kit::black().opacity(0.1), 2., 4., -2.),
        ])
        .children(row.image.map(|image| {
            let fit = gpui_kit::ObjectFit::Fill;
            img(image).absolute().inset_0().size_full().object_fit(fit)
        }))
        .child(layer.absolute().inset_0().size_full())
        .children(links)
        .when(page.hidden, |sheet| {
            let veil = gpui_kit::white().opacity(0.5);
            sheet.child(div().absolute().inset_0().bg(veil))
        })
        .when(row.failed, |sheet| {
            sheet.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .bg(theme.background.opacity(0.8))
                    .text_xs()
                    .text_color(theme.foreground)
                    .child(t("This slide could not be drawn.")),
            )
        });
    let notes = page.notes.as_ref().map(|notes| {
        let id = format!("slide-notes-{index}");
        let ink = theme.muted_foreground;
        let style = gpui_kit::StyleRefinement::default()
            .p_0()
            .bg(gpui_kit::transparent_black())
            .border_color(gpui_kit::transparent_black())
            .font_family(crate::prefs::ui_font())
            .text_size(dp(12.))
            .line_height(dp(16.))
            .text_color(ink);
        crate::work_log::selectable(&id, (notes, None), ink, style, &[], window, cx)
    });
    let footer = (page.hidden || notes.is_some()).then(|| {
        div()
            .flex()
            .flex_col()
            .gap_1()
            .text_xs()
            .text_color(theme.muted_foreground)
            .when(page.hidden, |footer| footer.child(t("Hidden slide")))
            .children(notes)
    });
    div()
        .flex()
        .w_full()
        .justify_center()
        .pt(above(index))
        .child(
            div()
                .flex()
                .flex_col()
                .flex_none()
                .gap_3()
                .w(width)
                .child(sheet)
                .children(footer),
        )
        .into_any_element()
}

impl Render for PagesView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        self.follow(window, cx);
        let count = self.pages.len();
        let details = if self.slides {
            plural(count, "slide", "slides")
        } else {
            plural(count, "page", "pages")
        };
        let turner = self.slides.then(|| {
            self.page = self.current();
            let label = tr!("Slide {page} of {count}", page = self.page + 1, count);
            super::subheader(pager(
                [t("Previous slide"), t("Next slide")],
                [self.page > 0, self.page + 1 < count],
                div().flex_1().text_center().child(label),
                &theme,
                cx,
                Self::turn,
            ))
        });
        let view = cx.entity().downgrade();
        let (pages, places) = (self.pages.clone(), self.places.clone());
        let (shades, room) = (theme.clone(), self.room.get().unwrap_or_default().width);
        let body = list(self.list.clone(), move |index, window, cx| {
            let taken = view.read_with(cx, |view, _| Row {
                image: view.drawn.get(&index).map(|page| page.image.clone()),
                marks: view.layer.marks(index),
                text: view.layer.texts.get(&index).cloned(),
                failed: view.failed.contains(&index),
            });
            let (Ok(taken), Some(page)) = (taken, pages.get(index)) else {
                return div().into_any_element();
            };
            let shown = row(
                index, taken, page, room, &places, &view, &shades, window, cx,
            );
            if index + 1 == pages.len() {
                return div().pb(dp(24.)).child(shown).into_any_element();
            }
            shown
        });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(super::details(&theme).child(format!("{details} · {}", t("Fit to width"))))
            .children(turner)
            .child(
                div()
                    .id("office-pages")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::key))
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .bg(theme.muted.opacity(0.6))
                    .when(self.layer.over_text, |area| area.cursor(CursorStyle::IBeam))
                    .on_mouse_down(MouseButton::Left, cx.listener(Self::press))
                    .on_mouse_move(cx.listener(Self::drag))
                    .on_mouse_up(MouseButton::Left, cx.listener(Self::release))
                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::release))
                    .child(measured(&self.room, cx))
                    .child(body.flex_1().min_h_0()),
            )
    }
}
