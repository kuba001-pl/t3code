//! Effect RPC frames as JSON (`effect/rpc/RpcMessage.ts`, `RpcSerialization.layerJson`).
//!
//! Payloads, chunk values, exit values and errors stay [`Value`]: each method decodes its own
//! schema. A frame may carry one message object or a JSON array of them.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Request id. The TS client sends numbers from a process-global counter; the server echoes
/// the id with the same JSON type and also accepts strings.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RequestId {
    Number(u64),
    String(String),
}

impl From<u64> for RequestId {
    fn from(id: u64) -> Self {
        Self::Number(id)
    }
}

impl std::fmt::Display for RequestId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(id) => id.fmt(f),
            Self::String(id) => id.fmt(f),
        }
    }
}

/// Client → server (`FromClientEncoded`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum ClientMessage {
    Request(Request),
    /// Releases stream backpressure; the TS server waits for it between chunks.
    Ack {
        #[serde(rename = "requestId")]
        request_id: RequestId,
    },
    /// Cancels a request or ends a stream subscription.
    Interrupt {
        #[serde(rename = "requestId")]
        request_id: RequestId,
    },
    Ping,
    Eof,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Request {
    pub id: RequestId,
    /// The method name, e.g. `orchestration.subscribeShell`.
    pub tag: String,
    pub payload: Value,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_notification: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discard: Option<bool>,
}

impl Request {
    pub fn new(id: impl Into<RequestId>, tag: impl Into<String>, payload: Value) -> Self {
        Self {
            id: id.into(),
            tag: tag.into(),
            payload,
            headers: Vec::new(),
            trace_id: None,
            span_id: None,
            sampled: None,
            is_notification: None,
            discard: None,
        }
    }
}

/// Server → client (`FromServerEncoded` minus the client-internal tags).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum ServerMessage {
    /// Stream items. `values` is never empty and may batch several items.
    Chunk {
        #[serde(rename = "requestId")]
        request_id: RequestId,
        values: Vec<Value>,
    },
    /// Ends a unary call or a stream. A stream's success value is `null`.
    Exit {
        #[serde(rename = "requestId")]
        request_id: RequestId,
        exit: Exit,
    },
    /// Connection-level failure: every pending request on the socket fails.
    Defect { defect: Value },
    /// Reply to `Ping`, or the server's unsolicited idle heartbeat.
    Pong,
}

/// `Schema.Exit` encoding.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum Exit {
    Success { value: Value },
    Failure { cause: Vec<CauseReason> },
}

/// One reason of an encoded `Cause`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum CauseReason {
    /// A typed failure from the method's error schema (a tagged error object).
    Fail { error: Value },
    /// A defect: a string for unknown methods and payload decode failures, else
    /// `{name, message, cause?}` for an `Error`.
    Die { defect: Value },
    Interrupt {
        #[serde(rename = "fiberId", default)]
        fiber_id: Option<u64>,
    },
}

/// Decodes one text frame: a single message object or an array of messages.
pub fn decode_frame<T: serde::de::DeserializeOwned>(text: &str) -> serde_json::Result<Vec<T>> {
    match serde_json::from_str::<Value>(text)? {
        Value::Array(items) => items.into_iter().map(serde_json::from_value).collect(),
        value => Ok(vec![serde_json::from_value(value)?]),
    }
}

/// Encodes one message as one text frame (the TS peers never batch outgoing messages).
pub fn encode_frame<T: Serialize>(message: &T) -> String {
    serde_json::to_string(message).expect("RPC messages always serialize")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn request_matches_ts_client_encoding() {
        let message = ClientMessage::Request(Request::new(3, "server.probe", json!({})));
        assert_eq!(
            serde_json::to_value(&message).unwrap(),
            json!({"_tag":"Request","id":3,"tag":"server.probe","payload":{},"headers":[]})
        );
    }

    #[test]
    fn request_id_keeps_its_json_type() {
        let numeric: ServerMessage =
            serde_json::from_str(r#"{"_tag":"Pong"}"#).expect("pong decodes");
        assert_eq!(numeric, ServerMessage::Pong);
        let exit: ServerMessage = serde_json::from_value(json!({
            "_tag":"Exit","requestId":"7","exit":{"_tag":"Success","value":null}
        }))
        .unwrap();
        let ServerMessage::Exit { request_id, .. } = exit else {
            panic!("exit expected")
        };
        assert_eq!(request_id, RequestId::String("7".into()));
    }

    #[test]
    fn decodes_failure_causes() {
        let exit: Exit = serde_json::from_value(json!({"_tag":"Failure","cause":[
            {"_tag":"Fail","error":{"_tag":"EnvironmentAuthorizationError","message":"m","requiredScope":"orchestration:operate"}},
            {"_tag":"Die","defect":"Unknown request tag: nope"},
            {"_tag":"Interrupt","fiberId":null},
            {"_tag":"Interrupt","fiberId":12}
        ]}))
        .unwrap();
        let Exit::Failure { cause } = exit else {
            panic!("failure expected")
        };
        assert_eq!(cause.len(), 4);
        assert_eq!(cause[2], CauseReason::Interrupt { fiber_id: None });
        assert_eq!(cause[3], CauseReason::Interrupt { fiber_id: Some(12) });
    }

    #[test]
    fn decodes_arrays_of_messages() {
        let messages: Vec<ServerMessage> =
            decode_frame(r#"[{"_tag":"Pong"},{"_tag":"Defect","defect":"boom"}]"#).unwrap();
        assert_eq!(messages.len(), 2);
        let client: Vec<ClientMessage> =
            decode_frame(r#"{"_tag":"Interrupt","requestId":3}"#).unwrap();
        assert_eq!(
            client,
            vec![ClientMessage::Interrupt {
                request_id: RequestId::Number(3)
            }]
        );
    }
}
