//! Which frames answer the prompt T3 sent. Claude can run a turn of its own (a wake) before it
//! reads a queued prompt, so on CLIs that echo prompt uuids the root's frames wait for the echo.

use std::collections::HashSet;

use serde_json::Value;

/// What this process showed about echoing prompts (`promptEchoMode`).
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum EchoMode {
    #[default]
    Unknown,
    Acknowledged,
    /// The echo comes before the prompt's first root frame.
    Early,
    ResultOnly,
}

pub(crate) enum Gate {
    Pass(Value),
    /// These frames were waiting; the last is the one just read.
    Release(Vec<Value>),
    Held,
    /// Another turn's result; `true` when it answered a task notification.
    OtherTurn(bool),
    /// A whole wake turn Claude ran before the prompt.
    Wake(Vec<Value>),
    /// Claude finished the prompt without starting a turn for it.
    NeverStarted,
}

#[derive(Default)]
pub(crate) struct PromptGate {
    /// `None` once the prompt was echoed, and for a turn that sent none.
    prompt: Option<String>,
    started: bool,
    gated: usize,
    held: Vec<Value>,
}

fn is_root(message: &Value) -> bool {
    message["parent_tool_use_id"].is_null()
}

/// `isClaudeRootTurnFrame`.
pub(crate) fn is_root_turn_frame(message: &Value) -> bool {
    match message["type"].as_str() {
        Some("system") => message["subtype"] == "init",
        Some("user" | "assistant" | "stream_event") => is_root(message),
        _ => false,
    }
}

/// `isClaudeEmptyTaskNotificationSuccess`: a lifecycle result that ends no turn.
pub(crate) fn is_empty_notification_success(message: &Value) -> bool {
    message["type"] == "result"
        && message["origin"]["kind"] == "task-notification"
        && message["subtype"] == "success"
        && message["is_error"] != true
        && message["num_turns"] == 0
        && message["result"].as_str().unwrap_or_default().is_empty()
        && message["api_error_status"].is_null()
}

impl PromptGate {
    pub(crate) fn new(prompt: Option<String>) -> Self {
        Self {
            prompt,
            ..Self::default()
        }
    }

    /// Frames still waiting, once nothing more can decide them.
    pub(crate) fn release(&mut self) -> Vec<Value> {
        self.prompt = None;
        std::mem::take(&mut self.held)
    }

    fn holds_call(&self, message: &Value) -> bool {
        let named = [
            &message["parent_tool_use_id"],
            if message["type"] == "system" {
                &message["tool_use_id"]
            } else {
                &Value::Null
            },
        ];
        self.held
            .iter()
            .filter(|frame| frame["type"] == "assistant" && is_root(frame))
            .filter_map(|frame| frame["message"]["content"].as_array())
            .flatten()
            .filter_map(|block| block["id"].as_str())
            .any(|id| named.iter().any(|name| name.as_str() == Some(id)))
    }

    pub(crate) fn admit(
        &mut self,
        mode: &mut EchoMode,
        steers: &HashSet<String>,
        message: Value,
    ) -> Gate {
        let Some(prompt) = self.prompt.clone() else {
            return Gate::Pass(message);
        };
        let is_result = message["type"] == "result";
        let (echoed, _) = super::claude::steer_acceptance(&message);
        let lifecycle = message["type"] == "command_lifecycle";
        if !lifecycle && echoed.contains(&prompt) {
            if matches!(mode, EchoMode::Unknown | EchoMode::Acknowledged) {
                *mode = if !is_result && self.gated == 0 {
                    EchoMode::Early
                } else {
                    EchoMode::ResultOnly
                };
            }
            let mut frames = self.release();
            frames.push(message);
            return Gate::Release(frames);
        }
        if lifecycle && message["command_uuid"].as_str() == Some(prompt.as_str()) {
            if *mode == EchoMode::Unknown {
                *mode = EchoMode::Acknowledged;
            }
            match message["state"].as_str() {
                Some("started") => self.started = true,
                Some("completed") if !self.started => return Gate::NeverStarted,
                _ => {}
            }
        }
        // Claude waits on a permission answer, so the output it follows shows now.
        if message["type"] == "control_request"
            && message["request"]["subtype"] == "can_use_tool"
            && message["request"]["tool_name"] != "ExitPlanMode"
            && !self.held.is_empty()
        {
            let mut frames = self.release();
            frames.push(message);
            return Gate::Release(frames);
        }
        let gated = is_result
            || (matches!(
                message["type"].as_str(),
                Some("assistant" | "stream_event" | "user")
            ) && is_root(&message));
        if !gated {
            if self.holds_call(&message) {
                self.held.push(message);
                return Gate::Held;
            }
            return Gate::Pass(message);
        }
        self.gated += 1;
        let foreign = is_result
            && if echoed.is_empty() {
                *mode != EchoMode::Unknown
                    && message["origin"]["kind"]
                        .as_str()
                        .is_some_and(|kind| kind != "human")
            } else {
                !echoed.iter().any(|uuid| steers.contains(uuid))
            };
        if foreign {
            self.gated = 0;
            if message["num_turns"] == 0 {
                return Gate::Held;
            }
            let mut frames = std::mem::take(&mut self.held);
            if *mode == EchoMode::Early {
                frames.push(message);
                return Gate::Wake(frames);
            }
            return Gate::OtherTurn(message["origin"]["kind"] == "task-notification");
        }
        if *mode != EchoMode::Early {
            return Gate::Pass(message);
        }
        if !is_result {
            self.held.push(message);
            return Gate::Held;
        }
        let mut frames = self.release();
        frames.push(message);
        Gate::Release(frames)
    }
}

/// How a continuation run takes the frames of the wake it shows.
#[derive(Default)]
pub(crate) struct WakeReplay {
    pub(crate) frames: std::collections::VecDeque<Value>,
    /// No result is coming for these frames, so the run ends with them and this status.
    pub(crate) ends: Option<&'static str>,
}

/// Results replay last, so frames after one still belong to the run; an empty turn's result does
/// not settle the turn that started after it.
pub(crate) fn drain_wake(
    drained: Vec<Value>,
    absorbed: bool,
    is_cut_off: bool,
    opaque: impl Fn(&str) -> bool,
) -> WakeReplay {
    let is_result = |frame: &Value| frame["type"] == "result";
    let last = drained.iter().rposition(is_result);
    let empty_before_next = last.is_some_and(|at| {
        let tail = &drained[at];
        tail["num_turns"] == 0
            && tail["is_error"] != true
            && tail["subtype"] == "success"
            && tail["api_error_status"].is_null()
            && drained[at + 1..]
                .iter()
                .any(|frame| frame["type"] == "system" && frame["subtype"] == "init")
    });
    let settles = drained
        .iter()
        .rposition(|frame| is_result(frame) && !is_empty_notification_success(frame))
        .or(last)
        .filter(|_| !empty_before_next)
        .map(|at| drained[at].clone());
    let started = drained.iter().any(is_root_turn_frame);
    let notified = drained.iter().any(|frame| {
        frame["type"] == "system"
            && frame["subtype"] == "task_notification"
            && frame["task_id"].as_str().is_some_and(&opaque)
    });
    let ends = if settles.is_some() {
        None
    } else if drained.is_empty() || absorbed || (notified && !started) {
        Some("completed")
    } else {
        (is_cut_off && started).then_some("interrupted")
    };
    let mut frames: std::collections::VecDeque<Value> = drained
        .into_iter()
        .filter(|frame| !is_result(frame))
        .collect();
    frames.extend(settles);
    WakeReplay { frames, ends }
}
