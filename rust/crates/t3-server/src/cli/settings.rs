//! A home's `settings.json`, changed key by key; a running server reads it as it is saved
//! (`resolveSettingsPaths`, `updateSettingsFile` in `cli/theme.ts`).

use std::io::ErrorKind;
use std::path::PathBuf;

use serde_json::{Map, Value};

use crate::config::ServerConfig;

use super::parser::Args;
use super::running_server::live_runtime_state;
use super::{Failure, Outcome};

/// How often a save starts over because the file changed under it.
const ATTEMPTS: usize = 5;

/// The state folder a command without a server works on. A dev server with an implicit home keeps
/// its state in `dev`: that one, unless a `userdata` server runs too.
pub fn state_dir(args: &Args) -> Result<PathBuf, Failure> {
    let configured = args.owned("base-dir").or_else(|| {
        std::env::var("T3CODE_HOME")
            .ok()
            .filter(|home| !home.trim().is_empty())
    });
    let implicit = configured.is_none();
    let base = ServerConfig::base_dir_from(configured)?;
    let (userdata, dev) = (base.join("userdata"), base.join("dev"));
    if implicit && live_runtime_state(&userdata).is_none() && live_runtime_state(&dev).is_some() {
        return Ok(dev);
    }
    Ok(userdata)
}

pub struct SettingsFile(pub PathBuf);

impl SettingsFile {
    pub fn of(args: &Args) -> Result<Self, Failure> {
        Ok(Self(state_dir(args)?.join("settings.json")))
    }

    /// The file's text and settings. A file that cannot be read is an error, so that nothing
    /// writes over settings it never saw.
    fn load(&self) -> Result<(String, Map<String, Value>), Failure> {
        let path = self.0.display();
        let raw = match std::fs::read(&self.0) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
            Err(_) => {
                return Err(Failure::error(
                    "ThemeSettingsUnreadableError",
                    format_args!(
                        "Could not read {path}. Fix its permissions, then run this again."
                    ),
                ));
            }
        };
        if raw.trim().is_empty() {
            return Ok((raw, Map::new()));
        }
        match crate::host::settings_file::parse_lenient(&raw) {
            Ok(Value::Object(settings)) => Ok((raw, settings)),
            _ => Err(Failure::error(
                "ThemeSettingsMalformedError",
                format_args!("{path} is not a JSON object. Fix or remove it, then run this again."),
            )),
        }
    }

    pub fn read(&self) -> Result<Map<String, Value>, Failure> {
        Ok(self.load()?.1)
    }

    pub fn update(&self, change: impl Fn(&mut Map<String, Value>)) -> Outcome {
        for _ in 0..ATTEMPTS {
            let (raw, mut settings) = self.load()?;
            change(&mut settings);
            let current = std::fs::read(&self.0).unwrap_or_default();
            if String::from_utf8_lossy(&current) != raw {
                continue;
            }
            let contents = format!("{:#}\n", Value::Object(settings));
            return crate::host::keybindings::write_atomically(&self.0, &contents).map_err(|_| {
                Failure::error(
                    "ThemeSettingsWriteError",
                    format_args!("Could not write {}.", self.0.display()),
                )
            });
        }
        Err(Failure::error(
            "ThemeSettingsBusyError",
            format_args!(
                "{} kept changing while writing (gave up after {ATTEMPTS} attempts). Try again.",
                self.0.display()
            ),
        ))
    }
}
