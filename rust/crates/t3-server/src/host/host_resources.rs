//! `server.getHostResources` (`resourceTelemetry/HostResources.ts` `sample`): CPU use over 200 ms
//! on the CPUs this server may use (cgroup v2 `cpu.max` caps it), memory left (cgroup
//! `memory.max` caps it), and local storage volumes, T3's own first. Linux reads `/proc`; other
//! platforms report no CPU use and only T3's volumes.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

use crate::agent_scope::{self, ControlGroups};

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
pub(super) const CGROUP_ROOT: &str = "/sys/fs/cgroup";
const MAX_REPORTED_DISKS: usize = 16;

static CACHE: LazyLock<Mutex<Option<(Instant, Value)>>> = LazyLock::new(|| Mutex::new(None));

pub(super) fn read(path: impl AsRef<Path>) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn capture_number(text: &str, pattern: &str) -> Option<f64> {
    Regex::new(pattern)
        .ok()?
        .captures(text)?
        .get(1)?
        .as_str()
        .parse()
        .ok()
}

fn parse_cpu_list(list: &str) -> Option<HashSet<u32>> {
    let mut out = HashSet::new();
    for part in list.split(',').filter(|p| !p.is_empty()) {
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b): (u32, u32) = (a.parse().ok()?, b.parse().ok()?);
                out.extend(a..=b);
            }
            None => {
                out.insert(part.parse().ok()?);
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

#[derive(Clone, Copy)]
pub(super) struct Cpu {
    pub idle: f64,
    pub total: f64,
    pub count: usize,
    pub quota: Option<f64>,
    pub usage: Option<f64>,
    pub at: Instant,
}

/// `pinnedCpu`: /proc/stat counters of the allowed CPUs.
fn pinned_cpu(stat: &str, allowed: &HashSet<u32>) -> Option<(f64, f64, usize)> {
    let (mut idle, mut total, mut count) = (0.0, 0.0, 0);
    for line in stat.lines() {
        let Some(rest) = line.strip_prefix("cpu") else {
            continue;
        };
        let Some((id, fields)) = rest.split_once(' ') else {
            continue;
        };
        let Ok(id) = id.parse::<u32>() else {
            continue;
        };
        if !allowed.contains(&id) {
            continue;
        }
        let counters: Vec<f64> = fields
            .split_whitespace()
            .map(|f| f.parse().unwrap_or(0.0))
            .collect();
        let at = |i: usize| counters.get(i).copied().unwrap_or(0.0);
        let cpu_idle = at(3) + at(4);
        idle += cpu_idle;
        total += cpu_idle + at(0) + at(1) + at(2) + at(5) + at(6) + at(7);
        count += 1;
    }
    (count > 0).then_some((idle, total, count))
}

pub(super) fn server_cgroup() -> Option<String> {
    let cgroup = read("/proc/self/cgroup");
    let path = Regex::new(r"(?m)^0::(/.*)$")
        .ok()?
        .captures(&cgroup)?
        .get(1)?
        .as_str()
        .trim_end_matches('/')
        .to_owned();
    Some(format!("{CGROUP_ROOT}{path}"))
}

/// The CPUs a cgroup's `cpu.max` allows, and its `usage_usec`.
pub(super) fn read_cpu_limit(cgroup: Option<&str>) -> (Option<f64>, Option<f64>) {
    let quota = cgroup
        .map(|c| read(format!("{c}/cpu.max")))
        .and_then(|text| {
            let (quota, period) = text.trim().split_once(' ')?;
            Some(quota.parse::<f64>().ok()? / period.parse::<f64>().ok()?)
        });
    let usage = quota.and_then(|_| {
        capture_number(
            &read(format!("{}/cpu.stat", cgroup?)),
            r"(?m)^usage_usec (\d+)$",
        )
    });
    (quota, usage)
}

pub(super) fn read_cpu(cgroup: Option<&str>) -> Option<Cpu> {
    let allowed = capture_number_str(
        &read("/proc/self/status"),
        r"(?m)^Cpus_allowed_list:\s*(\S+)$",
    )
    .and_then(|list| parse_cpu_list(&list));
    let stat = read("/proc/stat");
    let (idle, total, count) = pinned_cpu(&stat, allowed.as_ref()?)?;
    let (quota, usage) = read_cpu_limit(cgroup);
    Some(Cpu {
        idle,
        total,
        count,
        quota,
        usage,
        at: Instant::now(),
    })
}

fn capture_number_str(text: &str, pattern: &str) -> Option<String> {
    Some(
        Regex::new(pattern)
            .ok()?
            .captures(text)?
            .get(1)?
            .as_str()
            .to_owned(),
    )
}

fn unescape_mount_field(value: &str) -> String {
    static OCTAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\\([0-7]{3})").expect("octal"));
    OCTAL
        .replace_all(value, |c: &regex::Captures| {
            u32::from_str_radix(&c[1], 8)
                .ok()
                .and_then(char::from_u32)
                .map(String::from)
                .unwrap_or_default()
        })
        .into_owned()
}

fn normalize_posix(path: &str) -> String {
    if path.len() > 1 && path.ends_with('/') {
        path.trim_end_matches('/').to_owned()
    } else {
        path.to_owned()
    }
}

fn posix_contains(parent: &str, target: &str) -> bool {
    let base = normalize_posix(parent);
    let child = normalize_posix(target);
    base == "/" || child == base || child.starts_with(&format!("{base}/"))
}

const LINUX_STORAGE_FS_TYPES: &[&str] = &[
    "ext2", "ext3", "ext4", "xfs", "btrfs", "f2fs", "jfs", "reiserfs", "vfat", "exfat", "ntfs",
    "ntfs3", "fuseblk", "bcachefs", "apfs", "hfs", "hfsplus", "ufs", "nilfs2", "drvfs",
];
const LINUX_IGNORED_MOUNT_PREFIXES: &[&str] = &[
    "/boot",
    "/efi",
    "/recovery",
    "/snap",
    "/dev",
    "/proc",
    "/sys",
    "/run",
    "/etc",
    "/usr",
    "/var/lib/docker",
    "/var/lib/containers",
    "/var/lib/kubelet",
    "/var/lib/snapd",
    "/var/snap",
];

struct RawMount {
    mount: String,
    root: String,
    fs_type: String,
    source: String,
    options: Vec<String>,
    super_options: Vec<String>,
    key: String,
}

/// `parseLinuxMounts`: local storage mounts, deduplicated across bind mounts and subvolumes.
pub fn parse_linux_mounts(mount_info: &str, t3_dirs: &[String]) -> Vec<(String, bool)> {
    let mut visible: Vec<RawMount> = Vec::new();
    for line in mount_info.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let fields: Vec<&str> = line.split(' ').collect();
        let Some(separator) = fields.iter().skip(6).position(|f| *f == "-").map(|p| p + 6) else {
            continue;
        };
        let major_minor = fields.get(2).copied().unwrap_or_default();
        let root = unescape_mount_field(fields.get(3).copied().unwrap_or_default());
        let mount = normalize_posix(&unescape_mount_field(
            fields.get(4).copied().unwrap_or_default(),
        ));
        if !mount.starts_with('/') {
            continue;
        }
        let options = fields
            .get(5)
            .copied()
            .unwrap_or_default()
            .split(',')
            .map(str::to_owned)
            .collect();
        let fs_type = fields
            .get(separator + 1)
            .copied()
            .unwrap_or_default()
            .to_owned();
        let source = unescape_mount_field(fields.get(separator + 2).copied().unwrap_or_default());
        let super_options = fields
            .get(separator + 3)
            .copied()
            .unwrap_or_default()
            .split([',', ';'])
            .map(str::to_owned)
            .collect();
        let key = if !major_minor.is_empty() && (!major_minor.starts_with("0:") || fs_type == "9p")
        {
            format!("dev:{major_minor}")
        } else if source.starts_with("/dev/") {
            format!("src:{source}")
        } else {
            format!("mount:{mount}")
        };
        visible.retain(|m| m.mount != mount);
        visible.push(RawMount {
            mount,
            root,
            fs_type,
            source,
            options,
            super_options,
            key,
        });
    }
    let mut t3_keys = HashSet::new();
    for dir in t3_dirs {
        let deepest = visible
            .iter()
            .filter(|m| posix_contains(&m.mount, dir))
            .fold(None::<&RawMount>, |best, m| match best {
                Some(b) if b.mount.len() >= m.mount.len() => Some(b),
                _ => Some(m),
            });
        if let Some(deepest) = deepest {
            t3_keys.insert(deepest.key.clone());
        }
    }
    static LOOP: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^/dev/(?:loop|zram|ram|sr)\d*").expect("loop"));
    static WSL_PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^path=[A-Za-z]:\\?$").expect("wsl"));
    let prefers = |candidate: &RawMount, current: &RawMount| {
        if (candidate.mount == "/") != (current.mount == "/") {
            return candidate.mount == "/";
        }
        if (candidate.root == "/") != (current.root == "/") {
            return candidate.root == "/";
        }
        if candidate.mount.len() != current.mount.len() {
            return candidate.mount.len() < current.mount.len();
        }
        candidate.mount < current.mount
    };
    let mut kept: Vec<&RawMount> = Vec::new();
    for entry in &visible {
        let wsl_drive = entry.fs_type == "9p"
            && entry.super_options.iter().any(|o| o == "aname=drvfs")
            && entry.super_options.iter().any(|o| WSL_PATH.is_match(o));
        if !LINUX_STORAGE_FS_TYPES.contains(&entry.fs_type.as_str()) && !wsl_drive {
            continue;
        }
        if LOOP.is_match(&entry.source) {
            continue;
        }
        if entry.options.iter().any(|o| o == "ro") && entry.mount != "/" {
            continue;
        }
        let is_t3 = t3_keys.contains(&entry.key);
        if !is_t3
            && !posix_contains("/run/media", &entry.mount)
            && LINUX_IGNORED_MOUNT_PREFIXES
                .iter()
                .any(|prefix| posix_contains(prefix, &entry.mount))
        {
            continue;
        }
        match kept.iter().position(|k| k.key == entry.key) {
            Some(index) => {
                if prefers(entry, kept[index]) {
                    kept[index] = entry;
                }
            }
            None => kept.push(entry),
        }
    }
    kept.into_iter()
        .map(|m| (m.mount.clone(), t3_keys.contains(&m.key)))
        .collect()
}

pub(super) fn disk_space(dir: &str) -> Option<(u64, u64)> {
    let stats = rustix::fs::statvfs(dir).ok()?;
    let total = stats.f_blocks.checked_mul(stats.f_frsize)?;
    let free = stats.f_bavail.checked_mul(stats.f_frsize)?.min(total);
    Some((free, total))
}

fn disk_rank(free: u64, total: u64) -> u8 {
    let (free, total) = (free as f64, total as f64);
    if free < (5.0 * GIB).min(total * 0.05) {
        2
    } else if free < (20.0 * GIB).min(total * 0.15) {
        1
    } else {
        0
    }
}

fn sample(t3_dirs: &[String], agents: Option<&ControlGroups>) -> Value {
    let linux = cfg!(target_os = "linux");
    let cgroup = if linux { server_cgroup() } else { None };
    let before = if linux {
        read_cpu(cgroup.as_deref())
    } else {
        None
    };
    std::thread::sleep(Duration::from_millis(200));
    let after = if linux {
        read_cpu(cgroup.as_deref())
    } else {
        None
    };
    let mut cpu_count = after
        .map(|c| c.count)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, std::num::NonZero::get));
    let mut cpu_utilization: Option<f64> = None;
    if let (Some(before), Some(after)) = (before, after) {
        let total_delta = after.total - before.total;
        let idle_delta = after.idle - before.idle;
        let host = (before.count == after.count && total_delta > 0.0 && idle_delta >= 0.0)
            .then(|| (1.0 - idle_delta / total_delta).clamp(0.0, 1.0));
        cpu_utilization = host;
        if let Some(quota) = after.quota {
            let capacity = quota.min(after.count as f64);
            cpu_count = (capacity.floor() as usize).max(1);
            let elapsed_micros = after.at.duration_since(before.at).as_micros() as f64;
            let cgroup_idle = match (before.usage, after.usage) {
                (Some(b), Some(a)) if elapsed_micros > 0.0 => {
                    Some(capacity - (a - b) / elapsed_micros)
                }
                _ => None,
            };
            let host_idle = host.map(|h| after.count as f64 * (1.0 - h));
            let idle = match (cgroup_idle, host_idle) {
                (Some(c), Some(h)) => Some(c.min(h)),
                (c, h) => c.or(h),
            };
            cpu_utilization = idle.map(|idle| (1.0 - idle / capacity).clamp(0.0, 1.0));
        }
    }
    let meminfo = read("/proc/meminfo");
    let mut total_memory =
        capture_number(&meminfo, r"(?m)^MemTotal:\s+(\d+)\s+kB$").unwrap_or(0.0) * 1024.0;
    let mut available_memory = capture_number(&meminfo, r"(?m)^MemAvailable:\s+(\d+)\s+kB$")
        .or_else(|| capture_number(&meminfo, r"(?m)^MemFree:\s+(\d+)\s+kB$"))
        .unwrap_or(0.0)
        * 1024.0;
    // Agents in a slice outside the server's cgroup use host memory, not the server's memory.max.
    let limited = cgroup.as_ref().filter(|cgroup| {
        agents.is_none_or(|agents| {
            format!("{CGROUP_ROOT}{}/", agents.slice).starts_with(&format!("{cgroup}/"))
        })
    });
    if let Some(cgroup) = limited {
        let max = capture_number(&read(format!("{cgroup}/memory.max")), r"(?m)^(\d+)$");
        let current = max.and_then(|_| {
            capture_number(&read(format!("{cgroup}/memory.current")), r"(?m)^(\d+)$")
        });
        if let (Some(max), Some(current)) = (max, current) {
            total_memory = total_memory.min(max);
            let reclaimable = capture_number(
                &read(format!("{cgroup}/memory.stat")),
                r"(?m)^inactive_file (\d+)$",
            )
            .unwrap_or(0.0);
            available_memory = available_memory.min(max - (current - reclaimable));
        }
    }
    let primary: Vec<Option<(u64, u64)>> = t3_dirs.iter().map(|d| disk_space(d)).collect();
    let disk = primary
        .iter()
        .flatten()
        .fold(None::<(u64, u64)>, |chosen, &(free, total)| match chosen {
            Some((cf, ct))
                if disk_rank(free, total) < disk_rank(cf, ct)
                    || (disk_rank(free, total) == disk_rank(cf, ct) && free >= cf) =>
            {
                Some((cf, ct))
            }
            _ => Some((free, total)),
        });
    let mut stats: HashMap<String, Option<(u64, u64)>> = t3_dirs
        .iter()
        .cloned()
        .zip(primary.iter().copied())
        .collect();
    let resolved: Vec<String> = t3_dirs
        .iter()
        .map(|d| std::fs::canonicalize(d).map_or_else(|_| d.clone(), |p| p.display().to_string()))
        .collect();
    let mounts = if linux {
        let discovered = parse_linux_mounts(&read("/proc/self/mountinfo"), &resolved);
        let (t3, other): (Vec<_>, Vec<_>) = discovered.into_iter().partition(|(_, t3)| *t3);
        t3.into_iter()
            .chain(other)
            .take(MAX_REPORTED_DISKS)
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };
    let mut disks: Vec<Value> = Vec::new();
    for (mount, is_t3) in &mounts {
        let entry = stats
            .entry(mount.clone())
            .or_insert_with(|| disk_space(mount));
        let Some((free, total)) = *entry else {
            continue;
        };
        if total == 0 {
            continue;
        }
        let mut disk = json!({"mount": mount, "freeBytes": free, "totalBytes": total});
        if *is_t3 {
            disk["isT3Storage"] = json!(true);
        }
        disks.push(disk);
    }
    disks.sort_by(|a, b| {
        let t3 = |d: &Value| d["isT3Storage"] == json!(true);
        t3(b)
            .cmp(&t3(a))
            .then_with(|| b["totalBytes"].as_u64().cmp(&a["totalBytes"].as_u64()))
            .then_with(|| {
                crate::workspace::entries::locale_compare(
                    a["mount"].as_str().unwrap_or_default(),
                    b["mount"].as_str().unwrap_or_default(),
                )
            })
    });
    let sampled_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);
    let mut snapshot = json!({
        "sampledAt": sampled_at,
        "cpuUtilization": cpu_utilization,
        "cpuCount": cpu_count,
        "availableMemoryBytes": total_memory.min(available_memory.max(0.0)) as u64,
        "totalMemoryBytes": total_memory as u64,
        "diskFreeBytes": disk.map(|d| d.0),
        "diskTotalBytes": disk.map(|d| d.1),
    });
    if !disks.is_empty() {
        snapshot["disks"] = json!(disks);
    }
    snapshot
}

/// `HostResources.read`, sampled at most every 5 seconds.
pub async fn read_snapshot(base_dir: &Path, worktrees_dir: &Path) -> Value {
    if let Some((at, snapshot)) = CACHE.lock().expect("host cache").as_ref()
        && at.elapsed() < Duration::from_secs(5)
    {
        return snapshot.clone();
    }
    // `[...new Set([baseDir, worktreesDir])]`: base first.
    let mut dirs = vec![base_dir.display().to_string()];
    if !dirs.contains(&worktrees_dir.display().to_string()) {
        dirs.push(worktrees_dir.display().to_string());
    }
    let agents = agent_scope::control_groups().await;
    let snapshot = tokio::task::spawn_blocking(move || sample(&dirs, agents.as_ref()))
        .await
        .unwrap_or(Value::Null);
    *CACHE.lock().expect("host cache") = Some((Instant::now(), snapshot.clone()));
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_mounts_collapse_to_their_device() {
        let info = "\
29 1 0:27 /@ / rw,relatime shared:1 - btrfs /dev/nvme0n1p2 rw,ssd
30 29 0:27 /@home /home rw,relatime shared:2 - btrfs /dev/nvme0n1p2 rw,ssd
31 29 0:28 / /proc rw - proc proc rw
40 29 8:17 / /mnt/storage rw,relatime - ext4 /dev/sdb1 rw
41 29 7:0 / /snap/x ro - squashfs /dev/loop0 ro
";
        let mounts = parse_linux_mounts(info, &["/home/u/.t3".to_owned()]);
        assert_eq!(
            mounts,
            [("/".to_owned(), true), ("/mnt/storage".to_owned(), false)]
        );
    }
}
