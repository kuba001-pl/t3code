//! Which project a command means (`resolveProject` in `cli/thread.ts`): by its ID, by a path in
//! its folder, or by the same path in another checkout of its repository.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::vcs::driver::{self, Opts};
use crate::workspace::paths;

use super::Failure;
use super::tools::{Tools, line};

async fn all_projects(tools: &Tools) -> Result<Vec<Value>, Failure> {
    let mut projects = Vec::new();
    let mut cursor = json!(0);
    while !cursor.is_null() {
        let mut page = tools
            .call(
                "t3_project_list",
                json!({"cursor": cursor, "limit": 100}),
                &["projects", "nextCursor"],
            )
            .await?;
        if let Value::Array(found) = page["projects"].take() {
            projects.extend(found);
        }
        cursor = page["nextCursor"].take();
    }
    Ok(projects)
}

/// The checkouts of the git repository at `directory`, or none outside a repository.
async fn checkouts(directory: &Path) -> Vec<PathBuf> {
    let directory = directory.to_string_lossy();
    let list = async |args: &[&str]| {
        driver::exec(
            "cli.thread.listGitCheckouts",
            &directory,
            args,
            Opts::lenient(),
        )
        .await
        .ok()
        .filter(|output| output.exit_code == 0)
        .map(|output| output.stdout)
    };
    let listed = match list(&["worktree", "list", "--porcelain", "-z"]).await {
        Some(listed) => listed,
        // Git before 2.36 has no `-z` here.
        None => list(&["worktree", "list", "--porcelain"])
            .await
            .map(|lines| lines.replace('\n', "\0"))
            .unwrap_or_default(),
    };
    listed
        .split("\0\0")
        .filter_map(|record| {
            let mut fields = record.split('\0');
            let path = fields.next()?.strip_prefix("worktree ")?;
            let usable = !fields.any(|field| field == "bare" || field.starts_with("prunable"));
            usable.then(|| real(Path::new(path)))
        })
        .collect()
}

fn real(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// The real path; `None` when nothing is there, and as given when that cannot be told.
fn real_if_present(path: &Path) -> Option<PathBuf> {
    match std::fs::canonicalize(path) {
        Ok(real) => Some(real),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(_) => Some(path.to_owned()),
    }
}

struct Root<'a> {
    project: &'a Value,
    path: PathBuf,
    absent: bool,
}

fn length(path: &Path) -> usize {
    path.as_os_str().len()
}

fn stored_root(project: &Value) -> &Path {
    Path::new(project["workspaceRoot"].as_str().unwrap_or_default())
}

/// The projects around `candidate`, deepest first. Of two that reach one folder through separate
/// symlinks, the one `original` is spelled in comes first.
fn containing<'a, 'b>(
    roots: &'b [Root<'a>],
    candidate: &Path,
    original: Option<&Path>,
) -> Vec<&'b Root<'a>> {
    let spelled = |root: &Root<'_>| {
        let stored = stored_root(root.project);
        match original {
            Some(original) if original.starts_with(stored) => length(stored),
            _ => 0,
        }
    };
    let mut found: Vec<&Root<'a>> = roots
        .iter()
        .filter(|root| candidate.starts_with(&root.path))
        .collect();
    found.sort_by_key(|root| std::cmp::Reverse((length(&root.path), spelled(root))));
    found
}

fn depth(root: &Path, candidate: &Path) -> usize {
    candidate
        .strip_prefix(root)
        .map_or(0, |rest| rest.components().count())
}

/// `path` joined to `base`, which stays as it is when `path` is empty.
fn below(base: &Path, path: &Path) -> PathBuf {
    if path.as_os_str().is_empty() {
        base.to_owned()
    } else {
        base.join(path)
    }
}

pub async fn resolve(tools: &Tools, identifier: &str) -> Result<Value, Failure> {
    let projects = all_projects(tools).await?;
    if let Some(found) = projects.iter().find(|project| project["id"] == identifier) {
        return Ok(found.clone());
    }
    let not_found = || {
        line(format!(
            "No T3 Code project matches '{identifier}'. Pass a project id or a path inside a \
             project."
        ))
    };
    let requested = PathBuf::from(paths::resolve(&[&paths::expand_home(identifier)]));
    let resolved = real_if_present(&requested);
    let present = resolved.is_some();
    let target = resolved.unwrap_or_else(|| requested.clone());
    let roots: Vec<Root<'_>> = projects
        .iter()
        .map(|project| {
            let real = real_if_present(stored_root(project));
            Root {
                project,
                absent: real.is_none(),
                path: real.unwrap_or_else(|| stored_root(project).to_owned()),
            }
        })
        .collect();
    let direct = containing(&roots, &target, Some(&requested))
        .into_iter()
        .next();
    if present && let Some(found) = direct {
        return Ok(found.project.clone());
    }
    // Git needs a folder that exists: the nearest one above a path that does not.
    let mut existing = target.as_path();
    let info = loop {
        match std::fs::metadata(existing) {
            Ok(info) => break info,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                existing = existing.parent().ok_or_else(not_found)?;
            }
            Err(_) => return Err(not_found()),
        }
    };
    let folder_of = |path: &Path| {
        if info.is_file() {
            path.parent().unwrap_or(path).to_owned()
        } else {
            path.to_owned()
        }
    };
    let mut git_directory = folder_of(&target);
    let mut checkout_target = target.clone();
    if !present || existing != target {
        if existing != target && !info.is_dir() {
            return Err(not_found());
        }
        let real_existing = real(existing);
        checkout_target = below(
            &real_existing,
            target.strip_prefix(existing).unwrap_or(Path::new("")),
        );
        git_directory = folder_of(&real_existing);
        let canonical = containing(&roots, &checkout_target, Some(&requested));
        if let Some(canonical) = canonical.first() {
            // A project whose own folder is gone matches by spelling alone: it stays unless the
            // canonical match is closer.
            let spelled = direct.filter(|direct| {
                direct.absent
                    && depth(&direct.path, &target) <= depth(&canonical.path, &checkout_target)
            });
            return Ok(spelled.unwrap_or(canonical).project.clone());
        }
    }
    if let Some(direct) = direct.filter(|direct| direct.absent) {
        return Ok(direct.project.clone());
    }
    let listed = checkouts(&git_directory).await;
    let own = listed
        .iter()
        .filter(|checkout| checkout_target.starts_with(checkout))
        .max_by_key(|checkout| length(checkout))
        .ok_or_else(not_found)?;
    let relative = checkout_target.strip_prefix(own).unwrap_or(Path::new(""));
    let mut matches: Vec<&Value> = Vec::new();
    for checkout in listed.iter().filter(|checkout| *checkout != own) {
        let found = containing(&roots, &below(checkout, relative), None);
        let deepest = found.first().map(|root| length(&root.path));
        for root in found {
            if Some(length(&root.path)) != deepest {
                break;
            }
            if !matches
                .iter()
                .any(|known| known["id"] == root.project["id"])
            {
                matches.push(root.project);
            }
        }
    }
    match matches[..] {
        [] => Err(not_found()),
        [found] => Ok(found.clone()),
        _ => {
            let names: Vec<String> = matches
                .iter()
                .map(|project| {
                    let text = |key: &str| project[key].as_str().unwrap_or_default();
                    format!("{} ({})", text("title"), text("id"))
                })
                .collect();
            Err(line(format!(
                "'{identifier}' is in a git worktree shared by several projects: {}. Pass a \
                 project id instead.",
                names.join(", ")
            )))
        }
    }
}
