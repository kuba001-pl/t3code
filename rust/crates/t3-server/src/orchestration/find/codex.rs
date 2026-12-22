//! What Codex writes into its replies beside markdown: file citations and artifact templates
//! (`codexMarkdownDirectives.ts`, `codexFileCitations.ts`, `codexArtifactTemplates.ts`).

use std::sync::LazyLock;

use regex::Regex;

use super::links;
use crate::forge::remote::{decode_uri_component, encode_uri_component};

pub struct Citation {
    pub href: String,
    pub label: String,
}

/// One attribute of a directive's `{name="value" …}`.
pub fn attribute(attributes: &str, name: &str) -> Option<String> {
    let mut rest = attributes;
    while let Some(equals) = rest.find('=') {
        let key = rest[..equals].split_whitespace().next_back()?;
        let after = &rest[equals + 1..];
        let (value, end) = match after.chars().next()? {
            quote @ ('"' | '\'') => {
                let end = after[1..].find(quote)? + 1;
                (&after[1..end], end + 1)
            }
            _ => {
                let end = after.find(char::is_whitespace).unwrap_or(after.len());
                (&after[..end], end)
            }
        };
        if key == name {
            return Some(value.to_owned());
        }
        rest = &after[end..];
    }
    None
}

static NETWORK_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^//[^/\\]+[\\/][^/\\]").expect("a valid pattern"));
static ABSOLUTE_OR_URI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:[a-z]:[\\/]|[\\/]|[a-z][a-z\d+.-]*://|(?:file|sandbox):/)")
        .expect("a valid pattern")
});

fn starts_with_ignoring_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

/// `markdownDestinationPath`: `path` as a link destination that opens as a file.
fn destination(path: &str, is_encoded: bool) -> String {
    if ["http://", "https://"]
        .iter()
        .any(|scheme| starts_with_ignoring_case(path, scheme))
    {
        return path.to_owned();
    }
    let escaped = if is_encoded {
        path.to_owned()
    } else {
        path.replace('%', "%25")
    };
    let escaped = escaped.replace('#', "%23").replace('?', "%3F");
    let text = escaped.trim();
    let start = escaped.len() - escaped.trim_start().len();
    let encode = |space: &str| encode_uri_component(space);
    let escaped = format!(
        "{}{text}{}",
        encode(&escaped[..start]),
        encode(&escaped[start + text.len()..])
    );
    if NETWORK_PATH.is_match(path) {
        return format!(r"\\{}", escaped[2..].replace('/', r"\"));
    }
    if ABSOLUTE_OR_URI.is_match(path) {
        let is_posix = path.starts_with('/') && !path.starts_with("//");
        // A citation always names a file, whatever its path looks like.
        return if is_posix && !links::is_file(&escaped) {
            format!("file://{escaped}")
        } else {
            escaped
        };
    }
    let has_colon = path
        .split('/')
        .next()
        .is_some_and(|name| name.contains(':'));
    if has_colon || !links::is_file(&escaped) {
        format!("./{escaped}")
    } else {
        escaped
    }
}

/// `resolveCodexFileCitationLink`.
pub fn file_citation(attributes: &str) -> Option<Citation> {
    let path = attribute(attributes, "path").filter(|path| !path.trim().is_empty())?;
    let line = attribute(attributes, "line_range_start")
        .and_then(|line| line.trim().parse::<u64>().ok())
        .filter(|line| *line > 0);
    let decoded = starts_with_ignoring_case(&path, "file:/")
        .then(|| decode_uri_component(&path))
        .flatten();
    let mut href = destination(&path, decoded.is_some());
    if let Some(line) = line.filter(|_| !href.contains('#')) {
        href.push_str(&format!("#L{line}"));
    }
    let shown = decoded.as_deref().unwrap_or(&path).replace('\\', "/");
    let shown = shown.trim_end_matches('/');
    let label = match shown.rsplit('/').next() {
        Some(name) if !name.is_empty() => name,
        _ => "File",
    };
    Some(Citation {
        href,
        label: label.to_owned(),
    })
}

/// The name and kind an artifact template's card shows, for a paragraph that is only its
/// directive.
pub fn artifact_template(paragraph: &str) -> Option<[String; 2]> {
    let attributes = paragraph
        .trim()
        .strip_prefix("::artifact-template{")?
        .strip_suffix('}')?;
    let kind = match attribute(attributes, "artifact_kind")?.as_str() {
        "document" => "Document template",
        "presentation" => "Presentation template",
        "spreadsheet" => "Spreadsheet template",
        "site" => "Site template",
        "google-docs" => "Google Doc template",
        "google-slides" => "Google Slides template",
        "google-sheets" => "Google Sheet template",
        "image" => "Image template",
        "email" => "Email template",
        "slack" => "Slack template",
        _ => return None,
    };
    let name = attribute(attributes, "display_name")?.trim().to_owned();
    let directory = attribute(attributes, "skill_directory")?;
    let is_template = !name.is_empty()
        && (links::is_windows_absolute(&directory) || directory.starts_with('/'))
        && attribute(attributes, "skill_name")?.starts_with("artifact-template-")
        && attribute(attributes, "gallery_kind")
            .is_none_or(|gallery| matches!(gallery.as_str(), "imagegen" | "product-design"));
    is_template.then(|| [name, kind.to_owned()])
}
