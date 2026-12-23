//! What the server withholds from the timeline, fetched while its entry is open: the output of
//! commands and tools, and long thoughts (`useTurnItemDetail`, `commandOutput.ts`).

use std::collections::HashMap;

use gpui_kit::{Context, SharedString, Task};
use serde::Deserialize;
use serde_json::json;
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{ThreadId, TurnItemId};
use t3_client::t3_protocol::methods::GET_TURN_ITEM;
use t3_client::t3_protocol::terminal_output::{
    TERMINAL_OUTPUT_TAIL_CHARS, TerminalOutputScreenState, format_terminal_output,
};
use t3_client::t3_protocol::thread::TurnItem;
use t3_client::{Client, StreamEvent};

use super::{body, is_reasoning, kind};
use crate::bridge::{self, Pump};
use crate::session::ThreadModel;
use crate::timeline::Row;

const SUBSCRIBE_OUTPUT: &str = "orchestration.subscribeCommandOutput";

pub enum Fetched {
    Loading,
    Item(Box<TurnItem>),
    /// The server no longer has it.
    Gone,
    Failed(SharedString),
    Output(Output),
}

/// A command's output as it comes in.
#[derive(Default)]
pub struct Output {
    screen: TerminalOutputScreenState,
    cut: bool,
    pub text: SharedString,
    pub truncated: bool,
    pub running: bool,
}

#[derive(Deserialize)]
struct Frame {
    kind: String,
    text: String,
    truncated: bool,
    running: bool,
}

impl Output {
    fn apply(&mut self, frame: &Frame) {
        if frame.kind == "replace" {
            *self = Self::default();
        }
        self.cut |= frame.truncated;
        self.running = frame.running;
        self.screen.push(&frame.text, TERMINAL_OUTPUT_TAIL_CHARS);
    }

    fn draw(&mut self) {
        let (text, truncated) = format_terminal_output(&self.screen, TERMINAL_OUTPUT_TAIL_CHARS);
        self.text = text.into();
        self.truncated = self.cut || truncated;
    }
}

struct Loaded {
    revision: String,
    state: Fetched,
    _work: Task<()>,
    _pump: Option<Pump>,
}

/// An open entry whose detail is with the server.
struct Wanted {
    item: TurnItemId,
    source: (ThreadId, TurnItemId),
    revision: String,
    streamed: bool,
}

#[derive(Default)]
pub struct Details {
    /// The machine streams command output (`commandOutputStreaming`).
    pub streams_output: bool,
    loaded: HashMap<TurnItemId, Loaded>,
    /// How tall the open entries of scrolling groups are.
    pub heights: HashMap<TurnItemId, f32>,
}

impl Details {
    pub fn get(&self, item: &str) -> Option<&Fetched> {
        self.loaded.get(item).map(|loaded| &loaded.state)
    }

    pub fn clear(&mut self) {
        self.loaded.clear();
        self.heights.clear();
    }

    fn wanted(&self, detail: &ThreadDetail, rows: &[Row]) -> Vec<Wanted> {
        let mut open: Vec<usize> = Vec::new();
        for row in rows {
            match row {
                Row::Entry {
                    item, open: true, ..
                } => open.push(*item),
                Row::Group { group, .. }
                | Row::Live { group, .. }
                | Row::Thinking {
                    group: Some(group), ..
                } if group.open => {
                    let thoughts = |at: &usize| is_reasoning(&detail.rows[*at].item);
                    if group.entries.iter().all(thoughts) {
                        open.extend(&group.entries);
                    } else {
                        open.extend(&group.opened);
                    }
                }
                _ => {}
            }
        }
        let wanted = |at: usize| {
            let row = &detail.rows[at];
            let streamed = self.streams_output && kind(&row.item) == "command_execution";
            (streamed || body::is_partial(&row.item)).then(|| Wanted {
                item: row.item.base.id.clone(),
                source: (row.source_thread_id.clone(), row.source_item_id.clone()),
                revision: body::revision(&row.item).to_owned(),
                streamed,
            })
        };
        open.into_iter().filter_map(wanted).collect()
    }

    /// Fetches what the open entries need and drops what closed ones held.
    pub fn follow(
        &mut self,
        detail: &ThreadDetail,
        rows: &[Row],
        client: Option<&Client>,
        cx: &mut Context<ThreadModel>,
    ) {
        let wanted = self.wanted(detail, rows);
        self.loaded
            .retain(|item, _| wanted.iter().any(|wanted| wanted.item == *item));
        let Some(client) = client else { return };
        for wanted in wanted {
            let held = self.loaded.get(&wanted.item);
            let is_current =
                held.is_some_and(|held| wanted.streamed || held.revision == wanted.revision);
            if is_current {
                continue;
            }
            // What is shown stays up until the newer detail is in.
            let state = self
                .loaded
                .remove(&wanted.item)
                .map(|held| held.state)
                .filter(|state| matches!(state, Fetched::Item(_)))
                .unwrap_or(Fetched::Loading);
            let (work, pump) = if wanted.streamed {
                stream(client, &wanted, cx)
            } else {
                (fetch(client, &wanted, cx), None)
            };
            self.loaded.insert(
                wanted.item,
                Loaded {
                    revision: wanted.revision,
                    state,
                    _work: work,
                    _pump: pump,
                },
            );
        }
    }

    fn state(&mut self, item: &str) -> Option<&mut Fetched> {
        self.loaded.get_mut(item).map(|loaded| &mut loaded.state)
    }
}

/// `OrchestrationV2GetTurnItemResult`.
#[derive(Deserialize)]
struct Answer {
    item: Option<TurnItem>,
}

fn fetch(client: &Client, wanted: &Wanted, cx: &Context<ThreadModel>) -> Task<()> {
    let client = client.clone();
    let input = json!({"threadId": wanted.source.0, "itemId": wanted.source.1});
    let answer = bridge::spawn(async move {
        client
            .call::<Answer>(GET_TURN_ITEM, input)
            .await
            .map(|answer| answer.item)
            .map_err(|error| error.to_string())
    });
    let item = wanted.item.clone();
    cx.spawn(async move |this, cx| {
        let answer = answer.await;
        let _ = this.update(cx, |this, cx| {
            let Some(state) = this.details.state(&item) else {
                return;
            };
            *state = match answer {
                Some(Ok(Some(item))) => Fetched::Item(Box::new(item)),
                Some(Ok(None)) => Fetched::Gone,
                Some(Err(error)) => Fetched::Failed(error.into()),
                None => return,
            };
            this.redraw_item(&item, cx);
        });
    })
}

fn stream(client: &Client, wanted: &Wanted, cx: &Context<ThreadModel>) -> (Task<()>, Option<Pump>) {
    let input = json!({"threadId": wanted.source.0, "itemId": wanted.source.1});
    let item = wanted.item.clone();
    let failed = move |this: &mut ThreadModel, item: &str, error: String| {
        // Output that is already in stays readable.
        if let Some(state @ Fetched::Loading) = this.details.state(item) {
            *state = Fetched::Failed(error.into());
        }
    };
    match client.stream::<Frame>(SUBSCRIBE_OUTPUT, input) {
        Ok(subscription) => {
            let (pump, mut batches) = bridge::pump(subscription);
            let task = cx.spawn(async move |this, cx| {
                while let Some(batch) = batches.recv().await {
                    let shown = this.update(cx, |this, cx| {
                        for event in batch {
                            match event {
                                Ok(StreamEvent::Item(frame)) => {
                                    let Some(state) = this.details.state(&item) else {
                                        return;
                                    };
                                    if !matches!(state, Fetched::Output(_)) {
                                        *state = Fetched::Output(Output::default());
                                    }
                                    if let Fetched::Output(output) = state {
                                        output.apply(&frame);
                                    }
                                }
                                Ok(StreamEvent::Resubscribed) => {}
                                Err(error) => failed(this, &item, error.to_string()),
                            }
                        }
                        if let Some(Fetched::Output(output)) = this.details.state(&item) {
                            output.draw();
                        }
                        this.redraw_item(&item, cx);
                    });
                    if shown.is_err() {
                        return;
                    }
                }
            });
            (task, Some(pump))
        }
        Err(error) => {
            let error = error.to_string();
            let task = cx.spawn(async move |this, cx| {
                let _ = this.update(cx, |this, cx| {
                    failed(this, &item, error);
                    this.redraw_item(&item, cx);
                });
            });
            (task, None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appended_output_continues_the_line_it_left_off() {
        let mut output = Output::default();
        let frame = |kind: &str, text: &str, running| Frame {
            kind: kind.into(),
            text: text.into(),
            truncated: false,
            running,
        };
        output.apply(&frame("replace", "old", true));
        output.apply(&frame("replace", "building 10%", true));
        output.apply(&frame("append", "\rbuilding 90%", true));
        output.apply(&frame("append", "\ndone\n", false));
        output.draw();
        assert_eq!(output.text, "building 90%\ndone\n");
        assert!(!output.running && !output.truncated);
    }
}
