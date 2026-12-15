//! `DiffsSettingsPanel`: diffs, pull requests.

use gpui_kit::{AnyElement, Context, Window, rgb};
use serde_json::Value;

use super::{Choice, choices};
use crate::settings::widgets::Row;
use crate::settings::{SettingsView, page_section, title};
use crate::theme::Theme;

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let collapsed = view.bool("diffFilesCollapsed", cx);
    let file_state = Row::new(title("default-diff-file-state"))
        .description(
            "Start with files expanded or collapsed when opening diffs or a pull request's Code tab.",
        )
        .reset(view.reset_for("default-diff-file-state", "diffFilesCollapsed", theme, cx))
        .control(view.select(
            "default-diff-file-state",
            &Value::from(if collapsed { "collapsed" } else { "expanded" }),
            choices(&[("expanded", "Expanded"), ("collapsed", "Collapsed")]),
            160.,
            theme,
            cx,
            |this, value, cx| {
                this.update(
                    vec![("diffFilesCollapsed", Value::Bool(value == "collapsed"))],
                    cx,
                );
            },
        ))
        .render(theme);
    // `bg-diff-deletion` / `bg-diff-addition`, blue-orange drawn addition first.
    let dark = theme.is_dark();
    let red = rgb(if dark { 0xfb_41_4a } else { 0xe7_00_0b }).into();
    let green = rgb(if dark { 0x00_bc_7d } else { 0x00_bc_7d }).into();
    let blue = rgb(if dark { 0x60_a5_fa } else { 0x25_63_eb }).into();
    let orange = rgb(if dark { 0xfb_92_3c } else { 0xea_58_0c }).into();
    let colors = Row::new(title("diff-color-scheme"))
        .description("Choose colors for additions and deletions, including change counts.")
        .reset(view.reset_for("diff-color-scheme", "diffColorScheme", theme, cx))
        .control(view.select(
            "diff-color-scheme",
            &view.value("diffColorScheme", cx),
            vec![
                Choice {
                    selected_label: Some("Red & green".into()),
                    swatches: vec![red, green],
                    ..Choice::new("red-green", "Red & green (default)")
                },
                Choice {
                    swatches: vec![blue, orange],
                    ..Choice::new("blue-orange", "Blue & orange")
                },
            ],
            160.,
            theme,
            cx,
            |this, value, cx| this.update(vec![("diffColorScheme", value)], cx),
        ))
        .render(theme);
    let diffs = vec![
        view.select_row(
            "diff-layout",
            "Show diffs stacked or side by side. The toggle in the diff toolbar changes this too.",
            "diffLayout",
            choices(&[("stacked", "Stacked"), ("split", "Split")]),
            160.,
            theme,
            cx,
        ),
        view.switch_row(
            "hide-whitespace-changes",
            "Set whether the diff panel ignores whitespace-only edits by default.",
            "diffIgnoreWhitespace",
            theme,
            cx,
        ),
        file_state,
        colors,
    ];
    let pull_requests = vec![
        view.switch_row(
            "proactive-panels",
            "Open active subagents and linked pull requests first. Otherwise, open Changes for edits to at least 3 files or 50 lines.",
            "proactivePanelsEnabled",
            theme,
            cx,
        ),
        view.switch_row(
            "pull-request-links-open-in-app",
            "Clicking a pull request link opens it in T3 Code. Turn off to open pull request links like any other link, on your git host.",
            "pullRequestLinksOpenInApp",
            theme,
            cx,
        ),
    ];
    vec![
        page_section("diffs", "Diffs", diffs, theme),
        page_section("pull-requests", "Pull requests", pull_requests, theme),
    ]
}
