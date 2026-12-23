//! What a Claude instance's launch arguments and the settings files Claude Code reads change about
//! how T3 starts it (`makeClaudeQueryOptions`, `readSettingsSnapshot`).

use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::codex::expand_home;
use super::pi_launch::tokenize_cli_args;
use crate::host::keybindings::parse_lenient_json;

/// Claude keeps this much of the window free (`CLAUDE_AUTO_COMPACT_RESERVE_TOKENS`).
const AUTO_COMPACT_RESERVE_TOKENS: i64 = 33_000;

/// Flags T3 reads itself instead of passing them on.
const FOLDED: [&str; 7] = [
    "add-dir",
    "plugin-dir",
    "permission-mode",
    "dangerously-skip-permissions",
    "append-system-prompt",
    "append-system-prompt-file",
    "settings",
];

/// Claude takes the next word as this flag's value even when it starts with `--`.
fn takes_any_value(flag: &str) -> bool {
    flag == "append-system-prompt"
}

/// `parseCliArgs`: the last value of each flag, `None` for a flag without one.
#[derive(Default)]
pub struct LaunchArgs {
    tokens: Vec<String>,
    flags: Vec<(String, Option<String>)>,
}

impl LaunchArgs {
    pub fn parse(text: &str) -> Self {
        let tokens = tokenize_cli_args(text);
        let mut args = Self::default();
        let mut index = 0;
        while index < tokens.len() && tokens[index] != "--" {
            if let Some(flag) = tokens[index].strip_prefix("--") {
                if let Some((name, value)) = flag.split_once('=') {
                    args.set(name, Some(value.to_owned()));
                } else {
                    let value = tokens
                        .get(index + 1)
                        .filter(|next| takes_any_value(flag) || !next.starts_with("--"));
                    index += usize::from(value.is_some());
                    args.set(flag, value.cloned());
                }
            }
            index += 1;
        }
        args.tokens = tokens;
        args
    }

    fn set(&mut self, name: &str, value: Option<String>) {
        match self.flags.iter_mut().find(|(known, _)| known == name) {
            Some(flag) => flag.1 = value,
            None => self.flags.push((name.to_owned(), value)),
        }
    }

    fn flag(&self, name: &str) -> Option<Option<&str>> {
        self.flags
            .iter()
            .find(|(known, _)| known == name)
            .map(|(_, value)| value.as_deref())
    }

    /// The permission mode the arguments force, if any.
    pub fn permission_mode(&self) -> Option<&str> {
        self.flag("permission-mode").flatten().or_else(|| {
            matches!(
                self.flag("dangerously-skip-permissions"),
                Some(None | Some("true"))
            )
            .then_some("bypassPermissions")
        })
    }

    pub fn omits_thinking(&self) -> bool {
        self.flag("thinking-display") == Some(Some("omitted"))
    }

    /// `claudeLaunchArgDirectories`: `--add-dir` repeats and takes several values.
    pub fn directories(&self) -> Vec<&str> {
        let mut directories = Vec::new();
        let mut collecting = false;
        for token in self.tokens.iter().take_while(|token| *token != "--") {
            if token == "--add-dir" {
                collecting = true;
            } else if let Some(directory) = token.strip_prefix("--add-dir=") {
                directories.push(directory);
                collecting = false;
            } else if token.starts_with('-') {
                collecting = false;
            } else if collecting {
                directories.push(token);
            }
        }
        directories
    }

    /// `claudeLaunchArgPluginDirectories`: every `--plugin-dir`, not just the last.
    pub fn plugin_directories(&self) -> Vec<&str> {
        let mut directories = Vec::new();
        let mut tokens = self
            .tokens
            .iter()
            .take_while(|token| *token != "--")
            .peekable();
        while let Some(token) = tokens.next() {
            if let Some(directory) = token.strip_prefix("--plugin-dir=") {
                directories.push(directory);
            }
            let Some(flag) = token.strip_prefix("--").filter(|flag| !flag.contains('=')) else {
                continue;
            };
            let value = tokens.next_if(|next| takes_any_value(flag) || !next.starts_with("--"));
            if let Some(value) = value.filter(|_| flag == "plugin-dir") {
                directories.push(value);
            }
        }
        directories
    }

    /// The flags passed on unread, as the SDK writes `extraArgs`.
    pub fn extra(&self, summaries: bool) -> Vec<String> {
        let mut extra: Vec<(&str, Option<&str>)> = self
            .flags
            .iter()
            .filter(|(name, _)| !FOLDED.contains(&name.as_str()))
            .map(|(name, value)| (name.as_str(), value.as_deref()))
            .collect();
        if summaries && self.flag("thinking-display").is_none() {
            extra.push(("thinking-display", Some("summarized")));
        }
        // A bare --plugin-dir still reaches Claude, which reports the missing path.
        if self.flag("plugin-dir") == Some(None) {
            extra.push(("plugin-dir", None));
        }
        extra
            .into_iter()
            .flat_map(|(name, value)| {
                std::iter::once(format!("--{name}")).chain(value.map(str::to_owned))
            })
            .collect()
    }

    /// `readClaudeLaunchArgSettings`: `--settings` as inline JSON or a file.
    pub fn settings(&self, cwd: &Path) -> Result<Option<Map<String, Value>>, String> {
        let Some(value) = self.flag("settings") else {
            return Ok(None);
        };
        let failure = |at: String| {
            format!(
                "Claude could not read the --settings launch argument{at} as a JSON object. Fix it in the Claude launch arguments, then send the message again."
            )
        };
        let value = value.unwrap_or_default().trim();
        if value.is_empty() {
            return Err(failure(String::new()));
        }
        let (parsed, at) = if value.starts_with('{') {
            (parse_lenient_json(value), String::new())
        } else {
            let path = cwd.join(expand_home(value));
            (read_json(&path), format!(" at {}", path.display()))
        };
        match parsed {
            Some(Value::Object(settings)) => Ok(Some(settings)),
            _ => Err(failure(at)),
        }
    }

    /// [`Self::settings`] when they do not depend on the folder: inline, absolute or `~/`.
    pub(super) fn machine_settings(&self) -> Option<Map<String, Value>> {
        let value = self.flag("settings")??.trim();
        let is_machine_wide =
            value.starts_with('{') || Path::new(&expand_home(value)).is_absolute();
        is_machine_wide
            .then(|| self.settings(Path::new("/")).ok().flatten())
            .flatten()
    }

    /// The launch arguments' system prompt text: the file's, then the inline one.
    pub fn system_prompt(&self, cwd: &Path) -> Result<Vec<String>, String> {
        let missing = |flag: &str, what: &str| {
            format!(
                "The {flag} launch argument has no {what}. Add it after the flag in the Claude launch arguments, then send the message again."
            )
        };
        let inline = self.flag("append-system-prompt");
        if inline == Some(None) {
            return Err(missing("--append-system-prompt", "text"));
        }
        let mut parts = Vec::new();
        if let Some(file) = self.flag("append-system-prompt-file") {
            let Some(file) = file.filter(|file| !file.is_empty()) else {
                return Err(missing("--append-system-prompt-file", "file path"));
            };
            let path = cwd.join(expand_home(file));
            let text = std::fs::read(&path).map_err(|_| {
                format!(
                    "Claude could not read the --append-system-prompt-file launch argument at {}. Fix the path in the Claude launch arguments, then send the message again.",
                    path.display()
                )
            })?;
            let text = String::from_utf8_lossy(&text);
            let text = match text.strip_suffix('\n') {
                Some(line) => line.strip_suffix('\r').unwrap_or(line),
                None => &text,
            };
            parts.push(text.to_owned());
        }
        parts.extend(inline.flatten().map(str::to_owned));
        parts.retain(|part| !part.is_empty());
        Ok(parts)
    }
}

pub(super) fn read_json(path: &Path) -> Option<Value> {
    parse_lenient_json(&std::fs::read_to_string(path).ok()?)
}

/// `claudeSdkLaunchArgSettings`: only "disable" means anything to the SDK; shapes Claude's own
/// schema rejects pass through.
fn sdk_settings(settings: &Map<String, Value>) -> Map<String, Value> {
    let valid = |value: Option<&Value>| {
        value.is_none_or(|value| *value == json!("disable") || *value == json!(false))
    };
    let permissions = settings.get("permissions");
    let known = |key: &str| valid(permissions.and_then(|permissions| permissions.get(key)));
    if !valid(settings.get("disableAutoMode"))
        || !permissions.is_none_or(Value::is_object)
        || !known("disableBypassPermissionsMode")
        || !known("disableAutoMode")
    {
        return settings.clone();
    }
    let last = |map: &mut Map<String, Value>, key: &str| {
        if let Some(value) = map.shift_remove(key).filter(|value| *value == "disable") {
            map.insert(key.to_owned(), value);
        }
    };
    let mut shaped = settings.clone();
    last(&mut shaped, "disableAutoMode");
    if let Some(Value::Object(mut permissions)) = shaped.shift_remove("permissions") {
        last(&mut permissions, "disableBypassPermissionsMode");
        last(&mut permissions, "disableAutoMode");
        shaped.insert("permissions".into(), Value::Object(permissions));
    }
    shaped
}

/// `withThreadSkillSettings`: a skill or server either side turns off stays off.
pub fn with_thread_settings(
    launch: Option<&Map<String, Value>>,
    thread: Map<String, Value>,
) -> Map<String, Value> {
    let Some(launch) = launch else {
        return thread;
    };
    let mut merged = sdk_settings(launch);
    if thread.is_empty() {
        return merged;
    }
    let mut skills = launch
        .get("skillOverrides")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(off) = thread.get("skillOverrides").and_then(Value::as_object) {
        skills.extend(off.clone());
    }
    let denied: Vec<Value> = [
        merged.get("deniedMcpServers"),
        thread.get("deniedMcpServers"),
    ]
    .into_iter()
    .flatten()
    .filter_map(Value::as_array)
    .flatten()
    .cloned()
    .collect();
    merged.extend(thread);
    merged.insert("skillOverrides".into(), Value::Object(skills));
    if merged.contains_key("deniedMcpServers") {
        merged.insert("deniedMcpServers".into(), Value::Array(denied));
    }
    merged
}

/// `isEnvTruthy`.
fn truthy(value: Option<&str>) -> bool {
    value.is_some_and(|value| {
        matches!(
            value.trim().to_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// `claudeLocalSettingsDirectory`: Claude Code keeps `settings.local.json` at the main checkout's
/// root, or in `cwd` outside a repository or when that root is the home directory.
pub(super) fn local_settings_directory(cwd: &Path) -> PathBuf {
    let Some(checkout) = cwd.ancestors().find(|dir| dir.join(".git").exists()) else {
        return cwd.to_owned();
    };
    let root = main_checkout(checkout).unwrap_or_else(|| checkout.to_owned());
    if std::env::var_os("HOME").is_some_and(|home| root == Path::new(&home)) {
        return cwd.to_owned();
    }
    root
}

/// The checkout a worktree's `.git` file leads back to; a bare repository has none.
fn main_checkout(checkout: &Path) -> Option<PathBuf> {
    let pointer = std::fs::read_to_string(checkout.join(".git")).ok()?;
    let git_dir = checkout.join(pointer.strip_prefix("gitdir:")?.trim());
    let common = std::fs::read_to_string(git_dir.join("commondir")).ok()?;
    let common = std::fs::canonicalize(git_dir.join(common.trim())).ok()?;
    (common.file_name()? == ".git").then(|| common.parent().map(Path::to_owned))?
}

/// `readSettingsSnapshot`: the settings Claude Code reads for a folder, the first winning. Read
/// again each turn, because they can change while the process stays alive.
pub struct Snapshot<'a> {
    launch: Option<&'a Map<String, Value>>,
    files: Vec<Value>,
    env: &'a [(String, String)],
}

impl<'a> Snapshot<'a> {
    pub fn read(
        env: &'a [(String, String)],
        cwd: &str,
        launch: Option<&'a Map<String, Value>>,
    ) -> Self {
        let cwd = Path::new(cwd);
        let local = local_settings_directory(cwd);
        let mut paths = vec![local.join(".claude/settings.local.json")];
        if local != cwd {
            paths.push(cwd.join(".claude/settings.local.json"));
        }
        paths.push(cwd.join(".claude/settings.json"));
        if let Some(home) = super::claude_fork::config_dir(env) {
            paths.push(cwd.join(home).join("settings.json"));
        }
        Self {
            launch,
            files: paths.iter().filter_map(|path| read_json(path)).collect(),
            env,
        }
    }

    fn env(&self, name: &str) -> Option<String> {
        self.launch
            .and_then(|launch| launch.get("env"))
            .into_iter()
            .chain(self.files.iter().map(|file| &file["env"]))
            .find_map(|env| env[name].as_str().map(str::to_owned))
            .or_else(|| self.instance_env(name))
    }

    /// The environment the instance's processes start with.
    pub fn instance_env(&self, name: &str) -> Option<String> {
        self.env
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .or_else(|| std::env::var(name).ok())
    }

    /// `resolveSubagentPromptCacheTtl`: a delegated thread follows Claude's subagent setting, as a
    /// native subagent would.
    pub fn subagent_cache_ttl(&self) -> Option<String> {
        let valid = |value: Option<&str>| {
            value
                .filter(|value| matches!(*value, "5m" | "1h"))
                .map(str::to_owned)
        };
        if self.instance_env("CLAUDE_CODE_PROMPT_CACHE_TTL").is_some() {
            return None;
        }
        let environment = self.instance_env("CLAUDE_CODE_SUBAGENT_PROMPT_CACHE_TTL");
        valid(environment.as_deref()).or_else(|| {
            read_json(&super::claude_modes::managed_settings())
                .iter()
                .chain(&self.files)
                .find_map(|file| valid(file["subagentPromptCacheTtl"].as_str()))
        })
    }

    /// `resolveToolSearchOverride`: "auto" sends every MCP schema in full while they fit a share
    /// of the window, which T3's tools do on 1M models.
    pub fn forces_tool_search(&self) -> bool {
        let Some(value) = self.env("ENABLE_TOOL_SEARCH") else {
            return false;
        };
        if value == "auto" {
            return true;
        }
        let Some(percent) = value.strip_prefix("auto:") else {
            return false;
        };
        // An unreadable share counts as plain "auto"; 0 already means on and 100 off.
        percent_of(percent).is_none_or(|percent| percent > 0 && percent < 100)
    }

    /// `resolveAutoCompactWindow`: the tokens Claude compacts at, when anything sets them.
    pub fn auto_compact_window(&self, configured: &str, api_model: &str) -> Option<i64> {
        let sources = || {
            self.launch
                .into_iter()
                .chain(self.files.iter().filter_map(Value::as_object))
        };
        let enabled = sources().find_map(|settings| settings.get("autoCompactEnabled")?.as_bool());
        // With compaction off there is no threshold to report.
        if truthy(self.env("DISABLE_COMPACT").as_deref())
            || truthy(self.env("DISABLE_AUTO_COMPACT").as_deref())
            || enabled == Some(false)
        {
            return None;
        }
        if !configured.is_empty() {
            return configured.parse().ok();
        }
        let valid = |tokens: f64| {
            (tokens.fract() == 0.0 && (100_000.0..=1_000_000.0).contains(&tokens))
                .then_some(tokens as i64)
        };
        // Claude ranks the environment above its settings keys.
        if let Some(window) = self
            .env("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
            .and_then(|value| token_count(&value))
            .and_then(valid)
        {
            return Some(window);
        }
        let model = api_model.strip_suffix("[1m]").unwrap_or(api_model);
        for settings in sources() {
            let own = &settings.get("modelSettings").unwrap_or(&Value::Null)[model];
            if own["autoCompactWindow"] == "auto" {
                return None;
            }
            let window = own["autoCompactWindow"]
                .as_f64()
                .and_then(valid)
                .or_else(|| settings.get("autoCompactWindow")?.as_f64().and_then(valid));
            if window.is_some() {
                return window;
            }
        }
        None
    }
}

/// `claudeAutoCompactThreshold`: the point a window stands for, when it is under the model's own.
pub fn auto_compact_threshold(window: Option<i64>, max_tokens: Option<i64>) -> Option<i64> {
    window
        .filter(|window| *window > 0 && max_tokens.is_none_or(|max| *window < max))
        .map(|window| window - AUTO_COMPACT_RESERVE_TOKENS)
}

/// Claude Code reads "400k" and "1M" as token counts.
fn token_count(value: &str) -> Option<f64> {
    let value = value.trim();
    let (digits, scale) = match value.chars().last()? {
        'k' | 'K' => (&value[..value.len() - 1], 1e3),
        'm' | 'M' => (&value[..value.len() - 1], 1e6),
        _ => (value, 1.0),
    };
    digits.trim().parse::<f64>().ok().map(|count| count * scale)
}

/// `parseClaudeInteger`: scientific notation and grouped digits, else the leading digits.
fn percent_of(value: &str) -> Option<i64> {
    let value = value.trim();
    if value.contains(['e', 'E'])
        && let Ok(number) = value.parse::<f64>()
    {
        return (number.fract() == 0.0).then_some(number as i64);
    }
    let (sign, digits) = match value.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, value.strip_prefix('+').unwrap_or(value)),
    };
    let end = digits
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(digits.len());
    let number: i64 = digits[..end].parse().ok()?;
    let grouped = end <= 3
        && digits[end..].len() >= 4
        && digits[end..].chars().next().is_some_and(|separator| {
            matches!(separator, '_' | ',' | ' ' | '\u{a0}' | '\u{202f}')
                && digits[end..].split(separator).skip(1).all(|group| {
                    group.len() == 3 && group.bytes().all(|byte| byte.is_ascii_digit())
                })
        });
    // Grouped digits are at least 1,000, past either end of the share.
    Some(if grouped { sign * 1000 } else { sign * number })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_arguments_are_split_as_claude_reads_them() {
        let args = LaunchArgs::parse(
            r#"--add-dir /a "/b c" --plugin-dir p1 --plugin-dir=p2 --append-system-prompt "--loud" --dangerously-skip-permissions --verbose --betas x"#,
        );
        assert_eq!(args.directories(), ["/a", "/b c"]);
        assert_eq!(args.plugin_directories(), ["p1", "p2"]);
        assert_eq!(args.system_prompt(Path::new("/")).unwrap(), ["--loud"]);
        assert_eq!(args.permission_mode(), Some("bypassPermissions"));
        assert_eq!(
            args.extra(true),
            [
                "--verbose",
                "--betas",
                "x",
                "--thinking-display",
                "summarized"
            ]
        );
    }

    #[test]
    fn auto_compact_window_follows_claudes_precedence() {
        let launch = json!({"modelSettings": {"m": {"autoCompactWindow": 200_000}},
            "autoCompactWindow": 300_000});
        let env = [(
            "CLAUDE_CODE_AUTO_COMPACT_WINDOW".to_owned(),
            "400k".to_owned(),
        )];
        let window = |env, configured, model| {
            let snapshot = Snapshot {
                launch: launch.as_object(),
                files: Vec::new(),
                env,
            };
            snapshot.auto_compact_window(configured, model)
        };
        assert_eq!(window(&env, "500000", "m"), Some(500_000));
        assert_eq!(window(&env, "", "m"), Some(400_000));
        assert_eq!(window(&[], "", "m[1m]"), Some(200_000));
        assert_eq!(window(&[], "", "other"), Some(300_000));
        assert_eq!(
            auto_compact_threshold(Some(150_000), Some(200_000)),
            Some(117_000)
        );
        assert_eq!(auto_compact_threshold(Some(300_000), Some(200_000)), None);
    }
}
