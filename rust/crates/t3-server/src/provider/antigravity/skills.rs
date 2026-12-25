//! The skills agy offers in a folder (`AntigravitySkills.ts`): the user's, the project's, those a
//! `skills.json` names, and those of the profile's plugins, read as agy reads them.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

const MAX_FILE: usize = 1_000_000;
const MAX_INHERIT_DEPTH: usize = 10;
const CHUNK: usize = 1024;
/// agy reads only the first manifest present, and skips the plugin when that one does not parse.
pub(super) const PLUGIN_MANIFESTS: [&[&str]; 3] = [
    &[".antigravity-plugin", "plugin.json"],
    &[".gemini-plugin", "plugin.json"],
    &["plugin.json"],
];
/// agy ignores `skills` in a manifest of this kind.
const AGENT_PLUGINS_SCHEMA: &str = "https://agent-plugins.org/schemas/";

/// The scan went over its limit, or a file could not be read: half a list is not shown.
#[derive(Debug)]
pub(super) struct Incomplete;

type Scanned<T = ()> = Result<T, Incomplete>;

/// Tells a missing file, or a link to nowhere, from one that cannot be read.
fn if_present<T>(read: io::Result<T>) -> Scanned<Option<T>> {
    match read {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) || error.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) =>
        {
            Ok(None)
        }
        Err(_) => Err(Incomplete),
    }
}

/// `path.resolve`: joined, with `.` and `..` taken out of the text.
fn resolve(base: &Path, path: &str) -> PathBuf {
    let mut resolved = PathBuf::new();
    for part in base.join(path).components() {
        match part {
            std::path::Component::ParentDir => {
                resolved.pop();
            }
            std::path::Component::CurDir => {}
            part => resolved.push(part),
        }
    }
    resolved
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn names_in(folder: &Path) -> Scanned<Option<Vec<String>>> {
    let Some(entries) = if_present(fs::read_dir(folder))? else {
        return Ok(None);
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| Incomplete)?;
        names.push(entry.file_name().to_string_lossy().into_owned());
    }
    // JavaScript sorts by UTF-16 units.
    names.sort_by(|left, right| left.encode_utf16().cmp(right.encode_utf16()));
    Ok(Some(names))
}

/// Names and descriptions are text, whatever they look like.
#[derive(Default, Deserialize)]
struct Frontmatter {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

fn frontmatter(contents: &str, file: &str) -> Option<(String, Option<String>)> {
    let start = contents.find("---")? + 3;
    let end = start + contents[start..].find("---")?;
    let yaml = contents[start..end].trim();
    let parsed = if yaml.is_empty() {
        Frontmatter::default()
    } else {
        serde_saphyr::from_str(yaml)
            .or_else(|_| serde_saphyr::from_str(&super::super::claude_skills::quote_colons(yaml)))
            .ok()?
    };
    let name = parsed
        .name
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| file[..file.len() - 3].to_owned());
    let description = parsed.description.map(|text| text.trim().to_owned());
    // agy does not trim names, and one is not renamed to fit the picker.
    (!name.is_empty() && name == name.trim())
        .then(|| (name, description.filter(|text| !text.is_empty())))
}

/// The order in which agy loads children: Go's escaped paths.
fn sort_key(name: &str) -> String {
    let mut key = String::new();
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~;/:@&=+$,".contains(&byte) {
            key.push(char::from(byte));
        } else {
            key.push_str(&format!("%{byte:02X}"));
        }
    }
    key
}

/// Which children of a folder an entry of `skills.json` lets through.
#[derive(Clone, Default)]
struct Filter {
    include: Vec<Vec<String>>,
    exclude: Vec<String>,
}

impl Filter {
    fn passes(&self, name: &str) -> bool {
        self.include
            .iter()
            .all(|group| group.iter().any(|known| known == name))
            && !self.exclude.iter().any(|known| known == name)
    }

    fn narrowed(&self, entry: &ConfigEntry) -> Self {
        let mut filter = self.clone();
        filter
            .include
            .extend(entry.include_only.clone().filter(|names| !names.is_empty()));
        filter
            .exclude
            .extend(entry.exclude.iter().flatten().cloned());
        filter
    }
}

#[derive(Deserialize)]
struct ConfigEntry {
    path: String,
    #[serde(default)]
    include_only: Option<Vec<String>>,
    #[serde(default)]
    exclude: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Config {
    #[serde(default)]
    inherits: Option<Vec<ConfigEntry>>,
    #[serde(default)]
    entries: Option<Vec<ConfigEntry>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Directory,
    /// An automatic `.agent(s)/skills` root: always a collection.
    AgentRoot,
    Child,
    /// Named by a config or a manifest, so it may be the skill file itself.
    Named,
}

struct Scan {
    bytes: usize,
    entries: usize,
    found: Vec<Value>,
}

impl Scan {
    /// Reads through the frontmatter only, so that bodies do not count against the limit.
    fn skill_text(&mut self, path: &Path) -> Scanned<Option<String>> {
        let info = if_present(fs::metadata(path))?;
        if !info.is_some_and(|info| info.is_file()) {
            return Ok(None);
        }
        let Some(file) = if_present(fs::File::open(path))? else {
            return Ok(None);
        };
        let limit = MAX_FILE.min(self.bytes);
        let mut file = file.take(limit as u64 + 1);
        let (mut bytes, mut end) = (Vec::new(), None);
        let (mut dashes, mut markers) = (0, 0);
        while end.is_none() {
            let from = bytes.len();
            let chunk = (&mut file).take(CHUNK as u64).read_to_end(&mut bytes);
            if chunk.map_err(|_| Incomplete)? == 0 {
                break;
            }
            for (at, byte) in bytes.iter().enumerate().skip(from) {
                dashes = if *byte == b'-' { dashes + 1 } else { 0 };
                if dashes == 3 {
                    dashes = 0;
                    markers += 1;
                    if markers == 2 {
                        end = Some(at + 1);
                        break;
                    }
                }
            }
        }
        self.bytes = self.bytes.saturating_sub(bytes.len());
        let end = end.unwrap_or(bytes.len());
        if end > limit {
            return Err(Incomplete);
        }
        Ok(Some(String::from_utf8_lossy(&bytes[..end]).into_owned()))
    }

    /// A whole small file.
    fn text(&mut self, path: &Path) -> Scanned<Option<String>> {
        let info = if_present(fs::metadata(path))?;
        let Some(info) = info.filter(fs::Metadata::is_file) else {
            return Ok(None);
        };
        if info.len() > MAX_FILE.min(self.bytes) as u64 {
            return Err(Incomplete);
        }
        let text = if_present(fs::read(path))?;
        self.bytes = self.bytes.saturating_sub(text.as_ref().map_or(0, Vec::len));
        Ok(text.map(|text| String::from_utf8_lossy(&text).into_owned()))
    }

    fn add(&mut self, path: &Path, scope: &str, plugin: Option<&str>) -> Scanned {
        let file = file_name(path);
        if file.to_lowercase() != "skill.md" || !file.ends_with(".md") {
            return Ok(());
        }
        let Some(contents) = self.skill_text(path)? else {
            return Ok(());
        };
        let Some((name, description)) = frontmatter(&contents, &file) else {
            return Ok(());
        };
        if self
            .found
            .iter()
            .any(|known| known["name"] == name.as_str())
        {
            return Ok(());
        }
        let mut skill = json!({"name": name});
        if let Some(description) = description {
            skill["description"] = json!(description);
        }
        skill["path"] = json!(path.display().to_string());
        skill["scope"] = json!(scope);
        skill["enabled"] = json!(true);
        if let Some(plugin) = plugin {
            skill["displayName"] = json!(format!("{plugin}:{name}"));
        }
        self.found.push(skill);
        Ok(())
    }

    fn spend(&mut self, entries: usize) -> Scanned {
        self.entries = self.entries.checked_sub(entries).ok_or(Incomplete)?;
        Ok(())
    }

    fn folder(
        &mut self,
        folder: &Path,
        scope: &str,
        mode: Mode,
        filter: &Filter,
        plugin: Option<&str>,
    ) -> Scanned {
        let Some(info) = if_present(fs::metadata(folder))? else {
            return Ok(());
        };
        if info.is_file() && mode == Mode::Named {
            self.spend(1)?;
            if folder
                .parent()
                .is_some_and(|parent| filter.passes(&file_name(parent)))
            {
                self.add(folder, scope, plugin)?;
            }
            return Ok(());
        }
        if !info.is_dir() {
            return Ok(());
        }
        let Some(names) = names_in(folder)? else {
            return Ok(());
        };
        self.spend(names.len())?;
        let own = names.iter().find(|name| name.to_lowercase() == "skill.md");
        if let Some(own) = own.filter(|_| mode != Mode::AgentRoot) {
            if filter.passes(&file_name(folder)) {
                self.add(&folder.join(own), scope, plugin)?;
            }
            return Ok(());
        }
        if mode == Mode::Child {
            return Ok(());
        }
        let mut children: Vec<&String> = names.iter().filter(|name| filter.passes(name)).collect();
        children.sort_by_cached_key(|name| sort_key(name));
        for child in children {
            let filter = Filter::default();
            self.folder(&folder.join(child), scope, Mode::Child, &filter, plugin)?;
        }
        Ok(())
    }

    fn config(
        &mut self,
        path: &Path,
        base: &Path,
        scope: &str,
        filter: &Filter,
        visited: &[PathBuf],
    ) -> Scanned {
        if visited.len() > MAX_INHERIT_DEPTH || visited.iter().any(|known| known == path) {
            return Ok(());
        }
        let Some(text) = self.text(path)? else {
            return Ok(());
        };
        let Ok(config) = serde_json::from_str::<Config>(&text) else {
            return Ok(());
        };
        let mut visited = visited.to_vec();
        visited.push(path.to_owned());
        for inherited in config.inherits.iter().flatten() {
            let path = resolve(base, &inherited.path);
            let base = path.parent().unwrap_or(&path).to_owned();
            self.config(&path, &base, scope, &filter.narrowed(inherited), &visited)?;
        }
        for entry in config.entries.iter().flatten() {
            let folder = resolve(base, &entry.path);
            self.folder(&folder, scope, Mode::Named, &filter.narrowed(entry), None)?;
        }
        Ok(())
    }

    /// The paths a plugin's manifest adds to its `skills` folder, `None` when agy skips it.
    fn plugin_paths(
        &mut self,
        plugin: &Path,
        enabled: Option<bool>,
    ) -> Scanned<Option<Vec<PathBuf>>> {
        for segments in PLUGIN_MANIFESTS {
            let path: PathBuf = plugin.join(segments.iter().collect::<PathBuf>());
            let info = if_present(fs::metadata(&path))?;
            if !info.is_some_and(|info| info.is_file()) {
                continue;
            }
            let Some(text) = self.text(&path)? else {
                return Ok(None);
            };
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            let Ok(manifest) = serde_json::from_str::<Manifest>(text) else {
                return Ok(None);
            };
            if manifest.disabled == Some(true) && enabled != Some(true) {
                return Ok(None);
            }
            let schema = manifest.schema.as_str().unwrap_or_default();
            if schema.starts_with(AGENT_PLUGINS_SCHEMA) {
                return Ok(Some(Vec::new()));
            }
            let skills = match manifest.skills {
                Some(Paths::One(path)) => vec![path],
                Some(Paths::Many(paths)) => paths,
                None => Vec::new(),
            };
            let paths = skills.iter().map(|path| resolve(plugin, path)).collect();
            return Ok(Some(paths));
        }
        Ok(None)
    }

    fn plugins(&mut self, profile: &Path) -> Scanned {
        let folder = profile.join("config").join("plugins");
        let names = names_in(&folder)?.unwrap_or_default();
        if names.is_empty() {
            return Ok(());
        }
        let path = profile.join("config").join("config.json");
        let info = if_present(fs::metadata(&path))?.filter(fs::Metadata::is_file);
        let preferences = match info {
            Some(info) if info.len() > MAX_FILE as u64 => return Err(Incomplete),
            Some(_) => if_present(fs::read(&path))?,
            None => None,
        };
        let preferences = preferences
            .and_then(|text| serde_json::from_slice::<Preferences>(&text).ok())
            .and_then(|preferences| preferences.plugins)
            .unwrap_or_default();
        for name in names {
            let enabled = preferences.get(&name).and_then(|plugin| plugin.enabled);
            let plugin = folder.join(&name);
            let is_folder = || Ok(if_present(fs::metadata(&plugin))?.is_some_and(|i| i.is_dir()));
            if enabled == Some(false) || !is_folder()? {
                continue;
            }
            let Some(paths) = self.plugin_paths(&plugin, enabled)? else {
                continue;
            };
            let all = Filter::default();
            let own = plugin.join("skills");
            self.folder(&own, "user", Mode::Directory, &all, Some(&name))?;
            for path in paths {
                self.folder(&path, "user", Mode::Named, &all, Some(&name))?;
            }
        }
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Paths {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct Manifest {
    #[serde(default, rename = "$schema")]
    schema: Value,
    #[serde(default)]
    disabled: Option<bool>,
    #[serde(default)]
    skills: Option<Paths>,
}

#[derive(Deserialize)]
struct Preferences {
    #[serde(default)]
    plugins: Option<BTreeMap<String, PluginPreference>>,
}

#[derive(Deserialize)]
struct PluginPreference {
    #[serde(default)]
    enabled: Option<bool>,
}

/// `discoverAntigravitySkills`.
pub(super) fn discover(cwd: &Path, user_home: &Path, profile: &Path) -> Scanned<Vec<Value>> {
    let gemini = user_home.join(".gemini");
    let mut scan = Scan {
        bytes: 8_000_000,
        entries: 10_000,
        found: Vec::new(),
    };
    let all = Filter::default();
    for (folder, scope, mode) in [
        (gemini.join("config/skills"), "user", Mode::Directory),
        (cwd.join(".gemini/skills"), "project", Mode::Directory),
        (
            gemini.join("antigravity-cli/skills"),
            "user",
            Mode::Directory,
        ),
        (cwd.join(".agents/skills"), "project", Mode::AgentRoot),
        (cwd.join(".agent/skills"), "project", Mode::AgentRoot),
    ] {
        scan.folder(&folder, scope, mode, &all, None)?;
    }
    for (folder, base, scope) in [
        (cwd.join(".agents"), cwd.to_owned(), "project"),
        (cwd.join(".agent"), cwd.to_owned(), "project"),
        // agy loads this one; the user's own is linked in only when an agent starts.
        (profile.join("config"), profile.join("config"), "user"),
        (gemini.join("config"), gemini.join("config"), "user"),
    ] {
        scan.config(&folder.join("skills.json"), &base, scope, &all, &[])?;
    }
    scan.plugins(profile)?;
    let mut found = scan.found;
    let name = |skill: &Value| skill["name"].as_str().unwrap_or_default().to_owned();
    found.sort_by(|left, right| crate::orchestration::locale_compare(&name(left), &name(right)));
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_text_and_a_plain_colon_is_no_error() {
        assert_eq!(
            frontmatter(
                "---\nname: 2048\ndescription: Use when: asked\n---",
                "SKILL.md"
            ),
            Some(("2048".into(), Some("Use when: asked".into())))
        );
        assert_eq!(frontmatter("---\nname: ' a'\n---", "SKILL.md"), None);
        assert_eq!(
            frontmatter("------", "skill.md"),
            Some(("skill".into(), None))
        );
    }

    #[test]
    fn configs_filter_what_they_inherit_and_the_first_skill_of_a_name_wins() {
        let root = tempfile::tempdir().expect("a folder");
        let write = |path: &str, text: &str| {
            let path = root.path().join(path);
            fs::create_dir_all(path.parent().expect("a parent")).expect("folders");
            fs::write(path, text).expect("a file");
        };
        let skill = |name: &str| format!("---\nname: {name}\n---\nbody");
        write("home/.gemini/config/skills/a/SKILL.md", &skill("a"));
        write("cwd/.agents/skills/a/SKILL.md", &skill("a"));
        write("shared/one/SKILL.md", &skill("one"));
        write("shared/two/SKILL.md", &skill("two"));
        write("cwd/more.json", r#"{"entries": [{"path": "../shared"}]}"#);
        write(
            "cwd/.agents/skills.json",
            r#"{"inherits": [{"path": "more.json", "exclude": ["two"]}]}"#,
        );
        write(
            "profile/config/plugins/p/plugin.json",
            r#"{"disabled": true}"#,
        );
        write("profile/config/plugins/p/skills/s/SKILL.md", &skill("s"));
        let names = || {
            let at = |path: &str| root.path().join(path);
            let found = discover(&at("cwd"), &at("home"), &at("profile")).expect("the skills");
            found
                .iter()
                .map(|skill| format!("{} {}", skill["name"], skill["scope"]))
                .collect::<Vec<_>>()
        };
        assert_eq!(names(), [r#""a" "user""#, r#""one" "project""#]);
        write(
            "profile/config/config.json",
            r#"{"plugins": {"p": {"enabled": true}}}"#,
        );
        assert_eq!(names().len(), 3);
    }
}
