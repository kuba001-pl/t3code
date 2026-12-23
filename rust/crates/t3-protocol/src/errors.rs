//! Typed RPC failures carried in `Exit` → `Failure` → `Fail.error`. Every core method's error
//! union is `<DomainError> | EnvironmentAuthorizationError`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::serde_util::Extra;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "_tag")]
pub enum RpcError {
    /// Missing scope. `requiredScope` is the legacy parent; `requiredPermission` the exact scope.
    #[serde(rename_all = "camelCase")]
    EnvironmentAuthorizationError {
        message: String,
        required_scope: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required_permission: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    OrchestrationV2DispatchCommandError {
        command_id: String,
        command_type: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
        #[serde(flatten)]
        extra: Extra,
    },
    /// `threadIdTaken: true` means nothing was created; retry with a new thread id.
    #[serde(rename_all = "camelCase")]
    OrchestrationV2ThreadLaunchError {
        command_id: String,
        project_id: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread_id_taken: Option<bool>,
        #[serde(flatten)]
        extra: Extra,
    },
    OrchestrationV2GetShellSnapshotError {
        message: String,
        #[serde(flatten)]
        extra: Extra,
    },
    #[serde(rename_all = "camelCase")]
    OrchestrationV2GetThreadProjectionError {
        thread_id: String,
        message: String,
        #[serde(flatten)]
        extra: Extra,
    },
    /// Any other tagged error (settings, keybindings, provider setup, ...).
    #[serde(untagged)]
    Other(Value),
}

impl RpcError {
    /// The human-readable message every tagged error carries.
    pub fn message(&self) -> Option<&str> {
        match self {
            Self::EnvironmentAuthorizationError { message, .. }
            | Self::OrchestrationV2DispatchCommandError { message, .. }
            | Self::OrchestrationV2ThreadLaunchError { message, .. }
            | Self::OrchestrationV2GetShellSnapshotError { message, .. }
            | Self::OrchestrationV2GetThreadProjectionError { message, .. } => Some(message),
            // `TextGeneratorError` and others override `message` with their `detail`.
            Self::Other(value) => value
                .get("message")
                .or_else(|| value.get("detail"))
                .and_then(Value::as_str),
        }
    }

    /// What to tell the user: the error's own sentence where its class builds one.
    pub fn text(&self) -> String {
        if let Self::Other(value) = self {
            let field = |name: &str| value[name].as_str().unwrap_or_default();
            let (operation, detail) = (field("operation"), field("detail"));
            let about = match field("_tag") {
                "PullRequestOperationError" => {
                    format!("Pull request operation {operation} failed")
                }
                "IssueOperationError" => format!("Issue operation {operation} failed"),
                "GitManagerError" => format!("Git manager failed in {operation}"),
                "TextGenerationError" => format!("Text generation failed in {operation}"),
                "GitCommandError" => {
                    format!("Git command failed in {operation} ({})", field("cwd"))
                }
                _ => String::new(),
            };
            if !about.is_empty() {
                return format!("{about}: {detail}");
            }
        }
        let generic = "The environment request failed.";
        self.message().unwrap_or(generic).to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn decodes_scope_and_domain_errors() {
        let scope: RpcError =
            serde_json::from_value(json!({"_tag":"EnvironmentAuthorizationError",
            "message":"The authenticated token is missing required scope: orchestration:operate.",
            "requiredScope":"orchestration:operate","requiredPermission":"orchestration:operate"}))
            .unwrap();
        assert!(matches!(
            scope,
            RpcError::EnvironmentAuthorizationError { .. }
        ));
        let other: RpcError =
            serde_json::from_value(json!({"_tag":"ServerSettingsError","message":"bad"})).unwrap();
        assert_eq!(other.message(), Some("bad"));
    }
}
