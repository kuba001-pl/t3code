//! `AppearanceSettingsPanel`: color scheme, themes, interface, typography.

use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px, rgb,
};
use serde_json::Value;

use super::{choices, font_previews};
use crate::settings::widgets::{self, Row};
use crate::settings::{SettingsView, page_section, store, title};
use crate::theme::{AppearanceMode, Theme};

fn hex(value: u32) -> Hsla {
    rgb(value).into()
}

fn block(x: f32, y: f32, w: f32, h: f32, color: Hsla, radius: f32) -> Div {
    div()
        .absolute()
        .left(px(x))
        .top(px(y))
        .w(px(w))
        .h(px(h))
        .rounded(px(radius))
        .bg(color)
}

/// A theme half's `ThemeCardPreviewColors`: canvas, sidebar, surface, accent surface, message
/// surface, message action. `None` is T3 Code's `STANDARD_THEME_PREVIEW_COLORS`.
fn preview_colors(id: Option<&str>, dark: bool) -> [u32; 6] {
    let standard = if dark {
        [
            0x0a_0a_0a, 0x0f_0f_10, 0x12_12_12, 0x27_27_2a, 0x27_27_2a, 0x8b_9c_ff,
        ]
    } else {
        [
            0xfc_fc_fc, 0xfa_fa_fa, 0xff_ff_ff, 0xf4_f4_f5, 0xe4_e4_e7, 0x4f_46_e5,
        ]
    };
    let Some(roles) = id.and_then(|id| {
        crate::theme::THEMES["themes"]
            .as_array()?
            .iter()
            .find(|theme| theme["id"] == id)?
            .get("modes")?
            .get(if dark { "dark" } else { "light" })
    }) else {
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
        if let Some(value) = roles[key]
            .as_str()
            .and_then(|value| u32::from_str_radix(value.trim_start_matches('#'), 16).ok())
        {
            *color = value;
        }
    }
    colors
}

/// `ThemeWireframe`: the miniature app the color scheme cards draw.
fn preview(colors: [u32; 6]) -> Div {
    let [bg, sidebar, card, row2, row3, accent] = colors;
    let (row1, pill) = (card, row3);
    let text = Hsla::from(rgb(0x80_80_80)).opacity(0.251);
    let dot_line = |y: f32, color: u32| {
        [
            block(5., y, 3., 3., hex(color).opacity(0.55), 2.),
            block(12., y, 20., 4., text, 4.),
        ]
    };
    div()
        .relative()
        .size_full()
        .bg(hex(bg))
        .child(block(0., 0., 54., 138., hex(sidebar), 0.))
        .child(block(7., 11., 39., 11., hex(row1), 6.))
        .child(block(7., 30., 39., 10., hex(row2), 6.))
        .child(block(7., 44., 39., 10., hex(row3), 6.).opacity(0.7))
        .child(block(7., 58., 39., 10., hex(row3), 6.).opacity(0.5))
        .child(block(117., 15., 59., 12., hex(pill), 8.))
        .child(block(66., 39., 83., 7., text, 4.))
        .child(block(66., 52., 64., 7., text, 4.))
        .child(
            block(64., 106., 166., 21., hex(card), 6.)
                .child(block(4., 8., 54., 5., text, 3.).opacity(0.7))
                .child(block(150., 5., 12., 12., hex(accent), 6.)),
        )
        .child(
            block(184., 11., 49., 63., hex(card), 8.)
                .children(dot_line(11., 0x34_d3_99))
                .children(dot_line(30., accent))
                .children(dot_line(49., 0xfb_bf_24)),
        )
}

fn mode_card(
    mode: AppearanceMode,
    current: AppearanceMode,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let selected = mode == current;
    let halves = [
        crate::theme_half(crate::theme::Appearance::Light, cx),
        crate::theme_half(crate::theme::Appearance::Dark, cx),
    ];
    let light = || preview(preview_colors(halves[0].as_deref(), false));
    let dark = || preview(preview_colors(halves[1].as_deref(), true));
    let shot = match mode {
        AppearanceMode::Light => light(),
        AppearanceMode::Dark => dark(),
        // System: light on the left, dark on the right.
        AppearanceMode::System => div()
            .relative()
            .size_full()
            .child(div().absolute().inset_0().child(light()))
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(122.))
                    .right_0()
                    .overflow_hidden()
                    .child(
                        div()
                            .absolute()
                            .left(px(-122.))
                            .w(px(245.))
                            .h(px(138.))
                            .child(dark()),
                    ),
            ),
    };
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
        .h(px(180.))
        .p(px(9.))
        .gap(px(6.))
        .rounded(px(12.))
        .border_1()
        .cursor_pointer()
        .when(selected, |card| {
            card.border_2()
                .p(px(8.))
                .border_color(theme.ring)
                .bg(theme.foreground.opacity(0.012))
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
                .h(px(140.))
                .rounded(px(8.))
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
                .line_height(px(16.))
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
fn set_halves(light: Option<String>, dark: Option<String>, cx: &mut gpui_kit::App) {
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

/// `ThemeLibraryCard` with `ThemePreviewCircles`: a light and a dark orb, ringed when that
/// theme owns the appearance. The card uses the theme for both; an orb for one.
fn theme_card(
    id: Option<&'static str>,
    label: &'static str,
    owners: &[Option<String>; 2],
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let slug = id.unwrap_or("t3-code");
    let orb = |mode: usize, cx: &mut Context<SettingsView>| {
        let (key, icon_name) = if mode == 0 {
            ("light", "sun")
        } else {
            ("dark", "moon")
        };
        let picked = owners[mode].as_deref() == id;
        let others = owners.clone();
        div()
            .id(SharedString::from(format!("theme-orb-{slug}-{key}")))
            .relative()
            .size(px(68.))
            .flex_none()
            .cursor_pointer()
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                let mut next = others.clone();
                next[mode] = id.map(str::to_owned);
                let [light, dark] = next;
                set_halves(light, dark, cx);
            }))
            .child(
                div()
                    .absolute()
                    .left(px(5.))
                    .top(px(5.))
                    .size(px(57.))
                    .rounded_full()
                    .border_2()
                    .border_color(theme.background)
                    .overflow_hidden()
                    .child(
                        gpui_kit::img(SharedString::from(format!(
                            "images/theme-orb-{slug}-{key}.png"
                        )))
                        .size_full()
                        .rounded_full(),
                    ),
            )
            .when(picked, |orb| {
                orb.child(
                    div()
                        .absolute()
                        .left(px(1.))
                        .top(px(1.))
                        .size(px(65.))
                        .rounded_full()
                        .border_2()
                        .border_color(theme.ring),
                )
                .child(
                    div()
                        .absolute()
                        .right(px(2.))
                        .bottom(px(2.))
                        .size(px(20.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_full()
                        .border_1()
                        .border_color(widgets::fade(theme.border, 0.7))
                        .bg(theme.background)
                        .child(crate::ui::icon(icon_name, px(12.), theme.foreground)),
                )
            })
    };
    let light = orb(0, cx);
    let dark = orb(1, cx);
    div()
        .id(SharedString::from(format!("theme-card-{slug}")))
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .h(px(126.))
        .rounded(px(12.))
        .border_1()
        .border_color(widgets::fade(theme.border, 0.7))
        .bg(theme.card.opacity(0.6))
        .cursor_pointer()
        .on_click(cx.listener(move |_, _, _, cx| {
            set_halves(id.map(str::to_owned), id.map(str::to_owned), cx);
        }))
        .child(
            div()
                .flex()
                .justify_center()
                .gap(px(10.))
                .pt(px(12.))
                .child(light)
                .child(dark),
        )
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .px(px(12.))
                .pt(px(9.))
                .child(
                    div()
                        .text_sm()
                        .line_height(px(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(theme.foreground)
                        .child(label),
                )
                .child(crate::ui::icon("copy", px(14.), theme.foreground).opacity(0.64)),
        )
        .into_any_element()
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
    let open = view.scratch.get("panel-preview-closed").is_none();
    let line = theme.muted_foreground;
    let bar = |width: f32, opacity: f32| {
        div()
            .h(px(2.))
            .w(gpui_kit::relative(width))
            .rounded_full()
            .bg(line.opacity(opacity))
    };
    div()
        .id("panel-animations-preview")
        .flex()
        .w(px(112.))
        .h(px(40.))
        .p_1()
        .rounded(px(8.))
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
                .w(px(if open { 16. } else { 0. }))
                .rounded(px(6.))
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
                            .h(px(8.))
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
                .w(px(if open { 20. } else { 0. }))
                .rounded(px(6.))
                .bg(theme.muted),
        )
        .into_any_element()
}

impl SettingsView {
    /// A 0..n slider with the web's `output` beside it; commits on release.
    #[allow(clippy::too_many_arguments)]
    fn slider_control(
        &mut self,
        id: &str,
        key: &'static str,
        min: f32,
        max: f32,
        step: f32,
        unit: &'static str,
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
                        if let SliderEvent::Release(
                            gpui_kit::component::slider::SliderValue::Single(value),
                        ) = event
                        {
                            this.update(vec![(key, Value::from(value.round() as i64))], cx);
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
            .w(px(208.))
            .child(
                div()
                    .flex_none()
                    .min_w(px(output_width))
                    .px_2()
                    .py_1()
                    .rounded(px(6.))
                    .bg(theme.muted)
                    .text_center()
                    .font_family(crate::assets::MONO_FONT)
                    .text_xs()
                    .line_height(px(16.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(text),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Slider::new(&state)
                        .bg(theme.primary)
                        .text_color(theme.background),
                ),
            )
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
            .line_height(px(24.))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme.foreground)
            .child(text)
    };
    let appearance = div()
        .id("appearance")
        .flex()
        .flex_col()
        .gap_3()
        .child(heading("Color scheme").min_h(px(28.)).px_4())
        .child(modes)
        .child(
            div()
                .mt_5()
                .flex()
                .items_center()
                .justify_between()
                .px_4()
                .child(heading("Themes"))
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            widgets::outline_button(
                                "theme-create",
                                Some("paintbrush"),
                                "Create theme",
                                true,
                                theme,
                            )
                            .opacity(0.64),
                        )
                        .child(
                            widgets::outline_button(
                                "theme-add",
                                Some("plus"),
                                "Add theme",
                                true,
                                theme,
                            )
                            .opacity(0.64),
                        ),
                ),
        )
        .child({
            let owners = [
                crate::theme_half(crate::theme::Appearance::Light, cx),
                crate::theme_half(crate::theme::Appearance::Dark, cx),
            ];
            let mut cards = vec![theme_card(None, "T3 Code", &owners, theme, cx)];
            for (id, label) in maintainer_themes() {
                cards.push(theme_card(Some(id), label, &owners, theme, cx));
            }
            // `repeat(auto-fit, minmax(16rem, 1fr))`: three to a row in the settings pane.
            let mut rows = div().flex().flex_col().gap_2();
            let mut cards = cards.into_iter().peekable();
            while cards.peek().is_some() {
                let row: Vec<_> = cards.by_ref().take(3).collect();
                rows = rows.child(div().flex().gap_2().children(row));
            }
            rows
        })
        .into_any_element();

    let contrast = view.slider_control(
        "appearance-contrast",
        "appearanceContrast",
        50.,
        200.,
        5.,
        "%",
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
        window,
        cx,
    );
    let advanced = vec![
        Row::new(title("panel-animations"))
            .description("Set how fast panels open and close.")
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
        // `environmentIdentificationOptions`: debug builds are this client's "Dev" stage
        // (`sidebar.rs` draws the Dev art), so "artwork" reads as that channel's art.
        view.select_row(
            "environment-identification",
            if cfg!(debug_assertions) {
                "Choose how Dev and Nightly environments are identified."
            } else {
                "Show Dev or Nightly artwork in the sidebar header."
            },
            "environmentIdentificationMode",
            if cfg!(debug_assertions) {
                choices(&[
                    ("artwork", "Dev artwork"),
                    ("nightly-artwork", "Nightly artwork"),
                    ("pill", "Version pill"),
                    ("none", "None"),
                ])
            } else {
                choices(&[
                    ("artwork", "None"),
                    ("nightly-artwork", "Nightly artwork"),
                    ("dev-artwork", "Dev artwork"),
                ])
            },
            160.,
            theme,
            cx,
        ),
        view.switch_row(
            "composer-context",
            "Keep branch and worktree controls below the composer after a thread starts.",
            "persistComposerContextStrip",
            theme,
            cx,
        ),
    ];
    let interface = vec![
        Row::new(title("setting-appearance-contrast"))
            .description("Adjust the contrast of colors and borders across the interface.")
            .reset(view.reset_for("appearance-contrast", "appearanceContrast", theme, cx))
            .control(contrast)
            .render(theme),
        Row::new(title("setting-glass-opacity"))
            .description("Higher values make menus, dialogs, and the composer more solid.")
            .reset(view.reset_for("glass-opacity", "glassOpacity", theme, cx))
            .control(glass)
            .render(theme),
        view.select_row(
            "chat-width",
            "Set how wide messages and the composer can grow on large screens.",
            "chatWidth",
            choices(&[("comfortable", "Comfortable"), ("wide", "Wide"), ("full", "Full")]),
            160.,
            theme,
            cx,
        ),
        view.select_row(
            "html-preview-width",
            "Let HTML previews in a chat grow wider than its messages, which stay centered.",
            "htmlPreviewWidth",
            choices(&[("chat", "Match chat"), ("wide", "Wide"), ("full", "Full")]),
            160.,
            theme,
            cx,
        ),
        Row::new(title("thread-details-items"))
            .description(
                "Choose what the thread details card shows. On the card, right-click for this list or drag an item to move it.",
            )
            .control(
                widgets::outline_button("thread-details-menu", None, "11 of 15 on", false, theme)
                    .w(px(160.))
                    .justify_between()
                    .child(crate::ui::icon("chevron-down", px(16.), theme.foreground))
                    .opacity(0.64),
            )
            .render(theme),
        Row::new(title("sidebar-row-layout"))
            .description("Choose what sidebar thread cards show, and where.")
            .control(
                widgets::outline_button("sidebar-row-layout", None, "Customize", false, theme)
                    .w(px(160.))
                    .opacity(0.64),
            )
            .render(theme),
        view.select_row(
            "effort-display",
            "Show reasoning effort in the composer as its name, such as High, or as bars.",
            "effortDisplay",
            choices(&[("label", "Word"), ("bars", "Bars")]),
            160.,
            theme,
            cx,
        ),
        view.switch_row(
            "math-rendering",
            "Typeset LaTeX math, such as $x^2$ or \\[x^2\\], in messages and Markdown previews. The composer keeps TeX source editable.",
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
            "Everything outside code blocks and the terminal.",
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
            "Only the box you write prompts in. Mono works well here.",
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
            "Code blocks, diffs, and file previews.",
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
            "Terminal output, independent from code blocks and diffs.",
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
            "Everything outside code blocks and the terminal.",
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
            Some("Monospace font"),
            "fontFamilyCode",
            "fontSizeCode",
            "Liberation Mono",
            "Code blocks, diffs, file previews, and the terminal.",
            sizes(&(10..=18).collect::<Vec<_>>()),
            Some(preview),
            window,
            cx,
        ));
    }
    typography.push(view.switch_row(
        "word-wrap",
        "Wrap long lines in code blocks, diffs, and file previews by default.",
        "wordWrap",
        theme,
        cx,
    ));
    // `FontSmoothingRow` is macOS-only.
    let separate = Row::new(title("separate-fonts"))
        .description(
            "Set the prompt, code, and terminal fonts separately instead of one monospace font.",
        )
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
        page_section("appearance-interface", "Interface", interface, theme),
        page_section("typography", "Typography", typography, theme),
    ]
}
