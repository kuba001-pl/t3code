//! Prompt suggestions (`promptSuggestionStore` in `ProviderSessionManager.ts`): the latest
//! predicted next message per thread, kept in memory for `orchestration.subscribePromptSuggestion`.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::orchestration::engine::Engine;

/// `MAX_PROMPT_SUGGESTIONS`.
const MAX_SUGGESTIONS: usize = 256;

pub struct PromptSuggestions {
    /// Oldest first; a thread's newer suggestion moves it to the back.
    entries: Mutex<VecDeque<(String, Value)>>,
    changed: broadcast::Sender<String>,
}

impl Default for PromptSuggestions {
    fn default() -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
            changed: broadcast::channel(64).0,
        }
    }
}

/// Stored suggestions can outlive a deleted thread, so the thread is checked before serving one.
async fn visible(engine: &Engine, thread_id: &str, suggestion: Value) -> Value {
    if suggestion.is_null() {
        return suggestion;
    }
    let thread = thread_id.to_owned();
    let live = engine
        .read(move |connection| {
            connection
                .query_row(
                    "SELECT deleted_at IS NULL FROM orchestration_v2_projection_threads
                     WHERE thread_id = ?1",
                    [&thread],
                    |row| row.get::<_, bool>(0),
                )
                .optional()
        })
        .await;
    match live {
        Ok(Some(true)) => suggestion,
        _ => Value::Null,
    }
}

impl PromptSuggestions {
    /// `prompt_suggestion.updated`.
    pub fn set(&self, thread_id: &str, run_id: &str, text: &str) {
        {
            let mut entries = super::lock(&self.entries);
            entries.retain(|(thread, _)| thread != thread_id);
            entries.push_back((thread_id.to_owned(), json!({"runId": run_id, "text": text})));
            while entries.len() > MAX_SUGGESTIONS {
                entries.pop_front();
            }
        }
        let _ = self.changed.send(thread_id.to_owned());
    }

    fn get(&self, thread_id: &str) -> Value {
        super::lock(&self.entries)
            .iter()
            .find(|(thread, _)| thread == thread_id)
            .map_or(Value::Null, |(_, suggestion)| suggestion.clone())
    }

    /// `subscribePromptSuggestion`: the thread's suggestion now, then each change.
    pub async fn subscribe(
        self: &Arc<Self>,
        engine: Arc<Engine>,
        thread_id: String,
    ) -> (Value, mpsc::UnboundedReceiver<Vec<Value>>) {
        let mut changes = self.changed.subscribe();
        let first = visible(&engine, &thread_id, self.get(&thread_id)).await;
        let (tx, rx) = mpsc::unbounded_channel();
        let store = self.clone();
        let mut last = first.clone();
        tokio::spawn(async move {
            loop {
                let change = tokio::select! {
                    change = changes.recv() => change,
                    () = tx.closed() => break,
                };
                match change {
                    Ok(changed) if changed != thread_id => continue,
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
                let next = visible(&engine, &thread_id, store.get(&thread_id)).await;
                if next == last {
                    continue;
                }
                last = next.clone();
                if tx.send(vec![next]).is_err() {
                    break;
                }
            }
        });
        (first, rx)
    }
}
