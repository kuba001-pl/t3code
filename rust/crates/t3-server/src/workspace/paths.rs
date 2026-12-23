//! POSIX `node:path` semantics (lexical `resolve`, `join`, `relative`, `dirname`) and
//! `WorkspacePaths` (`apps/server/src/workspace/WorkspacePaths.ts`).

use serde_json::{Value, json};

use super::wire::tagged_defect;

fn normalize_segments(path: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// `path.resolve(...parts)` against the server's working directory.
pub fn resolve(parts: &[&str]) -> String {
    let mut joined = String::new();
    for part in parts.iter().rev() {
        if part.is_empty() {
            continue;
        }
        joined = if joined.is_empty() {
            (*part).to_owned()
        } else {
            format!("{part}/{joined}")
        };
        if part.starts_with('/') {
            break;
        }
    }
    if !joined.starts_with('/') {
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "/".into());
        joined = format!("{cwd}/{joined}");
    }
    format!("/{}", normalize_segments(&joined).join("/"))
}

/// `path.join(...parts)`.
pub fn join(parts: &[&str]) -> String {
    let joined = parts
        .iter()
        .filter(|p| !p.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("/");
    if joined.is_empty() {
        return ".".into();
    }
    normalize(&joined)
}

/// `path.normalize(p)`.
pub fn normalize(path: &str) -> String {
    let absolute = path.starts_with('/');
    let trailing = path.ends_with('/');
    let mut out: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|last| *last != "..") {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    let mut text = out.join("/");
    if absolute {
        text = format!("/{text}");
    }
    if text.is_empty() {
        text = ".".into();
    }
    if trailing && !text.ends_with('/') {
        text.push('/');
    }
    text
}

/// `path.relative(from, to)`.
pub fn relative(from: &str, to: &str) -> String {
    let from = resolve(&[from]);
    let to = resolve(&[to]);
    if from == to {
        return String::new();
    }
    let a = normalize_segments(&from);
    let b = normalize_segments(&to);
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<&str> = std::iter::repeat_n("..", a.len() - common).collect();
    parts.extend(&b[common..]);
    parts.join("/")
}

/// `path.dirname(p)`.
pub fn dirname(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return if path.starts_with('/') { "/" } else { "." }.into();
    }
    match trimmed.rfind('/') {
        None => ".".into(),
        Some(0) => "/".into(),
        Some(index) => {
            let parent = trimmed[..index].trim_end_matches('/');
            if parent.is_empty() { "/" } else { parent }.to_owned()
        }
    }
}

/// `path.basename(p)`.
pub fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    trimmed.rsplit('/').next().unwrap_or_default().to_owned()
}

/// `path.extname(p)`.
pub fn extname(path: &str) -> String {
    let base = basename(path);
    match base.rfind('.') {
        Some(0) | None => String::new(),
        Some(index) => base[index..].to_owned(),
    }
}

pub fn is_absolute(path: &str) -> bool {
    path.starts_with('/')
}

/// `isWithinRoot` from `KnownWorkspaces.ts`.
pub fn is_within_root(candidate: &str, root: &str) -> bool {
    let rel = relative(root, candidate);
    rel.is_empty() || (rel != ".." && !rel.starts_with("../") && !is_absolute(&rel))
}

/// The nearest real ancestor of a path plus its missing components, as Git follows links.
pub fn real_location(target: &str) -> String {
    match std::fs::canonicalize(target) {
        Ok(real) => real.to_string_lossy().into_owned(),
        Err(_) => {
            let parent = dirname(target);
            if parent == target {
                return target.to_owned();
            }
            join(&[&real_location(&parent), &basename(target)])
        }
    }
}

pub fn home_dir() -> String {
    std::env::var("HOME").unwrap_or_else(|_| "/".into())
}

/// `expandHomePath`.
pub fn expand_home(value: &str) -> String {
    if value == "~" {
        return home_dir();
    }
    if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        return join(&[&home_dir(), rest]);
    }
    value.to_owned()
}

pub fn is_network_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2 && matches!(bytes[0], b'/' | b'\\') && matches!(bytes[1], b'/' | b'\\')
}

pub fn is_windows_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || matches!(bytes[2], b'/' | b'\\'))
}

pub fn is_windows_absolute_path(value: &str) -> bool {
    value.starts_with("\\\\") || is_windows_drive_path(value)
}

pub fn is_explicit_relative_path(value: &str) -> bool {
    value == "."
        || value == ".."
        || ["./", "../", ".\\", "..\\"]
            .iter()
            .any(|prefix| value.starts_with(prefix))
}

/// The `WorkspacePaths` root failures.
#[derive(Debug, Clone)]
pub enum RootError {
    NotExists {
        root: String,
        normalized: String,
    },
    CreateFailed {
        root: String,
        normalized: String,
        cause: Value,
    },
    StatFailed {
        root: String,
        normalized: String,
        phase: &'static str,
        cause: Value,
    },
    NotDirectory {
        root: String,
        normalized: String,
    },
}

impl RootError {
    pub fn normalized(&self) -> &str {
        match self {
            Self::NotExists { normalized, .. }
            | Self::CreateFailed { normalized, .. }
            | Self::StatFailed { normalized, .. }
            | Self::NotDirectory { normalized, .. } => normalized,
        }
    }

    /// `projectEntriesFailureContext` for this failure.
    pub fn failure_context(&self) -> Vec<(&'static str, Value)> {
        let normalized = json!(self.normalized());
        match self {
            Self::NotExists { .. } => vec![
                ("failure", json!("workspace_root_not_found")),
                ("normalizedCwd", normalized),
            ],
            Self::CreateFailed { .. } => vec![
                ("failure", json!("workspace_root_create_failed")),
                ("normalizedCwd", normalized),
            ],
            Self::StatFailed { phase, .. } => vec![
                ("failure", json!("workspace_root_stat_failed")),
                ("normalizedCwd", normalized),
                ("detail", json!(phase)),
            ],
            Self::NotDirectory { .. } => vec![
                ("failure", json!("workspace_root_not_directory")),
                ("normalizedCwd", normalized),
            ],
        }
    }

    pub fn defect(&self) -> Value {
        match self {
            Self::NotExists { normalized, .. } => tagged_defect(
                "WorkspaceRootNotExistsError",
                format!("Workspace root does not exist: {normalized}"),
                None,
            ),
            Self::CreateFailed {
                normalized, cause, ..
            } => tagged_defect(
                "WorkspaceRootCreateFailedError",
                format!("Failed to create workspace root: {normalized}"),
                Some(cause.clone()),
            ),
            Self::StatFailed {
                normalized,
                phase,
                cause,
                ..
            } => tagged_defect(
                "WorkspaceRootStatFailedError",
                format!("Failed to stat workspace root '{normalized}' during '{phase}'."),
                Some(cause.clone()),
            ),
            Self::NotDirectory { normalized, .. } => tagged_defect(
                "WorkspaceRootNotDirectoryError",
                format!("Workspace root is not a directory: {normalized}"),
                None,
            ),
        }
    }
}

fn stat_root(
    root: &str,
    normalized: &str,
    phase: &'static str,
) -> Result<Option<std::fs::Metadata>, RootError> {
    match std::fs::metadata(normalized) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(RootError::StatFailed {
            root: root.to_owned(),
            normalized: normalized.to_owned(),
            phase,
            cause: super::wire::io_defect(&error, "stat", normalized),
        }),
    }
}

/// `WorkspacePaths.normalizeWorkspaceRoot`.
pub fn normalize_workspace_root(root: &str, create_if_missing: bool) -> Result<String, RootError> {
    let normalized = resolve(&[&expand_home(root)]);
    let mut stat = stat_root(root, &normalized, "validate-existing")?;
    if stat.is_none() && create_if_missing {
        std::fs::create_dir_all(&normalized).map_err(|error| RootError::CreateFailed {
            root: root.to_owned(),
            normalized: normalized.clone(),
            cause: super::wire::io_defect(&error, "mkdir", &normalized),
        })?;
        stat = stat_root(root, &normalized, "verify-created")?;
    }
    let Some(stat) = stat else {
        return Err(RootError::NotExists {
            root: root.to_owned(),
            normalized,
        });
    };
    if !stat.is_dir() {
        return Err(RootError::NotDirectory {
            root: root.to_owned(),
            normalized,
        });
    }
    Ok(normalized)
}

/// `WorkspacePathOutsideRootError`.
#[derive(Debug, Clone)]
pub struct OutsideRoot {
    pub relative_path: String,
}

impl OutsideRoot {
    pub fn message(&self) -> String {
        format!(
            "Workspace file path must be relative to the project root: {}",
            self.relative_path
        )
    }

    pub fn defect(&self) -> Value {
        tagged_defect("WorkspacePathOutsideRootError", self.message(), None)
    }
}

/// `WorkspacePaths.resolveRelativePathWithinRoot`: `(absolutePath, relativePath)`.
pub fn resolve_within_root(
    root: &str,
    relative_path: &str,
) -> Result<(String, String), OutsideRoot> {
    let outside = || OutsideRoot {
        relative_path: relative_path.to_owned(),
    };
    if is_absolute(relative_path) {
        return Err(outside());
    }
    let absolute = resolve(&[root, relative_path]);
    let rel = relative(root, &absolute);
    if rel.is_empty() || rel == "." || rel.starts_with("../") || rel == ".." || is_absolute(&rel) {
        return Err(outside());
    }
    Ok((absolute, rel))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_path_semantics() {
        assert_eq!(resolve(&["/a/b", "../c/./d/"]), "/a/c/d");
        assert_eq!(resolve(&["/a", "/b", "c"]), "/b/c");
        assert_eq!(relative("/a/b", "/a/c/d"), "../c/d");
        assert_eq!(relative("/a/b", "/a/b"), "");
        assert_eq!(dirname("/a/b/"), "/a");
        assert_eq!(dirname("/a"), "/");
        assert_eq!(basename("/a/b.txt"), "b.txt");
        assert_eq!(extname("/a/.env"), "");
        assert_eq!(extname("/a/b.tar.gz"), ".gz");
        assert_eq!(join(&["/a", "b/../c"]), "/a/c");
        assert!(is_within_root("/a/b", "/a"));
        assert!(!is_within_root("/ab", "/a"));
    }

    #[test]
    fn rejects_paths_outside_the_root() {
        assert!(resolve_within_root("/r", "../x").is_err());
        assert!(resolve_within_root("/r", ".").is_err());
        assert!(resolve_within_root("/r", "/x").is_err());
        assert_eq!(resolve_within_root("/r", "a/../b").unwrap().1, "b");
    }
}
