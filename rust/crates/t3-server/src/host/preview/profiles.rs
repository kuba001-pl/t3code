//! Browser profiles (`ServerBrowser.profileReporter`, `clearProfile`): each client reports the
//! profiles in its own settings, and the union outlives them on disk.

use std::path::PathBuf;
use std::sync::Mutex;

use indexmap::IndexMap;
use serde_json::{Value, json};

const DEFAULT: &str = "default";
const INCOGNITO: &str = "incognito";

pub struct Profiles {
    directory: PathBuf,
    /// Reports by RPC client, the latest last.
    reports: Mutex<IndexMap<u64, Value>>,
    /// The saved file's contents; holding it orders the writes.
    saved: tokio::sync::Mutex<String>,
}

fn is_built_in(id: &str) -> bool {
    id == DEFAULT || id == INCOGNITO
}

/// `encodeURIComponent`, with the two names that would leave the profiles folder kept inside it.
fn folder_name(profile_id: &str) -> String {
    if profile_id == "." || profile_id == ".." {
        return profile_id.replace('.', "%2E");
    }
    crate::auth::encode_uri_component(profile_id)
}

impl Profiles {
    pub fn new(state_dir: &std::path::Path) -> Self {
        let directory = state_dir.join("server-browser");
        let saved =
            std::fs::read_to_string(directory.join("reported-profiles.json")).unwrap_or_default();
        Self {
            directory,
            reports: Mutex::default(),
            saved: tokio::sync::Mutex::new(saved),
        }
    }

    /// The reported catalog without the built-in profiles, as it is saved.
    fn catalog(&self) -> Value {
        let reports = self.reports.lock().expect("profile reports");
        let mut by_id: IndexMap<&str, Value> = IndexMap::new();
        for report in reports.values() {
            for profile in report["profiles"].as_array().into_iter().flatten() {
                let id = profile["id"].as_str().unwrap_or_default();
                if !is_built_in(id) {
                    // Only the built-in incognito profile is ephemeral.
                    by_id.insert(
                        id,
                        json!({"id": id, "name": profile["name"], "kind": "persistent"}),
                    );
                }
            }
        }
        let chosen = reports
            .last()
            .and_then(|(_, report)| report["defaultProfileId"].as_str())
            .filter(|id| is_built_in(id) || by_id.contains_key(id))
            .unwrap_or(DEFAULT)
            .to_owned();
        json!({
            "profiles": by_id.into_values().collect::<Vec<_>>(),
            "defaultProfileId": chosen,
        })
    }

    pub async fn report(&self, client: u64, input: Value) {
        {
            let mut reports = self.reports.lock().expect("profile reports");
            reports.shift_remove(&client);
            reports.insert(client, input);
        }
        let mut saved = self.saved.lock().await;
        let contents = self.catalog().to_string();
        if contents == *saved {
            return;
        }
        let path = self.directory.join("reported-profiles.json");
        let written = std::fs::create_dir_all(&self.directory)
            .and_then(|()| crate::ownership::write_atomically(&path, contents.as_bytes()));
        match written {
            Ok(()) => *saved = contents,
            Err(error) => eprintln!("failed to save reported browser profiles: {error}"),
        }
    }

    /// A client left. What was saved stays, for agents that open a profile without one connected.
    pub fn disconnect(&self, client: u64) {
        self.reports
            .lock()
            .expect("profile reports")
            .shift_remove(&client);
    }

    pub async fn clear(&self, profile_id: &str) -> Result<(), Value> {
        if profile_id == INCOGNITO {
            return Ok(());
        }
        let folder = self
            .directory
            .join("profiles")
            .join(folder_name(profile_id));
        let removed = match tokio::fs::symlink_metadata(&folder).await {
            Ok(entry) if entry.is_dir() => tokio::fs::remove_dir_all(&folder).await,
            Ok(_) => tokio::fs::remove_file(&folder).await,
            Err(error) => Err(error),
        };
        match removed {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(json!({
                "_tag": "PreviewClearProfileError",
                "profileId": profile_id,
                "cause": crate::workspace::wire::io_defect(&error, "rm", &folder.to_string_lossy()),
            })),
            _ => Ok(()),
        }
    }
}
