//! Thread open stats a visit with `opened` records (`packages/shared/src/paletteSearch.ts`
//! `recordThreadOpen`): the palette ranks threads by them.

use icu_normalizer::{ComposingNormalizerBorrowed, DecomposingNormalizerBorrowed};
use icu_properties::CodePointMapData;
use icu_properties::props::GeneralCategory;
use serde_json::{Value, json};

const DAY_MS: f64 = 24.0 * 60.0 * 60.0 * 1000.0;
const HALF_LIFE_MS: f64 = 14.0 * DAY_MS;
const OPEN_DEDUPE_MS: f64 = 10.0 * 60.0 * 1000.0;
const PICK_WINDOW_MS: f64 = 21.0 * DAY_MS;
const PICK_LIMIT: usize = 3;
const PICK_MAX_UTF16: usize = 32;

/// JS `\s` (Unicode white space plus the BOM).
fn is_js_space(c: char) -> bool {
    c.is_whitespace() || c == '\u{feff}'
}

fn is_mark(c: char) -> bool {
    matches!(
        CodePointMapData::<GeneralCategory>::new().get(c),
        GeneralCategory::NonspacingMark
            | GeneralCategory::SpacingMark
            | GeneralCategory::EnclosingMark
    )
}

fn replace_first(text: &str, from: &[char], to: impl Fn(char) -> &'static str) -> String {
    match text.char_indices().find(|(_, c)| from.contains(c)) {
        Some((index, c)) => format!(
            "{}{}{}",
            &text[..index],
            to(c),
            &text[index + c.len_utf8()..]
        ),
        None => text.to_owned(),
    }
}

/// `foldCharacter`.
pub(crate) fn fold_character(c: char) -> String {
    let mut buffer = [0; 4];
    let decomposed =
        DecomposingNormalizerBorrowed::new_nfkd().normalize(c.encode_utf8(&mut buffer));
    let stripped: String = decomposed.chars().filter(|c| !is_mark(*c)).collect();
    let lower = stripped.to_lowercase();
    let lower = replace_first(&lower, &['ς'], |_| "σ");
    let lower = replace_first(&lower, &['\u{2018}', '\u{2019}'], |_| "'");
    replace_first(&lower, &['ł', 'ø', 'đ', 'ð', 'ħ', 'ı'], |c| match c {
        'ł' => "l",
        'ø' => "o",
        'đ' | 'ð' => "d",
        'ħ' => "h",
        _ => "i",
    })
}

/// `foldInPlace`: BMP letters fold one unit at a time; astral characters stay.
fn fold_in_place(text: &str) -> String {
    let folded: String = text
        .chars()
        .map(|c| {
            let code = c as u32;
            if (0x80..=0xffff).contains(&code) {
                let folded = fold_character(c);
                if folded.encode_utf16().count() == 1 {
                    return folded;
                }
            }
            c.to_string()
        })
        .collect();
    folded.to_lowercase()
}

fn is_quote_or_space(c: char) -> bool {
    matches!(c, '"' | '\'' | '`' | '“' | '”' | '‘' | '’') || is_js_space(c)
}

/// `pickedQuery`: folded words, cut to the stored length without splitting a character.
pub fn picked_query(query: &str) -> String {
    let unwrapped = query.trim_matches(is_quote_or_space);
    let normalized = ComposingNormalizerBorrowed::new_nfc().normalize(unwrapped);
    let words = fold_in_place(&normalized)
        .split(is_js_space)
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let mut cut = String::new();
    let mut units = 0;
    for c in words.chars() {
        units += c.len_utf16();
        if units > PICK_MAX_UTF16 {
            break;
        }
        cut.push(c);
    }
    cut.trim_matches(is_js_space).to_owned()
}

/// A JS number as JSON: integral values print without a fraction.
fn number(value: f64) -> Value {
    if value.fract() == 0.0 && value.abs() < 9_007_199_254_740_992.0 {
        #[allow(clippy::cast_possible_truncation)]
        return json!(value as i64);
    }
    json!(value)
}

fn decay(age_ms: f64) -> f64 {
    2f64.powf(-age_ms.max(0.0) / HALF_LIFE_MS)
}

/// `recordThreadOpen(previous, at, query)`.
#[allow(clippy::cast_precision_loss)]
pub fn record_thread_open(previous: Option<&Value>, at_ms: i64, query: Option<&str>) -> Value {
    let at = at_ms as f64;
    let pick = picked_query(query.unwrap_or_default());
    let earlier: Vec<Value> = previous
        .and_then(|p| p["picks"].as_array())
        .into_iter()
        .flatten()
        .filter(|entry| at - entry["at"].as_f64().unwrap_or(f64::NEG_INFINITY) <= PICK_WINDOW_MS)
        .cloned()
        .collect();
    let picks: Vec<Value> = if pick.is_empty() {
        earlier
    } else {
        std::iter::once(json!({"query": pick, "at": number(at)}))
            .chain(
                earlier
                    .into_iter()
                    .filter(|entry| entry["query"] != json!(pick)),
            )
            .take(PICK_LIMIT)
            .collect()
    };
    let opened_at = previous.map_or(at, |p| p["openedAt"].as_f64().unwrap_or(at).max(at));
    let last_scored_at = previous.map(|p| {
        p["scoredAt"]
            .as_f64()
            .or(p["openedAt"].as_f64())
            .unwrap_or(at)
    });
    if let (Some(previous), Some(last)) = (previous, last_scored_at)
        && at - last < OPEN_DEDUPE_MS
    {
        let mut next = previous.clone();
        next["openedAt"] = number(opened_at);
        if last != opened_at {
            next["scoredAt"] = number(last);
        }
        next["picks"] = Value::Array(picks);
        // Encoded in `OrchestrationV2ThreadOpens` field order.
        return super::commands::reorder(next, &["openedAt", "scoredAt", "score", "picks"]);
    }
    let score = match (previous, last_scored_at) {
        (Some(previous), Some(last)) => {
            previous["score"].as_f64().unwrap_or_default() * decay(at - last) + 1.0
        }
        _ => 1.0,
    };
    let mut next = json!({"openedAt": number(opened_at)});
    if at != opened_at {
        next["scoredAt"] = number(at);
    }
    next["score"] = number(score);
    next["picks"] = Value::Array(picks);
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_765_000_000_000;

    #[test]
    fn first_open_scores_one_and_stores_the_folded_pick() {
        let first = record_thread_open(None, NOW, Some("  Upl "));
        assert_eq!(
            first,
            json!({"openedAt": NOW, "score": 1, "picks": [{"query": "upl", "at": NOW}]})
        );
    }

    #[test]
    fn reopening_within_the_dedupe_window_keeps_the_score() {
        let first = record_thread_open(None, NOW, Some("upl"));
        let again = record_thread_open(Some(&first), NOW + 60_000, Some("uploadthing"));
        assert_eq!(again["score"], json!(1));
        assert_eq!(again["openedAt"], json!(NOW + 60_000));
        assert_eq!(again["scoredAt"], json!(NOW));
        assert_eq!(again["picks"][0]["query"], json!("uploadthing"));
        assert_eq!(again["picks"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_later_open_decays_and_adds_one() {
        let first = record_thread_open(None, NOW, None);
        let later = record_thread_open(Some(&first), NOW + 14 * 86_400_000, None);
        assert_eq!(later["score"], json!(1.5));
        assert!(later.get("scoredAt").is_none());
    }

    #[test]
    fn picks_fold_accents_and_cut_long_queries() {
        assert_eq!(picked_query("\"Café Łódź\""), "cafe lodz");
        assert_eq!(picked_query(&"x".repeat(50)).len(), 32);
    }
}
