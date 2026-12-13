//! Model rate tables from LiteLLM's price document and the user's overrides
//! (`usagePricing.ts`).

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use super::record::{Speed, Totals};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TokenRates {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_creation: f64,
    pub cache_creation_1h: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SpeedRates {
    pub base: TokenRates,
    pub fast: Option<TokenRates>,
    pub ultrafast: Option<TokenRates>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ContextTier {
    pub threshold_tokens: f64,
    pub rate: SpeedRates,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelRate {
    pub speeds: SpeedRates,
    /// Sorted by descending threshold.
    pub tiers: Vec<ContextTier>,
}

#[derive(Clone, Debug, Default)]
pub struct RateTable(HashMap<String, ModelRate>);

impl RateTable {
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn has(&self, model: &str) -> bool {
        self.0.contains_key(model)
    }

    fn get(&self, key: &str) -> Option<&ModelRate> {
        self.0.get(key)
    }
}

/// `usagePriceOverrides`: per-million prices keyed by the model's trimmed name.
pub fn override_table(overrides: &Value) -> RateTable {
    let mut table = HashMap::new();
    let Some(entries) = overrides.as_object() else {
        return RateTable(table);
    };
    for (model, prices) in entries {
        let number = |key: &str| prices.get(key).and_then(Value::as_f64);
        let input = number("inputCostPerMillionTokens").unwrap_or(0.0);
        let cache_write = number("cacheWriteCostPerMillionTokens").unwrap_or(input) / 1e6;
        let base = TokenRates {
            input: input / 1e6,
            output: number("outputCostPerMillionTokens").unwrap_or(0.0) / 1e6,
            cache_read: number("cacheReadCostPerMillionTokens").unwrap_or(input) / 1e6,
            cache_creation: cache_write,
            cache_creation_1h: cache_write,
        };
        table.insert(
            model.trim().to_owned(),
            ModelRate {
                speeds: SpeedRates {
                    base,
                    fast: None,
                    ultrafast: None,
                },
                tiers: Vec::new(),
            },
        );
    }
    RateTable(table)
}

fn finite(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|number| number.is_finite())
}

fn read_token_rates(
    entry: &Map<String, Value>,
    suffix: &str,
    standard: Option<&TokenRates>,
    output_fallback: Option<f64>,
) -> Option<TokenRates> {
    let input = finite(entry.get(&format!("input_cost_per_token{suffix}")))?;
    let output =
        finite(entry.get(&format!("output_cost_per_token{suffix}"))).or(output_fallback)?;
    let cache_rate = |name: &str, pick: fn(&TokenRates) -> f64, fallback: f64| {
        finite(entry.get(&format!("{name}{suffix}"))).unwrap_or_else(|| match standard {
            Some(standard) if standard.input > 0.0 => pick(standard) / standard.input * input,
            _ => fallback,
        })
    };
    let cache_creation = cache_rate(
        "cache_creation_input_token_cost",
        |rates| rates.cache_creation,
        input,
    );
    Some(TokenRates {
        input,
        output,
        cache_read: cache_rate(
            "cache_read_input_token_cost",
            |rates| rates.cache_read,
            input,
        ),
        cache_creation,
        cache_creation_1h: cache_rate(
            "cache_creation_input_token_cost_above_1hr",
            |rates| rates.cache_creation_1h,
            cache_creation,
        ),
    })
}

fn scale(rates: &TokenRates, multiple: f64) -> TokenRates {
    TokenRates {
        input: rates.input * multiple,
        output: rates.output * multiple,
        cache_read: rates.cache_read * multiple,
        cache_creation: rates.cache_creation * multiple,
        cache_creation_1h: rates.cache_creation_1h * multiple,
    }
}

fn fast_multiplier(entry: &Map<String, Value>) -> Option<f64> {
    let specific = entry.get("provider_specific_entry")?.as_object()?;
    finite(specific.get("fast")).filter(|fast| *fast > 0.0)
}

fn read_speed_rates(entry: &Map<String, Value>, standard: TokenRates, suffix: &str) -> SpeedRates {
    let fast = match fast_multiplier(entry) {
        None => read_token_rates(entry, &format!("{suffix}_priority"), Some(&standard), None),
        Some(multiple) => Some(scale(&standard, multiple)),
    };
    let ultrafast = read_token_rates(entry, &format!("{suffix}_ultrafast"), Some(&standard), None);
    SpeedRates {
        base: standard,
        fast,
        ultrafast,
    }
}

/// The `N` of `input_cost_per_token_above_{N}k_tokens[_priority|_ultrafast]`.
fn tier_threshold(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("input_cost_per_token_above_")?;
    let rest = rest
        .strip_suffix("_priority")
        .or_else(|| rest.strip_suffix("_ultrafast"))
        .unwrap_or(rest);
    let digits = rest.strip_suffix("k_tokens")?;
    ((1..=7).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit()))
        .then_some(digits)
}

fn read_context_tiers(entry: &Map<String, Value>, base: &TokenRates) -> Vec<ContextTier> {
    let mut seen = HashSet::new();
    let mut tiers = Vec::new();
    for key in entry.keys() {
        let Some(threshold) = tier_threshold(key) else {
            continue;
        };
        if !seen.insert(threshold) {
            continue;
        }
        let suffix = format!("_above_{threshold}k_tokens");
        let standard =
            read_token_rates(entry, &suffix, Some(base), Some(base.output)).unwrap_or(*base);
        tiers.push(ContextTier {
            threshold_tokens: threshold.parse::<f64>().unwrap_or(0.0) * 1000.0,
            rate: read_speed_rates(entry, standard, &suffix),
        });
    }
    tiers.sort_by(|a, b| b.threshold_tokens.total_cmp(&a.threshold_tokens));
    tiers
}

const FIRST_PARTY: [&str; 7] = [
    "anthropic",
    "deepseek",
    "gemini",
    "meta",
    "mistral",
    "openai",
    "xai",
];

/// Drops models missing input or output rates to avoid understating cost.
pub fn parse_rate_table(document: &Value) -> RateTable {
    let Some(entries) = document.as_object() else {
        return RateTable::default();
    };
    let mut order: Vec<String> = Vec::new();
    let mut table: HashMap<String, ModelRate> = HashMap::new();
    for (name, raw) in entries {
        let Some(entry) = raw.as_object() else {
            continue;
        };
        let Some(standard) = read_token_rates(entry, "", None, None) else {
            continue;
        };
        let key = normalize_key(name);
        if key.is_empty() {
            continue;
        }
        let rate = ModelRate {
            speeds: read_speed_rates(entry, standard, ""),
            tiers: read_context_tiers(entry, &standard),
        };
        if table.insert(key.clone(), rate).is_none() {
            order.push(key);
        }
    }

    struct Candidate {
        rate: Option<ModelRate>,
        first_party: bool,
    }
    let mut candidate_order: Vec<String> = Vec::new();
    let mut candidates: HashMap<String, Candidate> = HashMap::new();
    for key in &order {
        let rate = &table[key];
        let slash = key.find('/');
        let alias = if slash.is_none() {
            bedrock_base(key)
        } else {
            bare_name(key)
        };
        if alias.is_empty() || alias == key || table.contains_key(alias) {
            continue;
        }
        let first_party = slash.is_some_and(|at| FIRST_PARTY.contains(&&key[..at]));
        match candidates.get_mut(alias) {
            None => {
                candidate_order.push(alias.to_owned());
                candidates.insert(
                    alias.to_owned(),
                    Candidate {
                        rate: Some(rate.clone()),
                        first_party,
                    },
                );
            }
            Some(held) if first_party && !held.first_party => {
                *held = Candidate {
                    rate: Some(rate.clone()),
                    first_party,
                };
            }
            Some(held) => {
                if first_party == held.first_party
                    && let Some(current) = &held.rate
                {
                    held.rate = merge_alias(current, rate);
                }
            }
        }
    }
    for alias in candidate_order {
        if let Some(Candidate {
            rate: Some(rate), ..
        }) = candidates.remove(&alias)
        {
            table.insert(alias, rate);
        }
    }
    RateTable(table)
}

fn merge_speeds(a: &SpeedRates, b: &SpeedRates) -> Option<SpeedRates> {
    let fast = a.fast.or(b.fast);
    let ultrafast = a.ultrafast.or(b.ultrafast);
    if a.base != b.base || fast != b.fast.or(fast) || ultrafast != b.ultrafast.or(ultrafast) {
        return None;
    }
    Some(SpeedRates {
        base: a.base,
        fast,
        ultrafast,
    })
}

fn merge_tiers(a: &[ContextTier], b: &[ContextTier]) -> Option<Vec<ContextTier>> {
    if a.is_empty() {
        return Some(b.to_vec());
    }
    if b.is_empty() {
        return Some(a.to_vec());
    }
    if a.len() != b.len() {
        return None;
    }
    let mut merged = Vec::new();
    for (tier, other) in a.iter().zip(b) {
        let rate = merge_speeds(&tier.rate, &other.rate)?;
        if tier.threshold_tokens != other.threshold_tokens {
            return None;
        }
        merged.push(ContextTier {
            threshold_tokens: tier.threshold_tokens,
            rate,
        });
    }
    Some(merged)
}

fn merge_alias(a: &ModelRate, b: &ModelRate) -> Option<ModelRate> {
    Some(ModelRate {
        speeds: merge_speeds(&a.speeds, &b.speeds)?,
        tiers: merge_tiers(&a.tiers, &b.tiers)?,
    })
}

fn normalize_key(model: &str) -> String {
    model.trim().to_lowercase()
}

fn bare_name(key: &str) -> &str {
    key.rfind('/').map_or(key, |slash| &key[slash + 1..])
}

fn bedrock_base(key: &str) -> &str {
    key.strip_prefix("anthropic.").unwrap_or(key)
}

fn strip_variant(key: &str) -> &str {
    key.find('[').map_or(key, |bracket| &key[..bracket])
}

const UNPRICEABLE: [&str; 6] = [
    "<synthetic>",
    "synthetic",
    "opus",
    "sonnet",
    "haiku",
    "fable",
];

pub fn lookup_rate<'a>(table: &'a RateTable, model: &str) -> Option<&'a ModelRate> {
    let normalized = normalize_key(model);
    let key = strip_variant(&normalized);
    let bare = bare_name(key);
    if bare.is_empty() || UNPRICEABLE.contains(&bare) {
        return None;
    }
    table.get(key)
}

/// A priceable model the table has no rate for; a newer table may list it.
pub fn is_unlisted_model(table: &RateTable, model: &str) -> bool {
    let normalized = normalize_key(model);
    let bare = bare_name(strip_variant(&normalized));
    !bare.is_empty() && !UNPRICEABLE.contains(&bare) && lookup_rate(table, model).is_none()
}

fn prompt_tokens(totals: &Totals) -> i64 {
    totals.uncached_input + totals.cached_input + totals.cache_creation
}

fn rates_at(
    rate: &ModelRate,
    speed: Speed,
    totals: &Totals,
    model_calls: Option<i64>,
) -> TokenRates {
    let prompt = prompt_tokens(totals) as f64 / model_calls.unwrap_or(1).max(1) as f64;
    let tier = rate
        .tiers
        .iter()
        .find(|tier| prompt > tier.threshold_tokens)
        .map(|tier| &tier.rate);
    let pick = |rates: &SpeedRates| match speed {
        Speed::Standard => None,
        Speed::Fast => rates.fast,
        Speed::Ultrafast => rates.ultrafast,
    };
    match speed {
        Speed::Standard => tier.map_or(rate.speeds.base, |tier| tier.base),
        _ => tier
            .and_then(pick)
            .or_else(|| pick(&rate.speeds))
            .or_else(|| tier.map(|tier| tier.base))
            .unwrap_or(rate.speeds.base),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct CategoryCost {
    pub input: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    pub output: f64,
}

impl CategoryCost {
    fn sum(&self) -> f64 {
        self.input + self.cache_read + self.cache_write + self.output
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CostSource {
    ProviderReported,
    ModelPriced,
    Unpriced,
}

#[derive(Clone, Copy, Debug)]
pub struct Priced {
    pub cost_usd: f64,
    pub source: CostSource,
    pub category: Option<CategoryCost>,
    pub speed_premium_usd: f64,
    pub cache_savings_usd: f64,
}

/// What pricing needs of a record.
pub struct Priceable<'a> {
    pub model: &'a str,
    pub rate_model: Option<&'a str>,
    pub totals: &'a Totals,
    pub cache_creation_1h: i64,
    pub speed: Speed,
    pub model_calls: Option<i64>,
    pub reported_cost_usd: Option<f64>,
}

fn cost_by_category(record: &Priceable, rates: &TokenRates) -> CategoryCost {
    let totals = record.totals;
    let one_hour = record.cache_creation_1h.min(totals.cache_creation);
    CategoryCost {
        input: totals.uncached_input as f64 * rates.input,
        cache_read: totals.cached_input as f64 * rates.cache_read,
        cache_write: (totals.cache_creation - one_hour) as f64 * rates.cache_creation
            + one_hour as f64 * rates.cache_creation_1h,
        output: totals.output as f64 * rates.output,
    }
}

/// Single-pass pricing and cache-savings calculation.
pub fn price_usage(table: &RateTable, record: &Priceable, overrides: &RateTable) -> Priced {
    let override_rate = overrides.get(record.model.trim());
    let reported = if override_rate.is_none() {
        record.reported_cost_usd.filter(|cost| cost.is_finite())
    } else {
        None
    };
    let unsplit = |cost_usd: f64, source: CostSource, savings: f64| Priced {
        cost_usd,
        source,
        category: None,
        speed_premium_usd: 0.0,
        cache_savings_usd: savings,
    };
    let rate = override_rate.or_else(|| {
        record
            .rate_model
            .and_then(|model| lookup_rate(table, model))
            .or_else(|| lookup_rate(table, record.model))
    });
    let Some(rate) = rate else {
        return match reported {
            None => unsplit(0.0, CostSource::Unpriced, 0.0),
            Some(cost) => unsplit(cost, CostSource::ProviderReported, 0.0),
        };
    };
    let totals = record.totals;
    let effective = rates_at(rate, record.speed, totals, record.model_calls);
    let savings = totals.cached_input as f64 * (effective.input - effective.cache_read);
    let list_cost = cost_by_category(record, &effective);
    let list_cost_usd = list_cost.sum();
    if let Some(cost) = reported
        && list_cost_usd <= 0.0
    {
        return unsplit(cost, CostSource::ProviderReported, savings);
    }
    let premium = if record.speed == Speed::Standard {
        0.0
    } else {
        let standard = rates_at(rate, Speed::Standard, totals, record.model_calls);
        list_cost_usd - cost_by_category(record, &standard).sum()
    };
    let scale = reported.map_or(1.0, |cost| cost / list_cost_usd);
    Priced {
        cost_usd: reported.unwrap_or(list_cost_usd),
        source: if reported.is_none() {
            CostSource::ModelPriced
        } else {
            CostSource::ProviderReported
        },
        category: Some(CategoryCost {
            input: list_cost.input * scale,
            cache_read: list_cost.cache_read * scale,
            cache_write: list_cost.cache_write * scale,
            output: list_cost.output * scale,
        }),
        speed_premium_usd: premium * scale,
        cache_savings_usd: savings,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rate(input: f64, cache_read: Option<f64>) -> Value {
        let mut entry =
            json!({"input_cost_per_token": input, "output_cost_per_token": input * 5.0});
        if let Some(cache_read) = cache_read {
            entry["cache_read_input_token_cost"] = json!(cache_read);
        }
        entry
    }

    const TOTALS: Totals = Totals {
        uncached_input: 1_000_000,
        cached_input: 1_000_000,
        cache_creation: 1_000_000,
        output: 1_000_000,
        reasoning: 500_000,
    };

    fn priced(
        table: &RateTable,
        model: &str,
        reported: Option<f64>,
        speed: Speed,
        overrides: &RateTable,
    ) -> Priced {
        price_usage(
            table,
            &Priceable {
                model,
                rate_model: None,
                totals: &TOTALS,
                cache_creation_1h: 0,
                speed,
                model_calls: None,
                reported_cost_usd: reported,
            },
            overrides,
        )
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    #[test]
    fn overrides_beat_public_and_reported_costs() {
        let table = parse_rate_table(&json!({"example-model": rate(1.0, None)}));
        let overrides = override_table(&json!({"example-model": {
            "inputCostPerMillionTokens": 2, "outputCostPerMillionTokens": 8,
            "cacheReadCostPerMillionTokens": 0.5, "cacheWriteCostPerMillionTokens": 3,
        }}));
        for reported in [None, Some(99.0)] {
            let priced = priced(
                &table,
                "example-model",
                reported,
                Speed::Standard,
                &overrides,
            );
            assert_eq!(priced.cost_usd, 13.5);
            assert_eq!(priced.source, CostSource::ModelPriced);
            assert_eq!(priced.cache_savings_usd, 1.5);
        }
    }

    #[test]
    fn splits_cost_by_category_and_prices_the_speed_premium() {
        let mut entry = rate(4e-6, Some(4e-7));
        entry["cache_creation_input_token_cost"] = json!(5e-6);
        entry["provider_specific_entry"] = json!({"fast": 2});
        let table = parse_rate_table(&json!({"claude-opus-5-5": entry}));
        let none = RateTable::default();
        let fast = priced(&table, "claude-opus-5-5", None, Speed::Fast, &none);
        assert!(close(fast.cost_usd, 58.8));
        let category = fast.category.expect("split");
        assert!(close(category.input, 8.0) && close(category.cache_read, 0.8));
        assert!(close(category.cache_write, 10.0) && close(category.output, 40.0));
        assert!(close(fast.speed_premium_usd, 29.4));

        let reported = priced(&table, "claude-opus-5-5", Some(29.4), Speed::Fast, &none);
        assert_eq!(reported.cost_usd, 29.4);
        assert_eq!(reported.source, CostSource::ProviderReported);
        assert!(close(reported.category.expect("split").input, 4.0));
        assert!(close(reported.speed_premium_usd, 14.7));

        let unknown = priced(&table, "unknown-model", Some(29.4), Speed::Fast, &none);
        assert_eq!(unknown.cost_usd, 29.4);
        assert!(unknown.category.is_none());
    }

    #[test]
    fn codex_tiers_price_at_published_rates() {
        let mut astra = rate(1e-5, Some(1e-6));
        astra["input_cost_per_token_priority"] = json!(2e-5);
        astra["output_cost_per_token_priority"] = json!(1e-4);
        astra["cache_read_input_token_cost_priority"] = json!(2e-6);
        astra["input_cost_per_token_ultrafast"] = json!(6e-5);
        astra["output_cost_per_token_ultrafast"] = json!(3e-4);
        let table =
            parse_rate_table(&json!({"gpt-6-astra": astra, "gpt-6-sol": rate(2e-6, Some(2e-7))}));
        let none = RateTable::default();
        let cost = |model: &str, speed| priced(&table, model, None, speed, &none).cost_usd;
        let standard = cost("gpt-6-astra", Speed::Standard);
        assert!((cost("gpt-6-astra", Speed::Fast) / standard - 2.0).abs() < 1e-6);
        assert!((cost("gpt-6-astra", Speed::Ultrafast) / standard - 6.0).abs() < 1e-6);
    }

    #[test]
    fn aliases_and_variants_resolve() {
        let table = parse_rate_table(&json!({
            "openai/gpt-5": rate(1e-6, None),
            "anthropic.claude-x": rate(2e-6, None),
        }));
        assert!(lookup_rate(&table, "gpt-5").is_some());
        assert!(lookup_rate(&table, "claude-x[1m]").is_some());
        assert!(lookup_rate(&table, "opus").is_none());
        assert!(is_unlisted_model(&table, "claude-y"));
        assert!(!is_unlisted_model(&table, "sonnet"));
    }
}
