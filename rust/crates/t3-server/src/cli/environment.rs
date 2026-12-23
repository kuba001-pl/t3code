//! `t3 environment` (`cli/environment.ts`): this environment's name, and its links to others.
//! Links live in the home's database and secrets, so they work without a server.

use std::io::Read as _;

use futures_util::StreamExt as _;
use serde_json::json;

use crate::mcp_oauth::js_trim;
use crate::peer::{self, LinkError, LinkInput};
use crate::time::format_iso;
use crate::{SharedState, environment};

use super::home::{self, Home};
use super::parser::Args;
use super::settings::SettingsFile;
use super::{Failure, Outcome};

const NAME_MAX_LENGTH: usize = 64;
/// Pairings a batch opens at once, so a fleet is not signed in to all at the same moment.
const BATCH_CONCURRENCY: usize = 4;

fn usage(tag: &'static str, detail: impl std::fmt::Display) -> Failure {
    Failure::error(tag, detail)
}

/// A refused or unreachable link is an expected outcome.
fn refused(error: LinkError) -> Failure {
    Failure::User(error.message)
}

fn name(args: &Args) -> Outcome {
    let settings = SettingsFile::of(args)?;
    let name = args.argument("name").map(js_trim);
    if args.flag("reset") {
        if name.is_some() {
            return Err(usage(
                "EnvironmentNameUsageError",
                "Pass a name or --reset, not both.",
            ));
        }
        settings.update(|settings| {
            settings.shift_remove("environmentName");
        })?;
        println!("This environment uses its machine name again.\n");
        return Ok(());
    }
    let Some(name) = name else {
        let saved = settings.read()?;
        let saved = saved.get("environmentName").and_then(|name| name.as_str());
        match saved.map(js_trim).filter(|name| !name.is_empty()) {
            Some(saved) => println!("{saved}\n"),
            None => println!(
                "{} (the machine name)\n",
                environment::machine_label(std::path::Path::new(""))
            ),
        }
        return Ok(());
    };
    if name.is_empty() || name.encode_utf16().count() > NAME_MAX_LENGTH {
        return Err(usage(
            "EnvironmentNameUsageError",
            format_args!(
                "Use a name of 1 to {NAME_MAX_LENGTH} characters, or --reset for the machine name."
            ),
        ));
    }
    settings.update(|settings| {
        settings.insert("environmentName".into(), json!(name));
    })?;
    println!("Renamed this environment to {name}.\n");
    Ok(())
}

/// One line of a batch: `<url> <pairing-code>`.
struct Entry<'a> {
    line: usize,
    url: &'a str,
    code: Option<&'a str>,
}

impl Entry<'_> {
    /// The address's origin: a user name, password, path or query in it may be a secret, and
    /// output is kept in logs.
    fn name(&self) -> String {
        match url::Url::parse(self.url) {
            Ok(url) if matches!(url.scheme(), "http" | "https") => {
                url.origin().ascii_serialization()
            }
            _ => format!("line {}", self.line),
        }
    }
}

fn entries(text: &str) -> Vec<Entry<'_>> {
    text.lines()
        .enumerate()
        .filter_map(|(index, line)| {
            let line = js_trim(line);
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let mut fields = line.split_whitespace();
            let url = fields.next()?;
            let code = fields.next().filter(|_| fields.next().is_none());
            Some(Entry {
                line: index + 1,
                url,
                code,
            })
        })
        .collect()
}

/// Links one entry; whether it is linked now, and the line that says so without its code.
async fn link_entry(state: &SharedState, entry: &Entry<'_>, access: &str) -> (bool, String) {
    let Some(code) = entry.code else {
        let line = entry.line;
        return (
            false,
            format!("line {line}: failed: expected `<url> <pairing-code>`"),
        );
    };
    let input = LinkInput {
        urls: vec![entry.url.to_owned()],
        pairing_code: code.to_owned(),
        access: access.to_owned(),
        ..LinkInput::default()
    };
    let name = entry.name();
    match peer::link(state, &input, true).await {
        Ok((link, already)) => {
            let who = format!("{} ({})", link.label, link.environment_id);
            let said = if already {
                format!("{name}: already linked as {who}, left as it is")
            } else {
                format!("{name}: linked {who} with {} access", link.access)
            };
            (true, said)
        }
        Err(error) => {
            let kind = match error.kind() {
                "unreachable" => "unreachable",
                "code_refused" => "code refused",
                "wrong_environment" => "wrong environment answered",
                _ => "failed",
            };
            (false, format!("{name}: {kind}: {}", error.message))
        }
    }
}

async fn link_batch(state: &SharedState, text: &str, access: &str) -> Outcome {
    let entries = entries(text);
    if entries.is_empty() {
        return Err(usage(
            "EnvironmentLinkUsageError",
            "Nothing to link: expected lines of `<url> <pairing-code>`.",
        ));
    }
    let outcomes: Vec<(bool, String)> = futures_util::stream::iter(&entries)
        .map(|entry| link_entry(state, entry, access))
        .buffered(BATCH_CONCURRENCY)
        .collect()
        .await;
    let total = outcomes.len();
    let linked = outcomes.iter().filter(|(linked, _)| *linked).count();
    let lines: Vec<String> = outcomes.into_iter().map(|(_, line)| line).collect();
    println!("{}\n\n{linked} of {total} linked.\n", lines.join("\n"));
    if linked == total {
        return Ok(());
    }
    Err(usage(
        "EnvironmentLinkBatchError",
        format_args!(
            "{} of {total} environments were not linked.",
            total - linked
        ),
    ))
}

fn read_batch(from: &str) -> Result<String, Failure> {
    let mut bytes = Vec::new();
    let read = if from == "-" {
        std::io::stdin().read_to_end(&mut bytes)
    } else {
        std::fs::File::open(crate::workspace::paths::expand_home(from))
            .and_then(|mut file| file.read_to_end(&mut bytes))
    };
    read.map_err(|error| Failure::error("PlatformError", error))?;
    let text = String::from_utf8_lossy(&bytes);
    Ok(text.strip_prefix('\u{FEFF}').unwrap_or(&text).to_owned())
}

fn state(args: &Args) -> Result<SharedState, Failure> {
    Home::open(home::config(args, true)?)?.offline_state()
}

async fn link(args: &Args) -> Outcome {
    let (url, code) = (args.argument("url"), args.text("pairing-code"));
    let alternates = args.all("url");
    let access = args.text("access").unwrap_or("approval-required");
    if let Some(from) = args.text("from") {
        if url.is_some() || code.is_some() || !alternates.is_empty() {
            return Err(usage(
                "EnvironmentLinkUsageError",
                "--from takes its addresses and pairing codes from the file.",
            ));
        }
        let text = read_batch(from)?;
        return link_batch(&state(args)?, &text, access).await;
    }
    let (Some(url), Some(code)) = (url, code) else {
        return Err(usage(
            "EnvironmentLinkUsageError",
            "Give an address and --pairing-code, or --from <file>.",
        ));
    };
    let input = LinkInput {
        urls: std::iter::once(url.to_owned()).chain(alternates).collect(),
        pairing_code: code.to_owned(),
        access: access.to_owned(),
        ..LinkInput::default()
    };
    let (linked, _) = peer::link(&state(args)?, &input, false)
        .await
        .map_err(refused)?;
    println!(
        "Linked {} ({}) with {} access, until {}.\n",
        linked.label,
        linked.environment_id,
        linked.access,
        format_iso(linked.expires_at)
    );
    Ok(())
}

async fn list(args: &Args) -> Outcome {
    let links = peer::list(&state(args)?).await.map_err(refused)?;
    if args.flag("json") {
        println!("{}\n", json!(links));
        return Ok(());
    }
    if links.is_empty() {
        println!("No linked environments.\n");
        return Ok(());
    }
    let shown: Vec<String> = links
        .iter()
        .map(|link| {
            let text = |key: &str| link[key].as_str().unwrap_or_default();
            let urls: Vec<&str> = link["urls"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|url| url.as_str())
                .collect();
            let error = link["lastError"]
                .as_str()
                .map(|error| format!("\n  last error: {error}"))
                .unwrap_or_default();
            format!(
                "{} ({})\n  {}, access {}, expires {}\n  {}{error}",
                text("label"),
                text("environmentId"),
                text("status"),
                text("access"),
                text("expiresAt"),
                urls.join(", ")
            )
        })
        .collect();
    println!("{}\n", shown.join("\n\n"));
    Ok(())
}

async fn unlink(args: &Args) -> Outcome {
    let id = args.argument("environment-id").unwrap_or_default();
    let (removed, ended_there) = peer::unlink(&state(args)?, id).await.map_err(refused)?;
    if !removed {
        println!("No linked environment {id}.\n");
    } else if ended_there {
        println!("Forgot {id} and ended its session there.\n");
    } else {
        println!(
            "Forgot {id}. It did not answer, so revoke it in that environment's Sharing & access \
             to end its session there.\n"
        );
    }
    Ok(())
}

pub async fn run(command: &str, args: &Args) -> Outcome {
    match command {
        "name" => name(args),
        "link" => link(args).await,
        "list" => list(args).await,
        "unlink" => unlink(args).await,
        _ => Err(Failure::Help(Vec::new())),
    }
}
