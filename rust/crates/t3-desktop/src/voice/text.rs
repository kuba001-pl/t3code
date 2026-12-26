//! Where a transcript goes in a draft, and the words that steer recognition
//! (`resolveTranscriptCommit`, `packages/shared/src/speech.ts`). Positions are byte offsets.

use std::collections::HashSet;
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Value, json};

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Draft {
    pub text: String,
    pub selection: Range<usize>,
}

impl Draft {
    /// With the caret after the text, for a draft without a text box.
    pub fn at_end(text: String) -> Self {
        let end = text.len();
        Self {
            text,
            selection: end..end,
        }
    }
}

/// Languages written without spaces between words.
const SPACELESS: [&str; 8] = ["ja", "zh", "cmn", "yue", "th", "lo", "km", "my"];

/// Where `position` in `before` lands in `text`, placed after anything inserted at it. An edit
/// over repeated text fits in more than one place; `suffix_first` picks the other end.
fn map_position(before: &str, text: &str, position: usize, suffix_first: bool) -> usize {
    let prefix_of = |a: &str, b: &str| -> usize {
        let same = a.chars().zip(b.chars()).take_while(|(a, b)| a == b);
        same.map(|(a, _)| a.len_utf8()).sum()
    };
    let suffix_of = |a: &str, b: &str| -> usize {
        let same = a.chars().rev().zip(b.chars().rev());
        let same = same.take_while(|(a, b)| a == b);
        same.map(|(a, _)| a.len_utf8()).sum()
    };
    let (prefix, suffix) = if suffix_first {
        let suffix = suffix_of(before, text);
        let (a, b) = (
            &before[..before.len() - suffix],
            &text[..text.len() - suffix],
        );
        (prefix_of(a, b), suffix)
    } else {
        let prefix = prefix_of(before, text);
        (prefix, suffix_of(&before[prefix..], &text[prefix..]))
    };
    if position < prefix {
        position
    } else if position >= before.len() - suffix {
        position + text.len() - before.len()
    } else {
        text.len() - suffix
    }
}

/// The draft with the transcript in it and the caret behind it, or `None` when nothing was said.
/// An edit made while recording is never replaced.
pub fn commit(
    captured: &Draft,
    current: &str,
    transcript: &str,
    language: &str,
) -> Option<(String, usize)> {
    static WORD_END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:\p{L}|\p{M}|\p{N}|[.!?,:;)\]}'"])$"#).expect("a valid pattern")
    });
    static LATIN_END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:[\p{Latin}0-9]\p{M}*|[.!?,:;)\]}'"])$"#).expect("a valid pattern")
    });
    static WORD_START: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^[\p{L}\p{M}\p{N}(\[{'"]"#).expect("a valid pattern"));
    static LATIN_START: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"^[\p{Latin}0-9(\[{'"]"#).expect("a valid pattern"));
    static SAID_FIRST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[\p{Latin}\p{N}]").expect("a valid pattern"));
    static SAID_LAST: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{Latin}\p{N}]\p{M}*$").expect("a valid pattern"));

    let said = transcript.trim();
    if said.is_empty() {
        return None;
    }
    let range = if current == captured.text {
        captured.selection.clone()
    } else {
        let mapped = |suffix_first| {
            map_position(
                &captured.text,
                current,
                captured.selection.end,
                suffix_first,
            )
        };
        let end = mapped(false).max(mapped(true));
        end..end
    };
    let (left, right) = (&current[..range.start], &current[range.end..]);
    let language = language
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let mut insertion = said.to_owned();
    if range.is_empty() && !SPACELESS.contains(&language.as_str()) {
        // Without a known language only Latin letters say that words are apart.
        let auto = language == "auto";
        let (ends, starts) = if auto {
            (&LATIN_END, &LATIN_START)
        } else {
            (&WORD_END, &WORD_START)
        };
        let before = (!auto || SAID_FIRST.is_match(said))
            && ends.is_match(left)
            && right.chars().next().is_none_or(char::is_whitespace);
        let after = (!auto || SAID_LAST.is_match(said))
            && starts.is_match(right)
            && left.chars().next_back().is_none_or(char::is_whitespace);
        if before {
            insertion.insert(0, ' ');
        }
        if after {
            insertion.push(' ');
        }
    }
    let caret = left.len() + insertion.len();
    Some((format!("{left}{insertion}{right}"), caret))
}

/// `vocabularyKey`.
pub fn vocabulary_key(word: &str) -> String {
    let normal = icu_normalizer::ComposingNormalizerBorrowed::new_nfc();
    normal.normalize(word.trim()).to_lowercase()
}

fn strings(value: &Value) -> impl Iterator<Item = &str> {
    let list = value.as_array().map_or(&[][..], Vec::as_slice);
    list.iter().filter_map(Value::as_str)
}

/// `resolveSpeechVocabulary`: the project's spellings, then the person's; and terms that only
/// steer recognition.
pub fn vocabulary(personal: &Value, project: &Value, hints: &[&str]) -> (Value, Vec<String>) {
    let mut seen = HashSet::new();
    let mut words = Vec::new();
    for list in [project, personal] {
        for entry in list.as_array().into_iter().flatten() {
            let term = entry["term"].as_str().unwrap_or_default();
            if !seen.insert(vocabulary_key(term)) {
                continue;
            }
            let aliases: Vec<&str> = strings(&entry["aliases"])
                .filter(|alias| seen.insert(vocabulary_key(alias)))
                .collect();
            words.push(json!({"term": term, "aliases": aliases}));
        }
    }
    words.truncate(100);
    let mut known: HashSet<String> = words
        .iter()
        .flat_map(|word| {
            word["term"]
                .as_str()
                .into_iter()
                .chain(strings(&word["aliases"]))
        })
        .map(vocabulary_key)
        .collect();
    let mut steering = Vec::new();
    for hint in hints {
        let term = hint.split_whitespace().collect::<Vec<_>>().join(" ");
        let long = term.encode_utf16().count() > 50;
        if !term.is_empty() && !long && known.insert(vocabulary_key(&term)) {
            steering.push(term);
        }
    }
    (Value::Array(words), steering)
}

/// `cleanupContext`: the draft around the selection, for the model that cleans the transcript up.
pub fn cleanup_context(draft: &Draft) -> Value {
    const LIMIT: usize = 1024;
    let units: Vec<u16> = draft.text.encode_utf16().collect();
    let at = |byte: usize| {
        let byte = byte.min(draft.text.len());
        draft.text[..byte].encode_utf16().count()
    };
    let start = at(draft.selection.start);
    let end = at(draft.selection.end).max(start);
    let from = start.saturating_sub(LIMIT);
    let selected = end.min(start + LIMIT);
    let mut around = units[from..selected].to_vec();
    around.extend(&units[end..units.len().min(end + LIMIT)]);
    json!({
        "text": String::from_utf16_lossy(&around),
        "selection": {"start": start - from, "end": selected - from},
    })
}

/// `cloudSpeechLanguages.languages`.
pub const CLOUD_LANGUAGES: [&str; 34] = [
    "ar", "bg", "ca", "cs", "da", "de", "el", "en", "es", "fa", "fi", "fr", "hi", "hr", "hu", "id",
    "it", "ja", "ko", "mk", "ms", "nl", "pl", "pt", "ro", "ru", "sk", "sv", "th", "tr", "uk", "ur",
    "vi", "zh",
];

/// `effectiveSpeechLanguage`: what the model writes when `intent` is asked for.
pub fn effective_language<'a>(languages: &[&'a str], detects: bool, intent: &'a str) -> &'a str {
    match languages {
        [only] => only,
        _ if intent != "auto" && languages.contains(&intent) => intent,
        _ if detects => "auto",
        _ if languages.contains(&"en") => "en",
        _ => languages.first().copied().unwrap_or("auto"),
    }
}

/// The languages a model or status lists.
pub fn languages(model: &Value) -> Vec<&str> {
    strings(&model["languages"]).collect()
}

/// [`effective_language`] of a catalog entry.
pub fn model_language<'a>(model: &'a Value, intent: &'a str) -> &'a str {
    let detects = model["supportsLanguageDetection"] == true;
    effective_language(&languages(model), detects, intent)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Recommended,
    Faster,
    Accurate,
}

struct Scored<'a> {
    id: &'a str,
    /// The mean error over the wanted languages, and the worst of them.
    error: f64,
    worst: f64,
    wait: f64,
    cost: f64,
}

/// `recommendSpeechModels` with `speechRecommendationPolicy.json`: the best model for the
/// languages at this machine's speed, a faster one and a more accurate one.
pub fn recommend<'a>(
    models: impl Iterator<Item = &'a Value>,
    wanted: &[&str],
    tier: Option<&str>,
) -> Vec<(&'a str, Role)> {
    const FREE_WAIT: f64 = 3.;
    const WAIT_WEIGHT: f64 = 0.5;
    const MAX_WAIT: f64 = 5.;
    const MAX_ERROR: f64 = 20.;
    const ACCURATE_MAX_WAIT: f64 = 10.;
    const FAST_MAX_WAIT: f64 = 4.;
    let Some(tier) = tier.filter(|_| !wanted.is_empty()) else {
        return Vec::new();
    };
    let score = |model: &'a Value| -> Option<Scored<'a>> {
        let speaks = languages(model);
        if !wanted.iter().all(|language| speaks.contains(language)) {
            return None;
        }
        let wait = seconds_per_30s(model, tier).filter(|wait| *wait >= 0.)?;
        let accuracy = &model["benchmark"]["accuracy"];
        let errors: Vec<f64> = wanted
            .iter()
            .map(|language| accuracy[*language]["errorPercent"].as_f64())
            .collect::<Option<_>>()?;
        if errors.iter().any(|error| *error < 0.) {
            return None;
        }
        let error = (errors.iter().map(|e| e.ln()).sum::<f64>() / errors.len() as f64).exp();
        Some(Scored {
            id: model["id"].as_str()?,
            error,
            worst: errors.iter().copied().fold(0., f64::max),
            wait,
            cost: error + WAIT_WEIGHT * (wait - FREE_WAIT).max(0.),
        })
    };
    let scored: Vec<Scored> = models.filter_map(score).collect();
    fn lowest<'s, 'a>(
        items: impl Iterator<Item = &'s Scored<'a>>,
        by: impl Fn(&Scored) -> f64,
    ) -> Option<&'s Scored<'a>> {
        items.reduce(|best, item| if by(item) < by(best) { item } else { best })
    }
    let useful: Vec<&Scored> = scored.iter().filter(|m| m.worst < MAX_ERROR).collect();
    if useful.is_empty() {
        let best = lowest(scored.iter(), |m| m.worst + m.error / 1000.);
        return best
            .map(|best| (best.id, Role::Recommended))
            .into_iter()
            .collect();
    }
    let pool = || useful.iter().copied();
    let best = lowest(pool().filter(|m| m.wait <= MAX_WAIT), |m| m.cost)
        .or_else(|| lowest(pool(), |m| m.cost));
    let Some(best) = best else {
        return Vec::new();
    };
    let quicker = || pool().filter(|m| m.wait < best.wait);
    let fast = lowest(quicker().filter(|m| m.wait <= FAST_MAX_WAIT), |m| m.error)
        .or_else(|| lowest(quicker(), |m| m.wait + m.error / 1000.));
    let accurate = pool().filter(|m| m.error < best.error && m.wait <= ACCURATE_MAX_WAIT);
    let accurate = lowest(accurate, |m| m.error);
    let mut roles: Vec<(&str, Role)> = vec![(best.id, Role::Recommended)];
    for (model, role) in [(fast, Role::Faster), (accurate, Role::Accurate)] {
        if let Some(model) = model
            && roles.iter().all(|(id, _)| *id != model.id)
        {
            roles.push((model.id, role));
        }
    }
    roles
}

/// A model's measured wait for 30 seconds of speech. Older servers send one number, for the
/// accelerated tier, and the processor's beside it.
pub fn seconds_per_30s(model: &Value, tier: &str) -> Option<f64> {
    let benchmark = &model["benchmark"];
    let times = &benchmark["secondsPer30s"];
    match (times.is_object(), tier) {
        (true, _) => times[tier].as_f64(),
        (false, "cpu") => benchmark["cpuSecondsPer30s"].as_f64(),
        (false, _) => times.as_f64(),
    }
}

/// What first-run setup offers.
pub struct Offer {
    pub model: Value,
    pub language: Option<String>,
    pub recommended: bool,
}

/// `chooseSetupSpeechModel`.
pub fn choose_setup_model(
    models: &[Value],
    selected: &str,
    intent: &str,
    preferred: &[String],
    tier: Option<&str>,
) -> Option<Offer> {
    let is_selected = |model: &&Value| model["id"] == selected;
    if intent == "auto" && preferred.is_empty() {
        return models.iter().find(is_selected).map(|model| Offer {
            model: model.clone(),
            language: None,
            recommended: false,
        });
    }
    let asked = [intent.to_owned()];
    let tried = if intent == "auto" {
        preferred
    } else {
        &asked[..]
    };
    tried.iter().find_map(|language| {
        let capable: Vec<&Value> = models
            .iter()
            .filter(|model| {
                let writes = model_language(model, intent);
                writes == language
                    || writes == "auto" && languages(model).contains(&language.as_str())
            })
            .collect();
        let best = recommend(capable.iter().copied(), &[language.as_str()], tier)
            .first()
            .map(|(id, _)| *id);
        let model = capable
            .iter()
            .copied()
            .find(is_selected)
            .or_else(|| {
                let best = best?;
                capable.iter().copied().find(|model| model["id"] == best)
            })
            .or_else(|| capable.first().copied())?;
        Some(Offer {
            model: model.clone(),
            language: Some(language.clone()),
            recommended: best.is_some_and(|best| model["id"] == best),
        })
    })
}

/// `speechModelDownloadPercent`: the last byte can arrive before the file is written.
pub fn download_percent(downloaded: f64, size: f64) -> u8 {
    (downloaded * 100. / size.max(1.)).floor().clamp(0., 99.) as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(text: &str, at: Range<usize>, now: &str, said: &str, language: &str) -> String {
        let captured = Draft {
            text: text.into(),
            selection: at,
        };
        let (text, caret) = commit(&captured, now, said, language).unwrap();
        format!("{}|{}", &text[..caret], &text[caret..])
    }

    /// The cases of `controller.test.ts`: spaces between words, and drafts edited meanwhile.
    #[test]
    fn transcripts_join_the_draft_as_words() {
        for (text, at, now, said, language, expected) in [
            ("hello", 5..5, "hello", "world", "en-US", "hello world|"),
            ("world", 0..0, "world", "hello", "en-US", "hello |world"),
            ("a b", 1..1, "a b", "x", "en", "a x| b"),
            ("old text", 0..3, "old text", " new ", "en", "new| text"),
            ("你好", 6..6, "你好", "世界", "zh-CN", "你好世界|"),
            ("你好", 6..6, "你好", "世界", "auto", "你好世界|"),
            (
                "cafe\u{301}",
                6..6,
                "cafe\u{301}",
                "bar",
                "auto",
                "cafe\u{301} bar|",
            ),
            ("say ", 4..4, "say ", "it", "en", "say it|"),
            // An edit while recording is kept, and what was said follows it.
            ("ab", 2..2, "ab [1]", "c", "en", "ab [1] c|"),
            ("aa", 1..1, "aaa", "b", "en", "aab|a"),
            ("x😀", 5..5, "x😀😁", "y", "en", "x😀😁y|"),
            (
                "코드를",
                9..9,
                "코드를",
                "검토해 주세요",
                "ko-KR",
                "코드를 검토해 주세요|",
            ),
            (
                "修正キャッシュ",
                21..21,
                "修正キャッシュ",
                "テストも",
                "ja-JP",
                "修正キャッシュテストも|",
            ),
            (
                "hello world",
                6..11,
                "hello [cite]world",
                "new text",
                "en",
                "hello [cite]world new text|",
            ),
            (
                "hello world",
                6..6,
                "hello [cite] world",
                "new text",
                "en",
                "hello [cite] new text| world",
            ),
        ] {
            assert_eq!(put(text, at, now, said, language), expected, "{text:?}");
        }
        assert_eq!(commit(&Draft::default(), "", "  ", "en"), None);
    }

    #[test]
    fn the_projects_spellings_win_and_hints_only_steer() {
        let personal = json!([
            {"term": "Kubernetes", "aliases": ["k8s", "cube"]},
            {"term": "T3", "aliases": []},
        ]);
        let project = json!([{"term": "kubernetes ", "aliases": ["cube"]}]);
        let (words, hints) = vocabulary(&personal, &project, &["", " My  App ", "t3"]);
        assert_eq!(
            words,
            json!([
                {"term": "kubernetes ", "aliases": ["cube"]},
                {"term": "T3", "aliases": []},
            ])
        );
        assert_eq!(hints, ["My App"]);
    }

    #[test]
    fn a_model_is_recommended_for_the_language_and_the_machine() {
        let model = |id: &str, error: f64, cpu: f64| {
            json!({
                "id": id, "languages": ["en", "pl"], "supportsLanguageDetection": true,
                "benchmark": {
                    "accuracy": {"pl": {"grade": "A", "errorPercent": error}},
                    "secondsPer30s": {"cpu": cpu, "accelerated": null},
                },
            })
        };
        let models = [
            model("slow", 4., 9.),
            model("good", 6., 3.5),
            model("quick", 12., 0.5),
        ];
        assert_eq!(
            recommend(models.iter(), &["pl"], Some("cpu")),
            [
                ("good", Role::Recommended),
                ("quick", Role::Faster),
                ("slow", Role::Accurate)
            ]
        );
        assert!(recommend(models.iter(), &["pl"], Some("accelerated")).is_empty());
        let preferred = ["pl".to_owned()];
        let offer = choose_setup_model(&models, "none", "auto", &preferred, Some("cpu"));
        let offer = offer.unwrap();
        assert_eq!(
            (offer.model["id"].as_str(), offer.recommended),
            (Some("good"), true)
        );
    }
}
