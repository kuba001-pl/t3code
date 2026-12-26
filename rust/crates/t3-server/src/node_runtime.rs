//! The bundled Node runtime, used only by the two features that need Node: the Cursor SDK worker
//! and the Workflows engine (see `.agent-work/evidence/node-free/FEASIBILITY.md`).
//!
//! The workers are T3 Code's own TypeScript, bundled by `rust/node-worker/build.mjs` into a worker
//! tree (`cursor-worker.mjs`, `workflow-worker.mjs`, `node_modules/` with the Cursor SDK). Nothing
//! here runs until a feature asks for a worker. Where the tree and Node come from, in order:
//! - `T3CODE_NODE_WORKER_DIR` / `T3CODE_NODE`;
//! - a payload appended to this executable (`t3 __bundle-node`), unpacked once into the cache;
//! - the `node-worker` and `node` folders beside the executable, as a release has them;
//! - the build tree of this checkout (`rust/target/node-worker`), in debug builds;
//! - `node` on `PATH`.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

const MAGIC: &[u8; 8] = b"T3NODE01";
const FOOTER: usize = 8 + 8 + 32;
const UNUSED_AFTER: Duration = Duration::from_secs(14 * 24 * 60 * 60);
const KIND_FILE: u8 = 0;
const KIND_SYMLINK: u8 = 1;
const KIND_DIR: u8 = 2;

/// Where Node and the worker tree are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Runtime {
    pub node: PathBuf,
    pub workers: PathBuf,
}

impl Runtime {
    pub fn worker(&self, name: &str) -> PathBuf {
        self.workers.join(format!("{name}.mjs"))
    }
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn cache_root() -> PathBuf {
    env_path("XDG_CACHE_HOME")
        .or_else(|| env_path("HOME").map(|home| home.join(".cache")))
        .unwrap_or_else(std::env::temp_dir)
        .join("t3code")
        .join("node-runtime")
}

/// The runtime, resolved once on first use. An error says what is missing.
pub fn runtime() -> Result<Runtime, String> {
    static RESOLVED: OnceLock<Result<Runtime, String>> = OnceLock::new();
    RESOLVED.get_or_init(resolve).clone()
}

fn resolve() -> Result<Runtime, String> {
    let exe = std::env::current_exe().ok();
    let unpacked = match exe
        .as_deref()
        .map(|exe| unpack_appended(exe, &cache_root()))
    {
        Some(Ok(found)) => found,
        Some(Err(error)) => {
            return Err(format!(
                "The bundled Node runtime could not be unpacked: {error}"
            ));
        }
        None => None,
    };
    let beside = exe
        .as_deref()
        .and_then(Path::parent)
        .map(|dir| dir.join("node-worker"))
        .filter(|dir| dir.is_dir());
    let development = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/node-worker")
        .canonicalize()
        .ok()
        .filter(|dir| cfg!(debug_assertions) && dir.is_dir());
    let workers = env_path("T3CODE_NODE_WORKER_DIR")
        .or_else(|| unpacked.as_ref().map(|dir| dir.join("node-worker")))
        .or(beside)
        .or(development)
        .ok_or_else(|| {
            "T3 Code's Node workers are missing: build them with `node rust/node-worker/build.mjs`, or set T3CODE_NODE_WORKER_DIR.".to_owned()
        })?;
    let bundled_node = unpacked
        .or_else(|| Some(exe?.parent()?.to_owned()))
        .map(|dir| dir.join("node").join("bin").join("node"))
        .filter(|node| node.is_file());
    let node = env_path("T3CODE_NODE")
        .or(bundled_node)
        .unwrap_or_else(|| PathBuf::from("node"));
    Ok(Runtime { node, workers })
}

/// The payload appended to `exe`, unpacked under `cache` (once per payload hash).
pub fn unpack_appended(exe: &Path, cache: &Path) -> io::Result<Option<PathBuf>> {
    let mut file = fs::File::open(exe)?;
    let length = file.metadata()?.len();
    if length < FOOTER as u64 {
        return Ok(None);
    }
    file.seek(SeekFrom::End(-(FOOTER as i64)))?;
    let mut footer = [0u8; FOOTER];
    file.read_exact(&mut footer)?;
    if &footer[..8] != MAGIC {
        return Ok(None);
    }
    let payload_len = u64::from_le_bytes(footer[8..16].try_into().expect("8 bytes"));
    if payload_len > length - FOOTER as u64 {
        return Err(io::Error::other(
            "the payload length is past the start of the file",
        ));
    }
    let hash = hex(&footer[16..48]);
    let target = cache.join(&hash[..16]);
    if let Ok(complete) = fs::File::options()
        .write(true)
        .open(target.join(".complete"))
    {
        // Its time says when it was last used, which `prune` goes by.
        let _ = complete.set_modified(SystemTime::now());
        return Ok(Some(target));
    }
    file.seek(SeekFrom::Start(length - FOOTER as u64 - payload_len))?;
    let mut payload = vec![0u8; payload_len as usize];
    file.read_exact(&mut payload)?;
    if hex(&Sha256::digest(&payload)) != hash {
        return Err(io::Error::other("the payload does not match its hash"));
    }
    fs::create_dir_all(cache)?;
    let staging = tempfile::Builder::new()
        .prefix(".unpack-")
        .tempdir_in(cache)?;
    unpack(&zstd::decode_all(&payload[..])?, staging.path())?;
    fs::write(staging.path().join(".complete"), b"")?;
    let staging = staging.keep();
    match fs::rename(&staging, &target) {
        Ok(()) => {}
        // Another server unpacked the same payload first.
        Err(_) if target.join(".complete").is_file() => {
            let _ = fs::remove_dir_all(&staging);
        }
        Err(error) => return Err(error),
    }
    prune(cache, &target);
    Ok(Some(target))
}

/// Removes what other builds unpacked and none has used for two weeks. A server that is still
/// running from one loads parts of it as it goes, so a recent one stays.
fn prune(cache: &Path, current: &Path) {
    let Ok(entries) = fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let unused = fs::metadata(path.join(".complete"))
            .and_then(|meta| meta.modified())
            .is_ok_and(|used| used.elapsed().is_ok_and(|age| age > UNUSED_AFTER));
        if unused && path != current {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Every entry under `dir`, as `prefix/<relative path>`, in a stable order.
fn archive_tree(out: &mut Vec<u8>, dir: &Path, prefix: &str) -> io::Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let relative = format!("{prefix}/{name}");
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() {
            let link = fs::read_link(&path)?;
            out.push(KIND_SYMLINK);
            put_bytes(out, relative.as_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            put_bytes(out, link.to_string_lossy().as_bytes());
        } else if meta.is_dir() {
            out.push(KIND_DIR);
            put_bytes(out, relative.as_bytes());
            out.extend_from_slice(&mode(&meta).to_le_bytes());
            put_bytes(out, &[]);
            archive_tree(out, &path, &relative)?;
        } else {
            out.push(KIND_FILE);
            put_bytes(out, relative.as_bytes());
            out.extend_from_slice(&mode(&meta).to_le_bytes());
            put_bytes(out, &fs::read(&path)?);
        }
    }
    Ok(())
}

#[cfg(unix)]
fn mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn mode(_meta: &fs::Metadata) -> u32 {
    0o644
}

fn take<'a>(data: &mut &'a [u8], count: usize) -> io::Result<&'a [u8]> {
    if data.len() < count {
        return Err(io::Error::other("the payload ends early"));
    }
    let (head, rest) = data.split_at(count);
    *data = rest;
    Ok(head)
}

fn take_bytes<'a>(data: &mut &'a [u8]) -> io::Result<&'a [u8]> {
    let length = u64::from_le_bytes(take(data, 8)?.try_into().expect("8 bytes")) as usize;
    take(data, length)
}

fn unpack(mut data: &[u8], into: &Path) -> io::Result<()> {
    while !data.is_empty() {
        let kind = take(&mut data, 1)?[0];
        let relative = String::from_utf8_lossy(take_bytes(&mut data)?).into_owned();
        let mode = u32::from_le_bytes(take(&mut data, 4)?.try_into().expect("4 bytes"));
        let body = take_bytes(&mut data)?;
        let relative = Path::new(&relative);
        if relative.is_absolute()
            || relative
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return Err(io::Error::other(
                "the payload names a path outside its folder",
            ));
        }
        let path = into.join(relative);
        match kind {
            KIND_DIR => fs::create_dir_all(&path)?,
            KIND_FILE => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&path, body)?;
                set_mode(&path, mode)?;
            }
            KIND_SYMLINK => {
                #[cfg(unix)]
                std::os::unix::fs::symlink(String::from_utf8_lossy(body).as_ref(), &path)?;
            }
            _ => return Err(io::Error::other("the payload has an unknown entry")),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// What `bundle` wrote: the sizes a release adds.
#[derive(Debug)]
pub struct Bundled {
    pub executable: u64,
    pub uncompressed: u64,
    pub payload: u64,
}

/// Writes `out`: `exe` followed by the worker tree (and `node`, when given) as one compressed
/// payload, which `runtime` unpacks on first use.
pub fn bundle(
    exe: &Path,
    workers: &Path,
    node: Option<&Path>,
    out: &Path,
    level: i32,
) -> io::Result<Bundled> {
    let mut archive = Vec::new();
    if !workers.join("workflow-worker.mjs").is_file() {
        return Err(io::Error::other(format!(
            "{} is not a worker tree (no workflow-worker.mjs)",
            workers.display()
        )));
    }
    archive.push(KIND_DIR);
    put_bytes(&mut archive, b"node-worker");
    archive.extend_from_slice(&0o755u32.to_le_bytes());
    put_bytes(&mut archive, &[]);
    archive_tree(&mut archive, workers, "node-worker")?;
    if let Some(node) = node {
        let node = fs::canonicalize(node)?;
        archive.push(KIND_FILE);
        put_bytes(&mut archive, b"node/bin/node");
        archive.extend_from_slice(&0o755u32.to_le_bytes());
        put_bytes(&mut archive, &fs::read(node)?);
    }
    let payload = zstd::encode_all(&archive[..], level)?;
    let executable = fs::read(exe)?;
    let mut file = fs::File::create(out)?;
    file.write_all(&executable)?;
    file.write_all(&payload)?;
    file.write_all(MAGIC)?;
    file.write_all(&(payload.len() as u64).to_le_bytes())?;
    file.write_all(&Sha256::digest(&payload))?;
    file.flush()?;
    set_mode(out, 0o755)?;
    Ok(Bundled {
        executable: executable.len() as u64,
        uncompressed: archive.len() as u64,
        payload: payload.len() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bundled_payload_unpacks_once_with_modes_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let workers = dir.path().join("w");
        fs::create_dir_all(workers.join("node_modules/pkg/bin")).unwrap();
        fs::write(workers.join("workflow-worker.mjs"), "console.log(1)").unwrap();
        fs::write(workers.join("node_modules/pkg/bin/tool"), "#!/bin/sh\n").unwrap();
        set_mode(&workers.join("node_modules/pkg/bin/tool"), 0o755).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("bin/tool", workers.join("node_modules/pkg/link")).unwrap();
        let exe = dir.path().join("exe");
        fs::write(&exe, b"\x7fELF fake executable").unwrap();
        let node = dir.path().join("fake-node");
        fs::write(&node, b"node").unwrap();
        let out = dir.path().join("bundled");
        let sizes = bundle(&exe, &workers, Some(&node), &out, 3).unwrap();
        assert_eq!(sizes.executable, 20);
        assert!(
            fs::read(&out)
                .unwrap()
                .starts_with(b"\x7fELF fake executable")
        );

        let cache = dir.path().join("cache");
        assert_eq!(unpack_appended(&exe, &cache).unwrap(), None);
        let unpacked = unpack_appended(&out, &cache).unwrap().unwrap();
        assert_eq!(
            fs::read_to_string(unpacked.join("node-worker/workflow-worker.mjs")).unwrap(),
            "console.log(1)"
        );
        assert_eq!(fs::read(unpacked.join("node/bin/node")).unwrap(), b"node");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let tool =
                fs::metadata(unpacked.join("node-worker/node_modules/pkg/bin/tool")).unwrap();
            assert_eq!(tool.permissions().mode() & 0o777, 0o755);
            assert_eq!(
                fs::read_link(unpacked.join("node-worker/node_modules/pkg/link")).unwrap(),
                Path::new("bin/tool")
            );
        }
        // Another build's leftovers go once unused for long; recent ones stay.
        for (name, age) in [("old", 15), ("recent", 1)] {
            fs::create_dir_all(cache.join(name)).unwrap();
            let complete = fs::File::create(cache.join(name).join(".complete")).unwrap();
            complete
                .set_modified(SystemTime::now() - Duration::from_secs(age * 24 * 60 * 60))
                .unwrap();
        }
        prune(&cache, &unpacked);
        assert!(!cache.join("old").exists());
        assert!(cache.join("recent").exists());
        // A second start reuses what the first unpacked.
        fs::write(unpacked.join("marker"), "kept").unwrap();
        assert_eq!(unpack_appended(&out, &cache).unwrap().unwrap(), unpacked);
        assert!(unpacked.join("marker").is_file());
    }

    #[test]
    fn a_damaged_payload_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let workers = dir.path().join("w");
        fs::create_dir_all(&workers).unwrap();
        fs::write(workers.join("workflow-worker.mjs"), "x").unwrap();
        let exe = dir.path().join("exe");
        fs::write(&exe, b"exe").unwrap();
        let out = dir.path().join("bundled");
        bundle(&exe, &workers, None, &out, 1).unwrap();
        let mut bytes = fs::read(&out).unwrap();
        bytes[4] ^= 0xff;
        fs::write(&out, bytes).unwrap();
        assert!(unpack_appended(&out, &dir.path().join("cache")).is_err());
    }
}
