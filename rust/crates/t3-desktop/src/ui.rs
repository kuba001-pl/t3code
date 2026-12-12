//! Small shared pieces: icons, buttons and status presentation.

use gpui_kit::{
    App, ElementId, Hsla, InteractiveElement, ParentElement, Pixels, SharedString, Styled, Svg, div, px, svg,
};
use t3_client::store::ThreadIndicator;

use crate::theme::{RADIUS, Theme};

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ButtonKind {
    /// `bg-primary`.
    Primary,
    /// `variant="outline"`.
    Outline,
    /// `variant="ghost"`.
    Ghost,
}

/// A `size="sm"` button: 28px tall, text-sm, rounded-md.
pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    kind: ButtonKind,
    theme: &Theme,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let base = div()
        .id(id)
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .gap_1p5()
        .h(px(28.))
        .px(px(12.))
        .rounded(RADIUS)
        .text_sm()
        .font_weight(gpui_kit::FontWeight::MEDIUM)
        .cursor_pointer()
        .child(label.into());
    match kind {
        ButtonKind::Primary => {
            let hover = theme.primary_hover;
            base.bg(theme.primary)
                .text_color(theme.primary_foreground)
                .hover(move |style| style.bg(hover))
        }
        ButtonKind::Outline => {
            let hover = theme.accent;
            base.border_1()
                .border_color(theme.input)
                .bg(theme.background)
                .text_color(theme.foreground)
                .hover(move |style| style.bg(hover))
        }
        ButtonKind::Ghost => {
            let hover = theme.accent;
            base.text_color(theme.muted_foreground)
                .hover(move |style| style.bg(hover))
        }
    }
}

/// The sidebar status: label, icon and color (`SidebarThreadRow.tsx`). `None` shows the age.
pub fn indicator_style(
    indicator: ThreadIndicator,
    theme: &Theme,
) -> Option<(&'static str, &'static str, Hsla)> {
    Some(match indicator {
        ThreadIndicator::Approval => ("Approval", "shield-question-mark", theme.warning_foreground),
        ThreadIndicator::Input => (
            "Input",
            "message-circle-question-mark",
            theme.question_foreground,
        ),
        ThreadIndicator::Preparing => ("Setting up", "circle-dashed", theme.info_foreground),
        ThreadIndicator::Working => ("Working", "circle-dashed", theme.info_foreground),
        ThreadIndicator::Failed => ("Failed", "circle-alert", theme.error_foreground),
        ThreadIndicator::Done => ("Done", "circle-check", theme.success_foreground),
        ThreadIndicator::Idle => return None,
    })
}

/// The collapsed-folder dot color for the most urgent thread in a project.
pub fn indicator_dot(indicator: ThreadIndicator, theme: &Theme) -> Option<Hsla> {
    match indicator {
        ThreadIndicator::Approval | ThreadIndicator::Input => Some(theme.warning),
        ThreadIndicator::Failed => Some(theme.destructive),
        ThreadIndicator::Done => Some(theme.success),
        ThreadIndicator::Working | ThreadIndicator::Preparing => Some(theme.info),
        ThreadIndicator::Idle => None,
    }
}

/// The provider mark the web app draws for a thread's agent (`ProviderInstanceIcon.tsx`).
pub fn provider_icon(
    instance_id: &str,
    session: &crate::session::Session,
    size: Pixels,
    theme: &Theme,
) -> gpui_kit::AnyElement {
    use gpui_kit::IntoElement as _;
    let driver = session
        .providers
        .iter()
        .find(|provider| provider.instance_id == instance_id)
        .map_or(instance_id, |provider| provider.driver.as_str());
    match driver {
        "codex" | "openai" => icon("provider-openai", size, theme.foreground).into_any_element(),
        "claudeAgent" => {
            icon("provider-claude", size, gpui_kit::rgb(0xd9_77_57).into()).into_any_element()
        }
        "antigravity" => gpui_kit::img("images/provider-antigravity.png")
            .size(size)
            .flex_none()
            .into_any_element(),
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
                    .text_color(theme.foreground),
            )
            .into_any_element(),
        _ => icon("bot", size, theme.muted_foreground).into_any_element(),
    }
}
