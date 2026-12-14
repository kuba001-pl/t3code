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

/// `CHECKPOINT_DIFF_TRUNCATED_MARKER`.
const TRUNCATED_MARKER: &str = "\n\n[truncated]";

/// `collapseBinaryFormatPatches`: a binary format's text hunks become the line Git prints for a
/// file it detects as binary, since clients count a patch's lines.
pub fn collapse_binary_format_patches(output: &str) -> String {
    // A process cut off at its output limit ends with a marker, which must stay last.
    let truncated = output.ends_with(TRUNCATED_MARKER);
    let patch = if truncated {
        &output[..output.len() - TRUNCATED_MARKER.len()]
    } else {
        output
    };
    let lines: Vec<&str> = patch.split('\n').collect();
    let token = |line: &str| line.strip_suffix('\t').unwrap_or(line).to_owned();
    let mut kept: Vec<String> = Vec::new();
    let (mut in_header, mut skipping) = (false, false);
    for (index, line) in lines.iter().enumerate() {
        if line.starts_with("diff --git ") {
            in_header = true;
            skipping = false;
        } else if skipping {
            continue;
        } else if line.starts_with("@@") {
            in_header = false;
        } else if in_header
            && line.starts_with("--- ")
            && lines
                .get(index + 1)
                .is_some_and(|next| next.starts_with("+++ "))
        {
            let old_path = token(&line[4..]);
            let new_path = token(&lines[index + 1][4..]);
            let path = if new_path == "/dev/null" {
                &old_path
            } else {
                &new_path
            };
            let bare = path.strip_prefix('"').unwrap_or(path);
            let bare = bare.strip_suffix('"').unwrap_or(bare);
            if is_binary_format(bare) {
                kept.push(format!("Binary files {old_path} and {new_path} differ"));
                skipping = true;
                continue;
            }
        }
        kept.push((*line).to_owned());
    }
    let mut result = kept.join("\n");
    // A skipped last section also skipped the patch's final newline.
    if skipping && patch.ends_with('\n') {
        result.push('\n');
    }
    if truncated {
        result.push_str(TRUNCATED_MARKER);
    }
    result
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
