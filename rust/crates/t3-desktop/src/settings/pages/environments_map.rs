//! `EnvironmentsMap`: the machines as a diagram, with the route each is reached over.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, div, px,
};
use serde_json::{Value, json};

use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::icon;

pub(super) fn render(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let label = view.session.read(cx).environment_label().to_owned();
    let surface = widgets::fade(theme.background, 0.5);
    vec![
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(px(41.))
                    .px_3()
                    .bg(surface)
                    .border_b_1()
                    .border_color(widgets::fade(theme.border, 0.6))
                    .child(
                        widgets::field(theme, Some(192.))
                            .gap_1()
                            .child(icon(
                                "search",
                                px(16.),
                                widgets::fade(theme.muted_foreground, 0.8),
                            ))
                            .child(
                                div()
                                    .text_color(theme.muted_foreground)
                                    .child("Find a machine"),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        widgets::ghost_button("environments-map-help", None, None, 24., theme)
                            .child(icon(
                                "circle-question-mark",
                                px(14.),
                                theme.muted_foreground,
                            )),
                    ),
            )
            .child(map_canvas(view, &label, theme, cx))
            .child(map_footer(view, theme, cx))
            .child(
                // The machine list under its count: one row per machine past this one.
                div()
                    .px_4()
                    .pt_3()
                    .pb(px(45.))
                    .border_t_1()
                    .border_color(widgets::fade(theme.border, 0.5))
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.foreground)
                            .child("1 machine"),
                    ),
            )
            .into_any_element(),
    ]
}

/// The map's view: `scale` relative to the fit, then `x`/`y` in canvas pixels (`FleetViewTransform`).
#[derive(Clone, Copy)]
struct MapView {
    scale: f32,
    x: f32,
    y: f32,
}

const MAP_VIEW: &str = "environments-map-view";
/// The canvas the fitted scene below is laid out in, and the web's fit scale for one machine.
const MAP_WIDTH: f32 = 816.;
const MAP_HEIGHT: f32 = 180.;
const FIT_SCALE: f32 = 1.15;

fn map_view(view: &SettingsView) -> Option<MapView> {
    let held = view.scratch.get(MAP_VIEW)?;
    Some(MapView {
        scale: held["scale"].as_f64()? as f32,
        x: held["x"].as_f64()? as f32,
        y: held["y"].as_f64()? as f32,
    })
}

const MAP_DRAG: &str = "environments-map-drag";

/// A pan in progress: where the press was (window px), the view then, and whether it has moved
/// past the web's 4px slop.
#[derive(Clone, Copy)]
struct MapDrag {
    x: f32,
    y: f32,
    origin: MapView,
    moved: bool,
}

fn map_drag(view: &SettingsView) -> Option<MapDrag> {
    let drag = view.scratch.get(MAP_DRAG)?;
    let number = |key: &str| drag[key].as_f64().map(|value| value as f32);
    Some(MapDrag {
        x: number("x")?,
        y: number("y")?,
        origin: MapView {
            scale: number("scale")?,
            x: number("ox")?,
            y: number("oy")?,
        },
        moved: drag["moved"].as_bool()?,
    })
}

fn put_drag(view: &mut SettingsView, drag: MapDrag) {
    view.scratch.insert(
        MAP_DRAG.into(),
        json!({
            "x": drag.x, "y": drag.y, "scale": drag.origin.scale,
            "ox": drag.origin.x, "oy": drag.origin.y, "moved": drag.moved,
        }),
    );
}

/// `onPointerMove` while panning: nothing until the pointer leaves the 4px slop, then the view
/// follows it. No bounds, like the web.
fn drag_to(view: &mut SettingsView, x: f32, y: f32, cx: &mut Context<SettingsView>) {
    let Some(mut drag) = map_drag(view) else {
        return;
    };
    let (dx, dy) = (x - drag.x, y - drag.y);
    if !drag.moved && dx.hypot(dy) < 4. {
        return;
    }
    if !drag.moved {
        drag.moved = true;
        put_drag(view, drag);
    }
    view.scratch.insert(
        MAP_VIEW.into(),
        json!({
            "scale": drag.origin.scale,
            "x": drag.origin.x + dx,
            "y": drag.origin.y + dy,
        }),
    );
    cx.notify();
}

fn end_drag(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    if view.scratch.remove(MAP_DRAG).is_some() {
        cx.notify();
    }
}

/// `zoomFleetView` about the canvas center, within the web's 0.3x to 2x.
fn zoom_map(view: &mut SettingsView, factor: f32, cx: &mut Context<SettingsView>) {
    let shown = map_view(view).unwrap_or(MapView {
        scale: 1.,
        x: 0.,
        y: 0.,
    });
    let scale = (shown.scale * factor).clamp(0.3 / FIT_SCALE, 2. / FIT_SCALE);
    let factor = scale / shown.scale;
    let (ax, ay) = (MAP_WIDTH / 2., MAP_HEIGHT / 2.);
    view.scratch.insert(
        MAP_VIEW.into(),
        json!({
            "scale": scale,
            "x": ax - (ax - shown.x) * factor,
            "y": ay - (ay - shown.y) * factor,
        }),
    );
    cx.notify();
}

/// `FleetScene` for this app and its one environment, drawn through the view.
fn map_canvas(
    view: &SettingsView,
    label: &str,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let machine_icon = view.session.read(cx).icon();
    let shown = map_view(view).unwrap_or(MapView {
        scale: 1.,
        x: 0.,
        y: 0.,
    });
    let s = shown.scale;
    let at = |x: f32, y: f32| (px(x * s + shown.x), px(y * s + shown.y));
    let n = |value: f32| px(value * s);
    let link = gpui_kit::Hsla::from(gpui_kit::rgb(0x00_bc_7c));
    let place = |x: f32, y: f32| {
        let (left, top) = at(x, y);
        div().absolute().left(left).top(top)
    };
    let group_label = |x: f32, text: &'static str| {
        place(x, 43.)
            .text_size(n(12.65))
            .line_height(n(18.))
            .font_weight(FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .child(text)
    };
    let dot = widgets::fade(theme.border, 0.7);
    let drag = map_drag(view);
    let dragging = drag.is_some_and(|drag| drag.moved);
    let entity = cx.entity();
    let dots = gpui_kit::canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            // Pointer capture: while a pan is held, moves and the release anywhere in the window
            // belong to it. Registered only then, so an idle map adds no listeners.
            if drag.is_some() {
                let mover = entity.clone();
                window.on_mouse_event(move |event: &gpui_kit::MouseMoveEvent, phase, _, cx| {
                    if phase != gpui_kit::DispatchPhase::Capture {
                        return;
                    }
                    if event.pressed_button != Some(gpui_kit::MouseButton::Left) {
                        mover.update(cx, end_drag);
                        return;
                    }
                    let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                    mover.update(cx, |view, cx| drag_to(view, x, y, cx));
                });
                let ender = entity.clone();
                window.on_mouse_event(move |_: &gpui_kit::MouseUpEvent, phase, _, cx| {
                    if phase == gpui_kit::DispatchPhase::Capture {
                        ender.update(cx, end_drag);
                    }
                });
            }
            let step = 27.6 * s;
            if step < 4. {
                return;
            }
            let first = |phase: f32, offset: f32| {
                let start = phase * s + offset;
                start - (start / step).floor() * step
            };
            let (x0, y0) = (first(19.7, shown.x), first(2., shown.y));
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            let mut y = y0;
            while y < height {
                let mut x = x0;
                while x < width {
                    window.paint_quad(
                        gpui_kit::fill(
                            gpui_kit::Bounds {
                                origin: gpui_kit::point(
                                    bounds.origin.x + px(x - 1.),
                                    bounds.origin.y + px(y - 1.),
                                ),
                                size: gpui_kit::size(px(2.), px(2.)),
                            },
                            dot,
                        )
                        .corner_radii(px(1.)),
                    );
                    x += step;
                }
                y += step;
            }
        },
    )
    .absolute()
    .inset_0();
    // A node (`data-fleet-item`) is a button: a press there never starts a pan.
    let node = |element: gpui_kit::Div| {
        element
            .cursor_pointer()
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
    };
    let machine = node(place(520., 75.))
        .flex()
        .items_center()
        .gap(n(8.))
        .w(n(207.))
        .h(n(64.))
        .px(n(12.))
        .rounded(n(8.))
        .border_1()
        .border_color(theme.foreground.opacity(0.2))
        .bg(theme.card)
        .child(
            div()
                .relative()
                .flex()
                .flex_none()
                .items_center()
                .justify_center()
                .size(n(28.))
                .rounded(n(6.))
                .bg(theme.foreground.opacity(0.031))
                .child(icon(machine_icon, n(16.), theme.foreground))
                .child(
                    div()
                        .absolute()
                        .right(n(-4.))
                        .bottom(n(-4.))
                        .size(n(12.))
                        .rounded_full()
                        .border_2()
                        .border_color(theme.card)
                        .bg(gpui_kit::rgb(0x00_bc_7d)),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .min_w_0()
                .child(
                    div()
                        .truncate()
                        .text_size(n(13.8))
                        .line_height(n(18.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(label.to_owned()),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(n(12.65))
                        .line_height(n(18.))
                        .text_color(theme.muted_foreground)
                        .child("Linked environments is off"),
                ),
        );
    div()
        .id("environments-map-canvas")
        .relative()
        .h(px(MAP_HEIGHT))
        .overflow_hidden()
        .bg(widgets::fade(theme.background, 0.5))
        .child(dots)
        .child(group_label(89., "This app"))
        .child(group_label(520., "Environments"))
        // The link between this app and its environment.
        .child(place(259., 107.).w(n(261.)).h(n(2.)).bg(link.opacity(0.7)))
        .child(
            place(385., 96.5)
                .flex()
                .items_center()
                .h(n(22.))
                .px(n(16.))
                .rounded_full()
                .border_1()
                .border_color(link.opacity(0.7))
                .bg(theme.background)
                .text_size(n(12.65))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child("This device"),
        )
        .child(
            node(place(89., 82.))
                .flex()
                .items_center()
                .gap(n(9.))
                .w(n(170.))
                .h(n(51.))
                .px(n(18.))
                .rounded_full()
                .border_1()
                .border_color(theme.foreground.opacity(0.251))
                .bg(theme.card)
                .child(icon("app-window", n(18.), theme.foreground))
                .child(
                    div()
                        .text_size(n(13.8))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child("This app"),
                ),
        )
        .child(machine)
        // `cursor-grab`, `cursor-grabbing` while panning; a press on empty canvas starts a pan.
        .cursor(if dragging {
            gpui_kit::CursorStyle::ClosedHand
        } else {
            gpui_kit::CursorStyle::OpenHand
        })
        .on_mouse_down(
            gpui_kit::MouseButton::Left,
            cx.listener(|this, event: &gpui_kit::MouseDownEvent, _, cx| {
                let origin = map_view(this).unwrap_or(MapView {
                    scale: 1.,
                    x: 0.,
                    y: 0.,
                });
                put_drag(
                    this,
                    MapDrag {
                        x: f32::from(event.position.x),
                        y: f32::from(event.position.y),
                        origin,
                        moved: false,
                    },
                );
                cx.notify();
            }),
        )
        // A pinch or Ctrl + wheel zooms the map; plain scrolling stays the page's.
        .on_scroll(cx.listener(|this, event: &gpui_kit::ScrollEvent, _, cx| {
            if !event.modifiers.control {
                return;
            }
            let dy = f32::from(event.delta.pixel_delta(px(20.)).y);
            zoom_map(this, (dy * 0.01).exp(), cx);
            cx.stop_propagation();
        }))
        .into_any_element()
}

/// `FleetLegend` and the zoom buttons under the canvas.
fn map_footer(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let muted = theme.muted_foreground.opacity(0.6);
    let line = |width: f32, color: gpui_kit::Hsla| {
        div().w(px(18.)).h(px(width)).bg(color).into_any_element()
    };
    let dashed = div()
        .flex()
        .w(px(18.))
        .gap(px(4.))
        .children((0..3).map(|_| div().w(px(4.)).h(px(1.25)).bg(muted)))
        .into_any_element();
    let entry = |sample: AnyElement, text: &'static str| {
        div()
            .flex()
            .items_center()
            .gap(px(6.))
            .child(sample)
            .child(text)
    };
    let held = map_view(view).is_some_and(|shown| {
        (shown.scale - 1.).abs() > f32::EPSILON || shown.x != 0. || shown.y != 0.
    });
    let control = |id: &'static str, name: &'static str, enabled: bool| {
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
        .border_color(widgets::fade(theme.border, 0.5))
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
                .child(entry(line(2., gpui_kit::rgb(0x00_bc_7c).into()), "In use"))
                .child(entry(line(1.25, muted), "Standby"))
                .child(entry(dashed, "Offline"))
                .child(entry(
                    gpui_kit::svg()
                        .path("icons/legend-link.svg")
                        .w(px(22.))
                        .h(px(6.))
                        .text_color(theme.foreground.opacity(0.7))
                        .into_any_element(),
                    "Link",
                )),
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
                    control("environments-map-zoom-out", "minus", true)
                        .on_click(cx.listener(|this, _, _, cx| zoom_map(this, 0.8, cx))),
                )
                .child(
                    control("environments-map-zoom-in", "plus", true)
                        .on_click(cx.listener(|this, _, _, cx| zoom_map(this, 1.25, cx))),
                )
                .child(
                    control("environments-map-fit", "maximize", held).when(held, |button| {
                        button.on_click(cx.listener(|this, _, _, cx| {
                            this.scratch.remove(MAP_VIEW);
                            cx.notify();
                        }))
                    }),
                ),
        )
        .into_any_element()
}
