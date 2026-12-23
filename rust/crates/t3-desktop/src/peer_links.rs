//! Links from one paired server to another (`packages/contracts/src/peerLink.ts`): the server signs
//! in to the other one so its agents can work there.

use serde::Deserialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Access {
    ReadOnly,
    ApprovalRequired,
    AutoAcceptEdits,
    Auto,
    #[serde(rename = "full-access")]
    Full,
}

impl Access {
    pub const ALL: [Self; 5] = [
        Self::ReadOnly,
        Self::ApprovalRequired,
        Self::AutoAcceptEdits,
        Self::Auto,
        Self::Full,
    ];

    pub fn value(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::ApprovalRequired => "approval-required",
            Self::AutoAcceptEdits => "auto-accept-edits",
            Self::Auto => "auto",
            Self::Full => "full-access",
        }
    }

    pub fn from_value(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|access| access.value() == value)
    }

    /// `accessConfig`: label, description and icon.
    pub fn about(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::ReadOnly => (
                "Read only",
                "Read projects and threads. Cannot start, message or change anything.",
                "eye",
            ),
            Self::ApprovalRequired => (
                "Supervised",
                "Ask before commands and file changes.",
                "lock",
            ),
            Self::AutoAcceptEdits => (
                "Auto-accept edits",
                "Auto-approve edits, ask before other actions.",
                "pen-line",
            ),
            Self::Auto => (
                "Auto",
                "Supported providers approve routine actions; others still ask.",
                "shield-check",
            ),
            Self::Full => (
                "Full access",
                "Allow commands and edits without prompts.",
                "shield-off",
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    Reachable,
    Unreachable,
    Expired,
}

/// `PeerLinkSummary`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerLink {
    pub environment_id: String,
    pub label: String,
    /// Tried in order.
    pub urls: Vec<String>,
    pub access: Access,
    pub linked_at: String,
    pub expires_at: String,
    pub last_reached_at: Option<String>,
    pub last_error: Option<String>,
    pub status: Status,
}

/// Worst first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Health {
    Expired,
    Failing(String),
    Unreachable(Option<String>),
    Reachable { expires_in_days: Option<i64> },
}

impl PeerLink {
    /// `peerLinkHealth`: a peer that answers but refused the last call is failing, not reachable.
    pub fn health(&self, now_ms: i64) -> Health {
        const WARNING_DAYS: i64 = 5;
        const DAY: i64 = 86_400_000;
        let left = crate::time::parse_iso_ms(&self.expires_at).map(|at| at - now_ms);
        if self.status == Status::Expired || left.is_some_and(|left| left <= 0) {
            return Health::Expired;
        }
        if self.status == Status::Unreachable {
            return Health::Unreachable(self.last_error.clone());
        }
        if let Some(error) = &self.last_error {
            return Health::Failing(error.clone());
        }
        let days = left.map(|left| (left + DAY - 1) / DAY);
        Health::Reachable {
            expires_in_days: days.filter(|days| *days <= WARNING_DAYS),
        }
    }
}

impl Health {
    /// `linkTroubleRank`.
    pub fn rank(&self) -> u8 {
        match self {
            Self::Expired => 0,
            Self::Failing(_) => 1,
            Self::Unreachable(_) => 2,
            Self::Reachable {
                expires_in_days: Some(_),
            } => 3,
            Self::Reachable { .. } => 4,
        }
    }

    /// `linkNeedsAttention`: anything but reachable with time left.
    pub fn needs_attention(&self) -> bool {
        self.rank() < 4
    }

    /// `healthLabel`.
    pub fn label(&self) -> String {
        match self {
            Self::Expired => "Expired".into(),
            Self::Failing(_) => "Failing".into(),
            Self::Unreachable(_) => "Not answering".into(),
            Self::Reachable {
                expires_in_days: Some(1),
            } => "Expires in 1 day".into(),
            Self::Reachable {
                expires_in_days: Some(days),
            } => format!("Expires in {days} days"),
            Self::Reachable { .. } => "Reachable".into(),
        }
    }

    /// `peerLinkStatusText`.
    pub fn text(&self) -> String {
        match self {
            Self::Expired => "Expired. Link it again with a new pairing code.".into(),
            Self::Unreachable(detail) => detail
                .clone()
                .unwrap_or_else(|| "Not answering right now.".into()),
            Self::Failing(detail) => detail.clone(),
            Self::Reachable {
                expires_in_days: Some(days),
            } => {
                let unit = if *days == 1 { "day" } else { "days" };
                format!("Expires in {days} {unit}. Link it again to renew.")
            }
            Self::Reachable { .. } => "Reachable".into(),
        }
    }
}
