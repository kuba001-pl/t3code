//! `reportOrphanWorktrees`: folders in the managed worktree and scratch folders that no thread
//! names. They are reported with their sizes, and never deleted.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::files::modified_ms;
use super::inspect::{inside, read_names};
use super::measure::{Repositories, measure_bounded, measure_within};
use super::{Fault, entry, exists};
use crate::SharedState;
use crate::vcs::worktree_removal::is_linked_worktree;
use crate::workspace::paths;

/// Worktree creation can precede its thread row, including review-guide checkouts.
const ORPHAN_WORKTREE_GRACE_MS: i64 = 60 * 60 * 1_000;
const MEASURE_BUDGET: Duration = Duration::from_secs(30);

/// Sizes found by earlier sweeps, the longest unrefreshed first.
pub type Sizes = Vec<(String, Option<u64>)>;

struct Orphan {
    path: String,
    reason: &'static str,
}

struct Project {
    resolved: String,
    real: String,
}

struct Finder<'a> {
    roots: &'a [String],
    now: i64,
    referenced: HashSet<String>,
    referenced_ancestors: HashSet<String>,
    projects: Vec<Project>,
    /// Every project's linked worktrees, listed when first needed.
    registered: Option<Vec<String>>,
    found: Vec<Orphan>,
}

fn real_path(path: &str) -> Option<String> {
    std::fs::canonicalize(path)
        .ok()
        .map(|real| real.to_string_lossy().into_owned())
}

/// Git runs with `safe.bareRepository=explicit`, so a project without a `.git` entry at its root
/// or any ancestor cannot list worktrees.
fn git_repository_root(root: &str) -> Option<String> {
    let mut current = paths::resolve(&[root]);
    loop {
        if exists(&paths::join(&[&current, ".git"])).unwrap_or(false) {
            return Some(current);
        }
        let parent = paths::dirname(&current);
        if parent == current {
            return None;
        }
        current = parent;
    }
}

impl Finder<'_> {
    fn project_roots(&self) -> impl Iterator<Item = &str> {
        self.projects
            .iter()
            .flat_map(|project| [project.resolved.as_str(), project.real.as_str()])
    }

    fn in_project(&self, target: &str, managed_root: &str) -> bool {
        self.project_roots()
            .any(|root| !inside(root, managed_root) && (root == target || inside(root, target)))
    }

    /// The folders of `parent`, links and projects left out. The scratch root is itself a project,
    /// so its folders skip the project check.
    fn directories(&self, parent: &str, managed_root: Option<&str>) -> Vec<String> {
        let skipped = |target: &str| managed_root.is_some_and(|root| self.in_project(target, root));
        if skipped(parent) {
            return Vec::new();
        }
        read_names(parent)
            .unwrap_or_default()
            .iter()
            .map(|name| paths::join(&[parent, name]))
            .filter(|target| {
                !skipped(target)
                    && real_path(target).as_ref() == Some(target)
                    && std::fs::metadata(target).is_ok_and(|info| info.is_dir())
            })
            .collect()
    }

    fn report(&mut self, path: &str, scratch: bool) {
        if self.found.iter().any(|orphan| orphan.path == path)
            || self.referenced.contains(path)
            || self.referenced_ancestors.contains(path)
            || self
                .project_roots()
                .any(|root| root == path || inside(path, root))
        {
            return;
        }
        let Ok(info) = std::fs::metadata(path) else {
            return;
        };
        if modified_ms(&info).is_some_and(|at| at > self.now - ORPHAN_WORKTREE_GRACE_MS) {
            return;
        }
        let linked = match exists(&paths::join(&[path, ".git"])) {
            Ok(false) => false,
            Ok(true) => match is_linked_worktree(path) {
                Ok(linked) => linked,
                Err(_) => return,
            },
            Err(_) => return,
        };
        self.found.push(Orphan {
            path: path.to_owned(),
            reason: if linked {
                "No thread uses this worktree"
            } else if scratch {
                "No thread uses this folder"
            } else {
                "No thread uses this folder, and it isn't a git worktree"
            },
        });
    }

    /// Linked worktrees can sit deeper inside a plain folder, like `<repository>/replay/<n>`. Ask
    /// the projects' Git for them rather than walking folders that may hold large non-git trees.
    async fn nested_worktrees(
        &mut self,
        folder: &str,
        managed_root: &str,
    ) -> Result<Vec<String>, Fault> {
        if exists(&paths::join(&[folder, ".git"]))? {
            return Ok(Vec::new());
        }
        if self.registered.is_none() {
            let mut seen = HashSet::new();
            let mut registered = Vec::new();
            for project in &self.projects {
                if git_repository_root(&project.real).is_some_and(|root| seen.insert(root)) {
                    registered.extend(
                        crate::vcs::git::list_worktree_paths(&project.real)
                            .await
                            .unwrap_or_default(),
                    );
                }
            }
            self.registered = Some(registered);
        }
        // Locked registrations outlive their directory, whose path may since hold something else.
        Ok(self
            .registered
            .iter()
            .flatten()
            .filter(|worktree| {
                inside(folder, worktree)
                    && !self.in_project(worktree, managed_root)
                    && real_path(worktree).as_ref() == Some(worktree)
                    && is_linked_worktree(worktree).unwrap_or(false)
            })
            .cloned()
            .collect())
    }

    /// Worktrees can be `<root>/<repository>/<branch>` or explicitly `<root>/<name>`.
    async fn visit(&mut self, folder: &str, root: &str) -> Result<(), Fault> {
        if self.referenced.contains(folder) {
            return Ok(());
        }
        let git_path = paths::join(&[folder, ".git"]);
        if exists(&git_path)? {
            if is_linked_worktree(folder).map_err(|error| Fault::io(&error, "stat", &git_path))? {
                self.report(folder, false);
            }
            return Ok(());
        }
        for worktree in self.directories(folder, Some(root)) {
            let nested = self.nested_worktrees(&worktree, root).await?;
            if nested.is_empty() {
                self.report(&worktree, false);
            }
            for target in nested {
                self.report(&target, false);
            }
        }
        Ok(())
    }

    async fn find(&mut self, scratch_root: Option<&str>) {
        for root in self.roots {
            for folder in self.directories(root, Some(root)) {
                let _ = self.visit(&folder, root).await;
            }
        }
        if let Some(scratch) = scratch_root {
            for folder in self.directories(scratch, None) {
                self.report(&folder, true);
            }
        }
    }
}

async fn measure_orphans(found: &[Orphan], sizes: &mut Sizes, manual: bool) {
    // Discovery runs git probes, so the measurement budget starts after it.
    let deadline = Instant::now() + MEASURE_BUDGET;
    let remaining =
        || Some(deadline.saturating_duration_since(Instant::now())).filter(|d| !d.is_zero());
    let refresh: Sizes = if manual { sizes.clone() } else { Vec::new() };
    // Give the first new folder a full walk so every sweep can make progress.
    let mut first = true;
    for orphan in found {
        if sizes.iter().any(|(path, _)| *path == orphan.path) {
            continue;
        }
        let measured = if std::mem::take(&mut first) {
            Some(measure_bounded(&orphan.path, Repositories::Ignore, &[]).await)
        } else {
            let Some(limit) = remaining() else { break };
            measure_within(&orphan.path, Repositories::Ignore, &[], limit).await
        };
        if let Some(measured) = measured {
            sizes.push((orphan.path.clone(), measured.bytes));
        }
    }
    for (path, bytes) in refresh {
        if bytes.is_none() || !found.iter().any(|orphan| orphan.path == path) {
            continue;
        }
        let Some(limit) = remaining() else { break };
        let measured = measure_within(&path, Repositories::Ignore, &[], limit).await;
        // A slow or failed refresh moves to the end too, so it cannot starve the next orphan.
        sizes.retain(|(known, _)| *known != path);
        sizes.push((path, measured.and_then(|m| m.bytes).or(bytes)));
    }
    sizes.retain(|(path, _)| found.iter().any(|orphan| orphan.path == *path));
}

pub async fn report(
    state: &SharedState,
    roots: &[String],
    scratch_root: Option<&str>,
    now: i64,
    manual: bool,
    sizes: &mut Sizes,
    entries: &mut Vec<Value>,
) -> Result<(), Fault> {
    let (worktrees, projects): (Vec<String>, Vec<String>) = state
        .read(|connection| {
            let read = |sql: &str| -> rusqlite::Result<Vec<String>> {
                connection
                    .prepare(sql)?
                    .query_map([], |row| row.get(0))?
                    .collect()
            };
            Ok((
                read(
                    "SELECT DISTINCT
                       CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.worktreePath') END
                     FROM orchestration_v2_projection_threads
                     WHERE CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.worktreePath') END
                       IS NOT NULL",
                )?,
                read("SELECT workspace_root FROM projection_projects")?,
            ))
        })
        .await?;
    let mut referenced = HashSet::new();
    for path in &worktrees {
        let resolved = paths::resolve(&[path]);
        referenced.extend(real_path(&resolved));
        referenced.insert(resolved);
    }
    let mut referenced_ancestors = HashSet::new();
    for path in &referenced {
        let mut ancestor = path.clone();
        while roots.iter().any(|root| inside(root, &ancestor)) {
            ancestor = paths::dirname(&ancestor);
            referenced_ancestors.insert(ancestor.clone());
        }
    }
    let projects = projects
        .iter()
        .map(|root| paths::resolve(&[root]))
        .filter(|root| exists(root).unwrap_or(true))
        .map(|resolved| Project {
            real: real_path(&resolved).unwrap_or_else(|| resolved.clone()),
            resolved,
        })
        .collect();
    let mut finder = Finder {
        roots,
        now,
        referenced,
        referenced_ancestors,
        projects,
        registered: None,
        found: Vec::new(),
    };
    finder.find(scratch_root).await;
    measure_orphans(&finder.found, sizes, manual).await;
    for orphan in &finder.found {
        let mut entry = entry("worktree", "kept", orphan.reason);
        entry["path"] = json!(orphan.path);
        entry["bytes"] = json!(
            sizes
                .iter()
                .find(|(path, _)| *path == orphan.path)
                .and_then(|(_, bytes)| *bytes)
        );
        entries.push(entry);
    }
    Ok(())
}
