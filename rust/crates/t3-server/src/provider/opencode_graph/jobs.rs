//! Work OpenCode 2 keeps running beside its turns: shells found again after a restart or a lost
//! stream (`recoverShells`) and background images (`imageReport`, `recoverImages`).

use std::path::Path;

use base64::Engine as _;
use serde_json::{Value, json};

use super::{Graph, HashSet, Node, Shell, ThreadState, shell_status, text_field};
use crate::orchestration::ids;
use crate::orchestration::sink::Event;
use crate::provider::lock;
use crate::provider::opencode::{INVENTORY_TIMEOUT, OcSession, session_path};
use crate::provider::opencode_adapter::{self as adapter, DRIVER, ImageLaunch, ShellTool};
use crate::provider::opencode_server::location;
use crate::time::{format_iso, now_iso};

/// Events of a thread no run shows go out under this root.
pub(super) const NO_ROOT: u64 = 0;
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

pub(super) struct ImageJob {
    pub(super) owner: String,
    pub(super) turn: u64,
    tool_id: String,
    tool: ShellTool,
    path: String,
    model: String,
    previewed: bool,
    status: &'static str,
}

impl ImageJob {
    pub(super) fn is_running(&self) -> bool {
        self.status == "running"
    }

    /// Whether a later report can still change what the image's tool shows.
    pub(super) fn is_open(&self) -> bool {
        self.is_running() || (self.status == "completed" && !self.previewed)
    }

    pub(super) fn description(&self) -> String {
        format!("Image generation ({})", self.model)
    }
}

impl Graph {
    /// A thread's session before its first turn here, so what it left running has a place.
    pub(in crate::provider) fn adopt(
        &mut self,
        state: &std::sync::Arc<std::sync::Mutex<ThreadState>>,
        thread: Value,
    ) {
        let (session_id, app_thread_id) = {
            let state = lock(state);
            (state.session_id.clone(), state.app_thread_id.clone())
        };
        if self.node(&session_id).is_none() {
            self.nodes
                .push(Node::idle(session_id, state.clone(), app_thread_id, thread));
        }
    }

    /// `recoverShells`: what OpenCode still runs for this session is shown again, and what ended
    /// unseen is settled.
    pub(in crate::provider) async fn recover_shells(
        &mut self,
        session: &OcSession,
        session_id: &str,
    ) {
        let version = session.conn().version.clone();
        if !adapter::semver_at_least(&version, (2, 2, 1)) || self.node(session_id).is_none() {
            return;
        }
        let jobs = adapter::semver_at_least(&version, (2, 2, 6));
        let read = self.find_shells(session, session_id, jobs);
        if tokio::time::timeout(INVENTORY_TIMEOUT, read).await.is_err() {
            eprintln!("opencode: finding a thread's shells took too long");
        }
        let sessions = self.sessions_of(session_id);
        let unseen: Vec<String> = self
            .shells
            .iter()
            .filter(|(_, shell)| {
                shell.running && !shell.published && sessions.contains(&shell.owner)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for id in unseen {
            self.emit_shell(&id, "running", None);
        }
        self.sync_ancestors(session_id);
    }

    async fn find_shells(&mut self, session: &OcSession, session_id: &str, jobs: bool) {
        let directory = self.directory_of(session_id);
        let listed = if jobs {
            shell_jobs(session, session_id).await
        } else {
            None
        };
        let by_job = listed.is_some();
        let found = match listed {
            Some(found) => found,
            None => match session
                .conn()
                .get("/api/shell", &location(&directory))
                .await
            {
                Ok(answer) => shells_of(&answer),
                Err(error) => {
                    eprintln!("opencode: could not list shells: {}", error.message());
                    return;
                }
            },
        };
        for (id, command, asking) in found {
            let owner = self
                .node(&asking)
                .map(|node| node.session_id.clone())
                .or_else(|| self.owner_of(&asking))
                .or_else(|| by_job.then(|| session_id.to_owned()));
            let Some(owner) = owner.filter(|owner| self.sessions_of(session_id).contains(owner))
            else {
                continue;
            };
            if self.shell(&id).is_none() {
                self.adopt_shell(session_id, &owner, id, command);
            }
        }
        let sessions = self.sessions_of(session_id);
        let running: Vec<String> = self
            .shells
            .iter()
            .filter(|(_, shell)| shell.running && sessions.contains(&shell.owner))
            .map(|(id, _)| id.clone())
            .collect();
        for id in running {
            self.look_up_shell(session, &id).await;
        }
    }

    fn adopt_shell(&mut self, session_id: &str, owner: &str, id: String, command: String) {
        let idle = self.active_turn(session_id).is_none() && !self.has_background(session_id);
        if idle && let Some(node) = self.node_mut(session_id) {
            node.session_scoped = true;
            node.published_background = None;
        }
        let turn = self.request_turn(owner).map(|(_, turn)| turn);
        let marked = self
            .node(session_id)
            .and_then(|node| node.thread["pendingBackgroundTasks"].as_array())
            .and_then(|tasks| tasks.iter().find(|task| task["taskId"] == id.as_str()))
            .cloned()
            .unwrap_or_default();
        let held = self
            .wake_launching(&self.sessions_of(session_id), &id)
            .map(|(node, wake)| self.nodes[node].wakes[wake].marks.clone())
            .unwrap_or_default();
        self.shells.push((
            id.clone(),
            Shell {
                owner: owner.to_owned(),
                turn,
                tool: ShellTool {
                    name: "shell".to_owned(),
                    input: json!({"command": command}),
                    started_at: now_iso(),
                },
                running: true,
                awaited: marked["awaited"] == true || held.awaited.contains(&id),
                needs_user_action: marked["needsUserAction"] == true
                    || held.needs_user_action.contains(&id),
                stopping: false,
                published: false,
                output: String::new(),
                cursor: 0,
                tool_id: id,
            },
        ));
    }

    async fn look_up_shell(&mut self, session: &OcSession, id: &str) {
        let directory = self
            .shell(id)
            .map(|shell| self.directory_of(&shell.owner))
            .unwrap_or_default();
        let path = format!("/api/shell/{id}");
        let conn = session.conn();
        let query = location(&directory);
        let answer = tokio::time::timeout(INVENTORY_TIMEOUT, conn.get(&path, &query)).await;
        let info = match answer {
            Ok(Ok(answer)) => answer.get("data").cloned().unwrap_or(answer),
            Ok(Err(error)) if error.tag() == Some("ShellNotFoundError") => {
                if let Some(shell) = self.shell_mut(id) {
                    shell.running = false;
                }
                self.emit_shell(id, "interrupted", None);
                self.forget_shell(id);
                return;
            }
            _ => {
                eprintln!("opencode: could not recover a shell");
                self.emit_shell(id, "running", None);
                return;
            }
        };
        let running = info["status"] == "running";
        if let Some(started) = info["time"]["started"].as_i64()
            && let Some(shell) = self.shell_mut(id)
            && shell.turn.is_none()
        {
            shell.tool.started_at = format_iso(started);
        }
        self.read_shell(session, id, !running).await;
        if let Some(shell) = self.shell_mut(id) {
            shell.running = running;
        }
        let exit = info["exit"].as_i64();
        let status = if running {
            "running"
        } else {
            shell_status(info["status"].as_str().unwrap_or("exited"), exit)
        };
        self.emit_shell(id, status, exit);
        if !running {
            self.forget_shell(id);
        }
    }

    fn directory_of(&self, session_id: &str) -> String {
        self.node(session_id)
            .map(|node| lock(&node.state).directory.clone())
            .unwrap_or_default()
    }

    /// A recovered shell no turn launched here: its own item, beside the thread's runs.
    pub(super) fn emit_loose_shell(&mut self, id: &str, status: &str, exit: Option<i64>) {
        let Some(shell) = self.shell(id) else {
            return;
        };
        let Some(node) = self.node(&shell.owner) else {
            return;
        };
        let now = now_iso();
        let run_id = node.thread["lastRunOrdinal"]
            .as_i64()
            .map(|ordinal| ids::run(&node.app_thread_id, ordinal));
        let mut item = json!({
            "id": ids::provider_turn_item(DRIVER, id),
            "threadId": node.app_thread_id,
            "runId": run_id,
            "nodeId": null,
            "providerThreadId": node.thread["id"],
            "providerTurnId": null,
            "nativeItemRef": adapter::native_ref(id, "strong"),
            "parentItemId": null,
            "ordinal": 0,
            "status": status,
            "title": null,
            "startedAt": shell.tool.started_at,
            "completedAt": (status != "running").then_some(&now),
            "updatedAt": now,
            "type": "command_execution",
            "input": shell.tool.command(),
            "output": shell.output,
        });
        if let Some(exit) = exit {
            item["exitCode"] = json!(exit);
        }
        let event = Event::new(&node.app_thread_id, "turn-item.updated", &now, item)
            .driver(Some(DRIVER))
            .instance(Some(&self.instance_id))
            .run(run_id.as_deref());
        self.push(NO_ROOT, vec![event]);
    }

    /// An image tool's success only says its job began, so the tool stays open until the report.
    pub(super) fn launch_images(&mut self, session_id: &str, turn_id: u64) {
        let launches = self
            .turns
            .get_mut(&turn_id)
            .map(|turn| std::mem::take(&mut turn.oc.image_launches))
            .unwrap_or_default();
        for launch in launches {
            let ImageLaunch {
                job_id,
                tool_id,
                tool,
                path,
                model,
                output,
                metadata,
                files,
            } = launch;
            match self.images.iter().find(|(id, _)| *id == job_id) {
                Some((_, job)) if !job.is_running() => continue,
                Some(_) => {}
                None => self.images.push((
                    job_id,
                    ImageJob {
                        owner: session_id.to_owned(),
                        turn: turn_id,
                        tool_id: tool_id.clone(),
                        tool: tool.clone(),
                        path,
                        model,
                        previewed: false,
                        status: "running",
                    },
                )),
            }
            self.sync_ancestors(session_id);
            self.emit_detached(turn_id, |turn| {
                turn.emit_detached(
                    &tool_id,
                    &tool,
                    "running",
                    Some(&output),
                    &files,
                    &metadata,
                    None,
                )
            });
        }
    }

    /// `imageReport`.
    pub(super) async fn image_report(
        &mut self,
        session: &OcSession,
        session_id: &str,
        text: &str,
        metadata: &Value,
    ) {
        let outcome = match metadata["state"].as_str() {
            Some("completed") => "completed",
            Some("error") => "error",
            Some("cancelled") => "cancelled",
            _ => return,
        };
        let job_id = metadata["jobID"].as_str().unwrap_or_default().to_owned();
        let Some((_, job)) = self
            .images
            .iter()
            .find(|(id, job)| *id == job_id && job.owner == session_id)
        else {
            return;
        };
        // A job's record names only the file's stem; its report names the saved file.
        let preview = saved_image(text)
            .filter(|saved| saved.starts_with(&format!("{}.", job.path)))
            .map(str::to_owned);
        let adds_preview = outcome == "completed" && preview.is_some() && job.is_open();
        if !job.is_running() && !adds_preview {
            return;
        }
        let mut files = Vec::new();
        if outcome == "completed"
            && let Some(preview) = preview
        {
            let directory = self.directory_of(session_id);
            let read = read_image(session, &preview, &directory);
            if let Ok(Some(image)) = tokio::time::timeout(INVENTORY_TIMEOUT, read).await {
                files.push(image);
            }
        }
        let Some((_, job)) = self.images.iter_mut().find(|(id, _)| *id == job_id) else {
            return;
        };
        job.status = outcome;
        job.previewed |= !files.is_empty();
        let (turn_id, tool_id, tool) = (job.turn, job.tool_id.clone(), job.tool.clone());
        let status = match outcome {
            "completed" => "completed",
            "error" => "failed",
            _ => "interrupted",
        };
        self.emit_detached(turn_id, |turn| {
            turn.emit_detached(
                &tool_id,
                &tool,
                status,
                Some(text),
                &files,
                &Value::Null,
                None,
            )
        });
        self.sync_ancestors(session_id);
    }

    pub(super) async fn fail_images(&mut self, session: &OcSession, message: &str) {
        let running: Vec<(String, String)> = self
            .images
            .iter()
            .filter(|(_, job)| job.is_running())
            .map(|(id, job)| (id.clone(), job.owner.clone()))
            .collect();
        for (id, owner) in running {
            let metadata = json!({"jobID": id, "state": "error"});
            self.image_report(session, &owner, message, &metadata).await;
        }
    }

    fn sessions_drawing(&self) -> HashSet<String> {
        self.images
            .iter()
            .filter(|(_, job)| job.is_running())
            .map(|(_, job)| job.owner.clone())
            .collect()
    }

    /// `recoverImages`: reports lost with the stream are read from the history, then from the
    /// job list.
    pub(in crate::provider) async fn recover_images(&mut self, session: &OcSession) {
        for owner in self.sessions_drawing() {
            let read = self.look_up_images(session, &owner);
            if tokio::time::timeout(INVENTORY_TIMEOUT, read).await.is_err() {
                eprintln!("opencode: looking up background images took too long");
            }
        }
    }

    async fn look_up_images(&mut self, session: &OcSession, owner: &str) {
        let path = session_path(owner, "/message");
        let mut cursor: Option<String> = None;
        loop {
            let mut query = vec![("limit", "100"), ("type", "synthetic")];
            if let Some(cursor) = &cursor {
                query.push(("cursor", cursor.as_str()));
            }
            let page = match session.conn().get(&path, &query).await {
                Ok(page) => page,
                Err(error) => {
                    eprintln!("opencode: could not look up an image: {}", error.message());
                    return;
                }
            };
            let messages = page["data"].as_array().cloned().unwrap_or_default();
            for message in &messages {
                if message["type"] == "synthetic" && is_image_report(&message["metadata"]) {
                    let text = message["text"].as_str().unwrap_or_default();
                    self.image_report(session, owner, text, &message["metadata"])
                        .await;
                }
            }
            cursor = page["cursor"]["next"].as_str().map(str::to_owned);
            if messages.is_empty() || cursor.is_none() {
                break;
            }
        }
        if !self.sessions_drawing().contains(owner)
            || !adapter::semver_at_least(&session.conn().version, (2, 2, 6))
        {
            return;
        }
        let query = [("sessionID", owner), ("kind", "image")];
        let Ok(jobs) = session.conn().get("/api/experimental/job", &query).await else {
            eprintln!("opencode: could not list image jobs");
            return;
        };
        for job in jobs["data"].as_array().into_iter().flatten() {
            let (Some(id), Some(status), Some(path), Some(model)) = (
                job["id"].as_str(),
                job["status"].as_str(),
                job["path"].as_str(),
                job["model"].as_str(),
            ) else {
                continue;
            };
            if job["kind"] != "image" || job["sessionID"] != owner || status == "running" {
                continue;
            }
            let text = format!("Image generation {status}. Output path: {path} ({model}).");
            self.image_report(
                session,
                owner,
                &text,
                &json!({"jobID": id, "state": status}),
            )
            .await;
        }
    }
}

pub(super) fn is_image_report(metadata: &Value) -> bool {
    metadata["source"] == "experimental_image_generate"
}

/// `Saved image: <path> (<size>).`
fn saved_image(text: &str) -> Option<&str> {
    text.lines().find_map(|line| {
        let rest = &line[line.find("Saved image: ")? + "Saved image: ".len()..];
        let end = rest.rfind(").")?;
        let (path, size) = rest[..end].rsplit_once(" (")?;
        (!path.is_empty() && !size.is_empty()).then_some(path)
    })
}

/// The running shells of a session and its subagents: id, command and session.
async fn shell_jobs(
    session: &OcSession,
    session_id: &str,
) -> Option<Vec<(String, String, String)>> {
    let query = [
        ("sessionID", session_id),
        ("kind", "shell"),
        ("descendants", "true"),
    ];
    let answer = session
        .conn()
        .get("/api/experimental/job", &query)
        .await
        .ok()?;
    // One job that makes no sense fails the whole list, as it does for Node's schema.
    answer["data"]
        .as_array()?
        .iter()
        .map(|job| {
            let known = matches!(
                job["status"].as_str(),
                Some("running" | "completed" | "error" | "cancelled")
            );
            (job["kind"] == "shell" && known).then_some(())?;
            Some((
                job["shellID"].as_str()?.to_owned(),
                job["command"].as_str()?.to_owned(),
                job["sessionID"].as_str()?.to_owned(),
            ))
        })
        .collect()
}

fn shells_of(answer: &Value) -> Vec<(String, String, String)> {
    answer["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|info| {
            Some((
                info["id"].as_str()?.to_owned(),
                info["command"].as_str().unwrap_or_default().to_owned(),
                text_field(&info["metadata"], "sessionID")?,
            ))
        })
        .collect()
}

/// The saved image as a data URL, if it is one the timeline can show.
async fn read_image(session: &OcSession, path: &str, directory: &str) -> Option<Value> {
    let extension = Path::new(path).extension()?.to_str()?.to_lowercase();
    let mime = match extension.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => return None,
    };
    let conn = session.conn();
    let bytes = if conn.external {
        // OpenCode confines a read to the location it names.
        let (root, file) = match Path::new(path).strip_prefix(directory) {
            Ok(file) => (directory.to_owned(), file.to_str()?.to_owned()),
            Err(_) => (
                Path::new(path).parent()?.to_str()?.to_owned(),
                Path::new(path).file_name()?.to_str()?.to_owned(),
            ),
        };
        conn.read_file(&root, &file).await?
    } else {
        if tokio::fs::metadata(path).await.ok()?.len() > MAX_IMAGE_BYTES {
            return None;
        }
        tokio::fs::read(path).await.ok()?
    };
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return None;
    }
    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
    Some(json!({"uri": format!("data:{mime};base64,{data}"), "mime": mime}))
}

#[cfg(test)]
mod tests {
    use super::saved_image;

    #[test]
    fn a_report_names_its_saved_file() {
        assert_eq!(
            saved_image("Done.\nSaved image: /tmp/a (1)/cat.png (1024x1024, 3 KB).\nBye."),
            Some("/tmp/a (1)/cat.png")
        );
        assert_eq!(saved_image("Output path: /tmp/cat (gpt-image)."), None);
    }
}
