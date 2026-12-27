//! The detail's derived state (`pullRequestDetail.logic.ts`, `pullRequestPresentation.tsx`): the
//! checks summary, the header's primary control, review outcomes, the Summary's conversation
//! items and the Timeline's events.

use crate::i18n::t;
use serde_json::{Value, json};

fn instant(iso: &str) -> i64 {
    crate::time::parse_iso_ms(iso).unwrap_or(0)
}

fn status(check: &Value) -> &str {
    check["status"].as_str().unwrap_or("neutral")
}

/// `classifyPullRequestChecks`.
pub fn checks_state(checks: &[Value]) -> Option<&'static str> {
    if checks.is_empty() {
        return None;
    }
    if checks
        .iter()
        .any(|c| matches!(status(c), "failure" | "cancelled"))
    {
        return Some("failing");
    }
    if checks
        .iter()
        .any(|c| matches!(status(c), "pending" | "action-required"))
    {
        return Some("pending");
    }
    Some("passing")
}

/// `isWorkflowApprovalCheck`: an action-required check that links to an Actions run.
pub fn is_workflow_approval(check: &Value) -> bool {
    status(check) == "action-required"
        && check["url"].as_str().is_some_and(|url| {
            url.split("/actions/runs/").nth(1).is_some_and(|rest| {
                let digits = rest.chars().take_while(char::is_ascii_digit).count();
                digits > 0 && matches!(rest[digits..].chars().next(), None | Some('/'))
            })
        })
}

/// `summarizePullRequestChecks`.
pub fn checks_summary(checks: &[Value]) -> String {
    if checks.is_empty() {
        return t("No checks reported").into();
    }
    let total = checks.len();
    let count = |states: &[&str]| {
        checks
            .iter()
            .filter(|c| states.contains(&status(c)))
            .count()
    };
    let workflows = checks.iter().filter(|c| is_workflow_approval(c)).count();
    let others = count(&["action-required"]) - workflows;
    let failed = count(&["failure", "cancelled"]);
    let pending = count(&["pending"]);
    let passed = count(&["success"]);
    let plural =
        |n: usize, one: &str, other: &str| format!("{n} {}", if n == 1 { one } else { other });
    if failed > 0 {
        tr!("{failed} of {total} failing", failed, total)
    } else if workflows > 0 && others > 0 {
        tr!(
            "{workflows} workflows and {checks} checks awaiting action",
            workflows,
            checks = others
        )
    } else if workflows > 0 {
        tr!("{count} workflows awaiting approval", count = workflows)
    } else if others > 0 {
        tr!(
            "{count} awaiting action",
            count = plural(others, "check", "checks")
        )
    } else if pending > 0 {
        tr!("{pending} of {total} running", pending, total)
    } else if passed == total {
        t("All checks passed").into()
    } else {
        tr!("{passed} of {total} passing", passed, total)
    }
}

/// `pullRequestCheckStatusLabel`.
pub fn check_label(check: &Value) -> &'static str {
    if is_workflow_approval(check) {
        return t("Awaiting approval");
    }
    match status(check) {
        "pending" => crate::i18n::meaning(0x00fa_3979_6ba1_43d1, "Running"),
        "action-required" => t("Awaiting action"),
        "success" => t("Passed"),
        "failure" => crate::i18n::meaning(0x3453_c4f7_72b5_e8e7, "Failed"),
        "cancelled" => crate::i18n::meaning(0x3c49_3499_59e8_c1d3, "Cancelled"),
        "skipped" => crate::i18n::meaning(0x2f58_184a_4d87_4f06, "Skipped"),
        _ => t("Neutral"),
    }
}

/// `canPerformPullRequestAction`: the host offers it and the viewer may.
pub fn can(detail: &Value, action: &str) -> bool {
    let has = |list: &Value| {
        list.as_array()
            .is_some_and(|items| items.iter().any(|item| item == action))
    };
    has(&detail["capabilities"]["actions"]) && has(&detail["viewerPermissions"]["actions"])
}

/// `allowedPullRequestMergeMethods`: the host's methods the repository allows.
pub fn merge_methods(detail: &Value) -> Vec<String> {
    detail["capabilities"]["mergeMethods"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|method| detail["mergeCapabilities"][*method].as_bool() != Some(false))
        .map(str::to_owned)
        .collect()
}

/// `resolvePullRequestMergeMethod`.
pub fn merge_method(
    detail: &Value,
    chosen: Option<&str>,
    preferred: Option<&str>,
) -> Option<String> {
    let methods = merge_methods(detail);
    [chosen, preferred]
        .into_iter()
        .flatten()
        .find(|method| methods.iter().any(|allowed| allowed == method))
        .map(str::to_owned)
        .or_else(|| methods.first().cloned())
}

/// `resolvePullRequestPrimaryControl`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Primary {
    Merged,
    Closed,
    Resolve,
    Ready,
    AutoMergeArmed,
    EnableAutoMerge,
    Merge,
}

pub fn primary_control(
    detail: &Value,
    can: impl Fn(&str) -> bool,
    has_merge_method: bool,
) -> Option<Primary> {
    match detail["state"].as_str() {
        Some("merged") => return Some(Primary::Merged),
        Some("closed") => return Some(Primary::Closed),
        _ => {}
    }
    if detail["mergeability"].as_str() == Some("conflicting") {
        return Some(Primary::Resolve);
    }
    if detail["isDraft"].as_bool() == Some(true) {
        return can("ready").then_some(Primary::Ready);
    }
    if detail["autoMergeEnabled"].as_bool() == Some(true) {
        return Some(Primary::AutoMergeArmed);
    }
    if !has_merge_method {
        return None;
    }
    let checks = detail["checks"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut state = checks_state(checks);
    if state != Some("failing") && checks.iter().any(|c| status(c) == "action-required") {
        state = Some("pending");
    }
    if detail["autoMergeEnabled"].as_bool() == Some(false)
        && state.is_some_and(|state| state != "passing")
        && can("enable-auto-merge")
    {
        return Some(Primary::EnableAutoMerge);
    }
    can("merge").then_some(Primary::Merge)
}

pub fn merge_method_label(method: &str) -> &'static str {
    match method {
        "squash" => t("Squash and merge"),
        "rebase" => t("Rebase and merge"),
        "fast-forward" => t("Fast-forward merge"),
        _ => t("Merge"),
    }
}

/// `AUTO_MERGE_LABELS`.
pub fn auto_merge_label(method: &str) -> &'static str {
    match method {
        "squash" => t("Auto-merge (squash and merge)"),
        "rebase" => t("Auto-merge (rebase and merge)"),
        "fast-forward" => t("Auto-merge (fast-forward merge)"),
        _ => t("Auto-merge (merge)"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Approved,
    ChangesRequested,
    Dismissed,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Outcome::Approved => crate::i18n::meaning(0x4440_97f1_4feb_63c5, "Approved"),
            Outcome::ChangesRequested => t("Changes requested"),
            Outcome::Dismissed => t("Review dismissed"),
        }
    }
}

/// `pullRequestReviewOutcome`.
pub fn outcome(review_state: &Value) -> Option<Outcome> {
    let state = review_state
        .as_str()?
        .trim()
        .to_lowercase()
        .replace('_', "-");
    match state.as_str() {
        "approved" => Some(Outcome::Approved),
        "changes-requested" => Some(Outcome::ChangesRequested),
        "dismissed" => Some(Outcome::Dismissed),
        _ => None,
    }
}

fn newest_commit_at(commits: &[Value]) -> Option<i64> {
    commits
        .iter()
        .filter_map(|c| c["committedDate"].as_str())
        .filter_map(crate::time::parse_iso_ms)
        .max()
}

/// `latestPullRequestReviewOutcomes`: each reviewer's latest verdict, dismissed ones dropped.
pub fn latest_outcomes(comments: &[Value], commits: &[Value]) -> Vec<(Value, Outcome, bool)> {
    let newest = newest_commit_at(commits);
    let mut latest: Vec<(String, Value, Outcome, String)> = Vec::new();
    for comment in comments {
        let Some(outcome) = outcome(&comment["reviewState"]) else {
            continue;
        };
        let login = comment["author"]["login"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| format!("ghost:{}", comment["id"]));
        let at = comment["createdAt"].as_str().unwrap_or_default().to_owned();
        match latest.iter_mut().find(|entry| entry.0 == login) {
            Some(entry) if instant(&entry.3) > instant(&at) => {}
            Some(entry) => *entry = (login, comment["author"].clone(), outcome, at),
            None => latest.push((login, comment["author"].clone(), outcome, at)),
        }
    }
    latest
        .into_iter()
        .filter(|entry| entry.2 != Outcome::Dismissed)
        .map(|(_, actor, outcome, at)| {
            let stale = newest.is_some_and(|newest| instant(&at) < newest);
            (actor, outcome, stale)
        })
        .collect()
}

/// `visibleBody`: marker-only bodies are empty.
pub fn visible_body(body: &str) -> Option<String> {
    let mut stripped = String::new();
    let mut rest = body;
    while let Some(start) = rest.find("<!--") {
        stripped.push_str(&rest[..start]);
        match rest[start..].find("-->") {
            Some(end) => rest = &rest[start + end + 3..],
            None => {
                rest = "";
            }
        }
    }
    stripped.push_str(rest);
    if stripped.trim().is_empty() {
        return None;
    }
    let trimmed = body.trim_end();
    let start = trimmed
        .find(|c: char| !c.is_whitespace())
        .map(|first| {
            trimmed[..first]
                .rfind('\n')
                .map_or(0, |newline| newline + 1)
        })
        .unwrap_or(0);
    Some(trimmed[start..].to_owned())
}

/// `PullRequestConversationItem`: a loose comment, or a review thread with its replies.
#[derive(Clone, Debug)]
pub struct Item {
    pub id: String,
    pub created_at: String,
    pub root: Value,
    pub replies: Vec<Value>,
    pub thread: Option<Value>,
}

impl Item {
    pub fn comments(&self) -> impl Iterator<Item = &Value> {
        std::iter::once(&self.root).chain(self.replies.iter())
    }

    /// `isPullRequestCommentFinished` for the item's root.
    pub fn finished(&self) -> bool {
        self.thread
            .as_ref()
            .is_some_and(|thread| thread["isResolved"].as_bool() == Some(true))
            || outcome(&self.root["reviewState"]) == Some(Outcome::Dismissed)
    }
}

/// `pullRequestConversationItems`.
pub fn conversation_items(comments: &[Value], threads: &[Value]) -> Vec<Item> {
    let mut claimed = std::collections::HashSet::new();
    let mut thread_items = Vec::new();
    for thread in threads {
        let mut ordered: Vec<Value> = thread["comments"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|comment| {
                comments
                    .iter()
                    .find(|c| c["id"] == comment["id"])
                    .cloned()
                    .unwrap_or_else(|| {
                        let mut comment = comment.clone();
                        comment["kind"] = "review-comment".into();
                        comment["path"] = thread["path"].clone();
                        comment["reviewState"] = Value::Null;
                        comment
                    })
            })
            .collect();
        ordered.sort_by_key(|c| instant(c["createdAt"].as_str().unwrap_or_default()));
        let Some(root) = ordered.first().cloned() else {
            continue;
        };
        for comment in &ordered {
            claimed.insert(comment["id"].to_string());
        }
        thread_items.push(Item {
            id: thread["id"].as_str().unwrap_or_default().to_owned(),
            created_at: root["createdAt"].as_str().unwrap_or_default().to_owned(),
            root,
            replies: ordered[1..].to_vec(),
            thread: Some(thread.clone()),
        });
    }
    thread_items.sort_by_key(|item| instant(&item.created_at));
    let mut items = Vec::new();
    let mut pending = thread_items.into_iter().peekable();
    for comment in comments {
        if claimed.contains(&comment["id"].to_string()) {
            continue;
        }
        let at = comment["createdAt"].as_str().unwrap_or_default();
        while pending
            .peek()
            .is_some_and(|item| instant(&item.created_at) < instant(at))
        {
            items.extend(pending.next());
        }
        items.push(Item {
            id: comment["id"].as_str().unwrap_or_default().to_owned(),
            created_at: at.to_owned(),
            root: comment.clone(),
            replies: Vec::new(),
            thread: None,
        });
    }
    items.extend(pending);
    items
}

/// `filterPullRequestConversationItems`.
pub fn filter_items(items: &[Item], bots: bool, resolved: bool) -> Vec<Item> {
    items
        .iter()
        .filter(|item| {
            item.comments().any(|comment| {
                let verdict = matches!(
                    outcome(&comment["reviewState"]),
                    Some(Outcome::Approved | Outcome::ChangesRequested)
                );
                (bots || comment["author"]["isBot"].as_bool() != Some(true) || verdict)
                    && (resolved || !item.finished())
            })
        })
        .cloned()
        .collect()
}

/// A Timeline row (`PullRequestTimelineEvent`, grouped by `groupPullRequestTimelineConversations`).
#[derive(Clone, Debug)]
pub enum Event {
    Opened { at: String, actor: Value },
    Merged { at: String },
    Closed { at: String },
    Commit(Value),
    Comment(Value),
    Thread(Item),
}

impl Event {
    fn at(&self) -> &str {
        match self {
            Event::Opened { at, .. } | Event::Merged { at } | Event::Closed { at } => at,
            Event::Commit(commit) => commit["committedDate"].as_str().unwrap_or_default(),
            Event::Comment(comment) => comment["createdAt"].as_str().unwrap_or_default(),
            Event::Thread(item) => &item.created_at,
        }
    }
}

pub enum Row {
    Event(Event),
    Comments(Vec<Value>),
}

/// `buildPullRequestTimeline` (newest first) then grouped, oldest first when asked.
pub fn timeline(detail: &Value, activity: &Value, newest_first: bool) -> Vec<Row> {
    let comments = activity["comments"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let threads = activity["reviewThreads"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut events = vec![Event::Opened {
        at: detail["createdAt"].as_str().unwrap_or_default().to_owned(),
        actor: detail["author"].clone(),
    }];
    events.extend(
        activity["commits"]
            .as_array()
            .into_iter()
            .flatten()
            .cloned()
            .map(Event::Commit),
    );
    for item in conversation_items(comments, threads) {
        events.push(if item.thread.is_some() {
            Event::Thread(item)
        } else {
            Event::Comment(item.root)
        });
    }
    if let Some(at) = detail["mergedAt"].as_str() {
        events.push(Event::Merged { at: at.to_owned() });
    } else if let Some(at) = detail["closedAt"].as_str() {
        events.push(Event::Closed { at: at.to_owned() });
    }
    events.sort_by_key(|event| std::cmp::Reverse(instant(event.at())));
    if !newest_first {
        events.reverse();
    }
    let mut rows: Vec<Row> = Vec::new();
    for event in events {
        match event {
            Event::Comment(comment) if outcome(&comment["reviewState"]).is_none() => {
                if let Some(Row::Comments(group)) = rows.last_mut() {
                    group.push(comment);
                } else {
                    rows.push(Row::Comments(vec![comment]));
                }
            }
            event => rows.push(Row::Event(event)),
        }
    }
    rows
}

/// `gitHubReferenceAutolinks` without its lookarounds (the `regex` crate has none); `autolink`
/// checks those by hand.
static REFERENCE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(
        r"(?i)(?:([\w.-]+/[\w.-]+|[\w-]+)?#([1-9]\d*)|(?:([\w.-]+/[\w.-]+|[\w-]+)@)?([a-f\d]{7,40})|@([a-z\d](?:[a-z\d-]*[a-z\d])?(?:/[a-z\d][a-z\d-]*)?))",
    )
    .expect("reference pattern")
});

/// GitHub's autolinked references (`#12`, `owner/repo#12`, a commit SHA, `@user`) as Markdown
/// links, outside code. `url` is the pull request's; other forges are left as written.
pub fn autolink(text: &str, url: &str) -> Option<String> {
    let parsed = url::Url::parse(url).ok()?;
    let mut segments = parsed.path_segments()?;
    let (owner, repo) = (segments.next()?, segments.next()?);
    let origin = parsed.origin().ascii_serialization();
    let repository = |qualifier: Option<&str>| match qualifier {
        Some(q) if q.contains('/') => q.to_owned(),
        Some(q) => format!("{q}/{repo}"),
        None => format!("{owner}/{repo}"),
    };
    let link = |prose: &str, out: &mut String| {
        let mut at = 0;
        while let Some(found) = REFERENCE.captures_at(prose, at) {
            let whole = found.get(0).expect("match");
            let before = prose[..whole.start()].chars().next_back();
            let after = prose[whole.end()..].chars().next();
            let blocked_before =
                before.is_some_and(|c| c.is_alphanumeric() || "_./\\-[".contains(c));
            let blocked_after = after.is_some_and(|c| c.is_alphanumeric() || c == '_');
            let target = if blocked_before || blocked_after {
                None
            } else if let Some(number) = found.get(2) {
                Some((
                    whole.as_str().to_owned(),
                    format!(
                        "{origin}/{}/issues/{}",
                        repository(found.get(1).map(|m| m.as_str())),
                        number.as_str()
                    ),
                ))
            } else if let Some(sha) = found.get(4) {
                let sha = sha.as_str();
                sha.chars().any(|c| c.is_ascii_alphabetic()).then(|| {
                    let qualifier = found.get(3).map(|m| m.as_str());
                    (
                        format!(
                            "{}{}",
                            qualifier.map(|q| format!("{q}@")).unwrap_or_default(),
                            &sha[..7]
                        ),
                        format!("{origin}/{}/commit/{sha}", repository(qualifier)),
                    )
                })
            } else {
                found.get(5).map(|mention| {
                    let mention = mention.as_str();
                    let path = match mention.split_once('/') {
                        Some((org, team)) => format!("orgs/{org}/teams/{team}"),
                        None => mention.to_owned(),
                    };
                    (whole.as_str().to_owned(), format!("{origin}/{path}"))
                })
            };
            match target {
                Some((label, href)) => {
                    out.push_str(&prose[at..whole.start()]);
                    let mark = crate::link_icon::AUTOLINK;
                    out.push_str(&format!("[{label}]({href} \"{mark}\")"));
                    at = whole.end();
                }
                None => {
                    // Retry one character in, as the lookbehind would.
                    let next = whole.start()
                        + prose[whole.start()..]
                            .chars()
                            .next()
                            .map_or(1, char::len_utf8);
                    out.push_str(&prose[at..next]);
                    at = next;
                }
            }
        }
        out.push_str(&prose[at..]);
    };
    let mut out = String::with_capacity(text.len() + 64);
    let mut fence: Option<&str> = None;
    for line in text.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let marker = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m));
        if let Some(open) = fence {
            out.push_str(line);
            if marker == Some(open) {
                fence = None;
            }
            continue;
        }
        if marker.is_some() {
            fence = marker;
            out.push_str(line);
            continue;
        }
        // Inline code: a run of backticks opens a span that the next equal run closes.
        let mut rest = line;
        while let Some(start) = rest.find('`') {
            let run = rest[start..].chars().take_while(|&c| c == '`').count();
            let ticks = &rest[start..start + run];
            let Some(close) = rest[start + run..].find(ticks) else {
                break;
            };
            link(&rest[..start], &mut out);
            let end = start + run + close + run;
            out.push_str(&rest[start..end]);
            rest = &rest[end..];
        }
        link(rest, &mut out);
    }
    (out != text).then_some(out)
}

/// A connection without `source-control:write` sees nothing to change (`usePullRequestDetail`).
pub fn lock_writes(detail: &mut Value) {
    detail["capabilities"]["reactions"] = json!(false);
    detail["capabilities"]["edit"] = json!({ "changeRequest": false, "comment": false });
    let permissions = &mut detail["viewerPermissions"];
    for list in ["actions", "verdicts", "updateMethods"] {
        permissions[list] = json!([]);
    }
    for action in ["comment", "resolve", "requestReviewers", "labels"] {
        permissions[action] = json!(false);
    }
}

/// [`autolink`] over every `body` in a detail or activity answer.
pub fn autolink_bodies(value: &mut Value, url: &str) {
    match value {
        Value::Object(map) => {
            for (key, field) in map.iter_mut() {
                if key == "body"
                    && let Value::String(body) = field
                {
                    if let Some(linked) = autolink(body, url) {
                        *body = linked;
                    }
                } else {
                    autolink_bodies(field, url);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|item| autolink_bodies(item, url)),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn references_link_outside_code() {
        let url = "https://github.com/acme/widgets/pull/7";
        let linked = autolink(
            "Closes #12, see other/lib#3 and @octo.\nNot `#4`, a.b#5 or me@example.com.\n```\n#6\n```\nFix deadbeef12",
            url,
        )
        .unwrap();
        assert_eq!(
            linked,
            "Closes [#12](https://github.com/acme/widgets/issues/12 \"autolink\"), see [other/lib#3](https://github.com/other/lib/issues/3 \"autolink\") and [@octo](https://github.com/octo \"autolink\").\nNot `#4`, a.b#5 or me@example.com.\n```\n#6\n```\nFix [deadbee](https://github.com/acme/widgets/commit/deadbeef12 \"autolink\")"
        );
        assert_eq!(autolink("1234567 and plain words", url), None);
    }

    #[test]
    fn checks_summaries_follow_the_web() {
        let check = |status: &str, url: Option<&str>| json!({ "status": status, "url": url });
        let failing = [
            check("failure", None),
            check("success", None),
            check("action-required", None),
        ];
        assert_eq!(checks_summary(&failing), "1 of 3 failing");
        assert_eq!(checks_state(&failing), Some("failing"));
        let approval = [check(
            "action-required",
            Some("https://github.com/a/b/actions/runs/12"),
        )];
        assert_eq!(checks_summary(&approval), "1 workflow awaiting approval");
        assert_eq!(check_label(&approval[0]), "Awaiting approval");
        assert_eq!(
            checks_summary(&[check("success", None), check("skipped", None)]),
            "1 of 2 passing"
        );
    }

    #[test]
    fn threads_land_between_loose_comments_by_time() {
        let comment =
            |id: &str, at: &str| json!({ "id": id, "createdAt": at, "kind": "issue-comment" });
        let comments = [
            comment("review", "2026-12-09T10:00:00Z"),
            comment("rc", "2026-12-09T10:00:00Z"),
            comment("later", "2026-12-09T11:00:00Z"),
        ];
        let threads = [json!({ "id": "t", "path": "a", "comments": [{ "id": "rc" }] })];
        let ids: Vec<_> = conversation_items(&comments, &threads)
            .into_iter()
            .map(|item| item.id)
            .collect();
        assert_eq!(ids, ["review", "t", "later"]);
    }
}
