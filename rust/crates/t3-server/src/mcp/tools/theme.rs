//! `t3_theme_read` and `t3_theme_set` (`toolkits/theme/handlers.ts` over
//! `EnvironmentThemeService`): the environment's theme files in `<state>/themes`, and the
//! `defaultTheme` / `defaultAppearance` settings that make connected clients switch.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Map, Value, json};

use super::writes;
use super::{failure, ok};
use crate::SharedState;
use crate::mcp::{Caller, ToolResult};

/// `THEME_GUIDE`, generated from `packages/shared/src/themeCss.ts`.
const THEME_GUIDE: &str = include_str!("theme_guide.txt");
/// `MOBILE_THEME_IDS`.
pub const BUILT_IN: [&str; 6] = ["t3-code", "t3-chat", "grove", "ocean", "ember", "iris"];
const DEFAULT_THEME_ID: &str = "t3-code";
/// `UNPUBLISHABLE_THEME_IDS`.
pub(crate) const UNPUBLISHABLE: [&str; 14] = [
    "system",
    "light",
    "dark",
    "t3-chat",
    "grove",
    "ocean",
    "ember",
    "iris",
    "t3-chat-dark",
    "t3-grove",
    "t3-ocean",
    "t3-ember",
    "t3-iris",
    "t3-code",
];
const THEME_CSS_MAX_LENGTH: usize = 100_000;
const MAX_THEME_FILES: usize = 32;
pub(crate) const MAX_THEME_FILE_BYTES: u64 = 6 * THEME_CSS_MAX_LENGTH as u64 + 16 * 1024;
const MAX_THEME_TOTAL_BYTES: usize = 2 * 1024 * 1024;
const BACKGROUND_EXTENSIONS: [&str; 4] = ["webp", "png", "jpg", "jpeg"];
const MAX_BACKGROUND_BYTES: u64 = 16 * 1024 * 1024;
const INVALID_ID: &str =
    "is not a valid theme id. Use lowercase letters, digits, and hyphens, and not a built-in name.";
const NOT_PUBLISHED: &str =
    "could not be published. The themes directory may be full or not writable.";

/// `EnvironmentThemeId`'s pattern, as an invalid argument names it.
pub const THEME_ID_PATTERN: &str = "^(?!(?:system|light|dark)$)[a-z0-9](?:[a-z0-9-]{0,47})$";

/// `EnvironmentThemeId`: [`THEME_ID_PATTERN`].
pub fn is_theme_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    !matches!(id, "system" | "light" | "dark")
        && (1..=48).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn is_color(text: &str) -> bool {
    let hex = text.strip_prefix('#').unwrap_or("");
    text.starts_with('#')
        && matches!(hex.len(), 3 | 6)
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_role_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphabetic()
        && bytes.iter().all(u8::is_ascii_alphanumeric)
}

/// `EnvironmentThemeColors`: role names to trimmed, non-blank values of up to 64 characters.
fn decode_colors(value: &Value) -> Option<Value> {
    let record = value.as_object()?;
    let mut out = Map::new();
    for (key, color) in record {
        let color = color.as_str()?.trim();
        if !is_role_name(key) || color.is_empty() || utf16_len(color) > 64 {
            return None;
        }
        out.insert(key.clone(), json!(color));
    }
    Some(Value::Object(out))
}

/// `EnvironmentThemeFile` decoding: known fields in schema order, excess ones dropped.
pub fn decode_theme_file(value: &Value) -> Option<Value> {
    let record = value.as_object()?;
    let mut out = Map::new();
    match record.get("version") {
        None => {}
        Some(version) if version.as_f64() == Some(1.0) => {
            out.insert("version".into(), version.clone());
        }
        Some(_) => return None,
    }
    let name = record.get("name")?.as_str()?.trim();
    if name.is_empty() || utf16_len(name) > 48 {
        return None;
    }
    out.insert("name".into(), json!(name));
    let appearance = record.get("appearance")?.as_str()?;
    if !matches!(appearance, "light" | "dark") {
        return None;
    }
    out.insert("appearance".into(), json!(appearance));
    for key in ["canvas", "accent"] {
        if let Some(color) = record.get(key) {
            if !color.as_str().is_some_and(is_color) {
                return None;
            }
            out.insert(key.into(), color.clone());
        }
    }
    if let Some(colors) = record.get("colors") {
        out.insert("colors".into(), decode_colors(colors)?);
    }
    if let Some(variants) = record.get("variants") {
        let variants = variants.as_object()?;
        let mut decoded = Map::new();
        for key in ["light", "dark"] {
            if let Some(colors) = variants.get(key) {
                decoded.insert(key.into(), decode_colors(colors)?);
            }
        }
        out.insert("variants".into(), Value::Object(decoded));
    }
    if let Some(css) = record.get("css") {
        let css = css.as_str()?;
        if utf16_len(css) > THEME_CSS_MAX_LENGTH {
            return None;
        }
        out.insert("css".into(), json!(css));
    }
    Some(Value::Object(out))
}

/// `environmentThemeFileHasColors`.
pub(crate) fn has_colors(file: &Value) -> bool {
    (file.get("canvas").is_some() && file.get("accent").is_some())
        || file["colors"].as_object().is_some_and(|c| !c.is_empty())
}

fn is_css_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\u{c}' | '\r')
}

/// The `ESCAPE` token at `at` (a backslash), as its length.
fn escape_len(chars: &[char], at: usize) -> Option<usize> {
    let next = *chars.get(at + 1)?;
    let hex = chars[at + 1..]
        .iter()
        .take(6)
        .take_while(|c| c.is_ascii_hexdigit())
        .count();
    if hex > 0 {
        let mut end = at + 1 + hex;
        if chars.get(end) == Some(&'\r') && chars.get(end + 1) == Some(&'\n') {
            end += 2;
        } else if matches!(chars.get(end), Some('\n' | '\r' | '\u{c}')) {
            end += 1;
        }
        return Some(end - at);
    }
    if next == '\r' && chars.get(at + 2) == Some(&'\n') {
        return Some(3);
    }
    Some(2)
}

/// The `STRING` token at `at` (a quote), as its length.
fn string_len(chars: &[char], at: usize) -> Option<usize> {
    let quote = chars[at];
    let mut index = at + 1;
    loop {
        match *chars.get(index)? {
            c if c == quote => return Some(index + 1 - at),
            '\\' => index += escape_len(chars, index)?,
            '\n' | '\r' | '\u{c}' => return None,
            _ => index += 1,
        }
    }
}

fn starts_with_ci(chars: &[char], at: usize, word: &str) -> bool {
    let word: Vec<char> = word.chars().collect();
    chars.len() >= at + word.len()
        && chars[at..at + word.len()]
            .iter()
            .zip(&word)
            .all(|(a, b)| a.eq_ignore_ascii_case(b))
}

/// `^[ \t\n\f\r]*["']?(?:data:|#)` (case-insensitive).
fn is_local_address(chars: &[char]) -> bool {
    let mut index = chars.iter().take_while(|c| is_css_space(**c)).count();
    if matches!(chars.get(index), Some('"' | '\'')) {
        index += 1;
    }
    chars.get(index) == Some(&'#') || starts_with_ci(chars, index, "data:")
}

/// `withoutStrings(code, true)`: strings and comments out, `url(` kept where one loads a file.
fn without_strings(css: &str) -> String {
    let chars: Vec<char> = css.chars().collect();
    let mut out = String::new();
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if c == '/'
            && chars.get(index + 1) == Some(&'*')
            && let Some(end) = (index + 2..chars.len().saturating_sub(1))
                .find(|&i| chars[i] == '*' && chars[i + 1] == '/')
        {
            index = end + 2;
            continue;
        }
        if starts_with_ci(&chars, index, "url(") {
            let open = index + 4;
            let spaces = chars[open..]
                .iter()
                .take_while(|c| is_css_space(**c))
                .count();
            if !matches!(chars.get(open + spaces), Some('"' | '\'')) {
                let end = chars[open..]
                    .iter()
                    .position(|c| *c == ')')
                    .map_or(chars.len(), |p| open + p);
                if !is_local_address(&chars[open..end]) {
                    out.push_str("url(");
                }
                index = end;
                continue;
            }
            if let Some(length) = string_len(&chars, open + spaces) {
                let string = &chars[open + spaces..open + spaces + length];
                if !is_local_address(string) {
                    out.push_str("url(");
                }
                index = open + spaces + length;
                continue;
            }
        }
        if matches!(c, '"' | '\'')
            && let Some(length) = string_len(&chars, index)
        {
            index += length;
            continue;
        }
        if c == '\\'
            && let Some(length) = escape_len(&chars, index)
        {
            out.extend(&chars[index..index + length]);
            index += length;
            continue;
        }
        out.push(c);
        index += 1;
    }
    out
}

/// `themeCssLoadsRemoteFiles`.
pub fn css_loads_remote_files(css: &str) -> bool {
    let code = without_strings(css);
    let lower = code.to_lowercase();
    if lower.contains("@import") || lower.contains("image-set(") {
        return true;
    }
    let chars: Vec<char> = code.chars().collect();
    (0..chars.len()).any(|at| {
        (starts_with_ci(&chars, at, "src(")
            && (at == 0 || !(chars[at - 1].is_ascii_alphanumeric() || chars[at - 1] == '_')))
            || (starts_with_ci(&chars, at, "url(") && !is_local_address(&chars[at + 4..]))
    })
}

fn themes_dir(state: &SharedState) -> PathBuf {
    state.config.state_dir.join("themes")
}

/// A save emits several events, some before its content is written.
const SETTLE: Duration = Duration::from_millis(100);
/// How soon a themes directory that went away is looked for again.
const REWATCH: Duration = Duration::from_secs(1);

/// `EnvironmentThemeService.streamChanges`: the published themes, then each change to them.
pub struct Changes {
    dir: PathBuf,
    sent: Option<Vec<Value>>,
    watch: Option<crate::workflows::FolderWatch>,
}

impl Changes {
    pub fn new(state: &SharedState) -> Self {
        let dir = themes_dir(state);
        let _ = std::fs::create_dir_all(&dir);
        Self {
            dir,
            sent: None,
            watch: None,
        }
    }

    pub async fn next(&mut self) -> Vec<Value> {
        loop {
            // Watched before the read, so no change falls between them.
            if self.watch.is_none() {
                self.watch = crate::workflows::watch_folder(&self.dir);
            }
            let dir = self.dir.clone();
            let read = tokio::task::spawn_blocking(move || (published_themes(&dir), dir.exists()));
            let (themes, exists) = read.await.unwrap_or_default();
            if !exists {
                self.watch = None;
            }
            if self.sent.as_ref() != Some(&themes) {
                self.sent = Some(themes.clone());
                return themes;
            }
            match &mut self.watch {
                None => tokio::time::sleep(REWATCH).await,
                Some((_, events)) => {
                    let mut gone = events.recv().await == Some(true);
                    tokio::time::sleep(SETTLE).await;
                    while let Ok(event) = events.try_recv() {
                        gone |= event;
                    }
                    // A directory put in its place is seen only by watching again.
                    if gone {
                        self.watch = None;
                    }
                }
            }
        }
    }
}

fn base36(mut value: u128) -> String {
    if value == 0 {
        return "0".into();
    }
    let mut digits = Vec::new();
    while value > 0 {
        digits.push(char::from_digit((value % 36) as u32, 36).unwrap_or('0'));
        value /= 36;
    }
    digits.iter().rev().collect()
}

/// `findThemeBackground`: the revision of the image beside `id`.
fn background_revision(dir: &Path, id: &str, entries: &[String]) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    for extension in BACKGROUND_EXTENSIONS {
        let name = format!("{id}.{extension}");
        if !entries.contains(&name) {
            continue;
        }
        let Ok(info) = std::fs::symlink_metadata(dir.join(&name)) else {
            continue;
        };
        if !info.is_file() || info.len() > MAX_BACKGROUND_BYTES {
            continue;
        }
        let mtime_ns = i128::from(info.mtime()) * 1_000_000_000 + i128::from(info.mtime_nsec());
        return Some(
            [
                u128::from(info.ino()),
                u128::from(info.size()),
                u128::try_from(mtime_ns).unwrap_or_default(),
            ]
            .map(base36)
            .join("-"),
        );
    }
    None
}

/// `readThemeFileGuarded`: a regular file, not through a symlink, within the limit.
pub(crate) fn read_guarded(path: &Path) -> Option<String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)
        .ok()?;
    let info = file.metadata().ok()?;
    if !info.is_file() || info.len() > MAX_THEME_FILE_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    Some(String::from_utf8_lossy(bytes).into_owned())
}

/// `readPublishedThemes`.
pub fn published_themes(dir: &Path) -> Vec<Value> {
    let mut entries: Vec<String> = std::fs::read_dir(dir)
        .map(|read| {
            read.filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    entries.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
    let mut themes = Vec::new();
    let mut examined = 0;
    let mut total = 0;
    for entry in &entries {
        let Some(id) = entry.strip_suffix(".json") else {
            continue;
        };
        if !is_theme_id(id) || UNPUBLISHABLE.contains(&id) {
            continue;
        }
        examined += 1;
        if examined > MAX_THEME_FILES {
            break;
        }
        let Some(raw) = read_guarded(&dir.join(entry)) else {
            continue;
        };
        if raw.trim().is_empty() {
            continue;
        }
        let Some(file) = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|value| decode_theme_file(&value))
        else {
            continue;
        };
        if !has_colors(&file) {
            continue;
        }
        total += raw.len();
        if total > MAX_THEME_TOTAL_BYTES {
            break;
        }
        let mut theme = Map::new();
        theme.insert("id".into(), json!(id));
        if let Value::Object(fields) = file {
            theme.extend(fields);
        }
        if let Some(revision) = background_revision(dir, id, &entries) {
            theme.insert("background".into(), json!(revision));
        }
        themes.push(Value::Object(theme));
    }
    themes
}

pub(crate) fn theme_ids(themes: &[Value]) -> Vec<String> {
    themes
        .iter()
        .filter_map(|t| t["id"].as_str().map(str::to_owned))
        .collect()
}

/// `EnvironmentThemeRefusedError` as the tool reports it.
fn refused(theme_id: &str, problem: &str, known: Option<&[String]>) -> Value {
    let known = known.map_or(String::new(), |known| {
        format!(" Available: {}.", known.join(", "))
    });
    failure(
        "invalid_request",
        &format!("Theme \"{theme_id}\" {problem}{known}"),
    )
}

pub async fn read(state: &SharedState, args: &Value) -> ToolResult {
    let dir = themes_dir(state);
    let themes = published_themes(&dir);
    let current = state
        .host
        .settings
        .get()
        .get("defaultTheme")
        .cloned()
        .unwrap_or_else(|| json!(""));
    let theme = match args.get("themeId").and_then(Value::as_str) {
        None => None,
        Some(id) => match themes.iter().find(|t| t["id"] == id) {
            Some(theme) => Some(theme.clone()),
            None => {
                return Err(refused(
                    id,
                    "is not a published theme.",
                    Some(&theme_ids(&themes)),
                ));
            }
        },
    };
    let published: Vec<Value> = themes
        .iter()
        .map(|theme| {
            json!({
                "id": theme["id"],
                "name": theme["name"],
                "hasCss": theme["css"].as_str().is_some_and(|css| !css.is_empty()),
                "hasBackground": theme.get("background").is_some(),
            })
        })
        .collect();
    let mut out = Map::new();
    out.insert("current".into(), current);
    out.insert("builtIn".into(), json!(BUILT_IN));
    out.insert("published".into(), json!(published));
    if let Some(Value::Object(mut theme)) = theme {
        theme.shift_remove("id");
        theme.shift_remove("background");
        out.insert("theme".into(), Value::Object(theme));
    }
    out.insert("themesDir".into(), json!(dir.display().to_string()));
    out.insert("guide".into(), json!(THEME_GUIDE));
    ok(Value::Object(out))
}

/// `acquireThemePublishLock`: held through the settings write, so the server and `t3 theme`
/// never publish over each other. A folder, as `proper-lockfile` makes one.
pub(crate) struct PublishLock(PathBuf);

const LOCK_STALE: Duration = Duration::from_secs(60);

impl PublishLock {
    /// Fails with what the refusal says.
    pub(crate) fn acquire(dir: &Path) -> Result<Self, &'static str> {
        std::fs::create_dir_all(dir).map_err(|_| NOT_PUBLISHED)?;
        let path = dir.join(".t3-theme-publish.lock");
        for _ in 0..2 {
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(_) => return Err(NOT_PUBLISHED),
            }
            let age = std::fs::metadata(&path)
                .and_then(|info| info.modified())
                .ok()
                .and_then(|held| held.elapsed().ok());
            if age.is_none_or(|age| age < LOCK_STALE) {
                break;
            }
            let _ = std::fs::remove_dir(&path);
        }
        Err("could not be published because the themes directory is busy. Try again.")
    }
}

impl Drop for PublishLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir(&self.0);
    }
}

/// The file to restore when a publish's selection fails: `None` removes the new one.
type Backup = (PathBuf, Option<String>);

/// `publish`: writes `<id>.json` through a staging file and checks it is served.
fn publish(dir: &Path, theme_id: &str, file: &Value) -> Result<Backup, Value> {
    if UNPUBLISHABLE.contains(&theme_id) {
        return Err(refused(theme_id, INVALID_ID, None));
    }
    if !has_colors(file) {
        return Err(refused(
            theme_id,
            "has no colors. Give canvas and accent, or at least one color role.",
            None,
        ));
    }
    if file["css"].as_str().is_some_and(css_loads_remote_files) {
        return Err(refused(
            theme_id,
            "has CSS that loads files. Remove @import, image-set(), and url() that is not data: or #id.",
            None,
        ));
    }
    let contents = serde_json::to_string_pretty(file).unwrap_or_default();
    if contents.len() as u64 > MAX_THEME_FILE_BYTES {
        return Err(refused(
            theme_id,
            &format!("is larger than {MAX_THEME_FILE_BYTES} bytes."),
            None,
        ));
    }
    std::fs::create_dir_all(dir).map_err(|_| refused(theme_id, NOT_PUBLISHED, None))?;
    let destination = dir.join(format!("{theme_id}.json"));
    let previous = read_guarded(&destination);
    if previous.is_none() && std::fs::symlink_metadata(&destination).is_ok() {
        return Err(refused(
            theme_id,
            "would replace a file that could not be backed up. Use another theme id.",
            None,
        ));
    }
    let served_before = theme_ids(&published_themes(dir));
    replace(&destination, &contents).map_err(|_| refused(theme_id, NOT_PUBLISHED, None))?;
    let served = theme_ids(&published_themes(dir));
    let backup = (destination, previous);
    if served.iter().any(|id| id == theme_id) && served_before.iter().all(|id| served.contains(id))
    {
        return Ok(backup);
    }
    revert(&backup);
    Err(refused(theme_id, NOT_PUBLISHED, None))
}

fn replace(destination: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let staging = PathBuf::from(format!(
        "{}.staging-{}",
        destination.display(),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&staging);
    let result = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&staging)
        .and_then(|mut file| file.write_all(contents.as_bytes()))
        .and_then(|()| std::fs::rename(&staging, destination));
    if result.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

fn revert((destination, previous): &Backup) {
    match previous {
        None => {
            let _ = std::fs::remove_file(destination);
        }
        Some(contents) => {
            let _ = replace(destination, contents);
        }
    }
}

pub async fn set(state: &SharedState, caller: &Caller, args: &Value) -> ToolResult {
    writes::environment_writer(state, caller).await?;
    let theme_id = args.get("themeId").and_then(Value::as_str);
    let theme = args.get("theme").filter(|t| !t.is_null());
    let appearance = args.get("appearance").and_then(Value::as_str);
    if theme_id.is_none() && (theme.is_some() || appearance.is_none()) {
        return Err(failure(
            "invalid_request",
            "Give `themeId`, `appearance`, or both. `theme` needs a `themeId`.",
        ));
    }
    let lock = writes::caller_lock(state, caller);
    let _guard = match &lock {
        Some(lock) => Some(lock.lock().await),
        None => None,
    };
    // The turn may have ended, or the thread's modes changed, while this waited for the lock.
    writes::environment_writer(state, caller).await?;
    let dir = themes_dir(state);
    let mut patch = Map::new();
    let set_at = crate::time::now_iso();
    let mut backup = None;
    let mut _publishing = None;
    if let Some(id) = theme_id {
        if !is_theme_id(id) {
            return Err(refused(id, INVALID_ID, None));
        }
        match theme {
            None => {
                let mut known: Vec<String> = BUILT_IN.iter().map(|id| (*id).to_owned()).collect();
                known.extend(theme_ids(&published_themes(&dir)));
                if !known.iter().any(|k| k == id) {
                    return Err(refused(
                        id,
                        "is not a built-in or published theme.",
                        Some(&known),
                    ));
                }
            }
            Some(theme) => {
                let file = decode_theme_file(theme).unwrap_or_else(|| theme.clone());
                _publishing =
                    Some(PublishLock::acquire(&dir).map_err(|problem| refused(id, problem, None))?);
                backup = Some(publish(&dir, id, &file)?);
            }
        }
        let default_theme = if id == DEFAULT_THEME_ID { "" } else { id };
        patch.insert("defaultTheme".into(), json!(default_theme));
        patch.insert("defaultThemeSetAt".into(), json!(set_at));
    }
    if let Some(appearance) = appearance {
        patch.insert("defaultAppearance".into(), json!(appearance));
        patch.insert("defaultAppearanceSetAt".into(), json!(set_at));
    }
    if state.host.settings.update(&patch, None).await.is_err() {
        if let Some(backup) = &backup {
            revert(backup);
        }
        return Err(super::access::unavailable());
    }
    let mut out = Map::new();
    if let Some(id) = theme_id {
        out.insert("themeId".into(), json!(id));
    }
    if let Some(appearance) = appearance {
        out.insert("appearance".into(), json!(appearance));
    }
    out.insert("published".into(), json!(theme.is_some()));
    ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_ids_follow_the_contract_pattern() {
        assert!(is_theme_id("ocean-x"));
        assert!(is_theme_id("t3-code"));
        assert!(!is_theme_id("dark"));
        assert!(!is_theme_id("Bad Id"));
        assert!(!is_theme_id("-x"));
        assert!(!is_theme_id(&"a".repeat(49)));
    }

    #[test]
    fn css_that_loads_files_is_found_outside_strings() {
        assert!(css_loads_remote_files(
            "body{background:url(http://x/y.png)}"
        ));
        assert!(css_loads_remote_files("@IMPORT 'a.css';"));
        assert!(css_loads_remote_files("a{b:url( \"https://x\")}"));
        assert!(!css_loads_remote_files(".dark body { color: red; }"));
        assert!(!css_loads_remote_files(
            "a{b:url(data:image/png;base64,AA)}"
        ));
        assert!(!css_loads_remote_files("a{b:url('#id')}"));
        assert!(!css_loads_remote_files("a{content:\"url(http://x)\"}"));
        assert!(!css_loads_remote_files("/* @import x */ a{}"));
        assert!(css_loads_remote_files("a{b:image-set('x.png' 1x)}"));
        assert!(!css_loads_remote_files("a{b:mysrc(x)}"));
    }

    #[test]
    fn theme_files_decode_in_schema_order() {
        let file = decode_theme_file(&json!({"css": "x", "appearance": "dark", "name": " Ocean ",
            "extra": 1, "accent": "#fff", "canvas": "#000000"}))
        .unwrap();
        assert_eq!(
            serde_json::to_string(&file).unwrap(),
            r##"{"name":"Ocean","appearance":"dark","canvas":"#000000","accent":"#fff","css":"x"}"##
        );
        assert!(decode_theme_file(&json!({"name": "x", "appearance": "dim"})).is_none());
    }
}
