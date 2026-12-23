//! Mutations: `orchestration.dispatchCommand` and `orchestration.launchThread`
//! (`C/orchestrationV2.ts:3687-4690`).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::common::{
    Actor, ApprovalDecision, ChatAttachment, CommandId, CreationSource, InteractionMode,
    IsoDateTime, MessageId, ModelSelection, ProjectId, RunId, RuntimeMode, RuntimeRequestId,
    ThreadId,
};
use crate::serde_util::Extra;
use crate::thread::ThreadProjection;

/// The core subset of `OrchestrationV2Command`, discriminated by `type`. The server's union is
/// closed: an unknown `type` fails payload decoding before the handler runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Command {
    /// Send a user message: start a turn, steer, or queue.
    #[serde(rename = "message.dispatch")]
    MessageDispatch(MessageDispatch),
    /// Clients normally use `orchestration.launchThread` instead.
    #[serde(rename = "thread.create")]
    ThreadCreate(ThreadCreate),
    #[serde(rename = "run.interrupt", rename_all = "camelCase")]
    RunInterrupt {
        command_id: CommandId,
        thread_id: ThreadId,
        run_id: RunId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// The client stop button sends `true`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hold_queue: Option<bool>,
    },
    /// Stop without a run id; only on servers advertising `capabilities.threadStop`.
    #[serde(rename = "thread.stop", rename_all = "camelCase")]
    ThreadStop {
        command_id: CommandId,
        thread_id: ThreadId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// Answer an approval (`decision`) or a question (`answers`).
    #[serde(rename = "runtime-request.respond")]
    RuntimeRequestRespond(RuntimeRequestRespond),
    /// Dismiss a message-mode question.
    #[serde(rename = "thread.user-input.dismiss", rename_all = "camelCase")]
    ThreadUserInputDismiss {
        command_id: CommandId,
        thread_id: ThreadId,
        request_id: RuntimeRequestId,
    },
    #[serde(rename = "thread.archive", rename_all = "camelCase")]
    ThreadArchive {
        command_id: CommandId,
        thread_id: ThreadId,
    },
    /// Moves the thread's read watermark (`lastVisitedAt`), which clears its Done badge.
    #[serde(rename = "thread.visit", rename_all = "camelCase")]
    ThreadVisit {
        command_id: CommandId,
        thread_id: ThreadId,
        visited_at: IsoDateTime,
        /// The user opened the thread, as opposed to new activity on an open one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        opened: Option<bool>,
        /// At most 200 UTF-16 units.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        search_query: Option<String>,
    },
}

impl Command {
    pub fn command_id(&self) -> &str {
        match self {
            Self::MessageDispatch(c) => &c.command_id,
            Self::ThreadCreate(c) => &c.command_id,
            Self::RuntimeRequestRespond(c) => &c.command_id,
            Self::RunInterrupt { command_id, .. }
            | Self::ThreadStop { command_id, .. }
            | Self::ThreadUserInputDismiss { command_id, .. }
            | Self::ThreadArchive { command_id, .. }
            | Self::ThreadVisit { command_id, .. } => command_id,
        }
    }

    pub fn thread_id(&self) -> &str {
        match self {
            Self::MessageDispatch(c) => &c.thread_id,
            Self::ThreadCreate(c) => &c.thread_id,
            Self::RuntimeRequestRespond(c) => &c.thread_id,
            Self::RunInterrupt { thread_id, .. }
            | Self::ThreadStop { thread_id, .. }
            | Self::ThreadUserInputDismiss { thread_id, .. }
            | Self::ThreadArchive { thread_id, .. }
            | Self::ThreadVisit { thread_id, .. } => thread_id,
        }
    }
}

/// `message.dispatch` (`C/orchestrationV2.ts:4010-4058`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MessageDispatch {
    pub command_id: CommandId,
    /// Required on the wire; the server overwrites it with `user`.
    pub created_by: Actor,
    pub creation_source: CreationSource,
    pub thread_id: ThreadId,
    pub message_id: MessageId,
    pub text: String,
    /// Required, may be empty.
    pub attachments: Vec<ChatAttachment>,
    pub dispatch_mode: DispatchMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_intent: Option<DeliveryIntent>,
    /// Per-turn override; absent uses the thread's selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_selection: Option<ModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_seed: Option<String>,
    /// `OrchestrationMessageContext` and the other optional fields.
    #[serde(flatten)]
    pub extra: Extra,
}

impl MessageDispatch {
    /// What the web client sends for a plain send (`dispatchMode: "auto"`).
    pub fn new(thread_id: impl Into<ThreadId>, text: impl Into<String>) -> Self {
        Self {
            command_id: crate::common::new_id(),
            created_by: Actor::User,
            creation_source: CreationSource::Web,
            thread_id: thread_id.into(),
            message_id: crate::common::new_id(),
            text: text.into(),
            attachments: Vec::new(),
            dispatch_mode: DispatchMode::StartImmediately,
            delivery_intent: Some(DeliveryIntent::Auto),
            model_selection: None,
            title_seed: None,
            extra: Extra::new(),
        }
    }
}

/// `C/orchestrationV2.ts:4048-4057`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DispatchMode {
    DeferStart {
        #[serde(
            rename = "workspaceStrategy",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        workspace_strategy: Option<WorkspaceStrategy>,
    },
    SteerActive {
        #[serde(rename = "targetRunId")]
        target_run_id: RunId,
    },
    RestartActive {
        #[serde(rename = "targetRunId")]
        target_run_id: RunId,
    },
    QueueAfterActive,
    StartImmediately,
}

/// The server resolves steering from this; clients never send `steer_active` themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeliveryIntent {
    Auto,
    Steer,
    Restart,
}

/// `OrchestrationV2ThreadLaunchWorkspaceStrategy` (`C/orchestrationV2.ts:880-903`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkspaceStrategy {
    /// Run in the project folder.
    Root {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    ExistingWorktree {
        worktree_path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    Worktree {
        base_ref: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(flatten)]
        extra: Extra,
    },
}

/// `thread.create` (`C/orchestrationV2.ts:3699-3746`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadCreate {
    pub command_id: CommandId,
    pub created_by: Actor,
    pub creation_source: CreationSource,
    pub thread_id: ThreadId,
    pub project_id: ProjectId,
    pub title: String,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    /// Required key, nullable.
    pub branch: Option<String>,
    /// Required key, nullable.
    pub worktree_path: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `runtime-request.respond` (`C/orchestrationV2.ts:4148-4160`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeRequestRespond {
    pub command_id: CommandId,
    pub thread_id: ThreadId,
    pub request_id: RuntimeRequestId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<ApprovalDecision>,
    /// Decline reason, for approvals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    /// Question id → `string` (single choice or custom text) or `string[]` (multi-select).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answers: Option<Map<String, Value>>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl RuntimeRequestRespond {
    pub fn approval(
        thread_id: impl Into<ThreadId>,
        request_id: impl Into<RuntimeRequestId>,
        decision: ApprovalDecision,
    ) -> Self {
        Self {
            command_id: crate::common::new_id(),
            thread_id: thread_id.into(),
            request_id: request_id.into(),
            decision: Some(decision),
            feedback: None,
            answers: None,
            extra: Extra::new(),
        }
    }

    pub fn answers(
        thread_id: impl Into<ThreadId>,
        request_id: impl Into<RuntimeRequestId>,
        answers: Map<String, Value>,
    ) -> Self {
        Self {
            command_id: crate::common::new_id(),
            thread_id: thread_id.into(),
            request_id: request_id.into(),
            decision: None,
            feedback: None,
            answers: Some(answers),
            extra: Extra::new(),
        }
    }
}

/// `OrchestrationV2DispatchCommandResult`: the event-log sequence of the commit, the same cursor
/// shell and thread streams carry. A replayed `commandId` returns the original sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatchResult {
    pub sequence: u64,
}

/// `OrchestrationV2ThreadLaunchInput` (`C/orchestrationV2.ts:4653-4675`): create a thread and its
/// first turn in one commit. `commandId` is the idempotency key for the whole launch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadLaunch {
    pub command_id: CommandId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub creation_source: Option<CreationSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<ThreadId>,
    pub project_id: ProjectId,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generate_title: Option<bool>,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub workspace_strategy: WorkspaceStrategy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_message: Option<InitialMessage>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitialMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<MessageId>,
    pub text: String,
    pub attachments: Vec<ChatAttachment>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OrchestrationV2ThreadLaunchResult` (`C/orchestrationV2.ts:4678-4684`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadLaunchResult {
    pub thread_id: ThreadId,
    pub projection: Box<ThreadProjection>,
    /// True when this was a retry of an already accepted launch.
    pub resumed: bool,
    /// Absent on older servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn message_dispatch_matches_the_web_client() {
        let mut dispatch = MessageDispatch::new("thr", "hi");
        dispatch.command_id = "c1".into();
        dispatch.message_id = "m1".into();
        assert_eq!(
            serde_json::to_value(Command::MessageDispatch(dispatch)).unwrap(),
            json!({"type":"message.dispatch","commandId":"c1","createdBy":"user","creationSource":"web",
                "threadId":"thr","messageId":"m1","text":"hi","attachments":[],
                "dispatchMode":{"type":"start_immediately"},"deliveryIntent":"auto"})
        );
    }

    #[test]
    fn thread_visit_matches_the_contract() {
        let visit = Command::ThreadVisit {
            command_id: "c".into(),
            thread_id: "t".into(),
            visited_at: "2026-12-12T12:30:35.394Z".into(),
            opened: Some(true),
            search_query: None,
        };
        assert_eq!(
            serde_json::to_value(&visit).unwrap(),
            json!({"type":"thread.visit","commandId":"c","threadId":"t",
                "visitedAt":"2026-12-12T12:30:35.394Z","opened":true})
        );
        let decoded: Command = serde_json::from_value(
            json!({"type":"thread.visit","commandId":"c","threadId":"t","visitedAt":"2026-12-12T12:30:35.394Z"}),
        )
        .unwrap();
        assert!(matches!(decoded, Command::ThreadVisit { opened: None, .. }));
    }

    #[test]
    fn interrupt_and_approval_encode_like_the_spec() {
        let interrupt = Command::RunInterrupt {
            command_id: "c".into(),
            thread_id: "t".into(),
            run_id: "run:thread:t:ordinal:3".into(),
            reason: None,
            hold_queue: Some(true),
        };
        assert_eq!(
            serde_json::to_value(&interrupt).unwrap(),
            json!({"type":"run.interrupt","commandId":"c","threadId":"t","runId":"run:thread:t:ordinal:3","holdQueue":true})
        );
        let mut approval =
            RuntimeRequestRespond::approval("t", "req_1", ApprovalDecision::AcceptForSession);
        approval.command_id = "c".into();
        assert_eq!(
            serde_json::to_value(Command::RuntimeRequestRespond(approval)).unwrap(),
            json!({"type":"runtime-request.respond","commandId":"c","threadId":"t","requestId":"req_1","decision":"acceptForSession"})
        );
    }

    #[test]
    fn unknown_command_types_fail() {
        assert!(
            serde_json::from_value::<Command>(json!({"type":"thread.levitate","commandId":"c"}))
                .is_err()
        );
    }

    #[test]
    fn launch_encodes_workspace_strategy() {
        let launch = ThreadLaunch {
            command_id: "c".into(),
            creation_source: Some(CreationSource::Web),
            thread_id: Some("t".into()),
            project_id: "p".into(),
            title: "Fix".into(),
            generate_title: None,
            model_selection: ModelSelection::new("devReplay", "showcase"),
            runtime_mode: RuntimeMode::ApprovalRequired,
            interaction_mode: InteractionMode::Default,
            workspace_strategy: WorkspaceStrategy::Root { branch: None },
            initial_message: Some(InitialMessage {
                message_id: None,
                text: "go".into(),
                attachments: vec![],
                extra: Extra::new(),
            }),
            extra: Extra::new(),
        };
        assert_eq!(
            serde_json::to_value(&launch).unwrap(),
            json!({"commandId":"c","creationSource":"web","threadId":"t","projectId":"p","title":"Fix",
                "modelSelection":{"instanceId":"devReplay","model":"showcase"},"runtimeMode":"approval-required",
                "interactionMode":"default","workspaceStrategy":{"type":"root"},
                "initialMessage":{"text":"go","attachments":[]}})
        );
    }
}
