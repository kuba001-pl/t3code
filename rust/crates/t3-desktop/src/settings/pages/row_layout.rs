//! `SidebarRowLayoutEditor`: the dialog that says what a sidebar thread shows and where. Its
//! preview is drawn by the sidebar's own row, and its items are dragged between four lines.

mod samples;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Bounds, BoxShadow, Context, Div, FocusHandle, Hsla, InteractiveElement,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    ParentElement, Pixels, Point, SharedString, Stateful, StatefulInteractiveElement, Styled, Task,
    Window, canvas, div, point, px, relative,
};

use super::wizard;
use crate::i18n::{meaning, t};
use crate::prefs::dp;
use crate::project_icon::{icon_size, lucide, project_icon};
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::sidebar::row_layout::{self, BOTTOM, HIDDEN, Item, Layout, MIDDLE, TOP, Token};
use crate::sidebar::status;
use crate::theme::{Theme, radius};
use crate::time;
use crate::ui::{Tipped as _, icon};
use samples::Sample;

pub const DIALOG: &str = "row-layout";

/// `PREVIEW_MIN_WIDTH`.
const MIN_WIDTH: f32 = 208.;
/// The pointer's travel that turns a press into a drag.
const TRAVEL: f32 = 4.;

type Key = (Item, usize);

fn key(token: Token) -> Key {
    (token.item, token.spacer)
}

/// Where the lines and items were drawn.
#[derive(Clone, Default)]
struct Places {
    lanes: [Bounds<Pixels>; 4],
    chips: HashMap<Key, (usize, Bounds<Pixels>)>,
    /// The room of the preview's column.
    preview: Pixels,
}

impl Places {
    /// `dropTargetAt`: the lane under the pointer, and how many of its other items sit before it.
    fn target(&self, token: Token, at: Point<Pixels>) -> Option<(usize, usize)> {
        let near =
            |lane: &Bounds<Pixels>| at.y >= lane.top() - px(4.) && at.y <= lane.bottom() + px(4.);
        let line = self.lanes.iter().position(near)?;
        if line == HIDDEN && token.item == Item::Title {
            return None;
        }
        let before = |(chip, (on, place)): &(&Key, &(usize, Bounds<Pixels>))| {
            *on == line
                && **chip != key(token)
                && (place.bottom() < at.y || (place.top() <= at.y && place.center().x < at.x))
        };
        Some((line, self.chips.iter().filter(before).count()))
    }
}

struct Drag {
    token: Token,
    start: Point<Pixels>,
    at: Point<Pixels>,
    /// Measured when the drag starts, so the mark cannot shift its own target.
    places: Option<Places>,
    target: Option<(usize, usize)>,
}

#[derive(Default)]
pub struct Editor {
    /// The samples run on several machines; unset, as the user's own projects do.
    several: Option<bool>,
    seed: Option<u32>,
    drawn: Option<(Option<u32>, i64, Rc<Vec<Sample>>)>,
    selected: Option<usize>,
    hovered: Option<usize>,
    width: Option<f32>,
    /// The pointer and the width when the preview's edge was taken.
    resize: Option<(Pixels, f32)>,
    drag: Option<Drag>,
    places: Rc<RefCell<Places>>,
    chips: HashMap<Key, FocusHandle>,
    tick: Option<Task<()>>,
    scroll: gpui_kit::ScrollHandle,
}

impl Editor {
    /// Ends a drag without its drop; whether there was one.
    pub fn cancel(&mut self, cx: &mut gpui_kit::App) -> bool {
        let lifted = self.drag.take().filter(|drag| drag.places.is_some());
        if let Some(drag) = &lifted {
            say(tr!("Put {item} back.", item = drag.token.item.label()), cx);
        }
        lifted.is_some()
    }

    fn dragged(&self) -> Option<&Drag> {
        self.drag.as_ref().filter(|drag| drag.places.is_some())
    }

    fn samples(&mut self, provider: &str, server: u32) -> Rc<Vec<Sample>> {
        let now = self
            .drawn
            .as_ref()
            .map_or_else(time::now_ms, |(_, now, _)| *now);
        if let Some((_, _, samples)) = self.drawn.as_ref().filter(|(seed, ..)| *seed == self.seed) {
            return samples.clone();
        }
        let samples = Rc::new(samples::of(self.seed, provider, server, now));
        self.drawn = Some((self.seed, now, samples.clone()));
        samples
    }

    fn focus_of(&mut self, token: Token, cx: &Context<SettingsView>) -> FocusHandle {
        let handle = self.chips.entry(key(token));
        handle
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone()
    }

    fn set_width(&mut self, width: f32) {
        let room = f32::from(self.places.borrow().preview);
        self.width = Some(width.min(room).max(MIN_WIDTH).round());
    }

    fn pointer_moved(&mut self, at: Point<Pixels>) -> bool {
        if let Some((from, width)) = self.resize {
            // The column is centred, so it grows by twice the pointer's travel.
            self.set_width(width + f32::from(at.x - from) * 2.);
            return true;
        }
        let Some(drag) = &mut self.drag else {
            return false;
        };
        let travel = at - drag.start;
        if drag.places.is_none() {
            if f32::from(travel.x).hypot(f32::from(travel.y)) < TRAVEL {
                return false;
            }
            drag.places = Some(self.places.borrow().clone());
        }
        drag.at = at;
        drag.target = drag
            .places
            .as_ref()
            .and_then(|places| places.target(drag.token, at));
        true
    }

    /// The token and place a release drops at.
    fn released(&mut self, at: Point<Pixels>) -> Option<(Token, (usize, usize))> {
        self.resize = None;
        let drag = self.drag.take()?;
        let target = drag.places?.target(drag.token, at)?;
        Some((drag.token, target))
    }
}

fn line_name(line: usize) -> &'static str {
    match line {
        TOP => t("Top"),
        MIDDLE => t("Middle"),
        BOTTOM => t("Bottom"),
        _ => t("Hidden"),
    }
}

pub fn dialog(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let layout = Layout::of(cx);
    let content = div()
        .flex()
        .flex_col()
        .gap(dp(20.))
        .child(preview(view, &layout, theme, window, cx))
        .child(lanes(view, &layout, theme, cx))
        .child(
            div()
                .mt(dp(-12.))
                .text_xs()
                .line_height(dp(16.))
                .text_color(theme.muted_foreground)
                .child(t("A thread's status, such as Working or Done, shows in place of its time. With the time hidden, the status stays at the end of the top line.")),
        )
        .child(heights(&layout, theme, cx))
        .child(follow(view, cx))
        .children(lifted(&view.rows, theme));
    let default = layout.is_default();
    let reset = widgets::ghost_button(
        "row-layout-reset",
        None,
        Some(meaning(0x6d49_999f_1923_1b80, "Reset").into()),
        32.,
        theme,
    )
    .text_sm()
    .line_height(dp(20.))
    .px(dp(12.));
    let reset = if default {
        reset
            .tab_stop(false)
            .cursor_default()
            .opacity(0.64)
            .into_any_element()
    } else {
        reset
            .on_click(cx.listener(|_, _, window, cx| {
                Layout::default().save(cx);
                // Reset disables itself, which would drop the focus out of the dialog.
                window.focus_next(cx);
                cx.notify();
            }))
            .into_any_element()
    };
    let done = wizard::primary_button(
        "row-layout-done",
        meaning(0xfb45_16df_feeb_e159, "Done"),
        false,
        theme,
    )
    .h(dp(32.))
    .px(dp(12.));
    let done = widgets::tabbed(done, theme).on_click(cx.listener(|this, _, _, cx| {
        wizard::close(this, cx);
    }));
    wizard::card(
        "row-layout",
        768.,
        vec![
            wizard::header(
                meaning(0xd099_6628_7c27_9086, "Sidebar thread rows"),
                Some(t("Choose what each thread row shows, and where.").into_any_element()),
                None,
                theme,
            ),
            wizard::scroll_panel("row-layout", &view.rows.scroll, content, theme),
            wizard::footer(vec![reset, done.into_any_element()]),
        ],
        theme,
        cx,
    )
}

/// `Button size="xs"`: `secondary` while it is on, else `ghost-muted`.
fn small_button(
    id: &'static str,
    lead: Option<AnyElement>,
    label: &'static str,
    on: bool,
    theme: &Theme,
) -> Stateful<Div> {
    // `--secondary` and its foreground.
    let (fill, text): (Hsla, Hsla) = if theme.is_dark() {
        (
            gpui_kit::white().opacity(0.03),
            gpui_kit::rgb(0x00f5_f5f5).into(),
        )
    } else {
        (
            gpui_kit::rgb(0x00fa_fafa).into(),
            gpui_kit::rgb(0x0027_272a).into(),
        )
    };
    let (accent, foreground) = (theme.accent, theme.foreground);
    let button = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(6.))
        .h(dp(24.))
        .px_2()
        .rounded(radius())
        .text_xs()
        .line_height(dp(16.))
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .cursor_pointer()
        .map(|button| {
            if on {
                button
                    .bg(fill)
                    .text_color(text)
                    .hover(move |style| style.bg(widgets::fade(fill, 0.9)))
            } else {
                button
                    .text_color(theme.muted_foreground)
                    .hover(move |style| style.bg(accent).text_color(foreground))
            }
        })
        .children(lead.map(|lead| div().mx(dp(widgets::ICON_INSET)).child(lead)))
        .child(label);
    widgets::tabbed(button, theme)
}

/// A caption over a part of the dialog.
fn caption(text: &'static str) -> Div {
    div().flex_none().text_xs().line_height(dp(16.)).child(text)
}

/// `PreviewSidebar`.
fn preview(
    view: &mut SettingsView,
    layout: &Layout,
    theme: &Theme,
    window: &Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    if view.rows.tick.is_none() {
        // The samples' durations count minutes.
        view.rows.tick = Some(cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_secs(60))
                .await;
            let _ = this.update(cx, |this, cx| {
                this.rows.tick = None;
                cx.notify();
            });
        }));
    }
    let (server, provider, spans) = {
        let session = view.host.read(cx);
        let primary = session.primary();
        let provider = primary.providers.first();
        let mut servers = session.shell.projects.iter().map(|project| project.server);
        let first = servers.next();
        (
            primary.key,
            provider.map_or_else(
                || "codex".to_owned(),
                |provider| provider.instance_id.to_string(),
            ),
            servers.any(|server| Some(server) != first),
        )
    };
    let samples = view.rows.samples(&provider, server);
    let several = view.rows.several.unwrap_or(spans);
    let width = view
        .rows
        .width
        .map_or_else(|| crate::theme::sidebar_width(window), px);
    let places = view.rows.places.clone();
    let muted = theme.muted_foreground;
    let head = div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap_2()
        .text_color(muted)
        .child(caption(meaning(0xfa7a_bddc_6635_a0c7, "Preview")))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_1()
                .child(
                    small_button("row-one", None, t("One environment"), !several, theme).on_click(
                        cx.listener(|this, _, _, cx| {
                            this.rows.several = Some(false);
                            cx.notify();
                        }),
                    ),
                )
                .child(
                    small_button(
                        "row-several",
                        None,
                        t("Multiple environments"),
                        several,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.rows.several = Some(true);
                        cx.notify();
                    })),
                )
                .child(
                    small_button(
                        "row-randomize",
                        Some(lucide("shuffle", dp(14.), muted)),
                        t("Randomize"),
                        false,
                        theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        let bytes = time::now_ms().to_le_bytes();
                        this.rows.seed =
                            Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
                        cx.notify();
                    })),
                ),
        );
    let rows: Vec<_> = (samples.iter().enumerate())
        .map(|(index, sample)| sample_row(view, index, sample, several, layout, theme, cx))
        .collect();
    let column = div()
        .relative()
        .flex_none()
        .w(width)
        .max_w_full()
        .rounded(dp(6.))
        .bg(theme.settings_nav)
        .text_color(theme.sidebar_foreground)
        .child(div().flex().flex_col().p_1().children(rows))
        .child(width_handle(f32::from(width), theme, cx));
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(head)
        .child(
            // The whole box scrolls, so the wheel works anywhere over the preview.
            div()
                .id("row-layout-preview")
                .flex()
                .flex_col()
                .items_center()
                .max_h(dp(384.))
                .overflow_y_scroll()
                .rounded(dp(8.))
                .border_1()
                .border_color(widgets::fade(theme.border, 0.6))
                .bg(widgets::fade(theme.muted, 0.6))
                .px_4()
                .py_3()
                .child(measured(places, |places, bounds| places.preview = bounds.size.width).h_0())
                .child(column),
        )
        .into_any_element()
}

/// An invisible element that says where it lies, over its parent's width.
fn measured(
    places: Rc<RefCell<Places>>,
    keep: impl Fn(&mut Places, Bounds<Pixels>) + 'static,
) -> Div {
    div().w_full().child(
        canvas(
            move |bounds, _, _| keep(&mut places.borrow_mut(), bounds),
            |_, (), _, _| {},
        )
        .size_full(),
    )
}

/// `PreviewWidthHandle`.
fn width_handle(width: f32, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let (lit, focused) = (widgets::fade(theme.primary, 0.6), theme.primary);
    div()
        .id("row-layout-width")
        .group("row-layout-width")
        .absolute()
        .top_0()
        .bottom_0()
        .right(dp(-8.))
        .w(dp(12.))
        .py_2()
        .px(dp(5.))
        .rounded(dp(4.))
        .cursor_col_resize()
        .tab_index(0)
        .aria_label(t("Preview width"))
        .child(
            div()
                .size_full()
                .rounded_full()
                .bg(theme.border)
                .group_hover("row-layout-width", move |line| line.bg(lit)),
        )
        .focus_visible(move |handle| handle.bg(focused))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                if event.click_count == 2 {
                    this.rows.width = None;
                } else {
                    this.rows.resize = Some((event.position.x, width));
                }
                cx.notify();
            }),
        )
        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, _, cx| {
            let step = match event.keystroke.key.as_str() {
                "left" => -16.,
                "right" => 16.,
                _ => return,
            };
            cx.stop_propagation();
            this.rows.set_width(width + step);
            cx.notify();
        }))
        .into_any_element()
}

/// One sample as the sidebar draws a thread; a click only selects it.
fn sample_row(
    view: &SettingsView,
    index: usize,
    sample: &Sample,
    several: bool,
    layout: &Layout,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let session = view.host.read(cx);
    let (thread, project) = (&sample.thread, &sample.project);
    let active = view.rows.selected == Some(index);
    let hovered = view.rows.hovered == Some(index);
    let receded = !active && !hovered && crate::sidebar::recedes(session, thread);
    let mark = project_icon(Some(project), &project.title, icon_size(), theme);
    let mut items = crate::sidebar::sample_items(session, thread, mark, receded, theme);
    items.project_name.clone_from(&project.title);
    if !active && crate::sidebar::recedes(session, thread) {
        items.title.weight = gpui_kit::FontWeight::NORMAL;
    }
    if receded {
        items.title.color = theme.sidebar_foreground.opacity(0.75);
    }
    if several && sample.remote {
        items.machine = samples::second_machine();
    }
    let label = |size: f32| -> AnyElement {
        let now = time::now_ms();
        match status::of(session, thread, now, theme) {
            Some(status) => status::face(&status, size)
                .children((status.since).map(|since| status::duration(now - since)))
                .into_any_element(),
            None => crate::sidebar::activity_time(thread, time::now(), theme),
        }
    };
    let status = status::of(session, thread, time::now_ms(), theme);
    let place = row_layout::slot(layout);
    let woke = status.as_ref().is_some_and(|status| status.woke.is_some());
    let shown = place.time || (place.status && status.is_some());
    if !place.time {
        items.time = Some(label(14.));
    }
    let slot = div()
        .flex()
        .flex_none()
        .h(dp(20.))
        .items_stretch()
        .justify_end()
        .text_xs()
        .when(shown && (!hovered || (woke && place.status)), |slot| {
            slot.child(div().flex().items_center().child(label(16.)))
        })
        .when(hovered, |slot| {
            slot.when(crate::snooze::can_snooze(thread), |slot| {
                slot.child(
                    crate::sidebar::row_control("snooze", "clock", 12., theme)
                        .tip(t("Snooze thread")),
                )
            })
            .child(
                crate::sidebar::row_control("settle", "check", 14., theme)
                    .mr(dp(-4.))
                    .child(t("Settle"))
                    .tip(t("Settle thread")),
            )
        });
    let marks = row_layout::Marks {
        draft: None,
        pin: sample
            .pinned
            .then(|| icon("pin", dp(12.), theme.muted_foreground.opacity(0.65)).into_any_element()),
        pressure: None,
        slot,
    };
    let faded = receded && crate::sidebar::works(session, thread);
    let surface = crate::sidebar::row_surface(active, false, false, theme)
        .when(faded, |card| card.opacity(0.7));
    div()
        .id(SharedString::from(format!("row-sample-{index}")))
        .flex_none()
        .py(dp(2.))
        .on_hover(cx.listener(move |this, over: &bool, _, cx| {
            if *over {
                this.rows.hovered = Some(index);
            } else if this.rows.hovered == Some(index) {
                this.rows.hovered = None;
            }
            cx.notify();
        }))
        .on_click(cx.listener(move |this, _, _, cx| {
            let selected = &mut this.rows.selected;
            *selected = if *selected == Some(index) {
                None
            } else {
                Some(index)
            };
            cx.notify();
        }))
        .child(row_layout::card(surface, items, marks, layout, theme))
        .into_any_element()
}

fn lanes(
    view: &mut SettingsView,
    layout: &Layout,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    view.rows.places.borrow_mut().chips.clear();
    let muted = theme.muted_foreground;
    let add = small_button(
        "row-spacer",
        Some(icon("plus", dp(14.), muted).into_any_element()),
        meaning(0x7a86_7ef4_13c4_517b, "Spacer"),
        false,
        theme,
    )
    .on_click(cx.listener(|_, _, _, cx| {
        Layout::of(cx).with_spacer().save(cx);
        cx.notify();
    }));
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_color(muted)
                .child(caption(t("Layout · drag items to move them")))
                .child(add),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(dp(6.))
                .children((TOP..=HIDDEN).map(|line| lane(view, layout, line, theme, cx))),
        )
        .into_any_element()
}

fn lane(
    view: &mut SettingsView,
    layout: &Layout,
    line: usize,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let hidden = line == HIDDEN;
    let (dragged, target) =
        (view.rows.dragged()).map_or((None, None), |drag| (Some(drag.token), drag.target));
    let insert = target.filter(|(on, _)| *on == line).map(|(_, at)| at);
    let refuses = hidden && dragged.is_some_and(|token| token.item == Item::Title);
    // The mark takes no room, so it does not push items aside.
    let mark = || {
        div()
            .flex_none()
            .mx(dp(-4.))
            .w(dp(2.))
            .h(dp(20.))
            .rounded_full()
            .bg(theme.primary)
            .into_any_element()
    };
    // The insertion index skips the dragged item, as a move removes it first.
    let (mut nodes, mut position) = (Vec::new(), 0);
    for token in &layout.lines[line] {
        let moves = dragged.is_some_and(|dragged| dragged.same(*token));
        if !moves {
            if insert == Some(position) {
                nodes.push(mark());
            }
            position += 1;
        }
        nodes.push(chip(view, *token, line, moves, theme, cx));
    }
    if insert.is_some_and(|at| at >= position) {
        nodes.push(mark());
    }
    let empty = hidden && nodes.is_empty();
    let muted = theme.muted_foreground;
    let places = view.rows.places.clone();
    div()
        .relative()
        .flex()
        .items_center()
        .gap_3()
        .min_h(dp(44.))
        .rounded(dp(8.))
        .px_3()
        .py(dp(6.))
        .when(hidden, |lane| {
            lane.border_1().border_dashed().border_color(theme.border)
        })
        .when(!hidden, |lane| lane.bg(widgets::fade(theme.muted, 0.5)))
        .when(insert.is_some(), |lane| {
            lane.bg(widgets::fade(theme.accent, 0.5)).child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(dp(8.))
                    .border_1()
                    .border_color(widgets::fade(theme.ring, 0.5)),
            )
        })
        .when(refuses, |lane| lane.opacity(0.5))
        .child(
            measured(places, move |places, bounds| places.lanes[line] = bounds)
                .absolute()
                .inset_0(),
        )
        .child(
            div()
                .flex_none()
                .w(dp(56.))
                .text_xs()
                .line_height(dp(16.))
                .text_color(muted)
                .child(line_name(line)),
        )
        .child(
            div()
                .flex()
                .flex_1()
                .flex_wrap()
                .min_w_0()
                .items_center()
                .gap(dp(6.))
                .children(nodes)
                .when(empty, |lane| {
                    lane.child(
                        div()
                            .text_xs()
                            .line_height(dp(16.))
                            .text_color(widgets::fade(muted, 0.7))
                            .child(t("Drop an item here to hide it.")),
                    )
                }),
        )
        .into_any_element()
}

/// `DraggableChip`: an item to drag or to move with the arrow keys, and the menu of its forms.
fn chip(
    view: &mut SettingsView,
    token: Token,
    line: usize,
    moves: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let name = token.item.label();
    let spacer = token.item == Item::Spacer;
    let id = format!("{:?}-{}", token.item, token.spacer);
    let focus = view.rows.focus_of(token, cx);
    let places = view.rows.places.clone();
    let pressed = (view.rows.drag.as_ref()).is_some_and(|drag| drag.token.same(token));
    let ring = crate::work_log::ring(theme);
    let handle = div()
        .id(SharedString::from(format!("row-chip-{id}")))
        .relative()
        .rounded(dp(6.))
        .track_focus(&focus)
        .aria_label(tr!("Move {item}", item = name))
        .map(|chip| {
            if pressed {
                chip.cursor_grabbing()
            } else {
                chip.cursor_grab()
            }
        })
        .when(spacer, |chip| chip.flex_1().min_w(dp(64.)))
        .when(!spacer, |chip| chip.flex_none().tip(name))
        .when(moves && token.form.is_none(), |chip| chip.opacity(0.4))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                cx.stop_propagation();
                if this.open_menu.is_some() {
                    this.pressed_outside(cx);
                }
                this.rows.drag = Some(Drag {
                    token,
                    start: event.position,
                    at: event.position,
                    places: None,
                    target: None,
                });
                cx.notify();
            }),
        )
        .on_key_down(cx.listener(move |this, event: &KeyDownEvent, window, cx| {
            move_with_key(this, token, event, window, cx);
        }))
        .child(face(token, false, token.form.is_some(), theme))
        .child(
            measured(places, move |places, bounds| {
                places.chips.insert(key(token), (line, bounds));
            })
            .absolute()
            .inset_0(),
        )
        .focus_visible(move |chip| chip.shadow(vec![ring.clone()]));
    if token.form.is_none() {
        return handle.into_any_element();
    }
    div()
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .h(dp(28.))
        .rounded(dp(6.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .pr(dp(2.))
        .when(moves, |chip| chip.opacity(0.4))
        .child(handle)
        .child(form_menu(view, token, &id, theme, cx))
        .into_any_element()
}

fn form_menu(
    view: &SettingsView,
    token: Token,
    id: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let menu = SharedString::from(format!("row-form-{id}"));
    let title = tr!("Show {item} as", item = token.item.label());
    let popup = (view.open_menu.as_ref() == Some(&menu)).then(|| {
        let rows = token.item.forms().iter().map(|form| {
            let (form, checked) = (*form, token.form == Some(*form));
            let id = SharedString::from(format!("row-form-{}", form.label()));
            crate::menu::radio(id, None, form.label(), checked, theme)
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .ml(dp(4.))
                        .size(dp(14.))
                        .children(crate::menu::tick(checked, theme)),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_menu = None;
                    Layout::of(cx).with_form(token, form).save(cx);
                    cx.notify();
                }))
        });
        gpui_kit::deferred(
            div().absolute().top(dp(28.)).left_0().child(
                crate::menu::surface(theme)
                    .id("row-form-popup")
                    .whitespace_nowrap()
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .child(crate::menu::group_label(title.clone(), theme))
                    .children(rows),
            ),
        )
        .with_priority(2)
    });
    let toggled = menu.clone();
    div()
        .relative()
        .flex_none()
        .child(
            widgets::ghost_muted_button(menu, Some("chevron-down"), None, 24., theme)
                .aria_label(title)
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_menu(toggled.clone(), cx))),
        )
        .children(popup)
        .into_any_element()
}

/// `ItemChip`: an item's grip, glyph and name; the preview shows how the sidebar draws it.
/// `joined` leaves the frame to the group around it; `lifted` is under the pointer.
fn face(token: Token, lifted: bool, joined: bool, theme: &Theme) -> AnyElement {
    let muted = theme.muted_foreground;
    if token.item == Item::Spacer {
        return div()
            .flex()
            .w_full()
            .h(dp(28.))
            .items_center()
            .justify_center()
            .rounded(dp(6.))
            .border_1()
            .border_dashed()
            .border_color(widgets::fade(muted, 0.35))
            .text_xs()
            .line_height(dp(16.))
            .text_color(widgets::fade(muted, 0.6))
            .child(t("space"))
            .into_any_element();
    }
    let named = div()
        .flex()
        .min_w_0()
        .items_center()
        .gap(dp(6.))
        .child(lucide(token.item.glyph(), dp(14.), muted))
        .child(div().min_w_0().truncate().child(token.item.label()))
        .children(token.form.map(|form| {
            div()
                .flex_none()
                .text_color(widgets::fade(muted, 0.7))
                .child(form.label())
        }));
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(dp(6.))
        .max_w(dp(224.))
        .rounded(dp(6.))
        .text_xs()
        .line_height(dp(16.))
        .text_color(theme.foreground)
        .map(|chip| {
            if joined {
                chip.h(dp(24.)).pl_1().pr(dp(2.))
            } else {
                chip.h(dp(28.))
                    .pl(dp(4.))
                    .pr(dp(8.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
            }
        })
        .when(lifted, |chip| chip.shadow_md().map(crate::ui::css_blur))
        .child(icon("grip-vertical", dp(12.), widgets::fade(muted, 0.5)))
        .child(named)
        .when(lifted && token.form.is_some(), |chip| {
            chip.child(icon("chevron-down", dp(14.), muted))
        })
        .into_any_element()
}

/// The dragged item under the pointer.
fn lifted(editor: &Editor, theme: &Theme) -> Option<AnyElement> {
    let drag = editor.dragged()?;
    let (_, from) = drag.places.as_ref()?.chips.get(&key(drag.token))?;
    let spacer = drag.token.item == Item::Spacer;
    let chip = div()
        .when(spacer, |chip| chip.w(from.size.width))
        .child(face(drag.token, true, false, theme));
    let floating = gpui_kit::anchored()
        .position(from.origin + (drag.at - drag.start))
        .child(chip);
    Some(
        gpui_kit::deferred(floating)
            .with_priority(3)
            .into_any_element(),
    )
}

fn say(what: String, cx: &mut gpui_kit::App) {
    crate::announce::announce(what, Some("row-layout"), cx);
}

/// Follows a press over the whole window until its release.
fn follow(view: &SettingsView, cx: &mut Context<SettingsView>) -> impl IntoElement + use<> {
    let entity = cx.entity().downgrade();
    let active = view.rows.drag.is_some() || view.rows.resize.is_some();
    canvas(
        |_, _, _| {},
        move |_, (), window, _| {
            if !active {
                return;
            }
            let moved = entity.clone();
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                if !phase.capture() {
                    return;
                }
                let _ = moved.update(cx, |this, cx| {
                    if event.pressed_button != Some(MouseButton::Left) {
                        // A release this window never saw.
                        this.rows.drag = None;
                        this.rows.resize = None;
                        cx.notify();
                    } else {
                        let before = this.rows.dragged().is_some();
                        if !this.rows.pointer_moved(event.position) {
                            return;
                        }
                        if let Some(drag) = this.rows.dragged().filter(|_| !before) {
                            let item = drag.token.item.label();
                            say(tr!("Picked up {item}.", item), cx);
                        }
                        cx.notify();
                    }
                });
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                if !phase.capture() || event.button != MouseButton::Left {
                    return;
                }
                let _ = entity.update(cx, |this, cx| {
                    let lifted = this.rows.dragged().map(|drag| drag.token.item.label());
                    if let Some((token, (line, at))) = this.rows.released(event.position) {
                        Layout::of(cx).moved(token, line, at).save(cx);
                        say(tr!("Dropped {item}.", item = token.item.label()), cx);
                    } else if let Some(item) = lifted {
                        say(tr!("Put {item} back.", item), cx);
                    }
                    cx.notify();
                });
            });
        },
    )
    .absolute()
    .size_0()
}

/// The arrow keys move an item within its line and to the lines beside it.
fn move_with_key(
    view: &mut SettingsView,
    token: Token,
    event: &KeyDownEvent,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) {
    let layout = Layout::of(cx);
    let Some((line, at)) = layout.find(token) else {
        return;
    };
    let step = match event.keystroke.key.as_str() {
        "left" => at.checked_sub(1).map(|at| (line, at)),
        "right" => (at + 1 < layout.lines[line].len()).then_some((line, at + 1)),
        "up" => line.checked_sub(1).map(|line| (line, at)),
        "down" => (line < HIDDEN).then_some((line + 1, at)),
        _ => return,
    };
    cx.stop_propagation();
    let refused = |line: usize| line == HIDDEN && token.item == Item::Title;
    let Some((to, index)) = step.filter(|(line, _)| !refused(*line)) else {
        return;
    };
    let next = layout.moved(token, to, index.min(layout.lines[to].len()));
    let place = next.find(token);
    next.save(cx);
    let item = token.item.label();
    say(
        match place {
            Some((line, at)) => tr!(
                "{item} moved to {line}, position {position} of {count}.",
                item,
                line = line_name(line),
                position = at + 1,
                count = next.lines[line].len()
            ),
            None => tr!("Removed {item}.", item),
        },
        cx,
    );
    // Saving numbers the spacers by place, so the focus goes to what now stands there; a spacer
    // moved to Hidden is gone, and what took its place gets it.
    let saved = next.renumbered();
    let focused = match place {
        Some((line, at)) => saved.lines[line].get(at),
        None => saved.lines[line]
            .get(at)
            .or_else(|| saved.lines[line].get(at.checked_sub(1)?)),
    };
    if let Some(token) = focused {
        let focus = view.rows.focus_of(*token, cx);
        window.focus(&focus, cx);
    }
    cx.notify();
}

/// `RowHeightChoice`: rows that fold empty lines, or rows that all keep every line.
fn heights(layout: &Layout, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    fn choose(same: bool, cx: &mut Context<SettingsView>) {
        let mut layout = Layout::of(cx);
        layout.keep = same;
        layout.save(cx);
        cx.notify();
    }
    let card = |same: bool| {
        let checked = layout.keep == same;
        let dot = radio_dot(checked, theme)
            .id(if same {
                "row-height-same-dot"
            } else {
                "row-height-fit-dot"
            })
            .on_key_down(cx.listener(move |_, event: &KeyDownEvent, _, cx| {
                match event.keystroke.key.as_str() {
                    "space" | "enter" => choose(same, cx),
                    "left" | "right" | "up" | "down" => choose(!same, cx),
                    _ => return,
                }
                cx.stop_propagation();
            }));
        div()
            .id(if same {
                "row-height-same"
            } else {
                "row-height-fit"
            })
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .gap_3()
            .rounded(dp(8.))
            .border_1()
            .p(dp(10.))
            .text_sm()
            .line_height(dp(20.))
            .text_color(theme.foreground)
            .cursor_pointer()
            .map(|card| {
                if checked {
                    card.border_color(widgets::fade(theme.ring, 0.6))
                        .bg(widgets::fade(theme.accent, 0.4))
                } else {
                    card.border_color(theme.border)
                }
            })
            .on_click(cx.listener(move |_, _, _, cx| choose(same, cx)))
            .child(sketch(same, theme))
            .child(widgets::tabbed(dot, theme))
            .child(if same {
                t("Same height")
            } else {
                t("Fit each thread")
            })
    };
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(caption(t("Row height")).text_color(theme.muted_foreground))
        .child(div().flex().gap_3().child(card(false)).child(card(true)))
        .into_any_element()
}

/// `Radio`.
fn radio_dot(checked: bool, theme: &Theme) -> Div {
    let dot = div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(16.))
        .rounded_full();
    if checked {
        return dot.bg(theme.primary).child(
            div()
                .size(dp(6.))
                .rounded_full()
                .bg(theme.primary_foreground),
        );
    }
    dot.border_1()
        .border_color(widgets::fade(theme.foreground, 0.55))
        .bg(if theme.is_dark() {
            widgets::fade(theme.input, 0.32)
        } else {
            theme.background
        })
        .shadow(widgets::shadow_xs(theme))
}

/// `HeightSketch`: three threads, one with every line, one with only a title, one without a last
/// line.
fn sketch(same: bool, theme: &Theme) -> AnyElement {
    const ROWS: [[bool; 3]; 3] = [
        [true, true, true],
        [false, true, false],
        [true, true, false],
    ];
    const WIDTHS: [f32; 3] = [0.6, 1., 0.8];
    let row = |lines: &[bool; 3]| {
        let bars = (lines.iter().zip(WIDTHS).enumerate())
            .filter(|(_, (has, _))| **has || same)
            .map(|(line, (has, width))| {
                let ink = if line == 1 {
                    widgets::fade(theme.foreground, 0.7)
                } else {
                    widgets::fade(theme.muted_foreground, 0.5)
                };
                div()
                    .h(dp(4.))
                    .w(relative(width))
                    .rounded_full()
                    .when(*has, |bar| bar.bg(ink))
            });
        div()
            .flex()
            .flex_col()
            .gap_1()
            .rounded(dp(4.))
            .px_2()
            .py(dp(6.))
            .bg(theme.background)
            // `ring-1` lies outside the box.
            .shadow(vec![BoxShadow {
                color: widgets::fade(theme.border, 0.7),
                offset: point(px(0.), px(0.)),
                blur_radius: px(0.),
                spread_radius: px(1.),
                inset: false,
            }])
            .children(bars)
    };
    div()
        .relative()
        .flex()
        .flex_none()
        .flex_col()
        .gap_1()
        .w(dp(96.))
        .rounded(dp(6.))
        .bg(theme.muted)
        .p(dp(6.))
        .child(
            div()
                .absolute()
                .inset_0()
                .rounded(dp(6.))
                .border_1()
                .border_color(theme.border),
        )
        .children(ROWS.iter().map(row))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::size;

    #[test]
    fn a_drop_counts_the_other_items_before_the_pointer() {
        let layout = Layout::default();
        let lane = |top: f32| Bounds::new(point(px(0.), px(top)), size(px(400.), px(44.)));
        let mut places = Places {
            lanes: [lane(0.), lane(50.), lane(100.), lane(150.)],
            ..Places::default()
        };
        for (at, token) in layout.lines[TOP].iter().enumerate() {
            #[expect(clippy::cast_precision_loss)]
            let left = px(100. * at as f32);
            let place = Bounds::new(point(left, px(8.)), size(px(90.), px(28.)));
            places.chips.insert(key(*token), (TOP, place));
        }
        let [icon, name, ..] = layout.lines[TOP][..] else {
            panic!("the top line has items");
        };
        let title = layout.lines[MIDDLE][0];
        let at = |x: f32, y: f32| point(px(x), px(y));
        assert_eq!(places.target(title, at(160., 20.)), Some((TOP, 2)));
        // The dragged item itself does not count.
        assert_eq!(places.target(icon, at(160., 20.)), Some((TOP, 1)));
        assert_eq!(places.target(name, at(10., 170.)), Some((HIDDEN, 0)));
        assert_eq!(places.target(title, at(10., 170.)), None);
        assert_eq!(places.target(name, at(10., 300.)), None);
    }
}
