//! Mermaid diagrams (`MermaidDiagram.tsx`), in chat code fences and `.mmd` files. Starting the
//! engine that lays them out costs far more than a diagram, so one worker draws them all; it ends
//! after a minute without one.

use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::{
    App, AsyncApp, BorrowAppContext as _, Context, FocusHandle, Global, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, ParentElement, Pixels, Render, RenderImage, SharedString,
    StatefulInteractiveElement, Styled, Task, Window, canvas, div, img, px,
};
use t3_preview::protocol::{Failure, Kind, Reply, Request};

use super::texture;
use super::worker::{Answered, OPEN_TIME, REQUEST_TIME, Stopped, Worker};
use crate::attachment_view::{Item, OpenAttachments};
use crate::i18n::t;
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::theme::{Theme, radius};
use crate::ui::theme;

const IDLE_TIME: Duration = Duration::from_secs(60);
/// What drawn diagrams may hold, so that one scrolled back into view is there at once.
const KEPT_BYTES: usize = 48 * 1024 * 1024;
/// The longest side of an expanded diagram, in device pixels.
const EXPANDED_EDGE: f32 = 4096.;

#[derive(Clone)]
struct Drawn {
    image: Arc<RenderImage>,
    natural: [f32; 2],
}

type Drawing = Result<Drawn, SharedString>;

#[derive(Default)]
struct Diagrams {
    worker: Option<Rc<Worker>>,
    /// Oldest first.
    kept: Vec<(u64, Drawing)>,
    /// The column of the last diagram, the likely one of the next.
    width: f32,
    idle: Option<Task<()>>,
}

impl Global for Diagrams {}

impl Diagrams {
    fn worker(&mut self, cx: &App) -> Rc<Worker> {
        self.worker
            .get_or_insert_with(|| {
                let worker = Rc::new(Worker::start());
                let open = Request::Open {
                    kind: Kind::Mermaid,
                    name: String::new(),
                };
                let opened = worker.ask(open, Arc::default(), OPEN_TIME);
                // Requests nobody waits for are skipped.
                cx.spawn(async move |_| drop(opened.await)).detach();
                worker
            })
            .clone()
    }

    fn keep(&mut self, key: u64, drawing: Drawing, cx: &mut App) {
        self.kept.retain(|(kept, _)| *kept != key);
        self.kept.push((key, drawing));
        let size = |drawing: &Drawing| {
            drawing.as_ref().map_or(0, |drawn| {
                let size = drawn.image.size(0);
                size.width.0 as usize * size.height.0 as usize * 4
            })
        };
        let mut total: usize = self.kept.iter().map(|(_, drawing)| size(drawing)).sum();
        // A shown diagram has another owner and stays.
        self.kept.retain(|(kept, drawing)| {
            let Ok(drawn) = drawing else {
                return true;
            };
            if total <= KEPT_BYTES || *kept == key || Arc::strong_count(&drawn.image) > 1 {
                return true;
            }
            total -= size(drawing);
            cx.drop_image(drawn.image.clone(), None);
            false
        });
    }
}

/// Draws with the shared worker, starting it again once if another diagram ended it.
async fn draw(request: Request, cx: &mut AsyncApp) -> Answered {
    let mut answer = Err(Stopped::Ended);
    for _ in 0..2 {
        let worker = cx.update(|cx| {
            cx.update_default_global(|diagrams: &mut Diagrams, cx| {
                diagrams.idle = None;
                diagrams.worker(cx)
            })
        });
        answer = worker
            .ask(request.clone(), Arc::default(), REQUEST_TIME)
            .await;
        cx.update(|cx| {
            cx.update_default_global(|diagrams: &mut Diagrams, cx| {
                let current = diagrams.worker.as_ref();
                if answer.is_err() && current.is_some_and(|current| Rc::ptr_eq(current, &worker)) {
                    diagrams.worker = None;
                }
                diagrams.idle = Some(cx.spawn(async move |cx| {
                    cx.background_executor().timer(IDLE_TIME).await;
                    cx.update_global(|diagrams: &mut Diagrams, _| diagrams.worker = None);
                }));
            });
        });
        if !matches!(answer, Err(Stopped::Ended)) {
            break;
        }
    }
    answer
}

fn drawing(answer: Answered) -> Drawing {
    let failed = || SharedString::from(t("The diagram could not be rendered."));
    match answer {
        Ok((
            Reply::Picture {
                width,
                height,
                natural,
                ..
            },
            bytes,
        )) => Ok(Drawn {
            image: texture(width, height, bytes).ok_or_else(failed)?,
            natural: natural.map(|side| side as f32),
        }),
        Ok((
            Reply::Error {
                failure: Failure::Diagram(message),
            },
            _,
        )) => Err(message.into()),
        _ => Err(failed()),
    }
}

/// The variables of `.pele` in `index.css`.
fn colors(theme: &Theme) -> Vec<(String, String)> {
    let css = |color: Hsla| {
        let color = gpui_kit::Rgba::from(color);
        let [r, g, b] = [color.r, color.g, color.b].map(|part| (part * 255.).round() as u8);
        format!("rgba({r},{g},{b},{})", color.a)
    };
    [
        ("bg", theme.background),
        ("fg", theme.foreground),
        ("muted", theme.muted_foreground),
        ("line", theme.muted_foreground),
        ("surface", crate::code_block::secondary(theme)),
        ("surface-alt", theme.accent),
        ("border", theme.foreground.opacity(0.28)),
        ("accent", theme.primary),
        ("critical", theme.destructive),
    ]
    .into_iter()
    .map(|(name, color)| (format!("--pele-{name}"), css(color)))
    .collect()
}

/// Syntax that could load something or change how the diagram is read (`MermaidViewer`). Such a
/// file shows as source.
fn refused(source: &str) -> bool {
    static SYNTAX: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?im)%%\s*\{|^\s*---|</?[A-Za-z]|<[!?]|@\s*\{|\b(?:img|image)\s*:|url\s*\(|@import|(?:https?|data|blob|file):",
        )
        .ok()
    });
    SYNTAX.as_ref().is_none_or(|syntax| syntax.is_match(source))
}

pub struct DiagramView {
    source: SharedString,
    /// The request being drawn or shown.
    asked: Option<u64>,
    shown: Option<Drawing>,
    width: Rc<Cell<Option<Pixels>>>,
    focus: FocusHandle,
    task: Task<()>,
    expanding: Task<()>,
}

impl DiagramView {
    pub fn new(source: SharedString, cx: &Context<Self>) -> Self {
        Self {
            source,
            asked: None,
            shown: None,
            width: Rc::default(),
            focus: cx.focus_handle(),
            task: Task::ready(()),
            expanding: Task::ready(()),
        }
    }

    fn request(&self, width: f32, scale: f32, theme: &Theme) -> Request {
        Request::Diagram {
            source: self.source.trim().to_owned(),
            width,
            scale,
            colors: colors(theme),
        }
    }

    /// Asks for the drawing at this width unless it is there.
    fn update(&mut self, width: f32, window: &Window, theme: &Theme, cx: &mut Context<Self>) {
        let scale = window.scale_factor();
        let request = self.request(width, scale, theme);
        let mut hasher = DefaultHasher::new();
        if let Request::Diagram { source, colors, .. } = &request {
            (source, colors, width.to_bits(), scale.to_bits()).hash(&mut hasher);
        }
        let key = hasher.finish();
        if self.asked == Some(key) {
            return;
        }
        self.asked = Some(key);
        let kept = cx.default_global::<Diagrams>().kept.iter();
        let kept = kept.rev().find(|(kept, _)| *kept == key);
        if let Some((_, drawing)) = kept {
            self.shown = Some(drawing.clone());
            return;
        }
        self.task = cx.spawn(async move |this, cx| {
            let drawing = drawing(draw(request, cx).await);
            let _ = this.update(cx, |this, cx| {
                this.shown = Some(drawing.clone());
                cx.update_global(|diagrams: &mut Diagrams, cx| diagrams.keep(key, drawing, cx));
                cx.notify();
            });
        });
    }

    fn expand(&mut self, window: &Window, cx: &mut Context<Self>) {
        let (Some(Ok(drawn)), Some(width)) = (&self.shown, self.width.get()) else {
            return;
        };
        let natural = drawn.natural;
        let width = f32::from(width);
        let shown = natural[0].min(width).max(1.);
        let edge = shown.max(shown * natural[1] / natural[0].max(1.));
        let scale = (EXPANDED_EDGE / edge).min(window.scale_factor() * 4.);
        let request = self.request(width, scale, &theme(cx).clone());
        self.expanding = cx.spawn(async move |this, cx| {
            let Ok(drawn) = drawing(draw(request, cx).await) else {
                return;
            };
            let _ = this.update(cx, |_, cx| {
                let item = Item::shown(t("Mermaid diagram").into(), drawn.image, natural);
                let session = cx.global::<crate::session::SessionHandle>().0.clone();
                session.update(cx, |_, cx| {
                    cx.emit(OpenAttachments {
                        items: vec![item],
                        index: 0,
                    });
                });
            });
        });
    }
}

impl Render for DiagramView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let measured = self.width.get().map(f32::from);
        let guess = cx.default_global::<Diagrams>().width;
        let width = measured.unwrap_or(guess);
        if width > 0. {
            self.update(width, window, &theme, cx);
        }
        let cell = self.width.clone();
        let view = cx.entity().downgrade();
        let measure = canvas(
            move |bounds, window, cx| {
                if cell.replace(Some(bounds.size.width)) != Some(bounds.size.width) {
                    cx.default_global::<Diagrams>().width = f32::from(bounds.size.width);
                    if f32::from(bounds.size.width) != width {
                        super::redraw(&view, window, cx);
                    }
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full();
        let body = match &self.shown {
            // The source keeps the place until the drawing is there.
            None => div()
                .invisible()
                .py(dp(12.8))
                .text_size(dp(13.))
                .line_height(dp(17.875))
                .font_family(mono_font())
                .child(self.source.clone())
                .into_any_element(),
            Some(Err(message)) => failure(message, &self.source, &theme).into_any_element(),
            Some(Ok(drawn)) => {
                let ring = crate::dialog::focus_ring(&theme);
                // Its own pixels on whole device pixels: resampling blurs the labels.
                let scale = window.scale_factor();
                let size = drawn.image.size(0);
                let (shown, height) = (size.width.0 as f32 / scale, size.height.0 as f32 / scale);
                let left = ((width - shown).max(0.) / 2. * scale).round() / scale;
                div()
                    .id("diagram")
                    .track_focus(&self.focus)
                    .tab_index(0)
                    .flex()
                    .w_full()
                    .rounded(dp(6.))
                    .cursor(gpui_kit::CursorStyle::PointingHand)
                    .focus_visible(move |style| style.shadow(vec![ring]))
                    .child(
                        img(drawn.image.clone())
                            .flex_none()
                            .ml(px(left))
                            .w(px(shown))
                            .h(px(height)),
                    )
                    .on_click(cx.listener(|this, _, window, cx| this.expand(window, cx)))
                    .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            this.expand(window, cx);
                        }
                    }))
                    .into_any_element()
            }
        };
        div().relative().w_full().child(measure).child(body)
    }
}

/// `DiagramError`.
fn failure(message: &SharedString, source: &SharedString, theme: &Theme) -> gpui_kit::Div {
    div()
        .text_xs()
        .line_height(dp(16.))
        .child(
            div()
                .text_color(theme.destructive)
                .child(tr!("Unable to render diagram: {}", _ = message)),
        )
        .child(
            div()
                .mt_2()
                .px(dp(14.4))
                .py(dp(12.8))
                .rounded(radius())
                .border_1()
                .border_color(theme.code_block_border)
                .bg(theme.code_block)
                .font_family(mono_font())
                .child(source.clone()),
        )
}

/// `MermaidViewer`: a diagram file.
pub fn file_view(
    source: &str,
    window: &mut Window,
    theme: &Theme,
    cx: &mut App,
) -> gpui_kit::AnyElement {
    if refused(source) {
        return div()
            .p_6()
            .text_xs()
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(t(
                "This diagram contains resource URLs, markup, node metadata, or custom \
                 configuration. Show Mermaid source to inspect it safely.",
            ))
            .into_any_element();
    }
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    let id = gpui_kit::ElementId::Name(format!("diagram-file-{:x}", hasher.finish()).into());
    let view = window.use_keyed_state(id, cx, |_, cx| {
        DiagramView::new(source.to_owned().into(), cx)
    });
    div()
        .id("diagram-file")
        .flex_1()
        .min_h_0()
        .overflow_y_scroll()
        // The web keeps room for a scroll bar on both sides.
        .px(dp(30.))
        .py_6()
        .child(view)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::refused;

    #[test]
    fn files_that_could_load_something_are_refused() {
        for source in [
            "%%{init: {}}%%\nflowchart LR",
            "---\nconfig: {}\n---\nflowchart LR",
            "flowchart LR\n A@{ shape: rect }",
            "flowchart LR\n A[\"<img src=x>\"]",
            "flowchart LR\n click A \"https://example.com\"",
            "classDiagram\n style A fill:URL (x)",
        ] {
            assert!(refused(source), "{source}");
        }
        assert!(!refused("flowchart LR\n A[One] --> B{Two}\n A -.-> C"));
    }
}
