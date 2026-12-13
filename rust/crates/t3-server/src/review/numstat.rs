//! Diff output parsing for review previews: `parseReviewNumstatWithMeta`,
//! `collapseBinaryFormatPatches` and `diffAppendedReviewFiles`.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value, json};

use crate::vcs::binary_format::is_binary_format;

pub const TRUNCATED_MARKER: &str = "\n\n[truncated]";

fn raw_change_type(status: &str) -> &'static str {
    match status.as_bytes().first() {
        Some(b'A') => "new",
        Some(b'D') => "deleted",
        Some(b'R') if status == "R100" => "rename-pure",
        Some(b'R') => "rename-changed",
        _ => "change",
    }
}

fn is_count(value: &str) -> bool {
    value == "-" || (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
}

/// `ReviewDiffFileStat` values from `--numstat -z`, optionally after `--raw` records.
pub fn parse(stdout: &str) -> Vec<Value> {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let mut change_types: HashMap<&str, &'static str> = HashMap::new();
    let mut files = Vec::new();
    let mut index = 0;
    while index < fields.len() {
        let field = fields[index];
        if let Some(raw) = field.strip_prefix(':') {
            let status = raw.split(' ').next_back().unwrap_or_default();
            if status.starts_with(['R', 'C']) {
                index += 1;
            }
            index += 1;
            if let Some(path) = fields.get(index) {
                change_types.insert(path, raw_change_type(status));
            }
            index += 1;
            continue;
        }
        let mut parts = field.splitn(3, '\t');
        let (Some(add), Some(del), Some(rest)) = (parts.next(), parts.next(), parts.next()) else {
            index += 1;
            continue;
        };
        if !is_count(add) || !is_count(del) {
            index += 1;
            continue;
        }
        let (previous, path) = if rest.is_empty() {
            index += 2;
            (
                fields.get(index - 1).copied(),
                fields.get(index).copied().unwrap_or_default(),
            )
        } else {
            (None, rest)
        };
        let binary = add == "-" || is_binary_format(path);
        let mut file = Map::new();
        file.insert("path".into(), json!(path));
        file.insert("previousPath".into(), json!(previous));
        if let Some(kind) = change_types.get(path) {
            file.insert("changeType".into(), json!(kind));
        }
        file.insert(
            "additions".into(),
            json!(if binary {
                0
            } else {
                add.parse::<u64>().unwrap_or(0)
            }),
        );
        file.insert(
            "deletions".into(),
            json!(if binary {
                0
            } else {
                del.parse::<u64>().unwrap_or(0)
            }),
        );
        files.push(Value::Object(file));
        index += 1;
    }
    files
}

fn patch_path_token(line: &str) -> &str {
    line.strip_suffix('\t').unwrap_or(line)
}

/// `collapseBinaryFormatPatches`: a binary format's text hunks become Git's binary line.
pub fn collapse_binary_format_patches(output: &str) -> String {
    let truncated = output.ends_with(TRUNCATED_MARKER);
    let patch = if truncated {
        &output[..output.len() - TRUNCATED_MARKER.len()]
    } else {
        output
    };
    let lines: Vec<&str> = patch.split('\n').collect();
    let mut kept: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_header = false;
    let mut skipping = false;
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
            && lines.get(index + 1).is_some_and(|l| l.starts_with("+++ "))
        {
            let old_path = patch_path_token(&line[4..]);
            let new_path = patch_path_token(&lines[index + 1][4..]);
            let path = if new_path == "/dev/null" {
                old_path
            } else {
                new_path
            };
            let unquoted = path.strip_prefix('"').unwrap_or(path);
            let unquoted = unquoted.strip_suffix('"').unwrap_or(unquoted);
            if is_binary_format(unquoted) {
                kept.push(format!("Binary files {old_path} and {new_path} differ"));
                skipping = true;
                continue;
            }
        }
        kept.push((*line).to_owned());
    }
    let mut result = kept.join("\n");
    if skipping && patch.ends_with('\n') {
        result.push('\n');
    }
    if truncated {
        result.push_str(TRUNCATED_MARKER);
    }
    result
}

fn file_key(file: &Value) -> String {
    json!([
        file["path"],
        file["previousPath"],
        file.get("changeType").cloned().unwrap_or(Value::Null),
        file["additions"],
        file["deletions"],
        file.get("fingerprint").cloned().unwrap_or(Value::Null),
    ])
    .to_string()
}

/// `diffAppendedReviewFiles`: the files a complete read added to a tracked one, or `None` when
/// it changed any tracked file.
pub fn appended_files(tracked: &[Value], complete: &[Value]) -> Option<Vec<Value>> {
    let complete_keys: HashSet<String> = complete.iter().map(file_key).collect();
    if tracked
        .iter()
        .any(|file| !complete_keys.contains(&file_key(file)))
    {
        return None;
    }
    let tracked_keys: HashSet<String> = tracked.iter().map(file_key).collect();
    let added: Vec<Value> = complete
        .iter()
        .filter(|file| !tracked_keys.contains(&file_key(file)))
        .cloned()
        .collect();
    (added.len() + tracked.len() == complete.len()).then_some(added)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_raw_and_numstat_records() {
        let stdout = ":100644 100644 aaaa bbbb M\0a.txt\0:100644 100644 cccc dddd R090\0old.rs\0new.rs\0\
            3\t1\ta.txt\0\
            2\t0\t\0old.rs\0new.rs\0\
            -\t-\timg.bin\0";
        let files = parse(stdout);
        assert_eq!(
            files[0],
            json!({"path": "a.txt", "previousPath": null, "changeType": "change", "additions": 3, "deletions": 1})
        );
        assert_eq!(
            files[1],
            json!({"path": "new.rs", "previousPath": "old.rs", "changeType": "rename-changed", "additions": 2, "deletions": 0})
        );
        assert_eq!(files[2]["additions"], 0);
        assert!(files[2].get("changeType").is_none());
    }

    #[test]
    fn collapses_binary_format_hunks() {
        let patch = "diff --git a/x.pdf b/x.pdf\nindex 1..2 100644\n--- a/x.pdf\n+++ b/x.pdf\n@@ -1 +1 @@\n-a\n+b\n";
        assert_eq!(
            collapse_binary_format_patches(patch),
            "diff --git a/x.pdf b/x.pdf\nindex 1..2 100644\nBinary files a/x.pdf and b/x.pdf differ\n"
        );
    }
}
