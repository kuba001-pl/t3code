//! What the summaries of several machines add up to (`usageMerge.ts`).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;

/// `USAGE_MERGE_COMPATIBLE_SINCE` to `USAGE_CONTRACT_VERSION`.
pub const CONTRACT_VERSIONS: std::ops::RangeInclusive<u64> = 4..=6;

pub fn is_compatible(summary: &Value) -> bool {
    (summary["contractVersion"].as_u64())
        .is_some_and(|version| CONTRACT_VERSIONS.contains(&version))
}

/// One machine's answer.
pub struct Reading<'a> {
    pub label: &'a str,
    pub summary: &'a Value,
}

#[derive(Default, Clone, Copy)]
pub struct Sum {
    pub cost: f64,
    pub tokens: f64,
}

impl Sum {
    fn add(&mut self, cost: f64, tokens: f64) {
        self.cost += cost;
        self.tokens += tokens;
    }

    pub fn of(self, cost: bool) -> f64 {
        if cost { self.cost } else { self.tokens }
    }
}

/// Tokens by type; reasoning is part of the output.
#[derive(Default, Clone, Copy)]
pub struct Tokens {
    pub input: f64,
    pub cached: f64,
    pub written: f64,
    pub output: f64,
}

impl Tokens {
    fn of(bucket: &Value) -> Self {
        let read = |field: &str| bucket["totals"][field].as_f64().unwrap_or_default();
        Self {
            input: read("uncachedInputTokens"),
            cached: read("cachedInputTokens"),
            written: read("cacheCreationTokens"),
            output: read("outputTokens"),
        }
    }

    fn add(&mut self, other: Self) {
        self.input += other.input;
        self.cached += other.cached;
        self.written += other.written;
        self.output += other.output;
    }

    pub fn total(self) -> f64 {
        self.input + self.cached + self.written + self.output
    }
}

pub struct Provider {
    pub kind: String,
    pub sum: Sum,
    pub sessions: f64,
}

pub struct Model {
    pub kind: String,
    pub name: String,
    pub sum: Sum,
    pub tokens: Tokens,
    records: f64,
    unpriced_records: f64,
    pub unpriced_tokens: f64,
}

impl Model {
    /// `isModelCostUnknown`: no record has a price, so no dollar figure may stand for it.
    pub fn cost_unknown(&self) -> bool {
        self.records > 0. && self.unpriced_records >= self.records
    }

    /// `cacheHitRate`; cache writes are misses.
    pub fn cache_hits(&self) -> Option<f64> {
        let input = self.tokens.input + self.tokens.cached + self.tokens.written;
        (input > 0.).then(|| self.tokens.cached / input)
    }

    /// `costPerMillionTokens`, over the priced ones.
    pub fn per_million(&self) -> Option<f64> {
        let priced = self.sum.tokens - self.unpriced_tokens;
        (priced > 0. && !self.cost_unknown()).then(|| self.sum.cost / priced * 1e6)
    }
}

/// A day's or an hour's sums.
#[derive(Default)]
pub struct Period {
    pub sum: Sum,
    pub kinds: HashMap<String, Sum>,
}

#[derive(Default)]
pub struct Usage {
    pub sum: Sum,
    pub tokens: Tokens,
    pub sessions: f64,
    pub cache_savings: f64,
    pub unpriced_share: f64,
    /// Highest cost first.
    pub providers: Vec<Provider>,
    pub models: Vec<Model>,
    pub daily: BTreeMap<String, Period>,
    pub hourly: BTreeMap<String, Period>,
    /// Input, cache read, cache write, output, and what no type explains.
    pub cost_by_type: [f64; 5],
    /// Standard, fast, ultrafast.
    pub cost_by_speed: [f64; 3],
    pub speed_premium: f64,
    /// The readings left out, as "machine: folder".
    pub duplicates: Vec<String>,
}

impl Usage {
    pub fn share(&self, sum: Sum, cost: bool) -> f64 {
        let whole = self.sum.of(cost);
        if whole == 0. {
            0.
        } else {
            sum.of(cost) / whole
        }
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().unwrap_or_default()
}

/// `sourceIdentity`: one folder may be known by its path on a host and by a physical id.
pub struct Folders(HashMap<String, String>);

impl Folders {
    pub fn new<'a>(sources: impl Iterator<Item = &'a Value>) -> Self {
        let mut folders = Self(HashMap::new());
        for print in sources.map(|source| &source["fingerprint"]) {
            if let Some(id) = print["physicalSourceId"].as_str() {
                let path = folders.root(path_key(print));
                let physical = folders.root(format!("\0{}\0{id}", text(print, "provider")));
                if path != physical {
                    folders.0.insert(path, physical);
                }
            }
        }
        folders
    }

    fn root(&self, mut key: String) -> String {
        while let Some(next) = self.0.get(&key) {
            key.clone_from(next);
        }
        key
    }

    pub fn key(&self, source: &Value) -> String {
        self.root(path_key(&source["fingerprint"]))
    }
}

fn path_key(print: &Value) -> String {
    ["hostId", "provider", "resolvedHomePath", "volumeId"]
        .map(|field| text(print, field))
        .join("\n")
}

fn cell(bucket: &Value) -> [&str; 4] {
    ["day", "hourStart", "provider", "model"].map(|field| text(bucket, field))
}

/// `bucketsForSource`.
fn buckets_of<'a>(summary: &'a Value, source: &Value) -> impl Iterator<Item = &'a Value> {
    let kind = text(&source["fingerprint"], "provider").to_owned();
    let path = text(&source["fingerprint"], "resolvedHomePath").to_owned();
    let same = |other: &&Value| text(&other["fingerprint"], "provider") == kind;
    let alone = list(&summary["sources"]).iter().filter(same).count() == 1;
    list(&summary["buckets"]).iter().filter(move |bucket| {
        text(bucket, "provider") == kind
            && bucket["sourcePath"]
                .as_str()
                .map_or(alone, |from| from == path)
    })
}

/// A folder's best reading.
struct Claim<'a> {
    summary: &'a Value,
    source: &'a Value,
    sessions: f64,
}

fn sources<'a>(
    reading: &Reading<'a>,
    hidden: &'a HashSet<String>,
) -> impl Iterator<Item = &'a Value> + use<'a> {
    list(&reading.summary["sources"])
        .iter()
        .filter(|source| !hidden.contains(text(&source["fingerprint"], "provider")))
}

/// Adds the readings up. A folder that two machines read counts once, from the better and then
/// the newer reading. `hidden` providers and buckets `keep` refuses are left out.
pub fn merge(
    readings: &[Reading],
    hidden: &HashSet<String>,
    keep: &dyn Fn(&Value) -> bool,
) -> Usage {
    let mut ordered: Vec<&Reading> = (readings.iter())
        .filter(|reading| is_compatible(reading.summary))
        .collect();
    let read_at = |reading: &Reading| crate::time::parse_iso_ms(text(reading.summary, "readAt"));
    ordered.sort_by_key(|reading| std::cmp::Reverse(read_at(reading)));
    let folders = Folders::new((ordered.iter()).flat_map(|reading| sources(reading, hidden)));
    let mut usage = Usage::default();
    let mut claims: HashMap<String, Claim> = HashMap::new();
    for status in ["ok", "partial", "failed"] {
        for reading in &ordered {
            for source in sources(reading, hidden) {
                if source["status"] != status {
                    continue;
                }
                let key = folders.key(source);
                if claims.contains_key(&key) {
                    let path = text(&source["fingerprint"], "resolvedHomePath");
                    usage.duplicates.push(format!("{}: {path}", reading.label));
                    continue;
                }
                let claim = Claim {
                    summary: reading.summary,
                    source,
                    sessions: source["distinctSessions"].as_f64().unwrap_or_default(),
                };
                claims.insert(key, claim);
            }
        }
    }
    // Cells only a newer partial scan has: the older whole one cannot know them.
    let mut extra: HashSet<*const Value> = HashSet::new();
    let mut seen: HashMap<String, HashSet<[&str; 4]>> = HashMap::new();
    for reading in &ordered {
        for source in sources(reading, hidden) {
            let key = folders.key(source);
            let Some(claim) = claims.get_mut(&key).filter(|claim| {
                source["status"] == "partial"
                    && claim.source["status"] == "ok"
                    && text(reading.summary, "readAt") > text(claim.summary, "readAt")
                    && reading.summary["modelFilter"] == claim.summary["modelFilter"]
            }) else {
                continue;
            };
            let known = seen
                .entry(key)
                .or_insert_with(|| buckets_of(claim.summary, claim.source).map(cell).collect());
            let before = extra.len();
            for bucket in buckets_of(reading.summary, source) {
                if known.insert(cell(bucket)) {
                    extra.insert(bucket);
                }
            }
            if extra.len() > before {
                let sessions = source["distinctSessions"].as_f64().unwrap_or_default();
                claim.sessions = claim.sessions.max(sessions);
            }
        }
    }
    let mut providers: HashMap<String, (Sum, f64)> = HashMap::new();
    let mut models: Vec<Model> = Vec::new();
    let mut model_at: HashMap<(String, String), usize> = HashMap::new();
    let (mut records, mut unpriced) = (0., 0.);
    for reading in &ordered {
        let mut owned: HashSet<(&str, &str)> = HashSet::new();
        for source in sources(reading, hidden) {
            if let Some(claim) = claims.get(&folders.key(source))
                && std::ptr::eq(claim.source, source)
            {
                let print = &source["fingerprint"];
                owned.insert((text(print, "provider"), text(print, "resolvedHomePath")));
                usage.sessions += claim.sessions;
                if claim.sessions > 0. {
                    let kind = text(print, "provider").to_owned();
                    providers.entry(kind).or_default().1 += claim.sessions;
                }
            }
        }
        for bucket in list(&reading.summary["buckets"]) {
            let kind = text(bucket, "provider");
            let mine = extra.contains(&std::ptr::from_ref(bucket))
                || match bucket["sourcePath"].as_str() {
                    Some(path) => owned.contains(&(kind, path)),
                    None => owned.iter().any(|(owner, _)| *owner == kind),
                };
            if !mine || hidden.contains(kind) || !keep(bucket) {
                continue;
            }
            let number = |field: &str| bucket[field].as_f64().unwrap_or_default();
            let types = Tokens::of(bucket);
            let (cost, tokens) = (number("costUsd"), types.total());
            usage.sum.add(cost, tokens);
            usage.tokens.add(types);
            usage.cache_savings += number("cacheSavingsUsd");
            records += number("records");
            unpriced += number("unpricedRecords");
            let by_type = &bucket["categoryCostUsd"];
            for (at, field) in ["input", "cacheRead", "cacheWrite", "output"]
                .iter()
                .enumerate()
            {
                usage.cost_by_type[at] += by_type[field].as_f64().unwrap_or_default();
            }
            usage.cost_by_speed[1] += number("fastCostUsd");
            usage.cost_by_speed[2] += number("ultrafastCostUsd");
            usage.speed_premium += number("speedPremiumUsd");
            providers
                .entry(kind.to_owned())
                .or_default()
                .0
                .add(cost, tokens);
            let name = text(bucket, "model").to_owned();
            let at = *model_at
                .entry((kind.to_owned(), name.clone()))
                .or_insert_with(|| {
                    models.push(Model {
                        kind: kind.to_owned(),
                        name,
                        sum: Sum::default(),
                        tokens: Tokens::default(),
                        records: 0.,
                        unpriced_records: 0.,
                        unpriced_tokens: 0.,
                    });
                    models.len() - 1
                });
            let model = &mut models[at];
            model.sum.add(cost, tokens);
            model.tokens.add(types);
            model.records += number("records");
            model.unpriced_records += number("unpricedRecords");
            model.unpriced_tokens += match bucket["unpricedTokens"].as_f64() {
                Some(tokens) => tokens,
                None if number("records") > 0. => {
                    tokens * number("unpricedRecords") / number("records")
                }
                None => 0.,
            };
            let period = |periods: &mut BTreeMap<String, Period>, key: &str| {
                let period = periods.entry(key.to_owned()).or_default();
                period.sum.add(cost, tokens);
                let sum = period.kinds.entry(kind.to_owned()).or_default();
                sum.add(cost, tokens);
            };
            period(&mut usage.daily, text(bucket, "day"));
            if let Some(hour) = bucket["hourStart"].as_str() {
                period(&mut usage.hourly, hour);
            }
        }
    }
    let typed: f64 = usage.cost_by_type.iter().sum();
    usage.cost_by_type[4] = (usage.sum.cost - typed).max(0.);
    let [_, fast, ultrafast] = usage.cost_by_speed;
    usage.cost_by_speed[0] = (usage.sum.cost - fast - ultrafast).max(0.);
    usage.unpriced_share = if records == 0. {
        0.
    } else {
        unpriced / records
    };
    usage.providers = (providers.into_iter())
        .map(|(kind, (sum, sessions))| Provider {
            kind,
            sum,
            sessions,
        })
        .collect();
    models.sort_by(|a, b| {
        (b.sum.cost.total_cmp(&a.sum.cost)).then(b.sum.tokens.total_cmp(&a.sum.tokens))
    });
    usage.models = models;
    usage
}

/// `usageSourceMessages`: why the figures may be incomplete.
pub fn source_messages(readings: &[Reading], hidden: &HashSet<String>) -> Vec<String> {
    let sources: Vec<&Value> = (readings.iter())
        .flat_map(|reading| list(&reading.summary["sources"]))
        .filter(|source| !hidden.contains(text(&source["fingerprint"], "provider")))
        .collect();
    let folders = Folders::new(sources.iter().copied());
    let mut messages: Vec<String> = Vec::new();
    let mut malformed: HashMap<String, u64> = HashMap::new();
    for source in &sources {
        let broken = source["malformedRecords"].as_u64().unwrap_or_default();
        let told = matches!(text(source, "status"), "partial" | "failed")
            || text(&source["fingerprint"], "provider") == "cursor"
            || (source["status"] == "missing" && broken > 0);
        if !told {
            continue;
        }
        let mut message = text(source, "message");
        if broken > 0 {
            let most = malformed.entry(folders.key(source)).or_default();
            *most = broken.max(*most);
            // Servers append this warning to the message, which may hold a read failure too.
            let warning = format!(
                "{broken} malformed or inconsistent usage record(s) were skipped; usage may be incomplete."
            );
            message = message.strip_suffix(&*warning).unwrap_or(message).trim();
        }
        if !message.is_empty() && !messages.iter().any(|known| known == message) {
            messages.push(message.to_owned());
        }
    }
    match malformed.values().sum::<u64>() {
        0 => {}
        1 => messages.push(
            "1 malformed or inconsistent usage record was skipped; usage may be incomplete.".into(),
        ),
        many => messages.push(format!(
            "{many} malformed or inconsistent usage records were skipped; usage may be incomplete."
        )),
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_folder_two_machines_read_counts_once() {
        let summary = |read_at: &str, host: &str, status: &str, model: &str, tokens: i64| {
            json!({
                "contractVersion": 6, "readAt": read_at,
                "sources": [{
                    "status": status, "distinctSessions": 2,
                    "fingerprint": {
                        "hostId": host, "provider": "codex",
                        "resolvedHomePath": "/home/a/.codex", "volumeId": "1",
                    },
                }],
                "buckets": [{
                    "provider": "codex", "sourcePath": "/home/a/.codex", "day": "2026-01-01",
                    "model": model, "totals": {"outputTokens": tokens},
                }],
            })
        };
        let older = summary("2026-01-01T00:00:00Z", "a", "ok", "one", 5);
        let newer = summary("2026-01-02T00:00:00Z", "a", "partial", "one", 7);
        let other = summary("2026-01-02T00:00:00Z", "b", "ok", "one", 11);
        let reading = |label, summary| Reading { label, summary };
        let all = [
            reading("New", &newer),
            reading("Old", &older),
            reading("Other", &other),
        ];
        let sum = merge(&all, &HashSet::new(), &|_| true);
        assert_eq!((sum.sum.tokens, sum.sessions), (16., 4.));
        assert_eq!(sum.duplicates, ["New: /home/a/.codex"]);
        // A cell only the newer partial scan knows is added.
        let newer = summary("2026-01-02T00:00:00Z", "a", "partial", "two", 7);
        let both = [reading("New", &newer), reading("Old", &older)];
        assert_eq!(merge(&both, &HashSet::new(), &|_| true).sum.tokens, 12.);
        let none = merge(&both, &["codex".to_owned()].into(), &|_| true);
        assert!(none.models.is_empty() && none.sessions == 0.);
    }
}
