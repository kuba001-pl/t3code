//! `t3 project` (`cli/project.ts`): adds, removes and renames projects through the running
//! server, or in its place.

use reqwest::Method;
use serde_json::{Map, Value, json};

use crate::SharedState;
use crate::orchestration::runtime::ProjectFailure;
use crate::workspace::known::comparable;
use crate::workspace::paths;
use crate::workspace::projects::{PROJECT_TRACKED_FOLDERS_MAX, discover_folders, merge_folders};

use super::home::{self, Home};
use super::parser::Args;
use super::running_server::{CallError, ServerClient, change_state};
use super::{Failure, Outcome};

const FOLDER_NAME_MAX: usize = 128;

/// Where a project change goes.
enum Projects<'a> {
    Server(&'a ServerClient<'a>),
    Here(SharedState),
}

/// The name and words a server's refusal gets (`projectCommandErrorFromServerAnswer`).
fn answered(status: u16, body: &Value) -> Failure {
    match (body["code"].as_str(), body["traceId"].as_str()) {
        (Some(code), Some(trace)) => Failure::error(
            "ProjectLiveServerDeclaredResponseError",
            format_args!("Server request failed ({code}, trace {trace})."),
        ),
        _ => Failure::error(
            "ProjectLiveServerUndeclaredStatusError",
            format_args!("Server request failed with undeclared status {status}."),
        ),
    }
}

/// A service error under its own name.
fn named(error: &Value) -> Failure {
    let text = |key: &str| error[key].as_str().unwrap_or_default().to_owned();
    Failure::error(text("name"), text("message"))
}

impl Projects<'_> {
    /// The projects that are not deleted.
    async fn active(&self) -> Result<Vec<Value>, CallError> {
        let snapshot = match self {
            Self::Server(client) => client
                .send(Method::GET, "/api/projects", None)
                .await
                .map_err(named_answer)?,
            Self::Here(state) => crate::project_http::read_snapshot(state)
                .await
                .map_err(Failure::from)?,
        };
        Ok(snapshot["projects"].as_array().cloned().unwrap_or_default())
    }

    async fn dispatch(&self, mutation: Value) -> Result<(), CallError> {
        let project_id = mutation["projectId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        match self {
            Self::Server(client) => {
                client
                    .send(Method::POST, "/api/projects/mutate", Some(&mutation))
                    .await?;
            }
            Self::Here(state) => {
                let input = mutation.as_object().cloned().unwrap_or_default();
                crate::rpc::run_project_mutation(state, &input)
                    .await
                    .map_err(|failure| match failure {
                        ProjectFailure::NotEmpty(_) => CallError::Refused {
                            status: 400,
                            body: json!({"reason": "project_not_empty"}),
                        },
                        failure => match failure.cause(&project_id) {
                            Some(cause) => named(&cause).into(),
                            None => {
                                Failure::error("ProjectOperationError", failure.message()).into()
                            }
                        },
                    })?;
            }
        }
        Ok(())
    }
}

fn named_answer(error: CallError) -> CallError {
    match error {
        CallError::Refused { status, body } => answered(status, &body).into(),
        error => error,
    }
}

fn id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn text<'a>(project: &'a Value, key: &str) -> &'a str {
    project[key].as_str().unwrap_or_default()
}

/// `normalizeWorkspaceRootForProjectCommand`: roots are stored trimmed, but a relative argument
/// keeps its leading space inside the absolute path.
fn normalize_root(argument: &str) -> Result<String, Box<paths::RootError>> {
    if argument != argument.trim_start()
        && !paths::is_absolute(&paths::expand_home(argument.trim()))
    {
        return paths::normalize_workspace_root(&paths::resolve(&[argument.trim_end()]), false)
            .map_err(Box::new);
    }
    paths::normalize_workspace_root(argument.trim(), false).map_err(Box::new)
}

fn find_by_root<'a>(projects: &'a [Value], root: &str) -> Option<&'a Value> {
    projects
        .iter()
        .find(|project| text(project, "workspaceRoot") == root)
        .or_else(|| {
            projects
                .iter()
                .find(|project| comparable(text(project, "workspaceRoot")) == comparable(root))
        })
}

fn title_or_folder(root: &str, title: Option<&str>) -> Result<String, Failure> {
    let title = match title {
        Some(title) if title.trim().is_empty() => {
            return Err(Failure::error(
                "ProjectTitleEmptyError",
                "Project title cannot be empty.",
            ));
        }
        Some(title) => title.trim().to_owned(),
        None => paths::basename(root).trim().to_owned(),
    };
    Ok(if title.is_empty() {
        "project".into()
    } else {
        title
    })
}

/// `findActiveProjectTarget`: a project by its ID, or by its folder, there or gone.
fn find_target(projects: &[Value], argument: &str) -> Result<Value, Failure> {
    let identifier = argument.trim();
    if identifier.is_empty() {
        return Err(Failure::error(
            "ProjectIdentifierEmptyError",
            "Project identifier cannot be empty.",
        ));
    }
    if let Some(found) = projects.iter().find(|project| project["id"] == identifier) {
        return Ok(found.clone());
    }
    let root = normalize_root(argument).unwrap_or_else(|error| error.normalized().to_owned());
    if let Some(found) = find_by_root(projects, &root) {
        return Ok(found.clone());
    }
    // A stored root may pass through a symlink, while a shell inside it reports the real folder.
    let real = |path: &str| {
        std::fs::canonicalize(path).map_or_else(
            |_| path.to_owned(),
            |real| real.to_string_lossy().into_owned(),
        )
    };
    let wanted = real(&root);
    let matches: Vec<&Value> = projects
        .iter()
        .filter(|project| real(text(project, "workspaceRoot")) == wanted)
        .collect();
    match matches[..] {
        [] => Err(Failure::error(
            "ProjectNotFoundError",
            format_args!("No active project found for '{identifier}'."),
        )),
        [found] => Ok(found.clone()),
        _ => {
            let roots: Vec<&str> = matches
                .iter()
                .map(|project| text(project, "workspaceRoot"))
                .collect();
            Err(Failure::error(
                "ProjectAmbiguousError",
                format_args!(
                    "'{identifier}' matches several projects ({}). Use a project id or one of \
                     those paths.",
                    roots.join(", ")
                ),
            ))
        }
    }
}

/// The folders `--track` names, each once.
fn tracked(args: &Args) -> Vec<Value> {
    let mut folders: Vec<Value> = Vec::new();
    for folder in args.all("track") {
        let path = paths::resolve(&[&paths::expand_home(&folder)]);
        if folders.iter().any(|known| known["path"] == path) {
            continue;
        }
        let base = paths::basename(&path);
        let base = if base.is_empty() { &path } else { &base };
        let name = match base.trim() {
            "" => "folder",
            name => name,
        };
        let name = crate::vcs::writer::slice_whole_graphemes(name, FOLDER_NAME_MAX);
        folders.push(json!({"path": path, "name": name.trim()}));
    }
    folders
}

fn check_count(count: usize) -> Outcome {
    if count <= PROJECT_TRACKED_FOLDERS_MAX {
        return Ok(());
    }
    Err(Failure::error(
        "ProjectTooManyTrackedFoldersError",
        format_args!(
            "--track names {count} folders, but a project tracks at most \
             {PROJECT_TRACKED_FOLDERS_MAX}."
        ),
    ))
}

fn folders_word(count: usize) -> &'static str {
    if count == 1 { "folder" } else { "folders" }
}

/// Adding an archived project's folder again restores it, as in the clients.
async fn unarchive(
    projects: &Projects<'_>,
    existing: &Value,
    root: &str,
    title: Option<&str>,
    named: Vec<Value>,
) -> Result<String, CallError> {
    let title = title
        .map(|title| title_or_folder(root, Some(title)))
        .transpose()?;
    let project_id = text(existing, "id");
    // An update replaces the whole list of added folders.
    let mut folders: Vec<Value> = existing["trackedFolders"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|folder| folder["discovered"] != true)
        .map(|folder| json!({"path": folder["path"], "name": folder["name"]}))
        .collect();
    let kept = folders.len();
    for folder in named {
        if !folders[..kept]
            .iter()
            .any(|known| known["path"] == folder["path"])
        {
            folders.push(folder);
        }
    }
    let added = folders.len() - kept;
    check_count(folders.len())?;
    let mut update = Map::new();
    update.insert("type".into(), json!("project.update"));
    update.insert("commandId".into(), json!(id()));
    update.insert("projectId".into(), json!(project_id));
    update.insert("archived".into(), json!(false));
    if let Some(title) = &title {
        update.insert("title".into(), json!(title));
    }
    if added > 0 {
        update.insert("trackedFolders".into(), json!(folders));
    }
    projects
        .dispatch(Value::Object(update))
        .await
        .map_err(named_answer)?;
    let title = title.as_deref().unwrap_or(text(existing, "title"));
    let mut said = format!("Unarchived project {project_id} ({title}) at {root}.");
    if added > 0 {
        said.push_str(&format!(
            " It now also covers {added} more {}.",
            folders_word(added)
        ));
    }
    Ok(said)
}

async fn add(projects: &Projects<'_>, args: &Args) -> Result<String, CallError> {
    let active = projects.active().await?;
    let root = normalize_root(args.argument("path").unwrap_or_default())
        .map_err(|error| named(&error.defect()))?;
    let named_folders = tracked(args);
    let title = args.text("title");
    if let Some(existing) = find_by_root(&active, &root) {
        if !existing["archivedAt"].is_null() {
            return unarchive(projects, existing, &root, title, named_folders).await;
        }
        return Err(Failure::error(
            "ProjectAlreadyExistsError",
            format_args!("An active project already exists for '{root}'."),
        )
        .into());
    }
    let title = title_or_folder(&root, title)?;
    check_count(named_folders.len())?;
    // Found here, not by a running server: this command runs on the server's machine.
    let folders = merge_folders(discover_folders(&root), &named_folders);
    let project_id = id();
    let mut create = json!({
        "type": "project.create",
        "commandId": id(),
        "projectId": project_id,
        "title": title,
        "workspaceRoot": root,
    });
    let count = folders.len();
    if count > 0 {
        create["trackedFolders"] = json!(folders);
    }
    projects.dispatch(create).await.map_err(named_answer)?;
    let mut said = format!("Added project {project_id} ({title}) at {root}.");
    if count > 0 {
        said.push_str(&format!(
            " It also covers {count} other {}.",
            folders_word(count)
        ));
    }
    Ok(said)
}

async fn remove(projects: &Projects<'_>, args: &Args) -> Result<String, CallError> {
    let active = projects.active().await?;
    let project = find_target(&active, args.argument("project").unwrap_or_default())?;
    let (project_id, title) = (text(&project, "id"), text(&project, "title"));
    let delete = json!({
        "type": "project.delete",
        "commandId": id(),
        "projectId": project_id,
        "force": args.flag("force"),
    });
    projects
        .dispatch(delete)
        .await
        .map_err(|error| {
            match &error {
        CallError::Refused { body, .. } if body["reason"] == "project_not_empty" => {
            Failure::error(
                "ProjectNotEmptyError",
                format_args!(
                    "Project {project_id} ({title}) is not empty. Pass --force to remove it and \
                     its threads."
                ),
            )
            .into()
        }
        _ => named_answer(error),
    }
        })?;
    Ok(format!("Removed project {project_id} ({title})."))
}

async fn rename(projects: &Projects<'_>, args: &Args) -> Result<String, CallError> {
    let active = projects.active().await?;
    let project = find_target(&active, args.argument("project").unwrap_or_default())?;
    let project_id = text(&project, "id");
    let title = title_or_folder(text(&project, "workspaceRoot"), args.argument("title"))?;
    if project["title"] == title {
        return Ok(format!("Project {project_id} is already named {title}."));
    }
    let update = json!({
        "type": "project.update",
        "commandId": id(),
        "projectId": project_id,
        "title": title,
    });
    projects.dispatch(update).await.map_err(named_answer)?;
    Ok(format!("Renamed project {project_id} to {title}."))
}

async fn change(command: &str, projects: Projects<'_>, args: &Args) -> Result<String, CallError> {
    match command {
        "add" => add(&projects, args).await,
        "remove" => remove(&projects, args).await,
        "rename" => rename(&projects, args).await,
        _ => Err(Failure::Help(Vec::new()).into()),
    }
}

pub async fn run(command: &str, args: &Args) -> Outcome {
    if command == "add" {
        if args.argument("path").unwrap_or_default().trim().is_empty() {
            return Err(Failure::error(
                "ProjectPathEmptyError",
                "Project path cannot be empty.",
            ));
        }
        if args
            .all("track")
            .iter()
            .any(|folder| folder.trim().is_empty())
        {
            return Err(Failure::error(
                "ProjectTrackedFolderEmptyError",
                "--track folder path cannot be empty.",
            ));
        }
    }
    let home = Home::open(home::config(args)?)?;
    let scopes = crate::auth::STANDARD_SCOPES;
    let via_server =
        async |client: &ServerClient<'_>| change(command, Projects::Server(client), args).await;
    let locally = async || {
        let state = home.offline_state()?;
        change(command, Projects::Here(state), args)
            .await
            .map_err(|error| match error {
                CallError::Failed(failure) => failure,
                CallError::Refused { status, body } => answered(status, &body),
                CallError::NotConnected | CallError::Unanswered => {
                    Failure::error("ProjectOperationError", "The project change failed.")
                }
            })
    };
    println!(
        "{}",
        change_state(&home, &scopes, via_server, locally).await?
    );
    Ok(())
}
