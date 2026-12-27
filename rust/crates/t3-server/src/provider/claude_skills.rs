//! `discoverClaudeSkills` (`ClaudeSkills.ts`): the skills Claude Code offers in a folder, read
//! from the files it reads, without starting it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::{Captures, Regex};
use serde_json::{Map, Value, json};

use super::claude::Launch;
use super::claude_memory_undo::normalized;
use crate::host::keybindings::parse_lenient_json;

/// Claude Code reserves this namespace for the skills it syncs from claude.ai.
const SYNCED_PREFIX: &str = "anthropic-skills";

pub(super) static FRONTMATTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^---\r?\n(.*?)\r?\n---(?:\r?\n|$)").expect("pattern"));
static PLAIN_SCALAR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?m)^([A-Za-z0-9_-]+:[ \t]*)([^\r\n]*)").expect("pattern"));
static ACCOUNT_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$").expect("pattern")
});

struct Root {
    directory: PathBuf,
    scope: &'static str,
    prefix: Option<String>,
    synced: bool,
}

impl Root {
    fn local(directory: PathBuf, scope: &'static str) -> Self {
        Self {
            directory,
            scope,
            prefix: None,
            synced: false,
        }
    }
}

#[derive(Default)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    user_invocation_only: bool,
    hidden_from_user: bool,
}

fn resolve(base: &Path, path: &str) -> PathBuf {
    normalized(&base.join(path))
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

/// Claude accepts the YAML 1.1 booleans.
pub(super) fn yaml_boolean(value: &Value) -> Option<bool> {
    let text = match value {
        Value::Bool(value) => return Some(*value),
        Value::Number(number) => match number.as_f64() {
            Some(1.0) => "true".to_owned(),
            Some(0.0) => "false".to_owned(),
            _ => return None,
        },
        Value::String(text) => text.trim().to_lowercase(),
        _ => return None,
    };
    match text.as_str() {
        "true" | "yes" | "on" | "y" => Some(true),
        "false" | "no" | "off" | "n" => Some(false),
        _ => None,
    }
}

/// `quoteColonPlainScalars`: quotes plain values with a `: ` in them, which Claude accepts and
/// YAML refuses.
pub(super) fn quote_colons(frontmatter: &str) -> String {
    let quote = |line: &Captures| {
        let (prefix, value) = (&line[1], &line[2]);
        let end = value
            .find(" #")
            .into_iter()
            .chain(value.find("\t#"))
            .min()
            .map_or(value.len(), |comment| {
                value[..comment].trim_end_matches([' ', '\t']).len()
            });
        let scalar = &value[..end];
        let structural = scalar.starts_with(|c| "\"'[]{}|>&*!#%@`".contains(c))
            || (scalar.starts_with(['-', '?', ':'])
                && matches!(scalar.as_bytes().get(1), None | Some(b' ' | b'\t')));
        if structural || !(scalar.contains(": ") || scalar.contains(":\t")) {
            return line[0].to_owned();
        }
        format!("{prefix}{}{}", json!(scalar), &value[end..])
    };
    PLAIN_SCALAR.replace_all(frontmatter, quote).into_owned()
}

/// `parseSkillFrontmatter`; `None` when it is malformed.
fn frontmatter(contents: &str) -> Option<Frontmatter> {
    let Some(block) = FRONTMATTER.captures(contents) else {
        return Some(Frontmatter::default());
    };
    let parsed = serde_saphyr::from_str::<Value>(&block[1])
        .or_else(|_| serde_saphyr::from_str::<Value>(&quote_colons(&block[1])))
        .ok()
        .filter(|parsed| parsed.is_object() || parsed.is_array())?;
    let text = |key: &str| {
        let text = parsed[key].as_str()?.trim();
        (!text.is_empty()).then(|| text.to_owned())
    };
    Some(Frontmatter {
        name: text("name"),
        description: text("description"),
        user_invocation_only: yaml_boolean(&parsed["disable-model-invocation"]) == Some(true),
        hidden_from_user: yaml_boolean(&parsed["user-invocable"]) == Some(false),
    })
}

fn repository_root(folder: &Path) -> Option<&Path> {
    folder.ancestors().find(|at| at.join(".git").exists())
}

/// `findPluginRepositoryRoot`: linked worktrees share the plugins of their common repository.
fn plugin_repository_root(folder: &Path) -> Option<PathBuf> {
    let root = repository_root(folder)?;
    let shared = || {
        let read = |path: PathBuf| {
            let text = std::fs::read_to_string(path).ok()?;
            (!text.trim().is_empty()).then(|| text.trim().to_owned())
        };
        let gitfile = std::fs::read_to_string(root.join(".git")).ok()?;
        let target = gitfile.strip_prefix("gitdir: ")?;
        let metadata = resolve(root, target.trim_end_matches(['\r', '\n']));
        let common = resolve(&metadata, &read(metadata.join("commondir"))?);
        let backlink = resolve(&metadata, &read(metadata.join("gitdir"))?);
        let linked = metadata.parent()? == common.join("worktrees")
            && std::fs::canonicalize(backlink).ok()?
                == std::fs::canonicalize(root.join(".git")).ok()?;
        linked.then(|| match common.file_name() {
            Some(name) if name == ".git" => common.parent().map(Path::to_owned),
            _ => Some(common.clone()),
        })?
    };
    Some(shared().unwrap_or_else(|| root.to_owned()))
}

/// What Claude's settings files say about skills, the later file winning.
#[derive(Default)]
struct Settings {
    /// Whether a skill is enabled, and whether only the user may invoke it.
    overrides: HashMap<String, (bool, bool)>,
    plugins: BTreeMap<String, bool>,
    managed_plugins: HashSet<String>,
    synced_plugins_hidden: bool,
    synced_skills_hidden: bool,
}

fn plugin_key(name: &str) -> String {
    name.to_lowercase()
}

impl Settings {
    fn read(config_dir: &Path, cwd: &Path) -> Self {
        let mut settings = Self::default();
        let project = cwd.join(".claude/settings.json");
        let managed = super::claude_modes::managed_settings();
        let mut paths = vec![
            config_dir.join("settings.json"),
            project.clone(),
            cwd.join(".claude/settings.local.json"),
        ];
        if let Some(root) = repository_root(cwd).filter(|root| *root != cwd) {
            paths.push(root.join(".claude/settings.local.json"));
        }
        paths.push(managed.clone());
        for path in paths {
            if let Some(file) = std::fs::read_to_string(&path)
                .ok()
                .and_then(|text| parse_lenient_json(&text))
            {
                settings.apply(&file, path == project, path == managed);
            }
        }
        settings
    }

    /// Claude drops every value of a file that holds one it does not know.
    fn apply(&mut self, file: &Value, shared: bool, managed: bool) {
        let record = |key: &str| match file.get(key) {
            None => Some(Map::new()),
            Some(value) => value.as_object().cloned(),
        };
        let overrides = record("skillOverrides").and_then(|overrides| {
            overrides
                .into_iter()
                .map(|(name, value)| match value.as_str()? {
                    "off" => Some((name, (false, false))),
                    "user-invocable-only" => Some((name, (true, true))),
                    "on" | "name-only" => Some((name, (true, false))),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
        });
        let (Some(overrides), Some(plugins)) = (overrides, record("enabledPlugins")) else {
            return;
        };
        if !file.is_object() {
            return;
        }
        self.overrides.extend(overrides);
        for (key, enabled) in plugins {
            let Some(enabled) = enabled.as_bool() else {
                // Extended formats replace lower values without enabling the plugin here.
                self.plugins.remove(&key);
                continue;
            };
            if let Some((name, _)) = key.split_once('@').filter(|_| managed) {
                self.managed_plugins.insert(plugin_key(name));
            }
            self.plugins.insert(key, enabled);
        }
        // Claude ignores these switches in shared project settings.
        self.synced_plugins_hidden |= !shared && file["syncClaudeAiPlugins"] == false;
        self.synced_skills_hidden |= !shared && file["syncClaudeAiSkills"] == false;
    }
}

/// A string or a list of strings.
fn strings(value: &Value) -> Option<Vec<String>> {
    match value {
        Value::String(one) => Some(vec![one.clone()]),
        Value::Array(many) => many
            .iter()
            .map(|one| one.as_str().map(str::to_owned))
            .collect(),
        _ => None,
    }
}

#[derive(Default)]
struct Manifest {
    name: Option<String>,
    skills: Option<Vec<String>>,
    disabled: bool,
}

/// An invalid manifest counts as none.
fn plugin_manifest(plugin: &Path) -> Manifest {
    let read = || {
        let manifest = read_json(&plugin.join(".claude-plugin/plugin.json"))?;
        let manifest = manifest.as_object()?;
        Some(Manifest {
            name: match manifest.get("name") {
                None => None,
                Some(name) => Some(name.as_str().filter(|name| !name.is_empty())?.to_owned()),
            },
            skills: match manifest.get("skills") {
                None => None,
                Some(skills) => Some(strings(skills)?),
            },
            disabled: manifest.get("defaultEnabled") == Some(&json!(false)),
        })
    };
    read().unwrap_or_default()
}

/// Declared skill folders inside the install, through symlinks too.
fn contained(install: &Path, declared: &[String]) -> Vec<PathBuf> {
    let Ok(canonical) = std::fs::canonicalize(install) else {
        return Vec::new();
    };
    declared
        .iter()
        .map(|relative| resolve(install, relative))
        .filter(|directory| directory.starts_with(install))
        .filter(|directory| {
            std::fs::canonicalize(directory).is_ok_and(|real| real.starts_with(&canonical))
        })
        .collect()
}

fn plugin_roots(
    install: &Path,
    scope: &'static str,
    prefix: &str,
    manifest: &Manifest,
    entry_skills: Option<&[String]>,
) -> Vec<Root> {
    let root = |directory: PathBuf| Root {
        directory,
        scope,
        prefix: Some(prefix.to_owned()),
        synced: false,
    };
    let default = install.join("skills");
    // A marketplace entry's list replaces the plugin's skills; `./` means skills/.
    let listed = contained(install, entry_skills.unwrap_or_default());
    if !listed.is_empty() {
        return listed
            .into_iter()
            .map(|directory| {
                root(if directory == install {
                    default.clone()
                } else {
                    directory
                })
            })
            .collect();
    }
    let mut roots = Vec::new();
    if default.exists() {
        roots.push(root(default));
    } else if manifest.skills.is_none() && install.join("SKILL.md").exists() {
        roots.push(root(install.to_owned()));
    }
    let declared = contained(install, manifest.skills.as_deref().unwrap_or_default());
    roots.extend(declared.into_iter().map(root));
    roots
}

fn sorted_names(directory: &Path) -> Vec<String> {
    let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
    let mut names: Vec<String> = entries
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// A plugin folder itself, or else the plugins with a manifest directly inside it.
fn inline_plugins(directory: PathBuf) -> Vec<PathBuf> {
    if [".claude-plugin/plugin.json", "skills", "SKILL.md"]
        .iter()
        .any(|part| directory.join(part).exists())
    {
        return vec![directory];
    }
    sorted_names(&directory)
        .into_iter()
        .map(|child| directory.join(child))
        .filter(|child| child.join(".claude-plugin/plugin.json").exists())
        .collect()
}

struct Scan<'a> {
    launch: &'a Launch,
    cwd: &'a Path,
    config_dir: PathBuf,
    /// Whether the config folder was chosen, by the instance or its environment.
    custom_home: bool,
    settings: Settings,
}

impl Scan<'_> {
    fn env(&self, name: &str) -> Option<String> {
        let own = self.launch.env.iter().rev().find(|(key, _)| key == name);
        own.map(|(_, value)| value.clone())
            .or_else(|| std::env::var(name).ok())
            .filter(|value| !value.is_empty())
    }

    /// Claude applies its settings' `env` over the inherited environment.
    fn plugin_dirs(&self) -> String {
        let mut dirs = self.env("CLAUDE_CODE_PLUGIN_DIRS").unwrap_or_default();
        for path in [
            self.config_dir.join("settings.json"),
            super::claude_modes::managed_settings(),
        ] {
            let file = std::fs::read_to_string(path).ok();
            let file = file.and_then(|text| parse_lenient_json(&text));
            let Some(Value::Object(env)) = file.map(|mut file| file["env"].take()) else {
                continue;
            };
            let known = [
                "ANTHROPIC_BASE_URL",
                "CLAUDE_CODE_ENTRYPOINT",
                "CLAUDE_CODE_PLUGIN_DIRS",
            ];
            let valid = known
                .iter()
                .all(|name| env.get(*name).is_none_or(Value::is_string));
            if let Some(value) = env["CLAUDE_CODE_PLUGIN_DIRS"].as_str().filter(|_| valid) {
                value.clone_into(&mut dirs);
            }
        }
        dirs
    }

    /// The plugins named by `--plugin-dir`, then by `CLAUDE_CODE_PLUGIN_DIRS`, and their names.
    fn inline(&self) -> (Vec<Root>, HashSet<String>) {
        let arguments = self.launch.launch_args.plugin_directories();
        let arguments = arguments
            .into_iter()
            .filter(|directory| !directory.is_empty());
        // Claude skips relative entries of the variable rather than resolving them.
        let dirs = self.plugin_dirs();
        let variable = dirs
            .split(':')
            .map(|entry| super::codex::expand_home(entry.trim()))
            .filter(|directory| directory.starts_with('/'));
        let directories = arguments
            .map(|directory| resolve(self.cwd, directory))
            .chain(variable.map(|directory| resolve(self.cwd, &directory)));
        let (mut roots, mut names, mut seen) = (Vec::new(), HashSet::new(), HashSet::new());
        for install in directories.flat_map(inline_plugins) {
            if !seen.insert(install.clone()) {
                continue;
            }
            let manifest = plugin_manifest(&install);
            let folder = install.file_name().unwrap_or_default().to_string_lossy();
            let prefix = manifest.name.clone().unwrap_or(folder.into_owned());
            let enabled = self.settings.plugins.get(&format!("{prefix}@inline"));
            // Managed entries lock the name against inline copies.
            if !enabled.copied().unwrap_or(!manifest.disabled)
                || self.settings.managed_plugins.contains(&plugin_key(&prefix))
            {
                continue;
            }
            names.insert(plugin_key(&prefix));
            roots.extend(plugin_roots(&install, "user", &prefix, &manifest, None));
        }
        (roots, names)
    }

    /// The `<org>_<account>` folder Claude syncs the signed-in account's claude.ai files into.
    fn synced_bucket(&self) -> Option<String> {
        let config = if self.custom_home {
            self.config_dir.join(".claude.json")
        } else {
            PathBuf::from(super::codex::expand_home("~/.claude.json"))
        };
        let account = read_json(&config)
            .map(|mut config| config["oauthAccount"].take())
            .filter(Value::is_object);
        let organization = self.env("CLAUDE_CODE_ORGANIZATION_UUID").or_else(|| {
            let organization = account.as_ref()?["organizationUuid"].as_str()?;
            Some(organization.to_owned())
        })?;
        // A stored login names its own account; an injected token uses the environment's.
        let user = match &account {
            Some(account) if self.env("CLAUDE_CODE_OAUTH_TOKEN").is_none() => {
                account["accountUuid"].as_str()?.to_owned()
            }
            _ => self
                .env("CLAUDE_CODE_ACCOUNT_UUID")
                .filter(|id| ACCOUNT_ID.is_match(id))
                .unwrap_or_else(|| "unbound".to_owned()),
        };
        let valid =
            ACCOUNT_ID.is_match(&organization) && (user == "unbound" || ACCOUNT_ID.is_match(&user));
        valid.then(|| format!("{organization}_{user}").to_lowercase())
    }

    /// A synced folder of the account, once Claude marked it complete.
    fn synced(&self, kind: &str) -> Option<PathBuf> {
        let folder = self.config_dir.join(kind).join("synced");
        if !folder.exists() {
            return None;
        }
        let bucket = self.synced_bucket()?;
        folder
            .join(format!(".bucket-{bucket}"))
            .exists()
            .then(|| folder.join(bucket))
    }

    fn installed_plugins(&self, inline: &HashSet<String>) -> Vec<Root> {
        let plugins = match self.env("CLAUDE_CODE_PLUGIN_CACHE_DIR") {
            Some(directory) => resolve(self.cwd, &super::codex::expand_home(&directory)),
            None => self.config_dir.join("plugins"),
        };
        let installed = read_json(&plugins.join("installed_plugins.json"))
            .and_then(|file| file["plugins"].as_object().cloned())
            .filter(|plugins| plugins.values().all(Value::is_array))
            .unwrap_or_default();
        let mut marketplaces = Marketplaces {
            known: read_json(&plugins.join("known_marketplaces.json")).unwrap_or_default(),
            read: HashMap::new(),
        };
        // The CLI's own folder has its symlinks resolved; recorded project paths do not.
        let workspace = std::fs::canonicalize(self.cwd).unwrap_or_else(|_| self.cwd.to_owned());
        let repository = plugin_repository_root(&workspace);
        let mut repositories: HashMap<PathBuf, Option<PathBuf>> = HashMap::new();
        let mut claimed = inline.clone();
        let mut roots = Vec::new();
        let mut installed: Vec<(String, Value)> = installed.into_iter().collect();
        installed.sort_by(|(left, _), (right, _)| left.cmp(right));
        for (key, records) in installed {
            if self.settings.plugins.get(&key) != Some(&true) {
                continue;
            }
            let applicable: Vec<(&str, PathBuf)> = records
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|record| {
                    let scope = record["scope"].as_str()?;
                    let install = record["installPath"].as_str().filter(|p| !p.is_empty())?;
                    let project = match record.get("projectPath") {
                        None => None,
                        Some(path) => Some(path.as_str().filter(|path| !path.is_empty())?),
                    };
                    let applies = match scope {
                        "user" | "managed" => true,
                        "project" | "local" => {
                            let project = resolve(self.cwd, project?);
                            project == workspace
                                || (repository.is_some()
                                    && *repositories
                                        .entry(project.clone())
                                        .or_insert_with(|| plugin_repository_root(&project))
                                        == repository)
                        }
                        _ => false,
                    };
                    applies.then(|| (scope, resolve(self.cwd, install)))
                })
                .collect();
            let existing = applicable.iter().find(|(_, install)| install.exists());
            let Some((scope, install)) = existing.or(applicable.first()) else {
                continue;
            };
            let scope = match *scope {
                "user" | "managed" => "user",
                _ => "project",
            };
            let (live, entry_skills) = key
                .rsplit_once('@')
                .filter(|(plugin, _)| !plugin.is_empty())
                .map(|(plugin, marketplace)| marketplaces.entry(marketplace, plugin))
                .unwrap_or_default();
            let live = live.filter(|live| live.exists());
            let install = live.as_ref().unwrap_or(install);
            let manifest = plugin_manifest(install);
            let folder = key.split('@').next().unwrap_or_default();
            let prefix = manifest.name.as_deref().unwrap_or(folder);
            if prefix.is_empty() || inline.contains(&plugin_key(prefix)) {
                continue;
            }
            // A record whose install is gone loads nothing and claims no namespace.
            if existing.is_some() {
                claimed.insert(plugin_key(prefix));
            }
            let skills = entry_skills.as_deref();
            roots.extend(plugin_roots(install, scope, prefix, &manifest, skills));
        }
        if !self.settings.synced_plugins_hidden
            && let Some(bucket) = self.synced("plugins")
        {
            roots.extend(self.synced_plugins(&bucket, claimed));
        }
        roots
    }

    fn synced_plugins(&self, bucket: &Path, mut claimed: HashSet<String>) -> Vec<Root> {
        let manifest = read_json(&bucket.join("manifest.json")).unwrap_or_default();
        let mut roots = Vec::new();
        for row in manifest["plugins"].as_array().into_iter().flatten() {
            let (Some(_), Some(name)) = (row["pluginId"].as_str(), row["name"].as_str()) else {
                continue;
            };
            let generation = match row.get("generation") {
                None => None,
                Some(generation) => match generation.as_f64() {
                    Some(generation) => Some(generation).filter(|n| n.fract() == 0.0 && *n >= 2.0),
                    None => continue,
                },
            };
            // Claude's folder for the row.
            let folder = name.replace(['<', '>', ':', '"', '|', '?', '*', '\\', '/'], "_");
            let folder = folder.trim_end_matches(['.', ' ']);
            if folder.is_empty() || folder.starts_with('.') {
                continue;
            }
            let plugin = bucket.join(match generation {
                Some(generation) => format!("{folder}~g{generation}"),
                None => folder.to_owned(),
            });
            let manifest = plugin_manifest(&plugin);
            let prefix = manifest.name.as_deref().unwrap_or(folder);
            let disabled = self.settings.plugins.iter().any(|(key, enabled)| {
                let synced = key.strip_suffix("@synced");
                !enabled && synced.is_some_and(|name| plugin_key(name) == plugin_key(prefix))
            });
            // An installed plugin, then the first synced row, holds the namespace.
            if !disabled && claimed.insert(plugin_key(prefix)) {
                roots.extend(plugin_roots(&plugin, "user", prefix, &manifest, None));
            }
        }
        roots
    }

    /// Managed skills, the user's, the project's, then synced ones and those of plugins.
    fn roots(&self) -> Vec<Root> {
        let skills = |folder: &Path| folder.join(".claude/skills");
        let mut roots = Vec::new();
        if let Some(managed) = super::claude_modes::managed_settings().parent() {
            roots.push(Root::local(skills(managed), "user"));
        }
        roots.push(Root::local(self.config_dir.join("skills"), "user"));
        roots.push(Root::local(skills(self.cwd), "project"));
        for directory in self.launch.launch_args.directories() {
            if !directory.is_empty() {
                let directory = resolve(self.cwd, directory);
                roots.push(Root::local(skills(&directory), "project"));
            }
        }
        if !self.settings.synced_skills_hidden
            && let Some(directory) = self.synced("skills")
        {
            roots.push(Root {
                directory,
                scope: "user",
                prefix: Some(SYNCED_PREFIX.to_owned()),
                synced: true,
            });
        }
        let (inline, names) = self.inline();
        roots.extend(inline);
        roots.extend(self.installed_plugins(&names));
        roots
    }
}

type MarketplaceEntry = (Option<PathBuf>, Option<Vec<String>>);

struct Marketplaces {
    known: Value,
    /// A marketplace's own folder, when it is one, and its entries.
    read: HashMap<String, (Option<PathBuf>, Vec<Value>)>,
}

impl Marketplaces {
    /// Where Claude loads a plugin from instead of its install, and the skills its entry lists.
    fn entry(&mut self, marketplace: &str, plugin: &str) -> MarketplaceEntry {
        let known = &self.known[marketplace];
        let (directory, entries) = self.read.entry(marketplace.to_owned()).or_insert_with(|| {
            let Some(location) = known["installLocation"]
                .as_str()
                .filter(|at| !at.is_empty())
            else {
                return (None, Vec::new());
            };
            let manifest = Path::new(location).join(".claude-plugin/marketplace.json");
            let entries = read_json(&manifest)
                .and_then(|manifest| manifest["plugins"].as_array().cloned())
                .unwrap_or_default();
            let local = known["source"]["source"] == "directory";
            (local.then(|| PathBuf::from(location)), entries)
        });
        let entry = entries.iter().find(|entry| {
            entry["name"] == plugin && entry.get("skills").is_none_or(|s| strings(s).is_some())
        });
        let Some((entry, source)) =
            entry.and_then(|entry| Some((entry, entry["source"].as_str()?)))
        else {
            return (None, None);
        };
        let live = directory
            .as_ref()
            .map(|directory| (resolve(directory, "."), resolve(directory, source)))
            .filter(|(directory, live)| live.starts_with(directory))
            .map(|(_, live)| live);
        // Claude applies an entry's list only when its source is the marketplace itself.
        let at_root = source
            .split(['/', '\\'])
            .all(|part| matches!(part, "" | "."));
        let skills = strings(&entry["skills"]).filter(|_| at_root);
        (live, skills)
    }
}

/// The skills of `cwd`, by name; the first of a name wins.
pub(super) fn discover(launch: &Launch, cwd: &Path) -> Vec<Value> {
    let chosen = launch
        .env
        .iter()
        .rev()
        .find(|(name, _)| name == "CLAUDE_CONFIG_DIR")
        .map(|(_, value)| value.clone())
        .or_else(|| std::env::var("CLAUDE_CONFIG_DIR").ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let config_dir = match &chosen {
        Some(directory) => resolve(cwd, directory),
        None => PathBuf::from(super::codex::expand_home("~/.claude")),
    };
    let scan = Scan {
        launch,
        cwd,
        settings: Settings::read(&config_dir, cwd),
        config_dir,
        custom_home: chosen.is_some(),
    };
    let mut skills: Vec<(String, Value)> = Vec::new();
    for root in scan.roots() {
        let single = root.prefix.is_some() && root.directory.join("SKILL.md").exists();
        let entries = if single {
            let folder = root.directory.file_name().unwrap_or_default();
            vec![folder.to_string_lossy().into_owned()]
        } else {
            sorted_names(&root.directory)
        };
        for entry in entries {
            let path = if single {
                root.directory.join("SKILL.md")
            } else {
                root.directory.join(&entry).join("SKILL.md")
            };
            let Some(about) = std::fs::read(&path)
                .ok()
                .and_then(|contents| frontmatter(&String::from_utf8_lossy(&contents)))
            else {
                continue;
            };
            let folder = entry.trim();
            if folder.is_empty() {
                continue;
            }
            let Some(name) = skill_name(&root, &entry, single, about.name.as_deref()) else {
                continue;
            };
            if skills.iter().any(|(known, _)| *known == name) {
                continue;
            }
            // A plugin's skills ignore the overrides; synced ones go by either name.
            let overrides = &scan.settings.overrides;
            let (enabled, user_only) = match &root.prefix {
                None => overrides.get(&name),
                Some(_) if root.synced => overrides.get(&name).or_else(|| overrides.get(folder)),
                Some(_) => None,
            }
            .copied()
            .unwrap_or((true, false));
            let mut skill = json!({"name": name, "path": path, "enabled": enabled,
                "scope": root.scope});
            if let Some(description) = about.description {
                skill["description"] = json!(description);
            }
            if about.user_invocation_only || user_only {
                skill["userInvocationOnly"] = json!(true);
            }
            if about.hidden_from_user {
                skill["userInvocable"] = json!(false);
            }
            skills.push((name, skill));
        }
    }
    skills.sort_by(|(left, _), (right, _)| crate::orchestration::locale_compare(left, right));
    skills.into_iter().map(|(_, skill)| skill).collect()
}

/// The name Claude gives a skill, unless it refuses it or the composer cannot write it.
fn skill_name(root: &Root, entry: &str, single: bool, declared: Option<&str>) -> Option<String> {
    let folder = entry.trim();
    let Some(prefix) = &root.prefix else {
        let reserved = |name: &str| {
            let name = name.to_lowercase();
            name == SYNCED_PREFIX || name.starts_with(&format!("{SYNCED_PREFIX}:"))
        };
        return (!reserved(folder) && !declared.is_some_and(reserved)).then(|| folder.to_owned());
    };
    let name = if root.synced {
        format!("{prefix}:{entry}")
    } else {
        // Only a single SKILL.md goes by its name field.
        let declared = declared.filter(|_| single);
        let bare = declared.map(|name| name.strip_prefix(&format!("{prefix}:")).unwrap_or(name));
        let bare = bare.filter(|name| !name.is_empty()).unwrap_or(entry);
        let safe = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
        let bare: String = bare
            .chars()
            .map(|c| if safe(c) { c } else { '-' })
            .collect();
        format!("{prefix}:{bare}")
    };
    let mention = super::cursor_skills::mentions(&format!("${name}"));
    mention
        .first()
        .is_some_and(|(_, _, mentioned)| *mentioned == name)
        .then_some(name)
}
