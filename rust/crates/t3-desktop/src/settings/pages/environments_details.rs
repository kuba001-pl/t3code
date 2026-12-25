//! `FleetDetails`: what is selected on the machines map, with the controls the list keeps on
//! each row.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, Div, FontWeight, InteractiveElement, IntoElement, ParentElement,
    SharedString, StatefulInteractiveElement, Styled, Window, div,
};
use t3_client::t3_protocol::shell::ServerKey;

use super::environments_map::{
    Phase, access_meter, health_glyph, health_tone, link_one, machine_key, phase, request_link,
    select,
};
use super::fleet::{EdgeKind, Graph, Linking, NodeKind, Outgoing};
use super::{environments, environments_stack, links};
use crate::i18n::t;
use crate::peer_links::{Health, PeerLink};
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::icon;

pub(super) fn render(
    view: &mut SettingsView,
    graph: &Graph,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Div {
    let selection = view.map.selection.clone();
    let node = selection.as_deref().and_then(|id| graph.node(id));
    let stack = selection.as_deref().and_then(|id| graph.stack(id));
    let edge = selection.as_deref().and_then(|id| {
        let edge = graph.edges.iter().position(|edge| edge.id == id)?;
        graph.edges[edge].access().map(|_| edge)
    });
    let panel = div()
        .min_h(dp(80.))
        .border_t_1()
        .border_color(widgets::fade(theme.border, 0.6))
        .text_xs()
        .line_height(dp(16.));
    if let Some(stack) = stack {
        return panel.child(environments_stack::details(
            view, graph, stack, theme, window, cx,
        ));
    }
    match (node, edge) {
        (Some(node), _) => panel.children(node_details(view, graph, node, theme, cx)),
        (_, Some(edge)) => {
            let both = graph.reverse.get(&edge).copied();
            let intro = both.map(|_| {
                div()
                    .mb_3()
                    .text_color(theme.muted_foreground)
                    .child(t("Two links, one each way."))
            });
            let links = [Some(edge), both].into_iter().flatten();
            let links: Vec<_> = links
                .map(|edge| link_details(view, graph, edge, true, theme, cx))
                .collect();
            let links = div().flex().flex_col().gap_4().children(links);
            panel.child(section().children(intro).child(links))
        }
        _ => panel.child(summary(graph, theme)),
    }
}

/// `px-3 py-3 sm:px-4`.
pub(super) fn section() -> Div {
    div().px_4().py_3()
}

pub(super) fn heading(title: String, detail: Option<String>, theme: &Theme) -> Div {
    div()
        .mb_2()
        .flex()
        .flex_wrap()
        .items_baseline()
        .gap_x_2()
        .child(
            div()
                .text_sm()
                .line_height(dp(20.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title),
        )
        .children(detail.map(|detail| div().text_color(theme.muted_foreground).child(detail)))
}

fn count(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

fn summary(graph: &Graph, theme: &Theme) -> Div {
    let (machines, links, loading) = graph.summary();
    let trouble = (graph.links())
        .filter(|(_, edge)| {
            matches!(&edge.kind, EdgeKind::Link { health, .. } if health.needs_attention())
        })
        .count();
    let title = match links {
        Some(links) => tr!("{machines} machines, {links} links", machines, links),
        None => count(machines, "machine", "machines"),
    };
    let detail = if loading {
        Some(t("Loading links…").to_owned())
    } else {
        (trouble > 0).then(|| tr!("{count} need attention", count = trouble))
    };
    section().child(heading(title, detail, theme))
}

fn node_details(
    view: &mut SettingsView,
    graph: &Graph,
    node: usize,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let item = &graph.nodes[node];
    let label = item.label.clone();
    let muted = theme.muted_foreground;
    let note = |text: String| div().max_w(dp(672.)).text_color(muted).child(text);
    match &item.kind {
        NodeKind::Client => {
            let hosts = &view.host.read(cx).machines;
            let connected = hosts.iter().filter(|host| host.is_connected()).count();
            let detail = tr!(
                "{connected} of {total} connected",
                connected,
                total = hosts.len()
            );
            let text = t("Each line from here is a saved route to an environment.");
            vec![
                section()
                    .child(heading(label, Some(detail), theme))
                    .child(note(text.into()))
                    .into_any_element(),
            ]
        }
        NodeKind::Target { address } => {
            let address = address.clone();
            let add = widgets::outline_button(
                "environments-map-add",
                Some("plus"),
                t("Add environment"),
                true,
                theme,
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                environments::open_add_at(this, address.as_deref(), cx);
            }));
            let incoming: Vec<usize> = (graph.links())
                .filter(|(_, edge)| edge.to == node)
                .map(|(index, _)| index)
                .collect();
            let links: Vec<_> = (incoming.into_iter())
                .map(|edge| link_details(view, graph, edge, false, theme, cx))
                .collect();
            vec![
                section()
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .justify_between()
                            .gap_2()
                            .child(heading(
                                label,
                                Some(t("Known only through a link").into()),
                                theme,
                            ))
                            .child(add),
                    )
                    .child(div().flex().flex_col().gap_4().children(links))
                    .child(note(t("Not connected, so its links are not shown.").into()).mt_3())
                    .into_any_element(),
            ]
        }
        NodeKind::Machine {
            outgoing, linking, ..
        } => {
            let Some(key) = machine_key(view, &item.id, cx) else {
                return Vec::new();
            };
            let listed = environments::is_listed(view.host.read(cx), key);
            let row = if listed {
                environments::row(view, key, theme, cx)
            } else {
                environments::plain_row(view.host.read(cx).machine(key), theme)
            };
            let reconnect = listed.then(|| reconnect(view, key, theme, cx)).flatten();
            let why = match outgoing {
                _ if *linking == Linking::Disconnected => {
                    Some(t("Not connected, so its links are not shown.").to_owned())
                }
                Outgoing::Off => Some(tr!(
                    "To link from {label}, turn on Linked environments in its Labs settings.",
                    label
                )),
                Outgoing::Unknown => {
                    Some(tr!("This app may not read the links {label} holds.", label))
                }
                Outgoing::Failed(error) => Some(tr!(
                    "Could not load the links {label} holds: {error}",
                    label,
                    error
                )),
                Outgoing::Loading => Some(t("Loading linked environments…").to_owned()),
                Outgoing::Loaded(_) => None,
            };
            let out = link_rows(graph, theme, cx, |edge| edge.0 == node, |edge| edge.1);
            let incoming = link_rows(graph, theme, cx, |edge| edge.1 == node, |edge| edge.0);
            let title = matches!(outgoing, Outgoing::Loaded(_))
                .then(|| tr!("Links to {count} machines", count = out.len()));
            let source = item.id.clone();
            let add = (*linking == Linking::Ready).then(|| {
                links::link_button("environments-map-link", theme).on_click(
                    cx.listener(move |this, _, _, cx| request_link(this, &source, None, cx)),
                )
            });
            let from = tr!("Linked from {count} machines", count = incoming.len());
            let list =
                |title: Option<String>, action: Option<AnyElement>, rows: Vec<AnyElement>| {
                    div()
                        .child(
                            div()
                                .mb_1()
                                .flex()
                                .min_h(dp(24.))
                                .items_center()
                                .gap_3()
                                .children(title.map(|title| {
                                    div()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(theme.foreground)
                                        .child(title)
                                }))
                                .children(action),
                        )
                        .children((!rows.is_empty()).then(|| div().mx(dp(-6.)).children(rows)))
                };
            vec![
                row,
                section()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .border_t_1()
                    .border_color(widgets::fade(theme.border, 0.6))
                    .children(reconnect)
                    .children(why.map(note))
                    .child(list(title, add.map(IntoElement::into_any_element), out))
                    .child(list(Some(from), None, incoming))
                    .into_any_element(),
            ]
        }
    }
}

fn reconnect(
    view: &SettingsView,
    key: ServerKey,
    theme: &Theme,
    cx: &Context<SettingsView>,
) -> Option<Div> {
    let machine = view.host.read(cx).machine(key);
    let phase = phase(machine);
    if matches!(phase, Phase::Off | Phase::Connected | Phase::Unsupported) {
        return None;
    }
    let trying = phase == Phase::Connecting;
    Some(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .min_w_0()
                    .text_color(theme.muted_foreground)
                    .child(environments::status(machine).0),
            )
            .child(
                widgets::outline_button(
                    "environments-map-reconnect",
                    None,
                    t("Reconnect"),
                    true,
                    theme,
                )
                .when(trying, |button| button.opacity(0.64))
                .when(!trying, |button| {
                    button.on_click(cx.listener(move |this, _, _, cx| {
                        this.host.update(cx, |host, cx| host.retry(key, cx));
                    }))
                }),
            ),
    )
}

/// `LinkButton` for each link the filter keeps, named after the end `named` picks.
fn link_rows(
    graph: &Graph,
    theme: &Theme,
    cx: &Context<SettingsView>,
    keep: impl Fn((usize, usize)) -> bool,
    named: impl Fn((usize, usize)) -> usize,
) -> Vec<AnyElement> {
    (graph.links())
        .filter(|(_, edge)| keep((edge.from, edge.to)))
        .filter_map(|(index, edge)| {
            let EdgeKind::Link { link, health } = &edge.kind else {
                return None;
            };
            let id = graph.drawn(index).to_owned();
            let label = graph.nodes[named((edge.from, edge.to))].label.clone();
            let hover_bg = theme.accent;
            let trouble = health.needs_attention();
            let state = if trouble {
                health.label()
            } else {
                tr!(
                    "Expires {date}",
                    date = crate::time::date_time(&link.expires_at)
                )
            };
            let ink = if trouble {
                health_tone(health, theme)
            } else {
                theme.muted_foreground
            };
            let row = div()
                .id(SharedString::from(format!("link-row-{}", edge.id)))
                .flex()
                .items_center()
                .gap_3()
                .px(dp(6.))
                .py_1()
                .rounded(dp(6.))
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .child(access_meter(link.access, 1., theme.foreground.opacity(0.8)))
                .child(
                    div()
                        .w(dp(160.))
                        .truncate()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(label),
                )
                .child(
                    div()
                        .w(dp(160.))
                        .truncate()
                        .text_color(theme.foreground.opacity(0.8))
                        .child(link.access.about().0),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(crate::prefs::mono_font())
                        .text_size(dp(11.))
                        .text_color(theme.muted_foreground)
                        .children(link.urls.first().cloned()),
                )
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap(dp(6.))
                        .text_color(ink)
                        .child(health_glyph(health, 1., theme))
                        .child(state),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    select(this, Some(id.clone()), cx);
                }));
            Some(row.into_any_element())
        })
        .collect()
}

/// `LinkDetails`: what one link allows, where it goes and how it is doing.
fn link_details(
    view: &SettingsView,
    graph: &Graph,
    edge: usize,
    link_back: bool,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let item = &graph.edges[edge];
    let EdgeKind::Link { link, health } = &item.kind else {
        return div().into_any_element();
    };
    let endpoint = |node: usize| {
        let id = graph.nodes[node].id.clone();
        div()
            .id(SharedString::from(format!("{}-{node}", item.id)))
            .cursor_pointer()
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.foreground)
            .hover(Styled::underline)
            .child(graph.nodes[node].label.clone())
            .on_click(cx.listener(move |this, _, _, cx| select(this, Some(id.clone()), cx)))
    };
    let title = div()
        .flex()
        .flex_wrap()
        .min_w_0()
        .items_center()
        .gap(dp(6.))
        .text_sm()
        .line_height(dp(20.))
        .child(endpoint(item.from))
        .child(icon("arrow-right", dp(14.), theme.muted_foreground))
        .child(endpoint(item.to));
    let source = machine_key(view, &graph.nodes[item.from].id, cx);
    let back = (link_back && links::back_offered(view, graph, item.from, item.to, cx)).then(|| {
        let (from, to) = (
            graph.nodes[item.to].id.clone(),
            graph.nodes[item.from].id.clone(),
        );
        widgets::outline_button(
            SharedString::from(format!("{}-back", item.id)),
            None,
            t("Link back…"),
            true,
            theme,
        )
        .on_click(cx.listener(move |this, _, _, cx| link_one(this, &from, &to, cx)))
    });
    let forget = source.and_then(|source| links::forget_button(view, source, link, theme, cx));
    div()
        .child(
            div()
                .mb_2()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(title)
                .child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_2()
                        .children(back)
                        .children(forget),
                ),
        )
        .child(facts(link, health, theme))
        .into_any_element()
}

fn facts(link: &PeerLink, health: &Health, theme: &Theme) -> Div {
    let (access, about, _) = link.access.about();
    let ink = theme.foreground;
    let fact = |term: &'static str, value: Div| {
        div()
            .flex()
            .items_start()
            .gap_4()
            .child(
                div()
                    .w(dp(76.))
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .child(term),
            )
            .child(value.flex_1().min_w_0())
    };
    let plain = |text: String| div().text_color(ink).child(text);
    let access = div()
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .font_weight(FontWeight::MEDIUM)
                .text_color(ink)
                .child(access_meter(link.access, 1., ink.opacity(0.8)))
                .child(access),
        )
        .child(div().text_color(theme.muted_foreground).child(about));
    let status = div()
        .flex()
        .items_center()
        .gap(dp(6.))
        .text_color(if health.needs_attention() {
            health_tone(health, theme)
        } else {
            ink
        })
        .child(health_glyph(health, 1., theme))
        .child(div().min_w_0().child(health.text()));
    let addresses = div()
        .font_family(crate::prefs::mono_font())
        .text_size(dp(11.))
        .text_color(ink)
        .children(link.urls.iter().map(|url| div().child(url.clone())));
    let date = |iso: &str| plain(crate::time::date_time(iso));
    div()
        .max_w(dp(672.))
        .flex()
        .flex_col()
        .gap(dp(6.))
        .child(fact(
            crate::i18n::meaning(0x49e3_cf16_b3ac_3e5f, "Access"),
            access,
        ))
        .child(fact(
            crate::i18n::meaning(0xcc77_db78_ab83_646f, "Status"),
            status,
        ))
        .child(fact(t("Expires"), date(&link.expires_at)))
        .child(fact(t("Addresses"), addresses))
        .child(fact(
            crate::i18n::meaning(0xcad0_2575_4d33_7625, "Linked"),
            date(&link.linked_at),
        ))
        .children((link.last_reached_at.as_deref()).map(|at| fact(t("Last reached"), date(at))))
}
