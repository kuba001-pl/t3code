//! The request schemas of `packages/contracts/src/preview.ts`: known keys only, or the schema's
//! first issue.

use serde_json::{Map, Value, json};

use crate::schema::{Decoded, Field, array, flag, integer, literal, object, text, trimmed};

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
                .map(|tag| format!("{{ readonly _tag: {tag:?}, ... }}"))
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

fn viewport(value: &Value) -> Decoded {
    let tag = tag_of(value, &["fill", "freeform", "preset"])?;
    let preset = literal(PRESETS);
    let fields: &[Field<'_>] = match tag {
        "fill" => &[],
        "freeform" => &[("width", true, &dimension), ("height", true, &dimension)],
        _ => &[
            ("width", true, &dimension),
            ("height", true, &dimension),
            ("presetId", true, &preset),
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
            &[("id", true, &any_text), ("fileName", true, &any_text)],
        )
    };
    let fields: &[Field<'_>] = match tag {
        "Idle" => &[],
        "LoadFailed" => &[
            ("url", true, &url),
            ("title", true, &title),
            ("code", true, &integer),
            ("description", true, &any_text),
            ("download", false, &download),
        ],
        _ => &[("url", true, &url), ("title", true, &title)],
    };
    Ok(tagged(tag, object(value, "object", fields)?))
}

pub fn open(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", true, &trimmed(usize::MAX)),
            ("url", false, &trimmed(URL_MAX)),
            ("viewport", false, &viewport),
            ("profileId", false, &profile_id),
            ("runtime", false, &literal(&["desktop", "server"])),
            ("colorScheme", false, &literal(&["system", "light", "dark"])),
            ("zoomFactor", false, &zoom),
            ("reveal", false, &flag),
        ],
    )
}

pub fn resize(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", true, &trimmed(usize::MAX)),
            ("tabId", true, &trimmed(128)),
            ("viewport", true, &viewport),
        ],
    )
}

pub fn adjust(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", true, &trimmed(usize::MAX)),
            ("tabId", true, &trimmed(128)),
            ("colorScheme", false, &literal(&["system", "light", "dark"])),
            ("zoomFactor", false, &zoom),
            ("hardReload", false, &flag),
            ("clear", false, &literal(&["cookies", "cache"])),
        ],
    )
}

pub fn report_status(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", true, &trimmed(usize::MAX)),
            ("tabId", true, &trimmed(128)),
            ("navStatus", true, &nav_status),
            ("canGoBack", true, &flag),
            ("canGoForward", true, &flag),
        ],
    )
}

pub fn close(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[
            ("threadId", true, &trimmed(usize::MAX)),
            ("tabId", false, &trimmed(128)),
        ],
    )
}

pub fn list(payload: &Value) -> Decoded {
    object(
        payload,
        "object",
        &[("threadId", true, &trimmed(usize::MAX))],
    )
}

pub fn clear_profile(payload: &Value) -> Decoded {
    object(payload, "object", &[("profileId", true, &profile_id)])
}

pub fn report_profiles(payload: &Value) -> Decoded {
    let profile = |value: &Value| {
        object(
            value,
            "object",
            &[
                ("id", true, &profile_id),
                ("name", true, &trimmed(48)),
                ("kind", true, &literal(&["persistent", "incognito"])),
            ],
        )
    };
    let profiles = |value: &Value| array(value, PROFILES_MAX, &profile);
    let frame_rate = |value: &Value| match value.as_u64() {
        Some(30 | 60) => Ok(value.clone()),
        _ => Err("Expected 30 | 60".to_owned()),
    };
    object(
        payload,
        "object",
        &[
            ("profiles", true, &profiles),
            ("defaultProfileId", true, &profile_id),
            ("recordingFrameRate", false, &frame_rate),
        ],
    )
}
