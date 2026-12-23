//! The composer's shortcuts (`composerShortcuts.ts`), earlier prompts on the arrow keys
//! (`composerPromptHistory.ts`), and typing that starts outside it (`composerFocusRedirect.ts`).

use gpui_kit::{Context, KeyDownEvent, Window};
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::Actor;
use t3_client::t3_protocol::thread::TurnItemBody;

use super::Composer;
use crate::attachments::BOOTSTRAP_PROMPT;
use crate::prefs::dp;
use crate::session::Selection;

/// `modelPicker.toggle`, `composer.branch` and the like.
#[derive(Clone, PartialEq, gpui_kit::Action)]
#[action(namespace = composer, no_json)]
pub struct Run(pub String);

/// The commands [`Run`] runs.
pub const COMMANDS: [&str; 21] = [
    "composer.stash",
    "composer.increaseEffort",
    "composer.decreaseEffort",
    "composer.previousWorktree",
    "modelPicker.toggle",
    "modelPicker.previousProvider",
    "modelPicker.nextProvider",
    "modelPicker.jump.1",
    "modelPicker.jump.2",
    "modelPicker.jump.3",
    "modelPicker.jump.4",
    "modelPicker.jump.5",
    "modelPicker.jump.6",
    "modelPicker.jump.7",
    "modelPicker.jump.8",
    "modelPicker.jump.9",
    "composer.host",
    "composer.effort",
    "composer.mode",
    "composer.workspace",
    "composer.branch",
];

/// `PLAN_IMPLEMENTATION_PROMPT_PREFIX`.
const PLAN_PROMPT: &str = "PLEASE IMPLEMENT THIS PLAN:";
const REVIEW_END: &str = "</review_comment>";

/// The message an earlier prompt in the text box came from, and its text.
#[derive(Default)]
pub(super) struct Recalled(Option<(String, String)>);

/// What was typed of a sent message (`recallableComposerPrompt`).
fn recallable(text: &str) -> Option<String> {
    let mut prompt = text.trim();
    prompt = prompt.strip_prefix("Ultrathink:\n").unwrap_or(prompt);
    while prompt.ends_with(REVIEW_END) {
        let Some(start) = prompt.rfind("<review_comment") else {
            break;
        };
        prompt = prompt[..start].trim_end();
    }
    let mut kept = String::with_capacity(prompt.len());
    let mut rest = prompt;
    // Only threads and machines keep their chips: the draft holds nothing for the others.
    while let Some(at) = rest.find("](t3-context://v1/") {
        let open = rest[..at].rfind('[');
        let end = rest[at..].find(')').map(|end| at + end + 1);
        let (Some(open), Some(end)) = (open, end) else {
            break;
        };
        let target = &rest[at + "](t3-context://v1/".len()..];
        if target.starts_with("thread/") || target.starts_with("environment/") {
            kept.push_str(&rest[..end]);
            rest = &rest[end..];
        } else {
            kept.push_str(&rest[..open]);
            rest = rest[end..].strip_prefix(' ').unwrap_or(&rest[end..]);
        }
    }
    kept.push_str(rest);
    let kept = kept.trim();
    let own = !kept.is_empty() && kept != BOOTSTRAP_PROMPT && !kept.starts_with(PLAN_PROMPT);
    own.then(|| kept.to_owned())
}

/// `(message, prompt)` of what the user sent, oldest first, repeats folded into the last.
fn history(detail: &ThreadDetail) -> Vec<(String, String)> {
    let mut entries: Vec<(String, String)> = Vec::new();
    for row in &detail.rows {
        let TurnItemBody::UserMessage {
            created_by: Actor::User,
            message_id,
            text,
            extra,
            ..
        } = &row.item.body
        else {
            continue;
        };
        let context = extra.get("context");
        if context.is_some_and(|context| !context["guest"].is_null()) {
            continue;
        }
        let Some(prompt) = recallable(text) else {
            continue;
        };
        if entries.last().is_some_and(|(_, last)| *last == prompt) {
            entries.pop();
        }
        entries.push((message_id.clone(), prompt));
    }
    entries
}

impl Composer {
    /// Up and Down on an empty composer, or on a prompt they brought back.
    pub(super) fn step_history(
        &mut self,
        backward: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let text = self.input.read(cx).value().to_string();
        let recalled = self
            .recalled
            .0
            .clone()
            .filter(|(_, prompt)| *prompt == text);
        if recalled.is_none() && !(text.is_empty() && backward)
            || !self.terminal_contexts.is_empty()
            || self.pending_question(cx).is_some()
            || !self.attached(cx).is_empty()
            || !self.on_edge(&text, backward, window, cx)
        {
            return false;
        }
        let entries = match &self.session.read(cx).thread.read(cx).detail {
            Some(detail) => history(detail),
            None => return false,
        };
        let at = recalled.and_then(|(id, prompt)| {
            (entries.iter().position(|(entry, _)| *entry == id))
                .or_else(|| entries.iter().rposition(|(_, entry)| *entry == prompt))
        });
        let next = match (at, backward) {
            (None, true) => entries.last(),
            (Some(at), true) => at.checked_sub(1).and_then(|at| entries.get(at)),
            (Some(at), false) => entries.get(at + 1),
            (None, false) => return false,
        };
        if next.is_none() && backward {
            return false;
        }
        let prompt = next.map(|(_, prompt)| prompt.clone()).unwrap_or_default();
        self.recalled = Recalled(next.cloned());
        self.set_text(&prompt, window, cx);
        self.mentions.dismiss();
        true
    }

    /// `isCaretOnVisualEdge`: the caret is in the first or in the last line as drawn.
    fn on_edge(&self, text: &str, first: bool, window: &Window, cx: &Context<Self>) -> bool {
        let caret = self.input.read(cx).cursor().min(text.len());
        let Some((before, after)) = text.split_at_checked(caret) else {
            return false;
        };
        let part = if first { before } else { after };
        part.is_empty()
            || !part.contains('\n')
                && f32::from(crate::ui::text_width(part, dp(14.), window)) < self.width - 48.
    }

    /// Runs one of [`COMMANDS`] that the composer itself answers; false when it is the strip's.
    pub fn run_command(
        &mut self,
        command: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let draft = matches!(self.session.read(cx).selection, Selection::Draft { .. });
        match command {
            "composer.stash" => self.stash_command(window, cx),
            "composer.increaseEffort" => self.step_effort(true, window, cx),
            "composer.decreaseEffort" => self.step_effort(false, window, cx),
            "modelPicker.toggle" => self.set_picker_open(!self.picker_open, window, cx),
            "composer.effort" => self.show_effort(window, cx),
            "composer.mode" if !draft => {
                let (mode, default) = self.runtime_modes(cx);
                let menu = if mode == default {
                    if !self.picker_open {
                        self.set_picker_open(true, window, cx);
                    }
                    self.picker_permissions.clone()
                } else {
                    self.permissions.clone()
                };
                self.toggle_permissions(&menu, window, cx);
            }
            _ => match command.strip_prefix("modelPicker.") {
                Some(command) => self.picker_command(command, window, cx),
                None => return false,
            },
        }
        cx.notify();
        true
    }

    /// `composerEmpty`, with the caret in it.
    pub fn is_empty_and_focused(&self, window: &Window, cx: &Context<Self>) -> bool {
        let input = self.input.read(cx);
        gpui_kit::Focusable::focus_handle(input, cx).is_focused(window)
            && input.value().is_empty()
            && self.attached(cx).is_empty()
    }

    /// A key pressed where nothing takes text goes to the composer; false when it is no text.
    pub fn take_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let keys = &event.keystroke;
        let modifiers = keys.modifiers;
        if self.provider_subagent(cx).is_some() || !self.session.read(cx).can_send() {
            return false;
        }
        if keys.key == "v" && modifiers.secondary(cx) && !modifiers.alt {
            self.focus(window, cx);
            if !self.paste(modifiers.shift, window, cx) {
                let text = cx.read_from_clipboard().and_then(|item| item.text());
                self.append(&text.unwrap_or_default(), window, cx);
            }
            return true;
        }
        if modifiers.control || modifiers.alt || modifiers.platform {
            return false;
        }
        let typed = keys.key_char.as_deref().filter(|typed| {
            let mut letters = typed.chars();
            letters.next().is_some_and(|letter| !letter.is_control()) && letters.next().is_none()
        });
        let Some(typed) = typed else { return false };
        self.append(typed, window, cx);
        true
    }

    fn append(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            let end = input.value().len();
            input.set_selected_range(end..end, cx);
            input.focus(window, cx);
        });
        self.insert_text(text, window, cx);
    }
}

#[cfg(test)]
mod tests {
    use super::recallable;

    #[test]
    fn a_sent_prompt_comes_back_as_it_was_typed() {
        let sent = "Ultrathink:\nSee [shot](t3-context://v1/image/image_1) of \
            [Tour](t3-context://v1/thread/thread_a)\n\n<review_comment id=\"1\">x</review_comment>";
        assert_eq!(
            recallable(sent).as_deref(),
            Some("See of [Tour](t3-context://v1/thread/thread_a)")
        );
        assert_eq!(recallable("PLEASE IMPLEMENT THIS PLAN:\nx"), None);
    }
}
