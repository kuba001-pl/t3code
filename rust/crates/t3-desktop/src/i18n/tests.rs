use std::collections::HashSet;

use super::*;

struct Language;

/// The test's own thread shows `tag` until the value is dropped.
fn in_language(tag: &str) -> Language {
    let at = LANGUAGES.iter().position(|known| *known == tag);
    HERE.set(at.map_or(0, |at| u8::try_from(at + 1).expect("few languages")));
    Language
}

impl Drop for Language {
    fn drop(&mut self) {
        HERE.set(0);
    }
}

fn catalog_of(tag: &str) -> &'static Catalog {
    let _language = in_language(tag);
    catalog()
}

#[test]
fn messages_take_values_plurals_and_choices() {
    let checks = |count: usize| tr!("{count} checks", count);
    assert_eq!([1, 2].map(checks), ["1 check", "2 checks"]);
    let merge = |term: &str| tr!("Create PR", term);
    assert_eq!(
        ["pr", "mr", "cr"].map(merge),
        ["Create PR", "Create MR", "Create change request"]
    );
    // Polish has forms for 1, 2 to 4 and the rest.
    let _polish = in_language("pl");
    assert_eq!(t("Settings"), "Ustawienia");
    let forms: HashSet<String> = [1, 2, 5]
        .map(|count| checks(count).replace(char::is_numeric, ""))
        .into();
    assert_eq!(forms.len(), 3, "{forms:?}");
    assert_eq!(checks(22).replace("22", "2"), checks(2));
    assert_eq!(long_date((2026, 1, 3)), "3 stycznia 2026");
    // What the files do not have stays English.
    assert_eq!(t("No such text"), "No such text");
    assert_eq!(tr!("No such {thing}", thing = 1), "No such 1");
}

#[test]
fn marked_parts_stay_apart_in_every_language() {
    for tag in LANGUAGES {
        let _language = in_language(tag);
        let [before, link, after] = around(tr_pieces!(
            "T3 Code collects pseudonymous product usage data to improve the app. To opt out, see the privacy policy."
        ));
        assert!(!link.is_empty() && !(before + &after).is_empty(), "{tag}");
        let (title, text) = question(&tr!(
            "Delete {file}? The workflows it defines can no longer be started.",
            file = "a.ts"
        ));
        assert!(title.contains("a.ts") && !text.is_empty(), "{tag}: {title}");
    }
}

#[test]
fn a_setting_or_the_system_picks_the_language() {
    let pick = |setting: &str, system: &[&str]| {
        let system: Vec<String> = system.iter().map(|tag| (*tag).to_owned()).collect();
        resolve(setting, &system)
    };
    let at = |tag: &str| {
        1 + LANGUAGES
            .iter()
            .position(|known| *known == tag)
            .expect("known") as u8
    };
    assert_eq!(pick("de", &["en_US"]), at("de"));
    assert_eq!(pick("system", &["zh_TW", "en_GB"]), 0);
    assert_eq!(pick("system", &["it", "fr_CA"]), at("fr"));
    assert_eq!(pick("system", &["pt_BR"]), at("pt-BR"));
    assert_eq!(pick("system", &[]), 0);
}

/// The texts the app names must be the web's, or they silently stay English when a text there is
/// reworded.
#[test]
fn every_text_is_one_of_the_webs() {
    let known: HashSet<u64> = include_str!(concat!(env!("OUT_DIR"), "/known.txt"))
        .lines()
        .filter_map(|id| u64::from_str_radix(id, 16).ok())
        .collect();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut missing = Vec::new();
    let mut found = 0;
    let mut folders = vec![root];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).expect("source folder") {
            let path = entry.expect("source file").path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            if path.ends_with("i18n.rs") || path.ends_with("i18n/tests.rs") {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("source text");
            for text in texts(&source) {
                found += 1;
                let nameless = nameless(&text);
                if !known.contains(&key(&text))
                    && !known.contains(&key(&format!("{nameless}{FIELD}")))
                {
                    missing.push(format!("{}: {text}", path.display()));
                }
            }
        }
    }
    assert!(found > 3_000, "found only {found} texts");
    assert!(missing.is_empty(), "{}", missing.join("\n"));
}

/// The literals of `t("…")`, `tr!("…")` and `tr_pieces!("…")`.
fn texts(source: &str) -> Vec<String> {
    let mut texts = Vec::new();
    for call in ["t(", "tr!(", "tr_pieces!("] {
        for (at, _) in source.match_indices(call) {
            let before = source[..at].chars().next_back();
            if before.is_some_and(|before| before.is_alphanumeric() || "_.!".contains(before)) {
                continue;
            }
            let rest = source[at + call.len()..].trim_start();
            if let Some(rest) = rest.strip_prefix('"') {
                texts.push(literal(rest));
            }
        }
    }
    texts
}

/// A string literal's value, from after its opening quote.
fn literal(source: &str) -> String {
    let mut text = String::new();
    let mut letters = source.chars();
    while let Some(letter) = letters.next() {
        match letter {
            '"' => break,
            '\\' => match letters.next() {
                Some('n') => text.push('\n'),
                Some('u') => {
                    let code: String = letters.by_ref().take_while(|c| *c != '}').collect();
                    let code = u32::from_str_radix(code.trim_start_matches('{'), 16);
                    text.extend(code.ok().and_then(char::from_u32));
                }
                Some('\n') => {
                    let rest = letters.as_str().trim_start();
                    letters = rest.chars();
                }
                Some(other) => text.push(other),
                None => {}
            },
            other => text.push(other),
        }
    }
    text
}

fn nameless(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('{') {
        out.push_str(before);
        out.push_str("{}");
        rest = after.split_once('}').map_or("", |(_, rest)| rest);
    }
    out + rest
}

#[test]
fn every_language_reads_whole() {
    let english = include_str!(concat!(env!("OUT_DIR"), "/known.txt"))
        .lines()
        .count();
    for tag in LANGUAGES {
        let messages = catalog_of(tag).len();
        assert!(
            messages * 10 > english * 9,
            "{tag} has {messages} of {english}"
        );
    }
}
