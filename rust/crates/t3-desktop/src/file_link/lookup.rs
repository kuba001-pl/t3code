//! Which file of a project a link means (`packages/client-runtime/src/workspaceBasenameLookup.ts`):
//! agents name files by name alone, or from the folder of a package.

use serde_json::{Value, json};
use t3_client::Client;

const LIMIT: usize = 25;

fn is_bare(path: &str) -> bool {
    !path.is_empty() && path != "." && path != ".." && !path.contains(['/', '\\'])
}

/// Whether `path` may name a file in another folder than it says (`workspaceLinkLookupQuery`).
pub fn may_be_elsewhere(path: &str) -> bool {
    let absolute = path.starts_with(['/', '\\']) || path.as_bytes().get(1) == Some(&b':');
    let exact = ["./", ".\\", "../", "..\\", "~/", "~\\"];
    !path.is_empty()
        && !absolute
        && !path.ends_with(['/', '\\'])
        && !exact.iter().any(|start| path.starts_with(start))
}

/// `path` without the end of the project's own folder that it repeats.
fn past_the_root(path: &str, root: &str) -> Option<String> {
    let parts: Vec<&str> = path.split(['/', '\\']).collect();
    let folders: Vec<&str> = root.split(['/', '\\']).filter(|f| !f.is_empty()).collect();
    (1..=folders.len().min(parts.len() - 1))
        .rev()
        .find(|count| folders[folders.len() - count..] == parts[..*count])
        .map(|count| parts[count..].join("/"))
}

fn name_of(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

fn by_name(name: &str, files: &[String]) -> Option<String> {
    if let Some(found) = files.iter().find(|file| name_of(file) == name) {
        return Some(found.clone());
    }
    let name = name.to_lowercase();
    let mut alike = (files.iter()).filter(|file| name_of(file).to_lowercase() == name);
    alike.next().filter(|_| alike.next().is_none()).cloned()
}

fn by_path(path: &str, root: &str, files: &[String]) -> Vec<String> {
    let stripped = past_the_root(path, root);
    if let Some(found) = stripped.and_then(|path| files.iter().find(|file| **file == path)) {
        return vec![found.clone()];
    }
    let path = path.replace('\\', "/");
    let suffix = format!("/{path}");
    (files.iter())
        .filter(|file| **file == path || file.ends_with(&suffix))
        .cloned()
        .collect()
}

/// `pickWorkspaceLinkMatch`.
fn pick(path: &str, root: &str, files: &[String]) -> Option<String> {
    if is_bare(path) {
        return by_name(path, files);
    }
    let mut found = by_path(path, root, files);
    if found.len() == 1 { found.pop() } else { None }
}

fn join(root: &str, path: &str) -> String {
    format!("{}/{path}", root.trim_end_matches('/'))
}

/// `pickProjectLinkMatch`: the one file the projects have for it.
fn pick_across(path: &str, searches: &[(String, Vec<String>)]) -> Option<String> {
    let mut found: Vec<String> = Vec::new();
    let mut add = |file: String| {
        if !found.contains(&file) {
            found.push(file);
        }
    };
    if is_bare(path) {
        let name = path.to_lowercase();
        let alike = |files: &[String]| -> Vec<String> {
            (files.iter())
                .filter(|file| name_of(file).to_lowercase() == name)
                .cloned()
                .collect()
        };
        let hits: Vec<_> = (searches.iter())
            .map(|(root, files)| (root, files, alike(files)))
            .filter(|(.., alike)| !alike.is_empty())
            .collect();
        for (root, files, alike) in &hits {
            if let Some(file) = by_name(path, files) {
                add(join(root, &file));
            }
            if hits.len() > 1 {
                alike.iter().for_each(|file| add(join(root, file)));
            }
        }
    } else {
        for (root, files) in searches {
            for file in by_path(path, root, files) {
                add(join(root, &file));
            }
        }
    }
    if found.len() == 1 { found.pop() } else { None }
}

async fn search(client: &Client, root: &str, path: &str) -> Vec<String> {
    let query = if is_bare(path) {
        path.to_owned()
    } else {
        past_the_root(path, root).unwrap_or_else(|| path.to_owned())
    };
    let input = json!({ "cwd": root, "query": query, "limit": LIMIT, "kind": "file" });
    let Ok(answer) = (client.call::<Value>("projects.searchEntries", input)).await else {
        return Vec::new();
    };
    (answer["entries"].as_array().into_iter().flatten())
        .filter(|entry| entry["kind"] == "file")
        .filter_map(|entry| Some(entry["path"].as_str()?.replace('\\', "/")))
        .collect()
}

/// Whether nothing is at `path`; `None` when the machine does not say.
async fn is_missing(client: &Client, path: &str) -> Option<bool> {
    let input = json!({ "paths": [path] });
    let answer = client
        .call::<Value>("filesystem.getMetadata", input)
        .await
        .ok()?;
    Some(answer["entries"].get(0)?.is_null())
}

/// The full path of the file, or `None` when it is as written or no one file is meant.
pub async fn find(
    client: Client,
    path: String,
    root: String,
    others: Vec<String>,
) -> Option<String> {
    let literal = join(&root, &path);
    // A search can miss files, so a path with a folder opens as written whenever it exists.
    if !is_bare(&path) && !is_missing(&client, &literal).await? {
        return None;
    }
    let own = search(&client, &root, &path).await;
    if let Some(found) = pick(&path, &root, &own) {
        return Some(join(&root, &found));
    }
    if others.is_empty() || (is_bare(&path) && !is_missing(&client, &literal).await?) {
        return None;
    }
    let mut searches = vec![(root, own)];
    let elsewhere = others.into_iter().map(|root| async {
        let files = search(&client, &root, &path).await;
        (root, files)
    });
    searches.extend(futures_util::future::join_all(elsewhere).await);
    pick_across(&path, &searches)
}

#[cfg(test)]
mod tests {
    use super::{may_be_elsewhere, pick, pick_across};

    fn files(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn finds_the_one_file_a_link_means() {
        let tree = files(&["src/cloud/http.ts", "web/http.ts", "src/User.ts"]);
        assert_eq!(
            pick("cloud/http.ts", "/w/app", &tree).as_deref(),
            Some("src/cloud/http.ts")
        );
        assert_eq!(
            pick("user.ts", "/w/app", &tree).as_deref(),
            Some("src/User.ts")
        );
        assert_eq!(
            pick("app/web/http.ts", "/w/app", &tree).as_deref(),
            Some("web/http.ts")
        );
        let two = files(&["a/cloud/http.ts", "b/cloud/http.ts"]);
        assert_eq!(pick("cloud/http.ts", "/w/app", &two), None);
        assert!(may_be_elsewhere("cloud/http.ts"));
        assert!(!may_be_elsewhere("./http.ts") && !may_be_elsewhere("/w/http.ts"));
    }

    #[test]
    fn two_projects_with_the_file_settle_nothing() {
        let one = ("/w/a".to_owned(), files(&["src/x.rs"]));
        let other = ("/w/b".to_owned(), files(&["lib/x.rs"]));
        assert_eq!(
            pick_across("x.rs", std::slice::from_ref(&one)).as_deref(),
            Some("/w/a/src/x.rs")
        );
        assert_eq!(pick_across("x.rs", &[one, other]), None);
    }
}
