//! The request schemas of `packages/contracts/src/preview.ts`: known keys only, or the schema's
//! first issue.

use serde_json::{Map, Value, json};

use crate::schema::{
    Decoded, Field, Presence::*, array, flag, integer, literal, object, text, trimmed,
};

const URL_MAX: usize = 2_048;
const TITLE_MAX: usize = 512;
const PROFILES_MAX: usize = 24;
const ZOOM_LEVELS: &[f64] = &[
    0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0,
];
const PRESETS: &[&str] = &[
    "iphone-se",
    "iphone-xr",
    "iphone-12-pro",
    "iphone-14-pro-max",
    "pixel-7",
    "samsung-galaxy-s8-plus",
    "samsung-galaxy-s20-ultra",
    "ipad-mini",
    "ipad-air",
    "ipad-pro",
    "surface-pro-7",
    "surface-duo",
    "galaxy-z-fold-5",
    "asus-zenbook-fold",
    "samsung-galaxy-a51-71",
    "nest-hub",
    "nest-hub-max",
    "desktop-1920x1080",
    "desktop-1440x900",
    "laptop-1366x768",
    "laptop-1280x800",
    "ipad-pro-11",
    "iphone-15-pro",
    "pixel-8",
    "galaxy-s24",
];

fn profile_id(value: &Value) -> Decoded {
    let id = trimmed(64)(value)?;
    if id
        .as_str()
        .is_some_and(|text| text.chars().any(char::is_control))
    {
        return Err("Expected a string matching the RegExp ^[^\\p{Cc}]+$".into());
    }
    Ok(id)
}

fn zoom(value: &Value) -> Decoded {
    match value.as_f64() {
        Some(level) if ZOOM_LEVELS.contains(&level) => Ok(value.clone()),
        _ => {
            let levels: Vec<String> = ZOOM_LEVELS.iter().map(f64::to_string).collect();
            Err(format!("Expected {}", levels.join(" | ")))
        }
    }
}

fn dimension(value: &Value) -> Decoded {
    let number = integer(value)?;
    if !(240.0..=3840.0).contains(&number.as_f64().unwrap_or_default()) {
        return Err("Expected a value between 240 and 3840".into());
    }
    Ok(number)
}

/// The member of a tagged union that `value` names.
fn tag_of<'a>(value: &'a Value, tags: &[&str]) -> Result<&'a str, String> {
    let source = value.as_object();
    match source.and_then(|source| source.get("_tag")?.as_str()) {
        Some(tag) if tags.contains(&tag) => Ok(tag),
        _ => {
            let members: Vec<String> = tags
                .iter()
                .map(|tag| format!("{{ readonly \"_tag\": {tag:?}, ... }}"))
                .collect();
            Err(format!("Expected {}", members.join(" | ")))
        }
    }
}

fn tagged(tag: &str, fields: Value) -> Value {
    let mut out = Map::new();
    out.insert("_tag".into(), json!(tag));
    if let Value::Object(fields) = fields {
        out.extend(fields);
    }
    Value::Object(out)
}

pub fn viewport(value: &Value) -> Decoded {
    let tag = tag_of(value, &["fill", "freeform", "preset"])?;
    let preset = literal(PRESETS);
    let fields: &[Field<'_>] = match tag {
        "fill" => &[],
        "freeform" => &[
            ("width", Required, &dimension),
            ("height", Required, &dimension),
        ],
        _ => &[
            ("width", Required, &dimension),
            ("height", Required, &dimension),
            ("presetId", Required, &preset),
        ],
    };
    let decoded = tagged(tag, object(value, "object", fields)?);
    let area = decoded["width"].as_f64().unwrap_or_default()
        * decoded["height"].as_f64().unwrap_or_default();
    if area > 3840.0 * 2160.0 {
        return Err("Viewport area must not exceed 8294400 pixels.".into());
    }
    Ok(decoded)
}

fn nav_status(value: &Value) -> Decoded {
    let tag = tag_of(value, &["Idle", "Loading", "Success", "LoadFailed"])?;
    let (url, title, any_text) = (trimmed(URL_MAX), text(TITLE_MAX), text(usize::MAX));
    let download = |value: &Value| {
        object(
            value,
            "{ readonly id: string; readonly fileName: string }",
            &[
                ("id", Required, &any_text),
                ("fileName", Required, &any_text),
            ],
        )
    };
    let fields: &[Field<'_>] = match tag {
        "Idle" => &[],
        "LoadFailed" => &[
            ("url", Required, &url),
            ("title", Required, &title),
            ("code", Required, &integer),
            ("description", Required, &any_text),
            ("download", Optional, &download),
        ],
        _ => &[("url", Required, &url), ("title", Required, &title)],
    };
    Ok(tagged(tag, object(value, "object", fields)?))
}

pub fn open(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", Required, &trimmed(usize::MAX)),
            ("url", Optional, &trimmed(URL_MAX)),
            ("viewport", Optional, &viewport),
            ("profileId", Optional, &profile_id),
            ("runtime", Optional, &literal(&["desktop", "server"])),
            (
                "colorScheme",
                Optional,
                &literal(&["system", "light", "dark"]),
            ),
            ("zoomFactor", Optional, &zoom),
            ("reveal", Optional, &flag),
        ],
    )
}

pub fn resize(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", Required, &trimmed(usize::MAX)),
            ("tabId", Required, &trimmed(128)),
            ("viewport", Required, &viewport),
        ],
    )
}

pub fn adjust(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", Required, &trimmed(usize::MAX)),
            ("tabId", Required, &trimmed(128)),
            (
                "colorScheme",
                Optional,
                &literal(&["system", "light", "dark"]),
            ),
            ("zoomFactor", Optional, &zoom),
            ("hardReload", Optional, &flag),
            ("clear", Optional, &literal(&["cookies", "cache"])),
        ],
    )
}

pub fn report_status(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", Required, &trimmed(usize::MAX)),
            ("tabId", Required, &trimmed(128)),
            ("navStatus", Required, &nav_status),
            ("canGoBack", Required, &flag),
            ("canGoForward", Required, &flag),
        ],
    )
}

pub fn close(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", Required, &trimmed(usize::MAX)),
            ("tabId", Optional, &trimmed(128)),
        ],
    )
}

pub fn list(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[("threadId", Required, &trimmed(usize::MAX))],
    )
}

pub fn clear_profile(payload: &Value) -> Decoded {
    object(payload, "object", &[("profileId", Required, &profile_id)])
}

pub fn report_profiles(payload: &Value) -> Decoded {
    profile_catalog(payload, PROFILES_MAX)
}

/// The catalog as it is saved. Each client's report is capped, but this is their union.
pub fn saved_profiles(payload: &Value) -> Decoded {
    profile_catalog(payload, usize::MAX)
}

fn profile_catalog(payload: &Value, limit: usize) -> Decoded {
    let profile = |value: &Value| {
        object(
            value,
            "object",
            &[
                ("id", Required, &profile_id),
                ("name", Required, &trimmed(48)),
                ("kind", Required, &literal(&["persistent", "incognito"])),
            ],
        )
    };
    let profiles = |value: &Value| array(value, limit, &profile);
    let frame_rate = |value: &Value| match value.as_u64() {
        Some(30 | 60) => Ok(value.clone()),
        _ => Err("Expected 30 | 60".to_owned()),
    };
    object(
        payload,
        "object",
        &[
            ("profiles", Required, &profiles),
            ("defaultProfileId", Required, &profile_id),
            ("recordingFrameRate", Optional, &frame_rate),
        ],
    )
}
