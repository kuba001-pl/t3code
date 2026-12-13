//! Single pull request reads (`PullRequestService.preview`, `summary`, `detail`, ...).

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

const PREVIEW_SEED_LIMIT: usize = 64;

fn previews() -> &'static Mutex<HashMap<String, Value>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// `refCacheKey` for a listed row.
pub fn ref_key(project_id: &str, host: Option<&str>, repository: &str, number: u64) -> String {
    json!([
        project_id,
        host.map(str::to_lowercase),
        repository.trim().to_lowercase(),
        number
    ])
    .to_string()
}

/// `previewFields`: the hover card a listed row already answers.
fn preview_fields(entry: &Value) -> Value {
    let mut preview = serde_json::Map::new();
    for key in [
        "stack",
        "provider",
        "host",
        "projectId",
        "projectTitle",
        "repository",
        "number",
        "title",
        "url",
        "author",
        "headBranch",
        "baseBranch",
        "state",
        "isDraft",
        "mergeability",
        "rebaseRequired",
        "additions",
        "deletions",
        "createdAt",
        "updatedAt",
        "observedAt",
        "checksState",
        "visibility",
        "viewerReviewRequested",
        "labels",
        "reviewDecision",
    ] {
        if let Some(value) = entry.get(key) {
            preview.insert(key.to_owned(), value.clone());
        }
    }
    Value::Object(preview)
}

/// Seeds hover-card previews from a listing, keeping entries already held.
pub fn seed_previews(entries: &[Value]) {
    let mut cache = previews().lock().expect("previews");
    for entry in entries.iter().take(PREVIEW_SEED_LIMIT).rev() {
        let key = ref_key(
            entry["projectId"].as_str().unwrap_or_default(),
            entry["host"].as_str(),
            entry["repository"].as_str().unwrap_or_default(),
            entry["number"].as_u64().unwrap_or_default(),
        );
        cache.entry(key).or_insert_with(|| preview_fields(entry));
    }
}

pub fn held_preview(key: &str) -> Option<Value> {
    previews().lock().expect("previews").get(key).cloned()
}

pub fn forget_previews() {
    previews().lock().expect("previews").clear();
}
