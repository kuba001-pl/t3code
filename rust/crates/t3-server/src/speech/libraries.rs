//! Where the prebuilt speech libraries are. They lie flat in one folder:
//! `T3CODE_SPEECH_LIBRARY_DIR`, else `speech-libraries` beside this program.

use std::path::PathBuf;

use super::catalog;

const DIRECTORY: &str = "T3CODE_SPEECH_LIBRARY_DIR";

pub(crate) fn directory() -> Option<PathBuf> {
    std::env::var_os(DIRECTORY)
        .filter(|folder| !folder.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            let program = std::env::current_exe().ok()?;
            Some(program.parent()?.join("speech-libraries"))
        })
}

const ONNX_RUNTIME: &str = if cfg!(target_os = "macos") {
    "libonnxruntime.dylib"
} else if cfg!(windows) {
    "onnxruntime.dll"
} else {
    "libonnxruntime.so.1"
};

/// Whether this environment can transcribe with a local model.
pub(crate) fn can_transcribe() -> bool {
    catalog::is_platform_supported()
        && directory().is_some_and(|folder| {
            folder
                .join(t3_speech_native::transcribe::LIBRARY)
                .is_file()
                && folder.join("contract.json").is_file()
        })
}

/// ONNX Runtime, which the clean-up of transcripts uses.
pub(crate) fn onnx_runtime() -> Option<PathBuf> {
    directory()
        .map(|folder| folder.join(ONNX_RUNTIME))
        .filter(|file| file.is_file())
}
