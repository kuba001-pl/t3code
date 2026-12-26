//! Migration 55: projects of before enter the event log as they are, from which their table can be
//! made again. (Its other step in code moved events of a table that the migration itself creates.)

use rusqlite::{Connection, params};
use serde_json::{Value, json};

use super::failed;
use crate::host::usage::js_json;

const INSERT: &str = "INSERT INTO orchestration_events (event_id, aggregate_kind, stream_id,
       stream_version, event_type, occurred_at, causation_event_id, actor_kind, payload_json,
       metadata_json, application_event_version)
     VALUES (?1, 'project', ?2,
       COALESCE((SELECT MAX(stream_version) + 1 FROM orchestration_events
         WHERE aggregate_kind = 'project' AND stream_id = ?2), 0),
       ?3, ?4, ?5, 'server', ?6, '{\"applicationEventVersion\":2,\"migration\":39}', 2)";

struct Project {
    id: String,
    title: String,
    root: String,
    model: Option<String>,
    scripts: String,
    created_at: String,
    updated_at: String,
    deleted_at: Option<String>,
}

pub(super) fn record(connection: &Connection) -> rusqlite::Result<()> {
    let projects: Vec<Project> = connection
        .prepare(
            "SELECT project_id, title, workspace_root, default_model_selection_json, scripts_json,
               created_at, updated_at, deleted_at
             FROM projection_projects ORDER BY created_at ASC, project_id ASC",
        )?
        .query_map([], |row| {
            Ok(Project {
                id: row.get(0)?,
                title: row.get(1)?,
                root: row.get(2)?,
                model: row.get(3)?,
                scripts: row.get(4)?,
                created_at: row.get(5)?,
                updated_at: row.get(6)?,
                deleted_at: row.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let parsed = |json: &str| -> rusqlite::Result<Value> {
        serde_json::from_str(json).map_err(|error| failed(error.to_string()))
    };
    for project in projects {
        let created = format!("migration:39:project:{}:baseline", project.id);
        let payload = json!({
            "projectId": project.id,
            "title": project.title,
            "workspaceRoot": project.root,
            "defaultModelSelection": project.model.as_deref().map(parsed).transpose()?,
            "scripts": parsed(&project.scripts)?,
            "createdAt": project.created_at,
            "updatedAt": project.updated_at,
        });
        connection.execute(
            INSERT,
            params![
                created,
                project.id,
                "project.created",
                project.updated_at,
                None::<String>,
                js_json(&payload)
            ],
        )?;
        let Some(deleted_at) = project.deleted_at else {
            continue;
        };
        let payload = json!({ "projectId": project.id, "deletedAt": deleted_at });
        connection.execute(
            INSERT,
            params![
                format!("migration:39:project:{}:deleted", project.id),
                project.id,
                "project.deleted",
                deleted_at,
                created,
                js_json(&payload)
            ],
        )?;
    }
    Ok(())
}
