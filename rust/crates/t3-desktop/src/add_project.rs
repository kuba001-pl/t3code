//! Path helpers for the palette's Add project views (`packages/client-runtime/src/state/projects.ts`
//! and `filesystem.ts`): which queries browse, the directory a query lists, `..`, the fuzzy
//! directory filter, shell-style Tab and the new project's folder name.

#[derive(Clone)]
pub struct Entry {
    pub name: String,
    pub full_path: String,
}

/// `isFilesystemBrowseQuery` (POSIX servers).
pub fn is_browse_query(query: &str) -> bool {
    ["./", "../", "/", "~/"]
        .iter()
        .any(|prefix| query.starts_with(prefix))
}

/// `getCloneDestinationForPickedFolder`: the clone's own folder in the one picked, unless that is it.
pub fn clone_into(picked: &str, folder: &str) -> String {
    let picked = picked.trim_end_matches('/');
    if picked.rsplit('/').next() == Some(folder) {
        picked.to_owned()
    } else {
        format!("{picked}/{folder}")
    }
}

/// `getAddProjectInitialQuery`: `~/` unless the settings name a base directory.
pub fn initial_query(base_directory: Option<&str>) -> String {
    let trimmed = base_directory.map(str::trim).unwrap_or_default();
    if trimmed.is_empty() {
        return "~/".into();
    }
    let anchored = trimmed == "~"
        || trimmed.starts_with('/')
        || trimmed.starts_with("~/")
        || trimmed.starts_with("./")
        || trimmed.starts_with("../");
    let path = if anchored {
        trimmed.to_owned()
    } else {
        format!("~/{trimmed}")
    };
    if path.ends_with('/') {
        path
    } else {
        format!("{path}/")
    }
}

/// `getBrowseDirectoryPath`: the query up to its last separator.
pub fn directory_path(query: &str) -> &str {
    query.rfind('/').map_or(query, |at| &query[..=at])
}

/// `getBrowseLeafPathSegment`: what is typed after the last separator.
pub fn leaf(query: &str) -> &str {
    query.rfind('/').map_or("", |at| &query[at + 1..])
}

/// `getBrowseParentPath` for a directory query (`~/a/` → `~/`; `~/` and `/` have none).
pub fn parent_path(directory: &str) -> Option<String> {
    let trimmed = directory.trim_end_matches('/');
    if directory.starts_with('/') {
        if trimmed.is_empty() {
            return None;
        }
        let at = trimmed.rfind('/')?;
        return Some(trimmed[..=at].to_owned());
    }
    let at = trimmed.rfind('/')?;
    Some(trimmed[..=at].to_owned())
}

/// `scoreQueryMatch` with the filter's tiers; lower is better.
fn score(value: &str, query: &str) -> Option<usize> {
    let penalty = value.len().saturating_sub(query.len()).min(64);
    if value == query {
        return Some(0);
    }
    if value.starts_with(query) {
        return Some(1000 + penalty);
    }
    let boundary = [' ', '-', '_', '.']
        .iter()
        .filter_map(|marker| {
            value
                .find(&format!("{marker}{query}"))
                .map(|at| at + marker.len_utf8())
        })
        .min();
    if let Some(at) = boundary {
        return Some(2000 + at * 2 + penalty);
    }
    if let Some(at) = value.find(query) {
        return Some(3000 + at * 2 + penalty);
    }
    subsequence(value, query).map(|score| 4000 + score)
}

/// `scoreSubsequenceMatch`.
fn subsequence(value: &str, query: &str) -> Option<usize> {
    let query: Vec<char> = query.chars().collect();
    let value: Vec<char> = value.chars().collect();
    let (mut at, mut first, mut previous, mut gaps) = (0, None, None::<usize>, 0);
    for (index, c) in value.iter().enumerate() {
        if *c != query[at] {
            continue;
        }
        first.get_or_insert(index);
        if let Some(previous) = previous {
            gaps += index - previous - 1;
        }
        previous = Some(index);
        at += 1;
        if at == query.len() {
            let first = first.unwrap_or(index);
            let span = index - first + 1 - query.len();
            let length = (value.len() - query.len()).min(64);
            return Some(first * 2 + gaps * 3 + span + length);
        }
    }
    None
}

/// `filterFilesystemBrowseEntries`: matches best first (server order on ties), dot folders only
/// when the filter starts with a dot, and the entry named exactly as typed.
pub fn filter<'a>(entries: &'a [Entry], query: &str) -> (Vec<&'a Entry>, Option<&'a Entry>) {
    let show_hidden = query.starts_with('.');
    let candidates = entries
        .iter()
        .filter(|entry| show_hidden || !entry.name.starts_with('.'));
    let visible: Vec<&Entry> = if query.is_empty() {
        candidates.collect()
    } else {
        let lower = query.to_lowercase();
        let mut scored: Vec<(usize, &Entry)> = candidates
            .filter_map(|entry| score(&entry.name.to_lowercase(), &lower).map(|s| (s, entry)))
            .collect();
        scored.sort_by_key(|(score, _)| *score);
        scored.into_iter().map(|(_, entry)| entry).collect()
    };
    let exact = if query.is_empty() {
        None
    } else {
        visible.iter().copied().find(|entry| entry.name == query)
    };
    (visible, exact)
}

/// `getFilesystemBrowseTabCompletion`: one prefix match enters it (`true`); several extend the
/// query to their shared prefix (`false`).
pub fn tab_completion(visible: &[&Entry], filter: &str) -> Option<(String, bool)> {
    let lower = filter.to_lowercase();
    let matches: Vec<&str> = visible
        .iter()
        .map(|entry| entry.name.as_str())
        .filter(|name| name.to_lowercase().starts_with(&lower))
        .collect();
    let (first, rest) = matches.split_first()?;
    if rest.is_empty() {
        return Some(((*first).to_owned(), true));
    }
    let mut shared: Vec<char> = first.chars().collect();
    for name in rest {
        let common = shared
            .iter()
            .zip(name.chars())
            .take_while(|(a, b)| a.to_lowercase().eq(b.to_lowercase()))
            .count();
        shared.truncate(common);
    }
    let shared: String = shared.into_iter().collect();
    (shared.chars().count() > filter.chars().count()).then_some((shared, false))
}

/// `newProjectFolderName` (ASCII letters and digits; everything else becomes a dash).
pub fn folder_name(name: &str) -> String {
    let mut slug = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            slug.push(c);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug: String = slug.trim_start_matches('-').chars().take(64).collect();
    let slug = slug.trim_end_matches('-');
    if slug.is_empty() {
        "project".into()
    } else {
        slug.to_owned()
    }
}

/// `inferProjectTitleFromPath`: the last segment.
pub fn title_from_path(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(path)
        .to_owned()
}

/// The path to add. `~` and relative queries are resolved against the listed directory's
/// absolute path (`parentPath` of the listing), so the project is stored absolute.
pub fn resolve(query: &str, listed: Option<(&str, &str)>) -> String {
    let query = query.trim();
    if let Some((directory, absolute)) = listed
        && !query.starts_with('/')
        && directory_path(query) == directory
    {
        let leaf = leaf(query);
        let base = absolute.trim_end_matches('/');
        return if leaf.is_empty() {
            if base.is_empty() {
                "/".into()
            } else {
                base.to_owned()
            }
        } else {
            format!("{base}/{leaf}")
        };
    }
    let trimmed = query.trim_end_matches('/');
    if trimmed.is_empty() {
        query.to_owned()
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(names: &[&str]) -> Vec<Entry> {
        names
            .iter()
            .map(|name| Entry {
                name: (*name).into(),
                full_path: format!("/home/u/{name}"),
            })
            .collect()
    }

    #[test]
    fn walks_paths_like_the_web() {
        assert_eq!(initial_query(None), "~/");
        assert_eq!(initial_query(Some("Desktop/dev")), "~/Desktop/dev/");
        assert_eq!(initial_query(Some("/srv")), "/srv/");
        assert_eq!(directory_path("~/wo"), "~/");
        assert_eq!(leaf("~/wo"), "wo");
        assert_eq!(parent_path("~/a/"), Some("~/".into()));
        assert_eq!(parent_path("~/"), None);
        assert_eq!(parent_path("/home/x/"), Some("/home/".into()));
        assert_eq!(parent_path("/home/"), Some("/".into()));
        assert_eq!(parent_path("/"), None);
        assert_eq!(resolve("~/wo", Some(("~/", "/home/u"))), "/home/u/wo");
        assert_eq!(resolve("~/", Some(("~/", "/home/u"))), "/home/u");
        assert_eq!(resolve("/srv/app/", None), "/srv/app");
        assert_eq!(folder_name("  My New App! "), "my-new-app");
        assert_eq!(folder_name("!!"), "project");
        assert_eq!(title_from_path("/home/u/app/"), "app");
    }

    #[test]
    fn filters_and_completes_directories() {
        let all = entries(&["Downloads", "dxil-work", "Wideo", ".config", "Documents"]);
        let (visible, exact) = filter(&all, "wo");
        let names: Vec<&str> = visible.iter().map(|entry| entry.name.as_str()).collect();
        assert_eq!(names, ["dxil-work", "Wideo", "Downloads"]);
        assert!(exact.is_none());
        let (visible, _) = filter(&all, "");
        assert_eq!(visible.len(), 4);
        let (visible, _) = filter(&all, "do");
        assert_eq!(tab_completion(&visible, "do"), None);
        let (visible, _) = filter(&all, "d");
        assert_eq!(tab_completion(&visible, "d"), None);
        let two = entries(&["project-a", "project-b"]);
        let (visible, _) = filter(&two, "p");
        assert_eq!(
            tab_completion(&visible, "p"),
            Some(("project-".into(), false))
        );
        let (visible, _) = filter(&all, "dow");
        assert_eq!(
            tab_completion(&visible, "dow"),
            Some(("Downloads".into(), true))
        );
        let (visible, _) = filter(&all, "Doc");
        assert_eq!(
            filter(&all, "Documents").1.map(|e| e.name.as_str()),
            Some("Documents")
        );
        assert_eq!(
            tab_completion(&visible, "Doc"),
            Some(("Documents".into(), true))
        );
    }
}
