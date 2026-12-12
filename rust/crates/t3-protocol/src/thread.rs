//! `orchestration.subscribeThread`: one thread's snapshot and live events
//! (`C/orchestrationV2.ts:1955-2595, 4872-5057`).
//!
//! This crate opts only into `requestCompletionMarker`, so snapshots are the full plain projection
//! and live updates are whole-entity events. Text deltas are typed for clients that opt in.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{
    Actor, ApprovalDecision, ChatAttachment, CreationSource, EventId, InteractionMode, IsoDateTime,
    MessageId, ModelSelection, NodeId, PlanId, ProjectId, ProviderInstanceId, RunId, RunStatus,
    RuntimeMode, RuntimeRequestId, ThreadId, TurnItemId,
};
use crate::serde_util::Extra;
use crate::shell::Lineage;

/// `OrchestrationV2SubscribeThreadInput` (`C/orchestrationV2.ts:4872-4889`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeThreadInput {
    pub thread_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sequence: Option<u64>,
    /// Required in practice: clients buffer items until `synchronized` arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_completion_marker: Option<bool>,
    /// `accept*` compaction opt-ins.
    #[serde(flatten)]
    pub extra: Extra,
}

impl SubscribeThreadInput {
    pub fn new(thread_id: impl Into<ThreadId>) -> Self {
        Self {
            thread_id: thread_id.into(),
            request_completion_marker: Some(true),
            ..Self::default()
        }
    }
}

/// `OrchestrationV2ThreadStreamItem`, discriminated by `kind`. An unknown kind fails.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ThreadStreamItem {
    /// Catch-up is complete.
    Synchronized,
    Snapshot(Box<ThreadSnapshot>),
    #[serde(rename_all = "camelCase")]
    Event {
        sequence: u64,
        event: Box<DomainEvent>,
    },
    /// Append-only streaming text (`acceptTextDeltas` opt-in).
    TextDelta(TextDelta),
}

/// Stream snapshot item. Bounded-window fields (`historyCursor`, `hasMoreHistory`,
/// `latestLocalTurnOrdinal`) and the `ids` table only appear with opt-ins; they stay in `extra`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSnapshot {
    /// Resume with `afterSequence` = this value. Live events have a higher sequence.
    pub snapshot_sequence: u64,
    pub projection: ThreadProjection,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OrchestrationV2ThreadProjection` (`C/orchestrationV2.ts:2570-2595`). All arrays are required.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadProjection {
    pub thread: AppThread,
    pub runs: Vec<Run>,
    pub attempts: Vec<Value>,
    pub nodes: Vec<Value>,
    pub subagents: Vec<Value>,
    pub provider_sessions: Vec<Value>,
    pub provider_threads: Vec<Value>,
    pub provider_turns: Vec<Value>,
    pub runtime_requests: Vec<RuntimeRequest>,
    pub messages: Vec<ConversationMessage>,
    pub plans: Vec<Value>,
    pub turn_items: Vec<TurnItem>,
    pub checkpoint_scopes: Vec<Value>,
    pub checkpoints: Vec<Value>,
    pub context_handoffs: Vec<Value>,
    pub context_transfers: Vec<Value>,
    /// What the timeline renders. Live events never carry it; clients re-derive it.
    pub visible_turn_items: Vec<ProjectedTurnItem>,
    pub updated_at: IsoDateTime,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OrchestrationV2AppThread` (`C/orchestrationV2.ts:581-677`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppThread {
    pub created_by: Actor,
    pub creation_source: CreationSource,
    pub id: ThreadId,
    pub project_id: ProjectId,
    pub title: String,
    pub provider_instance_id: ProviderInstanceId,
    pub model_selection: ModelSelection,
    pub runtime_mode: RuntimeMode,
    pub interaction_mode: InteractionMode,
    pub branch: Option<String>,
    pub worktree_path: Option<String>,
    pub active_provider_thread_id: Option<String>,
    pub lineage: Lineage,
    pub created_at: IsoDateTime,
    pub updated_at: IsoDateTime,
    pub archived_at: Option<IsoDateTime>,
    pub deleted_at: Option<IsoDateTime>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OrchestrationV2Run` (`C/orchestrationV2.ts:917-963`). One user turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    /// Deterministic: `run:thread:<threadId>:ordinal:<n>`.
    pub id: RunId,
    pub thread_id: ThreadId,
    pub ordinal: u64,
    pub provider_instance_id: ProviderInstanceId,
    pub model_selection: ModelSelection,
    pub user_message_id: MessageId,
    pub status: RunStatus,
    pub requested_at: IsoDateTime,
    pub started_at: Option<IsoDateTime>,
    pub completed_at: Option<IsoDateTime>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OrchestrationV2RuntimeRequest` (`C/orchestrationV2.ts:1526-1551`): an approval or question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeRequest {
    pub id: RuntimeRequestId,
    pub node_id: NodeId,
    /// `command | file-read | file-change | mcp-elicitation | permission` (approvals),
    /// `user_input` (questions), or `dynamic_tool_call | auth_refresh` (no card).
    pub kind: String,
    pub status: RuntimeRequestStatus,
    pub response_capability: ResponseCapability,
    pub created_at: IsoDateTime,
    pub resolved_at: Option<IsoDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decision: Option<ApprovalDecision>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl RuntimeRequest {
    pub fn is_question(&self) -> bool {
        self.kind == "user_input"
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RuntimeRequestStatus {
    Pending,
    Resolved,
    Expired,
    Cancelled,
}

/// How an answer reaches the provider.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseCapability {
    /// Answered on the live provider session.
    Live(Extra),
    /// Delivered as a follow-up message; the card is dismissible.
    Message(Extra),
    NotResumable(Extra),
}

/// `OrchestrationV2ConversationMessage` (`C/orchestrationV2.ts:1656-1688`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConversationMessage {
    pub created_by: Actor,
    pub creation_source: CreationSource,
    pub id: MessageId,
    pub thread_id: ThreadId,
    pub run_id: Option<RunId>,
    pub node_id: Option<NodeId>,
    pub role: MessageRole,
    pub text: String,
    pub attachments: Vec<ChatAttachment>,
    pub streaming: bool,
    pub created_at: IsoDateTime,
    pub updated_at: IsoDateTime,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    User,
    Assistant,
    System,
}

/// `OrchestrationV2ProjectedTurnItem` (`C/orchestrationV2.ts:2388-2394`): one timeline row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectedTurnItem {
    pub position: u64,
    /// `local | inherited | synthetic`.
    pub visibility: String,
    pub source_thread_id: ThreadId,
    pub source_item_id: TurnItemId,
    pub item: TurnItem,
}

/// `OrchestrationV2TurnItem` (`C/orchestrationV2.ts:1955-2363`): common fields plus a body keyed
/// by `type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnItem {
    #[serde(flatten)]
    pub base: TurnItemBase,
    #[serde(flatten)]
    pub body: TurnItemBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnItemBase {
    pub id: TurnItemId,
    pub thread_id: ThreadId,
    pub run_id: Option<RunId>,
    pub node_id: Option<NodeId>,
    pub provider_thread_id: Option<String>,
    pub provider_turn_id: Option<String>,
    pub native_item_ref: Option<Value>,
    pub parent_item_id: Option<TurnItemId>,
    /// Timeline order within the thread.
    pub ordinal: u64,
    pub status: ItemStatus,
    pub title: Option<String>,
    pub started_at: Option<IsoDateTime>,
    pub completed_at: Option<IsoDateTime>,
    pub updated_at: IsoDateTime,
}

/// `C/orchestrationV2.ts:1865-1874`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ItemStatus {
    Idle,
    Pending,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

/// The item bodies a basic timeline needs are typed. Other item types (tools, checkpoints,
/// notices, ...) and future ones decode to `Other` with their raw fields, `type` included. The TS
/// client drops unknown types; keeping them lets this value re-encode unchanged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TurnItemBody {
    #[serde(rename_all = "camelCase")]
    UserMessage {
        created_by: Actor,
        creation_source: CreationSource,
        message_id: MessageId,
        /// `turn_start | queued_turn | steer | promoted_queued_to_steer`.
        input_intent: String,
        text: String,
        attachments: Vec<ChatAttachment>,
        #[serde(flatten)]
        extra: Extra,
    },
    #[serde(rename_all = "camelCase")]
    AssistantMessage {
        message_id: MessageId,
        text: String,
        streaming: bool,
        #[serde(flatten)]
        extra: Extra,
    },
    Reasoning {
        text: String,
        streaming: bool,
        #[serde(flatten)]
        extra: Extra,
    },
    #[serde(rename_all = "camelCase")]
    ProposedPlan {
        plan_id: PlanId,
        markdown: String,
        streaming: bool,
        #[serde(flatten)]
        extra: Extra,
    },
    /// A question card; the matching runtime request must be `pending` for it to be answerable.
    #[serde(rename_all = "camelCase")]
    UserInputRequest {
        request_id: RuntimeRequestId,
        questions: Vec<UserInputQuestion>,
        #[serde(flatten)]
        extra: Extra,
    },
    /// Rich approval card details (`prompt`, `reason`, `options`, ... in `extra`).
    #[serde(rename_all = "camelCase")]
    ApprovalRequest {
        request_id: RuntimeRequestId,
        /// `command | file-read | file-change | mcp-elicitation | permission`.
        request_kind: String,
        #[serde(flatten)]
        extra: Extra,
    },
    /// Raw output is omitted on the wire (`outputOmitted`); fetch it with `getTurnItem`.
    CommandExecution {
        input: String,
        #[serde(flatten)]
        extra: Extra,
    },
    #[serde(untagged)]
    Other(Extra),
}

impl TurnItemBody {
    /// The wire `type` string.
    pub fn type_name(&self) -> &str {
        match self {
            Self::UserMessage { .. } => "user_message",
            Self::AssistantMessage { .. } => "assistant_message",
            Self::Reasoning { .. } => "reasoning",
            Self::ProposedPlan { .. } => "proposed_plan",
            Self::UserInputRequest { .. } => "user_input_request",
            Self::ApprovalRequest { .. } => "approval_request",
            Self::CommandExecution { .. } => "command_execution",
            Self::Other(fields) => fields.get("type").and_then(Value::as_str).unwrap_or(""),
        }
    }
}

/// `C/orchestrationV2.ts:1700-1718`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<UserInputOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_select: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UserInputOption {
    pub label: String,
    pub description: String,
    /// The answer value is `value ?? label`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `OrchestrationV2DomainEvent` (`C/orchestrationV2.ts:2397-2567`). Entity events carry the
/// whole entity, not a patch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DomainEvent {
    pub id: EventId,
    pub thread_id: ThreadId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<RunId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_id: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<ProviderInstanceId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup: Option<bool>,
    pub occurred_at: IsoDateTime,
    #[serde(flatten)]
    pub body: DomainEventBody,
}

/// Every `thread.*` event whose payload is the whole `AppThread`.
pub const APP_THREAD_EVENT_TYPES: &[&str] = &[
    "thread.created",
    "thread.archived",
    "thread.unarchived",
    "thread.deleted",
    "thread.settled",
    "thread.unsettled",
    "thread.snoozed",
    "thread.unsnoozed",
    "thread.pinned",
    "thread.auto-settle-set",
    "thread.unpinned",
    "thread.pin-reordered",
    "thread.active-reordered",
    "thread.tags-updated",
    "thread.tool-overrides-updated",
    "thread.visited",
    "thread.marked-unread",
    "thread.metadata-updated",
    "thread.pull-request-synced",
    "thread.issue-synced",
    "thread.runtime-mode-updated",
    "thread.interaction-mode-updated",
    "thread.model-selection-updated",
    "thread.provider-switched",
    "thread.guest-share-updated",
];

/// Event bodies a basic thread view applies are typed; the rest (and unknown future types, which
/// the TS client skips as `unknown-event`) keep their raw `type` and `payload`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum DomainEventBody {
    #[serde(rename = "message.updated")]
    MessageUpdated(ConversationMessage),
    #[serde(rename = "turn-item.updated")]
    TurnItemUpdated(TurnItem),
    #[serde(rename = "run.created")]
    RunCreated(Run),
    #[serde(rename = "run.updated")]
    RunUpdated(Run),
    #[serde(rename = "runtime-request.updated")]
    RuntimeRequestUpdated(RuntimeRequest),
    #[serde(untagged)]
    Other {
        #[serde(rename = "type")]
        event_type: String,
        payload: Value,
    },
}

impl DomainEvent {
    /// The wire `type` string.
    pub fn event_type(&self) -> &str {
        match &self.body {
            DomainEventBody::MessageUpdated(_) => "message.updated",
            DomainEventBody::TurnItemUpdated(_) => "turn-item.updated",
            DomainEventBody::RunCreated(_) => "run.created",
            DomainEventBody::RunUpdated(_) => "run.updated",
            DomainEventBody::RuntimeRequestUpdated(_) => "runtime-request.updated",
            DomainEventBody::Other { event_type, .. } => event_type,
        }
    }

    /// The replaced thread record for any [`APP_THREAD_EVENT_TYPES`] event.
    pub fn app_thread(&self) -> Option<serde_json::Result<AppThread>> {
        match &self.body {
            DomainEventBody::Other {
                event_type,
                payload,
            } if APP_THREAD_EVENT_TYPES.contains(&event_type.as_str()) => {
                Some(serde_json::from_value(payload.clone()))
            }
            _ => None,
        }
    }
}

/// A `text-delta` item (`C/orchestrationV2.ts:4994-5030`). Apply only when the held record is
/// still streaming and its text length in UTF-16 units equals `offset`
/// (see [`crate::utf16::apply_text_delta`]); otherwise resubscribe for a fresh snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TextDelta {
    pub sequence: u64,
    pub target: TextDeltaTarget,
    /// A `MessageId`, `TurnItemId` or `PlanId`, per `target`.
    pub id: String,
    /// UTF-16 code units.
    pub offset: u64,
    pub chunk: String,
    pub occurred_at: IsoDateTime,
    /// The mirroring turn item that gets the same delta (`message` and `plan` targets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_item_id: Option<TurnItemId>,
    /// Omitted when equal to `occurredAt`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<IsoDateTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_updated_at: Option<IsoDateTime>,
    /// Final frame: streaming ends (`message`, `turn-item` targets only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TextDeltaTarget {
    Message,
    TurnItem,
    Plan,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn assistant_item(text: &str) -> Value {
        json!({"id":"ti_0011","threadId":"thr","runId":"run","nodeId":"nod","providerThreadId":"pth",
          "providerTurnId":"ptu","nativeItemRef":{"driver":"codex","nativeId":"item_3","strength":"strong"},
          "parentItemId":null,"ordinal":8,"status":"running","title":null,
          "startedAt":"2026-12-12T10:00:06.000Z","completedAt":null,"updatedAt":"2026-12-12T10:00:06.900Z",
          "type":"assistant_message","messageId":"msg_0007","text":text,"streaming":true,"phase":"final_answer"})
    }

    #[test]
    fn turn_items_round_trip_with_their_extra_fields() {
        let raw = assistant_item("Looking");
        let item: TurnItem = serde_json::from_value(raw.clone()).unwrap();
        let TurnItemBody::AssistantMessage { text, extra, .. } = &item.body else {
            panic!("assistant message expected, got {:?}", item.body)
        };
        assert_eq!(text, "Looking");
        assert_eq!(extra.get("phase"), Some(&json!("final_answer")));
        assert_eq!(serde_json::to_value(&item).unwrap(), raw);
    }

    #[test]
    fn unknown_item_types_are_kept() {
        let mut raw = assistant_item("x");
        raw["type"] = json!("hologram");
        let item: TurnItem = serde_json::from_value(raw.clone()).unwrap();
        assert_eq!(item.body.type_name(), "hologram");
        assert_eq!(serde_json::to_value(&item).unwrap(), raw);
    }

    #[test]
    fn events_decode_typed_bodies_and_keep_unknown_ones() {
        let typed = json!({"kind":"event","sequence":4191,"event":{"id":"evt","threadId":"thr",
            "occurredAt":"2026-12-12T10:00:07.120Z","type":"turn-item.updated","payload":assistant_item("Looking at")}});
        let item: ThreadStreamItem = serde_json::from_value(typed.clone()).unwrap();
        let ThreadStreamItem::Event { event, .. } = &item else {
            panic!("event expected")
        };
        assert!(matches!(event.body, DomainEventBody::TurnItemUpdated(_)));
        assert_eq!(serde_json::to_value(&item).unwrap(), typed);

        let unknown = json!({"kind":"event","sequence":4192,"event":{"id":"evt2","threadId":"thr",
            "occurredAt":"2026-12-12T10:00:07.120Z","type":"thread.levitated","payload":{"x":1}}});
        let item: ThreadStreamItem = serde_json::from_value(unknown.clone()).unwrap();
        let ThreadStreamItem::Event { event, .. } = &item else {
            panic!("event expected")
        };
        assert_eq!(event.event_type(), "thread.levitated");
        assert_eq!(serde_json::to_value(&item).unwrap(), unknown);
    }

    #[test]
    fn decodes_text_deltas() {
        let raw = json!({"kind":"text-delta","sequence":4191,"target":"message","id":"msg_0007",
            "mirrorItemId":"ti_0011","offset":27,"chunk":"the timeout is too short.","occurredAt":"2026-12-12T10:00:07.120Z"});
        let item: ThreadStreamItem = serde_json::from_value(raw.clone()).unwrap();
        let ThreadStreamItem::TextDelta(delta) = &item else {
            panic!("delta expected")
        };
        assert_eq!(delta.target, TextDeltaTarget::Message);
        assert_eq!(serde_json::to_value(&item).unwrap(), raw);
        assert!(serde_json::from_value::<ThreadStreamItem>(json!({"kind":"teleport"})).is_err());
    }
}
