//! `PreviewBrowser` (`apps/server/src/preview/PreviewBrowser.ts`): the pinned headless Chrome,
//! downloaded on first use and kept in T3's home directory.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use super::control::{Turn, start};
use super::failure::{Failure, Result};
use super::lock;
use crate::provider::document_text::zip::Archive;

/// Update the version, sizes and hashes from each chrome-headless-shell zip listed at
/// <https://googlechromelabs.github.io/chrome-for-testing/known-good-versions-with-downloads.json>.
/// Never pin below 156.0.8078.70: the shell has no `CRLSet` and older SPKI blocklists trust
/// compromised eMudhra intermediates (crrev.com/c/8627687).
pub const VERSION: &str = "158.0.8127.88";

const WAIT: Duration = Duration::from_secs(45);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const STAGING_STALE_AFTER: Duration = Duration::from_secs(60 * 60);
const EXECUTABLE: &str = if cfg!(windows) {
    "chrome-headless-shell.exe"
} else {
    "chrome-headless-shell"
};
const UNPACK_FAILED: &str =
    "Could not unpack the browser. Check free disk space in T3's home directory.";

#[derive(Clone)]
pub struct Release {
    pub version: String,
    pub platform: String,
    pub url: String,
    pub bytes: u64,
    pub sha256: String,
}

impl Release {
    fn pinned() -> Option<Self> {
        let (platform, bytes, sha256) = match (std::env::consts::OS, std::env::consts::ARCH) {
            ("linux", "x86_64") => (
                "linux64",
                132_091_593,
                "63401333cc587645bfaeea7f0c90958b327d249251e23954a47f30112ca23d5b",
            ),
            ("linux", "aarch64") => (
                "linux-arm64",
                129_942_265,
                "9f89b7ef6574e4bbf6ddda9f17f1fab5626e93d6f7d852653232d0d3554df975",
            ),
            ("macos", "aarch64") => (
                "mac-arm64",
                105_060_087,
                "69320f6869c4defbbdac8b8fa83aef65dc63975e83bbd06899b75dbea5c464b3",
            ),
            ("macos", "x86_64") => (
                "mac-x64",
                112_314_759,
                "dc1ac31965cb2ec7794aed8c66127aceea304ae15353cd56fc4b8bde44091548",
            ),
            ("windows", "x86") => (
                "win32",
                122_509_314,
                "936ad5e7f530bdd66b7261d0a2ceed76b057d429cf31b770a95fd903a7969856",
            ),
            // There is no Windows arm64 build; Windows on Arm runs the x64 one under emulation.
            ("windows", "x86_64" | "aarch64") => (
                "win64",
                127_879_225,
                "e935ea2d4633495b5e9ab7bc66bcd982806329c0ee9ecbafc1ac9596a3b34cdb",
            ),
            _ => return None,
        };
        Some(Self {
            version: VERSION.into(),
            platform: platform.into(),
            url: format!(
                "https://storage.googleapis.com/chrome-for-testing-public/{VERSION}/{platform}/\
                 chrome-headless-shell-{platform}.zip"
            ),
            bytes,
            sha256: sha256.into(),
        })
    }
}

/// `process.platform`-`process.arch`
fn host() -> String {
    let platform = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "x86" => "ia32",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{platform}-{arch}")
}

fn failed(detail: &str) -> Failure {
    Failure::Unavailable(format!(
        "T3 could not install its headless browser: {detail} Try again."
    ))
}

fn megabytes(bytes: u64) -> u64 {
    (bytes + 500_000) / 1_000_000
}

enum State {
    Idle,
    Installing(Turn<Result<PathBuf>>),
    Failed(Failure),
}

#[derive(Default)]
struct Progress {
    downloaded: AtomicU64,
    unpacking: AtomicBool,
}

pub struct Installer {
    root: PathBuf,
    release: Option<Release>,
    wait: Duration,
    state: Mutex<State>,
    progress: Progress,
}

impl Installer {
    pub fn new(base_dir: &Path) -> Arc<Self> {
        Self::with(base_dir, Release::pinned(), WAIT)
    }

    pub fn with(base_dir: &Path, release: Option<Release>, wait: Duration) -> Arc<Self> {
        let platform = release
            .as_ref()
            .map_or_else(host, |release| release.platform.clone());
        Arc::new(Self {
            root: base_dir
                .join("tools")
                .join("chrome-headless-shell")
                .join(platform),
            release,
            wait,
            state: Mutex::new(State::Idle),
            progress: Progress::default(),
        })
    }

    pub fn installed(&self) -> Option<PathBuf> {
        let executable = self
            .root
            .join(&self.release.as_ref()?.version)
            .join(EXECUTABLE);
        let info = std::fs::metadata(&executable).ok()?;
        (info.is_file() && is_executable(&info)).then_some(executable)
    }

    /// Starts the install on the first call. It goes on when the caller stops waiting.
    pub async fn executable(self: &Arc<Self>) -> Result<PathBuf> {
        let Some(release) = &self.release else {
            return Err(Failure::Unavailable(format!(
                "T3's headless browser is not available on {}: Chrome for Testing has no headless \
                 shell for it.",
                host()
            )));
        };
        let installing = {
            let mut state = lock(&self.state);
            match std::mem::replace(&mut *state, State::Idle) {
                State::Failed(failure) => return Err(failure),
                State::Installing(installing) => {
                    *state = State::Installing(installing.clone());
                    installing
                }
                State::Idle => {
                    if let Some(executable) = self.installed() {
                        return Ok(executable);
                    }
                    self.progress.downloaded.store(0, Ordering::Relaxed);
                    self.progress.unpacking.store(false, Ordering::Relaxed);
                    let (this, release) = (self.clone(), release.clone());
                    let installing = start(
                        async move {
                            let installed = this.install(&release).await;
                            *lock(&this.state) = match &installed {
                                Ok(_) => State::Idle,
                                Err(failure) => State::Failed(failure.clone()),
                            };
                            installed
                        },
                        Err(failed("The install stopped.")),
                    );
                    *state = State::Installing(installing.clone());
                    installing
                }
            }
        };
        match tokio::time::timeout(self.wait, installing).await {
            Ok(Ok(executable)) => Ok(executable),
            Ok(Err(failure)) => {
                // This caller has heard of it, so the next one tries again.
                let mut state = lock(&self.state);
                if matches!(&*state, State::Failed(known) if *known == failure) {
                    *state = State::Idle;
                }
                Err(failure)
            }
            Err(_) => {
                let progress = if self.progress.unpacking.load(Ordering::Relaxed) {
                    "unpacking".to_owned()
                } else {
                    format!(
                        "{} of {} MB downloaded",
                        megabytes(self.progress.downloaded.load(Ordering::Relaxed)),
                        megabytes(release.bytes)
                    )
                };
                Err(Failure::Unavailable(format!(
                    "T3 is installing its headless browser ({progress}). Try again in a minute."
                )))
            }
        }
    }

    async fn install(&self, release: &Release) -> Result<PathBuf> {
        let unsaved = |_: io::Error| failed("Could not save the browser in T3's home directory.");
        tokio::fs::create_dir_all(&self.root)
            .await
            .map_err(unsaved)?;
        // Staging shares the install folder's filesystem so publishing is one rename.
        let staging = tempfile::Builder::new()
            .prefix(".install-")
            .tempdir_in(&self.root)
            .map_err(unsaved)?;
        let archive = staging.path().join("download.zip");
        let unpacked = staging.path().join("browser");
        tokio::time::timeout(DOWNLOAD_TIMEOUT, self.download(release, &archive))
            .await
            .unwrap_or(Err(None))
            .map_err(|detail| {
                failed(detail.unwrap_or(
                    "The download from storage.googleapis.com failed. Check this machine's \
                     network access.",
                ))
            })?;
        self.progress.unpacking.store(true, Ordering::Relaxed);
        let folder = format!("chrome-headless-shell-{}/", release.platform);
        let (from, to) = (archive, unpacked.clone());
        tokio::task::spawn_blocking(move || extract(&from, &to, &folder))
            .await
            .map_err(|_| failed(UNPACK_FAILED))?
            .map_err(failed)?;
        let destination = self.root.join(&release.version);
        match tokio::fs::remove_dir_all(&destination).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(unsaved(error)),
            _ => {}
        }
        tokio::fs::rename(&unpacked, &destination)
            .await
            .map_err(unsaved)?;
        drop(staging);
        self.remove_old(&release.version).map_err(unsaved)?;
        Ok(destination.join(EXECUTABLE))
    }

    /// Fails with what went wrong, or with nothing when the network did.
    async fn download(
        &self,
        release: &Release,
        path: &Path,
    ) -> std::result::Result<(), Option<&'static str>> {
        let mut response = reqwest::get(&release.url)
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(|_| None)?;
        let header = |name: &str| response.headers().get(name)?.to_str().ok();
        let plain = header("content-encoding")
            .is_none_or(|encoding| encoding.trim().eq_ignore_ascii_case("identity"));
        if plain
            && header("content-length")
                .is_some_and(|length| length.parse::<u64>() != Ok(release.bytes))
        {
            return Err(Some("The download size did not match the pinned release."));
        }
        let mut file = tokio::fs::File::create_new(path).await.map_err(|_| None)?;
        let mut hash = Sha256::new();
        let mut size = 0;
        while let Some(chunk) = response.chunk().await.map_err(|_| None)? {
            size += chunk.len() as u64;
            self.progress.downloaded.store(size, Ordering::Relaxed);
            if size > release.bytes {
                return Err(Some("The download was larger than the pinned release."));
            }
            hash.update(&chunk);
            file.write_all(&chunk).await.map_err(|_| None)?;
        }
        file.flush().await.map_err(|_| None)?;
        let digest: String = hash
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        if size != release.bytes || digest != release.sha256 {
            return Err(Some(
                "The download failed its size or SHA-256 check. Nothing was installed.",
            ));
        }
        Ok(())
    }

    /// Other servers on this home may still use the newest other version, or be staging one.
    fn remove_old(&self, version: &str) -> io::Result<()> {
        let mut others: Vec<String> = std::fs::read_dir(&self.root)?
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name != version)
            .collect();
        others.sort_by_key(|name| std::cmp::Reverse(numbers(name)));
        let previous = others.iter().position(|name| !name.starts_with('.'));
        if let Some(previous) = previous {
            others.remove(previous);
        }
        for name in others {
            let target = self.root.join(&name);
            let removed = std::fs::symlink_metadata(&target).and_then(|info| {
                let fresh = name.starts_with(".install-")
                    && info.modified().is_ok_and(|modified| {
                        SystemTime::now()
                            .duration_since(modified)
                            .is_ok_and(|age| age < STAGING_STALE_AFTER)
                    });
                if fresh {
                    Ok(())
                } else if info.is_dir() {
                    std::fs::remove_dir_all(&target)
                } else {
                    std::fs::remove_file(&target)
                }
            });
            if let Err(error) = removed {
                eprintln!("Could not remove an old preview browser. {name}: {error}");
            }
        }
        Ok(())
    }
}

fn numbers(version: &str) -> Vec<u64> {
    version
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|part| part.parse().ok())
        .collect()
}

#[cfg(unix)]
fn is_executable(info: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    info.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_: &std::fs::Metadata) -> bool {
    true
}

fn extract(
    archive: &Path,
    destination: &Path,
    folder: &str,
) -> std::result::Result<(), &'static str> {
    let io = |_: io::Error| UNPACK_FAILED;
    let data = std::fs::read(archive).map_err(io)?;
    let archive = Archive::open(data).map_err(|_| "Could not open the verified archive.")?;
    std::fs::create_dir(destination).map_err(io)?;
    let mut found = false;
    for entry in &archive.entries {
        let mode = entry.attributes >> 16;
        let is_folder = entry.name.ends_with('/');
        let kind = mode & 0o170_000;
        let relative = entry
            .name
            .strip_prefix(folder)
            .filter(|_| kind == 0 || kind == if is_folder { 0o040_000 } else { 0o100_000 })
            .filter(|relative| !relative.starts_with('/'))
            .filter(|relative| relative.split('/').all(|part| part != ".."))
            .filter(|relative| is_folder || !relative.is_empty())
            .filter(|_| !Archive::encrypted(entry) && Archive::is_readable(entry))
            .ok_or("The archive contains an unexpected or unsafe entry.")?;
        let target = destination.join(relative);
        if is_folder {
            std::fs::create_dir_all(&target).map_err(io)?;
            continue;
        }
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(io)?;
        }
        let mut file = std::fs::File::create_new(&target).map_err(io)?;
        archive
            .copy(entry, &mut file)
            .map_err(|_| "Could not unpack the browser.")?;
        // The binary and its shared libraries carry exec bits in the archive.
        #[cfg(unix)]
        if mode & 0o777 != 0 {
            use std::os::unix::fs::PermissionsExt as _;
            file.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))
                .map_err(io)?;
        }
        found |= relative == EXECUTABLE;
    }
    if found {
        Ok(())
    } else {
        Err("The archive does not contain chrome-headless-shell.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A zip of stored files.
    fn zip(files: &[(&str, u32, &[u8])]) -> Vec<u8> {
        let (mut data, mut directory) = (Vec::new(), Vec::new());
        for (name, mode, contents) in files {
            let offset = data.len() as u32;
            let size = (contents.len() as u32).to_le_bytes();
            let mut common = vec![20, 0, 0, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
            common.extend([size, size].concat());
            common.extend((name.len() as u16).to_le_bytes());
            common.extend([0, 0]);
            data.extend(0x0403_4b50_u32.to_le_bytes());
            data.extend(&common);
            data.extend(name.as_bytes());
            data.extend(*contents);
            directory.extend(0x0201_4b50_u32.to_le_bytes());
            directory.extend([20, 3]);
            directory.extend(&common);
            directory.extend([0; 6]);
            directory.extend((mode << 16).to_le_bytes());
            directory.extend(offset.to_le_bytes());
            directory.extend(name.as_bytes());
        }
        let start = data.len() as u32;
        let count = (files.len() as u16).to_le_bytes();
        data.extend(&directory);
        data.extend(0x0605_4b50_u32.to_le_bytes());
        data.extend([0; 4]);
        data.extend([count, count].concat());
        data.extend((directory.len() as u32).to_le_bytes());
        data.extend(start.to_le_bytes());
        data.extend([0; 2]);
        data
    }

    async fn release(archive: Vec<u8>) -> Release {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/shell.zip", listener.local_addr().unwrap());
        let digest = Sha256::digest(&archive);
        let release = Release {
            version: "158.0.1.2".into(),
            platform: "linux64".into(),
            url,
            bytes: archive.len() as u64,
            sha256: digest.iter().map(|byte| format!("{byte:02x}")).collect(),
        };
        let app = axum::Router::new().route(
            "/shell.zip",
            axum::routing::get(move || std::future::ready(archive.clone())),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        release
    }

    const SHELL: &str = "chrome-headless-shell-linux64/chrome-headless-shell";

    #[tokio::test]
    async fn the_pinned_browser_is_checked_unpacked_and_replaces_all_but_the_last_version() {
        let home = tempfile::tempdir().unwrap();
        let archive = zip(&[
            ("chrome-headless-shell-linux64/", 0o040_755, b""),
            (SHELL, 0o100_755, b"shell"),
            (
                "chrome-headless-shell-linux64/locales/en.pak",
                0o100_644,
                b"en",
            ),
        ]);
        let release = release(archive).await;
        let root = home.path().join("tools/chrome-headless-shell/linux64");
        for old in ["99.0.0.0", "157.0.0.9"] {
            std::fs::create_dir_all(root.join(old)).unwrap();
        }
        let wrong = Release {
            sha256: "0".repeat(64),
            ..release.clone()
        };
        let installer = Installer::with(home.path(), Some(wrong), WAIT);
        assert_eq!(
            installer.executable().await.unwrap_err().message(),
            "T3 could not install its headless browser: The download failed its size or SHA-256 \
             check. Nothing was installed. Try again."
        );
        assert!(installer.installed().is_none());

        let installer = Installer::with(home.path(), Some(release), WAIT);
        let (one, two) = tokio::join!(installer.executable(), installer.executable());
        let executable = one.unwrap();
        assert_eq!(two.unwrap(), executable);
        assert_eq!(std::fs::read(&executable).unwrap(), b"shell");
        assert_eq!(installer.installed(), Some(executable));
        let mut left: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["157.0.0.9", "158.0.1.2"]);
    }

    #[tokio::test]
    async fn an_archive_that_is_not_the_browser_installs_nothing() {
        const UNSAFE: &str = "The archive contains an unexpected or unsafe entry.";
        let shell = (SHELL, 0o100_755, &b"x"[..]);
        for (files, sent, detail) in [
            (vec![("elsewhere/shell", 0o100_755, &b"x"[..])], 0, UNSAFE),
            (vec![(SHELL, 0o120_777, b"x")], 0, UNSAFE),
            (
                vec![("chrome-headless-shell-linux64/en.pak", 0o100_644, b"x")],
                0,
                "The archive does not contain chrome-headless-shell.",
            ),
            (
                vec![shell],
                1,
                "The download size did not match the pinned release.",
            ),
        ] {
            let home = tempfile::tempdir().unwrap();
            let mut release = release(zip(&files)).await;
            release.bytes += sent;
            let installer = Installer::with(home.path(), Some(release), WAIT);
            assert_eq!(
                installer.executable().await.unwrap_err().message(),
                format!("T3 could not install its headless browser: {detail} Try again.")
            );
            assert!(installer.installed().is_none());
        }
    }

    #[tokio::test]
    async fn a_caller_hears_of_progress_while_the_install_goes_on() {
        let home = tempfile::tempdir().unwrap();
        let release = release(zip(&[(SHELL, 0o100_755, b"shell")])).await;
        let installer = Installer::with(home.path(), Some(release), Duration::ZERO);
        assert_eq!(
            installer.executable().await.unwrap_err().message(),
            "T3 is installing its headless browser (0 of 0 MB downloaded). Try again in a minute."
        );
        let done = async {
            while installer.installed().is_none() {
                tokio::task::yield_now().await;
            }
        };
        tokio::time::timeout(Duration::from_secs(10), done)
            .await
            .unwrap();
    }
}
