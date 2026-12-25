//! What a selection in a reply offers (`AssistantSelectionToolbar.tsx`, `selectionActions.ts`),
//! and the passages marked in replies: one a comment is written on, and one gone to
//! (`AssistantCitationSource.tsx`).

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use gpui_kit::base::text::{CaretAffinity, TextViewState as State};
use gpui_kit::base::{ElementExt as _, TextSelection};
use gpui_kit::{
    AnyElement, App, Bounds, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Hsla,
    InteractiveElement as _, IntoElement as _, MouseButton, MouseDownEvent, MouseUpEvent,
    ParentElement as _, Pixels, Point, ScrollEvent, SharedString, StatefulInteractiveElement as _,
    Styled as _, Subscription, Task, WeakEntity, Window, deferred, div, point, px,
};
use t3_client::t3_protocol::thread::TurnItemBody;

use super::Citation;
use crate::composer::Composer;
use crate::i18n::{meaning, t};
use crate::prefs::dp;
use crate::read_aloud::{self, Start};
use crate::session::{Selection, Session, ThreadModel};
use crate::settings::widgets::{ghost_small, ghost_small_width};
use crate::theme::{Theme, radius};

const SETTLE: Duration = Duration::from_millis(150);
const GAP: f32 = 6.;
const MARGIN: f32 = 8.;
const HEIGHT: f32 = 28.;
/// Frames a reply that was gone to gets to be laid out.
const PATIENCE: u8 = 60;

/// How long a passage that was gone to stays marked, and the highest share of its colour.
const PULSE: f32 = 0.65;
const HOLD: f32 = 1.575;
const FADE: f32 = 0.45;
const PEAK: f32 = 0.45;

/// A quote was opened: its thread marks it.
pub struct Shown(pub Citation);

impl EventEmitter<Shown> for Session {}

/// A finished or running reply on screen.
#[derive(Clone)]
struct Reply {
    state: WeakEntity<State>,
    thread: String,
    item: String,
    message: String,
    /// Whether reading it aloud is offered.
    is_read: bool,
}

/// The passage a new quote was taken from.
#[derive(Clone)]
pub struct Source {
    /// What read aloud calls the reply.
    reply: SharedString,
    state: WeakEntity<State>,
    /// In the reply's text as it is drawn, and in its markdown.
    drawn: Range<usize>,
    source: Range<usize>,
    /// Where the pointer let go, for text whose place is not known.
    released: Point<Pixels>,
}

impl Source {
    /// Its last line, as last painted.
    pub fn line(&self, cx: &App) -> Option<Bounds<Pixels>> {
        let state = self.state.upgrade()?;
        let state = state.read(cx);
        let end = state.bounds_for_source_offset(self.source.end, CaretAffinity::Upstream);
        let end = end.unwrap_or_else(|| {
            let half = point(px(0.), dp(10.));
            Bounds::from_corners(self.released - half, self.released + half)
        });
        let within = state.bounds();
        let right = end.right().clamp(within.left(), within.right());
        Some(Bounds::from_corners(
            point(right, end.top()),
            point(right, end.bottom()),
        ))
    }
}

struct Picked {
    reply: Reply,
    quote: Citation,
    source: Source,
    /// The selection's first and last line, in the window, and how far the list was scrolled.
    top: Pixels,
    bottom: Pixels,
    is_shown: bool,
}

struct Marked {
    quote: Citation,
    /// Once it was found and scrolled to.
    since: Option<Instant>,
    patience: u8,
}

pub struct Quotes {
    session: Entity<Session>,
    model: Entity<ThreadModel>,
    composer: Entity<Composer>,
    replies: HashMap<SharedString, Reply>,
    pressed: Option<Point<Pixels>>,
    picked: Option<Picked>,
    settle: Option<Task<()>>,
    marked: Option<Marked>,
    thread: Option<String>,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Quotes {
    pub fn new(
        session: Entity<Session>,
        model: Entity<ThreadModel>,
        composer: Entity<Composer>,
        cx: &mut Context<Self>,
    ) -> Self {
        let here = cx.weak_entity();
        let subscriptions = vec![
            cx.observe(&model, |this: &mut Self, model, cx| {
                let thread = &model.read(cx).thread_id;
                if *thread != this.thread {
                    this.thread.clone_from(thread);
                    this.picked = None;
                    this.replies.clear();
                }
            }),
            cx.subscribe(&session, |this, _, Shown(quote): &Shown, cx| {
                this.marked = Some(Marked {
                    quote: quote.clone(),
                    since: None,
                    patience: PATIENCE,
                });
                cx.notify();
            }),
            cx.intercept_keystrokes(move |event, window, cx| {
                let key = &event.keystroke;
                let bare = !key.modifiers.modified();
                let taken = here.update(cx, |this, cx| {
                    let shows = this.picked.as_ref().is_some_and(|picked| picked.is_shown);
                    match key.key.as_str() {
                        "escape" if bare && shows => {
                            this.dismiss(cx);
                            true
                        }
                        "tab" if bare && shows && !this.focus.contains_focused(window, cx) => {
                            window.focus(&this.focus, cx);
                            true
                        }
                        _ => false,
                    }
                });
                if taken.unwrap_or(false) {
                    cx.stop_propagation();
                }
            }),
        ];
        Self {
            session,
            model,
            composer,
            replies: HashMap::new(),
            pressed: None,
            picked: None,
            settle: None,
            marked: None,
            thread: None,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    /// Notes a reply that is drawn. The colour is under the passage of it that is marked.
    pub fn draw(
        &mut self,
        id: &SharedString,
        state: &Entity<State>,
        (thread, item, message): (&str, &str, &str),
        is_read: bool,
        theme: &Theme,
        cx: &App,
    ) -> Option<(Range<usize>, Hsla)> {
        let known = self.replies.get(id);
        if known.is_none_or(|known| known.state != *state || known.is_read != is_read) {
            self.replies.retain(|_, reply| reply.state.is_upgradable());
            let reply = Reply {
                state: state.downgrade(),
                thread: thread.to_owned(),
                item: item.to_owned(),
                message: message.to_owned(),
                is_read,
            };
            self.replies.insert(id.clone(), reply);
        }
        let color = theme.primary;
        let composer = self.composer.read(cx);
        if let Some(quote) = composer
            .commented()
            .filter(|quote| quote.message == message)
        {
            let place = quote.find(state.read(cx).rendered_text().as_str())?;
            return Some((place, color.opacity(PEAK)));
        }
        let marked = self.marked.as_ref()?;
        if marked.quote.message != message {
            return None;
        }
        let place = marked.quote.find(state.read(cx).rendered_text().as_str())?;
        let since = marked.since?.elapsed().as_secs_f32();
        Some((place, color.opacity(strength(since, cx.reduce_motion()))))
    }

    /// Goes on with the passage that is marked, once a frame while there is one.
    pub fn watch(this: &Entity<Self>, window: &mut Window, cx: &mut App) {
        if this.read(cx).marked.is_some() {
            this.update(cx, |_, cx| cx.on_next_frame(window, Self::go_on));
        }
    }

    fn go_on(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let Some(marked) = &mut self.marked else {
            return;
        };
        if let Some(since) = marked.since {
            if since.elapsed().as_secs_f32() > 1.5 * PULSE + HOLD + FADE {
                self.marked = None;
            }
            cx.notify();
            return;
        }
        let reply = self
            .replies
            .values()
            .find(|reply| reply.message == marked.quote.message);
        let state = reply.and_then(|reply| reply.state.upgrade());
        if let Some(state) = state {
            let found = state.read(cx).rendered_text();
            if marked.quote.find(found.as_str()).is_some() {
                marked.since = Some(Instant::now());
            } else {
                self.marked = None;
                let toast = crate::toast::Toast::new(
                    crate::toast::Kind::Warning,
                    t("The quoted text has changed"),
                );
                let says = t("Showing the source response. The saved quote is unchanged.");
                crate::toast::show(toast.description(says), cx);
            }
        } else if marked.patience == 0 {
            self.marked = None;
        } else {
            marked.patience -= 1;
        }
        cx.notify();
    }

    fn dismiss(&mut self, cx: &mut Context<Self>) {
        self.settle = None;
        if self.picked.take().is_some() {
            cx.notify();
        }
    }

    fn pressed(&mut self, event: &MouseDownEvent, inside: bool, cx: &mut Context<Self>) {
        self.dismiss(cx);
        self.pressed = (event.button == MouseButton::Left && inside).then_some(event.position);
    }

    fn released(&mut self, at: Point<Pixels>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(from) = self.pressed.take() {
            // The selection is made by the time of the next frame.
            cx.on_next_frame(window, move |this, window, cx| {
                this.pick(from, at, window, cx)
            });
            cx.notify();
        }
    }

    /// Takes over what was selected between two points.
    fn pick(
        &mut self,
        from: Point<Pixels>,
        to: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !TextSelection::has_selection(window, cx) {
            return;
        }
        let words = TextSelection::selected_text(window, cx);
        let words = words.trim();
        let start = if from.y < to.y { from } else { to };
        let found = self.replies.iter().find_map(|(id, reply)| {
            let state = reply.state.upgrade()?;
            let bounds = state.read(cx).bounds();
            (bounds.top() <= start.y && start.y < bounds.bottom())
                .then(|| (id.clone(), reply.clone(), state))
        });
        let (Some((id, reply, state)), false) = (found, words.is_empty()) else {
            return;
        };
        let (drawn, source) = {
            let state = state.read(cx);
            let text = state.rendered_text();
            let own = state.selected_source_range().filter(|own| !own.is_empty());
            // Code has a text of its own, so what is selected in it is looked up by its words.
            let near = own.clone().and_then(|own| text.range_for_source(own));
            let Some(drawn) = place(text.as_str(), words, near) else {
                return;
            };
            let source = own.unwrap_or_else(|| {
                let written = text.source();
                let line = words.lines().next().unwrap_or_default();
                let at = written.find(line).unwrap_or_default();
                at..at + line.len()
            });
            (drawn, source)
        };
        let session = self.session.read(cx);
        let Some(environment) = session.environment_id() else {
            return;
        };
        let text = state.read(cx).rendered_text();
        let quote = Citation::new(
            environment,
            &reply.thread,
            &reply.message,
            text.as_str(),
            drawn.clone(),
        );
        let Some(quote) = quote else {
            return;
        };
        // Where its lines are is known from the next frame on.
        state.update(cx, |state, cx| state.set_hit_testable(true, cx));
        let half = dp(10.);
        self.picked = Some(Picked {
            source: Source {
                reply: id,
                state: state.downgrade(),
                drawn,
                source,
                released: to,
            },
            reply,
            quote,
            top: from.y.min(to.y) - half,
            bottom: from.y.max(to.y) + half,
            is_shown: false,
        });
        cx.on_next_frame(window, |this, _, cx| this.show(cx));
        cx.notify();
    }

    /// Shows the actions beside the selection, if any of it is on screen.
    fn show(&mut self, cx: &mut Context<Self>) {
        let view = self.model.read(cx).list.viewport_bounds();
        let Some(picked) = &mut self.picked else {
            return;
        };
        let Some(state) = picked.source.state.upgrade() else {
            self.picked = None;
            return;
        };
        {
            let state = state.read(cx);
            let range = &picked.source.source;
            let first = state.bounds_for_source_offset(range.start, CaretAffinity::Downstream);
            let last = state.bounds_for_source_offset(range.end, CaretAffinity::Upstream);
            if first.is_some() || last.is_some() {
                picked.top = first.map_or(view.top(), |first| first.top());
                picked.bottom = last.map_or(view.bottom(), |last| last.bottom());
            }
        }
        picked.is_shown = picked.bottom > view.top() && picked.top < view.bottom();
        cx.notify();
    }

    fn scrolled(&mut self, by: Pixels, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picked) = self.picked.as_mut().filter(|_| self.pressed.is_none()) else {
            return;
        };
        picked.is_shown = false;
        picked.top += by;
        picked.bottom += by;
        self.settle = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SETTLE).await;
            let _ = this.update(cx, |this, cx| this.show(cx));
        }));
        cx.notify();
    }

    /// Whether the selection can be cited; `chat.citeSelection` cites it.
    pub fn cite(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let shown = self.picked.as_ref().filter(|picked| picked.is_shown);
        let Some(picked) = shown.filter(|picked| !picked.quote.is_too_long()) else {
            return false;
        };
        let (quote, source) = (picked.quote.clone(), picked.source.clone());
        let composer = self.composer.clone();
        cx.defer_in(window, move |this, window, cx| {
            let cited =
                composer.update(cx, |composer, cx| composer.cite(&quote, source, window, cx));
            if cited {
                TextSelection::clear(window, cx);
                this.dismiss(cx);
            }
        });
        true
    }

    fn cite_now(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cite(window, cx);
    }

    fn ask_beside(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(picked) = &self.picked else {
            return;
        };
        let draft = format!("{} ", picked.quote.markdown());
        let started = self
            .session
            .update(cx, |session, cx| session.draft_side_chat(draft, cx));
        if started {
            TextSelection::clear(window, cx);
            self.dismiss(cx);
        }
    }

    fn read(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(picked), Some(reader)) = (&self.picked, read_aloud::handle(cx)) else {
            return;
        };
        let (id, from) = (picked.source.reply.clone(), picked.source.source.start);
        let model = self.model.read(cx);
        let markdown = model.detail.as_ref().and_then(|detail| {
            let row = (detail.rows.iter()).find(|row| row.item.base.id == picked.reply.item)?;
            match &row.item.body {
                TurnItemBody::AssistantMessage { text, .. } => Some(text.as_str()),
                _ => None,
            }
        });
        if let Some(markdown) = markdown.map(read_aloud::shown) {
            let settings = read_aloud::Settings::read(cx);
            reader.update(cx, |reader, cx| {
                reader.start(id, markdown, settings, Start::Word(from), true, cx);
            });
        }
        TextSelection::clear(window, cx);
        self.dismiss(cx);
    }

    /// The actions, for the timeline's box to hold.
    pub fn toolbar(
        this: &Entity<Self>,
        theme: &Theme,
        window: &Window,
        cx: &App,
    ) -> Option<AnyElement> {
        let quotes = this.read(cx);
        let picked = quotes.picked.as_ref().filter(|picked| picked.is_shown)?;
        let state = picked.source.state.upgrade()?;
        let session = quotes.session.read(cx);
        let view = quotes.model.read(cx).list.viewport_bounds();
        let too_long = picked.quote.is_too_long();
        let asks = session.side_chats_offered() && session.side_chat_blocked(cx).is_none();
        let reads = picked.reply.is_read && !read_aloud::Settings::read(cx).is_off();
        let cites = matches!(session.selection, Selection::Thread(_));
        type Act = fn(&mut Quotes, &mut Window, &mut Context<Quotes>);
        let cite = if too_long {
            t("Shorten selection")
        } else {
            meaning(0x1d69_3f24_0f41_851d, "Cite")
        };
        let offered: Vec<(&'static str, &'static str, &'static str, bool, Act)> = [
            cites.then_some(("cite", "quote", cite, too_long, Self::cite_now as Act)),
            asks.then_some((
                "ask-beside",
                "messages-square",
                t("Ask in side chat"),
                too_long,
                Self::ask_beside,
            )),
            reads.then_some((
                "read-from",
                "volume-2",
                t("Read from here"),
                false,
                Self::read,
            )),
        ]
        .into_iter()
        .flatten()
        .collect();
        if offered.is_empty() {
            return None;
        }
        let widths = offered
            .iter()
            .map(|(_, _, label, ..)| ghost_small_width(label, window));
        let most = (view.size.width - dp(2. * MARGIN)).max(px(0.));
        let around = dp(8.) + px(2.);
        let (mut lines, mut line, mut width) = (1, px(0.), px(0.));
        for button in widths {
            let next = if line > px(0.) {
                line + dp(2.) + button
            } else {
                button
            };
            line = if next + around > most && line > px(0.) {
                lines += 1;
                button
            } else {
                next
            };
            width = width.max(line);
        }
        let width = width + around;
        let height = dp(HEIGHT) * lines as f32 + dp(2.) * (lines - 1) as f32 + around;
        let left = state.read(cx).bounds().left() - view.left();
        let left = left
            .min(view.size.width - dp(MARGIN) - width)
            .max(dp(MARGIN));
        let above = picked.top.max(view.top()) - dp(GAP) - height;
        let below = picked.bottom.min(view.bottom()) + dp(GAP);
        let (first, last) = (view.top() + dp(MARGIN), view.bottom() - dp(MARGIN) - height);
        let top = if above >= first {
            above
        } else if below <= last {
            below
        } else {
            first
        };
        let buttons =
            offered
                .into_iter()
                .enumerate()
                .map(|(at, (id, icon, label, disabled, act))| {
                    let quotes = this.clone();
                    let button = ghost_small(id, icon, label, theme);
                    let button = if at == 0 {
                        button.track_focus(&quotes.read(cx).focus)
                    } else {
                        button.tab_index(0)
                    };
                    if disabled {
                        return button.opacity(0.64).into_any_element();
                    }
                    button
                        .on_click(move |_: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            quotes.update(cx, |quotes, cx| act(quotes, window, cx));
                        })
                        .into_any_element()
                });
        let bar = div()
            .id("selection-actions")
            .absolute()
            .left(left)
            .top(top - view.top())
            .max_w(most)
            .flex()
            .flex_wrap()
            .gap(dp(2.))
            .p_1()
            .rounded(radius())
            .border_1()
            .border_color(theme.border)
            .bg(theme.popover)
            .text_color(theme.foreground)
            .shadow_lg()
            .occlude()
            .keep_text_selection("selection-actions-keep")
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .children(buttons);
        Some(deferred(bar).with_priority(1).into_any_element())
    }

    /// Follows the pointer over the timeline, which this fills.
    pub fn pointer_watch(this: &Entity<Self>) -> AnyElement {
        let quotes = this.clone();
        gpui_kit::canvas(
            |bounds, window, _| window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal),
            move |bounds, hitbox, window, _| {
                let (downs, ups) = (quotes.clone(), quotes.clone());
                window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
                    if !phase.capture() {
                        return;
                    }
                    let inside = hitbox.is_hovered(window);
                    // The actions cover the timeline: a press on them is theirs.
                    let on_actions = bounds.contains(&event.position)
                        && !inside
                        && downs.read(cx).picked.is_some();
                    if !on_actions {
                        downs.update(cx, |quotes, cx| quotes.pressed(event, inside, cx));
                    }
                });
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx| {
                    if phase.capture() && event.button == MouseButton::Left {
                        ups.update(cx, |quotes, cx| quotes.released(event.position, window, cx));
                    }
                });
                let quotes = quotes.clone();
                window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
                    if phase.capture() && bounds.contains(&event.position) {
                        let by = event.delta.pixel_delta(window.line_height()).y;
                        quotes.update(cx, |quotes, cx| quotes.scrolled(by, window, cx));
                    }
                });
            },
        )
        .absolute()
        .size_full()
        .into_any_element()
    }
}

/// How strongly the passage is marked `since` it was gone to: up, down, up, and held.
fn strength(since: f32, still: bool) -> f32 {
    let ease = |part: f32| part * part * (3. - 2. * part);
    let rise = 1.5 * PULSE;
    let share = if since >= rise + HOLD {
        1. - ease(((since - rise - HOLD) / FADE).min(1.))
    } else if since >= rise || still {
        1.
    } else {
        let part = since / (PULSE / 2.);
        let within = ease(part.fract());
        if part as u32 == 1 {
            1. - within
        } else {
            within
        }
    };
    share * PEAK
}

/// Where `words` are in a reply's `text`, whatever white space is between them: over `near` if
/// they are there several times.
fn place(text: &str, words: &str, near: Option<Range<usize>>) -> Option<Range<usize>> {
    let mut pattern = String::new();
    for word in words.split_whitespace() {
        if !pattern.is_empty() {
            pattern.push_str(r"\s+");
        }
        pattern.push_str(&regex::escape(word));
    }
    let found = regex::RegexBuilder::new(&pattern)
        .size_limit(1 << 24)
        .build()
        .ok()
        .and_then(|words| {
            let meets = |at: &regex::Match<'_>| {
                near.as_ref()
                    .is_none_or(|near| at.start() < near.end && near.start < at.end())
            };
            words.find_iter(text).find(meets).map(|at| at.range())
        });
    found.or(near)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_selection_is_found_where_it_was_made() {
        let text = "run it\nagain and run it again";
        assert_eq!(place(text, "run it again", None), Some(0..12));
        assert_eq!(place(text, "run it again", Some(20..23)), Some(17..29));
        assert_eq!(place(text, "• other", Some(3..5)), Some(3..5));
        assert_eq!(place(text, "other", None), None);
    }

    #[test]
    fn a_passage_pulses_twice_and_fades() {
        let at = |since| (strength(since, false) * 100.).round() as i32;
        assert_eq!(
            [0., 0.325, 0.65, 0.98, 2., 3.].map(at),
            [0, 45, 0, 45, 45, 0]
        );
        assert_eq!((strength(0.1, true) * 100.).round() as i32, 45);
    }
}
