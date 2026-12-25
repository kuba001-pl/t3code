//! `EpubViewer`: an ebook, a chapter at a time.

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::base::TextView;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FocusHandle, InteractiveElement, IntoElement, KeyDownEvent, ListAlignment,
    ListOffset, ListState, ParentElement, Pixels, Render, SharedString, Size,
    StatefulInteractiveElement, StyleRefinement, Styled, StyledImage as _, Task, Window, div, img,
    list, px,
};
use t3_preview::protocol::{Book, BookPlace, Chapter, Reply, Request};

use super::document::{
    Pictures, installed, load_pictures, measured, named_pictures, picture_source, reading_tools,
};
use super::notebook::html_style;
use super::worker::{REQUEST_TIME, Worker};
use super::{border, explained, loading, no_preview, picker, scroll_list, stopped_text, tool};
use crate::attachments::size_label;
use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::Theme;
use crate::ui::theme;

/// The fonts a browser may set a book in that names none.
const SERIFS: [&str; 6] = [
    "Times New Roman",
    "Liberation Serif",
    "Tinos",
    "Times",
    "Noto Serif",
    "DejaVu Serif",
];

pub struct BookView {
    book: Book,
    /// What the picker lists: the contents, and the chapters they leave out.
    places: Vec<BookPlace>,
    chapter: usize,
    anchor: Option<String>,
    page: Option<Result<Chapter, String>>,
    zoom: f32,
    size: u64,
    picking: bool,
    pictures: Pictures,
    worker: Rc<Worker>,
    list: ListState,
    /// The size a picture page fits in.
    room: Rc<Cell<Option<Size<Pixels>>>>,
    serif: SharedString,
    focus: FocusHandle,
    task: Task<()>,
}

impl BookView {
    pub fn new(book: Book, size: u64, worker: Rc<Worker>, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            for picture in this.pictures.values() {
                cx.drop_image(picture.clone(), None);
            }
        })
        .detach();
        let mut places = book.contents.clone();
        for index in 0..book.chapters.len() {
            if !book.contents.iter().any(|place| place.index == index) {
                places.push(BookPlace {
                    index,
                    anchor: None,
                    title: tr!("Chapter {number}", number = index + 1),
                });
            }
        }
        places.sort_by_key(|place| place.index);
        let first = book.first;
        let mut this = Self {
            book,
            places,
            chapter: usize::MAX,
            anchor: None,
            page: None,
            zoom: 1.,
            size,
            picking: false,
            pictures: Arc::default(),
            worker,
            list: ListState::new(0, ListAlignment::Top, dp(400.)),
            room: Rc::default(),
            serif: installed(&SERIFS, cx),
            focus: cx.focus_handle(),
            task: Task::ready(()),
        };
        this.go(first, None, cx);
        this
    }

    fn go(&mut self, chapter: usize, anchor: Option<String>, cx: &mut Context<Self>) {
        self.picking = false;
        self.anchor = anchor;
        cx.notify();
        if chapter == self.chapter && self.page.is_some() {
            self.reveal();
            return;
        }
        self.chapter = chapter;
        self.page = None;
        for picture in std::mem::take(&mut self.pictures).values() {
            cx.drop_image(picture.clone(), None);
        }
        let worker = self.worker.clone();
        self.task = cx.spawn(async move |this, cx| {
            let request = Request::Chapter { index: chapter };
            let answer = worker.ask(request, Arc::default(), REQUEST_TIME).await;
            let page = match answer {
                Ok((Reply::Chapter(page), _)) => Ok(page),
                Ok((Reply::Error { failure }, _)) => Err(explained(&failure)),
                Ok(_) => Err(explained(&t3_preview::protocol::Failure::PreviewFailed)),
                Err(stopped) => Err(stopped_text(stopped, t3_preview::protocol::Kind::Epub)),
            };
            let mut wanted = Vec::new();
            if let Ok(page) = &page {
                wanted = named_pictures(&page.pieces);
                wanted.extend(page.picture);
            }
            let shown = this.update(cx, |this, cx| {
                let pieces = page.as_ref().map_or(0, |page| page.pieces.len());
                this.list.reset(pieces);
                if let Ok(Some(title)) = page.as_ref().map(|page| page.title.clone()) {
                    this.name_chapter(title);
                }
                this.page = Some(page);
                this.reveal();
                cx.notify();
            });
            if shown.is_ok() {
                load_pictures(&worker, wanted, cx, |name, picture, cx| {
                    let _ = this.update(cx, |this, cx| {
                        Arc::make_mut(&mut this.pictures).insert(name, picture);
                        this.list.remeasure();
                        cx.notify();
                    });
                })
                .await;
            }
        });
    }

    /// A chapter the contents leave out is named by its own title while it is open.
    fn name_chapter(&mut self, title: String) {
        let listed = |place: &BookPlace| place.index == self.chapter;
        let named = self.book.contents.iter().any(listed);
        for place in self.places.iter_mut().filter(|_| !named) {
            if place.index == self.chapter {
                place.title.clone_from(&title);
            }
        }
    }

    /// Goes to the named place in the open chapter, or to its top.
    fn reveal(&mut self) {
        let Some(Ok(page)) = &self.page else {
            return;
        };
        let named = |anchor: &String| {
            let found = page.anchors.iter().find(|(name, _)| name == anchor);
            found.map(|(_, piece)| *piece)
        };
        self.list.scroll_to(ListOffset {
            item_ix: self.anchor.as_ref().and_then(named).unwrap_or(0),
            offset_in_item: px(0.),
        });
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

    /// The next chapter in reading order, or the one before.
    fn beside(&self, forward: bool) -> Option<usize> {
        let chapters = self.book.chapters.iter().enumerate();
        let mut linear = chapters
            .filter(|(_, (_, linear))| *linear)
            .map(|(at, _)| at);
        if forward {
            linear.find(|at| *at > self.chapter)
        } else {
            linear.rfind(|at| *at < self.chapter)
        }
    }

    fn contents(&self, theme: &Theme, cx: &Context<Self>) -> AnyElement {
        let exact = |place: &&BookPlace| place.index == self.chapter && place.anchor == self.anchor;
        let place = self.places.iter().find(exact);
        let place = place.or_else(|| self.places.iter().find(|place| place.index == self.chapter));
        let title = place.map(|place| place.title.clone()).unwrap_or_default();
        let rows = self.picking.then(|| {
            let row = |entry: &BookPlace| {
                let picked = place.is_some_and(|place| std::ptr::eq(place, entry));
                (entry.title.clone(), picked)
            };
            self.places.iter().map(row).collect()
        });
        let select = picker(
            "chapter",
            title,
            rows,
            theme,
            cx,
            |this, open, cx| {
                this.picking = open;
                cx.notify();
            },
            |this, at, cx| {
                if let Some(place) = this.places.get(at).cloned() {
                    this.go(place.index, place.anchor, cx);
                }
            },
        );
        let turn = |id, glyph, label, to: Option<usize>| {
            tool(id, glyph, label, to.is_some(), theme).when_some(to, |button, to| {
                button.on_click(cx.listener(move |this, _, _, cx| this.go(to, None, cx)))
            })
        };
        let rtl = self.book.rtl;
        let (back, on) = if rtl {
            ("chevron-right", "chevron-left")
        } else {
            ("chevron-left", "chevron-right")
        };
        div()
            .flex()
            .when(rtl, Styled::flex_row_reverse)
            .flex_none()
            .items_center()
            .gap_2()
            .min_h(dp(40.))
            .px_3()
            .border_b_1()
            .border_color(border(theme))
            .text_xs()
            .line_height(dp(16.))
            .child(turn(
                "chapter-back",
                back,
                t("Previous chapter"),
                self.beside(false),
            ))
            .child(div().flex_1().min_w_0().flex().child(select))
            .child(turn(
                "chapter-next",
                on,
                t("Next chapter"),
                self.beside(true),
            ))
            .into_any_element()
    }

    /// `ReadingFrame`: a book with sheets of its own is on white paper in every theme.
    fn text(&self, page: &Chapter, shown: &Theme, cx: &Context<Self>) -> AnyElement {
        let paper = if page.styled {
            Theme::light()
        } else {
            shown.clone()
        };
        let ink = if paper.is_dark() {
            gpui_kit::white()
        } else {
            gpui_kit::black()
        };
        let mut paper = paper;
        paper.foreground = ink;
        let zoom = self.zoom;
        let style = book_style(&paper, 16. * zoom);
        let pictures = self.pictures.clone();
        let (pieces, chapter) = (page.pieces.clone(), self.chapter);
        let view = cx.entity().downgrade();
        let body = list(self.list.clone(), move |index, _, _| {
            let html = pieces.get(index).cloned().unwrap_or_default();
            let last = index + 1 >= pieces.len();
            let id = SharedString::from(format!("chapter-{chapter}-{index}"));
            let view = view.clone();
            let text = TextView::html(id, html)
                .style(style.clone())
                .on_link_click(move |url, _, _, cx| {
                    let Some(place) = url.strip_prefix("chapter:") else {
                        return cx.open_url(url);
                    };
                    let (index, anchor) = place.split_once('#').unwrap_or((place, ""));
                    let anchor = Some(anchor.to_owned()).filter(|anchor| !anchor.is_empty());
                    if let Ok(index) = index.parse() {
                        let _ = view.update(cx, |this, cx| this.go(index, anchor, cx));
                    }
                })
                .image_source(picture_source(pictures.clone()));
            div()
                .w_full()
                .px(dp(8. * zoom))
                .pt(dp(if index == 0 { 16. } else { 16. * zoom }))
                .when(last, |piece| piece.pb(dp(16. * zoom)))
                .text_size(dp(16. * zoom))
                .line_height(dp(18.4 * zoom))
                .child(text)
                .into_any_element()
        });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .font_family(self.serif.clone())
            .text_color(ink)
            // The reading frame keeps a scrollbar's room free on both sides.
            .mx(dp(6.))
            .when(!paper.is_dark(), |page| page.bg(gpui_kit::white()))
            .child(body.flex_1().min_h_0())
            .into_any_element()
    }

    fn picture(&self, index: usize, cover: bool, cx: &Context<Self>) -> AnyElement {
        let picture = self.pictures.get(&format!("picture:{index}")).cloned();
        let shown = picture.zip(self.room.get()).map(|(picture, room)| {
            let size = picture.size(0).map(|side| side.0 as f32);
            let scale = (room.width / px(size.width)).min(room.height / px(size.height));
            let scale = scale * self.zoom;
            let margin = if cover { 8. * scale } else { 0. };
            let page = div()
                .flex_none()
                .w(px(size.width * scale))
                .h(px(size.height * scale))
                .p(px(margin))
                .bg(gpui_kit::white())
                .child(
                    img(picture)
                        .size_full()
                        .object_fit(gpui_kit::ObjectFit::Contain),
                );
            div()
                .flex()
                .flex_none()
                .min_w_full()
                .justify_center()
                .child(page)
        });
        div()
            .relative()
            .flex()
            .flex_1()
            .min_h_0()
            .mx(dp(6.))
            .child(measured(&self.room, cx))
            .child(
                div()
                    .id("picture-page")
                    .size_full()
                    .overflow_scroll()
                    .children(shown),
            )
            .into_any_element()
    }
}

/// A browser's own style sheet, without the borders documents give their tables.
fn book_style(paper: &Theme, size: f32) -> gpui_kit::base::TextViewStyle {
    let none = gpui_kit::transparent_black();
    let cell = StyleRefinement::default()
        .p(px(size / 16.))
        .text_size(px(size))
        .border_color(none);
    let table = StyleRefinement::default()
        .rounded(px(0.))
        .border_color(none)
        .bg(none);
    let link = if paper.is_dark() { 0x9e9eff } else { 0x0000ee };
    html_style(paper, size, false)
        .with_link(gpui_kit::rgb(link).into())
        .with_border(none)
        .with_table(table)
        .with_table_cell(cell)
        .with_table_stripe(none)
}

impl Render for BookView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let details = format!(
            "{} · {}",
            tr!(
                "Chapter {page} of {count}",
                page = self.chapter + 1,
                count = self.book.chapters.len()
            ),
            size_label(self.size)
        );
        let many = self.places.len() > 1;
        let page = match &self.page {
            None => loading(&theme).into_any_element(),
            Some(Err(message)) => no_preview(message.clone(), &theme).into_any_element(),
            Some(Ok(page)) => match page.picture {
                Some(picture) => self.picture(picture, page.cover, cx),
                None => self.text(page, &theme, cx),
            },
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .when(many, |frame| frame.child(self.contents(&theme, cx)))
            .child(reading_tools(details, self.zoom, &theme, cx, Self::resize))
            .child(
                div()
                    .id("book")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(Self::key))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(page),
            )
    }
}
