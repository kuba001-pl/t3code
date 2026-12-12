//! Value types shared by config, shell, thread and command schemas.
//!
//! Ids are plain strings on the wire (trimmed, non-blank, opaque); the aliases document intent.

use serde::de::Deserializer;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::serde_util::Extra;

pub type EnvironmentId = String;
pub type ProjectId = String;
pub type ThreadId = String;
pub type CommandId = String;
pub type MessageId = String;
pub type RunId = String;
pub type NodeId = String;
pub type EventId = String;
pub type TurnItemId = String;
pub type RuntimeRequestId = String;
pub type PlanId = String;
pub type ProviderInstanceId = String;
/// ISO-8601 UTC timestamp as the server writes it (`toISOString`).
pub type IsoDateTime = String;

/// A fresh lowercase uuid v4, the format clients use for command, thread and message ids.
pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// `OrchestrationV2Actor` (`C/orchestrationV2.ts:102`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Actor {
    User,
    Agent,
    System,
}

/// `OrchestrationV2CreationSource` (`C/orchestrationV2.ts:105-111`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CreationSource {
    Web,
    Mobile,
    Mcp,
    Provider,
    Server,
}

/// `RuntimeMode` (`C/providerPolicy.ts:25-30`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeMode {
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    FullAccess,
}

/// `ProviderInteractionMode` (`C/providerPolicy.ts:45`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InteractionMode {
    Default,
    Plan,
}

/// `ProviderApprovalDecision` (`C/providerPolicy.ts:58-64`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ApprovalDecision {
    Accept,
    AcceptForSession,
    AcceptAlways,
    Decline,
    Cancel,
}

/// `OrchestrationV2RunStatus` (`C/orchestrationV2.ts:814-825`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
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

impl RunStatus {
    /// The client's active set (`orchestrationV2Projection.ts:155-161`).
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Preparing | Self::Queued | Self::Starting | Self::Running | Self::Waiting
        )
    }
}

/// `ModelSelection` (`C/modelSelection.ts:9-51`). Encodes `{instanceId, model, options?}`;
/// decoding also takes the legacy `provider` key and the legacy options object map.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSelection {
    #[serde(alias = "provider")]
    pub instance_id: ProviderInstanceId,
    pub model: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_option_selections"
    )]
    pub options: Option<Vec<OptionSelection>>,
}

impl ModelSelection {
    pub fn new(instance_id: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            instance_id: instance_id.into(),
            model: model.into(),
            options: None,
        }
    }
}

/// One entry of `ProviderOptionSelections` (`C/model.ts:52-77`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OptionSelection {
    pub id: String,
    pub value: OptionValue,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum OptionValue {
    String(String),
    Bool(bool),
}

/// Array form, legacy `{id: value}` map (non-string, non-bool and blank values dropped), or null.
fn deserialize_option_selections<'de, D>(
    deserializer: D,
) -> Result<Option<Vec<OptionSelection>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(match Option::<Value>::deserialize(deserializer)? {
        None => None,
        Some(Value::Object(map)) => Some(
            map.into_iter()
                .filter_map(|(id, value)| {
                    let id = id.trim().to_owned();
                    let value = match value {
                        Value::Bool(flag) => OptionValue::Bool(flag),
                        Value::String(text) if !text.trim().is_empty() => {
                            OptionValue::String(text.trim().to_owned())
                        }
                        _ => return None,
                    };
                    (!id.is_empty()).then_some(OptionSelection { id, value })
                })
                .collect(),
        ),
        Some(other) => Some(serde_json::from_value(other).map_err(serde::de::Error::custom)?),
    })
}

/// `ChatAttachment` (`C/chatAttachment.ts:151-241`), discriminated by `type`. Attachments never
/// carry bytes; `id` is a stored or `pending-<uuid>` upload id.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ChatAttachment {
    Image(AttachmentFields),
    File(AttachmentFields),
    /// Forward-compatible member: any other `type`.
    #[serde(untagged)]
    Unknown(Extra),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachmentFields {
    pub id: String,
    pub name: String,
    pub mime_type: String,
    /// Files above 50 MiB send 52428800 here and the real size in `fullSizeBytes` (in `extra`).
    pub size_bytes: u64,
    #[serde(flatten)]
    pub extra: Extra,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn model_selection_decodes_legacy_forms() {
        let legacy: ModelSelection = serde_json::from_value(
            json!({"provider":"codex","model":"gpt-5.5","options":{"reasoningEffort":" high ","fastMode":false,"bad":3,"blank":" "}}),
        )
        .unwrap();
        assert_eq!(legacy.instance_id, "codex");
        let mut options = legacy.options.unwrap();
        options.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            options,
            vec![
                OptionSelection {
                    id: "fastMode".into(),
                    value: OptionValue::Bool(false)
                },
                OptionSelection {
                    id: "reasoningEffort".into(),
                    value: OptionValue::String("high".into())
                },
            ]
        );
        let null_options: ModelSelection =
            serde_json::from_value(json!({"instanceId":"codex","model":"m","options":null}))
                .unwrap();
        assert_eq!(null_options, ModelSelection::new("codex", "m"));
    }

    #[test]
    fn model_selection_encodes_the_array_form() {
        let mut selection = ModelSelection::new("claudeAgent", "claude-opus-5-5");
        selection.options = Some(vec![OptionSelection {
            id: "effort".into(),
            value: OptionValue::String("high".into()),
        }]);
        assert_eq!(
            serde_json::to_value(&selection).unwrap(),
            json!({"instanceId":"claudeAgent","model":"claude-opus-5-5","options":[{"id":"effort","value":"high"}]})
        );
    }

    #[test]
    fn unknown_attachment_types_are_kept() {
        let raw = json!({"type":"audio","id":"a1","name":"n","mimeType":"audio/ogg","sizeBytes":3});
        let attachment: ChatAttachment = serde_json::from_value(raw.clone()).unwrap();
        assert!(matches!(attachment, ChatAttachment::Unknown(_)));
        assert_eq!(serde_json::to_value(&attachment).unwrap(), raw);
        let image: ChatAttachment = serde_json::from_value(
            json!({"type":"image","id":"i","name":"a.png","mimeType":"image/png","sizeBytes":1}),
        )
        .unwrap();
        assert!(matches!(image, ChatAttachment::Image(_)));
    }
}
