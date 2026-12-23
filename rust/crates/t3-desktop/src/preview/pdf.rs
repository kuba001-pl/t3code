//! `PdfViewer`: pages drawn by the worker at the width they show at, with their text to select,
//! copy and find, and their links.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext, Bounds, ClipboardItem, Context, CursorStyle, Entity, EventEmitter,
    FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render, RenderImage, ScrollEvent,
    ScrollHandle, StatefulInteractiveElement, Styled, Subscription, Task, Window, canvas, div,
    fill, img, point, px, rgba, size,
};
use t3_preview::find::match_runs;
use t3_preview::protocol::{Failure, LinkTarget, PageText, Reply, Request};

use super::worker::{OPEN_TIME, REQUEST_TIME, Worker};
use super::{border, scroll_key, texture, tool};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::ghost_button;
use crate::theme::Theme;
use crate::ui::{css_shadow, theme};

const GAP: f32 = 16.;
const ZOOM: (f32, f32, f32) = (0.25, 3., 0.25);
/// A page is redrawn once its width has stayed the same this long.
const SETTLE: Duration = Duration::from_millis(150);
const FIND_DELAY: Duration = Duration::from_millis(250);
/// `8 * 1024 * 1024` pixels at most in one page.
const PAGE_PIXELS: f32 = 8_388_608.;
const PLACES: usize = 50;

#[derive(Clone, Copy)]
struct Place {
    page: usize,
    /// How far into the page, and across, at `width`.
    offset: f32,
    left: f32,
    zoom: Option<f32>,
    width: f32,
}

thread_local! {
    /// `positions`: where recently closed documents were.
    static PLACES_LEFT: RefCell<Vec<(String, Place)>> = const { RefCell::new(Vec::new()) };
}

/// The document cannot go on; the reason to show instead.
pub struct Failed(pub String);

struct Page {
    /// The width it is drawn for, in device pixels.
    width: u32,
    image: Arc<RenderImage>,
}

/// A character of a page: its run and its place in the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Caret {
    page: usize,
    run: usize,
    at: usize,
}

struct Find {
    input: Entity<InputState>,
    query: String,
    /// The pages that hold the text, once searched.
    pages: Vec<usize>,
    at: usize,
    searching: bool,
    error: Option<String>,
    _typed: Subscription,
    task: Task<()>,
}

pub struct PdfView {
    key: String,
    worker: Rc<Worker>,
    save: Option<super::Save>,
    page_width: f32,
    ratios: Vec<f32>,
    zoom: Option<f32>,
    pages: HashMap<usize, Page>,
    texts: HashMap<usize, Rc<PageText>>,
    /// What each page is being drawn at.
    drawing: HashMap<usize, (u32, Task<()>)>,
    reading: HashMap<usize, Task<()>>,
    /// The page width of the last frame, which the scroll position belongs to.
    laid: f32,
    place: Option<Place>,
    viewport: Rc<Cell<Bounds<Pixels>>>,
    scroll: ScrollHandle,
    find: Option<Find>,
    selection: Option<(Caret, Caret)>,
    selecting: bool,
    over_text: bool,
    focus: FocusHandle,
}

impl EventEmitter<Failed> for PdfView {}

fn offsets(ratios: &[f32], width: f32) -> Vec<f32> {
    let mut offsets = Vec::with_capacity(ratios.len() + 1);
    let mut end = GAP;
    offsets.push(end);
    for ratio in ratios {
        end += width * ratio + GAP;
        offsets.push(end);
    }
    offsets
}

/// `currentPdfPage`.
fn current(offsets: &[f32], top: f32) -> usize {
    let ends = &offsets[1..];
    let page = ends.partition_point(|end| *end <= top + GAP + 1.);
    page.min(ends.len().saturating_sub(1))
}

/// `pdfResizedScrollTop`: where the place at `top` lands when the pages change width.
fn resized(ratios: &[f32], top: f32, from: f32, to: f32) -> f32 {
    let old = offsets(ratios, from);
    let page = current(&old, top);
    restored(ratios, to, page, top - (old[page] - GAP), from)
}

/// `pdfRestoredScrollTop`.
fn restored(ratios: &[f32], width: f32, page: usize, offset: f32, saved: f32) -> f32 {
    let page = page.min(ratios.len().saturating_sub(1));
    let within = (offset * width / saved).min((width * ratios[page] - 1.).max(0.));
    offsets(ratios, width)[page] - GAP + within
}

impl PdfView {
    pub fn new(
        key: String,
        page_width: f32,
        ratios: Vec<f32>,
        worker: Rc<Worker>,
        save: Option<super::Save>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(|this, cx| {
            this.remember();
            for (_, page) in this.pages.drain() {
                cx.drop_image(page.image, None);
            }
        })
        .detach();
        let place = PLACES_LEFT.with_borrow(|places| {
            let place = places.iter().find(|(of, _)| *of == key);
            place.map(|(_, place)| *place)
        });
        Self {
            key,
            worker,
            save,
            page_width: page_width.max(1.),
            ratios,
            zoom: place.and_then(|place| place.zoom),
            pages: HashMap::new(),
            texts: HashMap::new(),
            drawing: HashMap::new(),
            reading: HashMap::new(),
            laid: 0.,
            place,
            viewport: Rc::default(),
            scroll: ScrollHandle::new(),
            find: None,
            selection: None,
            selecting: false,
            over_text: false,
            focus: cx.focus_handle(),
        }
    }

    fn remember(&self) {
        if self.key.is_empty() || self.laid <= 0. {
            return;
        }
        let offsets = offsets(&self.ratios, self.laid);
        let page = current(&offsets, self.top());
        let place = Place {
            page,
            offset: (self.top() - (offsets[page] - GAP)).max(0.),
            left: -f32::from(self.scroll.offset().x),
            zoom: self.zoom,
            width: self.laid,
        };
        PLACES_LEFT.with_borrow_mut(|places| {
            places.retain(|(key, _)| *key != self.key);
            places.push((self.key.clone(), place));
            if places.len() > PLACES {
                places.remove(0);
            }
        });
    }

    fn top(&self) -> f32 {
        -f32::from(self.scroll.offset().y)
    }

    fn set_scroll(&self, left: f32, top: f32) {
        self.scroll
            .set_offset(point(px(-left.max(0.)), px(-top.max(0.))));
    }

    /// What the pages have beside the room the web keeps for a scroll bar.
    fn room(&self) -> f32 {
        f32::from(self.viewport.get().size.width) - 6.
    }

    /// `pdfPageWidth`: the scale and the pages' width for a viewport this wide.
    fn sizes(&self) -> (f32, f32) {
        let fit = (self.room() - 2. * GAP).max(1.);
        match self.zoom {
            Some(zoom) => (zoom, self.page_width * zoom),
            None => (fit / self.page_width, fit),
        }
    }

    /// The pages' left edge.
    fn left(&self, width: f32) -> f32 {
        ((self.room() - width) / 2.).max(GAP)
    }

    fn show_page(&self, page: usize, cx: &mut Context<Self>) {
        let offsets = offsets(&self.ratios, self.sizes().1);
        let top = offsets.get(page).map_or(0., |top| top - GAP);
        self.set_scroll(-f32::from(self.scroll.offset().x), top);
        cx.notify();
    }

    fn step_page(&self, by: isize, window: &mut Window, cx: &mut Context<Self>) {
        let offsets = offsets(&self.ratios, self.sizes().1);
        let page = current(&offsets, self.top()).saturating_add_signed(by);
        if page < self.ratios.len() {
            self.show_page(page, cx);
        }
        window.focus(&self.focus, cx);
    }

    /// Zooms about `at` in the window, or about the top of the view.
    fn set_zoom(&mut self, zoom: Option<f32>, at: Option<Point<Pixels>>, cx: &mut Context<Self>) {
        let (_, from) = self.sizes();
        let bounds = self.viewport.get();
        let across = at.map_or(0., |at| f32::from(at.x - bounds.left()));
        let down = at.map_or(0., |at| f32::from(at.y - bounds.top()));
        let left = -f32::from(self.scroll.offset().x) + across - self.left(from);
        let top = self.top() + down;
        let old = offsets(&self.ratios, from);
        let page = current(&old, top);
        self.zoom = zoom.map(|zoom| zoom.clamp(ZOOM.0, ZOOM.1));
        let (_, width) = self.sizes();
        let new = offsets(&self.ratios, width);
        let ratio = width / from;
        let (left, top) = match at {
            Some(_) => (
                self.left(width) + left * ratio - across,
                new[page] + (top - old[page]) * ratio - down,
            ),
            None => (
                -f32::from(self.scroll.offset().x),
                new[page] - GAP + (top - (old[page] - GAP)) * ratio,
            ),
        };
        self.laid = width;
        self.set_scroll(if zoom.is_none() { 0. } else { left }, top);
        cx.notify();
    }

    fn step_zoom(&mut self, by: f32, window: &mut Window, cx: &mut Context<Self>) {
        let (scale, _) = self.sizes();
        self.set_zoom(Some(scale + by * ZOOM.2), None, cx);
        window.focus(&self.focus, cx);
    }

    /// Draws what is in view at its width, and forgets what is far from it.
    fn follow(&mut self, offsets: &[f32], width: f32, window: &mut Window, cx: &mut Context<Self>) {
        let height = f32::from(self.viewport.get().size.height);
        let top = self.top();
        let near =
            |page: usize| offsets[page + 1] >= top - height && offsets[page] <= top + height * 3.;
        let gone: Vec<usize> = (self.pages.keys().copied())
            .filter(|page| !near(*page))
            .collect();
        for page in gone {
            if let Some(page) = self.pages.remove(&page) {
                cx.drop_image(page.image, Some(window));
            }
        }
        self.drawing.retain(|page, _| near(*page));
        self.reading.retain(|page, _| near(*page));
        let selected = |page: &usize| {
            (self.selection).is_some_and(|(a, b)| (a.min(b).page..=a.max(b).page).contains(page))
        };
        self.texts.retain(|page, _| near(*page) || selected(page));
        let mut pages: Vec<usize> = (0..self.ratios.len()).filter(|page| near(*page)).collect();
        // What shows comes first.
        pages.sort_by_key(|page| offsets[page + 1] < top || offsets[*page] > top + height);
        for page in pages {
            let area = width * width * self.ratios[page];
            let ratio = window.scale_factor().min(2.);
            let ratio = ratio.min((PAGE_PIXELS / area.max(1.)).sqrt());
            let wanted = (width * ratio).ceil() as u32;
            let drawn = self.pages.get(&page).map(|page| page.width);
            let drawing = self.drawing.get(&page).map(|(width, _)| *width);
            if drawn != Some(wanted) && drawing != Some(wanted) {
                let task = self.draw(page, wanted, drawn.is_some(), cx);
                self.drawing.insert(page, (wanted, task));
            }
            if !self.texts.contains_key(&page) && !self.reading.contains_key(&page) {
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
                let image = match answer {
                    Ok((Reply::Picture { width, height, .. }, bytes)) => {
                        texture(width, height, bytes)
                    }
                    Ok((Reply::Error { failure }, _)) => {
                        cx.emit(Failed(failure.text()));
                        return;
                    }
                    _ => None,
                };
                let Some(image) = image else {
                    cx.emit(Failed(Failure::PdfPage.text()));
                    return;
                };
                if let Some(old) = this.pages.insert(index, Page { width, image }) {
                    cx.drop_image(old.image, None);
                }
                cx.notify();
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
                this.texts.insert(index, Rc::new(text));
                cx.notify();
            });
        })
    }

    fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(find) = &self.find {
            find.input.update(cx, |input, cx| {
                input.focus(window, cx);
                input.select_all(window, cx);
            });
            return;
        }
        let input = cx.new(|cx| InputState::new(window, cx).placeholder(t("Find in PDF")));
        input.update(cx, |input, cx| input.focus(window, cx));
        let typed = cx.subscribe(&input, |this, input, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                let query = input.read(cx).value().to_string();
                this.search(query, cx);
            }
            InputEvent::PressEnter { .. } => this.next_match(cx),
            _ => {}
        });
        self.find = Some(Find {
            input,
            query: String::new(),
            pages: Vec::new(),
            at: 0,
            searching: false,
            error: None,
            _typed: typed,
            task: Task::ready(()),
        });
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.find = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn search(&mut self, query: String, cx: &mut Context<Self>) {
        let worker = self.worker.clone();
        let Some(find) = &mut self.find else {
            return;
        };
        find.query.clone_from(&query);
        find.pages.clear();
        find.at = 0;
        find.error = None;
        find.searching = false;
        cx.notify();
        if query.trim().is_empty() {
            find.task = Task::ready(());
            return;
        }
        find.task = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(FIND_DELAY).await;
            let _ = this.update(cx, |this, cx| {
                if let Some(find) = &mut this.find {
                    find.searching = true;
                    cx.notify();
                }
            });
            let request = Request::Find { query };
            let answer = worker.ask(request, Arc::default(), OPEN_TIME).await;
            let _ = this.update(cx, |this, cx| {
                let Some(find) = &mut this.find else {
                    return;
                };
                find.searching = false;
                match answer {
                    Ok((Reply::Found { pages }, _)) => find.pages = pages,
                    Ok((Reply::Error { failure }, _)) => find.error = Some(failure.text()),
                    _ => find.error = Some(t("Could not search this PDF.").into()),
                }
                if let Some(first) = find.pages.first().copied() {
                    this.show_page(first, cx);
                }
                cx.notify();
            });
        });
    }

    fn next_match(&mut self, cx: &mut Context<Self>) {
        let Some(find) = self.find.as_mut().filter(|find| !find.pages.is_empty()) else {
            return;
        };
        find.at = (find.at + 1) % find.pages.len();
        let page = find.pages[find.at];
        self.show_page(page, cx);
    }

    /// The character at a place in the window. Without `near`, only one the pointer is over.
    fn caret(&self, at: Point<Pixels>, near: bool) -> Option<Caret> {
        let bounds = self.viewport.get();
        let (_, width) = self.sizes();
        let offsets = offsets(&self.ratios, width);
        let y = f32::from(at.y - bounds.top()) + self.top();
        let x = f32::from(at.x - bounds.left()) - f32::from(self.scroll.offset().x);
        let page = offsets.partition_point(|top| *top <= y).saturating_sub(1);
        let page = page.min(self.ratios.len().saturating_sub(1));
        let height = width * self.ratios.get(page)?;
        let (x, y) = ((x - self.left(width)) / width, (y - offsets[page]) / height);
        let text = self.texts.get(&page)?;
        let outside =
            |at: f32, start: f32, length: f32| (start - at).max(at - start - length).max(0.);
        let far = |[left, top, wide, tall]: [f32; 4]| {
            // Lines count more than the distance along one.
            outside(y, top, tall) * height * 8. + outside(x, left, wide) * width
        };
        let runs = text.runs.iter().enumerate();
        let (run, distance) = runs
            .map(|(index, run)| (index, far(run.bounds)))
            .min_by(|a, b| a.1.total_cmp(&b.1))?;
        if !near && distance > 0. {
            return None;
        }
        let [left, _, wide, _] = text.runs[run].bounds;
        let within = (x - left) / wide.max(f32::EPSILON);
        let edges = &text.runs[run].edges;
        let mut start = 0.;
        let at = edges.iter().position(|edge| {
            let middle = f32::midpoint(start, *edge);
            start = *edge;
            within < middle
        });
        Some(Caret {
            page,
            run,
            at: at.unwrap_or(edges.len()),
        })
    }

    /// The selected part of a run, as character places.
    fn selected(&self, page: usize, run: usize, length: usize) -> Option<(usize, usize)> {
        let (a, b) = self.selection?;
        let (start, end) = (a.min(b), a.max(b));
        let here = (page, run);
        if here < (start.page, start.run) || here > (end.page, end.run) {
            return None;
        }
        let from = if here == (start.page, start.run) {
            start.at
        } else {
            0
        };
        let to = if here == (end.page, end.run) {
            end.at
        } else {
            length
        };
        (from < to).then_some((from, to))
    }

    fn select_all(&mut self, cx: &mut Context<Self>) {
        let first = self.texts.iter().filter(|(_, text)| !text.runs.is_empty());
        let pages: Vec<usize> = first.map(|(page, _)| *page).collect();
        let (Some(first), Some(last)) = (pages.iter().min(), pages.iter().max()) else {
            return;
        };
        let runs = &self.texts[last].runs;
        let start = Caret {
            page: *first,
            run: 0,
            at: 0,
        };
        let end = Caret {
            page: *last,
            run: runs.len() - 1,
            at: runs[runs.len() - 1].edges.len(),
        };
        self.selection = Some((start, end));
        cx.notify();
    }

    fn copy(&self, cx: &mut Context<Self>) {
        let mut pages: Vec<_> = self.texts.iter().collect();
        pages.sort_by_key(|(page, _)| **page);
        let mut copied = String::new();
        for (page, text) in pages {
            for (index, run) in text.runs.iter().enumerate() {
                let Some((from, to)) = self.selected(*page, index, run.edges.len()) else {
                    continue;
                };
                copied.extend(run.text.chars().skip(from).take(to - from));
                if run.ends_line && to == run.edges.len() {
                    copied.push('\n');
                }
            }
        }
        if !copied.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(copied.trim_end().to_owned()));
        }
    }

    fn press(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        let caret = self.caret(event.position, false);
        self.selecting = caret.is_some();
        self.selection = caret.map(|caret| (caret, caret));
        if event.click_count > 1
            && let Some(caret) = caret
            && let Some(text) = self.texts.get(&caret.page)
        {
            // A double click takes the word.
            let chars: Vec<char> = text.runs[caret.run].text.chars().collect();
            let word = |c: &char| c.is_alphanumeric() || *c == '_';
            let at = caret.at.min(chars.len());
            let before = chars[..at].iter().rev().take_while(|c| word(c)).count();
            let after = chars[at..].iter().take_while(|c| word(c)).count();
            let whole = |at| Caret { at, ..caret };
            self.selection = Some((whole(at - before), whole(at + after)));
            self.selecting = false;
        }
        cx.notify();
    }

    fn drag(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.selecting {
            let caret = self.caret(event.position, true);
            if let (Some(caret), Some((_, end))) = (caret, &mut self.selection)
                && *end != caret
            {
                *end = caret;
                cx.notify();
            }
            return;
        }
        let over = self.caret(event.position, false).is_some();
        if over != self.over_text {
            self.over_text = over;
            cx.notify();
        }
    }

    fn release(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.selecting = false;
        if self.selection.is_some_and(|(a, b)| a == b) {
            self.selection = None;
            cx.notify();
        }
    }

    fn key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let modifiers = event.keystroke.modifiers;
        let command = modifiers.secondary(cx) && !modifiers.alt && !modifiers.shift;
        let handled = match event.keystroke.key.as_str() {
            "f" if command => {
                self.open_find(window, cx);
                true
            }
            "escape" if self.find.is_some() => {
                self.close_find(window, cx);
                true
            }
            _ if !self.focus.is_focused(window) => false,
            "a" if command => {
                self.select_all(cx);
                true
            }
            "c" if command && self.selection.is_some() => {
                self.copy(cx);
                true
            }
            _ => scroll_key(event, &self.scroll),
        };
        if handled {
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn wheel(&mut self, event: &ScrollEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !event.modifiers.secondary(cx) {
            return;
        }
        cx.stop_propagation();
        let delta = f32::from(event.delta.pixel_delta(dp(16.)).y).clamp(-25., 25.);
        let (scale, _) = self.sizes();
        let next = (scale * (delta / 100.).exp()).clamp(ZOOM.0, ZOOM.1);
        if (next - scale).abs() > f32::EPSILON {
            self.set_zoom(Some(next), Some(event.position), cx);
        }
    }

    fn toolbar(&self, page: usize, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let count = self.ratios.len();
        let (scale, _) = self.sizes();
        let noun = if count == 1 { "page" } else { "pages" };
        let label = match self.zoom {
            None => t("Fit width").to_owned(),
            Some(_) => format!("{}%", (scale * 100.).round()),
        };
        let (back, next) = (page > 0, page + 1 < count);
        let (smaller, larger) = (scale > ZOOM.0, scale < ZOOM.1);
        div()
            .flex()
            .flex_none()
            .flex_wrap()
            .items_center()
            .gap_y_1()
            .min_h(dp(40.))
            .px_1()
            .py_1()
            .border_b_1()
            .border_color(border(theme))
            .text_xs()
            .child(
                div()
                    .mr_auto()
                    .px_1()
                    .whitespace_nowrap()
                    .child(format!("{} / {count} {noun}", page + 1)),
            )
            .child(
                tool("pdf-back", "chevron-up", t("Previous page"), back, theme).when(back, |b| {
                    b.on_click(cx.listener(|this, _, window, cx| this.step_page(-1, window, cx)))
                }),
            )
            .child(
                tool("pdf-next", "chevron-down", t("Next page"), next, theme).when(next, |b| {
                    b.on_click(cx.listener(|this, _, window, cx| this.step_page(1, window, cx)))
                }),
            )
            .child(
                tool("pdf-smaller", "minus", t("Zoom out"), smaller, theme).when(smaller, |b| {
                    b.on_click(cx.listener(|this, _, window, cx| this.step_zoom(-1., window, cx)))
                }),
            )
            .child(
                ghost_button("pdf-fit", None, Some(label.into()), 24., theme)
                    .on_click(cx.listener(|this, _, _, cx| this.set_zoom(None, None, cx))),
            )
            .child(
                tool("pdf-larger", "plus", t("Zoom in"), larger, theme).when(larger, |b| {
                    b.on_click(cx.listener(|this, _, window, cx| this.step_zoom(1., window, cx)))
                }),
            )
            .children(self.save.clone().map(|save| {
                tool("pdf-save", "download", t("Save file"), true, theme)
                    .on_click(move |_, _, cx| save(cx))
            }))
            .into_any_element()
    }

    fn find_box(&self, find: &Find, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let count = if find.searching {
            t("Searching…").to_owned()
        } else {
            let at = if find.pages.is_empty() {
                0
            } else {
                find.at + 1
            };
            format!("{at}/{}", find.pages.len())
        };
        let typed = !find.query.is_empty();
        let found = !find.pages.is_empty();
        div()
            .absolute()
            .top_2()
            .right_3()
            .w(dp(288.))
            .max_w_full()
            .child(
                super::find_field(&find.input, theme)
                    .when(typed && find.error.is_none(), |field| {
                        field.child(
                            div()
                                .flex_none()
                                .pr_1()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(count),
                        )
                    })
                    .when(typed, |field| {
                        field.child(
                            super::find_button("pdf-find-next", "chevron-down", found, theme)
                                .on_click(cx.listener(|this, _, _, cx| this.next_match(cx))),
                        )
                    })
                    .child(
                        super::find_button("pdf-find-close", "x", true, theme).on_click(
                            cx.listener(|this, _, window, cx| this.close_find(window, cx)),
                        ),
                    ),
            )
            .children(find.error.as_ref().map(|error| {
                div()
                    .mt_1()
                    .p_2()
                    .rounded(dp(8.))
                    .bg(theme.popover)
                    .text_xs()
                    .text_color(theme.destructive)
                    .child(error.clone())
            }))
            .into_any_element()
    }

    fn page(
        &self,
        index: usize,
        top: f32,
        left: f32,
        width: f32,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let height = width * self.ratios[index];
        let text = self.texts.get(&index).cloned();
        let query = self.find.as_ref().map_or("", |find| find.query.as_str());
        let hits = match &text {
            Some(text) if !query.trim().is_empty() => match_runs(&text.runs, query),
            _ => Vec::new(),
        };
        // Highlights: the run's box, or the selected part of it.
        let mut marks: Vec<([f32; 4], u32)> = Vec::new();
        let runs = text.iter().flat_map(|text| text.runs.iter().enumerate());
        for (at, run) in runs {
            let [x, y, w, h] = run.bounds;
            if hits.get(at) == Some(&true) {
                marks.push((run.bounds, 0xff_c8_00_66));
            }
            if let Some((from, to)) = self.selected(index, at, run.edges.len()) {
                let start = if from == 0 { 0. } else { run.edges[from - 1] };
                let end = run.edges[to - 1];
                marks.push(([x + w * start, y, w * (end - start), h], 0x4a_90_e2_66));
            }
        }
        let links = text.iter().flat_map(|text| text.links.iter().enumerate());
        let links = links.map(|(at, link)| {
            let [x, y, w, h] = link.bounds;
            let target = link.target.clone();
            div()
                .id(("pdf-link", index * 10_000 + at))
                .absolute()
                .left(px(x * width))
                .top(px(y * height))
                .w(px(w * width))
                .h(px(h * height))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _, _, cx| match &target {
                    LinkTarget::Url(url) => cx.open_url(url),
                    LinkTarget::Page(page) => this.show_page(*page, cx),
                }))
        });
        div()
            .absolute()
            .top(px(top))
            .left(px(left))
            .w(px(width))
            .h(px(height))
            .bg(gpui_kit::white())
            .shadow(vec![
                css_shadow(gpui_kit::black().opacity(0.1), 1., 3., 0.),
                css_shadow(gpui_kit::black().opacity(0.1), 1., 2., -1.),
            ])
            .children(
                self.pages
                    .get(&index)
                    .map(|page| img(page.image.clone()).size_full()),
            )
            .when(!marks.is_empty(), |page| {
                page.child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, (), window, _| {
                            for ([x, y, w, h], color) in marks {
                                let mark = Bounds {
                                    origin: bounds.origin + point(px(x * width), px(y * height)),
                                    size: size(px(w * width), px(h * height)),
                                };
                                window.paint_quad(fill(mark, rgba(color)));
                            }
                        },
                    )
                    .absolute()
                    .inset_0()
                    .size_full(),
                )
            })
            .children(links)
            .text_color(theme.foreground)
            .into_any_element()
    }
}

impl Render for PdfView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let measured = f32::from(self.viewport.get().size.width) > 0.;
        let (_, width) = self.sizes();
        let offsets = offsets(&self.ratios, width);
        if measured && (self.laid - width).abs() > 0.01 {
            let top = if self.laid > 0. {
                let top = resized(&self.ratios, self.top(), self.laid, width);
                Some((-f32::from(self.scroll.offset().x), top))
            } else {
                self.place.take().map(|place| {
                    let Place { page, offset, .. } = place;
                    let top = restored(&self.ratios, width, page, offset, place.width);
                    (place.left, top)
                })
            };
            if let Some((left, top)) = top {
                self.set_scroll(left, top);
            }
            self.laid = width;
        }
        if measured {
            self.follow(&offsets, width, window, cx);
        }
        let page = current(&offsets, self.top());
        let height = f32::from(self.viewport.get().size.height);
        let last = offsets[offsets.len() - 1];
        let before = offsets[offsets.len().saturating_sub(2)];
        let full = last.max(height + before - GAP);
        let (top, left) = (self.top(), self.left(width));
        let pages = (0..self.ratios.len())
            .filter(|page| measured && offsets[page + 1] >= top && offsets[*page] <= top + height);
        let pages: Vec<AnyElement> = pages
            .map(|page| self.page(page, offsets[page], left, width, &theme, cx))
            .collect();
        let viewport = self.viewport.clone();
        let view = cx.entity().downgrade();
        let measure = canvas(
            move |bounds, window, cx| {
                if viewport.replace(bounds) != bounds {
                    super::redraw(&view, window, cx);
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .inset_0()
        .size_full();
        div()
            .id("pdf")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden()
            .on_key_down(cx.listener(Self::key))
            .child(self.toolbar(page, &theme, cx))
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .bg(theme.muted.opacity(0.4))
                    .child(measure)
                    .child(
                        div()
                            .id("pdf-pages")
                            .track_focus(&self.focus)
                            .flex_1()
                            .min_h_0()
                            .overflow_scroll()
                            .track_scroll(&self.scroll)
                            .when(self.over_text, |area| area.cursor(CursorStyle::IBeam))
                            .on_scroll(cx.listener(Self::wheel))
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::press))
                            .on_mouse_move(cx.listener(Self::drag))
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::release))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::release))
                            .child(
                                div()
                                    .relative()
                                    .w(px(width + 2. * GAP))
                                    .min_w_full()
                                    .h(px(full))
                                    .children(pages),
                            ),
                    )
                    .children(
                        self.find
                            .as_ref()
                            .map(|find| self.find_box(find, &theme, cx)),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_place_when_pages_change_width() {
        let ratios = [1.5, 1.5, 0.5];
        let start = offsets(&ratios, 100.);
        assert_eq!(start, [16., 182., 348., 414.]);
        assert_eq!(current(&start, 0.), 0);
        assert_eq!(current(&start, 166.), 1);
        assert_eq!(current(&start, 9999.), 2);
        // Halfway down the second page stays halfway.
        let top = resized(&ratios, 166. + 75., 100., 200.);
        assert_eq!(top, 316. + 150.);
        // A place past a page that got shorter stays inside it.
        assert_eq!(restored(&ratios, 100., 2, 400., 100.), 332. + 49.);
    }
}
