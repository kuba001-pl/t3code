//! `McpSessionRegistry` (`apps/server/src/mcp/McpSessionRegistry.ts`): the thread-bound `/mcp`
//! credentials of the agents T3 Code launches. A credential is 32 random bytes in base64url, kept
//! only as its SHA-256 in this server's memory, so a restart ends every one. It stops working
//! after a day without use; use (or [`Registry::touch`] from a provider turn) keeps it alive, and
//! an idle one stays on record until revoked so a touch can bring it back.
//!
//! `t3 mcp-token --thread` runs in another process, so it stages its credential in
//! `statev2.sqlite`; the server adopts a staged credential on first use, if it was staged since
//! the server started.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::time;

/// `DEFAULT_LIVENESS_WINDOW_MS`.
pub const LIVENESS_WINDOW_MS: i64 = 24 * 60 * 60 * 1000;

/// `McpThreadInvocationScope`: whom a credential speaks for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadCredential {
    pub provider_session_id: String,
    pub thread_id: String,
    pub provider_instance_id: String,
    /// `McpCapability` names: `device`, `preview`, `orchestration`, ...
    pub capabilities: Vec<String>,
    pub subagent: bool,
    pub issued_at_ms: i64,
}

/// A wall and a monotonic reading; the larger elapsed one wins, so stepping the wall clock back
/// cannot extend a credential and time the host sleeps still counts.
#[derive(Clone, Copy)]
struct Alive {
    wall_ms: i64,
    monotonic_ms: i64,
}

fn idle_ms(since: Alive, now: Alive) -> i64 {
    (now.wall_ms - since.wall_ms).max(now.monotonic_ms - since.monotonic_ms)
}

struct Record {
    scope: ThreadCredential,
    last_alive: Alive,
    /// Set when a request finds it idle; only `touch` clears it.
    expired: bool,
}

pub struct Registry {
    records: Mutex<HashMap<String, Record>>,
    started: Instant,
    started_at_ms: i64,
    /// Test clock offset, added to both readings.
    skew_ms: AtomicI64,
}

impl Default for Registry {
    fn default() -> Self {
        Self::new()
    }
}

impl Registry {
    pub fn new() -> Self {
        Self {
            records: Mutex::default(),
            started: Instant::now(),
            started_at_ms: time::now_ms(),
            skew_ms: AtomicI64::new(0),
        }
    }

    fn now(&self) -> Alive {
        let skew = self.skew_ms.load(Ordering::Relaxed);
        Alive {
            wall_ms: time::now_ms() + skew,
            monotonic_ms: i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX)
                + skew,
        }
    }

    fn records(&self) -> std::sync::MutexGuard<'_, HashMap<String, Record>> {
        self.records
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Issues a credential for `scope` and returns its raw token.
    pub fn issue(&self, scope: ThreadCredential) -> String {
        let token = new_token();
        self.insert(&token_hash(&token), scope);
        token
    }

    fn insert(&self, hash: &str, scope: ThreadCredential) {
        let last_alive = self.now();
        self.records().insert(
            hash.to_owned(),
            Record {
                scope,
                last_alive,
                expired: false,
            },
        );
    }

    /// The scope `token` speaks for, unless unknown, revoked or idle past the window.
    pub fn resolve(&self, token: &str) -> Option<ThreadCredential> {
        if token.is_empty() {
            return None;
        }
        let hash = token_hash(token);
        let alive = self.now();
        let mut records = self.records();
        let record = records.get_mut(&hash)?;
        if record.expired {
            return None;
        }
        if idle_ms(record.last_alive, alive) > LIVENESS_WINDOW_MS {
            record.expired = true;
            return None;
        }
        record.last_alive = alive;
        Some(record.scope.clone())
    }

    /// A provider turn in `thread_id` keeps its credentials alive, idle ones included.
    pub fn touch(&self, thread_id: &str) {
        let alive = self.now();
        for record in self.records().values_mut() {
            if record.scope.thread_id == thread_id {
                record.last_alive = alive;
                record.expired = false;
            }
        }
    }

    pub fn revoke_provider_session(&self, provider_session_id: &str) {
        self.records()
            .retain(|_, r| r.scope.provider_session_id != provider_session_id);
    }

    pub fn revoke_thread(&self, thread_id: &str) {
        self.records().retain(|_, r| r.scope.thread_id != thread_id);
    }

    pub fn revoke_all(&self) {
        self.records().clear();
    }

    /// Stages a credential for the running server from another process (`t3 mcp-token`).
    pub fn stage(connection: &Connection, scope: &ThreadCredential) -> rusqlite::Result<String> {
        create_stage_table(connection)?;
        let token = new_token();
        let scope_json = serde_json::to_string(scope).expect("a scope serializes");
        connection.execute(
            "INSERT INTO mcp_staged_thread_credentials (token_hash, scope, staged_at) VALUES (?1, ?2, ?3)",
            params![token_hash(&token), scope_json, time::now_ms()],
        )?;
        Ok(token)
    }

    /// Adopts the staged credential `token` names, once: one staged before this server started
    /// is dropped, as a restart ends credentials. Run on the writer connection.
    pub fn adopt(
        &self,
        connection: &Connection,
        token: &str,
    ) -> rusqlite::Result<Option<ThreadCredential>> {
        if !looks_like_token(token) {
            return Ok(None);
        }
        create_stage_table(connection)?;
        let hash = token_hash(token);
        let staged: Option<(String, i64)> = connection
            .query_row(
                "SELECT scope, staged_at FROM mcp_staged_thread_credentials WHERE token_hash = ?1",
                params![hash],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((scope, staged_at)) = staged else {
            return Ok(None);
        };
        connection.execute(
            "DELETE FROM mcp_staged_thread_credentials WHERE token_hash = ?1 OR staged_at < ?2",
            params![hash, self.started_at_ms],
        )?;
        let Ok(scope) = serde_json::from_str::<ThreadCredential>(&scope) else {
            return Ok(None);
        };
        if staged_at < self.started_at_ms {
            return Ok(None);
        }
        self.insert(&hash, scope);
        Ok(self.resolve(token))
    }

    #[cfg(test)]
    fn advance(&self, ms: i64) {
        self.skew_ms.fetch_add(ms, Ordering::Relaxed);
    }
}

fn create_stage_table(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS mcp_staged_thread_credentials (
            token_hash TEXT PRIMARY KEY,
            scope TEXT NOT NULL,
            staged_at INTEGER NOT NULL
        )",
    )
}

/// `tokenFromBytes(randomBytes(32))`.
fn new_token() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("the OS has randomness");
    URL_SAFE_NO_PAD.encode(bytes)
}

/// The shape [`new_token`] gives: 43 base64url characters.
pub fn looks_like_token(token: &str) -> bool {
    token.len() == 43
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(thread: &str, session: &str) -> ThreadCredential {
        ThreadCredential {
            provider_session_id: session.into(),
            thread_id: thread.into(),
            provider_instance_id: "codex".into(),
            capabilities: vec!["orchestration".into(), "device".into()],
            subagent: false,
            issued_at_ms: time::now_ms(),
        }
    }

    #[test]
    fn tokens_are_opaque_and_revocable() {
        let registry = Registry::new();
        let token = registry.issue(scope("thread-1", "psid-1"));
        assert!(looks_like_token(&token));
        assert_eq!(registry.resolve(&token).unwrap().thread_id, "thread-1");
        assert!(registry.resolve("").is_none());
        assert!(registry.resolve(&new_token()).is_none());

        let other = registry.issue(scope("thread-1", "psid-2"));
        registry.revoke_provider_session("psid-1");
        assert!(registry.resolve(&token).is_none());
        assert!(registry.resolve(&other).is_some());
        registry.revoke_thread("thread-1");
        assert!(registry.resolve(&other).is_none());

        let third = registry.issue(scope("thread-2", "psid-3"));
        registry.revoke_all();
        assert!(registry.resolve(&third).is_none());
    }

    #[test]
    fn idle_credentials_expire_until_a_turn_touches_them() {
        let registry = Registry::new();
        let token = registry.issue(scope("thread-1", "psid-1"));
        registry.advance(LIVENESS_WINDOW_MS - 1);
        assert!(registry.resolve(&token).is_some(), "use keeps it alive");
        registry.advance(LIVENESS_WINDOW_MS - 1);
        assert!(registry.resolve(&token).is_some());
        registry.advance(LIVENESS_WINDOW_MS + 1);
        assert!(registry.resolve(&token).is_none());
        // Expired stays expired, whatever the clocks do, until a touch.
        registry.skew_ms.store(0, Ordering::Relaxed);
        assert!(registry.resolve(&token).is_none());
        registry.touch("thread-1");
        assert!(registry.resolve(&token).is_some());
    }

    #[test]
    fn adopts_a_credential_staged_since_it_started_once() {
        let connection = Connection::open_in_memory().unwrap();
        let registry = Registry::new();
        let token = Registry::stage(&connection, &scope("thread-1", "psid-1")).unwrap();
        assert!(registry.resolve(&token).is_none());
        let adopted = registry.adopt(&connection, &token).unwrap().unwrap();
        assert_eq!(adopted.thread_id, "thread-1");
        assert!(registry.resolve(&token).is_some());
        // The stage is consumed.
        assert!(
            Registry::new()
                .adopt(&connection, &token)
                .unwrap()
                .is_none()
        );

        let stale = Registry::stage(&connection, &scope("thread-2", "psid-2")).unwrap();
        connection
            .execute(
                "UPDATE mcp_staged_thread_credentials SET staged_at = staged_at - 60000",
                [],
            )
            .unwrap();
        assert!(registry.adopt(&connection, &stale).unwrap().is_none());
    }
}
