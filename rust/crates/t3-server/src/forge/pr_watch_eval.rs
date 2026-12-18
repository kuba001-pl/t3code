//! T3's `pullRequestWatch.ts`: what a pull request watch tells its thread after a read
//! (`evaluatePullRequestWatch`), and the wake texts (`pullRequestWatchMessage`,
//! `pullRequestWatchEndMessage`, `combinePullRequestWatchWakes`).

use std::collections::HashSet;
use std::sync::OnceLock;

use serde_json::{Map, Value, json};

/// `PULL_REQUEST_WATCH_WAKE_LIMIT`: consecutive comment-only wakes before the watch stops.
pub const WAKE_LIMIT: i64 = 10;
/// `PULL_REQUEST_WATCH_NO_CHECKS_MS`.
pub const NO_CHECKS_MS: i64 = 15 * 60_000;
const LISTED_ITEMS: usize = 10;
const SNIPPET_LENGTH: usize = 200;

#[derive(Debug, Clone)]
pub enum Change {
    ChecksFailed(Vec<Value>),
    ChecksPassed { count: usize, required: bool },
    ChecksFinished { passed: usize, failing: Vec<Value> },
    ChecksAwaitingApproval(Vec<Value>),
    Remarks(Vec<Value>),
    NoChecks { minutes: i64 },
    Conflicting,
    NeedsRebase,
    MergeQueueRemoved { reason: Option<String> },
}

impl Change {
    fn summary(&self) -> &'static str {
        match self {
            Change::ChecksFailed(_) => "checks failed",
            Change::ChecksPassed { .. } => "checks passed",
            Change::ChecksFinished { .. } => "checks finished",
            Change::ChecksAwaitingApproval(_) => "checks await approval",
            Change::Remarks(_) => "new comments",
            Change::NoChecks { .. } => "no checks reported",
            Change::Conflicting => "merge conflict",
            Change::NeedsRebase => "rebase required",
            Change::MergeQueueRemoved { .. } => "removed from merge queue",
        }
    }

    fn is_remarks(&self) -> bool {
        matches!(self, Change::Remarks(_))
    }
}

pub struct Report {
    pub changes: Vec<Change>,
    pub next: Value,
    pub exhausted: bool,
}

/// A wake: the message text and its notification.
#[derive(Debug, Clone)]
pub struct Wake {
    pub text: String,
    pub notification: Value,
}

fn names(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// `undefined` and `null` both read as absent (`??`).
fn defined(watch: &Value, key: &str) -> Option<Value> {
    watch.get(key).filter(|v| !v.is_null()).cloned()
}

fn status(check: &Value) -> &str {
    check["status"].as_str().unwrap_or_default()
}

fn name(check: &Value) -> String {
    check["name"].as_str().unwrap_or_default().to_owned()
}

fn is_failed(check: &Value) -> bool {
    matches!(status(check), "failure" | "cancelled")
}

fn workflow_run_of(url: Option<&str>) -> Option<String> {
    static RUN: OnceLock<regex::Regex> = OnceLock::new();
    let run = RUN.get_or_init(|| regex::Regex::new(r"^.*/actions/runs/\d+").expect("run"));
    // `.*` stops at a line break in JavaScript too.
    let url = url?;
    let line = url.split('\n').next().unwrap_or_default();
    run.find(line).map(|m| m.as_str().to_owned())
}

fn approval_key(check: &Value) -> String {
    workflow_run_of(check["url"].as_str()).unwrap_or_else(|| name(check))
}

fn utf16_prefix(text: &str, units: usize) -> String {
    let encoded: Vec<u16> = text.encode_utf16().take(units).collect();
    String::from_utf16_lossy(&encoded)
}

fn is_review_acknowledgement(remark: &Value) -> bool {
    static ACK: OnceLock<regex::Regex> = OnceLock::new();
    let ack = ACK.get_or_init(|| {
        regex::Regex::new(
            r"<!-- This is an auto-generated reply by CodeRabbit -->[\s\S]*?<summary>[^\p{L}<]*Actions? performed</summary>\s*(?:<dl>\s*<dd>\s*<br>\s*)?(?:Full review|Review) triggered\.",
        )
        .expect("ack")
    });
    let login = remark["author"]["login"].as_str().unwrap_or_default();
    let login = login.to_lowercase();
    let login = login.strip_suffix("[bot]").unwrap_or(&login);
    login == "coderabbitai"
        && ack.is_match(&utf16_prefix(
            remark["body"].as_str().unwrap_or_default(),
            1_000,
        ))
}

fn parse_ms(value: Option<&str>) -> f64 {
    value
        .and_then(crate::time::parse_iso)
        .map_or(f64::NAN, |ms| ms as f64)
}

fn active_at(remark: &Value) -> &str {
    remark["editedAt"]
        .as_str()
        .or_else(|| remark["createdAt"].as_str())
        .unwrap_or_default()
}

fn unique(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|item| seen.insert(item.clone()))
        .collect()
}

/// `evaluatePullRequestWatch`.
#[allow(clippy::too_many_lines, clippy::cognitive_complexity)]
pub fn evaluate(watch: &Value, detail: &Value, remarks: Option<&[Value]>, now: i64) -> Report {
    let mut changes = Vec::new();
    let watch_head = defined(watch, "headSha");
    let head_sha = defined(detail, "headSha").or_else(|| watch_head.clone());
    let head_moved = watch_head.is_some() && head_sha != watch_head;
    let awaiting_baseline = defined(watch, "awaitingBaseline");
    let checks_baseline = awaiting_baseline.is_some() && !head_moved;
    let watch_pending = watch.get("checksPending").and_then(Value::as_bool);
    let watch_pending_true = watch_pending == Some(true);

    let mut failed_checks = if head_moved {
        Vec::new()
    } else {
        names(watch.get("failedChecks"))
    };
    let mut passed = !head_moved && watch["passed"] == json!(true);
    let mut passed_checks = if head_moved {
        Vec::new()
    } else {
        names(watch.get("passedChecks"))
    };
    let mut owed_checks = if head_moved {
        Vec::new()
    } else {
        names(watch.get("owedChecks"))
    };
    let owed_before = owed_checks.clone();
    let mut awaiting_approval = if head_moved {
        Vec::new()
    } else {
        names(watch.get("awaitingApproval"))
    };
    let mut approval_announced = !head_moved && watch["approvalAnnounced"] == json!(true);
    let mut checks_pending = if head_moved {
        false
    } else {
        watch_pending.unwrap_or_else(|| defined(watch, "checksAwaitedSince").is_some())
    };
    let all_checks: Vec<Value> = detail["checks"].as_array().cloned().unwrap_or_default();
    let unread = all_checks.iter().any(|c| c["placeholder"] == json!(true));
    let checks: Vec<Value> = all_checks
        .into_iter()
        .filter(|c| c["placeholder"] != json!(true))
        .collect();
    let failed: Vec<Value> = checks.iter().filter(|c| is_failed(c)).cloned().collect();
    let awaiting: Vec<Value> = checks
        .iter()
        .filter(|c| status(c) == "action-required")
        .cloned()
        .collect();
    let failed_before = failed_checks.clone();
    let newly_failed: Vec<Value> = failed
        .iter()
        .filter(|c| !failed_before.contains(&name(c)))
        .cloned()
        .collect();
    let mut told_failed = false;
    if !checks.is_empty() {
        checks_pending = checks.iter().any(|c| status(c) == "pending")
            || (checks_baseline && unread && watch_pending_true);
        told_failed = !newly_failed.is_empty() && (!checks_baseline || watch_pending_true);
        if told_failed {
            changes.push(Change::ChecksFailed(newly_failed.clone()));
        }
        if !approval_announced && !awaiting.is_empty() {
            if !checks_baseline {
                changes.push(Change::ChecksAwaitingApproval(awaiting.clone()));
            }
            approval_announced = true;
        }
        failed_checks = failed.iter().map(name).collect();

        let awaiting_now = unique(awaiting.iter().map(approval_key));
        let name_unfinished = |key: &str| {
            let matching: Vec<&Value> = checks.iter().filter(|c| name(c) == key).collect();
            matching.is_empty()
                || matching
                    .iter()
                    .any(|c| matches!(status(c), "pending" | "action-required"))
        };
        let jobs_pending = checks.iter().any(|c| {
            status(c) == "pending"
                && (c["url"].is_null() || workflow_run_of(c["url"].as_str()).is_some())
        });
        let finished: HashSet<Option<String>> = if jobs_pending {
            HashSet::new()
        } else {
            checks
                .iter()
                .filter(|c| !matches!(status(c), "action-required" | "pending"))
                .map(|c| workflow_run_of(c["url"].as_str()))
                .collect()
        };
        let mut next_awaiting = awaiting_now.clone();
        for key in &awaiting_approval {
            if awaiting_now.contains(key) {
                continue;
            }
            let keep = if workflow_run_of(Some(key)).as_deref() == Some(key.as_str()) {
                !finished.contains(&Some(key.clone()))
            } else {
                name_unfinished(key)
            };
            if keep {
                next_awaiting.push(key.clone());
            }
        }
        awaiting_approval = next_awaiting;
    }
    let required: Vec<&Value> = checks
        .iter()
        .filter(|c| c["required"] == json!(true))
        .collect();
    let gate: Vec<&Value> = if required.is_empty() {
        checks.iter().collect()
    } else {
        required.clone()
    };
    let passed_now = awaiting_approval.is_empty()
        && gate
            .iter()
            .all(|c| status(c) != "pending" && !is_failed(c));
    if !checks.is_empty() && !(unread && passed_now) {
        let gate_names: Vec<String> = gate.iter().map(|c| name(c)).collect();
        let told = if passed && passed_checks.is_empty() {
            gate_names.clone()
        } else {
            passed_checks.clone()
        };
        let gate_failed = gate.iter().any(|c| is_failed(c));
        let gate_grew = gate_names.iter().any(|n| !told.contains(n));
        let owed: Vec<String> = if !gate_failed && !told.is_empty() {
            checks
                .iter()
                .filter(|c| c["required"] != json!(true) && owed_checks.contains(&name(c)))
                .map(name)
                .collect()
        } else {
            Vec::new()
        };
        let settled = failed.is_empty()
            && awaiting_approval.is_empty()
            && checks.iter().all(|c| status(c) != "pending");
        owed_checks = owed.clone();
        if passed_now && (told.is_empty() || gate_grew) {
            if !checks_baseline || (watch_pending_true && settled) {
                changes.push(Change::ChecksPassed {
                    count: gate.len(),
                    required: !required.is_empty(),
                });
            }
            owed_checks = if required.is_empty() {
                Vec::new()
            } else {
                checks
                    .iter()
                    .filter(|c| c["required"] != json!(true) && status(c) == "pending")
                    .map(name)
                    .collect()
            };
        } else if settled && !owed.is_empty() {
            changes.push(Change::ChecksPassed {
                count: checks.len(),
                required: false,
            });
            owed_checks = Vec::new();
        } else if gate_failed {
            let rerun = failed_before.iter().any(|n| !failed_checks.contains(n));
            let running = unread
                || !awaiting_approval.is_empty()
                || checks
                    .iter()
                    .any(|c| matches!(status(c), "pending" | "action-required"));
            if running {
                if !owed_before.is_empty() || rerun || !newly_failed.is_empty() {
                    owed_checks = failed_checks.clone();
                }
            } else if !owed_before.is_empty()
                || rerun
                || (told_failed && failed.len() < checks.len())
            {
                changes.push(Change::ChecksFinished {
                    passed: checks.iter().filter(|c| status(c) == "success").count(),
                    failing: failed.clone(),
                });
            }
        }
        passed = passed_now;
        passed_checks = if gate_failed {
            Vec::new()
        } else if !passed_now {
            told
        } else if !required.is_empty() {
            gate_names
        } else {
            unique(told.into_iter().chain(gate_names))
        };
    }

    let awaited_before = if head_moved || awaiting_baseline.as_ref() == Some(&json!("all")) {
        Some(crate::time::format_iso(now))
    } else {
        defined(watch, "checksAwaitedSince").and_then(|v| v.as_str().map(str::to_owned))
    };
    let mut checks_awaited_since = if checks.is_empty() {
        awaited_before
    } else {
        None
    };
    let awaited_ms = checks_awaited_since
        .as_deref()
        .map_or(0.0, |since| now as f64 - parse_ms(Some(since)));
    if !unread && awaited_ms >= NO_CHECKS_MS as f64 {
        if detail["capabilities"]["checksAlwaysReport"] == json!(true) {
            changes.push(Change::NoChecks {
                minutes: (awaited_ms / 60_000.0).round() as i64,
            });
        }
        checks_awaited_since = None;
        checks_pending = false;
    } else if checks_awaited_since.is_some() {
        checks_pending = true;
    }

    let own = detail["viewer"]
        .as_str()
        .or_else(|| detail["author"]["login"].as_str())
        .map(str::to_lowercase);
    let remarks_through = watch["remarksThrough"].as_str().unwrap_or_default();
    let through = parse_ms(Some(remarks_through));
    let remark_ids = names(watch.get("remarkIds"));
    let fresh: Vec<&Value> = remarks
        .unwrap_or_default()
        .iter()
        .filter(|remark| {
            let at = parse_ms(Some(active_at(remark)));
            let id = remark["id"].as_str().unwrap_or_default();
            let author = remark["author"]["login"].as_str().map(str::to_lowercase);
            (at > through || (at == through && !remark_ids.iter().any(|known| known == id)))
                && author != own
        })
        .collect();
    let actionable: Vec<Value> = fresh
        .iter()
        .filter(|r| !is_review_acknowledgement(r))
        .map(|r| (*r).clone())
        .collect();
    if !actionable.is_empty() {
        changes.push(Change::Remarks(actionable));
    }
    let latest = fresh
        .iter()
        .map(|r| parse_ms(Some(active_at(r))))
        .fold(through, js_max);
    let at_latest: Vec<&&Value> = fresh
        .iter()
        .filter(|r| parse_ms(Some(active_at(r))) == latest)
        .collect();
    let same_latest = latest == through;
    let next_remarks_through = if same_latest {
        watch["remarksThrough"].clone()
    } else {
        json!(active_at(at_latest[0]))
    };
    let mut next_remark_ids: Vec<Value> = if same_latest {
        watch["remarkIds"].as_array().cloned().unwrap_or_default()
    } else {
        Vec::new()
    };
    next_remark_ids.extend(at_latest.iter().map(|r| r["id"].clone()));

    let mergeability = detail["mergeability"].as_str();
    let told_conflict = !head_moved && watch["conflicting"] == json!(true);
    let baseline_all = awaiting_baseline.as_ref() == Some(&json!("all"));
    if !baseline_all && mergeability == Some("conflicting") && !told_conflict {
        changes.push(Change::Conflicting);
    }
    let told_rebase = !head_moved && watch["rebaseRequired"] == json!(true);
    if !baseline_all && detail["rebaseRequired"] == json!(true) && !told_rebase {
        changes.push(Change::NeedsRebase);
    }
    let rebase_required =
        defined(detail, "rebaseRequired").or_else(|| defined(watch, "rebaseRequired"));
    let conflicting = if mergeability == Some("unknown") {
        told_conflict
    } else {
        mergeability == Some("conflicting")
    };

    let removal = defined(detail, "mergeQueueRemoval");
    let watch_removal = watch.get("mergeQueueRemovalId");
    if let Some(removal) = &removal
        && removal["reason"] != json!("merged")
        && Some(&removal["id"]) != watch_removal
        && (watch_removal.is_some()
            || parse_ms(removal["removedAt"].as_str())
                >= (parse_ms(watch["startedAt"].as_str()) / 1000.0).floor() * 1000.0)
    {
        changes.push(Change::MergeQueueRemoved {
            reason: removal["reason"].as_str().map(str::to_owned),
        });
    }
    let merge_queue_removal_id = removal
        .as_ref()
        .map(|r| r["id"].clone())
        .filter(|id| !id.is_null())
        .or_else(|| watch_removal.filter(|v| !v.is_null()).cloned())
        .unwrap_or(Value::Null);

    let comments_only = !changes.is_empty() && changes.iter().all(Change::is_remarks);
    let progress = head_moved || (!changes.is_empty() && !comments_only);
    let wakes = if progress {
        0
    } else {
        watch["wakes"].as_i64().unwrap_or(0)
    } + i64::from(comments_only);

    let mut next = Map::new();
    next.insert("startedAt".into(), watch["startedAt"].clone());
    next.insert("headSha".into(), head_sha.unwrap_or(Value::Null));
    next.insert("failedChecks".into(), json!(failed_checks));
    next.insert("passed".into(), json!(passed));
    next.insert("passedChecks".into(), json!(passed_checks));
    next.insert("owedChecks".into(), json!(owed_checks));
    next.insert("awaitingApproval".into(), json!(awaiting_approval));
    next.insert("approvalAnnounced".into(), json!(approval_announced));
    next.insert("remarksThrough".into(), next_remarks_through);
    next.insert("remarkIds".into(), Value::Array(next_remark_ids));
    next.insert("conflicting".into(), json!(conflicting));
    if let Some(rebase) = rebase_required {
        next.insert("rebaseRequired".into(), rebase);
    }
    next.insert("mergeQueueRemovalId".into(), merge_queue_removal_id);
    next.insert("wakes".into(), json!(wakes));
    if checks_baseline && (unread || (detail.get("headSha").is_none() && checks.is_empty())) {
        next.insert("awaitingBaseline".into(), json!("checks"));
    }
    next.insert(
        "checksAwaitedSince".into(),
        checks_awaited_since.map_or(Value::Null, Value::String),
    );
    next.insert("checksPending".into(), json!(checks_pending));
    if let Some(until) = watch.get("until") {
        next.insert("until".into(), until.clone());
    }
    Report {
        exhausted: comments_only && wakes >= WAKE_LIMIT,
        changes,
        next: Value::Object(next),
    }
}

/// `Math.max`: NaN wins.
fn js_max(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}

const TAG_NAMES: &str = "a|abbr|b|blockquote|br|caption|cite|code|dd|del|details|div|dl|dt|em|h[1-6]|hr|i|img|ins|kbd|li|mark|ol|p|picture|pre|q|s|samp|small|source|span|strike|strong|sub|summary|sup|table|tbody|td|tfoot|th|thead|tr|tt|ul|var";

fn prose_markup() -> &'static fancy_regex::Regex {
    static RE: OnceLock<fancy_regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        fancy_regex::Regex::new(&format!(
            "(?<!`)(?<ticks>`+)(?!`)(?:(?!\\n[ \\t\\r]*\\n)[\\s\\S])*?(?<!`)\\k<ticks>(?!`)|<(?<closing>/?)(?<name>{TAG_NAMES})(?=[\\s/>])(?:[^<>\"']|\"[^\"]*\"|'[^']*')*>"
        ))
        .expect("prose markup")
    })
}

fn is_ascii_word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// `withoutTags`.
fn without_tags(prose: &str) -> String {
    let mut kept: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    let mut text = String::new();
    let mut from = 0;
    for found in prose_markup().captures_iter(prose) {
        let Ok(found) = found else { break };
        let Some(name) = found.name("name") else {
            continue;
        };
        let whole = found.get(0).expect("match");
        let name = name.as_str().to_owned();
        let held = kept.get(&name).copied().unwrap_or(0);
        if found.name("closing").is_some_and(|c| c.as_str() == "/") {
            if held > 0 {
                kept.insert(name, held - 1);
                continue;
            }
        } else if prose[..whole.start()]
            .chars()
            .next_back()
            .is_some_and(is_ascii_word)
        {
            kept.insert(name, held + 1);
            continue;
        }
        text.push_str(&prose[from..whole.start()]);
        text.push(' ');
        from = whole.end();
    }
    text.push_str(&prose[from..]);
    text
}

/// `withoutMarkup`: HTML tags dropped from Markdown prose; code blocks pass through.
fn without_markup(body: &str) -> String {
    static CLOSER: OnceLock<regex::Regex> = OnceLock::new();
    static OPENER: OnceLock<regex::Regex> = OnceLock::new();
    static INDENTED: OnceLock<regex::Regex> = OnceLock::new();
    let closer_re =
        CLOSER.get_or_init(|| regex::Regex::new(r"^ {0,3}(`{3,}|~{3,})[ \t]*\r?$").expect("closer"));
    let opener_re =
        OPENER.get_or_init(|| regex::Regex::new(r"^ {0,3}(`{3,}|~{3,})([\s\S]*)$").expect("opener"));
    let indented_re =
        INDENTED.get_or_init(|| regex::Regex::new(r"^(?: {4}| {0,3}\t)\s*\S").expect("indented"));
    let mut parts: Vec<String> = Vec::new();
    let mut prose: Vec<&str> = Vec::new();
    let mut fence: Option<String> = None;
    let mut after_text = false;
    let flush = |prose: &mut Vec<&str>, parts: &mut Vec<String>| {
        if !prose.is_empty() {
            parts.push(without_tags(&prose.join("\n")));
        }
        prose.clear();
    };
    for line in body.split('\n') {
        if let Some(open) = &fence {
            if let Some(closer) = closer_re.captures(line).and_then(|c| c.get(1))
                && closer.as_str().chars().next() == open.chars().next()
                && closer.as_str().len() >= open.len()
            {
                fence = None;
            }
            flush(&mut prose, &mut parts);
            parts.push(line.to_owned());
            after_text = false;
            continue;
        }
        let opener = opener_re.captures(line);
        let fenced = opener.as_ref().is_some_and(|o| {
            let ticks = o.get(1).map_or("", |m| m.as_str());
            let rest = o.get(2).map_or("", |m| m.as_str());
            !(ticks.starts_with('`') && rest.contains('`'))
        });
        if fenced {
            fence = opener
                .as_ref()
                .and_then(|o| o.get(1))
                .map(|m| m.as_str().to_owned());
            flush(&mut prose, &mut parts);
            parts.push(line.to_owned());
            after_text = false;
        } else if !after_text && indented_re.is_match(line) {
            flush(&mut prose, &mut parts);
            parts.push(line.to_owned());
            after_text = false;
        } else {
            prose.push(line);
            after_text = !line.trim().is_empty();
        }
    }
    flush(&mut prose, &mut parts);
    parts.join("\n")
}

fn snippet(body: &str) -> String {
    static COMMENT: OnceLock<regex::Regex> = OnceLock::new();
    static SPACE: OnceLock<regex::Regex> = OnceLock::new();
    let comment = COMMENT.get_or_init(|| regex::Regex::new(r"<!--[\s\S]*?-->").expect("comment"));
    let space = SPACE.get_or_init(|| regex::Regex::new(r"\s+").expect("space"));
    let uncommented = comment.replace_all(body, " ");
    let text = without_markup(&uncommented);
    let text = space.replace_all(&text, " ");
    let text = text.trim();
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= SNIPPET_LENGTH {
        return text.to_owned();
    }
    let last = units[SNIPPET_LENGTH - 4];
    let end = if (0xd800..=0xdbff).contains(&last) {
        SNIPPET_LENGTH - 4
    } else {
        SNIPPET_LENGTH - 3
    };
    format!("{}...", String::from_utf16_lossy(&units[..end]))
}

fn listed(items: &[Value], line: impl Fn(&Value) -> String) -> Vec<String> {
    let mut lines: Vec<String> = items.iter().take(LISTED_ITEMS).map(line).collect();
    if items.len() > LISTED_ITEMS {
        lines.push(format!("  - and {} more", items.len() - LISTED_ITEMS));
    }
    lines
}

fn url_suffix(value: &Value) -> String {
    match value["url"].as_str() {
        Some(url) if !url.is_empty() => format!(" {url}"),
        _ => String::new(),
    }
}

fn failed_check_line(check: &Value) -> String {
    let status = status(check);
    format!(
        "  - {}{}{}",
        name(check),
        if status == "failure" {
            String::new()
        } else {
            format!(" ({status})")
        },
        url_suffix(check)
    )
}

fn change_lines(change: &Change, base_branch: &str, commit: &str) -> Vec<String> {
    match change {
        Change::ChecksFailed(failed) => {
            let mut lines = vec![format!("- Checks failed{commit}:")];
            lines.extend(listed(failed, failed_check_line));
            lines
        }
        Change::ChecksFinished { passed, failing } => {
            let mut lines = vec![format!(
                "- Every check has finished{commit}: {passed} passed, {} still failing:",
                failing.len()
            )];
            lines.extend(listed(failing, failed_check_line));
            lines
        }
        Change::ChecksAwaitingApproval(checks) => {
            let mut lines = vec![format!(
                "- Checks are waiting for approval or action from a maintainer{commit}:"
            )];
            lines.extend(listed(checks, |c| {
                format!("  - {}{}", name(c), url_suffix(c))
            }));
            lines
        }
        Change::ChecksPassed { count, required } => vec![format!(
            "- All {count} {}{} passed{commit}.",
            if *required { "required " } else { "" },
            if *count == 1 { "check" } else { "checks" }
        )],
        Change::Remarks(remarks) => {
            let mut lines = vec![format!(
                "- {} new {}:",
                remarks.len(),
                if remarks.len() == 1 {
                    "comment"
                } else {
                    "comments"
                }
            )];
            lines.extend(listed(remarks, |remark| {
                let place = remark["path"]
                    .as_str()
                    .map_or(String::new(), |path| format!(" on {path}"));
                let body = snippet(remark["body"].as_str().unwrap_or_default());
                let said = if body.is_empty() {
                    remark["reviewState"]
                        .as_str()
                        .unwrap_or("reviewed")
                        .to_owned()
                } else {
                    format!("\"{body}\"")
                };
                format!(
                    "  - {}{place}: {said}{}",
                    remark["author"]["login"].as_str().unwrap_or("someone"),
                    url_suffix(remark)
                )
            }));
            lines
        }
        Change::NoChecks { minutes } => vec![format!(
            "- No checks have reported{commit} after {minutes} minutes. None may be configured to run on this change."
        )],
        Change::NeedsRebase => vec![format!(
            "- The branch requires a rebase onto {base_branch}."
        )],
        Change::Conflicting => vec![format!(
            "- The branch now conflicts with {base_branch}."
        )],
        Change::MergeQueueRemoved { reason } => vec![format!(
            "- It was removed from the merge queue without merging{}.",
            reason
                .as_deref()
                .map_or(String::new(), |reason| format!(": {reason}"))
        )],
    }
}

const WATCHING_CLOSING: &str = "Look into each item and act on it as your task requires. This PR stays linked and watched, so do not link, watch, or list it again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request first so the thread returns to their inbox.";
const WATCHING_CLOSING_PLURAL: &str = "Look into each item and act on it as your task requires. Each PR T3 Code still watches stays linked and watched, so do not link, watch, or list them again. End your turn when you are done, and T3 Code wakes you on the next change. When you hand the work back to the user, call unwatch_pull_request for each first so the thread returns to their inbox.";

fn notification(outcome: &str, summary: String) -> Value {
    json!({"source": {"kind": "monitor"}, "outcome": outcome, "summary": summary})
}

/// `combinePullRequestWatchWakes`: one wake for news on several pull requests.
pub fn combine(wakes: &[Wake]) -> Wake {
    if wakes.len() == 1 {
        return wakes[0].clone();
    }
    let closing = format!("\n\n{WATCHING_CLOSING}");
    let watching = wakes.iter().any(|w| w.text.ends_with(&closing));
    let outcomes: Vec<&str> = wakes
        .iter()
        .map(|w| w.notification["outcome"].as_str().unwrap_or_default())
        .collect();
    let mut parts: Vec<String> = wakes
        .iter()
        .map(|w| {
            w.text
                .strip_suffix(&closing)
                .unwrap_or(&w.text)
                .to_owned()
        })
        .collect();
    if watching {
        parts.push(WATCHING_CLOSING_PLURAL.to_owned());
    }
    let outcome = if outcomes.contains(&"failed") {
        "failed"
    } else if outcomes.iter().all(|o| *o == "completed") {
        "completed"
    } else {
        "updated"
    };
    Wake {
        text: parts.join("\n\n"),
        notification: notification(
            outcome,
            wakes
                .iter()
                .map(|w| w.notification["summary"].as_str().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("; "),
        ),
    }
}

/// `pullRequestWatchEndMessage`: the watched pull request merged or closed.
pub fn end_message(number: u64, url: &str, detail: &Value) -> Wake {
    let merged = detail["state"] == json!("merged");
    let how = if merged {
        format!(
            "was merged into {}{}{}",
            detail["baseBranch"].as_str().unwrap_or_default(),
            detail["mergedBy"]["login"]
                .as_str()
                .map_or(String::new(), |login| format!(" by {login}")),
            detail["mergeCommitSha"]
                .as_str()
                .filter(|sha| !sha.is_empty())
                .map_or(String::new(), |sha| format!(
                    " as {}",
                    sha.chars().take(7).collect::<String>()
                ))
        )
    } else {
        "was closed without merging".to_owned()
    };
    let mut text =
        format!("Pull request #{number} ({url}) {how}, so T3 Code stopped watching it.");
    if !merged {
        text.push_str(" If it is reopened, call watch_pull_request to watch it again.");
    }
    Wake {
        text,
        notification: notification(
            if merged { "completed" } else { "updated" },
            format!(
                "#{number}: {}, stopped watching",
                if merged { "merged" } else { "closed" }
            ),
        ),
    }
}

/// `pullRequestWatchMessage`.
pub fn message(
    number: u64,
    url: &str,
    base_branch: &str,
    head_sha: Option<&str>,
    report: &Report,
) -> Wake {
    let commit = head_sha.map_or(String::new(), |sha| {
        format!(" on {}", sha.chars().take(7).collect::<String>())
    });
    let mut lines = vec![format!(
        "Update on pull request #{number} ({url}), which T3 Code is watching for you:"
    )];
    for change in &report.changes {
        lines.extend(change_lines(change, base_branch, &commit));
    }
    lines.push(String::new());
    lines.push(if report.exhausted {
        format!(
            "T3 Code stopped watching after {WAKE_LIMIT} comment-only updates in a row. Call watch_pull_request to watch it again."
        )
    } else {
        WATCHING_CLOSING.to_owned()
    });
    let failed = report.changes.iter().any(|c| {
        matches!(
            c,
            Change::ChecksFailed(_)
                | Change::ChecksFinished { .. }
                | Change::Conflicting
                | Change::NeedsRebase
                | Change::MergeQueueRemoved { .. }
        )
    });
    let mut summary: Vec<&str> = report.changes.iter().map(Change::summary).collect();
    if report.exhausted {
        summary.push("stopped watching");
    }
    let outcome = if failed {
        "failed"
    } else if report
        .changes
        .iter()
        .all(|c| matches!(c, Change::ChecksPassed { .. }))
    {
        "completed"
    } else {
        "updated"
    };
    Wake {
        text: lines.join("\n"),
        notification: notification(outcome, format!("#{number}: {}", summary.join(", "))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn watch() -> Value {
        json!({
            "startedAt": "2026-12-01T00:00:00.000Z",
            "headSha": "abc1234",
            "failedChecks": [],
            "passed": false,
            "passedChecks": [],
            "remarksThrough": "2026-12-01T00:00:00.000Z",
            "remarkIds": [],
            "conflicting": false,
            "wakes": 0,
        })
    }

    #[test]
    fn a_new_failure_wakes_and_a_pass_after_it_finishes() {
        let detail = json!({
            "headSha": "abc1234",
            "mergeability": "mergeable",
            "capabilities": {"checksAlwaysReport": true},
            "checks": [
                {"name": "lint", "status": "failure", "url": "https://x/actions/runs/1/job/2"},
                {"name": "test", "status": "pending", "url": null},
            ],
        });
        let report = evaluate(&watch(), &detail, Some(&[]), 0);
        assert!(matches!(report.changes.as_slice(), [Change::ChecksFailed(f)] if f.len() == 1));
        assert_eq!(report.next["failedChecks"], json!(["lint"]));
        assert_eq!(report.next["owedChecks"], json!(["lint"]));
        let wake = message(7, "u", "main", Some("abc1234"), &report);
        assert!(wake.text.contains("- Checks failed on abc1234:\n  - lint https://x/actions/runs/1/job/2"));
        assert_eq!(wake.notification["summary"], json!("#7: checks failed"));
        assert_eq!(wake.notification["outcome"], json!("failed"));
    }

    #[test]
    fn snippets_drop_markup_but_keep_code() {
        assert_eq!(snippet("<b>Hi</b> `<i>`\n<!-- x -->there"), "Hi `<i>` there");
        assert_eq!(snippet("Vec<code>T</code>"), "Vec<code>T</code>");
        let long = "a".repeat(250);
        assert_eq!(snippet(&long), format!("{}...", "a".repeat(197)));
    }

    #[test]
    fn fresh_remarks_skip_the_viewer() {
        let detail = json!({"checks": [], "viewer": "me", "headSha": "abc1234"});
        let remarks = vec![
            json!({"id": "1", "body": "fix", "createdAt": "2026-12-02T00:00:00Z", "author": {"login": "Octo"}, "path": null, "url": null}),
            json!({"id": "2", "body": "mine", "createdAt": "2026-12-03T00:00:00Z", "author": {"login": "ME"}}),
        ];
        let report = evaluate(&watch(), &detail, Some(&remarks), 0);
        assert!(matches!(report.changes.as_slice(), [Change::Remarks(r)] if r.len() == 1));
        assert_eq!(report.next["remarksThrough"], json!("2026-12-02T00:00:00Z"));
        assert_eq!(report.next["remarkIds"], json!(["1"]));
        assert_eq!(report.next["wakes"], json!(1));
    }
}
