//! Pi keeps a conversation as a tree of entries in one session file. A rewind or a fork takes the
//! branch up to the first discarded prompt, which Pi copies into a new file (`fork`). Old records
//! name entries without their file, so those are found again in the sibling session files
//! (`packages/provider-pi`'s `rollbackThread` and `forkThread`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{Value, json};

use super::native_fork::NativeFork;
use super::pi::{LIFECYCLE_TIMEOUT, PiSession, REQUEST_TIMEOUT, launch_settings, resolve};
use super::pi_adapter::native_ref;
use super::pi_launch::RpcLaunch;
use super::pi_rpc::PiClient;
use super::rollback::RollbackTarget;
use super::{Providers, lock};
use crate::orchestration::sink::Event;
use crate::orchestration::str_field;
use crate::time::{now_iso, parse_iso};

const UNVERIFIED: &str = "Pi rollback could not verify the retained session head";
const FORK_CANCELLED: &str = "A Pi extension cancelled the session fork";

struct Entry {
    parent: Option<String>,
    user: bool,
    label: bool,
    timestamp: Option<i64>,
}

/// `PiSessionListing`: the session tree and its active leaf.
pub(super) struct Listing {
    entries: HashMap<String, Entry>,
    pub(super) leaf: Option<String>,
}

pub(super) struct Walk {
    pub(super) entry_count: usize,
    /// Newest first.
    pub(super) user_ids: Vec<String>,
    pub(super) reached_stop: bool,
}

fn nullable(value: Option<&Value>) -> Option<Option<String>> {
    match value? {
        Value::Null => Some(None),
        Value::String(text) => Some(Some(text.clone())),
        _ => None,
    }
}

/// `readPiSessionEntry`.
fn read_entry(value: &Value) -> Option<(String, Entry)> {
    Some((
        value["id"].as_str()?.to_owned(),
        Entry {
            parent: nullable(value.get("parentId"))?,
            user: value["type"] == "message" && value["message"]["role"] == "user",
            label: value["type"] == "label",
            timestamp: value["timestamp"].as_str().and_then(parse_iso),
        },
    ))
}

pub(super) fn entry_id(line: &Value) -> Option<String> {
    read_entry(line).map(|(id, _)| id)
}

impl Listing {
    /// `piSessionListing` of a `get_entries` answer.
    pub(super) fn of(data: &Value) -> Option<Self> {
        let leaf = nullable(data.get("leafId"))?;
        let mut entries = HashMap::new();
        for value in data["entries"].as_array()? {
            let (id, entry) = read_entry(value)?;
            if entries.insert(id, entry).is_some() {
                return None;
            }
        }
        Some(Self { entries, leaf })
    }

    /// `readSessionFile`.
    fn read(file: &Path) -> Option<Self> {
        let text = std::fs::read(file).ok()?;
        let mut listing = Self {
            entries: HashMap::new(),
            leaf: None,
        };
        for line in text.split(|byte| *byte == b'\n') {
            if let Some((id, entry)) = serde_json::from_slice::<Value>(line)
                .ok()
                .as_ref()
                .and_then(read_entry)
            {
                listing.leaf = Some(id.clone());
                listing.entries.insert(id, entry);
            }
        }
        Some(listing)
    }

    pub(super) fn has(&self, id: &str) -> bool {
        self.entries.contains_key(id)
    }

    fn time(&self, id: &str) -> Option<i64> {
        self.entries.get(id)?.timestamp
    }

    /// `walkPiBranch`: from `from` back to `stop`, or to the root without one.
    pub(super) fn walk(&self, from: Option<&str>, stop: Option<&str>) -> Option<Walk> {
        let mut visited = HashSet::new();
        let mut user_ids = Vec::new();
        let mut current = from;
        while let Some(id) = current.filter(|id| Some(*id) != stop) {
            let Some(entry) = self.entries.get(id) else {
                break;
            };
            if !visited.insert(id) {
                return None;
            }
            if entry.user {
                user_ids.push(id.to_owned());
            }
            current = entry.parent.as_deref();
        }
        Some(Walk {
            entry_count: visited.len(),
            user_ids,
            reached_stop: current == stop,
        })
    }

    fn reaches(&self, from: Option<&str>, stop: Option<&str>) -> bool {
        self.walk(from, stop).is_some_and(|walk| walk.reached_stop)
    }

    /// `piUserEntryInWindow`.
    fn prompt_between(&self, id: &str, from: i64, to: i64) -> bool {
        self.entries.get(id).is_some_and(|entry| {
            entry.user && entry.timestamp.is_some_and(|at| at >= from && at <= to)
        })
    }

    /// `piContentPath`: Pi's fork drops label entries and adds them again with new ids.
    fn content_path(&self, head: Option<&str>) -> Option<Vec<&str>> {
        let mut path = Vec::new();
        let mut visited = HashSet::new();
        let mut current = head;
        while let Some(id) = current {
            let (id, entry) = self.entries.get_key_value(id)?;
            if !visited.insert(id) {
                return None;
            }
            if !entry.label {
                path.push(id.as_str());
            }
            current = entry.parent.as_deref();
        }
        Some(path)
    }

    /// `piSameHistory`.
    fn same_history(&self, head: Option<&str>, other: &Self, other_head: Option<&str>) -> bool {
        self.content_path(head)
            .is_some_and(|path| Some(path) == other.content_path(other_head))
    }

    /// `piRetainedCheckpoint`: where the kept turn ends, and the later prompt to fork at when an
    /// extension left one in the file.
    fn retained(&self, target: &str, completed_at: Option<i64>) -> Option<Retained> {
        let leaf = self.leaf.as_deref()?;
        let walk = self.walk(Some(leaf), Some(target))?;
        if !walk.reached_stop || !self.has(target) {
            return None;
        }
        // Steers stay within the kept turn.
        for id in walk.user_ids.iter().rev() {
            if self.time(id)? >= completed_at? {
                return Some(Retained {
                    head: self.entries[id].parent.clone()?,
                    fork_entry: Some(id.clone()),
                });
            }
        }
        Some(Retained {
            head: leaf.to_owned(),
            fork_entry: None,
        })
    }
}

struct Retained {
    head: String,
    fork_entry: Option<String>,
}

/// `PiHistoricalCheckpoint`.
struct Historical {
    file: String,
    listing: Listing,
    retained: Retained,
}

/// `PiForkBoundary`: the first discarded turn that left something on the branch.
#[derive(Clone)]
enum Boundary<'a> {
    Nothing,
    Entry {
        id: String,
        turn: &'a Value,
        target: Option<&'a Value>,
    },
    /// The turn still carries its synthetic ref; its entry is looked up in the tree.
    Uncaptured {
        turn: &'a Value,
        target: Option<&'a Value>,
    },
}

impl Boundary<'_> {
    fn turn(&self) -> Option<&Value> {
        match self {
            Self::Nothing => None,
            Self::Entry { turn, .. } | Self::Uncaptured { turn, .. } => Some(turn),
        }
    }

    fn file(&self) -> Option<&str> {
        self.turn().and_then(turn_file)
    }
}

fn turn_file(turn: &Value) -> Option<&str> {
    turn["nativeThreadRef"]["nativeId"].as_str()
}

/// `piTurnEntryId`.
fn turn_entry(turn: &Value) -> Option<&str> {
    let reference = &turn["nativeTurnRef"];
    (reference["strength"] == "strong")
        .then(|| reference["nativeId"].as_str())
        .flatten()
}

fn ordinal(turn: &Value) -> i64 {
    turn["ordinal"].as_i64().unwrap_or_default()
}

fn time(turn: &Value, key: &str) -> Option<i64> {
    turn[key].as_str().and_then(parse_iso)
}

/// `piForkBoundary`.
fn fork_boundary<'a>(
    target: Option<&'a Value>,
    turns: &'a [Value],
    session_file: Option<&str>,
) -> Boundary<'a> {
    let after = target.map_or(0, ordinal);
    let Some(turn) = turns
        .iter()
        .filter(|turn| {
            ordinal(turn) > after
                && !turn["nativeTurnRef"].is_null()
                && session_file.is_none_or(|file| turn_file(turn) == Some(file))
        })
        .min_by_key(|turn| ordinal(turn))
    else {
        return Boundary::Nothing;
    };
    match turn_entry(turn) {
        Some(id) => Boundary::Entry {
            id: id.to_owned(),
            turn,
            target,
        },
        None => Boundary::Uncaptured { turn, target },
    }
}

/// `piUncapturedForkEntry`: the earliest prompt between the kept turn's end and the boundary
/// turn's. A resumed wake can precede its T3 turn, so the window opens before the turn started.
fn uncaptured_entry(
    listing: &Listing,
    turn: &Value,
    target: Option<&Value>,
    created_at: Option<i64>,
) -> Option<String> {
    let started = time(turn, "startedAt")?;
    let from = match target {
        None => created_at.map_or(started, |created| created.min(started)),
        Some(target) => time(target, "completedAt").unwrap_or(started),
    };
    let to = time(turn, "completedAt").unwrap_or(i64::MAX);
    let stop = target.and_then(turn_entry);
    if stop.is_some_and(|stop| !listing.has(stop)) {
        return None;
    }
    let walk = listing
        .walk(listing.leaf.as_deref(), stop)
        .filter(|walk| walk.reached_stop)?;
    let mut earliest = None;
    for id in walk.user_ids {
        let at = listing.time(&id)?;
        if at >= from && at <= to {
            earliest = Some(id);
        }
    }
    earliest
}

/// `piForkEntry`: the session tree is read only for an uncaptured boundary.
async fn fork_entry(
    boundary: &Boundary<'_>,
    created_at: Option<i64>,
    entries: impl Future<Output = Result<Value, String>>,
) -> Result<Option<String>, String> {
    match boundary {
        Boundary::Nothing => Ok(None),
        Boundary::Entry { id, .. } => Ok(Some(id.clone())),
        Boundary::Uncaptured { turn, target } => {
            let data = entries.await?;
            Listing::of(&data)
                .and_then(|listing| uncaptured_entry(&listing, turn, *target, created_at))
                .map(Some)
                .ok_or_else(|| {
                    format!(
                        "Pi turn {} has no captured session-tree entry and none was found in the session tree",
                        ordinal(turn)
                    )
                })
        }
    }
}

/// `historicalSessionFiles`: the sibling session files, newest name first.
fn sibling_files(file: &str) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Path::new(file)
        .parent()
        .and_then(|dir| std::fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|ext| ext == "jsonl") && path != Path::new(file)
        })
        .collect();
    files.sort();
    files.reverse();
    files
}

/// `findHistoricalForkSession`: the file whose branch holds both the kept and the boundary prompt.
fn historical_fork_file(current: &str, boundary: &Boundary<'_>) -> Option<String> {
    let Boundary::Entry {
        id,
        turn,
        target: Some(target),
    } = boundary
    else {
        return None;
    };
    let target_id = turn_entry(target)?;
    let from = time(target, "startedAt")?;
    let between = time(target, "completedAt")?;
    let to = time(turn, "completedAt")?;
    sibling_files(current)
        .into_iter()
        .find(|file| {
            Listing::read(file).is_some_and(|listing| {
                listing.prompt_between(target_id, from, between)
                    && listing.prompt_between(id, between, to)
                    && listing.reaches(listing.leaf.as_deref(), Some(id))
                    && listing.reaches(Some(id), Some(target_id))
            })
        })
        .map(|file| file.display().to_string())
}

/// `findHistoricalCheckpointSession`.
fn historical_checkpoint(
    file: &str,
    target_id: &str,
    from: i64,
    to: i64,
) -> Result<Option<Historical>, String> {
    let mut found: Option<Historical> = None;
    for path in sibling_files(file) {
        let Some(listing) =
            Listing::read(&path).filter(|listing| listing.prompt_between(target_id, from, to))
        else {
            continue;
        };
        let Some(retained) = listing.retained(target_id, Some(to)) else {
            continue;
        };
        if let Some(found) = &found
            && !listing.same_history(
                Some(&retained.head),
                &found.listing,
                Some(&found.retained.head),
            )
        {
            return Err("Pi rollback found conflicting histories for the checkpoint".into());
        }
        if found.as_ref().is_none_or(|found| {
            found.retained.fork_entry.is_some() && retained.fork_entry.is_none()
        }) {
            found = Some(Historical {
                file: path.display().to_string(),
                listing,
                retained,
            });
        }
    }
    Ok(found)
}

/// A Pi without extensions and tools that lives for one job.
pub(super) fn short_lived(
    providers: &Providers,
    instance_id: &str,
    cwd: &str,
    more_args: &[&str],
) -> Result<Arc<PiClient>, String> {
    let settings = launch_settings(providers, instance_id)?;
    let built = RpcLaunch {
        launch_args: &settings.launch_args,
        short_lived: true,
        disable_extensions: true,
        disable_tools: true,
        ..Default::default()
    }
    .build();
    let mut args = built.args;
    args.extend(more_args.iter().map(|arg| (*arg).to_owned()));
    let mut env = settings.env;
    env.extend(built.env);
    PiClient::spawn(
        &settings.binary,
        &args,
        Path::new(cwd),
        &env,
        &built.env_remove,
        None,
    )
    .map(|(client, _inbound)| client)
    .map_err(|error| format!("Failed to start Pi: {error}"))
}

/// `forkSessionIntoCwd`: a short-lived Pi copies `source` into `cwd`, cut before the boundary.
/// Only the CLI's `--fork` sets the copy's cwd.
async fn fork_into_cwd(
    providers: &Providers,
    instance_id: &str,
    cwd: &str,
    source: &str,
    boundary: &Boundary<'_>,
    created_at: Option<i64>,
) -> Result<String, String> {
    let client = short_lived(providers, instance_id, cwd, &["--fork", source])?;
    let request = |record: Value| client.request(record, REQUEST_TIMEOUT);
    let copied = async {
        let entry = fork_entry(
            boundary,
            created_at,
            request(json!({"type": "get_entries"})),
        )
        .await?;
        if let Some(entry) = entry
            && request(json!({"type": "fork", "entryId": entry})).await?["cancelled"] == true
        {
            return Err(FORK_CANCELLED.to_owned());
        }
        let state = request(json!({"type": "get_state"})).await?;
        str_field(&state, "sessionFile")
            .map(|file| resolve(cwd, file))
            .filter(|file| file != source)
            .ok_or_else(|| "Pi fork did not create a distinct session file".to_owned())
    }
    .await;
    client.terminate().await;
    copied
}

/// `sessionFileInCwd`: a session recorded in another folder is copied into this one first.
pub(super) async fn file_in_cwd(
    providers: &Providers,
    instance_id: &str,
    cwd: &str,
    file: &str,
) -> Result<String, String> {
    if super::pi::session_header_names_cwd(file, cwd) {
        return Ok(file.to_owned());
    }
    fork_into_cwd(providers, instance_id, cwd, file, &Boundary::Nothing, None).await
}

/// `forkThread`: the file holding the source's conversation up to the forked run.
pub(super) async fn fork_session(
    providers: &Providers,
    instance_id: &str,
    cwd: &str,
    fork: &NativeFork,
) -> Result<String, String> {
    let source = &fork.source_provider_thread;
    let current = source["nativeThreadRef"]["nativeId"]
        .as_str()
        .ok_or("Pi fork source has no session file")?;
    let turns: Vec<Value> = fork
        .source_provider_turns
        .iter()
        .filter(|turn| turn["providerThreadId"] == source["id"])
        .cloned()
        .collect();
    let target = match fork.provider_turn_id.as_deref() {
        None => None,
        Some(id) => Some(
            turns
                .iter()
                .find(|turn| str_field(turn, "id") == Some(id))
                .ok_or("Pi fork target turn is missing")?,
        ),
    };
    let target_file = target.and_then(turn_file);
    let boundary = match target {
        None => Boundary::Nothing,
        Some(target) => fork_boundary(Some(target), &turns, target_file),
    };
    let boundary_file = boundary.file();
    let created_at = time(source, "createdAt");
    let file = target_file.or(boundary_file).unwrap_or(current);
    let copied = fork_into_cwd(providers, instance_id, cwd, file, &boundary, created_at).await;
    let Err(error) = &copied else {
        return copied;
    };
    if !matches!(boundary, Boundary::Entry { .. })
        || boundary_file.is_some()
        || error != "Pi RPC fork failed: Invalid entry ID for forking"
    {
        return copied;
    }
    match historical_fork_file(current, &boundary) {
        Some(file) => {
            fork_into_cwd(providers, instance_id, cwd, &file, &boundary, created_at).await
        }
        None => copied,
    }
}

/// `rollbackThread` on a session that hosts the thread. Returns the events it emitted and the
/// provider thread it leaves.
pub(super) async fn rollback(
    providers: &Providers,
    session: &Arc<PiSession>,
    target: &RollbackTarget<'_>,
) -> Result<(Vec<Event>, Value), String> {
    session.begin_rewind().await?;
    let mut switched = false;
    let result = Box::pin(rewind(providers, session, target, &mut switched)).await;
    let moved = result.as_ref().is_ok_and(|(_, moved)| *moved);
    let events = session.end_rewind(moved).await;
    match result {
        Ok((thread, _)) => Ok((events, thread)),
        Err(error) => {
            // A half-switched session must not take the next turn.
            if switched {
                session.close().await;
            }
            let _ = providers.engine().write(events, Vec::new()).await;
            Err(error)
        }
    }
}

/// The provider thread it leaves, and whether Pi holds another file.
async fn rewind(
    providers: &Providers,
    session: &PiSession,
    input: &RollbackTarget<'_>,
    switched_session: &mut bool,
) -> Result<(Value, bool), String> {
    let cwd = input.cwd;
    let instance_id = str_field(input.provider_thread, "providerInstanceId").unwrap_or_default();
    let created_at = time(input.provider_thread, "createdAt");
    let current = lock(&session.native_thread_id).clone();
    let mut thread = input.provider_thread.clone();
    thread["providerSessionId"] = lock(&session.payload)["id"].clone();
    thread["nativeThreadRef"] = native_ref(&current, "strong");
    thread["status"] = json!("idle");
    thread["updatedAt"] = json!(now_iso());
    let same = |a: &str, b: &str| resolve(cwd, a) == resolve(cwd, b);
    let is_current = |file: &str| same(file, &current);
    let entries = || session.request(json!({"type": "get_entries"}), REQUEST_TIMEOUT);
    let read = tokio::sync::OnceCell::new();
    let current_entries = || async { read.get_or_try_init(entries).await.cloned() };

    let target = input.target_turn;
    let turns = input.provider_thread_turns;
    let target_file = target.and_then(turn_file);
    let target_id = target.and_then(turn_entry);
    let is_target = |file: Option<&str>| {
        file.zip(target_file)
            .is_some_and(|(file, target)| same(file, target))
    };
    let mut boundary = fork_boundary(target, turns, None);
    let boundary_file = boundary.file().map(str::to_owned);
    let mut source = target_file.map(str::to_owned).or(boundary_file.clone());
    let mut recovered: Option<Historical> = None;

    if let Some(target_file) = target_file
        && let Some(boundary_file) = boundary_file
            .as_deref()
            .filter(|file| !is_target(Some(file)))
    {
        // An earlier fork can carry the kept turn into the file with the discarded ones.
        let listing = match target_id {
            None => None,
            Some(_) if is_current(boundary_file) => Listing::of(&current_entries().await?),
            Some(_) => Listing::read(Path::new(&resolve(cwd, boundary_file))),
        };
        let boundary_id = match &boundary {
            Boundary::Entry { id, .. } => Some(id.as_str()),
            _ => None,
        };
        let carried = target_id.zip(listing).is_some_and(|(target_id, listing)| {
            listing.has(target_id)
                && boundary_id.is_none_or(|id| {
                    listing.has(id) && listing.reaches(listing.leaf.as_deref(), Some(id))
                })
                && listing.reaches(boundary_id.or(listing.leaf.as_deref()), Some(target_id))
        });
        if carried {
            source = Some(boundary_file.to_owned());
        } else {
            boundary = fork_boundary(target, turns, Some(target_file));
        }
    }
    if source.is_none()
        && let Boundary::Entry {
            id,
            turn,
            target: Some(kept),
        } = &boundary
        && turn_entry(kept).is_some()
        && kept["startedAt"].is_string()
        && kept["completedAt"].is_string()
        && turn["completedAt"].is_string()
        && Listing::read(Path::new(&resolve(cwd, &current))).is_some_and(|live| !live.has(id))
    {
        source = historical_fork_file(&current, &boundary);
    }
    if target_file.is_none()
        && let Some(target) = target
        && let Some(target_id) = target_id
        && let (Some(started), Some(completed)) =
            (time(target, "startedAt"), time(target, "completedAt"))
    {
        let candidate = resolve(cwd, source.as_deref().unwrap_or(&current));
        let listing = if is_current(&candidate) {
            Listing::of(&current_entries().await?)
        } else {
            Listing::read(Path::new(&candidate))
        }
        .ok_or(UNVERIFIED)?;
        let boundary_id = match &boundary {
            Boundary::Entry { id, .. } => Some(id.as_str()),
            _ => None,
        };
        let known = listing.has(target_id)
            && match boundary_id {
                None => listing.reaches(listing.leaf.as_deref(), Some(target_id)),
                Some(id) => listing.has(id),
            };
        if !known {
            let earliest = turns
                .iter()
                .filter(|turn| ordinal(turn) < ordinal(target))
                .max_by_key(|turn| ordinal(turn))
                .and_then(|turn| time(turn, "completedAt"))
                .or(created_at)
                .unwrap_or(started);
            let found =
                historical_checkpoint(&candidate, target_id, earliest.min(started), completed)?
                    .ok_or("Pi rollback entry was not found in a session")?;
            source = Some(found.file.clone());
            recovered = Some(found);
            boundary = Boundary::Nothing;
        } else if boundary_id
            .is_some_and(|id| id == target_id || !listing.reaches(Some(id), Some(target_id)))
        {
            return Err(UNVERIFIED.into());
        }
    }

    let mut attached_other = false;
    if let Some(source) = source.as_deref().filter(|file| !is_current(file)) {
        let file = file_in_cwd(providers, instance_id, cwd, source).await?;
        // Pi can change files before its switch response arrives.
        *switched_session = true;
        let answer = session
            .request(
                json!({"type": "switch_session", "sessionPath": file}),
                LIFECYCLE_TIMEOUT,
            )
            .await?;
        if answer["cancelled"] == true {
            *switched_session = false;
            return Err("A Pi extension cancelled the session switch".into());
        }
        let state = session
            .request(json!({"type": "get_state"}), REQUEST_TIMEOUT)
            .await?;
        if str_field(&state, "sessionFile").map(|live| resolve(cwd, live))
            != Some(resolve(cwd, &file))
        {
            return Err("Pi rollback did not attach the source session file".into());
        }
        attached_other = true;
    }
    let left_target_file = target.is_some_and(|target| {
        is_target(source.as_deref())
            && turns.iter().any(|turn| {
                ordinal(turn) > ordinal(target)
                    && turn_file(turn).is_some_and(|file| !is_target(Some(file)))
            })
    });
    let nothing = matches!(boundary, Boundary::Nothing);
    let verify = left_target_file || (nothing && attached_other);
    if nothing && !verify && recovered.is_none() {
        return Ok((thread, false));
    }
    let source_entries = || async {
        if attached_other {
            entries().await
        } else {
            current_entries().await
        }
    };
    let completed = target.and_then(|target| time(target, "completedAt"));
    let mut fork_at = None;
    if let Some(found) = &recovered {
        let listing = Listing::of(&source_entries().await?).ok_or(UNVERIFIED)?;
        let retained = target_id
            .and_then(|id| listing.retained(id, completed))
            .filter(|retained| {
                listing.same_history(
                    Some(&retained.head),
                    &found.listing,
                    Some(&found.retained.head),
                )
            })
            .ok_or(UNVERIFIED)?;
        fork_at = retained.fork_entry;
    } else if verify {
        let listing = Listing::of(&source_entries().await?).ok_or(UNVERIFIED)?;
        // Without the kept turn's own prompt, verify back to an earlier one in the same file.
        let anchor = target_id.or_else(|| {
            turns
                .iter()
                .filter(|turn| {
                    target.is_some_and(|target| ordinal(turn) < ordinal(target))
                        && is_target(turn_file(turn))
                        && turn_entry(turn).is_some()
                })
                .max_by_key(|turn| ordinal(turn))
                .and_then(turn_entry)
        });
        let walk = listing
            .walk(listing.leaf.as_deref(), anchor)
            .filter(|walk| walk.reached_stop && anchor.is_none_or(|id| listing.has(id)))
            .ok_or(UNVERIFIED)?;
        // A handoff can leave a prompt before the next recorded turn in this file.
        for id in walk.user_ids.into_iter().rev() {
            if matches!(&boundary, Boundary::Entry { id: at, .. } if *at == id) {
                fork_at = Some(id);
                break;
            }
            let (at, completed) = listing.time(&id).zip(completed).ok_or(UNVERIFIED)?;
            if at >= completed {
                fork_at = Some(id);
                break;
            }
        }
    }
    if fork_at.is_none() {
        fork_at = fork_entry(&boundary, created_at, source_entries()).await?;
    }
    if let Some(entry) = &fork_at {
        let answer = session
            .request(json!({"type": "fork", "entryId": entry}), LIFECYCLE_TIMEOUT)
            .await?;
        if answer["cancelled"] == true {
            return Err(FORK_CANCELLED.into());
        }
    }
    let state = session
        .request(json!({"type": "get_state"}), REQUEST_TIMEOUT)
        .await?;
    let file = str_field(&state, "sessionFile")
        .map(|file| resolve(cwd, file))
        .ok_or("Pi fork did not return a persisted session file")?;
    let data = entries().await.ok();
    let leaf = data
        .as_ref()
        .and_then(|data| str_field(data, "leafId"))
        .map(str::to_owned);
    if let Some(found) = &recovered {
        let verified = data.as_ref().and_then(Listing::of).is_some_and(|listing| {
            listing.same_history(leaf.as_deref(), &found.listing, Some(&found.retained.head))
        });
        if !verified {
            return Err(UNVERIFIED.into());
        }
    }
    session.moved_to(&file, leaf.clone(), data.is_none()).await;
    thread["nativeThreadRef"] = native_ref(&file, "strong");
    thread["nativeConversationHeadRef"] = leaf
        .as_deref()
        .map_or(Value::Null, |leaf| native_ref(leaf, "strong"));
    thread["updatedAt"] = json!(now_iso());
    Ok((thread, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Node: "Pi rollback" cases. A wake or an extension can leave a prompt T3 never recorded, so
    /// the boundary is found by time between the kept turn's end and the discarded turn's.
    #[test]
    fn an_uncaptured_turn_is_cut_at_its_earliest_prompt() {
        let entry = |id: &str, parent: Value, role: &str, second: u32| {
            json!({"id": id, "parentId": parent, "type": "message", "message": {"role": role},
                "timestamp": format!("2026-01-01T00:00:{second:02}.000Z")})
        };
        let listing = Listing::of(&json!({"leafId": "a3", "entries": [
            entry("u1", Value::Null, "user", 1),
            entry("a1", json!("u1"), "assistant", 2),
            entry("u2", json!("a1"), "user", 10),
            entry("a2", json!("u2"), "assistant", 11),
            entry("u3", json!("a2"), "user", 12),
            entry("a3", json!("u3"), "assistant", 13),
        ]}))
        .unwrap();
        let kept = json!({"ordinal": 1, "nativeTurnRef": {"strength": "strong", "nativeId": "u1"},
            "startedAt": "2026-01-01T00:00:01.000Z", "completedAt": "2026-01-01T00:00:03.000Z"});
        let turns = vec![
            kept.clone(),
            json!({"ordinal": 2, "nativeTurnRef": {"strength": "weak", "nativeId": "synthetic"},
                "startedAt": "2026-01-01T00:00:09.000Z", "completedAt": "2026-01-01T00:00:14.000Z"}),
        ];
        let Boundary::Uncaptured { turn, target } = fork_boundary(Some(&kept), &turns, None) else {
            panic!("the turn has no captured entry");
        };
        assert_eq!(
            uncaptured_entry(&listing, turn, target, None).as_deref(),
            Some("u2")
        );
        let retained = listing.retained("u1", time(&kept, "completedAt")).unwrap();
        assert_eq!(retained.head, "a1");
        assert_eq!(retained.fork_entry.as_deref(), Some("u2"));
    }
}
