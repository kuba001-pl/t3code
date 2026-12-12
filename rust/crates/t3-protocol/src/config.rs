//! `subscribeServerConfig` stream, `ServerConfig`, and the provider/model catalog
//! (`C/server.ts`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::common::{IsoDateTime, ProviderInstanceId};
use crate::http::{EnvironmentDescriptor, ServerAuthDescriptor};
use crate::serde_util::{Extra, forward_compatible_vec};

/// `subscribeServerConfig` input. Every flag is an opt-in to a compact or delta wire shape;
/// the default (all off) gets full forms only, which this crate decodes.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscribeServerConfigInput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub omit_keybindings: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// One `ServerConfigStreamEvent` (`C/server.ts:1396-1409`): `{version: 1, type, ...}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServerConfigStreamEvent {
    /// Always `1`.
    pub version: u32,
    #[serde(flatten)]
    pub event: ServerConfigEvent,
}

/// The union is closed: the TS client fails the subscription on an unknown `type`, so servers
/// only send opt-in types to subscribers that asked for them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum ServerConfigEvent {
    /// Always first; the connection is ready when it arrives. May repeat later.
    Snapshot {
        config: ServerConfig,
    },
    /// Opt-in replacement for `snapshot`: `settings` may be swapped for `sparseSettings`,
    /// keybindings may be overrides only (both kept in `config.extra`).
    CompactSnapshot {
        config: ServerConfig,
    },
    KeybindingsUpdated {
        payload: Value,
    },
    /// The full provider list replaces the old one.
    ProviderStatuses {
        payload: ProviderStatusesPayload,
    },
    ProviderStatusDeltas {
        payload: Value,
    },
    /// `{settings: ServerSettingsFullWire}`.
    SettingsUpdated {
        payload: Value,
    },
    SettingsPatched {
        payload: Value,
    },
    EnvironmentThemesUpdated {
        payload: Value,
    },
    UsageLimitSourcesUpdated {
        payload: Value,
    },
    HostPressureUpdated {
        payload: Value,
    },
    DiscoveryUpdated {
        payload: Value,
    },
    CheckStampsUpdated {
        payload: Value,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderStatusesPayload {
    #[serde(deserialize_with = "forward_compatible_vec")]
    pub providers: Vec<ServerProvider>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ServerConfig` (`C/server.ts:1087-1157`). Settings, keybindings and observability stay JSON;
/// the many optional feature flags live in `extra` (see [`ServerConfig::flag`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerConfig {
    pub environment: EnvironmentDescriptor,
    pub auth: ServerAuthDescriptor,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hostname: Option<String>,
    pub keybindings_config_path: String,
    pub keybindings: Vec<Value>,
    pub issues: Vec<Value>,
    /// `ForwardCompatibleArray`: a provider that fails to decode is dropped.
    #[serde(deserialize_with = "forward_compatible_vec")]
    pub providers: Vec<ServerProvider>,
    pub available_editors: Vec<Value>,
    pub observability: Value,
    /// Required in `snapshot`; may be absent in `compactSnapshot`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Value>,
    /// Set on the first snapshot for clock-skew estimation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_time: Option<IsoDateTime>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl ServerConfig {
    /// A boolean feature advertisement such as `threadSnapshotPagination` or `shellThreadFamilies`.
    pub fn flag(&self, name: &str) -> bool {
        self.extra
            .get(name)
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }
}

/// `ServerProviderState` (`C/server.ts:65`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderStatus {
    Ready,
    Warning,
    Error,
    Disabled,
}

/// `ServerProvider` (`C/server.ts:271-350`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerProvider {
    /// The only routing key. The default instance id equals the driver kind.
    pub instance_id: ProviderInstanceId,
    /// An open slug, not a closed set (`codex`, `claudeAgent`, `acpRegistry`, ...).
    pub driver: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub enabled: bool,
    pub installed: bool,
    pub version: Option<String>,
    pub status: ProviderStatus,
    pub auth: ProviderAuth,
    pub checked_at: IsoDateTime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// `available | unavailable`; absent means available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub availability: Option<String>,
    /// A plain array: one bad model drops the whole provider.
    pub models: Vec<ServerProviderModel>,
    #[serde(default)]
    pub slash_commands: Vec<Value>,
    #[serde(default)]
    pub skills: Vec<Value>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderAuth {
    /// `authenticated | unauthenticated | unknown`.
    pub status: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ServerProviderModel` (`C/server.ts:90-105`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerProviderModel {
    /// What a turn's `ModelSelection.model` carries.
    pub slug: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_name: Option<String>,
    pub is_custom: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    /// Required key; `null` allowed.
    pub capabilities: Option<ModelCapabilities>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `ModelCapabilities` (`C/model.ts:106-111`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelCapabilities {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_descriptors: Option<Vec<ProviderOptionDescriptor>>,
    /// Compact form only (opt-in `modelCapabilityProfiles`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_profile_id: Option<String>,
}

/// `ProviderOptionDescriptor` (`C/model.ts:7-50`): the per-model option pickers, e.g. reasoning
/// effort (`effort` on Claude, `reasoningEffort` on Codex).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderOptionDescriptor {
    Select {
        id: String,
        label: String,
        options: Vec<SelectOption>,
        #[serde(flatten)]
        extra: Extra,
    },
    Boolean {
        id: String,
        label: String,
        #[serde(flatten)]
        extra: Extra,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_default: Option<bool>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `server.probe` result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_time: Option<IsoDateTime>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The minimum snapshot the spec says the web client accepts (wire.md §3.4 §6.2).
    fn minimal_snapshot() -> Value {
        json!({"version":1,"type":"snapshot","config":{
          "environment":{"environmentId":"env","label":"rust-host",
            "platform":{"os":"linux","arch":"x64"},"serverVersion":"0.0.0-rust","capabilities":{}},
          "auth":{"policy":"remote-reachable","bootstrapMethods":["one-time-token"],
            "sessionMethods":["bearer-access-token"],"sessionCookieName":"t3_session"},
          "cwd":"/home/dev","keybindingsConfigPath":"/home/dev/.t3/keybindings.json",
          "keybindings":[],"issues":[],
          "providers":[{"instanceId":"claudeAgent","driver":"claudeAgent","enabled":true,"installed":true,
            "version":null,"status":"ready","auth":{"status":"authenticated"},"checkedAt":"2026-12-12T10:00:00Z",
            "models":[{"slug":"claude-opus-5-5","name":"Claude Opus 5.5","isCustom":false,"capabilities":null}],
            "slashCommands":[],"skills":[]},
            {"instanceId":"broken","driver":"x","status":"exploded"}],
          "availableEditors":[],
          "observability":{"logsDirectoryPath":"/tmp/t3-logs","localTracingEnabled":false,
            "otlpTracesEnabled":false,"otlpMetricsEnabled":false},
          "settings":{},
          "threadSnapshotPagination":true,
          "serverTime":"2026-12-12T10:00:01Z"}})
    }

    #[test]
    fn decodes_the_minimal_snapshot_and_drops_bad_providers() {
        let event: ServerConfigStreamEvent = serde_json::from_value(minimal_snapshot()).unwrap();
        let ServerConfigEvent::Snapshot { config } = &event.event else {
            panic!("snapshot expected")
        };
        assert_eq!(
            config.providers.len(),
            1,
            "the undecodable provider is dropped"
        );
        assert_eq!(config.providers[0].models[0].slug, "claude-opus-5-5");
        assert!(config.flag("threadSnapshotPagination"));
        assert!(!config.flag("shellThreadFamilies"));
    }

    #[test]
    fn rejects_unknown_event_types() {
        let result: Result<ServerConfigStreamEvent, _> =
            serde_json::from_value(json!({"version":1,"type":"brandNew","payload":{}}));
        assert!(result.is_err());
    }
}
