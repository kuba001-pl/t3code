//! The model rate table: fetched from LiteLLM, cached in `usage-model-rates.json` under the
//! state directory (`UsageService.ts`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::{Value, json};

use super::pricing::{RateTable, is_unlisted_model, parse_rate_table};
use crate::time::{format_iso, now_ms};

pub const RATES_URL: &str =
    "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const RATES_API_URL: &str = "https://api.github.com/repos/BerriAI/litellm/contents/model_prices_and_context_window.json?ref=main";
const TTL_MS: i64 = 24 * 60 * 60 * 1000;
const REFRESH_FLOOR_MS: i64 = 60 * 1000;
const CACHE_FILE: &str = "usage-model-rates.json";

struct Inner {
    table: Arc<RateTable>,
    version: u64,
    fetched_at_ms: Option<i64>,
    last_failed_at_ms: Option<i64>,
    status: &'static str,
    loaded: bool,
    checked_unlisted: std::collections::HashSet<String>,
}

pub struct Rates {
    path: PathBuf,
    inner: std::sync::Mutex<Inner>,
    fetching: tokio::sync::Mutex<()>,
    background_running: AtomicBool,
}

impl Rates {
    pub fn new(state_dir: &Path) -> Arc<Self> {
        Arc::new(Self {
            path: state_dir.join(CACHE_FILE),
            inner: std::sync::Mutex::new(Inner {
                table: Arc::new(RateTable::default()),
                version: 0,
                fetched_at_ms: None,
                last_failed_at_ms: None,
                status: "unavailable",
                loaded: false,
                checked_unlisted: std::collections::HashSet::new(),
            }),
            fetching: tokio::sync::Mutex::new(()),
            background_running: AtomicBool::new(false),
        })
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("rates state")
    }

    /// The table in use, and a counter that changes whenever it is replaced.
    pub fn snapshot(&self) -> (Arc<RateTable>, u64) {
        let inner = self.inner();
        (inner.table.clone(), inner.version)
    }

    pub fn pricing(&self) -> Value {
        let inner = self.inner();
        json!({
            "status": inner.status,
            "source": RATES_URL,
            "fetchedAt": inner.fetched_at_ms.map(format_iso),
            "knownModels": inner.table.len(),
        })
    }

    fn load_saved(&self) {
        let mut inner = self.inner();
        if inner.loaded {
            return;
        }
        inner.loaded = true;
        let Ok(raw) = std::fs::read_to_string(&self.path) else {
            return;
        };
        let Ok(saved) = serde_json::from_str::<Value>(&raw) else {
            return;
        };
        let (Some(fetched_at), Some(document)) = (
            saved.get("fetchedAtMs").and_then(Value::as_f64),
            saved.get("document"),
        ) else {
            return;
        };
        let parsed = parse_rate_table(document);
        if parsed.is_empty() {
            return;
        }
        inner.table = Arc::new(parsed);
        inner.version += 1;
        inner.fetched_at_ms = Some(fetched_at as i64);
        inner.status = "cached";
    }

    async fn fetch(url: &str, accept: &str) -> Option<(Value, RateTable)> {
        let client = crate::http_client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent("t3-code")
            .build()
            .ok()?;
        let response = client
            .get(url)
            .header("accept", accept)
            .send()
            .await
            .ok()?
            .error_for_status()
            .ok()?;
        let document: Value = response.json().await.ok()?;
        let parsed = parse_rate_table(&document);
        (!parsed.is_empty()).then_some((document, parsed))
    }

    async fn fetch_and_save(&self) {
        let now = now_ms();
        let mut fetched = Self::fetch(RATES_URL, "application/json").await;
        if fetched.is_none() {
            fetched = Self::fetch(RATES_API_URL, "application/vnd.github.raw+json").await;
        }
        let Some((document, parsed)) = fetched else {
            let mut inner = self.inner();
            inner.last_failed_at_ms = Some(now_ms());
            if !inner.table.is_empty() {
                inner.status = "cached";
            }
            return;
        };
        {
            let mut inner = self.inner();
            inner.table = Arc::new(parsed);
            inner.version += 1;
            inner.fetched_at_ms = Some(now);
            inner.last_failed_at_ms = None;
            inner.status = "fresh";
        }
        let contents = json!({"fetchedAtMs": now, "document": document}).to_string();
        let path = self.path.clone();
        let _ = tokio::task::spawn_blocking(move || write_atomically(&path, &contents)).await;
    }

    fn fresh_enough(&self, max_age_ms: i64) -> bool {
        let inner = self.inner();
        let now = now_ms();
        inner.fetched_at_ms.is_some_and(|at| now - at < max_age_ms)
            || inner
                .last_failed_at_ms
                .is_some_and(|at| now - at < REFRESH_FLOOR_MS)
    }

    /// Refreshes a stale table. Unforced refreshes with a table in hand run in the background so
    /// a slow fetch never stalls a read; forced ones and cold starts wait.
    pub async fn ensure(self: &Arc<Self>, force: bool) {
        let this = self.clone();
        tokio::task::spawn_blocking({
            let this = this.clone();
            move || this.load_saved()
        })
        .await
        .ok();
        let max_age = if force { REFRESH_FLOOR_MS } else { TTL_MS };
        if self.fresh_enough(max_age) {
            return;
        }
        if !force && !self.inner().table.is_empty() {
            self.inner().status = "cached";
            if !self.background_running.swap(true, Ordering::SeqCst) {
                tokio::spawn(async move {
                    let guard = this.fetching.lock().await;
                    if !this.fresh_enough(TTL_MS) {
                        this.fetch_and_save().await;
                    }
                    drop(guard);
                    this.background_running.store(false, Ordering::SeqCst);
                });
            }
            return;
        }
        let _guard = self.fetching.lock().await;
        if !self.fresh_enough(max_age) {
            self.fetch_and_save().await;
        }
    }

    /// A model the table lacks may be listed by a newer table, so a scan that meets one refetches
    /// early: once per model, with the refresh floor between attempts.
    pub async fn refresh_for_unlisted(
        self: &Arc<Self>,
        models: &std::collections::HashSet<String>,
    ) {
        let unlisted: Vec<String> = {
            let inner = self.inner();
            models
                .iter()
                .filter(|model| {
                    !inner.checked_unlisted.contains(*model)
                        && is_unlisted_model(&inner.table, model)
                })
                .cloned()
                .collect()
        };
        if unlisted.is_empty() {
            return;
        }
        self.ensure(true).await;
        let mut inner = self.inner();
        let recent = inner
            .fetched_at_ms
            .is_some_and(|at| now_ms() - at < REFRESH_FLOOR_MS);
        if recent {
            inner.checked_unlisted.extend(unlisted);
        }
    }
}

fn write_atomically(path: &Path, contents: &str) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut temp, contents.as_bytes())?;
    temp.persist(path).map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_tables_load_with_their_fetch_time() {
        let dir = tempfile::tempdir().expect("dir");
        let document =
            json!({"example-model": {"input_cost_per_token": 1e-6, "output_cost_per_token": 5e-6}});
        write_atomically(
            &dir.path().join(CACHE_FILE),
            &json!({"fetchedAtMs": 1_700_000_000_123_i64, "document": document}).to_string(),
        )
        .expect("write");
        let rates = Rates::new(dir.path());
        assert_eq!(rates.pricing()["status"], "unavailable");
        rates.load_saved();
        let pricing = rates.pricing();
        assert_eq!(pricing["status"], "cached");
        assert_eq!(pricing["knownModels"], 1);
        assert_eq!(pricing["fetchedAt"], "2023-11-14T22:13:20.123Z");
        assert_eq!(pricing["source"], RATES_URL);
        assert_eq!(rates.snapshot().1, 1);
    }
}
