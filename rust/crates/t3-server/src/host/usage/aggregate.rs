//! Buckets usage records by day or hour, model and source directory (`usageAggregation.ts`).

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Value, json};

use super::pricing::{CategoryCost, CostSource, Priceable, RateTable, price_usage};
use super::record::{Record, Totals, merge_copies};
use super::tz::Zone;
use crate::time::format_iso;

const HOUR_MS: i64 = 3_600_000;
const MAX_DATE_MS: i64 = 8_640_000_000_000_000;

#[derive(Clone, Debug, PartialEq)]
pub struct Selector {
    pub provider: Option<String>,
    pub model: String,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct ModelFilter {
    pub include: Option<Vec<Selector>>,
    pub exclude: Option<Vec<Selector>>,
}

impl ModelFilter {
    pub fn to_json(&self) -> Value {
        let selectors = |list: &[Selector]| {
            Value::Array(
                list.iter()
                    .map(|selector| match &selector.provider {
                        Some(provider) => json!({"provider": provider, "model": selector.model}),
                        None => json!({"model": selector.model}),
                    })
                    .collect(),
            )
        };
        let mut object = serde_json::Map::new();
        if let Some(include) = &self.include {
            object.insert("include".into(), selectors(include));
        }
        if let Some(exclude) = &self.exclude {
            object.insert("exclude".into(), selectors(exclude));
        }
        Value::Object(object)
    }
}

fn selector_key(selector: &Selector) -> String {
    json!([selector.provider, selector.model]).to_string()
}

fn canonical_selectors(selectors: &[Selector]) -> Vec<Selector> {
    let mut unique: Vec<(String, Selector)> = Vec::new();
    for selector in selectors {
        let key = selector_key(selector);
        match unique.iter_mut().find(|(held, _)| *held == key) {
            Some(slot) => slot.1 = selector.clone(),
            None => unique.push((key, selector.clone())),
        }
    }
    unique.sort_by(|(a, _), (b, _)| a.encode_utf16().cmp(b.encode_utf16()));
    unique.into_iter().map(|(_, selector)| selector).collect()
}

/// Equal filters get one form, so they share scans and clients can compare echoed filters.
pub fn canonical_filter(filter: Option<ModelFilter>) -> Option<ModelFilter> {
    let filter = filter?;
    let exclude = filter
        .exclude
        .as_ref()
        .filter(|list| !list.is_empty())
        .map(|list| canonical_selectors(list));
    if filter.include.is_none() && exclude.is_none() {
        return None;
    }
    Some(ModelFilter {
        include: filter.include.as_deref().map(canonical_selectors),
        exclude,
    })
}

/// Matches original IDs, so an alias cannot pull excluded usage into a kept model.
fn keeps(filter: Option<&ModelFilter>, record: &Record) -> bool {
    let Some(filter) = filter else {
        return true;
    };
    let model = record.model.trim();
    let matches = |selector: &Selector| {
        selector.model == model
            && selector
                .provider
                .as_deref()
                .is_none_or(|provider| provider == record.provider.name())
    };
    filter
        .include
        .as_ref()
        .is_none_or(|list| list.iter().any(matches))
        && !filter
            .exclude
            .as_ref()
            .is_some_and(|list| list.iter().any(matches))
}

/// Alias chains collapse to their end; a cycle resolves to nothing.
pub fn resolve_aliases(aliases: &Value) -> HashMap<String, String> {
    let Some(aliases) = aliases.as_object() else {
        return HashMap::new();
    };
    let target_of = |model: &str| {
        aliases
            .get(model)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    let mut memo: HashMap<String, Option<String>> = HashMap::new();
    for model in aliases.keys() {
        if memo.contains_key(model) {
            continue;
        }
        let mut path: Vec<String> = Vec::new();
        let mut target = model.clone();
        while aliases.contains_key(&target) && !memo.contains_key(&target) {
            path.push(target.clone());
            memo.insert(target.clone(), None);
            target = target_of(&target).unwrap_or_default();
        }
        let terminal = if aliases.contains_key(&target) {
            memo.get(&target).cloned().flatten()
        } else {
            Some(target)
        };
        for alias in path {
            memo.insert(alias, terminal.clone());
        }
    }
    aliases
        .keys()
        .filter_map(|model| match memo.get(model) {
            Some(Some(target)) => Some((model.clone(), target.clone())),
            _ => None,
        })
        .collect()
}

pub struct DayFormatter {
    zone: Zone,
}

impl DayFormatter {
    pub fn new(time_zone: &str) -> Self {
        Self {
            zone: Zone::load(time_zone),
        }
    }

    pub fn day(&self, timestamp_ms: i64) -> Option<String> {
        (timestamp_ms.abs() <= MAX_DATE_MS).then(|| self.zone.day(timestamp_ms))
    }
}

#[derive(Clone, Copy)]
pub struct HourlyWindow {
    pub since_ms: i64,
    pub until_ms: i64,
}

/// Whether a record's time falls in the requested days (or exact hourly window).
pub fn timestamp_filter<'a>(
    formatter: &'a DayFormatter,
    since_day: &'a str,
    until_day: &'a str,
    hourly: Option<HourlyWindow>,
) -> impl Fn(i64) -> bool + 'a {
    move |timestamp_ms| {
        if let Some(window) = hourly {
            return timestamp_ms >= window.since_ms && timestamp_ms < window.until_ms;
        }
        formatter
            .day(timestamp_ms)
            .is_some_and(|day| day.as_str() >= since_day && day.as_str() <= until_day)
    }
}

#[derive(Default)]
struct Bucket {
    totals: Totals,
    cost_usd: f64,
    cache_savings_usd: f64,
    category: Option<CategoryCost>,
    fast_cost_usd: f64,
    ultrafast_cost_usd: f64,
    speed_premium_usd: f64,
    records: i64,
    unpriced_records: i64,
    unpriced_tokens: i64,
    provider_reported_records: i64,
    sessions: HashSet<Arc<str>>,
}

struct Contribution {
    record: Record,
    bucket: Option<usize>,
}

struct BucketKey {
    day: String,
    hour_start: String,
    provider: &'static str,
    model: Arc<str>,
    source: String,
    bucket: Bucket,
}

pub struct Options<'a> {
    pub time_zone: &'a str,
    pub since_day: &'a str,
    pub until_day: &'a str,
    pub hourly: Option<HourlyWindow>,
    pub rates: &'a RateTable,
    pub overrides: &'a RateTable,
    pub aliases: &'a HashMap<String, String>,
    pub filter: Option<&'a ModelFilter>,
}

pub struct Aggregator<'a> {
    options: Options<'a>,
    formatter: DayFormatter,
    keys: HashMap<(String, i64, &'static str, Arc<str>, String), usize>,
    buckets: Vec<BucketKey>,
    seen_index: HashMap<Arc<str>, usize>,
    seen: Vec<Contribution>,
}

fn round_usd(value: f64) -> f64 {
    (value * 1e6).round() / 1e6
}

/// A JSON number the way JS prints it: integers without a fraction.
pub fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9e15 {
        Value::from(value as i64)
    } else {
        serde_json::Number::from_f64(value).map_or(Value::Null, Value::Number)
    }
}

impl<'a> Aggregator<'a> {
    pub fn new(options: Options<'a>) -> Self {
        let formatter = DayFormatter::new(options.time_zone);
        Self {
            options,
            formatter,
            keys: HashMap::new(),
            buckets: Vec::new(),
            seen_index: HashMap::new(),
            seen: Vec::new(),
        }
    }

    /// Adds one record; false when it was filtered, a duplicate, or outside the window.
    pub fn add(&mut self, input: &Record, source: &str) -> bool {
        if !keeps(self.options.filter, input) {
            return false;
        }
        let record = self.map_model(input);
        if let Some(key) = &record.dedupe_key
            && let Some(&index) = self.seen_index.get(key)
        {
            let held = &mut self.seen[index];
            if held.bucket.is_some()
                && let Some(merged) = merge_copies(&held.record, &record)
            {
                held.record = merged;
            }
            return false;
        }
        let bucket = self.place(&record, source);
        if let Some(key) = &record.dedupe_key {
            self.seen_index.insert(key.clone(), self.seen.len());
            self.seen.push(Contribution {
                record: record.clone(),
                bucket,
            });
        }
        let Some(bucket) = bucket else {
            return false;
        };
        if record.dedupe_key.is_none() {
            self.accumulate(bucket, &record);
        }
        if !record.session_id.is_empty() {
            self.buckets[bucket]
                .bucket
                .sessions
                .insert(record.session_id.clone());
        }
        true
    }

    fn map_model(&self, record: &Record) -> Record {
        let Some(model) = self.options.aliases.get(record.model.as_ref()) else {
            return record.clone();
        };
        let mut mapped = record.clone();
        mapped.model = Arc::from(model.as_str());
        mapped.rate_model = record.provider.rate_model(model).map(Arc::from);
        mapped
    }

    fn place(&mut self, record: &Record, source: &str) -> Option<usize> {
        let (day, hour_index) = match self.options.hourly {
            Some(window) => {
                if record.timestamp_ms < window.since_ms || record.timestamp_ms >= window.until_ms {
                    return None;
                }
                let day = self.formatter.day(record.timestamp_ms)?;
                (
                    day,
                    (record.timestamp_ms - window.since_ms).div_euclid(HOUR_MS),
                )
            }
            None => {
                let day = self.formatter.day(record.timestamp_ms)?;
                if day.as_str() < self.options.since_day || day.as_str() > self.options.until_day {
                    return None;
                }
                (day, -1)
            }
        };
        let provider = record.provider.name();
        let key = (
            day.clone(),
            hour_index,
            provider,
            record.model.clone(),
            source.to_owned(),
        );
        if let Some(&index) = self.keys.get(&key) {
            return Some(index);
        }
        let hour_start = match self.options.hourly {
            Some(window) => format_iso(window.since_ms + hour_index * HOUR_MS),
            None => String::new(),
        };
        let index = self.buckets.len();
        self.buckets.push(BucketKey {
            day,
            hour_start,
            provider,
            model: record.model.clone(),
            source: source.to_owned(),
            bucket: Bucket::default(),
        });
        self.keys.insert(key, index);
        Some(index)
    }

    fn accumulate(&mut self, index: usize, record: &Record) {
        accumulate_record(
            &mut self.buckets[index].bucket,
            record,
            self.options.rates,
            self.options.overrides,
        );
    }

    /// Adds a file's pre-aggregated day bucket, as `addPreAggregated`.
    pub fn add_pre_aggregated(&mut self, entry: &PreBucket, source: &str) -> bool {
        if self.options.hourly.is_some()
            || entry.day.as_str() < self.options.since_day
            || entry.day.as_str() > self.options.until_day
        {
            return false;
        }
        let key = (
            entry.day.clone(),
            -1,
            entry.provider,
            entry.model.clone(),
            source.to_owned(),
        );
        let index = match self.keys.get(&key) {
            Some(&index) => index,
            None => {
                let index = self.buckets.len();
                self.buckets.push(BucketKey {
                    day: entry.day.clone(),
                    hour_start: String::new(),
                    provider: entry.provider,
                    model: entry.model.clone(),
                    source: source.to_owned(),
                    bucket: Bucket::default(),
                });
                self.keys.insert(key, index);
                index
            }
        };
        let bucket = &mut self.buckets[index].bucket;
        bucket.merge(&entry.bucket);
        bucket
            .sessions
            .extend(entry.bucket.sessions.iter().cloned());
        true
    }

    pub fn pre_aggregate(&self, records: &[Record]) -> (Vec<PreBucket>, Vec<String>) {
        let mut index: HashMap<(String, &'static str, Arc<str>), usize> = HashMap::new();
        let mut buckets: Vec<PreBucket> = Vec::new();
        let mut raw_days: Vec<String> = Vec::new();
        for input in records {
            let Some(day) = self.formatter.day(input.timestamp_ms) else {
                continue;
            };
            if !raw_days.contains(&day) {
                raw_days.push(day.clone());
            }
            if !keeps(self.options.filter, input) {
                continue;
            }
            let record = self.map_model(input);
            let key = (day.clone(), record.provider.name(), record.model.clone());
            let slot = *index.entry(key).or_insert_with(|| {
                buckets.push(PreBucket {
                    day: day.clone(),
                    provider: record.provider.name(),
                    model: record.model.clone(),
                    bucket: Bucket::default(),
                });
                buckets.len() - 1
            });
            let bucket = &mut buckets[slot].bucket;
            accumulate_record(bucket, &record, self.options.rates, self.options.overrides);
            if !record.session_id.is_empty() {
                bucket.sessions.insert(record.session_id.clone());
            }
        }
        (buckets, raw_days)
    }

    /// The `UsageBucket` objects, sorted like the wire summary.
    pub fn finish(mut self) -> Vec<Value> {
        let seen = std::mem::take(&mut self.seen);
        for Contribution { record, bucket } in seen {
            if let Some(bucket) = bucket {
                self.accumulate(bucket, &record);
            }
        }
        let mut rows: Vec<BucketKey> = self.buckets;
        rows.sort_by(|a, b| {
            collate(&a.day, &b.day)
                .then_with(|| collate(&a.hour_start, &b.hour_start))
                .then_with(|| collate(a.provider, b.provider))
                .then_with(|| collate(&a.model, &b.model))
        });
        rows.into_iter().map(bucket_json).collect()
    }
}

/// One file's usage for a (day, provider, model), independent of the requested window.
pub struct PreBucket {
    day: String,
    provider: &'static str,
    model: Arc<str>,
    bucket: Bucket,
}

impl PreBucket {
    pub fn sessions(&self) -> impl Iterator<Item = &Arc<str>> {
        self.bucket.sessions.iter()
    }
}

impl Bucket {
    fn merge(&mut self, other: &Bucket) {
        self.totals.uncached_input += other.totals.uncached_input;
        self.totals.cached_input += other.totals.cached_input;
        self.totals.cache_creation += other.totals.cache_creation;
        self.totals.output += other.totals.output;
        self.totals.reasoning += other.totals.reasoning;
        self.cost_usd += other.cost_usd;
        if let Some(add) = other.category {
            self.category = Some(add_categories(self.category, add));
        }
        self.fast_cost_usd += other.fast_cost_usd;
        self.ultrafast_cost_usd += other.ultrafast_cost_usd;
        self.speed_premium_usd += other.speed_premium_usd;
        self.cache_savings_usd += other.cache_savings_usd;
        self.records += other.records;
        self.unpriced_records += other.unpriced_records;
        self.unpriced_tokens += other.unpriced_tokens;
        self.provider_reported_records += other.provider_reported_records;
    }
}

fn add_categories(sum: Option<CategoryCost>, add: CategoryCost) -> CategoryCost {
    match sum {
        None => add,
        Some(sum) => CategoryCost {
            input: sum.input + add.input,
            cache_read: sum.cache_read + add.cache_read,
            cache_write: sum.cache_write + add.cache_write,
            output: sum.output + add.output,
        },
    }
}

fn accumulate_record(
    bucket: &mut Bucket,
    record: &Record,
    rates: &RateTable,
    overrides: &RateTable,
) {
    let priced = price_usage(
        rates,
        &Priceable {
            model: &record.model,
            rate_model: record.rate_model.as_deref(),
            totals: &record.totals,
            cache_creation_1h: record.cache_creation_1h,
            speed: record.speed,
            model_calls: record.model_calls,
            reported_cost_usd: record.reported_cost_usd,
        },
        overrides,
    );
    let totals = &mut bucket.totals;
    totals.uncached_input += record.totals.uncached_input;
    totals.cached_input += record.totals.cached_input;
    totals.cache_creation += record.totals.cache_creation;
    totals.output += record.totals.output;
    totals.reasoning += record.totals.reasoning;
    bucket.cost_usd += priced.cost_usd;
    if let Some(add) = priced.category {
        bucket.category = Some(add_categories(bucket.category, add));
    }
    match record.speed {
        super::record::Speed::Fast => bucket.fast_cost_usd += priced.cost_usd,
        super::record::Speed::Ultrafast => bucket.ultrafast_cost_usd += priced.cost_usd,
        super::record::Speed::Standard => {}
    }
    bucket.speed_premium_usd += priced.speed_premium_usd;
    bucket.cache_savings_usd += priced.cache_savings_usd;
    bucket.records += 1;
    if priced.source == CostSource::Unpriced {
        bucket.unpriced_records += 1;
        bucket.unpriced_tokens += record.totals.uncached_input
            + record.totals.cached_input
            + record.totals.cache_creation
            + record.totals.output;
    }
    if priced.source == CostSource::ProviderReported {
        bucket.provider_reported_records += 1;
    }
}

fn bucket_json(row: BucketKey) -> Value {
    let bucket = row.bucket;
    let mut object = serde_json::Map::new();
    object.insert("day".into(), json!(row.day));
    if !row.hour_start.is_empty() {
        object.insert("hourStart".into(), json!(row.hour_start));
    }
    object.insert("provider".into(), json!(row.provider));
    object.insert("model".into(), json!(row.model.as_ref()));
    if !row.source.is_empty() {
        object.insert("sourcePath".into(), json!(row.source));
    }
    object.insert(
        "totals".into(),
        json!({
            "uncachedInputTokens": bucket.totals.uncached_input,
            "cachedInputTokens": bucket.totals.cached_input,
            "cacheCreationTokens": bucket.totals.cache_creation,
            "outputTokens": bucket.totals.output,
            "reasoningTokens": bucket.totals.reasoning,
        }),
    );
    object.insert("costUsd".into(), number(bucket.cost_usd));
    object.insert("cacheSavingsUsd".into(), number(bucket.cache_savings_usd));
    if let Some(category) = bucket.category {
        object.insert(
            "categoryCostUsd".into(),
            json!({
                "input": number(round_usd(category.input)),
                "cacheRead": number(round_usd(category.cache_read)),
                "cacheWrite": number(round_usd(category.cache_write)),
                "output": number(round_usd(category.output)),
            }),
        );
    }
    for (name, value) in [
        ("fastCostUsd", bucket.fast_cost_usd),
        ("ultrafastCostUsd", bucket.ultrafast_cost_usd),
        ("speedPremiumUsd", bucket.speed_premium_usd),
    ] {
        let rounded = round_usd(value);
        if rounded != 0.0 {
            object.insert(name.into(), number(rounded));
        }
    }
    let cost_source = if bucket.unpriced_records == bucket.records {
        "unpriced"
    } else if bucket.provider_reported_records == bucket.records {
        "providerReported"
    } else {
        "modelPriced"
    };
    object.insert("costSource".into(), json!(cost_source));
    object.insert("records".into(), json!(bucket.records));
    object.insert("unpricedRecords".into(), json!(bucket.unpriced_records));
    object.insert("unpricedTokens".into(), json!(bucket.unpriced_tokens));
    object.insert("sessions".into(), json!(bucket.sessions.len()));
    Value::Object(object)
}

const PUNCTUATION: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";

fn primary(c: char) -> (u8, u32) {
    if c.is_whitespace() {
        (0, 0)
    } else if let Some(rank) = PUNCTUATION.find(c) {
        (1, rank as u32)
    } else if c.is_ascii_digit() {
        (2, c as u32)
    } else if c.is_alphabetic() {
        (3, c.to_lowercase().next().unwrap_or(c) as u32)
    } else {
        (1, 1000 + c as u32)
    }
}

/// `String.prototype.localeCompare` for the ASCII-ish ids buckets carry: punctuation before
/// digits before letters, letters case-insensitively first and lowercase first on a tie.
pub fn collate(a: &str, b: &str) -> Ordering {
    let first = a.chars().map(primary).cmp(b.chars().map(primary));
    first.then_with(|| {
        a.chars()
            .map(char::is_uppercase)
            .cmp(b.chars().map(char::is_uppercase))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::pricing::{override_table, parse_rate_table};
    use super::super::record::{Provider, Speed};
    use super::*;

    fn rates() -> RateTable {
        parse_rate_table(&json!({"claude-fable-5": {
            "input_cost_per_token": 1e-5,
            "output_cost_per_token": 5e-5,
            "cache_read_input_token_cost": 1e-6,
            "cache_creation_input_token_cost": 1.25e-5,
            "cache_creation_input_token_cost_above_1hr": 2e-5,
            "input_cost_per_token_priority": 2e-5,
            "output_cost_per_token_priority": 1e-4,
            "cache_read_input_token_cost_priority": 2e-6,
            "cache_creation_input_token_cost_priority": 2.5e-5,
            "cache_creation_input_token_cost_above_1hr_priority": 4e-5,
        }}))
    }

    fn record(configure: impl FnOnce(&mut Record)) -> Record {
        let mut record = Record {
            provider: Provider::Claude,
            timestamp_ms: crate::time::parse_iso("2026-08-07T04:05:13.944Z").expect("time"),
            model: Arc::from("claude-fable-5"),
            rate_model: None,
            session_id: Arc::from("session-a"),
            totals: Totals {
                uncached_input: 100,
                cached_input: 1000,
                cache_creation: 10,
                output: 50,
                reasoning: 0,
            },
            cache_creation_1h: 0,
            reported_cost_usd: None,
            speed: Speed::Standard,
            model_calls: None,
            unresolved_tier_turn: None,
            dedupe_key: None,
        };
        configure(&mut record);
        record
    }

    fn aggregate(records: &[Record], time_zone: &str) -> Vec<Value> {
        let rates = rates();
        let overrides = override_table(&json!({}));
        let aliases = HashMap::new();
        let mut aggregator = Aggregator::new(Options {
            time_zone,
            since_day: "2026-08-01",
            until_day: "2026-08-31",
            hourly: None,
            rates: &rates,
            overrides: &overrides,
            aliases: &aliases,
            filter: None,
        });
        for record in records {
            aggregator.add(record, "");
        }
        aggregator.finish()
    }

    fn close(value: &Value, expected: f64) -> bool {
        (value.as_f64().expect("number") - expected).abs() < 1e-9
    }

    #[test]
    fn splits_a_buckets_cost_by_category_and_speed() {
        let buckets = aggregate(&[record(|_| {}), record(|r| r.speed = Speed::Fast)], "UTC");
        let bucket = &buckets[0];
        assert!(close(&bucket["costUsd"], 0.013875));
        assert!(close(&bucket["categoryCostUsd"]["input"], 0.003));
        assert!(close(&bucket["categoryCostUsd"]["cacheWrite"], 0.000375));
        assert!(close(&bucket["fastCostUsd"], 0.00925));
        assert!(close(&bucket["speedPremiumUsd"], 0.004625));
        assert!(bucket.get("ultrafastCostUsd").is_none());
    }

    #[test]
    fn merges_partial_copies_by_channel_maximum_in_the_first_bucket() {
        let partial = record(|r| {
            r.dedupe_key = Some(Arc::from("msg_1:"));
            r.speed = Speed::Fast;
            r.reported_cost_usd = Some(1.0);
            r.totals.cached_input = 1200;
            r.totals.output = 3;
            r.totals.reasoning = 5;
        });
        let complete = record(|r| {
            r.dedupe_key = Some(Arc::from("msg_1:"));
            r.model = Arc::from("claude-fable-5[1m]");
            r.timestamp_ms = crate::time::parse_iso("2026-08-08T12:00:00Z").expect("time");
            r.session_id = Arc::from("session-fork");
            r.reported_cost_usd = Some(2.0);
            r.totals = Totals {
                uncached_input: 2,
                cached_input: 1000,
                cache_creation: 40,
                output: 264,
                reasoning: 135,
            };
        });
        let buckets = aggregate(&[partial, complete], "UTC");
        assert_eq!(buckets.len(), 1);
        assert_eq!(buckets[0]["day"], "2026-08-07");
        assert_eq!(buckets[0]["totals"]["cachedInputTokens"], 1200);
        assert_eq!(buckets[0]["totals"]["outputTokens"], 264);
        assert_eq!(buckets[0]["costUsd"], 2);
        assert_eq!(buckets[0]["costSource"], "providerReported");
        assert_eq!(buckets[0]["records"], 1);
    }

    #[test]
    fn pre_aggregated_files_match_record_by_record_totals() {
        let records = [
            record(|_| {}),
            record(|r| r.speed = Speed::Fast),
            record(|r| r.timestamp_ms += 86_400_000),
        ];
        let rates = rates();
        let overrides = override_table(&json!({}));
        let aliases = HashMap::new();
        let options = || Options {
            time_zone: "UTC",
            since_day: "2026-08-01",
            until_day: "2026-08-31",
            hourly: None,
            rates: &rates,
            overrides: &overrides,
            aliases: &aliases,
            filter: None,
        };
        let mut pre = Aggregator::new(options());
        let (buckets, days) = pre.pre_aggregate(&records);
        assert_eq!(days, ["2026-08-07", "2026-08-08"]);
        for bucket in &buckets {
            assert!(pre.add_pre_aggregated(bucket, "src"));
        }
        let mut direct = Aggregator::new(options());
        for record in &records {
            direct.add(record, "src");
        }
        assert_eq!(pre.finish(), direct.finish());
    }

    #[test]
    fn days_follow_the_requested_zone() {
        let late = record(|r| {
            r.timestamp_ms = crate::time::parse_iso("2026-08-07T23:30:00Z").expect("time");
        });
        assert_eq!(
            aggregate(std::slice::from_ref(&late), "UTC")[0]["day"],
            "2026-08-07"
        );
        assert_eq!(aggregate(&[late], "Asia/Tokyo")[0]["day"], "2026-08-08");
    }

    #[test]
    fn alias_chains_resolve_and_cycles_do_not() {
        let aliases = resolve_aliases(&json!({"a": "b", "b": "c", "x": "y", "y": "x"}));
        assert_eq!(aliases.get("a").map(String::as_str), Some("c"));
        assert_eq!(aliases.get("b").map(String::as_str), Some("c"));
        assert!(!aliases.contains_key("x"));
    }

    #[test]
    fn collation_orders_punctuation_digits_then_letters() {
        assert_eq!(collate("claude-opus-4", "claude-opus-4-5"), Ordering::Less);
        assert_eq!(collate("gpt-5", "GPT-5"), Ordering::Less);
        assert_eq!(collate("a_b", "a-b"), Ordering::Less);
        assert_eq!(collate("claude", "codex"), Ordering::Less);
    }
}
