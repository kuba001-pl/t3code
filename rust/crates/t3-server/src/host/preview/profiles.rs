//! Browser profiles (`ServerBrowser.profileReporter`): each client reports the profiles in its own
//! settings, and the union outlives them on disk for agents that open a profile later.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use indexmap::IndexMap;
use serde_json::{Value, json};

const DEFAULT: &str = "default";
const INCOGNITO: &str = "incognito";
const DEFAULT_FRAME_RATE: u64 = 30;

#[derive(Clone)]
struct Catalog {
    /// Name by id, without the built-in ones.
    reported: IndexMap<String, String>,
    default: String,
}

struct Known {
    /// Reports by RPC client, the latest last.
    reports: IndexMap<u64, Value>,
    catalog: Option<Catalog>,
    /// Only reports change what is saved, so the order clients leave in cannot shrink it.
    to_save: Option<Catalog>,
    /// The last report outlives its client, so agents can record while none is connected.
    frame_rate: u64,
}

pub struct Profiles {
    directory: PathBuf,
    known: Mutex<Known>,
    /// The saved file's contents; holding it orders the writes.
    saved: tokio::sync::Mutex<String>,
}

fn is_built_in(id: &str) -> bool {
    id == DEFAULT || id == INCOGNITO
}

/// `encodeURIComponent`, with the two names that would leave the profiles folder kept inside it.
pub fn folder_name(profile_id: &str) -> String {
    if profile_id == "." || profile_id == ".." {
        return profile_id.replace('.', "%2E");
    }
    crate::auth::encode_uri_component(profile_id)
}

impl Catalog {
    /// `reports` in order, the latest last; it names the default.
    fn of<'a>(reports: impl Iterator<Item = &'a Value>) -> Option<Self> {
        let mut reported = IndexMap::new();
        let mut latest = None;
        for report in reports {
            for profile in report["profiles"].as_array().into_iter().flatten() {
                let text = |key: &str| profile[key].as_str().unwrap_or_default().to_owned();
                if !is_built_in(&text("id")) {
                    reported.insert(text("id"), text("name"));
                }
            }
            latest = Some(report);
        }
        let default = latest?["defaultProfileId"]
            .as_str()
            .filter(|id| is_built_in(id) || reported.contains_key(*id))
            .unwrap_or(DEFAULT)
            .to_owned();
        Some(Self { reported, default })
    }

    fn saved(&self) -> String {
        // Only the built-in incognito profile is ephemeral.
        let profiles: Vec<Value> = self
            .reported
            .iter()
            .map(|(id, name)| json!({"id": id, "name": name, "kind": "persistent"}))
            .collect();
        json!({"profiles": profiles, "defaultProfileId": self.default}).to_string()
    }
}

impl Profiles {
    pub fn new(state_dir: &std::path::Path) -> Self {
        let directory = state_dir.join("server-browser");
        let path = directory.join("reported-profiles.json");
        let saved = std::fs::read_to_string(&path).unwrap_or_else(|error| {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("failed to read saved browser profiles: {error}");
            }
            String::new()
        });
        let catalog = if saved.is_empty() {
            None
        } else {
            let decoded = serde_json::from_str(&saved)
                .map_err(|error| error.to_string())
                .and_then(|saved| super::decode::saved_profiles(&saved));
            match decoded {
                Ok(saved) => Catalog::of(std::iter::once(&saved)),
                Err(error) => {
                    eprintln!("ignoring invalid saved browser profiles: {error}");
                    None
                }
            }
        };
        Self {
            directory,
            known: Mutex::new(Known {
                reports: IndexMap::new(),
                to_save: catalog.clone(),
                catalog,
                frame_rate: DEFAULT_FRAME_RATE,
            }),
            saved: tokio::sync::Mutex::new(saved),
        }
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().expect("profile reports")
    }

    pub async fn report(&self, client: u64, input: Value) {
        {
            let mut known = self.known();
            if let Some(frame_rate) = input["recordingFrameRate"].as_u64() {
                known.frame_rate = frame_rate;
            }
            known.reports.shift_remove(&client);
            known.reports.insert(client, input);
            known.catalog = Catalog::of(known.reports.values());
            known.to_save = known.catalog.clone();
        }
        let mut saved = self.saved.lock().await;
        let contents = self.known().to_save.as_ref().map(Catalog::saved);
        let Some(contents) = contents.filter(|contents| *contents != *saved) else {
            return;
        };
        let path = self.directory.join("reported-profiles.json");
        let written = std::fs::create_dir_all(&self.directory)
            .and_then(|()| crate::ownership::write_atomically(&path, contents.as_bytes()));
        match written {
            Ok(()) => *saved = contents,
            Err(error) => eprintln!("failed to save reported browser profiles: {error}"),
        }
    }

    /// A client left. The last catalog stays usable once all have.
    pub fn disconnect(&self, client: u64) {
        let mut known = self.known();
        known.reports.shift_remove(&client);
        if let Some(catalog) = Catalog::of(known.reports.values()) {
            known.catalog = Some(catalog);
        }
    }

    pub fn recording_frame_rate(&self) -> u64 {
        self.known().frame_rate
    }

    fn all(&self) -> Vec<(String, String)> {
        let mut all = vec![
            (DEFAULT.to_owned(), "Default".to_owned()),
            (INCOGNITO.to_owned(), "Incognito".to_owned()),
        ];
        if let Some(catalog) = &self.known().catalog {
            let reported = &catalog.reported;
            all.extend(reported.iter().map(|(id, name)| (id.clone(), name.clone())));
        }
        all
    }

    /// The profiles as a tab's status names them.
    pub fn status(&self) -> Value {
        let profiles: Vec<Value> = self
            .all()
            .into_iter()
            .map(|(id, name)| {
                if id == INCOGNITO {
                    json!({"id": id, "name": name, "incognito": true})
                } else {
                    json!({"id": id, "name": name})
                }
            })
            .collect();
        let mut status = json!({"profiles": profiles});
        if let Some(catalog) = &self.known().catalog {
            status["defaultProfileId"] = json!(catalog.default);
        }
        status
    }

    /// The profile a tab opens with: the one asked for by id or name, or the clients' default.
    pub fn resolve(&self, requested: Option<&str>) -> Result<Option<String>, String> {
        let Some(requested) = requested else {
            let known = self.known();
            return Ok(known
                .catalog
                .as_ref()
                .map(|catalog| catalog.default.clone()));
        };
        let all = self.all();
        let wanted = requested.to_lowercase();
        let found = all
            .iter()
            .find(|(id, _)| id == requested)
            .or_else(|| all.iter().find(|(_, name)| name.to_lowercase() == wanted));
        if let Some((id, _)) = found {
            return Ok(Some(id.clone()));
        }
        let names: Vec<String> = all
            .iter()
            .map(|(id, name)| format!("{name} (id {id})"))
            .collect();
        Err(format!(
            "No browser profile is named \"{requested}\". Use one of: {}.",
            names.join(", ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_catalog_is_what_connected_clients_report_and_survives_a_restart() {
        let home = tempfile::tempdir().unwrap();
        let profiles = Profiles::new(home.path());
        assert_eq!(profiles.resolve(None), Ok(None));
        let report = |id: &str| {
            json!({
                "profiles": [{"id": id, "name": format!("{id} name"), "kind": "incognito"}],
                "defaultProfileId": id,
            })
        };
        profiles.report(1, report("one")).await;
        profiles.report(2, report("two")).await;
        assert_eq!(profiles.resolve(Some("ONE name")), Ok(Some("one".into())));
        profiles.disconnect(1);
        assert_eq!(
            profiles.resolve(Some("one")).unwrap_err(),
            "No browser profile is named \"one\". Use one of: Default (id default), Incognito (id \
             incognito), two name (id two)."
        );
        profiles.disconnect(2);
        assert_eq!(profiles.resolve(None), Ok(Some("two".into())));

        let restarted = Profiles::new(home.path());
        assert_eq!(restarted.resolve(Some("one")), Ok(Some("one".into())));
        assert_eq!(restarted.resolve(None), Ok(Some("two".into())));
    }
}
