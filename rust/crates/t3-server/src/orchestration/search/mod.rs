//! Thread search (`apps/server/src/orchestration-v2/ThreadSearch.ts`): message hits ranked like
//! the palette ranks them for `orchestration.searchThreads`, and title, branch, pull request and
//! project matches before message matches for `t3_thread_search`.

#[cfg(test)]
mod differential;
pub mod js;
pub mod palette;
pub mod text;

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use js::{U16, u16s};
use palette::{
    EXACT_PHRASE_GAP, MessageMatcher, Opens, PHRASE_WORD_ACCENTS, Pick, RankedMessage, Subject,
    SubjectIssue, SubjectPullRequest, fold_search_query, message_search_tokens,
};

const MESSAGE_HIT_LIMIT: i64 = 2000;
const MESSAGE_CANDIDATE_LIMIT: i64 = 10_000;
const MESSAGE_SCAN_LIMIT: i64 = 20_000;
const OLDER_SETTLED_TITLE_ROWS: usize = 15;

const ATTACHMENT_ONLY_BOOTSTRAP_PROMPT: &str = "[User attached one or more files without additional text. Respond using the conversation context and the attached files.]";
const BOOTSTRAP_PREFIX_WHITESPACE: &str = "\t\n\u{b}\u{c}\r \u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}";

fn non_placeholder_message_condition(row: &str) -> String {
    format!(
        "
  CASE
    WHEN NOT json_valid({row}.payload_json) THEN NULL
    WHEN substr(json_extract({row}.payload_json, '$.text'), 1, 11) = 'Ultrathink:' COLLATE NOCASE
      THEN ltrim(substr(json_extract({row}.payload_json, '$.text'), 12), '{BOOTSTRAP_PREFIX_WHITESPACE}')
    ELSE json_extract({row}.payload_json, '$.text')
  END COLLATE BINARY <> '{}'
",
        ATTACHMENT_ONLY_BOOTSTRAP_PROMPT.replace('\'', "''")
    )
}

fn excluded_thread_sql(alias: &str) -> String {
    format!(
        "
  {alias}.deleted_at IS NOT NULL
  OR {alias}.archived_at IS NOT NULL
  OR (
    json_valid({alias}.payload_json) IS 1
    AND (
      json_extract({alias}.payload_json, '$.lineage.relationshipToParent') IS 'subagent'
      OR json_extract({alias}.payload_json, '$.lineage.sideChat') IS 1
      OR json_extract({alias}.payload_json, '$.lineage.workflowStep') IS 1
      OR json_type({alias}.payload_json, '$.delegatedFrom') IS 'object'
      OR json_extract({alias}.payload_json, '$.handoff.state') IS 'departed'
    )
  )
"
    )
}

/// `searchableThreadCondition`.
fn searchable_thread_condition(alias: &str) -> String {
    format!("NOT ({})", excluded_thread_sql(alias))
}

/// `indexedMessageCondition`.
fn indexed_message_condition(row: &str) -> String {
    format!(
        "
  {row}.streaming = 0
  AND json_valid({row}.payload_json)
  AND (
    {row}.role = 'assistant'
    OR (
      {row}.role = 'user'
      AND COALESCE(json_extract({row}.payload_json, '$.createdBy'), 'user') = 'user'
    )
  )
  AND NOT EXISTS (
    SELECT 1 FROM orchestration_v2_projection_threads AS excluded_threads
    WHERE excluded_threads.thread_id = {row}.thread_id
      AND ({})
  )
 AND {}",
        excluded_thread_sql("excluded_threads"),
        non_placeholder_message_condition(row)
    )
}

/// `unaccentedMessageSearchText`.
fn unaccented_message_search_text() -> String {
    let text = "replace(replace(COALESCE(messages.search_text, json_extract(messages.payload_json, '$.text')), '’', ''''), '‘', '''')";
    let stripped = js::INDEX_DROPPED_ACCENTS
        .chars()
        .fold(text.to_owned(), |inner, accent| {
            format!("replace({inner}, '{accent}', '')")
        });
    format!(
        "CASE WHEN {text} GLOB '*[{}]*' THEN {stripped} ELSE {text} END",
        js::INDEX_DROPPED_ACCENTS
    )
}

/// Latin-1 Supplement and Extended-A/B/Additional letters that fold to an ASCII letter, by it.
static ACCENTED_FORMS: LazyLock<Vec<(char, Vec<char>)>> = LazyLock::new(|| {
    let mut groups: Vec<(char, Vec<char>)> = Vec::new();
    for code in (0xc0..0x250).chain(0x1e00..0x1f00) {
        let Some(c) = char::from_u32(code) else {
            continue;
        };
        let folded = fold_search_query(&c.to_string());
        let mut chars = folded.chars();
        let (Some(letter), None) = (chars.next(), chars.next()) else {
            continue;
        };
        if !letter.is_ascii_lowercase() {
            continue;
        }
        match groups.iter_mut().find(|(key, _)| *key == letter) {
            Some((_, forms)) => forms.push(c),
            None => groups.push((letter, vec![c])),
        }
    }
    groups
});

fn accented_forms(letter: char) -> &'static [char] {
    ACCENTED_FORMS
        .iter()
        .find(|(key, _)| *key == letter)
        .map_or(&[], |(_, forms)| forms.as_slice())
}

fn is_accented_latin(c: char) -> bool {
    ACCENTED_FORMS.iter().any(|(_, forms)| forms.contains(&c))
}

fn is_latin_substring_token(token: &str) -> bool {
    token
        .chars()
        .all(|c| (c as u32) < 0x80 || is_accented_latin(c))
}

static MESSAGE_HOLDS_ACCENTED_LATIN: LazyLock<String> = LazyLock::new(|| {
    let mut leads: Vec<u8> = Vec::new();
    for (_, forms) in ACCENTED_FORMS.iter() {
        for c in forms {
            let mut buffer = [0; 4];
            let lead = c.encode_utf8(&mut buffer).as_bytes()[0];
            if !leads.contains(&lead) {
                leads.push(lead);
            }
        }
    }
    leads
        .iter()
        .map(|lead| format!("instr(CAST(message.text AS BLOB), x'{lead:02x}') > 0"))
        .collect::<Vec<_>>()
        .join(" OR ")
});

/// `accentInsensitiveGlob`.
fn accent_insensitive_glob(token: &str) -> String {
    let mut pattern = String::from("*");
    for c in token.chars() {
        let folded = fold_search_query(&c.to_string());
        let mut letters = folded.chars();
        match (letters.next(), letters.next()) {
            (Some(letter), None) if letter.is_ascii_lowercase() => {
                pattern.push('[');
                pattern.push(letter);
                pattern.push(letter.to_ascii_uppercase());
                pattern.extend(accented_forms(letter));
                pattern.push(']');
            }
            _ if matches!(c, '*' | '?' | '[') => {
                pattern.push('[');
                pattern.push(c);
                pattern.push(']');
            }
            _ => pattern.push(c),
        }
    }
    pattern.push('*');
    pattern
}

/// `shortTokenSpellings`: SQLite's lower() folds ASCII only.
fn short_token_spellings(token: &str) -> Vec<String> {
    let chars: Vec<char> = token.chars().collect();
    let forms = |c: char, index: usize| -> Vec<String> {
        if c == 'σ' || c == 'ς' {
            return if index > 0 && index == chars.len() - 1 {
                vec!["σ".into(), "ς".into(), "Σ".into()]
            } else {
                vec![c.to_string(), "Σ".into()]
            };
        }
        let plain: String = js::nfd(&c.to_string())
            .chars()
            .filter(|c| !js::is_mark(*c as u32))
            .collect();
        let mut out = vec![
            c.to_string(),
            c.to_uppercase().collect::<String>(),
            plain.clone(),
            plain.to_uppercase(),
        ];
        if c.is_ascii_lowercase() {
            out.extend(accented_forms(c).iter().map(char::to_string));
        }
        out
    };
    let mut spellings = vec![String::new()];
    for (index, c) in chars.iter().enumerate() {
        let options = forms(*c, index);
        spellings = spellings
            .iter()
            .flat_map(|prefix| options.iter().map(move |form| format!("{prefix}{form}")))
            .collect();
    }
    let mut unique: Vec<String> = Vec::new();
    for spelling in spellings {
        for form in [spelling.clone(), js::nfc(&spelling)] {
            if !unique.contains(&form) {
                unique.push(form);
            }
        }
    }
    unique
}

struct MessageSearch {
    fts_match: Option<String>,
    substrings: Value,
    short_spellings: Value,
    hit_limit: i64,
}

/// `buildMessageSearch`.
fn build_message_search(query: &str, has_index: bool) -> Option<MessageSearch> {
    let tokens = message_search_tokens(query);
    if tokens.long.is_empty() {
        return None;
    }
    let string = |token: &U16| js::string(token);
    let long: Vec<String> = tokens.long.iter().map(string).collect();
    let short: Vec<String> = tokens.short.iter().map(string).collect();
    let words: Vec<String> = tokens.words.iter().map(string).collect();
    let indexed = has_index && long.iter().all(|token| token.chars().count() >= 3);
    let narrowing: Vec<&String> = short
        .iter()
        .filter(|token| is_latin_substring_token(token))
        .collect();
    let phrases = long
        .iter()
        .map(|token| format!("\"{}\"", token.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    let near = (tokens.exact && long.len() > 1).then(|| {
        words.join(" ").encode_utf16().count()
            + (words.len() - 1) * (EXACT_PHRASE_GAP + PHRASE_WORD_ACCENTS)
    });
    let substring_tokens: Vec<&String> = if indexed {
        narrowing
    } else {
        long.iter().chain(narrowing).collect()
    };
    Some(MessageSearch {
        fts_match: indexed.then(|| match near {
            None => phrases.clone(),
            Some(near) => format!("NEAR({phrases}, {near})"),
        }),
        hit_limit: if tokens.exact && words.len() > 1 {
            MESSAGE_CANDIDATE_LIMIT
        } else {
            MESSAGE_HIT_LIMIT
        },
        substrings: Value::Array(
            substring_tokens
                .into_iter()
                .map(|token| {
                    json!({
                        "token": token,
                        "accentInsensitive": accent_insensitive_glob(token),
                        "accented": token.chars().any(is_accented_latin),
                    })
                })
                .collect(),
        ),
        short_spellings: Value::Array(
            short
                .iter()
                .filter(|token| !is_latin_substring_token(token))
                .map(|token| json!(short_token_spellings(token)))
                .collect(),
        ),
    })
}

/// `messageHitsQuery`.
fn message_hits_sql(indexed: bool) -> String {
    let source = if indexed {
        format!(
            "
          SELECT
            messages.message_id AS \"messageId\",
            messages.thread_id AS \"threadId\",
            eligible.project_id AS \"projectId\",
            messages.role AS source,
            json_extract(messages.payload_json, '$.text') AS text,
            messages.created_at AS \"messageCreatedAt\"
          FROM orchestration_v2_message_search
          INNER JOIN orchestration_v2_projection_messages AS messages
            ON messages.rowid = orchestration_v2_message_search.rowid
          INNER JOIN eligible ON eligible.thread_id = messages.thread_id
          WHERE orchestration_v2_message_search MATCH ?3
            AND orchestration_v2_message_search.rowid >= coalesce((
              SELECT orchestration_v2_message_search.rowid FROM orchestration_v2_message_search
              WHERE orchestration_v2_message_search MATCH ?3
              ORDER BY orchestration_v2_message_search.rowid DESC
              LIMIT 1 OFFSET ?4
            ), 0)
            AND {}
        ",
            non_placeholder_message_condition("messages")
        )
    } else {
        format!(
            "
          SELECT
            messages.message_id AS \"messageId\",
            messages.thread_id AS \"threadId\",
            eligible.project_id AS \"projectId\",
            messages.role AS source,
            json_extract(messages.payload_json, '$.text') AS text,
            messages.created_at AS \"messageCreatedAt\"
          FROM orchestration_v2_projection_messages AS messages
          INNER JOIN eligible ON eligible.thread_id = messages.thread_id
          WHERE {}
            AND messages.rowid > (
              SELECT coalesce(max(rowid), 0) FROM orchestration_v2_projection_messages
            ) - ?5
        ",
            indexed_message_condition("messages")
        )
    };
    let unaccented = unaccented_message_search_text();
    format!(
        "
    WITH eligible AS MATERIALIZED (
      SELECT threads.thread_id, threads.project_id
      FROM orchestration_v2_projection_threads AS threads
      INNER JOIN projection_projects AS projects
        ON projects.project_id = threads.project_id
      WHERE {}
        AND projects.deleted_at IS NULL
        AND (?1 IS NULL
          OR threads.project_id IN (SELECT value FROM json_each(?1)))
        AND threads.thread_id NOT IN (SELECT value FROM json_each(?2))
    )
    {source}
      AND messages.message_id NOT LIKE 'async-answer:%'
      AND NOT EXISTS (
        SELECT 1 FROM orchestration_v2_projection_runs AS runs
        WHERE runs.run_id = messages.run_id
          AND (
            runs.status = 'rolled_back'
            OR (
              runs.status = 'cancelled'
              AND NOT EXISTS (
                SELECT 1 FROM orchestration_v2_projection_turn_items AS items
                WHERE items.thread_id = messages.thread_id
                  AND items.type IN ('user_message', 'assistant_message')
                  AND json_valid(items.payload_json)
                  AND json_extract(items.payload_json, '$.messageId') = +messages.message_id
                  AND items.run_id = runs.run_id
                  AND (
                    json_extract(items.payload_json, '$.inputIntent') IS NOT 'queued_turn'
                    OR json_extract(runs.payload_json, '$.startedAt') IS NOT NULL
                  )
              )
            )
          )
      )
      AND NOT EXISTS (
        SELECT 1 FROM (SELECT {unaccented} AS text) AS message,
          json_each(?6) AS substring
        WHERE instr(lower(message.text), json_extract(substring.value, '$.token')) = 0
          AND NOT (
            (json_extract(substring.value, '$.accented') OR {})
            AND message.text GLOB json_extract(substring.value, '$.accentInsensitive')
          )
      )
      AND NOT EXISTS (
        SELECT 1 FROM (SELECT {unaccented} AS text) AS message,
          json_each(?7) AS token
        WHERE NOT EXISTS (
          SELECT 1 FROM json_each(token.value) AS spelling
          WHERE instr(message.text, spelling.value) > 0
        )
      )
    ORDER BY {} DESC
    LIMIT ?8
  ",
        searchable_thread_condition("threads"),
        *MESSAGE_HOLDS_ACCENTED_LATIN,
        if indexed {
            "orchestration_v2_message_search.rowid"
        } else {
            "messages.rowid"
        }
    )
}

struct SearchRow {
    message_id: String,
    thread_id: String,
    project_id: String,
    source: String,
    text: String,
    message_created_at: Option<String>,
}

/// One thread's best message hit.
pub struct MessageHit {
    pub hits: usize,
    pub thread_id: String,
    pub message_id: String,
    pub project_id: String,
    pub source: String,
    pub snippet: String,
    pub message_created_at: Option<String>,
    pub quality: f64,
}

impl MessageHit {
    /// `OrchestrationThreadSearchMatch` in schema order.
    pub fn to_json(&self) -> Value {
        json!({
            "threadId": self.thread_id,
            "projectId": self.project_id,
            "source": self.source,
            "snippet": self.snippet,
            "messageCreatedAt": self.message_created_at,
            "quality": self.quality,
            "hits": self.hits,
            "messageId": self.message_id,
        })
    }
}

/// `OrchestrationV2ThreadOpens`, `None` when it does not decode.
fn decode_opens(value: &Value) -> Option<Opens> {
    let object = value.as_object()?;
    let finite = |value: &Value| value.as_f64().filter(|n| n.is_finite());
    let opened_at = finite(object.get("openedAt")?)?;
    let scored_at = match object.get("scoredAt") {
        None => None,
        Some(value) => Some(finite(value)?),
    };
    let score = finite(object.get("score")?)?;
    if score < 0.0 {
        return None;
    }
    let picks = object.get("picks")?.as_array()?;
    if picks.len() > 3 {
        return None;
    }
    let picks = picks
        .iter()
        .map(|pick| {
            let query = pick.get("query")?.as_str()?;
            if query.encode_utf16().count() > 32 {
                return None;
            }
            Some(Pick {
                query: query.to_owned(),
                at: finite(pick.get("at")?)?,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    Some(Opens {
        opened_at,
        scored_at,
        score,
        picks,
    })
}

fn decode_opens_text(text: Option<&str>) -> Option<Opens> {
    serde_json::from_str::<Value>(text?)
        .ok()
        .as_ref()
        .and_then(decode_opens)
}

/// `isUntouchedAutomated`.
fn is_untouched_automated(
    created_by: Option<&str>,
    latest_user_message_at: Option<&str>,
    has_any_user_role_message: i64,
    opens: Option<&Opens>,
) -> bool {
    latest_user_message_at.is_none()
        && opens.is_none()
        && (created_by.is_some_and(|by| by != "user") || has_any_user_role_message > 0)
}

const LATEST_USER_MESSAGE_AT: &str = "(
  SELECT messages.updated_at
  FROM orchestration_v2_projection_messages AS messages
  WHERE messages.thread_id = threads.thread_id
    AND messages.role = 'user'
    AND COALESCE(json_extract(messages.payload_json, '$.createdBy'), 'user') = 'user'
    AND json_extract(messages.payload_json, '$.scheduledTaskId') IS NULL
  ORDER BY messages.updated_at DESC, messages.message_id DESC
  LIMIT 1
)";

const HAS_ANY_USER_ROLE_MESSAGE: &str = "EXISTS (
  SELECT 1
  FROM orchestration_v2_projection_messages AS messages
  WHERE messages.thread_id = threads.thread_id
    AND messages.role = 'user'
)";

fn now_ms() -> f64 {
    #[allow(clippy::cast_precision_loss)]
    {
        jiff::Timestamp::now().as_millisecond() as f64
    }
}

fn opt_text(value: &Value) -> Option<&str> {
    value.as_str()
}

/// Input for `searchMessages`.
pub struct MessageQuery<'a> {
    pub query: &'a str,
    pub limit: usize,
    pub project_ids: Option<Vec<String>>,
    pub excluded: HashSet<String>,
    pub picks: bool,
}

/// `ThreadSearch.search` / `searchMessages`.
pub fn search_messages(
    connection: &Connection,
    input: &MessageQuery<'_>,
    now: f64,
) -> rusqlite::Result<Vec<MessageHit>> {
    let has_index: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'orchestration_v2_message_search')",
        [],
        |row| row.get(0),
    )?;
    let Some(search) = build_message_search(input.query, has_index) else {
        return Ok(Vec::new());
    };
    let sql = message_hits_sql(search.fts_match.is_some());
    let project_ids = input
        .project_ids
        .as_ref()
        .map(|ids| Value::from(ids.clone()).to_string());
    let excluded: Vec<&String> = input.excluded.iter().collect();
    let mut statement = connection.prepare(&sql)?;
    let rows = statement
        .query_map(
            params![
                project_ids,
                Value::from(excluded.iter().map(|id| id.as_str()).collect::<Vec<_>>()).to_string(),
                search.fts_match,
                MESSAGE_CANDIDATE_LIMIT - 1,
                MESSAGE_SCAN_LIMIT,
                search.substrings.to_string(),
                search.short_spellings.to_string(),
                search.hit_limit,
            ],
            |row| {
                Ok(SearchRow {
                    message_id: row.get("messageId")?,
                    thread_id: row.get("threadId")?,
                    project_id: row.get("projectId")?,
                    source: row.get("source")?,
                    text: row.get("text")?,
                    message_created_at: row.get("messageCreatedAt")?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(statement);

    struct Hit {
        row: SearchRow,
        text: U16,
        quality: f64,
        offset: usize,
    }
    let newer = |left: &Hit, right: &Hit| {
        js::locale_compare(
            right.row.message_created_at.as_deref().unwrap_or(""),
            left.row.message_created_at.as_deref().unwrap_or(""),
        )
    };
    let compare_hits = |left: &Hit, right: &Hit| {
        js::chain([
            right.quality - left.quality,
            f64::from(u8::from(left.row.source != "user"))
                - f64::from(u8::from(right.row.source != "user")),
            newer(left, right),
        ])
    };
    let mut order: Vec<String> = Vec::new();
    let mut best: HashMap<String, Hit> = HashMap::new();
    let mut hit_counts: HashMap<String, usize> = HashMap::new();
    let matcher = MessageMatcher::new(input.query);
    for row in rows {
        let plain = js::string(&text::plain_search_text(&row.text));
        let text = u16s(&text::without_webhook_url_token(&plain));
        let Some(found) = matcher.grade(&text) else {
            continue;
        };
        let hit = Hit {
            row,
            text,
            quality: found.quality,
            offset: found.offset,
        };
        let thread_id = hit.row.thread_id.clone();
        let current = best.get(&thread_id);
        match current {
            None => {
                hit_counts.insert(thread_id.clone(), 1);
            }
            Some(current) if hit.quality > current.quality => {
                hit_counts.insert(thread_id.clone(), 1);
            }
            Some(current) if hit.quality == current.quality => {
                let count = hit_counts.get(&thread_id).copied().unwrap_or(1);
                hit_counts.insert(thread_id.clone(), count + 1);
            }
            Some(_) => {}
        }
        let replace = current.is_none_or(|current| compare_hits(&hit, current).is_lt());
        if replace {
            if !best.contains_key(&thread_id) {
                order.push(thread_id.clone());
            }
            best.insert(thread_id, hit);
        }
    }
    let hit_count = |thread_id: &str| hit_counts.get(thread_id).copied().unwrap_or(1);
    let mut subjects: HashMap<String, Subject> = HashMap::new();
    if !best.is_empty() {
        let ids = Value::from(order.clone()).to_string();
        let mut statement = connection.prepare(&format!(
            "SELECT
        threads.thread_id AS \"threadId\",
        json_extract(threads.payload_json, '$.opens') AS opens,
        json_extract(threads.payload_json, '$.createdAt') AS \"createdAt\",
        {LATEST_USER_MESSAGE_AT} AS \"latestUserMessageAt\",
        {HAS_ANY_USER_ROLE_MESSAGE} AS \"hasAnyUserRoleMessage\",
        json_extract(threads.payload_json, '$.createdBy') AS \"createdBy\",
        json_extract(threads.payload_json, '$.settledOverride') AS \"settledOverride\",
        json_extract(threads.payload_json, '$.pinnedAt') AS \"pinnedAt\"
      FROM orchestration_v2_projection_threads AS threads
      WHERE threads.thread_id IN (SELECT value FROM json_each(?1))"
        ))?;
        let rows = statement.query_map([ids], |row| {
            let thread_id: String = row.get("threadId")?;
            let opens: Option<String> = row.get("opens")?;
            let created_at: String = row.get("createdAt")?;
            let latest: Option<String> = row.get("latestUserMessageAt")?;
            let has_any: i64 = row.get("hasAnyUserRoleMessage")?;
            let created_by: Option<String> = row.get("createdBy")?;
            let settled: Option<String> = row.get("settledOverride")?;
            let pinned: Option<String> = row.get("pinnedAt")?;
            let opens = decode_opens_text(opens.as_deref());
            Ok((
                thread_id,
                Subject {
                    title: String::new(),
                    activity_at: Some(js::date_parse(latest.as_deref().unwrap_or(&created_at))),
                    untouched_automated: is_untouched_automated(
                        created_by.as_deref(),
                        latest.as_deref(),
                        has_any,
                        opens.as_ref(),
                    ),
                    opens,
                    settled: settled.as_deref() == Some("settled"),
                    pinned: pinned.is_some(),
                    ..Subject::default()
                },
            ))
        })?;
        for row in rows {
            let (id, subject) = row?;
            subjects.insert(id, subject);
        }
    }
    let hits: Vec<&Hit> = order.iter().filter_map(|id| best.get(id)).collect();
    let ranked_input: Vec<RankedMessage> = hits
        .iter()
        .map(|hit| RankedMessage {
            source_is_user: hit.row.source == "user",
            quality: hit.quality,
            hits: hit_count(&hit.row.thread_id),
            message_created_at: hit.row.message_created_at.clone(),
        })
        .collect();
    let ranked = palette::rank_message_matches(
        &ranked_input,
        |index| subjects.get(&hits[index].row.thread_id).cloned(),
        &fold_search_query(input.query),
        now,
        input.picks,
    );
    Ok(ranked
        .into_iter()
        .take(input.limit)
        .map(|index| {
            let hit = hits[index];
            MessageHit {
                hits: hit_count(&hit.row.thread_id),
                thread_id: hit.row.thread_id.clone(),
                message_id: hit.row.message_id.clone(),
                project_id: hit.row.project_id.clone(),
                source: hit.row.source.clone(),
                snippet: text::build_search_snippet(&hit.text, hit.offset),
                message_created_at: hit.row.message_created_at.clone(),
                quality: hit.quality,
            }
        })
        .collect())
}

/// `${number}` as JS prints a pull request number.
fn number_text(value: &Value) -> String {
    match value.as_i64() {
        Some(number) => number.to_string(),
        None => value.to_string(),
    }
}

fn url_host(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_owned(),
    })
}

/// `threadSearchPullRequests`.
pub fn thread_search_pull_requests(thread: &Value) -> Vec<SubjectPullRequest> {
    let entry = |link: &Value, title: Option<String>| SubjectPullRequest {
        number: number_text(&link["number"]),
        title,
        references: vec![
            format!(
                "{}#{}",
                link["repository"].as_str().unwrap_or_default(),
                number_text(&link["number"])
            ),
            link["url"].as_str().unwrap_or_default().to_owned(),
        ],
    };
    let branch_pull_request = thread.get("branchPullRequest").filter(|v| v.is_object());
    let branch: Vec<SubjectPullRequest> = branch_pull_request
        .map(|link| entry(link, None))
        .into_iter()
        .collect();
    let pull_requests = thread
        .get("pullRequests")
        .and_then(Value::as_array)
        .filter(|links| !links.is_empty());
    if let Some(links) = pull_requests {
        let updated_at = |link: &Value| {
            let value = link["snapshot"]["updatedAt"]
                .as_str()
                .or(link["linkedAt"].as_str())
                .unwrap_or_default();
            let ms = js::date_parse(value);
            if ms.is_nan() { 0.0 } else { ms }
        };
        let mut newest_first: Vec<(usize, &Value, f64)> = links
            .iter()
            .filter(|link| link["source"] != "stack-dismissed")
            .enumerate()
            .map(|(index, link)| (index, link, updated_at(link)))
            .collect();
        newest_first
            .sort_by(|left, right| js::chain([right.2 - left.2, left.0 as f64 - right.0 as f64]));
        let branch_host = branch_pull_request.and_then(|link| url_host(link["url"].as_str()?));
        let branch_link = match (branch_pull_request, branch_host) {
            (Some(branch_link), Some(host)) => links.iter().position(|link| {
                link["number"] == branch_link["number"]
                    && link["repository"]
                        .as_str()
                        .unwrap_or_default()
                        .to_lowercase()
                        == branch_link["repository"]
                            .as_str()
                            .unwrap_or_default()
                            .to_lowercase()
                    && link["url"].as_str().and_then(url_host).as_deref() == Some(host.as_str())
            }),
            _ => None,
        };
        let mut out = if branch_link.is_some() {
            Vec::new()
        } else {
            branch
        };
        for (rank, (_, link, _)) in newest_first.iter().enumerate() {
            let title = if rank < 3 {
                link["snapshot"]["title"].as_str().map(str::to_owned)
            } else {
                None
            };
            let mut result = entry(link, title);
            if let (Some(branch_pull_request), Some(position)) = (branch_pull_request, branch_link)
                && std::ptr::eq(*link, &links[position])
                && link["url"] != branch_pull_request["url"]
            {
                result.references.push(
                    branch_pull_request["url"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                );
            }
            out.push(result);
        }
        return out;
    }
    match thread.get("linkedPullRequest").filter(|v| v.is_object()) {
        Some(linked) => {
            let mut out = branch;
            out.push(entry(linked, None));
            out
        }
        None => branch,
    }
}

fn issues_of(thread: &Value) -> Vec<SubjectIssue> {
    thread
        .get("issues")
        .and_then(Value::as_array)
        .map(|issues| {
            issues
                .iter()
                .map(|issue| SubjectIssue {
                    display_key: issue["displayKey"].as_str().unwrap_or_default().to_owned(),
                    scope: issue["scope"].as_str().unwrap_or_default().to_owned(),
                    url: issue["url"].as_str().unwrap_or_default().to_owned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

struct LatestUser {
    latest: Option<String>,
    has_any: i64,
}

fn latest_user_messages(
    connection: &Connection,
    ids: &[String],
) -> rusqlite::Result<HashMap<String, LatestUser>> {
    let mut statement = connection.prepare(&format!(
        "SELECT
        threads.thread_id AS \"threadId\",
        {LATEST_USER_MESSAGE_AT} AS \"latestUserMessageAt\",
        {HAS_ANY_USER_ROLE_MESSAGE} AS \"hasAnyUserRoleMessage\"
      FROM orchestration_v2_projection_threads AS threads
      WHERE threads.thread_id IN (SELECT value FROM json_each(?1))"
    ))?;
    let rows = statement.query_map([Value::from(ids.to_vec()).to_string()], |row| {
        Ok((
            row.get::<_, String>(0)?,
            LatestUser {
                latest: row.get(1)?,
                has_any: row.get(2)?,
            },
        ))
    })?;
    rows.collect()
}

/// A title candidate: the subject the palette scores, built for given latest-user rows.
struct Candidate {
    id: String,
    project_id: String,
    title: String,
    base: Subject,
    created_at: String,
    created_by: Option<String>,
}

impl Candidate {
    fn subject(&self, latest: Option<&LatestUser>) -> Subject {
        let latest_at = latest.and_then(|latest| latest.latest.clone());
        let has_any = latest.map_or(0, |latest| latest.has_any);
        let mut subject = self.base.clone();
        subject.activity_at = Some(js::date_parse(
            latest_at.as_deref().unwrap_or(&self.created_at),
        ));
        subject.untouched_automated = is_untouched_automated(
            self.created_by.as_deref(),
            latest_at.as_deref(),
            has_any,
            subject.opens.as_ref(),
        );
        subject
    }
}

/// `rankTitles`.
fn rank_titles(
    connection: &Connection,
    candidates: &[Candidate],
    normalized: &str,
    now: f64,
    picks: bool,
) -> rusqlite::Result<Vec<usize>> {
    let indexes: Vec<usize> = (0..candidates.len()).collect();
    let matched = palette::rank_search_items(&indexes, |index, typos| {
        palette::score_thread_search(
            normalized,
            &candidates[*index].subject(None),
            now,
            typos,
            picks,
        )
    });
    if matched.len() <= 1 {
        return Ok(matched.into_iter().map(|(index, _)| index).collect());
    }
    let ids: Vec<String> = matched
        .iter()
        .map(|(index, _)| candidates[*index].id.clone())
        .collect();
    let latest = latest_user_messages(connection, &ids)?;
    let items: Vec<usize> = matched.into_iter().map(|(index, _)| index).collect();
    Ok(palette::rank_search_items(&items, |index, typos| {
        let candidate = &candidates[*index];
        palette::score_thread_search(
            normalized,
            &candidate.subject(latest.get(&candidate.id)),
            now,
            typos,
            picks,
        )
    })
    .into_iter()
    .map(|(index, _)| index)
    .collect())
}

/// `ThreadSearch.searchThreads`: titles first, a fifth of the slots kept for messages.
pub fn search_threads(
    connection: &Connection,
    query: &str,
    limit: usize,
    project_id: Option<&str>,
) -> rusqlite::Result<Vec<Value>> {
    let normalized = fold_search_query(query);
    let now = now_ms();
    let mut statement = connection.prepare(&format!(
        "SELECT
        threads.payload_json AS thread,
        projects.title AS \"projectTitle\"
      FROM orchestration_v2_projection_threads AS threads
      INNER JOIN projection_projects AS projects
        ON projects.project_id = threads.project_id
      WHERE {}
        AND projects.deleted_at IS NULL
        AND (?1 IS NULL OR threads.project_id = ?1)",
        searchable_thread_condition("threads")
    ))?;
    let candidates: Vec<Candidate> = statement
        .query_map([project_id], |row| {
            let thread: String = row.get(0)?;
            let project_title: String = row.get(1)?;
            Ok((thread, project_title))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(|(thread, project_title)| {
            let thread: Value = serde_json::from_str(&thread).unwrap_or(Value::Null);
            let opens = decode_opens(&thread["opens"]);
            Candidate {
                id: thread["id"].as_str().unwrap_or_default().to_owned(),
                project_id: thread["projectId"].as_str().unwrap_or_default().to_owned(),
                title: thread["title"].as_str().unwrap_or_default().to_owned(),
                created_at: thread["createdAt"].as_str().unwrap_or_default().to_owned(),
                created_by: opt_text(&thread["createdBy"]).map(str::to_owned),
                base: Subject {
                    id: thread["id"].as_str().map(str::to_owned),
                    title: thread["title"].as_str().unwrap_or_default().to_owned(),
                    branch: opt_text(&thread["branch"]).map(str::to_owned),
                    project_title: Some(project_title),
                    environment_label: None,
                    pull_requests: thread_search_pull_requests(&thread),
                    issues: issues_of(&thread),
                    activity_at: None,
                    opens,
                    untouched_automated: false,
                    settled: thread["settledOverride"] == "settled",
                    pinned: !thread["pinnedAt"].is_null(),
                },
            }
        })
        .collect();
    drop(statement);
    let title_by_id: HashMap<&str, &str> = candidates
        .iter()
        .map(|candidate| (candidate.id.as_str(), candidate.title.as_str()))
        .collect();
    let ranked = rank_titles(connection, &candidates, &normalized, now, false)?;
    let title_hits: Vec<Value> = ranked
        .iter()
        .take(limit)
        .map(|index| {
            let candidate = &candidates[*index];
            json!({
                "threadId": candidate.id,
                "projectId": candidate.project_id,
                "title": candidate.title,
                "source": "title",
            })
        })
        .collect();
    let shown: HashSet<String> = ranked
        .iter()
        .map(|index| candidates[*index].id.clone())
        .collect();
    let matches = search_messages(
        connection,
        &MessageQuery {
            query,
            limit: 50,
            project_ids: project_id.map(|id| vec![id.to_owned()]),
            excluded: shown,
            picks: false,
        },
        now,
    )?;
    let message_hits: Vec<Value> = matches
        .into_iter()
        .filter_map(|found| {
            let title = title_by_id.get(found.thread_id.as_str())?;
            Some(json!({
                "threadId": found.thread_id,
                "projectId": found.project_id,
                "title": title,
                "source": found.source,
                "snippet": found.snippet,
                "messageCreatedAt": found.message_created_at,
            }))
        })
        .collect();
    let message_slots = message_hits.len().min(limit / 5);
    let mut out: Vec<Value> = title_hits.into_iter().take(limit - message_slots).collect();
    out.extend(message_hits);
    out.truncate(limit);
    Ok(out)
}

/// `ThreadSearch.searchOlderSettled`.
pub fn search_older_settled(
    connection: &Connection,
    query: &str,
    before: &str,
    project_ids: Option<&[String]>,
    environment_label: Option<&str>,
    message_thread_ids: &[String],
) -> rusqlite::Result<Vec<String>> {
    let normalized = fold_search_query(query);
    let now = now_ms();
    let project_ids_json = project_ids.map(|ids| Value::from(ids.to_vec()).to_string());
    let mut statement = connection.prepare(&format!(
        "SELECT
        threads.thread_id AS id,
        json_extract(threads.payload_json, '$.title') AS title,
        json_extract(threads.payload_json, '$.branch') AS branch,
        json_extract(threads.payload_json, '$.pullRequests') AS \"pullRequests\",
        json_extract(threads.payload_json, '$.linkedPullRequest') AS \"linkedPullRequest\",
        json_extract(threads.payload_json, '$.branchPullRequest') AS \"branchPullRequest\",
        json_extract(threads.payload_json, '$.issues') AS issues,
        json_extract(threads.payload_json, '$.opens') AS opens,
        json_extract(threads.payload_json, '$.createdAt') AS \"createdAt\",
        json_extract(threads.payload_json, '$.createdBy') AS \"createdBy\",
        json_extract(threads.payload_json, '$.pinnedAt') AS \"pinnedAt\",
        projects.title AS \"projectTitle\"
      FROM orchestration_v2_projection_threads AS threads
      INNER JOIN projection_projects AS projects
        ON projects.project_id = threads.project_id
      WHERE {}
        AND projects.deleted_at IS NULL
        AND json_extract(threads.payload_json, '$.settledOverride') = 'settled'
        AND json_extract(threads.payload_json, '$.settledAt') < ?1
        AND (?2 IS NULL
          OR threads.project_id IN (SELECT value FROM json_each(?2)))",
        searchable_thread_condition("threads")
    ))?;
    let parse = |text: Option<String>| -> Value {
        text.and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(Value::Null)
    };
    let candidates: Vec<Candidate> = statement
        .query_map(params![before, project_ids_json], |row| {
            let id: String = row.get("id")?;
            let title: String = row.get("title")?;
            let branch: Option<String> = row.get("branch")?;
            let pull_requests: Option<String> = row.get("pullRequests")?;
            let linked: Option<String> = row.get("linkedPullRequest")?;
            let branch_pr: Option<String> = row.get("branchPullRequest")?;
            let issues: Option<String> = row.get("issues")?;
            let opens: Option<String> = row.get("opens")?;
            let created_at: String = row.get("createdAt")?;
            let created_by: Option<String> = row.get("createdBy")?;
            let pinned_at: Option<String> = row.get("pinnedAt")?;
            let project_title: String = row.get("projectTitle")?;
            Ok((
                id,
                title,
                branch,
                pull_requests,
                linked,
                branch_pr,
                issues,
                opens,
                created_at,
                created_by,
                pinned_at,
                project_title,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(
            |(
                id,
                title,
                branch,
                pull_requests,
                linked,
                branch_pr,
                issues,
                opens,
                created_at,
                created_by,
                pinned_at,
                project_title,
            )| {
                let mut links = Map::new();
                let pull_requests = parse(pull_requests);
                if !pull_requests.is_null() {
                    links.insert("pullRequests".into(), pull_requests);
                }
                links.insert("linkedPullRequest".into(), parse(linked));
                links.insert("branchPullRequest".into(), parse(branch_pr));
                links.insert("issues".into(), parse(issues));
                let links = Value::Object(links);
                Candidate {
                    project_id: String::new(),
                    created_at,
                    created_by,
                    base: Subject {
                        id: Some(id.clone()),
                        title: title.clone(),
                        branch,
                        project_title: Some(project_title),
                        environment_label: environment_label.map(str::to_owned),
                        pull_requests: thread_search_pull_requests(&links),
                        issues: issues_of(&links),
                        activity_at: None,
                        opens: decode_opens_text(opens.as_deref()),
                        untouched_automated: false,
                        settled: true,
                        pinned: pinned_at.is_some(),
                    },
                    id,
                    title,
                }
            },
        )
        .collect();
    drop(statement);
    let ranked = rank_titles(connection, &candidates, &normalized, now, true)?;
    let title_ids: Vec<String> = ranked
        .iter()
        .take(OLDER_SETTLED_TITLE_ROWS)
        .map(|index| candidates[*index].id.clone())
        .collect();
    let mut seen: HashSet<&str> = title_ids.iter().map(String::as_str).collect();
    let mut message_candidates: Vec<String> = Vec::new();
    for id in message_thread_ids {
        if seen.insert(id.as_str()) {
            message_candidates.push(id.clone());
        }
    }
    let older: HashSet<String> = if message_candidates.is_empty() {
        HashSet::new()
    } else {
        let mut statement = connection.prepare(&format!(
            "SELECT threads.thread_id AS id
      FROM orchestration_v2_projection_threads AS threads
      WHERE threads.thread_id IN (SELECT value FROM json_each(?1))
        AND {}
        AND json_extract(threads.payload_json, '$.settledOverride') = 'settled'
        AND json_extract(threads.payload_json, '$.settledAt') < ?2
        AND (?3 IS NULL
          OR threads.project_id IN (SELECT value FROM json_each(?3)))",
            searchable_thread_condition("threads")
        ))?;
        statement
            .query_map(
                params![
                    Value::from(message_candidates.clone()).to_string(),
                    before,
                    project_ids_json
                ],
                |row| row.get::<_, String>(0),
            )?
            .collect::<rusqlite::Result<HashSet<_>>>()?
    };
    let mut out = title_ids;
    out.extend(
        message_candidates
            .into_iter()
            .filter(|id| older.contains(id)),
    );
    Ok(out)
}

/// `searchMessages` with the request's project scope, for the client RPC.
pub fn search_rpc_messages(
    connection: &Connection,
    query: &str,
    limit: usize,
    project_ids: Option<Vec<String>>,
) -> rusqlite::Result<Vec<MessageHit>> {
    search_messages(
        connection,
        &MessageQuery {
            query,
            limit,
            project_ids,
            excluded: HashSet::new(),
            picks: true,
        },
        now_ms(),
    )
}
