//! Agents that go on working after their run settled: what they say then is kept, and a run is
//! offered for it (`bufferPostSettleWake`, `offerContinuationRun`).

use std::time::Duration;

use serde_json::Value;

use super::acp::Inbound;
use super::acp_flavor::Flavor;
use super::acp_tools;
use super::notification::Report;
use crate::orchestration::str_field;

/// `ACP_DEFERRED_FINALIZE_DEBOUNCE`.
pub const QUIET: Duration = Duration::from_secs(3);

/// Ends the kept messages a run was given.
pub const REPLAYED: &str = "_t3/wake/replayed";

/// `ACP_OPEN_REPLY_QUIET_LIMIT`.
const OPEN_REPLY_QUIET: Duration = Duration::from_mins(2);

/// What the registry flavor calls Antigravity's own CLI set up as a local ACP agent.
pub const AGY: &str = "agy";

/// How T3 knows that such work is over.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum EndOfWork {
    /// An ACP v2 agent reports its state (`followAgentWorkState`).
    State,
    /// Copilot's session events.
    Foreground,
    /// Nothing says so; the agent is quiet for a while (Hermes).
    Quiet,
    /// Quiet too, but each reply ends with a `usage_update` (`replyEndsWithUsageUpdate`): the agy
    /// CLI as a plain ACP agent.
    Reply,
    /// Antigravity's turn decides itself when it is over.
    Settled,
}

impl EndOfWork {
    pub fn of(flavor: &Flavor, initialize: &Value) -> Option<Self> {
        if flavor.kind == super::acp_flavor::FlavorKind::Antigravity {
            Some(Self::Settled)
        } else if !flavor.kind.is_registry() {
            None
        } else if initialize["protocolVersion"] == 2 {
            Some(Self::State)
        } else if flavor.kind == super::acp_flavor::FlavorKind::Copilot {
            Some(Self::Foreground)
        } else if initialize["agentInfo"]["name"] == "hermes-agent" {
            Some(Self::Quiet)
        } else if flavor.agent == AGY {
            Some(Self::Reply)
        } else {
            None
        }
    }

    /// Whether only silence ends the work.
    pub fn is_quiet(self) -> bool {
        matches!(self, Self::Quiet | Self::Reply)
    }

    /// How long the agent must be silent after `reply_open` or its end.
    pub fn silence(self, reply_open: bool) -> Duration {
        if self == Self::Reply && reply_open {
            OPEN_REPLY_QUIET
        } else {
            QUIET
        }
    }
}

/// Whether a reply is still open after `message`, `None` when it says nothing about that.
pub fn reply_open(root: &str, message: &Inbound) -> Option<bool> {
    let Inbound::Notification { method, params } = message else {
        return None;
    };
    if method != "session/update" || str_field(params, "sessionId") != Some(root) {
        return None;
    }
    if params["update"]["sessionUpdate"] == "usage_update" {
        return Some(false);
    }
    has_output(&params["update"]).then_some(true)
}

#[derive(Default)]
pub struct Wake {
    pub ends: Option<EndOfWork>,
    pub buffer: Vec<Inbound>,
    /// A run was asked for and has not started.
    pub offered: bool,
    /// The user stopped the last run: what the agent still says is dropped.
    pub stopped: bool,
    /// Whether the agent last said it works.
    pub working: Option<bool>,
    /// The `state_update` that ended its work.
    pub idle: Value,
    /// Background work that ended since the user's last message, by its native id.
    pub reports: Vec<(String, Report)>,
}

impl Wake {
    /// Reads the agent's own word on whether it works, with or without a run.
    pub fn note(&mut self, root: &str, message: &Inbound) {
        let Inbound::Notification { method, params } = message else {
            return;
        };
        if self.stopped {
            return;
        }
        if method == super::acp_copilot::FOREGROUND {
            self.working = params["working"].as_bool();
        } else if self.ends == Some(EndOfWork::State)
            && method == "session/update"
            && str_field(params, "sessionId") == Some(root)
        {
            let update = &params["update"];
            match str_field(update, "sessionUpdate") {
                Some("state_update") => {
                    self.working = Some(update["state"] != "idle");
                    self.idle = update.clone();
                }
                Some("user_message" | "user_message_chunk") => self.working = Some(true),
                _ => {}
            }
        }
    }

    /// Keeps what the agent says while no run is open, and returns whether it calls for a run.
    pub fn keep(&mut self, root: &str, message: Inbound) -> bool {
        let Some(ends) = self.ends else {
            return false;
        };
        let offers = match &message {
            Inbound::Notification { method, params }
                if method == "session/update" && str_field(params, "sessionId") == Some(root) =>
            {
                let update = &params["update"];
                let says = has_output(update);
                if ends == EndOfWork::State {
                    let starts = matches!(
                        str_field(update, "sessionUpdate"),
                        Some("user_message" | "user_message_chunk")
                    ) || (update["sessionUpdate"] == "state_update"
                        && update["state"] == "running");
                    (says || starts).then_some(true)
                } else {
                    (says && !is_chatter(update)).then(|| calls_for_run(update))
                }
            }
            _ => None,
        };
        match offers {
            Some(offers) if !self.stopped => {
                self.buffer.push(message);
                offers
            }
            _ => false,
        }
    }

    /// A reply can end before the run it calls for starts; its end is given to that run with it.
    pub fn keep_end_of_reply(&mut self, root: &str, message: &Inbound) {
        if let Inbound::Notification { method, params } = message
            && method == "session/update"
            && str_field(params, "sessionId") == Some(root)
            && params["update"]["sessionUpdate"] == "usage_update"
            && !self.buffer.is_empty()
        {
            self.buffer.push(Inbound::Notification {
                method: method.clone(),
                params: params.clone(),
            });
        }
    }

    /// Whether what is kept is worth a run by itself.
    pub fn calls_for_run(&self) -> bool {
        self.buffer.iter().any(|message| match message {
            Inbound::Notification { params, .. } => calls_for_run(&params["update"]),
            _ => false,
        })
    }

    /// Whether a question asked while no run is open gets a run of its own.
    pub fn takes_requests(&self) -> bool {
        matches!(
            self.ends,
            Some(EndOfWork::State | EndOfWork::Settled | EndOfWork::Reply)
        ) && !self.stopped
    }

    /// Whether the agent has work that its process must stay up for.
    pub fn pending(&self) -> bool {
        self.offered
            || !self.buffer.is_empty()
            || (self.ends == Some(EndOfWork::State) && self.working == Some(true))
    }
}

/// The state that ends an ACP v2 agent's work.
pub fn idle_state(root: &str, message: &Inbound) -> Option<Value> {
    let Inbound::Notification { params, .. } = message else {
        return None;
    };
    let update = &params["update"];
    (str_field(params, "sessionId") == Some(root)
        && update["sessionUpdate"] == "state_update"
        && update["state"] == "idle")
        .then(|| update.clone())
}

/// `acpRootSessionUpdateIngestsOutput`.
pub fn has_output(update: &Value) -> bool {
    let shown =
        |content: &Value| acp_tools::display_text(content).is_some_and(|text| !text.is_empty());
    match str_field(update, "sessionUpdate") {
        Some("agent_message_chunk" | "agent_thought_chunk") => shown(&update["content"]),
        Some("agent_message" | "agent_thought") => update["content"]
            .as_array()
            .is_some_and(|content| content.iter().any(shown)),
        Some(
            "tool_call"
            | "tool_call_update"
            | "plan"
            | "plan_update"
            | "plan_removed"
            | "compaction_update"
            | "compaction_summary_chunk",
        ) => true,
        _ => false,
    }
}

/// Blank text and an agent's echo of a monitor event call for nothing (`acpPostSettleWakeEvidence`).
fn is_chatter(update: &Value) -> bool {
    if update["sessionUpdate"] != "agent_message_chunk" {
        return false;
    }
    let Some(text) = update["content"]["text"].as_str().map(str::trim) else {
        return false;
    };
    let lower = text.to_ascii_lowercase();
    text.is_empty()
        || lower
            .strip_prefix("<monitor-event")
            .is_some_and(|rest| rest.starts_with(char::is_whitespace))
}

/// `acpPostSettleContinuationOfferEvidence`: a reply or a tool that ended.
pub(super) fn calls_for_run(update: &Value) -> bool {
    match str_field(update, "sessionUpdate") {
        Some("agent_message_chunk") => true,
        Some("tool_call" | "tool_call_update") => {
            matches!(str_field(update, "status"), Some("completed" | "failed"))
        }
        _ => false,
    }
}
