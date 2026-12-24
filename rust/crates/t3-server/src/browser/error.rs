//! What a browser operation fails with. The texts are Playwright's: T3 shows their first line.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    Timeout,
    /// The page's own script threw.
    Script,
    /// The page, its session or the whole browser is gone.
    Closed,
    /// An element problem that waiting cannot solve.
    Dom,
    Selector,
    Protocol,
    /// A dialog or a navigation holds the frame, so an evaluation would hang.
    Stalled,
    /// A navigation that ended without its document, and which one it was.
    Aborted(Option<String>),
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub kind: Kind,
    pub message: String,
    /// Why the element was last found not to be ready, from the call log of a timeout.
    pub reason: Option<String>,
}

pub type Result<T> = std::result::Result<T, Error>;

const CLOSED: &str = "Target page, context or browser has been closed";

impl Error {
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            reason: None,
        }
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self::new(Kind::Other, message)
    }

    pub fn dom(message: impl Into<String>) -> Self {
        Self::new(Kind::Dom, message)
    }

    pub fn closed() -> Self {
        Self::new(Kind::Closed, CLOSED)
    }

    pub fn crashed() -> Self {
        Self::new(Kind::Closed, "Target crashed ")
    }

    /// The error as the call named `api` reports it.
    pub fn named(mut self, api: &str) -> Self {
        self.message = format!("{api}: {}", self.message);
        self
    }

    pub fn is_timeout(&self) -> bool {
        self.kind == Kind::Timeout
    }

    /// `isNonRetriableError`: trying the same step again cannot help.
    pub fn is_final(&self) -> bool {
        matches!(
            self.kind,
            Kind::Script | Kind::Closed | Kind::Dom | Kind::Selector | Kind::Timeout
        )
    }

    pub fn first_line(&self) -> &str {
        self.message.split('\n').next().unwrap_or_default()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}
