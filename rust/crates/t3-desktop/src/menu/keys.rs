//! The keyboard in an open menu (`Menu.Popup` of Base UI). [`Surface`] takes the focus when it
//! opens and gives it back when it closes: arrows, Home and End move over the rows and wrap,
//! letters go to the row that starts with them, Enter and Space pick, Escape and Tab close.
//!
//! The rows are tab stops of the surface's group, so the surface finds them in the frame on
//! screen and callers keep building them as plain elements.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use crate::prefs::dp;
use gpui_kit::{
    AnyElement, App, Bounds, Context, Div, ElementId, Entity, FocusHandle, Hsla,
    InteractiveElement, Interactivity, IntoElement, KeyDownEvent, MouseDownEvent, ParentElement,
    Pixels, PlatformInput, RenderOnce, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement, StyleRefinement, Styled, Window, canvas, div, px,
};

/// How long typed letters count as one word (`TYPEAHEAD_RESET_MS`).
pub const TYPING: Duration = Duration::from_millis(500);
/// More rows than any menu has.
const MOST: usize = 1000;

type Close = Rc<dyn Fn(&mut Window, &mut App)>;
type Names = Rc<RefCell<Named>>;

/// What the frame on screen drew inside a surface.
#[derive(Default)]
struct Named {
    rows: Vec<(Bounds<Pixels>, SharedString)>,
    /// The [`List`] the rows scroll in, where that is not the surface itself.
    list: Option<ScrollHandle>,
}

thread_local! {
    /// The names of the surface being laid out.
    static NAMING: RefCell<Names> = RefCell::default();
}

struct Keyboard {
    focus: FocusHandle,
    names: Names,
    typed: (String, Option<Instant>),
    scroll: ScrollHandle,
}

/// A menu's popup. Made by [`super::surface`].
#[derive(IntoElement)]
pub struct Surface {
    div: Div,
    names: Names,
    id: ElementId,
    close: Option<Close>,
    opens: Opens,
    /// The row the focus starts on.
    starts: Option<usize>,
}

/// What an opened surface does with the focus and which keys it takes.
#[derive(Clone, Default)]
enum Opens {
    #[default]
    Menu,
    /// A submenu leaves the focus alone unless it was opened with a key.
    Submenu,
    /// A search field above the rows has the focus. Enter in it picks the first row while
    /// `picks`, which is when the row is drawn highlighted.
    Search { field: FocusHandle, picks: bool },
    /// Buttons and fields, which Tab walks. Only Escape closes it.
    Popover,
}

impl Surface {
    pub(super) fn new(div: Div) -> Self {
        let names = Names::default();
        let naming = names.clone();
        // The first child, so it is laid out before the rows name themselves.
        let begin = canvas(move |_, _, _| NAMING.set(naming), |_, (), _, _| {});
        Self {
            div: div.child(begin.absolute().size_0()),
            names,
            id: "menu".into(),
            close: None,
            opens: Opens::Menu,
            starts: None,
        }
    }

    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = id.into();
        self
    }

    /// Closes the menu on a press outside, on Escape and on Tab.
    pub fn on_mouse_down_out(
        mut self,
        close: impl Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        let close = Rc::new(close);
        let by_key = close.clone();
        self.close.get_or_insert_with(|| {
            Rc::new(move |window, cx| by_key(&MouseDownEvent::default(), window, cx))
        });
        InteractiveElement::on_mouse_down_out(self, move |event, window, cx| {
            close(event, window, cx);
        })
    }

    /// What Escape and Tab do, where a press outside asks more than they need to.
    pub fn on_escape(mut self, close: impl Fn(&(), &mut Window, &mut App) + 'static) -> Self {
        self.close = Some(Rc::new(move |window, cx| close(&(), window, cx)));
        self
    }

    pub(super) fn follows(mut self) -> Self {
        self.opens = Opens::Submenu;
        self
    }

    /// The popup of a combobox: `field` takes the focus, and Enter in it picks the first row
    /// while `picks`.
    pub fn searched_by(mut self, field: FocusHandle, picks: bool) -> Self {
        self.opens = Opens::Search { field, picks };
        self
    }

    /// Starts on this row, a select's picked one, instead of above the first.
    pub fn starts_at(mut self, row: Option<usize>) -> Self {
        self.starts = row;
        self
    }

    pub(super) fn popover(mut self) -> Self {
        self.opens = Opens::Popover;
        self
    }
}

impl Styled for Surface {
    fn style(&mut self) -> &mut StyleRefinement {
        self.div.style()
    }
}

impl InteractiveElement for Surface {
    fn interactivity(&mut self) -> &mut Interactivity {
        self.div.interactivity()
    }
}

impl StatefulInteractiveElement for Surface {}

impl ParentElement for Surface {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.div.extend(elements);
    }
}

impl RenderOnce for Surface {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let (opens, starts) = (self.opens, self.starts);
        let keyboard = window.use_keyed_state(self.id.clone(), cx, |window, cx| {
            Keyboard::new(&opens, starts, window, cx)
        });
        let (focus, scroll) = keyboard.update(cx, |keyboard, _| {
            keyboard.names = self.names;
            (keyboard.focus.clone(), keyboard.scroll.clone())
        });
        let close = self.close;
        self.div
            .id(self.id)
            .track_focus(&focus)
            .track_scroll(&scroll)
            .tab_group()
            .on_key_down(move |event, window, cx| {
                if pressed(&keyboard, &opens, event, close.as_ref(), window, cx) {
                    window.prevent_default();
                    cx.stop_propagation();
                }
            })
    }
}

impl Keyboard {
    fn new(
        opens: &Opens,
        starts: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus = cx.focus_handle();
        let by_key = window.last_input_was_keyboard();
        if by_key || !matches!(opens, Opens::Submenu) {
            let back = window.focused(cx);
            let first = match opens {
                Opens::Search { field, .. } => field.clone(),
                _ => focus.clone(),
            };
            let (handle, enters) = (first.clone(), by_key && first == focus);
            window.defer(cx, move |window, cx| {
                window.focus(&handle, cx);
                let row = starts.and_then(|row| rows(&handle, window, cx).into_iter().nth(row));
                if let Some(row) = row {
                    window.focus(&row, cx);
                } else if enters {
                    window.focus_next(cx);
                }
            });
            let window = window.window_handle();
            cx.on_release(move |_, cx| {
                let Some(back) = back else { return };
                cx.defer(move |cx| {
                    let _ = window.update(cx, |_, window, cx| {
                        // A pick may have moved the focus on, to a dialog for one.
                        // Losing the field may have put it on the page around the trigger.
                        let falls_back = |focused: &FocusHandle| {
                            *focused == first || focused.contains(&back, window)
                        };
                        if window.focused(cx).as_ref().is_none_or(falls_back) {
                            window.focus(&back, cx);
                        }
                    });
                });
            })
            .detach();
        }
        Self {
            focus,
            names: Names::default(),
            typed: (String::new(), None),
            scroll: ScrollHandle::new(),
        }
    }
}

/// The rows of the menu on screen, in order. The focus walks over them and comes back.
fn rows(focus: &FocusHandle, window: &mut Window, cx: &mut App) -> Vec<FocusHandle> {
    let before = window.focused(cx);
    let mut rows: Vec<FocusHandle> = Vec::new();
    window.focus(focus, cx);
    while rows.len() < MOST {
        window.focus_next(cx);
        match window.focused(cx) {
            Some(row) if focus.contains(&row, window) && !rows.contains(&row) => rows.push(row),
            _ => break,
        }
    }
    window.focus(before.as_ref().unwrap_or(focus), cx);
    rows
}

fn pressed(
    keyboard: &Entity<Keyboard>,
    opens: &Opens,
    event: &KeyDownEvent,
    close: Option<&Close>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let key = event.keystroke.key.as_str();
    let modifiers = event.keystroke.modifiers;
    if modifiers.control || modifiers.alt || modifiers.platform {
        return false;
    }
    let popover = matches!(opens, Opens::Popover);
    if key == "escape" || (key == "tab" && !popover) {
        if let Some(close) = close {
            close(window, cx);
        }
        return close.is_some();
    }
    if popover {
        return false;
    }
    let letter = event.keystroke.key_char.as_deref();
    let letter = letter.filter(|text| !text.trim().is_empty() && !matches!(key, "enter" | "space"));
    let searching = window
        .context_stack()
        .iter()
        .any(|part| part.contains("Input"));
    let picks = key == "enter" && searching && matches!(opens, Opens::Search { picks: true, .. });
    let moves =
        picks || matches!(key, "down" | "up") || (matches!(key, "home" | "end") && !searching);
    if !moves && (letter.is_none() || searching) {
        return false;
    }
    let (focus, names) = {
        let keyboard = keyboard.read(cx);
        (keyboard.focus.clone(), keyboard.names.clone())
    };
    let mut rows = rows(&focus, window, cx);
    if let Opens::Search { field, .. } = opens {
        rows.retain(|row| row != field);
    }
    let named = names.borrow();
    let names = &named.rows;
    let focused = window.focused(cx);
    let at = rows.iter().position(|row| Some(row) == focused.as_ref());
    // The row under the pointer is the highlighted one until a key moves.
    let at = at.or_else(|| {
        let pointer = window.mouse_position();
        let under = names.iter().position(|(row, _)| row.contains(&pointer));
        under.filter(|_| names.len() == rows.len())
    });
    let count = rows.len();
    if count == 0 {
        return true;
    }
    let target = match (key, at) {
        ("down", Some(at)) => Some((at + 1) % count),
        ("up", Some(at)) => Some((at + count - 1) % count),
        ("down", None) | ("home" | "enter", _) => Some(0),
        ("up", None) | ("end", _) => Some(count - 1),
        _ => {
            let typed = keyboard.update(cx, |keyboard, _| {
                let now = Instant::now();
                let (typed, last) = &mut keyboard.typed;
                if last.is_none_or(|last| now - last > TYPING) {
                    typed.clear();
                }
                typed.push_str(&letter.unwrap_or_default().to_lowercase());
                *last = Some(now);
                typed.clone()
            });
            let names: Vec<_> = names.iter().map(|(_, name)| name.to_lowercase()).collect();
            (names.len() == count)
                .then(|| typed_row(&names, &typed, at))
                .flatten()
        }
    };
    if let Some(row) = target.and_then(|target| rows.get(target)) {
        window.focus(row, cx);
        if picks {
            // The row answers a key let go only when it had the focus as it went down.
            let event = event.clone();
            window.defer(cx, move |window, cx| {
                window.dispatch_event(PlatformInput::KeyDown(event), cx);
            });
        }
        let row = target.filter(|_| names.len() == count);
        if let Some((row, _)) = row.and_then(|row| names.get(row)) {
            show(
                row,
                named.list.as_ref().unwrap_or(&keyboard.read(cx).scroll),
            );
        }
    }
    true
}

/// Scrolls a long menu so far that the row is in view.
fn show(row: &Bounds<Pixels>, scroll: &ScrollHandle) {
    let (view, edge) = (scroll.bounds(), dp(5.));
    let below = row.bottom() + edge - view.bottom();
    let above = view.top() + edge - row.top();
    let by = below.max(px(0.)) - above.max(px(0.));
    if by != px(0.) && scroll.max_offset().y > px(0.) {
        let mut offset = scroll.offset();
        offset.y = (offset.y - by).clamp(-scroll.max_offset().y, px(0.));
        scroll.set_offset(offset);
    }
}

/// The row that starts with what was typed. One letter, also when repeated, goes on to the next.
pub fn typed_row(names: &[String], typed: &str, at: Option<usize>) -> Option<usize> {
    let mut letters = typed.chars();
    let first = letters.next()?;
    let repeated = letters.all(|letter| letter == first);
    let query = if repeated {
        first.to_string()
    } else {
        typed.to_owned()
    };
    let from = at.map_or(0, |at| at + usize::from(repeated));
    let count = names.len();
    (0..count)
        .map(|step| (from + step) % count)
        .find(|row| names[*row].starts_with(&query))
}

/// A row's words, which typing finds it by. Every row a key can reach has exactly one.
#[derive(IntoElement)]
pub struct Name(pub SharedString);

impl RenderOnce for Name {
    fn render(self, _: &mut Window, _: &mut App) -> impl IntoElement {
        let name = self.0.clone();
        div().relative().min_w_0().truncate().child(self.0).child(
            canvas(
                move |bounds, _, _| {
                    NAMING.with_borrow(|names| names.borrow_mut().rows.push((bounds, name)));
                },
                |_, (), _, _| {},
            )
            .absolute()
            .size_full(),
        )
    }
}

/// The scrolling part of a surface that keeps something else in place, a search field for one.
#[derive(IntoElement)]
pub struct List(Stateful<Div>, ElementId);

impl List {
    pub fn new(id: impl Into<ElementId>) -> Self {
        let id = id.into();
        Self(div().id(id.clone()), id)
    }
}

impl Styled for List {
    fn style(&mut self) -> &mut StyleRefinement {
        self.0.style()
    }
}

impl ParentElement for List {
    fn extend(&mut self, elements: impl IntoIterator<Item = AnyElement>) {
        self.0.extend(elements);
    }
}

impl RenderOnce for List {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let scroll = window.use_keyed_state(self.1, cx, |_, _| ScrollHandle::new());
        let scroll = scroll.read(cx).clone();
        let own = scroll.clone();
        let probe = canvas(
            move |_, _, _| NAMING.with_borrow(|names| names.borrow_mut().list = Some(own)),
            |_, (), _, _| {},
        );
        let list = self
            .0
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .child(probe.absolute().size_0());
        // `ScrollArea scrollFade` on the popup's glass.
        let glass = crate::ui::theme(cx).glass;
        div()
            .relative()
            .flex()
            .flex_col()
            .min_h_0()
            .child(list)
            .child(crate::ui::scroll_fades(&scroll, 24., glass))
    }
}

/// Lets the menu's keys reach a row drawn elsewhere, which typing finds by `name`.
pub fn reachable(row: Stateful<Div>, name: impl Into<SharedString>, fill: Hsla) -> Stateful<Div> {
    let name = name.into();
    let probe = canvas(
        move |bounds, _, _| {
            NAMING.with_borrow(|names| names.borrow_mut().rows.push((bounds, name)));
        },
        |_, (), _, _| {},
    );
    row.relative()
        .tab_index(0)
        .focus(move |style| style.bg(fill))
        .child(probe.absolute().inset_0())
}

#[cfg(test)]
mod tests {
    use super::typed_row;

    #[test]
    fn letters_go_to_the_next_row_that_starts_with_them() {
        let names = ["open", "copy path", "copy link", "close"].map(str::to_owned);
        assert_eq!(typed_row(&names, "c", None), Some(1));
        assert_eq!(typed_row(&names, "c", Some(1)), Some(2));
        assert_eq!(typed_row(&names, "cc", Some(3)), Some(1));
        assert_eq!(typed_row(&names, "copy l", Some(1)), Some(2));
        assert_eq!(typed_row(&names, "x", Some(1)), None);
    }
}
