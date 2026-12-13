//! `isBinaryFormat` (`apps/server/src/vcs/binaryFormatDiff.ts`): formats git would line-count
//! when their first 8 KB hold no NUL byte. Matched by extension, as `filePreviewKind` does for a
//! name without a MIME type.

const BINARY_EXTENSIONS: &[&str] = &[
    // image (SVG is text)
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "avif", "heic", "heif", "tif", "tiff",
    "apng", // video
    "mp4", "m4v", "mov", "webm", "mkv", "avi", "ogv", // audio
    "mp3", "wav", "ogg", "oga", "flac", "m4a", "aac", "opus", "weba",
    // documents and containers
    "pdf", "ttf", "otf", "woff", "woff2", "zip", "tar", "gz", "tgz", "bz2", "xz", "7z", "rar",
    "jar", "sqlite", "sqlite3", "db", "docx", "xlsx", "pptx", "odt", "ods", "odp", "epub",
];

pub fn is_binary_format(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_lowercase();
    match name.rfind('.') {
        Some(index) if index > 0 || name.len() > 1 => {
            BINARY_EXTENSIONS.contains(&&name[index + 1..])
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn binary_formats() {
        assert!(super::is_binary_format("assets/logo.PNG"));
        assert!(!super::is_binary_format("icon.svg"));
        assert!(!super::is_binary_format("README.md"));
    }
}
