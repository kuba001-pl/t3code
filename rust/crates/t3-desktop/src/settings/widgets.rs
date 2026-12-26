//! The settings building blocks, measured from the web app at 1200x800 (`settingsLayout.tsx`,
//! `SettingsGroup.tsx`, `ui/switch.tsx`, `ui/select.tsx`, `ui/button.tsx`, `ui/badge.tsx`).

use gpui_kit::base::slider::{SliderIndicator, SliderState, SliderThumb, SliderTrack};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, BoxShadow, Div, ElementId, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, ParentElement, Pixels, ScrollHandle, SharedString, Stateful,
    StatefulInteractiveElement as _, Styled, Window, div, point, px, relative,
};

use crate::prefs::dp;
use crate::theme::{Theme, radius, radius_xl};
use crate::ui::icon;

/// Scales a colour's alpha (`border/60` on an already translucent token).
pub fn fade(color: Hsla, factor: f32) -> Hsla {
    let mut color = color;
    color.a *= factor;
    color
}

/// `top` composited over an opaque `bottom`. GPUI paints a box shadow under a translucent fill,
/// so a shadowed surface takes its blended colour as an opaque fill instead.
pub fn over(top: Hsla, bottom: Hsla) -> Hsla {
    let (t, b) = (top.to_rgb(), bottom.to_rgb());
    let mix = |a: f32, b: f32| a * top.a + b * (1. - top.a);
    gpui_kit::Rgba {
        r: mix(t.r, b.r),
        g: mix(t.g, b.g),
        b: mix(t.b, b.b),
        a: 1.,
    }
    .into()
}

/// `bg-sidebar` behind the settings navigation.
pub fn nav_bg(theme: &Theme) -> Hsla {
    theme.settings_nav
}

/// `settings-slider`: the thumb's whole width stays on the track, so its centre runs from half a
/// thumb after the start to half a thumb before the end.
pub fn range(
    state: &Entity<SliderState>,
    label: &'static str,
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement {
    let focus = window
        .use_keyed_state(("range-focus", state.entity_id()), cx, |_, cx| {
            cx.focus_handle()
        })
        .read(cx)
        .clone();
    let part = state.read(cx).percentage().end;
    let ringed = focus.is_focused(window) && window.last_input_was_keyboard();
    let bar = || div().absolute().top(dp(9.)).h(dp(6.)).rounded_full();
    let shade = theme.foreground;
    let face = div()
        .id("range-face")
        .absolute()
        .inset_0()
        .rounded_full()
        .border(px(2.))
        .border_color(theme.primary)
        .bg(theme.background)
        .shadow(vec![crate::ui::css_shadow(shade.opacity(0.12), 1., 2., 0.)])
        .group_hover("range", move |face| {
            face.inset(dp(-0.64)).shadow(vec![crate::ui::css_shadow(
                shade.opacity(0.2),
                1.,
                3.,
                0.,
            )])
        })
        .group_active("range", |face| face.inset(dp(0.48)))
        .when(ringed, |face| {
            face.p(px(1.)).child(
                div()
                    .size_full()
                    .rounded_full()
                    .border(px(2.))
                    .border_color(theme.ring),
            )
        });
    let slider = gpui_kit::base::Slider::new(state)
        .track_focus(&focus.tab_stop(true))
        .accessibility_label(label)
        .w_full()
        .cursor_pointer();
    let slider = slider.child(
        SliderTrack::new(state)
            .relative()
            .w_full()
            .h(dp(24.))
            .child(
                bar()
                    .left_0()
                    .right_0()
                    .bg(theme.muted_foreground.opacity(0.22)),
            )
            .child(
                SliderIndicator::new(state)
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(dp(8.))
                    .right(dp(8.))
                    .child(
                        bar()
                            .left(dp(-8.))
                            .right(relative(1. - part))
                            .rounded_r_none()
                            .bg(theme.primary),
                    ),
            )
            .child(
                bar()
                    .left_0()
                    .right_0()
                    .border_1()
                    .border_color(theme.border.opacity(0.55)),
            )
            // Beside the indicator rather than in it, to lie over the track's outline.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(dp(8.))
                    .right(dp(8.))
                    .child(
                        SliderThumb::new(state)
                            .absolute()
                            .top(dp(4.))
                            .left(relative(part))
                            .ml(dp(-8.))
                            .size(dp(16.))
                            .child(face),
                    ),
            ),
    );
    div().group("range").flex_1().min_w_0().child(slider)
}

/// `shadow-xs/5`.
pub fn shadow_xs(theme: &Theme) -> Vec<BoxShadow> {
    if theme.is_dark() {
        Vec::new()
    } else {
        vec![crate::ui::css_shadow(
            gpui_kit::black().opacity(0.05),
            1.,
            2.,
            0.,
        )]
    }
}

/// `SettingsSection`: a 16px semibold title (`px-4`, `min-h-7`), 10px over its group.
pub fn section(
    id: impl Into<ElementId>,
    title: impl Into<SharedString>,
    header_action: Option<AnyElement>,
    description: Option<SharedString>,
    group: impl IntoElement,
    theme: &Theme,
) -> Stateful<Div> {
    let title: SharedString = title.into();
    div()
        .id(id)
        .flex()
        .flex_col()
        .gap(dp(10.))
        .child(
            div()
                .relative()
                .children(super::jump::mark(&title, theme))
                .flex()
                .flex_wrap()
                .items_start()
                .justify_between()
                .gap_x_4()
                .gap_y_1()
                .min_h(dp(28.))
                .px_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .min_h(dp(28.))
                        .text_base()
                        .line_height(dp(24.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .gap_2()
                        .map(|heading| {
                            match title
                                .strip_prefix("icon:")
                                .and_then(|rest| rest.split_once('|'))
                            {
                                Some((name, text)) => heading
                                    .child(icon(name, dp(16.), theme.foreground))
                                    .child(SharedString::from(text.to_owned())),
                                None => heading.child(title),
                            }
                        }),
                )
                .children(header_action.map(|action| {
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .min_h(dp(28.))
                        .min_w(dp(28.))
                        .child(action)
                }))
                .children(description.map(|description| {
                    div()
                        .w_full()
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(description)
                })),
        )
        .child(group)
}

/// `SettingsGroup variant="grouped"`: a 12px-radius card whose rows are divided by hairlines.
pub fn group(rows: Vec<AnyElement>, theme: &Theme) -> Div {
    let divider = fade(theme.border, 0.5);
    div()
        .flex()
        .flex_col()
        .rounded(radius_xl())
        .border_1()
        .border_color(fade(theme.border, 0.6))
        .bg(if theme.is_dark() {
            fade(theme.card, 0.4)
        } else {
            over(fade(theme.card, 0.4), theme.background)
        })
        .shadow(shadow_xs(theme))
        .children(rows.into_iter().enumerate().map(move |(index, row)| {
            div()
                .when(index > 0, |row| row.border_t_1().border_color(divider))
                .child(row)
        }))
}

/// The width of a row's content under which its control goes below the words
/// (`@min-[32rem]/settings-row`).
const NARROW: f32 = 512.;

thread_local! {
    static PLACE: std::cell::Cell<f32> = const { std::cell::Cell::new(f32::MAX) };
}

/// The width of the card the next rows stand in; a row's container query, asked while the page
/// is built. Gives back what was set.
pub fn set_place(width: f32) -> f32 {
    PLACE.replace(width)
}

pub fn place() -> f32 {
    PLACE.get()
}

/// A row here has its control under the words.
pub fn is_narrow() -> bool {
    PLACE.get() - 32. < NARROW
}

/// What a row shows beside its title.
pub struct Row {
    pub title: SharedString,
    /// A title with inline parts (a version chip), in place of `title`.
    pub title_element: Option<AnyElement>,
    pub description: Option<AnyElement>,
    pub status: Option<AnyElement>,
    pub reset: super::lock::Saved,
    pub control: Option<AnyElement>,
    pub children: Option<AnyElement>,
    pub disabled: bool,
    /// A row inside another (`px-0 py-2`).
    pub nested: bool,
}

impl Row {
    pub fn new(title: impl Into<SharedString>) -> Self {
        Self {
            title: title.into(),
            title_element: None,
            description: None,
            status: None,
            reset: super::lock::Saved::default(),
            control: None,
            children: None,
            disabled: false,
            nested: false,
        }
    }

    /// Rows on a rule under this one.
    pub fn with_nested(self, rows: Row, theme: &Theme) -> Self {
        self.children(
            div()
                .my_2()
                .border_l_2()
                .border_color(theme.border.opacity(0.6))
                .pl_3()
                .child(
                    Row {
                        nested: true,
                        ..rows
                    }
                    .render(theme),
                ),
        )
    }

    pub fn title_element(mut self, element: impl IntoElement) -> Self {
        self.title_element = Some(element.into_any_element());
        self
    }

    pub fn description(mut self, text: impl Into<SharedString>) -> Self {
        // `text-pretty`: the last word never stands alone on a line.
        let mut text = text.into().to_string();
        if let Some(at) = text.rfind(' ') {
            text.replace_range(at..=at, "\u{a0}");
        }
        self.description = Some(text.into_any_element());
        self
    }

    pub fn description_element(mut self, element: impl IntoElement) -> Self {
        self.description = Some(element.into_any_element());
        self
    }

    /// The `status` slot under the description (`pt-0.5 text-xs`, 16px lines).
    pub fn status(mut self, element: impl IntoElement) -> Self {
        self.status = Some(element.into_any_element());
        self
    }

    pub fn status_when(self, text: Option<String>) -> Self {
        match text {
            Some(text) => self.status(text),
            None => self,
        }
    }

    pub fn reset(mut self, saved: impl Into<super::lock::Saved>) -> Self {
        self.reset = saved.into();
        self
    }

    pub fn control(mut self, element: impl IntoElement) -> Self {
        self.control = Some(element.into_any_element());
        self
    }

    pub fn children(mut self, element: impl IntoElement) -> Self {
        self.children = Some(element.into_any_element());
        self
    }

    /// `[&_h3]:opacity-64 [&_p]:opacity-64`: the words step back, a control does so by itself.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// `SettingsRow`: title (14px medium) and description (12px/18px muted, at most 672px) on the
    /// left, the control on the right, 32px apart; `py-3`, or `pt-3 pb-1` with children.
    pub fn render(self, theme: &Theme) -> AnyElement {
        let has_children = self.children.is_some();
        let stacked = !self.nested && is_narrow();
        let muted = theme.muted_foreground;
        let locked = self.reset.locked;
        let name = SharedString::from(format!("locked:{}", self.title));
        let lock = |control: AnyElement| match &locked {
            Some(reason) => super::lock::inert(name.clone(), reason.clone(), control, theme),
            None => control,
        };
        div()
            .group(super::value_source::ROW_GROUP)
            .relative()
            .children(super::jump::mark(&self.title, theme))
            .flex()
            .flex_col()
            .px_4()
            .pt_3()
            .pb(if has_children { dp(4.) } else { dp(12.) })
            .when(self.nested, |row| row.px_0().py_2())
            .child(
                div()
                    .flex()
                    .when(stacked, |line| line.flex_col().gap_3())
                    .when(!stacked, |line| line.items_center().gap_8())
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(dp(6.))
                                    .min_h(dp(20.))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_sm()
                                            .line_height(dp(20.))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(theme.foreground)
                                            .when(self.disabled, |title| title.opacity(0.64))
                                            .child(match self.title_element {
                                                Some(element) => element,
                                                None => self.title.into_any_element(),
                                            }),
                                    )
                                    .children(self.reset.marks.map(|reset| {
                                        div()
                                            .flex()
                                            .flex_none()
                                            .h(dp(20.))
                                            .min_w(dp(20.))
                                            .items_center()
                                            .justify_center()
                                            .child(reset)
                                    })),
                            )
                            .children(self.description.map(|description| {
                                div()
                                    .max_w(dp(672.))
                                    .text_xs()
                                    .line_height(dp(18.))
                                    .text_color(muted)
                                    .when(self.disabled, |text| text.opacity(0.64))
                                    .child(description)
                            }))
                            .children(self.status.map(|status| {
                                div()
                                    .pt(dp(2.))
                                    .text_xs()
                                    .line_height(dp(16.))
                                    .text_color(muted)
                                    .child(status)
                            })),
                    )
                    .children(self.control.map(|control| {
                        div()
                            .flex()
                            .flex_none()
                            .items_center()
                            .gap_2()
                            .when(stacked, Styled::w_full)
                            .when(!stacked, Styled::justify_end)
                            .child(lock(control))
                    })),
            )
            .children(self.children.map(lock))
            .into_any_element()
    }
}

/// A stretch of a sentence with links in it.
pub enum Part {
    Words(String),
    Link(AnyElement),
}

/// A sentence with links in it. Words are laid out one by one, so a link wraps with them.
pub fn with_links(parts: impl IntoIterator<Item = Part>) -> Div {
    let mut sentence = div().flex().flex_wrap();
    for part in parts {
        sentence = match part {
            Part::Words(text) => sentence.children(
                text.split_inclusive(' ')
                    .map(|word| SharedString::from(word.replace(' ', "\u{a0}")))
                    .collect::<Vec<_>>(),
            ),
            Part::Link(link) => sentence.child(link),
        };
    }
    sentence
}

pub fn with_link(before: &str, link: impl IntoElement, after: &str) -> Div {
    with_links([
        Part::Words(before.to_owned()),
        Part::Link(link.into_any_element()),
        Part::Words(after.to_owned()),
    ])
}

/// `Switch`: a 30x18 pill, 2px inset, 14px thumb; `bg-input` off, `bg-primary` on.
pub fn switch(
    id: impl Into<ElementId>,
    checked: bool,
    disabled: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let thumb = if checked || !theme.is_dark() {
        theme.background
    } else {
        theme.muted_foreground
    };
    div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .w(dp(30.))
        .h(dp(18.))
        .p(dp(2.))
        .rounded_full()
        .bg(if checked { theme.primary } else { theme.input })
        .when(checked, Styled::justify_end)
        .when(disabled, |track| track.opacity(0.64))
        .when(!disabled, |track| tabbed(track.cursor_pointer(), theme))
        .child(
            div()
                .size(dp(14.))
                .rounded_full()
                .bg(thumb)
                .shadow(shadow_xs(theme)),
        )
}

/// A control that is dimmed and takes neither the pointer nor the keyboard while `on` is false.
pub fn usable(id: impl Into<ElementId>, control: AnyElement, on: bool) -> AnyElement {
    if on {
        return control;
    }
    div()
        .opacity(0.64)
        .child(super::lock::held(id, control))
        .into_any_element()
}

/// `Switch mixed`: the thumb rests halfway on the off track.
pub fn mixed_switch(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    let thumb = if theme.is_dark() {
        theme.muted_foreground
    } else {
        theme.background
    };
    let control = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .w(dp(30.))
        .h(dp(18.))
        .rounded_full()
        .bg(theme.input)
        .cursor_pointer()
        .child(div().size(dp(14.)).rounded_full().bg(fade(thumb, 0.7)));
    tabbed(control, theme)
}

/// The bordered field look shared by select triggers, inputs and outline buttons.
pub fn field_bg(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        fade(theme.input, 0.32)
    } else {
        theme.background
    }
}

/// An outline button's fill: `bg-popover`, or the field's tint in dark.
pub fn outline_bg(theme: &Theme) -> Hsla {
    if theme.is_dark() {
        field_bg(theme)
    } else {
        theme.popover
    }
}

/// Reached with Tab, with the buttons' ring (`focus-visible:ring-2 ring-inset`) while it is.
/// A control that Tab reaches, with the web's focus ring.
pub fn tabbed(control: Stateful<Div>, theme: &Theme) -> Stateful<Div> {
    let ring = crate::work_log::ring(theme);
    control
        .tab_index(0)
        .focus_visible(move |style| style.shadow(vec![ring.clone()]))
}

/// `SelectTrigger size="sm"`: 28px, `px-2.5`, text-sm, a 14px chevron at 70% on the right.
pub fn select_trigger(
    id: impl Into<ElementId>,
    lead: Option<AnyElement>,
    label: impl Into<SharedString>,
    width: f32,
    theme: &Theme,
) -> Stateful<Div> {
    select_trigger_with(id, lead, label, None, width, theme)
}

/// [`select_trigger`] with muted words after its label.
pub fn select_trigger_with(
    id: impl Into<ElementId>,
    lead: Option<AnyElement>,
    label: impl Into<SharedString>,
    suffix: Option<SharedString>,
    width: f32,
    theme: &Theme,
) -> Stateful<Div> {
    let label: SharedString = label.into();
    let label = match suffix {
        None => label.into_any_element(),
        Some(suffix) => {
            let text = format!("{label} {suffix}");
            let faint = gpui_kit::HighlightStyle {
                color: Some(theme.muted_foreground),
                ..Default::default()
            };
            let range = label.len()..text.len();
            gpui_kit::StyledText::new(text)
                .with_highlights([(range, faint)])
                .into_any_element()
        }
    };
    let hover = if theme.is_dark() {
        fade(theme.input, 0.5)
    } else {
        fade(theme.accent, 0.5)
    };
    let edge = theme.ring;
    let ring = BoxShadow {
        color: fade(edge, 0.24),
        spread_radius: dp(3.),
        ..crate::work_log::ring(theme)
    };
    div()
        .id(id)
        .tab_index(0)
        .focus_visible(move |style| style.border_color(edge).shadow(vec![ring.clone()]))
        .flex()
        .flex_none()
        .items_center()
        .justify_between()
        .gap(dp(6.))
        .w(dp(width))
        .h(dp(28.))
        .pl(dp(9.))
        .pr(dp(5.))
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .bg(field_bg(theme))
        .shadow(shadow_xs(theme))
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(
            div()
                .flex()
                .items_center()
                .gap(dp(6.))
                .flex_1()
                .min_w_0()
                .children(lead)
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(label),
                ),
        )
        .child(icon("chevron-down", dp(14.), fade(theme.icon_muted, 0.7)).flex_none())
}

/// `Button variant="outline"` at a given size: `xs` 24px/12px text, `sm` 28px/14px.
pub fn outline_button(
    id: impl Into<ElementId>,
    icon_name: Option<&'static str>,
    label: impl Into<SharedString>,
    small: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let icon_size = if small { 14. } else { 16. };
    outline_button_with(
        id,
        icon_name.map(|name| icon(name, px(icon_size), theme.muted_foreground).into_any_element()),
        label,
        small,
        theme,
    )
}

/// `[&_svg]:-mx-0.5`: a button's icon stands closer to the edge and to the label than its box says.
pub const ICON_INSET: f32 = -2.;

/// `Button size="default"` from the small one: 32px high with wider padding.
pub fn full_size(button: Stateful<Div>) -> Stateful<Div> {
    button.h(dp(32.)).px(dp(11.)).gap(dp(8.))
}

/// `outline_button` with any leading element (a machine icon at its own size).
pub fn outline_button_with(
    id: impl Into<ElementId>,
    leading: Option<AnyElement>,
    label: impl Into<SharedString>,
    small: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = if theme.is_dark() {
        fade(theme.input, 0.64)
    } else {
        theme.accent
    };
    let label = label.into();
    // The web's padding counts the border in: 8px and 10px to the edge.
    let (height, pad) = if small { (24., 7.) } else { (28., 9.) };
    let control = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(dp(6.))
        .h(dp(height))
        .px(px(pad))
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .bg(outline_bg(theme))
        .shadow(shadow_xs(theme))
        .when(small, |button| button.text_xs().line_height(dp(16.)))
        .when(!small, |button| button.text_sm().line_height(dp(20.)))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .children(leading.map(|leading| div().mx(dp(ICON_INSET)).child(leading)))
        .when(!label.is_empty(), |button| button.child(label));
    tabbed(control, theme)
}

/// `Button variant="ghost"`: transparent until hovered.
pub fn ghost_button(
    id: impl Into<ElementId>,
    icon_name: Option<&'static str>,
    label: Option<SharedString>,
    height: f32,
    theme: &Theme,
) -> Stateful<Div> {
    let size = ghost_icon(label.is_none(), height);
    ghost_colored(id, icon_name, size, label, height, theme.foreground, theme)
}

/// `variant="ghost-muted"`: its text is muted until hovered.
pub fn ghost_muted_button(
    id: impl Into<ElementId>,
    icon_name: Option<&'static str>,
    label: Option<SharedString>,
    height: f32,
    theme: &Theme,
) -> Stateful<Div> {
    let size = ghost_icon(label.is_none(), height);
    ghost_colored(
        id,
        icon_name,
        size,
        label,
        height,
        theme.muted_foreground,
        theme,
    )
}

/// The one of 24px whose icon has `size-3`.
pub fn ghost_muted_small(
    id: impl Into<ElementId>,
    icon_name: &'static str,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    ghost_colored(
        id,
        Some(icon_name),
        12.,
        Some(label.into()),
        24.,
        theme.muted_foreground,
        theme,
    )
}

fn ghost_icon(square: bool, height: f32) -> f32 {
    if square && height >= 28. { 16. } else { 14. }
}

fn ghost_colored(
    id: impl Into<ElementId>,
    icon_name: Option<&'static str>,
    icon_size: f32,
    label: Option<SharedString>,
    height: f32,
    text: Hsla,
    theme: &Theme,
) -> Stateful<Div> {
    let (hover, ink) = (theme.accent, theme.foreground);
    let square = label.is_none();
    let control = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(dp(6.))
        .h(dp(height))
        .when(square, |button| button.w(dp(height)))
        .when(!square, Styled::px_2)
        .rounded(radius())
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(text)
        .cursor_pointer()
        .hover(move |style| style.bg(hover).text_color(ink))
        .children(
            icon_name
                .map(|name| icon(name, dp(icon_size), theme.muted_foreground).mx(dp(ICON_INSET))),
        )
        .children(label);
    tabbed(control, theme)
}

/// `Button size="sm" variant="ghost"` with an icon and a text.
pub fn ghost_small(
    id: impl Into<ElementId>,
    icon_name: &'static str,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    ghost_colored(
        id,
        Some(icon_name),
        16.,
        Some(label.into()),
        28.,
        theme.foreground,
        theme,
    )
    .px(dp(10.))
    .text_sm()
    .line_height(dp(20.))
}

/// How wide `ghost_small` is with `label`.
pub fn ghost_small_width(label: &str, window: &Window) -> Pixels {
    crate::ui::text_width(label, dp(14.), window) + dp(2. * 10. + 16. + 2. * ICON_INSET + 6.)
}

/// `Button size="sm"`: the filled one, with an icon after its text.
pub fn primary_small(
    id: impl Into<ElementId>,
    label: &'static str,
    trailing: Option<&'static str>,
    theme: &Theme,
) -> Stateful<Div> {
    let (hover, ink) = (theme.primary_hover, theme.primary_foreground);
    let control = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap(dp(6.))
        .h(dp(28.))
        .px(dp(9.))
        .rounded(radius())
        .border_1()
        .border_color(theme.primary)
        .bg(theme.primary)
        .text_sm()
        .line_height(dp(20.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(ink)
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(label)
        .children(trailing.map(|name| icon(name, dp(14.), ink).mx(dp(ICON_INSET))));
    tabbed(control, theme)
}

/// `Button size="icon-micro" variant="ghost-muted"` with Undo2: a setting's reset.
pub fn reset_button(id: impl Into<ElementId>, theme: &Theme) -> Stateful<Div> {
    let hover = theme.accent;
    let control = div()
        .id(id)
        .flex()
        .items_center()
        .justify_center()
        .size(dp(20.))
        .rounded(dp(6.))
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
        .child(icon("undo-2", dp(12.), theme.muted_foreground));
    tabbed(control, theme)
}

/// `Badge size="sm"`: a 16px pill, 10px medium text.
pub fn badge(label: impl Into<SharedString>, color: Hsla, bg: Hsla) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .h(dp(16.))
        .px_1()
        .rounded(dp(4.))
        .bg(bg)
        .text_size(dp(10.))
        .line_height(dp(10.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(color)
        .child(label.into())
}

/// `Empty` (`ui/empty.tsx`): an icon tile, a title and a description, centred.
pub fn empty(
    icon_name: &'static str,
    title: impl Into<SharedString>,
    description: Option<SharedString>,
    action: Option<AnyElement>,
    theme: &Theme,
) -> Div {
    div()
        .flex()
        .flex_col()
        .items_center()
        .gap_4()
        .px_6()
        .py_12()
        .text_center()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(dp(40.))
                .rounded(radius())
                .border_1()
                .border_color(theme.border)
                .bg(theme.card)
                .shadow(shadow_xs(theme))
                .child(icon(icon_name, dp(20.), theme.foreground)),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_1()
                .max_w(dp(384.))
                .child(
                    div()
                        .text_base()
                        .line_height(dp(24.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .children(description.map(|description| {
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(theme.muted_foreground)
                        .child(description)
                })),
        )
        .children(action)
}

/// `Kbd`: a 20px key cap.
pub fn kbd(label: impl Into<SharedString>, theme: &Theme) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .h(dp(20.))
        .min_w(dp(20.))
        .px_1()
        .rounded(dp(4.))
        .bg(fade(theme.sidebar_foreground, 0.071))
        .text_xs()
        .line_height(dp(16.))
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.muted_foreground)
        .child(label.into())
}

/// A menu row inside a select or dropdown popup (`SelectItem`, `MenuItem`): 32px, text-sm.
pub fn menu_item(
    id: impl Into<ElementId>,
    lead: Option<AnyElement>,
    label: impl Into<SharedString>,
    selected: bool,
    check: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let label = label.into();
    let row = select_item(id, lead, label.clone(), selected, check, theme);
    crate::menu::reachable(row, label, theme.accent)
}

/// A row of a select's list, whose trigger keeps the focus and walks the list itself.
pub fn select_item(
    id: impl Into<ElementId>,
    lead: Option<AnyElement>,
    label: impl Into<SharedString>,
    selected: bool,
    check: bool,
    theme: &Theme,
) -> Stateful<Div> {
    let hover = theme.accent;
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .h(dp(28.))
        .px_2()
        .rounded(dp(6.))
        .text_sm()
        .line_height(dp(20.))
        .text_color(theme.foreground)
        .cursor_pointer()
        // A picked select row keeps its fill under the pointer.
        .when(check || !selected, |row| {
            row.hover(move |style| style.bg(hover))
        })
        .when(check, |row| {
            row.child(
                div()
                    .flex()
                    .size(dp(16.))
                    .items_center()
                    .justify_center()
                    .children(selected.then(|| icon("check", dp(16.), theme.foreground))),
            )
        })
        .children(lead)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_nowrap()
                .child(label.into()),
        )
}

/// Where an arrow key moves the highlight of an open select list, which doesn't wrap.
pub fn select_step(enabled: &[usize], at: Option<usize>, key: &str) -> Option<usize> {
    let position = at.and_then(|at| enabled.iter().position(|index| *index == at));
    let next = match (key, position) {
        ("down", Some(position)) => (position + 1).min(enabled.len() - 1),
        ("up", Some(position)) => position.saturating_sub(1),
        ("down", None) | ("home", _) => 0,
        ("up", None) | ("end", _) => enabled.len().checked_sub(1)?,
        _ => return None,
    };
    enabled.get(next).copied()
}

/// The row of an open select that typed letters lead to: the next one that starts with them.
pub fn select_typed(rows: &[(usize, String)], at: Option<usize>, typed: &str) -> Option<usize> {
    let names: Vec<String> = rows.iter().map(|(_, name)| name.to_lowercase()).collect();
    let at = at.and_then(|at| rows.iter().position(|(index, _)| *index == at));
    crate::menu::typed_row(&names, typed, at).map(|row| rows[row].0)
}

/// The fill of a select row; the picked one keeps its own under the highlight.
pub fn select_row_fill<E: Styled>(row: E, highlighted: bool, picked: bool, theme: &Theme) -> E {
    if picked {
        row.bg(fade(theme.foreground, 0.08))
    } else if highlighted {
        row.bg(theme.accent)
    } else {
        row
    }
}

/// The bordered box of `Input size="sm"`: 28px, `px-2.5` with the border, text-sm.
pub fn field(theme: &Theme, width: Option<f32>) -> Div {
    div()
        .flex()
        .flex_none()
        .items_center()
        .when_some(width, |field, width| field.w(dp(width)))
        .h(dp(28.))
        .px(dp(9.))
        .rounded(radius())
        .border_1()
        .border_color(theme.input)
        .bg(field_bg(theme))
        .shadow(shadow_xs(theme))
        .text_sm()
        .text_color(theme.foreground)
}

/// `has-focus-visible:border-ring ring-[3px] ring-inset ring-ring/24` on a [`field`].
pub fn focus_ring(field: Div, theme: &Theme) -> Div {
    field.border_color(theme.ring).shadow(vec![BoxShadow {
        color: theme.ring.opacity(0.24),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: dp(4.),
        inset: true,
    }])
}

/// A scroll area inside the page scroller. GPUI scrolls every hovered scroll
/// container, so this stops the wheel at the inner area until it reaches its
/// edge, like the browser's scroll chaining.
pub fn nested_scroll(element: Stateful<Div>, handle: &ScrollHandle) -> Stateful<Div> {
    keeps_wheel(element.overflow_y_scroll().track_scroll(handle), handle)
}

/// The same for an area whose child scrolls, such as a list that draws only what is in view.
pub fn keeps_wheel(element: Stateful<Div>, handle: &ScrollHandle) -> Stateful<Div> {
    let inner = handle.clone();
    element.on_scroll(move |event, window, cx| {
        let delta = event.delta.pixel_delta(window.line_height()).y;
        let before = inner.offset().y - delta;
        let max = inner.max_offset().y;
        let can_scroll = (delta < px(0.) && before > -max) || (delta > px(0.) && before < px(0.));
        if can_scroll {
            cx.stop_propagation();
        }
    })
}
