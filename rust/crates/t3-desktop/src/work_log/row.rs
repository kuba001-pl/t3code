//! The work log's rows (`chat/WorkLog.tsx`, `TimelineWorkEntryRow.tsx`, `TimelineWorkGroupRows.tsx`
//! of the web app): a call, a thought or a notice on one line, groups of them under a summary, and
//! what the live run is doing.

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, BoxShadow, Div, ElementId, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, ListAlignment, ListSizingBehavior, ListState, ParentElement, Pixels, SharedString,
    Stateful, StatefulInteractiveElement, StyleRefinement, Styled, Window, canvas, div, list,
    point, px,
};
use t3_client::t3_protocol::thread::{ItemStatus, TurnItem};

use super::detail::Fetched;
use super::panel::{Panel, panel};
use super::{Phase, body, fields, kind, phase, text};
use crate::session::{Session, ThreadModel};
use crate::subagents::Intent;
use crate::subagents::card::{Card, Cards};
use crate::theme::Theme;
use crate::time;
use crate::timeline::{Group, Row, entry_key, subagents_key};
use crate::ui::icon;

/// `text-sm leading-relaxed`.
const LINE: Pixels = px(22.75);
/// `groupedWorkEntryHeight`.
const GROUPED_ROW: f32 = 28.;
/// `min(18rem, 50dvh)`, and how much more is let out before a group scrolls.
const GROUP_MAX: f32 = 288.;
const GROUP_ALLOWANCE: f32 = 2. * GROUPED_ROW;

/// What a row is drawn with.
#[derive(Clone)]
pub struct Place {
    /// The timeline row.
    pub row: usize,
    pub model: Entity<ThreadModel>,
    pub session: Entity<Session>,
    pub theme: Theme,
}

impl Place {
    fn toggle(&self, key: String) -> impl Fn(&mut App) + 'static {
        let model = self.model.clone();
        move |cx| model.update(cx, |model, cx| model.toggle(key.clone(), cx))
    }
}

/// `focus-visible:ring-2 ring-inset ring-ring/70`.
pub fn ring(theme: &Theme) -> BoxShadow {
    BoxShadow {
        color: theme.ring.opacity(0.7),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(2.),
        inset: true,
    }
}

/// `opacity-70 light:brightness-60`, on every icon of the work log.
fn muted(ink: Hsla, theme: &Theme) -> Hsla {
    let ink = if theme.is_dark() {
        ink
    } else {
        crate::theme::mix(gpui_kit::black(), ink, 0.6)
    };
    ink.opacity(0.7)
}

/// `text-tool-error-icon/40`.
fn failed_ink(theme: &Theme) -> Hsla {
    let ink = if theme.is_dark() {
        gpui_kit::rgb(0xfc_a5_a5).into()
    } else {
        theme.destructive
    };
    ink.opacity(0.4)
}

fn cross(theme: &Theme) -> AnyElement {
    icon("x", px(12.), failed_ink(theme)).into_any_element()
}

/// One line: a 24px slot with the icon, the label, and what follows it.
struct Line {
    icon: &'static str,
    icon_ink: Hsla,
    label: AnyElement,
    trailing: Vec<AnyElement>,
    wraps: bool,
}

impl Line {
    fn draw(self) -> Div {
        div()
            .flex()
            .min_h(px(24.))
            .min_w_0()
            .gap(px(6.))
            .map(|line| {
                if self.wraps {
                    line.items_start()
                } else {
                    line.items_center()
                }
            })
            .text_sm()
            .line_height(LINE)
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(24.))
                    .child(icon(self.icon, px(16.), self.icon_ink)),
            )
            .child(div().flex().flex_1().min_w_0().child(self.label))
            .children(self.trailing)
    }
}

/// When a row's work was, while the pointer is on it.
pub fn timestamp(iso: &str, theme: &Theme) -> AnyElement {
    div()
        .flex_none()
        .mr_1()
        .text_xs()
        .text_color(theme.muted_foreground)
        .child(time::day_clock(iso))
        .into_any_element()
}

pub fn when(item: &TurnItem) -> &str {
    let at = item.base.started_at.as_ref();
    at.unwrap_or(&item.base.updated_at)
}

/// The pointer is on the row `id`: its time then takes room beside the label, which only a new
/// layout gives it.
pub fn hovered(id: &SharedString, window: &mut Window, cx: &mut App) -> (bool, Entity<bool>) {
    let key = SharedString::from(format!("{id}/hover"));
    let state = window.use_keyed_state(key, cx, |_, _| false);
    (*state.read(cx), state)
}

pub fn track(line: Stateful<Div>, state: Entity<bool>) -> Stateful<Div> {
    line.on_hover(move |on, _, cx| {
        state.update(cx, |state, cx| {
            *state = *on;
            cx.notify();
        });
    })
}

/// Makes `line` the button that opens and closes what is under it.
fn disclosure(
    line: Div,
    id: &SharedString,
    theme: &Theme,
    toggle: impl Fn(&mut App) + 'static,
) -> Stateful<Div> {
    let ring = ring(theme);
    line.id(ElementId::from(id.clone()))
        .rounded(px(6.))
        .cursor_pointer()
        .tab_index(0)
        .focus_visible(move |style| style.shadow(vec![ring]))
        .on_click(move |_, _, cx| toggle(cx))
}

/// What an entry's row says and does.
struct Entry {
    id: SharedString,
    key: String,
    icon: &'static str,
    label: String,
    ink: Ink,
    failed: bool,
    answer: Option<String>,
    open: bool,
    /// Its label wraps instead of opening a panel.
    wraps: bool,
    opens: bool,
    at: Option<String>,
    link: Option<(&'static str, String)>,
    error: Option<Failure>,
    panel: Option<Panel>,
}

#[derive(Clone, Copy, PartialEq)]
enum Ink {
    Tool,
    Note,
    Warning,
    Severe,
}

/// A run's error, which always shows in full.
struct Failure {
    message: Option<String>,
    verify: Option<String>,
}

fn is_warning(item: &TurnItem) -> bool {
    match kind(item) {
        "system_notice" => text(item, "level") != Some("info"),
        "error" => {
            fields(item)
                .get("failure")
                .is_some_and(|failure| failure["class"] == "usage_limit")
                && item.base.status != ItemStatus::Completed
        }
        _ => false,
    }
}

impl Entry {
    fn read(model: &ThreadModel, at: usize, lone: bool, open: bool) -> Option<Self> {
        let detail = model.detail.as_ref()?;
        let item = &detail.rows.get(at)?.item;
        let root = &model.workspace_root;
        let is_thought = super::is_reasoning(item);
        let mut label = if lone {
            super::lone_label(item, root)
        } else {
            super::label(item, root)
        };
        let error = (kind(item) == "error" && item.base.status == ItemStatus::Failed).then(|| {
            let failure = &fields(item)["failure"];
            let limit = failure["class"] == "usage_limit";
            if limit {
                label = match failure["resetAt"].as_str() {
                    Some(at) => format!(
                        "Usage limit reached. Retry after {} ({}).",
                        time::upcoming(at),
                        time::zone()
                    ),
                    None => "Usage limit reached.".into(),
                };
            }
            let of = |name: &str| super::trimmed(&failure[name]).map(str::to_owned);
            Failure {
                message: of("message").filter(|_| !limit),
                verify: of("verificationUrl"),
            }
        });
        let failed = super::failed(item);
        let is_tool = super::tool_like(item);
        let ink = if is_warning(item) {
            Ink::Warning
        } else if error.is_some() || (failed && (kind(item) == "error" || !is_tool)) {
            Ink::Severe
        } else if is_tool {
            Ink::Tool
        } else {
            Ink::Note
        };
        let repeats = body::repeats_label(item, &label);
        let answer = super::answer_preview(item);
        let opens = error.is_none()
            && (answer.is_some() || body::has_detail(item))
            // Whether a label that says it all is cut off only shows once it is laid out; short
            // ones never are.
            && (!repeats || open || label.chars().count() > 80);
        let open = open && opens;
        if is_thought && open {
            label = if phase(item) == Phase::Running {
                "Thinking".into()
            } else {
                "Thought".into()
            };
        }
        let source = fields(item).get("source");
        let link = match kind(item) {
            "thread_created" => {
                text(item, "targetThreadId").map(|thread| ("Open chat", thread.to_owned()))
            }
            "notification" => source
                .filter(|source| source["kind"] == "subagent" || source["kind"] == "delegated_task")
                .and_then(|source| source["childThreadId"].as_str())
                .map(|thread| ("Open subagent", thread.to_owned())),
            _ => None,
        };
        let panel =
            (open && !repeats).then(|| panel(item, model.details.get(&item.base.id), &label, root));
        Some(Self {
            id: format!("work-{}", item.base.id).into(),
            key: entry_key(item),
            icon: if matches!(ink, Ink::Warning | Ink::Severe) {
                "circle-alert"
            } else {
                super::icon(item)
            },
            label,
            ink,
            failed,
            answer,
            open,
            wraps: error.is_some() || (open && repeats),
            opens,
            at: (kind(item) != "system_notice").then(|| when(item).to_owned()),
            link,
            error,
            panel,
        })
    }

    fn draw(self, inside: bool, place: &Place, window: &mut Window, cx: &mut App) -> AnyElement {
        let theme = &place.theme;
        let (is_hovered, hover) = hovered(&self.id, window, cx);
        let (icon_ink, ink) = match self.ink {
            Ink::Warning => (muted(theme.warning, theme), theme.warning),
            Ink::Severe => (muted(theme.destructive, theme), theme.destructive),
            Ink::Tool if self.failed => (muted(failed_ink(theme), theme), theme.secondary_label),
            Ink::Tool => (muted(theme.icon_muted, theme), theme.secondary_label),
            Ink::Note => (
                muted(theme.icon_muted, theme),
                theme.foreground.opacity(0.8),
            ),
        };
        let icon_ink = if self.error.is_some() { ink } else { icon_ink };
        let answer_ink = if self.open {
            theme.muted_foreground
        } else {
            theme.foreground
        };
        let label = div()
            .flex()
            .flex_1()
            .min_w_0()
            .gap(px(6.))
            .child(
                div()
                    .min_w_0()
                    .when(self.answer.is_none(), Styled::flex_1)
                    .when(!self.wraps, Styled::truncate)
                    .when(matches!(self.ink, Ink::Warning | Ink::Severe), |label| {
                        label.font_weight(FontWeight::MEDIUM)
                    })
                    .text_color(ink)
                    .child(self.label),
            )
            .children(self.answer.map(|answer| {
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(answer_ink)
                    .child(answer)
            }));
        let mut trailing: Vec<AnyElement> = Vec::new();
        if let Some(at) = &self.at
            && (is_hovered || self.error.is_some())
        {
            trailing.push(timestamp(at, theme));
        }
        if let Some((label, thread)) = self.link {
            let session = place.session.clone();
            let main = label == "Open chat";
            trailing.push(
                div()
                    .id(ElementId::from(SharedString::from(format!(
                        "{}/open",
                        self.id
                    ))))
                    .flex_none()
                    .text_sm()
                    .text_color(theme.primary)
                    .cursor_pointer()
                    .hover(Styled::underline)
                    .child(label)
                    .on_click(move |event, _, cx| {
                        cx.stop_propagation();
                        let thread = thread.clone();
                        let intent = Intent::of(event, cx);
                        session.update(cx, |session, cx| {
                            if main {
                                session.select_thread(thread, cx);
                            } else {
                                session.open_beside(thread, intent, cx);
                            }
                        });
                    })
                    .into_any_element(),
            );
        }
        if self.failed && self.ink == Ink::Tool {
            trailing.push(cross(theme));
        }
        if self.opens {
            let glyph = if self.open {
                "chevron-down"
            } else {
                "chevron-right"
            };
            trailing.push(
                div()
                    .flex()
                    .flex_none()
                    .size(px(16.))
                    .items_center()
                    .justify_center()
                    .when(self.wraps, Styled::mt_1)
                    .when(self.open || is_hovered, |slot| {
                        slot.child(icon(glyph, px(12.), theme.icon_muted.opacity(0.7)))
                    })
                    .into_any_element(),
            );
        }
        let line = Line {
            icon: self.icon,
            icon_ink,
            label: label.into_any_element(),
            trailing,
            wraps: self.wraps,
        }
        .draw();
        let header = if self.opens {
            disclosure(line, &self.id, theme, place.toggle(self.key))
        } else {
            line.id(ElementId::from(self.id.clone()))
        };
        let error = self.error.map(|error| failure(&self.id, error, theme));
        let panel = self
            .panel
            .map(|panel| panel.draw(&self.id, place, window, cx));
        div()
            .w_full()
            .min_w_0()
            .px(px(2.))
            .when(!inside, |row| row.py(px(2.)))
            .child(track(header, hover))
            .children(error)
            .children(panel)
            .into_any_element()
    }
}

/// What a run failed with, under its row.
fn failure(id: &SharedString, error: Failure, theme: &Theme) -> Div {
    div()
        .ml(px(30.))
        .children(error.message.map(|message| {
            div()
                .py_1()
                .text_sm()
                .line_height(LINE)
                .text_color(theme.foreground.opacity(0.8))
                .child(message)
        }))
        .children(error.verify.map(|url| {
            let id = SharedString::from(format!("{id}/verify"));
            div().flex().pb_1().child(
                crate::settings::widgets::outline_button_with(
                    ElementId::from(id),
                    None,
                    "Verify Google account",
                    true,
                    theme,
                )
                .child(icon("external-link", px(14.), theme.foreground))
                .on_click(move |_, _, cx| cx.open_url(&url)),
            )
        }))
}

/// A row of the work log, or `None` for the timeline's other rows.
pub fn render(row: &Row, place: &Place, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
    Some(match row {
        Row::Entry { item, lone, open } => {
            Entry::read(place.model.read(cx), *item, *lone, *open)?.draw(false, place, window, cx)
        }
        Row::Group {
            group,
            summary,
            icon,
        } => {
            let theme = &place.theme;
            let id = SharedString::from(group.key.clone());
            let (is_hovered, hover) = hovered(&id, window, cx);
            let at = place
                .model
                .read(cx)
                .detail
                .as_ref()
                .and_then(|detail| detail.rows.get(*group.entries.first()?))
                .map(|row| when(&row.item).to_owned());
            let line = Line {
                icon,
                icon_ink: muted(theme.icon_muted, theme),
                label: div()
                    .flex_1()
                    .truncate()
                    .text_color(theme.secondary_label)
                    .child(summary.clone())
                    .into_any_element(),
                trailing: at
                    .filter(|_| is_hovered)
                    .map(|at| timestamp(&at, theme))
                    .into_iter()
                    .collect(),
                wraps: false,
            }
            .draw()
            .px(px(2.))
            .py(px(2.));
            let header = disclosure(line, &id, theme, place.toggle(group.key.clone()));
            div()
                .child(track(header, hover))
                .children(entries(group, place, window, cx))
                .into_any_element()
        }
        Row::Live {
            group,
            shown,
            thought,
            active,
        } => live(group, *shown, *thought, *active, place, window, cx)?,
        Row::Thinking { label, group } => {
            let theme = &place.theme;
            let line = Line {
                icon: "brain",
                icon_ink: muted(theme.icon_muted, theme),
                label: div()
                    .flex_1()
                    .truncate()
                    .text_color(theme.secondary_label)
                    .child(label.clone().unwrap_or_else(|| "Thinking".into()))
                    .into_any_element(),
                trailing: Vec::new(),
                wraps: false,
            }
            .draw()
            .px(px(2.))
            .py(px(2.));
            match group {
                None => line.into_any_element(),
                Some(group) => {
                    let id = SharedString::from(group.key.clone());
                    div()
                        .child(disclosure(
                            line,
                            &id,
                            theme,
                            place.toggle(group.key.clone()),
                        ))
                        .children(entries(group, place, window, cx))
                        .into_any_element()
                }
            }
        }
        Row::Subagents { items, open } => {
            let cards: Vec<_> = items
                .iter()
                .filter_map(|&item| subagent(item, place, cx))
                .collect();
            if let [_] = items.as_slice() {
                let card = cards.into_iter().next()?;
                card.draw(&place.session, &place.theme)
            } else {
                let key = {
                    let detail = place.model.read(cx).detail.as_ref()?;
                    subagents_key(&detail.rows.get(*items.first()?)?.item)
                };
                let group = Cards {
                    id: key.clone().into(),
                    cards,
                    open: *open,
                };
                group.draw(&place.session, &place.theme, place.toggle(key))
            }
        }
        _ => return None,
    })
}

/// `LiveWorkEntryTimelineRow`.
fn live(
    group: &Group,
    shown: usize,
    thought: Option<usize>,
    active: bool,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> Option<AnyElement> {
    let theme = &place.theme;
    let (line, thought) = {
        let model = place.model.read(cx);
        let detail = model.detail.as_ref()?;
        let item = &detail.rows.get(shown)?.item;
        let thought_line = thought
            .filter(|_| !group.open)
            .and_then(|at| match &detail.rows.get(at)?.item.body {
                t3_client::t3_protocol::thread::TurnItemBody::Reasoning { text, .. } => {
                    Some(super::live_thought(text))
                }
                _ => None,
            })
            .filter(|line| !line.is_empty());
        let label = if thought_line.is_some() && thought == Some(shown) {
            if active { "Thinking" } else { "Thought" }.to_owned()
        } else {
            super::live_label(item, &model.workspace_root, active)
        };
        let failed = super::failed(item);
        let icon_ink = if failed {
            failed_ink(theme)
        } else {
            theme.icon_muted
        };
        let line = Line {
            icon: super::icon(item),
            icon_ink: muted(icon_ink, theme),
            label: div()
                .min_w_0()
                .truncate()
                .text_color(theme.secondary_label)
                .child(label)
                .into_any_element(),
            trailing: failed.then(|| cross(theme)).into_iter().collect(),
            wraps: false,
        };
        (line, thought_line)
    };
    let thought = thought.map(|thought| {
        Line {
            icon: "brain",
            icon_ink: muted(theme.icon_muted, theme),
            label: div()
                .min_w_0()
                .line_clamp(4)
                .text_color(theme.secondary_label)
                .child(thought)
                .into_any_element(),
            trailing: Vec::new(),
            wraps: true,
        }
        .draw()
        .px(px(2.))
        .py(px(2.))
    });
    let id = SharedString::from(group.key.clone());
    let button = div()
        .flex()
        .flex_col()
        .children(thought)
        .child(line.draw().px(px(2.)).py(px(2.)));
    Some(
        div()
            .child(disclosure(
                button,
                &id,
                theme,
                place.toggle(group.key.clone()),
            ))
            .children(entries(group, place, window, cx))
            .into_any_element(),
    )
}

/// An open group's entries (`ExpandedWorkGroupEntries`).
fn entries(group: &Group, place: &Place, window: &mut Window, cx: &mut App) -> Option<AnyElement> {
    if !group.open {
        return None;
    }
    let thoughts = {
        let model = place.model.read(cx);
        let detail = model.detail.as_ref()?;
        let items = || group.entries.iter().filter_map(|&at| detail.rows.get(at));
        items()
            .all(|row| super::is_reasoning(&row.item))
            .then(|| {
                let mut panels = items()
                    .map(|row| panel(&row.item, model.details.get(&row.item.base.id), "", ""));
                let first = panels.next()?;
                Some(panels.fold(first, Panel::and))
            })
            .flatten()
    };
    if let Some(thoughts) = thoughts {
        let id = SharedString::from(format!("{}/thoughts", group.key));
        return Some(thoughts.draw(&id, place, window, cx));
    }
    let most = GROUP_MAX.min(f32::from(window.viewport_size().height) / 2.);
    let count = group.entries.len();
    let rows = count as f32 * GROUPED_ROW;
    if rows <= most + GROUP_ALLOWANCE {
        let mut column = div().flex().flex_col().pl_4();
        for &at in &group.entries {
            let open = group.opened.contains(&at);
            let entry = Entry::read(place.model.read(cx), at, false, open);
            column = column.child(
                div()
                    .min_h(px(GROUPED_ROW))
                    .children(entry.map(|entry| entry.draw(true, place, window, cx))),
            );
        }
        return Some(column.into_any_element());
    }
    Some(scrolling(group, most, place, window, cx))
}

/// The rows of a long group, laid out as they scroll into view.
struct Scrolled {
    state: ListState,
    entries: Vec<usize>,
    opened: Vec<usize>,
}

fn scrolling(
    group: &Group,
    most: f32,
    place: &Place,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let key = SharedString::from(format!("{}/list", group.key));
    let count = group.entries.len();
    let scrolled = window.use_keyed_state(key.clone(), cx, |_, _| Scrolled {
        state: ListState::new(count, ListAlignment::Top, px(240.)),
        entries: group.entries.clone(),
        opened: group.opened.clone(),
    });
    let state = scrolled.update(cx, |scrolled, _| {
        let same = scrolled
            .entries
            .iter()
            .zip(&group.entries)
            .take_while(|(a, b)| a == b)
            .count();
        // New work goes on at the end, which stays in view when it was.
        if same < scrolled.entries.len() || count > scrolled.entries.len() {
            let at_end = scrolled.state.is_scrolled_to_end() == Some(true);
            let follows = at_end && same == scrolled.entries.len();
            scrolled
                .state
                .splice(same..scrolled.entries.len(), count - same);
            if follows {
                scrolled.state.scroll_to_end();
            }
            scrolled.entries.clone_from(&group.entries);
        }
        let changed = |at: &usize| scrolled.opened.contains(at) != group.opened.contains(at);
        for (ix, at) in group.entries.iter().enumerate() {
            if changed(at) || group.opened.contains(at) {
                scrolled.state.remeasure_items(ix..ix + 1);
            }
        }
        scrolled.opened.clone_from(&group.opened);
        scrolled.state.clone()
    });
    let extra: f32 = {
        let model = place.model.read(cx);
        let detail = model.detail.as_ref();
        let height = |at: &usize| {
            let item = &detail?.rows.get(*at)?.item;
            model.details.heights.get(&item.base.id)
        };
        let over = |height: &f32| (height - GROUPED_ROW).max(0.);
        group.opened.iter().filter_map(height).map(over).sum()
    };
    let rows = {
        let (place, group) = (place.clone(), Rc::new(group.clone()));
        list(state.clone(), move |ix, window, cx| {
            let Some(&at) = group.entries.get(ix) else {
                return div().into_any_element();
            };
            let open = group.opened.contains(&at);
            let entry = Entry::read(place.model.read(cx), at, false, open);
            div()
                .relative()
                .pb(px(0.))
                .min_h(px(GROUPED_ROW))
                .children(entry.map(|entry| entry.draw(true, &place, window, cx)))
                .when(open, |row| row.child(measure(at, &place)))
                .into_any_element()
        })
        .with_sizing_behavior(ListSizingBehavior::Infer)
        .w_full()
        .max_h(px(most + extra))
    };
    let background = place.theme.background;
    let timeline = place.model.read(cx).list.clone();
    let edges = {
        let state = state.clone();
        move || {
            let end = state.max_offset_for_scrollbar().y;
            (-state.scroll_px_offset_for_scrollbar().y, end)
        }
    };
    div()
        .pl_4()
        .child(
            chained(
                div().id(ElementId::from(key)).relative().w_full(),
                edges.clone(),
                timeline,
            )
            .child(rows)
            .child(crate::ui::edge_fades(edges, 24., background)),
        )
        .into_any_element()
}

/// Notes how tall an open entry is, which its scrolling group grows by.
fn measure(at: usize, place: &Place) -> impl IntoElement {
    let (model, row) = (place.model.downgrade(), place.row);
    canvas(
        move |bounds, window, cx| {
            let height = f32::from(bounds.size.height);
            let model = model.clone();
            window.defer(cx, move |_, cx| {
                let _ = model.update(cx, |model, cx| {
                    let Some(item) = model
                        .detail
                        .as_ref()
                        .and_then(|detail| detail.rows.get(at))
                        .map(|row| row.item.base.id.clone())
                    else {
                        return;
                    };
                    let known = model.details.heights.get(&item).copied().unwrap_or(0.);
                    if (known - height).abs() > 0.5 {
                        model.details.heights.insert(item, height);
                        model.list.remeasure_items(row..row + 1);
                        cx.notify();
                    }
                });
            });
        },
        |_, (), _, _| {},
    )
    .absolute()
    .inset_0()
}

/// Keeps the wheel in a scroller inside the timeline until it is at its edge, like the browser's
/// scroll chaining. `edges` tells how far it is scrolled, and how far it can be.
pub fn chained(
    scroller: Stateful<Div>,
    edges: impl Fn() -> (Pixels, Pixels) + 'static,
    timeline: ListState,
) -> Stateful<Div> {
    scroller.occlude().on_scroll(move |event, window, _| {
        let delta = event.delta.pixel_delta(window.line_height()).y;
        let (scrolled, end) = edges();
        let is_at_edge = if delta > px(0.) {
            scrolled <= px(0.5)
        } else {
            scrolled >= end - px(0.5)
        };
        if is_at_edge {
            timeline.scroll_by(-delta);
            window.refresh();
        }
    })
}

/// `SubagentTimelineLink`.
fn subagent(at: usize, place: &Place, cx: &mut App) -> Option<Card> {
    let card = {
        let model = place.model.read(cx);
        let detail = model.detail.as_ref()?;
        let row = &detail.rows.get(at)?;
        let of = fields(&row.item);
        let id = of.get("subagentId").and_then(|id| id.as_str());
        let agent = detail
            .subagents
            .iter()
            .find(|agent| agent["id"].as_str() == id);
        let session = place.session.read(cx);
        Card::new(&row.item, agent, &session.providers)
    };
    if card.is_live() {
        place.model.read(cx).working_drawn.set(true);
    }
    Some(card)
}

/// The state of what an open entry shows, for the panel.
pub(super) fn fetched_item<'a>(item: &'a TurnItem, fetched: Option<&'a Fetched>) -> &'a TurnItem {
    match fetched {
        Some(Fetched::Item(full)) if kind(full) == kind(item) => full,
        _ => item,
    }
}

/// A block of code or output that wraps, without a card around it.
pub(super) fn bare_code(ink: Hsla) -> StyleRefinement {
    let mut style = StyleRefinement::default()
        .bg(gpui_kit::transparent_black())
        .p_0()
        .text_size(px(11.))
        .line_height(px(17.875))
        .text_color(ink)
        .font_family(crate::assets::MONO_FONT);
    style.border_widths.top = Some(px(0.).into());
    style.border_widths.bottom = Some(px(0.).into());
    style.border_widths.left = Some(px(0.).into());
    style.border_widths.right = Some(px(0.).into());
    style
}
