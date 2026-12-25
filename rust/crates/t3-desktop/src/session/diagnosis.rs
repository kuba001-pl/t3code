//! What failed on the way to a machine, and what to try (`connection/diagnosis.ts`, over a direct
//! address: this client has no T3 Connect routes).

use std::time::SystemTime;

use t3_client::{ConnectError, ConnectionStatus, FailureCause, FailureReason};

use super::Machine;
use crate::i18n::t;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Hop {
    Failed,
    Unchecked,
}

pub struct Diagnosis {
    /// Names the part that failed.
    pub headline: String,
    pub hops: Vec<(String, Hop)>,
    pub steps: Vec<String>,
    pub facts: Vec<(&'static str, String)>,
    pub retry_at: Option<SystemTime>,
    pub attempt: u32,
    pub trace_id: Option<String>,
}

impl Machine {
    /// `presentConnectionDiagnosis`: `None` while it is connected, off, or has not failed.
    pub fn diagnosis(&self) -> Option<Diagnosis> {
        let (failure, attempt, retry_at) = match &self.status {
            ConnectionStatus::Blocked(failure) => (failure, 0, None),
            ConnectionStatus::Reconnecting {
                failure: Some(failure),
                attempt,
                retry_at,
            } => (failure, *attempt, *retry_at),
            _ => return None,
        };
        // "Client not supported" says it all; pairing again or waiting would not help.
        if failure.reason == FailureReason::Unsupported {
            return None;
        }
        let host = self.environment_label();
        let mut facts = Vec::new();
        let mut fact = |label, value: Option<String>| {
            facts.extend(value.map(|value| (label, value)));
        };
        let cause = (failure.cause).map_or(failure.reason.as_str(), FailureCause::as_str);
        fact(t("Cause"), Some(cause.into()));
        fact(t("HTTP status"), failure.http_status.map(|s| s.to_string()));
        fact(t("Attempts"), (attempt > 0).then(|| attempt.to_string()));
        fact(
            t("Next retry"),
            retry_at.map(|at| crate::time::iso_from_ms(crate::time::unix_ms(at))),
        );
        fact(
            t("Route"),
            Some(crate::i18n::meaning(0xbb65_b41e_1b95_fb8b, "Direct").into()),
        );
        fact(t("App version"), Some(env!("CARGO_PKG_VERSION").into()));
        fact(t("Host version"), self.server_version().map(str::to_owned));
        fact(t("Error"), Some(failure.detail.clone()));
        fact(t("Trace ID"), failure.trace_id.clone());
        // This device's own part was not probed when the failure did not say where it was.
        Some(Diagnosis {
            headline: headline(host, failure),
            hops: vec![
                (t("This device").into(), Hop::Unchecked),
                (tr!("T3 Code on {host}", host), Hop::Failed),
            ],
            steps: steps(host, failure),
            facts,
            retry_at,
            attempt,
            trace_id: failure.trace_id.clone(),
        })
    }
}

impl Diagnosis {
    /// `connectionDiagnosisText`: one plain-text block for bug reports.
    pub fn text(&self, host: &str) -> String {
        let hop = |(label, result): &(String, Hop)| {
            let mark = match result {
                Hop::Failed => "FAILED",
                Hop::Unchecked => "not checked",
            };
            format!("{label}: {mark}")
        };
        let mut lines = vec![
            format!("T3 Code connection to {host}: {}", self.headline),
            String::new(),
        ];
        lines.extend(self.hops.iter().map(hop));
        lines.push(String::new());
        lines.extend((self.facts.iter()).map(|(label, value)| format!("{label}: {value}")));
        lines.join("\n")
    }
}

fn headline(host: &str, failure: &ConnectError) -> String {
    match (failure.cause, failure.reason) {
        (Some(FailureCause::ApprovalPending), _) => {
            tr!("{host} is waiting for someone to approve this device", host)
        }
        (Some(FailureCause::SessionExpired), _) => {
            tr!("This device's session on {host} expired", host)
        }
        (Some(FailureCause::SessionRevoked), _) => {
            tr!("This device's access to {host} was revoked", host)
        }
        (Some(FailureCause::MissingCredential), _) => {
            tr!(
                "T3 Code on {host} did not receive this device's sign-in",
                host
            )
        }
        (None, FailureReason::Permission) => {
            tr!(
                "This device does not have permission to access {host}",
                host
            )
        }
        (None, FailureReason::Authentication) => {
            tr!("T3 Code on {host} did not accept this device", host)
        }
        (None, _) => tr!("T3 Code on {host} did not answer", host),
    }
}

fn steps(host: &str, failure: &ConnectError) -> Vec<String> {
    match (failure.cause, failure.reason) {
        (Some(FailureCause::ApprovalPending), _) => vec![
            tr!(
                "On a device already connected to {host}, open Settings > Sharing & access and approve this device.",
                host
            ),
            tr!(
                "Or run `t3 auth connect-device approve {code}` on {host}.",
                code = "<code>",
                host
            ),
        ],
        (Some(FailureCause::SessionExpired), _) => vec![tr!(
            "This device's session on {host} expired. Pair it again with a new pairing link from {host}.",
            host
        )],
        (Some(FailureCause::SessionRevoked), _) => vec![tr!(
            "This device's access to {host} was revoked. Pair it again with a new pairing link from {host}.",
            host
        )],
        (Some(FailureCause::MissingCredential), _) => vec![tr!(
            "Check whether a reverse proxy in front of {host} is stripping the Authorization header, or pair this device again with a new pairing link from {host}.",
            host
        )],
        (None, FailureReason::Permission) => vec![tr!(
            "This device's sign-in to {host} does not grant the required access. Pair it again with a pairing link from {host} that grants the needed permissions.",
            host
        )],
        (None, FailureReason::Authentication) => vec![tr!(
            "This device's sign-in to {host} expired or was revoked. Pair it again with a new pairing link from {host}.",
            host
        )],
        (None, _) => vec![
            tr!("Make sure T3 Code is running on {host}.", host),
            t("Retry. If it keeps failing, copy the diagnostics.").into(),
        ],
    }
}
