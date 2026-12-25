//! The names of the scheduled tasks whose prompts are in the open thread
//! (`useScheduledTaskTitle`).

use std::collections::HashMap;

use gpui_kit::{Context, EventEmitter, Task};
use serde_json::{Value, json};
use t3_client::StreamEvent;
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::t3_protocol::thread::TurnItemBody;

use super::Session;
use crate::bridge;

/// "Open automation" of a prompt: the workspace shows the task in Settings.
pub struct OpenAutomation(pub String);

impl EventEmitter<OpenAutomation> for Session {}

pub struct Tasks {
    machine: ServerKey,
    by_id: HashMap<String, Value>,
    _follow: Task<()>,
}

fn is_named(extra: &t3_client::t3_protocol::serde_util::Extra) -> bool {
    extra.get("scheduledTaskId").is_some_and(Value::is_string)
}

/// Whether a sent or queued prompt came from a scheduled task.
pub fn wanted(detail: &ThreadDetail) -> bool {
    detail
        .messages
        .iter()
        .any(|message| is_named(&message.extra))
        || detail.rows.iter().any(|row| match &row.item.body {
            TurnItemBody::UserMessage { extra, .. } => is_named(extra),
            _ => false,
        })
}

fn by_id(list: &Value) -> HashMap<String, Value> {
    let tasks = list["tasks"].as_array().into_iter().flatten();
    let known = tasks.filter_map(|task| Some((task["id"].as_str()?.to_owned(), task.clone())));
    known.collect()
}

impl Session {
    pub fn task(&self, id: &str) -> Option<&Value> {
        let tasks = self.tasks.as_ref()?;
        tasks.by_id.get(id).filter(|_| tasks.machine == self.key)
    }

    pub fn task_title(&self, id: &str) -> Option<&str> {
        self.task(id)?["title"].as_str()
    }

    /// Follows the machine's scheduled tasks while the open thread names one.
    pub fn follow_tasks(&mut self, wanted: bool, cx: &mut Context<Self>) {
        let machine = self.key;
        if !wanted {
            self.tasks = None;
            return;
        }
        if self
            .tasks
            .as_ref()
            .is_some_and(|tasks| tasks.machine == machine)
        {
            return;
        }
        self.tasks = None;
        let stream = self.client().and_then(|client| {
            let stream = client.stream::<Value>("scheduledTasks.subscribe", json!({}));
            stream.ok()
        });
        let Some(stream) = stream else { return };
        let (pump, mut batches) = bridge::pump(stream);
        let follow = cx.spawn(async move |this, cx| {
            let _pump = pump;
            while let Some(batch) = batches.recv().await {
                let latest = batch.into_iter().rev().find_map(|event| match event {
                    Ok(StreamEvent::Item(list)) => Some(by_id(&list)),
                    _ => None,
                });
                let Some(latest) = latest else { continue };
                let alive = this.update(cx, |this, cx| {
                    if let Some(tasks) = &mut this.tasks
                        && tasks.by_id != latest
                    {
                        tasks.by_id = latest;
                        let thread = this.thread.clone();
                        thread.update(cx, |_, cx| cx.notify());
                    }
                });
                if alive.is_err() {
                    return;
                }
            }
        });
        self.tasks = Some(Tasks {
            machine,
            by_id: HashMap::new(),
            _follow: follow,
        });
    }
}
