//! Publishing a theme file for `t3 theme set` (`publishThemeFile` in `cli/theme.ts`): its bytes
//! as they are, and the file it replaces kept until the theme is also selected.

use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use crate::mcp::tools::theme::{
    MAX_THEME_FILE_BYTES, PublishLock, UNPUBLISHABLE, decode_theme_file, has_colors, is_theme_id,
    published_themes, read_guarded, theme_ids,
};

use super::Failure;

pub const INVALID_ID: &str = "is not a valid theme id (lowercase letters, digits, and hyphens; not \
                              an appearance keyword)";

/// A published theme file whose selection is not saved yet.
pub struct Published {
    pub theme_id: String,
    destination: PathBuf,
    /// What it replaced.
    backup: Option<PathBuf>,
    inode: u64,
    _lock: PublishLock,
}

fn inode(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        fs::symlink_metadata(path).ok().map(|info| info.ino())
    }
    #[cfg(not(unix))]
    {
        fs::symlink_metadata(path).ok().map(|_| 0)
    }
}

impl Published {
    /// Puts back what was there, unless another publisher has written the file since.
    pub fn revert(self) {
        let current = inode(&self.destination);
        let ours = current == Some(self.inode);
        let _ = match &self.backup {
            Some(backup) if current.is_none() || ours => fs::rename(backup, &self.destination),
            Some(backup) => fs::remove_file(backup),
            None if ours => fs::remove_file(&self.destination),
            None => Ok(()),
        };
    }

    /// Drops the replaced file and returns the theme's ID.
    pub fn keep(self) -> String {
        if let Some(backup) = &self.backup {
            let _ = fs::remove_file(backup);
        }
        self.theme_id
    }
}

/// The theme file's text and the ID it is published under.
fn checked(source: &str, id: Option<&str>) -> Result<(String, String), Failure> {
    let unreadable = || {
        Failure::error(
            "ThemeFileUnreadableError",
            format_args!("Could not read {source}."),
        )
    };
    let info = fs::metadata(source).map_err(|_| unreadable())?;
    if !info.is_file() {
        return Err(unreadable());
    }
    if info.len() > MAX_THEME_FILE_BYTES {
        return Err(Failure::error(
            "ThemeFileTooLargeError",
            format_args!(
                "{source} is larger than {MAX_THEME_FILE_BYTES} bytes, which is more than a theme \
                 can publish."
            ),
        ));
    }
    let real = fs::canonicalize(source).map_err(|_| unreadable())?;
    let raw = read_guarded(&real).ok_or_else(unreadable)?;
    let file = serde_json::from_str(&raw)
        .ok()
        .and_then(|value| decode_theme_file(&value))
        .ok_or_else(|| {
            Failure::error(
                "ThemeFileInvalidError",
                format_args!(
                    "{source} is not a valid theme file. Use a theme exported from T3 Code, or a \
                     seeded file with name, appearance, canvas, and accent."
                ),
            )
        })?;
    if !has_colors(&file) {
        return Err(Failure::error(
            "ThemeFileColorlessError",
            format_args!("{source} has no colors to publish."),
        ));
    }
    let name = crate::workspace::paths::basename(source);
    let stem = match name
        .len()
        .checked_sub(5)
        .and_then(|at| name.split_at_checked(at))
    {
        Some((stem, suffix)) if suffix.eq_ignore_ascii_case(".json") => stem,
        _ => &name,
    };
    let theme_id = id.unwrap_or(stem);
    if !is_theme_id(theme_id) || UNPUBLISHABLE.contains(&theme_id) {
        return Err(Failure::error(
            "ThemeFileIdInvalidError",
            format_args!("\"{theme_id}\" {INVALID_ID}. Pass one with --id."),
        ));
    }
    Ok((raw, theme_id.to_owned()))
}

/// Moves the published file aside; `None` when there is none. The move lands on a file made for
/// it, so it fails rather than take a folder along.
fn set_aside(destination: &Path) -> std::io::Result<Option<PathBuf>> {
    let mut backup = destination.as_os_str().to_owned();
    backup.push(format!(".rollback-{}", uuid::Uuid::new_v4()));
    let backup = PathBuf::from(backup);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(&backup)?;
    match fs::rename(destination, &backup) {
        Ok(()) => Ok(Some(backup)),
        Err(error) => {
            let _ = fs::remove_file(&backup);
            if error.kind() == ErrorKind::NotFound {
                Ok(None)
            } else {
                Err(error)
            }
        }
    }
}

pub fn publish(themes: &Path, source: &str, id: Option<&str>) -> Result<Published, Failure> {
    let (raw, theme_id) = checked(source, id)?;
    let refused = |problem: &str| {
        Failure::error(
            "EnvironmentThemeRefusedError",
            format_args!("Theme \"{theme_id}\" {problem}"),
        )
    };
    let lock = PublishLock::acquire(themes).map_err(refused)?;
    let failed = |_: std::io::Error| {
        Failure::error(
            "ThemePublishError",
            format_args!("Could not publish the theme into {}.", themes.display()),
        )
    };
    let destination = themes.join(format!("{theme_id}.json"));
    let is_folder = || fs::symlink_metadata(&destination).is_ok_and(|info| info.is_dir());
    let folder = || {
        Failure::error(
            "ThemeDestinationDirectoryError",
            format_args!(
                "{} is a directory, so the theme cannot be published as \"{theme_id}\". Move it, \
                 or pass another id with --id.",
                destination.display()
            ),
        )
    };
    if is_folder() {
        return Err(folder());
    }
    let served_before = theme_ids(&published_themes(themes));
    let staging = PathBuf::from(format!(
        "{}.staging-{}",
        destination.display(),
        std::process::id()
    ));
    let _ = fs::remove_file(&staging);
    // Creating it anew never follows a link someone left under this predictable name. The bytes
    // stay as they are: a line break more could pass the size limit.
    fs::File::create_new(&staging)
        .and_then(|mut file| file.write_all(raw.as_bytes()))
        .map_err(failed)?;
    let staged = inode(&staging).unwrap_or_default();
    let backup = match set_aside(&destination) {
        Ok(backup) => backup,
        Err(error) => {
            let _ = fs::remove_file(&staging);
            return Err(if is_folder() { folder() } else { failed(error) });
        }
    };
    let published = Published {
        theme_id: theme_id.clone(),
        destination,
        backup,
        inode: staged,
        _lock: lock,
    };
    if let Err(error) = fs::rename(&staging, &published.destination) {
        let _ = fs::remove_file(&staging);
        published.revert();
        return Err(failed(error));
    }
    let served = theme_ids(&published_themes(themes));
    if served.contains(&theme_id) && served_before.iter().all(|id| served.contains(id)) {
        return Ok(published);
    }
    published.revert();
    Err(refused(&format!(
        "could not be published. Check the theme count and total size in {}.",
        themes.display()
    )))
}
