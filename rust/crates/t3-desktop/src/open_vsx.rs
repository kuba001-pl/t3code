//! Colour themes from Open VSX (`apps/web/src/openVsxThemes.ts`): searching the registry and
//! reading a theme extension's package. A package is untrusted: its size, checksum, ZIP
//! directory, licence and paths are checked before any theme in it is read.

use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::time::Duration;

use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::theme_import::{self as import, jsonc};

const API: &str = "https://open-vsx.org/api";
const MAX_VSIX_BYTES: usize = 20 * 1024 * 1024;
const MAX_SEARCH_BYTES: usize = 512 * 1024;
const MAX_DETAIL_BYTES: usize = 256 * 1024;
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_THEME_BYTES: usize = 256 * 1024;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ZIP_ENTRIES: usize = 5_000;
const MAX_UNCOMPRESSED_BYTES: u64 = 100 * 1024 * 1024;
const MAX_COMPRESSION_RATIO: u64 = 200;
const MAX_THEMES: usize = 40;
const MAX_INCLUDE_DEPTH: usize = 8;
const MAX_PATH: usize = 1_024;
const MAX_COLOR_LENGTH: usize = 128;
const MAX_TOKEN_RULES: usize = 2_000;
const LICENSES: [&str; 9] = [
    "0BSD",
    "Apache-2.0",
    "BSD-2-Clause",
    "BSD-3-Clause",
    "CC0-1.0",
    "ISC",
    "MIT",
    "MPL-2.0",
    "Unlicense",
];
const UNSUPPORTED: &str = "That extension package has an invalid ZIP directory.";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Sort {
    Downloads,
    Rating,
    Newest,
    Relevance,
}

impl Sort {
    pub const ALL: [Self; 4] = [Self::Downloads, Self::Rating, Self::Newest, Self::Relevance];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Downloads => "Most downloaded",
            Self::Rating => "Best rated",
            Self::Newest => "Newest",
            Self::Relevance => "Most relevant",
        }
    }

    const fn key(self) -> &'static str {
        match self {
            Self::Downloads => "downloadCount",
            Self::Rating => "rating",
            Self::Newest => "timestamp",
            Self::Relevance => "relevance",
        }
    }
}

#[derive(Clone)]
pub struct Extension {
    pub id: String,
    pub collection: String,
    pub name: String,
    pub publisher: String,
    pub description: String,
    pub downloads: f64,
    pub icon_url: Option<String>,
    pub source_url: Option<String>,
    manifest_url: String,
    checksum_url: String,
    package_url: String,
    version: String,
    license: String,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn short_hash(value: &str) -> String {
    hex(&Sha256::digest(value.as_bytes())[..6])
}

fn theme_id(extension: &str, source: &str) -> String {
    format!("ovx-theme-{}", short_hash(&format!("{extension}:{source}")))
}

fn collection_id(extension: &str) -> String {
    let id = format!("open-vsx:{}", extension.to_lowercase());
    let plain = id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".:-".contains(&b));
    if plain {
        id
    } else {
        format!("open-vsx:{}", short_hash(extension))
    }
}

fn trusted_url(value: &Value) -> Option<String> {
    let url = url::Url::parse(value.as_str()?).ok()?;
    (url.scheme() == "https" && url.host_str() == Some("open-vsx.org")).then(|| url.to_string())
}

fn public_url(value: &Value) -> Option<String> {
    let text = value.as_str().or_else(|| value["url"].as_str())?;
    let url = url::Url::parse(text).ok()?;
    (url.scheme() == "https" && url.username().is_empty() && url.password().is_none())
        .then(|| url.to_string())
}

fn contributions(manifest: &Value) -> Vec<&Value> {
    manifest["contributes"]["themes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|theme| theme.is_object())
        .collect()
}

fn licensed(manifest: &Value, license: &str) -> bool {
    manifest["license"]
        .as_str()
        .is_some_and(|text| text.trim().eq_ignore_ascii_case(license))
}

/// `extensionFromDetail`; `Ok(None)` is a licence themes may not be imported under.
fn extension(detail: &Value) -> Result<Option<Extension>, String> {
    let text = |key: &str| {
        detail[key]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let files = &detail["files"];
    let read = || {
        let (publisher, name) = (text("namespace")?, text("name")?);
        let id = format!("{publisher}.{name}");
        Some(Extension {
            collection: collection_id(&id),
            id,
            name: text("displayName").unwrap_or(name),
            publisher,
            description: detail["description"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            downloads: detail["downloadCount"].as_f64().unwrap_or(0.),
            icon_url: trusted_url(&files["icon"]),
            source_url: ["repository", "homepage", "url"]
                .iter()
                .find_map(|key| public_url(&detail[*key])),
            manifest_url: trusted_url(&files["manifest"])?,
            checksum_url: trusted_url(&files["sha256"])?,
            package_url: trusted_url(&files["download"])?,
            version: text("version")?,
            license: text("license").unwrap_or_default(),
        })
    };
    let extension = read().ok_or("Open VSX returned malformed theme details.")?;
    Ok(LICENSES
        .contains(&extension.license.as_str())
        .then_some(extension))
}

fn offline(_: reqwest::Error) -> String {
    "Open VSX could not be reached.".into()
}

/// `readCappedResponse`: stops as soon as a response is over `limit`.
async fn capped(
    mut response: reqwest::Response,
    limit: usize,
    too_large: &str,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(too_large.into());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(offline)? {
        if bytes.len() + chunk.len() > limit {
            return Err(too_large.into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn get(
    client: &reqwest::Client,
    url: &str,
    limit: usize,
    unavailable: &str,
    too_large: &str,
) -> Result<Vec<u8>, String> {
    let response = client.get(url).send().await.map_err(offline)?;
    if !response.status().is_success() {
        return Err(unavailable.into());
    }
    capped(response, limit, too_large).await
}

fn object(source: &str, what: &str) -> Result<Value, String> {
    jsonc(source.trim_start_matches('\u{feff}'))
        .filter(Value::is_object)
        .ok_or_else(|| format!("{what} is not valid JSON."))
}

async fn timed<T>(work: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::time::timeout(SEARCH_TIMEOUT, work)
        .await
        .unwrap_or_else(|_| Err("Open VSX took too long to respond.".into()))
}

/// One result's details, once its manifest and package say it can be imported.
async fn detail(
    client: &reqwest::Client,
    namespace: &str,
    name: &str,
) -> Result<Option<Extension>, String> {
    let mut url = url::Url::parse(API).map_err(|error| error.to_string())?;
    if let Ok(mut path) = url.path_segments_mut() {
        path.push(namespace).push(name);
    }
    let bytes = get(
        client,
        url.as_str(),
        MAX_DETAIL_BYTES,
        "Open VSX theme details are unavailable.",
        "Open VSX returned an unexpectedly large detail response.",
    )
    .await?;
    let unreadable = "Open VSX returned unreadable theme details.";
    let value = serde_json::from_slice::<Value>(&bytes).map_err(|_| unreadable)?;
    let Some(found) = extension(&value)? else {
        return Ok(None);
    };
    let (manifest, package) = futures_util::future::join(
        get(
            client,
            &found.manifest_url,
            MAX_MANIFEST_BYTES,
            unreadable,
            unreadable,
        ),
        client.head(&found.package_url).send(),
    )
    .await;
    let (manifest, package) = (manifest?, package.map_err(offline)?);
    let too_large = package
        .headers()
        .get("content-length")
        .and_then(|length| length.to_str().ok()?.parse::<usize>().ok())
        .is_some_and(|length| length > MAX_VSIX_BYTES);
    if !package.status().is_success() || too_large {
        return Ok(None);
    }
    let manifest = object(&String::from_utf8_lossy(&manifest), "Extension manifest")?;
    let usable = !contributions(&manifest).is_empty() && licensed(&manifest, &found.license);
    Ok(usable.then_some(found))
}

/// `searchOpenVsxThemes`: up to eight themes that can be imported.
pub async fn search(query: String, sort: Sort) -> Result<Vec<Extension>, String> {
    let client = t3_client::http::client();
    let mut url = url::Url::parse(&format!("{API}/-/search")).map_err(|error| error.to_string())?;
    url.query_pairs_mut()
        .append_pair("query", &query)
        .append_pair("category", "Themes")
        .append_pair("sortBy", sort.key())
        .append_pair("sortOrder", "desc")
        .append_pair("size", "16");
    let bytes = timed(get(
        &client,
        url.as_str(),
        MAX_SEARCH_BYTES,
        "Open VSX search is unavailable right now.",
        "Open VSX returned an unexpectedly large response.",
    ))
    .await?;
    let answer = serde_json::from_slice::<Value>(&bytes)
        .map_err(|_| "Open VSX returned an unreadable response.")?;
    let found = answer["extensions"]
        .as_array()
        .ok_or("Open VSX returned an unreadable search response.")?;
    let names: Vec<(&str, &str)> = found
        .iter()
        .filter_map(|item| Some((item["namespace"].as_str()?, item["name"].as_str()?)))
        .filter(|(namespace, name)| !namespace.is_empty() && !name.is_empty())
        .take(16)
        .collect();
    let details = futures_util::future::join_all(
        names
            .iter()
            .map(|(namespace, name)| timed(detail(&client, namespace, name))),
    )
    .await;
    if !names.is_empty() && details.iter().all(Result::is_err) {
        return Err("Open VSX theme details are unavailable right now.".into());
    }
    Ok(details
        .into_iter()
        .filter_map(|result| result.ok().flatten())
        .take(8)
        .collect())
}

/// `normalizePackagePath`: `path`, named from `from`, inside the package's `extension/`.
fn package_path(path: &str, from: &str) -> Result<String, String> {
    let drive = path.as_bytes().get(1) == Some(&b':')
        && path.starts_with(|first: char| first.is_ascii_alphabetic());
    if path.len() > MAX_PATH || path.contains('\0') || path.starts_with('/') || drive {
        return Err("Theme path is not a safe relative package path.".into());
    }
    let mut segments: Vec<&str> = from.split('/').collect();
    segments.pop();
    for segment in path.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." if segments.len() <= 1 => {
                return Err("Theme path escapes the extension package.".into());
            }
            ".." => {
                segments.pop();
            }
            segment => segments.push(segment),
        }
    }
    if segments.first() != Some(&"extension") {
        segments.insert(0, "extension");
    }
    Ok(segments.join("/"))
}

struct Entry {
    method: u16,
    compressed: usize,
    uncompressed: usize,
    header: usize,
}

/// A package's files, by the ZIP directory at its end.
struct Package {
    bytes: Vec<u8>,
    entries: HashMap<String, Entry>,
}

fn u16_at(bytes: &[u8], at: usize) -> Option<usize> {
    let pair = bytes.get(at..at + 2)?;
    Some(usize::from(u16::from_le_bytes(pair.try_into().ok()?)))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<usize> {
    let word = bytes.get(at..at + 4)?;
    usize::try_from(u32::from_le_bytes(word.try_into().ok()?)).ok()
}

impl Package {
    fn open(bytes: Vec<u8>) -> Result<Self, String> {
        const END: usize = 0x0605_4b50;
        const FILE: usize = 0x0201_4b50;
        const WIDE: usize = 0xffff_ffff;
        let last = bytes.len().checked_sub(22);
        let end = last
            .and_then(|last| {
                (bytes.len().saturating_sub(65_557)..=last)
                    .rev()
                    .find(|at| {
                        u32_at(&bytes, *at) == Some(END)
                            && u16_at(&bytes, at + 20).map(|comment| at + 22 + comment)
                                == Some(bytes.len())
                    })
            })
            .ok_or("That extension package has no ZIP directory.")?;
        let size = u32_at(&bytes, end + 12).ok_or(UNSUPPORTED)?;
        let mut at = u32_at(&bytes, end + 16).ok_or(UNSUPPORTED)?;
        if at + size != end {
            return Err(UNSUPPORTED.into());
        }
        let mut entries = HashMap::new();
        let (mut count, mut total) = (0, 0_u64);
        while at < end {
            if at + 46 > end || u32_at(&bytes, at) != Some(FILE) {
                return Err(UNSUPPORTED.into());
            }
            count += 1;
            if count > MAX_ZIP_ENTRIES {
                return Err("That extension package has too many files.".into());
            }
            let half = |offset: usize| u16_at(&bytes, at + offset).ok_or(UNSUPPORTED);
            let word = |offset: usize| u32_at(&bytes, at + offset).ok_or(UNSUPPORTED);
            let (compressed, uncompressed) = (word(20)?, word(24)?);
            if compressed == WIDE || uncompressed == WIDE {
                return Err("That extension package has unsupported ZIP64 metadata.".into());
            }
            total += uncompressed as u64;
            if total > MAX_UNCOMPRESSED_BYTES {
                return Err("That extension package expands beyond the safe import limit.".into());
            }
            if uncompressed as u64 > compressed as u64 * MAX_COMPRESSION_RATIO {
                return Err("That extension package has an unsafe compression ratio.".into());
            }
            let name_end = at + 46 + half(28)?;
            let name = bytes.get(at + 46..name_end).ok_or(UNSUPPORTED)?;
            let name = String::from_utf8_lossy(name).into_owned();
            let broken = "That Open VSX extension package could not be opened.";
            if name.starts_with('/') || name.split(['/', '\\']).any(|part| part == "..") {
                package_path(&name, "extension/").map_err(|_| broken)?;
            }
            // Bit 0 is encryption.
            if half(8)? & 1 != 0 {
                return Err(broken.into());
            }
            entries.insert(
                name,
                Entry {
                    method: half(10)? as u16,
                    compressed,
                    uncompressed,
                    header: word(42)?,
                },
            );
            at = name_end + half(30)? + half(32)?;
        }
        if at != end {
            return Err(UNSUPPORTED.into());
        }
        Ok(Self { bytes, entries })
    }

    /// `readZipText`.
    fn text(&self, path: &str, what: &str) -> Result<String, String> {
        let entry = self
            .entries
            .get(path)
            .ok_or_else(|| format!("{what} is missing from the extension package."))?;
        if entry.uncompressed > MAX_THEME_BYTES {
            return Err(format!("{what} is too large."));
        }
        let unreadable = || format!("{what} could not be read.");
        let data = (|| {
            let name = u16_at(&self.bytes, entry.header + 26)?;
            let extra = u16_at(&self.bytes, entry.header + 28)?;
            let start = entry.header + 30 + name + extra;
            self.bytes.get(start..start + entry.compressed)
        })()
        .ok_or_else(unreadable)?;
        let mut text = Vec::new();
        let limit = MAX_THEME_BYTES as u64 + 1;
        match entry.method {
            0 => data.take(limit).read_to_end(&mut text),
            8 => flate2::read::DeflateDecoder::new(data)
                .take(limit)
                .read_to_end(&mut text),
            _ => return Err(unreadable()),
        }
        .map_err(|_| unreadable())?;
        if text.len() > MAX_THEME_BYTES {
            return Err(format!("{what} is too large."));
        }
        Ok(String::from_utf8_lossy(&text).into_owned())
    }
}

/// `parseTextMateTokenColors`: the rules of a `.tmTheme` property list.
fn text_mate_rules(source: &str) -> Result<Vec<Value>, String> {
    fn value(node: roxmltree::Node) -> Value {
        let children: Vec<_> = node
            .children()
            .filter(roxmltree::Node::is_element)
            .collect();
        match node.tag_name().name() {
            "dict" => Value::Object(
                children
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .filter(|pair| pair[0].tag_name().name() == "key")
                    .map(|pair| {
                        (
                            pair[0].text().unwrap_or_default().to_owned(),
                            value(pair[1]),
                        )
                    })
                    .collect(),
            ),
            "array" => children.into_iter().map(value).collect(),
            "string" => Value::from(node.text().unwrap_or_default()),
            _ => Value::Null,
        }
    }
    let options = roxmltree::ParsingOptions {
        // Property lists name Apple's DTD.
        allow_dtd: true,
        ..Default::default()
    };
    let invalid = "not a TextMate theme";
    let document = roxmltree::Document::parse_with_options(source, options).map_err(|_| invalid)?;
    let root = document.root_element();
    let theme = (root.tag_name().name() == "plist")
        .then(|| root.first_element_child())
        .flatten()
        .map(value)
        .ok_or(invalid)?;
    let mut rules = theme["settings"].as_array().cloned().ok_or(invalid)?;
    rules.truncate(MAX_TOKEN_RULES);
    Ok(rules)
}

struct Loader<'a> {
    package: &'a Package,
    themes: HashMap<String, Value>,
    token_files: HashMap<String, Vec<Value>>,
    files: usize,
}

impl Loader<'_> {
    fn count(&mut self) -> Result<(), String> {
        self.files += 1;
        if self.files > MAX_THEMES * MAX_INCLUDE_DEPTH {
            return Err("That extension references too many theme files.".into());
        }
        Ok(())
    }

    /// `loadThemeObject`: a theme file with its `include`s and token file resolved.
    fn theme(&mut self, path: &str, above: &HashSet<String>) -> Result<Value, String> {
        if above.len() >= MAX_INCLUDE_DEPTH {
            return Err("Theme includes are nested too deeply.".into());
        }
        if above.contains(path) {
            return Err("Theme includes contain a cycle.".into());
        }
        if let Some(theme) = self.themes.get(path) {
            return Ok(theme.clone());
        }
        self.count()?;
        let file = object(&self.package.text(path, path)?, path)?;
        let mut colors: Map<String, Value> = file["colors"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(_, color)| {
                color
                    .as_str()
                    .is_some_and(|color| color.encode_utf16().count() <= MAX_COLOR_LENGTH)
            })
            .map(|(key, color)| (key.clone(), color.clone()))
            .collect();
        let rules = match &file["tokenColors"] {
            Value::Array(rules) => Some(rules.iter().take(MAX_TOKEN_RULES).cloned().collect()),
            Value::String(name) if !name.trim().is_empty() => {
                let rules = self.token_file(&package_path(name, path)?)?;
                // VS Code turns a token file's unscoped rule into the editor's foreground.
                let unscoped = rules.iter().rfind(|rule| {
                    !rule["scope"]
                        .as_str()
                        .is_some_and(|scope| !scope.is_empty())
                        && !rule["scope"].is_array()
                        && rule["settings"].is_object()
                });
                if let Some(ink) = unscoped
                    .and_then(|rule| rule["settings"]["foreground"].as_str())
                    .filter(|ink| ink.encode_utf16().count() <= MAX_COLOR_LENGTH)
                {
                    colors.insert("editor.foreground".into(), Value::from(ink));
                }
                Some(rules)
            }
            _ => None,
        };
        let theme = if let Some(include) = file["include"].as_str() {
            let include = package_path(include, path)?;
            let mut above = above.clone();
            above.insert(path.to_owned());
            let base = self.theme(&include, &above)?;
            let mut merged = base["colors"].as_object().cloned().unwrap_or_default();
            merged.extend(colors);
            // Later rules win ties, so the including theme's follow its base's.
            let mut all = base["tokenColors"].as_array().cloned().unwrap_or_default();
            all.extend(rules.unwrap_or_default());
            json!({"colors": merged, "tokenColors": all})
        } else if let Some(rules) = rules {
            json!({"colors": colors, "tokenColors": rules})
        } else {
            json!({"colors": colors})
        };
        self.themes.insert(path.to_owned(), theme.clone());
        Ok(theme)
    }

    fn token_file(&mut self, path: &str) -> Result<Vec<Value>, String> {
        if let Some(rules) = self.token_files.get(path) {
            return Ok(rules.clone());
        }
        self.count()?;
        let rules = text_mate_rules(&self.package.text(path, path)?)?;
        self.token_files.insert(path.to_owned(), rules.clone());
        Ok(rules)
    }
}

/// A checked package's themes, light and dark halves joined, as one collection.
fn themes(extension: &Extension, bytes: Vec<u8>) -> Result<Vec<Value>, String> {
    let package = Package::open(bytes)?;
    let manifest = object(
        &package.text("extension/package.json", "Extension manifest")?,
        "Extension manifest",
    )?;
    let named = |key: &str| manifest[key].as_str().unwrap_or_default().to_lowercase();
    if named("publisher") != extension.publisher.to_lowercase()
        || format!("{}.{}", named("publisher"), named("name")) != extension.id.to_lowercase()
        || manifest["version"] != extension.version.as_str()
    {
        return Err("That extension package does not match the selected Open VSX theme.".into());
    }
    if !licensed(&manifest, &extension.license) {
        return Err("That extension package does not match its advertised license.".into());
    }
    let mut loader = Loader {
        package: &package,
        themes: HashMap::new(),
        token_files: HashMap::new(),
        files: 0,
    };
    let mut read = Vec::new();
    for contribution in checked_contributions(&manifest)? {
        let one = || -> Result<(Value, String), String> {
            let path = contribution["path"].as_str().ok_or("no theme path")?;
            let path = package_path(path, "extension/")?;
            let mut theme = loader.theme(&path, &HashSet::new())?;
            let label = contribution["label"]
                .as_str()
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(&extension.name);
            theme["displayName"] = Value::from(label);
            match contribution["uiTheme"].as_str() {
                Some("vs") => theme["type"] = Value::from("light"),
                Some("vs-dark") => theme["type"] = Value::from("dark"),
                Some(high @ ("hc-black" | "hc-light")) => theme["type"] = Value::from(high),
                _ => {}
            }
            if !import::is_vs_code(&theme) {
                return Err("not a VS Code color theme".into());
            }
            Ok((import::parse_vs_code(&theme)?, path))
        };
        let mut one = one;
        read.push(one().map_err(
            |_| "One or more color themes in that extension could not be imported safely.",
        )?);
    }
    let owner = extension.id.to_lowercase();
    // A file named by several contributions still gives each its own id.
    let mut uses: HashMap<String, usize> = HashMap::new();
    let sources: Vec<String> = read
        .iter()
        .map(|(_, path)| {
            let use_of = uses.entry(path.clone()).or_default();
            *use_of += 1;
            match *use_of {
                1 => path.clone(),
                again => format!("{path}\0{}", again - 1),
            }
        })
        .collect();
    let entries = read
        .into_iter()
        .map(|(theme, path)| (theme, path.rsplit('/').next().map(str::to_owned)))
        .collect();
    let mut resolved = import::resolve_collisions(entries);
    for (theme, source) in resolved.iter_mut().zip(&sources) {
        theme["id"] = Value::from(theme_id(&owner, source));
    }
    let paired = import::pair(
        resolved,
        Some(&|light, dark| {
            let mut ids = [&light["id"], &dark["id"]].map(|id| id.as_str().unwrap_or_default());
            ids.sort_unstable();
            theme_id(&owner, &ids.join(":"))
        }),
    );
    let label = import::truncate(&extension.name).trim();
    let label = if label.is_empty() {
        extension
            .collection
            .get(..48)
            .unwrap_or(&extension.collection)
    } else {
        label
    };
    let collection = json!({"id": extension.collection, "label": label});
    let mut themes =
        import::resolve_collisions(paired.into_iter().map(|theme| (theme, None)).collect());
    for theme in &mut themes {
        theme["collection"] = collection.clone();
    }
    Ok(themes)
}

fn checked_contributions(manifest: &Value) -> Result<Vec<&Value>, String> {
    let themes = contributions(manifest);
    if themes.is_empty() {
        return Err("That extension does not contain color themes.".into());
    }
    if themes.len() > MAX_THEMES {
        return Err("That extension contains too many color themes to import safely.".into());
    }
    Ok(themes)
}

/// `importOpenVsxThemeExtension`.
pub async fn import(extension: Extension) -> Result<Vec<Value>, String> {
    let client = t3_client::http::client();
    let manifest = get(
        &client,
        &extension.manifest_url,
        MAX_MANIFEST_BYTES,
        "That Open VSX extension has no readable manifest.",
        "That Open VSX extension manifest is too large.",
    )
    .await?;
    checked_contributions(&object(
        &String::from_utf8_lossy(&manifest),
        "Extension manifest",
    )?)?;
    let package = get(
        &client,
        &extension.package_url,
        MAX_VSIX_BYTES,
        "That Open VSX theme could not be downloaded.",
        "That theme extension is too large to import safely.",
    )
    .await?;
    let checksum = get(
        &client,
        &extension.checksum_url,
        256,
        "That Open VSX theme has no readable checksum.",
        "That Open VSX checksum response is invalid.",
    )
    .await?;
    let checksum = String::from_utf8_lossy(&checksum)
        .split_whitespace()
        .next()
        .filter(|sum| sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or("That Open VSX theme has an invalid checksum.")?
        .to_lowercase();
    if hex(&Sha256::digest(&package)) != checksum {
        return Err("That Open VSX theme failed its integrity check.".into());
    }
    themes(&extension, package)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_paths_stay_inside_the_extension() {
        let path = |path, from| package_path(path, from).ok();
        assert_eq!(
            path("./themes/a.json", "extension/").as_deref(),
            Some("extension/themes/a.json")
        );
        assert_eq!(
            path("../base.json", "extension/themes/a.json").as_deref(),
            Some("extension/base.json")
        );
        for unsafe_path in ["../../x", "/etc/x", "C:x", "a\0b"] {
            assert_eq!(path(unsafe_path, "extension/"), None, "{unsafe_path:?}");
        }
    }

    #[test]
    fn a_damaged_zip_directory_is_refused() {
        let mut empty = vec![0; 22];
        empty[..4].copy_from_slice(b"PK\x05\x06");
        assert!(Package::open(empty.clone()).is_ok());
        empty[16] = 1;
        assert!(Package::open(empty).is_err());
        assert!(Package::open(vec![1, 2, 3]).is_err());
    }
}
