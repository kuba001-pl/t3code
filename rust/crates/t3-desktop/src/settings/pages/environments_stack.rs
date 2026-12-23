//! A stack on the machines map: its card, its tray and the list of its machines in the details
//! (`FleetScene`'s stacks and `StackDetails`).

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, MouseButton,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px, uniform_list,
};

use super::environments_details::{heading, section};
use super::environments_map::{
    Scene, access_meter, focus_frame, health_glyph, health_tone, machine_of, select,
    toggle_selected, toggle_stack,
};
use super::fleet::{EdgeKind, FoldGroup, Graph, NodeKind, STACK_PARTIAL, Spot, Stack, StackKind};
use crate::i18n::{counted, t};
use crate::peer_links::Health;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::{Tipped, icon};

pub(super) const FILTER: &str = "environments-map-members-search";
const ROW: f32 = 28.;
/// Past this many machines the list scrolls and can be filtered.
const ROWS: usize = 9;

fn group_label(group: FoldGroup) -> &'static str {
    match group {
        FoldGroup::Offline => t("Offline"),
        FoldGroup::Off => crate::i18n::meaning(0x4917_6210_c282_2002, "Switched off"),
        FoldGroup::Update => t("Need an update"),
    }
}

fn machines(count: usize) -> String {
    counted(count, "{n} machine", "{n} machines")
}

fn reachable(count: usize) -> String {
    tr!("{reachable} reachable", reachable = count)
}

/// The sheets, the tray, the card, its toggle and the card for the machines left out.
pub(super) fn cards(
    scene: &Scene<'_>,
    index: usize,
    roving: &str,
    view: &SettingsView,
    cx: &Context<SettingsView>,
) -> Vec<AnyElement> {
    let theme = scene.theme;
    let stack = &scene.graph.stacks[index];
    let place = &scene.layout.stacks[index];
    let face = place.face;
    // How open the stack looks while it opens or closes.
    let open = match scene.fading {
        Some((fading, shown)) if fading == index && stack.expanded => shown,
        Some((fading, shown)) if fading == index => 1. - shown,
        _ => f32::from(u8::from(stack.expanded)),
    };
    let dim = if scene.stack_dimmed(index) { 0.4 } else { 1. };
    let dashed = stack.is_of_machines();
    let mut parts: Vec<AnyElement> = Vec::new();
    if open < 1. {
        for lift in [8., 4.] {
            let sheet = super::fleet::Rect {
                x: face.x + lift,
                y: face.y - lift,
                ..face
            };
            let sheet = scene
                .place(sheet)
                .rounded(scene.n(8.))
                .border_1()
                .when(dashed, Styled::border_dashed)
                .border_color(theme.border)
                .bg(theme.card)
                .opacity(dim * (1. - open));
            parts.push(sheet.into_any_element());
        }
    }
    if let Some(tray) = place.tray {
        let tray = scene
            .place(tray)
            .rounded(scene.n(12.))
            .border_1()
            .border_color(widgets::fade(theme.border, 0.7))
            .bg(theme.foreground.opacity(0.03))
            .opacity(dim * open);
        parts.push(tray.into_any_element());
    }
    parts.push(
        scene
            .place(face)
            .opacity(dim)
            .child(face_card(scene, index, cx))
            .children(ring(scene, index, roving, view))
            .child(toggle(scene, index, cx))
            .into_any_element(),
    );
    if let Some(more) = place.more {
        let id = stack.id.clone();
        let own = stack.more_id();
        let (border, ink) = (theme.foreground.opacity(0.55), theme.foreground);
        let card = div()
            .id(SharedString::from(own.clone()))
            .size_full()
            .flex()
            .items_center()
            .px(scene.n(8.))
            .rounded(scene.n(6.))
            .border_1()
            .border_dashed()
            .border_color(theme.foreground.opacity(0.3))
            .text_size(scene.n(11.))
            .line_height(scene.n(11.))
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(move |style| style.border_color(border).text_color(ink))
            .child(
                div()
                    .truncate()
                    .child(tr!("and {count} more", count = stack.hidden())),
            )
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener({
                let own = own.clone();
                move |this, _, _, cx| {
                    this.map.roving = Some(own.clone());
                    select(this, Some(id.clone()), cx);
                }
            }));
        let focused = (roving == own).then(|| focus_frame(theme.ring, scene.n(6.)));
        parts.push(
            scene
                .place(more)
                .opacity(dim * open)
                .child(card)
                .children(focused)
                .into_any_element(),
        );
    }
    parts
}

/// The ring of a stack that is selected, dropped on, under the arrow keys, or holds the machine
/// the details show.
fn ring(scene: &Scene<'_>, index: usize, roving: &str, view: &SettingsView) -> Option<Div> {
    let theme = scene.theme;
    let stack = &scene.graph.stacks[index];
    let selection = view.map.selection.as_deref();
    let holds = (selection.and_then(|id| scene.graph.node(id)))
        .is_some_and(|node| scene.layout.nodes[node].is_none() && stack.members.contains(&node));
    let over = scene
        .linking
        .is_some_and(|(_, over)| over == Some(Spot::Stack(index)));
    let color = if holds || over || selection == Some(stack.id.as_str()) {
        theme.primary
    } else if roving == stack.id {
        theme.ring
    } else {
        return None;
    };
    Some(focus_frame(color, scene.n(8.)))
}

fn face_card(scene: &Scene<'_>, index: usize, cx: &Context<SettingsView>) -> AnyElement {
    let theme = scene.theme;
    let stack = &scene.graph.stacks[index];
    let count = stack.members.len();
    let range = scene.graph.range(index);
    let muted = theme.muted_foreground;
    let name = |text: String| {
        div()
            .truncate()
            .text_size(scene.n(12.))
            .line_height(scene.n(16.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.foreground)
            .child(text)
    };
    let small = || {
        div()
            .text_size(scene.n(11.))
            .line_height(scene.n(16.))
            .text_color(muted)
    };
    let (title, note) = match &stack.kind {
        StackKind::Machines(group) => {
            let badge = small()
                .flex_none()
                .px(scene.n(6.))
                .rounded_full()
                .bg(theme.muted)
                .child(crate::locale::number(count));
            let title = div()
                .flex()
                .items_center()
                .gap(scene.n(6.))
                .child(name(group_label(*group).into()))
                .child(badge);
            (title, small().truncate().child(range))
        }
        StackKind::Targets(sources) => {
            let ink = theme.foreground.opacity(0.7);
            let meter = match sources.as_slice() {
                [(_, access)] => Some(access_meter(*access, scene.view.scale, ink)),
                _ => None,
            };
            let note = small()
                .flex()
                .items_center()
                .gap(scene.n(6.))
                .children(meter)
                .child(div().whitespace_nowrap().child(machines(count)));
            (name(range), note)
        }
    };
    let partial = stack.is_partial();
    let border = if partial {
        theme.warning.opacity(0.6)
    } else {
        theme.foreground.opacity(0.25)
    };
    let hovered = theme.foreground.opacity(0.5);
    let id = stack.id.clone();
    div()
        .id(SharedString::from(id.clone()))
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded(scene.n(8.))
        .border_1()
        .when(stack.is_of_machines(), Styled::border_dashed)
        .border_color(border)
        .bg(theme.card)
        .cursor_pointer()
        .hover(move |style| style.border_color(hovered))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, window, cx| {
            if let Some(focus) = &this.map.focus {
                window.focus(focus, cx);
            }
            this.map.roving = Some(id.clone());
            toggle_selected(this, &id, cx);
        }))
        .child(
            div()
                .flex()
                .flex_1()
                .flex_col()
                .justify_center()
                .min_w_0()
                .min_h_0()
                .pl(scene.n(10.))
                .pr(scene.n(32.))
                .child(title)
                .child(note),
        )
        .children(partial.then(|| partial_band(scene, stack)))
        .into_any_element()
}

/// The headline of a stack that is partly down: its own band, never cut short.
fn partial_band(scene: &Scene<'_>, stack: &Stack) -> Div {
    let theme = scene.theme;
    #[allow(clippy::cast_precision_loss)]
    let share = stack.reachable as f32 / stack.members.len() as f32;
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap(scene.n(6.))
        .h(scene.n(STACK_PARTIAL))
        .px(scene.n(10.))
        .border_t_1()
        .border_color(theme.warning.opacity(0.3))
        .bg(theme.warning.opacity(0.16))
        .text_size(scene.n(11.))
        .line_height(scene.n(11.))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.warning_foreground)
        .child(icon("triangle-alert", scene.n(12.), theme.warning))
        .child(
            div()
                .flex_none()
                .whitespace_nowrap()
                .child(reachable(stack.reachable)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .h(scene.n(4.))
                .rounded_full()
                .overflow_hidden()
                .bg(theme.warning.opacity(0.25))
                .child(
                    div()
                        .h_full()
                        .w(gpui_kit::relative(share))
                        .rounded_full()
                        .bg(theme.warning),
                ),
        )
}

/// Opens the stack on the map, or closes it.
fn toggle(scene: &Scene<'_>, index: usize, cx: &Context<SettingsView>) -> AnyElement {
    let theme = scene.theme;
    let stack = &scene.graph.stacks[index];
    let face = scene.layout.stacks[index].face;
    let band = if stack.is_partial() {
        STACK_PARTIAL
    } else {
        0.
    };
    let hint = if stack.expanded {
        t("Collapse these machines").to_owned()
    } else if stack.hidden() > 0 {
        tr!(
            "Show the first {shown} machines on the map",
            shown = stack.shown().len()
        )
    } else {
        t("Show each machine on the map").to_owned()
    };
    let glyph = if stack.expanded {
        "fold-vertical"
    } else {
        "unfold-vertical"
    };
    let hover = theme.accent;
    let id = stack.id.clone();
    div()
        .id(SharedString::from(format!("toggle-{id}")))
        .absolute()
        .left(scene.n(face.width - 28.))
        .top(scene.n((face.height - band) / 2. - 11.))
        .size(scene.n(22.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(scene.n(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .occlude()
        .child(icon(glyph, scene.n(14.), theme.muted_foreground))
        .tip(hint)
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_click(cx.listener(move |this, _, _, cx| toggle_stack(this, &id, cx)))
        .into_any_element()
}

/// One row of the list.
#[derive(Clone)]
struct Member {
    id: String,
    label: String,
    /// Its link's access, or why it is not connected.
    detail: String,
    address: Option<String>,
    /// The health of the link that most wants attention, for a machine known through links.
    worst: Option<Health>,
}

fn member(view: &SettingsView, graph: &Graph, node: usize, cx: &gpui_kit::App) -> Member {
    let item = &graph.nodes[node];
    let (detail, address, worst) = if let NodeKind::Target { address } = &item.kind {
        let mut into: Vec<_> = (graph.links())
            .filter(|(_, edge)| edge.to == node)
            .filter_map(|(_, edge)| match &edge.kind {
                EdgeKind::Link { link, health } => Some((link.access, health)),
                EdgeKind::Route { .. } => None,
            })
            .collect();
        into.sort_by_key(|(_, health)| health.rank());
        let detail = match into.as_slice() {
            [(access, _)] => access.about().0.to_owned(),
            links => counted(links.len(), "{n} link in", "{n} links in"),
        };
        let worst = into.first().map(|(_, health)| (*health).clone());
        (detail, address.clone(), worst)
    } else {
        let status =
            machine_of(view, &item.id, cx).map(|machine| super::environments::status(machine).0);
        (status.unwrap_or_default(), None, None)
    };
    Member {
        id: item.id.clone(),
        label: item.label.clone(),
        detail,
        address,
        worst,
    }
}

/// `StackDetails`: every machine a stack stands for, however many. Only the rows in view are
/// drawn, and a machine's own details, with its actions, are one click away.
pub(super) fn details(
    view: &mut SettingsView,
    graph: &Graph,
    index: usize,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Div {
    let stack = &graph.stacks[index];
    let count = stack.members.len();
    let muted = theme.muted_foreground;
    let mut detail = Vec::new();
    match &stack.kind {
        StackKind::Machines(_) => {
            detail.push(counted(count, "{n} environment", "{n} environments"));
            detail.push(t("No links").into());
        }
        StackKind::Targets(sources) => {
            let names = sources
                .iter()
                .map(|(source, _)| graph.nodes[*source].label.as_str());
            detail.push(machines(count));
            detail.push(names.collect::<Vec<_>>().join(", "));
            if let [(_, access)] = sources.as_slice() {
                detail.push(access.about().0.into());
            }
            detail.push(reachable(stack.reachable));
        }
    }
    let label = if stack.expanded {
        t("Collapse")
    } else {
        t("Show on map")
    };
    let id = stack.id.clone();
    let button = widgets::outline_button("environments-map-toggle", None, label, true, theme)
        .on_click(cx.listener(move |this, _, _, cx| toggle_stack(this, &id, cx)));

    let mut shown = stack.members.clone();
    let filter = (count > ROWS).then(|| {
        let found = view.map.found.as_deref().and_then(|id| graph.node(id));
        let initial = found.map_or("", |node| graph.nodes[node].label.as_str());
        let input = view.bare_text_field(
            FILTER,
            initial,
            t("Filter by name"),
            window,
            cx,
            |_, _, _| {},
        );
        let query = view.inputs[FILTER].read(cx).value().to_string();
        let filtering = !query.trim().is_empty();
        if filtering {
            let matching = graph.search(&query);
            shown.retain(|node| matching.contains(node));
        }
        let focused =
            gpui_kit::Focusable::focus_handle(view.inputs[FILTER].read(cx), cx).is_focused(window);
        let field = widgets::field(theme, Some(224.)).child(div().flex_1().min_w_0().child(input));
        let field = if focused {
            widgets::focus_ring(field, theme)
        } else {
            field
        };
        let field = field.on_key_down(cx.listener(
            |this, event: &gpui_kit::KeyDownEvent, window, cx| {
                let input = this.inputs.get(FILTER).cloned();
                if event.keystroke.key == "escape"
                    && !event.keystroke.modifiers.modified()
                    && let Some(input) = input
                    && !input.read(cx).value().is_empty()
                {
                    input.update(cx, |input, cx| input.set_value("", window, cx));
                    cx.stop_propagation();
                    cx.notify();
                }
            },
        ));
        let counts = filtering.then(|| {
            div()
                .text_color(muted)
                .child(tr!("{shown} of {count}", shown = shown.len(), count))
        });
        div()
            .mb(dp(6.))
            .flex()
            .items_center()
            .gap_3()
            .child(field)
            .children(counts)
    });
    #[allow(clippy::cast_precision_loss)]
    let height = shown.len().min(ROWS) as f32 * ROW;
    let handle = view.map.members.clone();
    let base = handle.0.borrow().base_handle.clone();
    let rows = shown.len();
    let theme_ = theme.clone();
    let list = uniform_list(
        "environments-map-members",
        rows,
        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
            let graph = super::environments_map::graph(this, cx);
            let nodes = shown[range].iter();
            let known = nodes.filter(|node| **node < graph.nodes.len());
            let members: Vec<Member> = known.map(|node| member(this, &graph, *node, cx)).collect();
            (members.into_iter())
                .map(|member| row(member, &theme_, cx))
                .collect::<Vec<_>>()
        }),
    )
    .track_scroll(&handle)
    .size_full();
    section()
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_start()
                .justify_between()
                .gap_2()
                .child(heading(graph.range(index), Some(detail.join(" · ")), theme))
                .child(button),
        )
        .children(filter)
        .child(
            widgets::keeps_wheel(div().id("environments-map-members-box"), &base)
                .mx(dp(-6.))
                .h(dp(height))
                .child(list),
        )
}

fn row(member: Member, theme: &Theme, cx: &Context<SettingsView>) -> AnyElement {
    let hover = theme.accent;
    let health = member.worst.as_ref().map(|worst| {
        let tone = if worst.needs_attention() {
            health_tone(worst, theme)
        } else {
            theme.muted_foreground
        };
        div()
            .flex()
            .flex_none()
            .items_center()
            .gap(dp(6.))
            .text_color(tone)
            .child(health_glyph(worst, 1., theme))
            .child(worst.label())
    });
    let id = member.id;
    div()
        .id(SharedString::from(format!("member-{id}")))
        .flex()
        .w_full()
        .items_center()
        .gap_3()
        .h(dp(ROW))
        .px(dp(6.))
        .rounded(dp(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(
            div()
                .w(dp(192.))
                .truncate()
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(member.label),
        )
        .child(
            div()
                .w(dp(160.))
                .truncate()
                .text_color(theme.foreground.opacity(0.8))
                .child(member.detail),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .font_family(crate::prefs::mono_font())
                .text_size(dp(11.))
                .text_color(theme.muted_foreground)
                .children(member.address),
        )
        .children(health)
        .on_click(cx.listener(move |this, _, _, cx| select(this, Some(id.clone()), cx)))
        .into_any_element()
}
