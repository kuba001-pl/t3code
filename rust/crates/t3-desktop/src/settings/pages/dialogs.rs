//! The smaller settings dialogs, by kind.

use gpui_kit::{AnyElement, Context, Window};

use crate::settings::SettingsView;
use crate::theme::Theme;

pub fn render(
    kind: &str,
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Option<AnyElement> {
    let _ = (kind, view, theme, window, cx);
    None
}
