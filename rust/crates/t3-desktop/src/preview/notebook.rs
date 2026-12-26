//! `NotebookPreview`: a notebook's saved cells and outputs. Nothing in it runs or loads.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::base::TextView;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Div, FocusHandle, InteractiveElement, IntoElement,
    ListAlignment, ListState, ObjectFit, ParentElement, Render, RenderImage, ScrollHandle,
    StatefulInteractiveElement, StyleRefinement, Styled, StyledImage, Window, div, img, px,
};
use serde_json::json;
use t3_preview::protocol::{CellKind, Notebook, NotebookCell, NotebookOutput};

use super::document::{SYSTEM_FONTS, installed};
use super::{border, contained, notice, plural, scroll_key};
use crate::attachments::{decode, render_image, size_label};
use crate::files::Text;
use crate::files::view::source_preview;
use crate::i18n::t;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::settings::widgets::outline_button;
use crate::theme::Theme;
use crate::ui::theme;

/// `useState(20)`, and how many each "Show more cells" adds.
const STEP: usize = 20;
/// The tallest a cell's source grows before it scrolls.
const SOURCE_HEIGHT: f32 = 360.;
const PLACES: usize = 50;

thread_local! {
    /// `savedPositions`: how many cells a closed notebook showed and where it was scrolled to.
    static PLACE: RefCell<Vec<(String, usize, gpui_kit::Point<gpui_kit::Pixels>)>> =
        const { RefCell::new(Vec::new()) };
}

struct Cell {
    source: Option<(Arc<Text>, ListState)>,
    images: Vec<Option<Arc<RenderImage>>>,
}

pub struct NotebookView {
    key: String,
    language: String,
    cells: Vec<NotebookCell>,
    /// The cells shown so far, highlighted and with their pictures.
    ready: HashMap<usize, Cell>,
    visible: usize,
    size: u64,
    scroll: ScrollHandle,
    /// The font of saved HTML.
    font: gpui_kit::SharedString,
    focus: FocusHandle,
}

impl NotebookView {
    pub fn new(key: String, notebook: Notebook, size: u64, cx: &mut Context<Self>) -> Self {
        cx.on_release(|this, cx| {
            PLACE.with_borrow_mut(|places| {
                places.retain(|(key, ..)| *key != this.key);
                places.push((this.key.clone(), this.visible, this.scroll.offset()));
                if places.len() > PLACES {
                    places.remove(0);
                }
            });
            let images = this.ready.values().flat_map(|cell| &cell.images);
            for image in images.flatten() {
                cx.drop_image(image.clone(), None);
            }
        })
        .detach();
        let scroll = ScrollHandle::new();
        let place = PLACE.with_borrow(|places| {
            let place = places.iter().find(|(of, ..)| *of == key);
            place.map(|(_, visible, offset)| (*visible, *offset))
        });
        if let Some((_, offset)) = place {
            scroll.set_offset(offset);
        }
        let mut this = Self {
            key,
            language: notebook.language,
            cells: notebook.cells,
            ready: HashMap::new(),
            visible: place.map_or(STEP, |(visible, _)| visible),
            size,
            scroll,
            font: installed(&SYSTEM_FONTS, cx),
            focus: cx.focus_handle(),
        };
        this.prepare(cx);
        this
    }

    /// Highlights the shown cells and decodes their pictures, off the UI thread.
    fn prepare(&mut self, cx: &Context<Self>) {
        for index in 0..self.visible.min(self.cells.len()) {
            if self.ready.contains_key(&index) {
                continue;
            }
            let cell = self.cells[index].clone();
            let name = source_name(cell.kind, &self.language);
            let plain = Cell {
                source: None,
                images: Vec::new(),
            };
            self.ready.insert(index, plain);
            let made = cx.background_spawn(async move {
                let source = (cell.kind != CellKind::Markdown && !cell.source.trim().is_empty())
                    .then(|| Arc::new(Text::new(&name, &json!({ "contents": cell.source }))));
                let images = cell.outputs.iter().map(|output| match output {
                    NotebookOutput::Image(data) => {
                        use base64::Engine as _;
                        let engine = base64::engine::general_purpose::STANDARD;
                        let bytes = engine.decode(data.as_bytes()).ok()?;
                        decode(&bytes).map(|image| render_image(&image))
                    }
                    _ => None,
                });
                let images: Vec<_> = images.collect();
                (source, images)
            });
            cx.spawn(async move |this, cx| {
                let (source, images) = made.await;
                let _ = this.update(cx, |this, cx| {
                    if let Some(cell) = this.ready.get_mut(&index) {
                        cell.source = source.map(|text| {
                            let lines =
                                ListState::new(text.lines.len(), ListAlignment::Top, dp(200.));
                            (text, lines)
                        });
                        cell.images = images;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn output(&self, at: (usize, usize), output: &NotebookOutput, theme: &Theme) -> AnyElement {
        let frame = div().border_t_1().border_color(border(theme));
        let text = |text: &str| {
            div()
                .p_4()
                .font_family(mono_font())
                .text_xs()
                .line_height(dp(16.))
                .child(text.to_owned())
        };
        match output {
            NotebookOutput::Text(plain) => frame.child(text(plain)),
            NotebookOutput::Html(html) => {
                let id = gpui_kit::ElementId::from(format!("notebook-html-{}-{}", at.0, at.1));
                let view =
                    inert(TextView::html(id, html.clone())).style(html_style(theme, 15., false));
                frame.child(
                    div()
                        .p_4()
                        .bg(theme.card)
                        .font_family(self.font.clone())
                        .text_size(dp(15.))
                        .line_height(dp(24.75))
                        .text_color(theme.foreground)
                        .child(view),
                )
            }
            NotebookOutput::Image(_) => {
                let images = self.ready.get(&at.0).map(|cell| cell.images.as_slice());
                let image = images.and_then(|images| images.get(at.1)?.clone());
                frame.when_some(image, |frame, image| {
                    let size = image.size(0);
                    let (width, height) = (size.width.0 as f32, size.height.0 as f32);
                    // `max-h-96 p-4` with the padding inside.
                    let scale = (352. / height).min(1.);
                    frame.child(
                        div().p_4().child(
                            img(image)
                                .w(px(width * scale))
                                .h(px(height * scale))
                                .max_w_full()
                                .object_fit(ObjectFit::Contain),
                        ),
                    )
                })
            }
        }
        .into_any_element()
    }

    fn cell(&self, index: usize, theme: &Theme) -> Div {
        let cell = &self.cells[index];
        let kind = match cell.kind {
            CellKind::Code => self.language.as_str(),
            CellKind::Markdown => "markdown",
            CellKind::Raw => "raw",
        };
        let ready = self.ready.get(&index);
        let lines = cell.source.split('\n').count() as f32;
        let height = (lines * 20. + 16.).min(SOURCE_HEIGHT);
        let source: Option<AnyElement> = if cell.kind == CellKind::Markdown {
            let id = ("notebook-markdown", index);
            let text = crate::thread_view::chat_markdown(id, cell.source.clone(), theme)
                .markdown_extensions(crate::code_block::extensions())
                // `makeInert`: inline code reads as the text around it.
                .inline_code_style(
                    StyleRefinement::default()
                        .bg(gpui_kit::transparent_black())
                        .font_family(crate::prefs::ui_font())
                        .text_size(dp(15.))
                        .px_0(),
                );
            let text = inert(text);
            Some(div().px_4().py_3().text_sm().child(text).into_any_element())
        } else if cell.source.trim().is_empty() {
            None
        } else {
            let shown = ready.and_then(|cell| cell.source.clone());
            Some(match shown {
                Some((text, lines)) => {
                    let list = lines.clone();
                    let source =
                        source_preview(text, lines, None, [0; 2], |_, _| {}, |_, _| {}, theme);
                    let frame = div()
                        .id(("notebook-source", index))
                        .flex()
                        .flex_col()
                        .h(px(height))
                        .child(source);
                    contained(frame, &list).into_any_element()
                }
                None => div().h(px(height)).into_any_element(),
            })
        };
        let outputs = cell.outputs.iter().enumerate();
        div()
            .min_w_0()
            .overflow_hidden()
            .rounded(dp(8.))
            .border_1()
            .border_color(border(theme))
            .child(
                div()
                    .px_3()
                    .py(dp(6.))
                    .border_b_1()
                    .border_color(border(theme))
                    .bg(theme.muted.opacity(0.3))
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(format!("{kind} · {}", index + 1)),
            )
            .children(source)
            .children(outputs.map(|(at, output)| self.output((index, at), output, theme)))
    }
}

/// Saved text loads nothing and its links are text; an image shows its description.
fn inert(view: TextView) -> TextView {
    view.link(|_, _| None).image_source(|_| {
        let nothing = || gpui_kit::ImageCacheError::Asset("not loaded".into());
        gpui_kit::ImageSource::Custom(Arc::new(move |_, _| Some(Err(nothing()))))
    })
}

/// The margin of a heading, in its own size: a browser's own style sheet.
const HEADING_MARGINS: [f32; 6] = [0.67, 0.83, 1., 1.33, 1.67, 2.33];

/// The style sheet of `DocumentPages` with text of this size. The text of a document's cells is
/// in paragraphs of its own, which a saved HTML output's is not.
pub fn html_style(
    theme: &Theme,
    size: f32,
    cell_paragraphs: bool,
) -> gpui_kit::base::TextViewStyle {
    let cell = StyleRefinement::default()
        .px(dp(12.))
        .py(dp(if cell_paragraphs { 6. + size } else { 6. }))
        .text_size(dp(size))
        .border_color(theme.border);
    let marker = StyleRefinement::default()
        .min_w(dp(40.))
        .pr(px(size * 0.5))
        .text_color(theme.foreground);
    let quote = StyleRefinement::default()
        .border_l_0()
        .px(dp(40.))
        .text_color(theme.foreground);
    gpui_kit::base::TextViewStyle::default()
        .with_foreground(theme.foreground)
        .with_muted_foreground(theme.muted_foreground)
        .with_selection(crate::theme::selection(theme.is_dark()))
        .with_border(theme.border)
        .with_paragraph_gap(gpui_kit::rems(size / 16.))
        .with_heading(move |level| {
            let level = usize::from(level.clamp(1, 6)) - 1;
            let text = size * [2., 1.5, 1.17, 1., 0.83, 0.67][level];
            let margin = text * HEADING_MARGINS[level];
            let heading = StyleRefinement::default()
                .text_size(dp(text))
                // The block above has left a paragraph's margin already.
                .pt(px((margin - size).max(0.)))
                .pb(px(margin.max(size)))
                .font_weight(gpui_kit::FontWeight::BOLD);
            heading.line_height(gpui_kit::relative(if level < 3 { 1.25 } else { 1.65 }))
        })
        .with_page_lists()
        .with_list_style(marker)
        .with_blockquote_style(quote)
        .with_table(StyleRefinement::default().w_full().rounded(px(0.)))
        .with_table_head(
            StyleRefinement::default()
                .bg(gpui_kit::transparent_black())
                .font_weight(gpui_kit::FontWeight::NORMAL),
        )
        .with_table_cell(cell)
        .with_table_stripe(theme.background)
        .with_dark(theme.is_dark())
}

/// `notebookCellFileName`, which picks the highlighter.
fn source_name(kind: CellKind, language: &str) -> String {
    if kind != CellKind::Code {
        return "cell.txt".into();
    }
    let language = language.to_lowercase();
    let extension = match language.as_str() {
        name if name.starts_with("c++") => "cpp",
        "c#" => "cs",
        "f#" => "fs",
        "python" | "ipython" | "python3" => "py",
        "javascript" => "js",
        "typescript" => "ts",
        "julia" => "jl",
        "ruby" => "rb",
        "rust" => "rs",
        "bash" | "shell" => "sh",
        "kotlin" => "kt",
        name => name,
    };
    format!("cell.{extension}")
}

impl Render for NotebookView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let status = format!(
            "{} · {} · {}",
            plural(self.cells.len(), "cell", "cells"),
            self.language,
            size_label(self.size)
        );
        let shown = self.visible.min(self.cells.len());
        let left = self.cells.len() - shown;
        let cells = div()
            .mx_auto()
            .w_full()
            .max_w(dp(896.))
            .flex()
            .flex_col()
            .gap_5()
            .px_5()
            .py_6()
            .children((0..shown).map(|index| self.cell(index, &theme)))
            .when(self.cells.is_empty(), |view| {
                view.child(
                    div()
                        .text_sm()
                        .text_color(theme.muted_foreground)
                        .child(t("This notebook is empty.")),
                )
            })
            .when(left > 0, |view| {
                let label = tr!("Show more cells ({count} remaining)", count = left);
                let more = outline_button("notebook-more", None, label, false, &theme).on_click(
                    cx.listener(|this, _, _, cx| {
                        this.visible += STEP;
                        this.prepare(cx);
                        cx.notify();
                    }),
                );
                view.child(div().flex().child(more))
            });
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .flex_none()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(border(&theme))
                    .text_xs()
                    .line_height(dp(16.))
                    .text_color(theme.muted_foreground)
                    .child(status),
            )
            .child(notice(
                t("Saved outputs only. Code is never executed."),
                &theme,
            ))
            .child(
                div()
                    .id("notebook")
                    .track_focus(&self.focus)
                    .on_key_down(cx.listener(|this, event, _, cx| {
                        if scroll_key(event, &this.scroll) {
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }))
                    .flex_1()
                    .min_h_0()
                    .px(dp(6.))
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll)
                    .child(cells),
            )
    }
}
