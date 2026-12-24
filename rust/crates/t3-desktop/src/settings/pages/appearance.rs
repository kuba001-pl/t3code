//! `AppearanceSettingsPanel`: color scheme, themes, interface, typography.

use gpui_kit::component::slider::{SliderEvent, SliderState, SliderValue};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, BorderStyle, Bounds, ContentMask, Context, Corners, Div,
    FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels, SharedString,
    StatefulInteractiveElement, Styled, Window, canvas, div, point, px, quad, rgb, size,
};
use serde_json::Value;

use super::{choices, font_previews};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{ConfirmAction, SettingsEvent, SettingsView, page_section, store, title};
use crate::sidebar::row_layout::Layout;
use crate::theme::{Appearance, AppearanceMode, Theme};
use crate::theme_editor::Session;
use crate::theme_palette as palette;
use crate::thread_details::items;
use crate::ui::Tipped as _;

/// `ThreadDetailsItemsRow`: the card's own item list in a menu.
fn details_items(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let id = SharedString::from("thread-details-items-menu");
    let open = view.open_menu.as_ref() == Some(&id);
    let shown = items::visible_count(cx);
    let count = tr!("{} of {} on", _ = shown, _ = items::ITEMS.len());
    let popup = open.then(|| {
        let rows = items::menu_rows(theme, cx, |this: &mut SettingsView, reset, cx| {
            if reset {
                this.open_menu = None;
            }
            cx.notify();
        });
        gpui_kit::deferred(
            div().absolute().top(dp(36.)).right_0().child(
                crate::menu::surface(theme)
                    .id("thread-details-items-popup")
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .child(rows),
            ),
        )
        .with_priority(1)
    });
    div()
        .relative()
        .flex_none()
        .child(
            widgets::outline_button("thread-details-menu", None, count, false, theme)
                .w(dp(160.))
                .justify_between()
                .child(
                    crate::ui::icon("chevron-down", dp(16.), theme.foreground)
                        .mx(dp(widgets::ICON_INSET)),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.toggle_menu(id.clone(), cx))),
        )
        .children(popup)
        .into_any_element()
}

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

/// A theme half's `ThemeCardPreviewColors`: canvas, sidebar, surface, accent surface, message
/// surface, message action. `None` is T3 Code's `STANDARD_THEME_PREVIEW_COLORS`.
fn preview_colors(id: Option<&str>, dark: bool, cx: &mut gpui_kit::App) -> [u32; 6] {
    let standard = if dark {
        [
            0x0a_0a_0a, 0x0f_0f_10, 0x12_12_12, 0x27_27_2a, 0x27_27_2a, 0x8b_9c_ff,
        ]
    } else {
        [
            0xfc_fc_fc, 0xfa_fa_fa, 0xff_ff_ff, 0xf4_f4_f5, 0xe4_e4_e7, 0x4f_46_e5,
        ]
    };
    let appearance = if dark {
        Appearance::Dark
    } else {
        Appearance::Light
    };
    let Some(roles) = id
        .and_then(|id| palette::definition(id, cx))
        .and_then(|theme| palette::colors_for(&theme, appearance))
    else {
        return standard;
    };
    let mut colors = standard;
    let keys = [
        "canvas",
        "sidebar",
        "surface",
        "accentSurface",
        "messageSurface",
        "messageAction",
    ];
    for (color, key) in colors.iter_mut().zip(keys) {
        if let Some(value) = palette::to_hex(palette::color(&roles, key))
            .and_then(|hex| u32::from_str_radix(&hex[1..7], 16).ok())
        {
            *color = value;
        }
    }
    colors
}

/// Which part of the card a wireframe fills.
#[derive(Clone, Copy, PartialEq)]
enum Pane {
    Whole,
    Left,
    Right,
}

/// `ThemeWireframePane`: the miniature app, every part a share of the card.
fn paint_wireframe(card: Bounds<Pixels>, colors: [u32; 6], pane: Pane, window: &mut Window) {
    let [canvas, sidebar, surface, accent, message, action] = colors.map(hex);
    let line = Hsla::from(rgb(0x7f_7f_7f)).opacity(0.25);
    let none = gpui_kit::transparent_black();
    let within = |outer: Bounds<Pixels>, x: f32, y: f32, w: f32, h: f32| {
        Bounds::new(
            outer.origin + point(outer.size.width * x, outer.size.height * y),
            size(outer.size.width * w, outer.size.height * h),
        )
    };
    let half = card.size.width / 2.;
    let mask = match pane {
        Pane::Whole => card,
        Pane::Left => Bounds::new(card.origin, size(half - px(1.), card.size.height)),
        Pane::Right => Bounds::new(
            card.origin + point(half + px(1.), px(0.)),
            size(half - px(1.), card.size.height),
        ),
    };
    // The card clips to its rounded corners; a content mask is square.
    let (round, square) = (dp(8.) - px(1.), px(0.));
    let corners = |left: Pixels, right: Pixels| Corners {
        top_left: left,
        top_right: right,
        bottom_right: right,
        bottom_left: left,
    };
    let (sm, md, lg) = (dp(4.), dp(6.), dp(8.));
    window.with_content_mask(Some(ContentMask { bounds: mask }), |window| {
        let mut fill = |bounds: Bounds<Pixels>, corners: Corners<Pixels>, color, edge| {
            window.paint_quad(quad(
                bounds,
                corners.clamp_radii_for_quad_size(bounds.size),
                color,
                px(1.),
                edge,
                BorderStyle::Solid,
            ));
        };
        fill(card, corners(round, round), canvas, none);
        let side = within(card, 0., 0., 0.22, 1.);
        fill(side, corners(round, square), sidebar, none);
        let edge = Bounds::new(
            point(side.right() - px(1.), side.top()),
            size(px(1.), side.size.height),
        );
        fill(edge, Corners::default(), line, none);
        for (y, h, color, edge) in [
            (0.08, 0.08, surface, line),
            (0.22, 0.07, accent, none),
            (0.32, 0.07, message.opacity(0.7), none),
            (0.42, 0.07, message.opacity(0.5), none),
        ] {
            fill(
                within(card, 0.03, y, 0.16, h),
                Corners::all(md),
                color,
                edge,
            );
        }
        fill(
            within(card, 0.48, 0.11, 0.24, 0.09),
            Corners::all(lg),
            message,
            none,
        );
        fill(
            within(card, 0.27, 0.28, 0.34, 0.05),
            Corners::all(sm),
            line,
            none,
        );
        fill(
            within(card, 0.27, 0.38, 0.26, 0.05),
            Corners::all(sm),
            line,
            none,
        );

        let composer = within(card, 0.26, 0.77, 0.68, 0.15);
        fill(composer, Corners::all(md), surface, line);
        let row = Bounds::new(
            composer.origin + point(dp(4.), px(0.)),
            composer.size - size(dp(8.), px(0.)),
        );
        let faint = line.opacity(0.7);
        fill(
            within(row, 0., 0.37, 0.34, 0.26),
            Corners::all(lg),
            faint,
            none,
        );
        let send = composer.size.height * 0.58;
        let dot = Bounds::new(
            point(row.right() - send, row.center().y - send / 2.),
            size(send, send),
        );
        fill(dot, Corners::all(send), action, none);

        let panel = within(card, 0.75, 0.08, 0.2, 0.46);
        window.paint_drop_shadows(
            panel,
            Corners::all(lg),
            &[crate::ui::css_shadow(
                gpui_kit::black().opacity(0.14),
                2.,
                5.,
                0.,
            )],
        );
        let mut fill = |bounds: Bounds<Pixels>, radius: Pixels, color, edge| {
            window.paint_quad(quad(
                bounds,
                Corners::all(radius).clamp_radii_for_quad_size(bounds.size),
                color,
                px(1.),
                edge,
                BorderStyle::Solid,
            ));
        };
        fill(panel, lg, surface, line);
        for (y, color) in [
            (0.1, hex(0x34_d3_99)),
            (0.4, action),
            (0.7, hex(0xfb_bf_24)),
        ] {
            let row = within(panel, 0.11, y, 0.78, 0.2);
            let dot = row.size.height * 0.26;
            let top = row.center().y - dot / 2.;
            let place = Bounds::new(point(row.left(), top), size(dot, dot));
            fill(place, dot, color.opacity(0.55), none);
            let mut bar = within(row, 0., 0.35, 0.52, 0.3);
            bar.origin.x += dot + dp(4.);
            fill(bar, sm, line, none);
        }
    });
}

/// `ThemeWireframe`: one pane, or the light and the dark one side by side.
fn wireframe(panes: Vec<(Pane, [u32; 6])>) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            for (pane, colors) in panes {
                paint_wireframe(bounds, colors, pane, window);
            }
        },
    )
    .size_full()
}

fn mode_card(
    mode: AppearanceMode,
    current: AppearanceMode,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let selected = mode == current;
    let halves = [
        crate::theme_half(Appearance::Light, cx),
        crate::theme_half(Appearance::Dark, cx),
    ];
    let colors = [
        preview_colors(halves[0].as_deref(), false, cx),
        preview_colors(halves[1].as_deref(), true, cx),
    ];
    let shot = wireframe(match mode {
        AppearanceMode::Light => vec![(Pane::Whole, colors[0])],
        AppearanceMode::Dark => vec![(Pane::Whole, colors[1])],
        AppearanceMode::System => vec![(Pane::Left, colors[0]), (Pane::Right, colors[1])],
    });
    let unselected_bg = if theme.is_dark() {
        hex(0x11_11_11).opacity(0.6)
    } else {
        theme.card.opacity(0.6)
    };
    div()
        .id(SharedString::from(format!(
            "appearance-mode-{}",
            mode.label()
        )))
        .flex()
        .flex_col()
        .flex_1()
        .h(dp(180.))
        .p_2()
        .gap(dp(6.))
        .rounded(dp(12.))
        .border_1()
        .cursor_pointer()
        .when(selected, |card| {
            card.border_2()
                .p(dp(7.))
                .border_color(theme.ring)
                .bg(widgets::fade(theme.accent, 0.3))
        })
        .when(!selected, |card| {
            card.border_color(widgets::fade(theme.border, 0.7))
                .bg(unselected_bg)
        })
        .on_click(cx.listener(move |_, _, _, cx| {
            crate::set_appearance_mode(mode, cx);
            store::set_client(vec![("theme".into(), Value::from(mode.key()))], cx);
        }))
        .child(
            div()
                .w_full()
                .h(dp(140.))
                .rounded(dp(8.))
                .border_1()
                .border_color(widgets::fade(theme.border, 0.6))
                .overflow_hidden()
                .child(shot),
        )
        .child(
            div()
                .w_full()
                .text_center()
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if selected {
                    theme.foreground
                } else {
                    theme.muted_foreground
                })
                .child(mode.label()),
        )
        .into_any_element()
}

/// `setThemeHalf` / `setTheme`: which built-in theme owns each appearance (`None` is T3 Code),
/// applied to the window at once.
pub fn set_halves(light: Option<String>, dark: Option<String>, cx: &mut gpui_kit::App) {
    let mut halves = serde_json::Map::new();
    for (key, owner) in [("light", light), ("dark", dark)] {
        if let Some(id) = owner {
            halves.insert(key.into(), Value::from(id));
        }
    }
    store::set_client(vec![("themeHalves".into(), Value::Object(halves))], cx);
    let appearance = crate::ui::theme(cx).appearance;
    crate::set_appearance(appearance, cx);
}

/// `THEME_PREVIEW_RENDER_SPECS`, as centres of the accent and action glows, the accent's middle
/// opacity and the colour the canvas is mixed with.
type Glow = ((f32, f32), (f32, f32), f32, [f32; 3]);

/// `ThemePreviewCircle` for a saved theme: its canvas with an accent and an action glow,
/// blurred. The built-in themes ship as captures of the same drawing.
pub(super) fn orb_image(
    colors: &palette::Colors,
    dark: bool,
) -> std::sync::Arc<gpui_kit::RenderImage> {
    glow_image(colors, dark, 104, 52.)
}

/// [`orb_image`] in `side` pixels for a circle `width` wide: the blur is 3px at every size.
fn glow_image(
    colors: &palette::Colors,
    dark: bool,
    side: usize,
    width: f32,
) -> std::sync::Arc<gpui_kit::RenderImage> {
    type Cache = std::collections::HashMap<String, std::sync::Arc<gpui_kit::RenderImage>>;
    thread_local! {
        static ORBS: std::cell::RefCell<Cache> = std::cell::RefCell::default();
    }
    let hex = |role: &str| palette::to_hex(palette::color(colors, role)).unwrap_or_default();
    let (canvas, accent, action) = (hex("canvas"), hex("accent"), hex("messageAction"));
    let key = format!("{dark}{width}{canvas}{accent}{action}");
    if let Some(image) = ORBS.with_borrow(|orbs| orbs.get(&key).cloned()) {
        return image;
    }
    let lab = |hex: &str| palette::oklab(hex);
    let (accent_at, action_at, middle, target): Glow = if dark {
        ((0.28, 0.78), (0.82, 0.18), 0.62, lab("#09090b"))
    } else {
        ((0.72, 0.22), (0.18, 0.82), 0.72, lab("#ffffff"))
    };
    let mix = |a: [f32; 3], b: [f32; 3], t: f32| [0, 1, 2].map(|i| a[i] + (b[i] - a[i]) * t);
    let base = mix(target, lab(&canvas), 0.8);
    let (accent, action) = (lab(&accent), lab(&action));
    // `circle at x y`: the radius reaches the farthest corner.
    let reach = |(x, y): (f32, f32)| x.max(1. - x).hypot(y.max(1. - y));
    let glow = |x: f32, y: f32| {
        let away = |at: (f32, f32)| (x - at.0).hypot(y - at.1) / reach(at);
        let near = away(action_at);
        let color = mix(base, action, 0.45 * (1. - near / 0.55).max(0.));
        let near = away(accent_at);
        let strength = if near < 0.28 {
            1. - (1. - middle) * near / 0.28
        } else {
            middle * (1. - (near - 0.28) / 0.3).max(0.)
        };
        mix(color, accent, strength)
    };
    // The 1.1 scale spreads the drawing past the clip; the blur softens its own round edge.
    let mut pixels = vec![[0_f32; 4]; side * side];
    for (index, pixel) in pixels.iter_mut().enumerate() {
        let part = |at: usize| ((at as f32 + 0.5) / side as f32 - 0.5) / 1.1 + 0.5;
        let (x, y) = (part(index % side), part(index / side));
        if (x - 0.5).hypot(y - 0.5) <= 0.5 {
            let [r, g, b] = palette::oklab_to_srgb(glow(x, y));
            *pixel = [r, g, b, 1.];
        }
    }
    let sigma = 3.3 * side as f32 / width;
    let span = (sigma * 3.).ceil() as i32;
    let kernel: Vec<f32> = (-span..=span)
        .map(|at: i32| (-(at as f32).powi(2) / (2. * sigma * sigma)).exp())
        .collect();
    let total: f32 = kernel.iter().sum();
    for horizontal in [true, false] {
        let from = pixels.clone();
        for (index, pixel) in pixels.iter_mut().enumerate() {
            let (x, y) = ((index % side) as i32, (index / side) as i32);
            let mut sum = [0_f32; 4];
            for (offset, weight) in (-span..=span).zip(&kernel) {
                let (x, y) = if horizontal {
                    (x + offset, y)
                } else {
                    (x, y + offset)
                };
                let side = side as i32;
                if (0..side).contains(&x) && (0..side).contains(&y) {
                    let at = from[(y * side + x) as usize];
                    for (sum, channel) in sum.iter_mut().zip(at) {
                        *sum += channel * weight / total;
                    }
                }
            }
            *pixel = sum;
        }
    }
    let bytes = pixels
        .iter()
        .flat_map(|[r, g, b, a]| {
            let straight = |channel: f32| (channel / a.max(1e-3) * 255.).round().clamp(0., 255.);
            [
                straight(*b) as u8,
                straight(*g) as u8,
                straight(*r) as u8,
                (a * 255.).round() as u8,
            ]
        })
        .collect();
    let buffer = image::RgbaImage::from_raw(side as u32, side as u32, bytes).unwrap_or_default();
    let image = std::sync::Arc::new(gpui_kit::RenderImage::new(vec![image::Frame::new(buffer)]));
    ORBS.with_borrow_mut(|orbs| orbs.insert(key, image.clone()));
    image
}

/// A card's theme: T3 Code (`None`), a built-in one or a saved one.
#[derive(Clone)]
pub struct Card {
    pub id: Option<String>,
    pub label: String,
    pub saved: Option<Value>,
}

impl Card {
    /// The appearances the theme has colours for.
    pub fn modes(&self) -> Vec<Appearance> {
        match &self.saved {
            Some(saved) => palette::modes(saved),
            None => vec![Appearance::Light, Appearance::Dark],
        }
    }

    /// `ThemePreviewCircle` 12px wide and without its border: the blur takes most of it.
    pub fn dot(&self, mode: Appearance, cx: &mut gpui_kit::App) -> Div {
        let dark = mode == Appearance::Dark;
        let saved = match (&self.saved, self.id.as_deref()) {
            (Some(saved), _) => Some(saved.clone()),
            (None, Some(id)) => palette::definition(id, cx),
            (None, None) => None,
        };
        let colors = saved
            .and_then(|saved| palette::colors_for(&saved, mode))
            .unwrap_or_else(|| {
                let [canvas, accent, action] = if dark {
                    ["#0a0a0a", "#1c1c1f", "#8b9cff"]
                } else {
                    ["#fcfcfc", "#f4f4f5", "#4f46e5"]
                };
                [
                    ("canvas", canvas),
                    ("accent", accent),
                    ("messageAction", action),
                ]
                .map(|(role, color)| (role.to_owned(), Value::from(color)))
                .into_iter()
                .collect()
            });
        let (ring, shade) = if dark {
            (gpui_kit::white().opacity(0.14), 0.18)
        } else {
            (gpui_kit::black().opacity(0.1), 0.08)
        };
        div()
            .relative()
            .flex_none()
            .size(dp(12.))
            .rounded_full()
            .shadow(vec![gpui_kit::BoxShadow {
                color: gpui_kit::black().opacity(shade),
                offset: point(px(0.), px(1.)),
                blur_radius: px(2.),
                spread_radius: px(0.),
                inset: false,
            }])
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .rounded_full()
                    .border_1()
                    .border_color(ring),
            )
            .child(
                gpui_kit::img(glow_image(&colors, dark, 36, 12.))
                    .size_full()
                    .rounded_full(),
            )
    }

    /// `ThemePreviewCircle`, without its edge.
    pub fn drawing(&self, mode: Appearance) -> gpui_kit::Img {
        let dark = mode == Appearance::Dark;
        match &self.saved {
            Some(saved) => gpui_kit::img(orb_image(
                &palette::colors_for(saved, mode).unwrap_or_default(),
                dark,
            )),
            None => gpui_kit::img(SharedString::from(format!(
                "images/theme-orb-{}-{}.png",
                self.id.as_deref().unwrap_or("t3-code"),
                if dark { "dark" } else { "light" },
            ))),
        }
    }
}

/// Every theme to pick from: T3 Code, the built-in ones, then the saved ones.
pub fn cards(cx: &mut gpui_kit::App) -> Vec<Card> {
    let named = |id: Option<&str>, label: &str, saved: Option<Value>| Card {
        id: id.map(str::to_owned),
        label: label.to_owned(),
        saved,
    };
    let mut cards = vec![named(None, "T3 Code", None)];
    cards.extend(
        maintainer_themes()
            .into_iter()
            .map(|(id, label)| named(Some(id), label, None)),
    );
    cards.extend(palette::custom(cx).into_iter().map(|saved| {
        let text = |key: &str| saved[key].as_str().unwrap_or_default().to_owned();
        named(Some(&text("id")), &text("label"), Some(saved.clone()))
    }));
    cards
}

pub fn use_theme(card: &Card, cx: &mut gpui_kit::App) {
    let id = card.id.clone();
    match card.modes()[..] {
        [only] => assign(id, only, cx),
        _ => set_halves(id.clone(), id, cx),
    }
}

/// `assignHalf`: one appearance's owner.
pub(super) fn assign(id: Option<String>, mode: Appearance, cx: &mut gpui_kit::App) {
    let mut light = crate::theme_half(Appearance::Light, cx);
    let mut dark = crate::theme_half(Appearance::Dark, cx);
    match mode {
        Appearance::Light => light = id,
        Appearance::Dark => dark = id,
    }
    set_halves(light, dark, cx);
}

/// A card's Duplicate and, for a saved theme, Edit, Export and Remove. `collection` is the id of
/// a card that shows several themes.
pub(super) fn card_actions(
    card: &Card,
    collection: Option<String>,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> Div {
    let slug = card.id.clone().unwrap_or_else(|| "t3-code".into());
    let action = |name: &str, glyph: &'static str, label: &'static str, ink: Hsla| {
        let hover = theme.accent;
        div()
            .id(SharedString::from(format!("theme-{name}-{slug}")))
            .flex()
            .items_center()
            .justify_center()
            .size(dp(24.))
            .rounded(dp(6.))
            .hover(move |style| style.bg(hover))
            .tip(label)
            .child(crate::ui::icon(glyph, dp(14.), ink))
    };
    let duplicate = Session {
        editing: None,
        seed: card.id.clone(),
        name: Some(tr!("{label} copy", label = card.label)),
    };
    let mut actions = div().flex().flex_none().items_center().gap_1().child(
        action("copy", "copy", t("Duplicate theme"), theme.muted_foreground).on_click(cx.listener(
            move |_, _, _, cx| {
                cx.stop_propagation();
                cx.emit(SettingsEvent::EditTheme(duplicate.clone()));
            },
        )),
    );
    if let (Some(saved), Some(id)) = (card.saved.clone(), card.id.clone()) {
        let edit = Session {
            editing: Some(id.clone()),
            ..Session::default()
        };
        let title = tr!("Remove “{}”?", _ = card.label);
        actions = actions
            .child(
                action("edit", "pen-line", t("Edit theme"), theme.muted_foreground).on_click(
                    cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        cx.emit(SettingsEvent::EditTheme(edit.clone()));
                    }),
                ),
            )
            .child(
                action(
                    "export",
                    "upload",
                    t("Export theme file"),
                    theme.muted_foreground,
                )
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    export(&saved, cx);
                })),
            )
            .child(
                action(
                    "remove",
                    "trash-2",
                    if collection.is_some() {
                        t("Remove themes")
                    } else {
                        t("Remove theme")
                    },
                    theme.muted_foreground,
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    if let Some(collection) = &collection {
                        super::theme_collection::ask(this, collection, cx);
                        return;
                    }
                    let id = id.clone();
                    cx.emit(SettingsEvent::Confirm {
                        title: title.clone().into(),
                        description: t("You can bring it back anytime by importing its JSON file.")
                            .into(),
                        answer: None,
                        action: ConfirmAction::Run(std::rc::Rc::new(move |_, cx| {
                            remove(&id, cx);
                        })),
                    });
                })),
            );
    }
    actions
}

/// `ThemeLibraryCard` with `ThemePreviewCircles`: an orb per appearance, ringed when that theme
/// owns it. The card uses the theme for both; an orb for one.
fn theme_card(
    card: Card,
    owners: &[Option<String>; 2],
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let slug = card.id.clone().unwrap_or_else(|| "t3-code".into());
    let modes = match &card.saved {
        Some(saved) => palette::modes(saved),
        None => vec![Appearance::Light, Appearance::Dark],
    };
    let orbs: Vec<_> = modes
        .into_iter()
        .map(|mode| {
            let dark = mode == Appearance::Dark;
            let (key, icon_name) = if dark {
                ("dark", "moon")
            } else {
                ("light", "sun")
            };
            let picked = owners[usize::from(dark)] == card.id;
            let id = card.id.clone();
            let drawing = card.drawing(mode);
            div()
                .id(SharedString::from(format!("theme-orb-{slug}-{key}")))
                .relative()
                .flex()
                .items_center()
                .justify_center()
                .size(px(68.))
                .flex_none()
                .cursor_pointer()
                .tip(if dark {
                    t("Use for dark mode only")
                } else {
                    t("Use for light mode only")
                })
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    assign(id.clone(), mode, cx);
                }))
                .child(
                    div()
                        .flex_none()
                        .size(dp(56.))
                        .rounded_full()
                        .border_2()
                        .border_color(theme.background)
                        .overflow_hidden()
                        .child(drawing.size_full().rounded_full()),
                )
                .when(picked, |orb| {
                    orb.child(
                        div()
                            .absolute()
                            .inset_0()
                            .rounded_full()
                            .border_2()
                            .border_color(theme.ring),
                    )
                    .child(
                        div()
                            .absolute()
                            .right(dp(2.))
                            .bottom(dp(2.))
                            .size(dp(20.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_full()
                            .border_1()
                            .border_color(widgets::fade(theme.border, 0.7))
                            .bg(theme.background)
                            .child(crate::ui::icon(icon_name, dp(12.), theme.foreground)),
                    )
                })
        })
        .collect();
    let actions = card_actions(&card, None, theme, cx);
    let used = card.clone();
    div()
        .id(SharedString::from(format!("theme-card-{slug}")))
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .rounded(dp(12.))
        .border_1()
        .border_color(widgets::fade(theme.border, 0.7))
        .bg(theme.card.opacity(0.6))
        .cursor_pointer()
        .on_click(cx.listener(move |_, _, _, cx| use_theme(&used, cx)))
        .child(
            div()
                .flex()
                .justify_center()
                .gap(dp(10.))
                .pt(dp(12.))
                .children(orbs),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .px(dp(12.))
                .pt(dp(8.))
                .pb(dp(12.))
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(card.label),
                )
                .child(actions),
        )
        .into_any_element()
}

/// `downloadThemeFile`, through the system's Save dialog.
fn export(theme: &Value, cx: &mut Context<SettingsView>) {
    let name = format!("{}.json", theme["id"].as_str().unwrap_or("theme"));
    let contents = palette::file(theme);
    let downloads = std::env::var_os("HOME")
        .map(|home| std::path::PathBuf::from(home).join("Downloads"))
        .unwrap_or_default();
    let chosen = cx.prompt_for_new_path(&downloads, Some(&name));
    cx.spawn(async move |_, cx| {
        if let Ok(Ok(Some(path))) = chosen.await {
            let written = cx
                .background_spawn(async move { std::fs::write(path, contents) })
                .await;
            if let Err(error) = written {
                eprintln!("theme export failed: {error}");
            }
        }
    })
    .detach();
}

pub(super) fn remove(id: &str, cx: &mut Context<SettingsView>) {
    let keep = |mode: Appearance, cx: &mut Context<SettingsView>| {
        crate::theme_half(mode, cx).filter(|owner| owner != id)
    };
    let (light, dark) = (keep(Appearance::Light, cx), keep(Appearance::Dark, cx));
    palette::remove(id, cx);
    set_halves(light, dark, cx);
    cx.notify();
}

/// The built-in themes after T3 Code, from `assets/settings/themes.json`.
fn maintainer_themes() -> Vec<(&'static str, &'static str)> {
    crate::theme::THEMES["themes"]
        .as_array()
        .map(|themes| {
            themes
                .iter()
                .filter_map(|theme| Some((theme["id"].as_str()?, theme["label"].as_str()?)))
                .collect()
        })
        .unwrap_or_default()
}

/// `PanelAnimationsPreview`: a sidebar, chat and panel wireframe; a click folds the panels
/// (instantly here: the web's replay animates their widths for the chosen duration).
fn panel_preview(view: &SettingsView, theme: &Theme, cx: &mut Context<SettingsView>) -> AnyElement {
    let open = !view.scratch.contains_key("panel-preview-closed");
    let line = theme.muted_foreground;
    let bar = |width: f32, opacity: f32| {
        div()
            .h(dp(2.))
            .w(gpui_kit::relative(width))
            .rounded_full()
            .bg(line.opacity(opacity))
    };
    div()
        .id("panel-animations-preview")
        .flex()
        .w(dp(112.))
        .h(dp(40.))
        .p_1()
        .rounded(dp(8.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .overflow_hidden()
        .cursor_pointer()
        .on_click(cx.listener(|this, _, _, cx| {
            if this.scratch.remove("panel-preview-closed").is_none() {
                this.scratch
                    .insert("panel-preview-closed".into(), Value::Bool(true));
            }
            cx.notify();
        }))
        .child(
            div()
                .h_full()
                .flex_none()
                .w(dp(if open { 16. } else { 0. }))
                .rounded(dp(6.))
                .bg(theme.sidebar),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w_0()
                .px_1()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .gap_1()
                        .pt_1()
                        .child(bar(1., 0.25))
                        .child(bar(0.8, 0.2))
                        .child(bar(0.6, 0.15)),
                )
                .when(open, |middle| {
                    middle.child(
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .h(dp(8.))
                            .px_2()
                            .border_t_1()
                            .border_color(widgets::fade(theme.border, 0.7))
                            .bg(theme.foreground.opacity(0.05))
                            .child(
                                div()
                                    .h(px(1.))
                                    .w(gpui_kit::relative(0.667))
                                    .rounded_full()
                                    .bg(line.opacity(0.25)),
                            ),
                    )
                }),
        )
        .child(
            div()
                .h_full()
                .flex_none()
                .w(dp(if open { 20. } else { 0. }))
                .rounded(dp(6.))
                .bg(theme.muted),
        )
        .into_any_element()
}

impl SettingsView {
    /// `settings-slider` with its `output` beside it. Every step it is moved applies at once.
    #[allow(clippy::too_many_arguments)]
    fn slider_control(
        &mut self,
        id: &str,
        key: &'static str,
        min: f32,
        max: f32,
        step: f32,
        unit: &'static str,
        label: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let value = self.value(key, cx).as_f64().unwrap_or(f64::from(min)) as f32;
        let state = match self.sliders.get(id) {
            Some(state) => state.clone(),
            None => {
                let state = cx.new(|_| {
                    SliderState::new()
                        .min(min)
                        .max(max)
                        .step(step)
                        .default_value(value)
                });
                self.field_subscriptions.push(cx.subscribe_in(
                    &state,
                    window,
                    move |this, _, event: &SliderEvent, _, cx| {
                        let SliderEvent::Change(SliderValue::Single(value)) = event else {
                            return;
                        };
                        let value = Value::from(value.round() as i64);
                        if this.value(key, cx) != value {
                            this.update(vec![(key, value)], cx);
                        }
                    },
                ));
                self.sliders.insert(id.to_owned(), state.clone());
                state
            }
        };
        let theme = crate::ui::theme(cx).clone();
        // `<output>` then the `settings-slider` range, `sm:w-52` (13rem for durations).
        let (output_width, text) = if unit == "ms" {
            (64., format!("{} ms", value.round() as i64))
        } else {
            (48., format!("{}{unit}", value.round() as i64))
        };
        div()
            .flex()
            .items_center()
            .gap_3()
            .w(dp(208.))
            .child(
                div()
                    .flex_none()
                    .min_w(dp(output_width))
                    .px_2()
                    .py_1()
                    .rounded(dp(6.))
                    .bg(theme.muted)
                    .text_center()
                    .font_family(crate::prefs::mono_font())
                    .text_xs()
                    .line_height(dp(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(text),
            )
            .child(widgets::range(&state, label, &theme, window, cx))
            .into_any_element()
    }
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let current = crate::appearance_mode(cx);
    let modes = div()
        .flex()
        .gap_3()
        .child(mode_card(AppearanceMode::System, current, theme, cx))
        .child(mode_card(AppearanceMode::Light, current, theme, cx))
        .child(mode_card(AppearanceMode::Dark, current, theme, cx));
    let heading = |text: &'static str| {
        div()
            .text_base()
            .line_height(dp(24.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.foreground)
            .child(text)
    };
    let appearance = div()
        .id("appearance")
        .flex()
        .flex_col()
        .gap_3()
        .child(heading(t("Color scheme")).min_h(dp(28.)).px_4())
        .child(modes)
        .child(
            div()
                .mt_5()
                .flex()
                .items_center()
                .justify_between()
                .px_4()
                .child(heading(t("Themes")))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            widgets::outline_button(
                                "theme-create",
                                Some("paintbrush"),
                                t("Create theme"),
                                true,
                                theme,
                            )
                            .on_click(cx.listener(|_, _, _, cx| {
                                let shown = crate::ui::theme(cx).appearance;
                                let seed = crate::theme_half(shown, cx);
                                cx.emit(SettingsEvent::EditTheme(Session {
                                    seed,
                                    ..Session::default()
                                }));
                            })),
                        )
                        .child(
                            widgets::outline_button(
                                "theme-add",
                                Some("plus"),
                                t("Add theme"),
                                true,
                                theme,
                            )
                            .on_click(cx.listener(|_, _, _, cx| {
                                cx.emit(SettingsEvent::AddTheme);
                            })),
                        ),
                ),
        )
        .child({
            let owners = [
                crate::theme_half(Appearance::Light, cx),
                crate::theme_half(Appearance::Dark, cx),
            ];
            let (library, custom): (Vec<_>, Vec<_>) =
                cards(cx).into_iter().partition(|card| card.saved.is_none());
            let mut collections: Vec<Vec<Card>> = Vec::new();
            for card in custom {
                let saved = card.saved.clone().unwrap_or_default();
                let group = &saved["collection"]["id"];
                let same = |themes: &&mut Vec<Card>| {
                    group.is_string()
                        && themes[0]
                            .saved
                            .as_ref()
                            .is_some_and(|first| &first["collection"]["id"] == group)
                };
                match collections.iter_mut().find(same) {
                    Some(themes) => themes.push(card),
                    None => collections.push(vec![card]),
                }
            }
            let mut cards: Vec<_> = library
                .into_iter()
                .map(|card| theme_card(card, &owners, theme, cx))
                .collect();
            for mut themes in collections {
                cards.push(if themes.len() == 1 {
                    theme_card(themes.remove(0), &owners, theme, cx)
                } else {
                    super::theme_collection::card(view, &themes, &owners, theme, cx)
                });
            }
            // `repeat(auto-fit, minmax(min(100%, 16rem), 1fr))` with `gap-2`.
            let columns = (((widgets::place() + 8.) / 264.) as usize).max(1);
            let mut rows = div().flex().flex_col().gap_2();
            let mut cards = cards.into_iter().peekable();
            while cards.peek().is_some() {
                let row: Vec<_> = cards.by_ref().take(columns).collect();
                let blanks = columns - row.len();
                rows = rows.child(
                    div()
                        .flex()
                        .gap_2()
                        .children(row)
                        .children((0..blanks).map(|_| div().flex_1().min_w_0())),
                );
            }
            rows
        })
        .into_any_element();

    let stage = crate::stage::channel(view.session.read(cx));
    let described = crate::stage::description(stage, theme.appearance, cx);
    let none = crate::i18n::meaning(0xba30_0074_2703_0d21, "None");
    let (nightly, dev) = (t("Nightly artwork"), t("Dev artwork"));
    let pill = ("pill", t("Version pill"));
    let identified = match stage {
        Some(crate::stage::Channel::Dev) => choices(&[
            ("artwork", dev),
            ("nightly-artwork", nightly),
            pill,
            ("none", none),
        ]),
        Some(crate::stage::Channel::Nightly) => choices(&[
            ("artwork", nightly),
            ("dev-artwork", dev),
            pill,
            ("none", none),
        ]),
        None => choices(&[
            ("artwork", none),
            ("nightly-artwork", nightly),
            ("dev-artwork", dev),
        ]),
    };
    let contrast = view.slider_control(
        "appearance-contrast",
        "appearanceContrast",
        50.,
        200.,
        5.,
        "%",
        t("Contrast"),
        window,
        cx,
    );
    let glass = view.slider_control(
        "glass-opacity",
        "glassOpacity",
        40.,
        100.,
        5.,
        "%",
        t("Glass opacity"),
        window,
        cx,
    );
    let panel = view.slider_control(
        "panel-animations",
        "panelAnimationDurationMs",
        0.,
        400.,
        25.,
        "ms",
        t("Panel animation duration"),
        window,
        cx,
    );
    let advanced = vec![
        Row::new(title("panel-animations"))
            .description(t("Set how fast panels open and close."))
            .reset(view.reset_for("panel-animations", "panelAnimationDurationMs", theme, cx))
            .control(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(panel_preview(view, theme, cx))
                    .child(panel),
            )
            .render(theme),
        view.select_row(
            "environment-identification",
            described,
            "environmentIdentificationMode",
            identified,
            160.,
            theme,
            cx,
        ),
        view.switch_row(
            "composer-context",
            t("Keep branch and worktree controls below the composer after a thread starts."),
            "persistComposerContextStrip",
            theme,
            cx,
        ),
    ];
    let interface = vec![
        Row::new(title("setting-appearance-contrast"))
            .description(t("Adjust the contrast of colors and borders across the interface."))
            .reset(view.reset_for("appearance-contrast", "appearanceContrast", theme, cx))
            .control(contrast)
            .render(theme),
        Row::new(title("setting-glass-opacity"))
            .description(t("Higher values make menus, dialogs, and the composer more solid."))
            .reset(view.reset_for("glass-opacity", "glassOpacity", theme, cx))
            .control(glass)
            .render(theme),
        view.select_row(
            "chat-width",
            t("Set how wide messages and the composer can grow on large screens."),
            "chatWidth",
            choices(&[("comfortable", t("Comfortable")), ("wide", t("Wide")), ("full", t("Full"))]),
            160.,
            theme,
            cx,
        ),
        view.select_row(
            "html-preview-width",
            t("Let HTML previews in a chat grow wider than its messages, which stay centered."),
            "htmlPreviewWidth",
            choices(&[("chat", t("Match chat")), ("wide", t("Wide")), ("full", t("Full"))]),
            160.,
            theme,
            cx,
        ),
        Row::new(title("thread-details-items"))
            .description(
                t("Choose what the thread details card shows. On the card, right-click for this list or drag an item to move it."),
            )
            .reset(items::customized(cx).then(|| {
                widgets::reset_button("thread-details-items-reset", theme)
                    .tip(t("Reset to default"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        items::reset(cx);
                        cx.notify();
                    }))
                    .into_any_element()
            }))
            .control(details_items(view, theme, cx))
            .render(theme),
        Row::new(title("sidebar-row-layout"))
            .description(t("Choose what sidebar thread cards show, and where."))
            .reset((!Layout::of(cx).is_default()).then(|| {
                widgets::reset_button("sidebar-row-layout-reset", theme)
                    .tip(t("Reset to default"))
                    .on_click(cx.listener(|_, _, _, cx| {
                        Layout::default().save(cx);
                        cx.notify();
                    }))
                    .into_any_element()
            }))
            .control(
                widgets::outline_button("sidebar-row-layout", None, t("Customize"), false, theme)
                    .w(dp(160.))
                    .on_click(cx.listener(|this, _, _, cx| {
                        super::wizard::open(this, super::row_layout::DIALOG, cx);
                    })),
            )
            .render(theme),
        view.select_row(
            "effort-display",
            t("Show reasoning effort in the composer as its name, such as High, or as bars."),
            "effortDisplay",
            choices(&[("label", t("Word")), ("bars", t("Bars"))]),
            160.,
            theme,
            cx,
        ),
        view.switch_row(
            "math-rendering",
            t("Typeset LaTeX math, such as $x^2$ or \\[x^2\\], in messages and Markdown previews. The composer keeps TeX source editable."),
            "mathRenderingEnabled",
            theme,
            cx,
        ),
        view.advanced("appearance-interface", advanced, theme, cx),
    ];

    let sizes = |values: &[i64]| -> Vec<super::Choice> {
        values
            .iter()
            .map(|size| super::Choice::new(*size, format!("{size} px")))
            .collect()
    };
    #[allow(clippy::too_many_arguments)]
    let font_row = |view: &mut SettingsView,
                    id: &str,
                    title_text: Option<&'static str>,
                    family_key: &'static str,
                    size_key: &'static str,
                    placeholder: &str,
                    description: &str,
                    size_options: Vec<super::Choice>,
                    preview: Option<AnyElement>,
                    window: &mut Window,
                    cx: &mut Context<SettingsView>| {
        let family = view.str(family_key, cx);
        let field = view.text_field(
            &format!("{id}-family"),
            &family,
            placeholder,
            Some(176.),
            window,
            cx,
            move |this, text, cx| this.update(vec![(family_key, Value::from(text.trim()))], cx),
        );
        let size = view.value(size_key, cx);
        let select = view.select(
            &format!("{id}-size"),
            &size,
            size_options,
            160.,
            theme,
            cx,
            move |this, value, cx| this.update(vec![(size_key, value)], cx),
        );
        let row = Row::new(title_text.map_or_else(|| title(id), SharedString::from))
            .description(description.to_owned())
            .control(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(field)
                    .child(select),
            );
        match preview {
            Some(preview) => row.children(preview),
            None => row,
        }
        .render(theme)
    };
    let size_of = |view: &SettingsView, key: &str, cx: &mut Context<SettingsView>| {
        view.value(key, cx).as_f64().unwrap_or(13.) as f32
    };
    let sans = view.str("fontFamilySans", cx);
    let composer = view.str("fontFamilyComposer", cx);
    let prompt_family = if composer.trim().is_empty() {
        sans.clone()
    } else {
        composer
    };
    let code_family = view.str("fontFamilyCode", cx);
    let prompt_size = size_of(view, "fontSizePrompt", cx);
    let code_size = size_of(view, "fontSizeCode", cx);
    let interface_family = if sans.trim().is_empty() {
        "Inter Variable".to_owned()
    } else {
        sans.trim().to_owned()
    };
    // `t3code:typography-advanced`: separate prompt, code and terminal fonts.
    let advanced_fonts = view.bool("typographyAdvanced", cx);
    let mut typography = Vec::new();
    if advanced_fonts {
        typography.push(font_row(
            view,
            "interface-font",
            None,
            "fontFamilySans",
            "fontSizeInterface",
            "Inter Variable",
            t("Everything outside code blocks and the terminal."),
            sizes(&(12..=20).collect::<Vec<_>>()),
            None,
            window,
            cx,
        ));
        let preview = font_previews::prompt(theme, &prompt_family, prompt_size);
        typography.push(font_row(
            view,
            "prompt-font",
            None,
            "fontFamilyComposer",
            "fontSizePrompt",
            &interface_family,
            t("Only the box you write prompts in. Mono works well here."),
            sizes(&(12..=20).collect::<Vec<_>>()),
            Some(preview),
            window,
            cx,
        ));
        let preview = font_previews::code(theme, &code_family, code_size);
        typography.push(font_row(
            view,
            "code-font",
            None,
            "fontFamilyCode",
            "fontSizeCode",
            "Liberation Mono",
            t("Code blocks, diffs, and file previews."),
            sizes(&(10..=18).collect::<Vec<_>>()),
            Some(preview),
            window,
            cx,
        ));
        let preview = font_previews::terminal(theme);
        typography.push(font_row(
            view,
            "terminal-font",
            None,
            "fontFamilyTerminal",
            "fontSizeTerminal",
            "Liberation Mono",
            t("Terminal output, independent from code blocks and diffs."),
            sizes(&(8..=20).collect::<Vec<_>>()),
            Some(preview),
            window,
            cx,
        ));
    } else {
        let preview = font_previews::prompt(theme, &prompt_family, prompt_size);
        typography.push(font_row(
            view,
            "interface-font",
            None,
            "fontFamilySans",
            "fontSizeInterface",
            "Inter Variable",
            t("Everything outside code blocks and the terminal."),
            sizes(&(12..=20).collect::<Vec<_>>()),
            Some(preview),
            window,
            cx,
        ));
        let preview = div()
            .child(font_previews::code(theme, &code_family, code_size))
            .child(font_previews::terminal(theme))
            .into_any_element();
        typography.push(font_row(
            view,
            "code-font",
            Some(t("Monospace font")),
            "fontFamilyCode",
            "fontSizeCode",
            "Liberation Mono",
            t("Code blocks, diffs, file previews, and the terminal."),
            sizes(&(10..=18).collect::<Vec<_>>()),
            Some(preview),
            window,
            cx,
        ));
    }
    typography.push(view.switch_row(
        "word-wrap",
        t("Wrap long lines in code blocks, diffs, and file previews by default."),
        "wordWrap",
        theme,
        cx,
    ));
    // `FontSmoothingRow` is macOS-only.
    let separate = Row::new(title("separate-fonts"))
        .description(t(
            "Set the prompt, code, and terminal fonts separately instead of one monospace font.",
        ))
        .control(view.switch(
            "separate-fonts",
            advanced_fonts,
            move |this, cx| {
                this.update(
                    vec![("typographyAdvanced", Value::Bool(!advanced_fonts))],
                    cx,
                );
            },
            theme,
            cx,
        ))
        .render(theme);
    typography.push(view.advanced("typography", vec![separate], theme, cx));

    vec![
        appearance,
        page_section("appearance-interface", t("Interface"), interface, theme),
        page_section("typography", t("Typography"), typography, theme),
    ]
}
