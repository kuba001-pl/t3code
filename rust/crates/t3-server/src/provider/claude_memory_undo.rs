//! Claude Code's auto-memory lives outside the workspace and every later session reads it, so the
//! notes that removed turns wrote would outlive a rewind (`claudeAutoMemoryRollback.ts`,
//! `undoRemovedAutoMemoryWrites`). The transcript records what each write replaced, so the ones
//! nobody changed since are undone.

use std::collections::{HashMap, HashSet};
use std::io::BufRead as _;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

struct FileWrite {
    path: String,
    /// None when the write created the file.
    before: Option<String>,
    after: String,
}

struct Restore {
    path: String,
    /// What the newest removed write left; anything else means another session wrote since.
    expected: String,
    restore: Option<String>,
}

fn file_write(result: &Value) -> Option<FileWrite> {
    let path = result["filePath"].as_str()?.to_owned();
    let before = match result.get("originalFile") {
        Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        _ => return None,
    };
    if let Some(content) = result["content"].as_str() {
        return Some(FileWrite {
            path,
            before,
            after: content.to_owned(),
        });
    }
    let text = before.as_deref()?;
    let (old, new) = (result["oldString"].as_str()?, result["newString"].as_str()?);
    let after = if result["replaceAll"] == true {
        text.replace(old, new)
    } else {
        text.replacen(old, new, 1)
    };
    Some(FileWrite {
        path,
        before,
        after,
    })
}

/// Claude Code stamps a note's frontmatter `modified:` line on every write, after the content the
/// transcript records.
fn without_modified_stamp(content: &str) -> String {
    let Some(end) = content
        .starts_with("---\n")
        .then(|| content[3..].find("\n---"))
        .flatten()
        .map(|at| at + 3)
    else {
        return content.to_owned();
    };
    let head: Vec<&str> = content[..end]
        .split('\n')
        .map(|line| {
            if line
                .trim_start_matches([' ', '\t'])
                .starts_with("modified:")
            {
                ""
            } else {
                line
            }
        })
        .collect();
    head.join("\n") + &content[end..]
}

/// The undo for each file the removed writes changed, newest write first.
fn finalize(removed: Vec<FileWrite>) -> Vec<Restore> {
    let mut restores: Vec<Restore> = Vec::new();
    // Another session wrote between two removed writes; undo only the removed writes after it.
    let mut interleaved: HashSet<String> = HashSet::new();
    for write in removed {
        if interleaved.contains(&write.path) {
            continue;
        }
        let newer = restores.iter_mut().find(|other| other.path == write.path);
        match newer {
            Some(newer) => {
                let follows = newer.restore.as_deref().is_some_and(|text| {
                    without_modified_stamp(text) == without_modified_stamp(&write.after)
                });
                if follows {
                    newer.restore = write.before;
                } else {
                    interleaved.insert(write.path);
                }
            }
            None => restores.push(Restore {
                path: write.path,
                expected: write.after,
                restore: write.before,
            }),
        }
    }
    restores
}

/// Walks the active branch from `head` back to `cursor` (exclusive; none walks to the session
/// start) and returns how to undo the memory writes on it.
fn restores(
    lines: impl Iterator<Item = String>,
    head: Option<&str>,
    cursor: Option<&str>,
    is_memory: impl Fn(&str) -> bool,
) -> Vec<Restore> {
    let mut entries: HashMap<String, (Option<String>, Option<FileWrite>)> = HashMap::new();
    let mut last = None;
    for line in lines {
        let Ok(entry) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(uuid) = entry["uuid"].as_str() else {
            continue;
        };
        if entry["isSidechain"] == true {
            continue;
        }
        let parent = entry["parentUuid"]
            .as_str()
            .or_else(|| entry["logicalParentUuid"].as_str())
            .map(str::to_owned);
        let result = &entry["toolUseResult"];
        let write = result["filePath"]
            .as_str()
            .is_some_and(&is_memory)
            .then(|| file_write(result))
            .flatten();
        entries.insert(uuid.to_owned(), (parent, write));
        last = Some(uuid.to_owned());
    }
    let mut removed = Vec::new();
    let mut at = head.map(str::to_owned).or(last);
    while let Some(uuid) = at.clone().filter(|uuid| Some(uuid.as_str()) != cursor) {
        // Taking the entry also ends a walk that loops.
        let Some((parent, write)) = entries.remove(&uuid) else {
            break;
        };
        removed.extend(write);
        at = parent;
    }
    // Without reaching the cursor the walk cannot tell removed turns from kept ones.
    if cursor.is_some() && at.as_deref() != cursor {
        return Vec::new();
    }
    finalize(removed)
}

pub(super) fn normalized(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            part => out.push(part),
        }
    }
    out
}

/// `undoRemovedAutoMemoryWrites`: best effort, like every read of Claude's own files.
pub fn undo(config_dir: &Path, session_id: &str, head: Option<&str>, cursor: Option<&str>) {
    let Some(file) = super::claude_fork::locate(config_dir, session_id)
        .and_then(|path| std::fs::File::open(path).ok())
    else {
        return;
    };
    let projects = normalized(&config_dir.join("projects"));
    let is_memory = |path: &str| {
        let path = Path::new(path);
        path.is_absolute()
            && normalized(path)
                .strip_prefix(&projects)
                .is_ok_and(|relative| {
                    let mut parts = relative.components().skip(1);
                    parts.next() == Some(Component::Normal("memory".as_ref()))
                        && parts.next().is_some()
                })
    };
    let lines = std::io::BufReader::new(file).lines().map_while(Result::ok);
    for restore in restores(lines, head, cursor, is_memory) {
        let unchanged = std::fs::read_to_string(&restore.path).is_ok_and(|current| {
            without_modified_stamp(&current) == without_modified_stamp(&restore.expected)
        });
        if !unchanged {
            continue;
        }
        let undone = match &restore.restore {
            None => std::fs::remove_file(&restore.path),
            Some(text) => std::fs::write(&restore.path, text),
        };
        if let Err(error) = undone {
            eprintln!("claude: note {} not restored: {error}", restore.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Only writes the removed turns made, on the branch being left, are undone, and only while
    /// the file still holds what they wrote.
    #[test]
    fn a_rewind_undoes_the_notes_removed_turns_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("projects").join("-repo");
        let memory = project.join("memory");
        std::fs::create_dir_all(&memory).unwrap();
        let path = |name: &str| memory.join(name).to_string_lossy().into_owned();
        let write = |uuid: &str, parent: &str, name: &str, before: Value, after: &str| {
            json!({"uuid": uuid, "parentUuid": parent, "type": "user", "toolUseResult": {
                "filePath": path(name), "originalFile": before, "content": after}})
        };
        let lines = [
            json!({"uuid": "u1", "parentUuid": null, "type": "user"}),
            write("kept", "u1", "kept.md", Value::Null, "kept"),
            write("w1", "kept", "edited.md", json!("before"), "middle"),
            write(
                "w2",
                "w1",
                "edited.md",
                json!("middle"),
                "---\nmodified: old\n---\nafter",
            ),
            write("w3", "w2", "created.md", Value::Null, "new"),
            write("w4", "w3", "changed.md", json!("old"), "ours"),
        ];
        let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(project.join("session.jsonl"), text).unwrap();
        for (name, text) in [
            ("kept.md", "kept"),
            ("edited.md", "---\nmodified: today\n---\nafter"),
            ("created.md", "new"),
            ("changed.md", "someone else's"),
        ] {
            std::fs::write(memory.join(name), text).unwrap();
        }

        undo(dir.path(), "session", None, Some("kept"));

        let read = |name: &str| std::fs::read_to_string(memory.join(name)).ok();
        assert_eq!(read("kept.md").as_deref(), Some("kept"));
        assert_eq!(read("created.md"), None);
        assert_eq!(read("changed.md").as_deref(), Some("someone else's"));
        assert_eq!(read("edited.md").as_deref(), Some("before"));
    }
}
