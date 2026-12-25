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

/// Why a machine with no links is folded away: what this app knows of it, never a probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FoldGroup {
    Offline,
    Off,
    Update,
}

impl FoldGroup {
    const ALL: [Self; 3] = [Self::Offline, Self::Off, Self::Update];

    fn id(self) -> &'static str {
        match self {
            Self::Offline => "fold:offline",
            Self::Off => "fold:off",
            Self::Update => "fold:update",
        }
    }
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
    /// The group it joins when the map folds machines away; `None` keeps its card.
    pub fold: Option<FoldGroup>,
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
        fold: Option<FoldGroup>,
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

/// What a stack holds.
#[derive(Clone, Debug, PartialEq)]
pub enum StackKind {
    /// Machines known only through links, all linked from these machines at these levels.
    Targets(Vec<(usize, Access)>),
    /// Machines this app is not connected to and that take part in no link.
    Machines(FoldGroup),
}

/// Machines drawn as one card, each still listed in the details (`FleetStack`).
#[derive(Clone, Debug, PartialEq)]
pub struct Stack {
    pub id: String,
    pub kind: StackKind,
    /// In name order, so the first and last name the range.
    pub members: Vec<usize>,
    /// The links or routes the stack's own lines stand for.
    pub edges: Vec<usize>,
    /// Members every one of whose links answers.
    pub reachable: usize,
    pub expanded: bool,
}

/// Below this many machines a group of link targets is clearer drawn one by one.
const STACK_MIN: usize = 5;
/// Machines fold only once the app knows more than this many.
const FOLD_OVER: usize = 12;
const FOLD_MIN: usize = 3;
/// An open stack draws this many machines at most, then one card for the rest.
const SHOWN_MAX: usize = 24;

impl Stack {
    /// The members an open stack draws; the rest are in the details only.
    pub fn shown(&self) -> &[usize] {
        &self.members[..self.members.len().min(SHOWN_MAX)]
    }

    pub fn hidden(&self) -> usize {
        self.members.len() - self.shown().len()
    }

    /// Some linked machines do not answer: the card grows a line to say how many do.
    pub fn is_partial(&self) -> bool {
        matches!(self.kind, StackKind::Targets(_)) && self.reachable < self.members.len()
    }

    pub fn is_of_machines(&self) -> bool {
        matches!(self.kind, StackKind::Machines(_))
    }

    /// The id the arrow keys know the card for the undrawn machines by.
    pub fn more_id(&self) -> String {
        format!("more:{}", self.id)
    }

    /// What the tray draws: its machines, and one more card when some are left out.
    fn cells(&self) -> usize {
        self.shown().len() + usize::from(self.hidden() > 0)
    }
}

/// Something drawn in a column: a machine, or a stack, by index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spot {
    Node(usize),
    Stack(usize),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Graph {
    pub nodes: Vec<Node>,
    pub edges: Vec<Edge>,
    pub stacks: Vec<Stack>,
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
                    fold: machine.fold,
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
            stacks: Vec::new(),
            reverse,
        }
    }

    /// `fleetStacks`: folds machines into stacks, those named in `expanded` open. A thousand
    /// machines under two hosts cost one card and two lines.
    pub fn fold(mut self, expanded: &HashSet<String>) -> Self {
        let by_label = |a: &usize, b: &usize| {
            let (a, b) = (&self.nodes[*a], &self.nodes[*b]);
            natural_cmp(&a.label, &b.label).then_with(|| a.id.cmp(&b.id))
        };
        // Keyed by the exact set of links in, so the same lines stand for every member.
        let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
        let mut incoming: HashMap<usize, Vec<usize>> = HashMap::new();
        for (index, edge) in self.links() {
            incoming.entry(edge.to).or_default().push(index);
        }
        for links in incoming.values_mut() {
            links.sort_by_key(|link| self.edges[*link].from);
        }
        let empty = Vec::new();
        let into = |node: usize| incoming.get(&node).unwrap_or(&empty);
        for (node, item) in self.nodes.iter().enumerate() {
            if !matches!(item.kind, NodeKind::Target { .. }) {
                continue;
            }
            let links = into(node).iter().map(|link| {
                let edge = &self.edges[*link];
                let access = edge.access().map(|access| format!("{access:?}"));
                format!(
                    "{}:{}",
                    self.nodes[edge.from].id,
                    access.unwrap_or_default()
                )
            });
            let key = format!("stack:{}", links.collect::<Vec<_>>().join("|"));
            match groups.iter_mut().find(|(id, _)| *id == key) {
                Some((_, members)) => members.push(node),
                None => groups.push((key, vec![node])),
            }
        }
        let mut stacks: Vec<Stack> = Vec::new();
        for (id, mut members) in groups {
            if members.len() < STACK_MIN {
                continue;
            }
            members.sort_by(by_label);
            let source = |link: &usize| {
                let edge = &self.edges[*link];
                Some((edge.from, edge.access()?))
            };
            let answers = |link: &usize| {
                let edge = &self.edges[*link].kind;
                matches!(
                    edge,
                    EdgeKind::Link {
                        health: Health::Reachable { .. },
                        ..
                    }
                )
            };
            stacks.push(Stack {
                kind: StackKind::Targets(into(members[0]).iter().filter_map(source).collect()),
                edges: members
                    .iter()
                    .flat_map(|node| into(*node))
                    .copied()
                    .collect(),
                reachable: (members.iter())
                    .filter(|node| into(**node).iter().all(answers))
                    .count(),
                expanded: expanded.contains(&id),
                id,
                members,
            });
        }
        let machines = |node: &&Node| matches!(node.kind, NodeKind::Machine { .. });
        if self.nodes.iter().filter(machines).count() > FOLD_OVER {
            let linked: HashSet<usize> = (self.links())
                .flat_map(|(_, edge)| [edge.from, edge.to])
                .collect();
            for group in FoldGroup::ALL {
                let mut members: Vec<usize> = (self.nodes.iter().enumerate())
                    .filter(|(node, item)| {
                        let own = matches!(&item.kind, NodeKind::Machine { fold, .. } if *fold == Some(group));
                        own && !linked.contains(node)
                    })
                    .map(|(node, _)| node)
                    .collect();
                if members.len() < FOLD_MIN {
                    continue;
                }
                members.sort_by(by_label);
                let route = |edge: &Edge| edge.access().is_none() && members.contains(&edge.to);
                stacks.push(Stack {
                    id: group.id().into(),
                    kind: StackKind::Machines(group),
                    edges: (self.edges.iter().enumerate())
                        .filter(|(_, edge)| route(edge))
                        .map(|(index, _)| index)
                        .collect(),
                    reachable: 0,
                    expanded: expanded.contains(group.id()),
                    members,
                });
            }
        }
        self.stacks = stacks;
        self
    }

    pub fn stack(&self, id: &str) -> Option<usize> {
        self.stacks.iter().position(|stack| stack.id == id)
    }

    pub fn id(&self, spot: Spot) -> &str {
        match spot {
            Spot::Node(node) => &self.nodes[node].id,
            Spot::Stack(stack) => &self.stacks[stack].id,
        }
    }

    pub fn spot(&self, id: &str) -> Option<Spot> {
        (self.node(id).map(Spot::Node)).or_else(|| self.stack(id).map(Spot::Stack))
    }

    /// `First … last`, the range a stack's card names.
    pub fn range(&self, stack: usize) -> String {
        let members = &self.stacks[stack].members;
        let label = |node: Option<&usize>| node.map_or("", |node| self.nodes[*node].label.as_str());
        let (first, last) = (label(members.first()), label(members.last()));
        if first == last {
            first.to_owned()
        } else {
            format!("{first} … {last}")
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
                            if link.access == Access::Full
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

    /// `fleetLinkAction`: a drop on a stack links to its machines; one on a ticked machine, or a
    /// press of the handle while others are ticked, to those. Anything else is one link.
    pub fn link_action(
        &self,
        ticked: &BTreeSet<String>,
        source: usize,
        target: Option<Spot>,
    ) -> Option<LinkAction> {
        let NodeKind::Machine {
            linking: Linking::Ready,
            ..
        } = self.nodes[source].kind
        else {
            return None;
        };
        let batch = |picked: Vec<usize>| {
            let known = |node: &usize| matches!(self.nodes[*node].kind, NodeKind::Machine { .. });
            match picked.as_slice() {
                [] => None,
                _ if picked.iter().any(known) => Some(LinkAction::Batch(picked)),
                [only] => Some(LinkAction::Single(Some(*only))),
                _ => Some(LinkAction::CodeOnly(picked)),
            }
        };
        if let Some(Spot::Stack(stack)) = target {
            let members = self.stacks[stack].members.iter().copied();
            return batch(members.filter(|node| *node != source).collect());
        }
        if target.is_none_or(|target| ticked.contains(self.id(target))) {
            let picked = (1..self.nodes.len())
                .filter(|node| *node != source && ticked.contains(&self.nodes[*node].id));
            if let Some(action) = batch(picked.collect()) {
                return Some(action);
            }
        }
        match target {
            Some(Spot::Node(target)) => {
                (self.offer(source, target)).map(|_| LinkAction::Single(Some(target)))
            }
            _ => Some(LinkAction::Single(None)),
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
        let stack = self.stack(focus).map(|stack| &self.stacks[stack].edges);
        for (index, item) in self.edges.iter().enumerate() {
            let touches = match (node, edge, stack) {
                (Some(node), ..) => item.from == node || item.to == node,
                (_, Some(edge), _) => {
                    index == edge || self.reverse.get(&edge).is_some_and(|back| *back == index)
                }
                (.., Some(edges)) => edges.contains(&index),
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

/// A line a stack draws for all its machines: one host's links, or this app's routes.
#[derive(Clone, Debug, PartialEq)]
pub struct StackLine {
    pub source: Option<(usize, Access)>,
    pub path: Path,
}

/// Where a stack is drawn (`FleetStackGeometry`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StackPlace {
    /// The whole footprint: the sheets of a closed stack, or an open one's card and its tray.
    pub rect: Rect,
    /// The card. Opening the stack leaves it where it is, and the tray grows out below.
    pub face: Rect,
    pub lines: Vec<StackLine>,
    pub tray: Option<Rect>,
    /// In an open stack, the card standing for the machines it does not draw.
    pub more: Option<Rect>,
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
    /// Beside [`Graph::nodes`]; `None` for one only its stack stands for.
    pub nodes: Vec<Option<Rect>>,
    /// Beside [`Graph::stacks`].
    pub stacks: Vec<StackPlace>,
    /// Beside [`Graph::edges`]; `None` for the half of a two-way link its other half draws, and
    /// for what a stack draws.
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
const STACK_HEIGHT: f32 = 50.;
/// What the card adds below its name when some machines do not answer.
pub const STACK_PARTIAL: f32 = 20.;
/// How far the sheets behind a stack's card stick out.
const STACK_LIFT: f32 = 8.;
const CHIP_WIDTH: f32 = 124.;
const CHIP_HEIGHT: f32 = 26.;
const CHIP_MIN_WIDTH: f32 = 60.;
const CHIP_GAP: f32 = 6.;
const FRAME_PAD: f32 = 8.;
const TRAY_GAP: f32 = 4.;
const LINK_RUN_MIN: f32 = 20.;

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

/// A machine known only through links, or a stack of them, and the lines into it, upper host
/// first. A line's key is its link's index, or one past them all for a stack's.
struct Item<'a> {
    spot: Spot,
    label: &'a str,
    access: Option<Access>,
    entries: Vec<(usize, usize)>,
}

/// What an open stack of link targets has to stay within, both read off the map with every stack
/// closed, so opening one neither rescales the map nor moves a column.
#[derive(Clone, Copy)]
struct Room {
    width: f32,
    bay_x: Option<f32>,
}

/// A wire from this app: one route, or all those of a folded group.
#[derive(Clone, Copy)]
enum Way {
    Route(usize),
    Fold(usize),
}

#[allow(clippy::cast_precision_loss)]
fn count(count: usize) -> f32 {
    count as f32
}

fn tray_width(columns: usize) -> f32 {
    FRAME_PAD * 2. + count(columns) * (CHIP_WIDTH + CHIP_GAP) - CHIP_GAP
}

/// What an open stack adds below its card.
fn tray_height(stack: &Stack, columns: usize) -> f32 {
    let rows = count(stack.cells().div_ceil(columns));
    TRAY_GAP + FRAME_PAD * 2. + rows * (CHIP_HEIGHT + CHIP_GAP) - CHIP_GAP
}

/// `trayShape`: the columns and width of an open stack's tray. Machines open one wide, under their
/// card. Link targets take the columns there is room for, and with none to spare two narrow ones.
fn tray_shape(stack: &Stack, metrics: Metrics, room: f32) -> (usize, f32) {
    if stack.is_of_machines() {
        return (1, metrics.card);
    }
    let closed = metrics.target + STACK_LIFT;
    let cells = count(stack.cells());
    let wanted = [2_usize, 3]
        .into_iter()
        .find(|columns| (cells / 2.2).sqrt() <= count(*columns));
    let wanted = wanted.unwrap_or(4);
    let fits = |columns: &usize| tray_width(*columns) <= room;
    if let Some(columns) = (2..=wanted).rev().find(fits) {
        return (columns, closed.max(tray_width(columns)));
    }
    let width = closed.max(room.min(tray_width(2)));
    let narrow = (width - FRAME_PAD * 2. - CHIP_GAP) / 2. < CHIP_MIN_WIDTH;
    (if narrow { 1 } else { 2 }, width)
}

/// One host's vertical run to a row of shared machines, kept to itself for its whole span.
struct Lane {
    from: f32,
    to: f32,
    branches: Vec<f32>,
    keys: Vec<usize>,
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
pub fn fit_padding(canvas_width: f32) -> f32 {
    if canvas_width < 720. { 16. } else { 28. }
}

impl Layout {
    /// The map at the width it is given: it gives up gutters, wire runs and card width before the
    /// fit has to shrink it, and takes more of each on a wide canvas, up to a point.
    pub fn new(graph: &Graph, canvas_width: f32) -> Self {
        // Steps, so dragging a window edge relays it rarely.
        let canvas_width = (canvas_width / 16.).floor() * 16.;
        let room = canvas_width - fit_padding(canvas_width) * 2.;
        let (metrics, closed) = Self::fitted(graph, room);
        if !graph.stacks.iter().any(|stack| stack.expanded) {
            return closed;
        }
        // How much of the map the closed fit shows across: the room a tray has at that scale.
        let shown = room / (room / closed.width).min(FIT_MAX_SCALE);
        let bay_x = closed.targets_x;
        let width = shown - bay_x.unwrap_or(0.);
        Self::at(graph, metrics, Some(Room { width, bay_x }))
    }

    /// The measures the room calls for and the map with every stack closed at them.
    fn fitted(graph: &Graph, room: f32) -> (Metrics, Self) {
        let regular = Self::at(graph, REGULAR, None);
        let narrow = room < regular.width;
        let wanted = if narrow { room } else { room / FIT_MAX_SCALE };
        if !narrow && wanted <= regular.width {
            return (REGULAR, regular);
        }
        let limit = if narrow { COMPACT } else { ROOMY };
        let end = Self::at(graph, limit, None);
        if (narrow && end.width >= wanted) || (!narrow && end.width <= wanted) {
            return (limit, end);
        }
        let t = (wanted - regular.width) / (end.width - regular.width);
        let metrics = mix(REGULAR, limit, t);
        (metrics, Self::at(graph, metrics, None))
    }

    fn scale(&self, width: f32) -> f32 {
        let across = (width - fit_padding(width) * 2.) / self.width.max(1.);
        across.clamp(0.01, FIT_MAX_SCALE)
    }

    /// `fleetCanvasHeight`.
    pub fn canvas_height(&self, width: f32) -> f32 {
        let wanted = (self.height * self.scale(width) + fit_padding(width) * 2.).ceil();
        wanted.clamp(180., 840.)
    }

    /// `fitFleetLayout`: the scale and offset that center the whole map in the canvas.
    pub fn fit(&self, width: f32, height: f32) -> (f32, Point) {
        let down = (height - fit_padding(width) * 2.) / self.height.max(1.);
        let scale = self.scale(width).min(down.max(0.01));
        let offset = (
            (width - self.width * scale) / 2.,
            (height - self.height * scale) / 2.,
        );
        (scale, offset)
    }

    /// `layoutFleetGraphAt`: links to machines seen only through a link run right of the machines,
    /// links between two machines left of them, each on its own lane. Without `room` every stack
    /// is laid out closed.
    #[allow(clippy::too_many_lines)]
    fn at(graph: &Graph, metrics: Metrics, room: Option<Room>) -> Self {
        let mut nodes: Vec<Option<Rect>> = vec![None; graph.nodes.len()];
        let mut stacks = vec![StackPlace::default(); graph.stacks.len()];
        let mut wires: Vec<Option<Wire>> = vec![None; graph.edges.len()];
        let folds: Vec<usize> = (0..graph.stacks.len())
            .filter(|stack| graph.stacks[*stack].is_of_machines())
            .collect();
        let folded: HashSet<usize> = (folds.iter())
            .flat_map(|stack| &graph.stacks[*stack].members)
            .copied()
            .collect();
        let hosts: Vec<usize> = (graph.nodes.iter().enumerate())
            .filter(|(node, item)| {
                matches!(item.kind, NodeKind::Machine { .. }) && !folded.contains(node)
            })
            .map(|(index, _)| index)
            .collect();
        // Hosts are drawn in the graph's order.
        let position: HashMap<usize, usize> = (hosts.iter().enumerate())
            .map(|(position, host)| (*host, position))
            .collect();
        let routes_of = |host: usize| {
            (graph.edges.iter().enumerate())
                .filter(move |(_, edge)| edge.access().is_none() && edge.to == host)
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        };
        let label = |node: usize| graph.nodes[node].label.as_str();

        let mut keys = graph.edges.len()..;
        let mut items: Vec<Item> = Vec::new();
        for (index, stack) in graph.stacks.iter().enumerate() {
            let StackKind::Targets(sources) = &stack.kind else {
                continue;
            };
            items.push(Item {
                spot: Spot::Stack(index),
                label: label(stack.members[0]),
                access: sources.first().map(|(_, access)| *access),
                entries: (sources.iter())
                    .filter_map(|(from, _)| Some((keys.next()?, *from)))
                    .collect(),
            });
        }
        let stacked: HashSet<usize> = (graph.stacks.iter())
            .flat_map(|stack| &stack.members)
            .copied()
            .collect();
        for (node, item) in graph.nodes.iter().enumerate() {
            if !matches!(item.kind, NodeKind::Target { .. }) || stacked.contains(&node) {
                continue;
            }
            let into = graph.links().filter(|(_, edge)| edge.to == node);
            let mut entries: Vec<(usize, usize)> =
                into.map(|(index, edge)| (index, edge.from)).collect();
            entries.sort_by_key(|(_, from)| *from);
            items.push(Item {
                spot: Spot::Node(node),
                label: &item.label,
                access: entries
                    .first()
                    .and_then(|(link, _)| graph.edges[*link].access()),
                entries,
            });
        }
        // One host's own machines sit beside it, stacks first, then widest access; those several
        // hosts link to sit below the middle one of them.
        let mean = |item: &Item| {
            let sum: usize = item.entries.iter().map(|(_, from)| position[from]).sum();
            count(sum) / count(item.entries.len())
        };
        items.sort_by(|a, b| {
            let own = || {
                let single = |item: &Item| matches!(item.spot, Spot::Node(_));
                (single(a).cmp(&single(b))).then_with(|| b.access.cmp(&a.access))
            };
            let shared = (a.entries.len() > 1, b.entries.len() > 1);
            (shared.0.cmp(&shared.1))
                .then_with(|| {
                    if shared.0 {
                        mean(a).total_cmp(&mean(b))
                    } else {
                        own()
                    }
                })
                .then_with(|| natural_cmp(a.label, b.label))
                .then_with(|| graph.id(a.spot).cmp(graph.id(b.spot)))
        });
        let mut rows: Vec<(Vec<Spot>, Vec<&Item>)> = Vec::new();
        let mut shared_row = false;
        for host in &hosts {
            let linked = (graph.links()).any(|(_, edge)| edge.from == *host || edge.to == *host);
            if shared_row && !linked {
                if let Some(row) = rows.last_mut() {
                    row.0.push(Spot::Node(*host));
                }
                continue;
            }
            let own = |item: &&Item| item.entries.len() == 1 && item.entries[0].1 == *host;
            let below = |item: &&Item| {
                item.entries.len() > 1 && item.entries[(item.entries.len() - 1) / 2].1 == *host
            };
            rows.push((vec![Spot::Node(*host)], items.iter().filter(own).collect()));
            let band: Vec<&Item> = items.iter().filter(below).collect();
            shared_row = !band.is_empty();
            if shared_row {
                rows.push((Vec::new(), band));
            }
        }
        for stack in folds {
            match rows.last_mut().filter(|_| shared_row) {
                Some(row) => row.0.push(Spot::Stack(stack)),
                None => rows.push((vec![Spot::Stack(stack)], Vec::new())),
            }
        }

        // Links between machines: shorter ones take the lanes nearer the cards, and two share a
        // lane when no host lies between both pairs, so a chain of links reads as one line.
        let span = |link: usize| {
            let edge = &graph.edges[link];
            let (from, to) = (position[&edge.from], position[&edge.to]);
            (from.min(to), from.max(to))
        };
        let mut between: Vec<usize> = (graph.links())
            .filter(|(index, edge)| {
                position.contains_key(&edge.to) && !graph.is_drawn_by_reverse(*index)
            })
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
            let down = position[&edge.to] > position[&edge.from];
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
        let entry_pitch = |routes: usize| {
            if routes < 2 {
                0.
            } else {
                (10. / count(routes - 1)).min(4.)
            }
        };
        let extent = |routes: usize| (count(routes.max(1)) - 1.) * entry_pitch(routes) * 0.5;
        let tray = |stack: &Stack| tray_shape(stack, metrics, room.map_or(0., |room| room.width));
        // What an open stack adds to the place it takes closed.
        let opened = |spot: Spot| match (spot, room) {
            (Spot::Stack(stack), Some(_)) if graph.stacks[stack].expanded => {
                tray_height(&graph.stacks[stack], tray(&graph.stacks[stack]).0)
            }
            _ => 0.,
        };
        let place = |spot: Spot| match spot {
            Spot::Node(host) => {
                let pills = (count(routes_of(host).len().max(1)) - 1.) * ROUTE_PITCH + PILL_HEIGHT;
                f32::max(card_height(host), pills - PILL_OVERHANG * 2.)
            }
            Spot::Stack(_) => STACK_HEIGHT + STACK_LIFT,
        };
        // Tall enough that each line in keeps its own entry.
        let item_height = |item: &Item| {
            let lines = 20. + (count(item.entries.len()) - 1.) * ENTRY_PITCH;
            match item.spot {
                Spot::Node(_) => TARGET_HEIGHT.max(lines),
                Spot::Stack(stack) => {
                    let partial = graph.stacks[stack].is_partial();
                    let least = STACK_HEIGHT + if partial { STACK_PARTIAL } else { 0. };
                    lines.max(least) + STACK_LIFT
                }
            }
        };
        // An open stack's card and tray, with its machines placed in the tray.
        let mut set_stack = |stack: usize, closed: Rect, face: Rect, open: bool| {
            let item = &graph.stacks[stack];
            if !open {
                stacks[stack] = StackPlace {
                    rect: closed,
                    face,
                    ..StackPlace::default()
                };
                return;
            }
            let (columns, width) = tray(item);
            let height = tray_height(item, columns);
            let gaps = count(columns - 1) * CHIP_GAP;
            let chip = (width - FRAME_PAD * 2. - gaps) / count(columns);
            let cell = |index: usize| Rect {
                x: face.x + FRAME_PAD + count(index % columns) * (chip + CHIP_GAP),
                y: face.bottom()
                    + TRAY_GAP
                    + FRAME_PAD
                    + count(index / columns) * (CHIP_HEIGHT + CHIP_GAP),
                width: chip,
                height: CHIP_HEIGHT,
            };
            for (index, member) in item.shown().iter().enumerate() {
                nodes[*member] = Some(cell(index));
            }
            stacks[stack] = StackPlace {
                rect: Rect {
                    width,
                    height: face.height + height,
                    ..face
                },
                face,
                lines: Vec::new(),
                tray: Some(Rect {
                    y: face.bottom() + TRAY_GAP,
                    width,
                    height: height - TRAY_GAP,
                    ..face
                }),
                more: (item.hidden() > 0).then(|| cell(item.shown().len())),
            };
        };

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

        // Rows are spaced as if every stack were closed, so an open one grows down from where its
        // card was and moves only what its tray would otherwise cover.
        let mut centers: HashMap<usize, f32> = HashMap::new();
        let mut cards: HashMap<usize, Rect> = HashMap::new();
        let mut entry_y: HashMap<usize, f32> = HashMap::new();
        let mut placed: Vec<(&Item, f32)> = Vec::new();
        let mut column: Vec<(Spot, f32)> = Vec::new();
        // Each entry's middle with every stack closed: this app's card is set by these.
        let mut rest_centers: Vec<f32> = Vec::new();
        let mut y = HEADER;
        let (mut card_floor, mut bay_floor) = (f32::NEG_INFINITY, f32::NEG_INFINITY);
        for (row_spots, row_items) in &rows {
            let total = |heights: Vec<f32>, gap: f32| {
                heights.iter().map(|height| height + gap).sum::<f32>() - gap
            };
            let column_height = total(
                row_spots.iter().map(|spot| place(*spot)).collect(),
                GROUP_GAP,
            );
            let bay = total(
                row_items.iter().map(|item| item_height(item)).collect(),
                BAY_GAP,
            );
            let height = column_height.max(bay);
            let mut rest_y = y + (height - column_height) / 2.;
            for spot in row_spots {
                let rest = place(*spot);
                let card_y = rest_y.max(card_floor);
                match *spot {
                    Spot::Node(host) => {
                        let center = card_y + rest / 2.;
                        let own = card_height(host);
                        cards.insert(
                            host,
                            Rect {
                                x: card_x,
                                y: center - own / 2.,
                                width: metrics.card,
                                height: own,
                            },
                        );
                        centers.insert(host, center);
                        column.push((*spot, center));
                        rest_centers.push(rest_y + rest / 2.);
                    }
                    Spot::Stack(stack) => {
                        let face = Rect {
                            x: card_x,
                            y: card_y + STACK_LIFT,
                            width: metrics.card - STACK_LIFT,
                            height: STACK_HEIGHT,
                        };
                        let closed = Rect {
                            x: card_x,
                            y: card_y,
                            width: metrics.card,
                            height: rest,
                        };
                        set_stack(stack, closed, face, opened(*spot) > 0.);
                        column.push((*spot, face.y + face.height / 2.));
                        rest_centers.push(rest_y + STACK_LIFT + face.height / 2.);
                    }
                }
                card_floor = card_y + rest + opened(*spot) + GROUP_GAP;
                rest_y += rest + GROUP_GAP;
            }
            let mut rest_y = y + (height - bay) / 2.;
            for item in row_items {
                let item_y = rest_y.max(bay_floor);
                let own = item_height(item);
                let lift = if matches!(item.spot, Spot::Stack(_)) {
                    STACK_LIFT
                } else {
                    0.
                };
                let middle = item_y + f32::midpoint(lift, own);
                for (index, (key, _)) in item.entries.iter().enumerate() {
                    let offset = count(index) - (count(item.entries.len()) - 1.) / 2.;
                    entry_y.insert(*key, middle + offset * ENTRY_PITCH);
                }
                placed.push((item, item_y));
                bay_floor = item_y + own + opened(item.spot) + BAY_GAP;
                rest_y += own + BAY_GAP;
            }
            y += height + GROUP_GAP;
        }
        let mut height = (HEADER + CLIENT_HEIGHT)
            .max(y - GROUP_GAP)
            .max(card_floor - GROUP_GAP)
            .max(bay_floor - BAY_GAP);

        // One lane per host for each shared row it reaches.
        let mut lanes: Vec<Lane> = Vec::new();
        for (_, row_items) in &rows {
            if row_items.first().is_none_or(|item| item.entries.len() < 2) {
                continue;
            }
            let mut by_host: Vec<(usize, Vec<usize>)> = Vec::new();
            for (key, from) in row_items.iter().flat_map(|item| &item.entries) {
                match by_host.iter_mut().find(|(host, _)| host == from) {
                    Some((_, mine)) => mine.push(*key),
                    None => by_host.push((*from, vec![*key])),
                }
            }
            for (host, keys) in by_host {
                let from = centers[&host];
                let branches: Vec<f32> = keys.iter().map(|key| entry_y[key]).collect();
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
                    keys,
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
        // Machines an open stack pushed down can need a lane more. It comes out of the run to
        // their column while that has any to give, so the column stays where it stood.
        let bay_x = match room.and_then(|room| room.bay_x) {
            Some(bay_x) => bay_x.max(fan_x + metrics.link_run.min(LINK_RUN_MIN)),
            None => fan_x + metrics.link_run,
        };
        let mut lines_of: Vec<(usize, Vec<StackLine>)> = Vec::new();
        let line_into = |key: usize, from: usize| {
            let end = (bay_x - ARROW, entry_y[&key]);
            let start = (card_right, centers[&from]);
            match lanes.iter().find(|lane| lane.keys.contains(&key)) {
                Some(lane) => {
                    let via = card_right + metrics.lane_first + count(lane.index) * LANE_STEP;
                    elbow(start, via, end)
                }
                None => s_curve(start, end, fan_x),
            }
        };
        let mut width = fan_x;
        for (item, item_y) in &placed {
            let own = item_height(item);
            match item.spot {
                Spot::Node(node) => {
                    width = width.max(bay_x + metrics.target);
                    let card = Rect {
                        x: bay_x,
                        y: *item_y,
                        width: metrics.target,
                        height: own,
                    };
                    cards.insert(node, card);
                    for (link, from) in &item.entries {
                        wires[*link] = Some(Wire::Link {
                            path: line_into(*link, *from),
                            tip: (bay_x, entry_y[link]),
                            back_tip: None,
                            badge: None,
                        });
                    }
                }
                Spot::Stack(stack) => {
                    let face = Rect {
                        x: bay_x,
                        y: item_y + STACK_LIFT,
                        width: metrics.target,
                        height: own - STACK_LIFT,
                    };
                    let closed = Rect {
                        x: bay_x,
                        y: *item_y,
                        width: metrics.target + STACK_LIFT,
                        height: own,
                    };
                    set_stack(stack, closed, face, opened(item.spot) > 0.);
                    let StackKind::Targets(sources) = &graph.stacks[stack].kind else {
                        continue;
                    };
                    let lines = item
                        .entries
                        .iter()
                        .zip(sources)
                        .map(|((key, from), source)| StackLine {
                            source: Some(*source),
                            path: line_into(*key, *from),
                        });
                    lines_of.push((stack, lines.collect()));
                    width = width.max(
                        bay_x
                            + if opened(item.spot) > 0. {
                                tray(&graph.stacks[stack]).1
                            } else {
                                closed.width
                            },
                    );
                }
            }
        }

        let client_center = match (rest_centers.first(), rest_centers.last()) {
            (Some(first), Some(last)) => f32::midpoint(*first, *last),
            _ => HEADER + CLIENT_HEIGHT / 2.,
        };
        // Wires leave the client a little apart, in the order they arrive, so they never cross. A
        // folded group gets one, whatever its machines' routes are. Each route is named in a
        // column beside its card, then closes up into the card's edge.
        let mut ways: Vec<(Way, f32, f32)> = Vec::new();
        for (spot, center) in &column {
            match *spot {
                Spot::Stack(stack) => ways.push((Way::Fold(stack), *center, *center)),
                Spot::Node(host) => {
                    let own = routes_of(host);
                    for (index, edge) in own.iter().enumerate() {
                        let offset = count(index) - (count(own.len()) - 1.) / 2.;
                        ways.push((
                            Way::Route(*edge),
                            center + offset * ROUTE_PITCH,
                            center + offset * entry_pitch(own.len()),
                        ));
                    }
                }
            }
        }
        let pill_right = pill_x + metrics.pill;
        let close_x = pill_right + metrics.pill_gap;
        let last = count(ways.len()) - 1.;
        let fan = (last * 4.).min(CLIENT_HEIGHT - 20.);
        let mut pills = Vec::with_capacity(ways.len());
        for (index, (way, port, entry)) in ways.iter().enumerate() {
            let start_y = if ways.len() < 2 {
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
            let edge = match *way {
                Way::Route(edge) => edge,
                Way::Fold(stack) => {
                    lines_of.push((stack, vec![StackLine { source: None, path }]));
                    continue;
                }
            };
            let pill = Rect {
                x: pill_x,
                y: port - PILL_HEIGHT / 2.,
                width: metrics.pill,
                height: PILL_HEIGHT,
            };
            pills.push(pill);
            height = height.max(pill.bottom());
            wires[edge] = Some(Wire::Route { path, pill });
        }
        for (stack, lines) in lines_of {
            stacks[stack].lines = lines;
        }
        nodes[0] = Some(Rect {
            x: 0.,
            y: client_center - CLIENT_HEIGHT / 2.,
            width: metrics.app,
            height: CLIENT_HEIGHT,
        });
        for (node, card) in &cards {
            nodes[*node] = Some(*card);
        }

        let port_y = |link: usize, host: usize| {
            let edge = &graph.edges[link];
            let other = if edge.from == host {
                edge.to
            } else {
                edge.from
            };
            let down = position[&other] > position[&host];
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
                    let (above, below) = (cards[&hosts[host]], cards[&hosts[host + 1]]);
                    [above.bottom() + GROUP_GAP / 2., below.y - GROUP_GAP / 2.]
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
            stacks,
            wires,
            machines_x: rows
                .iter()
                .any(|(column, _)| !column.is_empty())
                .then_some(card_x),
            targets_x: (!items.is_empty()).then_some(bay_x),
            width,
            height,
        }
    }

    /// `fleetFocusRects`: what the arrow keys move between, by id: every machine drawn, and each
    /// stack with the card for the machines it leaves out.
    fn focusable(&self, graph: &Graph) -> Vec<(String, Rect)> {
        let nodes = self.nodes.iter().zip(&graph.nodes);
        let nodes = nodes.filter_map(|(rect, node)| Some((node.id.clone(), (*rect)?)));
        let stacks = self.stacks.iter().zip(&graph.stacks);
        let stacks = stacks.flat_map(|(place, stack)| {
            let more = place.more.map(|more| (stack.more_id(), more));
            [Some((stack.id.clone(), place.face)), more]
        });
        nodes.chain(stacks.flatten()).collect()
    }

    /// Where the item the keys are on is, if it is drawn.
    pub fn rect_of(&self, graph: &Graph, id: &str) -> Option<Rect> {
        let mut items = self.focusable(graph).into_iter();
        items.find(|(item, _)| item == id).map(|(_, rect)| rect)
    }

    /// `nextFleetNode`: the nearest item in a direction. Sideways distance counts double.
    pub fn next(
        &self,
        graph: &Graph,
        from: &str,
        horizontal: bool,
        forward: bool,
    ) -> Option<(String, Rect)> {
        let center = |rect: &Rect| (rect.x + rect.width / 2., rect.y + rect.height / 2.);
        let origin = center(&self.rect_of(graph, from)?);
        let sign = if forward { 1. } else { -1. };
        let score = |rect: &Rect| {
            let at = center(rect);
            let (dx, dy) = (at.0 - origin.0, at.1 - origin.1);
            let (along, across) = if horizontal { (dx, dy) } else { (dy, dx) };
            (sign * along >= 1.).then(|| sign * along + across.abs() * 2.)
        };
        (self.focusable(graph).into_iter())
            .filter(|(id, _)| id != from)
            .filter_map(|(id, rect)| Some((score(&rect)?, id, rect)))
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, id, rect)| (id, rect))
    }

    /// The machine or stack drawn at the point.
    pub fn spot_at(&self, at: Point) -> Option<Spot> {
        let node = (self.nodes.iter()).rposition(|rect| rect.is_some_and(|rect| rect.contains(at)));
        let stack = || (self.stacks.iter()).position(|place| place.face.contains(at));
        (node.map(Spot::Node)).or_else(|| stack().map(Spot::Stack))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(name: &str, links: usize, fold: Option<FoldGroup>) -> MachineInput {
        let link = |index: usize| PeerLink {
            environment_id: format!("vm-{index}"),
            label: format!("vm-{index}"),
            urls: Vec::new(),
            access: Access::Full,
            linked_at: String::new(),
            expires_at: "2999-01-01T00:00:00.000Z".into(),
            last_reached_at: None,
            last_error: None,
            status: crate::peer_links::Status::Reachable,
        };
        MachineInput {
            environment_id: name.into(),
            label: name.into(),
            routes: vec![(format!("http://{name}"), RouteState::Standby)],
            outgoing: Outgoing::Loaded((0..links).map(link).collect()),
            linking: Linking::Ready,
            manages_access: true,
            mintable: true,
            fold,
        }
    }

    #[test]
    fn stacks_open_in_place() {
        let mut machines = vec![machine("host", 30, None)];
        machines
            .extend((0..13).map(|index| machine(&format!("off-{index}"), 0, Some(FoldGroup::Off))));
        let graph = |open: &[&str]| {
            let open = open.iter().map(ToString::to_string).collect();
            Graph::new("This device", machines.clone(), 0).fold(&open)
        };
        let closed = graph(&[]);
        let ids: Vec<&str> = closed
            .stacks
            .iter()
            .map(|stack| stack.id.as_str())
            .collect();
        assert_eq!(ids.len(), 2, "{ids:?}");
        assert_eq!(
            (
                closed.stacks[0].members.len(),
                closed.stacks[1].members.len()
            ),
            (30, 13)
        );
        assert_eq!(closed.range(0), "vm-0 … vm-29");
        let shut = Layout::new(&closed, 816.);
        assert_eq!(shut.nodes.iter().flatten().count(), 2);

        let open = graph(&ids);
        let wide = Layout::new(&open, 816.);
        assert_eq!(shut.stacks[0].face, wide.stacks[0].face);
        assert_eq!(
            (shut.machines_x, shut.targets_x),
            (wide.machines_x, wide.targets_x)
        );
        assert_eq!(wide.nodes.iter().flatten().count(), 2 + 24 + 13);
        assert!(wide.stacks[0].more.is_some() && wide.stacks[1].more.is_none());
        // Nothing drawn covers anything else.
        let cards: Vec<Rect> = (wide.nodes.iter().flatten().copied())
            .chain(wide.stacks.iter().map(|place| place.face))
            .chain(wide.stacks.iter().filter_map(|place| place.more))
            .collect();
        for (index, card) in cards.iter().enumerate() {
            assert!(
                cards[index + 1..]
                    .iter()
                    .all(|other| !card.meets(other, 0.))
            );
        }
    }
}
