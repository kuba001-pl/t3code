//! `EnvironmentsMap`: the machines as a diagram, the route each is reached over, and the links
//! they hold to each other. [`super::fleet`] decides what is drawn where; this draws it.

use std::collections::{BTreeSet, HashSet};
use std::time::{Duration, Instant};

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Bounds, Context, CursorStyle, Div, FocusHandle, FontWeight, Hsla,
    InteractiveElement, IntoElement, KeyDownEvent, LineCap, MouseButton, MouseDownEvent,
    MouseMoveEvent, ParentElement, PathBuilder, PathStyle, Pixels, ScrollEvent, SharedString,
    Stateful, StatefulInteractiveElement, StrokeOptions, Styled, Window, div, point, px,
};
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{ConnectionStatus, FailureReason};

use super::fleet::{
    CLIENT, EdgeKind, FoldGroup, Graph, Layout, LinkAction, Linking, MachineInput, NodeKind,
    OfferPath, Outgoing, Path, Point, Rect, RouteState, Spot, Step, Wire, fit_padding, node_id,
};
use super::{environments_details, environments_stack, links};
use crate::environments::RouteKind;
use crate::i18n::t;
use crate::menu;
use crate::peer_links::{Access, Health};
use crate::session::machine::Machine;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

const FIND: &str = "environments-map-search";
const MENU: &str = "environments-map-several";
const HELP: &str = "environments-map-help";
const GLIDE: Duration = Duration::from_millis(200);

/// The map's scale and offset, in canvas pixels (`FleetViewTransform`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct View {
    pub scale: f32,
    x: f32,
    y: f32,
}

/// A view that is not the fit: set by hand, or kept in place while a stack opened or closed.
#[derive(Clone, Debug, PartialEq)]
struct Held {
    /// The shape of the map it was set on: another shape fits itself.
    shape: String,
    view: View,
    height: f32,
    /// What closing the stack again returns to, while nothing else has moved the view since: the
    /// shape before, and the view held on it.
    undo: Option<(String, Option<Box<Held>>)>,
}

/// Where the map is drawn now, and where it is going while it glides.
struct Shown {
    view: View,
    height: f32,
    target: View,
    target_height: f32,
    gliding: bool,
}

impl View {
    fn to_scene(self, (x, y): Point) -> Point {
        ((x - self.x) / self.scale, (y - self.y) / self.scale)
    }
}

/// A press being dragged: a pan from the view it started at, a box around machines to tick, or a
/// line from a machine's link handle.
#[derive(Clone)]
enum Gesture {
    Pan(View),
    Box,
    Link(String),
}

#[derive(Clone)]
struct Drag {
    gesture: Gesture,
    from: Point,
    at: Point,
    /// Past the web's 4 px of slop.
    moved: bool,
}

/// What the map remembers between frames.
#[derive(Default)]
pub struct State {
    /// The canvas as last drawn.
    origin: Point,
    width: f32,
    held: Option<Held>,
    /// The view and height being eased away from.
    glide: Option<(View, f32, Instant)>,
    /// The stacks opened, by id.
    expanded: HashSet<String>,
    /// The stack last opened or closed: what it adds fades in while the view makes room.
    toggled: Option<(String, Instant)>,
    drag: Option<Drag>,
    /// The node, link or stack under the pointer, by id; ids of the three never meet.
    hover: Option<String>,
    pub selection: Option<String>,
    /// Machines ticked for linking several at once.
    ticked: BTreeSet<String>,
    /// The machine a search landed on inside the selected stack.
    pub(super) found: Option<String>,
    pub(super) members: gpui_kit::UniformListScrollHandle,
    /// The machine or stack the arrow keys are on.
    pub(super) roving: Option<String>,
    pub(super) focus: Option<FocusHandle>,
    /// A drop that cannot be linked in one go: the source and the machines, by id.
    dropped: Option<(String, Vec<String>)>,
}

/// How a machine is doing (`EnvironmentConnectionPhase`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Phase {
    Off,
    Connected,
    Connecting,
    Reconnecting,
    Refused,
    Unsupported,
    Failed,
    Closed,
}

pub(super) fn phase(machine: &Machine) -> Phase {
    let refused = |reason| {
        matches!(
            reason,
            FailureReason::Authentication | FailureReason::Permission
        )
    };
    match &machine.status {
        ConnectionStatus::Blocked(error) if error.reason == FailureReason::Unsupported => {
            Phase::Unsupported
        }
        _ if !machine.saved.enabled => Phase::Off,
        ConnectionStatus::Connected { .. } => Phase::Connected,
        ConnectionStatus::Connecting => Phase::Connecting,
        ConnectionStatus::Reconnecting { .. } => Phase::Reconnecting,
        ConnectionStatus::Blocked(error) if refused(error.reason) => Phase::Refused,
        ConnectionStatus::Blocked(_) => Phase::Failed,
        ConnectionStatus::Closed => Phase::Closed,
    }
}

fn route_state(machine: &Machine, url: &str) -> RouteState {
    match phase(machine) {
        Phase::Connected if machine.is_refused(url) => RouteState::Refused,
        Phase::Connected => {
            let used = machine.route_in_use();
            if used.is_some_and(|used| crate::environments::same_address(used.as_str(), url)) {
                RouteState::InUse
            } else {
                RouteState::Standby
            }
        }
        Phase::Connecting => RouteState::Trying,
        Phase::Refused => RouteState::Refused,
        Phase::Off | Phase::Unsupported | Phase::Closed => RouteState::Idle,
        Phase::Reconnecting | Phase::Failed => RouteState::Down,
    }
}

/// `useFleetGraph`: the primary machine last, as the web's catalog lists it.
pub(super) fn graph(view: &SettingsView, cx: &gpui_kit::App) -> Graph {
    let host = view.host.read(cx);
    let primary = host.primary().key;
    let mut machines: Vec<&Machine> = host.machines.iter().map(AsRef::as_ref).collect();
    machines.sort_by_key(|machine| machine.key == primary);
    let inputs = machines.into_iter().map(|machine| {
        let outgoing = links::outgoing(view, machine);
        let manages_access = links::manages_access(machine);
        let linking = if !machine.is_connected() {
            Linking::Disconnected
        } else if !machine.offers_linked_environments() {
            Linking::Off
        } else if manages_access {
            Linking::Ready
        } else {
            Linking::Forbidden
        };
        // One still dialling keeps its card: it is about to change, and the user is watching it.
        let fold = match phase(machine) {
            Phase::Unsupported => Some(FoldGroup::Update),
            Phase::Off => Some(FoldGroup::Off),
            Phase::Closed | Phase::Failed | Phase::Refused => Some(FoldGroup::Offline),
            Phase::Connected | Phase::Connecting | Phase::Reconnecting => None,
        };
        let routes = machine.saved.routes.iter();
        MachineInput {
            environment_id: links::id_of(machine),
            label: machine.saved.label.clone(),
            routes: routes
                .map(|route| (route.url.clone(), route_state(machine, &route.url)))
                .collect(),
            outgoing,
            linking,
            manages_access,
            mintable: manages_access && !links::reachable_urls(machine).is_empty(),
            fold,
        }
    });
    Graph::new(t("This device"), inputs.collect(), crate::time::now_ms()).fold(&view.map.expanded)
}

pub(super) fn machine_of<'a>(
    view: &SettingsView,
    id: &str,
    cx: &'a gpui_kit::App,
) -> Option<&'a Machine> {
    (view.host.read(cx).machines.iter())
        .find(|machine| node_id(&links::id_of(machine)) == id)
        .map(AsRef::as_ref)
}

pub(super) fn machine_key(view: &SettingsView, id: &str, cx: &gpui_kit::App) -> Option<ServerKey> {
    machine_of(view, id, cx).map(|machine| machine.key)
}

/// `routeKindLabel`, with "Tailscale HTTPS" told apart.
fn route_label(url: &str) -> String {
    match RouteKind::of(url) {
        RouteKind::Loopback => t("This device").into(),
        _ => crate::environments::route_label(url),
    }
}

/// `environmentStatusText`: a state short enough for a card.
fn status_text(machine: &Machine, outgoing: &Outgoing) -> String {
    match phase(machine) {
        Phase::Off => crate::i18n::meaning(0x61f6_d6b3_d547_0ca7, "Off").into(),
        Phase::Refused => t("Sign-in refused").into(),
        Phase::Connecting => t("Connecting…").into(),
        Phase::Reconnecting => t("Reconnecting…").into(),
        Phase::Unsupported => t("Client not supported").into(),
        Phase::Failed => t("Connection failed").into(),
        Phase::Closed => t("Not connected").into(),
        Phase::Connected => match outgoing {
            Outgoing::Loading => t("Loading links…").into(),
            Outgoing::Failed(_) => t("Links could not be loaded").into(),
            Outgoing::Off => t("Linked environments is off").into(),
            Outgoing::Unknown => t("Links not readable from here").into(),
            Outgoing::Loaded(links) => tr!("{count} links out", count = links.len()),
        },
    }
}

fn status_color(phase: Phase, theme: &Theme) -> Hsla {
    match phase {
        Phase::Connected => crate::device_setup::success(),
        Phase::Connecting | Phase::Reconnecting => theme.warning,
        Phase::Failed | Phase::Refused => theme.destructive,
        Phase::Off | Phase::Unsupported | Phase::Closed => theme.muted_foreground.opacity(0.4),
    }
}

/// `ROUTE_STYLES`: a wire's colour, width and dashes.
fn route_style(state: RouteState, theme: &Theme) -> (Hsla, f32, &'static [f32]) {
    let muted = |factor| widgets::fade(theme.muted_foreground, factor);
    match state {
        RouteState::InUse => (crate::device_setup::success(), 1.75, &[]),
        RouteState::Standby => (muted(0.6), 1., &[]),
        RouteState::Trying => (theme.warning, 1., &[1., 4.]),
        RouteState::Down => (muted(0.6), 1., &[4., 4.]),
        RouteState::Idle => (muted(0.4), 1., &[4., 4.]),
        RouteState::Refused => (widgets::fade(theme.destructive, 0.8), 1., &[4., 4.]),
    }
}

/// `ACCESS_STROKE_WIDTHS` and `ACCESS_STROKE_OPACITIES`: a link's line gets heavier and darker
/// with the access it grants.
fn access_stroke(access: Access) -> (f32, f32) {
    match access {
        Access::ReadOnly => (1.25, 0.4),
        Access::ApprovalRequired => (1.75, 0.5),
        Access::AutoAcceptEdits => (2.25, 0.62),
        Access::Auto => (2.75, 0.76),
        Access::Full => (3.5, 0.9),
    }
}

fn health_dash(health: &Health) -> &'static [f32] {
    match health {
        Health::Expired => &[1., 5.],
        Health::Failing(_) => &[8., 3., 1., 3.],
        Health::Unreachable(_) => &[5., 4.],
        Health::Reachable { .. } => &[],
    }
}

/// One line of the scene, or a filled arrowhead when it has no width.
struct Stroke {
    path: Path,
    width: Option<f32>,
    dash: &'static [f32],
    color: Hsla,
}

fn arrowhead((x, y): Point, (length, half): (f32, f32), color: Hsla) -> Stroke {
    Stroke {
        path: Path {
            start: (x - length, y - half),
            steps: vec![
                Step::Line((x, y)),
                Step::Line((x - length, y + half)),
                Step::Line((x - length, y - half)),
            ],
        },
        width: None,
        dash: &[],
        color,
    }
}

impl Stroke {
    fn paint(&self, view: View, origin: gpui_kit::Point<Pixels>, window: &mut Window) {
        let at = |(x, y): Point| {
            point(
                origin.x + px(x * view.scale + view.x),
                origin.y + px(y * view.scale + view.y),
            )
        };
        let mut builder = match self.width {
            None => PathBuilder::fill(),
            Some(width) => PathBuilder::default().with_style(PathStyle::Stroke(StrokeOptions {
                line_width: width * view.scale,
                line_cap: LineCap::Round,
                ..StrokeOptions::default()
            })),
        };
        if !self.dash.is_empty() {
            let dash: Vec<Pixels> = (self.dash.iter()).map(|run| px(run * view.scale)).collect();
            builder = builder.dash_array(&dash);
        }
        builder.move_to(at(self.path.start));
        for step in &self.path.steps {
            match *step {
                Step::Line(to) => builder.line_to(at(to)),
                Step::Quad(control, to) => builder.curve_to(at(to), at(control)),
                Step::Cubic(c1, c2, to) => builder.cubic_bezier_to(at(to), at(c1), at(c2)),
            }
        }
        if let Ok(path) = builder.build() {
            window.paint_path(path, self.color);
        }
    }
}

/// The map as one frame draws it.
pub(super) struct Scene<'a> {
    pub graph: &'a Graph,
    pub layout: &'a Layout,
    pub view: View,
    /// The nodes and edges in focus; everything is while this is unset.
    lit: Option<(HashSet<usize>, HashSet<usize>)>,
    matches: Option<HashSet<usize>>,
    /// Where the line being dragged from a handle starts, and what is under the pointer.
    pub linking: Option<(usize, Option<Spot>)>,
    /// The stack just opened or closed, and how far its fade is.
    pub fading: Option<(usize, f32)>,
    pub theme: &'a Theme,
}

impl Scene<'_> {
    pub fn n(&self, value: f32) -> Pixels {
        px(value * self.view.scale)
    }

    pub fn place(&self, rect: Rect) -> Div {
        div()
            .absolute()
            .left(px(rect.x * self.view.scale + self.view.x))
            .top(px(rect.y * self.view.scale + self.view.y))
            .w(self.n(rect.width))
            .h(self.n(rect.height))
    }

    fn edge_lit(&self, edge: usize) -> bool {
        (self.lit.as_ref()).is_none_or(|(_, edges)| edges.contains(&edge))
    }

    fn node_dimmed(&self, node: usize, ticked: &BTreeSet<String>) -> bool {
        if let Some((source, _)) = self.linking {
            return node != source
                && (self
                    .graph
                    .link_action(ticked, source, Some(Spot::Node(node))))
                .is_none();
        }
        let unlit = (self.lit.as_ref()).is_some_and(|(nodes, _)| !nodes.contains(&node));
        unlit || (self.matches.as_ref()).is_some_and(|found| !found.contains(&node))
    }

    /// By the links it stands for: a host and a member can both be lit through other links.
    fn stack_lit(&self, stack: usize) -> bool {
        let edges = &self.graph.stacks[stack].edges;
        (self.lit.as_ref()).is_none_or(|(_, lit)| edges.iter().any(|edge| lit.contains(edge)))
    }

    pub fn stack_dimmed(&self, stack: usize) -> bool {
        let members = &self.graph.stacks[stack].members;
        let missed = (self.matches.as_ref())
            .is_some_and(|found| !members.iter().any(|member| found.contains(member)));
        self.linking.is_none() && (missed || !self.stack_lit(stack))
    }

    /// How far a machine of a stack just opened has faded in.
    fn appeared(&self, node: usize) -> f32 {
        match self.fading {
            Some((stack, shown)) if self.graph.stacks[stack].members.contains(&node) => shown,
            _ => 1.,
        }
    }

    /// The lines stacks draw for all their machines.
    fn stack_strokes(&self) -> Vec<Stroke> {
        let mut strokes = Vec::new();
        for (index, place) in self.layout.stacks.iter().enumerate() {
            let on_path = self.stack_lit(index);
            for line in &place.lines {
                let Some((source, access)) = line.source else {
                    // One wire for all the routes of a folded group, none in use.
                    let (color, width, dash) = route_style(RouteState::Idle, self.theme);
                    let faded = if on_path { 1. } else { 0.25 };
                    strokes.push(Stroke {
                        path: line.path.clone(),
                        width: Some(width),
                        dash,
                        color: widgets::fade(color, faded),
                    });
                    continue;
                };
                let mine =
                    (self.lit.as_ref()).is_none_or(|(nodes, _)| nodes.contains(&source)) && on_path;
                let (width, quiet) = access_stroke(access);
                let opacity = match (&self.lit, mine) {
                    (None, _) => quiet,
                    (Some(_), true) => 1.,
                    (Some(_), false) => quiet * 0.25,
                };
                let color = widgets::fade(self.theme.foreground, opacity);
                strokes.push(Stroke {
                    path: line.path.clone(),
                    width: Some(width),
                    dash: &[],
                    color,
                });
                let tip = match line.path.steps.last() {
                    Some(Step::Line(at) | Step::Quad(_, at) | Step::Cubic(_, _, at)) => *at,
                    None => line.path.start,
                };
                strokes.push(arrowhead((tip.0 + 6., tip.1), (8., 4.5), color));
            }
        }
        strokes
    }

    /// Routes, then links, with those in focus over the ones that are not.
    fn strokes(&self, selection: Option<&str>) -> Vec<Stroke> {
        let theme = self.theme;
        let stacks = self.stack_strokes().into_iter().map(|stroke| (2, stroke));
        let mut strokes: Vec<(u8, Stroke)> = stacks.collect();
        for (index, edge) in self.graph.edges.iter().enumerate() {
            let lit = self.edge_lit(index);
            let fade = if lit { 1. } else { 0.25 };
            let on_top = u8::from(lit && self.lit.is_some());
            match (&edge.kind, &self.layout.wires[index]) {
                (EdgeKind::Route { state, .. }, Some(Wire::Route { path, .. })) => {
                    let (color, width, dash) = route_style(*state, theme);
                    strokes.push((
                        on_top,
                        Stroke {
                            path: path.clone(),
                            width: Some(width),
                            dash,
                            color: widgets::fade(color, fade),
                        },
                    ));
                }
                (
                    EdgeKind::Link { link, health },
                    Some(Wire::Link {
                        path,
                        tip,
                        back_tip,
                        ..
                    }),
                ) => {
                    let selected = selection == Some(edge.id.as_str());
                    let (width, quiet) = access_stroke(link.access);
                    let opacity = if lit && (selected || self.lit.is_some()) {
                        1.
                    } else {
                        quiet * fade
                    };
                    let ink = |health: &Health| {
                        let color = if selected {
                            theme.primary
                        } else if health.needs_attention() {
                            health_tone(health, theme)
                        } else {
                            theme.foreground
                        };
                        widgets::fade(color, opacity)
                    };
                    let back = self.graph.reverse.get(&index).and_then(|back| {
                        match &self.graph.edges[*back].kind {
                            EdgeKind::Link { health, .. } => Some(health),
                            EdgeKind::Route { .. } => None,
                        }
                    });
                    let mut line = |path: Path, health: &Health, tip: Point| {
                        let color = ink(health);
                        strokes.push((
                            3 + on_top,
                            Stroke {
                                path,
                                width: Some(width + if selected { 1. } else { 0. }),
                                dash: health_dash(health),
                                color,
                            },
                        ));
                        strokes.push((3 + on_top, arrowhead(tip, (7., 4.), color)));
                    };
                    match (back, back_tip, path.halves()) {
                        // Each half leads into the machine its own link reaches, so a direction
                        // in trouble shows at its own end.
                        (Some(back), Some(back_tip), Some((first, second))) => {
                            line(second, health, *tip);
                            line(first, back, *back_tip);
                        }
                        _ => line(path.clone(), health, *tip),
                    }
                }
                _ => {}
            }
        }
        strokes.sort_by_key(|(layer, _)| *layer);
        strokes.into_iter().map(|(_, stroke)| stroke).collect()
    }

    /// The drawn link nearest the point, within its 14 px of reach.
    fn link_at(&self, at: Point) -> Option<usize> {
        let distance = |(index, _)| match &self.layout.wires[index] {
            Some(Wire::Link { path, .. }) => Some((index, path.distance(at))),
            _ => None,
        };
        (self.graph.links().filter_map(distance))
            .filter(|(_, distance)| *distance <= 7.)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(index, _)| index)
    }
}

/// `healthTone`.
pub(super) fn health_tone(health: &Health, theme: &Theme) -> Hsla {
    match health {
        Health::Expired | Health::Failing(_) => theme.destructive,
        Health::Unreachable(_) => theme.muted_foreground,
        Health::Reachable {
            expires_in_days: Some(_),
        } => theme.warning,
        Health::Reachable { .. } => theme.foreground.opacity(0.7),
    }
}

/// `HealthGlyph`.
pub(super) fn health_glyph(health: &Health, scale: f32, theme: &Theme) -> AnyElement {
    let tone = health_tone(health, theme);
    let dot = div().flex_none().size(px(8. * scale)).rounded_full();
    match health {
        Health::Expired => icon("x", px(12. * scale), tone).into_any_element(),
        Health::Failing(_) => icon("triangle-alert", px(12. * scale), tone).into_any_element(),
        Health::Unreachable(_) => dot
            .border_1()
            .border_color(theme.muted_foreground)
            .into_any_element(),
        Health::Reachable {
            expires_in_days: Some(_),
        } => icon("clock-alert", px(12. * scale), tone).into_any_element(),
        Health::Reachable { .. } => dot.bg(crate::device_setup::success()).into_any_element(),
    }
}

/// `AccessMeter`: five rising bars, filled up to the access a link grants.
pub(super) fn access_meter(access: Access, scale: f32, ink: Hsla) -> Div {
    let n = move |value: f32| px(value * scale);
    let bars = Access::ALL.into_iter().zip([4., 6., 8., 10., 12.]);
    div()
        .flex()
        .flex_none()
        .items_end()
        .gap(n(1.))
        .h(n(12.))
        .children(bars.map(move |(step, height)| {
            let filled = if step <= access { 1. } else { 0.22 };
            div()
                .w(n(3.))
                .h(n(height))
                .rounded(n(0.75))
                .bg(widgets::fade(ink, filled))
        }))
}

pub(super) fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let graph = graph(view, cx);
    // A machine or link that left the map leaves the selection with it.
    let known =
        |id: &String| graph.spot(id).is_some() || graph.edges.iter().any(|edge| edge.id == *id);
    view.map.selection = view.map.selection.take().filter(known);
    view.map.ticked.retain(|id| graph.node(id).is_some());
    let query = (view.inputs.get(FIND))
        .map(|input| input.read(cx).value().to_string())
        .unwrap_or_default();
    let found = graph.search(&query);
    let searching = !query.trim().is_empty();
    let toolbar = toolbar(
        view,
        &graph,
        searching.then_some(found.len()),
        theme,
        window,
        cx,
    );
    let notice = dropped_notice(view, &graph, theme, cx);
    let matches = searching.then(|| found.into_iter().collect());
    let canvas = canvas(view, &graph, matches, theme, window, cx);
    vec![
        div()
            .flex()
            .flex_col()
            .child(toolbar)
            .children(notice)
            .child(canvas)
            .child(footer(view, &graph, theme, cx))
            .child(environments_details::render(
                view, &graph, theme, window, cx,
            ))
            .into_any_element(),
    ]
}

fn toolbar(
    view: &mut SettingsView,
    graph: &Graph,
    found: Option<usize>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Div {
    let fresh = !view.inputs.contains_key(FIND);
    let input = view.bare_text_field(FIND, "", t("Find a machine"), window, cx, |_, _, _| {});
    if fresh && let Some(state) = view.inputs.get(FIND).cloned() {
        use gpui_kit::component::input::InputEvent;
        view.field_subscriptions.push(cx.subscribe_in(
            &state,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    go_to_first(this, window, cx);
                }
            },
        ));
    }
    let focused = (view.inputs.get(FIND)).is_some_and(|input| {
        gpui_kit::Focusable::focus_handle(input.read(cx), cx).is_focused(window)
    });
    let field = widgets::field(theme, Some(192.))
        .gap_1()
        .child(icon(
            "search",
            px(16.),
            widgets::fade(theme.muted_foreground, 0.8),
        ))
        .child(div().flex_1().min_w_0().child(input));
    let field = if focused {
        widgets::focus_ring(field, theme)
    } else {
        field
    };
    let count = found.map(|count| match count {
        0 => t("No machine by that name").to_owned(),
        count => tr!("{count} matches", count),
    });
    let ticked = view.map.ticked.len();
    div()
        .flex()
        .items_center()
        .gap_3()
        .h(px(41.))
        .px_3()
        .bg(widgets::fade(theme.background, 0.5))
        .border_b_1()
        .border_color(widgets::fade(theme.border, 0.6))
        .child(
            field.on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let input = this.inputs.get(FIND).cloned();
                if event.keystroke.key == "escape"
                    && let Some(input) = input
                    && !input.read(cx).value().is_empty()
                {
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                    cx.stop_propagation();
                    cx.notify();
                }
            })),
        )
        .children(count.map(|count| {
            div()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child(count)
        }))
        .child(
            div()
                .ml_auto()
                .flex()
                .items_center()
                .gap_2()
                .children((ticked > 0).then(|| {
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.))
                        .text_color(theme.foreground)
                        .child(tr!("{count} selected", count = ticked))
                        .child(
                            widgets::ghost_button(
                                "environments-map-clear",
                                None,
                                Some(crate::i18n::meaning(0x9e50_76c1_053a_b874, "Clear").into()),
                                24.,
                                theme,
                            )
                            .text_color(theme.muted_foreground)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.map.ticked.clear();
                                cx.notify();
                            })),
                        )
                }))
                .children(link_several(view, graph, theme, cx))
                .child(help(view, graph, theme, cx)),
        )
}

fn is_ready(graph: &Graph, node: usize) -> bool {
    matches!(
        graph.nodes[node].kind,
        NodeKind::Machine {
            linking: Linking::Ready,
            ..
        }
    )
}

const SELECT_SEVERAL: &str = "Shift-click or Shift-drag to select several";

/// "Link several…" from the selected machine, a lone one, or one picked from a menu.
fn link_several(
    view: &SettingsView,
    graph: &Graph,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<Div> {
    let sources: Vec<usize> = (1..graph.nodes.len())
        .filter(|node| is_ready(graph, *node))
        .collect();
    let picked = |node: &&usize| view.map.selection.as_ref() == Some(&graph.nodes[**node].id);
    let source = match sources.as_slice() {
        [] => return None,
        [only] => Some(*only),
        several => several.iter().find(picked).copied(),
    };
    let source = source.map(|source| graph.nodes[source].id.clone());
    let button = widgets::outline_button(MENU, None, t("Link several…"), true, theme)
        .tip(t(SELECT_SEVERAL))
        .on_click(cx.listener(move |this, _, _, cx| match &source {
            Some(source) => open_several(this, source, cx),
            None => this.toggle_menu(MENU, cx),
        }));
    let open = view.open_menu.as_ref().is_some_and(|open| open == MENU);
    let popup = open.then(|| {
        let rows = sources.iter().map(|source| {
            let node = &graph.nodes[*source];
            let id = node.id.clone();
            menu::row(SharedString::from(format!("from-{id}")), theme)
                .child(menu::Name(tr!("From {branch}", branch = node.label).into()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_menu = None;
                    open_several(this, &id, cx);
                }))
        });
        popup(rows.collect(), theme, cx)
    });
    Some(div().relative().child(button).children(popup))
}

fn popup(rows: Vec<Stateful<Div>>, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    gpui_kit::deferred(
        div().absolute().top(px(28.)).right_0().child(
            menu::surface(theme)
                .id("environments-map-popup")
                .whitespace_nowrap()
                .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                .children(rows),
        ),
    )
    .with_priority(1)
    .into_any_element()
}

fn help(view: &SettingsView, graph: &Graph, theme: &Theme, cx: &mut Context<SettingsView>) -> Div {
    let button = widgets::ghost_button(HELP, None, None, 24., theme)
        .child(icon(
            "circle-question-mark",
            px(14.),
            theme.muted_foreground,
        ))
        .tip(t("How to use the map"))
        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(HELP, cx)));
    let open = view.open_menu.as_ref().is_some_and(|open| open == HELP);
    let can_link = (1..graph.nodes.len()).any(|node| is_ready(graph, node));
    let popup = open.then(|| {
        let mut lines = vec![t("Select a machine to manage it.")];
        if can_link {
            lines.extend([
                t("Drag a plus onto a machine to link them."),
                t(SELECT_SEVERAL),
            ]);
        }
        lines.push(t("A link reaches one machine and stops there."));
        let line = |text: &'static str| {
            div()
                .flex()
                .items_start()
                .gap_2()
                .child(
                    div()
                        .flex_none()
                        .mt(px(6.))
                        .size(px(4.))
                        .rounded_full()
                        .bg(theme.muted_foreground),
                )
                .child(div().min_w_0().child(text))
        };
        let card = crate::ui::popup(theme)
            .id("environments-map-help-popup")
            .w(px(256.))
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .text_xs()
            .line_height(px(16.))
            .text_color(theme.muted_foreground)
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
            .children(lines.into_iter().map(line));
        gpui_kit::deferred(div().absolute().top(px(28.)).right_0().child(card)).with_priority(1)
    });
    div().relative().child(button).children(popup)
}

/// `CodeOnlyNotice`: why a drop cannot be linked in one go, with what works instead.
fn dropped_notice(
    view: &SettingsView,
    graph: &Graph,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Option<Div> {
    const PICK: &str = "environments-map-code";
    let (source, machines) = view.map.dropped.clone()?;
    let machines: Vec<usize> = machines.iter().filter_map(|id| graph.node(id)).collect();
    if machines.is_empty() || graph.node(&source).is_none() {
        return None;
    }
    let open = view.open_menu.as_ref().is_some_and(|open| open == PICK);
    let popup = open.then(|| {
        let rows = machines.iter().map(|machine| {
            let node = &graph.nodes[*machine];
            let (source, target) = (source.clone(), node.id.clone());
            menu::row(SharedString::from(format!("code-{target}")), theme)
                .child(menu::Name(node.label.clone().into()))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.open_menu = None;
                    this.map.dropped = None;
                    link_one(this, &source, &target, cx);
                }))
        });
        popup(rows.collect(), theme, cx)
    });
    Some(
        div()
            .flex()
            .items_center()
            .gap_3()
            .px_3()
            .py_2()
            .bg(widgets::fade(theme.background, 0.5))
            .border_b_1()
            .border_color(widgets::fade(theme.border, 0.6))
            .text_xs()
            .line_height(px(16.))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(theme.muted_foreground)
                    .child(needs_code(machines.len())),
            )
            .child(
                div()
                    .relative()
                    .child(
                        widgets::outline_button(
                            PICK,
                            None,
                            t("Link one with a code…"),
                            true,
                            theme,
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_menu(PICK, cx))),
                    )
                    .children(popup),
            )
            .child(
                widgets::ghost_button("environments-map-dismiss", Some("x"), None, 24., theme)
                    .tip(crate::i18n::meaning(0xa9c0_09dd_c444_e832, "Dismiss"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.map.dropped = None;
                        cx.notify();
                    })),
            ),
    )
}

fn needs_code(count: usize) -> String {
    tr!("{count} machines each need a pairing code", count)
}

/// `actionText`: what dropping on a machine would do.
fn action_text(graph: &Graph, source: usize, action: Option<LinkAction>) -> String {
    match action {
        None | Some(LinkAction::Single(None)) => t("Cannot link to this").into(),
        Some(LinkAction::CodeOnly(machines)) => needs_code(machines.len()),
        Some(LinkAction::Batch(machines)) => crate::i18n::counted(
            machines.len(),
            "Link to {n} machine",
            "Link to {n} machines",
        ),
        Some(LinkAction::Single(Some(target))) => {
            let Some(offer) = graph.offer(source, target) else {
                return t("Cannot link to this").into();
            };

            let target = &graph.nodes[target].label;
            match (offer.renews, offer.path == OfferPath::PairingCode) {
                (true, true) => tr!("Renew link to {target} with a pairing code", target),
                (true, false) => tr!("Renew link to {target}", target),
                (false, true) => tr!("Link to {target} with a pairing code", target),
                (false, false) => tr!("Link to {target}", target),
            }
        }
    }
}

/// What tells one shape of the map from another: its machines, routes, links and stacks.
fn shape(graph: &Graph) -> String {
    let nodes = graph.nodes.iter().map(|node| node.id.clone());
    let edges = graph.edges.iter().map(|edge| edge.id.clone());
    // Which machines fold follows their state, which nothing above carries.
    let stacks = graph.stacks.iter().map(|stack| {
        let members: &[usize] = if stack.is_of_machines() {
            &stack.members
        } else {
            &[]
        };
        format!(
            "{} {} {} {members:?}",
            stack.id,
            stack.expanded,
            stack.is_partial()
        )
    });
    nodes
        .chain(edges)
        .chain(stacks)
        .collect::<Vec<_>>()
        .join("\n")
}

fn fitted(state: &State, layout: &Layout) -> View {
    let (scale, (x, y)) = layout.fit(state.width, layout.canvas_height(state.width));
    View { scale, x, y }
}

/// The view to draw now, eased from the last one while it glides.
fn shown_view(state: &State, graph: &Graph, layout: &Layout) -> Shown {
    let held = state
        .held
        .as_ref()
        .filter(|held| held.shape == shape(graph));
    let (target, target_height) = match held {
        Some(held) => (held.view, held.height),
        None => (fitted(state, layout), layout.canvas_height(state.width)),
    };
    let progress = state.glide.map_or(1., |(.., since)| faded(since));
    let (mut view, mut height) = (target, target_height);
    if let Some((from, from_height, _)) = state.glide {
        let mix = |from: f32, to: f32| from + (to - from) * progress;
        view = View {
            scale: mix(from.scale, target.scale),
            x: mix(from.x, target.x),
            y: mix(from.y, target.y),
        };
        height = mix(from_height, target_height);
    }
    Shown {
        view,
        height,
        target,
        target_height,
        gliding: progress < 1.,
    }
}

/// How far a change of the map made then has eased in.
fn faded(since: Instant) -> f32 {
    let progress = since.elapsed().as_secs_f32() / GLIDE.as_secs_f32();
    if progress >= 1. {
        1.
    } else {
        crate::toast::cubic_bezier(0., 0., 0.2, 1.)(progress)
    }
}

/// Runs `change` on the view shown now, and holds what it returns; `None` goes back to the fit.
fn move_view(
    view: &mut SettingsView,
    eased: bool,
    cx: &mut Context<SettingsView>,
    change: impl FnOnce(&Shown, &Layout, &State) -> Option<View>,
) {
    let graph = graph(view, cx);
    let layout = Layout::new(&graph, view.map.width);
    let shown = shown_view(&view.map, &graph, &layout);
    let next = change(&shown, &layout, &view.map);
    view.map.held = next.map(|view| Held {
        shape: shape(&graph),
        view,
        height: shown.target_height,
        undo: None,
    });
    view.map.glide = eased.then(|| (shown.view, shown.height, Instant::now()));
    cx.notify();
}

/// Opens or closes a stack (`anchorFleetView`). Its card stays where it was on screen and the
/// scale holds, so nothing is fitted again. The canvas grows to show what the stack added, up to
/// its bound. Only a stack wider than the canvas at this scale shrinks the view, and then just to
/// its width. Toggling it back returns the view it had before.
pub(super) fn toggle_stack(view: &mut SettingsView, id: &str, cx: &mut Context<SettingsView>) {
    let was = graph(view, cx);
    let before = Layout::new(&was, view.map.width);
    let shown = shown_view(&view.map, &was, &before);
    if !view.map.expanded.remove(id) {
        view.map.expanded.insert(id.to_owned());
    }
    let now = graph(view, cx);
    let after = Layout::new(&now, view.map.width);
    let (Some(old), Some(new)) = (was.stack(id), now.stack(id)) else {
        return;
    };
    let (from, stack) = (before.stacks[old].face, &after.stacks[new]);
    let (key, before) = (shape(&now), shape(&was));
    let held = view.map.held.take().filter(|held| held.shape == before);
    let undone = (held.as_ref())
        .and_then(|held| held.undo.as_ref())
        .filter(|(shape, _)| *shape == key);
    let next = if let Some((_, returned)) = undone {
        returned.as_deref().cloned()
    } else {
        let padding = fit_padding(view.map.width);
        let at = shown.target;
        let fit = ((view.map.width - padding * 2.) / stack.rect.width.max(1.)).max(0.01);
        let scale = at.scale.min(fit);
        let next = if scale < at.scale {
            View {
                scale,
                x: padding - stack.face.x * scale,
                y: from.y * at.scale + at.y - stack.face.y * scale,
            }
        } else {
            View {
                scale,
                x: at.x + (from.x - stack.face.x) * scale,
                y: at.y + (from.y - stack.face.y) * scale,
            }
        };
        let wanted = (next.y + after.height * scale + padding).ceil();
        let height = if stack.tray.is_some() {
            shown.target_height.max(wanted)
        } else {
            shown.target_height.min(wanted)
        };
        Some(Held {
            shape: key,
            view: next,
            height: height.clamp(180., 840.),
            undo: Some((before, held.map(Box::new))),
        })
    };
    view.map.held = next;
    let since = Instant::now();
    view.map.glide = Some((shown.view, shown.height, since));
    view.map.toggled = Some((id.to_owned(), since));
    cx.notify();
}

/// `zoomFleetView` about a point of the canvas, its centre by default.
fn zoom(
    view: &mut SettingsView,
    factor: f32,
    anchor: Option<Point>,
    cx: &mut Context<SettingsView>,
) {
    move_view(view, anchor.is_none(), cx, |now, layout, state| {
        let (ax, ay) = anchor.unwrap_or((state.width / 2., now.target_height / 2.));
        let shown = now.view;
        // A fit of a large setup sits below the manual minimum: zooming out stops at the fit.
        let floor = fitted(state, layout).scale.min(shown.scale).min(0.3);
        let scale = (shown.scale * factor).clamp(floor, 2.);
        let ratio = scale / shown.scale;
        Some(View {
            scale,
            x: ax - (ax - shown.x) * ratio,
            y: ay - (ay - shown.y) * ratio,
        })
    });
}

/// Centres a rectangle of the scene, at a scale it can be read at when `readable`.
fn centred(rect: Rect, shown: &Shown, state: &State, readable: bool) -> View {
    let scale = if readable {
        shown.view.scale.max(0.85)
    } else {
        shown.view.scale
    };
    View {
        scale,
        x: state.width / 2. - (rect.x + rect.width / 2.) * scale,
        y: shown.target_height / 2. - (rect.y + rect.height / 2.) * scale,
    }
}

fn go_to_first(view: &mut SettingsView, window: &mut Window, cx: &mut Context<SettingsView>) {
    let graph = graph(view, cx);
    let query = (view.inputs.get(FIND))
        .map(|input| input.read(cx).value().to_string())
        .unwrap_or_default();
    let Some(first) = graph.search(&query).first().copied() else {
        return;
    };
    // One folded away is found in its stack's list in the details.
    let drawn = Layout::new(&graph, view.map.width).nodes[first].is_some();
    let stack = (graph.stacks.iter())
        .find(|stack| stack.members.contains(&first))
        .filter(|_| !drawn);
    let node = graph.nodes[first].id.clone();
    let id = stack.map_or_else(|| node.clone(), |stack| stack.id.clone());
    select(view, Some(id.clone()), cx);
    view.map.found = stack.map(|_| node);
    view.map.roving = Some(id.clone());
    if let Some(focus) = &view.map.focus {
        window.focus(focus, cx);
    }
    move_view(view, true, cx, |shown, layout, state| {
        Some(centred(layout.rect_of(&graph, &id)?, shown, state, true))
    });
}

pub(super) fn select(view: &mut SettingsView, id: Option<String>, cx: &mut Context<SettingsView>) {
    view.map.selection = id;
    view.map.found = None;
    // Another stack's list, or the same one later, opens unfiltered.
    view.inputs.remove(environments_stack::FILTER);
    cx.notify();
}

pub(super) fn toggle_selected(view: &mut SettingsView, id: &str, cx: &mut Context<SettingsView>) {
    let next = (view.map.selection.as_deref() != Some(id)).then(|| id.to_owned());
    select(view, next, cx);
}

fn tick(view: &mut SettingsView, id: &str, cx: &mut Context<SettingsView>) {
    if !view.map.ticked.remove(id) {
        view.map.ticked.insert(id.to_owned());
    }
    cx.notify();
}

fn hover(view: &mut SettingsView, id: Option<String>, cx: &mut Context<SettingsView>) {
    if view.map.hover != id {
        view.map.hover = id;
        cx.notify();
    }
}

/// `requestLink`: every way in to a new link, but the toolbar's and the notice's.
pub(super) fn request_link(
    view: &mut SettingsView,
    source: &str,
    target: Option<&str>,
    cx: &mut Context<SettingsView>,
) {
    let graph = graph(view, cx);
    let Some(from) = graph.node(source) else {
        return;
    };
    let to = target.and_then(|target| graph.spot(target));
    view.map.dropped = None;
    match graph.link_action(&view.map.ticked, from, to) {
        None => {}
        Some(LinkAction::Single(to)) => links::open_link(view, &graph, from, to, cx),
        Some(LinkAction::Batch(machines)) => {
            links::open_several(view, &graph, from, &machines, true, cx);
        }
        Some(LinkAction::CodeOnly(machines)) => {
            let ids = machines.iter().map(|node| graph.nodes[*node].id.clone());
            view.map.dropped = Some((source.to_owned(), ids.collect()));
        }
    }
    cx.notify();
}

/// One link, whatever is ticked.
pub(super) fn link_one(
    view: &mut SettingsView,
    source: &str,
    target: &str,
    cx: &mut Context<SettingsView>,
) {
    let graph = graph(view, cx);
    if let (Some(from), Some(to)) = (graph.node(source), graph.node(target))
        && graph.offer(from, to).is_some()
    {
        links::open_link(view, &graph, from, Some(to), cx);
    }
}

fn open_several(view: &mut SettingsView, source: &str, cx: &mut Context<SettingsView>) {
    let graph = graph(view, cx);
    let Some(from) = graph.node(source) else {
        return;
    };
    view.map.dropped = None;
    let picked = match graph.link_action(&view.map.ticked, from, None) {
        Some(LinkAction::Batch(machines)) => machines,
        _ => Vec::new(),
    };
    links::open_several(view, &graph, from, &picked, false, cx);
}

fn start_drag(view: &mut SettingsView, gesture: Gesture, event: &MouseDownEvent) {
    let from = (f32::from(event.position.x), f32::from(event.position.y));
    view.map.drag = Some(Drag {
        gesture,
        from,
        at: from,
        moved: false,
    });
}

fn drag_to(view: &mut SettingsView, at: Point, cx: &mut Context<SettingsView>) {
    let Some(drag) = &mut view.map.drag else {
        return;
    };
    let (dx, dy) = (at.0 - drag.from.0, at.1 - drag.from.1);
    if !drag.moved && dx.hypot(dy) < 4. {
        return;
    }
    drag.moved = true;
    drag.at = at;
    if let Gesture::Pan(origin) = drag.gesture {
        move_view(view, false, cx, |_, _, _| {
            Some(View {
                scale: origin.scale,
                x: origin.x + dx,
                y: origin.y + dy,
            })
        });
    }
    cx.notify();
}

fn drop_drag(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let Some(drag) = view.map.drag.take() else {
        return;
    };
    cx.notify();
    let graph = graph(view, cx);
    let layout = Layout::new(&graph, view.map.width);
    let shown = shown_view(&view.map, &graph, &layout).view;
    let (ox, oy) = view.map.origin;
    let scene = |(x, y): Point| shown.to_scene((x - ox, y - oy));
    match drag.gesture {
        Gesture::Pan(_) if drag.moved => {}
        Gesture::Pan(_) => {
            let edge =
                (view.map.hover.clone()).filter(|id| graph.edges.iter().any(|edge| edge.id == *id));
            match edge {
                Some(edge) => toggle_selected(view, &edge, cx),
                None => select(view, None, cx),
            }
        }
        Gesture::Box if drag.moved => {
            let ((ax, ay), (bx, by)) = (scene(drag.from), scene(drag.at));
            let inside = |rect: &Rect| {
                rect.x < ax.max(bx)
                    && ax.min(bx) < rect.x + rect.width
                    && rect.y < ay.max(by)
                    && ay.min(by) < rect.y + rect.height
            };
            for (node, rect) in layout.nodes.iter().enumerate().skip(1) {
                if rect.as_ref().is_some_and(inside) {
                    view.map.ticked.insert(graph.nodes[node].id.clone());
                }
            }
        }
        Gesture::Box => {}
        Gesture::Link(source) if drag.moved => {
            if let Some(target) = layout.spot_at(scene(drag.at)) {
                let action = (graph.node(&source))
                    .and_then(|from| graph.link_action(&view.map.ticked, from, Some(target)));
                if action.is_some() {
                    request_link(view, &source, Some(graph.id(target)), cx);
                }
            }
        }
        Gesture::Link(source) => request_link(view, &source, None, cx),
    }
}

fn on_key(view: &mut SettingsView, event: &KeyDownEvent, cx: &mut Context<SettingsView>) -> bool {
    let keys = &event.keystroke;
    if keys.modifiers.control || keys.modifiers.platform || keys.modifiers.alt {
        return false;
    }
    let graph = graph(view, cx);
    let layout = Layout::new(&graph, view.map.width);
    let id = (view.map.roving.clone())
        .filter(|id| layout.rect_of(&graph, id).is_some())
        .unwrap_or_else(|| CLIENT.to_owned());
    match keys.key.as_str() {
        "+" | "=" => zoom(view, 1.25, None, cx),
        "-" => zoom(view, 0.8, None, cx),
        "0" => move_view(view, true, cx, |_, _, _| None),
        "escape" if view.map.selection.is_some() => select(view, None, cx),
        "enter" => match graph.stacks.iter().find(|stack| stack.more_id() == id) {
            Some(stack) => select(view, Some(stack.id.clone()), cx),
            None => toggle_selected(view, &id, cx),
        },
        "space" if graph.node(&id).is_some_and(|node| node > 0) => tick(view, &id, cx),
        "up" | "down" | "left" | "right" => {
            let horizontal = matches!(keys.key.as_str(), "left" | "right");
            let forward = matches!(keys.key.as_str(), "right" | "down");
            if let Some((next, rect)) = layout.next(&graph, &id, horizontal, forward) {
                view.map.roving = Some(next);
                reveal(view, rect, cx);
            }
        }
        _ => return false,
    }
    true
}

/// Brings a machine the keys reached into view.
fn reveal(view: &mut SettingsView, rect: Rect, cx: &mut Context<SettingsView>) {
    let graph = graph(view, cx);
    let layout = Layout::new(&graph, view.map.width);
    let Shown {
        target: shown,
        target_height,
        ..
    } = shown_view(&view.map, &graph, &layout);
    let left = rect.x * shown.scale + shown.x;
    let top = rect.y * shown.scale + shown.y;
    let inside = left >= 0.
        && top >= 0.
        && left + rect.width * shown.scale <= view.map.width
        && top + rect.height * shown.scale <= target_height;
    if !inside {
        move_view(view, true, cx, |shown, _, state| {
            Some(centred(rect, shown, state, false))
        });
    }
    cx.notify();
}

fn canvas(
    view: &mut SettingsView,
    graph: &Graph,
    matches: Option<HashSet<usize>>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    if view.map.width <= 0. {
        view.map.width = 816.;
    }
    let focus = (view.map.focus.get_or_insert_with(|| cx.focus_handle())).clone();
    let layout = Layout::new(graph, view.map.width);
    let Shown {
        view: shown,
        height,
        gliding,
        ..
    } = shown_view(&view.map, graph, &layout);
    if gliding {
        window.request_animation_frame();
    } else {
        view.map.glide = None;
        view.map.toggled = None;
    }
    let state = &view.map;
    let fading = state
        .toggled
        .as_ref()
        .and_then(|(id, since)| Some((graph.stack(id)?, faded(*since))));
    let drag = state.drag.clone().filter(|drag| drag.moved);
    let local = |(x, y): Point| (x - state.origin.0, y - state.origin.1);
    let linking = match &drag {
        Some(Drag {
            gesture: Gesture::Link(source),
            at,
            ..
        }) => graph.node(source).map(|source| {
            let at = shown.to_scene(local(*at));
            let over = layout.spot_at(at);
            let over = over
                .filter(|over| (graph.link_action(&state.ticked, source, Some(*over))).is_some());
            (source, over, at)
        }),
        _ => None,
    };
    let focused = (state.hover.as_deref()).or(state.selection.as_deref());
    let lit = focused
        .filter(|_| linking.is_none())
        .map(|focused| graph.neighborhood(focused));
    let scene = Scene {
        graph,
        layout: &layout,
        view: shown,
        lit,
        matches,
        linking: linking.map(|(source, over, _)| (source, over)),
        fading,
        theme,
    };
    let mut strokes = scene.strokes(state.selection.as_deref());
    if let Some((source, _, (x, y))) = linking
        && let Some(rect) = layout.nodes[source]
    {
        let start = (rect.x + rect.width, rect.y + rect.height / 2.);
        strokes.push(Stroke {
            path: Path {
                start,
                steps: vec![Step::Cubic((start.0 + 48., start.1), (x - 48., y), (x, y))],
            },
            width: Some(1.75),
            dash: &[5., 4.],
            color: theme.primary,
        });
    }
    let title = |x: f32, text: &'static str| {
        scene
            .place(Rect {
                x,
                width: 200.,
                height: 16.,
                ..Rect::default()
            })
            .text_size(scene.n(11.))
            .line_height(scene.n(16.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(text)
    };
    let titles = [
        Some(title(0., t("This app"))),
        layout.machines_x.map(|x| title(x, t("Environments"))),
        layout.targets_x.map(|x| title(x, t("Linked machines"))),
    ];
    let mut parts: Vec<AnyElement> = Vec::new();
    for lit_pass in [false, true] {
        for (index, _) in graph.edges.iter().enumerate() {
            if scene.edge_lit(index) == lit_pass {
                parts.extend(pill(&scene, index));
            }
        }
    }
    let keyboard = focus.is_focused(window) && window.last_input_was_keyboard();
    for (index, _) in graph.links() {
        parts.extend(badge(&scene, index, view, cx));
    }
    let roving = if keyboard {
        {
            (view.map.roving.as_deref())
                .filter(|id| layout.rect_of(graph, id).is_some())
                .unwrap_or(CLIENT)
        }
    } else {
        Default::default()
    };
    for stack in 0..graph.stacks.len() {
        parts.extend(environments_stack::cards(&scene, stack, roving, view, cx));
    }
    for (node, rect) in layout.nodes.iter().enumerate() {
        if let Some(rect) = rect {
            parts.push(card(&scene, node, *rect, roving, view, cx));
        }
    }
    for id in &view.map.ticked {
        if let Some(rect) = graph.node(id).and_then(|node| layout.nodes[node]) {
            parts.push(tick_mark(&scene, rect));
        }
    }
    let state = &view.map;
    if let Some((source, over, _)) = linking
        && let Some(drag) = &drag
    {
        let text = match over {
            Some(over) => action_text(
                graph,
                source,
                graph.link_action(&state.ticked, source, Some(over)),
            ),
            None => t("Drop on a machine to link").into(),
        };
        parts.push(hint(&scene, local(drag.at), text));
    }
    if let Some(Drag {
        gesture: Gesture::Box,
        from,
        at,
        ..
    }) = &drag
    {
        let ((ax, ay), (bx, by)) = (local(*from), local(*at));
        parts.push(
            div()
                .absolute()
                .left(px(ax.min(bx)))
                .top(px(ay.min(by)))
                .w(px((ax - bx).abs()))
                .h(px((ay - by).abs()))
                .rounded(px(4.))
                .border_1()
                .border_color(theme.primary)
                .bg(theme.primary.opacity(0.1))
                .into_any_element(),
        );
    }
    let cursor = match (&drag, &state.hover) {
        (Some(_), _) => CursorStyle::ClosedHand,
        (None, Some(hover)) if graph.edges.iter().any(|edge| edge.id == *hover) => {
            CursorStyle::PointingHand
        }
        _ => CursorStyle::OpenHand,
    };
    let background = backdrop(shown, strokes, state.drag.is_some(), theme, cx);
    div()
        .id("environments-map-canvas")
        .track_focus(&focus)
        .tab_index(0)
        .relative()
        .h(px(height))
        .overflow_hidden()
        .bg(widgets::fade(theme.background, 0.5))
        .child(background)
        .children(titles.into_iter().flatten())
        .children(parts)
        .cursor(cursor)
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, event: &MouseDownEvent, _, cx| {
                let graph = self::graph(this, cx);
                let layout = Layout::new(&graph, this.map.width);
                let shown = shown_view(&this.map, &graph, &layout).view;
                let gesture = if event.modifiers.shift {
                    Gesture::Box
                } else {
                    Gesture::Pan(shown)
                };
                start_drag(this, gesture, event);
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
            if this.map.drag.is_some() {
                return;
            }
            let graph = self::graph(this, cx);
            let layout = Layout::new(&graph, this.map.width);
            let shown = shown_view(&this.map, &graph, &layout).view;
            let (ox, oy) = this.map.origin;
            let at = shown.to_scene((
                f32::from(event.position.x) - ox,
                f32::from(event.position.y) - oy,
            ));
            let scene = Scene {
                graph: &graph,
                layout: &layout,
                view: shown,
                lit: None,
                matches: None,
                linking: None,
                fading: None,
                theme: &crate::ui::theme(cx).clone(),
            };
            let under = match layout.spot_at(at) {
                Some(spot) => Some(graph.id(spot).to_owned()),
                None => scene.link_at(at).map(|edge| graph.edges[edge].id.clone()),
            };
            hover(this, under, cx);
        }))
        .on_hover(cx.listener(|this, inside: &bool, _, cx| {
            if !inside {
                hover(this, None, cx);
            }
        }))
        // A pinch or Ctrl + wheel zooms the map; plain scrolling stays the page's.
        .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
            if !event.modifiers.control && !event.modifiers.platform {
                return;
            }
            let dy = f32::from(event.delta.pixel_delta(px(20.)).y);
            let (ox, oy) = this.map.origin;
            let at = (
                f32::from(event.position.x) - ox,
                f32::from(event.position.y) - oy,
            );
            zoom(this, (dy * 0.01).exp(), Some(at), cx);
            cx.stop_propagation();
        }))
        .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
            if on_key(this, event, cx) {
                cx.stop_propagation();
            }
        }))
        .into_any_element()
}

/// The dots and the lines, which also measures the canvas and follows a drag past its edges.
fn backdrop(
    shown: View,
    strokes: Vec<Stroke>,
    dragging: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> impl IntoElement {
    let dot = theme.border;
    let entity = cx.entity();
    let measured = entity.clone();
    gpui_kit::canvas(
        move |bounds: Bounds<Pixels>, _, cx| {
            let origin = (f32::from(bounds.origin.x), f32::from(bounds.origin.y));
            let width = f32::from(bounds.size.width);
            measured.update(cx, |view, cx| {
                view.map.origin = origin;
                if (view.map.width - width).abs() > 0.5 {
                    view.map.width = width;
                    cx.notify();
                }
            });
        },
        move |bounds, (), window, _| {
            // Pointer capture: while a drag is held, moves and the release anywhere in the window
            // belong to it. Registered only then, so an idle map adds no listeners.
            if dragging {
                let mover = entity.clone();
                window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase != gpui_kit::DispatchPhase::Capture {
                        return;
                    }
                    let at = (f32::from(event.position.x), f32::from(event.position.y));
                    mover.update(cx, |view, cx| {
                        if event.pressed_button == Some(MouseButton::Left) {
                            drag_to(view, at, cx);
                        } else {
                            view.map.drag = None;
                            cx.notify();
                        }
                    });
                });
                let ender = entity.clone();
                window.on_mouse_event(move |event: &gpui_kit::MouseUpEvent, phase, _, cx| {
                    if phase == gpui_kit::DispatchPhase::Capture
                        && event.button == MouseButton::Left
                    {
                        ender.update(cx, drop_drag);
                    }
                });
            }
            window.with_content_mask(Some(gpui_kit::ContentMask { bounds }), |window| {
                dots(shown, bounds, dot, window);
                for stroke in &strokes {
                    stroke.paint(shown, bounds.origin, window);
                }
            });
        },
    )
    .absolute()
    .inset_0()
}

/// The radius of a dot that is solid for 1px and gone at 1.5px.
const DOT: f32 = 1.4;

fn dots(view: View, bounds: Bounds<Pixels>, dot: Hsla, window: &mut Window) {
    let step = 24. * view.scale;
    if step < 4. {
        return;
    }
    let first = |offset: f32| (offset + step / 2.).rem_euclid(step);
    let (width, height) = (f32::from(bounds.size.width), f32::from(bounds.size.height));
    let mut y = first(view.y);
    while y < height {
        let mut x = first(view.x);
        while x < width {
            let origin = point(bounds.origin.x + px(x - DOT), bounds.origin.y + px(y - DOT));
            let size = gpui_kit::size(px(2. * DOT), px(2. * DOT));
            window.paint_quad(gpui_kit::fill(Bounds { origin, size }, dot).corner_radii(px(DOT)));
            x += step;
        }
        y += step;
    }
}

/// A route's kind, on its wire beside the machine.
fn pill(scene: &Scene<'_>, edge: usize) -> Option<AnyElement> {
    let theme = scene.theme;
    let (EdgeKind::Route { url, state }, Some(Wire::Route { pill, .. })) =
        (&scene.graph.edges[edge].kind, &scene.layout.wires[edge])
    else {
        return None;
    };
    let success = crate::device_setup::success();
    let (border, ink, dashed) = match state {
        _ if !scene.edge_lit(edge) => (
            widgets::fade(theme.border, 0.5),
            theme.muted_foreground.opacity(0.45),
            false,
        ),
        RouteState::InUse => (success.opacity(0.7), theme.foreground, false),
        RouteState::Standby => (theme.border, theme.muted_foreground, false),
        RouteState::Trying => (theme.warning.opacity(0.6), theme.muted_foreground, false),
        RouteState::Down | RouteState::Idle => (theme.border, theme.muted_foreground, true),
        RouteState::Refused => (theme.destructive.opacity(0.6), theme.destructive, true),
    };
    let strong = *state == RouteState::InUse && scene.edge_lit(edge);
    Some(
        scene
            .place(*pill)
            .flex()
            .items_center()
            .justify_center()
            .px(scene.n(6.))
            .rounded_full()
            .border_1()
            .when(dashed, Styled::border_dashed)
            .border_color(border)
            .bg(theme.background)
            .text_size(scene.n(11.))
            .line_height(scene.n(11.))
            .when(strong, |pill| pill.font_weight(FontWeight::MEDIUM))
            .text_color(ink)
            .child(div().truncate().child(route_label(url)))
            .into_any_element(),
    )
}

/// The access of a link between two machines, named on its lane.
fn badge(
    scene: &Scene<'_>,
    edge: usize,
    view: &SettingsView,
    cx: &Context<SettingsView>,
) -> Option<AnyElement> {
    let theme = scene.theme;
    let id = scene.graph.edges[edge].id.clone();
    let (
        EdgeKind::Link { link, health },
        Some(Wire::Link {
            badge: Some(badge), ..
        }),
    ) = (&scene.graph.edges[edge].kind, &scene.layout.wires[edge])
    else {
        return None;
    };
    let selected = view.map.selection.as_deref() == Some(id.as_str());
    let hovered = view.map.hover.as_deref() == Some(id.as_str());
    if badge.on_demand && !selected && !hovered {
        return None;
    }
    let back = scene.graph.reverse.get(&edge);
    let worst = back.map_or(health, |back| match &scene.graph.edges[*back].kind {
        EdgeKind::Link { health: other, .. } if other.rank() < health.rank() => other,
        _ => health,
    });
    let lit = scene.edge_lit(edge);
    let ink = if selected {
        theme.primary
    } else if lit {
        health_tone(worst, theme)
    } else {
        theme.muted_foreground.opacity(0.45)
    };
    let border = match (selected, lit) {
        (true, _) => theme.primary,
        (_, true) => theme.border,
        _ => widgets::fade(theme.border, 0.5),
    };
    let label = div()
        .id(SharedString::from(format!("badge-{id}")))
        .flex()
        .items_center()
        .gap(scene.n(6.))
        .h_full()
        .max_w_full()
        .px(scene.n(6.))
        .rounded_full()
        .border_1()
        .border_color(border)
        .bg(theme.card)
        .text_size(scene.n(11.))
        .line_height(scene.n(11.))
        .text_color(ink)
        .cursor_pointer()
        .children(back.map(|_| icon("arrow-up-down", scene.n(12.), ink)))
        .child(access_meter(link.access, scene.view.scale, ink))
        .child(div().truncate().child(link.access.about().0))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_move(cx.listener({
            let id = id.clone();
            move |this, _, _, cx| {
                if this.map.drag.is_none() {
                    hover(this, Some(id.clone()), cx);
                    cx.stop_propagation();
                }
            }
        }))
        .on_click(cx.listener(move |this, _, _, cx| toggle_selected(this, &id, cx)));
    Some(
        scene
            .place(badge.rect)
            .flex()
            .when(!badge.right, Styled::justify_end)
            .child(label)
            .into_any_element(),
    )
}

/// One machine, this app, or a machine known only through links.
fn card(
    scene: &Scene<'_>,
    node: usize,
    rect: Rect,
    roving: &str,
    view: &SettingsView,
    cx: &Context<SettingsView>,
) -> AnyElement {
    let theme = scene.theme;
    let item = &scene.graph.nodes[node];
    let id = item.id.clone();
    let selected = view.map.selection.as_ref() == Some(&id);
    let over = scene
        .linking
        .is_some_and(|(_, over)| over == Some(Spot::Node(node)));
    // Inside an open stack: a name and a state; the details have the rest.
    let compact = rect.height < 32.;
    let dimmed = scene.node_dimmed(node, &view.map.ticked);
    let ring = if selected || over {
        Some(theme.primary)
    } else {
        (roving == id).then_some(theme.ring)
    };
    let hovered = theme.foreground.opacity(0.5);
    let frame = div()
        .id(SharedString::from(format!("node-{id}")))
        .relative()
        .size_full()
        .flex()
        .items_center()
        .gap(scene.n(8.))
        .border_1()
        .bg(theme.card)
        .cursor_pointer()
        .hover(move |style| style.border_color(hovered))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener({
            let id = id.clone();
            move |this, event: &gpui_kit::ClickEvent, window, cx| {
                if let Some(focus) = &this.map.focus {
                    window.focus(focus, cx);
                }
                this.map.roving = Some(id.clone());
                let keys = event.modifiers();
                if node > 0 && (keys.shift || keys.control || keys.platform) {
                    tick(this, &id, cx);
                } else {
                    toggle_selected(this, &id, cx);
                }
            }
        }));
    let name = |weight| {
        div()
            .text_size(scene.n(12.))
            .line_height(scene.n(16.))
            .font_weight(weight)
            .child(item.label.clone())
    };
    let note = |text: String, color: Hsla| {
        div()
            .truncate()
            .text_size(scene.n(11.))
            .line_height(scene.n(16.))
            .text_color(color)
            .child(text)
    };
    let mut handle = None;
    let radius = scene.n(if compact { 6. } else { 8. });
    let (frame, radius) = match &item.kind {
        NodeKind::Client => (
            frame
                .px(scene.n(14.))
                .rounded_full()
                .border_color(theme.foreground.opacity(0.25))
                .text_color(theme.foreground)
                .child(icon("app-window", scene.n(16.), theme.muted_foreground))
                .child(name(FontWeight::SEMIBOLD).truncate()),
            scene.n(22.),
        ),
        NodeKind::Target { .. } => (
            target_card(scene, node, compact, frame.rounded(radius), name),
            radius,
        ),
        NodeKind::Machine { outgoing, .. } => {
            let Some(machine) = machine_of(view, &id, cx) else {
                return div().into_any_element();
            };
            let phase = phase(machine);
            if compact {
                let dot = div()
                    .flex_none()
                    .size(scene.n(8.))
                    .rounded_full()
                    .bg(status_color(phase, theme));
                let chip = frame
                    .gap(scene.n(6.))
                    .px(scene.n(8.))
                    .rounded(radius)
                    .border_dashed()
                    .border_color(theme.foreground.opacity(0.25))
                    .text_color(theme.foreground.opacity(0.9))
                    .child(dot)
                    .child(chip_name(scene, &item.label));
                return placed(scene, node, rect, chip, dimmed, ring, radius).into_any_element();
            }
            let quiet = matches!(phase, Phase::Off | Phase::Unsupported);
            let failed = phase == Phase::Connected && matches!(outgoing, Outgoing::Failed(_));
            handle = is_ready(scene.graph, node).then(|| link_handle(scene, node, rect, cx));
            let glyph = div()
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(scene.n(24.))
                .rounded(scene.n(6.))
                .bg(theme.muted)
                .when(quiet, |glyph| glyph.opacity(0.6))
                .child(icon(
                    machine.icon(),
                    scene.n(14.),
                    theme.foreground.opacity(0.8),
                ))
                .child(
                    div()
                        .absolute()
                        .right(scene.n(-4.))
                        .bottom(scene.n(-4.))
                        .p(px(2.))
                        .size(scene.n(10.))
                        .rounded_full()
                        .bg(theme.card)
                        .child(
                            div()
                                .size_full()
                                .rounded_full()
                                .bg(status_color(phase, theme)),
                        ),
                );
            let color = if failed {
                theme.destructive
            } else {
                theme.muted_foreground
            };
            let text = div()
                .flex_1()
                .min_w_0()
                .pr(scene.n(6.))
                .when(quiet, |text| text.opacity(0.7))
                .child(
                    name(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .line_clamp(2)
                        .text_ellipsis(),
                )
                .child(note(status_text(machine, outgoing), color));
            let border = match (over, quiet) {
                (true, _) => theme.primary,
                (_, true) => theme.foreground.opacity(0.25),
                _ => theme.foreground.opacity(0.2),
            };
            (
                frame
                    .px(scene.n(10.))
                    .rounded(radius)
                    .when(quiet, Styled::border_dashed)
                    .border_color(border)
                    .child(glyph)
                    .child(text),
                radius,
            )
        }
    };
    placed(scene, node, rect, frame, dimmed, ring, radius)
        .children(handle)
        .into_any_element()
}

/// A card where the layout puts it, faded and ringed as its state asks.
fn placed(
    scene: &Scene<'_>,
    node: usize,
    rect: Rect,
    frame: Stateful<Div>,
    dimmed: bool,
    ring: Option<Hsla>,
    radius: Pixels,
) -> Div {
    let shown = scene.appeared(node) * if dimmed { 0.4 } else { 1. };
    scene
        .place(rect)
        .when(shown < 1., |card| card.opacity(shown))
        .child(frame)
        .children(ring.map(|ring| focus_frame(ring, radius)))
}

pub(super) fn focus_frame(ring: Hsla, radius: Pixels) -> Div {
    div()
        .absolute()
        .inset_0()
        .rounded(radius)
        .border_2()
        .border_color(ring)
}

/// A machine's name on a card one line high.
fn chip_name(scene: &Scene<'_>, label: &str) -> Div {
    div()
        .min_w_0()
        .truncate()
        .text_size(scene.n(11.))
        .line_height(scene.n(11.))
        .child(label.to_owned())
}

fn target_card(
    scene: &Scene<'_>,
    node: usize,
    compact: bool,
    frame: Stateful<Div>,
    name: impl Fn(FontWeight) -> Div,
) -> Stateful<Div> {
    let theme = scene.theme;
    let mut incoming: Vec<(usize, Access, &Health)> = (scene.graph.links())
        .filter(|(_, edge)| edge.to == node)
        .filter_map(|(index, edge)| match &edge.kind {
            EdgeKind::Link { link, health } => Some((index, link.access, health)),
            EdgeKind::Route { .. } => None,
        })
        .collect();
    // One link in names its access here. Several are told apart by the one in focus.
    let in_focus: Vec<_> = (incoming.iter().copied())
        .filter(|(edge, ..)| scene.lit.is_some() && scene.edge_lit(*edge))
        .collect();
    let shown = match (incoming.as_slice(), in_focus.as_slice()) {
        ([only], _) | (_, [only]) => Some(*only),
        _ => None,
    };
    let count = incoming.len();
    incoming.sort_by_key(|(.., health)| health.rank());
    let Some((_, access, health)) = shown.or(incoming.first().copied()) else {
        return frame;
    };
    let (border, dashed) = match health {
        Health::Expired => (theme.destructive.opacity(0.7), true),
        Health::Failing(_) => (theme.destructive.opacity(0.7), false),
        Health::Unreachable(_) => (theme.foreground.opacity(0.35), true),
        Health::Reachable {
            expires_in_days: Some(_),
        } => (theme.warning.opacity(0.7), false),
        Health::Reachable { .. } => (theme.border, false),
    };
    let label = access.about().0;
    let (text, color) = match (shown, health.needs_attention()) {
        (None, trouble) => (
            crate::i18n::counted(count, "{n} link in", "{n} links in"),
            if trouble {
                health_tone(health, theme)
            } else {
                theme.muted_foreground
            },
        ),
        (Some(_), false) => (label.to_owned(), theme.muted_foreground),
        (Some(_), true) => (
            format!("{label} · {}", health.label()),
            health_tone(health, theme),
        ),
    };
    let ink = theme.foreground.opacity(0.7);
    let frame = frame
        .px(scene.n(if compact { 8. } else { 10. }))
        .when(dashed, Styled::border_dashed)
        .border_color(border)
        .text_color(theme.foreground.opacity(0.9))
        .child(
            div()
                .flex()
                .flex_none()
                .justify_center()
                .w(scene.n(12.))
                .child(health_glyph(health, scene.view.scale, theme)),
        );
    if compact {
        return frame.child(chip_name(scene, &scene.graph.nodes[node].label));
    }
    frame
        .child(
            div()
                .flex_1()
                .min_w_0()
                .child(name(FontWeight::MEDIUM).truncate())
                .child(
                    div()
                        .truncate()
                        .text_size(scene.n(11.))
                        .line_height(scene.n(16.))
                        .text_color(color)
                        .child(text),
                ),
        )
        .children(shown.map(|_| access_meter(access, scene.view.scale, ink)))
}

/// The plus on a machine's right edge: pressed or dragged onto another machine, it links them.
fn link_handle(
    scene: &Scene<'_>,
    node: usize,
    rect: Rect,
    cx: &Context<SettingsView>,
) -> AnyElement {
    let theme = scene.theme;
    let item = &scene.graph.nodes[node];
    let source = item.id.clone();
    div()
        .id(SharedString::from(format!("link-{source}")))
        .absolute()
        .left(scene.n(rect.width - 9.))
        .top(scene.n(rect.height / 2. - 9.))
        .size(scene.n(18.))
        .flex()
        .items_center()
        .justify_center()
        .rounded_full()
        .bg(theme.primary)
        .cursor(CursorStyle::Crosshair)
        .occlude()
        .child(icon("plus", scene.n(12.), theme.primary_foreground))
        .tip(tr!("Link {label} to another machine", label = item.label))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                start_drag(this, Gesture::Link(source.clone()), event);
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .into_any_element()
}

/// The frame and check of a machine ticked for linking several.
fn tick_mark(scene: &Scene<'_>, rect: Rect) -> AnyElement {
    let theme = scene.theme;
    let around = Rect {
        x: rect.x - 3.,
        y: rect.y - 3.,
        width: rect.width + 6.,
        height: rect.height + 6.,
    };
    scene
        .place(around)
        .rounded(scene.n(12.))
        .border_2()
        .border_color(theme.primary)
        .bg(theme.primary.opacity(0.06))
        .child(
            div()
                .absolute()
                .top(scene.n(-10.))
                .left(scene.n(-10.))
                .flex()
                .size(scene.n(16.))
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(theme.primary)
                .child(icon("check", scene.n(12.), theme.primary_foreground)),
        )
        .into_any_element()
}

/// `DragHint`, beside the pointer.
fn hint(scene: &Scene<'_>, (x, y): Point, text: String) -> AnyElement {
    let theme = scene.theme;
    div()
        .absolute()
        .left(px(x) + scene.n(14.))
        .top(px(y) + scene.n(14.))
        .px(scene.n(8.))
        .py(scene.n(4.))
        .rounded(scene.n(6.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .text_size(scene.n(11.))
        .line_height(scene.n(16.))
        .whitespace_nowrap()
        .text_color(theme.foreground)
        .child(text)
        .into_any_element()
}

/// `FleetLegend` and the zoom buttons under the canvas.
fn footer(
    view: &SettingsView,
    graph: &Graph,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let line = |state: RouteState| {
        let (color, width, dash) = route_style(state, theme);
        let piece = |length: f32| div().w(px(length)).h(px(width + 0.25)).bg(color);
        if dash.is_empty() {
            piece(18.).into_any_element()
        } else {
            div()
                .flex()
                .w(px(18.))
                .gap(px(4.))
                .children((0..3).map(|_| piece(4.)))
                .into_any_element()
        }
    };
    let shape = |name: &'static str, height: f32| {
        gpui_kit::svg()
            .path(name)
            .w(px(22.))
            .h(px(height))
            .text_color(theme.foreground.opacity(0.7))
            .into_any_element()
    };
    let entry = |sample: AnyElement, text: &'static str| {
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(sample)
            .child(text)
    };
    let two_way = (!graph.reverse.is_empty())
        .then(|| entry(shape("icons/legend-two-way.svg", 8.), t("Two-way")));
    let held = view.map.held.is_some();
    let control = |id: &'static str, name: &'static str, hint: &'static str, enabled: bool| {
        let hover = theme.accent;
        div()
            .id(id)
            .flex()
            .items_center()
            .justify_center()
            .size(px(24.))
            .rounded(px(6.))
            .when(!enabled, |button| button.opacity(0.64))
            .when(enabled, |button| {
                button.cursor_pointer().hover(move |style| style.bg(hover))
            })
            .tip(hint)
            .child(icon(name, px(14.), theme.muted_foreground))
    };
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .h(px(39.))
        .px_3()
        .bg(widgets::fade(theme.background, 0.5))
        .border_t_1()
        .border_color(widgets::fade(theme.border, 0.6))
        .child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(11.))
                .text_color(theme.muted_foreground)
                .child(entry(line(RouteState::InUse), t("In use")))
                .child(entry(line(RouteState::Standby), t("Standby")))
                .child(entry(line(RouteState::Down), t("Offline")))
                .child(entry(
                    shape("icons/legend-link.svg", 6.),
                    crate::i18n::meaning(0xc642_04c2_0545_e11c, "Link"),
                ))
                .children(two_way),
        )
        .child(
            div()
                .flex()
                .flex_none()
                .items_center()
                .gap_1()
                .p(px(2.))
                .rounded(px(10.))
                .border_1()
                .border_color(widgets::fade(theme.border, 0.6))
                .bg(theme.popover.opacity(0.9))
                .shadow(widgets::shadow_xs(theme))
                .child(
                    control("environments-map-zoom-out", "minus", t("Zoom out"), true)
                        .on_click(cx.listener(|this, _, _, cx| zoom(this, 0.8, None, cx))),
                )
                .child(
                    control("environments-map-zoom-in", "plus", t("Zoom in"), true)
                        .on_click(cx.listener(|this, _, _, cx| zoom(this, 1.25, None, cx))),
                )
                .child(
                    control(
                        "environments-map-fit",
                        "maximize",
                        t("Fit the map to view"),
                        held,
                    )
                    .when(held, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| {
                            move_view(this, true, cx, |_, _, _| None);
                        }))
                    }),
                ),
        )
        .into_any_element()
}
