//! The device floated over the chat (`ThreadPreviewMiniPlayer.tsx`'s device player) and the chat
//! canvas layout that makes room for it (`chatCanvasLayout.ts`, `previewMiniPlayerLayout.ts`).
//!
//! Only the shown thread's player streams. It is drawn beside the cached thread view, so a new
//! device frame repaints the player and not the chat.

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext, Bounds, Context, CursorStyle, Entity, EventEmitter, FocusHandle,
    InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement, Pixels, Point, Render, StatefulInteractiveElement, Styled, Window,
    canvas, div, px,
};

use t3_client::t3_protocol::shell::ServerKey;

use crate::device_panel::{self, Device};
use crate::device_stream::{DeviceStream, Phase, Status};
use crate::i18n::t;
use crate::prefs::{dp, scaled};
use crate::right_panel::{RightPanel, RightPanelEvent};
use crate::session::{Page, Session};
use crate::theme::radius;
use crate::ui::{Tipped, icon, theme};

use crate::thread_details::CLEARANCE;

const GAP: f32 = 12.;

/// The chat column as the canvas is laid out for it: its gutters, its width and the narrowest it
/// gets. They follow the interface size and the chat width set.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Column {
    padding: f32,
    max: f32,
    min: f32,
}

impl Column {
    fn now() -> Self {
        Self {
            padding: scaled(48.),
            max: crate::prefs::chat_width().into(),
            min: scaled(640.),
        }
    }
}
const MIN_WIDTH: f32 = 240.;
const MIN_HEIGHT: f32 = 150.;
const DEFAULT_BOX: f32 = 320.;
const CORNER_RADIUS: f32 = 12.;
/// Movement below this is a press, not a drag (`HANDLE_TAP_SLOP_PX`).
const SLOP: f32 = 6.;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Frame {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Area {
    width: f32,
    height: f32,
}

/// The composer as the player avoids it (`PreviewMiniPlayerObstacles.composer`).
#[derive(Clone, Copy, Debug)]
struct ComposerSpan {
    left: f32,
    right: f32,
    height: f32,
}

/// The thread details card where it sits, or would sit, beside the chat.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardSpan {
    pub left: f32,
    pub right: f32,
    pub bottom: f32,
}

/// What the player keeps clear of (`PreviewMiniPlayerObstacles`).
#[derive(Clone, Copy, Debug, Default)]
struct Obstacles {
    composer: Option<ComposerSpan>,
    card: Option<CardSpan>,
}

fn overlaps(x: f32, width: f32, left: f32, right: f32) -> bool {
    x < right && x + width > left
}

fn floor_for(x: f32, width: f32, container: Area, obstacles: Obstacles) -> f32 {
    match obstacles.composer {
        Some(c) if overlaps(x, width, c.left, c.right) => container.height - c.height.max(0.),
        _ => container.height,
    }
}

fn ceiling_for(x: f32, width: f32, obstacles: Obstacles) -> f32 {
    match obstacles.card {
        Some(card) if overlaps(x, width, card.left, card.right) => card.bottom.max(0.),
        _ => 0.,
    }
}

/// `fitPreviewMiniPlayerWidth`.
fn fit_width(desired: f32, source: Area, max: Area, minimum: f32) -> Area {
    let aspect = source.width / source.height;
    let width = desired
        .max(minimum)
        .min(max.width.max(1.))
        .min((max.height * aspect).max(1.));
    Area {
        width: width.round(),
        height: (width / aspect).round(),
    }
}

fn minimum_width(source: Area) -> f32 {
    MIN_HEIGHT * source.width / source.height
}

fn clamp_to_container(x: f32, y: f32, container: Area, player: Area, min_x: f32) -> (f32, f32) {
    (
        x.max(min_x)
            .max(GAP)
            .min((container.width - player.width - GAP).max(GAP)),
        y.max(GAP)
            .min((container.height - player.height - GAP).max(GAP)),
    )
}

/// `clampPreviewMiniPlayerPosition`.
fn clamp_position(
    x: f32,
    y: f32,
    container: Area,
    player: Area,
    obstacles: Obstacles,
    min_x: f32,
) -> (f32, f32) {
    let inside = clamp_to_container(x, y, container, player, min_x);
    let hits = |x: f32, y: f32| {
        y + player.height > floor_for(x, player.width, container, obstacles)
            || y < ceiling_for(x, player.width, obstacles)
    };
    if !hits(inside.0, inside.1) {
        return inside;
    }
    let fit_rows = |x: f32| {
        let floor = floor_for(x, player.width, container, obstacles);
        let ceiling = ceiling_for(x, player.width, obstacles);
        let y = inside
            .1
            .min(floor - GAP - player.height)
            .max(ceiling + GAP)
            .min(container.height - GAP - player.height);
        (x, y)
    };
    let fallback = fit_rows(inside.0);
    let mut best = fallback;
    let mut best_distance = if hits(fallback.0, fallback.1) {
        f32::INFINITY
    } else {
        (fallback.1 - inside.1).abs()
    };
    let spans = [
        obstacles.composer.map(|c| (c.left, c.right)),
        obstacles.card.map(|c| (c.left, c.right)),
    ];
    for (left, right) in spans.into_iter().flatten() {
        if !overlaps(inside.0, player.width, left, right) {
            continue;
        }
        for x in [left - GAP - player.width, right + GAP] {
            let candidate = fit_rows(x);
            let reachable = clamp_to_container(candidate.0, candidate.1, container, player, min_x);
            if reachable.0 != x || hits(candidate.0, candidate.1) {
                continue;
            }
            let distance = (x - inside.0).abs() + (candidate.1 - inside.1).abs();
            if distance < best_distance {
                best = candidate;
                best_distance = distance;
            }
        }
    }
    best
}

/// `resolvePreviewMiniPlayerFrame`.
fn resolve_frame(
    width: Option<f32>,
    position: Option<(f32, f32)>,
    source: Area,
    container: Area,
    obstacles: Obstacles,
) -> Frame {
    let area = |span: Option<(f32, f32)>| Area {
        width: container.width - GAP * 2.,
        height: match span {
            Some((x, w)) => floor_for(x, w, container, obstacles) - ceiling_for(x, w, obstacles),
            None => container.height - obstacles.composer.map_or(0., |c| c.height.max(0.)),
        } - GAP * 2.,
    };
    let span = position.zip(width).map(|((x, y), width)| {
        let player = Area { width, height: 0. };
        (clamp_to_container(x, y, container, player, GAP).0, width)
    });
    let default = DEFAULT_BOX.min(DEFAULT_BOX * source.width / source.height);
    let size = fit_width(
        width.unwrap_or(default),
        source,
        area(span),
        width.unwrap_or_else(|| minimum_width(source)),
    );
    let place = |player: Area| {
        let (x, y) = position.unwrap_or((container.width - GAP - player.width, GAP));
        let (x, y) = clamp_position(x, y, container, player, obstacles, GAP);
        Frame {
            x,
            y,
            width: player.width,
            height: player.height,
        }
    };
    let frame = place(size);
    let covered = frame.y + frame.height > floor_for(frame.x, frame.width, container, obstacles)
        || frame.y < ceiling_for(frame.x, frame.width, obstacles);
    if width.is_some() || !covered {
        return frame;
    }
    let room = area(Some((frame.x, size.width)));
    if room.height < MIN_HEIGHT {
        frame
    } else {
        place(fit_width(size.width, source, room, minimum_width(source)))
    }
}

/// Which edges a resize handle moves: -1 west/north, 1 east/south.
type Edges = (i8, i8);

/// `resizePreviewMiniPlayer`, without obstacles as the gesture calls it.
fn resize(start: Frame, (h, v): Edges, dx: f32, dy: f32, source: Area, container: Area) -> Frame {
    let right = start.x + start.width;
    let bottom = start.y + start.height;
    let max = Area {
        width: match h {
            -1 => right - GAP,
            1 => container.width - GAP - start.x,
            _ => container.width - GAP * 2.,
        },
        height: match v {
            -1 => bottom - GAP,
            1 => container.height - GAP - start.y,
            _ => container.height - GAP * 2.,
        },
    };
    let desired_width = start.width + dx * f32::from(h);
    let desired_height = start.height + dy * f32::from(v);
    let aspect = source.width / source.height;
    let desired = match (h != 0, v != 0) {
        (true, true) => (desired_width + desired_height / aspect) / (1. + 1. / (aspect * aspect)),
        (true, false) => desired_width,
        _ => desired_height * aspect,
    };
    let size = fit_width(desired, source, max, start.width.min(minimum_width(source)));
    let (x, y) = clamp_position(
        if h == -1 { right - size.width } else { start.x },
        if v == -1 {
            bottom - size.height
        } else {
            start.y
        },
        container,
        size,
        Obstacles::default(),
        GAP,
    );
    Frame {
        x,
        y,
        width: size.width,
        height: size.height,
    }
}

/// The room the chat leaves the player.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ChatInsets {
    /// `--chat-lane-inset-start` / `--chat-lane-inset-end`.
    pub start: f32,
    pub end: f32,
    /// How far up from the canvas bottom a player over the chat's last rows reaches
    /// (`previewEndInset`), 0 when it covers none.
    pub bottom: f32,
}

/// The chat lane without a player: centred, or left of the details card.
fn lane(column: Column, container: Area, card: Option<CardSpan>) -> (f32, f32, f32) {
    let centered = column
        .max
        .min(container.width - column.padding * 2.)
        .max(0.);
    let right = card.map_or(container.width - column.padding, |card| {
        card.left - CLEARANCE
    });
    let width = centered.min(right - column.padding).max(0.);
    let left = column
        .padding
        .max(((container.width - width) / 2.).min(right - width));
    (left, width, right)
}

fn lane_insets(container: Area, left: f32, width: f32) -> ChatInsets {
    ChatInsets {
        end: (container.width - left * 2. - width).max(0.),
        ..ChatInsets::default()
    }
}

/// `resolveChatCanvasLayout` for a player.
#[expect(clippy::too_many_arguments, reason = "all it is laid out from")]
fn canvas_layout(
    column: Column,
    container: Area,
    composer_height: f32,
    width: Option<f32>,
    position: Option<(f32, f32)>,
    source: Area,
    card: Option<CardSpan>,
) -> (Frame, ChatInsets) {
    let free = Obstacles::default();
    let (normal_left, normal_width, lane_right) = lane(column, container, card);
    let normal_right = normal_left + normal_width;
    let sized = width.is_some();
    let can_reflow = normal_width
        == column
            .max
            .min(container.width - column.padding * 2.)
            .max(0.)
        && container.width > column.padding + column.min + MIN_WIDTH + GAP * 2.;
    let mut frame = resolve_frame(width, position, source, container, free);
    let min_x = if sized
        || !can_reflow
        || container.width <= column.padding + column.min + frame.width + GAP * 2.
    {
        GAP
    } else {
        column.padding + column.min + GAP
    };
    if position.is_none() {
        frame.y = container.height - frame.height - GAP;
    }
    if sized && composer_height > 0. {
        let lane = normal_width.min(column.min);
        let transition = GAP.max(normal_width - lane);
        let lift = ((column.padding + normal_width + GAP - frame.x) / transition).clamp(0., 1.);
        if lift > 0. {
            let height = (GAP * 2. + 1.).max(container.height - composer_height * lift);
            frame = resolve_frame(
                Some(frame.width),
                Some((frame.x, frame.y)),
                source,
                Area {
                    height,
                    ..container
                },
                free,
            );
        }
    }
    let size = |f: &Frame| Area {
        width: f.width,
        height: f.height,
    };
    let clamped = |frame: Frame, obstacles: Obstacles| {
        let (x, y) = clamp_position(frame.x, frame.y, container, size(&frame), obstacles, min_x);
        Frame { x, y, ..frame }
    };
    let preferred = clamped(frame, free);
    // A dragged player may cover the card, which then gives way.
    let avoided = card.filter(|_| position.is_none());
    frame = clamped(
        frame,
        Obstacles {
            card: avoided,
            composer: None,
        },
    );
    let lane_at = |left: f32, width: f32| ChatInsets {
        start: left - column.padding,
        end: (container.width - column.padding - left - width).max(0.),
        bottom: 0.,
    };
    let normal = lane_insets(container, normal_left, normal_width);
    let beside = |frame: &Frame| {
        if frame.x >= normal_right + GAP {
            return Some(normal);
        }
        if !can_reflow {
            return None;
        }
        let width = column.max.min(frame.x - GAP - column.padding);
        if width < column.min {
            let start = frame.x + frame.width + GAP;
            if start <= normal_left {
                return Some(normal);
            }
            let width = column.max.min(lane_right - start);
            return (width >= column.min).then(|| lane_at(start, width));
        }
        let left = normal_left.min(frame.x - GAP - width);
        Some(lane_insets(container, left, width))
    };
    if let Some(insets) = beside(&frame) {
        return (frame, insets);
    }
    if card.is_some()
        && let Some(insets) = beside(&preferred)
    {
        return (preferred, insets);
    }
    let mut insets = normal;
    if sized && can_reflow {
        let width = normal_width.min(column.min);
        let on_left = frame.x + frame.width / 2. < (column.padding + lane_right) / 2.;
        insets = lane_at(
            if on_left {
                lane_right - width
            } else {
                column.padding
            },
            width,
        );
    } else {
        let composer = ComposerSpan {
            left: normal_left,
            right: normal_right,
            height: composer_height,
        };
        let obstacles = Obstacles {
            composer: Some(composer),
            card: avoided,
        };
        frame = resolve_frame(width, position, source, container, obstacles);
        let (x, y) = position.unwrap_or((frame.x, container.height - frame.height - GAP));
        frame = clamped(Frame { x, y, ..frame }, obstacles);
        if overlaps(frame.x, frame.width, composer.left, composer.right)
            && frame.y + frame.height > container.height - composer_height
        {
            let obstacles = Obstacles {
                card: None,
                ..obstacles
            };
            frame = clamped(frame, obstacles);
        }
    }
    if frame.y + frame.height / 2. >= container.height / 2. {
        insets.bottom = (container.height - frame.y).ceil();
    }
    (frame, insets)
}

/// `resolveDeviceMiniPlayerSourceSize`.
fn source_size(platform: &str, screen: Option<(u32, u32)>) -> Area {
    match screen {
        Some((w, h)) if w > 0 && h > 0 => Area {
            width: w as f32,
            height: h as f32,
        },
        _ => Area {
            width: 1000.,
            height: 1000.
                / if platform == "ios" {
                    9. / 19.5
                } else {
                    9. / 20.
                },
        },
    }
}

/// `resolveDeviceMiniPlayerCornerRadius`: Android frames carry black corner wedges to clip.
fn corner_radius(platform: &str, frame: &Frame) -> f32 {
    if platform == "android" {
        CORNER_RADIUS.max((frame.width.min(frame.height) * 0.14).round())
    } else {
        CORNER_RADIUS
    }
}

struct Player {
    device: Device,
    position: Option<(f32, f32)>,
    width: Option<f32>,
}

struct Gesture {
    from: Point<Pixels>,
    frame: Frame,
    /// `None` drags the player.
    edges: Option<Edges>,
    /// The source size a resize keeps the player's shape to until it ends.
    source: Area,
    moved: bool,
}

/// The chat's insets, or the player over the details card (its left, right and top), changed.
pub struct InsetsChanged(pub ChatInsets, pub Option<(f32, f32, f32)>);

pub struct DeviceFloat {
    session: Entity<Session>,
    right_panel: Entity<RightPanel>,
    /// Players by thread id (`usePreviewMiniPlayerStore`).
    players: HashMap<String, Player>,
    stream: Option<((ServerKey, String), Entity<DeviceStream>)>,
    /// The chat canvas: its window origin and size.
    container: Rc<Cell<Bounds<Pixels>>>,
    column: Rc<Cell<Column>>,
    composer_height: f32,
    frame: Option<Frame>,
    insets: ChatInsets,
    /// The details card's place, and whether it shows there.
    card: Option<(CardSpan, bool)>,
    covers_card: Option<(f32, f32, f32)>,
    gesture: Option<Gesture>,
    /// The hover pill shows.
    pill: bool,
    touching: bool,
    screen_bounds: Rc<Cell<Bounds<Pixels>>>,
    focus: FocusHandle,
}

impl EventEmitter<InsetsChanged> for DeviceFloat {}

impl DeviceFloat {
    pub fn new(
        session: Entity<Session>,
        right_panel: Entity<RightPanel>,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(&session, |this, _, cx| this.sync(cx)).detach();
        cx.observe(&right_panel, |this, _, cx| this.sync(cx))
            .detach();
        let device = right_panel.read(cx).device.clone();
        cx.observe(&device, |this, _, cx| {
            if !this.players.is_empty() {
                this.sync(cx);
            }
        })
        .detach();
        cx.subscribe(&right_panel, |this, _, event: &RightPanelEvent, cx| {
            let RightPanelEvent::FloatDevice { thread, device } = event else {
                return;
            };
            this.open(thread.clone(), device.clone(), cx);
        })
        .detach();
        Self {
            session,
            right_panel,
            players: HashMap::new(),
            stream: None,
            container: Rc::new(Cell::new(Bounds::default())),
            column: Rc::default(),
            composer_height: 0.,
            frame: None,
            insets: ChatInsets::default(),
            card: None,
            covers_card: None,
            gesture: None,
            pill: false,
            touching: false,
            screen_bounds: Rc::new(Cell::new(Bounds::default())),
            focus: cx.focus_handle(),
        }
    }

    fn open(&mut self, thread: String, device: Device, cx: &mut Context<Self>) {
        let current = self.players.get(&thread);
        if current.is_some_and(|p| p.device.id == device.id) {
            return;
        }
        let (position, width) = current.map_or((None, None), |p| (p.position, p.width));
        self.players.insert(
            thread,
            Player {
                device,
                position,
                width,
            },
        );
        self.sync(cx);
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if let Some(thread) = self.session.read(cx).surface_thread_id() {
            self.players.remove(&thread);
        }
        self.sync(cx);
    }

    /// The shown thread's player; none on other pages or under a maximized panel.
    fn shown(&self, cx: &App) -> Option<(String, &Player)> {
        let session = self.session.read(cx);
        if session.page != Page::Chat || self.right_panel.read(cx).is_maximized(cx) {
            return None;
        }
        let thread = session.surface_thread_id()?;
        self.players.get(&thread).map(|player| (thread, player))
    }

    /// Closes players whose session ended or whose device the panel shows again, then streams
    /// the shown one.
    fn sync(&mut self, cx: &mut Context<Self>) {
        let panel = self.right_panel.read(cx);
        let device = panel.device.read(cx);
        let docked = panel.docked_device(cx);
        let before = self.players.len();
        self.players.retain(|thread, player| {
            device.session_live(thread, &player.device.id)
                && docked.as_ref() != Some(&(thread.clone(), player.device.id.clone()))
        });
        let floating = !self.players.is_empty();
        if before != self.players.len() || floating {
            let device = self.right_panel.read(cx).device.clone();
            if device.read(cx).floating != floating {
                device.update(cx, |panel, cx| panel.set_floating(floating, cx));
            }
        }
        let machine = self.session.read(cx).current;
        let wanted = (self.shown(cx)).map(|(_, player)| (machine, player.device.id.clone()));
        if wanted != self.stream.as_ref().map(|(id, _)| id.clone()) {
            if let Some((_, stream)) = self.stream.take()
                && let Some(image) = stream.update(cx, |stream, _| stream.image.take())
            {
                cx.drop_image(image, None);
            }
            self.gesture = None;
            self.pill = false;
            self.touching = false;
            if let Some(id) = wanted
                && let Some((base, token)) = self.session.read(cx).media().cloned()
            {
                let stream = cx.new(|cx| DeviceStream::new(base, token, id.1.clone(), cx));
                cx.observe(&stream, |this, _, cx| {
                    this.relayout(cx);
                    cx.notify();
                })
                .detach();
                self.stream = Some((id, stream));
            }
            cx.notify();
        }
        self.relayout(cx);
    }

    /// The composer's height, measured by the thread view.
    pub fn set_composer_height(&mut self, height: f32, cx: &mut Context<Self>) {
        // The web's composer overlay starts 8px above the composer.
        let height = height + 8.;
        if self.composer_height != height {
            self.composer_height = height;
            self.relayout(cx);
        }
    }

    pub fn set_card(&mut self, card: Option<(CardSpan, bool)>, cx: &mut Context<Self>) {
        if self.card != card {
            self.card = card;
            self.relayout(cx);
        }
    }

    fn source(&self, player: &Player, cx: &App) -> Area {
        let screen = self
            .stream
            .as_ref()
            .and_then(|(_, stream)| stream.read(cx).screen);
        source_size(&player.device.platform, screen)
    }

    fn area(&self) -> Area {
        let size = self.container.get().size;
        Area {
            width: size.width.into(),
            height: size.height.into(),
        }
    }

    fn relayout(&mut self, cx: &mut Context<Self>) {
        let area = self.area();
        let column = Column::now();
        let shown_card = self.card.filter(|(_, open)| *open).map(|(card, _)| card);
        let laid = self
            .shown(cx)
            .filter(|_| area.width > 0. && area.height > 0.)
            .map(|(_, player)| {
                let source = match &self.gesture {
                    Some(gesture) if gesture.edges.is_some() => gesture.source,
                    _ => self.source(player, cx),
                };
                let lay = |card| {
                    let (width, at) = (player.width, player.position);
                    canvas_layout(column, area, self.composer_height, width, at, source, card)
                };
                // A closed card has to know whether it would open under the player.
                let opened = self
                    .card
                    .map(|(card, open)| (card, if open { None } else { Some(lay(Some(card)).0) }));
                let laid = lay(shown_card);
                let covers = opened.and_then(|(card, frame)| {
                    let frame = frame.unwrap_or(laid.0);
                    let over = overlaps(frame.x, frame.width, card.left, card.right)
                        && frame.y < card.bottom;
                    over.then_some((frame.x, frame.x + frame.width, frame.y))
                });
                (laid, covers)
            });
        let (frame, insets, covers) = match laid {
            Some(((frame, insets), covers)) => (Some(frame), insets, covers),
            None if area.width > 0. => {
                let (left, width, _) = lane(column, area, shown_card);
                (None, lane_insets(area, left, width), None)
            }
            None => (None, ChatInsets::default(), None),
        };
        if self.frame != frame {
            self.frame = frame;
            cx.notify();
        }
        if self.insets != insets || self.covers_card != covers {
            self.insets = insets;
            self.covers_card = covers;
            cx.emit(InsetsChanged(insets, covers));
        }
    }

    fn begin(&mut self, event: &MouseDownEvent, edges: Option<Edges>, cx: &mut Context<Self>) {
        let (Some(frame), Some((_, player))) = (self.frame, self.shown(cx)) else {
            return;
        };
        self.gesture = Some(Gesture {
            from: event.position,
            frame,
            edges,
            source: self.source(player, cx),
            moved: false,
        });
        cx.stop_propagation();
        cx.notify();
    }

    /// `stepPreviewMiniPlayerGesture`.
    fn step(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let container = self.area();
        let Some(gesture) = self.gesture.as_mut() else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.finish(cx);
            return;
        }
        let dx = f32::from(event.position.x - gesture.from.x);
        let dy = f32::from(event.position.y - gesture.from.y);
        if !gesture.moved && dx.hypot(dy) < SLOP {
            return;
        }
        gesture.moved = true;
        let start = gesture.frame;
        let (position, width) = match gesture.edges {
            None => {
                let player = Area {
                    width: start.width,
                    height: start.height,
                };
                let to = clamp_position(
                    start.x + dx,
                    start.y + dy,
                    container,
                    player,
                    Obstacles::default(),
                    GAP,
                );
                (to, None)
            }
            Some(edges) => {
                let frame = resize(start, edges, dx, dy, gesture.source, container);
                ((frame.x, frame.y), Some(frame.width))
            }
        };
        self.place(position, width, cx);
    }

    fn place(&mut self, position: (f32, f32), width: Option<f32>, cx: &mut Context<Self>) {
        if let Some(thread) = self.session.read(cx).surface_thread_id()
            && let Some(player) = self.players.get_mut(&thread)
        {
            player.position = Some(position);
            player.width = width.or(player.width);
        }
        self.relayout(cx);
    }

    /// `finishGesture`: a resize whose source changed shape under it settles to the new shape.
    fn finish(&mut self, cx: &mut Context<Self>) {
        let Some(gesture) = self.gesture.take() else {
            return;
        };
        if let (Some(edges), Some(frame), Some((_, player))) =
            (gesture.edges, self.frame, self.shown(cx))
        {
            let (held, source) = (gesture.source, self.source(player, cx));
            if held.width * source.height != source.width * held.height {
                let settled = resize(frame, edges, 0., 0., source, self.area());
                self.place((settled.x, settled.y), Some(settled.width), cx);
            }
        }
        cx.notify();
    }

    fn touch(&mut self, phase: Phase, at: Point<Pixels>, cx: &mut Context<Self>) {
        let Some((_, stream)) = &self.stream else {
            return;
        };
        let stream = stream.read(cx);
        if phase == Phase::Begin && !stream.input_connected {
            return;
        }
        let Some((x, y)) = device_panel::screen_point(self.screen_bounds.get(), at) else {
            return;
        };
        self.touching = phase != Phase::End;
        stream.touch(phase, x, y);
        cx.notify();
    }

    fn open_in_panel(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.shown(cx).map(|(_, player)| player.device.id.clone()) else {
            return;
        };
        self.close(cx);
        self.right_panel
            .update(cx, |panel, cx| panel.open_device(id, cx));
    }

    fn screen(&self, player: &Player, radius: f32, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx).clone();
        let Some((_, stream)) = &self.stream else {
            return div().into_any_element();
        };
        let stream = stream.read(cx);
        let image = stream.image.clone();
        let target = stream.target.clone();
        let status = stream.status.clone();
        let connected = stream.input_connected;
        let input_detail = stream.input_detail.clone();
        let bounds = self.screen_bounds.clone();
        let host = self
            .right_panel
            .read(cx)
            .device
            .read(cx)
            .host_label(&player.device);
        let description = format!("{host} · {}", player.device.version);
        div()
            .id("device-float-screen")
            .track_focus(&self.focus)
            .absolute()
            .inset_0()
            .overflow_hidden()
            .rounded(px(radius))
            .bg(gpui_kit::black().opacity(0.9))
            .occlude()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if let Some((_, stream)) = &this.stream {
                    device_panel::send_keystroke(&stream.clone(), event, cx);
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus, cx);
                    this.touch(Phase::Begin, event.position, cx);
                }),
            )
            .child(
                canvas(
                    move |b, window, _| {
                        let scale = window.scale_factor();
                        target.set(
                            (f32::from(b.size.width) * scale).round() as u32,
                            (f32::from(b.size.height) * scale).round() as u32,
                        );
                        bounds.set(b);
                    },
                    move |b, (), window, _| {
                        if let Some(image) = image {
                            let corners = gpui_kit::Corners::all(px(radius));
                            let _ = window.paint_image(b, b, corners, image, 0, false);
                        }
                    },
                )
                .size_full(),
            )
            .when(status == Status::Streaming && !connected, |d| {
                d.child(device_panel::notice_pill(
                    device_panel::input_notice(input_detail.as_ref()),
                    &theme,
                ))
            })
            .when(status != Status::Streaming, |d| {
                let (message, error) = match &status {
                    Status::Failed(message) => (message.to_string(), true),
                    _ => (t("Connecting video…").to_owned(), false),
                };
                d.child(
                    div()
                        .absolute()
                        .inset_0()
                        .overflow_hidden()
                        .rounded(px(radius))
                        .child(
                            device_panel::loading_view(
                                &player.device.name,
                                &description,
                                true,
                                &message,
                                error,
                                error.then(|| {
                                    crate::settings::widgets::outline_button(
                                        "device-float-reconnect",
                                        None,
                                        t("Reconnect"),
                                        false,
                                        &theme,
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.stream = None;
                                        this.sync(cx);
                                    }))
                                    .into_any_element()
                                }),
                                &theme,
                            )
                            .rounded(px(radius)),
                        ),
                )
            })
            .into_any_element()
    }

    /// The drag dot at the player's corner, a pill of buttons while hovered.
    fn handle(&self, inset: f32, cx: &mut Context<Self>) -> AnyElement {
        let theme = theme(cx).clone();
        let open = self.pill || self.gesture.as_ref().is_some_and(|g| g.edges.is_none());
        let action = |id: &'static str, glyph: &'static str, label: &'static str| {
            let hover = theme.accent;
            div()
                .id(id)
                .flex()
                .items_center()
                .justify_center()
                .size(dp(24.))
                .rounded(dp(6.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .tip(label)
                .child(icon(glyph, dp(14.), theme.muted_foreground))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        };
        div()
            .id("device-float-handle")
            .absolute()
            .top(px(inset))
            .right(px(inset))
            .occlude()
            .cursor(if self.gesture.is_some() {
                CursorStyle::ClosedHand
            } else {
                CursorStyle::OpenHand
            })
            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                if this.pill != *hovered {
                    this.pill = *hovered;
                    cx.notify();
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _, cx| this.begin(event, None, cx)),
            )
            .map(|handle| {
                if open {
                    handle
                        .flex()
                        .h(dp(32.))
                        .items_center()
                        .gap(dp(2.))
                        .p(dp(2.))
                        .rounded(radius())
                        .border_1()
                        .border_color(theme.border.opacity(0.8))
                        .bg(theme.popover.opacity(0.92))
                        .shadow_lg()
                        .map(crate::ui::css_blur)
                        .child(
                            action("device-float-dock", "panel-right", t("Open in right panel"))
                                .on_click(cx.listener(|this, _, _, cx| this.open_in_panel(cx))),
                        )
                        .child(
                            action("device-float-close", "x", t("Close floating preview"))
                                .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                        )
                } else {
                    handle.size(dp(12.)).child(
                        div()
                            .absolute()
                            .top(px(-1.))
                            .right(px(-1.))
                            .size(dp(10.))
                            .rounded_full()
                            .border_1()
                            .border_color(theme.background.opacity(0.7))
                            .child(
                                div()
                                    .size_full()
                                    .rounded_full()
                                    .bg(theme.foreground.opacity(0.25)),
                            ),
                    )
                }
            })
            .into_any_element()
    }
}

/// The eight resize handles: edge strips 8px wide and 16px corners, straddling the frame.
const HANDLES: [(Edges, CursorStyle); 8] = [
    ((0, -1), CursorStyle::ResizeUpDown),
    ((0, 1), CursorStyle::ResizeUpDown),
    ((-1, 0), CursorStyle::ResizeLeftRight),
    ((1, 0), CursorStyle::ResizeLeftRight),
    ((-1, -1), CursorStyle::ResizeUpLeftDownRight),
    ((1, -1), CursorStyle::ResizeUpRightDownLeft),
    ((-1, 1), CursorStyle::ResizeUpRightDownLeft),
    ((1, 1), CursorStyle::ResizeUpLeftDownRight),
];

impl Render for DeviceFloat {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let measured = self.container.clone();
        let columns = self.column.clone();
        let entity = cx.entity().downgrade();
        let dragging = self.gesture.is_some() || self.touching;
        let listener = entity.clone();
        let root = div().absolute().inset_0().child(
            canvas(
                move |b, window, cx| {
                    let resized = measured.replace(b).size != b.size;
                    let column = Column::now();
                    if resized || columns.replace(column) != column {
                        let entity = entity.clone();
                        window.defer(cx, move |_, cx| {
                            let _ = entity.update(cx, DeviceFloat::relayout);
                        });
                    }
                },
                // Window-wide, as pointer capture is: a drag may leave the player.
                move |_, (), window, _| {
                    if !dragging {
                        return;
                    }
                    let entity = listener.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                        if phase.capture() {
                            let _ = entity.update(cx, |this, cx| {
                                if this.touching {
                                    this.touch(Phase::Move, event.position, cx);
                                }
                                this.step(event, cx);
                            });
                        }
                    });
                    let entity = listener.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _, cx| {
                        if phase.capture() && event.button == MouseButton::Left {
                            let _ = entity.update(cx, |this, cx| {
                                if this.touching {
                                    this.touch(Phase::End, event.position, cx);
                                }
                                this.finish(cx);
                            });
                        }
                    });
                },
            )
            .absolute()
            .size_full(),
        );
        let (Some(frame), Some((_, player))) = (self.frame, self.shown(cx)) else {
            return root.into_any_element();
        };
        let radius = corner_radius(&player.device.platform, &frame);
        let inset = (radius * 0.55).round().max(8.);
        let screen = self.screen(player, radius, cx);
        let mut section = div()
            .absolute()
            .left(px(frame.x))
            .top(px(frame.y))
            .w(px(frame.width))
            .h(px(frame.height))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(radius))
                    .bg(theme.muted)
                    .shadow(vec![crate::ui::css_shadow(
                        gpui_kit::black().opacity(0.35),
                        25.,
                        50.,
                        -12.,
                    )]),
            )
            .child(screen)
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded(px(radius))
                    .border_1()
                    .border_color(theme.border.opacity(0.8)),
            );
        for (index, (edges, cursor)) in HANDLES.into_iter().enumerate() {
            let (h, v) = edges;
            let reach = if h != 0 && v != 0 { 8. } else { 4. };
            section = section.child(
                div()
                    .id(("device-float-resize", index))
                    .absolute()
                    .when(h == 0, |d| d.left_0().right_0())
                    .when(v == 0, |d| d.top_0().bottom_0())
                    .when(h != 0, |d| d.w(px(reach * 2.)))
                    .when(v != 0, |d| d.h(px(reach * 2.)))
                    .when(h < 0, |d| d.left(px(-reach)))
                    .when(h > 0, |d| d.right(px(-reach)))
                    .when(v < 0, |d| d.top(px(-reach)))
                    .when(v > 0, |d| d.bottom(px(-reach)))
                    .cursor(cursor)
                    .occlude()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                            this.begin(event, Some(edges), cx);
                        }),
                    ),
            );
        }
        root.child(section.child(self.handle(inset, cx)))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLUMN: Column = Column {
        padding: 48.,
        max: 736.,
        min: 640.,
    };

    const PORTRAIT: Area = Area {
        width: 1080.,
        height: 2400.,
    };

    #[test]
    fn a_new_player_takes_the_corner_beside_the_chat() {
        let wide = Area {
            width: 1400.,
            height: 800.,
        };
        let (frame, insets) = canvas_layout(COLUMN, wide, 150., None, None, PORTRAIT, None);
        assert_eq!((frame.width, frame.height), (144., 320.));
        assert_eq!((frame.x, frame.y), (1244., 468.));
        assert_eq!(insets, ChatInsets::default());
        // Narrower, the chat gives way instead of being covered.
        let (frame, insets) = canvas_layout(
            COLUMN,
            Area {
                width: 960.,
                height: 800.,
            },
            150.,
            None,
            None,
            PORTRAIT,
            None,
        );
        assert_eq!(frame.x, 804.);
        assert!(insets.end > 0. && insets.bottom == 0.);
        assert!(960. - insets.end - COLUMN.padding <= frame.x);
        // Too narrow for both, it sits above the composer over the chat.
        let (frame, insets) = canvas_layout(
            COLUMN,
            Area {
                width: 700.,
                height: 800.,
            },
            150.,
            None,
            None,
            PORTRAIT,
            None,
        );
        assert!(frame.y + frame.height <= 650.);
        assert!(insets.bottom > 150.);
    }

    #[test]
    fn the_chat_and_the_player_make_room_for_the_details_card() {
        let container = Area {
            width: 1180.,
            height: 800.,
        };
        let card = CardSpan {
            left: 888.,
            right: 1168.,
            bottom: 300.,
        };
        let (left, width, right) = lane(COLUMN, container, Some(card));
        assert_eq!((left, width, right), (120., 736., 856.));
        // The default corner is under the card, so the player keeps it.
        let (frame, _) = canvas_layout(COLUMN, container, 150., None, None, PORTRAIT, Some(card));
        assert!(frame.y >= card.bottom + GAP);
        // A card too tall for that pushes the player beside it.
        let tall = CardSpan {
            bottom: 700.,
            ..card
        };
        let (frame, _) = canvas_layout(COLUMN, container, 150., None, None, PORTRAIT, Some(tall));
        assert_eq!(frame.x + frame.width, card.left - GAP);
    }

    #[test]
    fn a_corner_resize_keeps_the_shape_and_the_opposite_corner() {
        let container = Area {
            width: 1400.,
            height: 900.,
        };
        let start = Frame {
            x: 600.,
            y: 300.,
            width: 144.,
            height: 320.,
        };
        let grown = resize(start, (-1, -1), -40., -90., PORTRAIT, container);
        assert!(grown.width > start.width);
        assert_eq!(grown.x + grown.width, 744.);
        assert_eq!(grown.y + grown.height, 620.);
        let shrunk = resize(start, (1, 1), -500., -500., PORTRAIT, container);
        assert_eq!(shrunk.height, MIN_HEIGHT);
    }
}
