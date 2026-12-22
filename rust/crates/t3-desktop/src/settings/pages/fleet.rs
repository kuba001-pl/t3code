//! What the machines map draws and where (`environmentsMap.logic.ts`): the client, each machine
//! and the routes to it, and the links the machines hold to each other.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::diff::patch::natural_cmp;
use crate::peer_links::{Access, Health, PeerLink};

pub const CLIENT: &str = "client";

pub fn node_id(environment_id: &str) -> String {
    format!("env:{environment_id}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteState {
    InUse,
    Standby,
    Trying,
    /// The machine cannot be reached right now, over any route.
    Down,
    /// Not dialled: the machine is switched off, or needs an update first.
    Idle,
    Refused,
}

/// What this app knows of the links a machine holds to others.
#[derive(Clone, Debug, PartialEq)]
pub enum Outgoing {
    Loaded(Vec<PeerLink>),
    Loading,
    Failed(String),
    /// Connected, but linked environments is off or unsupported there.
    Off,
    /// Not connected, or not allowed to read: it may hold links this app cannot see.
    Unknown,
}

/// Why a machine can or cannot be the source of a new link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Linking {
    Ready,
    Disconnected,
    Off,
    Forbidden,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MachineInput {
    pub environment_id: String,
    pub label: String,
    pub routes: Vec<(String, RouteState)>,
    pub outgoing: Outgoing,
    pub linking: Linking,
    pub manages_access: bool,
    pub mintable: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum NodeKind {
    Client,
    Machine {
        outgoing: Outgoing,
        linking: Linking,
        /// Connected, and this app's session there may create pairing codes.
        manages_access: bool,
        /// And another machine can reach it, so linking to it asks for no code.
        mintable: bool,
    },
    /// Seen only as another machine's link target; `address` is where the first one reaches it.
    Target {
        address: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Node {
    pub id: String,
    pub label: String,
    pub kind: NodeKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum EdgeKind {
    Route { url: String, state: RouteState },
    Link { link: PeerLink, health: Health },
}

/// `from` and `to` index [`Graph::nodes`].
#[derive(Clone, Debug, PartialEq)]
pub struct Edge {
    pub id: String,
    pub from: usize,
    pub to: usize,
    pub kind: EdgeKind,
}

/// Where the pairing code of a new link comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OfferPath {
    /// This app creates it on the target.
    CodeLess,
    PairingCode,
    /// This machine links to the target at full access, so it gets the code there.
    Through(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Offer {
    pub path: OfferPath,
    /// The pair is already linked, so linking again renews it.
    pub renews: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LinkAction {
    Batch(Vec<usize>),
    /// This app has no session on any of these, so each needs a pairing code.
    CodeOnly(Vec<usize>),
    Single(Option<usize>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    /// For a link whose reverse exists at the same access, that other edge: the map draws the two
    /// as one line, the first of them.
    pub reverse: HashMap<usize, usize>,
}

impl Graph {
    pub fn new(client: &str, machines: Vec<MachineInput>, now_ms: i64) -> Self {
        let mut nodes = vec![Node {
            id: CLIENT.into(),
            label: client.into(),
            kind: NodeKind::Client,
        }];
        let mut edges = Vec::new();
        for machine in &machines {
            let to = nodes.len();
            let id = node_id(&machine.environment_id);
            for (url, state) in &machine.routes {
                edges.push(Edge {
                    id: format!("route:{id}:{url}"),
                    from: 0,
                    to,
                    kind: EdgeKind::Route {
                        url: url.clone(),
                        state: *state,
                    },
                });
            }
            nodes.push(Node {
                id,
                label: machine.label.clone(),
                kind: NodeKind::Machine {
                    outgoing: machine.outgoing.clone(),
                    linking: machine.linking,
                    manages_access: machine.manages_access,
                    mintable: machine.mintable,
                },
            });
        }
        let mut seen: HashMap<String, usize> = (nodes.iter().enumerate())
            .map(|(index, node)| (node.id.clone(), index))
            .collect();
        for (index, machine) in machines.into_iter().enumerate() {
            let from = index + 1;
            let Outgoing::Loaded(links) = machine.outgoing else {
                continue;
            };
            for link in links {
                let target = node_id(&link.environment_id);
                let to = *seen.entry(target.clone()).or_insert_with(|| {
                    nodes.push(Node {
                        id: target.clone(),
                        label: link.label.clone(),
                        kind: NodeKind::Target {
                            address: link.urls.first().cloned(),
                        },
                    });
                    nodes.len() - 1
                });
                let id = format!("link:{}>{target}", nodes[from].id);
                if to == from || edges.iter().any(|edge: &Edge| edge.id == id) {
                    continue;
                }
                let health = link.health(now_ms);
                edges.push(Edge {
                    id,
                    from,
                    to,
                    kind: EdgeKind::Link { link, health },
                });
            }
        }
        let mut reverse = HashMap::new();
        for (index, edge) in edges.iter().enumerate() {
            let Some(access) = edge.access() else {
                continue;
            };
            let back = edges.iter().position(|other| {
                other.from == edge.to && other.to == edge.from && other.access() == Some(access)
            });
            if let Some(back) = back {
                reverse.insert(index, back);
            }
        }
        Self {
            nodes,
            edges,
            reverse,
        }
    }

    /// The environment a node stands for.
    pub fn environment_id(&self, node: usize) -> &str {
        let id = &self.nodes[node].id;
        id.strip_prefix("env:").unwrap_or(id)
    }

    /// `fleetLinkOffer`: how `source` would link to `target`.
    pub fn offer(&self, source: usize, target: usize) -> Option<Offer> {
        let ready = matches!(
            self.nodes[source].kind,
            NodeKind::Machine {
                linking: Linking::Ready,
                ..
            }
        );
        if !ready || source == target {
            return None;
        }
        let own = self
            .links()
            .find(|(_, edge)| edge.from == source && edge.to == target);
        let renews = own.is_some_and(|(_, edge)| {
            matches!(&edge.kind, EdgeKind::Link { health, .. } if *health != Health::Expired)
        });
        let path = match &self.nodes[target].kind {
            NodeKind::Client => return None,
            NodeKind::Machine { mintable: true, .. } => OfferPath::CodeLess,
            NodeKind::Machine { .. } => OfferPath::PairingCode,
            NodeKind::Target { .. } => {
                let known = matches!(
                    self.nodes[source].kind,
                    NodeKind::Machine {
                        outgoing: Outgoing::Loaded(_),
                        ..
                    }
                );
                let through = self.links().find(|(_, edge)| {
                    let reachable = matches!(
                        &edge.kind,
                        EdgeKind::Link { health: Health::Reachable { .. }, link }
                            if link.access == Access::FullAccess
                    );
                    let manages = matches!(
                        self.nodes[edge.from].kind,
                        NodeKind::Machine {
                            manages_access: true,
                            ..
                        }
                    );
                    known && edge.to == target && edge.from != source && reachable && manages
                });
                through.map_or(OfferPath::PairingCode, |(_, edge)| {
                    OfferPath::Through(edge.from)
                })
            }
        };
        Some(Offer { path, renews })
    }

    /// `fleetLinkAction`: a drop on a ticked machine, or a press of the handle while others are
    /// ticked, links to all of them. Anything else is one link.
    pub fn link_action(
        &self,
        ticked: &BTreeSet<String>,
        source: usize,
        target: Option<usize>,
    ) -> Option<LinkAction> {
        let NodeKind::Machine {
            linking: Linking::Ready,
            ..
        } = self.nodes[source].kind
        else {
            return None;
        };
        if target.is_none_or(|target| ticked.contains(&self.nodes[target].id)) {
            let picked: Vec<usize> = (1..self.nodes.len())
                .filter(|node| *node != source && ticked.contains(&self.nodes[*node].id))
                .collect();
            let known = |node: &usize| matches!(self.nodes[*node].kind, NodeKind::Machine { .. });
            match picked.as_slice() {
                [] => {}
                _ if picked.iter().any(known) => return Some(LinkAction::Batch(picked)),
                [only] => return Some(LinkAction::Single(Some(*only))),
                _ => return Some(LinkAction::CodeOnly(picked)),
            }
        }
        match target {
            None => Some(LinkAction::Single(None)),
            Some(target) => (self.offer(source, target)).map(|_| LinkAction::Single(Some(target))),
        }
    }

    pub fn node(&self, id: &str) -> Option<usize> {
        self.nodes.iter().position(|node| node.id == id)
    }

    pub fn links(&self) -> impl Iterator<Item = (usize, &Edge)> {
        (self.edges.iter().enumerate()).filter(|(_, edge)| edge.access().is_some())
    }

    /// Whether the edge's line is drawn as the other half of its two-way link.
    /// The id of the edge the map draws for a link: a two-way pair is one line.
    pub fn drawn(&self, edge: usize) -> &str {
        let back = self.reverse.get(&edge).copied();
        &self.edges[back.map_or(edge, |back| back.min(edge))].id
    }

    pub fn is_drawn_by_reverse(&self, edge: usize) -> bool {
        (self.reverse.get(&edge)).is_some_and(|back| *back < edge)
    }

    /// `fleetSummary`: the machines and their links, or `None` while the total is not known.
    pub fn summary(&self) -> (usize, Option<usize>, bool) {
        let mut outgoing = self.nodes.iter().filter_map(|node| match &node.kind {
            NodeKind::Machine { outgoing, .. } => Some(outgoing),
            _ => None,
        });
        let (mut loading, mut loaded, mut failed) = (false, false, false);
        for state in &mut outgoing {
            loading |= *state == Outgoing::Loading;
            loaded |= matches!(state, Outgoing::Loaded(_));
            failed |= matches!(state, Outgoing::Failed(_));
        }
        let known = loaded && !loading && !failed;
        (
            self.nodes.len() - 1,
            known.then(|| self.links().count()),
            loading,
        )
    }

    /// `fleetNeighborhood`: what the focused nodes or edge touch, one hop only, and the routes to
    /// the machines that hold those links.
    pub fn neighborhood(&self, focus: &str) -> (HashSet<usize>, HashSet<usize>) {
        let (mut nodes, mut edges, mut sources) = (HashSet::new(), HashSet::new(), HashSet::new());
        let node = self.node(focus);
        let edge = self.edges.iter().position(|edge| edge.id == focus);
        for (index, item) in self.edges.iter().enumerate() {
            let touches = match (node, edge) {
                (Some(node), _) => item.from == node || item.to == node,
                (_, Some(edge)) => {
                    index == edge || self.reverse.get(&edge).is_some_and(|back| *back == index)
                }
                _ => false,
            };
            if !touches {
                continue;
            }
            edges.insert(index);
            nodes.extend([item.from, item.to]);
            if item.access().is_some() && node.is_none_or(|node| item.to == node) {
                sources.insert(item.from);
            }
        }
        for (index, item) in self.edges.iter().enumerate() {
            if item.access().is_none() && sources.contains(&item.to) {
                edges.insert(index);
                nodes.insert(item.from);
            }
        }
        nodes.extend(node);
        (nodes, edges)
    }

    /// `fleetSearch`: machines whose name holds the query, in name order.
    pub fn search(&self, query: &str) -> Vec<usize> {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            return Vec::new();
        }
        let mut found: Vec<usize> = (1..self.nodes.len())
            .filter(|node| self.nodes[*node].label.to_lowercase().contains(&query))
            .collect();
        found.sort_by(|a, b| natural_cmp(&self.nodes[*a].label, &self.nodes[*b].label));
        found
    }
}

impl Edge {
    pub fn access(&self) -> Option<Access> {
        match &self.kind {
            EdgeKind::Link { link, .. } => Some(link.access),
            EdgeKind::Route { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn contains(&self, (x, y): Point) -> bool {
        x >= self.x && x <= self.x + self.width && y >= self.y && y <= self.bottom()
    }

    fn bottom(&self) -> f32 {
        self.y + self.height
    }

    /// Whether the two come closer than `gap`.
    fn meets(&self, other: &Self, gap: f32) -> bool {
        other.x < self.x + self.width + gap
            && self.x < other.x + other.width + gap
            && other.y < self.bottom() + gap
            && self.y < other.bottom() + gap
    }
}

pub type Point = (f32, f32);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Line(Point),
    Quad(Point, Point),
    Cubic(Point, Point, Point),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Path {
    pub start: Point,
    pub steps: Vec<Step>,
}

impl Path {
    /// An elbow cut halfway along its vertical run, both halves leading away from the cut, so
    /// each ends at its own machine; `None` for a line without one.
    pub fn halves(&self) -> Option<(Self, Self)> {
        let [
            Step::Line(lead),
            Step::Quad(c1, turned),
            Step::Line(down),
            Step::Quad(c2, out),
            Step::Line(end),
        ] = self.steps[..]
        else {
            return None;
        };
        let start = (turned.0, f32::midpoint(turned.1, down.1));
        let half = |steps| Self { start, steps };
        Some((
            half(vec![
                Step::Line(turned),
                Step::Quad(c1, lead),
                Step::Line(self.start),
            ]),
            half(vec![Step::Line(down), Step::Quad(c2, out), Step::Line(end)]),
        ))
    }

    /// How far the point is from the line.
    pub fn distance(&self, (px, py): Point) -> f32 {
        const PIECES: u8 = 12;
        let mut from = self.start;
        let mut nearest = f32::INFINITY;
        let mut reach = |a: Point, b: Point| {
            let (dx, dy) = (b.0 - a.0, b.1 - a.1);
            let length = (dx * dx + dy * dy).max(f32::EPSILON);
            let t = (((px - a.0) * dx + (py - a.1) * dy) / length).clamp(0., 1.);
            nearest = nearest.min((a.0 + dx * t - px).hypot(a.1 + dy * t - py));
        };
        for step in &self.steps {
            let (c1, c2, to) = match *step {
                Step::Line(to) => {
                    reach(from, to);
                    from = to;
                    continue;
                }
                Step::Quad(control, to) => (control, control, to),
                Step::Cubic(c1, c2, to) => (c1, c2, to),
            };
            let mut last = from;
            for piece in 1..=PIECES {
                let t = f32::from(piece) / f32::from(PIECES);
                let u = 1. - t;
                let at = |a: f32, b: f32, c: f32, d: f32| {
                    u * u * u * a + 3. * u * u * t * b + 3. * u * t * t * c + t * t * t * d
                };
                let next = (at(from.0, c1.0, c2.0, to.0), at(from.1, c1.1, c2.1, to.1));
                reach(last, next);
                last = next;
            }
            from = to;
        }
        nearest
    }
}

/// Where a link names its access. `right` is the way it grows from its lane; `on_demand` names one
/// with no clear place, shown only while its link is in focus.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Badge {
    pub rect: Rect,
    pub right: bool,
    pub on_demand: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Wire {
    Route {
        path: Path,
        pill: Rect,
    },
    /// Arrowheads point right, with their tips here; a two-way link has one at each end.
    Link {
        path: Path,
        tip: Point,
        back_tip: Option<Point>,
        badge: Option<Badge>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    /// Beside [`Graph::nodes`].
    pub nodes: Vec<Rect>,
    /// Beside [`Graph::edges`]; `None` for the half of a two-way link its other half draws.
    pub wires: Vec<Option<Wire>>,
    /// The columns' left edges: the machines, and those known only through links.
    pub machines_x: Option<f32>,
    pub targets_x: Option<f32>,
    pub width: f32,
    pub height: f32,
}

const HEADER: f32 = 28.;
const CLIENT_HEIGHT: f32 = 44.;
const PILL_HEIGHT: f32 = 18.;
const ROUTE_PITCH: f32 = 22.;
const PILL_OVERHANG: f32 = 9.;
const TARGET_HEIGHT: f32 = 44.;
const GROUP_GAP: f32 = 28.;
const BAY_GAP: f32 = 12.;
const LANE_STEP: f32 = 14.;
const LANE_CLEARANCE: f32 = 10.;
const ARROW: f32 = 6.;
const ENTRY_PITCH: f32 = 14.;
const PORT_FIRST: f32 = 10.;
const PORT_PITCH: f32 = 12.;
const PORT_MARGIN: f32 = 4.;
const CORNER: f32 = 8.;

/// Every horizontal measure the map can give up or take.
#[derive(Clone, Copy)]
struct Metrics {
    app: f32,
    wire: f32,
    pill: f32,
    pill_gap: f32,
    card: f32,
    target: f32,
    link_run: f32,
    lane_first: f32,
    between_first: f32,
    between_last: f32,
}

const REGULAR: Metrics = Metrics {
    app: 136.,
    wire: 72.,
    pill: 82.,
    pill_gap: 20.,
    card: 164.,
    target: 188.,
    link_run: 92.,
    lane_first: 24.,
    between_first: 16.,
    between_last: 6.,
};
const COMPACT: Metrics = Metrics {
    app: 124.,
    wire: 28.,
    pill: 72.,
    pill_gap: 14.,
    card: 148.,
    target: 146.,
    link_run: 36.,
    lane_first: 18.,
    between_first: 14.,
    between_last: 4.,
};
const ROOMY: Metrics = Metrics {
    app: 148.,
    wire: 112.,
    pill: 88.,
    pill_gap: 26.,
    card: 180.,
    target: 220.,
    link_run: 132.,
    lane_first: 24.,
    between_first: 16.,
    between_last: 6.,
};

fn mix(from: Metrics, to: Metrics, t: f32) -> Metrics {
    let at = |from: f32, to: f32| (from + (to - from) * t).floor();
    Metrics {
        app: at(from.app, to.app),
        wire: at(from.wire, to.wire),
        pill: at(from.pill, to.pill),
        pill_gap: at(from.pill_gap, to.pill_gap),
        card: at(from.card, to.card),
        target: at(from.target, to.target),
        link_run: at(from.link_run, to.link_run),
        lane_first: at(from.lane_first, to.lane_first),
        between_first: at(from.between_first, to.between_first),
        between_last: at(from.between_last, to.between_last),
    }
}

/// Horizontal, a vertical run at `via`, then horizontal again, with rounded turns.
fn elbow(start: Point, via: f32, end: Point) -> Path {
    let ((x0, y0), (x1, y1)) = (start, end);
    let dy = y1 - y0;
    if dy.abs() < 1. {
        return Path {
            start,
            steps: vec![Step::Line((x1, y0))],
        };
    }
    let r = CORNER
        .min(dy.abs() / 2.)
        .min((via - x0).abs())
        .min((x1 - via).abs());
    let sy = dy.signum();
    let into = (via - x0).signum();
    let out = (x1 - via).signum();
    Path {
        start,
        steps: vec![
            Step::Line((via - into * r, y0)),
            Step::Quad((via, y0), (via, y0 + sy * r)),
            Step::Line((via, y1 - sy * r)),
            Step::Quad((via, y1), (via + out * r, y1)),
            Step::Line(end),
        ],
    }
}

/// Straight to `fan`, across any lanes so they only ever meet it square, then a curve.
fn s_curve(start: Point, end: Point, fan: f32) -> Path {
    let ((x0, y0), (x1, y1)) = (start, end);
    // A short run bends within itself, so it still arrives level instead of doubling back.
    let reach = ((x1 - fan) * 0.6).min(24.).max((x1 - fan) / 2.);
    let mut steps = Vec::with_capacity(2);
    if fan > x0 {
        steps.push(Step::Line((fan, y0)));
    }
    steps.push(Step::Cubic((fan + reach, y0), (x1 - reach, y1), end));
    Path { start, steps }
}

/// A machine known only through links, and the links into it, upper host first.
struct Item {
    node: usize,
    links: Vec<usize>,
}

/// One host's vertical run to a row of shared machines, kept to itself for its whole span.
struct Lane {
    from: f32,
    to: f32,
    branches: Vec<f32>,
    links: Vec<usize>,
    index: usize,
}

/// Puts `item` in the first lane where it clashes with none, and says which.
fn first_free<T>(lanes: &mut Vec<Vec<T>>, item: T, clash: impl Fn(&T, &T) -> bool) -> usize {
    let free = (lanes.iter()).position(|lane| !lane.iter().any(|other| clash(other, &item)));
    let index = free.unwrap_or(lanes.len());
    if index == lanes.len() {
        lanes.push(Vec::new());
    }
    lanes[index].push(item);
    index
}

pub const FIT_MAX_SCALE: f32 = 1.15;

/// The margin the fit leaves around the map.
fn padding(canvas_width: f32) -> f32 {
    if canvas_width < 720. { 16. } else { 28. }
}

impl Layout {
    /// The map at the width it is given: it gives up gutters, wire runs and card width before the
    /// fit has to shrink it, and takes more of each on a wide canvas, up to a point.
    pub fn new(graph: &Graph, canvas_width: f32) -> Self {
        // Steps, so dragging a window edge relays it rarely.
        let canvas_width = (canvas_width / 16.).floor() * 16.;
        let regular = Self::at(graph, REGULAR);
        let room = canvas_width - padding(canvas_width) * 2.;
        let narrow = room < regular.width;
        let wanted = if narrow { room } else { room / FIT_MAX_SCALE };
        if !narrow && wanted <= regular.width {
            return regular;
        }
        let limit = if narrow { COMPACT } else { ROOMY };
        let end = Self::at(graph, limit);
        if (narrow && end.width >= wanted) || (!narrow && end.width <= wanted) {
            return end;
        }
        let t = (wanted - regular.width) / (end.width - regular.width);
        Self::at(graph, mix(REGULAR, limit, t))
    }

    fn scale(&self, width: f32) -> f32 {
        let across = (width - padding(width) * 2.) / self.width.max(1.);
        across.clamp(0.01, FIT_MAX_SCALE)
    }

    /// `fleetCanvasHeight`.
    pub fn canvas_height(&self, width: f32) -> f32 {
        let wanted = (self.height * self.scale(width) + padding(width) * 2.).ceil();
        wanted.clamp(180., 840.)
    }

    /// `fitFleetLayout`: the scale and offset that center the whole map in the canvas.
    pub fn fit(&self, width: f32, height: f32) -> (f32, Point) {
        let down = (height - padding(width) * 2.) / self.height.max(1.);
        let scale = self.scale(width).min(down.max(0.01));
        let offset = (
            (width - self.width * scale) / 2.,
            (height - self.height * scale) / 2.,
        );
        (scale, offset)
    }

    /// `layoutFleetGraphAt`: links to machines seen only through a link run right of the machines,
    /// links between two machines left of them, each on its own lane.
    #[allow(clippy::too_many_lines)]
    fn at(graph: &Graph, metrics: Metrics) -> Self {
        let mut nodes = vec![Rect::default(); graph.nodes.len()];
        let mut wires: Vec<Option<Wire>> = vec![None; graph.edges.len()];
        let hosts: Vec<usize> = (graph.nodes.iter().enumerate())
            .filter(|(_, node)| matches!(node.kind, NodeKind::Machine { .. }))
            .map(|(index, _)| index)
            .collect();
        let routes_of = |host: usize| {
            (graph.edges.iter().enumerate())
                .filter(move |(_, edge)| edge.access().is_none() && edge.to == host)
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        };
        let access = |edge: usize| graph.edges[edge].access();
        let label = |node: usize| graph.nodes[node].label.as_str();
        // Hosts come first in the graph, in the order they are drawn.
        let is_host = |node: usize| node >= 1 && node <= hosts.len();

        let mut items: Vec<Item> = (hosts.len() + 1..graph.nodes.len())
            .map(|node| {
                let into = graph.links().filter(|(_, edge)| edge.to == node);
                let mut links: Vec<usize> = into.map(|(index, _)| index).collect();
                links.sort_by_key(|link| graph.edges[*link].from);
                Item { node, links }
            })
            .collect();
        // One host's own machines sit beside it, widest access first; those several hosts link to
        // sit below the middle one of them.
        #[allow(clippy::cast_precision_loss)]
        let mean = |item: &Item| {
            let sum: usize = item.links.iter().map(|link| graph.edges[*link].from).sum();
            sum as f32 / item.links.len() as f32
        };
        items.sort_by(|a, b| {
            let by_access = || access(b.links[0]).cmp(&access(a.links[0]));
            let shared = (a.links.len() > 1, b.links.len() > 1);
            (shared.0.cmp(&shared.1))
                .then_with(|| {
                    if shared.0 {
                        mean(a).total_cmp(&mean(b))
                    } else {
                        by_access()
                    }
                })
                .then_with(|| natural_cmp(label(a.node), label(b.node)))
        });
        let mut rows: Vec<(Vec<usize>, Vec<&Item>)> = Vec::new();
        let mut shared_row = false;
        for host in &hosts {
            let linked = (graph.links()).any(|(_, edge)| edge.from == *host || edge.to == *host);
            if shared_row && !linked {
                if let Some(row) = rows.last_mut() {
                    row.0.push(*host);
                }
                continue;
            }
            let from = |link: usize| graph.edges[link].from;
            let own = |item: &&Item| item.links.len() == 1 && from(item.links[0]) == *host;
            let below = |item: &&Item| {
                item.links.len() > 1 && from(item.links[(item.links.len() - 1) / 2]) == *host
            };
            rows.push((vec![*host], items.iter().filter(own).collect()));
            let band: Vec<&Item> = items.iter().filter(below).collect();
            shared_row = !band.is_empty();
            if shared_row {
                rows.push((Vec::new(), band));
            }
        }

        // Links between machines: shorter ones take the lanes nearer the cards, and two share a
        // lane when no host lies between both pairs, so a chain of links reads as one line.
        let span = |link: usize| {
            let edge = &graph.edges[link];
            (edge.from.min(edge.to), edge.from.max(edge.to))
        };
        let mut between: Vec<usize> = (graph.links())
            .filter(|(index, edge)| is_host(edge.to) && !graph.is_drawn_by_reverse(*index))
            .map(|(index, _)| index)
            .collect();
        between.sort_by(|a, b| {
            let reach = |link: usize| span(link).1 - span(link).0;
            (reach(*a).cmp(&reach(*b))).then_with(|| graph.edges[*a].id.cmp(&graph.edges[*b].id))
        });
        let mut between_lanes: Vec<Vec<usize>> = Vec::new();
        let lane_of: HashMap<usize, usize> = (between.iter())
            .map(|link| {
                let clash =
                    |a: &usize, b: &usize| span(*a).0.max(span(*b).0) < span(*a).1.min(span(*b).1);
                (*link, first_free(&mut between_lanes, *link, clash))
            })
            .collect();
        // Such a link meets a card above its routes when the other machine is above, below them
        // when it is below. Links out on a side share one port, each arrowhead has its own.
        let two_way = |link: usize| graph.reverse.contains_key(&link);
        let mut leaves: HashSet<(usize, bool)> = HashSet::new();
        let mut arrivals: HashMap<(usize, bool), Vec<usize>> = HashMap::new();
        for link in &between {
            let edge = &graph.edges[*link];
            let down = edge.to > edge.from;
            if two_way(*link) {
                arrivals.entry((edge.from, down)).or_default().push(*link);
            } else {
                leaves.insert((edge.from, down));
            }
            arrivals.entry((edge.to, !down)).or_default().push(*link);
        }
        for ports in arrivals.values_mut() {
            ports.sort_by_key(|link| std::cmp::Reverse(lane_of[link]));
        }
        let card_height = |host: usize| {
            if label(host).encode_utf16().count() > 13 {
                68.
            } else {
                56.
            }
        };
        #[allow(clippy::cast_precision_loss)]
        let count = |count: usize| count as f32;
        let entry_pitch = |routes: usize| {
            if routes < 2 {
                0.
            } else {
                (10. / count(routes - 1)).min(4.)
            }
        };
        let extent = |routes: usize| (count(routes.max(1)) - 1.) * entry_pitch(routes) * 0.5;
        let place = |host: usize| {
            let pills = (count(routes_of(host).len().max(1)) - 1.) * ROUTE_PITCH + PILL_HEIGHT;
            f32::max(card_height(host), pills - PILL_OVERHANG * 2.)
        };
        let item_height =
            |item: &Item| TARGET_HEIGHT.max(20. + (count(item.links.len()) - 1.) * ENTRY_PITCH);

        let pill_x = metrics.app + metrics.wire;
        let lanes_width = if between_lanes.is_empty() {
            0.
        } else {
            metrics.between_last
                + (count(between_lanes.len()) - 1.) * LANE_STEP
                + metrics.between_first
        };
        let card_x = pill_x + metrics.pill + metrics.pill_gap + lanes_width;
        let card_right = card_x + metrics.card;

        let mut centers: HashMap<usize, f32> = HashMap::new();
        let mut entry_y: HashMap<usize, f32> = HashMap::new();
        let mut y = HEADER;
        for (row_hosts, row_items) in &rows {
            let total = |heights: Vec<f32>, gap: f32| {
                heights.iter().map(|height| height + gap).sum::<f32>() - gap
            };
            let cards = total(
                row_hosts.iter().map(|host| place(*host)).collect(),
                GROUP_GAP,
            );
            let bay = total(
                row_items.iter().map(|item| item_height(item)).collect(),
                BAY_GAP,
            );
            let height = cards.max(bay);
            let mut card_y = y + (height - cards) / 2.;
            for host in row_hosts {
                let center = card_y + place(*host) / 2.;
                let own = card_height(*host);
                nodes[*host] = Rect {
                    x: card_x,
                    y: center - own / 2.,
                    width: metrics.card,
                    height: own,
                };
                centers.insert(*host, center);
                card_y += place(*host) + GROUP_GAP;
            }
            let mut item_y = y + (height - bay) / 2.;
            for item in row_items {
                let own = item_height(item);
                nodes[item.node] = Rect {
                    x: 0.,
                    y: item_y,
                    width: metrics.target,
                    height: own,
                };
                for (index, link) in item.links.iter().enumerate() {
                    let offset = count(index) - (count(item.links.len()) - 1.) / 2.;
                    entry_y.insert(*link, item_y + own / 2. + offset * ENTRY_PITCH);
                }
                item_y += own + BAY_GAP;
            }
            y += height + GROUP_GAP;
        }
        let mut height = (HEADER + CLIENT_HEIGHT).max(y - GROUP_GAP);

        // One lane per host for each shared row it reaches.
        let mut lanes: Vec<Lane> = Vec::new();
        for (_, row_items) in &rows {
            if row_items.first().is_none_or(|item| item.links.len() < 2) {
                continue;
            }
            let mut by_host: Vec<(usize, Vec<usize>)> = Vec::new();
            for link in row_items.iter().flat_map(|item| &item.links) {
                let from = graph.edges[*link].from;
                match by_host.iter_mut().find(|(host, _)| *host == from) {
                    Some((_, mine)) => mine.push(*link),
                    None => by_host.push((from, vec![*link])),
                }
            }
            for (host, links) in by_host {
                let from = centers[&host];
                let branches: Vec<f32> = links.iter().map(|link| entry_y[link]).collect();
                let to = (branches.iter()).fold(from, |far, at| {
                    if (at - from).abs() > (far - from).abs() {
                        *at
                    } else {
                        far
                    }
                });
                lanes.push(Lane {
                    from,
                    to,
                    branches,
                    links,
                    index: 0,
                });
            }
        }
        // What `inner` nearer the cards costs in crossings: of two lanes the cheaper goes inside.
        let passes =
            |lane: &Lane, at: f32| at > lane.from.min(lane.to) && at < lane.from.max(lane.to);
        let crossings = |inner: &Lane, outer: &Lane| {
            let turns = inner
                .branches
                .iter()
                .filter(|at| passes(outer, **at))
                .count();
            turns + usize::from(passes(inner, outer.from))
        };
        // Inserted one by one: which of two is cheaper need not be transitive, as sorting asks.
        let length = |lane: &Lane| (lane.to - lane.from).abs();
        let mut ordered: Vec<Lane> = Vec::with_capacity(lanes.len());
        for lane in lanes {
            let after = ordered.iter().rposition(|other| {
                let cost = crossings(other, &lane).cmp(&crossings(&lane, other));
                cost.then(length(other).total_cmp(&length(&lane))).is_le()
            });
            ordered.insert(after.map_or(0, |index| index + 1), lane);
        }
        let mut lanes = ordered;
        let mut taken: Vec<Vec<(f32, f32)>> = Vec::new();
        for lane in &mut lanes {
            let run = (lane.from.min(lane.to), lane.from.max(lane.to));
            lane.index = first_free(&mut taken, run, |other, run| {
                other.0 < run.1 + LANE_CLEARANCE && run.0 - LANE_CLEARANCE < other.1
            });
        }
        let fan_x = if taken.is_empty() {
            card_right
        } else {
            card_right + metrics.lane_first + count(taken.len()) * LANE_STEP
        };
        let bay_x = fan_x + metrics.link_run;
        for item in &items {
            nodes[item.node].x = bay_x;
            for link in &item.links {
                let end = (bay_x - ARROW, entry_y[link]);
                let start = (card_right, centers[&graph.edges[*link].from]);
                let path = match lanes.iter().find(|lane| lane.links.contains(link)) {
                    Some(lane) => {
                        let via = card_right + metrics.lane_first + count(lane.index) * LANE_STEP;
                        elbow(start, via, end)
                    }
                    None => s_curve(start, end, fan_x),
                };
                wires[*link] = Some(Wire::Link {
                    path,
                    tip: (bay_x, entry_y[link]),
                    back_tip: None,
                    badge: None,
                });
            }
        }
        let width = if items.is_empty() {
            fan_x
        } else {
            bay_x + metrics.target
        };

        let client_center = match (hosts.first(), hosts.last()) {
            (Some(first), Some(last)) => f32::midpoint(centers[first], centers[last]),
            _ => HEADER + CLIENT_HEIGHT / 2.,
        };
        nodes[0] = Rect {
            x: 0.,
            y: client_center - CLIENT_HEIGHT / 2.,
            width: metrics.app,
            height: CLIENT_HEIGHT,
        };
        // Wires leave the client a little apart, in the order they arrive, so they never cross.
        // Each route is named in a column beside its card, then closes up into the card's edge.
        let mut routes: Vec<(usize, f32, f32)> = Vec::new();
        for host in &hosts {
            let own = routes_of(*host);
            for (index, edge) in own.iter().enumerate() {
                let offset = count(index) - (count(own.len()) - 1.) / 2.;
                let center = centers[host];
                routes.push((
                    *edge,
                    center + offset * ROUTE_PITCH,
                    center + offset * entry_pitch(own.len()),
                ));
            }
        }
        let pill_right = pill_x + metrics.pill;
        let close_x = pill_right + metrics.pill_gap;
        let last = count(routes.len()) - 1.;
        let fan = (last * 4.).min(CLIENT_HEIGHT - 20.);
        let mut pills = Vec::with_capacity(routes.len());
        for (index, (edge, port, entry)) in routes.iter().enumerate() {
            let start_y = if routes.len() < 2 {
                client_center
            } else {
                client_center + (count(index) / last - 0.5) * fan
            };
            let mut path = s_curve((metrics.app, start_y), (pill_x, *port), metrics.app);
            if (entry - port).abs() > f32::EPSILON {
                let half = metrics.pill_gap / 2.;
                path.steps.push(Step::Line((pill_right, *port)));
                path.steps.push(Step::Cubic(
                    (pill_right + half, *port),
                    (close_x - half, *entry),
                    (close_x, *entry),
                ));
            }
            path.steps.push(Step::Line((card_x, *entry)));
            let pill = Rect {
                x: pill_x,
                y: port - PILL_HEIGHT / 2.,
                width: metrics.pill,
                height: PILL_HEIGHT,
            };
            pills.push(pill);
            height = height.max(pill.bottom());
            wires[*edge] = Some(Wire::Route { path, pill });
        }

        let port_y = |link: usize, host: usize| {
            let edge = &graph.edges[link];
            let other = if edge.from == host {
                edge.to
            } else {
                edge.from
            };
            let down = other > host;
            let into = arrivals.get(&(host, down)).map_or(&[][..], Vec::as_slice);
            let out = usize::from(leaves.contains(&(host, down)));
            let port = if edge.from == host && !two_way(link) {
                0
            } else {
                out + into.iter().position(|other| *other == link).unwrap_or(0)
            };
            let own = extent(routes_of(host).len());
            let room = card_height(host) / 2. - PORT_MARGIN - own - PORT_FIRST;
            let ports = out + into.len();
            let pitch = if ports < 2 {
                0.
            } else {
                PORT_PITCH.min(room / count(ports - 1))
            };
            let side = if down { 1. } else { -1. };
            centers[&host] + side * (own + PORT_FIRST + count(port) * pitch)
        };
        // A link between machines names its access on its own lane, in a gap between two cards that
        // is clear of every lane and every other name, or only while it is in focus.
        let runs: Vec<(usize, f32, f32, f32)> = (between.iter())
            .map(|link| {
                let x = card_x - metrics.between_first - count(lane_of[link]) * LANE_STEP;
                let edge = &graph.edges[*link];
                (*link, x, port_y(*link, edge.from), port_y(*link, edge.to))
            })
            .collect();
        let mut badges: Vec<Rect> = Vec::new();
        for (link, x, from, to) in &runs {
            let (low, high) = span(*link);
            let mut gaps: Vec<f32> = (low..high)
                .flat_map(|host| {
                    [
                        nodes[host].bottom() + GROUP_GAP / 2.,
                        nodes[host + 1].y - GROUP_GAP / 2.,
                    ]
                })
                .collect();
            if graph.edges[*link].to < graph.edges[*link].from {
                gaps.reverse();
            }
            let place = |at: f32, right: bool| Badge {
                rect: Rect {
                    x: if right { x - 5. } else { x + 5. - 120. },
                    y: at - 10.,
                    width: 120.,
                    height: 20.,
                },
                right,
                on_demand: false,
            };
            let options: Vec<Badge> = (gaps.iter())
                .flat_map(|at| [place(*at, true), place(*at, false)])
                .collect();
            let clear = options.iter().find(|badge| {
                let rect = &badge.rect;
                !badges.iter().any(|other| rect.meets(other, 4.))
                    && !pills.iter().any(|pill| rect.meets(pill, 0.))
                    && !runs.iter().any(|(other, x, from, to)| {
                        other != link
                            && *x > rect.x
                            && *x < rect.x + rect.width
                            && from.min(*to) < rect.bottom()
                            && from.max(*to) > rect.y
                    })
            });
            if let Some(badge) = clear {
                badges.push(badge.rect);
            }
            let start = if two_way(*link) {
                card_x - ARROW
            } else {
                card_x
            };
            wires[*link] = Some(Wire::Link {
                path: elbow((start, *from), *x, (card_x - ARROW, *to)),
                tip: (card_x, *to),
                back_tip: two_way(*link).then_some((card_x, *from)),
                badge: clear.copied().or(Some(Badge {
                    on_demand: true,
                    ..options[0]
                })),
            });
        }
        Self {
            nodes,
            wires,
            machines_x: (!hosts.is_empty()).then_some(card_x),
            targets_x: (!items.is_empty()).then_some(bay_x),
            width,
            height,
        }
    }

    /// `nextFleetNode`: the nearest node in a direction. Sideways distance counts double.
    pub fn next(&self, from: usize, horizontal: bool, forward: bool) -> Option<usize> {
        let center = |rect: &Rect| (rect.x + rect.width / 2., rect.y + rect.height / 2.);
        let origin = center(self.nodes.get(from)?);
        let sign = if forward { 1. } else { -1. };
        let score = |rect: &Rect| {
            let at = center(rect);
            let (dx, dy) = (at.0 - origin.0, at.1 - origin.1);
            let (along, across) = if horizontal { (dx, dy) } else { (dy, dx) };
            (sign * along >= 1.).then(|| sign * along + across.abs() * 2.)
        };
        (self.nodes.iter().enumerate())
            .filter(|(index, _)| *index != from)
            .filter_map(|(index, rect)| Some((index, score(rect)?)))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(index, _)| index)
    }
}
