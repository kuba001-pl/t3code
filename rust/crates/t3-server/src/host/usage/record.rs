//! One billed request read from a transcript (`UsageRecord`) and how copies of it merge.

use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Totals {
    pub uncached_input: i64,
    pub cached_input: i64,
    pub cache_creation: i64,
    pub output: i64,
    pub reasoning: i64,
}

impl Totals {
    /// Reasoning is part of the output.
    pub fn is_empty(&self) -> bool {
        self.uncached_input + self.cached_input + self.cache_creation + self.output == 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Speed {
    Standard,
    Fast,
    Ultrafast,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    Claude,
    Codex,
    Pi,
    OpenCode,
    Muse,
}

impl Provider {
    pub fn name(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::OpenCode => "opencode",
            Self::Muse => "muse",
        }
    }

    /// The rate table's name for a model id of this provider, where the two differ.
    pub fn rate_model(self, model: &str) -> Option<&str> {
        (self == Self::Pi).then(|| model.split_once('/').map_or(model, |(_, name)| name))
    }

    /// Codex rollouts move between folders, so one session can sit in two files.
    pub fn shares_sessions_across_files(self) -> bool {
        self == Self::Codex
    }
}

#[derive(Clone, Debug)]
pub struct Record {
    pub provider: Provider,
    pub timestamp_ms: i64,
    pub model: Arc<str>,
    pub rate_model: Option<Arc<str>>,
    pub session_id: Arc<str>,
    pub totals: Totals,
    /// Part of `totals.cache_creation` written with a 1-hour TTL.
    pub cache_creation_1h: i64,
    pub reported_cost_usd: Option<f64>,
    pub speed: Speed,
    pub model_calls: Option<i64>,
    pub unresolved_tier_turn: Option<Arc<str>>,
    pub dedupe_key: Option<Arc<str>>,
}

/// Partial copies share a billed message's key: keep each token channel's maximum and the larger
/// reported cost, and the first copy's time, model, session and speed so it stays in its bucket.
pub fn merge_copies(held: &Record, copy: &Record) -> Option<Record> {
    let (a, b) = (&held.totals, &copy.totals);
    let reported = match (held.reported_cost_usd, copy.reported_cost_usd) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (x, y) => x.or(y),
    };
    let held_calls = held.model_calls.unwrap_or(0);
    let copy_calls = copy.model_calls.unwrap_or(0);
    if b.uncached_input <= a.uncached_input
        && b.cached_input <= a.cached_input
        && b.cache_creation <= a.cache_creation
        && b.output <= a.output
        && b.reasoning <= a.reasoning
        && copy.cache_creation_1h <= held.cache_creation_1h
        && copy_calls <= held_calls
        && reported == held.reported_cost_usd
    {
        return None;
    }
    let calls = held_calls.max(copy_calls);
    Some(Record {
        cache_creation_1h: held.cache_creation_1h.max(copy.cache_creation_1h),
        model_calls: (calls > 1).then_some(calls),
        totals: Totals {
            uncached_input: a.uncached_input.max(b.uncached_input),
            cached_input: a.cached_input.max(b.cached_input),
            cache_creation: a.cache_creation.max(b.cache_creation),
            output: a.output.max(b.output),
            reasoning: a.reasoning.max(b.reasoning),
        },
        reported_cost_usd: reported,
        ..held.clone()
    })
}

/// Pass only newline-terminated records: an unterminated tail can still change.
pub fn dedupe_within_file(records: Vec<Record>) -> Vec<Record> {
    let mut kept: Vec<Record> = Vec::with_capacity(records.len());
    let mut first_index: HashMap<Arc<str>, usize> = HashMap::new();
    for record in records {
        if let Some(key) = &record.dedupe_key {
            if let Some(&index) = first_index.get(key) {
                if let Some(merged) = merge_copies(&kept[index], &record) {
                    kept[index] = merged;
                }
                continue;
            }
            first_index.insert(key.clone(), kept.len());
        }
        kept.push(record);
    }
    kept
}
