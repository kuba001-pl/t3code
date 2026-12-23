//! `ProviderAccentColorPicker` / `ui/color-picker.tsx`: a swatch button opening a popover with
//! the saturation/brightness plane, the hue slider, a hex field and Add or Clear.
//! A drag previews and commits once on release, like the web.

use std::cell::RefCell;
use std::collections::HashMap;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Bounds, Context, InteractiveElement, IntoElement, MouseButton, MouseDownEvent,
    MouseMoveEvent, ParentElement, Pixels, Point, SharedString, StatefulInteractiveElement, Styled,
    Window, canvas, div, linear_color_stop, linear_gradient, px,
};
use serde_json::Value;

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::SettingsView;
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::icon;

const FALLBACK: &str = "#2563eb";

thread_local! {
    /// Painted bounds of each plane and slider, for turning pointer positions into values.
    static BOUNDS: RefCell<HashMap<String, Bounds<Pixels>>> = RefCell::new(HashMap::new());
}

pub fn hex_to_hsv(hex: &str) -> (f32, f32, f32) {
    let value = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0x2563eb);
    let r = ((value >> 16) & 255) as f32 / 255.;
    let g = ((value >> 8) & 255) as f32 / 255.;
    let b = (value & 255) as f32 / 255.;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let mut hue = 0.;
    if delta != 0. {
        hue = if max == r {
            ((g - b) / delta) % 6.
        } else if max == g {
            (b - r) / delta + 2.
        } else {
            (r - g) / delta + 4.
        };
        hue *= 60.;
        if hue < 0. {
            hue += 360.;
        }
    }
    let saturation = if max == 0. { 0. } else { delta / max };
    (hue, saturation, max)
}

pub fn hsv_to_hex(hue: f32, saturation: f32, value: f32) -> String {
    let hue = hue.rem_euclid(360.);
    let chroma = value * saturation;
    let x = chroma * (1. - ((hue / 60.) % 2. - 1.).abs());
    let m = value - chroma;
    let (r, g, b) = match hue {
        h if h < 60. => (chroma, x, 0.),
        h if h < 120. => (x, chroma, 0.),
        h if h < 180. => (0., chroma, x),
        h if h < 240. => (0., x, chroma),
        h if h < 300. => (x, 0., chroma),
        _ => (chroma, 0., x),
    };
    let channel = |c: f32| ((c + m) * 255.).round().clamp(0., 255.) as u8;
    format!("#{:02x}{:02x}{:02x}", channel(r), channel(g), channel(b))
}

fn hex_color(hex: &str) -> gpui_kit::Hsla {
    gpui_kit::rgb(u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0)).into()
}

fn fraction(id: &str, position: Point<Pixels>) -> Option<(f32, f32)> {
    BOUNDS.with(|bounds| {
        bounds.borrow().get(id).map(|bounds| {
            let x: f32 = ((position.x - bounds.origin.x) / bounds.size.width).clamp(0., 1.);
            let y: f32 = ((position.y - bounds.origin.y) / bounds.size.height).clamp(0., 1.);
            (x, y)
        })
    })
}

fn track(id: String) -> impl IntoElement {
    canvas(
        move |bounds, _, _| {
            BOUNDS.with(|map| map.borrow_mut().insert(id.clone(), bounds));
        },
        |_, _, _, _| {},
    )
    .absolute()
    .inset_0()
}

/// The swatch button (`Button size="icon-sm" variant="ghost-muted"`) and its popover.
#[allow(clippy::too_many_arguments)]
pub fn accent_button(
    view: &mut SettingsView,
    id: &str,
    display_name: &str,
    value: &str,
    on_commit: impl Fn(&mut SettingsView, String, &mut Context<SettingsView>) + Clone + 'static,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let _ = display_name;
    let menu = SharedString::from(format!("{id}-popover"));
    let open = view.open_menu.as_ref() == Some(&menu);
    let normalized = super::providers::parse_hex(value).map(|_| value.to_lowercase());
    let hover = theme.accent;
    let button = div()
        .id(SharedString::from(id.to_owned()))
        .relative()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(28.))
        .rounded(crate::theme::radius())
        .cursor_pointer()
        .map(|button| match &normalized {
            Some(color) => button.bg(hex_color(color)),
            None => button.hover(move |style| style.bg(hover)).child(icon(
                "plus",
                dp(16.),
                theme.muted_foreground,
            )),
        })
        .on_click(cx.listener({
            let menu = menu.clone();
            let draft_key = format!("{id}-draft");
            move |this, _, _, cx| {
                this.scratch.remove(&draft_key);
                this.toggle_menu(menu.clone(), cx);
            }
        }));
    let popover = open.then(|| {
        panel(
            view,
            id,
            normalized.clone(),
            on_commit.clone(),
            theme,
            window,
            cx,
        )
    });
    div()
        .relative()
        .flex_none()
        .child(button)
        .children(popover.map(|panel| {
            super::providers::popover(format!("{id}-panel"), 34., false, panel, theme, cx)
        }))
        .into_any_element()
}

/// `ProviderCustomColorPanel` (`w-56`).
fn panel(
    view: &mut SettingsView,
    id: &str,
    current: Option<String>,
    on_commit: impl Fn(&mut SettingsView, String, &mut Context<SettingsView>) + Clone + 'static,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let draft_key = format!("{id}-draft");
    let shown = view
        .scratch
        .get(&draft_key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(current.clone())
        .unwrap_or_else(|| FALLBACK.to_owned());
    let (hue, saturation, brightness) = view
        .scratch
        .get(&format!("{id}-hsv"))
        .and_then(Value::as_array)
        .filter(|hsv| hsv.len() == 3)
        .map(|hsv| {
            (
                hsv[0].as_f64().unwrap_or(0.) as f32,
                hsv[1].as_f64().unwrap_or(0.) as f32,
                hsv[2].as_f64().unwrap_or(0.) as f32,
            )
        })
        .unwrap_or_else(|| hex_to_hsv(&shown));
    let plane_id = format!("{id}-plane");
    let hue_id = format!("{id}-hue");

    // Pointer handling: a press or drag previews into the draft; the release commits it.
    let preview = {
        let draft_key = draft_key.clone();
        let hsv_key = format!("{id}-hsv");
        move |this: &mut SettingsView, hsv: (f32, f32, f32), cx: &mut Context<SettingsView>| {
            this.scratch.insert(
                hsv_key.clone(),
                Value::from(vec![hsv.0 as f64, hsv.1 as f64, hsv.2 as f64]),
            );
            this.scratch.insert(
                draft_key.clone(),
                Value::from(hsv_to_hex(hsv.0, hsv.1, hsv.2)),
            );
            cx.notify();
        }
    };
    let commit_draft = {
        let draft_key = draft_key.clone();
        let on_commit = on_commit.clone();
        move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
            if let Some(color) = this
                .scratch
                .get(&draft_key)
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                on_commit(this, color, cx);
            }
        }
    };
    let plane_preview = {
        let preview = preview.clone();
        let plane_id = plane_id.clone();
        move |this: &mut SettingsView, position: Point<Pixels>, cx: &mut Context<SettingsView>| {
            if let Some((x, y)) = fraction(&plane_id, position) {
                preview(this, (hue, x, 1. - y), cx);
            }
        }
    };
    let hue_preview = {
        let preview = preview.clone();
        let hue_id = hue_id.clone();
        move |this: &mut SettingsView, position: Point<Pixels>, cx: &mut Context<SettingsView>| {
            if let Some((x, _)) = fraction(&hue_id, position) {
                preview(this, (x * 360., saturation, brightness), cx);
            }
        }
    };
    let hue_color: gpui_kit::Hsla = hex_color(&hsv_to_hex(hue, 1., 1.));
    let plane = div()
        .id(SharedString::from(plane_id.clone()))
        .relative()
        .h(dp(144.))
        .w_full()
        .bg(hue_color)
        .cursor_crosshair()
        .child(track(plane_id.clone()))
        .child(div().absolute().inset_0().bg(linear_gradient(
            90.,
            linear_color_stop(gpui_kit::white(), 0.),
            linear_color_stop(gpui_kit::white().opacity(0.), 1.),
        )))
        .child(div().absolute().inset_0().bg(linear_gradient(
            0.,
            linear_color_stop(gpui_kit::black(), 0.),
            linear_color_stop(gpui_kit::black().opacity(0.), 1.),
        )))
        .child(
            div()
                .absolute()
                .left(gpui_kit::relative(saturation))
                .top(gpui_kit::relative(1. - brightness))
                .ml(dp(-6.))
                .mt(dp(-6.))
                .size(dp(12.))
                .rounded_full()
                .border_2()
                .border_color(gpui_kit::white())
                .shadow(vec![gpui_kit::BoxShadow {
                    color: gpui_kit::black().opacity(0.4),
                    offset: gpui_kit::point(px(0.), px(0.)),
                    blur_radius: px(0.),
                    spread_radius: px(1.),
                    inset: false,
                }]),
        )
        .on_mouse_down(MouseButton::Left, {
            let plane_preview = plane_preview.clone();
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                plane_preview(this, event.position, cx);
            })
        })
        .on_mouse_move({
            let plane_preview = plane_preview.clone();
            cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    plane_preview(this, event.position, cx);
                }
            })
        })
        .on_mouse_up(MouseButton::Left, {
            let commit_draft = commit_draft.clone();
            cx.listener(move |this, _, _, cx| commit_draft(this, cx))
        });
    // `bg-[linear-gradient(to_right,#f00,#ff0,#0f0,#0ff,#00f,#f0f,#f00)]` as six segments.
    let stops = [
        "#ff0000", "#ffff00", "#00ff00", "#00ffff", "#0000ff", "#ff00ff", "#ff0000",
    ];
    let slider = div()
        .id(SharedString::from(hue_id.clone()))
        .relative()
        .flex()
        .items_center()
        .h(dp(24.))
        .cursor_pointer()
        .child(
            div()
                .relative()
                .flex()
                .w_full()
                .h(dp(10.))
                .rounded_full()
                .overflow_hidden()
                .child(track(hue_id.clone()))
                .children(stops.windows(2).map(|pair| {
                    div().flex_1().h_full().bg(linear_gradient(
                        90.,
                        linear_color_stop(hex_color(pair[0]), 0.),
                        linear_color_stop(hex_color(pair[1]), 1.),
                    ))
                })),
        )
        .child(
            div()
                .absolute()
                .left(gpui_kit::relative(hue / 360.))
                .ml(dp(-8.))
                .size(dp(16.))
                .rounded_full()
                .border_2()
                .border_color(gpui_kit::white())
                .bg(hue_color),
        )
        .on_mouse_down(MouseButton::Left, {
            let hue_preview = hue_preview.clone();
            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                hue_preview(this, event.position, cx);
            })
        })
        .on_mouse_move({
            let hue_preview = hue_preview.clone();
            cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                if event.pressed_button == Some(MouseButton::Left) {
                    hue_preview(this, event.position, cx);
                }
            })
        })
        .on_mouse_up(MouseButton::Left, {
            let commit_draft = commit_draft.clone();
            cx.listener(move |this, _, _, cx| commit_draft(this, cx))
        });
    let hex_field =
        view.wide_text_field(&format!("{id}-hex"), &shown, "", false, true, window, cx, {
            let on_commit = on_commit.clone();
            let hsv_key = format!("{id}-hsv");
            move |this, text, cx| {
                let text = text.trim().to_lowercase();
                if text.len() == 7 && super::providers::parse_hex(&text).is_some() {
                    this.scratch.remove(&hsv_key);
                    on_commit(this, text, cx);
                }
            }
        });
    let close_menu = |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
        this.open_menu = None;
        cx.notify();
    };
    let action: AnyElement = if current.is_none() {
        let on_commit = on_commit.clone();
        let shown = shown.clone();
        super::wizard::primary_button(format!("{id}-add"), t("Add color"), false, theme)
            .h(dp(24.))
            .text_xs()
            .on_click(cx.listener(move |this, _, _, cx| {
                on_commit(this, shown.clone(), cx);
                close_menu(this, cx);
            }))
            .into_any_element()
    } else {
        div().into_any_element()
    };
    let clear = current.is_some().then(|| {
        let on_commit = on_commit.clone();
        let hover = theme.accent;
        div()
            .p_1()
            .border_t_1()
            .border_color(widgets::fade(theme.border, 0.6))
            .child(
                div()
                    .id(SharedString::from(format!("{id}-clear")))
                    .flex()
                    .items_center()
                    .gap(dp(6.))
                    .h(dp(24.))
                    .px_2()
                    .rounded(crate::theme::radius())
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .child(icon("x", dp(14.), theme.muted_foreground))
                    .child(t("Clear color"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        on_commit(this, String::new(), cx);
                        close_menu(this, cx);
                    })),
            )
    });
    div()
        .w(dp(224.))
        .m(dp(-4.))
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded(dp(8.))
        .child(plane)
        .child(
            div()
                .flex()
                .flex_col()
                .gap_3()
                .p_3()
                .child(slider)
                .child(hex_field)
                .child(action),
        )
        .children(clear)
        .into_any_element()
}
