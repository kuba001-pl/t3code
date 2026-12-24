//! The voices that run on this environment, and the library they run on (the catalog of
//! `LocalSpeechSynthesis.ts` and `packages/audio-cpp/src/runtime.ts`).

use std::collections::HashMap;
use std::sync::LazyLock;

use serde::Deserialize;

use super::catalog::platform;
use super::store::ModelFile;

/// What `speechSynthesisRequest.model` names to manage the word timing model like a voice.
pub(crate) const WORD_TIMING: &str = "word-timing";

#[derive(Debug, Deserialize)]
pub(crate) struct Clip {
    pub file: ModelFile,
    /// What the speaker says in it.
    pub text: String,
}

/// A preset the model names itself, one it reads from its own file, or a speaker it imitates.
#[derive(Debug, Deserialize)]
pub(crate) struct Voice {
    pub id: String,
    /// For ids that read poorly, such as `Uncle_Fu`.
    pub name: Option<String>,
    pub file: Option<ModelFile>,
    pub clip: Option<Clip>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalModel {
    pub id: String,
    pub name: String,
    pub description: String,
    pub recommended: bool,
    pub file: ModelFile,
    /// Whether the model honors the speed option; clients speed up playback for the rest.
    pub applies_speed: bool,
    pub languages: Vec<String>,
    /// Whether it reads through the shared eSpeak data, installed and removed with it.
    pub uses_espeak: bool,
    /// Whether its text needs the clean-up of Supertonic's own implementation.
    pub supertonic: bool,
    /// The request option that carries a clip's transcript, for models that want one.
    pub clip_text: Option<String>,
    /// False for a model with one voice and no option to choose it.
    pub voice_option: bool,
    pub options: HashMap<String, String>,
    /// False for a model that takes its language from the voice.
    pub takes_language: bool,
    /// The clips that several models share, when it has no voices of its own.
    #[serde(default)]
    clip_voices: bool,
    #[serde(default)]
    voices: Vec<Voice>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Runtime {
    pub filename: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    /// The library inside the archive.
    pub library: String,
    /// What the build accelerates; every build also runs on the CPU.
    pub backend: String,
    /// The oldest glibc the build loads on.
    minimum_glibc: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Catalog {
    version: String,
    espeak_data: ModelFile,
    runtimes: HashMap<String, Runtime>,
    models: Vec<LocalModel>,
    clip_voices: Vec<Voice>,
}

static CATALOG: LazyLock<Catalog> = LazyLock::new(|| {
    serde_json::from_str(include_str!("synthesis_catalog.json")).expect("the bundled voice catalog")
});

/// The first model is the default, and the first voice of each is its default.
pub(crate) fn models() -> &'static [LocalModel] {
    &CATALOG.models
}

pub(crate) fn find(id: &str) -> Option<&'static LocalModel> {
    models().iter().find(|model| model.id == id)
}

pub(crate) fn runtime_version() -> &'static str {
    &CATALOG.version
}

impl LocalModel {
    pub fn voices(&self) -> &'static [Voice] {
        if self.clip_voices {
            return &CATALOG.clip_voices;
        }
        find(&self.id).map_or(&[], |model| &model.voices)
    }

    pub fn espeak_data(&self) -> Option<&'static ModelFile> {
        self.uses_espeak.then(|| &CATALOG.espeak_data)
    }

    pub fn files(&'static self) -> Vec<&'static ModelFile> {
        let voices = self.voices();
        std::iter::once(&self.file)
            .chain(voices.iter().filter_map(|voice| voice.file.as_ref()))
            .chain(
                voices
                    .iter()
                    .filter_map(|voice| Some(&voice.clip.as_ref()?.file)),
            )
            .chain(self.espeak_data())
            .collect()
    }
}

impl Runtime {
    pub fn file(&self) -> ModelFile {
        ModelFile {
            id: "pingdotgg/audio.cpp".into(),
            revision: runtime_version().into(),
            filename: self.filename.clone(),
            url: Some(self.url.clone()),
            size: self.size,
            sha256: self.sha256.clone(),
        }
    }
}

/// Meta's MMS-300M forced aligner (CC BY-NC 4.0), quantized to `Q4_K` by the converter of audio.cpp.
pub(crate) fn aligner() -> &'static ModelFile {
    static FILE: LazyLock<ModelFile> = LazyLock::new(|| ModelFile {
        id: "yashsingh1/mms-forced-aligner-gguf".into(),
        revision: "27a009eb567352da0f88adc3e4c02184dd8fe9fe".into(),
        filename: "mms-forced-aligner-q4_k.gguf".into(),
        size: 205_171_744,
        sha256: "fe9fddf7040a98e3ed5d8792663556b1d35d58f82790917ed600367a6ec1e9c3".into(),
        url: None,
    });
    &FILE
}

fn is_at_least(version: &str, minimum: &str) -> bool {
    let number = |text: &str| {
        let mut parts = text.split('.').map(|part| part.parse::<u32>().unwrap_or(0));
        (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
    };
    number(version) >= number(minimum)
}

/// The build for this environment, or why it cannot run local voices.
pub(crate) fn runtime() -> Result<&'static Runtime, String> {
    let (platform, architecture) = platform();
    let has_builds = platform != "linux" || cfg!(target_env = "gnu");
    let runtime = CATALOG
        .runtimes
        .get(&format!("{platform}-{architecture}"))
        .filter(|_| has_builds)
        .ok_or_else(|| {
            format!("Local speech models are not available on {platform}-{architecture}.")
        })?;
    if let Some(minimum) = &runtime.minimum_glibc {
        let version = t3_speech_native::glibc_version();
        if !version
            .as_deref()
            .is_some_and(|version| is_at_least(version, minimum))
        {
            return Err(format!(
                "Local speech models need glibc {minimum} or newer. This environment has glibc {}.",
                version.as_deref().unwrap_or("unknown")
            ));
        }
    }
    Ok(runtime)
}

/// The language a model declares for a setting such as `en-US`; nothing for `auto`.
pub(crate) fn language<'a>(setting: &str, languages: &'a [String]) -> Option<&'a String> {
    let wanted = setting.to_lowercase();
    let base = wanted.split('-').next().unwrap_or_default();
    let find = |matches: &dyn Fn(&str) -> bool| {
        languages
            .iter()
            .find(|language| matches(&language.to_lowercase()))
    };
    find(&|language| language == wanted)
        .or_else(|| find(&|language| language == base))
        .or_else(|| find(&|language| language.split('-').next() == Some(base)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_language_setting_picks_the_nearest_declared_one() {
        let declared = ["en-US", "pt", "zh-CN"].map(String::from);
        let pick = |setting| language(setting, &declared).map(String::as_str);
        assert_eq!(pick("EN-us"), Some("en-US"));
        assert_eq!(pick("pt-BR"), Some("pt"));
        assert_eq!(pick("zh-TW"), Some("zh-CN"));
        assert_eq!(pick("auto"), None);
    }
}
