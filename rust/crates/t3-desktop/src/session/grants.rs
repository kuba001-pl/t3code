//! What this app's credential for a machine may do there (`state/session.ts`). Every control that
//! writes asks it first; the server decides again.

use std::time::Duration;

use gpui_kit::{Context, Task};
use t3_client::t3_protocol::http::AuthSessionState;
use t3_client::t3_protocol::shell::ServerKey;

use super::Session;
use super::machine::Machine;
use crate::bridge;

const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_LAST: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Grants {
    #[default]
    Unknown,
    /// The machine did not answer; it is asked again.
    Failed,
    Known(Box<AuthSessionState>),
}

impl Grants {
    pub fn is_signed_in(&self) -> bool {
        matches!(self, Self::Known(session) if session.authenticated)
    }

    /// `sessionGrantsScope`: servers from before the finer scopes granted them with a broader one.
    pub fn allow(&self, scope: &str) -> bool {
        let Self::Known(session) = self else {
            return false;
        };
        let has = |list: Option<&Vec<String>>, scope: &str| {
            list.is_some_and(|held| held.iter().any(|held| held == scope))
        };
        if !session.authenticated {
            return false;
        }
        if session.permissions.is_some() {
            return has(session.permissions.as_ref(), scope);
        }
        if has(session.scopes.as_ref(), scope) {
            return true;
        }
        if session.auth.server_update_scope.is_some() {
            return false;
        }
        let parent = match scope {
            "filesystem:read" | "diagnostics:read" => "orchestration:read",
            "settings:write"
            | "providers:manage"
            | "environment:maintain"
            | "preview:operate"
            | "source-control:write"
            | "filesystem:write" => "orchestration:operate",
            "terminal:read" => "terminal:operate",
            _ => return false,
        };
        has(session.scopes.as_ref(), parent)
    }

    /// The machine has answered, and without the scope.
    pub fn deny(&self, scope: &str) -> bool {
        matches!(self, Self::Known(_)) && !self.allow(scope)
    }
}

impl Machine {
    pub fn may(&self, scope: &str) -> bool {
        self.grants.allow(scope)
    }

    /// `AuthOrchestrationOperateScope`: whether this app may change its threads.
    pub fn may_operate(&self) -> bool {
        self.may("orchestration:operate")
    }
}

impl Session {
    /// Asks a machine what this app may do there, until it answers.
    pub(super) fn read_grants(&self, key: ServerKey, cx: &mut Context<Self>) -> Option<Task<()>> {
        let (base, token) = self.machine(key).media()?.clone();
        Some(cx.spawn(async move |this, cx| {
            let mut wait = RETRY_FIRST;
            loop {
                let (base, token) = (base.clone(), token.clone());
                let request = bridge::spawn(async move {
                    t3_client::http::auth_session(&base, &token).await.ok()
                });
                let grants = request
                    .await
                    .flatten()
                    .map_or(Grants::Failed, |session| Grants::Known(Box::new(session)));
                let is_known = grants != Grants::Failed;
                let kept = this.update(cx, |this, cx| {
                    if this.machine(key).grants != grants {
                        this.machine_mut(key).grants = grants;
                        this.config_version += 1;
                        cx.notify();
                    }
                });
                if is_known || kept.is_err() {
                    return;
                }
                cx.background_executor().timer(wait).await;
                wait = (wait * 2).min(RETRY_LAST);
            }
        }))
    }
}
