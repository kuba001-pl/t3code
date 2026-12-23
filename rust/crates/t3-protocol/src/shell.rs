//! `orchestration.subscribeShell`: the projects + threads list (`C/orchestrationV2.ts:2633-3000`,
//! `C/orchestrationProject.ts`).
//!
//! This crate never opts into `compactShell` / `compactIds`, so rows arrive in the plain form.

use serde::{Deserialize, Serialize};

use crate::common::{
    Actor, CreationSource, InteractionMode, IsoDateTime, ModelSelection, ProjectId,
    ProviderInstanceId, RunId, RuntimeMode, RuntimeRequestId, ThreadId,
};
use crate::serde_util::{Extra, nullable};

/// `OrchestrationV2SubscribeShellInput` (`C/orchestrationV2.ts:4723-4752`). Every key is an
/// opt-in; absent means off.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeShellInput {
    /// Resume from a held cursor; the server replays or sends a fresh snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sequence: Option<u64>,
    /// Ask for `{kind:"synchronized"}` after the snapshot or replay. Current clients always send it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_completion_marker: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OrchestrationV2ShellStreamItem`, discriminated by `kind`. Closed: an unknown kind fails.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum ShellStreamItem {
    /// The snapshot or replay has been delivered. `throughSequence` only after a resume replay.
    #[serde(rename = "synchronized", rename_all = "camelCase")]
    Synchronized {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        through_sequence: Option<u64>,
    },
    /// The server cannot replay a `httpSnapshotFallback` resume; the stream then ends.
    #[serde(rename = "snapshot-required")]
    SnapshotRequired,
    /// Advances the cursor without row changes (`acceptShellDeltas` only).
    #[serde(rename = "cursor")]
    Cursor { sequence: u64 },
    /// Authoritative (replaces every row and the cursor) unless `resolvedRepositoryIdentityRoots`
    /// is present, which makes it a metadata-only enrichment of those roots.
    #[serde(rename = "snapshot", rename_all = "camelCase")]
    Snapshot {
        snapshot: ShellSnapshot,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_repository_identity_roots: Option<Vec<String>>,
        #[serde(flatten)]
        extra: Extra,
    },
    #[serde(rename = "project.updated")]
    ProjectUpdated {
        sequence: u64,
        project: Box<ProjectShell>,
        #[serde(flatten)]
        extra: Extra,
    },
    #[serde(rename = "project.removed", rename_all = "camelCase")]
    ProjectRemoved {
        sequence: u64,
        project_id: ProjectId,
    },
    /// Full row upsert. `location: "archive"` means remove it from the shell.
    #[serde(rename = "thread.updated")]
    ThreadUpdated {
        sequence: u64,
        location: ShellLocation,
        thread: Box<ThreadShell>,
        #[serde(flatten)]
        extra: Extra,
    },
    /// Sparse patch (`acceptShellDeltas` only): each present key replaces that field.
    #[serde(rename = "thread.patched", rename_all = "camelCase")]
    ThreadPatched {
        sequence: u64,
        location: ShellLocation,
        thread_id: ThreadId,
        patch: Extra,
    },
    /// Also sent when a thread is archived.
    #[serde(rename = "thread.removed", rename_all = "camelCase")]
    ThreadRemoved {
        sequence: u64,
        location: ShellLocation,
        thread_id: ThreadId,
    },
}

impl ShellStreamItem {
    /// The cursor a delta advances to. Deltas at or below the held cursor are dropped.
    pub fn sequence(&self) -> Option<u64> {
        match self {
            Self::Cursor { sequence }
            | Self::ProjectUpdated { sequence, .. }
            | Self::ProjectRemoved { sequence, .. }
            | Self::ThreadUpdated { sequence, .. }
            | Self::ThreadPatched { sequence, .. }
            | Self::ThreadRemoved { sequence, .. } => Some(*sequence),
            Self::Snapshot { snapshot, .. } => Some(snapshot.snapshot_sequence),
            Self::Synchronized { through_sequence } => *through_sequence,
            Self::SnapshotRequired => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellLocation {
    Active,
    Archive,
}

/// `OrchestrationV2ShellSnapshot` (`C/orchestrationV2.ts:2875-2887`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellSnapshot {
    pub schema_version: u32,
    pub snapshot_sequence: u64,
    pub threads: Vec<ThreadShell>,
    /// Always `[]` in shell snapshots; archived rows come from `getArchivedShellSnapshot`.
    pub archived_threads: Vec<ThreadShell>,
    pub projects: Vec<ProjectShell>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OrchestrationProjectShell` (`C/orchestrationProject.ts:8-30`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectShell {
    pub id: ProjectId,
    pub title: String,
    /// Absolute path on the server.
    pub workspace_root: String,
    pub default_model_selection: Option<ModelSelection>,
    pub created_at: IsoDateTime,
    pub updated_at: IsoDateTime,
    #[serde(skip)]
    pub server: ServerKey,
    #[serde(flatten)]
    pub extra: Extra,
}

/// Which of a client's servers a row came from. The client sets it; it is never on the wire.
pub type ServerKey = u32;

/// `"idle"` or a run status (`C/orchestrationV2.ts:2606-2609`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadStatus {
    Idle,
    Preparing,
    Queued,
    Starting,
    Running,
    Waiting,
    Completed,
    Interrupted,
    Failed,
    Cancelled,
    RolledBack,
}

/// `OrchestrationV2ThreadShell` (`C/orchestrationV2.ts:2633-2726`). Required keys are typed;
/// the many optional ones stay in `extra` so rows round-trip exactly.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadShell {
    pub created_by: Actor,
    pub creation_source: CreationSource,
    pub id: ThreadId,
    pub project_id: ProjectId,
    /// May be empty.
    pub title: String,
    pub provider_instance_id: ProviderInstanceId,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub lineage: Lineage,
    pub latest_run_id: Option<RunId>,
    pub active_run_id: Option<RunId>,
    /// `preparing | starting | running | waiting`, null, or absent.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "nullable")]
    pub activity_run_status: Option<Option<String>>,
    pub status: ThreadStatus,
    /// Only the newest pending request; there is no list.
    pub pending_runtime_request: Option<PendingRuntimeRequest>,
    pub has_actionable_proposed_plan: bool,
    pub item_count: u64,
    pub visible_item_count: u64,
    pub created_at: IsoDateTime,
    pub updated_at: IsoDateTime,
    pub archived_at: Option<IsoDateTime>,
    /// `settled | active`.
    pub settled_override: Option<String>,
    pub settled_at: Option<IsoDateTime>,
    pub deleted_at: Option<IsoDateTime>,
    #[serde(skip)]
    pub server: ServerKey,
    #[serde(flatten)]
    pub extra: Extra,
}

impl ThreadShell {
    /// Shown in the sidebar: not a subagent, side chat or workflow step (`C/orchestrationV2.ts:256-260`).
    pub fn is_listed(&self) -> bool {
        self.lineage.relationship_to_parent.as_deref() != Some("subagent")
            && !self.lineage.flag("sideChat")
            && !self.lineage.flag("workflowStep")
    }

    /// `sideThreadKindOf(thread) === "side-chat"`.
    pub fn is_side_chat(&self) -> bool {
        self.lineage.flag("sideChat") && self.lineage.parent_thread_id.is_some()
    }
}

/// `OrchestrationV2ThreadLineage` (`C/orchestrationV2.ts:243-250`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Lineage {
    pub parent_thread_id: Option<ThreadId>,
    /// `fork | subagent`.
    pub relationship_to_parent: Option<String>,
    pub root_thread_id: ThreadId,
    #[serde(flatten)]
    pub extra: Extra,
}

impl Lineage {
    fn flag(&self, name: &str) -> bool {
        self.extra
            .get(name)
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    }
}

/// `C/orchestrationV2.ts:2612-2620`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRuntimeRequest {
    pub id: RuntimeRequestId,
    /// `command | file-read | file-change | mcp-elicitation | permission | dynamic_tool_call |
    /// user_input | auth_refresh`.
    pub kind: String,
    pub created_at: IsoDateTime,
    #[serde(flatten)]
    pub extra: Extra,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_marker_and_deltas() {
        let marker: ShellStreamItem =
            serde_json::from_value(json!({"kind":"synchronized"})).unwrap();
        assert_eq!(
            marker,
            ShellStreamItem::Synchronized {
                through_sequence: None
            }
        );
        let removed: ShellStreamItem = serde_json::from_value(
            json!({"kind":"thread.removed","sequence":9,"location":"active","threadId":"t"}),
        )
        .unwrap();
        assert_eq!(removed.sequence(), Some(9));
        assert!(serde_json::from_value::<ShellStreamItem>(json!({"kind":"mystery"})).is_err());
    }
}
