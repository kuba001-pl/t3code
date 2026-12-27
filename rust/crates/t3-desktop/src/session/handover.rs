//! Which model the next message goes to, and whether another provider then takes the thread over.

use gpui_kit::App;
use serde_json::Value;
use t3_client::store::ThreadDetail;
use t3_client::t3_protocol::common::{ModelSelection, RunStatus};
use t3_client::t3_protocol::config::ServerProvider;

use super::{Selection, Session};

/// `HandoffEndpoints` of a hand-off that has not happened yet.
#[derive(Debug, Clone, PartialEq)]
pub struct Handover {
    pub from: ModelSelection,
    pub to: ModelSelection,
}

/// `resolvePendingHandoff`: what ran last, when a message to `to` starts another provider's
/// conversation.
pub fn hands_over(
    detail: &ThreadDetail,
    to: &str,
    providers: &[ServerProvider],
) -> Option<ModelSelection> {
    let fact = |run: &t3_client::t3_protocol::thread::Run, name: &str| {
        run.extra
            .get(name)
            .is_some_and(|value| !matches!(value, Value::Null | Value::Bool(false)))
    };
    let mut runs = (detail.runs.iter().rev()).filter(|run| run.status != RunStatus::RolledBack);
    let started = runs.find(|run| {
        run.started_at.is_some()
            || run.status == RunStatus::Starting && fact(run, "contextHandoffId")
    });
    let from = &started?.model_selection;
    let find = |instance: &str| providers.iter().find(|one| one.instance_id == instance);
    let group = |provider: &ServerProvider| {
        let continuation = provider.extra.get("continuation")?;
        Some(continuation["groupKey"].as_str()?.to_owned())
    };
    let (source, target) = (find(&from.instance_id), find(to));
    let continues = source.zip(target).is_some_and(|(source, target)| {
        source.driver == target.driver && group(source).is_some() && group(source) == group(target)
    });
    (from.instance_id != to && !continues).then(|| from.clone())
}

impl Session {
    /// The model the next send uses: the user's pick, else the open thread's, else the first
    /// usable provider's default. A provider that is on stays chosen while it cannot run.
    pub fn next_model(&self, cx: &App) -> Option<ModelSelection> {
        let selectable = |model: &&ModelSelection| {
            self.providers.is_empty()
                || self.project_providers(cx).any(|provider| {
                    provider.instance_id == model.instance_id
                        && provider.availability.as_deref() != Some("unavailable")
                })
        };
        let picked = self.picks(cx).and_then(|picks| picks.model.as_ref());
        let detail = self.thread.read(cx).detail.as_ref();
        let of_thread = detail
            .filter(|_| matches!(self.selection, Selection::Thread(_)))
            .map(|detail| &detail.thread.model_selection);
        picked
            .filter(selectable)
            .or_else(|| of_thread.filter(selectable))
            .cloned()
            .or_else(|| self.automatic_model(self.current_project(cx).as_ref()))
    }

    /// What the timeline ends with while the next message would hand the thread over.
    pub fn handover(&self, cx: &App) -> Option<Handover> {
        let Selection::Thread(thread) = &self.selection else {
            return None;
        };
        let detail = self.thread.read(cx).detail.as_ref()?;
        if detail.rows.is_empty() || self.fresh.contains(thread) {
            return None;
        }
        // A fresh session that is about to start takes nothing over either.
        let latest = (detail.runs.iter().rev()).find(|run| run.status != RunStatus::RolledBack);
        let starts_fresh = latest.is_some_and(|run| {
            run.extra
                .get("freshContext")
                .is_some_and(|fresh| *fresh == true)
                && run.started_at.is_none()
                && matches!(
                    run.status,
                    RunStatus::Preparing | RunStatus::Queued | RunStatus::Starting
                )
        });
        if starts_fresh {
            return None;
        }
        let to = self.next_model(cx)?;
        let from = hands_over(detail, &to.instance_id, &self.providers)?;
        Some(Handover { from, to })
    }
}
