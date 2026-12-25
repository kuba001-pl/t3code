//! Settings values: the server's document (from the config stream) unified with this device's
//! client settings (`ClientSettingsSchema`, saved in the app's config dir like the web saves them
//! in local storage), each over the contract defaults (`DEFAULT_CLIENT_SETTINGS`,
//! `DEFAULT_SERVER_SETTINGS`, extracted from `packages/contracts` into `assets/settings`).

use std::sync::LazyLock;

use gpui_kit::{App, Global};
use serde_json::{Map, Value};

static DEFAULTS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../../assets/settings/defaults.json")).unwrap_or_default()
});

/// Device preferences the web keeps in their own local-storage keys rather than in
/// `ClientSettings` (`useHiddenNavigationEntries`, `useResizeImageAttachments`, ...).
static LOCAL: LazyLock<Value> = LazyLock::new(|| {
    serde_json::json!({
        "hiddenNavigationEntries": [],
        "resizeImageAttachments": true,
        "lastEnabledProjectGroupingMode": "repository",
        "theme": "system",
        "themeHalves": {},
        "typographyAdvanced": false,
        // `chat_thread_sidebar_width`: the dragged sidebar width, unset until a drag.
        "threadSidebarWidth": null,
    })
});

pub fn client_default(key: &str) -> Option<&'static Value> {
    DEFAULTS["client"].get(key).or_else(|| LOCAL.get(key))
}

pub fn server_default(key: &str) -> Option<&'static Value> {
    DEFAULTS["server"].get(key)
}

/// Whether a key belongs to this device (`ClientSettings`) rather than the server.
pub fn is_client_key(key: &str) -> bool {
    client_default(key).is_some() && key != "favorites" && key != "providerModelPreferences"
}

/// `DEFAULT_UNIFIED_SETTINGS[key]`.
pub fn default_of(key: &str) -> Value {
    if is_client_key(key) {
        client_default(key).cloned().unwrap_or(Value::Null)
    } else {
        server_default(key).cloned().unwrap_or(Value::Null)
    }
}

/// This device's settings, every key present.
pub struct ClientSettings {
    pub values: Map<String, Value>,
}

impl Global for ClientSettings {}

fn path() -> Option<std::path::PathBuf> {
    crate::credentials::config_dir().map(|dir| dir.join("client-settings.json"))
}

impl ClientSettings {
    fn load() -> Self {
        let mut values = DEFAULTS["client"].as_object().cloned().unwrap_or_default();
        if let Some(local) = LOCAL.as_object() {
            values.extend(local.clone());
        }
        if let Some(saved) = path()
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str::<Map<String, Value>>(&text).ok())
        {
            for (key, value) in saved {
                values.insert(key, value);
            }
        }
        Self { values }
    }

    fn save(&self) {
        let Some(path) = path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Only what differs from the defaults, so a later default change reaches this device.
        let changed: Map<String, Value> = self
            .values
            .iter()
            .filter(|(key, value)| client_default(key) != Some(value))
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let temp = path.with_extension("json.tmp");
        if let Ok(text) = serde_json::to_string_pretty(&changed)
            && std::fs::write(&temp, text).is_ok()
        {
            let _ = std::fs::rename(&temp, &path);
        }
    }
}

pub fn client(cx: &mut App) -> &ClientSettings {
    if cx.try_global::<ClientSettings>().is_none() {
        cx.set_global(ClientSettings::load());
    }
    cx.global::<ClientSettings>()
}

/// The same for renderers, once the settings are loaded.
pub fn client_read(key: &str, cx: &App) -> Value {
    let settings = cx.try_global::<ClientSettings>();
    settings
        .and_then(|settings| settings.values.get(key))
        .or_else(|| client_default(key))
        .cloned()
        .unwrap_or(Value::Null)
}

pub fn client_value(key: &str, cx: &mut App) -> Value {
    client(cx).values.get(key).cloned().unwrap_or(Value::Null)
}

/// [`client_value`] where the app is only lent: null until something has read the store, which
/// the first window does.
pub fn held_value(key: &str, cx: &App) -> Value {
    let settings = cx.try_global::<ClientSettings>();
    let value = settings.and_then(|settings| settings.values.get(key));
    value.cloned().unwrap_or(Value::Null)
}

pub fn set_client(entries: Vec<(String, Value)>, cx: &mut App) {
    client(cx);
    let settings = cx.global_mut::<ClientSettings>();
    for (key, value) in entries {
        settings.values.insert(key, value);
    }
    settings.save();
    crate::prefs::apply(cx);
}
