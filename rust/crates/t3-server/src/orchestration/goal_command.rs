//! `/goal` control messages and which providers take them.

use serde_json::{Map, Value};

use super::commands::instance_driver;
use super::engine::Refusal;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoalCommand {
    Show,
    Clear,
    Pause,
    Resume,
    Set(String),
}

/// `parseGoalCommand`: messages with attachments are ordinary prompts.
pub fn parse(text: &str, attachments: usize) -> Option<GoalCommand> {
    let rest = text.trim().strip_prefix("/goal")?;
    if attachments > 0 || !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let argument = rest.trim();
    Some(match argument.to_lowercase().as_str() {
        "" | "edit" => GoalCommand::Show,
        "clear" => GoalCommand::Clear,
        "pause" => GoalCommand::Pause,
        "resume" => GoalCommand::Resume,
        _ => GoalCommand::Set(argument.to_owned()),
    })
}

/// The command, for a provider that runs `/goal` natively (`goalDriverFor`).
pub fn native(
    settings: &Map<String, Value>,
    instance: &str,
    text: &str,
    attachments: usize,
) -> Option<GoalCommand> {
    let command = parse(text, attachments)?;
    let runs_goals = match instance_driver(settings, instance).as_str() {
        "codex" | "claudeAgent" => true,
        "opencode" => crate::provider::opencode1_server::runs_goals(instance),
        "antigravity" => crate::provider::antigravity::runs_goals(instance),
        _ => false,
    };
    runs_goals.then_some(command)
}

/// `ensureGoalCommandSupported`: an unsupported control would become a new objective.
pub fn ensure_supported(
    settings: &Map<String, Value>,
    instance: &str,
    text: &str,
    attachments: usize,
) -> Result<(), Refusal> {
    let driver = instance_driver(settings, instance);
    match (parse(text, attachments), driver.as_str()) {
        (Some(command), "antigravity")
            if !matches!(command, GoalCommand::Set(_))
                && crate::provider::antigravity::runs_goals(instance) =>
        {
            Err(Refusal(
                "Antigravity accepts /goal followed by an objective. Interrupt the running turn, then ask Antigravity to stop the current goal.".into(),
            ))
        }
        (Some(GoalCommand::Pause | GoalCommand::Resume), "claudeAgent") => Err(Refusal(
            "Claude goals cannot be paused or resumed. Send /goal clear to remove the goal.".into(),
        )),
        _ => Ok(()),
    }
}

impl GoalCommand {
    /// `goalCommandStopsActiveRun`: it starts or replaces goal work, or ends the goal driving the
    /// run.
    pub fn stops_active_run(&self, goal: &Value) -> bool {
        match self {
            Self::Set(_) | Self::Resume => true,
            Self::Clear | Self::Pause => goal["status"] == "active",
            Self::Show => false,
        }
    }
}
