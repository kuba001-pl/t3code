//! A thread's title as a field, in its sidebar row and in the chat header (`startThreadRename`):
//! Enter or leaving it saves, Escape doesn't.

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::{App, AppContext as _, Context, Entity, Focusable as _, Subscription, Window};
use t3_client::t3_protocol::common::ThreadId;

use crate::i18n::t;
use crate::session::Session;
use crate::toast::{Kind, Toast, show};

pub struct Rename {
    pub thread_id: ThreadId,
    pub input: Entity<InputState>,
    original: String,
    _events: Subscription,
}

impl Rename {
    /// Focuses a field with the title selected; `done` runs when it is to be saved.
    pub fn start<V: 'static>(
        session: &Entity<Session>,
        thread_id: ThreadId,
        done: fn(&mut V, &mut Window, &mut Context<V>),
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Option<Self> {
        let thread = session.read(cx).shell.threads.get(&thread_id)?;
        let original = thread.title.clone();
        let input = cx.new(|cx| InputState::new(window, cx).default_value(original.clone()));
        input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let events = cx.subscribe_in(&input, window, move |this, _, event, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                done(this, window, cx);
            }
        });
        Some(Self {
            thread_id,
            input,
            original,
            _events: events,
        })
    }

    pub fn is_focused(&self, window: &Window, cx: &App) -> bool {
        self.input.focus_handle(cx).is_focused(window)
    }

    pub fn save(self, session: &Entity<Session>, cx: &mut App) {
        let title = self.input.read(cx).value().trim().to_owned();
        if title.is_empty() {
            let warning = Toast::new(Kind::Warning, t("Thread title cannot be empty"));
            show(warning, cx);
            return;
        }
        if title == self.original {
            return;
        }
        session.update(cx, |session, cx| {
            let fields = serde_json::json!({ "title": title });
            let command = "thread.metadata.update";
            session.thread_command(command, &self.thread_id, fields, cx, |_, error, cx| {
                if let Some(error) = error {
                    let failure = Toast::new(Kind::Error, t("Failed to rename thread"));
                    show(failure.description(error), cx);
                }
            });
        });
    }
}
