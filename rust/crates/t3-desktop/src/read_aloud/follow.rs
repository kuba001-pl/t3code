//! Following a read reply in the thread: the marks under its block and word, the scrolling that
//! keeps the word in view, and the clicks that read from another word (`readAloudHighlight.ts`).

use std::ops::Range;
use std::time::{Duration, Instant};

use gpui_kit::base::TextSelection;
use gpui_kit::base::text::{CaretAffinity, TextViewState as State};
use gpui_kit::{
    AnyElement, App, Bounds, Context, CursorStyle, Entity, HitboxBehavior, Hsla,
    InteractiveElement as _, IntoElement, MouseButton, ParentElement as _, Pixels, Point,
    ScrollEvent, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    WeakEntity, Window, div, point, px,
};

use super::{Away, ReadAloud, Reading, handle};
use crate::session::ThreadModel;

/// After the user scrolls, following waits this long and for the word to be back in view.
const PAUSE: Duration = Duration::from_secs(3);
/// Following holds still this long after the pointer lands on a word, so a click hits that word.
const HOVER_HOLD: Duration = Duration::from_millis(1500);
/// The word stays in the middle of the timeline; leaving that band scrolls it to 40%.
const BAND: Range<f32> = 0.2..0.8;
const TARGET: f32 = 0.4;
const GLIDE: Duration = Duration::from_millis(320);
/// Frames a reply that was scrolled to gets to be laid out.
const PATIENCE: u8 = 30;

/// What is marked in a reply, in its markdown.
#[derive(Clone, Debug, PartialEq)]
pub struct Marks {
    pub source: SharedString,
    pub reading: Option<Reading>,
    /// The word a click reads from.
    pub hover: Option<Range<usize>>,
}

/// "Jump to current" was pressed.
pub struct Back;

impl gpui_kit::EventEmitter<Back> for ReadAloud {}

pub fn ask_back(cx: &mut App) {
    if let Some(reader) = handle(cx) {
        reader.update(cx, |_, cx| cx.emit(Back));
    }
}

/// Which reply of which thread this is, across machines.
pub fn reply_id(machine: u32, thread: &str, item: &str) -> SharedString {
    format!("{machine}:{thread}:{item}").into()
}

/// The item of `thread` that `id` names.
fn item_of<'a>(id: &'a str, thread: &str) -> Option<&'a str> {
    let (_, place) = id.split_once(':')?;
    place.strip_prefix(thread)?.strip_prefix(':')
}

/// The tints under the block and the word that are read (`--read-aloud-block`).
pub fn colors(dark: bool) -> (Hsla, Hsla) {
    let info = Hsla::from(gpui_kit::rgb(crate::theme::INFO));
    if dark {
        (info.opacity(0.22), info.opacity(0.55))
    } else {
        (info.opacity(0.09), info.opacity(0.32))
    }
}

struct Glide {
    distance: f32,
    done: f32,
    since: Instant,
}

/// One timeline's share in the reading.
pub struct Follower {
    model: Entity<ThreadModel>,
    /// The text of the reply that is read, once it was drawn.
    text: Option<(SharedString, WeakEntity<State>)>,
    hover: Option<(Range<usize>, Bounds<Pixels>, Instant)>,
    user_scrolled: Option<Instant>,
    /// The word last scrolled for.
    followed: Option<Range<usize>>,
    glide: Option<Glide>,
    /// Frames left to bring the word back into view.
    returning: u8,
    watched: bool,
    thread: Option<String>,
    _reader: Vec<Subscription>,
}

impl Follower {
    pub fn new(model: Entity<ThreadModel>, cx: &mut Context<Self>) -> Self {
        cx.observe(&model, |this, _, cx| this.thread_changed(cx))
            .detach();
        cx.on_release(|this, cx| stop_in(this.thread.as_deref(), cx))
            .detach();
        let reader = handle(cx);
        let subscriptions = reader.map(|reader| {
            vec![
                cx.observe(&reader, |this, _, cx| {
                    if this.is_near(cx) || this.text.is_some() {
                        cx.notify();
                    }
                }),
                cx.subscribe(&reader, |this, _, _: &Back, cx| {
                    if this.is_near(cx) {
                        this.user_scrolled = None;
                        this.returning = PATIENCE;
                        cx.notify();
                    }
                }),
            ]
        });
        Self {
            model,
            text: None,
            hover: None,
            user_scrolled: None,
            followed: None,
            glide: None,
            returning: 0,
            watched: false,
            thread: None,
            _reader: subscriptions.unwrap_or_default(),
        }
    }

    /// Speech follows the thread on screen.
    fn thread_changed(&mut self, cx: &mut Context<Self>) {
        let thread = &self.model.read(cx).thread_id;
        if *thread != self.thread {
            let left = std::mem::replace(&mut self.thread, thread.clone());
            stop_in(left.as_deref(), cx);
        }
    }

    /// Whether the reply that is read is one of this timeline's thread.
    fn is_near(&self, cx: &App) -> bool {
        let Some(reader) = handle(cx) else {
            return false;
        };
        let (reader, model) = (reader.read(cx), self.model.read(cx));
        let place = reader.id().filter(|_| reader.is_shown());
        place.is_some_and(|id| {
            let thread = model.thread_id.as_deref();
            thread.is_some_and(|thread| item_of(id, thread).is_some())
        })
    }

    /// The marks of reply `id`, while it is read.
    pub fn marks(&self, id: &str, cx: &App) -> Option<Marks> {
        let reader = handle(cx)?;
        let reader = reader.read(cx);
        if !reader.reads(id) {
            return None;
        }
        let source = reader.source(id)?.clone();
        Some(Marks {
            source,
            reading: reader.reading(id).cloned(),
            hover: self.hover.as_ref().map(|(word, ..)| word.clone()),
        })
    }

    fn state(&self, id: &str) -> Option<Entity<State>> {
        let (of, state) = self.text.as_ref()?;
        (of == id).then(|| state.upgrade()).flatten()
    }

    /// The box of a stretch of the reply on its first line, as last painted.
    fn line(state: &State, range: &Range<usize>) -> Option<Bounds<Pixels>> {
        let start = state.bounds_for_source_offset(range.start, CaretAffinity::Downstream)?;
        let end = state.bounds_for_source_offset(range.end, CaretAffinity::Upstream);
        let right = end
            .filter(|end| end.top() < start.bottom() && end.left() > start.left())
            .map_or(start.right(), |end| end.right());
        Some(Bounds::from_corners(
            start.origin,
            point(right, start.bottom()),
        ))
    }

    /// The word at `position` that is spoken, unless a link, a control, code or a formula is
    /// there.
    fn word_at(
        &self,
        id: &str,
        position: Point<Pixels>,
        cx: &App,
    ) -> Option<(Range<usize>, Bounds<Pixels>)> {
        let state = self.state(id)?;
        let state = state.read(cx);
        let hit = state
            .source_offset_for_point(position)
            .filter(|hit| hit.atom().is_none())?;
        let reader = handle(cx)?;
        let word = reader.read(cx).word_under(id, hit.offset())?;
        let line = Self::line(state, &word)?;
        line.contains(&position).then_some((word, line))
    }

    fn point_at(&mut self, id: &str, position: Point<Pixels>, cx: &mut Context<Self>) {
        let word = self.word_at(id, position, cx);
        let is_same = match (&word, &self.hover) {
            (Some((word, _)), Some((hovered, ..))) => word == hovered,
            (None, None) => true,
            _ => false,
        };
        if !is_same {
            self.hover = word.map(|(word, line)| (word, line, Instant::now()));
            cx.notify();
        }
    }

    /// A plain click on the reply: reads from its word, or from its block.
    fn click(&mut self, id: &str, position: Point<Pixels>, cx: &mut Context<Self>) {
        let Some(reader) = handle(cx) else {
            return;
        };
        if let Some((word, _)) = self.word_at(id, position, cx) {
            reader.update(cx, |reader, cx| reader.seek(id, word.start, cx));
            return;
        }
        let Some(state) = self.state(id) else {
            return;
        };
        let hit = state.read(cx).source_offset_for_point(position);
        let Some(hit) = hit.filter(|hit| hit.atom().is_none()) else {
            return;
        };
        reader.update(cx, |reader, cx| {
            if !reader.is_link(id, hit.offset()) {
                reader.jump(id, hit.offset(), cx);
            }
        });
    }

    fn scrolled_by_user(&mut self) {
        self.user_scrolled = Some(Instant::now());
        self.glide = None;
        self.returning = 0;
    }

    /// Looks where the word is once the frame that marks it is drawn.
    pub fn watch(this: &Entity<Self>, window: &mut Window, cx: &mut App) {
        let follower = this.read(cx);
        let is_idle = follower.text.is_none() && !follower.is_near(cx);
        if let Some(reader) = handle(cx) {
            reader.update(cx, ReadAloud::warm);
        }
        let follower = this.read(cx);
        if is_idle || follower.watched {
            return;
        }
        this.update(cx, |this, cx| {
            this.watched = true;
            cx.on_next_frame(window, Self::look);
        });
    }

    fn look(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.watched = false;
        let Some(reader) = handle(cx) else {
            return;
        };
        if !self.is_near(cx) {
            self.text = None;
            self.hover = None;
            self.followed = None;
            self.user_scrolled = None;
            self.glide = None;
            return;
        }
        let list = self.model.read(cx).list.clone();
        if list.is_scrollbar_dragging() {
            self.scrolled_by_user();
        }
        let state = reader.read(cx);
        let id = state.id().cloned().unwrap_or_default();
        let word = state.reading(&id).map(|reading| reading.word.clone());
        let last = state.away;
        let view = list.viewport_bounds();
        let line = word.as_ref().and_then(|word| {
            let state = self.state(&id)?;
            Self::line(state.read(cx), word)
        });
        let away = match (&word, line) {
            (None, _) => None,
            (Some(_), Some(line)) if line.bottom() < view.top() => Some(Away::Above),
            (Some(_), Some(line)) if line.top() > view.bottom() => Some(Away::Below),
            (Some(_), Some(_)) => None,
            // Scrolled so far that it is not laid out: it went the way it was last seen going.
            (Some(_), None) => Some(last.unwrap_or(Away::Below)),
        };
        if away != last {
            reader.update(cx, |reader, cx| {
                reader.away = away;
                cx.notify();
            });
        }
        if self.returning > 0 {
            self.returning -= 1;
            match line {
                Some(line) => {
                    self.returning = 0;
                    self.scroll_to(line, view, window, cx);
                }
                None => {
                    // The reply is laid out once the list is there.
                    if self.returning + 1 == PATIENCE
                        && let Some(row) = self.row_of(&id, cx)
                    {
                        list.scroll_to(gpui_kit::ListOffset {
                            item_ix: row,
                            offset_in_item: px(0.),
                        });
                    }
                    cx.notify();
                }
            }
        } else if self.followed != word {
            self.followed = word;
            if let Some(line) = line {
                self.follow(line, view, window, cx);
            }
        }
    }

    fn row_of(&self, id: &str, cx: &App) -> Option<usize> {
        let model = self.model.read(cx);
        let detail = model.detail.as_ref()?;
        let item = item_of(id, model.thread_id.as_deref()?)?;
        model.rows().iter().position(|row| match row {
            crate::timeline::Row::Assistant(at) => detail.rows[*at].item.base.id == item,
            _ => false,
        })
    }

    fn follow(
        &mut self,
        line: Bounds<Pixels>,
        view: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if (self.hover.as_ref()).is_some_and(|(.., since)| since.elapsed() < HOVER_HOLD) {
            return;
        }
        if let Some(at) = self.user_scrolled {
            // Never pull the user back: follow again once they bring the word into view.
            let is_out = line.bottom() < view.top() || line.top() > view.bottom();
            if at.elapsed() < PAUSE || is_out {
                return;
            }
            self.user_scrolled = None;
        }
        let height = view.size.height;
        let is_inside = line.top() >= view.top() + height * BAND.start
            && line.bottom() <= view.top() + height * BAND.end;
        if !is_inside {
            self.scroll_to(line, view, window, cx);
        }
    }

    fn scroll_to(
        &mut self,
        line: Bounds<Pixels>,
        view: Bounds<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let distance = f32::from(line.top() - view.top() - view.size.height * TARGET);
        if cx.reduce_motion() {
            self.model.read(cx).list.scroll_by(px(distance));
            cx.notify();
            return;
        }
        let is_moving = self.glide.is_some();
        self.glide = Some(Glide {
            distance,
            done: 0.,
            since: Instant::now(),
        });
        if !is_moving {
            cx.on_next_frame(window, Self::step);
        }
    }

    fn step(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(glide) = &mut self.glide else {
            return;
        };
        let part = (glide.since.elapsed().as_secs_f32() / GLIDE.as_secs_f32()).min(1.);
        // Ease in and out.
        let eased = part * part * (3. - 2. * part);
        let distance = glide.distance * eased - glide.done;
        glide.done += distance;
        self.model.read(cx).list.scroll_by(px(distance));
        if part < 1. {
            cx.on_next_frame(window, Self::step);
        } else {
            self.glide = None;
        }
        cx.notify();
    }
}

/// Ends the reading of a reply of `thread`.
fn stop_in(thread: Option<&str>, cx: &mut App) {
    let Some((thread, reader)) = thread.zip(handle(cx)) else {
        return;
    };
    reader.update(cx, |reader, cx| {
        if reader.id().is_some_and(|id| item_of(id, thread).is_some()) {
            reader.stop(cx);
        }
    });
}

/// The reply `id` as drawn, which answers the pointer while it is read.
pub fn on_page(
    follower: &Entity<Follower>,
    id: SharedString,
    state: &Entity<State>,
    reply: AnyElement,
    cx: &mut App,
) -> AnyElement {
    let hovered = follower.update(cx, |follower, _| {
        follower.text = Some((id.clone(), state.downgrade()));
        follower.hover.as_ref().map(|(_, line, _)| *line)
    });
    let (moves, clicks, leaves) = (follower.clone(), follower.clone(), follower.clone());
    let over = id.clone();
    div()
        .relative()
        .id(SharedString::from(format!("read:{id}")))
        .on_mouse_move(move |event, _, cx| {
            if event.pressed_button.is_none() {
                moves.update(cx, |follower, cx| {
                    follower.point_at(&over, event.position, cx);
                });
            }
        })
        .on_hover(move |inside, _, cx| {
            if !inside {
                leaves.update(cx, |follower, cx| {
                    if follower.hover.take().is_some() {
                        cx.notify();
                    }
                });
            }
        })
        .on_mouse_up(MouseButton::Left, move |event, window, cx| {
            let is_plain = event.click_count == 1 && !event.modifiers.modified();
            if is_plain && !event.modifiers.shift && !TextSelection::has_selection(window, cx) {
                clicks.update(cx, |follower, cx| follower.click(&id, event.position, cx));
            }
        })
        .child(reply)
        // The hand shows over the word only, above the text's own cursor.
        .children(hovered.map(|word| {
            gpui_kit::canvas(
                move |_, window, _| window.insert_hitbox(word, HitboxBehavior::Normal),
                |_, hitbox, window, _| {
                    window.set_cursor_style(CursorStyle::PointingHand, &hitbox);
                },
            )
            .absolute()
            .size_full()
        }))
        .into_any_element()
}

/// Notices the user's own scrolling of the timeline it lies over.
pub fn scroll_watch(follower: &Entity<Follower>) -> AnyElement {
    let follower = follower.clone();
    gpui_kit::canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            window.on_mouse_event(move |event: &ScrollEvent, phase, _, cx| {
                if phase.capture() && bounds.contains(&event.position) {
                    follower.update(cx, |follower, _| {
                        if follower.text.is_some() {
                            follower.scrolled_by_user();
                            // The text moves under the pointer.
                            follower.hover = None;
                        }
                    });
                }
            });
        },
    )
    .absolute()
    .size_full()
    .into_any_element()
}
