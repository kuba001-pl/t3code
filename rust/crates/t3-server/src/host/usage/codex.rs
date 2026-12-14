//! Codex rollouts (`codexUsage.ts`): `token_count` snapshots and `token_usage_record` ledgers
//! carry no model or tier of their own, so scan state carries both forward.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use super::claude::parse_timestamp;
use super::reader::Interner;
use super::record::{Provider, Record, Speed, Totals};

pub const MARKERS: [&str; 5] = [
    "\"token_count\"",
    "\"token_usage_record\"",
    "\"turn_context\"",
    "\"thread_settings_applied\"",
    "\"session_meta\"",
];

/// Forks copy and restamp parent history in a burst; genuine child usage follows a model turn.
const FORK_COPY_MAX_GAP_MS: i64 = 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Usage {
    input: i64,
    cached: i64,
    cache_write: i64,
    output: i64,
    reasoning: i64,
    total: i64,
}

impl Usage {
    fn fields(&self) -> [i64; 6] {
        [
            self.input,
            self.cached,
            self.cache_write,
            self.output,
            self.reasoning,
            self.total,
        ]
    }

    fn from_fields(fields: [i64; 6]) -> Option<Self> {
        let usage = Self {
            input: fields[0],
            cached: fields[1],
            cache_write: fields[2],
            output: fields[3],
            reasoning: fields[4],
            total: fields[5],
        };
        let valid = fields.iter().all(|field| *field >= 0)
            && usage.cached + usage.cache_write <= usage.input
            && usage.reasoning <= usage.output
            && usage.total >= usage.input + usage.output;
        valid.then_some(usage)
    }
}

fn int(value: &Value) -> Option<i64> {
    let number = value.as_f64()?;
    (number.is_finite() && number.fract() == 0.0 && number.abs() <= 9_007_199_254_740_991.0)
        .then_some(number as i64)
}

fn read_usage(value: Option<&Value>) -> Option<Usage> {
    let raw = value?.as_object()?;
    let field = |key: &str, default: i64| match raw.get(key) {
        None => Some(default),
        Some(value) => int(value),
    };
    let input = raw.get("input_tokens")?;
    let output = raw.get("output_tokens")?;
    if !input.is_number() || !output.is_number() {
        return None;
    }
    let (input, output) = (int(input)?, int(output)?);
    Usage::from_fields([
        input,
        field("cached_input_tokens", 0)?,
        field("cache_write_input_tokens", 0)?,
        output,
        field("reasoning_output_tokens", 0)?,
        field("total_tokens", input + output)?,
    ])
}

fn advance(previous: Option<&Usage>, last: &Usage) -> Option<Usage> {
    let base = previous.map_or([0; 6], Usage::fields);
    let add = last.fields();
    Usage::from_fields(std::array::from_fn(|index| base[index] + add[index]))
}

#[derive(Clone, Debug)]
struct Attribution {
    timestamp_ms: i64,
    model: String,
    turn_id: String,
    speed: Speed,
    saw_thread_settings: bool,
}

#[derive(Clone, Debug)]
struct Unreported {
    attribution: Attribution,
    usage: Usage,
}

#[derive(Clone, Debug)]
pub struct State {
    model: String,
    speed: Speed,
    session_id: String,
    last_usage_signature: Option<String>,
    last_cumulative: Option<Usage>,
    sequence_start_signature: Option<String>,
    latest_cumulative_at_ms: Option<i64>,
    unreported: Option<Vec<Unreported>>,
    request_ledger_active: bool,
    malformed_timestamps: Vec<i64>,
    saw_session_meta: bool,
    model_provider: String,
    turn_id: String,
    saw_thread_settings: bool,
    suppressing_fork_copies: bool,
    fork_copy_anchor_ms: i64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            model: String::new(),
            speed: Speed::Standard,
            session_id: String::new(),
            last_usage_signature: None,
            last_cumulative: None,
            sequence_start_signature: None,
            latest_cumulative_at_ms: None,
            unreported: None,
            request_ledger_active: false,
            malformed_timestamps: Vec::new(),
            saw_session_meta: false,
            model_provider: String::new(),
            turn_id: String::new(),
            saw_thread_settings: false,
            suppressing_fork_copies: false,
            fork_copy_anchor_ms: 0,
        }
    }
}

impl State {
    pub fn malformed_timestamps(&self) -> &[i64] {
        &self.malformed_timestamps
    }

    fn date_baseline(&mut self, timestamp_ms: i64) {
        self.latest_cumulative_at_ms = Some(
            self.latest_cumulative_at_ms
                .unwrap_or(timestamp_ms)
                .max(timestamp_ms),
        );
    }

    /// A zeroed baseline rebases the counters, so the sequence start measured against it is forgotten.
    fn rebase(&mut self, cumulative: Usage, timestamp_ms: i64) {
        self.last_cumulative = Some(cumulative);
        self.date_baseline(timestamp_ms);
        self.unreported = None;
        if cumulative.input + cumulative.output == 0 {
            self.sequence_start_signature = None;
        }
    }

    fn note_malformed(&mut self, timestamp_ms: i64, count: usize) {
        for _ in 0..count {
            self.malformed_timestamps.push(timestamp_ms);
        }
    }

    fn attribution(&self, timestamp_ms: i64) -> Attribution {
        Attribution {
            timestamp_ms,
            model: self.model.clone(),
            turn_id: self.turn_id.clone(),
            speed: self.speed,
            saw_thread_settings: self.saw_thread_settings,
        }
    }

    /// The first usage line past the copied burst ends suppression for the rest of the rollout.
    fn is_fork_copy(&mut self, timestamp_ms: i64) -> bool {
        if !self.suppressing_fork_copies {
            return false;
        }
        if timestamp_ms - self.fork_copy_anchor_ms < FORK_COPY_MAX_GAP_MS {
            self.fork_copy_anchor_ms = timestamp_ms;
            return true;
        }
        self.suppressing_fork_copies = false;
        self.last_usage_signature = None;
        false
    }
}

/// An interrupted turn can end before a snapshot reports its last request. Bill those requests
/// only when the ledger records since the previous snapshot explain the whole gap.
fn unreported_requests(
    previous: Option<&Usage>,
    cumulative: &Usage,
    last: &Usage,
    pending: Option<&Vec<Unreported>>,
) -> Option<Vec<Unreported>> {
    let (previous, pending) = (previous?, pending?);
    let gap = cumulative.fields();
    let before = previous.fields();
    for index in 0..6 {
        let spent: i64 = pending
            .iter()
            .map(|request| request.usage.fields()[index])
            .sum();
        if gap[index] - before[index] != spent {
            return None;
        }
    }
    let final_request = pending.last()?;
    let remainder = Usage::from_fields(std::array::from_fn(|index| {
        final_request.usage.fields()[index] - last.fields()[index]
    }))?;
    let mut requests: Vec<Unreported> = pending[..pending.len() - 1].to_vec();
    requests.push(Unreported {
        attribution: final_request.attribution.clone(),
        usage: remainder,
    });
    requests.retain(|request| request.usage.input + request.usage.output > 0);
    Some(requests)
}

/// A rewound snapshot vouches only for the request it reports.
fn discarded_requests(pending: Option<&Vec<Unreported>>, last: &Usage) -> usize {
    let Some(final_request) = pending.and_then(|pending| pending.last()) else {
        return 0;
    };
    let reported = final_request.usage.fields() == last.fields();
    pending.map_or(0, Vec::len) - usize::from(reported)
}

fn is_forked_meta(payload: &Payload) -> bool {
    if payload
        .forked_from_id
        .as_ref()
        .is_some_and(Value::is_string)
    {
        return true;
    }
    payload
        .source
        .as_ref()
        .and_then(|source| source.get("subagent"))
        .and_then(|subagent| subagent.get("thread_spawn"))
        .and_then(|spawn| spawn.get("parent_thread_id"))
        .is_some_and(Value::is_string)
}

fn codex_speed(tier: Option<&Value>) -> Speed {
    match tier.and_then(Value::as_str) {
        Some("priority" | "fast") => Speed::Fast,
        Some("ultrafast") => Speed::Ultrafast,
        _ => Speed::Standard,
    }
}

#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<Value>,
    timestamp: Option<Value>,
    payload: Option<Payload>,
}

#[derive(Deserialize)]
struct Payload {
    #[serde(rename = "type")]
    kind: Option<Value>,
    id: Option<Value>,
    session_id: Option<Value>,
    model_provider: Option<Value>,
    turn_id: Option<Value>,
    response_id: Option<Value>,
    model: Option<Value>,
    thread_settings: Option<Value>,
    forked_from_id: Option<Value>,
    source: Option<Value>,
    info: Option<Value>,
    usage: Option<Value>,
}

fn string_of(value: &Option<Value>) -> Option<&str> {
    value.as_ref().and_then(Value::as_str)
}

pub fn parse_line(line: &str, state: &mut State, strings: &mut Interner) -> Vec<Record> {
    match serde_json::from_str::<Line>(line) {
        Ok(parsed) => parse_record(parsed, state, strings),
        Err(_) => Vec::new(),
    }
}

fn request_record(
    state: &State,
    usage: &Usage,
    attribution: &Attribution,
    strings: &mut Interner,
) -> Record {
    Record {
        provider: Provider::Codex,
        timestamp_ms: attribution.timestamp_ms,
        model: strings.intern(&attribution.model),
        rate_model: None,
        session_id: strings.intern(&state.session_id),
        totals: Totals {
            uncached_input: usage.input - usage.cached - usage.cache_write,
            cached_input: usage.cached,
            cache_creation: usage.cache_write,
            output: usage.output,
            reasoning: usage.reasoning,
        },
        cache_creation_1h: 0,
        reported_cost_usd: None,
        speed: attribution.speed,
        model_calls: None,
        unresolved_tier_turn: (!attribution.saw_thread_settings
            && state.model_provider == "openai"
            && !state.session_id.is_empty()
            && !attribution.turn_id.is_empty())
        .then(|| Arc::from(attribution.turn_id.as_str())),
        dedupe_key: None,
    }
}

fn parse_record(parsed: Line, state: &mut State, strings: &mut Interner) -> Vec<Record> {
    let Some(payload) = parsed.payload else {
        return Vec::new();
    };
    let kind = parsed.kind.as_ref().and_then(Value::as_str);

    if kind == Some("session_meta") {
        if state.saw_session_meta {
            return Vec::new();
        }
        state.saw_session_meta = true;
        let id = match &payload.id {
            Some(value) if !value.is_null() => Some(value),
            _ => payload.session_id.as_ref(),
        };
        if let Some(id) = id.and_then(Value::as_str) {
            state.session_id = id.to_owned();
        }
        if let Some(provider) = string_of(&payload.model_provider) {
            state.model_provider = provider.to_owned();
        }
        if let Some(at) = parse_timestamp(parsed.timestamp.as_ref())
            && is_forked_meta(&payload)
        {
            state.suppressing_fork_copies = true;
            state.fork_copy_anchor_ms = at;
        }
        return Vec::new();
    }

    if kind == Some("turn_context") {
        state.request_ledger_active = false;
        if let Some(model) = string_of(&payload.model) {
            state.model = model.to_owned();
        }
        let turn = string_of(&payload.turn_id);
        state.turn_id = match (turn, string_of(&payload.model)) {
            (Some(turn), Some(model)) if !model.is_empty() => turn.to_owned(),
            _ => String::new(),
        };
        return Vec::new();
    }

    if kind == Some("token_usage_record") {
        let timestamp_ms = parse_timestamp(parsed.timestamp.as_ref());
        let usage = read_usage(payload.usage.as_ref());
        let (Some(timestamp_ms), Some(usage)) = (timestamp_ms, usage) else {
            return Vec::new();
        };
        if state.model.is_empty() || state.is_fork_copy(timestamp_ms) {
            return Vec::new();
        }
        if let Some(response_id) = string_of(&payload.response_id).filter(|id| !id.is_empty()) {
            let pending = state.unreported.take().unwrap_or_default();
            state.request_ledger_active = true;
            for request in &pending {
                state.last_cumulative = advance(state.last_cumulative.as_ref(), &request.usage);
            }
            state.last_cumulative = advance(state.last_cumulative.as_ref(), &usage);
            state.date_baseline(timestamp_ms);
            let mut records: Vec<Record> = pending
                .iter()
                .map(|request| request_record(state, &request.usage, &request.attribution, strings))
                .collect();
            let attribution = state.attribution(timestamp_ms);
            let mut record = request_record(state, &usage, &attribution, strings);
            record.dedupe_key = Some(Arc::from(
                serde_json::json!(["codex", state.session_id, response_id]).to_string(),
            ));
            records.push(record);
            return records;
        }
        state.request_ledger_active = false;
        let attribution = state.attribution(timestamp_ms);
        state
            .unreported
            .get_or_insert_with(Vec::new)
            .push(Unreported { attribution, usage });
        return Vec::new();
    }

    let payload_type = string_of(&payload.kind);
    if payload_type == Some("thread_settings_applied") {
        state.saw_thread_settings = true;
        if let Some(settings) = payload
            .thread_settings
            .as_ref()
            .filter(|value| value.is_object())
        {
            state.speed = codex_speed(settings.get("service_tier"));
        }
        return Vec::new();
    }
    if payload_type != Some("token_count") {
        return Vec::new();
    }

    let Some(info) = payload.info.as_ref().filter(|value| value.is_object()) else {
        return Vec::new();
    };
    let (Some(timestamp_ms), false) = (
        parse_timestamp(parsed.timestamp.as_ref()),
        state.model.is_empty(),
    ) else {
        return Vec::new();
    };

    let last = read_usage(info.get("last_token_usage"));
    let raw_cumulative = info.get("total_token_usage");
    let has_cumulative = raw_cumulative.is_some_and(|value| !value.is_null());
    let cumulative = if has_cumulative {
        read_usage(raw_cumulative)
    } else {
        None
    };

    if state.is_fork_copy(timestamp_ms) {
        let signature = last.map(|last| format!("{last:?}"));
        if let Some(cumulative) = cumulative {
            state.rebase(cumulative, timestamp_ms);
        } else if !has_cumulative
            && let Some(last) = &last
            && signature != state.last_usage_signature
        {
            state.last_cumulative = advance(state.last_cumulative.as_ref(), last);
            state.date_baseline(timestamp_ms);
        }
        state.last_usage_signature = signature;
        return Vec::new();
    }

    if state.request_ledger_active {
        if let Some(cumulative) = cumulative {
            state.rebase(cumulative, timestamp_ms);
        }
        return Vec::new();
    }

    let previous = state.last_cumulative;
    let latest_at = state.latest_cumulative_at_ms;
    let pending = state.unreported.clone();
    if let Some(cumulative) = cumulative {
        state.rebase(cumulative, timestamp_ms);
    }
    let Some(last) = last.filter(|_| !(has_cumulative && cumulative.is_none())) else {
        state.note_malformed(timestamp_ms, 1);
        return Vec::new();
    };

    if last.input + last.output == 0 {
        state.last_usage_signature = None;
        return Vec::new();
    }

    if let (Some(cumulative), Some(previous)) = (cumulative, previous)
        && cumulative.fields() == previous.fields()
    {
        return Vec::new();
    }

    if last.total != last.input + last.output {
        state.note_malformed(timestamp_ms, 1);
        return Vec::new();
    }

    let signature = format!("{last:?}");
    let mut unreported: Vec<Unreported> = Vec::new();
    if let Some(cumulative) = cumulative {
        let restarted = cumulative.fields() == last.fields();
        let sequence_start = format!("{timestamp_ms}:{last:?}");
        if restarted && state.sequence_start_signature.as_deref() == Some(sequence_start.as_str()) {
            state.last_cumulative = previous;
            if latest_at.is_none() {
                state.latest_cumulative_at_ms = None;
            }
            return Vec::new();
        }
        let lowered = previous.is_some_and(|previous| {
            cumulative
                .fields()
                .iter()
                .zip(previous.fields())
                .any(|(now, before)| *now < before)
        });
        let rewound = lowered && latest_at.is_some_and(|at| timestamp_ms > at);
        let reconciled = match (&previous, rewound) {
            (None, _) | (_, true) => {
                let c = cumulative.fields();
                let l = last.fields();
                Usage::from_fields(std::array::from_fn(|index| c[index] - l[index])).is_some()
            }
            (Some(previous), false) => {
                let c = cumulative.fields();
                let p = previous.fields();
                let l = last.fields();
                (0..6).all(|index| c[index] - p[index] == l[index])
            }
        };
        if !restarted && !reconciled {
            let Some(bridged) =
                unreported_requests(previous.as_ref(), &cumulative, &last, pending.as_ref())
            else {
                let replayed = latest_at.is_some_and(|at| {
                    timestamp_ms < at
                        || (timestamp_ms == at
                            && lowered
                            && cumulative.input + cumulative.output > 0)
                });
                if replayed {
                    state.last_cumulative = previous;
                    if let Some(pending) = pending {
                        state.unreported = Some(pending);
                    }
                }
                state.note_malformed(timestamp_ms, 1);
                return Vec::new();
            };
            unreported = bridged;
        } else if !restarted && rewound {
            let discarded = discarded_requests(pending.as_ref(), &last);
            state.note_malformed(timestamp_ms, discarded);
        }
        if restarted {
            state.sequence_start_signature = Some(sequence_start);
        }
    } else {
        if state.last_usage_signature.as_deref() == Some(signature.as_str()) {
            return Vec::new();
        }
        let Some(advanced) = advance(previous.as_ref(), &last) else {
            state.note_malformed(timestamp_ms, 1);
            return Vec::new();
        };
        state.last_cumulative = Some(advanced);
        state.date_baseline(timestamp_ms);
    }
    state.last_usage_signature = Some(signature);

    let mut records: Vec<Record> = unreported
        .iter()
        .map(|request| request_record(state, &request.usage, &request.attribution, strings))
        .collect();
    let attribution = state.attribution(timestamp_ms);
    records.push(request_record(state, &last, &attribution, strings));
    records
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    struct Rollout {
        state: State,
        strings: Interner,
    }

    impl Rollout {
        fn new() -> Self {
            Self {
                state: State::default(),
                strings: Interner::default(),
            }
        }

        fn feed(&mut self, line: Value) -> Vec<Record> {
            parse_line(&line.to_string(), &mut self.state, &mut self.strings)
        }
    }

    fn meta() -> Value {
        json!({"type": "session_meta", "timestamp": "2026-08-01T10:00:00Z",
            "payload": {"type": "session_meta", "id": "codex-session-1"}})
    }

    fn turn(model: &str) -> Value {
        json!({"type": "turn_context", "timestamp": "2026-08-01T10:00:01Z",
            "payload": {"type": "turn_context", "model": model}})
    }

    fn tier(service_tier: &str) -> Value {
        json!({"type": "event_msg", "timestamp": "2026-08-01T10:00:01Z",
            "payload": {"type": "thread_settings_applied", "thread_settings": {"service_tier": service_tier}}})
    }

    fn snapshot(seconds: u32, last: Value, total: Option<Value>) -> Value {
        let mut info = json!({"last_token_usage": last});
        if let Some(total) = total {
            info["total_token_usage"] = total;
        }
        json!({"type": "event_msg", "timestamp": format!("2026-08-01T10:00:{seconds:02}Z"),
            "payload": {"type": "token_count", "info": info}})
    }

    #[test]
    fn legacy_snapshots_carry_model_tier_and_session() {
        let mut rollout = Rollout::new();
        assert!(rollout.feed(meta()).is_empty());
        assert!(rollout.feed(turn("gpt-6-astra")).is_empty());
        assert!(rollout.feed(tier("ultrafast")).is_empty());
        let records = rollout.feed(snapshot(
            5,
            json!({"input_tokens": 100, "output_tokens": 9, "cached_input_tokens": 40}),
            None,
        ));
        assert_eq!(records.len(), 1);
        let record = &records[0];
        assert_eq!(&*record.model, "gpt-6-astra");
        assert_eq!(&*record.session_id, "codex-session-1");
        assert_eq!(record.speed, Speed::Ultrafast);
        assert_eq!(record.totals.uncached_input, 60);
        assert_eq!(record.totals.cached_input, 40);
        assert_eq!(record.totals.output, 9);
        // The same last-usage snapshot re-emitted is not a new request.
        assert!(
            rollout
                .feed(snapshot(
                    6,
                    json!({"input_tokens": 100, "output_tokens": 9, "cached_input_tokens": 40}),
                    None
                ))
                .is_empty()
        );
    }

    #[test]
    fn invalid_usage_is_a_malformed_record() {
        let mut rollout = Rollout::new();
        rollout.feed(meta());
        rollout.feed(turn("gpt-6-astra"));
        let records = rollout.feed(snapshot(
            6,
            json!({"input_tokens": 100, "output_tokens": "invalid"}),
            None,
        ));
        assert!(records.is_empty());
        assert_eq!(rollout.state.malformed_timestamps().len(), 1);
    }

    #[test]
    fn cumulative_counters_reconcile_and_replays_are_dropped() {
        let mut rollout = Rollout::new();
        rollout.feed(meta());
        rollout.feed(turn("gpt-6-astra"));
        let first = json!({"input_tokens": 10, "output_tokens": 2});
        let both = json!({"input_tokens": 30, "output_tokens": 6});
        let second = json!({"input_tokens": 20, "output_tokens": 4});
        assert_eq!(
            rollout
                .feed(snapshot(2, first.clone(), Some(first.clone())))
                .len(),
            1
        );
        assert_eq!(
            rollout
                .feed(snapshot(3, second.clone(), Some(both.clone())))
                .len(),
            1
        );
        // The same cumulative total again adds nothing.
        assert!(rollout.feed(snapshot(4, second, Some(both))).is_empty());
        assert!(rollout.state.malformed_timestamps().is_empty());
    }

    #[test]
    fn request_ledger_entries_carry_a_response_dedupe_key() {
        let mut rollout = Rollout::new();
        rollout.feed(meta());
        rollout.feed(turn("gpt-6-astra"));
        let records = rollout.feed(json!({"type": "token_usage_record", "timestamp": "2026-08-01T10:00:05Z",
            "payload": {"response_id": "resp_1", "usage": {"input_tokens": 12, "output_tokens": 3}}}));
        assert_eq!(records.len(), 1);
        assert_eq!(
            records[0].dedupe_key.as_deref(),
            Some(r#"["codex","codex-session-1","resp_1"]"#)
        );
        // Snapshots after a ledger entry are context-only.
        let after = rollout.feed(snapshot(
            6,
            json!({"input_tokens": 12, "output_tokens": 3}),
            None,
        ));
        assert!(after.is_empty());
    }

    #[test]
    fn forked_rollouts_skip_copied_history() {
        let mut rollout = Rollout::new();
        rollout.feed(
            json!({"type": "session_meta", "timestamp": "2026-08-01T10:00:00.000Z",
            "payload": {"type": "session_meta", "id": "child", "forked_from_id": "parent"}}),
        );
        rollout.feed(turn("gpt-6-astra"));
        let usage = json!({"input_tokens": 10, "output_tokens": 2});
        let copied = json!({"type": "event_msg", "timestamp": "2026-08-01T10:00:00.500Z",
            "payload": {"type": "token_count", "info": {"last_token_usage": usage, "total_token_usage": usage}}});
        assert!(rollout.feed(copied).is_empty());
        let genuine = json!({"type": "event_msg", "timestamp": "2026-08-01T10:00:09.000Z",
            "payload": {"type": "token_count", "info": {"last_token_usage": {"input_tokens": 5, "output_tokens": 1},
                "total_token_usage": {"input_tokens": 15, "output_tokens": 3}}}});
        assert_eq!(rollout.feed(genuine).len(), 1);
    }
}
