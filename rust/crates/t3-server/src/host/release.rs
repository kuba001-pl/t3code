//! Releases of T3 Code: finding one, and unpacking it beside the version that runs.
//!
//! A release is one folder with everything in it, packed as `t3-<version>-<target>.tar.zst` by
//! `rust/scripts/release.py`. The address they come from is set by `T3CODE_RELEASE_BASE_URL` or
//! when the program is built; without one there are no updates. It serves plain files:
//!
//! - `<channel>.json` (`stable`, `nightly`, `preview`) and `<version>/release.json`, both a
//!   [`Manifest`], and beside each a `.sig` with the Ed25519 signature of its bytes in base64;
//! - `<version>/<file>`, the archives a manifest names with their size and SHA-256.
//!
//! The signature is checked with the key the program was built with, so whoever holds the server,
//! the domain or the connection cannot make a release. The archive is hashed while it is written
//! to a staging folder, unpacked there and flushed to the disk, and its `t3` is asked once whether
//! it runs on this database ([`preflight`]), which writes nothing. Only then is it marked complete
//! and renamed to `versions/<version>`; no version serves from anywhere else, and nothing changes
//! the folder after that. Which version runs is another file: `service-state.json` for the
//! service, the `app` link for the desktop app.

use std::io::{Seek as _, SeekFrom};
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use reqwest::StatusCode;
use reqwest::header::{CONTENT_RANGE, RANGE};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::time::timeout;

use super::managed_policy::Policy;
use crate::cli::service::launcher::INSTALL_COMPLETE;
use crate::cli::service::manager::is_exact_version;
use crate::cli::service::state::{create_private_dir, sync_dir};
use crate::persistence::migrations;

pub const BASE_URL_ENV: &str = "T3CODE_RELEASE_BASE_URL";
pub const PREFLIGHT: &str = "__service-preflight";

const STALL: Duration = Duration::from_secs(60);
const RETRIES: u32 = 3;
const RETRY_BASE: Duration = Duration::from_secs(2);
const MANIFEST_MAX_BYTES: usize = 1024 * 1024;
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(3 * 60);
/// Kept free besides the release itself.
const HEADROOM: u64 = 128 * 1024 * 1024;

/// The target this program was built for, as archives name it.
pub fn target() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        os => os,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        arch => arch,
    };
    format!("{os}-{arch}")
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Archive {
    pub file: String,
    pub size: u64,
    /// Of the folder once unpacked.
    pub unpacked_size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub version: String,
    /// By target.
    pub archives: std::collections::BTreeMap<String, Archive>,
    /// The newest database migration its server knows, which a track switch compares.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database_migration: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_date: Option<String>,
    /// Of this release and those before it, newest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<Note>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct Note {
    pub version: String,
    /// Markdown or the HTML GitHub makes of it.
    pub note: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ReleaseError {
    #[error("This build of T3 Code has no address to get updates from. Set {BASE_URL_ENV} to one.")]
    NoAddress,
    #[error("This build of T3 Code has no key to check updates with, so it cannot update itself.")]
    NoKey,
    /// Without the address, whose query can hold a secret.
    #[error("The address of T3 Code's updates is not one that starts with https://.")]
    Address,
    #[error("No release was found for {0}.")]
    NotFound(String),
    #[error("Could not download {name}: {reason}.")]
    Download { name: String, reason: String },
    #[error("The signature of {0} is not one of T3 Code. Nothing was installed.")]
    Signature(String),
    #[error("{0} is not a release this version understands.")]
    Unreadable(String),
    #[error("{name} does not match its {what}. Nothing was installed.")]
    Mismatch { name: String, what: &'static str },
    #[error(
        "Not enough free disk space for t3@{version}: {needed} MB needed, {free} MB free. Nothing was installed."
    )]
    Space {
        version: String,
        needed: u64,
        free: u64,
    },
    #[error("Could not {step}: {cause}.")]
    Disk {
        step: &'static str,
        cause: std::io::Error,
    },
    #[error("{0}")]
    Blocked(String),
}

fn disk(step: &'static str) -> impl Fn(std::io::Error) -> ReleaseError {
    move |cause| ReleaseError::Disk { step, cause }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Progress {
    Download {
        received: u64,
        total: u64,
    },
    Extract,
    Validate,
    /// It was unpacked before.
    Cached,
}

/// Where releases come from and whose they must be.
#[derive(Clone)]
pub struct Source {
    base: reqwest::Url,
    key: Vec<u8>,
    http: reqwest::Client,
}

impl Source {
    /// The mirror a managed policy names, which a user cannot change, or the configured address.
    pub fn configured(policy: Option<&Policy>) -> Result<Self, ReleaseError> {
        let mirror = policy.and_then(|it| it.document["limits"]["updates"]["feedUrl"].as_str());
        let named = std::env::var(BASE_URL_ENV).ok();
        let named = named
            .as_deref()
            .map(str::trim)
            .filter(|url| !url.is_empty());
        let built_in = option_env!("T3_RELEASE_BASE_URL").filter(|url| !url.is_empty());
        let base = mirror
            .or(named)
            .or(built_in)
            .ok_or(ReleaseError::NoAddress)?;
        let key = option_env!("T3_RELEASE_PUBLIC_KEY").unwrap_or_default();
        Self::new(base, key)
    }

    /// `key`: 32 bytes in base64.
    pub fn new(base: &str, key: &str) -> Result<Self, ReleaseError> {
        let key = BASE64_STANDARD.decode(key.trim()).unwrap_or_default();
        if key.len() != 32 {
            return Err(ReleaseError::NoKey);
        }
        let mut url = reqwest::Url::parse(base).map_err(|_| ReleaseError::Address)?;
        let is_here = url
            .host_str()
            .is_some_and(crate::host_address::is_loopback_name);
        if url.scheme() != "https" && !(url.scheme() == "http" && is_here) {
            return Err(ReleaseError::Address);
        }
        if !url.path().ends_with('/') {
            url.set_path(&format!("{}/", url.path()));
        }
        let http = crate::http_client::builder()
            .connect_timeout(STALL)
            .read_timeout(STALL)
            .build()
            .map_err(|_| ReleaseError::Address)?;
        Ok(Self {
            base: url,
            key,
            http,
        })
    }

    fn url(&self, path: &str) -> reqwest::Url {
        let mut url = self.base.clone();
        url.set_path(&format!("{}{path}", self.base.path()));
        url
    }

    async fn fetch(&self, path: &str) -> Result<Vec<u8>, ReleaseError> {
        let failed = |reason: String| ReleaseError::Download {
            name: path.to_owned(),
            reason,
        };
        let mut wait = RETRY_BASE;
        for attempt in 0..=RETRIES {
            let answer = async {
                let mut response = self.http.get(self.url(path)).send().await?;
                let mut body = Vec::new();
                while let Some(chunk) = response.chunk().await? {
                    body.extend_from_slice(&chunk);
                    if body.len() > MANIFEST_MAX_BYTES {
                        break;
                    }
                }
                Ok::<_, reqwest::Error>((response.status(), body))
            };
            match answer.await {
                Ok((status, _)) if status == StatusCode::NOT_FOUND => {
                    return Err(ReleaseError::NotFound(path.to_owned()));
                }
                Ok((_, body)) if body.len() > MANIFEST_MAX_BYTES => {
                    return Err(failed("it is too large".into()));
                }
                Ok((status, body)) if status.is_success() => return Ok(body),
                Ok((status, _)) if !is_transient(status) || attempt == RETRIES => {
                    return Err(failed(format!("HTTP {status}")));
                }
                Err(error) if attempt == RETRIES => {
                    return Err(failed(describe(&error)));
                }
                _ => {}
            }
            tokio::time::sleep(wait).await;
            wait *= 2;
        }
        unreachable!("the last attempt returns")
    }

    async fn manifest(&self, path: &str) -> Result<Manifest, ReleaseError> {
        let bytes = self.fetch(path).await?;
        let signature = self.fetch(&format!("{path}.sig")).await?;
        let refused = || ReleaseError::Signature(path.to_owned());
        let signature = String::from_utf8(signature).map_err(|_| refused())?;
        let signature = BASE64_STANDARD
            .decode(signature.trim())
            .map_err(|_| refused())?;
        ring::signature::UnparsedPublicKey::new(&ring::signature::ED25519, &self.key)
            .verify(&bytes, &signature)
            .map_err(|_| refused())?;
        let unreadable = || ReleaseError::Unreadable(path.to_owned());
        let manifest: Manifest = serde_json::from_slice(&bytes).map_err(|_| unreadable())?;
        is_exact_version(&manifest.version)
            .then_some(manifest)
            .ok_or_else(unreadable)
    }

    /// The newest release of a channel.
    pub async fn newest(&self, channel: &str) -> Result<Manifest, ReleaseError> {
        self.manifest(&format!("{channel}.json")).await
    }

    /// A release by its version. One that names another version was put in the wrong place.
    pub async fn exact(&self, version: &str) -> Result<Manifest, ReleaseError> {
        let path = format!("{version}/release.json");
        let manifest = self.manifest(&path).await.map_err(|error| match error {
            ReleaseError::NotFound(_) => ReleaseError::NotFound(format!("t3@{version}")),
            error => error,
        })?;
        if manifest.version != version {
            return Err(ReleaseError::Mismatch {
                name: path,
                what: "version",
            });
        }
        Ok(manifest)
    }

    /// Unpacks a release to `<root>/versions/<version>`, unless it is there, and asks it whether
    /// it runs on `database`.
    pub async fn install(
        &self,
        manifest: &Manifest,
        root: &Path,
        database: Option<&Path>,
        progress: &(dyn Fn(Progress) + Sync),
    ) -> Result<PathBuf, ReleaseError> {
        let version = &manifest.version;
        let versions = root.join("versions");
        let place = versions.join(version);
        if is_complete(&place, version) {
            progress(Progress::Cached);
            preflight(&place, version, database).await?;
            return Ok(place);
        }
        let target = target();
        let archive = manifest
            .archives
            .get(&target)
            .ok_or_else(|| ReleaseError::NotFound(format!("t3@{version} on {target}")))?;
        create_private_dir(&versions).map_err(disk("make the folder for versions"))?;
        let needed = archive.size + archive.unpacked_size + HEADROOM;
        if let Some(free) = crate::cli::service::backup::free_bytes(&versions)
            && free < needed
        {
            return Err(ReleaseError::Space {
                version: version.clone(),
                needed: needed / 1_000_000,
                free: free / 1_000_000,
            });
        }
        let staging = Staging::new(&versions)?;
        let packed = staging.0.join("archive");
        self.download(version, archive, &packed, progress).await?;
        progress(Progress::Extract);
        let folder = staging.0.join("release");
        let unpacked = {
            let (packed, folder) = (packed.clone(), folder.clone());
            tokio::task::spawn_blocking(move || unpack(&packed, &folder)).await
        };
        unpacked
            .unwrap_or_else(|error| Err(std::io::Error::other(error)))
            .map_err(disk("unpack the release"))?;
        let _ = std::fs::remove_file(packed);
        progress(Progress::Validate);
        preflight(&folder, version, database).await?;
        put_in_place(&folder, &place, version)?;
        Ok(place)
    }

    async fn download(
        &self,
        version: &str,
        archive: &Archive,
        to: &Path,
        progress: &(dyn Fn(Progress) + Sync),
    ) -> Result<(), ReleaseError> {
        let name = &archive.file;
        if !is_plain_name(name) {
            return Err(ReleaseError::Unreadable(name.clone()));
        }
        let failed = |reason: String| ReleaseError::Download {
            name: name.clone(),
            reason,
        };
        let write = disk("write the release");
        let file = tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(to)
            .await;
        let mut file = file.map_err(&write)?;
        let total = archive.size;
        let url = self.url(&format!("{version}/{name}"));
        let (mut received, mut hash) = (0_u64, Sha256::new());
        let (mut wait, mut attempt) = (RETRY_BASE, 0);
        progress(Progress::Download { received, total });
        loop {
            let before = received;
            let mut request = self.http.get(url.clone());
            if received > 0 {
                request = request.header(RANGE, format!("bytes={received}-"));
            }
            let end = match request.send().await {
                Ok(mut response) => {
                    let status = response.status();
                    if status == StatusCode::NOT_FOUND {
                        return Err(ReleaseError::NotFound(format!("t3@{version}")));
                    }
                    let resumes = status == StatusCode::PARTIAL_CONTENT
                        && response
                            .headers()
                            .get(CONTENT_RANGE)
                            .and_then(|range| range.to_str().ok())
                            .is_some_and(|range| range.starts_with(&format!("bytes {received}-")));
                    if status.is_success() && received > 0 && !resumes {
                        file.set_len(0).await.map_err(&write)?;
                        file.seek_to_start().await.map_err(&write)?;
                        (received, hash) = (0, Sha256::new());
                    }
                    if status.is_success() {
                        loop {
                            match response.chunk().await {
                                Ok(Some(chunk)) => {
                                    received += chunk.len() as u64;
                                    if received > total {
                                        return Err(ReleaseError::Mismatch {
                                            name: name.clone(),
                                            what: "size",
                                        });
                                    }
                                    file.write_all(&chunk).await.map_err(&write)?;
                                    hash.update(&chunk);
                                    progress(Progress::Download { received, total });
                                }
                                Ok(None) => break "the connection ended early".to_owned(),
                                Err(error) => break describe(&error),
                            }
                        }
                    } else if is_transient(status) {
                        format!("HTTP {status}")
                    } else {
                        return Err(failed(format!("HTTP {status}")));
                    }
                }
                Err(error) => describe(&error),
            };
            if received == total {
                break;
            }
            // A slow line that still moves goes on as long as it takes.
            attempt = if received > before { 0 } else { attempt + 1 };
            if attempt > RETRIES {
                return Err(failed(end));
            }
            tokio::time::sleep(wait).await;
            wait = if received > before {
                RETRY_BASE
            } else {
                wait * 2
            };
        }
        file.flush().await.map_err(&write)?;
        let digest: String = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if !digest.eq_ignore_ascii_case(&archive.sha256) {
            return Err(ReleaseError::Mismatch {
                name: name.clone(),
                what: "checksum",
            });
        }
        Ok(())
    }
}

trait SeekToStart {
    async fn seek_to_start(&mut self) -> std::io::Result<()>;
}

impl SeekToStart for tokio::fs::File {
    async fn seek_to_start(&mut self) -> std::io::Result<()> {
        tokio::io::AsyncSeekExt::seek(self, SeekFrom::Start(0))
            .await
            .map(drop)
    }
}

fn is_transient(status: StatusCode) -> bool {
    status.is_server_error()
        || matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS
        )
}

/// Without the address, whose query can hold a secret.
fn describe(error: &reqwest::Error) -> String {
    let kind = if error.is_timeout() {
        "the server did not answer in time"
    } else if error.is_connect() {
        "the server could not be reached"
    } else {
        "the connection broke"
    };
    kind.to_owned()
}

fn is_plain_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(_))) && parts.next().is_none()
}

/// A folder of an install that is not finished; it goes away with this, or at the next install.
struct Staging(PathBuf);

const STAGING: &str = ".staging-";

/// The process that made the folder. The Node server names its folders otherwise.
fn staging_owner(name: &str) -> Option<u64> {
    let owner = name.strip_prefix(STAGING)?.split('-').next()?;
    owner.parse().ok()
}

/// Whether an install, which a slow line can keep going for hours, still fills the folder.
pub fn is_staging_in_use(name: &str) -> bool {
    staging_owner(name).is_some_and(crate::ownership::is_pid_alive)
}

impl Staging {
    fn new(versions: &Path) -> Result<Self, ReleaseError> {
        // One of a process that was killed.
        for entry in std::fs::read_dir(versions).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if staging_owner(&name).is_some_and(|pid| !crate::ownership::is_pid_alive(pid)) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let name = format!("{STAGING}{}-{}", std::process::id(), uuid::Uuid::new_v4());
        let dir = versions.join(name);
        create_private_dir(&dir).map_err(disk("make a folder for the release"))?;
        Ok(Self(dir))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Unpacks the files of an archive without the folder all of them are in, and flushes them. Only
/// files and folders are in a release: a link could lead what follows out of the folder.
fn unpack(packed: &Path, to: &Path) -> std::io::Result<()> {
    let mut file = std::fs::File::open(packed)?;
    file.seek(SeekFrom::Start(0))?;
    let mut archive = tar::Archive::new(zstd::Decoder::new(file)?);
    let mut folders = vec![to.to_owned()];
    create_private_dir(to)?;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.into_owned();
        let odd = || std::io::Error::other(format!("{} is not allowed", path.display()));
        let inside: PathBuf = path.components().skip(1).collect();
        if !path
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(odd());
        }
        if inside.as_os_str().is_empty() {
            continue;
        }
        let place = to.join(inside);
        match entry.header().entry_type() {
            tar::EntryType::Directory => {
                std::fs::create_dir_all(&place)?;
                folders.push(place);
            }
            tar::EntryType::Regular => {
                if let Some(folder) = place.parent()
                    && !folder.exists()
                {
                    std::fs::create_dir_all(folder)?;
                    folders.push(folder.to_owned());
                }
                let executable = entry.header().mode()? & 0o111 != 0;
                let mut out = std::fs::OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(if executable { 0o755 } else { 0o644 })
                    .open(&place)?;
                std::io::copy(&mut entry, &mut out)?;
                out.sync_all()?;
            }
            _ => return Err(odd()),
        }
    }
    folders.iter().rev().try_for_each(|folder| sync_dir(folder))
}

/// Whether a version's folder was finished.
pub fn is_complete(folder: &Path, version: &str) -> bool {
    let marked = std::fs::read_to_string(folder.join(INSTALL_COMPLETE));
    folder.join("t3").is_file() && marked.is_ok_and(|marked| marked.trim() == version)
}

/// Marks a finished folder and gives it its name.
fn put_in_place(folder: &Path, place: &Path, version: &str) -> Result<(), ReleaseError> {
    let step = disk("put the release in place");
    crate::cli::service::state::replace_durably(
        &folder.join(INSTALL_COMPLETE),
        format!("{version}\n").as_bytes(),
    )
    .map_err(&step)?;
    std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o755)).map_err(&step)?;
    if is_complete(place, version) {
        // Another process, such as `t3 update`, was faster, and it may run from there already.
        return Ok(());
    }
    if place.exists() {
        // Of an install that was cut short, since a finished one is used as it is.
        std::fs::remove_dir_all(place).map_err(&step)?;
    }
    std::fs::rename(folder, place).map_err(&step)?;
    sync_dir(place.parent().unwrap_or(Path::new("/"))).map_err(&step)
}

/// Copies the release this program runs from to `<root>/versions`: a first install needs no
/// download. `None` when it does not run from a release folder.
pub fn install_own(root: &Path) -> Option<Result<PathBuf, ReleaseError>> {
    let version = crate::server_version();
    let place = root.join("versions").join(version);
    if is_complete(&place, version) {
        return Some(Ok(place));
    }
    let own = std::env::current_exe().ok()?.parent()?.to_owned();
    let contents = std::fs::read_to_string(own.join("CONTENTS.json")).ok()?;
    let contents: Contents = serde_json::from_str(&contents).ok()?;
    (contents.version == version).then(|| {
        let step = disk("copy the release");
        let versions = root.join("versions");
        create_private_dir(&versions).map_err(&step)?;
        let staging = Staging::new(&versions)?;
        let folder = staging.0.join("release");
        for file in contents.files.iter().chain([&"CONTENTS.json".to_owned()]) {
            let inside = Path::new(file);
            if !inside
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            {
                return Err(ReleaseError::Unreadable(file.clone()));
            }
            let to = folder.join(inside);
            std::fs::create_dir_all(to.parent().unwrap_or(&folder)).map_err(&step)?;
            std::fs::copy(own.join(inside), &to).map_err(&step)?;
            std::fs::File::open(&to)
                .and_then(|file| file.sync_all())
                .map_err(&step)?;
        }
        put_in_place(&folder, &place, version)?;
        Ok(place)
    })
}

/// `CONTENTS.json` of a release folder: what belongs to it.
#[derive(Deserialize)]
struct Contents {
    version: String,
    files: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "lowercase")]
enum Preflight {
    #[serde(rename_all = "camelCase")]
    Ready {
        version: String,
        /// Read by `release.py`, which writes it into the manifest.
        #[serde(default)]
        database_migration: Option<i64>,
    },
    Blocked {
        version: String,
        reason: String,
    },
}

/// `runStagedServicePreflight`: asks an unpacked version whether it starts here at all, which it
/// says is itself, and whether it runs on the database.
pub async fn preflight(
    folder: &Path,
    version: &str,
    database: Option<&Path>,
) -> Result<(), ReleaseError> {
    let blocked = |reason: String| {
        Err(ReleaseError::Blocked(format!(
            "t3@{version} {reason}, so t3 did not switch to it."
        )))
    };
    let mut command = tokio::process::Command::new(folder.join("t3"));
    command
        .arg(PREFLIGHT)
        .stdin(Stdio::null())
        .kill_on_drop(true);
    if let Some(database) = database {
        command.arg(database);
    }
    let output = match timeout(PREFLIGHT_TIMEOUT, command.output()).await {
        Ok(Ok(output)) if output.status.success() => output,
        Ok(Ok(output)) => return blocked(format!("could not check itself ({})", output.status)),
        Ok(Err(error)) => return blocked(format!("does not start on this machine ({error})")),
        Err(_) => return blocked("did not answer".into()),
    };
    match serde_json::from_slice(&output.stdout) {
        Ok(Preflight::Ready { version: own, .. }) if own == version => Ok(()),
        Ok(Preflight::Blocked { reason, .. }) => Err(ReleaseError::Blocked(reason)),
        _ => blocked("is not the version it was packed as".into()),
    }
}

/// The newest migration an unpacked version knows, as it says itself.
pub fn known_migration(folder: &Path) -> Option<i64> {
    let mut command = std::process::Command::new(folder.join("t3"));
    let output = command.arg(PREFLIGHT).stdin(Stdio::null()).output().ok()?;
    match serde_json::from_slice(&output.stdout).ok()? {
        Preflight::Ready {
            database_migration, ..
        } => database_migration,
        Preflight::Blocked { .. } => None,
    }
}

/// `t3 __service-preflight [database]`.
pub fn print_preflight(database: Option<&Path>) {
    let version = crate::server_version().to_owned();
    let answer = match database.and_then(|path| migrations::refusal(path, &version)) {
        None => Preflight::Ready {
            version,
            database_migration: Some(crate::persistence::MIGRATION_HEAD),
        },
        Some(reason) => Preflight::Blocked { version, reason },
    };
    println!("{}", serde_json::to_string(&answer).unwrap_or_default());
}
