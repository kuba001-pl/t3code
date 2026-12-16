//! `ChatSettingsPanel`: composer, follow-ups, subagents and side chats, activity, screen reader.

use gpui_kit::{AnyElement, Context, Window};

use super::choices;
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
        "⌘ + Enter for multiline prompts"
    } else {
        "Ctrl + Enter for multiline prompts"
    };
    let always: &'static str = if cfg!(target_os = "macos") {
        "⌘ + Enter always"
    } else {
        "Ctrl + Enter always"
    };
    let advanced = view.switch_row(
        "skills-in-slash-menu",
        "Also include skills in the / command menu. Skills always appear when you type $.",
        "showSkillsInSlashMenu",
        theme,
        cx,
    );
    let composer = vec![
        view.switch_row(
            "composer-rich-text",
            "Show formatted Markdown as you type.",
            "composerRichTextEnabled",
            theme,
            cx,
        ),
        view.select_row(
            "send-shortcut",
            "Choose when Enter sends a prompt or inserts a new line",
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
            "Scale attached images to at most 2000px on the longest edge. Turn off to keep original dimensions up to 10 MB; some providers reject oversized images in long threads. Saved on this device.",
            "resizeImageAttachments",
            theme,
            cx,
        ),
        view.advanced("chat-composer", vec![advanced], theme, cx),
    ];
    let follow_up_description = format!(
        "Queue follow-ups while the agent runs or steer the current run. Press {} + Enter to do the opposite for one message.",
        modifier()
    );
    let follow_ups = vec![view.select_row(
        "follow-up-behavior",
        &follow_up_description,
        "followUpBehavior",
        choices(&[("queue", "Queue"), ("steer", "Steer")]),
        160.,
        theme,
        cx,
    )];
    let side_description = format!(
        "Where a click opens a subagent, a side chat, or a thread on a linked environment. {}-click or middle-click opens it in the main view instead.",
        modifier()
    );
    let side_threads = vec![view.select_row(
        "side-thread-open-target",
        &side_description,
        "sideThreadOpenTarget",
        choices(&[("panel", "Side panel"), ("main", "Main view")]),
        160.,
        theme,
        cx,
    )];
    let activity = vec![view.select_row(
        "tool-call-visibility",
        "Hide the commands, edits, and searches agents run. Hide successful keeps failures. Zen shows only final answers. Approvals, questions, and errors always show.",
        "toolCallVisibility",
        choices(&[
            ("showAll", "Show all"),
            ("hideSuccessful", "Hide successful"),
            ("hideAll", "Hide all"),
            ("zen", "Zen"),
        ]),
        160.,
        theme,
        cx,
    )];
    let screen_reader = vec![
        view.select_row(
            "screen-reader-announcements",
            "What a screen reader hears from the open thread: a turn starting, needing you, and ending. Status and messages adds what the agent writes before its last message. Everything adds each step.",
            "screenReaderAnnouncements",
            choices(&[
                ("status", "Status only"),
                ("messages", "Status and messages"),
                ("everything", "Everything"),
            ]),
            192.,
            theme,
            cx,
        ),
        view.switch_row(
            "screen-reader-window-title",
            "Start the window title with the thread's status, like Needs approval, and its name, so screen readers read them first when you switch apps. Taskbars, shared screens, and time trackers see it too.",
            "screenReaderWindowTitle",
            theme,
            cx,
        ),
    ];
    vec![
        page_section("composer", "Composer", composer, theme),
        page_section("follow-ups", "Follow-ups", follow_ups, theme),
        page_section(
            "side-threads",
            "Subagents and side chats",
            side_threads,
            theme,
        ),
        page_section("activity", "Activity", activity, theme),
        page_section("screen-reader", "Screen reader", screen_reader, theme),
    ]
}
