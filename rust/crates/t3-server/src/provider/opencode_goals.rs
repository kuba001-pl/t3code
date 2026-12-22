//! OpenCode 2's own goals (`updateGoal`, `readGoal`, `refreshGoal`): a turn stays open while its
//! session's goal is active, because OpenCode starts the goal's next execution by itself.

use serde_json::{Map, Value, json};

use super::lock;
use super::opencode::{INVENTORY_TIMEOUT, OcSession};
use super::opencode_adapter as adapter;
use super::opencode_graph::Graph;
use super::opencode_server::location;

/// The goal of one session as OpenCode last told it.
#[derive(Default)]
pub(super) struct Goal {
    revision: u64,
    fresh: bool,
    refreshing: bool,
    /// As the provider thread shows it; `None` until it was read.
    pub(super) shown: Option<Value>,
}

impl Goal {
    fn set(&mut self, goal: Value) {
        self.revision += 1;
        self.fresh = true;
        self.refreshing = false;
        self.shown = Some(goal);
    }

    /// Whatever was read before a reconnect no longer counts.
    pub(super) fn forget(&mut self) {
        self.revision += 1;
        self.fresh = false;
        self.refreshing = false;
    }

    /// `goalHoldsTurn`.
    fn holds_turn(&self) -> bool {
        self.refreshing
            || (self.fresh
                && self
                    .shown
                    .as_ref()
                    .is_some_and(|goal| goal["status"] == "active"))
    }
}

/// `decodeGoal`, in the shape a provider thread carries. `None` for one that makes no sense.
fn decode(goal: Option<&Value>) -> Option<Value> {
    let goal = goal?;
    if goal.is_null() {
        return Some(Value::Null);
    }
    let objective = goal["objective"].as_str().filter(|text| !text.is_empty())?;
    let status = goal["status"]
        .as_str()
        .filter(|status| matches!(*status, "active" | "paused" | "complete"))?;
    let rounds = goal["rounds"].as_u64()?;
    let mut shown = Map::new();
    shown.insert("objective".into(), json!(objective));
    shown.insert("status".into(), json!(status));
    shown.insert("checks".into(), json!(rounds));
    if let Some(reason) = goal.get("reason") {
        shown.insert("lastCheck".into(), json!(reason.as_str()?));
    }
    Some(Value::Object(shown))
}

impl OcSession {
    pub(super) fn supports_goals(&self) -> bool {
        adapter::has_native_goals(&self.conn().version)
    }

    /// `readGoal`: `false` when a newer change overtook the answer.
    pub(super) async fn read_goal(&self, session_id: &str) -> Result<bool, String> {
        let Some(state) = self.thread(session_id) else {
            return Ok(false);
        };
        let (revision, directory) = {
            let state = lock(&state);
            (state.goal.revision, state.directory.clone())
        };
        let answer = self
            .conn()
            .call(
                reqwest::Method::POST,
                "/api/rpc/opencode.goal/get",
                &location(&directory),
                Some(&json!({"input": {"sessionID": session_id}})),
            )
            .await
            .map_err(|error| error.message())?;
        let goal = decode(answer.get("output"))
            .ok_or_else(|| "OpenCode sent a goal T3 Code cannot read.".to_owned())?;
        let mut graph = self.graph.lock().await;
        if lock(&state).goal.revision != revision {
            return Ok(false);
        }
        lock(&state).goal.set(goal.clone());
        graph.show_goal(session_id, goal);
        if let Some(providers) = self.providers.upgrade() {
            graph.flush(&providers).await;
        }
        Ok(true)
    }

    /// The goal of every thread, read again on a new connection.
    pub(super) async fn read_goals(&self) {
        let sessions = self.thread_ids();
        let reads = async {
            for session_id in &sessions {
                if let Err(error) = self.read_goal(session_id).await {
                    eprintln!("opencode: could not read a goal: {error}");
                }
            }
        };
        if tokio::time::timeout(INVENTORY_TIMEOUT, reads)
            .await
            .is_err()
        {
            eprintln!("opencode: reading the goals took too long");
        }
    }

    pub(super) fn goal_holds_turn(&self, session_id: &str) -> bool {
        self.supports_goals()
            && self
                .thread(session_id)
                .is_some_and(|state| lock(&state).goal.holds_turn())
    }

    /// `refreshGoal`: holds the turn until the goal is read again; a failed read lets it end.
    fn refresh_goal(&self, session_id: &str) {
        let (Some(session), Some(state)) = (self.me.upgrade(), self.thread(session_id)) else {
            return;
        };
        let revision = {
            let mut state = lock(&state);
            state.goal.forget();
            state.goal.refreshing = true;
            state.goal.revision
        };
        let session_id = session_id.to_owned();
        tokio::spawn(async move {
            let read = tokio::time::timeout(INVENTORY_TIMEOUT, session.read_goal(&session_id));
            let applied = match read.await {
                Ok(Ok(applied)) => applied,
                Ok(Err(error)) => {
                    eprintln!("opencode: could not refresh the goal: {error}");
                    false
                }
                Err(_) => {
                    eprintln!("opencode: refreshing the goal took too long");
                    false
                }
            };
            let mut graph = session.graph.lock().await;
            {
                let mut state = lock(&state);
                if state.goal.revision == revision {
                    state.goal.refreshing = false;
                } else if !applied {
                    // A newer change or a reconnect's read settles the turn now.
                    return;
                }
            }
            Box::pin(graph.end_if_settled(&session, &session_id)).await;
            if let Some(providers) = session.providers.upgrade() {
                graph.flush(&providers).await;
            }
        });
    }
}

impl Graph {
    /// `rpc.opencode.goal.changed`.
    pub(super) async fn on_goal(&mut self, session: &OcSession, session_id: &str, data: &Value) {
        if !session.supports_goals() {
            return;
        }
        let Some(goal) = decode(data.get("goal")) else {
            eprintln!("opencode: could not read a goal update; reading the goal again");
            session.refresh_goal(session_id);
            return;
        };
        if let Some(state) = session.thread(session_id) {
            lock(&state).goal.set(goal.clone());
        }
        self.show_goal(session_id, goal);
        self.end_if_settled(session, session_id).await;
    }

    /// Whether an execution's end waits for the goal. OpenCode can pause a goal without telling
    /// this server, such as after another process's restart, so an active one is read again.
    pub(super) fn waits_for_goal(session: &OcSession, session_id: &str) -> bool {
        if !session.goal_holds_turn(session_id) {
            return false;
        }
        let refreshing = session
            .thread(session_id)
            .is_some_and(|state| lock(&state).goal.refreshing);
        if !refreshing {
            session.refresh_goal(session_id);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_known_active_goal_holds_a_turn() {
        let mut goal = Goal::default();
        assert!(!goal.holds_turn());
        let active = decode(Some(
            &json!({"objective": "ship", "status": "active", "rounds": 2, "reason": "not yet"}),
        ));
        assert_eq!(
            active,
            Some(
                json!({"objective": "ship", "status": "active", "checks": 2, "lastCheck": "not yet"})
            )
        );
        goal.set(active.unwrap_or_default());
        assert!(goal.holds_turn());
        goal.forget();
        assert!(!goal.holds_turn());
        goal.set(Value::Null);
        assert!(!goal.holds_turn());
        assert_eq!(decode(None), None);
        assert_eq!(
            decode(Some(
                &json!({"objective": "", "status": "active", "rounds": 0})
            )),
            None
        );
    }
}
