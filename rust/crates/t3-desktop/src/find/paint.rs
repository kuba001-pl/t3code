//! Painting the matches in the messages' text views, and in the code cards inside them.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::base::text::{CaretAffinity, RangeHighlight, RenderedText, TextViewState as State};
use gpui_kit::{
    AnyElement, App, Bounds, Element, ElementId, Entity, GlobalElementId, HighlightStyle, Hsla,
    InspectorElementId, IntoElement, LayoutId, Pixels, Point, ScrollHandle, SharedString,
    WeakEntity, Window, rgb,
};

use super::query::Query;
use crate::read_aloud::{Marks, colors};

/// The text views drawn while find is open, by message.
type Texts = Rc<RefCell<HashMap<String, WeakEntity<State>>>>;

/// Where the selected match is.
struct Seat {
    state: WeakEntity<State>,
    /// Its start in the text's source.
    source: usize,
    sideways: Option<ScrollHandle>,
}

/// The selected match's line, as last painted.
pub struct Spot {
    pub line: Bounds<Pixels>,
    /// Scrolls the code the match is in.
    pub sideways: Option<ScrollHandle>,
}

/// What the rows paint: a new one for every change of the query or the selected match.
pub struct Painting {
    query: Option<Query>,
    entry: String,
    occurrence: usize,
    seat: RefCell<Option<Seat>>,
    texts: Texts,
}

impl Painting {
    pub fn blank() -> Self {
        Self {
            query: None,
            entry: String::new(),
            occurrence: 0,
            seat: RefCell::default(),
            texts: Texts::default(),
        }
    }

    /// Paints `query` in the rows of `self`, with one match selected.
    pub fn with(&self, query: Query, entry: String, occurrence: usize) -> Self {
        Self {
            query: Some(query),
            entry,
            occurrence,
            seat: RefCell::default(),
            texts: self.texts.clone(),
        }
    }

    pub fn cleared(&self) -> Self {
        Self {
            texts: self.texts.clone(),
            ..Self::blank()
        }
    }

    pub fn entry(&self) -> &str {
        &self.entry
    }

    pub fn place(&self, cx: &App) -> Option<Spot> {
        let seat = self.seat.borrow();
        let seat = seat.as_ref()?;
        let state = seat.state.upgrade()?;
        let line = state
            .read(cx)
            .bounds_for_source_offset(seat.source, CaretAffinity::Downstream)?;
        Some(Spot {
            line,
            sideways: seat.sideways.clone(),
        })
    }

    /// How many matches of `query` a message has above `point`.
    pub fn above(&self, query: &Query, entry: &str, point: Point<Pixels>, cx: &App) -> usize {
        let Some(state) = self.texts.borrow().get(entry).and_then(WeakEntity::upgrade) else {
            return 0;
        };
        let state = state.read(cx);
        let Some(hit) = state.source_offset_for_point(point) else {
            return 0;
        };
        let text = state.rendered_text();
        let Some(below) = text.range_for_source(hit.offset()..text.source().len()) else {
            return 0;
        };
        hits(query, &text).partition_point(|hit| hit.end <= below.start)
    }

    fn colors(selected: bool) -> (Hsla, Hsla) {
        let background = if selected { 0xee_a5_2b } else { 0xff_de_8b };
        (rgb(background).into(), rgb(0x21_18_0a).into())
    }

    /// How a line of `entry` above its text view is marked, and how many of its matches it has.
    pub fn in_line(&self, entry: &str, line: &str) -> (Vec<(Range<usize>, HighlightStyle)>, usize) {
        let hits = self.query.as_ref().map(|query| query.hits(line));
        let marks: Vec<_> = hits
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(index, range)| {
                let (background, ink) =
                    Self::colors(entry == self.entry && index == self.occurrence);
                let style = HighlightStyle {
                    color: Some(ink),
                    background_color: Some(background),
                    ..HighlightStyle::default()
                };
                (range, style)
            })
            .collect();
        let count = marks.len();
        (marks, count)
    }
}

fn hits(query: &Query, text: &RenderedText) -> Vec<Range<usize>> {
    let drawn = text.as_str();
    text.runs()
        .into_iter()
        .flat_map(|run| {
            let start = run.start;
            query
                .hits(&drawn[run])
                .into_iter()
                .map(move |hit| hit.start + start..hit.end + start)
        })
        .collect()
}

/// Where the character at `at` of the drawn text comes from in the source.
fn source_of(text: &RenderedText, at: usize) -> usize {
    let source = text.source();
    let (mut low, mut high) = (0, source.len());
    // The shortest start of the source that draws past `at`.
    while low < high {
        let middle = source.floor_char_boundary(low.midpoint(high));
        let next = source.ceil_char_boundary(middle + 1);
        let draws = text
            .range_for_source(0..next)
            .is_some_and(|drawn| drawn.end > at);
        if draws {
            high = middle;
        } else {
            low = next;
        }
    }
    low.min(source.len())
}

/// A passage marked for another reason, and its colour.
pub type Passage = (Range<usize>, Hsla);

/// What one text view paints.
#[derive(Default)]
struct Painted {
    by: Option<Rc<Painting>>,
    marks: Option<Marks>,
    passage: Option<Passage>,
    dark: bool,
    text: Option<RenderedText>,
    hits: Rc<[Range<usize>]>,
}

/// One message's matches and what is read of it, for the code cards and the formulas inside it.
pub struct InCard {
    painting: Option<Rc<Painting>>,
    marks: Option<Marks>,
    passage: Option<Passage>,
    text: RenderedText,
    hits: Rc<[Range<usize>]>,
    /// The selected match, when it is in this message.
    selected: Option<usize>,
}

/// What read aloud marks in `text`: the block, the word over it, and the word under the pointer.
fn read_marks(marks: &Marks, text: &RenderedText, dark: bool) -> Vec<RangeHighlight> {
    if *marks.source != *text.source() {
        return Vec::new();
    }
    let (block, word) = colors(dark);
    let place = |range: &Range<usize>| text.range_for_source(range.clone());
    let reading = marks.reading.as_ref();
    let tint = |range: Option<Range<usize>>, color| {
        range.and_then(|range| place(&range).map(|range| RangeHighlight::new(range, color)))
    };
    let hover = tint(marks.hover.clone(), word).map(RangeHighlight::underline);
    let parts = [
        tint(reading.map(|reading| reading.block.clone()), block),
        tint(reading.map(|reading| reading.word.clone()), word),
        hover,
    ];
    parts.into_iter().flatten().collect()
}

#[allow(clippy::too_many_arguments)]
fn paint(
    id: &str,
    state: &Entity<State>,
    painting: Option<&Rc<Painting>>,
    marks: Option<&Marks>,
    passage: Option<Passage>,
    selected: Option<usize>,
    sideways: Option<&ScrollHandle>,
    window: &mut Window,
    cx: &mut App,
) -> InCard {
    let painted = window.use_keyed_state(SharedString::from(format!("{id}/found")), cx, |_, _| {
        Painted::default()
    });
    let text = state.read(cx).rendered_text();
    let dark = crate::ui::theme(cx).is_dark();
    let last = painted.read(cx);
    let is_painted = last.text.as_ref() == Some(&text)
        && match (&last.by, painting) {
            (Some(by), Some(painting)) => Rc::ptr_eq(by, painting),
            (None, None) => true,
            _ => false,
        }
        && last.marks.as_ref() == marks
        && last.passage == passage
        && last.dark == dark;
    let found = if is_painted {
        last.hits.clone()
    } else {
        let found: Rc<[Range<usize>]> = painting
            .and_then(|painting| painting.query.as_ref())
            .map_or_else(Vec::new, |query| hits(query, &text))
            .into();
        let read = marks.map(|marks| read_marks(marks, &text, dark));
        let found_marks = found.iter().enumerate().map(|(index, range)| {
            let (background, ink) = Painting::colors(selected == Some(index));
            RangeHighlight::new(range.clone(), background).ink(ink)
        });
        let marked = (passage.clone()).map(|(range, color)| RangeHighlight::new(range, color));
        // Find paints over the others where they overlap.
        let highlights = read.into_iter().flatten().chain(marked).chain(found_marks);
        let highlights: Vec<_> = highlights.collect();
        state.update(cx, |state, cx| {
            state.set_hit_testable(true, cx);
            // The ranges are the text's own, so they are never refused.
            let _ = state.set_range_highlights(highlights, cx);
        });
        if let Some(hit) = selected.and_then(|selected| found.get(selected))
            && let Some(painting) = painting
        {
            *painting.seat.borrow_mut() = Some(Seat {
                state: state.downgrade(),
                source: source_of(&text, hit.start),
                sideways: sideways.cloned(),
            });
        }
        painted.update(cx, |painted, _| {
            *painted = Painted {
                by: painting.cloned(),
                marks: marks.cloned(),
                passage: passage.clone(),
                dark,
                text: Some(text.clone()),
                hits: found.clone(),
            };
        });
        found
    };
    InCard {
        painting: painting.cloned(),
        marks: marks.cloned(),
        passage,
        text,
        hits: found,
        selected,
    }
}

fn unpaint(id: &str, state: &Entity<State>, window: &mut Window, cx: &mut App) {
    let painted = window.use_keyed_state(SharedString::from(format!("{id}/found")), cx, |_, _| {
        Painted::default()
    });
    if painted.read(cx).text.is_some() {
        painted.update(cx, |painted, _| *painted = Painted::default());
        state.update(cx, |state, cx| {
            state.set_hit_testable(false, cx);
            state.clear_range_highlights(cx);
        });
    }
}

fn text_state(id: &str, source: &str, window: &mut Window, cx: &mut App) -> Entity<State> {
    let state = window.use_keyed_state(SharedString::from(format!("{id}/text")), cx, |_, cx| {
        State::markdown(source, cx)
    });
    state.update(cx, |state, cx| state.set_text(source, cx));
    state
}

/// The text view state of a message, with its matches painted while find is open.
#[allow(clippy::too_many_arguments)]
pub fn message_text(
    id: &str,
    source: &str,
    entry: &str,
    // How many of the entry's matches are above this text.
    before: usize,
    painting: Option<&Rc<Painting>>,
    marks: Option<&Marks>,
    passage: impl FnOnce(&Entity<State>, &mut App) -> Option<Passage>,
    window: &mut Window,
    cx: &mut App,
) -> (Entity<State>, Option<InCard>) {
    let state = text_state(id, source, window, cx);
    let passage = passage(&state, cx);
    if painting.is_none() && marks.is_none() && passage.is_none() {
        unpaint(id, &state, window, cx);
        return (state, None);
    }
    let selected = painting.and_then(|painting| {
        painting
            .texts
            .borrow_mut()
            .insert(entry.to_owned(), state.downgrade());
        (entry == painting.entry)
            .then(|| painting.occurrence.checked_sub(before))
            .flatten()
    });
    let within = paint(
        id, &state, painting, marks, passage, selected, None, window, cx,
    );
    (state, Some(within))
}

impl InCard {
    /// Which of the matches in the card drawn from `source` is the selected one.
    fn selected_in(&self, source: Range<usize>) -> Option<usize> {
        let selected = self.selected?;
        let hit = self.hits.get(selected)?;
        let card = self.text.range_for_source(source)?;
        let first = self.hits.partition_point(|hit| hit.start < card.start);
        (card.contains(&hit.start)).then(|| selected - first)
    }

    /// The part of the marked passage that is in the card drawn from `source`.
    fn passage_in(&self, source: &Range<usize>) -> Option<Passage> {
        let (passage, color) = self.passage.as_ref()?;
        let card = self.text.range_for_source(source.clone())?;
        let (from, to) = (passage.start.max(card.start), passage.end.min(card.end));
        (from < to).then(|| (from - card.start..to - card.start, *color))
    }

    /// What is read of the code drawn from `source`, in the text `card` its card holds.
    fn read_in(&self, source: &Range<usize>, card: &str) -> Option<Marks> {
        let marks = self.marks.as_ref()?;
        let reading = marks.reading.as_ref()?;
        let is_read = reading.block.start < source.end && reading.block.end > source.start;
        let written = marks.source.get(source.clone()).filter(|_| is_read)?;
        // Both begin with a fence of their own.
        let (from, to) = (written.find('\n')? + 1, card.find('\n')? + 1);
        let word = reading.word.start.checked_sub(source.start + from);
        let word = word.map(|at| to + at..to + at + reading.word.len());
        let word = word.filter(|word| {
            let said = marks.source.get(reading.word.clone());
            said.is_some() && card.get(word.clone()) == said
        });
        Some(Marks {
            source: card.to_owned().into(),
            reading: Some(crate::read_aloud::Reading {
                block: 0..card.len(),
                word: word.unwrap_or_default(),
            }),
            hover: None,
        })
    }
}

thread_local! {
    static MESSAGE: RefCell<Option<Rc<InCard>>> = const { RefCell::new(None) };
}

/// Whether the selected match is in the card drawn from `source`.
pub fn is_selected(source: Option<Range<usize>>) -> bool {
    MESSAGE.with_borrow(|message| {
        let place = message.as_ref().zip(source);
        place.is_some_and(|(message, source)| message.selected_in(source).is_some())
    })
}

/// The tint of what is drawn whole from `source`, such as a formula, while it is read.
pub fn tint(source: Option<Range<usize>>, cx: &App) -> Option<Hsla> {
    let source = source?;
    MESSAGE.with_borrow(|message| {
        let reading = message.as_ref()?.marks.as_ref()?.reading.as_ref()?;
        let meets = |range: &Range<usize>| range.start < source.end && range.end > source.start;
        let (block, word) = colors(crate::ui::theme(cx).is_dark());
        if meets(&reading.word) {
            Some(word)
        } else {
            meets(&reading.block).then_some(block)
        }
    })
}

/// The text view state of a code card's text, with the matches of the message it is in.
pub fn card_text(
    id: &str,
    text: &str,
    source: Option<Range<usize>>,
    sideways: &ScrollHandle,
    window: &mut Window,
    cx: &mut App,
) -> Entity<State> {
    let state = text_state(id, text, window, cx);
    let message = MESSAGE.with_borrow(Clone::clone);
    let Some(message) = message else {
        unpaint(id, &state, window, cx);
        return state;
    };
    let marks = (source.as_ref()).and_then(|source| message.read_in(source, text));
    let passage = (source.as_ref()).and_then(|source| message.passage_in(source));
    if message.painting.is_none() && marks.is_none() && passage.is_none() {
        unpaint(id, &state, window, cx);
        return state;
    }
    let selected = source.and_then(|source| message.selected_in(source));
    paint(
        id,
        &state,
        message.painting.as_ref(),
        marks.as_ref(),
        passage,
        selected,
        Some(sideways),
        window,
        cx,
    );
    state
}

/// Draws a message so that the cards inside it know its matches.
pub struct Within {
    message: Option<Rc<InCard>>,
    child: AnyElement,
}

impl Within {
    pub fn new(message: Option<InCard>, child: impl IntoElement) -> Self {
        Self {
            message: message.map(Rc::new),
            child: child.into_any_element(),
        }
    }

    fn run<R>(&mut self, draw: impl FnOnce(&mut AnyElement) -> R) -> R {
        let outer = MESSAGE.replace(self.message.clone());
        let result = draw(&mut self.child);
        MESSAGE.set(outer);
        result
    }
}

impl Element for Within {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.run(|child| child.request_layout(window, cx)), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.run(|child| {
            child.prepaint(window, cx);
        });
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        (): &mut (),
        (): &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.run(|child| child.paint(window, cx));
    }
}
