//! Where recordings may go (`voiceConsent.ts`). Microphone audio leaves this device only for the
//! destination someone chose here. Kept apart from the settings, which other code saves whole.

use std::path::PathBuf;

use gpui_kit::{App, Global};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `VoiceTranscriptionDestination`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum Destination {
    Environment {
        environment_id: String,
    },
    Cloud {
        environment_id: String,
        provider: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
}

impl Destination {
    pub fn environment_id(&self) -> &str {
        match self {
            Self::Environment { environment_id } | Self::Cloud { environment_id, .. } => {
                environment_id
            }
        }
    }
}

/// One act of consent: choosing the same destination again is another one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Grant {
    pub id: String,
    pub destination: Destination,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Choice {
    /// Nobody has chosen yet, so the first press may.
    #[default]
    Unset,
    Off,
    Granted(Grant),
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Saved {
    audio: Choice,
    /// The consent to have transcripts cleaned up by a model, by its id.
    cleanup: Option<String>,
}

#[derive(Default)]
pub struct Consent {
    saved: Saved,
    /// Chosen, but its key is not saved yet: until then the earlier choice counts.
    pending: Option<Grant>,
}

impl Global for Consent {}

fn path() -> Option<PathBuf> {
    crate::credentials::config_dir().map(|dir| dir.join("voice-consent.json"))
}

pub fn load(cx: &mut App) {
    let saved = path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    cx.set_global(Consent {
        saved,
        pending: None,
    });
}

fn grant(destination: Destination) -> Grant {
    Grant {
        id: uuid::Uuid::new_v4().to_string(),
        destination,
    }
}

fn change(cx: &mut App, change: impl FnOnce(&mut Consent)) {
    let consent = cx.default_global::<Consent>();
    change(consent);
    if let Some(path) = path()
        && let Ok(bytes) = serde_json::to_vec_pretty(&consent.saved)
        && let Err(error) = crate::credentials::write_private(&path, &bytes)
    {
        eprintln!("voice: could not save the consent: {error}");
    }
}

pub fn audio(cx: &App) -> Choice {
    let consent = cx.try_global::<Consent>();
    consent.map_or(Choice::Unset, |consent| consent.saved.audio.clone())
}

/// `chooseAudioDestination`; `None` turns voice input off.
pub fn choose(destination: Option<Destination>, cx: &mut App) {
    change(cx, |consent| {
        consent.pending = None;
        consent.saved.audio = destination.map_or(Choice::Off, |to| Choice::Granted(grant(to)));
    });
}

/// `pendingCloudAudioChoice`: takes effect with [`confirm`], unless something else is chosen first.
pub fn propose(destination: Destination, cx: &mut App) -> String {
    let grant = grant(destination);
    let id = grant.id.clone();
    cx.default_global::<Consent>().pending = Some(grant);
    id
}

pub fn confirm(id: &str, cx: &mut App) {
    let consent = cx.default_global::<Consent>();
    if let Some(grant) = consent.pending.take_if(|grant| grant.id == id) {
        change(cx, |consent| consent.saved.audio = Choice::Granted(grant));
    }
}

pub fn cleanup(cx: &App) -> Option<String> {
    cx.try_global::<Consent>()?.saved.cleanup.clone()
}

pub fn choose_cleanup(enabled: bool, cx: &mut App) {
    change(cx, |consent| {
        consent.saved.cleanup = enabled.then(|| uuid::Uuid::new_v4().to_string());
    });
}

/// The microphones by preference (`microphoneOrder.ts`), as `voiceMicrophones` keeps them: a list
/// of `{kind: "default"}` and `{kind: "device", deviceId, label}`.
pub mod order {
    use super::Value;
    use serde_json::json;

    pub fn key(entry: &Value) -> &str {
        match entry["deviceId"].as_str() {
            Some(id) if entry["kind"] == "device" => id,
            _ => "",
        }
    }

    pub fn is_default(entry: &Value) -> bool {
        key(entry).is_empty()
    }

    /// The saved order with exactly one System default; an empty one starts from the older
    /// single choice.
    pub fn of(saved: &Value, legacy: &Value) -> Vec<Value> {
        let system = json!({"kind": "default"});
        let mut order: Vec<Value> = Vec::new();
        for entry in saved.as_array().into_iter().flatten() {
            if order.iter().all(|held| key(held) != key(entry)) {
                order.push(entry.clone());
            }
        }
        if order.is_empty()
            && let Some(id) = legacy.as_str().filter(|id| !id.is_empty())
        {
            order.push(json!({"kind": "device", "deviceId": id, "label": ""}));
        }
        if !order.iter().any(is_default) {
            order.push(system);
        }
        order
    }

    /// Microphones seen for the first time go right below System default, and names are kept
    /// current.
    pub fn remember(order: &[Value], devices: &[Value]) -> Vec<Value> {
        let mut next = order.to_vec();
        let mut at = order.iter().position(is_default).map_or(0, |at| at + 1);
        for device in devices {
            let id = device["deviceId"].as_str().unwrap_or_default();
            if id.is_empty() || device["label"].as_str().is_none_or(str::is_empty) {
                continue;
            }
            let entry = json!({"kind": "device", "deviceId": id, "label": device["label"]});
            if let Some(held) = next.iter_mut().find(|held| key(held) == id) {
                *held = entry;
            } else {
                next.insert(at, entry);
                at += 1;
            }
        }
        next
    }

    /// The first one that is connected; System default always is.
    pub fn preferred<'a>(order: &'a [Value], devices: &[Value]) -> Option<&'a Value> {
        order.iter().find(|entry| {
            is_default(entry)
                || devices
                    .iter()
                    .any(|device| device["deviceId"] == key(entry))
        })
    }

    pub fn moved(order: &[Value], at: usize, to: usize) -> Vec<Value> {
        let mut next = order.to_vec();
        if at < next.len() {
            let entry = next.remove(at);
            next.insert(to.min(next.len()), entry);
        }
        next
    }

    /// Moves a microphone to the top, adding one that is not listed yet.
    pub fn prefer(order: &[Value], entry: Value) -> Vec<Value> {
        let rest = order
            .iter()
            .filter(|held| key(held) != key(&entry))
            .cloned();
        let rest: Vec<Value> = rest.collect();
        let known = order.iter().find(|held| key(held) == key(&entry)).cloned();
        std::iter::once(known.unwrap_or(entry))
            .chain(rest)
            .collect()
    }
}
