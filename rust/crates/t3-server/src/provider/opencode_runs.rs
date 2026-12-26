//! Where the events of an OpenCode root turn go, for both generations: the run's commit queue
//! until it settles, then a queue written after the run's end for what its background work still
//! reports.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::{
    Engine, Started, Writer, checkpoint_effects, failed_start_terminal, finalize, run_settled,
    superseded,
};
use crate::orchestration::sink::Event;

enum Late {
    Events(Vec<Event>),
    Flush(oneshot::Sender<()>),
}

pub(super) struct RunOutput {
    pub started: Started,
    pub provider_turn_id: String,
    pub settled: bool,
    /// A command settled the run while its turn still ran.
    pub stop_seen: bool,
    writer: Option<Writer>,
    late: Option<mpsc::UnboundedSender<Late>>,
}

impl RunOutput {
    pub fn new(started: Started, provider_turn_id: String) -> Self {
        Self {
            started,
            provider_turn_id,
            settled: false,
            stop_seen: false,
            writer: None,
            late: None,
        }
    }

    pub fn emit(&mut self, engine: &Arc<Engine>, batch: Vec<Event>) {
        if batch.is_empty() {
            return;
        }
        if let Some(late) = &self.late {
            let _ = late.send(Late::Events(batch));
            return;
        }
        self.writer
            .get_or_insert_with(|| Writer::new(engine.clone(), &self.started))
            .emit(batch);
    }

    /// Waits until everything emitted so far is committed.
    pub async fn flush(&self) {
        if let Some(committed) = self.committed() {
            let _ = committed.await;
        }
    }

    /// Answers once everything emitted so far is committed.
    pub fn committed(&self) -> Option<oneshot::Receiver<()>> {
        let Some(late) = &self.late else {
            return self.writer.as_ref().map(Writer::committed);
        };
        let (done, committed) = oneshot::channel();
        let _ = late.send(Late::Flush(done));
        Some(committed)
    }

    /// Settles the run with the turn's `status`; `thread` is its provider thread as last published.
    pub fn settle(&mut self, engine: &Arc<Engine>, status: &str, thread: Option<Value>) {
        if let Some(thread) = thread
            && thread["id"] == self.started.provider_thread["id"]
        {
            self.started.provider_thread = thread;
        }
        self.end(engine, Some(status.to_owned()));
    }

    /// Settles the run as one the provider could not start.
    pub fn refuse(&mut self, engine: &Arc<Engine>) {
        self.end(engine, None);
    }

    fn end(&mut self, engine: &Arc<Engine>, status: Option<String>) {
        self.settled = true;
        let Some(writer) = self.writer.take() else {
            return;
        };
        let started = self.started.clone();
        let (late, events) = mpsc::unbounded_channel();
        self.late = Some(late);
        let ending = Ending {
            started,
            status,
            stop_seen: self.stop_seen,
            writer,
        };
        tokio::spawn(settle_run(engine.clone(), ending, events));
    }
}

struct Ending {
    started: Started,
    /// `None` for a turn the provider refused.
    status: Option<String>,
    stop_seen: bool,
    writer: Writer,
}

/// Settles a finished turn's run, then writes what its background work still reports.
async fn settle_run(engine: Arc<Engine>, ending: Ending, mut late: mpsc::UnboundedReceiver<Late>) {
    let Ending {
        started,
        status,
        stop_seen,
        writer,
    } = ending;
    if stop_seen
        || (status.is_none() && engine.stopping.load(Ordering::SeqCst))
        || superseded(&engine, &started).await
        || run_settled(&engine, &started.run_id).await
    {
        writer.finish(Vec::new(), Vec::new()).await;
    } else {
        let terminal = match status {
            Some(status) => finalize(&engine, &started, &status, Vec::new()).await,
            None => failed_start_terminal(&engine, &started).await,
        };
        writer.finish(terminal, checkpoint_effects(&started)).await;
    }
    let mut writer: Option<Writer> = None;
    while let Some(message) = late.recv().await {
        match message {
            Late::Events(events) => writer
                .get_or_insert_with(|| Writer::new(engine.clone(), &started))
                .emit(events),
            Late::Flush(done) => {
                if let Some(writer) = &writer {
                    writer.flush().await;
                }
                let _ = done.send(());
            }
        }
    }
    if let Some(writer) = writer {
        writer.finish(Vec::new(), Vec::new()).await;
    }
}
