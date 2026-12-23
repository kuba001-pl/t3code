//! The provider's guess at the next prompt (`usePromptSuggestion.ts`), in place of the empty
//! editor's hint. Tab or Right takes it, Escape puts it away.

use std::collections::HashSet;

use gpui_kit::{
    AnyElement, App, Context, Global, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement, Styled, Task, Window, div,
};
use serde_json::{Value, json};
use t3_client::StreamEvent;
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{RunStatus, ThreadId};

use super::Composer;
use crate::bridge;
use crate::prefs::dp;
use crate::session::Selection;
use crate::theme::Theme;

/// Those put away, by machine and run, for every composer.
#[derive(Default)]
struct Dismissed(HashSet<(String, String)>);

impl Global for Dismissed {}

#[derive(Default)]
pub(super) struct Suggestion {
    followed: Option<Followed>,
}

struct Followed {
    environment: String,
    thread: ThreadId,
    /// `{runId, text}`, or null.
    latest: Value,
    _task: Task<()>,
}

/// `offeredPromptSuggestion`: only what follows the thread's last turn, once that is complete.
fn is_offered(detail: &ThreadDetail, run: &str) -> bool {
    let mut runs = detail.runs.iter().rev();
    // One cancelled before it started changed nothing.
    let last = runs.find(|run| {
        run.status != RunStatus::RolledBack
            && (run.status != RunStatus::Cancelled || run.started_at.is_some())
    });
    last.is_some_and(|last| last.id == run && last.status == RunStatus::Completed)
}

impl Composer {
    /// Follows the open thread's suggestions while its machine offers them.
    pub(super) fn follow_suggestion(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let enabled = session.server_settings["promptSuggestionsEnabled"] == true;
        let thread = match &session.selection {
            Selection::Thread(id) if enabled => Some(id.clone()),
            _ => None,
        };
        let detail = session.thread.read(cx).detail.as_ref();
        let ran = detail.is_some_and(|detail| !detail.runs.is_empty());
        let wanted = thread
            .filter(|_| ran)
            .zip(session.environment_id().map(str::to_owned));
        let Some((thread, environment)) = wanted else {
            self.suggestion.followed = None;
            return;
        };
        let held = self.suggestion.followed.as_ref();
        if held.is_some_and(|held| held.thread == thread && held.environment == environment) {
            return;
        }
        self.suggestion.followed = None;
        let method = "orchestration.subscribePromptSuggestion";
        let stream = session.client().and_then(|client| {
            let request = json!({ "threadId": thread });
            client.stream::<Value>(method, request).ok()
        });
        let Some(stream) = stream else { return };
        let (pump, mut batches) = bridge::pump(stream);
        let task = cx.spawn(async move |this, cx| {
            let _pump = pump;
            while let Some(batch) = batches.recv().await {
                let latest = batch.into_iter().rev().find_map(|event| match event {
                    Ok(StreamEvent::Item(value)) => Some(value),
                    _ => None,
                });
                let Some(latest) = latest else { continue };
                let alive = this.update(cx, |this, cx| {
                    if let Some(followed) = &mut this.suggestion.followed {
                        followed.latest = latest;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        self.suggestion.followed = Some(Followed {
            environment,
            thread,
            latest: Value::Null,
            _task: task,
        });
    }

    fn suggested(&self, cx: &App) -> Option<(&Followed, &str, &str)> {
        let followed = self.suggestion.followed.as_ref()?;
        let (run, text) = (
            followed.latest["runId"].as_str()?,
            followed.latest["text"].as_str()?,
        );
        Some((followed, run, text)).filter(|_| {
            let session = self.session.read(cx);
            let detail = session.thread.read(cx).detail.as_ref();
            matches!(&session.selection, Selection::Thread(id) if *id == followed.thread)
                && detail.is_some_and(|detail| is_offered(detail, run))
        })
    }

    /// Offered only where the plain hint would show, so it never hides a pending question.
    pub(super) fn offered_suggestion(&self, cx: &App) -> Option<String> {
        let (followed, run, text) = self.suggested(cx)?;
        let key = (followed.environment.clone(), run.to_owned());
        let dismissed = cx.try_global::<Dismissed>();
        let hidden = dismissed.is_some_and(|dismissed| dismissed.0.contains(&key))
            || self.is_running(cx)
            || self.is_fresh(cx)
            || !self.terminal_contexts.is_empty()
            || !self.attached(cx).is_empty()
            || self.pending_approval(cx)
            || self.pending_question(cx).is_some()
            || self.editing.is_some();
        (!hidden && !text.is_empty()).then(|| text.to_owned())
    }

    pub(super) fn accept_suggestion(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if !self.input.read(cx).value().is_empty() {
            return false;
        }
        let Some(text) = self.offered_suggestion(cx) else {
            return false;
        };
        self.set_text(&text, window, cx);
        self.mentions.dismiss();
        cx.notify();
        true
    }

    pub(super) fn dismiss_suggestion(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.input.read(cx).value().is_empty() || self.offered_suggestion(cx).is_none() {
            return false;
        }
        let Some((followed, run, _)) = self.suggested(cx) else {
            return false;
        };
        let key = (followed.environment.clone(), run.to_owned());
        cx.default_global::<Dismissed>().0.insert(key);
        cx.notify();
        true
    }

    /// The suggestion with its Tab key after the last word.
    pub(super) fn suggestion_hint(
        &self,
        text: &str,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> AnyElement {
        let ink = theme.foreground;
        let key = div()
            .id("use-suggestion")
            .flex()
            .flex_none()
            .items_center()
            .h(dp(20.))
            .px(dp(4.))
            .ml(dp(4.))
            .rounded(dp(4.))
            .border_1()
            .border_color(theme.border)
            .text_xs()
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(theme.muted_foreground)
            .cursor_pointer()
            .hover(move |style| style.text_color(ink))
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, cx| {
                window.prevent_default();
                cx.stop_propagation();
            })
            .on_click(cx.listener(|this, _, window, cx| {
                this.accept_suggestion(window, cx);
                this.focus(window, cx);
            }))
            .child("⇥ Tab");
        // Word by word, so the key follows the last one wherever the text wraps.
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_x(dp(4.))
            .children(
                text.split_whitespace()
                    .map(|word| div().child(word.to_owned())),
            )
            .child(key)
            .into_any_element()
    }
}
