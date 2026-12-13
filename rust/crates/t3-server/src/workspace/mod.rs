//! Workspace files and folders: `filesystem.*`, the `projects.*` file methods, `workspace.*` and
//! `shell.openInEditor` (`apps/server/src/workspace`, handlers in `apps/server/src/ws.ts`).
//! Scopes follow `apps/server/src/auth/RpcAuthorization.ts` and `CLIENT_GUARDED_RPC_SCOPES`.

// Failures carry the whole wire context (paths, causes) and are built once per failed request.
#![allow(clippy::result_large_err)]

pub mod entries;
pub mod files;
pub mod known;
pub mod paths;
pub mod search;
pub mod wire;

use serde_json::{Map, Value, json};

use crate::SharedState;
use crate::auth::Session;
use crate::rpc::Reply;
use wire::{fail, non_blank, opt_bool, opt_str, require, str_field, success};

const FILESYSTEM_READ: &str = "filesystem:read";
const FILESYSTEM_WRITE: &str = "filesystem:write";

fn scope(tag: &str) -> Option<&'static str> {
    Some(match tag {
        "filesystem.browse"
        | "filesystem.getMetadata"
        | "projects.listEntries"
        | "projects.listIgnoredFiles"
        | "projects.readFile"
        | "projects.searchEntries"
        | "projects.searchContents" => FILESYSTEM_READ,
        "projects.writeFile" => FILESYSTEM_WRITE,
        _ => return None,
    })
}

/// Handles `tag` if it is one of this module's methods.
pub async fn dispatch(
    state: &SharedState,
    session: &Session,
    tag: &str,
    payload: &Value,
) -> Option<Reply> {
    let scope = scope(tag)?;
    if let Some(denied) = require(session, &[scope]) {
        return Some(denied);
    }
    Some(match handle(state, tag, payload).await {
        Ok(reply) | Err(reply) => reply,
    })
}

fn entries_error(
    tag: &str,
    base: Vec<(&'static str, Value)>,
    error: &entries::ListError,
    message: String,
) -> Value {
    let (context, defect) = error.context();
    let mut fields = Map::new();
    fields.insert("_tag".into(), json!(tag));
    for (key, value) in base.into_iter().chain(context) {
        fields.insert(key.into(), value);
    }
    fields.insert("message".into(), json!(message));
    fields.insert("cause".into(), defect);
    Value::Object(fields)
}

fn search_error(
    tag: &str,
    base: Vec<(&'static str, Value)>,
    error: &search::SearchError,
    message: String,
) -> Value {
    let (context, defect) = error.context();
    let mut fields = Map::new();
    fields.insert("_tag".into(), json!(tag));
    for (key, value) in base.into_iter().chain(context) {
        fields.insert(key.into(), value);
    }
    fields.insert("message".into(), json!(message));
    fields.insert("cause".into(), defect);
    Value::Object(fields)
}

async fn handle(state: &SharedState, tag: &str, payload: &Value) -> Result<Reply, Reply> {
    Ok(match tag {
        "filesystem.getMetadata" => {
            let Some(items) = payload.get("paths").and_then(Value::as_array) else {
                return Err(wire::die("Missing key\n  at [\"paths\"]"));
            };
            if items.is_empty() {
                return Err(wire::die(
                    "Expected a value with a length of at least 1\n  at [\"paths\"]",
                ));
            }
            let requested: Vec<String> = items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            success(files::get_metadata(state, &requested).await)
        }
        "filesystem.browse" => {
            let partial = non_blank(payload, "partialPath")?.trim();
            let cwd = opt_str(payload, "cwd");
            match entries::browse(partial, cwd).await {
                Ok(result) => success(result),
                Err(error) => fail(error.to_wire(partial, cwd)),
            }
        }
        "projects.readFile" => {
            let cwd = non_blank(payload, "cwd")?.trim();
            let relative = str_field(payload, "relativePath")?;
            let allow_missing = opt_bool(payload, "allowMissing") == Some(true);
            match files::read_file(state, cwd, relative, allow_missing).await {
                Ok(result) => success(result),
                Err(error) => fail(error.to_wire("ProjectReadFileError", cwd, relative, "read")),
            }
        }
        "projects.writeFile" => {
            let cwd = non_blank(payload, "cwd")?.trim();
            let relative = str_field(payload, "relativePath")?;
            let contents = str_field(payload, "contents")?;
            match files::write_file(state, cwd, relative, contents).await {
                Ok((result, replaced)) => {
                    // A new path changes the index; an overwrite only changes contents.
                    if !replaced && let Ok(normalized) = paths::normalize_workspace_root(cwd, false)
                    {
                        search::refresh(&normalized);
                    }
                    success(result)
                }
                Err(error) => fail(error.to_wire("ProjectWriteFileError", cwd, relative, "write")),
            }
        }
        "projects.listEntries" => {
            let cwd = non_blank(payload, "cwd")?;
            let directory = opt_str(payload, "directoryPath");
            // `ProjectListEntriesError` declares no `directoryPath`, so encoding drops it.
            let base = |mut extra: Vec<(&'static str, Value)>| {
                let mut fields = vec![("cwd", json!(cwd))];
                fields.append(&mut extra);
                fields
            };
            let message = format!("Failed to list workspace entries in '{cwd}'.");
            let normalized = match paths::normalize_workspace_root(cwd, false) {
                Ok(normalized) => normalized,
                Err(root) => {
                    return Err(fail(entries_error(
                        "ProjectListEntriesError",
                        base(vec![]),
                        &entries::ListError::Root(root),
                        message,
                    )));
                }
            };
            let Some(directory) = directory else {
                return Ok(match search::list(&normalized).await {
                    Ok(result) => success(result),
                    Err(error) => fail(search_error(
                        "ProjectListEntriesError",
                        base(vec![]),
                        &error,
                        message,
                    )),
                });
            };
            match entries::list_directory(&normalized, directory).await {
                Ok(result) => success(result),
                Err(error) => fail(entries_error(
                    "ProjectListEntriesError",
                    base(vec![]),
                    &error,
                    message,
                )),
            }
        }
        "projects.listIgnoredFiles" => {
            let cwd = non_blank(payload, "cwd")?.trim();
            let query = opt_str(payload, "query").map(str::trim);
            let base = vec![("cwd", json!(cwd))];
            match paths::normalize_workspace_root(cwd, false) {
                Ok(normalized) => success(entries::list_ignored_files(&normalized, query).await),
                Err(root) => fail(entries_error(
                    "ProjectListEntriesError",
                    base,
                    &entries::ListError::Root(root),
                    format!("Failed to list workspace entries in '{cwd}'."),
                )),
            }
        }
        "projects.searchEntries" => {
            let cwd = non_blank(payload, "cwd")?.trim();
            let query = str_field(payload, "query")?;
            let limit = payload["limit"].as_u64().unwrap_or(1) as usize;
            let kind = opt_str(payload, "kind");
            let image_only = opt_bool(payload, "imageOnly") == Some(true);
            let base = vec![
                ("cwd", json!(cwd)),
                ("queryLength", json!(query.encode_utf16().count())),
                ("limit", json!(limit)),
            ];
            let message = format!("Failed to search workspace entries in '{cwd}'.");
            let normalized = match paths::normalize_workspace_root(cwd, false) {
                Ok(normalized) => normalized,
                Err(root) => {
                    return Err(fail(entries_error(
                        "ProjectSearchEntriesError",
                        base,
                        &entries::ListError::Root(root),
                        message,
                    )));
                }
            };
            let normalized_query = search::normalize_query(query);
            match search::search(&normalized, &normalized_query, limit, kind, image_only).await {
                Ok(mut result) => {
                    if kind != Some("directory") && !image_only {
                        result =
                            entries::with_nested_worktree_files(&normalized, query, result, limit)
                                .await;
                    }
                    success(result)
                }
                Err(error) => fail(search_error(
                    "ProjectSearchEntriesError",
                    base,
                    &error,
                    message,
                )),
            }
        }
        "projects.searchContents" => {
            let cwd = non_blank(payload, "cwd")?.trim();
            let query = str_field(payload, "query")?;
            let limit = payload["limit"].as_u64().unwrap_or(1);
            let base = vec![
                ("cwd", json!(cwd)),
                ("queryLength", json!(query.encode_utf16().count())),
                ("limit", json!(limit)),
            ];
            let message = format!("Failed to search workspace contents in '{cwd}'.");
            let normalized = match paths::normalize_workspace_root(cwd, false) {
                Ok(normalized) => normalized,
                Err(root) => {
                    return Err(fail(entries_error(
                        "ProjectSearchContentsError",
                        base,
                        &entries::ListError::Root(root),
                        message,
                    )));
                }
            };
            match search::search_contents(&normalized, payload).await {
                Ok(result) => success(result),
                Err(error) => fail(search_error(
                    "ProjectSearchContentsError",
                    base,
                    &error,
                    message,
                )),
            }
        }
        _ => return Err(wire::die(format!("Unknown request tag: {tag}"))),
    })
}
