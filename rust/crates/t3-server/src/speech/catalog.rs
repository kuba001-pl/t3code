//! The speech models a person can download, and what each understands (`model.ts`,
//! `platform.ts`, `nativeLanguage.ts`, `silero.ts`).

use std::sync::LazyLock;

use serde::Deserialize;
use serde_json::Value;

use super::store::ModelFile;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SpeechModel {
    pub id: String,
    pub revision: String,
    pub name: String,
    pub description: String,
    pub filename: String,
    pub size: u64,
    pub sha256: String,
    pub languages: Vec<String>,
    pub benchmark: Benchmark,
    pub recommended: bool,
    pub supports_streaming: bool,
    pub supports_language_detection: bool,
    pub supports_translation: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Benchmark {
    pub accuracy: Value,
    pub seconds_per_30s: SecondsPer30s,
}

#[derive(Debug, Deserialize)]
pub(crate) struct SecondsPer30s {
    pub cpu: Value,
    pub accelerated: Value,
}

impl SpeechModel {
    pub fn file(&self) -> ModelFile {
        ModelFile {
            id: self.id.clone(),
            filename: self.filename.clone(),
            revision: self.revision.clone(),
            size: self.size,
            sha256: self.sha256.clone(),
            url: None,
        }
    }

    /// The language the model can produce from the one asked for.
    pub fn effective_language<'a>(&'a self, intent: &'a str) -> &'a str {
        effective_language(&self.languages, self.supports_language_detection, intent)
    }
}

fn effective_language<'a>(languages: &'a [String], detects: bool, intent: &'a str) -> &'a str {
    if let [only] = languages {
        return only;
    }
    if intent != "auto" && languages.iter().any(|language| language == intent) {
        return intent;
    }
    if detects {
        return "auto";
    }
    languages
        .iter()
        .find(|language| *language == "en")
        .or(languages.first())
        .map_or("auto", String::as_str)
}

pub(crate) fn models() -> &'static [SpeechModel] {
    #[derive(Deserialize)]
    struct Catalog {
        models: Vec<SpeechModel>,
    }
    static MODELS: LazyLock<Vec<SpeechModel>> = LazyLock::new(|| {
        serde_json::from_str::<Catalog>(include_str!("catalog.json"))
            .expect("the bundled speech catalog")
            .models
    });
    &MODELS
}

const DEFAULT_MODEL_ID: &str = "handy-computer/parakeet-unified-en-0.6b-gguf";

pub(crate) fn find(id: &str) -> Option<&'static SpeechModel> {
    models().iter().find(|model| model.id == id)
}

pub(crate) fn find_or_default(id: &str) -> &'static SpeechModel {
    find(id)
        .or_else(|| find(DEFAULT_MODEL_ID))
        .expect("the default speech model is in the catalog")
}

/// Finds pauses and silence. Downloaded beside the first speech model.
pub(crate) fn silero() -> ModelFile {
    ModelFile {
        id: "handy-computer/silero-vad-v6.2-gguf".into(),
        revision: "97bbd75179f535e4708bccdf61e9278b8b60dfc7".into(),
        filename: "silero-vad-v6.2-F32.gguf".into(),
        size: 1_241_056,
        sha256: "0d871a800c420fdd5d1b17a3aea4296d1c39608f0ff4a9295eb76457eb1c88e6".into(),
        url: None,
    }
}

/// transcribe.cpp takes a language only as the GGUF's own `general.languages` spells it.
/// "auto" omits the hint.
pub(crate) fn native_language(advertised: &[String], language: &str) -> Option<String> {
    if language == "auto" {
        return None;
    }
    let tag = |value: &str| value.to_lowercase().replace('_', "-");
    let wanted = tag(language);
    let found = advertised
        .iter()
        .find(|entry| *entry == language)
        .or_else(|| advertised.iter().find(|entry| tag(entry) == wanted))
        .or_else(|| {
            advertised
                .iter()
                .filter(|_| !wanted.contains('-'))
                .find(|entry| tag(entry).split('-').next() == Some(&wanted))
        });
    Some(found.map_or_else(|| language.to_owned(), Clone::clone))
}

/// `process.platform` and `process.arch`.
pub(crate) fn platform() -> (&'static str, &'static str) {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let architecture = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    };
    (platform, architecture)
}

/// Whether the speech libraries exist for this kind of machine at all.
pub(crate) fn is_platform_supported() -> bool {
    let (platform, architecture) = platform();
    if platform == "linux" && !cfg!(target_env = "gnu") {
        return false;
    }
    matches!(
        (platform, architecture),
        ("darwin" | "linux", "arm64" | "x64") | ("win32", "x64")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_use_the_spelling_of_the_loaded_model() {
        let advertised = ["de-DE", "en-US", "zh"].map(String::from);
        let hint = |language| native_language(&advertised, language);
        assert_eq!(hint("auto"), None);
        assert_eq!(hint("de").as_deref(), Some("de-DE"));
        assert_eq!(hint("en_us").as_deref(), Some("en-US"));
        assert_eq!(hint("en-GB").as_deref(), Some("en-GB"));
        assert_eq!(hint("zh").as_deref(), Some("zh"));
    }
}
