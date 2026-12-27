//! Files that show as documents (`components/files/*Preview.tsx`): pictures, PDF, notebooks,
//! archives, databases, fonts and diagrams. A child process decodes them (`t3-preview`), so a
//! broken or hostile file costs its own preview and never the app.

mod archive;
pub mod audio;
mod book;
pub mod diagram;
mod document;
mod font;
mod notebook;
mod pages;
mod pdf;
mod picture;
mod player;
mod sheets;
mod sqlite;
pub mod stretch;
mod text_layer;
mod workbook;
mod worker;

use std::cell::Cell;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, ClickEvent, Context, Div, Entity, FocusHandle, Focusable,
    InteractiveElement, IntoElement, KeyDownEvent, ListOffset, ListState, MouseButton,
    ParentElement, Render, RenderImage, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window, deferred, div,
    point, px,
};
use t3_client::Client;
use t3_preview::protocol::{Failure, Kind, Reply, Request};
use url::Url;

use crate::attachments::size_label;
use crate::i18n::{known, t};
use crate::menu;
use crate::prefs::dp;
use crate::settings::widgets::{
    field, focus_ring, outline_button, select_item, select_row_fill, select_trigger,
};
use crate::theme::{Theme, radius};
use crate::ui::{icon, theme};
pub use worker::ARGUMENT;
use worker::{Answered, OPEN_TIME, Stopped, Worker};

/// `BINARY_PREVIEW_MAX_BYTES`: what is read from another machine without asking.
const REMOTE_LIMIT: u64 = 50 * 1024 * 1024;
const FONT_LIMIT: u64 = 10 * 1024 * 1024;

fn extension(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let (_, extension) = name.rsplit_once('.').unwrap_or_default();
    extension.to_ascii_lowercase()
}

/// `filePreviewKind` for the kinds shown here.
pub fn kind_of(name: &str, mime: Option<&str>) -> Option<Kind> {
    let extension = extension(name);
    let mime = mime.unwrap_or_default().split(';').next()?.trim();
    let mime = mime.to_ascii_lowercase();
    let generic = matches!(
        mime.as_str(),
        "" | "application/octet-stream"
            | "binary/octet-stream"
            | "application/x-binary"
            | "text/plain"
    );
    let named = match extension.as_str() {
        "avif" | "bmp" | "gif" | "heic" | "heif" | "ico" | "jfif" | "jpeg" | "jpg" | "png"
        | "svg" | "tif" | "tiff" | "webp" => Some(Kind::Image),
        "pdf" => Some(Kind::Pdf),
        "ttf" | "otf" | "woff" | "woff2" => Some(Kind::Font),
        "ipynb" => Some(Kind::Notebook),
        "zip" | "jar" | "tar" | "gz" | "tgz" => Some(Kind::Archive),
        "sqlite" | "sqlite3" | "db" => Some(Kind::Sqlite),
        "odt" | "ods" | "odp" | "rtf" => Some(Kind::Document),
        "epub" => Some(Kind::Epub),
        "docx" | "xlsx" | "pptx" => Some(Kind::Office),
        "aac" | "flac" | "m4a" | "mp3" | "oga" | "ogg" | "opus" | "wav" => Some(Kind::Sound),
        _ => None,
    };
    if generic
        || matches!(
            named,
            Some(Kind::Notebook | Kind::Document | Kind::Epub | Kind::Office)
        )
    {
        return named;
    }
    match mime.as_str() {
        "application/pdf" => Some(Kind::Pdf),
        "application/vnd.sqlite3" | "application/x-sqlite3" | "application/x-sqlite" => {
            Some(Kind::Sqlite)
        }
        "application/zip"
        | "application/x-zip-compressed"
        | "application/java-archive"
        | "application/x-tar"
        | "application/gzip"
        | "application/x-gzip"
        | "application/x-compressed-tar" => Some(Kind::Archive),
        "application/epub+zip" => Some(Kind::Epub),
        "application/x-ipynb+json" => Some(Kind::Notebook),
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
        | "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
        | "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
            Some(Kind::Office)
        }
        mime if mime.starts_with("audio/") && mime != "audio/aiff" => Some(Kind::Sound),
        mime if mime.starts_with("font/") => Some(Kind::Font),
        mime if mime.starts_with("image/") => Some(Kind::Image),
        _ if extension == "otf" => Some(Kind::Font),
        _ => None,
    }
}

/// Formats this app has no reader for. The web shows them; here they get the notice for a file
/// without a preview.
pub fn unsupported(name: &str) -> bool {
    matches!(
        extension(name).as_str(),
        "aiff" | "aif" | "weba" | "mp4" | "m4v" | "mov" | "webm" | "mkv" | "avi" | "ogv" | "dmg"
    )
}

/// `/\.(mmd|mermaid)$/`.
pub fn is_diagram(name: &str) -> bool {
    matches!(extension(name).as_str(), "mmd" | "mermaid")
}

pub enum ReadError {
    TooLarge(Option<u64>),
    Unavailable,
}

pub type Read = Pin<Box<dyn Future<Output = Result<Arc<[u8]>, ReadError>>>>;

/// Reads at most this many bytes.
pub type Reader = Rc<dyn Fn(u64, &mut App) -> Read>;

/// A document and how to read it.
#[derive(Clone)]
pub struct Source {
    pub name: String,
    pub kind: Kind,
    /// The file is on this machine, where its size does not matter.
    pub local: bool,
    /// The message when it cannot be read, where the web has its own.
    pub unavailable: Option<&'static str>,
    /// Names the document among those whose place is remembered.
    pub key: String,
    pub read: Reader,
    /// Saves the file, for the readers whose own toolbar has the button.
    pub save: Option<Save>,
}

pub type Save = Rc<dyn Fn(&mut App)>;

/// `readBoundedDocument` over a signed asset URL.
pub async fn read_asset(
    client: Client,
    base: Url,
    resource: serde_json::Value,
    limit: u64,
) -> Result<Arc<[u8]>, ReadError> {
    let gone = |_| ReadError::Unavailable;
    let answer = client
        .call::<serde_json::Value>(
            "assets.createUrl",
            serde_json::json!({ "resource": resource }),
        )
        .await
        .map_err(|_| ReadError::Unavailable)?;
    let url = answer["relativeUrl"].as_str().unwrap_or_default();
    let url = base.join(url).map_err(|_| ReadError::Unavailable)?;
    let mut response = reqwest::get(url).await.map_err(gone)?;
    let size = response.content_length();
    if response.status().as_u16() == 413 || size.is_some_and(|size| size > limit) {
        return Err(ReadError::TooLarge(size));
    }
    if !response.status().is_success() {
        return Err(ReadError::Unavailable);
    }
    let mut bytes = Vec::with_capacity(size.unwrap_or_default() as usize);
    while let Some(chunk) = response.chunk().await.map_err(gone)? {
        if (bytes.len() + chunk.len()) as u64 > limit {
            return Err(ReadError::TooLarge(None));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes.into())
}

enum Body {
    Picture(Entity<picture::PictureView>),
    Pdf(Entity<pdf::PdfView>),
    Pages(Entity<pages::PagesView>),
    Workbook(Entity<workbook::WorkbookView>),
    Notebook(Entity<notebook::NotebookView>),
    Archive(Entity<archive::ArchiveView>),
    Sqlite(Entity<sqlite::SqliteView>),
    Font(Entity<font::FontView>),
    Document(Entity<document::DocumentView>),
    Sheets(Entity<sheets::SheetsView>),
    Book(Entity<book::BookView>),
    Sound(Entity<audio::AudioView>),
}

enum State {
    Loading,
    Password {
        incorrect: bool,
        /// Made when the prompt is drawn.
        input: Option<(Entity<InputState>, Subscription)>,
    },
    Failed {
        message: String,
        /// The file was over the limit; its size where known.
        too_large: Option<Option<u64>>,
    },
    Shown(Body),
}

pub struct DocumentPreview {
    source: Source,
    state: State,
    worker: Option<Rc<Worker>>,
    size: u64,
    allow_large: bool,
    focus: FocusHandle,
    task: Task<()>,
}

impl Focusable for DocumentPreview {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DocumentPreview {
    pub fn new(source: Source, cx: &mut Context<Self>) -> Self {
        let mut this = Self {
            allow_large: source.local,
            source,
            state: State::Loading,
            worker: None,
            size: 0,
            focus: cx.focus_handle(),
            task: Task::ready(()),
        };
        this.open(cx);
        this
    }

    fn open(&mut self, cx: &mut Context<Self>) {
        self.state = State::Loading;
        let limit = match self.source.kind {
            Kind::Font => FONT_LIMIT,
            _ if self.allow_large => u64::MAX,
            _ => REMOTE_LIMIT,
        };
        let read = (self.source.read.clone())(limit, cx);
        let worker = Rc::new(Worker::start());
        self.worker = Some(worker.clone());
        let (kind, name) = (self.source.kind, self.source.name.clone());
        self.task = cx.spawn(async move |this, cx| {
            let bytes = match read.await {
                Ok(bytes) => bytes,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| this.unread(&error, cx));
                    return;
                }
            };
            let size = bytes.len() as u64;
            if kind == Kind::Sound {
                let sound = player::Sound::open(name, bytes).await;
                let _ = this.update(cx, |this, cx| this.sounded(sound, cx));
                return;
            }
            let answer = worker
                .ask(Request::Open { kind, name }, bytes, OPEN_TIME)
                .await;
            let _ = this.update(cx, |this, cx| {
                this.size = size;
                this.opened(answer, cx);
            });
        });
        cx.notify();
    }

    fn unread(&mut self, error: &ReadError, cx: &mut Context<Self>) {
        let (message, too_large) = match (error, self.source.kind) {
            (ReadError::TooLarge(_), Kind::Font) => (explained(&Failure::FontTooLarge), None),
            (ReadError::TooLarge(size), _) => (
                t("This file is too large to preview.").to_owned(),
                Some(*size),
            ),
            (ReadError::Unavailable, _) if let Some(message) = self.source.unavailable => {
                (message.to_owned(), None)
            }
            (ReadError::Unavailable, Kind::Sound) => (t("Unable to load audio.").to_owned(), None),
            (ReadError::Unavailable, Kind::Image) => (t("Unable to load image.").to_owned(), None),
            (ReadError::Unavailable, Kind::Font) => {
                (t("The font could not be loaded.").to_owned(), None)
            }
            (ReadError::Unavailable, _) => (t("This file is unavailable.").to_owned(), None),
        };
        self.state = State::Failed { message, too_large };
        self.worker = None;
        cx.notify();
    }

    fn opened(&mut self, answer: Answered, cx: &mut Context<Self>) {
        let Some(worker) = self.worker.clone() else {
            return;
        };
        let name = self.source.name.clone();
        let key = self.source.key.clone();
        let save = self.source.save.clone();
        let size = self.size;
        let body = match answer {
            Ok((Reply::Password { incorrect }, _)) => {
                self.state = State::Password {
                    incorrect,
                    input: None,
                };
                cx.notify();
                return;
            }
            Ok((Reply::Error { failure }, _)) => return self.failed(self.failure(&failure), cx),
            Ok((
                Reply::Picture {
                    width,
                    height,
                    natural,
                    delays,
                },
                bytes,
            )) => {
                // The pixels are here; nothing more is asked.
                self.worker = None;
                let picture = picture::Pixels::new(width, height, &delays, bytes);
                let Some(picture) = picture else {
                    return self.failed(self.failure(&Failure::ImageDecodeFailed), cx);
                };
                let natural = natural.map(|side| side as f32);
                Body::Picture(cx.new(|cx| picture::PictureView::new(name, natural, picture, cx)))
            }
            Ok((Reply::Drawing { width, height }, _)) => {
                let picture = picture::Pixels::Drawing(worker);
                let natural = [width, height];
                Body::Picture(cx.new(|cx| picture::PictureView::new(name, natural, picture, cx)))
            }
            Ok((Reply::Pdf { width, ratios }, _)) => {
                let view = cx.new(|cx| pdf::PdfView::new(key, width, ratios, worker, save, cx));
                cx.subscribe(&view, |this, _, pdf::Failed(message): &pdf::Failed, cx| {
                    this.failed(message.clone(), cx);
                })
                .detach();
                Body::Pdf(view)
            }
            Ok((Reply::Office { slides, pages }, _)) => {
                let view = cx.new(|cx| pages::PagesView::new(slides, pages, worker, cx));
                cx.subscribe(&view, |this, _, pdf::Failed(message): &pdf::Failed, cx| {
                    this.failed(message.clone(), cx);
                })
                .detach();
                Body::Pages(view)
            }
            Ok((Reply::Workbook { tabs, grid }, _)) => {
                let source = self.source.clone();
                Body::Workbook(
                    cx.new(|cx| workbook::WorkbookView::new(source, tabs, grid, worker, cx)),
                )
            }
            Ok((Reply::Notebook(notebook), _)) => {
                self.worker = None;
                Body::Notebook(cx.new(|cx| notebook::NotebookView::new(key, notebook, size, cx)))
            }
            Ok((Reply::Archive { entries }, _)) => {
                Body::Archive(cx.new(|cx| archive::ArchiveView::new(entries, size, worker, cx)))
            }
            Ok((Reply::Sqlite { tables }, _)) => {
                Body::Sqlite(cx.new(|cx| sqlite::SqliteView::new(tables, size, worker, cx)))
            }
            Ok((Reply::Document { slides, pages }, _)) => {
                let kind = [slides, extension(&name) == "rtf"];
                Body::Document(
                    cx.new(|cx| document::DocumentView::new(pages, kind, size, worker, cx)),
                )
            }
            Ok((Reply::Sheets { sheets }, _)) => {
                self.worker = None;
                Body::Sheets(cx.new(|cx| sheets::SheetsView::new(sheets, size, cx)))
            }
            Ok((Reply::Book(book), _)) => {
                Body::Book(cx.new(|cx| book::BookView::new(book, size, worker, cx)))
            }
            Ok((Reply::Ready, _)) if self.source.kind == Kind::Font => {
                Body::Font(cx.new(|cx| font::FontView::new(worker, cx)))
            }
            Ok(_) => return self.failed(explained(&Failure::PreviewFailed), cx),
            Err(stopped) => return self.failed(stopped_text(stopped, self.source.kind), cx),
        };
        self.state = State::Shown(body);
        cx.notify();
    }

    fn sounded(&mut self, sound: Option<(player::Sound, Rc<Worker>)>, cx: &mut Context<Self>) {
        let unable = t("Unable to load audio.");
        let Some((sound, worker)) = sound else {
            return self.failed(unable.into(), cx);
        };
        self.worker = None;
        let save = self.source.save.clone();
        let view = cx.new(|cx| audio::AudioView::new(sound, worker, save, cx));
        cx.subscribe(&view, move |this, _, _: &player::Failed, cx| {
            this.failed(unable.into(), cx);
        })
        .detach();
        self.state = State::Shown(Body::Sound(view));
        cx.notify();
    }

    /// A browser says nothing more about the formats it decodes itself.
    fn failure(&self, failure: &Failure) -> String {
        let named = matches!(
            extension(&self.source.name).as_str(),
            "heic" | "heif" | "tif" | "tiff"
        );
        if self.source.kind == Kind::Image && !named && *failure != Failure::ImageTooLarge {
            return t("Unable to load image.").into();
        }
        explained(failure)
    }

    fn failed(&mut self, message: String, cx: &mut Context<Self>) {
        self.worker = None;
        self.state = State::Failed {
            message,
            too_large: None,
        };
        cx.notify();
    }

    fn unlock(&mut self, password: String, cx: &mut Context<Self>) {
        let Some(worker) = self.worker.clone().filter(|_| !password.is_empty()) else {
            return;
        };
        self.state = State::Loading;
        self.task = cx.spawn(async move |this, cx| {
            let request = Request::Unlock { password };
            let answer = worker.ask(request, Arc::default(), OPEN_TIME).await;
            let _ = this.update(cx, |this, cx| this.opened(answer, cx));
        });
        cx.notify();
    }

    /// `FilePasswordPrompt`.
    fn prompt(&mut self, theme: &Theme, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let State::Password { incorrect, input } = &mut self.state else {
            return div().into_any_element();
        };
        let incorrect = *incorrect;
        let (input, _) = input.get_or_insert_with(|| {
            let input = cx.new(|cx| InputState::new(window, cx).masked(true));
            if incorrect {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
            let sent = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.unlock(input.read(cx).value().to_string(), cx);
                }
            });
            (input, sent)
        });
        let input = input.clone();
        let box_ = field(theme, None).flex_1().min_w_0();
        let box_ = if input.focus_handle(cx).is_focused(window) {
            focus_ring(box_, theme)
        } else {
            box_
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap_3()
            .p_4()
            .child(div().text_sm().line_height(dp(20.)).child(if incorrect {
                t("Incorrect password. Try again.")
            } else {
                t("This file requires a password.")
            }))
            .child(
                div()
                    .flex()
                    .w_full()
                    .max_w(dp(320.))
                    .gap_2()
                    .child(box_.child(Input::new(&input).appearance(false).px_0()))
                    .child(
                        crate::ui::button(
                            "preview-unlock",
                            t("Unlock"),
                            crate::ui::ButtonKind::Primary,
                            theme,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.unlock(input.read(cx).value().to_string(), cx);
                        })),
                    ),
            )
            .into_any_element()
    }

    /// `FileSurfaceFailure`.
    fn failure_view(
        &self,
        message: &str,
        too_large: Option<Option<u64>>,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        if self.source.kind == Kind::Font {
            let detail = tr!("{error} Save it to open in another app.", error = message);
            return no_preview(detail, theme).into_any_element();
        }
        let is_document = matches!(
            self.source.kind,
            Kind::Document | Kind::Notebook | Kind::Epub | Kind::Office
        );
        if is_document && too_large.is_none() {
            let detail = tr!(
                "{error} Save it or open it in another app.",
                error = message
            );
            return no_preview(detail, theme).into_any_element();
        }
        let size = too_large.flatten().filter(|size| *size > 0);
        let anyway = too_large.is_some() && !self.allow_large;
        let retry = too_large.is_none() && self.source.kind != Kind::Image;
        failure_text(message.to_owned(), theme)
            .children(size.filter(|_| anyway).map(|size| {
                div()
                    .mt(dp(-8.))
                    .text_color(theme.muted_foreground)
                    .child(size_label(size))
            }))
            .when(anyway || retry, |view| {
                let label = if anyway {
                    t("Load anyway")
                } else {
                    t("Try again")
                };
                view.child(
                    outline_button("preview-again", None, label, true, theme).on_click(
                        cx.listener(move |this, _, _, cx| {
                            this.allow_large |= anyway;
                            this.open(cx);
                        }),
                    ),
                )
            })
            .into_any_element()
    }
}

impl Render for DocumentPreview {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let body = match &self.state {
            State::Loading => loading(&theme).into_any_element(),
            State::Password { .. } => self.prompt(&theme, window, cx),
            State::Failed { message, too_large } => {
                self.failure_view(message, *too_large, &theme, cx)
            }
            State::Shown(body) => match body {
                Body::Picture(view) => view.clone().into_any_element(),
                Body::Pdf(view) => view.clone().into_any_element(),
                Body::Pages(view) => view.clone().into_any_element(),
                Body::Workbook(view) => view.clone().into_any_element(),
                Body::Notebook(view) => view.clone().into_any_element(),
                Body::Archive(view) => view.clone().into_any_element(),
                Body::Sqlite(view) => view.clone().into_any_element(),
                Body::Font(view) => view.clone().into_any_element(),
                Body::Document(view) => view.clone().into_any_element(),
                Body::Sheets(view) => view.clone().into_any_element(),
                Body::Book(view) => view.clone().into_any_element(),
                Body::Sound(view) => view.clone().into_any_element(),
            },
        };
        div()
            .id("document-preview")
            .track_focus(&self.focus)
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .overflow_hidden()
            .child(body)
    }
}

/// What the web says about a failure, in the reader's language.
fn explained(failure: &Failure) -> String {
    let text = failure.text();
    known(&text).map_or(text, str::to_owned)
}

fn stopped_text(stopped: Stopped, kind: Kind) -> String {
    match (stopped, kind) {
        (Stopped::Ended, Kind::Image) => t("Unable to load image."),
        (Stopped::Ended, Kind::Pdf) => t("Unable to open PDF."),
        (Stopped::Ended, Kind::Font) => t("The font is damaged or unsupported."),
        (Stopped::Ended, Kind::Office) => t("Could not render this Office document."),
        (Stopped::Ended, _) => t("Could not preview this file."),
        (Stopped::TooSlow, Kind::Image) => t("This image took too long to decode."),
        (Stopped::TooSlow, Kind::Pdf) => t("This PDF took too long to load. Try again."),
        (Stopped::TooSlow, Kind::Font) => t("The font took too long to load."),
        (Stopped::TooSlow, Kind::Document | Kind::Notebook | Kind::Epub | Kind::Office) => {
            t("This document took too long to preview. Open it in another app.")
        }
        (Stopped::TooSlow, _) => t("This file took too long to preview. Close it and try again."),
    }
    .into()
}

/// Draws `view` again. A `notify` sent while the window is being drawn is lost, so a view that
/// measured itself waits for the frame to end.
pub fn redraw<V: 'static>(view: &WeakEntity<V>, window: &Window, cx: &mut App) {
    let view = view.clone();
    window.defer(cx, move |_, cx| {
        let _ = view.update(cx, |_, cx| cx.notify());
    });
}

/// `FileSurfaceLoading`.
pub fn loading(theme: &Theme) -> Div {
    div()
        .flex()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .child(icon("loader-circle", dp(24.), theme.muted_foreground))
}

/// The message of `FileSurfaceFailure`.
fn failure_text(message: String, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .items_center()
        .justify_center()
        .gap_3()
        .px_6()
        .text_center()
        .text_xs()
        .line_height(dp(19.5))
        .child(div().text_color(theme.destructive).child(message))
}

fn no_preview(detail: String, theme: &Theme) -> Div {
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
                .font_weight(gpui_kit::FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(t("No preview for this file")),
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

/// "No preview for this file", for a format the app cannot show.
pub fn unsupported_view(name: &str, theme: &Theme) -> Div {
    let name = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let what = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !extension.is_empty() => {
            tr!(
                "Save it to open in an app that supports {} files.",
                _ = extension
            )
        }
        _ => t("Save it to open in an app that supports this format.").to_owned(),
    };
    no_preview(what, theme)
}

/// `FileSurfaceNotice`.
fn notice(text: impl Into<SharedString>, theme: &Theme) -> Div {
    let surface = if theme.is_dark() { 0.16 } else { 0.08 };
    div()
        .flex_none()
        .px_3()
        .py(dp(6.))
        .border_b_1()
        .border_color(theme.warning.opacity(0.2))
        .bg(theme.warning.opacity(surface))
        .text_size(dp(11.))
        .line_height(dp(16.))
        .text_color(theme.warning_foreground)
        .child(text.into())
}

/// `FILE_SURFACE_SUBHEADER_CLASS` in the panel: lower than a toolbar, without its line.
fn subheader(bar: Div) -> Div {
    bar.h(dp(28.))
        .mb(dp(12.))
        .border_color(gpui_kit::transparent_black())
}

/// The subheader with what a document holds.
fn details(theme: &Theme) -> Div {
    subheader(div())
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .px_3()
        .border_b_1()
        .bg(theme.background)
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.muted_foreground)
}

/// A `FileSurfaceAction` that can be off.
fn tool(
    id: &'static str,
    glyph: &'static str,
    label: &'static str,
    enabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let button = crate::files::view::action(id, glyph, label, None, theme);
    if enabled {
        button
    } else {
        button.opacity(0.64).cursor_default()
    }
}

/// The browser's scrolling keys, for a focused document.
fn scroll_key(event: &KeyDownEvent, handle: &ScrollHandle) -> bool {
    let modifiers = event.keystroke.modifiers;
    if modifiers.control || modifiers.platform || modifiers.alt {
        return false;
    }
    let (max, page) = (handle.max_offset().y, handle.bounds().size.height);
    let page = (page * 0.875).max(page - dp(40.));
    let at = -handle.offset().y;
    let next = match event.keystroke.key.as_str() {
        "down" => at + dp(40.),
        "up" => at - dp(40.),
        "pagedown" => at + page,
        "pageup" => at - page,
        "space" if modifiers.shift => at - page,
        "space" => at + page,
        "home" => px(0.),
        "end" => max,
        _ => return false,
    };
    handle.set_offset(point(handle.offset().x, -next.clamp(px(0.), max)));
    true
}

/// The same keys for a document drawn as a list of pieces.
fn scroll_list(event: &KeyDownEvent, list: &ListState) -> bool {
    let modifiers = event.keystroke.modifiers;
    if modifiers.control || modifiers.platform || modifiers.alt {
        return false;
    }
    let page = list.viewport_bounds().size.height;
    let page = (page * 0.875).max(page - dp(40.));
    let by = match event.keystroke.key.as_str() {
        "down" => dp(40.),
        "up" => dp(-40.),
        "pagedown" => page,
        "pageup" => -page,
        "space" if modifiers.shift => -page,
        "space" => page,
        "home" => {
            list.scroll_to(ListOffset::default());
            return true;
        }
        "end" => {
            list.scroll_to(ListOffset {
                item_ix: list.item_count(),
                offset_in_item: px(0.),
            });
            return true;
        }
        _ => return false,
    };
    list.scroll_by(by);
    true
}

/// The row that turns a document's pages, slides or sheets, with `middle` between its buttons.
fn pager<V: 'static>(
    [back, next]: [&'static str; 2],
    [can_go_back, can_go_on]: [bool; 2],
    middle: impl IntoElement,
    theme: &Theme,
    cx: &Context<V>,
    turn: fn(&mut V, isize, &mut Context<V>),
) -> Div {
    let button = |id, glyph, label, enabled: bool, by: isize| {
        tool(id, glyph, label, enabled, theme).when(enabled, |button| {
            button.on_click(cx.listener(move |this, _, _, cx| turn(this, by, cx)))
        })
    };
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_2()
        .h(dp(40.))
        .px_3()
        .border_b_1()
        .border_color(border(theme))
        .text_xs()
        .line_height(dp(16.))
        .child(button("pager-back", "chevron-left", back, can_go_back, -1))
        .child(middle)
        .child(button("pager-next", "chevron-right", next, can_go_on, 1))
}

thread_local! {
    /// Whether the list of the select pressed last was open at the press.
    static SHOWN: Cell<bool> = const { Cell::new(false) };
}

/// A `size="xs"` select in a toolbar; `rows` are its options and which is picked, while open.
fn picker<V: 'static>(
    id: &'static str,
    name: String,
    rows: Option<Vec<(String, bool)>>,
    theme: &Theme,
    cx: &Context<V>,
    open: fn(&mut V, bool, &mut Context<V>),
    pick: fn(&mut V, usize, &mut Context<V>),
) -> Div {
    let shown = rows.is_some();
    let trigger = select_trigger(id, None, name, 0., theme)
        .w_full()
        .min_w(dp(144.))
        .h(dp(24.))
        .text_xs()
        .line_height(dp(16.))
        // A press on the trigger closes the open list before its click arrives.
        .on_mouse_down(MouseButton::Left, move |_, _, _| SHOWN.set(shown))
        .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
            let shown = shown || (SHOWN.take() && !event.is_keyboard());
            open(this, !shown, cx);
        }));
    let popup = rows.map(|rows| {
        let at = rows.iter().position(|(_, picked)| *picked);
        // The picked row lies over the trigger where the rows above it have room.
        let over = at.map(|at| at as f32 * 28.).filter(|above| *above <= 84.);
        let (top, side) = over.map_or((28., 0.), |above| (-7. - above, -5.));
        let rows = rows.into_iter().enumerate().map(|(index, (name, picked))| {
            let row = select_item((id, index), None, name.clone(), picked, false, theme);
            menu::reachable(
                select_row_fill(row, false, picked, theme),
                name,
                theme.accent,
            )
            .on_click(cx.listener(move |this, _, _, cx| pick(this, index, cx)))
        });
        deferred(
            div()
                .absolute()
                .top(px(top))
                .left(px(side))
                .right(px(side * 5.))
                .child(
                    menu::surface(theme)
                        .id((id, usize::MAX))
                        .starts_at(at)
                        .w_full()
                        .on_mouse_down_out(cx.listener(move |this, _, _, cx| open(this, false, cx)))
                        .max_h(dp(320.))
                        .overflow_y_scroll()
                        .children(rows),
                ),
        )
        .with_priority(1)
    });
    div()
        .relative()
        .flex_1()
        .min_w_0()
        .child(trigger)
        .children(popup)
}

/// A list inside a scrolling page: the wheel moves the page only once the list is at its end.
fn contained(element: Stateful<Div>, list: &ListState) -> Stateful<Div> {
    let list = list.clone();
    let before = Rc::new(Cell::new(list.logical_scroll_top()));
    element.on_scroll(move |_, _, cx| {
        let same = |a: ListOffset, b: ListOffset| {
            a.item_ix == b.item_ix && a.offset_in_item == b.offset_in_item
        };
        let now = list.logical_scroll_top();
        if !same(before.replace(now), now) {
            cx.stop_propagation();
        }
    })
}

fn border(theme: &Theme) -> gpui_kit::Hsla {
    theme.border.opacity(0.6)
}

fn plural(count: usize, one: &str, many: &str) -> String {
    let count_text = crate::locale::number(count);
    crate::i18n::counted_as(
        count,
        &count_text,
        &format!("{{n}} {one}"),
        &format!("{{n}} {many}"),
    )
}

/// Straight BGRA pixels as a texture.
fn texture(width: u32, height: u32, bytes: Vec<u8>) -> Option<Arc<RenderImage>> {
    let buffer = image::RgbaImage::from_raw(width, height, bytes)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buffer)])))
}

/// The width in device pixels for a length on screen.
fn device_pixels(length: f32, window: &Window) -> u32 {
    (length * window.scale_factor()).round().max(1.) as u32
}

/// `rrggbb`, with transparency laid over `under`.
fn hex(color: gpui_kit::Hsla, under: gpui_kit::Hsla) -> String {
    let color = gpui_kit::Rgba::from(crate::settings::widgets::over(color, under));
    let byte = |part: f32| (part.clamp(0., 1.) * 255.).round() as u8;
    format!(
        "{:02x}{:02x}{:02x}",
        byte(color.r),
        byte(color.g),
        byte(color.b)
    )
}

/// `InputGroup variant="popover" size="lg"` around a find field.
pub fn find_field(input: &Entity<InputState>, theme: &Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap_1()
        .h(dp(36.))
        .pl(dp(10.))
        .pr(dp(6.))
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .bg(theme.popover)
        .shadow(vec![
            crate::ui::css_shadow(gpui_kit::black().opacity(0.1), 4., 6., -1.),
            crate::ui::css_shadow(gpui_kit::black().opacity(0.1), 2., 4., -2.),
        ])
        .text_sm()
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(Input::new(input).appearance(false).px_0()),
        )
}

/// `size="icon-xs" variant="ghost"` inside a find field.
pub fn find_button(
    id: &'static str,
    glyph: &'static str,
    enabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let button = crate::settings::widgets::ghost_button(id, Some(glyph), None, 24., theme);
    if enabled {
        button
    } else {
        button.opacity(0.64).cursor_default()
    }
}
