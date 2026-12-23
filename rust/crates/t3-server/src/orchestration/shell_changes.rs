//! `ShellChangeLog.ts`, and the rules it shares with the live stream (`ShellStream.ts`): which
//! commits move a shell row, and which of them a client's optimistic update waits for.

use std::collections::HashSet;

use serde_json::Value;

use super::engine::Published;
use super::sink::Stored;
use super::str_field;

/// Each changed row costs what a snapshot row does; past this many a trimmed snapshot is cheaper.
const MAX_CHANGED: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Row {
    Project(String),
    Thread(String),
}

/// `ShellApplicationEvent`: a commit that a shell row is read again for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Touch {
    pub row: Row,
    pub sequence: i64,
    pub acknowledges: bool,
}

/// What the rules read of an event, from memory or from its stored row.
pub struct Seen<'a> {
    pub kind: &'a str,
    /// A turn item's `type`, or a node's `kind`.
    pub detail: Option<&'a str>,
    pub has_run: bool,
    pub creates_subagent: bool,
}

impl<'a> Seen<'a> {
    fn of(stored: &'a Stored) -> Self {
        let payload = &stored.event.payload;
        let kind = stored.event.kind;
        Self {
            kind,
            detail: match kind {
                "turn-item.updated" => str_field(payload, "type"),
                "node.updated" => str_field(payload, "kind"),
                _ => None,
            },
            has_run: payload.get("runId").is_some_and(|run| !run.is_null()),
            creates_subagent: kind == "thread.created" && creates_subagent(payload),
        }
    }

    /// `isSubagentTranscriptEvent`: updates a subagent's row skips, because whoever watches the
    /// subagent gets them from its thread subscription.
    fn is_transcript(&self) -> bool {
        match self.kind {
            "turn-item.updated" => !matches!(
                self.detail,
                Some("secret_request" | "link_request" | "user_message")
            ),
            "node.updated" => self.detail != Some("root_turn") || self.has_run,
            "provider-turn.updated" | "message.updated" => true,
            _ => false,
        }
    }

    /// `ACKNOWLEDGED_THREAD_EVENTS`: optimistic updates wait for these, even when nothing changed.
    fn acknowledges(&self) -> bool {
        matches!(
            self.kind,
            "thread.settled"
                | "thread.unsettled"
                | "thread.snoozed"
                | "thread.unsnoozed"
                | "thread.auto-settle-set"
                | "thread.pinned"
                | "thread.unpinned"
                | "thread.pin-reordered"
                | "thread.active-reordered"
                | "thread.model-selection-updated"
                | "thread.provider-switched"
        )
    }
}

fn creates_subagent(payload: &Value) -> bool {
    str_field(&payload["lineage"], "relationshipToParent") == Some("subagent")
}

/// `shouldPublishShellApplicationEvent` and `toShellApplicationEvent` for a thread's event.
pub fn thread_touch(
    thread_id: &str,
    sequence: i64,
    seen: &Seen<'_>,
    subagents: &mut HashSet<String>,
) -> Option<Touch> {
    if seen.creates_subagent {
        subagents.insert(thread_id.to_owned());
    }
    (!seen.is_transcript() || !subagents.contains(thread_id)).then(|| Touch {
        row: Row::Thread(thread_id.to_owned()),
        sequence,
        acknowledges: seen.acknowledges(),
    })
}

/// The touches of one published commit after `after`.
pub fn touches(message: &Published, after: i64, subagents: &mut HashSet<String>) -> Vec<Touch> {
    match message {
        Published::Project {
            sequence,
            project_id,
        } => (*sequence > after)
            .then(|| Touch {
                row: Row::Project(project_id.clone()),
                sequence: *sequence,
                acknowledges: false,
            })
            .into_iter()
            .collect(),
        Published::Thread { thread_id, events } => events
            .iter()
            .filter(|stored| stored.sequence > after)
            .filter_map(|stored| {
                thread_touch(thread_id, stored.sequence, &Seen::of(stored), subagents)
            })
            .collect(),
    }
}

/// `coalesceShellApplicationEvents`: each row's last touch, oldest first.
pub fn coalesce(touches: impl IntoIterator<Item = Touch>) -> Vec<Touch> {
    let mut latest: indexmap::IndexMap<Row, Touch> = indexmap::IndexMap::new();
    for mut touch in touches {
        if let Some(previous) = latest.get(&touch.row) {
            touch.acknowledges |= previous.acknowledges;
        }
        latest.insert(touch.row.clone(), touch);
    }
    let mut latest: Vec<Touch> = latest.into_values().collect();
    latest.sort_by_key(|touch| touch.sequence);
    latest
}

struct Change {
    row: Row,
    sequence: i64,
    /// The last event a subagent's row keeps; 0 when none.
    kept_for_subagent: i64,
    acknowledged: i64,
    subagent_created: i64,
}

/// The last change of the most recently changed rows. It answers a cursor only when it holds
/// every change after it: sequences leave no gaps, so a gap or an eviction moves its lower bound.
#[derive(Default)]
pub struct ChangeLog {
    /// By each row's last change, oldest first.
    changes: Vec<Change>,
    head: Option<i64>,
    covered_after: i64,
}

impl ChangeLog {
    /// Records a commit, in the order they are published.
    pub fn record(&mut self, message: &Published) {
        match message {
            Published::Project {
                sequence,
                project_id,
            } => self.push(*sequence, Row::Project(project_id.clone()), None),
            Published::Thread { thread_id, events } => {
                for stored in events {
                    let seen = Seen::of(stored);
                    self.push(stored.sequence, Row::Thread(thread_id.clone()), Some(&seen));
                }
            }
        }
    }

    fn push(&mut self, sequence: i64, row: Row, seen: Option<&Seen<'_>>) {
        match self.head {
            None => self.covered_after = sequence - 1,
            Some(head) if sequence != head + 1 => {
                self.covered_after = self.covered_after.max(sequence - 1).max(head);
                if sequence <= head {
                    return;
                }
            }
            Some(_) => {}
        }
        self.head = Some(sequence);
        let previous = self
            .changes
            .iter()
            .position(|change| change.row == row)
            .map(|index| self.changes.remove(index));
        let held = |of: fn(&Change) -> i64| previous.as_ref().map_or(0, of);
        self.changes.push(match seen {
            None => Change {
                row,
                sequence,
                kept_for_subagent: sequence,
                acknowledged: 0,
                subagent_created: 0,
            },
            Some(seen) => Change {
                row,
                sequence,
                kept_for_subagent: if seen.is_transcript() {
                    held(|change| change.kept_for_subagent)
                } else {
                    sequence
                },
                acknowledged: if seen.acknowledges() {
                    sequence
                } else {
                    held(|change| change.acknowledged)
                },
                subagent_created: if seen.creates_subagent {
                    sequence
                } else {
                    held(|change| change.subagent_created)
                },
            },
        });
        if self.changes.len() > MAX_CHANGED {
            let oldest = self.changes.remove(0);
            self.covered_after = self.covered_after.max(oldest.sequence);
        }
    }

    /// `changesAfter` and `shellReplayFromChanges`: the head, and what replaying the events after
    /// `after` would coalesce to, or `None` when the log cannot vouch for all of them.
    pub fn after(&self, after: i64, subagents: &mut HashSet<String>) -> Option<(i64, Vec<Touch>)> {
        let head = self.head?;
        if after < self.covered_after || after > head {
            return None;
        }
        let mut touches = Vec::new();
        for change in self.changes.iter().filter(|change| change.sequence > after) {
            let mut sequence = change.sequence;
            if let Row::Thread(id) = &change.row {
                if change.subagent_created > after {
                    subagents.insert(id.clone());
                }
                if subagents.contains(id) {
                    sequence = change.kept_for_subagent;
                }
            }
            if sequence > after {
                touches.push(Touch {
                    row: change.row.clone(),
                    sequence,
                    acknowledges: change.acknowledged > after,
                });
            }
        }
        touches.sort_by_key(|touch| touch.sequence);
        Some((head, touches))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::sink::Event;
    use super::*;

    fn commit(thread: &str, sequence: i64, kind: &'static str, payload: Value) -> Published {
        Published::Thread {
            thread_id: thread.into(),
            events: vec![Stored {
                sequence,
                event: Event::new(thread, kind, "2026-01-01T00:00:00.000Z", payload),
            }],
        }
    }

    fn touch(thread: &str, sequence: i64, acknowledges: bool) -> Touch {
        Touch {
            row: Row::Thread(thread.into()),
            sequence,
            acknowledges,
        }
    }

    #[test]
    fn the_log_answers_only_cursors_it_saw_everything_after() {
        let mut log = ChangeLog::default();
        assert_eq!(log.after(0, &mut HashSet::new()), None);
        log.record(&commit("a", 11, "thread.pinned", json!({})));
        log.record(&commit("a", 12, "message.updated", json!({})));
        log.record(&commit("b", 13, "message.updated", json!({})));
        assert_eq!(log.after(9, &mut HashSet::new()), None);
        assert_eq!(log.after(14, &mut HashSet::new()), None);
        assert_eq!(
            log.after(10, &mut HashSet::new()),
            Some((13, vec![touch("a", 12, true), touch("b", 13, false)]))
        );
        // Subagents skip their transcript, so only the pin is left of `a` and nothing of `b`.
        let mut subagents = HashSet::from(["a".to_owned(), "b".to_owned()]);
        assert_eq!(
            log.after(10, &mut subagents),
            Some((13, vec![touch("a", 11, true)]))
        );
        // A sequence the log never saw.
        log.record(&commit("c", 20, "message.updated", json!({})));
        assert_eq!(log.after(13, &mut HashSet::new()), None);
        assert_eq!(log.after(19, &mut HashSet::new()).unwrap().1.len(), 1);
        for sequence in 21..=70 {
            log.record(&commit(
                &format!("t{sequence}"),
                sequence,
                "message.updated",
                json!({}),
            ));
        }
        assert_eq!(log.after(19, &mut HashSet::new()), None);
        assert_eq!(log.after(20, &mut HashSet::new()).unwrap().1.len(), 50);
    }
}
