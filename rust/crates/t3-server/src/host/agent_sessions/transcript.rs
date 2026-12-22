//! How a Claude Code, Codex or Pi transcript becomes a thread (`parseAgentSessionRecords`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::LazyLock;

use fancy_regex::Regex;
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use super::json::Select;
use crate::orchestration::search::js::{date_parse, is_space_char};
use crate::time::format_iso;

pub const MAX_IMPORTED_MESSAGES: usize = 200;

/// The title of the sessions T3 Code starts to compact a thread in the background.
const CLAUDE_COMPACTION_TITLE: &str = "T3 Code (background compaction)";
/// Claude Code's model name for its own local errors, such as "Invalid API key".
const CLAUDE_SYNTHETIC_MODEL: &str = "<synthetic>";

const BLOCK_LIST: Select = Select::Items(&Select::Fields(&[
    ("type", Select::Leaf),
    ("text", Select::Leaf),
]));

/// The fields of `TranscriptRecord`.
pub static RECORD: Select = Select::Fields(&[
    ("type", Select::Leaf),
    ("id", Select::Leaf),
    ("parentId", Select::Leaf),
    ("name", Select::Leaf),
    ("timestamp", Select::Leaf),
    ("cwd", Select::Leaf),
    ("sessionId", Select::Leaf),
    ("aiTitle", Select::Leaf),
    ("customTitle", Select::Leaf),
    ("isSidechain", Select::Leaf),
    ("isMeta", Select::Leaf),
    ("isCompactSummary", Select::Leaf),
    (
        "message",
        Select::Fields(&[
            ("role", Select::Leaf),
            ("content", BLOCK_LIST),
            ("model", Select::Leaf),
        ]),
    ),
    (
        "attachment",
        Select::Fields(&[
            ("type", Select::Leaf),
            ("prompt", BLOCK_LIST),
            ("commandMode", Select::Leaf),
        ]),
    ),
    (
        "payload",
        Select::Fields(&[
            ("id", Select::Leaf),
            ("session_id", Select::Leaf),
            ("type", Select::Leaf),
            ("role", Select::Leaf),
            ("message", Select::Leaf),
            ("model", Select::Leaf),
            ("cwd", Select::Leaf),
            ("history_base", Select::Any),
            ("content", BLOCK_LIST),
            ("internal_chat_message_metadata_passthrough", Select::Any),
        ]),
    ),
]);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    Claude,
    Codex,
    Pi,
}

impl Source {
    pub const ALL: [Self; 3] = [Self::Claude, Self::Codex, Self::Pi];

    pub fn driver(self) -> &'static str {
        match self {
            Self::Claude => "claudeAgent",
            Self::Codex => "codex",
            Self::Pi => "pi",
        }
    }
}

type Decoded<T> = Result<T, ()>;

fn text_of(object: &Value, key: &str) -> Decoded<Option<String>> {
    match object.get(key) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(()),
    }
}

fn flag_of(object: &Value, key: &str) -> Decoded<bool> {
    match object.get(key) {
        None => Ok(false),
        Some(Value::Bool(flag)) => Ok(*flag),
        Some(_) => Err(()),
    }
}

/// A message's words, joined from its text blocks.
fn content_of(content: Option<&Value>, plain: bool) -> Decoded<String> {
    match content {
        None => Ok(String::new()),
        Some(Value::String(text)) if plain => Ok(trim_blank_lines(text).to_owned()),
        Some(Value::Array(blocks)) => {
            let mut parts = Vec::new();
            for block in blocks {
                if !block.is_object() {
                    return Err(());
                }
                let kind = text_of(block, "type")?;
                let text = text_of(block, "text")?.unwrap_or_default();
                let text = trim_blank_lines(&text);
                if matches!(kind.as_deref(), Some("text" | "input_text" | "output_text"))
                    && !text.is_empty()
                {
                    parts.push(text.to_owned());
                }
            }
            Ok(parts.join("\n"))
        }
        Some(_) => Err(()),
    }
}

pub fn js_trim(text: &str) -> &str {
    text.trim_matches(is_space_char)
}

fn trimmed(text: Option<&String>) -> Option<&str> {
    text.map(|text| js_trim(text))
        .filter(|text| !text.is_empty())
}

/// Leading blank lines and trailing space go; the first line's indent stays.
fn trim_blank_lines(text: &str) -> &str {
    let lead = text.len() - text.trim_start_matches(is_space_char).len();
    let start = text[..lead].rfind('\n').map_or(0, |at| at + 1);
    text[start..].trim_end_matches(is_space_char)
}

#[derive(Default, Clone)]
pub struct Message {
    pub role: Option<String>,
    pub text: String,
    pub model: Option<String>,
}

#[derive(Default, Clone)]
pub struct Payload {
    pub id: Option<String>,
    pub session_id: Option<String>,
    pub kind: Option<String>,
    pub role: Option<String>,
    pub message: Option<String>,
    pub model: Option<String>,
    pub cwd: Option<String>,
    pub history_base: Option<Value>,
    pub text: String,
    pub turn_id: Option<String>,
}

/// One transcript line, with its message already reduced to text.
#[derive(Default, Clone)]
pub struct Record {
    pub kind: Option<String>,
    pub id: Option<String>,
    pub parent_id: Option<String>,
    pub name: Option<String>,
    pub timestamp: Option<String>,
    pub cwd: Option<String>,
    pub session_id: Option<String>,
    pub ai_title: Option<String>,
    pub custom_title: Option<String>,
    /// A side chain, an injected note or a compaction summary.
    pub hidden: bool,
    pub message: Option<Message>,
    /// The prompt of a queued command (`attachment`).
    pub queued_prompt: Option<String>,
    pub payload: Option<Payload>,
}

impl Record {
    /// `TranscriptRecord`; `None` when any kept field has another type.
    pub fn decode(value: &Value) -> Option<Self> {
        Self::read(value).ok()
    }

    fn read(value: &Value) -> Decoded<Self> {
        if !value.is_object() {
            return Err(());
        }
        let part = |key: &str| match value.get(key) {
            None => Ok(None),
            Some(part) if part.is_object() => Ok(Some(part)),
            Some(_) => Err(()),
        };
        let message = match part("message")? {
            None => None,
            Some(message) => Some(Message {
                role: text_of(message, "role")?,
                text: content_of(message.get("content"), true)?,
                model: text_of(message, "model")?,
            }),
        };
        let queued_prompt = match part("attachment")? {
            None => None,
            Some(attachment) => {
                let prompt = content_of(attachment.get("prompt"), true)?;
                let queued = text_of(attachment, "type")?.as_deref() == Some("queued_command")
                    && text_of(attachment, "commandMode")?.as_deref() == Some("prompt");
                queued.then_some(prompt)
            }
        };
        let payload = match part("payload")? {
            None => None,
            Some(payload) => Some(Payload {
                id: text_of(payload, "id")?,
                session_id: text_of(payload, "session_id")?,
                kind: text_of(payload, "type")?,
                role: text_of(payload, "role")?,
                message: text_of(payload, "message")?,
                model: text_of(payload, "model")?,
                cwd: text_of(payload, "cwd")?,
                history_base: payload.get("history_base").cloned(),
                text: content_of(payload.get("content"), false)?,
                turn_id: payload["internal_chat_message_metadata_passthrough"]["turn_id"]
                    .as_str()
                    .filter(|id| !js_trim(id).is_empty())
                    .map(str::to_owned),
            }),
        };
        Ok(Self {
            kind: text_of(value, "type")?,
            id: text_of(value, "id")?,
            parent_id: parent_of(value)?,
            name: text_of(value, "name")?,
            timestamp: text_of(value, "timestamp")?,
            cwd: text_of(value, "cwd")?,
            session_id: text_of(value, "sessionId")?,
            ai_title: text_of(value, "aiTitle")?,
            custom_title: text_of(value, "customTitle")?,
            hidden: flag_of(value, "isSidechain")?
                | flag_of(value, "isMeta")?
                | flag_of(value, "isCompactSummary")?,
            message,
            queued_prompt,
            payload,
        })
    }

    /// Pi accepts messages `decode` refuses, such as null content; their tree links are kept.
    pub fn decode_pi_links(value: &Value) -> Option<Self> {
        let read = || -> Decoded<Self> {
            Ok(Self {
                kind: text_of(value, "type")?,
                id: text_of(value, "id")?,
                parent_id: parent_of(value)?,
                ..Self::default()
            })
        };
        value.is_object().then(|| read().ok()).flatten()
    }

    fn is(&self, kind: &str) -> bool {
        self.kind.as_deref() == Some(kind)
    }

    fn payload_is(&self, kind: &str, payload_kind: &str) -> Option<&Payload> {
        self.payload
            .as_ref()
            .filter(|payload| self.is(kind) && payload.kind.as_deref() == Some(payload_kind))
    }

    pub fn is_session_meta(&self) -> bool {
        self.is("session_meta")
    }

    /// `extractDecodedCwd`.
    pub fn cwd(&self) -> Option<&str> {
        trimmed(self.cwd.as_ref()).or_else(|| {
            trimmed(
                self.payload
                    .as_ref()
                    .and_then(|payload| payload.cwd.as_ref()),
            )
        })
    }

    /// The role of a Pi record that belongs to the conversation.
    fn pi_role(&self) -> Option<Role> {
        let message = self.message.as_ref().filter(|_| self.is("message"))?;
        Role::of(message.role.as_deref())
    }

    /// A Pi message that is not the conversation, such as tool output that can dwarf it.
    pub fn is_pi_side_message(&self) -> bool {
        self.is("message") && self.pi_role().is_none()
    }

    /// Claude Code saves a prompt sent during a turn as a queued command, not a user turn.
    fn claude_role(&self) -> Option<Role> {
        match self.kind.as_deref() {
            Some("user") => Some(Role::User),
            Some("assistant") => Some(Role::Assistant),
            Some("attachment") if self.queued_prompt.is_some() => Some(Role::User),
            _ => None,
        }
    }

    fn claude_text(&self) -> Said {
        let text = if self.is("attachment") {
            self.queued_prompt.as_deref()
        } else {
            self.message.as_ref().map(|message| message.text.as_str())
        }
        .unwrap_or_default();
        if self.claude_role() == Some(Role::User) {
            claude_user_text(text)
        } else {
            Said::plain(text)
        }
    }

    /// `shouldRetainDecodedRecord`.
    pub fn is_retained(&self, source: Source) -> bool {
        match source {
            // Any Pi entry can be a link on the active branch.
            Source::Pi => true,
            Source::Claude => {
                !self.hidden && self.claude_role().is_some() && !self.claude_text().text.is_empty()
            }
            Source::Codex => {
                self.cwd().is_some()
                    || self.is("session_meta")
                    || self.is("turn_context")
                    || self.payload_is("event_msg", "user_message").is_some()
                    || self
                        .payload_is("response_item", "message")
                        .is_some_and(|payload| Role::of(payload.role.as_deref()).is_some())
            }
        }
    }
}

fn parent_of(value: &Value) -> Decoded<Option<String>> {
    match value.get("parentId") {
        Some(Value::Null) => Ok(None),
        _ => text_of(value, "parentId"),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    User,
    Assistant,
}

impl Role {
    fn of(role: Option<&str>) -> Option<Self> {
        match role {
            Some("user") => Some(Self::User),
            Some("assistant") => Some(Self::Assistant),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// Session fields Claude repeats on records that need not be kept (`ClaudeFields`).
#[derive(Default, Clone)]
pub struct ClaudeFields {
    session_id: Option<String>,
    title: Option<String>,
    custom_title: Option<String>,
    model: Option<String>,
}

impl ClaudeFields {
    pub fn fold(&mut self, record: &Record) {
        if record.hidden {
            return;
        }
        if let Some(id) = trimmed(record.session_id.as_ref()) {
            self.session_id = Some(id.to_owned());
        }
        if let Some(title) = claude_title(record.ai_title.as_ref()) {
            self.title = Some(title);
        }
        // Claude writes the AI title after the user's rename; an empty rename clears it.
        if record.custom_title.is_some() {
            self.custom_title = claude_title(record.custom_title.as_ref());
        }
        let model = record
            .message
            .as_ref()
            .and_then(|m| trimmed(m.model.as_ref()));
        if let Some(model) = model.filter(|model| *model != CLAUDE_SYNTHETIC_MODEL) {
            self.model = Some(model.to_owned());
        }
    }
}

/// What a turn shows, and the part of it that may name the thread.
struct Said {
    text: String,
    title: String,
}

impl Said {
    fn plain(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            title: text.to_owned(),
        }
    }
}

fn pattern(text: &str) -> Regex {
    // The default step limit gives up on a long pasted context.
    fancy_regex::RegexBuilder::new(text)
        .backtrack_limit(200_000_000)
        .build()
        .expect("transcript pattern")
}

fn matched<'t>(regex: &Regex, text: &'t str) -> Option<fancy_regex::Captures<'t>> {
    regex.captures(text).ok().flatten()
}

fn group<'t>(regex: &Regex, text: &'t str) -> Option<&'t str> {
    Some(js_trim(matched(regex, text)?.get(1)?.as_str())).filter(|text| !text.is_empty())
}

/// Where the run of `block` at the start of `text` ends.
fn leading_blocks_end(text: &str, block: &Regex) -> usize {
    let mut end = 0;
    while let Some(found) = matched(block, &text[end..]).and_then(|found| found.get(0)) {
        if found.end() == 0 {
            break;
        }
        end += found.end();
    }
    end
}

static UI_OUTPUT: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^<(local-command-stdout|local-command-stderr|local-command-caveat|bash-stdout|bash-stderr)>[\s\S]*?</\1>\s*",
    )
});
static COMMAND_BLOCK: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^<command-(name|message|args)>[\s\S]*?</command-\1>\s*"));

/// Shell payloads can print closing tags, so an envelope is judged by its outer tags.
fn is_claude_shell_output(text: &str) -> bool {
    static BOTH: LazyLock<Regex> = LazyLock::new(|| pattern(r"</bash-stdout>\s*<bash-stderr>"));
    if text.starts_with("<bash-stderr>") {
        return text.ends_with("</bash-stderr>");
    }
    text.starts_with("<bash-stdout>")
        && (text.ends_with("</bash-stdout>")
            || (text.ends_with("</bash-stderr>") && matched(&BOTH, text).is_some()))
}

/// A slash command as typed. Its arguments may name the thread; a bare command leaves that to a
/// later prompt.
fn claude_command(text: &str) -> Option<Said> {
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"<command-name>([^<]*)</command-name>"));
    static MESSAGE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"<command-message>([^<]*)</command-message>"));
    static ARGS: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"<command-args>([\s\S]*?)</command-args>"));
    if !(text.starts_with("<command-name>") || text.starts_with("<command-message>"))
        || leading_blocks_end(text, &COMMAND_BLOCK) != text.len()
    {
        return None;
    }
    let name = group(&NAME, text).map_or_else(
        || format!("/{}", group(&MESSAGE, text).unwrap_or_default()),
        str::to_owned,
    );
    let args = group(&ARGS, text).unwrap_or_default();
    Some(Said {
        text: if args.is_empty() {
            name
        } else {
            format!("{name} {args}")
        },
        title: args.to_owned(),
    })
}

/// Claude Code records its own screens as user turns: slash commands, `!` runs and their output,
/// task notifications. What the user typed is kept, as they typed it.
fn claude_user_text(text: &str) -> Said {
    // Claude Desktop puts this in sessions without a chosen folder.
    static SCRATCH: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"^<system-reminder>\s*The user started this session without choosing a project folder, so your working directory is a scratch workspace the app created for it:[\s\S]*?</system-reminder>(?:\r?\n)?",
        )
    });
    if let Some(reminder) = matched(&SCRATCH, text).and_then(|found| found.get(0)) {
        return Said::plain(&text[reminder.end()..]);
    }
    let output_end = leading_blocks_end(text, &UI_OUTPUT);
    if output_end == text.len()
        || text.starts_with("<task-notification>")
        || is_claude_shell_output(text)
        || matches!(
            text,
            "[Request interrupted by user]" | "[Request interrupted by user for tool use]"
        )
    {
        return Said::plain("");
    }
    if let Some(input) = text
        .strip_prefix("<bash-input>")
        .and_then(|rest| rest.strip_suffix("</bash-input>"))
    {
        return Said {
            text: format!("!{input}"),
            title: String::new(),
        };
    }
    claude_command(text).unwrap_or_else(|| {
        let start = match output_end {
            0 => leading_blocks_end(text, &COMMAND_BLOCK),
            end => end,
        };
        Said {
            text: text.to_owned(),
            title: text[start..].to_owned(),
        }
    })
}

/// A saved title, unless it is the raw markup of a user turn.
fn claude_title(title: Option<&String>) -> Option<String> {
    let title = trimmed(title)?;
    (claude_user_text(title).text == title).then(|| title.to_owned())
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The first line of the request behind any context the agent put before it, at most 100 long.
fn derive_title(source: Source, text: &str) -> Option<String> {
    static CODEX: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r"^(?:\s*(?:<(recommended_plugins|environment_context|user_instructions|INSTRUCTIONS|in-app-browser-context|external_codex_apps_open_page)(?:\s[^>]*)?>[\s\S]*?</\1>|# AGENTS\.md instructions\b[^\n]*|## My request for Codex:))+",
        )
    });
    static CLAUDE: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r#"^(?:\s*(?:<system-reminder>[\s\S]*?</system-reminder>|<project id="chan_[^"\s]+" type="project">(?:[\s\S]*?</project>|$)))+"#,
        )
    });
    // Agent-started sessions wrap the prompt in a `<wake …>` envelope.
    static WAKE: LazyLock<Regex> =
        LazyLock::new(|| pattern(r"^\s*<wake(?:\s[^>]*)?>([\s\S]*?)(?:</wake>|$)"));
    let after = |regex: &Regex| {
        let end = matched(regex, text)
            .and_then(|found| found.get(0))
            .map_or(0, |m| m.end());
        text[end..].to_owned()
    };
    let mut request = match source {
        Source::Codex => after(&CODEX),
        Source::Claude => after(&CLAUDE),
        Source::Pi => text.to_owned(),
    };
    if let Some(wake) = matched(&WAKE, &request) {
        let whole = wake.get(0).map_or(0, |m| m.end());
        let inner = wake.get(1).map_or("", |m| m.as_str());
        request = format!("{inner}{}", &request[whole..]);
    }
    let line = js_trim(&request).split('\n').next().unwrap_or_default();
    let mut title = String::new();
    if utf16_len(line) <= 100 {
        title.push_str(line);
    } else {
        // Cut between clusters, so a flag or joined emoji is never left half drawn.
        let mut length = 0;
        for cluster in line.graphemes(true) {
            length += utf16_len(cluster);
            if length > 100 {
                break;
            }
            title.push_str(cluster);
        }
    }
    let title = js_trim(&title);
    (!title.is_empty()).then(|| title.to_owned())
}

/// Pi keeps abandoned branches in the file; the active one runs from the last entry to the root.
fn active_pi_branch(records: &[Record]) -> Vec<&Record> {
    let entries: Vec<&Record> = records
        .iter()
        .filter(|record| !record.is("session"))
        .collect();
    // Version 1 sessions predate the tree and are linear.
    let Some(leaf) = entries.last().filter(|leaf| leaf.id.is_some()) else {
        return entries;
    };
    let by_id: HashMap<&str, &Record> = entries
        .iter()
        .filter_map(|entry| Some((entry.id.as_deref()?, *entry)))
        .collect();
    let mut branch = Vec::new();
    let mut next = Some(*leaf);
    while let Some(entry) = next.filter(|_| branch.len() < entries.len()) {
        branch.push(entry);
        next = entry
            .parent_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .and_then(|id| by_id.get(id).copied());
    }
    branch.reverse();
    branch
}

/// The first user message and the latest ones of a long Claude session; the rest are counted.
#[derive(Default)]
pub struct ClaudeWindow {
    recent: VecDeque<(usize, Record, u64)>,
    first_user: Option<(usize, Record)>,
    pushed: usize,
    pub dropped: usize,
}

impl ClaudeWindow {
    /// Takes a retained record and returns the bytes it released.
    pub fn push(&mut self, record: Record, bytes: u64) -> u64 {
        let at = self.pushed;
        self.pushed += 1;
        if self.first_user.is_none() && record.claude_role() == Some(Role::User) {
            self.first_user = Some((at, record.clone()));
        }
        self.recent.push_back((at, record, bytes));
        if self.recent.len() <= MAX_IMPORTED_MESSAGES {
            return 0;
        }
        match self.recent.pop_front() {
            Some((at, _, bytes))
                if self
                    .first_user
                    .as_ref()
                    .is_none_or(|(first, _)| *first != at) =>
            {
                self.dropped += 1;
                bytes
            }
            _ => 0,
        }
    }

    pub fn records(self) -> Vec<Record> {
        let held = |at: usize| self.recent.iter().any(|(held, ..)| *held == at);
        let first = self
            .first_user
            .as_ref()
            .filter(|(at, _)| !held(*at))
            .map(|(_, r)| r.clone());
        first
            .into_iter()
            .chain(self.recent.into_iter().map(|(_, record, _)| record))
            .collect()
    }
}

/// A rewound Codex thread continues in a new rollout that inherits a byte prefix of the old one.
pub fn codex_history_base(records: &[Record]) -> Option<(String, u64)> {
    let base = records
        .iter()
        .find(|record| record.is_session_meta())?
        .payload
        .as_ref()?
        .history_base
        .as_ref()?;
    let end = base.get("end_byte_offset")?.as_f64()?;
    let whole = end >= 0.0 && end.fract() == 0.0 && end <= 9_007_199_254_740_991.0;
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    whole.then_some((base.get("thread_id")?.as_str()?.to_owned(), end as u64))
}

#[derive(Clone, Debug)]
pub struct ThreadMessage {
    pub role: Role,
    pub text: String,
    pub created_at: String,
}

#[derive(Debug)]
pub struct Thread {
    pub session_id: String,
    pub title: String,
    pub model: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub messages: Vec<ThreadMessage>,
    pub omitted: usize,
}

/// What a transcript holds: a thread, no conversation at all, or something that cannot be shown.
#[derive(Debug)]
pub enum Parsed {
    Thread(Box<Thread>),
    Empty,
    Unusable,
}

struct Kept {
    at: usize,
    message: ThreadMessage,
    /// A Codex `response_item` user message, which an `event_msg` may repeat.
    from_response: bool,
}

/// The `response_item` user messages an `event_msg` in the same turn repeats, by record index.
fn codex_repeated_users(records: &[Record]) -> HashSet<usize> {
    let mut repeated = HashSet::new();
    let mut said: HashSet<String> = HashSet::new();
    let mut users: Vec<(usize, &str, String)> = Vec::new();
    let mut finish = |said: &mut HashSet<String>, users: &mut Vec<(usize, &str, String)>| {
        let turns: HashSet<&str> = users
            .iter()
            .filter(|(.., text)| said.contains(text))
            .map(|(_, turn, _)| *turn)
            .collect();
        repeated.extend(
            users
                .iter()
                .filter(|(_, turn, _)| turns.contains(turn))
                .map(|u| u.0),
        );
        said.clear();
        users.clear();
    };
    for (index, record) in records.iter().enumerate() {
        if let Some(payload) = record.payload_is("response_item", "message") {
            match Role::of(payload.role.as_deref()) {
                Some(Role::Assistant) => finish(&mut said, &mut users),
                Some(Role::User) if !payload.text.is_empty() => {
                    if let Some(turn) = payload.turn_id.as_deref() {
                        users.push((index, turn, js_trim(&payload.text).to_owned()));
                    }
                }
                _ => {}
            }
        } else if let Some(payload) = record.payload_is("event_msg", "user_message")
            && let Some(text) = trimmed(payload.message.as_ref())
        {
            said.insert(text.to_owned());
        }
    }
    finish(&mut said, &mut users);
    repeated
}

/// `parseAgentSessionRecords`.
pub fn parse(
    source: Source,
    fallback_id: &str,
    last_active_ms: i64,
    records: &[Record],
    fields: &ClaudeFields,
    dropped: usize,
) -> Parsed {
    if source == Source::Claude && fields.custom_title.as_deref() == Some(CLAUDE_COMPACTION_TITLE) {
        return Parsed::Empty;
    }
    let fallback_time = format_iso(last_active_ms);
    let time_of = |record: &Record| {
        let ms = record.timestamp.as_deref().map_or(f64::NAN, date_parse);
        if ms.is_finite() {
            #[allow(clippy::cast_possible_truncation)]
            format_iso(ms as i64)
        } else {
            fallback_time.clone()
        }
    };
    // Claude files are named after their session. Codex names add a timestamp, so only the
    // transcript itself can say which session resumes.
    let mut session_id = match source {
        Source::Codex => String::new(),
        Source::Pi => records
            .iter()
            .find(|record| record.is("session"))
            .and_then(|record| trimmed(record.id.as_ref()))
            .unwrap_or(fallback_id)
            .to_owned(),
        Source::Claude => fields
            .session_id
            .clone()
            .unwrap_or_else(|| fallback_id.to_owned()),
    };
    // The latest name on any Pi branch; an empty one clears it.
    let title = match source {
        Source::Pi => records
            .iter()
            .rev()
            .find(|record| record.is("session_info"))
            .and_then(|record| trimmed(record.name.as_ref()))
            .map(str::to_owned),
        _ => fields.title.clone(),
    };
    let mut model = fields.model.clone();
    let mut derived: Option<String> = None;
    let mut bare_command: Option<String> = None;
    let (mut replied, mut synthetic_reply, mut model_reply) = (false, false, false);
    let mut named_by_meta = false;
    let mut messages: VecDeque<Kept> = VecDeque::new();
    let mut first_user: Option<(usize, ThreadMessage)> = None;
    let (mut count, mut next_at) = (0_usize, 0_usize);
    let mut keep = |messages: &mut VecDeque<Kept>,
                    first_user: &mut Option<(usize, ThreadMessage)>,
                    count: &mut usize,
                    role: Role,
                    text: String,
                    created_at: String,
                    from_response: bool,
                    title_text: Option<&str>| {
        let at = next_at;
        next_at += 1;
        if role == Role::User && derived.is_none() {
            derived = derive_title(source, title_text.unwrap_or(&text));
            if bare_command.is_none() {
                bare_command = derive_title(source, &text);
            }
        }
        let message = ThreadMessage {
            role,
            text,
            created_at,
        };
        if role == Role::User && first_user.is_none() {
            *first_user = Some((at, message.clone()));
        }
        replied |= role == Role::Assistant;
        *count += 1;
        messages.push_back(Kept {
            at,
            message,
            from_response,
        });
        if messages.len() > MAX_IMPORTED_MESSAGES {
            messages.pop_front();
        }
    };

    match source {
        Source::Pi => {
            for record in active_pi_branch(records) {
                let (Some(role), Some(message)) = (record.pi_role(), &record.message) else {
                    continue;
                };
                if !message.text.is_empty() {
                    let (text, at) = (message.text.clone(), time_of(record));
                    keep(
                        &mut messages,
                        &mut first_user,
                        &mut count,
                        role,
                        text,
                        at,
                        false,
                        None,
                    );
                }
            }
        }
        Source::Claude => {
            for record in records {
                let Some(role) = record.claude_role().filter(|_| !record.hidden) else {
                    continue;
                };
                let said = record.claude_text();
                if said.text.is_empty() {
                    continue;
                }
                if role == Role::Assistant {
                    let model = record
                        .message
                        .as_ref()
                        .and_then(|m| trimmed(m.model.as_ref()));
                    if model == Some(CLAUDE_SYNTHETIC_MODEL) {
                        synthetic_reply = true;
                    } else {
                        model_reply = true;
                    }
                }
                let at = time_of(record);
                let title = Some(said.title.as_str());
                keep(
                    &mut messages,
                    &mut first_user,
                    &mut count,
                    role,
                    said.text,
                    at,
                    false,
                    title,
                );
            }
        }
        Source::Codex => {
            let repeated = codex_repeated_users(records);
            for (index, record) in records.iter().enumerate() {
                let Some(payload) = &record.payload else {
                    continue;
                };
                if record.is_session_meta() {
                    let id = trimmed(payload.id.as_ref()).or(trimmed(payload.session_id.as_ref()));
                    if let Some(id) = id.filter(|_| !named_by_meta) {
                        session_id = id.to_owned();
                        named_by_meta = true;
                    }
                    continue;
                }
                if record.is("turn_context") {
                    if let Some(found) = trimmed(payload.model.as_ref()) {
                        model = Some(found.to_owned());
                    }
                    continue;
                }
                let in_turn = |kept: &&Kept| kept.message.role != Role::Assistant;
                if record.payload_is("event_msg", "user_message").is_some() {
                    let text = payload.message.clone().unwrap_or_default();
                    let said = js_trim(&text);
                    if said.is_empty() {
                        continue;
                    }
                    // Codex can write a prompt in both forms; only the matching copy goes.
                    let copy = messages
                        .iter()
                        .rev()
                        .take_while(in_turn)
                        .find(|kept| kept.from_response && js_trim(&kept.message.text) == said)
                        .map(|kept| kept.at);
                    if let Some(at) = copy {
                        if first_user.as_ref().is_some_and(|(first, _)| *first == at) {
                            first_user = None;
                        }
                        messages.retain(|kept| kept.at != at);
                        count -= 1;
                    }
                    let at = time_of(record);
                    let role = Role::User;
                    keep(
                        &mut messages,
                        &mut first_user,
                        &mut count,
                        role,
                        text,
                        at,
                        false,
                        None,
                    );
                    continue;
                }
                if record.payload_is("response_item", "message").is_none() {
                    continue;
                }
                let Some(role) = Role::of(payload.role.as_deref()) else {
                    continue;
                };
                if payload.text.is_empty() {
                    continue;
                }
                if role == Role::User {
                    let said = js_trim(&payload.text);
                    let seen = messages
                        .iter()
                        .rev()
                        .take_while(in_turn)
                        .any(|kept| !kept.from_response && js_trim(&kept.message.text) == said);
                    if repeated.contains(&index) || seen {
                        continue;
                    }
                }
                let (text, at) = (payload.text.clone(), time_of(record));
                let response = role == Role::User;
                keep(
                    &mut messages,
                    &mut first_user,
                    &mut count,
                    role,
                    text,
                    at,
                    response,
                    None,
                );
            }
        }
    }

    if messages.is_empty() && dropped == 0 {
        return Parsed::Empty;
    }
    let Some((first_at, first)) = first_user else {
        return Parsed::Unusable;
    };
    if js_trim(&session_id).is_empty()
        // Bare commands such as `/clear` that no reply followed did nothing, and neither did a
        // session whose only replies are Claude Code's own errors.
        || (source == Source::Claude
            && ((derived.is_none() && !replied)
                || (dropped == 0 && synthetic_reply && !model_reply)))
    {
        return Parsed::Unusable;
    }
    let retained = messages.iter().any(|kept| kept.at == first_at);
    let mut messages: Vec<ThreadMessage> = messages.into_iter().map(|kept| kept.message).collect();
    if !retained {
        let skip = messages.len().saturating_sub(MAX_IMPORTED_MESSAGES - 1);
        messages.drain(..skip);
        messages.insert(0, first);
    }
    Parsed::Thread(Box::new(Thread {
        session_id,
        title: fields
            .custom_title
            .clone()
            .or(title)
            .or(derived)
            .or(bare_command)
            .unwrap_or_else(|| "Imported thread".to_owned()),
        model,
        created_at: messages[0].created_at.clone(),
        updated_at: fallback_time,
        omitted: count + dropped - messages.len(),
        messages,
    }))
}
