//! Why an operation on a browser tab failed, and how the agent hears of it (`toOperationError`).

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

use crate::browser;

#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    Operation {
        tag: &'static str,
        message: String,
        detail: Option<Value>,
    },
    /// `BrowserControlInterrupted`
    Interrupted {
        message: String,
        reason: Option<&'static str>,
    },
    Browser(browser::Error),
    TabNotFound,
    /// The tab's browser could not start.
    Launch(Box<Self>),
    /// What the host lacks to run the browser, and the command that fixes it.
    HostSetup {
        need: &'static str,
        command: String,
        message: String,
    },
    /// The browser is not installed yet, or cannot be.
    Unavailable(String),
    Other(String),
}

pub type Result<T> = std::result::Result<T, Failure>;

impl From<browser::Error> for Failure {
    fn from(error: browser::Error) -> Self {
        Self::Browser(error)
    }
}

pub fn execution(message: impl Into<String>) -> Failure {
    operation("PreviewAutomationExecutionError", message)
}

pub fn operation(tag: &'static str, message: impl Into<String>) -> Failure {
    Failure::Operation {
        tag,
        message: message.into(),
        detail: None,
    }
}

pub fn detailed(tag: &'static str, message: impl Into<String>, detail: Value) -> Failure {
    Failure::Operation {
        tag,
        message: message.into(),
        detail: Some(detail),
    }
}

pub fn interrupted(message: impl Into<String>, reason: &'static str) -> Failure {
    Failure::Interrupted {
        message: message.into(),
        reason: Some(reason),
    }
}

/// Playwright says why an element was not ready in its call log, below the first line.
pub fn with_reason(message: &str, error: &browser::Error) -> String {
    match &error.reason {
        Some(reason) => format!("{message} Playwright last saw: {reason}."),
        None => message.to_owned(),
    }
}

impl Failure {
    pub fn message(&self) -> String {
        match self {
            Self::Operation { message, .. }
            | Self::Interrupted { message, .. }
            | Self::HostSetup { message, .. }
            | Self::Unavailable(message)
            | Self::Other(message) => message.clone(),
            Self::Browser(error) => error.message.clone(),
            Self::TabNotFound => "The server preview tab does not exist.".to_owned(),
            Self::Launch(_) => "The server preview browser could not start.".to_owned(),
        }
    }

    pub fn is_timeout(&self) -> bool {
        matches!(self, Self::Browser(error) if error.is_timeout())
    }

    /// The error as an operation reports it; `timeout` is told when a browser call ran out of it.
    pub fn into_operation(self, timeout: Option<u128>) -> Self {
        static SELECTOR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("(?i)while parsing selector|Unknown engine|Unexpected token")
                .expect("valid pattern")
        });
        static EDITABLE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new("(?i)not an <input>|not editable|not an editable").expect("valid pattern")
        });
        let message = match &self {
            Self::Operation { .. } => return self,
            Self::Interrupted { message, reason } => {
                return Self::Operation {
                    tag: "PreviewAutomationControlInterruptedError",
                    message: message.clone(),
                    detail: reason.map(|reason| json!(reason)),
                };
            }
            Self::Browser(error) if error.is_timeout() => {
                return Self::Operation {
                    tag: "PreviewAutomationTimeoutError",
                    message: with_reason(error.first_line(), error),
                    detail: timeout.map(|timeout| json!({"timeoutMs": timeout})),
                };
            }
            other => other.message(),
        };
        let first = message.split('\n').next().unwrap_or_default();
        let tag = if SELECTOR.is_match(&message) {
            "PreviewAutomationInvalidSelectorError"
        } else if EDITABLE.is_match(&message) {
            "PreviewAutomationTargetNotEditableError"
        } else {
            "PreviewAutomationExecutionError"
        };
        operation(tag, first)
    }
}
