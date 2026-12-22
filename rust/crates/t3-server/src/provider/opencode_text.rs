//! OpenCode text generation (`packages/provider-opencode/src/server/textGeneration.ts` for 1.x,
//! `v2/textGeneration.ts` for 2.x): a temporary session answers one prompt and is removed.

use std::path::Path;
use std::time::Duration;

use reqwest::Method;
use serde_json::{Value, json};

use super::opencode_server::{self, Conn, Launch, with_nulls};
use super::opencode1::{read_catalog_model, selection_option};
use super::opencode1_server::{self, Client, parse_model};
use super::text_generation::TextRequest;

const GENERATION_TIMEOUT: Duration = Duration::from_secs(180);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const ABORT_TIMEOUT: Duration = Duration::from_secs(10);

const BAD_MODEL: &str = "OpenCode model selection must use the 'provider/model' format.";
const TIMED_OUT: &str = "OpenCode did not finish generating in time.";
const EMPTY: &str = "OpenCode returned empty output.";
const NO_TEXT: &str = "OpenCode could not generate the text.";
const STOPPED: &str = "OpenCode stopped the generation.";
const REJECTED: &str = "The model provider rejected the credentials. Check the provider's sign-in or API key in OpenCode.";
const LIMITED: &str = "The model provider's usage or rate limit was reached. Try again later.";
const GENERATION_FAILED: &str = "OpenCode text generation failed.";

/// The model's raw reply.
pub(super) async fn generate(
    instance_id: &str,
    launch: &Launch,
    selection: &Value,
    request: &TextRequest,
    attachments: &Path,
) -> Result<String, String> {
    let images: Vec<Value> = request.images().cloned().collect();
    // An unreadable version is taken for 1.x, whose own start reports what is wrong.
    if opencode1_server::runs_v2(instance_id, launch)
        .await
        .unwrap_or(false)
    {
        return opencode_server::with_conn(instance_id, launch, |conn| async move {
            let files = super::opencode::prompt_files(&conn, &images, attachments);
            generate_v2(&conn, selection, request, files).await
        })
        .await
        .map_err(|error| {
            eprintln!("opencode: text generation could not reach the server: {error}");
            GENERATION_FAILED.to_owned()
        })?;
    }
    if parse_model(selection["model"].as_str().unwrap_or_default()).is_none() {
        return Err(BAD_MODEL.to_owned());
    }
    let deadline = tokio::time::Instant::now() + GENERATION_TIMEOUT;
    let run = opencode1_server::with_client(
        instance_id,
        launch,
        &request.cwd,
        |client, version| async move {
            let files = opencode1_server::file_parts(attachments, &images);
            generate_v1(&client, &version, selection, request, files, deadline).await
        },
    );
    tokio::time::timeout_at(deadline + ABORT_TIMEOUT + CLEANUP_TIMEOUT, run)
        .await
        .map_err(|_| TIMED_OUT.to_owned())??
}

async fn generate_v1(
    client: &Client,
    version: &str,
    selection: &Value,
    request: &TextRequest,
    files: Vec<Value>,
    deadline: tokio::time::Instant,
) -> Result<String, String> {
    if let Some(broken) = super::status_opencode::broken_version(version) {
        return Err(broken);
    }
    // OpenCode Zen refuses free-model requests that carry no tools, so read stays.
    let body = json!({
        "title": format!("T3 Code {}", request.operation),
        "permission": [
            {"permission": "*", "pattern": "*", "action": "deny"},
            {"permission": "read", "pattern": "*", "action": "allow"},
        ],
    });
    let created = tokio::time::timeout_at(deadline, client.post("/session", &body))
        .await
        .map_err(|_| TIMED_OUT.to_owned())?
        .map_err(|error| {
            eprintln!("opencode: session.create failed for text generation: {error}");
            "OpenCode session.create request failed.".to_owned()
        })?;
    let Some(session_id) = created["id"].as_str() else {
        return Err("OpenCode session.create returned no session payload.".to_owned());
    };
    let path = format!("/session/{session_id}");
    let prompt = prompt_v1(client, &path, selection, request, files);
    let result = match tokio::time::timeout_at(deadline, prompt).await {
        Ok(result) => result,
        Err(_) => {
            // Dropping the request does not stop work in a shared or external server.
            let stop = format!("{path}/abort");
            let abort = client.call(Method::POST, &stop, None);
            let _ = tokio::time::timeout(ABORT_TIMEOUT, abort).await;
            Err(TIMED_OUT.to_owned())
        }
    };
    let removed = client.call(Method::DELETE, &path, None);
    if !matches!(
        tokio::time::timeout(CLEANUP_TIMEOUT, removed).await,
        Ok(Ok(_))
    ) {
        eprintln!("opencode: could not remove a text generation session");
    }
    result
}

async fn prompt_v1(
    client: &Client,
    session: &str,
    selection: &Value,
    request: &TextRequest,
    files: Vec<Value>,
) -> Result<String, String> {
    let slug = selection["model"].as_str().unwrap_or_default();
    let (provider, model) = parse_model(slug).ok_or(BAD_MODEL)?;
    let mut variant = chosen_variant(selection);
    if let Some(chosen) = variant
        && let Some(Some(listed)) = read_catalog_model(client, provider, model).await
        && !listed.variants.contains(chosen)
    {
        variant = None;
    }
    let mut body = json!({"model": {"providerID": provider, "modelID": model}});
    if let Some(agent) = selection_option(selection, "agent") {
        body["agent"] = json!(agent);
    }
    if let Some(variant) = variant {
        body["variant"] = json!(variant);
    }
    let mut parts = vec![json!({"type": "text", "text": request.prompt})];
    parts.extend(files);
    body["parts"] = json!(parts);
    let reply = client
        .post(&format!("{session}/message"), &body)
        .await
        .map_err(|error| {
            eprintln!("opencode: session.prompt failed for text generation: {error}");
            "OpenCode session.prompt request failed.".to_owned()
        })?;
    if let Some(detail) = prompt_failure(&reply["info"]["error"]) {
        return Err(detail);
    }
    let text: String = reply["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|part| part["type"] == "text")
        .filter_map(|part| part["text"].as_str())
        .collect();
    let text = text.trim();
    if text.is_empty() {
        return Err(EMPTY.to_owned());
    }
    Ok(text.to_owned())
}

fn chosen_variant(selection: &Value) -> Option<&str> {
    selection_option(selection, "variant").filter(|variant| *variant != "t3:default")
}

/// `getOpenCodePromptFailure` and `openCodePromptResponseErrorDetail`.
fn prompt_failure(error: &Value) -> Option<String> {
    let text = |value: &Value| value.as_str().is_some_and(|text| !text.trim().is_empty());
    let status = error["data"]["statusCode"].as_i64();
    if !text(&error["name"]) && status.is_none() && !text(&error["data"]["message"]) {
        return None;
    }
    let name = error["name"].as_str().unwrap_or_default().trim();
    Some(match (name, status) {
        ("ProviderAuthError", _) | (_, Some(401 | 403)) => REJECTED.to_owned(),
        (_, Some(429)) => LIMITED.to_owned(),
        ("ContextOverflowError", _) => {
            "The prompt is too long for the selected model's context window.".to_owned()
        }
        ("MessageAbortedError", _) => STOPPED.to_owned(),
        (_, Some(status)) => format!("The model provider failed the request (HTTP {status})."),
        _ => NO_TEXT.to_owned(),
    })
}

async fn generate_v2(
    conn: &Conn,
    selection: &Value,
    request: &TextRequest,
    files: Vec<Value>,
) -> Result<String, String> {
    let slug = selection["model"].as_str().unwrap_or_default();
    let (provider, model) = parse_model(slug).ok_or(BAD_MODEL)?;
    let failed = |error: opencode_server::HttpError| {
        eprintln!("opencode: text generation failed: {}", error.message());
        GENERATION_FAILED.to_owned()
    };
    // The reply arrives on the stream, which replays nothing.
    let mut events = conn.subscribe().await.map_err(failed)?;
    let mut model = json!({"providerID": provider, "id": model});
    if let Some(variant) = chosen_variant(selection) {
        model["variant"] = json!(variant);
    }
    // Free models refuse denied read and shell permissions; requests are rejected as they come.
    let body = json!({
        "title": format!("T3 Code {}", request.operation),
        "location": {"directory": request.cwd},
        "model": model,
        "permissions": [{"action": "*", "resource": "*", "effect": "ask"}],
    });
    let body = with_nulls(body, &["agent", "id", "metadata", "parentID"]);
    let deadline = tokio::time::Instant::now() + GENERATION_TIMEOUT;
    let created = tokio::time::timeout_at(deadline, conn.post("/api/session", &body))
        .await
        .map_err(|_| TIMED_OUT.to_owned())?
        .map_err(failed)?;
    let created = created.get("data").unwrap_or(&created);
    let session_id = created["id"].as_str().unwrap_or_default();
    let path = format!("/api/session/{session_id}");
    let run = async {
        let mut prompt = json!({"text": request.prompt});
        if !files.is_empty() {
            prompt["files"] = json!(files);
        }
        let prompt = with_nulls(prompt, &["delivery", "id", "resume"]);
        conn.post(&format!("{path}/prompt"), &prompt)
            .await
            .map_err(failed)?;
        reply_v2(conn, &path, session_id, &mut events).await
    };
    let result = match tokio::time::timeout_at(deadline, run).await {
        Ok(result) => result,
        Err(_) => {
            let stop = format!("{path}/interrupt");
            let interrupt = conn.call(Method::POST, &stop, &[], None);
            let _ = tokio::time::timeout(CLEANUP_TIMEOUT, interrupt).await;
            Err(TIMED_OUT.to_owned())
        }
    };
    let removed = conn.call(Method::DELETE, &path, &[], None);
    if !matches!(
        tokio::time::timeout(CLEANUP_TIMEOUT, removed).await,
        Ok(Ok(_))
    ) {
        eprintln!("opencode: could not remove a text generation session");
    }
    result
}

async fn reply_v2(
    conn: &Conn,
    session: &str,
    session_id: &str,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<Value>,
) -> Result<String, String> {
    let mut texts: Vec<(String, String)> = Vec::new();
    while let Some(event) = events.recv().await {
        let data = &event["data"];
        if data["sessionID"] != session_id {
            continue;
        }
        match event["type"].as_str().unwrap_or_default() {
            "session.text.ended" => {
                let key = format!("{}:{}", data["assistantMessageID"], data["ordinal"]);
                let text = data["text"].as_str().unwrap_or_default().to_owned();
                match texts.iter_mut().find(|(known, _)| *known == key) {
                    Some(entry) => entry.1 = text,
                    None => texts.push((key, text)),
                }
            }
            "permission.asked" => {
                let id = data["id"].as_str().unwrap_or_default();
                let answer = json!({"decision": "reject",
                    "message": "Tools are not available while generating text."});
                let path = format!("{session}/permission/{id}/reply");
                if conn.post(&path, &answer).await.is_err() {
                    eprintln!("opencode: could not reject a tool during text generation");
                }
            }
            "session.execution.succeeded" => {
                let texts: Vec<&str> = texts.iter().map(|(_, text)| text.as_str()).collect();
                let text = texts.join("\n").trim().to_owned();
                return if text.is_empty() {
                    Err(EMPTY.to_owned())
                } else {
                    Ok(text)
                };
            }
            "session.execution.failed" => return Err(execution_failure(&data["error"])),
            "session.execution.interrupted" => return Err(STOPPED.to_owned()),
            _ => {}
        }
    }
    Err("The OpenCode event stream was lost.".to_owned())
}

/// `failedExecutionDetail`.
fn execution_failure(error: &Value) -> String {
    let kind = error["type"].as_str().unwrap_or_default();
    match (kind, error["status"].as_i64()) {
        ("provider.free-limit", _) => "OpenCode's free usage limit was reached. Connect a provider in OpenCode or switch models.".to_owned(),
        ("provider.auth" | "provider.go-access", _) | (_, Some(401 | 403)) => REJECTED.to_owned(),
        (
            "provider.rate-limit"
            | "provider.go-limit"
            | "provider.chatgpt-limit"
            | "provider.chatgpt-workspace-limit"
            | "provider.budget-limit"
            | "provider.model-budget-limit",
            _,
        )
        | (_, Some(429)) => LIMITED.to_owned(),
        ("provider.no-route", _) => {
            "The selected model is not available. Choose another model.".to_owned()
        }
        ("aborted", _) => STOPPED.to_owned(),
        (_, Some(status)) => format!("The model provider failed the request (HTTP {status})."),
        _ => NO_TEXT.to_owned(),
    }
}
