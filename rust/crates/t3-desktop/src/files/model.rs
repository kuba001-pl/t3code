//! The file tree's data (`FileBrowserPanel.tsx` over `@pierre/trees`): lazily listed folders,
//! Pierre's child order, single-child folder chains merged into one row
//! (`flattenEmptyDirectories`), and the visible rows for the open folders.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

/// `ProjectEntry`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub dir: bool,
    pub ignored: bool,
}

impl Entry {
    pub fn from_json(value: &serde_json::Value) -> Option<Self> {
        Some(Self {
            path: value["path"].as_str()?.to_owned(),
            dir: value["kind"].as_str()? == "directory",
            ignored: value["ignored"].as_bool().unwrap_or(false),
        })
    }

    pub fn name(&self) -> &str {
        name_of(&self.path)
    }
}

pub fn name_of(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub fn parent_of(path: &str) -> &str {
    path.rfind('/').map_or("", |index| &path[..index])
}

/// `compareSegmentValues`: numbers in a name by their value, the rest letter by letter,
/// ignoring case.
fn compare_names(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.to_lowercase(), b.to_lowercase());
    let (mut left, mut right) = (a.as_str(), b.as_str());
    while !left.is_empty() && !right.is_empty() {
        let digits = |text: &str| {
            text.find(|c: char| !c.is_ascii_digit())
                .unwrap_or(text.len())
        };
        let (left_digits, right_digits) = (digits(left), digits(right));
        if left_digits > 0 && right_digits > 0 {
            let (x, y) = (&left[..left_digits], &right[..right_digits]);
            let (x, y) = (x.trim_start_matches('0'), y.trim_start_matches('0'));
            let order = x.len().cmp(&y.len()).then_with(|| x.cmp(y));
            if order != Ordering::Equal {
                return order;
            }
            (left, right) = (&left[left_digits..], &right[right_digits..]);
            continue;
        }
        let (x, y) = (left.chars().next(), right.chars().next());
        if x != y {
            return x.cmp(&y);
        }
        let width = x.map_or(0, char::len_utf8);
        (left, right) = (&left[width..], &right[width..]);
    }
    left.len().cmp(&right.len()).then_with(|| a.cmp(&b))
}

/// `comparePreparedEntries`: folders, then names.
pub fn compare(a: &Entry, b: &Entry) -> Ordering {
    b.dir
        .cmp(&a.dir)
        .then_with(|| compare_names(a.name(), b.name()))
}

/// One visible row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    /// The entry the row opens; for a merged folder chain, its deepest folder.
    pub path: String,
    /// `a/b/c` for a merged chain, else the name.
    pub label: String,
    pub depth: usize,
    pub dir: bool,
    pub ignored: bool,
    pub expanded: bool,
}

/// The listed folders (`""` is the root) and their children.
#[derive(Default)]
pub struct Listings {
    pub children: HashMap<String, Vec<Entry>>,
}

impl Listings {
    pub fn set(&mut self, dir: &str, mut entries: Vec<Entry>) {
        entries.retain(|entry| parent_of(&entry.path) == dir);
        entries.sort_by(compare);
        // A folder that vanished takes its listed descendants with it.
        let kept: HashSet<&str> = entries
            .iter()
            .filter(|e| e.dir)
            .map(|e| e.path.as_str())
            .collect();
        let prefix = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        let stale: Vec<String> = self
            .children
            .keys()
            .filter(|path| {
                path.starts_with(&prefix) && path.as_str() != dir && !path.is_empty() && {
                    let rest = &path[prefix.len()..];
                    let top = rest.split('/').next().unwrap_or(rest);
                    !kept.contains(format!("{prefix}{top}").as_str())
                }
            })
            .cloned()
            .collect();
        for path in stale {
            self.children.remove(&path);
        }
        self.children.insert(dir.to_owned(), entries);
    }

    pub fn is_listed(&self, dir: &str) -> bool {
        self.children.contains_key(dir)
    }

    /// The rows under `dir`: a folder with exactly one child that is a folder joins it.
    pub fn rows(&self, expanded: &HashSet<String>) -> Vec<Row> {
        let mut out = Vec::new();
        self.push_rows("", 0, expanded, &mut out);
        out
    }

    fn push_rows(&self, dir: &str, depth: usize, expanded: &HashSet<String>, out: &mut Vec<Row>) {
        let Some(children) = self.children.get(dir) else {
            return;
        };
        for entry in children {
            if !entry.dir {
                out.push(Row {
                    path: entry.path.clone(),
                    label: entry.name().to_owned(),
                    depth,
                    dir: false,
                    ignored: entry.ignored,
                    expanded: false,
                });
                continue;
            }
            let (path, label) = self.chain(entry);
            let open = expanded.contains(&path);
            out.push(Row {
                path: path.clone(),
                label,
                depth,
                dir: true,
                ignored: entry.ignored,
                expanded: open,
            });
            if open {
                self.push_rows(&path, depth + 1, expanded, out);
            }
        }
    }

    /// A folder and the only-child folders below it, while they are listed.
    pub fn chain(&self, entry: &Entry) -> (String, String) {
        let mut path = entry.path.clone();
        let mut label = entry.name().to_owned();
        for _ in 0..16 {
            match self.children.get(&path).map(Vec::as_slice) {
                Some([only]) if only.dir => {
                    label = format!("{label}/{}", only.name());
                    path = only.path.clone();
                }
                _ => break,
            }
        }
        (path, label)
    }

    /// Every listed folder that expand-all opens (ignored ones open only by hand).
    pub fn expandable(&self) -> Vec<String> {
        self.children
            .values()
            .flatten()
            .filter(|entry| entry.dir && !entry.ignored)
            .map(|entry| entry.path.clone())
            .collect()
    }
}

/// Pierre's `hide-non-matches` search over the listed tree plus the server's matches: rows
/// whose path holds `query` (case-insensitive), their folders open, nothing else. `None`
/// when nothing matches (Pierre then shows the whole tree). The second value is the first
/// match, which takes the tree's focus.
pub fn search_rows(
    listings: &Listings,
    extra: &[Entry],
    query: &str,
) -> Option<(Vec<Row>, String)> {
    let query = query.trim().to_lowercase();
    let mut known: HashMap<String, Entry> = listings
        .children
        .values()
        .flatten()
        .map(|entry| (entry.path.clone(), entry.clone()))
        .collect();
    for entry in extra {
        let segments: Vec<&str> = entry.path.split('/').collect();
        for index in 1..segments.len() {
            let path = segments[..index].join("/");
            known.entry(path.clone()).or_insert(Entry {
                path,
                dir: true,
                ignored: false,
            });
        }
        known
            .entry(entry.path.clone())
            .or_insert_with(|| entry.clone());
    }
    let matches: HashSet<&str> = known
        .values()
        .filter(|entry| {
            let path = entry.path.to_lowercase();
            if entry.dir {
                format!("{path}/").contains(&query)
            } else {
                path.contains(&query)
            }
        })
        .map(|entry| entry.path.as_str())
        .collect();
    if matches.is_empty() {
        return None;
    }
    let mut visible: HashSet<&str> = HashSet::new();
    let mut expanded: HashSet<String> = HashSet::new();
    for path in &matches {
        visible.insert(path);
        if known[*path].dir {
            expanded.insert((*path).to_owned());
        }
        let mut parent = parent_of(path);
        while !parent.is_empty() {
            visible.insert(parent);
            expanded.insert(parent.to_owned());
            parent = parent_of(parent);
        }
    }
    let mut shown = Listings::default();
    for entry in known
        .values()
        .filter(|entry| visible.contains(entry.path.as_str()))
    {
        shown
            .children
            .entry(parent_of(&entry.path).to_owned())
            .or_default()
            .push(entry.clone());
    }
    for entries in shown.children.values_mut() {
        entries.sort_by(compare);
    }
    let rows = shown.rows(&expanded);
    let first = rows
        .iter()
        .find(|row| matches.contains(row.path.as_str()))
        .map_or_else(|| rows[0].path.clone(), |row| row.path.clone());
    Some((rows, first))
}

/// `fileBreadcrumbs`: the project, then each segment of a workspace path.
pub fn breadcrumbs(project: &str, path: &str) -> Vec<(String, String)> {
    let mut out = vec![(project.to_owned(), String::new())];
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
    for index in 0..parts.len() {
        out.push((parts[index].to_owned(), parts[..=index].join("/")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str) -> Entry {
        Entry {
            path: path.into(),
            dir: false,
            ignored: false,
        }
    }

    fn dir(path: &str) -> Entry {
        Entry {
            path: path.into(),
            dir: true,
            ignored: false,
        }
    }

    #[test]
    fn sorts_folders_then_names_by_their_numbers() {
        let mut entries = [
            file("b.ts"),
            file("A.ts"),
            dir("src"),
            file(".env"),
            dir(".git"),
            file("_x"),
            file("part-10.ts"),
            file("part-9.ts"),
        ];
        entries.sort_by(compare);
        let names: Vec<_> = entries.iter().map(Entry::name).collect();
        let files = [".env", "_x", "A.ts", "b.ts", "part-9.ts", "part-10.ts"];
        assert_eq!(names[..2], [".git", "src"]);
        assert_eq!(names[2..], files);
    }

    #[test]
    fn merges_single_folder_chains() {
        let mut listings = Listings::default();
        listings.set("", vec![dir("a"), file("z.md")]);
        listings.set("a", vec![dir("a/b")]);
        listings.set("a/b", vec![file("a/b/c.ts"), file("a/b/d.ts")]);
        let open: HashSet<String> = ["a/b".to_owned()].into();
        let rows = listings.rows(&open);
        let labels: Vec<_> = rows
            .iter()
            .map(|row| (row.label.as_str(), row.depth))
            .collect();
        assert_eq!(labels, [("a/b", 0), ("c.ts", 1), ("d.ts", 1), ("z.md", 0)]);
    }

    #[test]
    fn relisting_drops_removed_folders() {
        let mut listings = Listings::default();
        listings.set("", vec![dir("a"), dir("b")]);
        listings.set("a", vec![file("a/x")]);
        listings.set("b", vec![file("b/y")]);
        listings.set("", vec![dir("b")]);
        assert!(!listings.is_listed("a"));
        assert!(listings.is_listed("b"));
    }

    #[test]
    fn search_keeps_matches_and_their_folders() {
        let mut listings = Listings::default();
        listings.set("", vec![dir("src"), dir("tests"), file("README.md")]);
        let extra = [
            file("src/lib/math.ts"),
            file("src/lib/format.ts"),
            file("tests/math.test.ts"),
        ];
        let (rows, first) = search_rows(&listings, &extra, " Math").expect("matches");
        let labels: Vec<_> = rows.iter().map(|row| row.label.as_str()).collect();
        assert_eq!(labels, ["src/lib", "math.ts", "tests", "math.test.ts"]);
        assert_eq!(first, "src/lib/math.ts");
        assert!(search_rows(&listings, &extra, "zzz").is_none());
    }

    #[test]
    fn breadcrumbs_start_at_the_project() {
        assert_eq!(
            breadcrumbs("demo", "src/lib/a.ts"),
            [
                ("demo".to_owned(), String::new()),
                ("src".to_owned(), "src".to_owned()),
                ("lib".to_owned(), "src/lib".to_owned()),
                ("a.ts".to_owned(), "src/lib/a.ts".to_owned()),
            ]
        );
    }
}
