//! Short model names for the composer trigger ("GPT-6-Luna" → "6 Luna"), ported from
//! `packages/provider-core/src/modelShortName.ts` and the families in
//! `client-runtime/src/providerClients.ts`.

const FAMILY_PREFIXES: &[&str] = &["Claude ", "GPT-", "GPT ", "Gemini ", "Muse ", "Grok "];

const VARIANT_WORDS: &[&str] = &[
    "pro",
    "flash",
    "mini",
    "max",
    "lite",
    "nano",
    "ultra",
    "plus",
    "fast",
    "turbo",
    "preview",
    "latest",
    "thinking",
    "reasoning",
    "build",
    "code",
    "image",
    "vision",
    "audio",
    "live",
    "custom",
    "tools",
    "exp",
    "experimental",
    "chat",
    "tts",
    "stt",
    "non",
    "transcribe",
];

/// The model families a driver names natively.
fn native_families(driver: &str) -> &'static [&'static str] {
    match driver {
        "codex" => &["GPT-", "GPT "],
        "claudeAgent" => &["Claude "],
        "antigravity" => &["Gemini "],
        "muse" => &["Muse "],
        "cursor" => &["Grok "],
        _ => &[],
    }
}

/// `^v?\d+(?:\.\d+)*[a-z]?$`, case-insensitive.
fn is_version(word: &str) -> bool {
    let word = word
        .strip_prefix('v')
        .or_else(|| word.strip_prefix('V'))
        .unwrap_or(word);
    let word = word
        .strip_suffix(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(word);
    !word.is_empty()
        && word
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
}

fn non_version_words(text: &str) -> Vec<String> {
    let mut stripped = String::new();
    let mut depth = 0;
    for ch in text.chars() {
        match ch {
            '(' => depth += 1,
            ')' if depth > 0 => {
                depth -= 1;
                stripped.push(' ');
            }
            _ if depth == 0 => stripped.push(ch),
            _ => {}
        }
    }
    stripped
        .split(|c: char| c.is_whitespace() || c == '-')
        .filter(|word| !word.is_empty() && !is_version(word))
        .map(str::to_owned)
        .collect()
}

fn names_model(text: &str) -> bool {
    non_version_words(text)
        .iter()
        .any(|word| !VARIANT_WORDS.contains(&word.to_lowercase().as_str()))
}

/// `VENDOR_PREFIX`: "Anthropic: " style qualifiers before the model name.
fn strip_vendor(name: &str) -> &str {
    let Some((vendor, rest)) = name.split_once(": ") else {
        return name;
    };
    let mut chars = vendor.chars();
    let starts_upper = chars.next().is_some_and(|c| c.is_ascii_uppercase());
    let valid = starts_upper
        && vendor.len() <= 25
        && vendor
            .chars()
            .all(|c| c.is_alphanumeric() || "_.&- ".contains(c));
    if valid && rest.starts_with(|c: char| !c.is_whitespace()) {
        rest
    } else {
        name
    }
}

fn without_family(name: &str, native: &[&str]) -> Option<String> {
    let prefix = FAMILY_PREFIXES
        .iter()
        .find(|prefix| name.starts_with(**prefix))?;
    let rest = name[prefix.len()..].trim();
    let keep = if native.contains(prefix) {
        !non_version_words(rest).is_empty()
    } else {
        names_model(rest)
    };
    if !keep {
        return None;
    }
    Some(if rest.contains(char::is_whitespace) {
        rest.to_owned()
    } else {
        rest.replace('-', " ")
    })
}

/// The trigger's label for a model: its short name, else derived from its name.
pub fn trigger_name(name: &str, short_name: Option<&str>, driver: &str) -> String {
    if let Some(short) = short_name.filter(|short| !short.is_empty()) {
        return short.to_owned();
    }
    let unprefixed = strip_vendor(name);
    without_family(unprefixed, native_families(driver)).unwrap_or_else(|| {
        if names_model(unprefixed) {
            unprefixed.to_owned()
        } else {
            name.to_owned()
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortens_like_the_web() {
        assert_eq!(trigger_name("GPT-6-Luna", None, "codex"), "6 Luna");
        assert_eq!(
            trigger_name("Claude Opus 5.5", None, "claudeAgent"),
            "Opus 5.5"
        );
        assert_eq!(trigger_name("Showcase", None, "acpRegistry"), "Showcase");
        assert_eq!(
            trigger_name("Anthropic: Claude Opus 5.5", None, "openrouter"),
            "Opus 5.5"
        );
        assert_eq!(trigger_name("x", Some("Short"), "codex"), "Short");
    }
}
