//! The settings pages and the row builders they share.

mod chat;
mod diffs;
mod general;

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div, px,
};
use serde_json::Value;

use super::widgets::{self, Row};
use super::{Page, SettingsView, store};
use crate::theme::Theme;

/// Loads what a page reads from the server when it opens.
pub fn opened(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let _ = (view, cx);
}

/// The page's sections, top to bottom.
pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    match view.page {
        Page::General => general::render(view, theme, window, cx),
        Page::Chat => chat::render(view, theme, window, cx),
        Page::Diffs => diffs::render(view, theme, window, cx),
        page => vec![unported(page, theme)],
    }
}

fn unported(page: Page, theme: &Theme) -> AnyElement {
    div()
        .text_sm()
        .line_height(px(20.))
        .text_color(theme.muted_foreground)
        .child(format!("{} is not available in this client yet.", page.label()))
        .into_any_element()
}

/// One option of a select.
#[derive(Clone)]
pub struct Choice {
    pub value: Value,
    pub label: SharedString,
    /// What the trigger shows when this option is picked, if not the label.
    pub selected_label: Option<SharedString>,
    /// Colour dots before the label (the diff colour schemes).
    pub swatches: Vec<gpui_kit::Hsla>,
    pub disabled: bool,
}

impl Choice {
    pub fn new(value: impl Into<Value>, label: impl Into<SharedString>) -> Self {
        Self {
            value: value.into(),
            label: label.into(),
            selected_label: None,
            swatches: Vec::new(),
            disabled: false,
        }
    }
}

pub fn choices(pairs: &[(&'static str, &'static str)]) -> Vec<Choice> {
    pairs
        .iter()
        .map(|(value, label)| Choice::new(*value, *label))
        .collect()
}

fn swatch_row(swatches: &[gpui_kit::Hsla]) -> impl IntoElement {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .children(swatches.iter().map(|color| div().size(px(8.)).rounded_full().bg(*color)))
}

/// `(label, changed)` for every device setting `useSettingsRestore` resets that this client keeps.
const RESTORABLE: &[(&str, &str)] = &[
    ("appearanceContrast", "Contrast"),
    ("glassOpacity", "Glass opacity"),
    ("diffColorScheme", "Diff colors"),
    ("chatWidth", "Chat width"),
    ("htmlPreviewWidth", "HTML preview width"),
    ("effortDisplay", "Effort display"),
    ("mathRenderingEnabled", "Render math"),
    ("panelAnimationDurationMs", "Panel animations"),
    ("environmentIdentificationMode", "Environment identification"),
    ("language", "Language"),
    ("usageLimitsShowUsed", "Show usage consumed"),
    ("timestampFormat", "Time format"),
    ("notificationMode", "Thread notifications"),
    ("inAppNotificationsEnabled", "In-app notifications"),
    ("sidebarProjectGroupingMode", "Project Grouping"),
    ("sidebarProjectSortOrder", "Project order"),
    ("sidebarWorkingShelfEnabled", "Working section"),
    ("wordWrap", "Word wrap"),
    ("persistComposerContextStrip", "Composer context"),
    ("diffFilesCollapsed", "Default diff file state"),
    ("diffIgnoreWhitespace", "Diff whitespace changes"),
    ("diffLayout", "Diff layout"),
    (
        "proactivePanelsEnabled",
        "Open subagents, pull requests, and changes panels proactively",
    ),
    ("showSkillsInSlashMenu", "Show skills in slash menu"),
    ("composerRichTextEnabled", "Rich text composer"),
    ("sendShortcut", "Send shortcut"),
    ("followUpBehavior", "Follow-up behavior"),
    ("sideThreadOpenTarget", "Open subagents and side chats in"),
    ("toolCallVisibility", "Tool calls in chat"),
    ("screenReaderAnnouncements", "Screen reader announcements"),
    ("screenReaderWindowTitle", "Screen reader window title"),
    ("confirmThreadUnpin", "Unpin confirmation"),
    ("confirmThreadArchive", "Archive confirmation"),
    ("confirmTerminalClose", "Terminal close confirmation"),
    ("confirmThreadDelete", "Delete confirmation"),
];

/// The labels "Restore device defaults" would reset (`changedSettingLabels`).
pub fn changed_device_settings(cx: &mut App) -> Vec<&'static str> {
    let mut labels = Vec::new();
    if !store::client_value("hiddenNavigationEntries", cx)
        .as_array()
        .is_none_or(Vec::is_empty)
    {
        labels.push("Navigation entries");
    }
    if crate::appearance_mode(cx) != crate::theme::AppearanceMode::System {
        labels.push("Theme");
    }
    for (key, label) in RESTORABLE {
        if store::client_value(key, cx) != store::default_of(key) {
            labels.push(label);
        }
    }
    labels
}

/// Asks, then resets them (`restoreDefaults`).
pub fn restore_device_defaults(view: &mut SettingsView, cx: &mut Context<SettingsView>) {
    let labels = changed_device_settings(cx);
    if labels.is_empty() {
        return;
    }
    cx.emit(super::SettingsEvent::Confirm {
        title: "Restore default settings?".into(),
        description: format!("This will reset: {}.", labels.join(", ")).into(),
        action: super::ConfirmAction::RestoreDefaults,
    });
    let _ = view;
}

pub fn apply_restore_defaults(cx: &mut App) {
    let mut entries: Vec<(String, Value)> = RESTORABLE
        .iter()
        .map(|(key, _)| ((*key).to_owned(), store::default_of(key)))
        .collect();
    entries.push(("hiddenNavigationEntries".into(), Value::Array(Vec::new())));
    store::set_client(entries, cx);
    crate::set_appearance_mode(crate::theme::AppearanceMode::System, cx);
}

impl SettingsView {
    /// `AdvancedSettings`: a folded "Advanced" row closing a group; its rows show when open.
    pub fn advanced(
        &self,
        id: &str,
        rows: Vec<AnyElement>,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let open = self.unfolded.contains(id);
        let muted = theme.muted_foreground;
        let foreground = theme.foreground;
        let fold_id = id.to_owned();
        let divider = widgets::fade(theme.border, 0.5);
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id(SharedString::from(format!("{id}-advanced")))
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .min_h(px(40.))
                    .px_4()
                    .text_xs()
                    .line_height(px(16.))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(muted)
                    .cursor_pointer()
                    .hover(move |style| style.text_color(foreground))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_fold(&fold_id, cx)))
                    .child(crate::ui::icon(
                        if open { "chevron-down" } else { "chevron-right" },
                        px(14.),
                        muted,
                    ))
                    .child("Advanced"),
            )
            .when(open, |fold| {
                fold.child(
                    div()
                        .flex()
                        .flex_col()
                        .border_t_1()
                        .border_color(divider)
                        .children(rows.into_iter().enumerate().map(move |(index, row)| {
                            div()
                                .when(index > 0, |row| row.border_t_1().border_color(divider))
                                .child(row)
                        })),
                )
            })
            .into_any_element()
    }

    /// The reset button a row shows while its value differs from the default.
    pub fn reset_for(
        &self,
        id: &str,
        key: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let default = store::default_of(key);
        (self.value(key, cx) != default).then(|| {
            widgets::reset_button(SharedString::from(format!("{id}-reset")), theme)
                .tooltip(crate::ui::tip("Reset to default"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.update(vec![(key, default.clone())], cx);
                }))
                .into_any_element()
        })
    }

    /// A row whose control is a switch on a boolean setting.
    pub fn switch_row(
        &self,
        id: &str,
        description: &str,
        key: &'static str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let checked = self.bool(key, cx);
        Row::new(super::title(id))
            .description(description.to_owned())
            .reset(self.reset_for(id, key, theme, cx))
            .control(self.switch(id, checked, move |this, cx| {
                this.update(vec![(key, Value::Bool(!checked))], cx);
            }, theme, cx))
            .render(theme)
    }

    pub fn switch(
        &self,
        id: &str,
        checked: bool,
        on_toggle: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        widgets::switch(SharedString::from(format!("{id}-switch")), checked, false, theme)
            .on_click(cx.listener(move |this, _, _, cx| on_toggle(this, cx)))
            .into_any_element()
    }

    /// A row whose control is a select on a string setting.
    #[allow(clippy::too_many_arguments)]
    pub fn select_row(
        &self,
        id: &str,
        description: &str,
        key: &'static str,
        options: Vec<Choice>,
        width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let current = self.value(key, cx);
        let control = self.select(id, &current, options, width, theme, cx, move |this, value, cx| {
            this.update(vec![(key, value)], cx);
        });
        Row::new(super::title(id))
            .description(description.to_owned())
            .reset(self.reset_for(id, key, theme, cx))
            .control(control)
            .render(theme)
    }

    /// `Select` with `SelectPopup align="end" alignItemWithTrigger={false}`: the list opens
    /// under the trigger, right-aligned, at least as wide as it.
    #[allow(clippy::too_many_arguments)]
    pub fn select(
        &self,
        id: &str,
        current: &Value,
        options: Vec<Choice>,
        width: f32,
        theme: &Theme,
        cx: &mut Context<Self>,
        on_pick: impl Fn(&mut Self, Value, &mut Context<Self>) + Clone + 'static,
    ) -> AnyElement {
        let menu_id = SharedString::from(format!("{id}-select"));
        let open = self.open_menu.as_ref() == Some(&menu_id);
        let picked = options.iter().find(|choice| &choice.value == current);
        let label: SharedString = picked.map_or_else(
            || SharedString::from(current.as_str().unwrap_or_default().to_owned()),
            |choice| choice.selected_label.clone().unwrap_or(choice.label.clone()),
        );
        let swatches = picked.map(|choice| choice.swatches.clone()).unwrap_or_default();
        let lead = (!swatches.is_empty()).then(|| swatch_row(&swatches).into_any_element());
        let trigger = widgets::select_trigger(menu_id.clone(), lead, label, width, theme).on_click(cx.listener({
            let menu_id = menu_id.clone();
            move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
        }));
        let popup = open.then(|| {
            let rows: Vec<AnyElement> = options
                .into_iter()
                .enumerate()
                .map(|(index, choice)| {
                    let selected = &choice.value == current;
                    let on_pick = on_pick.clone();
                    let value = choice.value.clone();
                    let lead = (!choice.swatches.is_empty())
                        .then(|| swatch_row(&choice.swatches).into_any_element());
                    let row = widgets::menu_item(
                        SharedString::from(format!("{id}-option-{index}")),
                        lead,
                        choice.label.clone(),
                        selected,
                        false,
                        theme,
                    )
                    .when(selected, |row| row.bg(theme.accent));
                    if choice.disabled {
                        row.opacity(0.64).into_any_element()
                    } else {
                        row.on_click(cx.listener(move |this, _, _, cx| {
                            this.open_menu = None;
                            on_pick(this, value.clone(), cx);
                            cx.notify();
                        }))
                        .into_any_element()
                    }
                })
                .collect();
            deferred(
                div().absolute().top(px(32.)).right_0().child(
                    crate::ui::popup(theme)
                        .id(SharedString::from(format!("{id}-popup")))
                        .min_w(px(width))
                        .p_1()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.open_menu = None;
                            cx.notify();
                        }))
                        .children(rows),
                ),
            )
            .with_priority(1)
        });
        div()
            .relative()
            .flex_none()
            .child(trigger)
            .children(popup)
            .into_any_element()
    }
}
