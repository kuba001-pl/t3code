//! The rail of prompt marks beside the timeline, which previews and jumps to them
//! (`TimelineMinimap.tsx`), and the pill that goes back to the end (`ScrollToEndButton`).

use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Bounds, Context, Entity, FocusHandle, FontWeight, Hsla, InteractiveElement,
    IntoElement, ListState, MouseButton, MouseMoveEvent, ParentElement, Pixels, Render,
    ScrollEvent, StatefulInteractiveElement, Styled, Window, canvas, div, fill, point, px, size,
};
use t3_client::t3_protocol::thread::TurnItemBody;

use crate::i18n::t;
use crate::prefs::dp;
use crate::session::ThreadModel;
use crate::theme::{Theme, radius_xl};
use crate::timeline::Row;
use crate::ui::{Tipped, icon, theme};

const SPACING: f32 = 8.;
const MIN_ITEMS: usize = 2;
/// The rail leaves this much of the column free, and is at least this tall.
const RESERVED: f32 = 236.;
const MIN_HEIGHT: f32 = 64.;
/// `TIMELINE_MINIMAP_MIN_MARK_SPACING`: closer marks share one.
const MIN_MARK_SPACING: f32 = 5.;
/// `TIMELINE_FOLLOW_REARM_THRESHOLD_PX`.
const AT_END: f32 = 40.;

/// How far the timeline is from its end; `None` while it follows it.
fn from_end(list: &ListState) -> Option<Pixels> {
    if list.is_following_tail() {
        return None;
    }
    let left = list.max_offset_for_scrollbar().y + list.scroll_px_offset_for_scrollbar().y;
    (left > px(AT_END)).then_some(left)
}

pub fn is_away(list: &ListState) -> bool {
    from_end(list).is_some()
}

/// Shows while the timeline is away from its end.
pub fn scroll_to_end(model: &Entity<ThreadModel>, theme: &Theme, cx: &App) -> Option<AnyElement> {
    let state = model.read(cx);
    from_end(&state.list)?;
    let queued = (state.detail.as_ref()).map_or(0, crate::session::queue::queued_count);
    let list = state.list.clone();
    let hover = theme.border;
    Some(
        div()
            .absolute()
            .bottom(dp(12.))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .py(dp(6.))
            .child(
                div()
                    .id("scroll-to-end")
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .h(dp(24.))
                    .px(dp(7.))
                    .rounded_full()
                    .border_1()
                    .border_color(theme.border.opacity(0.6))
                    .bg(theme.background)
                    .shadow_sm()
                    .map(crate::ui::css_blur)
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .cursor_pointer()
                    .hover(move |style| style.border_color(hover))
                    // The composer keeps its focus.
                    .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
                    .on_click(move |_, window, _| {
                        list.set_follow_mode(gpui_kit::FollowMode::Tail);
                        window.refresh();
                    })
                    .child(icon("chevron-down", dp(14.), theme.muted_foreground).mx(dp(-2.)))
                    .child(t("Scroll to end"))
                    .when(queued > 0, |pill| {
                        pill.child(div().text_color(theme.muted_foreground).child(format!(
                            "· {}",
                            crate::i18n::counted(queued, "{n} queued", "{n} queued")
                        )))
                    }),
            )
            .into_any_element(),
    )
}

/// `resolveTimelineMinimapMarkCount`.
fn mark_count(items: usize, height: f32) -> usize {
    let capacity = (height / MIN_MARK_SPACING).floor() as usize + 1;
    items.min(capacity.max(2))
}

/// `resolveTimelineMinimapMarkIndex`.
fn mark_index(item: usize, items: usize, marks: usize) -> usize {
    if marks >= items {
        return item;
    }
    (item as f32 / (items - 1) as f32 * (marks - 1) as f32).round() as usize
}

/// `resolveTimelineMinimapCurrentIndex`: the first prompt in view, else the turn being read.
fn current_index(rows: &[usize], visible: &Range<usize>) -> Option<usize> {
    let next = rows.partition_point(|row| *row < visible.start);
    match rows.get(next) {
        Some(row) if visible.contains(row) => Some(next),
        _ => next.checked_sub(1),
    }
}

/// The rows on screen.
fn visible_rows(list: &ListState) -> Range<usize> {
    let start = list.logical_scroll_top().item_ix;
    let bottom = list.viewport_bounds().bottom();
    let mut end = start;
    while list
        .bounds_for_item(end)
        .is_some_and(|bounds| bounds.top() < bottom)
    {
        end += 1;
    }
    start..end
}

pub struct Minimap {
    model: Entity<ThreadModel>,
    focus: FocusHandle,
    /// The prompt under the pointer or the keyboard.
    active: Option<usize>,
    /// The column's height, from the last frame.
    height: Rc<Cell<f32>>,
}

impl Minimap {
    pub fn new(model: Entity<ThreadModel>, cx: &mut Context<Self>) -> Self {
        Self {
            model,
            focus: cx.focus_handle(),
            active: None,
            height: Rc::default(),
        }
    }

    fn set_active(&mut self, active: Option<usize>, cx: &mut Context<Self>) {
        if self.active != active {
            self.active = active;
            cx.notify();
        }
    }

    fn select(&mut self, row: usize, cx: &mut Context<Self>) {
        self.model
            .update(cx, |model, cx| model.scroll_to_row(row, cx));
    }

    /// `activeItem`: the prompt and the reply its turn ended with.
    fn preview(&self, row: usize, theme: &Theme, cx: &App) -> Option<AnyElement> {
        let model = self.model.read(cx);
        let detail = model.detail.as_ref()?;
        let plain = |text: &str| {
            let text = crate::reply::rendered_text(&crate::chips::with_labels(text));
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        };
        let Some(Row::User(item)) = model.rows().get(row) else {
            return None;
        };
        let prompt = match &detail.rows[*item].item.body {
            TurnItemBody::UserMessage { text, .. }
                if text != crate::attachments::BOOTSTRAP_PROMPT =>
            {
                plain(text)
            }
            _ => String::new(),
        };
        let reply = model.rows()[row + 1..]
            .iter()
            .take_while(|row| !matches!(row, Row::User(_)))
            .filter_map(|row| match row {
                Row::Assistant(item) => match &detail.rows[*item].item.body {
                    TurnItemBody::AssistantMessage { text, .. } if !text.trim().is_empty() => {
                        Some(text)
                    }
                    _ => None,
                },
                _ => None,
            })
            .last()
            .map(|text| plain(text));
        Some(
            crate::ui::popup(theme)
                .rounded(radius_xl())
                .w(dp(320.))
                .p_3()
                .text_sm()
                .line_height(dp(20.))
                .child(
                    div()
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(if prompt.is_empty() {
                            t("User message").to_owned()
                        } else {
                            prompt
                        }),
                )
                .children(reply.filter(|reply| !reply.is_empty()).map(|reply| {
                    div()
                        .mt_1()
                        .line_clamp(3)
                        .text_ellipsis()
                        .text_color(theme.muted_foreground)
                        .child(reply)
                }))
                .into_any_element(),
        )
    }

    fn step_button(
        &self,
        previous: bool,
        target: Option<usize>,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> gpui_kit::Stateful<gpui_kit::Div> {
        let hover = theme.accent;
        let (id, label, glyph) = if previous {
            ("previous-turn", t("Previous turn"), "chevron-up")
        } else {
            ("next-turn", t("Next turn"), "chevron-down")
        };
        div()
            .id(id)
            .absolute()
            .left(dp(-6.))
            .flex()
            .size(dp(20.))
            .items_center()
            .justify_center()
            .rounded(dp(6.))
            .opacity(0.)
            .hover(move |style| style.opacity(1.).bg(hover))
            .tip(label)
            .child(icon(
                glyph,
                dp(16.),
                theme
                    .foreground
                    .opacity(if target.is_some() { 0.9 } else { 0.58 }),
            ))
            .when_some(target, |button, row| {
                button
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| this.select(row, cx)))
            })
    }
}

impl Render for Minimap {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let model = self.model.read(cx);
        let rows: Rc<[usize]> = model
            .rows()
            .iter()
            .enumerate()
            .filter_map(|(ix, row)| matches!(row, Row::User(_)).then_some(ix))
            .collect();
        let list = model.list.clone();
        let measured = self.height.clone();
        let view = cx.entity().downgrade();
        let probe = canvas(
            move |bounds, window, cx| {
                let height = f32::from(bounds.size.height);
                if measured.replace(height) != height {
                    window.defer(cx, move |_, cx| {
                        let _ = view.update(cx, |_, cx| cx.notify());
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full();
        let root = div()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .w(dp(72.))
            .child(probe);
        let column = self.height.get();
        if rows.len() < MIN_ITEMS || column <= 0. {
            return root;
        }
        let items = rows.len();
        let height = ((items - 1) as f32 * SPACING).min((column - RESERVED).max(MIN_HEIGHT));
        let marks = mark_count(items, height);
        let active = self.active.filter(|active| *active < items);
        let active_mark = active.map(|item| mark_index(item, items, marks));
        let viewport = list.viewport_bounds();
        let gutter = ((f32::from(viewport.size.width)
            - f32::from(crate::prefs::chat_width()).min(f32::from(viewport.size.width) - 96.))
            / 2.)
            .floor();
        let width = (gutter - 32.).clamp(0., 40.);
        let current = current_index(&rows, &visible_rows(&list));
        let at_end = from_end(&list).is_none();
        let previous = current.and_then(|at| rows.get(at.checked_sub(1)?).copied());
        let next = current
            .filter(|_| !at_end)
            .and_then(|at| rows.get(at + 1).copied());
        let base: Hsla = theme.muted_foreground;
        let lit = theme.foreground.opacity(0.55);
        let paint_rows = rows.clone();
        let paint_list = list.clone();
        let strip = canvas(
            |_, _, _| {},
            move |bounds: Bounds<Pixels>, (), window, _| {
                let visible = visible_rows(&paint_list);
                // A turn spans its prompt up to the next one.
                let mut in_view = vec![false; marks];
                for (item, row) in paint_rows.iter().enumerate() {
                    let until = paint_rows.get(item + 1).copied().unwrap_or(usize::MAX);
                    in_view[mark_index(item, items, marks)] |=
                        *row < visible.end && until > visible.start;
                }
                for (mark, in_view) in in_view.into_iter().enumerate() {
                    let distance = active_mark.map(|active| active.abs_diff(mark));
                    let scale = match distance {
                        Some(0) => 1.,
                        Some(1) => 0.667,
                        Some(2) => 0.417,
                        _ => 0.333,
                    };
                    let top = height * mark as f32 / (marks - 1) as f32 - 1.;
                    let mark = Bounds::new(
                        bounds.origin + point(px(0.), px(top)),
                        size(dp(24. * scale), dp(2.)),
                    );
                    let color = base.opacity(if distance == Some(0) { 0.6 } else { 0.25 });
                    window.paint_quad(fill(mark, color).corner_radii(px(1.)));
                    if in_view {
                        window.paint_quad(fill(mark, lit).corner_radii(px(1.)));
                    }
                }
            },
        )
        .absolute()
        .size_full();
        let top = (column - height) / 2.;
        // The strip takes the pointer 4px past its ends.
        let index_at = move |y: Pixels, bounds: Bounds<Pixels>| {
            let progress = (f32::from(y - bounds.top()) - 4.) / height.max(1.);
            (progress.clamp(0., 1.) * (items - 1) as f32).round() as usize
        };
        let strip_bounds: Rc<Cell<Bounds<Pixels>>> = Rc::default();
        let (measure, moved, clicked) = (
            strip_bounds.clone(),
            strip_bounds.clone(),
            strip_bounds.clone(),
        );
        let (click_rows, key_rows) = (rows.clone(), rows.clone());
        let ring = crate::dialog::focus_ring(&theme);
        let hit = div()
            .id("timeline-minimap")
            .absolute()
            .top(dp(-4.))
            .bottom(dp(-4.))
            .left_0()
            .w_full()
            .cursor_pointer()
            .track_focus(&self.focus)
            .focus_visible(move |style| style.shadow(vec![ring]))
            .child(
                canvas(move |bounds, _, _| measure.set(bounds), |_, (), _, _| {})
                    .absolute()
                    .size_full(),
            )
            .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default())
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button.is_none() {
                    this.set_active(Some(index_at(event.position.y, moved.get())), cx);
                }
            }))
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if !hovered {
                    this.set_active(None, cx);
                }
            }))
            .on_click(
                cx.listener(move |this, event: &gpui_kit::ClickEvent, _, cx| {
                    let item = index_at(event.position().y, clicked.get());
                    if let Some(row) = click_rows.get(item) {
                        this.select(*row, cx);
                    }
                }),
            )
            .on_key_down(
                cx.listener(move |this, event: &gpui_kit::KeyDownEvent, _, cx| {
                    let at = this.active.or(current).unwrap_or(0);
                    let next = match event.keystroke.key.as_str() {
                        "down" => Some((at + 1).min(items - 1)),
                        "up" => Some(at.saturating_sub(1)),
                        "home" => Some(0),
                        "end" => Some(items - 1),
                        "escape" if this.active.is_some() => None,
                        "enter" | "space" if this.active.is_some() => {
                            if let Some(row) = key_rows.get(at) {
                                this.select(*row, cx);
                            }
                            cx.stop_propagation();
                            return;
                        }
                        _ => return,
                    };
                    cx.stop_propagation();
                    this.set_active(next, cx);
                }),
            );
        let preview = active.and_then(|item| {
            let card = self.preview(rows[item], &theme, cx)?;
            let at = height * item as f32 / (items - 1) as f32;
            // Centered on its mark, whatever its height is.
            Some(
                div()
                    .absolute()
                    .left(dp(32.))
                    .top(px(at - 100.))
                    .h(dp(200.))
                    .flex()
                    .items_center()
                    .child(card),
            )
        });
        let wheel = list.clone();
        root.on_scroll(move |event: &ScrollEvent, window, cx| {
            wheel.scroll_by(-event.delta.pixel_delta(window.line_height()).y);
            window.refresh();
            cx.stop_propagation();
        })
        .child(
            div()
                .absolute()
                .left(dp(32.))
                .top(px(top))
                .w(px(width))
                .h(px(height))
                .child(self.step_button(true, previous, &theme, cx).top(dp(-26.)))
                .child(hit.child(strip.top(dp(4.))))
                .children(preview)
                .child(
                    self.step_button(false, next, &theme, cx)
                        .top(px(height + 6.)),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_and_the_turn_being_read() {
        assert_eq!(mark_count(10, 72.), 10);
        assert_eq!(mark_count(100, 200.), 41);
        assert_eq!(mark_index(99, 100, 41), 40);
        assert_eq!(mark_index(50, 100, 41), 20);
        let rows = [0, 4, 9];
        assert_eq!(current_index(&rows, &(0..3)), Some(0));
        assert_eq!(current_index(&rows, &(1..3)), Some(0));
        assert_eq!(current_index(&rows, &(3..6)), Some(1));
        assert_eq!(current_index(&rows, &(10..12)), Some(2));
    }
}
