//! `MaintenanceSettingsPanel`: updates, background activity, storage cleanup, diagnostics.

use gpui_kit::{
    AnyElement, Context, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Window, div,
};
use serde_json::Value;

use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{self, Row};
use crate::settings::{Page, SettingsView, page_section, title};
use crate::theme::Theme;
use crate::ui::Tipped as _;

const CLEANUP_UNSUPPORTED: &str = "Update the selected environments to use storage cleanup, or choose a machine that supports it.";

/// `StorageCleanupUnavailable`: the notice above an empty group.
pub fn cleanup_unavailable(id: &str, heading: &str, theme: &Theme) -> AnyElement {
    widgets::section(
        id.to_owned(),
        heading.to_owned(),
        None,
        None,
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .text_sm()
                    .line_height(dp(20.))
                    .text_color(theme.muted_foreground)
                    .child(t(CLEANUP_UNSUPPORTED)),
            )
            .child(widgets::group(Vec::new(), theme).h(dp(2.))),
        theme,
    )
    .into_any_element()
}

/// Worktree cleanup rows where the server supports storage cleanup.
pub fn worktree_cleanup_rows(
    view: &mut SettingsView,
    theme: &Theme,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let cleanup = view.value("storageCleanup", cx);
    let on = |key: &str| cleanup[key].as_bool() == Some(true);
    let toggle = |key: &'static str, current: bool| {
        move |this: &mut SettingsView, cx: &mut Context<SettingsView>| {
            this.update_server(
                serde_json::json!({ "storageCleanup": { key: !current } }),
                cx,
            );
        }
    };
    let rows = [
        (
            "worktreeOnDelete",
            t("Delete worktrees with deleted threads"),
        ),
        ("worktreeOnMerge", t("Delete merged worktrees")),
        ("worktreeUnchanged", t("Delete unchanged worktrees")),
    ];
    div()
        .flex()
        .flex_col()
        .children(rows.into_iter().map(|(key, label)| {
            let current = on(key);
            Row::new(label)
                .control(view.switch(key, current, toggle(key, current), theme, cx))
                .render(theme)
        }))
        .into_any_element()
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let updates = vec![
        view.switch_row(
            "provider-update-checks",
            t("Check installed provider CLIs for newer available versions and fetch model catalog updates. When off, new models may not appear."),
            "enableProviderUpdateChecks",
            theme,
            cx,
        ),
        view.switch_row(
            "continue-threads-after-server-update",
            t("Automatically resume interrupted threads after an update, crash, or machine restart on the selected environments."),
            "continueThreadsAfterServerUpdate",
            theme,
            cx,
        ),
    ];
    let profile = view.str("backgroundActivityProfile", cx);
    let description = match profile.as_str() {
        "performance" => {
            t("Allows scoped background probes while any subscribed client remains connected.")
        }
        "battery-saver" => {
            t("Also pauses background probes when the host or client is on battery.")
        }
        _ => t("Pauses probes for idle clients, locked hosts, or low power mode."),
    };
    let info = div()
        .id("background-policy-info")
        .flex()
        .items_center()
        .justify_center()
        .size(dp(20.))
        .rounded(dp(4.))
        .child(crate::ui::icon("info", dp(14.), theme.muted_foreground))
        .tip(
            t("This shared policy gates background work such as Git refreshes and provider health probes after their individual intervals elapse."),
        );
    let background = vec![
        Row::new(title("background-activity"))
            .reset(Some(info.into_any_element()))
            .description(description)
            .control(view.select(
                "background-activity",
                &Value::from(profile.clone()),
                super::choices(&[
                    ("balanced", t("Balanced")),
                    ("performance", t("Performance")),
                    ("battery-saver", t("Battery saver")),
                ]),
                160.,
                theme,
                cx,
                |this, value, cx| this.update(vec![("backgroundActivityProfile", value)], cx),
            ))
            .render(theme),
        view.switch_row(
            "keep-awake-while-agents-work",
            t("Stop the computer from going to sleep while agents are working, and let it sleep once they finish. Closing a laptop lid still puts it to sleep."),
            "keepAwakeWhileAgentsWork",
            theme,
            cx,
        ),
    ];
    let artifacts = if view.capability("storageCleanup", cx) {
        page_section(
            "storage-artifacts",
            t("Artifacts and logs"),
            vec![worktree_cleanup_rows(view, theme, cx)],
            theme,
        )
    } else {
        cleanup_unavailable("storage-artifacts", t("Artifacts and logs"), theme)
    };
    let diagnostics = vec![
        Row::new(title("diagnostics"))
            .description(t(
                "Inspect processes, resource use, and logs on this environment.",
            ))
            .control(
                widgets::outline_button(
                    "view-diagnostics",
                    None,
                    t("View diagnostics"),
                    false,
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| this.navigate(Page::Diagnostics, cx))),
            )
            .render(theme),
    ];
    vec![
        page_section("updates", t("Updates"), updates, theme),
        page_section("background", t("Background activity"), background, theme),
        artifacts,
        page_section("diagnostics-section", t("Diagnostics"), diagnostics, theme),
    ]
}
