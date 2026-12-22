//! The commands a sidebar drop sends, one after another, over the list the user already sees
//! (`handleThreadDragEnd` in the web's `Sidebar.tsx`).

use std::collections::VecDeque;

use gpui_kit::Context;
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use super::Session;
use crate::time;

pub struct DropStep {
    pub kind: &'static str,
    pub thread: ThreadId,
    pub fields: Value,
    /// The toast's title when the server refuses.
    pub failure: &'static str,
}

/// What the server will answer, so the list does not jump back meanwhile.
fn expect(thread: &mut ThreadShell, step: &DropStep) {
    let now = time::iso_from_ms(time::now_ms());
    let key = step.fields.get("orderKey").cloned();
    let mut set = |name: &str, value: Value| {
        thread.extra.insert(name.to_owned(), value);
    };
    match step.kind {
        "thread.pin" => {
            set("pinnedAt", json!(now));
            set("snoozedUntil", Value::Null);
            if let Some(key) = key {
                set("pinOrderKey", key);
            }
            thread.settled_override = None;
            thread.settled_at = None;
        }
        "thread.unpin" => {
            set("pinnedAt", Value::Null);
            set("pinOrderKey", Value::Null);
        }
        "thread.unsettle" => {
            set("unsettledAt", json!(now));
            thread.settled_override = Some("active".to_owned());
            thread.settled_at = None;
        }
        "thread.unsnooze" => set("snoozedUntil", Value::Null),
        "thread.pin.reorder" => set("pinOrderKey", key.unwrap_or_default()),
        "thread.active.reorder" => {
            set("activeOrderKey", key.unwrap_or_default());
            set("activeOrderAt", json!(now));
        }
        "thread.group.set" => set("group", step.fields["group"].clone()),
        _ => {}
    }
}

impl Session {
    pub fn drop_rows(&mut self, steps: Vec<DropStep>, cx: &mut Context<Self>) {
        let mut rows: Vec<(ThreadShell, ThreadShell)> = Vec::new();
        for step in &steps {
            let Some(thread) = self.shell.threads.get_mut(&step.thread) else {
                return;
            };
            let before = thread.clone();
            expect(thread, step);
            match rows.iter_mut().find(|(row, _)| row.id == step.thread) {
                Some((_, after)) => after.clone_from(thread),
                None => rows.push((before, thread.clone())),
            }
        }
        self.shell_version += 1;
        cx.notify();
        self.next_drop_step(steps.into(), rows, cx);
    }

    fn next_drop_step(
        &mut self,
        mut steps: VecDeque<DropStep>,
        rows: Vec<(ThreadShell, ThreadShell)>,
        cx: &mut Context<Self>,
    ) {
        let Some(step) = steps.pop_front() else {
            return;
        };
        let DropStep {
            kind,
            thread,
            fields,
            failure,
        } = step;
        self.thread_command(kind, &thread, fields, cx, move |this, error, cx| {
            let Some(error) = error else {
                this.next_drop_step(steps, rows, cx);
                return;
            };
            // Rows the server has not touched since go back to where they were.
            for (before, after) in rows {
                if this.shell.threads.get(&before.id) == Some(&after) {
                    this.shell.threads.insert(before.id.clone(), before);
                }
            }
            this.shell_version += 1;
            crate::toast::show(
                crate::toast::Toast::new(crate::toast::Kind::Error, failure).description(error),
                cx,
            );
            cx.notify();
        });
    }
}
