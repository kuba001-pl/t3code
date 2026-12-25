//! What an opened work entry shows (`client-runtime/src/work-log/itemDetail.ts` and
//! `components/chat/V2ItemInspector.logic.ts`), as text and data.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};
use t3_client::t3_protocol::terminal_output::command_item_output;
use t3_client::t3_protocol::thread::{ItemStatus, TurnItem, TurnItemBody};

use super::{Action, fields, is_js_repl, kind, one_line, read_paths, skill, text, trimmed};
use crate::i18n::t;

/// One argument of a tool call.
#[derive(Debug, PartialEq)]
pub struct Argument {
    pub key: String,
    pub text: String,
    /// The language it is coloured as.
    pub language: Option<&'static str>,
    /// A number, boolean or null, on the key's line.
    pub inline: bool,
}

/// What a tool was called with (`toolCallLines`).
#[derive(Debug, PartialEq)]
pub enum Arguments {
    None,
    Named(Vec<Argument>),
    Text(String),
}

fn is_summarized(value: &Value) -> bool {
    value["truncated"] == true && value["summary"].is_string()
}

/// The server withheld part of the item (`turnItemNeedsDetailFetch`).
pub fn is_partial(item: &TurnItem) -> bool {
    let fields = fields(item);
    let is = |name: &str| fields.get(name) == Some(&Value::Bool(true));
    match kind(item) {
        "reasoning" => is("textOmitted"),
        "command_execution" => is("outputOmitted"),
        "dynamic_tool" => is("outputOmitted") || fields.get("input").is_some_and(is_summarized),
        "notification" => is("detailTruncated"),
        _ => false,
    }
}

/// `turnItemDetailRevision`: a running item keeps one, so its detail is asked for once while it
/// runs and again when it is over.
pub fn revision(item: &TurnItem) -> &str {
    match item.base.status {
        ItemStatus::Idle | ItemStatus::Pending | ItemStatus::Running | ItemStatus::Waiting => {
            "live"
        }
        _ => &item.base.updated_at,
    }
}

/// The row already says all there is (`inspectorRepeatsLabel`): opening it only wraps the label.
pub fn repeats_label(item: &TurnItem, label: &str) -> bool {
    let label = label.trim();
    if label.is_empty() {
        return false;
    }
    let is = |name: &str| text(item, name) == Some(label);
    let without_results = || {
        let results = fields(item).get("results").and_then(Value::as_array);
        results.is_none_or(Vec::is_empty)
    };
    match kind(item) {
        "system_notice" => is("message"),
        "notification" => {
            is("detail")
                || (fields(item)
                    .get("source")
                    .is_some_and(|by| by["kind"] == "command")
                    && is("summary")
                    && !has_detail(item))
        }
        "approval_request" => is("prompt"),
        "file_search" => without_results() && is("pattern"),
        "web_search" => without_results() && patterns(item).trim() == label,
        _ => false,
    }
}

pub fn patterns(item: &TurnItem) -> String {
    let patterns = fields(item).get("patterns").and_then(Value::as_array);
    let lines: Vec<&str> = patterns
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    lines.join("\n")
}

/// `fileSearchInspectorShowsPattern`: the provider's title leaves it out.
pub fn shows_pattern(item: &TurnItem) -> bool {
    text(item, "pattern")
        .zip(item.base.title.as_deref())
        .is_some_and(|(pattern, title)| !title.is_empty() && !title.contains(pattern))
}

/// `inspectorHasDetail`, with the rows that show plain text instead.
pub fn has_detail(item: &TurnItem) -> bool {
    let fields = fields(item);
    let has_any = |name: &str| {
        let list = fields.get(name).and_then(Value::as_array);
        list.is_some_and(|list| !list.is_empty())
    };
    match &item.body {
        TurnItemBody::Reasoning { text, .. } => !text.trim().is_empty() || is_partial(item),
        TurnItemBody::CommandExecution { input, extra } => {
            !input.trim().is_empty()
                || is_partial(item)
                || text(item, "output").is_some()
                || extra
                    .get("exitCode")
                    .is_some_and(|code| !code.is_null() && *code != 0)
        }
        TurnItemBody::ApprovalRequest { .. } => text(item, "prompt").is_some(),
        TurnItemBody::UserInputRequest { questions, .. } => !questions.is_empty(),
        _ => match kind(item) {
            "file_change" => true,
            "file_search" => has_any("results") || shows_pattern(item),
            "web_search" => has_any("results") || has_any("patterns"),
            "dynamic_tool" => match plain_text(item) {
                Some(plain) => {
                    !plain.is_empty()
                        || is_partial(item)
                        || (super::action(item) == Action::Read
                            && fields.get("output").is_some_and(|output| !output.is_null()))
                }
                None => is_partial(item) || arguments(item) != Arguments::None,
            },
            "notification" => text(item, "detail").is_some() || is_partial(item),
            "system_notice" => text(item, "message").is_some(),
            "error" => fields
                .get("failure")
                .is_some_and(|failure| trimmed(&failure["message"]).is_some()),
            "todo_list" => has_any("steps"),
            _ => false,
        },
    }
}

/// Reads and skills show their paths or arguments as plain text, not as a call.
pub fn plain_text(item: &TurnItem) -> Option<String> {
    if super::action(item) == Action::Read {
        let mut paths: Vec<String> = Vec::new();
        for path in read_paths(item) {
            let path = path.trim().replace('\\', "/");
            if !path.is_empty() && !paths.contains(&path) {
                paths.push(path);
            }
        }
        return Some(paths.join("\n"));
    }
    skill(item).map(|(_, arguments)| arguments.unwrap_or_default().to_owned())
}

fn parse(text: &str) -> Option<Value> {
    serde_json::from_str(text).ok()
}

/// `isJsonToolText`: one document, several with blank lines between them, or one on each line.
pub fn is_json(text: &str) -> bool {
    static BLANK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n\s*\n").expect("valid regex"));
    let trimmed = text.trim();
    if !trimmed.starts_with(|c: char| "[{\"-tfn".contains(c) || c.is_ascii_digit()) {
        return false;
    }
    if parse(trimmed).is_some() {
        return true;
    }
    let mut documents = BLANK.split(trimmed).peekable();
    let first = documents.next();
    (documents.peek().is_some()
        && first
            .into_iter()
            .chain(documents)
            .all(|part| parse(part).is_some()))
        || trimmed.lines().all(|line| {
            let line = line.trim();
            line.is_empty() || (line.starts_with(['[', '{']) && parse(line).is_some())
        })
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// Whether printing `value` again would change what `source` says: a number JavaScript or Rust
/// rounds, or a repeated key.
fn is_lossy(source: &str, value: &Value) -> bool {
    let bare = |text: &str| {
        text.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
    };
    // Whitespace inside strings goes from both alike, and escapes may be written differently.
    let (written, printed) = (bare(source), bare(&value.to_string()));
    !written.contains('\\') && written.len() != printed.len()
}

/// `prettyJsonText`.
fn pretty_text(text: &str) -> String {
    let trimmed = text.trim();
    if !trimmed.starts_with(['[', '{']) {
        return text.to_owned();
    }
    if let Some(whole) = parse(trimmed) {
        return if is_lossy(trimmed, &whole) {
            text.to_owned()
        } else {
            pretty(&whole)
        };
    }
    let mut documents = Vec::new();
    for line in trimmed.lines().map(str::trim).filter(|l| !l.is_empty()) {
        match parse(line) {
            Some(value) if !is_lossy(line, &value) => documents.push(pretty(&value)),
            _ => return text.to_owned(),
        }
    }
    documents.join("\n\n")
}

/// `textFromBlocks`: the text of a tool result in any of the forms providers wrap it in. `None`
/// when it is data.
fn text_of(value: &Value, depth: u8) -> Option<String> {
    if depth > 4 {
        return None;
    }
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Array(blocks) => {
            let parts: Option<Vec<String>> = blocks
                .iter()
                .map(|block| text_of(block, depth + 1))
                .collect();
            let parts: Vec<String> = parts?.into_iter().filter(|part| !part.is_empty()).collect();
            Some(parts.join("\n"))
        }
        Value::Object(record) => {
            let of = |name: &str| record.get(name).and_then(Value::as_str).map(str::to_owned);
            match record.get("type").and_then(Value::as_str) {
                Some("text") if record.get("text").is_some_and(Value::is_string) => {
                    return of("text");
                }
                Some("content") if record.get("content").is_some_and(Value::is_object) => {
                    return text_of(&record["content"], depth + 1);
                }
                Some("image") => return Some("[image]".into()),
                Some("resource_link") if record.get("uri").is_some_and(Value::is_string) => {
                    return of("uri");
                }
                Some("resource") => {
                    let resource = &record.get("resource")?;
                    if let Some(text) = resource["text"].as_str().or(resource["uri"].as_str()) {
                        return Some(text.to_owned());
                    }
                }
                _ => {}
            }
            let content = record.get("content")?;
            let rest: Vec<&str> = record
                .keys()
                .map(String::as_str)
                .filter(|key| !matches!(*key, "content" | "isError" | "is_error" | "_meta"))
                .collect();
            match rest[..] {
                [] => text_of(content, depth + 1),
                ["structuredContent"] => {
                    let text = text_of(content, depth + 1);
                    let has_image = content
                        .as_array()
                        .is_some_and(|blocks| blocks.iter().any(|block| block["type"] == "image"));
                    let is_blank = text.as_deref().is_none_or(|text| text.trim().is_empty());
                    match data(&record["structuredContent"]) {
                        Some(data) if has_image => Some(format!("{data}\n[image]")),
                        Some(data) if is_blank => Some(data),
                        _ => text,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// `formatJsonValue`: nothing for an empty value.
fn data(value: &Value) -> Option<String> {
    let is_empty = match value {
        Value::Null => true,
        Value::String(text) => text.trim().is_empty(),
        Value::Array(values) => values.is_empty(),
        Value::Object(fields) => fields.is_empty(),
        _ => false,
    };
    (!is_empty).then(|| pretty(value))
}

/// `formatToolValue`.
fn shown(value: &Value) -> Option<String> {
    if value.is_null() {
        return None;
    }
    match text_of(value, 0) {
        Some(text) => (!text.trim().is_empty()).then(|| pretty_text(&text)),
        None => data(value),
    }
}

pub fn arguments(item: &TurnItem) -> Arguments {
    let name = text(item, "toolName").unwrap_or("");
    match fields(item).get("input") {
        Some(Value::Object(input)) if !input.is_empty() => {
            if is_summarized(&fields(item)["input"]) {
                return Arguments::Text(pretty(&fields(item)["input"]));
            }
            Arguments::Named(named(input, is_js_repl(name) || name == "execute"))
        }
        Some(input) => shown(input).map_or(Arguments::None, Arguments::Text),
        None => Arguments::None,
    }
}

fn named(input: &Map<String, Value>, runs_code: bool) -> Vec<Argument> {
    let one = |(key, value): (&String, &Value)| {
        let inline = matches!(value, Value::Null | Value::Bool(_) | Value::Number(_));
        // An empty string can be the point of a call, so it shows.
        let text = match value {
            Value::String(text) if !text.is_empty() => text.clone(),
            value => value.to_string(),
        };
        let trimmed = text.trim();
        let language = if inline {
            Some("json")
        } else if key == "html" {
            Some("html")
        } else if key == "code" && runs_code {
            Some("typescript")
        } else {
            let may_be = trimmed.starts_with(['[', '{']) || trimmed.contains('\n');
            (may_be && is_json(trimmed)).then_some("json")
        };
        Argument {
            key: key.clone(),
            text,
            language,
            inline,
        }
    };
    input.iter().map(one).collect()
}

/// `turnItemOutputText`.
pub fn output(item: &TurnItem) -> Option<String> {
    let has_text = |text: &String| !text.trim().is_empty();
    match &item.body {
        TurnItemBody::CommandExecution { .. } => {
            let item = serde_json::to_value(item).ok()?;
            command_item_output(&item).filter(has_text)
        }
        TurnItemBody::Other(extra) => match kind(item) {
            "notification" => text(item, "detail").map(str::to_owned),
            "dynamic_tool" if extra.get("outputOmitted") != Some(&Value::Bool(true)) => {
                shown(extra.get("output")?)
            }
            _ => None,
        },
        _ => None,
    }
}

/// `fileSearchFailureText`: adapters record a failure as one result without a line.
pub fn search_failure(item: &TurnItem) -> Option<String> {
    let results = fields(item).get("results")?.as_array()?;
    let [result] = results.as_slice() else {
        return None;
    };
    if item.base.status != ItemStatus::Failed
        || result.get("line").is_some_and(|line| !line.is_null())
    {
        return None;
    }
    let preview = trimmed(&result["preview"])?;
    let error = parse(preview).and_then(|error| {
        let record = error.as_object().filter(|record| record.len() == 1)?;
        trimmed(record.get("message")?).map(str::to_owned)
    });
    Some(error.unwrap_or_else(|| preview.to_owned()))
}

/// The lines a read returned (`FileReadExcerpt`).
#[derive(Debug, PartialEq)]
pub struct Excerpt {
    pub path: String,
    /// Set when only part of the file was read.
    pub first: Option<usize>,
    pub lines: Vec<String>,
    pub note: Option<String>,
}

const MOST_READ_LINES: usize = 2_000;

fn split_lines(text: &str, expected: Option<usize>) -> Option<Vec<String>> {
    let mut lines: Vec<String> = text
        .split('\n')
        .take(MOST_READ_LINES + 2)
        .map(|line| line.strip_suffix('\r').unwrap_or(line).to_owned())
        .collect();
    if lines.last().is_some_and(String::is_empty) && Some(lines.len()) != expected {
        lines.pop();
    }
    (lines.len() <= MOST_READ_LINES && expected.is_none_or(|count| lines.len() == count))
        .then_some(lines)
}

#[derive(Clone, Copy, PartialEq)]
enum Numbering {
    Colon,
    Tab,
}

impl Numbering {
    /// A line's number and code.
    fn split(self, line: &str) -> Option<(usize, &str)> {
        let line = line.trim_start_matches(' ');
        let end = line.find(|c: char| !c.is_ascii_digit())?;
        let number = line[..end].parse().ok()?;
        let rest = &line[end..];
        Some(match self {
            Self::Colon => {
                let rest = rest.strip_prefix(':')?;
                (number, rest.strip_prefix(' ').unwrap_or(rest))
            }
            Self::Tab => (number, rest.trim_start_matches(' ').strip_prefix('\t')?),
        })
    }

    fn first(self, lines: &[String]) -> Option<usize> {
        self.split(lines.first()?).map(|(number, _)| number)
    }

    fn strip(self, lines: &[String], first: usize) -> Option<Vec<String>> {
        let line = |(at, line): (usize, &String)| {
            let (number, code) = self.split(line)?;
            (first > 0 && number == first + at).then(|| code.to_owned())
        };
        lines.iter().enumerate().map(line).collect()
    }
}

static ENVELOPES: LazyLock<[Regex; 5]> = LazyLock::new(|| {
    [
        r#"(?s)^<file name="([^"\r\n]+)"(?: language="[^"\r\n]+")?[ \t]*>\r?\n<content>\r?\n(.*)\r?\n</content>\r?\n</file>\r?\n?$"#,
        r"^Read file (.+), lines (\d+)-(\d+)\r?\n",
        r"^<path>([^\r\n]+)</path>\r?\n<content>\r?\n",
        r"(?s)\r?\n\r?\n\(End of file - total (\d+) lines\)(.*)$",
        r"(?s)\r?\n\r?\n(\[(?:Showing lines (\d+)-\d+ of \d+(?: \([^)\r\n]*\))?\.|\d+ more lines in file\.) Use offset=\d+ to continue\.\]|\((?:Output capped at [^)\r\n]+\. )?Showing lines (\d+)-\d+(?: of \d+)?\. Use offset=\d+ to continue\.\)(?:\r?\n\r?\n<system-reminder>.*</system-reminder>)?)\r?\n?$",
    ]
    .map(|pattern| Regex::new(pattern).expect("valid regex"))
});

/// `fileReadExcerpt`, for the forms the providers return a file in.
pub fn excerpt(item: &TurnItem) -> Option<Excerpt> {
    let fields = fields(item);
    if kind(item) != "dynamic_tool"
        || item.base.status != ItemStatus::Completed
        || fields.get("outputOmitted") == Some(&Value::Bool(true))
    {
        return None;
    }
    let input = &fields.get("input").cloned().unwrap_or_default();
    let output = fields.get("output")?;
    let line = |value: &Value| {
        let number = value.as_u64().filter(|number| *number > 0)?;
        usize::try_from(number).ok()
    };
    let paths = read_paths(item);
    let path = match &paths[..] {
        [path] => Some(path.clone()),
        _ => None,
    };
    let start = ["offset", "startLine", "start_line", "line"]
        .iter()
        .find_map(|name| line(&input[*name]))
        .unwrap_or(1);
    let bounded = start > 1
        || ["limit", "endLine", "end_line", "line_count"]
            .iter()
            .any(|name| line(&input[*name]).is_some());
    let part = |lines: &[String], first: usize, partial: bool| {
        (partial && !lines.is_empty()).then_some(first)
    };

    let grok = &output["FileContent"];
    if output["type"] == "ReadFile"
        && let (Some(path), Some(raw)) =
            (trimmed(&grok["absolute_path"]), grok["raw_output"].as_str())
    {
        let lines = split_lines(raw, None)?;
        let first = line(&grok["offset"]).unwrap_or(start);
        // Grok counts the empty line after the last newline.
        let returned = lines.len() + usize::from(raw.ends_with('\n'));
        let partial =
            first > 1 || line(&grok["total_lines"]).map_or(bounded, |total| returned < total);
        return Some(Excerpt {
            path: path.to_owned(),
            first: part(&lines, first, partial),
            lines,
            note: None,
        });
    }
    let file = &output["file"];
    if output["type"] == "text"
        && let (Some(path), Some(content)) = (trimmed(&file["filePath"]), file["content"].as_str())
    {
        let count = file["numLines"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok());
        let first = line(&file["startLine"])?;
        let lines = split_lines(content, count)?;
        let partial =
            first > 1 || line(&file["totalLines"]).map_or(bounded, |total| lines.len() < total);
        return Some(Excerpt {
            path: path.to_owned(),
            first: part(&lines, first, partial),
            lines,
            note: None,
        });
    }
    if let (Some(path), Some(content)) = (&path, output["content"].as_str())
        && output["totalLines"].is_number()
        && output["fileSize"].is_number()
    {
        return Some(Excerpt {
            path: path.clone(),
            first: None,
            lines: split_lines(content, None)?,
            note: None,
        });
    }

    let [envelope, header, path_header, end, more] = &*ENVELOPES;
    let raw = text_of(output, 0);
    if let Some(found) =
        envelope.captures(output["message"].as_str().or(raw.as_deref()).unwrap_or(""))
    {
        let lines = split_lines(&found[2], None)?;
        return Some(Excerpt {
            path: path.unwrap_or_else(|| found[1].to_owned()),
            first: part(&lines, start, bounded),
            lines,
            note: None,
        });
    }
    let raw = raw?;
    if let Some(found) = header.captures(&raw) {
        let (first, last): (usize, usize) = (found[2].parse().ok()?, found[3].parse().ok()?);
        let count = (last + 1).checked_sub(first)?;
        let lines = split_lines(&raw[found[0].len()..], Some(count))?;
        let lines = Numbering::Colon.strip(&lines, first)?;
        return Some(Excerpt {
            path: found[1].to_owned(),
            first: part(&lines, first, first > 1 || bounded),
            lines,
            note: None,
        });
    }
    if let Some(found) = path_header.captures(&raw) {
        static CLOSE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?:\r?\n)?</content>(?:\r?\n)?$").expect("valid regex"));
        static NOTE: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:^|\r?\n)(\.\.\. \[showing [^\r\n]+\])\r?\n?$").expect("valid regex")
        });
        let body = &raw[found[0].len()..];
        let close = CLOSE.find(body);
        let body = &body[..close.map_or(body.len(), |close| close.start())];
        let note = NOTE.captures(body);
        let code = note.as_ref().and_then(|note| note.get(0));
        let code = &body[..code.map_or(body.len(), |note| note.start())];
        let lines = split_lines(code, None)?;
        let first = Numbering::Tab.first(&lines).unwrap_or(start);
        let lines = Numbering::Tab.strip(&lines, first)?;
        let partial = first > 1 || close.is_none() || note.is_some();
        return Some(Excerpt {
            path: path.unwrap_or_else(|| found[1].to_owned()),
            first: part(&lines, first, partial),
            lines,
            note: note.map(|note| note[1].to_owned()),
        });
    }
    let path = path?;
    let end = end.captures(&raw);
    let more = more.captures(&raw);
    let cut = end
        .as_ref()
        .or(more.as_ref())
        .and_then(|found| found.get(0))
        .map_or(raw.len(), |found| found.start());
    let group = |found: &Option<regex::Captures<'_>>, at: usize| {
        let text = found.as_ref()?.get(at)?.as_str().trim().to_owned();
        (!text.is_empty()).then_some(text)
    };
    let note = group(&more, 1).or_else(|| group(&end, 2));
    let lines = split_lines(&raw[..cut], None)?;
    let name = text(item, "toolName").unwrap_or("");
    let has = |key: &str| input[key].is_string();
    let open_code = item
        .base
        .native_item_ref
        .as_ref()
        .is_some_and(|native| native["driver"] == "opencode")
        && name == "read"
        && has("filePath");
    let numbering = if end.is_some()
        || group(&more, 3).is_some()
        || open_code
        || has(t("Path"))
        || has("AbsolutePath")
        || has("absolute_path")
    {
        Some(Numbering::Colon)
    } else {
        (name == "Read" && has("file_path")).then_some(Numbering::Tab)
    };
    let first = numbering
        .and_then(|numbering| numbering.first(&lines))
        .or_else(|| group(&more, 2)?.parse().ok())
        .unwrap_or(start);
    let lines = numbering
        .and_then(|numbering| numbering.strip(&lines, first))
        .unwrap_or(lines);
    let total: Option<usize> = group(&end, 1).and_then(|total| total.parse().ok());
    let partial = first > 1 || more.is_some() || total.map_or(bounded, |total| lines.len() < total);
    Some(Excerpt {
        path,
        first: part(&lines, first, partial),
        lines,
        note,
    })
}

/// `fileReadNotFoundText`: "File not found: {path}" with the whole path.
pub fn not_found(item: &TurnItem, output: &str, root: &str) -> Option<String> {
    let path = output.trim().strip_prefix("File not found:")?.trim();
    if item.base.status != ItemStatus::Failed || path.is_empty() || path.contains('\n') {
        return None;
    }
    let whole = match &read_paths(item)[..] {
        _ if path.starts_with('/') => path.to_owned(),
        [asked] if asked.starts_with('/') && asked.ends_with(&format!("/{path}")) => asked.clone(),
        _ if root.is_empty() => path.to_owned(),
        _ => format!(
            "{}/{}",
            root.trim_end_matches('/'),
            path.trim_start_matches("./")
        ),
    };
    Some(format!("File not found: {whole}"))
}

/// What an edit's panel says of its files (`fileChangeInspectorPaths`).
pub enum Changes {
    /// One plain edit, by its path.
    File(String),
    Lines(Vec<String>),
}

pub fn changes(item: &TurnItem, root: &str) -> Changes {
    let whole = |path: &str| {
        if path.starts_with('/') || root.is_empty() {
            path.to_owned()
        } else {
            format!("{}/{path}", root.trim_end_matches('/'))
        }
    };
    let changes = fields(item).get("changes").and_then(Value::as_array);
    let changes = changes.map_or(&[][..], Vec::as_slice);
    let of = |change: &Value| {
        let path = whole(change["path"].as_str().unwrap_or_default());
        let kinds: Vec<&str> = ["fileType", "mimeType"]
            .iter()
            .filter_map(|name| trimmed(&change[*name]))
            .collect();
        let kinds = if kinds.is_empty() {
            String::new()
        } else {
            format!(" ({})", kinds.join(", "))
        };
        let operation = change["operation"].as_str().unwrap_or_default();
        match trimmed(&change["oldPath"]) {
            Some(old) => format!("{operation} {} → {path}{kinds}", whole(old)),
            None => format!("{operation} {path}{kinds}"),
        }
    };
    match changes {
        [] => Changes::File(whole(text(item, "fileName").unwrap_or_default())),
        [change]
            if ["oldPath", "fileType", "mimeType"]
                .iter()
                .all(|name| trimmed(&change[*name]).is_none())
                && (change["operation"] == "update" || change["operation"] == "modify") =>
        {
            Changes::File(whole(change["path"].as_str().unwrap_or_default()))
        }
        changes => Changes::Lines(changes.iter().map(of).collect()),
    }
}

/// A question with its options (`user_input_request` in the inspector).
pub fn questions(item: &TurnItem) -> String {
    let TurnItemBody::UserInputRequest { questions, .. } = &item.body else {
        return String::new();
    };
    let one = |question: &t3_client::t3_protocol::thread::UserInputQuestion| {
        let mut lines = vec![question.question.clone()];
        lines.extend(
            question
                .options
                .iter()
                .map(|option| format!("• {}", one_line(&option.label))),
        );
        lines.join("\n")
    };
    questions.iter().map(one).collect::<Vec<_>>().join("\n\n")
}

/// The steps of a task list, one a line.
pub fn steps(item: &TurnItem) -> String {
    let steps = fields(item).get("steps").and_then(Value::as_array);
    let one = |step: &Value| {
        let mark = match step["status"].as_str() {
            Some("completed") => "✓",
            Some("running") => "◉",
            _ => "○",
        };
        format!("{mark} {}", step["text"].as_str().unwrap_or_default())
    };
    let steps = steps.into_iter().flatten().map(one);
    steps.collect::<Vec<_>>().join("\n")
}
