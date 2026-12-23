//! `SessionControl` (`apps/server/src/preview/SessionControl.ts`): who may act on a tab, one
//! action after another.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use futures_util::FutureExt as _;
use futures_util::future::{BoxFuture, Shared, join_all};
use serde_json::Value;
use tokio::sync::oneshot;

use super::failure::{Failure, Result, interrupted};
use super::lock;

/// Something under way that several can wait for.
pub type Turn<T = ()> = Shared<BoxFuture<'static, T>>;

/// Runs `work` whether or not anyone waits for it.
pub fn start<T: Clone + Send + Sync + 'static>(
    work: impl Future<Output = T> + Send + 'static,
    lost: T,
) -> Turn<T> {
    let (done, ended) = oneshot::channel();
    tokio::spawn(async move {
        let _ = done.send(work.await);
    });
    async move { ended.await.unwrap_or(lost) }.boxed().shared()
}

/// Work done strictly in the order it was given.
pub struct Chain(Mutex<Turn>);

impl Default for Chain {
    fn default() -> Self {
        Self(Mutex::new(std::future::ready(()).boxed().shared()))
    }
}

impl Chain {
    pub fn push(&self, work: impl Future<Output = ()> + Send + 'static) -> Turn {
        let mut last = lock(&self.0);
        let before = last.clone();
        *last = start(
            async move {
                before.await;
                work.await;
            },
            (),
        );
        last.clone()
    }
}

struct Waiting {
    viewer: String,
    key: String,
    /// Gone once the work has begun.
    input: Arc<Mutex<Option<Value>>>,
    result: Turn<Result<()>>,
}

struct State {
    tail: Turn,
    pending: Turn,
    handoff: Vec<Turn>,
    latest: Option<Waiting>,
    owner: Option<String>,
    generation: u64,
    closed: bool,
}

struct Inner {
    agent: Option<String>,
    changed: Box<dyn Fn() + Send + Sync>,
    state: Mutex<State>,
}

/// Reserves control at once, but lets running work end before the new owner acts.
#[derive(Clone)]
pub struct SessionControl(Arc<Inner>);

fn closed() -> Failure {
    interrupted("This browser tab is closed.", "closed")
}

fn denied(message: &str) -> Failure {
    interrupted(message, "interrupted")
}

fn no_longer_allowed() -> Failure {
    denied("Browser control changed. Refresh the snapshot before trying again.")
}

impl State {
    fn give(&mut self, owner: Option<&str>) {
        self.latest = None;
        self.owner = owner.map(str::to_owned);
        self.generation += 1;
    }
}

type Allowed = Box<dyn Fn(&State) -> bool + Send>;

impl SessionControl {
    /// `changed` runs whenever control passes to someone else.
    pub fn new(agent: Option<String>, changed: impl Fn() + Send + Sync + 'static) -> Self {
        let done = || std::future::ready(()).boxed().shared();
        Self(Arc::new(Inner {
            agent,
            changed: Box::new(changed),
            state: Mutex::new(State {
                tail: done(),
                pending: done(),
                handoff: Vec::new(),
                latest: None,
                owner: None,
                generation: 0,
                closed: false,
            }),
        }))
    }

    pub fn agent_id(&self) -> Option<&str> {
        self.0.agent.as_deref()
    }

    pub fn controller(&self) -> Option<String> {
        lock(&self.0.state).owner.clone()
    }

    pub fn is_controlled_by(&self, viewer: &str) -> bool {
        lock(&self.0.state).owner.as_deref() == Some(viewer)
    }

    pub fn generation(&self) -> u64 {
        lock(&self.0.state).generation
    }

    fn enqueue<A: Send + 'static>(
        &self,
        state: &mut State,
        run: impl Future<Output = Result<A>> + Send + 'static,
    ) -> impl Future<Output = Result<A>> + Send + use<A> {
        state.latest = None;
        let (ended, end) = oneshot::channel::<()>();
        let (answer, answered) = oneshot::channel();
        let after = end.map(drop).boxed().shared();
        let before = std::mem::replace(&mut state.tail, after);
        let inner = self.0.clone();
        tokio::spawn(async move {
            before.await;
            let result = run.await;
            let pending = lock(&inner.state).pending.clone();
            let _ = answer.send(result);
            pending.await;
            drop(ended);
        });
        async move { answered.await.unwrap_or_else(|_| Err(closed())) }
    }

    /// An action can answer before its navigation arrives, while later actions still wait for it.
    pub fn track(&self, work: Turn) {
        let mut state = lock(&self.0.state);
        let before = state.pending.clone();
        state.pending = async move {
            before.await;
            work.await;
        }
        .boxed()
        .shared();
    }

    /// Viewer input stays responsive, but whoever takes control next waits for its navigations.
    pub fn track_until_handoff(&self, work: Turn) {
        let mut state = lock(&self.0.state);
        state.handoff.retain(|work| work.peek().is_none());
        state.handoff.push(work);
    }

    fn act<A: Send + 'static>(
        &self,
        allowed: Allowed,
        deadline: Option<Instant>,
        run: impl Future<Output = Result<A>> + Send + 'static,
    ) -> Result<impl Future<Output = Result<A>> + Send + use<A>> {
        let mut state = lock(&self.0.state);
        if state.closed {
            return Err(closed());
        }
        if !allowed(&state) {
            return Err(denied("You do not control this browser tab."));
        }
        let generation = state.generation;
        let inner = self.0.clone();
        Ok(self.enqueue(&mut state, async move {
            {
                let state = lock(&inner.state);
                if state.closed {
                    return Err(closed());
                }
                if generation != state.generation || !allowed(&state) {
                    return Err(no_longer_allowed());
                }
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(Failure::Browser(crate::browser::Error::new(
                    crate::browser::Kind::Timeout,
                    "This browser request expired before it could start.",
                )));
            }
            run.await
        }))
    }

    pub fn agent_may_act(&self, agent: &str) -> bool {
        self.0.agent.as_deref().is_none_or(|own| own == agent)
    }

    pub fn agent_can_act_now(&self, agent: &str) -> bool {
        self.agent_may_act(agent) && self.controller().is_none()
    }

    pub async fn agent<A: Send + 'static>(
        &self,
        agent: &str,
        deadline: Option<Instant>,
        run: impl Future<Output = Result<A>> + Send + 'static,
    ) -> Result<A> {
        if !self.agent_may_act(agent) {
            return Err(interrupted(
                "This tab belongs to another agent.",
                "agentMismatch",
            ));
        }
        if self.controller().is_some() {
            return Err(interrupted("A human controls this tab.", "humanControl"));
        }
        self.act(Box::new(|state| state.owner.is_none()), deadline, run)?
            .await
    }

    /// Fails once the tab is closed. Reading needs neither control nor a turn, so an agent can
    /// look on without delaying a person.
    pub fn assert_open(&self) -> Result<()> {
        if lock(&self.0.state).closed {
            return Err(closed());
        }
        Ok(())
    }

    pub async fn system(
        &self,
        run: impl Future<Output = Result<()>> + Send + 'static,
    ) -> Result<()> {
        let turn = {
            let mut state = lock(&self.0.state);
            if state.closed {
                return Err(closed());
            }
            let inner = self.0.clone();
            self.enqueue(&mut state, async move {
                if lock(&inner.state).closed {
                    return Err(closed());
                }
                run.await
            })
        };
        turn.await
    }

    /// Reserves the turn when called, not when awaited.
    pub fn human<A: Send + 'static>(
        &self,
        viewer: &str,
        run: impl Future<Output = Result<A>> + Send + 'static,
    ) -> impl Future<Output = Result<A>> + Send + use<A> {
        let viewer = viewer.to_owned();
        let turn = self.act(
            Box::new(move |state| state.owner.as_deref() == Some(&viewer)),
            None,
            run,
        );
        async move { turn?.await }
    }

    /// Joins work of the same kind that is next in line; the running action and what lies between
    /// keep their order.
    pub fn human_latest<F: Future<Output = Result<()>> + Send + 'static>(
        &self,
        viewer: &str,
        key: String,
        input: Value,
        merge: impl FnOnce(&Value, Value) -> Value,
        run: impl FnOnce(Value) -> F + Send + 'static,
    ) -> Turn<Result<()>> {
        {
            let state = lock(&self.0.state);
            let next = state.latest.as_ref().filter(|latest| {
                !state.closed
                    && state.owner.as_deref() == Some(viewer)
                    && latest.viewer == viewer
                    && latest.key == key
            });
            if let Some(next) = next {
                let mut waiting = lock(&next.input);
                if let Some(before) = waiting.take() {
                    *waiting = Some(merge(&before, input));
                    return next.result.clone();
                }
            }
        }
        self.queue_latest(viewer, key, input, run)
    }

    fn queue_latest<F: Future<Output = Result<()>> + Send + 'static>(
        &self,
        viewer: &str,
        key: String,
        input: Value,
        run: impl FnOnce(Value) -> F + Send + 'static,
    ) -> Turn<Result<()>> {
        let input = Arc::new(Mutex::new(Some(input)));
        let waiting = input.clone();
        let turn = self.human(viewer, async move {
            let input = lock(&waiting).take();
            match input {
                Some(input) => run(input).await,
                None => Ok(()),
            }
        });
        let result = turn.boxed().shared();
        let mut state = lock(&self.0.state);
        if !state.closed && state.owner.as_deref() == Some(viewer) {
            state.latest = Some(Waiting {
                viewer: viewer.to_owned(),
                key,
                input,
                result: result.clone(),
            });
        }
        result
    }

    /// Makes `viewer` the owner; the answer comes once earlier work is done.
    pub fn take(&self, viewer: &str) -> impl Future<Output = Result<()>> + Send + use<> {
        let refused = {
            let mut state = lock(&self.0.state);
            if state.closed {
                Some(closed())
            } else if state.owner.as_deref().is_some_and(|owner| owner != viewer) {
                Some(denied("Another viewer controls this browser tab."))
            } else {
                if state.owner.is_none() {
                    state.give(Some(viewer));
                    drop(state);
                    (self.0.changed)();
                }
                None
            }
        };
        let turn = refused
            .is_none()
            .then(|| self.human(viewer, async { Ok(()) }));
        async move {
            match (refused, turn) {
                (Some(refused), _) => Err(refused),
                (None, Some(turn)) => turn.await,
                (None, None) => Ok(()),
            }
        }
    }

    pub fn release(
        &self,
        viewer: &str,
        after: impl Future<Output = ()> + Send + 'static,
    ) -> impl Future<Output = Result<()>> + Send + use<> {
        let turn = {
            let mut state = lock(&self.0.state);
            if state.closed {
                Err(closed())
            } else if state.owner.as_deref() != Some(viewer) {
                Err(denied(
                    "Only the controlling viewer can release this browser tab.",
                ))
            } else {
                state.give(None);
                let inner = self.0.clone();
                Ok(self.enqueue(&mut state, async move {
                    let handoff = std::mem::take(&mut lock(&inner.state).handoff);
                    join_all(handoff).await;
                    after.await;
                    Ok(())
                }))
            }
        };
        if turn.is_ok() {
            (self.0.changed)();
        }
        async move { turn?.await }
    }

    /// Ends all control. Work under way still finishes.
    pub fn close(&self) {
        {
            let mut state = lock(&self.0.state);
            if state.closed {
                return;
            }
            state.closed = true;
            state.give(None);
        }
        (self.0.changed)();
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use tokio::sync::Notify;

    use super::*;

    fn log() -> (Arc<Mutex<Vec<String>>>, impl Fn(&str) + Clone + Send) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        (seen, move |what: &str| lock(&log).push(what.to_owned()))
    }

    #[tokio::test]
    async fn a_takeover_refuses_queued_agent_work_and_waits_for_the_running_one() {
        let control = SessionControl::new(Some("agent".into()), || {});
        let (seen, note) = log();
        let go = Arc::new(Notify::new());
        let (running, gate) = (control.clone(), go.clone());
        let first = {
            let note = note.clone();
            tokio::spawn(async move {
                running
                    .agent("agent", None, async move {
                        gate.notified().await;
                        note("agent done");
                        Ok(())
                    })
                    .await
            })
        };
        let queued = control.clone();
        let second =
            tokio::spawn(async move { queued.agent("agent", None, async { Ok(()) }).await });
        tokio::task::yield_now().await;
        let taken = control.take("viewer");
        assert_eq!(
            control.agent("agent", None, async { Ok(()) }).await,
            Err(interrupted("A human controls this tab.", "humanControl"))
        );
        go.notify_one();
        taken.await.unwrap();
        note("taken");
        assert_eq!(first.await.unwrap(), Ok(()));
        assert_eq!(second.await.unwrap(), Err(no_longer_allowed()));
        assert_eq!(*lock(&seen), ["agent done", "taken"]);
        assert!(control.take("other").await.is_err());
    }

    #[tokio::test]
    async fn waiting_scrolls_join_and_later_input_keeps_its_place() {
        let control = SessionControl::new(None, || {});
        control.take("viewer").await.unwrap();
        let (seen, note) = log();
        let go = Arc::new(Notify::new());
        let gate = go.clone();
        let _running = tokio::spawn(control.human("viewer", async move {
            gate.notified().await;
            Ok(())
        }));
        let scroll = |by: i64| {
            let note = note.clone();
            control.human_latest(
                "viewer",
                "wheel".into(),
                json!(by),
                |before, next| json!(before.as_i64().unwrap() + next.as_i64().unwrap()),
                move |by| async move {
                    note(&format!("scroll {by}"));
                    Ok(())
                },
            )
        };
        scroll(1);
        scroll(2);
        let note_click = note.clone();
        let click = control.human("viewer", async move {
            note_click("click");
            Ok(())
        });
        let last = scroll(4);
        go.notify_one();
        click.await.unwrap();
        last.await.unwrap();
        assert_eq!(*lock(&seen), ["scroll 3", "click", "scroll 4"]);
    }

    #[tokio::test]
    async fn a_released_tab_waits_for_the_viewers_navigations() {
        let control = SessionControl::new(None, || {});
        control.take("viewer").await.unwrap();
        let (seen, note) = log();
        let go = Arc::new(Notify::new());
        let (gate, noted) = (go.clone(), note.clone());
        control.track_until_handoff(start(
            async move {
                gate.notified().await;
                noted("navigated");
            },
            (),
        ));
        let note_after = note.clone();
        let released = control.release("viewer", async move { note_after("drained") });
        assert!(control.agent_can_act_now("any"));
        let acting = control.agent("any", None, async move {
            note("agent");
            Ok(())
        });
        go.notify_one();
        let (released, acted) = tokio::join!(released, acting);
        released.unwrap();
        acted.unwrap();
        assert_eq!(*lock(&seen), ["navigated", "drained", "agent"]);
    }
}
