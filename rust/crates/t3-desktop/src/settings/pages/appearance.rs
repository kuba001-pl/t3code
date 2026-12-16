//! `AppearanceSettingsPanel`: color scheme, themes, interface, typography.

use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Div, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, SharedString, StatefulInteractiveElement, Styled, Window, div, px, rgb,
};
use serde_json::Value;

use super::choices;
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

/// `AppearanceModePreview`: the miniature app the color scheme cards draw.
fn preview(dark: bool) -> Div {
    let (bg, sidebar, row1, row2, row3, pill, card, accent) = if dark {
        (
            0x0a_0a_0a, 0x0f_0f_10, 0x12_12_12, 0x27_27_2a, 0x27_27_2a, 0x27_27_2a, 0x12_12_12,
            0x8b_9c_ff,
        )
    } else {
        (
            0xfc_fc_fc, 0xfa_fa_fa, 0xff_ff_ff, 0xf4_f4_f5, 0xe4_e4_e7, 0xe4_e4_e7, 0xff_ff_ff,
            0x4f_46_e5,
        )
    };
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
    let shot = match mode {
        AppearanceMode::Light => preview(false),
        AppearanceMode::Dark => preview(true),
        // System: light on the left, dark on the right.
        AppearanceMode::System => div()
            .relative()
            .size_full()
            .child(div().absolute().inset_0().child(preview(false)))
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
                            .child(preview(true)),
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
                .border_color(theme.primary)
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

/// `ThemeSettings`: this client draws the T3 Code theme only.
fn theme_card(theme: &Theme) -> AnyElement {
    let swatch = |color: u32, icon_name: &'static str| {
        div()
            .relative()
            .size(px(68.))
            .child(
                div()
                    .absolute()
                    .left(px(5.))
                    .top(px(5.))
                    .size(px(57.))
                    .rounded_full()
                    .border_2()
                    .border_color(theme.background)
                    .bg(hex(color)),
            )
            // The theme in use: a primary ring around both halves.
            .child(
                div()
                    .absolute()
                    .left(px(1.))
                    .top(px(1.))
                    .size(px(65.))
                    .rounded_full()
                    .border_2()
                    .border_color(theme.primary),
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
    };
    div()
        .flex()
        .flex_col()
        .w(px(267.))
        .h(px(126.))
        .rounded(px(12.))
        .border_1()
        .border_color(widgets::fade(theme.border, 0.7))
        .bg(if theme.is_dark() {
            hex(0x11_11_11).opacity(0.6)
        } else {
            theme.card
        })
        .child(
            div()
                .flex()
                .justify_center()
                .gap(px(10.))
                .pt(px(12.))
                .child(swatch(0xfd_fd_fd, "sun"))
                .child(swatch(0x0a_0a_0a, "moon")),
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
                        .child("T3 Code"),
                )
                .child(crate::ui::icon("copy", px(14.), theme.foreground).opacity(0.64)),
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
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().w(px(192.)).child(Slider::new(&state)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(48.))
                    .h(px(24.))
                    .rounded(px(6.))
                    .bg(theme.foreground.opacity(0.031))
                    .text_xs()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.foreground)
                    .child(format!("{} {unit}", value.round() as i64)),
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
        .child(div().flex().flex_wrap().gap_2().child(theme_card(theme)))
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
            .control(panel)
            .render(theme),
        view.select_row(
            "environment-identification",
            "Show Dev or Nightly artwork in the sidebar header.",
            "environmentIdentificationMode",
            choices(&[
                ("artwork", "Artwork"),
                ("nightly-artwork", "Nightly artwork"),
                ("dev-artwork", "Dev artwork"),
                ("pill", "Version pill"),
                ("none", "None"),
            ]),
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
    let font_row = |view: &mut SettingsView,
                    id: &str,
                    family_key: &'static str,
                    size_key: &'static str,
                    placeholder: &str,
                    description: &str,
                    size_options: Vec<super::Choice>,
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
        Row::new(title(id))
            .description(description.to_owned())
            .control(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(field)
                    .child(select),
            )
            .render(theme)
    };
    let typography = vec![
        font_row(
            view,
            "interface-font",
            "fontFamilySans",
            "fontSizeInterface",
            "Inter Variable",
            "Everything outside code blocks and the terminal.",
            sizes(&(12..=20).collect::<Vec<_>>()),
            window,
            cx,
        ),
        font_row(
            view,
            "code-font",
            "fontFamilyCode",
            "fontSizeCode",
            "Liberation Mono",
            "Code blocks, diffs, file previews, and the terminal.",
            sizes(&(10..=18).collect::<Vec<_>>()),
            window,
            cx,
        ),
        view.switch_row(
            "word-wrap",
            "Wrap long lines in code blocks, diffs, and file previews by default.",
            "wordWrap",
            theme,
            cx,
        ),
    ];

    vec![
        appearance,
        page_section("appearance-interface", "Interface", interface, theme),
        page_section("typography", "Typography", typography, theme),
    ]
}
