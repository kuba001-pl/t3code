//! Small shared pieces: icons, buttons and status presentation.

use std::rc::Rc;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnimationExt as _, App, Div, ElementId, FontWeight, Hsla, InteractiveElement, IntoElement,
    ParentElement, Pixels, SharedString, Stateful, Styled, Svg, Window, canvas, div, px, svg,
};
use t3_client::status::ThreadIndicator;

use crate::i18n::t;
use crate::prefs::dp;
use crate::theme::{Theme, radius};

pub fn theme(cx: &App) -> &Theme {
    cx.global::<Theme>()
}

/// A Lucide icon from `assets/icons` (or gpui-kit's default set).
pub fn icon(name: &str, size: Pixels, color: Hsla) -> Svg {
    svg()
        .path(SharedString::from(format!("icons/{name}.svg")))
        .size(size)
        .flex_none()
        .text_color(color)
}

/// The icon of a `SidebarMenuButton`, which lights up while its row, the group `row`, is under the
/// pointer or open.
pub fn nav_icon(name: &str, row: impl Into<SharedString>, lit: bool, theme: &Theme) -> Svg {
    let bright = theme.sidebar_foreground;
    let rest = if lit { bright } else { theme.sidebar_icon };
    icon(name, dp(16.), rest).group_hover(row, move |style| style.text_color(bright))
}

/// The mark of a git host or issue tracker (`sourceControlIcon`, `issueTrackerPresentation`):
/// `ink` colours the ones drawn in the text colour.
pub fn host_mark(kind: &str, size: Pixels, ink: Hsla) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    match kind {
        "github" | "cursor-origin" | "tanstack-source" | "linear" | "jira" => {
            icon(&format!("forge-{kind}"), size, ink).into_any_element()
        }
        "gitlab" | "gitcafe" | "forgejo" | "bitbucket" | "azure-devops" => {
            gpui_kit::img(SharedString::from(format!("images/forge-{kind}.svg")))
                .size(size)
                .flex_none()
                .into_any_element()
        }
        _ => icon("ticket", size, ink).into_any_element(),
    }
}

/// `findByPublicDomain`: the git host whose public site `url` is on.
pub fn host_of_url(url: &str) -> Option<&'static str> {
    let host = url::Url::parse(url).ok()?.host_str()?.to_lowercase();
    [
        ("github.com", "github"),
        ("origin.cursor.com", "cursor-origin"),
        ("gitlab.com", "gitlab"),
        ("git.cafe", "gitcafe"),
        ("source.tanstack.com", "tanstack-source"),
        ("codeberg.org", "forgejo"),
        ("bitbucket.org", "bitbucket"),
    ]
    .into_iter()
    .find(|(domain, _)| {
        host.strip_suffix(domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
    .map(|(_, kind)| kind)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    /// `bg-primary`.
    Primary,
    /// `bg-primary` with `disabled:opacity-64`.
    PrimaryDisabled,
    /// `variant="outline"`.
    Outline,
}

/// A `size="sm"` button: 28px tall, text-sm, rounded-md.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    theme: &Theme,
) -> Stateful<Div> {
    icon_button(id, None, label, kind, theme)
}

/// `InlineButton`: a text button inside a line of text.
pub fn inline_button(
    id: &'static str,
    label: impl Into<SharedString>,
    theme: &Theme,
) -> Stateful<Div> {
    div()
        .id(id)
        .flex_none()
        .cursor_pointer()
        .font_weight(FontWeight::MEDIUM)
        .text_color(theme.foreground)
        .hover(Styled::underline)
        .child(label.into())
}

/// `InlineButton`.
pub fn link(id: impl Into<SharedString>, label: &str, muted: bool, theme: &Theme) -> Stateful<Div> {
    let (ink, hover) = (theme.muted_foreground, theme.foreground);
    let ring = outline(theme);
    div()
        .id(id.into())
        .flex_none()
        .cursor_pointer()
        .font_weight(FontWeight::MEDIUM)
        .text_color(if muted { ink } else { hover })
        .tab_index(0)
        .hover(move |style| style.underline().text_color(hover))
        .focus_visible(move |style| style.rounded(dp(2.)).shadow(vec![ring]))
        .child(label.to_owned())
}

/// `button` with a 16px glyph before its label.
pub fn icon_button(
    id: impl Into<ElementId>,
    glyph: Option<&'static str>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    theme: &Theme,
) -> Stateful<Div> {
    let ink = match kind {
        ButtonKind::Primary | ButtonKind::PrimaryDisabled => theme.primary_foreground,
        ButtonKind::Outline => theme.muted_foreground,
    };
    let base = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_1p5()
        .h(dp(28.))
        .px(dp(if kind == ButtonKind::Outline { 9. } else { 10. }))
        .rounded(radius())
        .text_sm()
        .font_weight(FontWeight::MEDIUM)
        .cursor_pointer()
        .children(glyph.map(|glyph| icon(glyph, dp(16.), ink)))
        .child(label.into());
    match kind {
        ButtonKind::Primary => {
            let hover = theme.primary_hover;
            base.bg(theme.primary)
                .text_color(theme.primary_foreground)
                .hover(move |style| style.bg(hover))
        }
        // CSS `opacity-64` fades the button as one picture; GPUI's `opacity` fades fill and label
        // apart, which leaves the label brighter, so the mix is explicit.
        ButtonKind::PrimaryDisabled => base
            .bg(theme.background.blend(theme.primary.opacity(0.64)))
            .text_color(
                theme
                    .background
                    .blend(theme.primary_foreground.opacity(0.64)),
            )
            .cursor_default(),
        ButtonKind::Outline => {
            let hover = if theme.is_dark() {
                theme.input.opacity(0.64)
            } else {
                theme.accent
            };
            base.border_1()
                .border_color(theme.input)
                .bg(crate::settings::widgets::outline_bg(theme))
                .text_color(theme.foreground)
                .hover(move |style| style.bg(hover))
        }
    }
}

/// `Spinner`: turns once a second, unless the system asks for less motion.
pub fn spinner(id: impl Into<ElementId>, size: f32, color: Hsla, cx: &App) -> gpui_kit::AnyElement {
    let glyph = icon("loader-circle", dp(size), color).flex_none();
    if cx.reduce_motion() {
        return glyph.into_any_element();
    }
    let turn = gpui_kit::Animation::new(std::time::Duration::from_secs(1)).repeat();
    glyph
        .with_animation(id, turn, |glyph, delta| {
            let angle = gpui_kit::percentage(delta);
            glyph.with_transformation(gpui_kit::Transformation::rotate(angle))
        })
        .into_any_element()
}

/// `ProjectPinButton` in a row of the group `row`: a pinned row always shows its pin, another
/// only while it is highlighted (`active`) or hovered.
pub fn pin_button(
    id: impl Into<ElementId>,
    row: impl Into<SharedString>,
    name: &str,
    pinned: bool,
    active: bool,
    theme: &Theme,
    cx: &App,
) -> Stateful<Div> {
    let verb = if pinned { t("Unpin") } else { t("Pin") };
    let shortcut = crate::keybindings::shortcut("thread.pin", "mod+shift+p", cx)
        .map(|spec| format!(" ({})", crate::keybindings::label(&spec)));
    let ink = theme.foreground;
    let accent = theme.accent;
    let glyph = |name| icon(name, dp(14.), theme.muted_foreground);
    div()
        .id(id)
        .group("pin")
        .relative()
        .flex()
        .flex_none()
        .ml_auto()
        .size(dp(24.))
        .items_center()
        .justify_center()
        .rounded(radius())
        .when(!pinned && !active, |button| {
            button
                .opacity(0.)
                .group_hover(row, |style| style.opacity(1.))
        })
        .hover(move |style| style.bg(accent))
        .map(|button| {
            if !pinned {
                let pin = glyph("pin").group_hover("pin", move |style| style.text_color(ink));
                return button.child(pin);
            }
            let off = glyph("pin-off")
                .absolute()
                .inset(dp(5.))
                .opacity(0.)
                .group_hover("pin", move |style| style.opacity(1.).text_color(ink));
            button
                .child(glyph("pin").group_hover("pin", |style| style.opacity(0.)))
                .child(off)
        })
        .tip(format!("{verb} {name}{}", shortcut.unwrap_or_default()))
}

/// `runtimeModeConfig.ts`: label and icon for a permission mode.
pub fn runtime_mode_label(
    mode: t3_client::t3_protocol::common::RuntimeMode,
) -> (&'static str, &'static str) {
    use t3_client::t3_protocol::common::RuntimeMode;
    match mode {
        RuntimeMode::ApprovalRequired => (t("Supervised"), "lock"),
        RuntimeMode::AutoAcceptEdits => (t("Auto-accept edits"), "pen-line"),
        RuntimeMode::Auto => (t("Auto"), "shield-check"),
        RuntimeMode::FullAccess => (t("Full access"), "shield-off"),
    }
}

/// The sidebar status: label, icon and color (`SidebarThreadRow.tsx`). `None` shows the age.
pub fn indicator_style(
    indicator: ThreadIndicator,
    theme: &Theme,
) -> Option<(&'static str, &'static str, Hsla)> {
    Some(match indicator {
        ThreadIndicator::Approval => (
            t("Approval"),
            "shield-question-mark",
            theme.warning_foreground,
        ),
        ThreadIndicator::Input => (
            crate::i18n::meaning(0x853f_8ef3_cf7e_ddc8, "Input"),
            "message-circle-question",
            theme.question_foreground,
        ),
        ThreadIndicator::Request => (t("Request"), "user-round", crate::guest_share::ink(theme)),
        ThreadIndicator::Preparing => (t("Setting up"), "circle-dashed", theme.info_foreground),
        ThreadIndicator::Working => (
            crate::i18n::meaning(0xa64b_f8a4_9e0b_84ca, "Working"),
            "circle-dashed",
            theme.info_foreground,
        ),
        ThreadIndicator::Waiting => (
            crate::i18n::meaning(0x9842_8804_93c5_d4b3, "Waiting"),
            "circle-dot-dashed",
            theme.muted_foreground,
        ),
        ThreadIndicator::Limited => (t("Limited"), "circle-alert", theme.warning_foreground),
        ThreadIndicator::Failed => (
            crate::i18n::meaning(0xf2c2_d925_38d1_21a6, "Failed"),
            "circle-alert",
            theme.error_foreground,
        ),
        ThreadIndicator::Done => (
            crate::i18n::meaning(0x3289_313a_9cc9_2802, "Done"),
            "circle-check",
            theme.success_foreground,
        ),
        ThreadIndicator::Idle => return None,
    })
}

/// The provider mark the web app draws for a thread's agent (`ProviderInstanceIcon.tsx`).
pub fn provider_icon(
    instance_id: &str,
    machine: &crate::session::Machine,
    size: Pixels,
    theme: &Theme,
) -> gpui_kit::AnyElement {
    let driver = machine
        .providers
        .iter()
        .find(|provider| provider.instance_id == instance_id)
        .map(|provider| provider.driver.as_str())
        .or_else(|| machine.server_settings["providerInstances"][instance_id]["driver"].as_str())
        .unwrap_or(instance_id);
    driver_icon(driver, size, theme)
}

/// Where an account's initials sit on its provider mark, and what they are cut out of.
#[derive(Clone, Copy)]
pub struct Badge {
    /// How far they reach over the mark's right bottom corner.
    pub reach: f32,
    pub height: f32,
    pub edge: Hsla,
}

/// Whether an account needs its own sign (`shouldShowInstanceBadge`): it has a colour, or another
/// one of the same provider is on.
fn is_badged(machine: &crate::session::Machine, instance_id: &str) -> bool {
    let mut all = machine.providers.iter();
    let Some(provider) = all.find(|provider| provider.instance_id == instance_id) else {
        return false;
    };
    let agent = |id: &str| {
        machine.server_settings["providerInstances"][id]["config"]["agentId"]
            .as_str()
            .map(str::trim)
    };
    let mut same = machine.providers.iter().filter(|other| {
        other.driver == provider.driver
            && (other.enabled || !provider.enabled)
            && (provider.driver != "acpRegistry" || agent(&other.instance_id) == agent(instance_id))
    });
    accent_of(provider).is_some() || same.nth(1).is_some()
}

fn accent_of(provider: &t3_client::t3_protocol::config::ServerProvider) -> Option<Hsla> {
    let accent = provider.extra.get("accentColor")?.as_str()?;
    crate::settings::pages::providers::parse_hex(accent)
}

/// `resolveProviderInstanceDisplayName`.
fn instance_name(provider: &t3_client::t3_protocol::config::ServerProvider) -> String {
    let kind = crate::settings::pages::providers::driver_label(&provider.driver);
    let name = provider.display_name.as_deref().map(str::trim);
    let name = name.filter(|name| !name.is_empty());
    match name {
        Some(name) if name != kind => name.to_owned(),
        _ if provider.instance_id != provider.driver => {
            provider.instance_id.replace(['_', '-'], " ")
        }
        _ => kind,
    }
}

/// The account's name, where several could be meant.
pub fn account_name(machine: &crate::session::Machine, instance_id: &str) -> Option<String> {
    Sign::of(machine, instance_id).map(|sign| sign.name)
}

/// What tells an account from another one of its provider.
#[derive(Clone)]
pub struct Sign {
    pub name: String,
    pub accent: Option<Hsla>,
}

impl Sign {
    pub fn of(machine: &crate::session::Machine, instance_id: &str) -> Option<Self> {
        let mut all = machine.providers.iter();
        let provider = all.find(|provider| provider.instance_id == instance_id)?;
        is_badged(machine, instance_id).then(|| Self {
            name: instance_name(provider),
            accent: accent_of(provider),
        })
    }

    /// `hasInstanceBadge`: some account of the machine has one, so a list makes room for it.
    pub fn any(machine: &crate::session::Machine) -> bool {
        (machine.providers.iter()).any(|provider| is_badged(machine, &provider.instance_id))
    }

    fn draw(&self, badge: Badge, theme: &Theme) -> Div {
        use crate::settings::pages::providers::{accent_foreground, initials};
        let text = dp(if badge.height > 12. { 8. } else { 7. });
        div()
            .absolute()
            .right(dp(-badge.reach))
            .bottom(dp(-badge.reach))
            .flex()
            .items_center()
            .justify_center()
            .h(dp(badge.height))
            .min_w(dp(badge.height))
            .px(dp(2.))
            .rounded_full()
            .border_1()
            .border_color(badge.edge)
            .bg(self.accent.unwrap_or(theme.card))
            .text_size(text)
            .line_height(text)
            .font_weight(FontWeight::SEMIBOLD)
            .text_color((self.accent).map_or(theme.muted_foreground, accent_foreground))
            .child(initials(&self.name))
    }
}

/// A provider's mark with its account's sign on it.
pub fn signed(
    mark: impl IntoElement,
    sign: Option<&Sign>,
    opacity: f32,
    badge: Badge,
    theme: &Theme,
) -> Div {
    div()
        .relative()
        .flex_none()
        .child(div().opacity(opacity).child(mark))
        .children(sign.map(|sign| sign.draw(badge, theme)))
}

/// An account's provider mark at `opacity`, with its initials where several could be meant.
pub fn account_icon(
    instance_id: &str,
    machine: &crate::session::Machine,
    size: Pixels,
    opacity: f32,
    badge: Badge,
    theme: &Theme,
) -> Div {
    let mark = provider_icon(instance_id, machine, size, theme);
    let sign = Sign::of(machine, instance_id);
    signed(mark, sign.as_ref(), opacity, badge, theme)
}

/// `SidebarProviderStack`: what is left of the marks of `past` providers behind `current`.
pub fn provider_stack(
    past: Vec<String>,
    current: Div,
    machine: &crate::session::Machine,
    theme: &Theme,
) -> Div {
    const SIZE: f32 = 12.;
    // The mask cuts a circle around the next mark out of this one: how much of the left is seen
    // in rows of the mark.
    const ROWS: [(f32, f32, f32); 5] = [
        (0., 1.5, 5.5),
        (1.5, 2., 4.4),
        (3.5, 5., 3.6),
        (8.5, 2., 4.4),
        (10.5, 1.5, 5.5),
    ];
    let known = |id: &String| machine.providers.iter().any(|one| one.instance_id == *id);
    let past = past.into_iter().filter(known).map(|id| {
        let provider = machine.providers.iter().find(|one| one.instance_id == id);
        let driver = provider.map_or("", |provider| provider.driver.as_str());
        let rows = ROWS.map(|(top, height, width)| {
            let mark = driver_icon_gray(driver, dp(SIZE), theme);
            div()
                .absolute()
                .top(dp(top))
                .left_0()
                .w(dp(width))
                .h(dp(height))
                .overflow_hidden()
                .child(
                    div()
                        .absolute()
                        .top(dp(-top))
                        .left_0()
                        .size(dp(SIZE))
                        .child(mark),
                )
        });
        div()
            .relative()
            .flex_none()
            .size(dp(SIZE))
            .mr(dp(-6.))
            .opacity(0.35)
            .children(rows)
    });
    div()
        .flex()
        .flex_none()
        .items_center()
        .children(past.collect::<Vec<_>>())
        .child(current)
}

/// `ProviderInstanceIcon` by driver: the bundled marks, then the provider packages' own icons
/// (`ProviderPackageIcon`, drawn in their colours per theme), else a bot.
pub fn driver_icon(driver: &str, size: Pixels, theme: &Theme) -> gpui_kit::AnyElement {
    driver_icon_with(driver, size, theme, None, false)
}

/// `driver_icon` with the logos that are drawn in the text colour in `ink`.
pub fn driver_icon_in(
    driver: &str,
    size: Pixels,
    theme: &Theme,
    ink: Hsla,
) -> gpui_kit::AnyElement {
    driver_icon_with(driver, size, theme, Some(ink), false)
}

/// `driver_icon` under CSS `grayscale` (the Welcome page's agent strip).
pub fn driver_icon_gray(driver: &str, size: Pixels, theme: &Theme) -> gpui_kit::AnyElement {
    driver_icon_with(driver, size, theme, None, true)
}

/// `providerTextColor`: a provider's name in the colour of its mark.
pub fn driver_ink(driver: &str, theme: &Theme) -> Option<Hsla> {
    let hex = |hex| Some(gpui_kit::rgb(hex).into());
    match driver {
        "codex" | "openai" | "anthropic" | "openrouter" | "ollama" => {
            hex(if theme.is_dark() { 0xff_ff_ff } else { 0 })
        }
        "claudeAgent" => hex(0xd9_77_57),
        "antigravity" => hex(0x5b_87_bf),
        "acpRegistry" => hex(if theme.is_dark() { 0xff_ff_ff } else { 0 }),
        "cursor" | "fx" | "pi" => hex(if theme.is_dark() {
            0xf5_f5_f5
        } else {
            0x0f_0f_0f
        }),
        "opencode" => hex(if theme.is_dark() {
            0xf1_ec_ec
        } else {
            0x21_1e_1e
        }),
        "kiro" => hex(0x90_46_ff),
        "muse" => hex(0x00_81_fb),
        _ => None,
    }
}

/// CSS `grayscale(1)`: each channel becomes the colour's Rec. 709 luma.
pub fn grayscale(color: Hsla) -> Hsla {
    let rgba = color.to_rgb();
    let luma = 0.2126 * rgba.r + 0.7152 * rgba.g + 0.0722 * rgba.b;
    gpui_kit::Rgba {
        r: luma,
        g: luma,
        b: luma,
        a: rgba.a,
    }
    .into()
}

fn driver_icon_with(
    driver: &str,
    size: Pixels,
    theme: &Theme,
    ink: Option<Hsla>,
    gray: bool,
) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    use gpui_kit::StyledImage as _;
    let tone = |color: Hsla| if gray { grayscale(color) } else { color };
    match driver {
        // `fill-current`: without its own `ink` it takes the colour of the text it stands in.
        "codex" | "openai" => canvas(
            |_, _, _| (),
            move |bounds, (), window, cx| {
                let ink = ink.unwrap_or_else(|| window.text_style().color);
                let ink = if gray { grayscale(ink) } else { ink };
                let path = "icons/provider-openai.svg".into();
                let still = gpui_kit::TransformationMatrix::unit();
                // An icon that cannot be painted leaves its room empty.
                let _ = window.paint_svg(bounds, path, None, still, ink, cx);
            },
        )
        .size(size)
        .flex_none()
        .into_any_element(),
        "claudeAgent" => icon(
            "provider-claude",
            size,
            tone(gpui_kit::rgb(0xd9_77_57).into()),
        )
        .into_any_element(),
        "antigravity" => gpui_kit::img("images/provider-antigravity.png")
            .size(size)
            .flex_none()
            .grayscale(gray)
            .into_any_element(),
        "cursor" | "fx" | "opencode" | "kiro" | "muse" | "pi" => {
            gpui_kit::img(SharedString::from(format!(
                "images/provider-{driver}-{}.svg",
                if theme.is_dark() { "dark" } else { "light" }
            )))
            .size(size)
            .flex_none()
            .grayscale(gray)
            .into_any_element()
        }
        "acpRegistry" | "devReplay" => div()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(size)
            .child(
                // The Replay mark is wide (576x220); it sits centered in a square slot.
                svg()
                    .path("icons/provider-replay.svg")
                    .w(size)
                    .h(size * (220. / 576.))
                    .text_color(tone(ink.unwrap_or(theme.foreground))),
            )
            .into_any_element(),
        _ => icon("bot", size, tone(theme.muted_foreground)).into_any_element(),
    }
}

/// The web's tooltip-style popover (`PopoverPopup tooltipStyle`): `w-fit rounded-md text-xs
/// shadow-md/5`, `py-1 px-2`, on the popover surface.
pub struct Tip {
    content: Option<TipContent>,
    /// The control it belongs to, in the window.
    control: gpui_kit::Bounds<Pixels>,
}

#[derive(Clone)]
struct TipContent {
    text: SharedString,
    /// Quieter lines under it.
    details: Rc<[SharedString]>,
    /// `side="left"`, this far from the control, instead of above it.
    left: Option<f32>,
    /// `variant="code"`.
    code: bool,
}

thread_local! {
    static PRESSED: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}

/// Notes a mouse press: the tooltip that was about to show stays away, as the web's does.
pub fn pressed() {
    PRESSED.set(Some(std::time::Instant::now()));
}

impl gpui_kit::Render for Tip {
    fn render(&mut self, _: &mut Window, cx: &mut gpui_kit::Context<Self>) -> impl IntoElement {
        // `side="top"`, centred, and below the control where there is no room above it.
        let (at, corner, offset) = match self.content.as_ref().and_then(|content| content.left) {
            Some(gap) => (
                gpui_kit::Anchor::LeftCenter,
                gpui_kit::Anchor::RightCenter,
                gpui_kit::point(px(-gap), px(0.)),
            ),
            None => (
                gpui_kit::Anchor::TopCenter,
                gpui_kit::Anchor::BottomCenter,
                gpui_kit::point(px(0.), dp(-4.)),
            ),
        };
        gpui_kit::anchored()
            .attach(self.control, at)
            .anchor(corner)
            .offset(offset)
            .children(self.content.clone().map(|content| {
                let theme = theme(cx);
                let tip = tip_box(content.text, theme);
                let tip = if content.code {
                    tip.max_w(dp(480.))
                        .font_family(crate::prefs::mono_font())
                        .text_size(dp(11.))
                        .line_height(dp(17.875))
                } else {
                    tip.max_w(dp(320.))
                };
                tip.children(
                    content
                        .details
                        .iter()
                        .map(|line| div().text_color(theme.muted_foreground).child(line.clone())),
                )
            }))
    }
}

/// `outline-2 outline-ring` around a control in the text.
pub fn outline(theme: &Theme) -> gpui_kit::BoxShadow {
    gpui_kit::BoxShadow {
        color: theme.ring,
        offset: gpui_kit::point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: dp(2.),
        inset: false,
    }
}

/// The tooltip surface, for popovers placed by their owner (`side="bottom"` and the like).
pub fn tip_box(text: impl Into<SharedString>, theme: &Theme) -> Div {
    tip_surface(theme).child(text.into())
}

/// [`tip_box`] for more than text.
pub fn tip_surface(theme: &Theme) -> Div {
    crate::assets::base_text(div())
        .font_family(crate::prefs::ui_font())
        .px_2()
        .py_1()
        .rounded(dp(6.))
        .border_1()
        .border_color(theme.border)
        .bg(theme.popover)
        .text_xs()
        .text_color(theme.foreground)
        .shadow_md()
        .map(css_blur)
}

/// `ThreadHoverCard`: a thread's title over a few lines about it.
pub fn thread_card(title: String, lines: Vec<gpui_kit::AnyElement>, theme: &Theme) -> Div {
    popup(theme)
        .max_w(dp(320.))
        .p_3()
        .flex()
        .flex_col()
        .gap_2()
        .text_xs()
        .line_height(dp(16.))
        .child(
            div()
                .min_w_0()
                .truncate()
                .line_height(dp(15.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.foreground)
                .child(title),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(dp(6.))
                .pl(dp(2.))
                .text_color(theme.muted_foreground)
                .children(lines),
        )
}

pub fn thread_card_line(mark: impl IntoElement, text: impl IntoElement) -> Div {
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_2()
        .child(mark)
        .child(div().min_w_0().truncate().child(text))
}

/// GPUI's tooltip delay, and a frame.
const TIP_DELAY: std::time::Duration = std::time::Duration::from_millis(550);

/// `TooltipPopup`: a line about a control, centred over it.
pub trait Tipped: gpui_kit::StatefulInteractiveElement + ParentElement {
    fn tip(self, text: impl Into<SharedString>) -> Self {
        with_tip(
            self,
            TipContent {
                text: text.into(),
                details: Rc::default(),
                left: None,
                code: false,
            },
        )
    }

    /// `variant="code"`: a tooltip that names a piece of code.
    fn tip_code(self, text: impl Into<SharedString>) -> Self {
        with_tip(
            self,
            TipContent {
                text: text.into(),
                details: Rc::default(),
                left: None,
                code: true,
            },
        )
    }

    /// The same with quieter lines under its first.
    fn tip_lines(self, text: impl Into<SharedString>, details: Vec<String>) -> Self {
        with_tip(
            self,
            TipContent {
                text: text.into(),
                details: details.into_iter().map(Into::into).collect(),
                left: None,
                code: false,
            },
        )
    }

    /// A tooltip `gap` to the left of the control, with quieter lines under its first.
    fn tip_left(self, gap: f32, text: impl Into<SharedString>, details: Vec<String>) -> Self {
        with_tip(
            self,
            TipContent {
                text: text.into(),
                details: details.into_iter().map(Into::into).collect(),
                left: Some(gap),
                code: false,
            },
        )
    }
}

impl<E: gpui_kit::StatefulInteractiveElement + ParentElement> Tipped for E {}

fn with_tip<E: gpui_kit::StatefulInteractiveElement + ParentElement>(
    element: E,
    content: TipContent,
) -> E {
    let control = Rc::new(std::cell::Cell::new(gpui_kit::Bounds::default()));
    let seen = control.clone();
    let probe = canvas(move |bounds, _, _| seen.set(bounds), |_, (), _, _| {});
    element
        .child(probe.absolute().inset_0())
        .tooltip(move |_, cx| {
            // GPUI's delay runs on through a press.
            let pressed = PRESSED.get().is_some_and(|at| at.elapsed() < TIP_DELAY);
            let (content, control) = ((!pressed).then(|| content.clone()), control.get());
            gpui_kit::AppContext::new(cx, |_| Tip { content, control }).into()
        })
}

/// `topbar-scroll-fade`: what scrolls away under a header fades out over its last 24px. The
/// CSS mask's curve, as two straight pieces.
pub fn top_fade(background: Hsla) -> Div {
    let piece = |from: f32, to: f32, height: f32| {
        div().h(dp(height)).bg(gpui_kit::linear_gradient(
            180.,
            gpui_kit::linear_color_stop(background.opacity(from), 0.),
            gpui_kit::linear_color_stop(background.opacity(to), 1.),
        ))
    };
    div()
        .absolute()
        .top_0()
        .left_0()
        .right(dp(8.))
        .child(piece(1., 0.4, 10.))
        .child(piece(0.4, 0., 12.))
}

/// A CSS drop shadow `0 y blur spread`. GPUI's `blur_radius` is the Gaussian's sigma, which is
/// half of what CSS calls the blur radius.
pub fn css_shadow(color: Hsla, y: f32, blur: f32, spread: f32) -> gpui_kit::BoxShadow {
    gpui_kit::BoxShadow::new(px(0.), px(y), color)
        .blur_radius(px(blur / 2.))
        .spread_radius(px(spread))
}

/// GPUI's `shadow_*` presets carry Tailwind's numbers unconverted; see [`css_shadow`].
pub fn css_blur<E: Styled>(mut element: E) -> E {
    for shadow in element.style().box_shadow.iter_mut().flatten() {
        shadow.blur_radius /= 2.;
    }
    element
}

/// A menu or picker surface (`dropdown-glass`, `rounded-lg`, the menu shadow).
pub fn popup(theme: &Theme) -> Div {
    let (border, shadow) = if theme.is_dark() {
        (
            gpui_kit::white().opacity(0.1),
            css_shadow(gpui_kit::black().opacity(0.8), 18., 44., -18.),
        )
    } else {
        (
            theme.foreground.opacity(0.1),
            css_shadow(gpui_kit::black().opacity(0.55), 16., 40., -18.),
        )
    };
    div()
        .rounded(radius())
        .border_1()
        .border_color(border)
        .bg(theme.glass)
        // The web's popups are portaled: the trigger's weight does not reach them.
        .font_weight(FontWeight::NORMAL)
        .shadow(vec![shadow])
        .overflow_hidden()
        .occlude()
}

/// `scrollIntoView({ block: "nearest" })`, once: laid over the element to be shown while `owed`.
pub fn reveal(
    scroll: &gpui_kit::ScrollHandle,
    owed: Rc<std::cell::Cell<bool>>,
) -> impl IntoElement {
    let scroll = scroll.clone();
    canvas(
        move |place, window, cx| {
            let view = scroll.bounds();
            if view.size.height <= px(0.) || !owed.replace(false) {
                return;
            }
            let by = if place.top() < view.top() {
                view.top() - place.top()
            } else {
                (view.bottom() - place.bottom()).min(px(0.))
            };
            if by != px(0.) {
                let offset = scroll.offset();
                scroll.set_offset(gpui_kit::point(offset.x, offset.y + by));
                window.defer(cx, |window, _| window.refresh());
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .inset_0()
}

/// `scrollFade`: rows fade over `size` at each edge the area can still scroll past, painted in the
/// colour under them (GPUI has no masks). An overlay for a `relative` parent of the scrolled
/// element, painted from the scroll handle like [`scrollbar`].
pub fn scroll_fades(
    handle: &gpui_kit::ScrollHandle,
    size: f32,
    background: Hsla,
) -> impl IntoElement {
    let handle = handle.clone();
    let edges = move || (-handle.offset().y, handle.max_offset().y);
    edge_fades(edges, size, background)
}

/// [`scroll_fades`] of an area whose `edges` say how far it is scrolled and how far it can be.
pub fn edge_fades(
    edges: impl Fn() -> (Pixels, Pixels) + 'static,
    size: f32,
    background: Hsla,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            let (scrolled, max) = edges();
            let scrolled = scrolled.clamp(px(0.), max.max(px(0.)));
            let mut paint = |angle: f32, y: Pixels, height: Pixels| {
                if height > px(0.) {
                    window.paint_quad(gpui_kit::fill(
                        gpui_kit::Bounds {
                            origin: gpui_kit::point(bounds.origin.x, y),
                            size: gpui_kit::size(bounds.size.width, height),
                        },
                        gpui_kit::linear_gradient(
                            angle,
                            gpui_kit::linear_color_stop(background.opacity(0.), 0.),
                            gpui_kit::linear_color_stop(background, 1.),
                        ),
                    ));
                }
            };
            paint(0., bounds.top(), scrolled.min(dp(size)));
            let below = (max - scrolled).min(dp(size));
            paint(180., bounds.bottom() - below, below);
        },
    )
    .absolute()
    .inset_0()
}

/// The web's `ScrollBar` (`scroll-area.tsx`): a 6px rounded thumb, 1px from the right edge and 4px
/// from the ends, shown while the scroll area (the `group` its parent names) is hovered. An overlay
/// for a `relative` parent of the scrolled element. The thumb is painted from the scroll handle at
/// paint time, so scrolling moves it without a re-render, and nothing animates or keeps a timer
/// (gpui-base's scrollbar kept the window repainting after each scroll).
pub fn scrollbar(
    handle: &gpui_kit::ScrollHandle,
    group: impl Into<SharedString>,
    theme: &Theme,
) -> Div {
    let group = group.into();
    let thumb: Hsla = if theme.is_dark() {
        gpui_kit::white().opacity(0.36)
    } else {
        gpui_kit::rgb(0xd9_d9_d9).into()
    };
    let handle = handle.clone();
    div()
        .absolute()
        .top(dp(4.))
        .bottom(dp(4.))
        .right(px(1.))
        .w(dp(6.))
        .opacity(0.)
        .group_hover(group, |style| style.opacity(1.))
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, (), window, _| {
                    let viewport = handle.bounds().size.height;
                    let max = handle.max_offset().y;
                    if max <= px(0.) || viewport <= px(0.) {
                        return;
                    }
                    let track = bounds.size.height;
                    let length = (track * (viewport / (viewport + max)))
                        .max(dp(24.))
                        .min(track);
                    let scrolled = (-handle.offset().y).clamp(px(0.), max);
                    let top = (track - length) * (scrolled / max);
                    window.paint_quad(
                        gpui_kit::fill(
                            gpui_kit::Bounds {
                                origin: gpui_kit::point(bounds.origin.x, bounds.origin.y + top),
                                size: gpui_kit::size(bounds.size.width, length),
                            },
                            thumb,
                        )
                        .corner_radii(dp(3.)),
                    );
                },
            )
            .size_full(),
        )
}
/// Whether the renderer blurs what is behind a dialog ([`frost`]).
const FROSTS: bool = cfg!(any(target_os = "linux", target_os = "freebsd"));

/// `dialog-backdrop`: `background` at 64% (dark) or 60% (light) over a 4px blur. The blur darkens
/// the dark page further (bright text spreads into the black around it), so without one dark dims
/// to 69%, which matches the web's measured backdrop luminance; light measures equal.
pub fn backdrop(theme: &Theme) -> Hsla {
    let dark = if FROSTS { 0.64 } else { 0.69 };
    theme
        .background
        .opacity(if theme.is_dark() { dark } else { 0.6 })
}

/// The blur of `dialog-backdrop`, the first child of an element with its tint: one tint over
/// everything looks the same under the blur as over it.
pub fn frost() -> impl IntoElement {
    let paint = |_, (), window: &mut Window, _: &mut App| {
        if FROSTS {
            window.paint_backdrop_blur(dp(4.));
        }
    };
    canvas(|_, _, _| {}, paint).absolute()
}

/// `splitForMiddleTruncate`: the head that gives way and the tail kept whole (the last path
/// segment when short, else ten characters snapped to a word start). `None` truncates at the end.
pub fn split_for_middle_truncate(value: &str) -> Option<(String, String)> {
    const DEFAULT_TAIL: usize = 10;
    const MAX_SEGMENT_TAIL: usize = 16;
    const MIN_WORD_TAIL: usize = 4;
    let chars: Vec<char> = value.chars().collect();
    let breaks = |c: char| matches!(c, '-' | '_' | '.' | '/');
    let mut keep = DEFAULT_TAIL;
    if let Some(slash) = chars.iter().rposition(|&c| c == '/')
        && slash > 0
        && slash < chars.len() - 1
    {
        let segment = chars.len() - slash - 1;
        keep = if segment <= MAX_SEGMENT_TAIL {
            segment
        } else {
            DEFAULT_TAIL
        };
    }
    if chars.len() <= keep + 4 {
        return None;
    }
    let mut cut = chars.len() - keep;
    if !breaks(chars[cut - 1]) {
        let starts_word = |index: usize| breaks(chars[index - 1]);
        let forward =
            (cut + 1..=chars.len().saturating_sub(MIN_WORD_TAIL)).find(|&i| starts_word(i));
        let backward = || {
            let floor = chars.len().saturating_sub(MAX_SEGMENT_TAIL);
            (5..cut)
                .rev()
                .take_while(|&i| i >= floor)
                .find(|&i| starts_word(i))
        };
        if let Some(snapped) = forward.or_else(backward) {
            cut = snapped;
        }
    }
    let head: String = chars[..cut].iter().collect();
    let tail: String = chars[cut..].iter().collect();
    (!head.is_empty()).then_some((head, tail))
}

/// The width of one line of Inter at `size`.
pub fn text_width(text: &str, size: Pixels, window: &Window) -> Pixels {
    font_width(
        text,
        crate::prefs::font(crate::prefs::ui_font()),
        size,
        window,
    )
}

/// The width of one line of the code font at `size`.
pub fn mono_width(text: &str, size: Pixels, window: &Window) -> Pixels {
    font_width(
        text,
        crate::prefs::font(crate::prefs::mono_font()),
        size,
        window,
    )
}

pub fn font_width(text: &str, font: gpui_kit::Font, size: Pixels, window: &Window) -> Pixels {
    if text.is_empty() {
        return px(0.);
    }
    let run = gpui_kit::TextRun {
        len: text.len(),
        font,
        color: gpui_kit::black(),
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    window
        .text_system()
        .shape_line(text.to_owned().into(), size, &[run], None)
        .width
}

/// `MiddleTruncate` fitted to `max` (Inter at `size`): the head cut after its last whole
/// character that fits, then "…" flush against the whole tail. Text that fits comes back whole.
pub fn fit_middle(value: &str, max: Pixels, size: Pixels, window: &Window) -> SharedString {
    let measure = |text: &str| f32::from(text_width(text, size, window));
    let max = f32::from(max);
    if measure(value) <= max {
        return value.to_owned().into();
    }
    let (head, tail) =
        split_for_middle_truncate(value).unwrap_or((value.to_owned(), String::new()));
    let room = max - measure(&format!("…{tail}"));
    let bounds: Vec<usize> = head.char_indices().map(|(at, _)| at).skip(1).collect();
    let (mut fits, mut over) = (0usize, bounds.len() + 1);
    let prefix = |count: usize| -> &str {
        match count {
            0 => "",
            n if n > bounds.len() => &head,
            n => &head[..bounds[n - 1]],
        }
    };
    while over - fits > 1 {
        let mid = (fits + over) / 2;
        if measure(prefix(mid)) <= room {
            fits = mid;
        } else {
            over = mid;
        }
    }
    format!("{}…{tail}", prefix(fits)).into()
}

/// `MiddleTruncate`: the head truncates with "…" against the whole tail, so a long branch
/// keeps its last segment. Fills (and never exceeds) its container's width.
pub fn middle_truncate(value: impl Into<SharedString>) -> Div {
    let value: SharedString = value.into();
    let row = div()
        .flex()
        .min_w_0()
        .max_w_full()
        .overflow_hidden()
        .whitespace_nowrap();
    match split_for_middle_truncate(&value) {
        Some((head, tail)) => row
            .child(
                div()
                    .min_w_0()
                    .flex_shrink(1.)
                    .overflow_hidden()
                    .text_ellipsis()
                    .child(head),
            )
            .child(div().flex_none().child(tail)),
        None => row.child(div().min_w_0().truncate().child(value)),
    }
}

#[cfg(test)]
mod middle_truncate_tests {
    use super::split_for_middle_truncate as split;

    #[test]
    fn keeps_the_last_segment_like_the_web() {
        assert_eq!(split("main"), None);
        assert_eq!(
            split("feature/diffs"),
            Some(("feature/".into(), "diffs".into()))
        );
        assert_eq!(
            split("feature/a-really-long-branch-name-for-the-middle-truncation-check"),
            Some((
                "feature/a-really-long-branch-name-for-the-middle-truncation-".into(),
                "check".into()
            ))
        );
    }
}

/// A textarea's height once its corner was dragged (`textarea { resize: vertical }`).
#[derive(Default)]
struct ResizeState {
    height: Option<f32>,
    /// The pointer's y and the field's height when the drag began.
    drag: Option<(f32, f32)>,
    measured: Rc<std::cell::Cell<f32>>,
}

const GRIP: Pixels = px(15.);

/// The web's `Textarea` placeholder: half the ink, over an empty field (the input component's own
/// placeholder color is app-wide). Goes in a `relative` parent, `left`/`top` inside its border.
pub fn textarea_hint(text: &'static str, left: f32, top: f32, theme: &Theme) -> Div {
    div()
        .absolute()
        .left(px(left))
        .top(px(top))
        .right(px(left))
        .truncate()
        .text_color(theme.foreground.opacity(0.5))
        .child(text)
}

/// A textarea with the browser's resize grip. `field` lays the textarea out at the height it is
/// given, or at its content's height until the grip is dragged.
pub fn resizable(
    id: &'static str,
    limits: (f32, f32),
    field: impl FnOnce(Option<Pixels>) -> gpui_kit::AnyElement + 'static,
) -> Resizable {
    Resizable {
        id,
        limits,
        field: Box::new(field),
    }
}

type SizedField = Box<dyn FnOnce(Option<Pixels>) -> gpui_kit::AnyElement>;

#[derive(IntoElement)]
pub struct Resizable {
    id: &'static str,
    limits: (f32, f32),
    field: SizedField,
}

impl gpui_kit::RenderOnce for Resizable {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self {
            id,
            limits: (min, max),
            field,
        } = self;
        use gpui_kit::{InteractiveElement as _, MouseButton, MouseMoveEvent, MouseUpEvent};
        let state = window.use_keyed_state(id, cx, |_, _| ResizeState::default());
        let (height, dragging, measured) = {
            let state = state.read(cx);
            (state.height, state.drag.is_some(), state.measured.clone())
        };
        let follow = state.clone();
        div()
            .relative()
            .child(field(height.map(px)))
            .child(
                canvas(
                    move |bounds, _, _| measured.set(bounds.size.height.into()),
                    move |_, (), window, _| {
                        if !dragging {
                            return;
                        }
                        let moved = follow.clone();
                        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _, cx| {
                            if phase.capture() {
                                moved.update(cx, |state, cx| {
                                    if event.pressed_button != Some(MouseButton::Left) {
                                        state.drag = None;
                                    } else if let Some((from, start)) = state.drag {
                                        let height = start + f32::from(event.position.y) - from;
                                        state.height = Some(height.clamp(min, max));
                                    }
                                    cx.notify();
                                });
                            }
                        });
                        window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                            if phase.capture() {
                                follow.update(cx, |state, cx| {
                                    state.drag = None;
                                    cx.notify();
                                });
                            }
                        });
                    },
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .right_0()
                    .bottom_0()
                    .size(GRIP)
                    .cursor(gpui_kit::CursorStyle::ResizeUpDown)
                    .occlude()
                    .on_mouse_down(MouseButton::Left, move |event, _, cx| {
                        cx.stop_propagation();
                        state.update(cx, |state, cx| {
                            state.drag = Some((event.position.y.into(), state.measured.get()));
                            cx.notify();
                        });
                    })
                    .child(
                        canvas(
                            |_, _, _| {},
                            |bounds, (), window, _| {
                                // Two diagonals, each with a light edge, a pixel from the corner,
                                // as Chromium draws them.
                                let at = |x: f32, y: f32| {
                                    bounds.origin + gpui_kit::point(px(x - 1.), px(y - 1.))
                                };
                                for (color, shift) in
                                    [(gpui_kit::black(), 0.), (gpui_kit::white(), 1.)]
                                {
                                    for start in [7.5, 11.25] {
                                        let mut path = gpui_kit::PathBuilder::stroke(px(1.));
                                        path.move_to(at(start + shift, 14.));
                                        path.line_to(at(14., start + shift));
                                        if let Ok(path) = path.build() {
                                            window.paint_path(path, color.opacity(0.6));
                                        }
                                    }
                                }
                            },
                        )
                        .size_full(),
                    ),
            )
    }
}

/// `EmptyMedia variant="icon"`: a 36px card with the glyph over two smaller tilted copies.
pub fn empty_media(glyph: &str, theme: &Theme) -> Div {
    const SIZE: f32 = 36.;
    const CORNER: f32 = 6.;
    let (fill, line) = (theme.card, theme.border);
    let copies = canvas(
        |_, _, _| {},
        move |bounds, (), window, _| {
            // `scale-84 ∓rotate-10 ∓translate-x-0.5` about the bottom corner, one pixel up.
            for side in [-1_f32, 1.] {
                let pivot = (if side < 0. { 0. } else { SIZE }, SIZE);
                let (sin, cos) = (side * 10_f32).to_radians().sin_cos();
                let at = |x: f32, y: f32| {
                    let (x, y) = ((x - pivot.0) * 0.84, (y - pivot.1) * 0.84);
                    bounds.origin
                        + gpui_kit::point(
                            px(pivot.0 + side * 2. + x * cos - y * sin),
                            px(pivot.1 - 1. + x * sin + y * cos),
                        )
                };
                let (near, far) = (0.5 + CORNER, SIZE - 0.5 - CORNER);
                let mut outline = Vec::new();
                for (cx, cy, from) in [
                    (far, near, -90.),
                    (far, far, 0.),
                    (near, far, 90.),
                    (near, near, 180.),
                ] {
                    for step in 0..=6_u8 {
                        let angle = (from + f32::from(step) * 15_f32).to_radians();
                        outline.push(at(cx + CORNER * angle.cos(), cy + CORNER * angle.sin()));
                    }
                }
                for (builder, color) in [
                    (gpui_kit::PathBuilder::fill(), fill),
                    (gpui_kit::PathBuilder::stroke(px(0.84)), line),
                ] {
                    let mut path = builder;
                    path.add_polygon(&outline, true);
                    if let Ok(path) = path.build() {
                        window.paint_path(path, color);
                    }
                }
            }
        },
    )
    .absolute()
    .size_full();
    div().relative().size(px(SIZE)).child(copies).child(
        div()
            .relative()
            .flex()
            .size_full()
            .items_center()
            .justify_center()
            .rounded(px(CORNER + 2.))
            .border_1()
            .border_color(line)
            .bg(fill)
            .shadow(crate::settings::widgets::shadow_xs(theme))
            .child(icon(glyph, px(18.), theme.foreground)),
    )
}
