//! `ChatSettingsPanel`: composer, follow-ups, subagents and side chats, activity, screen reader.

use gpui_kit::{AnyElement, Context, Window};

use super::choices;
use crate::i18n::t;
use crate::settings::{SettingsView, page_section};
use crate::theme::Theme;

fn modifier() -> &'static str {
    if cfg!(target_os = "macos") {
        "⌘"
    } else {
        "Ctrl"
    }
}

pub fn render(
    view: &mut SettingsView,
    theme: &Theme,
    _window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Vec<AnyElement> {
    let multiline: &'static str = if cfg!(target_os = "macos") {
        crate::i18n::once(tr!(
            "{modifierLabel} + Enter for multiline prompts",
            modifierLabel = "⌘"
        ))
    } else {
        crate::i18n::once(tr!(
            "{modifierLabel} + Enter for multiline prompts",
            modifierLabel = "Ctrl"
        ))
    };
    let always: &'static str = if cfg!(target_os = "macos") {
        crate::i18n::once(tr!("{modifierLabel} + Enter always", modifierLabel = "⌘"))
    } else {
        crate::i18n::once(tr!(
            "{modifierLabel} + Enter always",
            modifierLabel = "Ctrl"
        ))
    };
    let advanced = view.switch_row(
        "skills-in-slash-menu",
        t("Also include skills in the / command menu. Skills always appear when you type $."),
        "showSkillsInSlashMenu",
        theme,
        cx,
    );
    let composer = vec![
        view.switch_row(
            "composer-rich-text",
            t("Show formatted Markdown as you type."),
            "composerRichTextEnabled",
            theme,
            cx,
        ),
        view.select_row(
            "send-shortcut",
            t("Choose when Enter sends a prompt or inserts a new line"),
            "sendShortcut",
            choices(&[
                ("enter", "Enter"),
                ("mod-enter-multiline", multiline),
                ("mod-enter", always),
            ]),
            160.,
            theme,
            cx,
        ),
        view.switch_row(
            "resize-image-attachments",
            t("Scale attached images to at most 2000px on the longest edge. Turn off to keep original dimensions up to 10 MB; some providers reject oversized images in long threads. Saved on this device."),
            "resizeImageAttachments",
            theme,
            cx,
        ),
        view.advanced("chat-composer", vec![advanced], theme, cx),
    ];
    let follow_up_description = tr!(
        "Queue follow-ups while the agent runs or steer the current run. Press {modifier} + Enter to do the opposite for one message.",
        modifier = modifier()
    );
    let follow_ups = vec![view.select_row(
        "follow-up-behavior",
        &follow_up_description,
        "followUpBehavior",
        choices(&[
            ("queue", t("Queue")),
            (
                "steer",
                crate::i18n::meaning(0xc711_b55b_c150_0f08, "Steer"),
            ),
        ]),
        160.,
        theme,
        cx,
    )];
    let side_description = tr!(
        "Where a click opens a subagent, a side chat, or a thread on a linked environment. {modifier}-click or middle-click opens it in the main view instead.",
        modifier = modifier()
    );
    let side_threads = vec![view.select_row(
        "side-thread-open-target",
        &side_description,
        "sideThreadOpenTarget",
        choices(&[("panel", t("Side panel")), ("main", t("Main view"))]),
        160.,
        theme,
        cx,
    )];
    let activity = vec![view.select_row(
        "tool-call-visibility",
        t("Hide the commands, edits, and searches agents run. Hide successful keeps failures. Zen shows only final answers. Approvals, questions, and errors always show."),
        "toolCallVisibility",
        choices(&[
            ("showAll", t("Show all")),
            ("hideSuccessful", t("Hide successful")),
            ("hideAll", t("Hide all")),
            ("zen", t("Zen")),
        ]),
        160.,
        theme,
        cx,
    )];
    let screen_reader = vec![
        view.select_row(
            "screen-reader-announcements",
            t("What a screen reader hears from the open thread: a turn starting, needing you, and ending. Status and messages adds what the agent writes before its last message. Everything adds each step."),
            "screenReaderAnnouncements",
            choices(&[
                ("status", t("Status only")),
                ("messages", t("Status and messages")),
                ("everything", t("Everything")),
            ]),
            192.,
            theme,
            cx,
        ),
        view.switch_row(
            "screen-reader-window-title",
            t("Start the window title with the thread's status, like Needs approval, and its name, so screen readers read them first when you switch apps. Taskbars, shared screens, and time trackers see it too."),
            "screenReaderWindowTitle",
            theme,
            cx,
        ),
    ];
    vec![
        page_section("composer", t("Composer"), composer, theme),
        page_section("follow-ups", t("Follow-ups"), follow_ups, theme),
        page_section(
            "side-threads",
            t("Subagents and side chats"),
            side_threads,
            theme,
        ),
        page_section("activity", t("Activity"), activity, theme),
        page_section("screen-reader", t("Screen reader"), screen_reader, theme),
    ]
}
