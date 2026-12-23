//! Workspace files and folders: `filesystem.*`, the `projects.*` file methods, `workspace.*` and
//! `shell.openInEditor` (`apps/server/src/workspace`, handlers in `apps/server/src/ws.ts`).
//! Scopes follow `apps/server/src/auth/RpcAuthorization.ts` and `CLIENT_GUARDED_RPC_SCOPES`.

// Failures carry the whole wire context (paths, causes) and are built once per failed request.
#![allow(clippy::result_large_err)]

pub mod editor;
pub mod entries;
pub mod files;
pub mod folder_sync;
pub mod gitmodules;
pub mod known;
pub mod lease;
pub mod paths;
pub mod projects;
pub mod search;
pub mod task_folder_create;
pub mod task_folders;
pub mod thread_folders;
pub mod thread_workspace;
pub mod wire;
pub mod worktree_restore;
pub mod worktree_setup;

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
        "workspace.listFolders"
        | "workspace.scanFolders"
        | "workspace.taskFolder"
        | "workspace.layoutCommands" => FILESYSTEM_READ,
        "workspace.addTaskFolderRepository" => "source-control:write",
        "workspace.approveLayoutCommands" => "terminal:operate",
        "projects.ensureScratch"
        | "projects.createNew"
        | "projects.createFromThread"
        | "threads.moveWorkspace"
        | "shell.openInEditor"
        | "worktreeSetup.cancel" => "orchestration:operate",
        "subscribeWorktreeSetup" => "orchestration:read",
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
        "projects.ensureScratch" => match projects::ensure_scratch(state).await {
            Ok(result) => success(result),
            Err(error) => fail(error),
        },
        "projects.createNew" => {
            let name = non_blank(payload, "name")?.trim();
            match projects::create_new(state, name).await {
                Ok(result) => success(result),
                Err(error) => fail(error),
            }
        }
        "projects.createFromThread" => {
            let thread_id = non_blank(payload, "threadId")?;
            match Box::pin(thread_workspace::promote(state, thread_id)).await {
                Ok(result) => success(result),
                Err(error) => fail(error),
            }
        }
        "threads.moveWorkspace" => {
            let thread_id = non_blank(payload, "threadId")?;
            let target = &payload["target"];
            match opt_str(target, "type") {
                Some("scratch") => {}
                Some("project") => {
                    non_blank(target, "projectId")?;
                }
                Some("directory" | "project-directory") => {
                    non_blank(target, "path")?;
                }
                _ => {
                    return Err(wire::die(
                        "Expected \"project\" | \"scratch\" | \"directory\" | \"project-directory\"\n  at [\"target\"][\"type\"]",
                    ));
                }
            }
            match thread_workspace::move_workspace(state, thread_id, target).await {
                Ok(result) => success(result),
                Err(error) => fail(error),
            }
        }
        "workspace.listFolders" => {
            let project_id = non_blank(payload, "projectId")?;
            match projects::list_folders(state, project_id).await {
                Ok(result) => success(result),
                Err(error) => fail(error),
            }
        }
        "workspace.scanFolders" => {
            let root = non_blank(payload, "workspaceRoot")?;
            match projects::scan_folders(root, 128) {
                Ok(result) => success(result),
                Err(error) => fail(error),
            }
        }
        "workspace.taskFolder" => {
            let worktree_path = non_blank(payload, "worktreePath")?.trim();
            match projects::task_folder(state, worktree_path).await {
                Ok(result) => success(result),
                Err(error) => fail(error),
            }
        }
        "workspace.layoutCommands" => {
            let project_id = non_blank(payload, "projectId")?;
            match projects::layout_commands(state, project_id).await {
                Ok(result) => success(result),
                Err(error) => fail(error),
            }
        }
        "workspace.approveLayoutCommands" => {
            let project_id = non_blank(payload, "projectId")?;
            let approvals = payload["approvals"].as_array().cloned().unwrap_or_default();
            match projects::approve_layout_commands(state, project_id, &approvals).await {
                Ok(result) => success(result),
                Err(error) => fail(error),
            }
        }
        "workspace.addTaskFolderRepository" => {
            let thread_id = non_blank(payload, "threadId")?;
            let repository = non_blank(payload, "repositoryPath")?;
            let from_origin = opt_bool(payload, "startFromOrigin");
            let engine = &state.orchestrator.engine;
            match task_folder_create::add_repository(engine, thread_id, repository, from_origin)
                .await
            {
                Ok(result) => success(result),
                Err(error) => fail(error.to_wire()),
            }
        }
        "shell.openInEditor" => {
            if !editor::is_known(opt_str(payload, "editor").unwrap_or_default()) {
                return Err(wire::die(editor::editor_decode_error()));
            }
            let payload = payload.clone();
            match tokio::task::spawn_blocking(move || editor::launch(&payload)).await {
                Ok(Ok(())) => success(Value::Null),
                Ok(Err(error)) => fail(error),
                Err(error) => return Err(wire::die(error.to_string())),
            }
        }
        "subscribeWorktreeSetup" => {
            let thread_id = non_blank(payload, "threadId")?;
            Reply::Feed(worktree_setup::subscribe(thread_id))
        }
        "worktreeSetup.cancel" => {
            let thread_id = non_blank(payload, "threadId")?;
            success(json!({"cancelled": worktree_setup::cancel(thread_id)}))
        }
        _ => return Err(wire::die(format!("Unknown request tag: {tag}"))),
    })
}
