//! Dragging a sidebar row or group heading to another place (`Sidebar.drag.ts`). While a drag
//! runs the list is drawn from the drop's preview: every row in its place after the drop, a gap
//! for the lifted rows, and the lifted rows themselves over it.

use std::cell::Cell;
use std::ops::Range;
use std::time::Duration;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, MouseButton, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, ScrollHandle, Styled, Subscription, Task, Window,
    canvas, div, point, px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use super::drop::{Item, Marker, Plan, Sections, Target, block_len, target};
use super::groups::{Rows, fold_key};
use super::{Section, Sidebar};
use crate::i18n::t;
use crate::prefs::{dp, scaled};
use crate::session::{DropStep, Session};
use crate::theme::Theme;
use crate::thread_list::{self, Group, group, is_pinned};
use crate::thread_order::Keys;
use crate::ui::icon;

/// Row heights with their 1px gap, as `sidebar.rs` and `groups.rs` draw them.
const CARD: f32 = 83.;
const SLIM: f32 = 37.;
const OUTLINE: f32 = 55.;
const HEADING: f32 = 37.;
const SHELF: f32 = 32.;
const LABEL: f32 = 23.;
const HINT: f32 = 37.;
const ACTIVATION: f32 = 6.;
/// The labels and hints a drag adds, kept scrollable so the range never shrinks under the pointer.
const EXTRA_RANGE: f32 = 112.;

#[derive(Clone, PartialEq)]
pub(super) enum Key {
    Thread(ThreadId),
    Group(String, Section),
}

pub(super) enum Gesture {
    Pressed(Key, Point<Pixels>),
    Dragging(Box<Drag>),
    /// Folders own their order: a thread only moves to another project's folder.
    Carrying(super::folders::Carried),
    /// Escape ended the drag; the release that follows is not a click.
    Cancelled,
}

/// Where the last paint put the list, in the list's scrolled coordinates.
#[derive(Default)]
pub(super) struct Probes {
    /// The sidebar's top in the window.
    pub origin: Cell<f32>,
    /// The first row, below the drafts.
    pub start: Cell<f32>,
    /// The first shelf header.
    pub shelf: Cell<f32>,
}

/// The list at pickup, read again when the threads change under the drag.
struct List {
    items: Vec<Item>,
    active: usize,
    /// Each item's top and height, from the first row; `None` for a row not drawn.
    rects: Vec<Option<(f32, f32)>>,
    /// The height the list keeps while rows move.
    total: f32,
    /// The shelves stand apart from the rows, at the end of a list with room to spare.
    apart: bool,
    pinned_keys: Keys,
    active_keys: Keys,
    /// A dragged group's threads that hold a place of their own.
    members: Vec<ThreadId>,
    is_pinned: bool,
    settled_open: bool,
    /// The shell it was read from.
    version: u64,
}

pub(super) struct Drag {
    key: Key,
    list: List,
    over: usize,
    target: Target,
    plan: Option<Plan>,
    /// What each row does as a target, once asked.
    valid: Vec<Option<bool>>,
    in_pinned: bool,
    pointer: Point<Pixels>,
    /// The pointer in the list at the last move.
    seen: f32,
    grab: f32,
    /// What pickup scrolled the list by.
    scrolled: f32,
    autoscroll: Option<Task<()>>,
    _escape: Subscription,
}

enum Shown<'a> {
    Item(&'a Item),
    Gap,
}

fn is_card(section: Section) -> bool {
    matches!(
        section,
        Section::Pinned | Section::Active | Section::Working
    )
}

fn is_shelf(item: &Item) -> bool {
    matches!(item, Item::Marker(Marker::Shelf(_)))
}

/// Each item's height; `None` for a row not drawn. Items in `skip` are the lifted ones.
fn heights(items: &[Item], labels: bool, skip: &Range<usize>) -> Vec<Option<f32>> {
    let mut heading = None;
    let row = |(at, item): (usize, &Item)| {
        if skip.contains(&at) {
            return None;
        }
        match item {
            Item::Marker(marker) => {
                heading = None;
                Some(match marker {
                    Marker::PinnedLabel | Marker::ActiveLabel if labels => scaled(LABEL),
                    Marker::Shelf(_) => scaled(SHELF),
                    _ => 0.,
                })
            }
            Item::Group { group, .. } => {
                heading = Some(group.clone());
                Some(scaled(HEADING))
            }
            Item::Thread { hidden: true, .. } => None,
            Item::Thread { section, group, .. } => Some(if group.is_some() && *group == heading {
                scaled(OUTLINE)
            } else if is_card(*section) {
                scaled(CARD)
            } else {
                scaled(SLIM)
            }),
        }
    };
    items.iter().enumerate().map(row).collect()
}

/// The room above the first shelf in a list `total` high.
fn shelf_space(total: f32, rows: impl Iterator<Item = f32>) -> f32 {
    (total - rows.sum::<f32>()).max(0.)
}

fn rects(items: &[Item], heights: &[Option<f32>], total: f32) -> Vec<Option<(f32, f32)>> {
    let mut space = Some(shelf_space(total, heights.iter().flatten().copied()));
    let mut top = 0.;
    let place = |(item, height): (&Item, &Option<f32>)| {
        if is_shelf(item) {
            top += space.take().unwrap_or_default();
        }
        let height = (*height)?;
        let at = top;
        top += height;
        Some((at, height))
    };
    items.iter().zip(heights).map(place).collect()
}

impl Key {
    fn at(&self, items: &[Item]) -> Option<usize> {
        items.iter().position(|item| match (self, item) {
            (Self::Thread(id), Item::Thread { id: of, .. }) => id == of,
            (
                Self::Group(group, section),
                Item::Group {
                    group: of,
                    section: at,
                    ..
                },
            ) => group == of && section == at,
            _ => false,
        })
    }
}

impl Drag {
    fn labels(&self) -> bool {
        matches!(self.key, Key::Thread(_))
    }

    fn block(&self) -> Range<usize> {
        self.list.active..self.list.active + block_len(&self.list.items, self.list.active)
    }

    fn source(&self) -> Section {
        match &self.list.items[self.list.active] {
            Item::Thread { section, .. } | Item::Group { section, .. } => *section,
            Item::Marker(_) => Section::Working,
        }
    }

    fn own_group(&self) -> Option<&str> {
        match &self.list.items[self.list.active] {
            Item::Thread { group, .. } => group.as_deref(),
            _ => None,
        }
    }

    /// The listed threads of a group, as at pickup.
    fn members<'a>(&self, group: &str, of: Section, session: &'a Session) -> Vec<&'a ThreadShell> {
        let own = |item: &&Item| {
            matches!(item, Item::Thread { section, .. } if *section == of) && item.member_of(group)
        };
        let items = self.list.items.iter().filter(own).filter_map(Item::thread);
        items
            .filter_map(|id| session.shell.threads.get(id))
            .collect()
    }

    /// The height of the lifted row, or of the heading alone.
    fn height(&self) -> f32 {
        self.list.rects[self.list.active].map_or(0., |(_, height)| height)
    }

    fn block_height(&self) -> f32 {
        let rows = self.list.rects[self.block()].iter().flatten();
        rows.map(|(_, height)| height).sum()
    }

    /// The list as the drop would leave it.
    fn shown(&self) -> Vec<(Shown<'_>, f32)> {
        let target = &self.target;
        let skip = target.at..target.at + self.block().len();
        let heights = heights(&target.items, self.labels(), &skip);
        let settles = target.section == Section::Settled && self.source() != Section::Settled;
        let gap = if self.source() == target.section {
            self.block_height()
        } else if self.own_group().is_none() && is_card(target.section) {
            scaled(CARD)
        } else {
            scaled(SLIM)
        };
        let mut shown = Vec::with_capacity(target.items.len());
        for (at, item) in target.items.iter().enumerate() {
            if at == skip.start && !settles {
                shown.push((Shown::Gap, gap));
            }
            let Some(height) = heights[at] else {
                continue;
            };
            let next = |from: usize| target.items.get(from);
            match item {
                // The last member left: its heading goes with it.
                Item::Group { group, .. } if self.labels() => {
                    let lifted = at + 1 == skip.start;
                    let joins = lifted && target.group.as_ref() == Some(group);
                    let after = if lifted { skip.end } else { at + 1 };
                    let stays = next(after).is_some_and(|item| item.member_of(group));
                    if !joins && !stays {
                        continue;
                    }
                }
                Item::Marker(marker @ (Marker::ActiveHint | Marker::SettledHint)) => {
                    let section = if *marker == Marker::ActiveHint {
                        Section::Active
                    } else {
                        Section::Settled
                    };
                    let listed = target.items.iter().enumerate().any(|(at, item)| {
                        let own =
                            matches!(item, Item::Thread { section: of, .. } if *of == section);
                        own && !skip.contains(&at)
                    });
                    if settles && section == Section::Settled && self.list.settled_open {
                        shown.push((Shown::Gap, gap));
                        continue;
                    }
                    let lands = target.section == section && !settles;
                    if !self.labels() || listed || lands {
                        continue;
                    }
                    shown.push((Shown::Item(item), scaled(HINT)));
                    continue;
                }
                _ => {}
            }
            shown.push((Shown::Item(item), height));
        }
        if skip.start >= target.items.len() && !settles {
            shown.push((Shown::Gap, gap));
        }
        shown
    }

    /// How far down the list the first row may go up to: under the label of the first section
    /// it can drop in.
    fn ceiling(&self) -> f32 {
        if self.labels() {
            return scaled(LABEL);
        }
        let active = Item::Marker(Marker::ActiveLabel);
        let label = self.list.items.iter().position(|item| *item == active);
        label
            .filter(|_| self.source() == Section::Active)
            .and_then(|at| self.list.rects[at])
            .map_or(0., |(top, _)| top)
    }

    /// The lifted row's top from the first row, kept inside the list and its viewport.
    fn lift(&self, view: View) -> f32 {
        let wanted = f32::from(self.pointer.y) - self.grab - view.start;
        let mut bottom = view.bottom - view.start - self.height();
        if !self.labels() {
            // The rows under a heading stay above the end of the list.
            bottom = bottom.min(self.list.total - self.block_height());
        }
        wanted
            .min(bottom)
            .max(view.top - view.start)
            .max(self.ceiling())
    }

    /// The item the lifted row is over (`createSidebarCollisionDetection`).
    fn nearest(&mut self, view: View) -> usize {
        let pointer = f32::from(self.pointer.y) - view.start;
        let moved = pointer - self.seen;
        self.seen = pointer;
        let top = self.lift(view);
        if !self.labels() {
            return self.group_over(top);
        }
        let middle = top + self.height() / 2.;
        let distance =
            |at: usize| self.list.rects[at].map(|(top, height)| (top + height / 2. - middle).abs());
        let items = &self.list.items;
        let label = Item::Marker(Marker::ActiveLabel);
        let shelf = items.iter().position(is_shelf).unwrap_or(items.len());
        let divider = items.iter().position(|item| *item == label);
        // The preview moves the label and the shelf, and the pointer is held against those.
        let (mut boundary, mut shelf_top) = (0., f32::MAX);
        for (shown, top, _) in self.placed() {
            match shown {
                Shown::Item(item) if *item == label => boundary = top + 4.,
                Shown::Item(item) if is_shelf(item) && shelf_top == f32::MAX => shelf_top = top,
                _ => {}
            }
        }
        if moved < 0. && pointer <= boundary + 16. {
            self.in_pinned = true;
        } else if moved > 0. && pointer >= boundary {
            self.in_pinned = false;
        }
        if let Some(divider) = divider.filter(|_| self.in_pinned || pointer < shelf_top) {
            // The label itself is a slot on the far side of the source.
            let first = divider + usize::from(self.source() != Section::Pinned);
            let from_shelf = matches!(self.source(), Section::Settled | Section::Snoozed);
            let slots = if self.in_pinned {
                0..first
            } else {
                first..(shelf + usize::from(from_shelf)).min(items.len())
            };
            let nearest = slots
                .filter_map(|at| Some((at, distance(at)?)))
                .min_by(|a, b| a.1.total_cmp(&b.1));
            if let Some((at, _)) = nearest {
                return at;
            }
        }
        (0..items.len())
            .filter_map(|at| Some((at, distance(at)?)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map_or(self.list.active, |(at, _)| at)
    }

    /// `groupDragOver`: the block's leading edge picks the slot, and crossing the middle of a
    /// row moves the block past it. The block stays in its section.
    fn group_over(&mut self, top: f32) -> usize {
        let block = self.block();
        let home = self.list.rects[block.start].map_or(0., |(top, _)| top);
        let up = top < home;
        let edge = top + if up { 0. } else { self.block_height() };
        let rows: Box<dyn Iterator<Item = usize>> = if up {
            Box::new((0..block.start).rev())
        } else {
            Box::new(block.end..self.list.items.len())
        };
        let mut over = block.start;
        for at in rows {
            let item = &self.list.items[at];
            if is_shelf(item) || *item == Item::Marker(Marker::ActiveLabel) {
                break;
            }
            let Some((top, height)) = self.list.rects[at] else {
                continue;
            };
            let middle = top + height / 2.;
            if (up && middle < edge) || (!up && middle > edge) {
                break;
            }
            if self.lands(at) {
                over = at;
            }
        }
        over
    }

    fn plan(&self, over: usize) -> Option<(Target, Plan)> {
        let list = &self.list;
        let target = target(&list.items, list.active, over)?;
        let sections = Sections {
            items: &list.items,
            pinned: &list.pinned_keys,
            active: &list.active_keys,
        };
        let plan = if self.labels() {
            sections.move_thread(list.active, &target, list.is_pinned)
        } else if list.members.is_empty() {
            None
        } else {
            sections.move_group(&target, &list.members)
        }?;
        Some((target, plan))
    }

    /// Whether a drop on the item changes anything.
    fn lands(&mut self, at: usize) -> bool {
        if let Some(known) = self.valid[at] {
            return known;
        }
        let lands = self.plan(at).is_some();
        self.valid[at] = Some(lands);
        lands
    }

    /// Moves the preview to where the lifted row is now.
    fn aim(&mut self, view: View) {
        let near = self.nearest(view);
        let over = if near != self.list.active && self.lands(near) {
            near
        } else {
            self.list.active
        };
        if over != self.over {
            self.over = over;
            match self.plan(over) {
                Some((target, plan)) => {
                    self.target = target;
                    self.plan = Some(plan);
                }
                None => self.rest(),
            }
        }
    }

    /// Back over its own place.
    fn rest(&mut self) {
        self.over = self.list.active;
        self.plan = None;
        if let Some(target) = target(&self.list.items, self.list.active, self.list.active) {
            self.target = target;
        }
    }

    /// [`Self::shown`] with each item's top.
    fn placed(&self) -> Vec<(Shown<'_>, f32, f32)> {
        let shown = self.shown();
        let mut space = self
            .list
            .apart
            .then(|| shelf_space(self.list.total, shown.iter().map(|(_, height)| *height)));
        let mut top = 0.;
        shown
            .into_iter()
            .map(|(item, height)| {
                if matches!(item, Shown::Item(item) if is_shelf(item)) {
                    top += space.take().unwrap_or_default();
                }
                let at = top;
                top += height;
                (item, at, height)
            })
            .collect()
    }

    /// `resolveSidebarDropVerb`.
    fn verb(&self) -> Option<(&'static str, &'static str)> {
        let (from, to) = (self.source(), self.target.section);
        if from == to {
            return None;
        }
        Some(match (from, to) {
            (_, Section::Pinned) => ("pin", t("Pin")),
            (_, Section::Settled) => ("circle-check", t("Settle")),
            (Section::Pinned, _) => ("pin-off", t("Unpin")),
            (Section::Settled, _) => ("undo-2", t("Un-settle")),
            _ => (
                "alarm-clock-off",
                crate::i18n::meaning(0x7e90_2de2_e09b_5afc, "Wake"),
            ),
        })
    }
}

/// The list's place in the window: its first row's top and its viewport.
#[derive(Clone, Copy)]
struct View {
    start: f32,
    top: f32,
    bottom: f32,
}

/// The lifted thread's own look.
#[derive(Clone, Copy)]
pub(super) struct Lifted {
    pub hovered: bool,
    /// The drop puts it in a group, so it sits at a member's depth.
    pub in_group: bool,
    pub shows_pin: bool,
    pub verb: Option<(&'static str, &'static str)>,
}

impl Lifted {
    /// `dragDestination`: what the drop will do, in the row's otherwise empty status slot.
    pub fn badge(self, theme: &Theme) -> AnyElement {
        let Some((glyph, label)) = self.verb else {
            return div().into_any_element();
        };
        div()
            .flex()
            .flex_none()
            .h(dp(20.))
            .items_center()
            .gap_1()
            .px(dp(5.))
            .rounded(dp(4.))
            .border_1()
            .border_color(theme.primary.opacity(0.4))
            .bg(theme.primary.opacity(0.1))
            .text_size(dp(11.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.primary)
            .child(icon(glyph, dp(12.), theme.primary))
            .child(label)
            .into_any_element()
    }
}

/// `SidebarDragBoundary`.
fn boundary(label: &'static str, lit: bool, theme: &Theme) -> AnyElement {
    let (ink, line) = if lit {
        (theme.primary, theme.primary.opacity(0.5))
    } else {
        (
            theme.sidebar_foreground.opacity(0.8),
            theme.sidebar_foreground.opacity(0.25),
        )
    };
    div()
        .flex()
        .flex_none()
        .h(dp(LABEL))
        .pt_1()
        .pb(dp(3.))
        .mx(dp(10.))
        .items_center()
        .gap_2()
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(ink)
        .child(label)
        .child(div().flex_1().h(px(1.)).bg(line))
        .into_any_element()
}

/// `SidebarSectionPlaceholder`.
fn hint(label: &'static str, lit: bool, theme: &Theme) -> AnyElement {
    let ink = theme.sidebar_foreground;
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(dp(HINT - 1.))
        .mb(px(1.))
        .mx(dp(2.))
        .rounded(dp(6.))
        .border_1()
        .border_dashed()
        .text_xs()
        .map(|hint| {
            if lit {
                hint.border_color(theme.primary.opacity(0.4))
                    .bg(theme.primary.opacity(0.05))
                    .text_color(theme.primary)
            } else {
                hint.border_color(ink.opacity(0.25))
                    .text_color(ink.opacity(0.8))
            }
        })
        .child(label)
        .into_any_element()
}

impl Sidebar {
    fn items(&self, cx: &mut gpui_kit::App) -> Vec<Item> {
        let toggled = crate::thread_groups::toggled(cx);
        let session = self.session.read(cx);
        let grouped = session.lists_groups();
        let rows = |items: &mut Vec<Item>, ids: &[ThreadId], section: Section, open: bool| {
            let mut last = None;
            for thread in ids.iter().filter_map(|id| session.shell.threads.get(id)) {
                let group = grouped.then(|| group(thread)).flatten();
                let shown = super::is_open(session, thread);
                let mut hidden = false;
                if !open && !shown {
                    continue;
                }
                if let Some(group) = group.as_ref().filter(|_| open) {
                    let (key, starts_folded) = fold_key(section, group);
                    let folded = toggled.contains(&key) != starts_folded;
                    hidden = folded && !shown;
                    if last.as_ref() != Some(&group.id) {
                        items.push(Item::Group {
                            group: group.id.clone(),
                            section,
                            folded,
                        });
                    }
                }
                let group = group.map(|group| group.id);
                last.clone_from(&group);
                items.push(Item::Thread {
                    id: thread.id.clone(),
                    section,
                    group,
                    hidden,
                });
            }
        };
        let shelves = &self.shelves;
        let mut items = vec![Item::Marker(Marker::PinnedLabel)];
        rows(&mut items, &shelves.pinned, Section::Pinned, true);
        items.push(Item::Marker(Marker::ActiveLabel));
        items.push(Item::Marker(Marker::ActiveHint));
        rows(&mut items, &shelves.active, Section::Active, true);
        for (section, ids, open) in [
            (Section::Working, &shelves.working, self.working_open),
            (Section::Snoozed, &shelves.snoozed, self.snoozed_open),
        ] {
            if !ids.is_empty() {
                items.push(Item::Marker(Marker::Shelf(section)));
                rows(&mut items, ids, section, open);
            }
        }
        items.push(Item::Marker(Marker::Shelf(Section::Settled)));
        items.push(Item::Marker(Marker::SettledHint));
        rows(
            &mut items,
            &shelves.settled,
            Section::Settled,
            self.settled_open,
        );
        items
    }

    /// The list for a drag of `key`, with the top its row has now; None when it cannot be dragged.
    fn drag_source(&self, key: &Key, cx: &mut gpui_kit::App) -> Option<(List, f32)> {
        let items = self.items(cx);
        let active = key.at(&items)?;
        let labels = matches!(key, Key::Thread(_));
        let session = self.session.read(cx);
        let shell = &session.shell;
        let is_read_only = |id: &ThreadId| {
            let machine = session.machine_of_thread(id);
            machine.grants.deny("orchestration:operate")
        };
        if let Key::Thread(id) = key
            && is_read_only(id)
        {
            return None;
        }
        let (members, is_pinned) = match &items[active] {
            Item::Thread {
                section: Section::Working,
                ..
            }
            | Item::Marker(_) => return None,
            Item::Thread { id, .. } => (Vec::new(), is_pinned(shell.threads.get(id)?)),
            Item::Group { section, .. } => {
                if !matches!(section, Section::Pinned | Section::Active) {
                    return None;
                }
                // Unpinned members of a pinned group follow its pinned ones.
                let holds = |id: &&ThreadId| {
                    *section == Section::Active || shell.threads.get(*id).is_some_and(is_pinned)
                };
                let block = &items[active + 1..active + block_len(&items, active)];
                let threads = block.iter().filter_map(Item::thread);
                (threads.filter(holds).cloned().collect(), false)
            }
        };
        let probed = self.probes.shelf.get() - self.probes.start.get();
        let shelf = items.iter().position(is_shelf).unwrap_or(items.len());
        let none = 0..0;
        let now = heights(&items, false, &none);
        let normal = probed + now[shelf..].iter().flatten().sum::<f32>();
        let (top, _) = rects(&items, &now, normal)[active]?;
        let heights = heights(&items, labels, &none);
        let natural = heights.iter().flatten().sum::<f32>();
        let total = normal.max(natural);
        let (pinned_keys, active_keys) =
            thread_list::drop_keys(shell, &self.shelves.active, session.lists_groups());
        let list = List {
            rects: rects(&items, &heights, total),
            items,
            active,
            total,
            apart: normal > natural + 1.,
            pinned_keys,
            active_keys,
            members,
            is_pinned,
            settled_open: self.settled_open,
            version: session.shell_version,
        };
        Some((list, top))
    }

    fn view(&self) -> View {
        let bounds = self.scroll.bounds();
        View {
            start: f32::from(bounds.top() + self.scroll.offset().y) + self.probes.start.get(),
            top: f32::from(bounds.top()),
            bottom: f32::from(bounds.bottom()),
        }
    }

    pub(super) fn press(&mut self, key: Key, at: Point<Pixels>, cx: &mut Context<Self>) {
        if self.renaming.is_none() && self.search.read(cx).value().trim().is_empty() {
            self.gesture = Some(Gesture::Pressed(key, at));
            cx.notify();
        }
    }

    fn pick_up(&mut self, key: Key, at: Point<Pixels>, cx: &mut Context<Self>) -> Option<Drag> {
        let (list, top) = self.drag_source(&key, cx)?;
        let target = target(&list.items, list.active, list.active)?;
        let grab = f32::from(at.y) - self.view().start - top;
        let weak = cx.weak_entity();
        let escape = cx.intercept_keystrokes(move |event, _, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                let _ = weak.update(cx, |this, cx| {
                    this.end_drag();
                    this.gesture = Some(Gesture::Cancelled);
                    cx.notify();
                });
            }
        });
        let mut drag = Drag {
            over: list.active,
            valid: vec![None; list.items.len()],
            key,
            list,
            target,
            plan: None,
            in_pinned: false,
            pointer: at,
            seen: 0.,
            grab,
            scrolled: 0.,
            autoscroll: None,
            _escape: escape,
        };
        drag.in_pinned = drag.source() == Section::Pinned;
        // The labels appear above the row; the list scrolls by as much, so it stays in place.
        if drag.labels() {
            drag.scrolled = if drag.in_pinned {
                scaled(LABEL)
            } else {
                2. * scaled(LABEL)
            };
            let offset = self.scroll.offset();
            self.scroll
                .set_offset(point(offset.x, offset.y - px(drag.scrolled)));
        }
        drag.seen = f32::from(at.y) - self.view().start;
        self.hide_card();
        self.hovered = None;
        self.snooze_menu = None;
        Some(drag)
    }

    /// Takes the drag down and puts the scroll back.
    fn end_drag(&mut self) -> Option<Box<Drag>> {
        let Some(Gesture::Dragging(drag)) = self.gesture.take() else {
            return None;
        };
        let offset = self.scroll.offset();
        let y = (offset.y + px(drag.scrolled)).min(px(0.));
        self.scroll.set_offset(point(offset.x, y));
        Some(drag)
    }

    fn pointer_moved(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.end_drag();
            self.gesture = None;
            cx.notify();
            return;
        }
        if let Some(Gesture::Pressed(key, at)) = &self.gesture {
            let (key, at) = (key.clone(), *at);
            if (event.position - at).magnitude() < f64::from(ACTIVATION) {
                return;
            }
            if crate::prefs::folders() {
                self.hide_card();
                self.gesture = Some(match key {
                    Key::Thread(id) if self.can_carry(&id, cx) => {
                        Gesture::Carrying(self.aim_carried(&id, event.position, cx))
                    }
                    _ => Gesture::Cancelled,
                });
                cx.notify();
                return;
            }
            self.gesture = self
                .pick_up(key, at, cx)
                .map(|drag| Gesture::Dragging(Box::new(drag)));
        }
        if let Some(Gesture::Carrying(carried)) = &self.gesture {
            let thread = carried.thread.clone();
            self.gesture = Some(Gesture::Carrying(self.aim_carried(
                &thread,
                event.position,
                cx,
            )));
            cx.notify();
        }
        if let Some(Gesture::Dragging(drag)) = &mut self.gesture {
            drag.pointer = event.position;
            self.aim_drag(cx);
            self.autoscroll(window, cx);
            cx.notify();
        }
    }

    fn aim_drag(&mut self, cx: &mut Context<Self>) {
        let version = self.session.read(cx).shell_version;
        let Some(Gesture::Dragging(drag)) = &self.gesture else {
            return;
        };
        if drag.list.version != version {
            let key = drag.key.clone();
            let source = self.drag_source(&key, cx);
            let Some(Gesture::Dragging(drag)) = &mut self.gesture else {
                return;
            };
            // The dragged row left the list.
            let Some((mut list, _)) = source else {
                self.end_drag();
                return;
            };
            list.total = list.total.max(drag.list.total);
            list.apart = drag.list.apart;
            drag.valid = vec![None; list.items.len()];
            drag.list = list;
            drag.rest();
        }
        let view = self.view();
        if let Some(Gesture::Dragging(drag)) = &mut self.gesture {
            drag.aim(view);
        }
    }

    /// dnd-kit's auto scroll: within 5% of an edge, up to 3px every 5ms at the edge itself.
    fn autoscroll(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        const TICK_MS: f32 = 16.;
        let view = self.view();
        let step = move |pointer: f32| {
            let edge = (view.bottom - view.top) * 0.05;
            let past = ((view.top + edge - pointer).max(0.)
                - (pointer - view.bottom + edge).max(0.))
                / edge.max(1.);
            past * 3. * TICK_MS / 5.
        };
        let Some(Gesture::Dragging(drag)) = &mut self.gesture else {
            return;
        };
        if step(f32::from(drag.pointer.y)) == 0. {
            drag.autoscroll = None;
            return;
        }
        if drag.autoscroll.is_some() {
            return;
        }
        drag.autoscroll = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(TICK_MS as u64))
                    .await;
                let scrolled = this.update(cx, |this, cx| {
                    let Some(Gesture::Dragging(drag)) = &mut this.gesture else {
                        return false;
                    };
                    let offset = this.scroll.offset();
                    let y = (offset.y + px(step(f32::from(drag.pointer.y))))
                        .clamp(-this.scroll.max_offset().y, px(0.));
                    if y == offset.y {
                        return false;
                    }
                    this.scroll.set_offset(point(offset.x, y));
                    this.aim_drag(cx);
                    cx.notify();
                    true
                });
                if !matches!(scrolled, Ok(true)) {
                    break;
                }
            }
            let _ = this.update(cx, |this, _| {
                if let Some(Gesture::Dragging(drag)) = &mut this.gesture {
                    drag.autoscroll = None;
                }
            });
        }));
    }

    /// Whether the release belonged to a drag, and is no click.
    fn released(&mut self, cx: &mut Context<Self>) -> bool {
        let pressed = matches!(self.gesture, Some(Gesture::Pressed(..)));
        self.gesture = match self.gesture.take() {
            Some(Gesture::Carrying(carried)) => {
                self.drop_carried(carried, cx);
                None
            }
            gesture => gesture,
        };
        let drag = self.end_drag();
        self.gesture = None;
        cx.notify();
        if let Some(drag) = drag {
            self.drop_drag(*drag, cx);
        }
        !pressed
    }

    fn drop_drag(&mut self, drag: Drag, cx: &mut Context<Self>) {
        let listed = drag.source();
        let Some(plan) = drag.plan else {
            return;
        };
        let own = match &drag.list.items[drag.list.active] {
            Item::Thread { group, .. } => group.clone(),
            _ => None,
        };
        let (key, target) = (drag.key, drag.target);
        self.session.update(cx, |session, cx| {
            let step = |kind, thread: &ThreadId, fields, failure| DropStep {
                kind,
                thread: thread.clone(),
                fields,
                failure,
            };
            let pin = |thread: &ThreadId, key: Option<String>| {
                let fields = key.map_or_else(|| json!({}), |key| json!({ "orderKey": key }));
                step("thread.pin", thread, fields, t("Failed to pin thread"))
            };
            let place = |session: &Session, (thread, key): (ThreadId, String)| {
                let threads = &session.shell.threads;
                // An unpinned member of a pinned group has no key to move; the key pins it.
                if threads.get(&thread).is_some_and(is_pinned) {
                    let fields = json!({ "orderKey": key });
                    let failure = t("Failed to reorder pinned threads");
                    step("thread.pin.reorder", &thread, fields, failure)
                } else {
                    let mut pin = pin(&thread, Some(key));
                    pin.failure = t("Failed to reorder pinned threads");
                    pin
                }
            };
            let mut steps = Vec::new();
            match (plan, &key) {
                (Plan::Settle, Key::Thread(id)) => {
                    session.settle(id.clone(), cx);
                    return;
                }
                (Plan::Pin { key, others }, Key::Thread(id)) => {
                    steps.push(pin(id, key));
                    steps.extend(others.into_iter().map(|row| place(session, row)));
                }
                (Plan::ReorderPinned(keys), _) => {
                    steps.extend(keys.into_iter().map(|row| place(session, row)));
                }
                (
                    Plan::MoveActive {
                        keys,
                        unpin,
                        unsettle,
                        unsnooze,
                    },
                    key,
                ) => {
                    if let Key::Thread(id) = key {
                        let user = json!({"reason": "user"});
                        for (wanted, kind, fields, failure) in [
                            (
                                unpin,
                                "thread.unpin",
                                json!({}),
                                t("Failed to unpin thread"),
                            ),
                            (
                                unsettle,
                                "thread.unsettle",
                                user.clone(),
                                t("Failed to un-settle thread"),
                            ),
                            (
                                unsnooze,
                                "thread.unsnooze",
                                user,
                                t("Failed to wake thread"),
                            ),
                        ] {
                            if wanted {
                                steps.push(step(kind, id, fields, failure));
                            }
                        }
                    }
                    steps.extend(keys.into_iter().map(|(thread, key)| {
                        let fields = json!({ "orderKey": key });
                        let failure = t("Failed to reorder active threads");
                        step("thread.active.reorder", &thread, fields, failure)
                    }));
                }
                _ => {}
            }
            // A thread that comes back from Snoozed or Settled keeps its group.
            if let Key::Thread(id) = &key
                && target.group != own
                && matches!(listed, Section::Pinned | Section::Active)
                && session.machine_of_thread(id).thread_groups()
            {
                let groups = thread_list::groups(&session.shell);
                let to = target
                    .group
                    .map(|to| groups.into_iter().find(|group| group.id == to));
                let expected = session.shell.threads.get(id).and_then(group);
                let wire = |group: Option<&Group>| group.map_or(Value::Null, Group::wire);
                if !matches!(to, Some(None)) {
                    let fields = json!({
                        "group": wire(to.flatten().as_ref()),
                        "expectedGroup": wire(expected.as_ref()),
                    });
                    let failure = t("Failed to update the thread group");
                    steps.push(step("thread.group.set", id, fields, failure));
                }
            }
            session.drop_rows(steps, cx);
        });
    }

    /// Follows the pointer over the whole window while the button is down.
    pub(super) fn drag_listener(&self, cx: &Context<Self>) -> Option<impl IntoElement + use<>> {
        self.gesture.as_ref()?;
        let (moved, released) = (cx.entity(), cx.entity());
        Some(
            canvas(
                |_, _, _| {},
                move |_, _, window, _| {
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                        if phase.capture() {
                            moved.update(cx, |this, cx| this.pointer_moved(event, window, cx));
                        }
                    });
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                        if phase.capture()
                            && event.button == MouseButton::Left
                            && released.update(cx, Sidebar::released)
                        {
                            cx.stop_propagation();
                        }
                    });
                },
            )
            .absolute()
            .size_0(),
        )
    }

    pub(super) fn carried(&self) -> Option<&super::folders::Carried> {
        match &self.gesture {
            Some(Gesture::Carrying(carried)) => Some(carried),
            _ => None,
        }
    }

    pub(super) fn dragging(&self) -> Option<&Drag> {
        match &self.gesture {
            Some(Gesture::Dragging(drag)) => Some(drag),
            _ => None,
        }
    }

    pub(super) fn lifted(&self, thread: &ThreadId) -> Option<Lifted> {
        let drag = self.dragging()?;
        if !matches!(&drag.key, Key::Thread(id) if id == thread) {
            return None;
        }
        let verb = drag.verb();
        let view = self.view();
        let top = view.start + drag.lift(view);
        Some(Lifted {
            hovered: (top..top + drag.height()).contains(&f32::from(drag.pointer.y)),
            in_group: drag.target.section != Section::Settled && drag.target.group.is_some(),
            shows_pin: drag.target.section == Section::Pinned && verb.is_none(),
            verb,
        })
    }

    /// The list under the lifted row.
    pub(super) fn drag_list(
        &self,
        drag: &Drag,
        rows: &Rows,
        cx: &Context<Self>,
    ) -> Vec<AnyElement> {
        let theme = rows.theme;
        let labels = drag.labels();
        let (from, to) = (drag.source(), drag.target.section);
        let mut list = Vec::new();
        let mut heading = None;
        let mut bottom = 0.;
        for (shown, top, height) in drag.placed() {
            if top > bottom {
                list.push(div().flex_none().h(px(top - bottom)).into_any_element());
            }
            bottom = top + height;
            let row = match shown {
                Shown::Gap => div().flex_none().h(px(height)).into_any_element(),
                Shown::Item(Item::Marker(marker)) => match marker {
                    Marker::PinnedLabel if labels => boundary(
                        crate::i18n::meaning(0x1c82_02dc_72ed_807c, "Pinned"),
                        to == Section::Pinned,
                        theme,
                    ),
                    Marker::ActiveLabel if labels => boundary(
                        crate::i18n::meaning(0x3b92_53ca_a570_fffe, "Active"),
                        to == Section::Active,
                        theme,
                    ),
                    Marker::ActiveHint if height > 0. => hint(
                        crate::i18n::meaning(0x3b92_53ca_a570_fffe, "Active"),
                        false,
                        theme,
                    ),
                    Marker::SettledHint if height > 0. => hint(
                        crate::i18n::meaning(0x663f_4b25_5cfd_45d7, "Settled"),
                        to == Section::Settled && from != to,
                        theme,
                    ),
                    Marker::Shelf(section) => {
                        let lit = labels && *section == Section::Settled;
                        let ink = if lit && to == Section::Settled && from != to {
                            theme.primary
                        } else if lit {
                            theme.sidebar_foreground.opacity(0.8)
                        } else {
                            theme.sidebar_muted_foreground
                        };
                        self.shelf_header(*section, theme)
                            .text_color(ink)
                            .into_any_element()
                    }
                    _ => continue,
                },
                Shown::Item(Item::Group { group, section, .. }) => {
                    let members = drag.members(group, *section, rows.session);
                    let Some(outline) = self.outline(&members, *section, rows) else {
                        continue;
                    };
                    let row = self.heading(&outline, &members, rows, cx);
                    heading = Some(outline);
                    row
                }
                Shown::Item(Item::Thread {
                    id, section, group, ..
                }) => {
                    let Some(thread) = rows.session.shell.threads.get(id) else {
                        continue;
                    };
                    let of = group.as_ref();
                    match heading
                        .as_ref()
                        .filter(|outline| of == Some(&outline.group.id))
                    {
                        Some(outline) if height == scaled(OUTLINE) => {
                            self.outline_row(thread, outline, rows, cx)
                        }
                        _ => self.row(thread, *section, rows, cx),
                    }
                }
            };
            list.push(row);
        }
        // Kept from the pickup, so a row that lands elsewhere does not move the end.
        let extra = if labels { scaled(EXTRA_RANGE) } else { 0. };
        let end = (drag.list.total + extra - bottom).max(0.);
        list.push(div().flex_none().h(px(end)).into_any_element());
        list
    }

    /// The lifted rows, over the list and clipped to it.
    pub(super) fn drag_layer(&self, rows: &Rows, cx: &Context<Self>) -> Option<AnyElement> {
        let drag = self.dragging()?;
        let view = self.view();
        let theme = rows.theme;
        let threads = &rows.session.shell.threads;
        let block = match &drag.list.items[drag.list.active] {
            Item::Group { group, section, .. } => {
                let members = drag.members(group, *section, rows.session);
                let outline = self.outline(&members, *section, rows)?;
                let heading = div()
                    .rounded(dp(6.))
                    .bg(theme.sidebar)
                    .shadow_lg()
                    .map(crate::ui::css_blur)
                    .child(self.heading(&outline, &members, rows, cx));
                let shown = drag.list.items[drag.block()]
                    .iter()
                    .filter_map(|item| match item {
                        Item::Thread {
                            id, hidden: false, ..
                        } => threads.get(id),
                        _ => None,
                    });
                let shown = shown.map(|thread| {
                    div()
                        .bg(theme.sidebar)
                        .child(self.outline_row(thread, &outline, rows, cx))
                });
                div().child(heading).children(shown).into_any_element()
            }
            Item::Thread {
                id, section, group, ..
            } => {
                let thread = threads.get(id)?;
                match group
                    .as_deref()
                    .filter(|_| drag.height() == scaled(OUTLINE))
                {
                    Some(group) => {
                        let members = drag.members(group, *section, rows.session);
                        let outline = self.outline(&members, *section, rows)?;
                        self.outline_row(thread, &outline, rows, cx)
                    }
                    None => self.row(thread, *section, rows, cx),
                }
            }
            Item::Marker(_) => return None,
        };
        Some(
            div()
                .absolute()
                .top(px(view.top - self.probes.origin.get()))
                .h(px(view.bottom - view.top))
                .left_0()
                .right_0()
                .overflow_hidden()
                .occlude()
                .child(
                    div()
                        .absolute()
                        .top(px(view.start + drag.lift(view) - view.top))
                        .left(dp(8.))
                        .right(dp(8.))
                        .child(block),
                )
                .into_any_element(),
        )
    }
}

/// Notes where it is painted: `cell` gets its top, or its bottom with `end`.
pub(super) fn probe(
    view: gpui_kit::Entity<Sidebar>,
    scroll: Option<ScrollHandle>,
    end: bool,
    cell: fn(&Probes) -> &Cell<f32>,
) -> impl IntoElement {
    canvas(
        move |bounds, _, cx| {
            let y = if end { bounds.bottom() } else { bounds.top() };
            let from = scroll.map_or(px(0.), |list| list.bounds().top() + list.offset().y);
            cell(&view.read(cx).probes).set(f32::from(y - from));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .size_full()
}
