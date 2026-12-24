//! `GeneralSettingsPanel`: notifications, sidebar, confirmations, display.

use gpui_kit::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, deferred, div,
};
use serde_json::Value;

use super::choices;
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{SettingsView, page_section, store, title};
use crate::theme::Theme;
use crate::ui::Tipped as _;
use crate::ui::icon;

/// `OPTIONAL_NAVIGATION_ENTRIES` with `NAVIGATION_ENTRY_LABELS` and their icons.
pub const NAVIGATION_ENTRIES: [(&str, &str, &str); 3] = [
    ("pullRequests", "Pull requests", "git-pull-request-arrow"),
    ("issues", "Issues", "circle-dot"),
    ("usage", "Usage", "chart-no-axes-column"),
];

/// `SUPPORTED_LOCALES` with their native names (`nativeLanguageName`).
const LANGUAGES: &[(&str, &str)] = &[
    ("system", "System default"),
    ("en", "English"),
    ("de", "Deutsch"),
    ("es", "Español"),
    ("fr", "Français"),
    ("ja", "日本語"),
    ("ko", "한국어"),
    ("pl", "Polski"),
    ("pt-BR", "Português (Brasil)"),
    ("ru", "Русский"),
    ("sv", "Svenska"),
    ("zh", "中文（简体）"),
];

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let notifications = vec![
        view.select_row(
            "thread-notifications",
            t("System alerts when a thread finishes, fails, or needs input or approval. Applies to this device while T3 Code is open."),
            "notificationMode",
            choices(&[
                ("off", crate::i18n::meaning(0x353b_3edc_e762_f5cc, "Off")),
                ("notifications", t("Notifications only")),
                ("sound", t("Sound only")),
                ("notifications-and-sound", t("Notifications with sound")),
            ]),
            224.,
            theme,
            cx,
        ),
        view.switch_row(
            "in-app-notifications",
            t("Show a toast when another thread finishes, fails, or needs input or approval while this app has focus."),
            "inAppNotificationsEnabled",
            theme,
            cx,
        ),
    ];

    let grouping = view.str("sidebarProjectGroupingMode", cx);
    let grouping_on = grouping != "separate";
    let sidebar = vec![
        navigation_entries(view, theme, cx),
        Row::new(title("project-grouping"))
            .description(t("Combine matching repositories across environments."))
            .reset(view.reset_for("project-grouping", "sidebarProjectGroupingMode", theme, cx))
            .control(view.switch(
                "project-grouping",
                grouping_on,
                move |this, cx| {
                    // `projectGroupingModeFromToggle`: back to the last enabled mode.
                    let next = if grouping_on {
                        store::set_client(
                            vec![(
                                "lastEnabledProjectGroupingMode".into(),
                                Value::from(grouping.clone()),
                            )],
                            cx,
                        );
                        "separate".to_owned()
                    } else {
                        store::client_value("lastEnabledProjectGroupingMode", cx)
                            .as_str()
                            .filter(|mode| *mode != "separate")
                            .unwrap_or("repository")
                            .to_owned()
                    };
                    this.update(vec![("sidebarProjectGroupingMode", Value::from(next))], cx);
                },
                theme,
                cx,
            ))
            .render(theme),
        view.select_row(
            "project-order",
            t("Order of projects in the sidebar project picker and command palette."),
            "sidebarProjectSortOrder",
            choices(&[
                ("updated_at", t("Last user message")),
                ("created_at", t("Created at")),
                ("manual", crate::i18n::meaning(0xa0d2_35e2_e38f_9a13, "Manual")),
            ]),
            176.,
            theme,
            cx,
        ),
        view.switch_row(
            "working-shelf",
            t("Fold working and monitoring threads into a Working section. They return to the top of the inbox when they need you. The boring sidebar in Labs has no Working section."),
            "sidebarWorkingShelfEnabled",
            theme,
            cx,
        ),
    ];

    let confirmations = vec![
        view.switch_row(
            "unpin-confirmation",
            t("Ask before unpinning a thread from the pinned section."),
            "confirmThreadUnpin",
            theme,
            cx,
        ),
        view.switch_row(
            "archive-confirmation",
            t("Require a second click on the inline archive action before a thread is archived."),
            "confirmThreadArchive",
            theme,
            cx,
        ),
        view.switch_row(
            "delete-confirmation",
            t("Ask before deleting a thread and its chat history."),
            "confirmThreadDelete",
            theme,
            cx,
        ),
        view.switch_row(
            "terminal-close-confirmation",
            t("Ask before closing terminals and stopping their running processes."),
            "confirmTerminalClose",
            theme,
            cx,
        ),
        view.select_row(
            "quit-confirmation",
            t("Hold mode also quits on two quick presses."),
            "confirmQuit",
            choices(&[
                ("direct", "Direct"),
                ("hold", "Hold"),
                ("double-click", "Double press"),
            ]),
            160.,
            theme,
            cx,
        ),
    ];

    let display = vec![
        view.switch_row(
            "usage-limits-show-used",
            t("Fill usage limit bars from 0% to 100% used instead of draining the remaining allowance."),
            "usageLimitsShowUsed",
            theme,
            cx,
        ),
        view.select_row(
            "language",
            t("System default follows your browser or OS language."),
            "language",
            choices(LANGUAGES),
            160.,
            theme,
            cx,
        ),
        view.select_row(
            "time-format",
            t("System default follows your browser or OS clock preference."),
            "timestampFormat",
            choices(&[
                ("locale", t("System default")),
                ("12-hour", "12-hour"),
                ("24-hour", "24-hour"),
            ]),
            160.,
            theme,
            cx,
        ),
    ];

    vec![
        page_section("notifications", t("Notifications"), notifications, theme),
        page_section("sidebar", t("Sidebar"), sidebar, theme),
        page_section("confirmations", t("Confirmations"), confirmations, theme),
        page_section("display", t("Display"), display, theme),
    ]
}

/// `SidebarNavigationSettings`: a menu of checkable sidebar links, "N of 3 on".
fn navigation_entries(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let hidden: Vec<String> = store::client_value("hiddenNavigationEntries", cx)
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let visible = NAVIGATION_ENTRIES
        .iter()
        .filter(|(entry, _, _)| !hidden.iter().any(|hidden| hidden == entry))
        .count();
    let menu_id = SharedString::from("navigation-entries-menu");
    let open = view.open_menu.as_ref() == Some(&menu_id);
    let trigger = widgets::outline_button(
        menu_id.clone(),
        None,
        tr!("{} of {} on", _ = visible, _ = NAVIGATION_ENTRIES.len()),
        false,
        theme,
    )
    .w(dp(176.))
    .justify_between()
    .child(icon("chevron-down", dp(16.), theme.muted_foreground).mx(dp(widgets::ICON_INSET)))
    .on_click(cx.listener({
        let menu_id = menu_id.clone();
        move |this, _, _, cx| this.toggle_menu(menu_id.clone(), cx)
    }));
    let popup = open.then(|| {
        let rows: Vec<AnyElement> = NAVIGATION_ENTRIES
            .iter()
            .map(|(entry, label, icon_name)| {
                let label = &t(label);
                let checked = !hidden.iter().any(|hidden| hidden == entry);
                let hover = theme.accent;
                let hidden = hidden.clone();
                div()
                    .id(SharedString::from(format!("navigation-entry-{entry}")))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .h(dp(32.))
                    .px_2()
                    .rounded(dp(6.))
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.foreground)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon(icon_name, dp(14.), theme.muted_foreground))
                            .child(*label),
                    )
                    .child(
                        div()
                            .size(dp(16.))
                            .children(checked.then(|| icon("check", dp(16.), theme.foreground))),
                    )
                    .on_click(cx.listener(move |_, _, _, cx| {
                        let mut next: Vec<Value> = hidden
                            .iter()
                            .filter(|value| value.as_str() != *entry)
                            .map(|value| Value::from(value.as_str()))
                            .collect();
                        if checked {
                            next.push(Value::from(*entry));
                        }
                        store::set_client(
                            vec![("hiddenNavigationEntries".into(), Value::Array(next))],
                            cx,
                        );
                        cx.refresh_windows();
                    }))
                    .into_any_element()
            })
            .collect();
        deferred(
            div().absolute().top(dp(32.)).right_0().child(
                crate::menu::surface(theme)
                    .id("navigation-entries-popup")
                    .min_w(dp(176.))
                    .on_mouse_down_out(cx.listener(|this, _, _, cx| this.pressed_outside(cx)))
                    .children(rows),
            ),
        )
        .with_priority(1)
    });
    let reset = (!hidden.is_empty()).then(|| {
        widgets::reset_button("navigation-entries-reset", theme)
            .tip(t("Reset to default"))
            .on_click(cx.listener(|_, _, _, cx| {
                store::set_client(
                    vec![("hiddenNavigationEntries".into(), Value::Array(Vec::new()))],
                    cx,
                );
                cx.refresh_windows();
            }))
            .into_any_element()
    });
    Row::new(title("navigation-entries"))
        .description(
            t("Choose which links appear in the sidebar. Settings always stays visible. Saved on this device."),
        )
        .reset(crate::settings::lock::Saved {
            marks: reset,
            locked: view.device_lock(true),
        })
        .control(div().relative().child(trigger).children(popup))
        .render(theme)
}
