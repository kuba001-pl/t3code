//! `PullRequestService.activity` over GitHub (`GitHubPullRequestProvider.getChangeRequestActivity`):
//! the conversation pages (`getPullRequestActivity`) beside the review threads, reviewers and
//! reactions (`listReviewThreadComments`), joined as T3 joins them.
//!
//! Gap: the cache keeps an activity a minute, where T3 keeps a merged pull request's ten.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use super::github::documents as docs;
use super::github::listing::{nodes_of, trimmed};
use super::github::{self, GitHubError};
use super::pr_details::{
    actor, github_project, next_cursor, owner_name, reactions, thread_comment,
};
use super::pr_reads::{Ref, github_failure};
use super::pull_requests::ListProject;
use crate::SharedState;

const ACTIVITY_TTL_MS: i64 = 60_000;
const REVIEW_THREAD_PAGES: usize = 10;
const REFUSED_REVIEWERS_TTL_MS: i64 = 10 * 60_000;

fn cache() -> &'static Mutex<HashMap<String, (i64, Value)>> {
    static CACHE: OnceLock<Mutex<HashMap<String, (i64, Value)>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

pub fn forget(key: Option<&str>) {
    let mut cache = cache().lock().expect("activity cache");
    match key {
        Some(key) => {
            cache.remove(key);
        }
        None => cache.clear(),
    }
}

fn not_found(host: &str, operation: &str) -> GitHubError {
    GitHubError::NotFound {
        host: github::normalize_host(host),
        operation: operation.to_owned(),
        github_errors: Vec::new(),
        credential: None,
        account: None,
        repository_visible: false,
    }
}

fn is_review_verdict(state: Option<&str>) -> bool {
    matches!(
        state.map(str::to_uppercase).as_deref(),
        Some("APPROVED" | "CHANGES_REQUESTED" | "DISMISSED")
    )
}

fn created_at(comment: &Value) -> &str {
    comment["createdAt"].as_str().unwrap_or_default()
}

/// `toComments`: hidden remarks and bodiless commented reviews are left out.
fn remarks(pr: &Value) -> Vec<Value> {
    let mut out: Vec<Value> = nodes_of(&pr["comments"])
        .into_iter()
        .filter(|c| c["isMinimized"] != json!(true))
        .map(|c| {
            json!({
                "id": c["id"],
                "kind": "issue-comment",
                "author": actor(&c["author"]),
                "body": c["body"].as_str().unwrap_or_default(),
                "createdAt": c["createdAt"],
                "editedAt": c["lastEditedAt"],
                "url": trimmed(&c["url"]),
                "path": null,
                "reviewState": null,
            })
        })
        .collect();
    for review in nodes_of(&pr["reviews"]) {
        let submitted_at = trimmed(&review["submittedAt"]);
        let state = trimmed(&review["state"]);
        let body = review["body"].as_str().unwrap_or_default();
        if review["isMinimized"] == json!(true)
            || submitted_at.is_none()
            || (body.trim().is_empty() && !is_review_verdict(state.as_deref()))
        {
            continue;
        }
        out.push(json!({
            "id": review["id"],
            "kind": "review",
            "author": actor(&review["author"]),
            "body": body,
            "createdAt": submitted_at,
            "editedAt": review["lastEditedAt"],
            "url": trimmed(&review["url"]),
            "path": null,
            "reviewState": state,
        }));
    }
    out.sort_by(|a, b| created_at(a).cmp(created_at(b)));
    out
}

/// `toCommitActor`: an unlinked signature keeps its name or email.
fn commit_actor(raw: &Value) -> Option<Value> {
    let login = trimmed(&raw["user"]["login"])
        .or_else(|| trimmed(&raw["name"]))
        .or_else(|| trimmed(&raw["email"]))?;
    Some(json!({"login": login, "name": trimmed(&raw["name"]), "avatarUrl": null}))
}

/// `toGraphqlCommitActor`.
fn graphql_commit_actor(raw: &Value) -> Option<Value> {
    let login = trimmed(&raw["user"]["login"]).or_else(|| trimmed(&raw["name"]))?;
    Some(
        json!({"login": login, "name": trimmed(&raw["name"]), "avatarUrl": trimmed(&raw["avatarUrl"])}),
    )
}

struct Conversation {
    author: Value,
    comments: Vec<Value>,
    commits: Vec<Value>,
    truncated: bool,
}

/// `getPullRequestActivity`: up to ten pages of comments and reviews, the first carrying the
/// author and commits, and the non-merge commits' stats.
async fn conversation(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<Conversation, GitHubError> {
    let operation = "getPullRequestActivity";
    let (owner, name) = owner_name(&project.repository);
    let host = project.host.as_str();
    let mut author = Value::Null;
    let mut commits: Vec<Value> = Vec::new();
    let mut non_merge: Vec<Value> = Vec::new();
    let mut comments: Vec<Value> = Vec::new();
    let (mut comments_after, mut reviews_after): (Option<String>, Option<String>) = (None, None);
    let (mut with_comments, mut with_reviews) = (true, true);
    for page in 0..REVIEW_THREAD_PAGES {
        if page > 0 && !with_comments && !with_reviews {
            break;
        }
        let data = github::graphql(
            settings,
            host,
            operation,
            docs::PULL_REQUEST_ACTIVITY,
            json!({
                "owner": owner,
                "name": name,
                "number": number,
                "head": page == 0,
                "withComments": with_comments,
                "commentsAfter": comments_after,
                "withReviews": with_reviews,
                "reviewsAfter": reviews_after,
            }),
            true,
        )
        .await?;
        let pr = &data["repository"]["pullRequest"];
        if !pr.is_object() {
            return Err(not_found(host, operation));
        }
        if page == 0 {
            if pr.get("author").is_some() {
                author = actor(&pr["author"]);
            }
            for node in nodes_of(&pr["commits"]) {
                let commit = &node["commit"];
                if commit["parents"]["totalCount"].as_u64().unwrap_or(0) <= 1 {
                    non_merge.push(commit["id"].clone());
                }
                commits.push(json!({
                    "oid": commit["oid"],
                    "messageHeadline": commit["messageHeadline"],
                    "committedDate": commit["committedDate"],
                    "authors": nodes_of(&commit["authors"])
                        .into_iter()
                        .filter_map(commit_actor)
                        .collect::<Vec<_>>(),
                }));
            }
        }
        comments.extend(remarks(pr));
        comments_after = next_cursor(&pr["comments"]["pageInfo"]);
        reviews_after = next_cursor(&pr["reviews"]["pageInfo"]);
        with_comments = with_comments && comments_after.is_some();
        with_reviews = with_reviews && reviews_after.is_some();
    }
    if !non_merge.is_empty() {
        let stats = github::graphql(
            settings,
            host,
            operation,
            docs::PULL_REQUEST_COMMIT_STATS,
            json!({"ids": non_merge}),
            true,
        )
        .await
        .unwrap_or(Value::Null);
        let mut by_oid: HashMap<String, Value> = HashMap::new();
        for node in stats["nodes"].as_array().into_iter().flatten() {
            if node["__typename"] != "Commit" {
                continue;
            }
            let Some(oid) = node["oid"].as_str() else {
                continue;
            };
            let clamp = |v: &Value| v.as_i64().unwrap_or(0).max(0);
            let mut entry = json!({
                "additions": clamp(&node["additions"]),
                "deletions": clamp(&node["deletions"]),
            });
            if !node["changedFilesIfAvailable"].is_null() {
                entry["changedFiles"] = json!(clamp(&node["changedFilesIfAvailable"]));
            }
            by_oid.insert(oid.to_owned(), entry);
        }
        for commit in &mut commits {
            if let Some(stats) = commit["oid"].as_str().and_then(|oid| by_oid.get(oid))
                && let (Some(commit), Some(stats)) = (commit.as_object_mut(), stats.as_object())
            {
                commit.extend(stats.clone());
            }
        }
    }
    comments.sort_by(|a, b| created_at(a).cmp(created_at(b)));
    Ok(Conversation {
        author,
        comments,
        commits,
        truncated: comments_after.is_some() || reviews_after.is_some(),
    })
}

#[derive(Default)]
struct Actors {
    avatars: HashMap<String, String>,
    bots: HashSet<String>,
}

impl Actors {
    /// `collectActors`.
    fn collect<'a>(&mut self, raws: impl IntoIterator<Item = &'a Value>) {
        for raw in raws {
            let Some(login) = trimmed(&raw["login"]) else {
                continue;
            };
            if let Some(avatar) = trimmed(&raw["avatarUrl"]) {
                self.avatars.insert(login.clone(), avatar);
            }
            if actor(raw)["isBot"] == json!(true) {
                self.bots.insert(login);
            }
        }
    }

    /// `withAvatar`: a bot is marked, and a missing avatar guessed from the login.
    fn with_avatar(&self, actor: &Value, host: &str) -> Value {
        let Some(login) = actor["login"].as_str() else {
            return actor.clone();
        };
        let mut actor = actor.clone();
        if self.bots.contains(login) {
            actor["isBot"] = json!(true);
        }
        if !actor["avatarUrl"].is_null() {
            return actor;
        }
        let avatar = self
            .avatars
            .get(login)
            .cloned()
            .or_else(|| login_avatar_url(login, host));
        if let Some(avatar) = avatar {
            actor["avatarUrl"] = json!(avatar);
        }
        actor
    }
}

/// `loginAvatarUrl`: app logins have no profile picture to guess.
fn login_avatar_url(login: &str, host: &str) -> Option<String> {
    let mut chars = login.chars();
    let first = chars.next()?;
    let valid = first.is_ascii_alphanumeric()
        && login.chars().count() <= 39
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '-');
    valid.then(|| format!("https://{host}/{login}.png?size=80"))
}

struct ThreadEntry {
    thread: Value,
    comment_count: u64,
    next_comment_cursor: Option<String>,
}

/// `toReviewThreadEntries`: hidden comments are left out, and a thread with none left dropped.
fn thread_entries<'a>(
    threads: &'a Value,
    viewer: Option<&str>,
) -> (Vec<ThreadEntry>, Option<String>, Vec<&'a Value>) {
    let nodes = nodes_of(threads);
    let mut entries = Vec::new();
    let mut authors = Vec::new();
    for thread in &nodes {
        let loaded = nodes_of(&thread["comments"]);
        authors.extend(loaded.iter().map(|c| &c["author"]));
        let path = thread["path"].as_str().filter(|p| !p.is_empty());
        let id = trimmed(&thread["id"]);
        let comments: Vec<&Value> = loaded
            .iter()
            .copied()
            .filter(|c| c["isMinimized"] != json!(true))
            .collect();
        let (Some(path), Some(id)) = (path, id) else {
            continue;
        };
        if comments.is_empty() {
            continue;
        }
        let line = thread["line"].as_i64().filter(|l| *l > 0);
        let side = if thread["diffSide"]
            .as_str()
            .unwrap_or_default()
            .eq_ignore_ascii_case("LEFT")
        {
            "left"
        } else {
            "right"
        };
        let hidden = (loaded.len() - comments.len()) as u64;
        entries.push(ThreadEntry {
            thread: json!({
                "id": id,
                "path": path,
                "line": line,
                "side": side,
                "isResolved": thread["isResolved"],
                "isOutdated": thread["isOutdated"],
                "comments": comments.iter().map(|c| thread_comment(c, viewer)).collect::<Vec<_>>(),
            }),
            comment_count: thread["comments"]["totalCount"]
                .as_u64()
                .unwrap_or(0)
                .saturating_sub(hidden),
            next_comment_cursor: next_cursor(&thread["comments"]["pageInfo"]),
        });
    }
    (entries, next_cursor(&threads["pageInfo"]), authors)
}

/// `toDismissalEntries`.
fn dismissals(connection: &Value, into: &mut HashMap<String, String>) {
    for node in nodes_of(connection) {
        if node.get("dismissalMessage").is_none() {
            continue;
        }
        if let (Some(review), Some(message)) = (
            trimmed(&node["review"]["id"]),
            trimmed(&node["dismissalMessage"]),
        ) {
            into.insert(review, message);
        }
    }
}

struct Threads {
    comments: Vec<Value>,
    dismissals: HashMap<String, String>,
    review_threads: Vec<Value>,
    comment_count: u64,
    truncated: bool,
    review_threads_truncated: bool,
    reactions: Value,
    reactions_by_id: HashMap<String, Value>,
    edited_at_by_id: HashMap<String, String>,
    reviewers: Vec<Value>,
    actors: Actors,
    commits: Vec<Value>,
}

impl Threads {
    /// What the provider joins when the thread read fails for anything but a rate limit.
    fn unread() -> Threads {
        Threads {
            comments: Vec::new(),
            dismissals: HashMap::new(),
            review_threads: Vec::new(),
            comment_count: 0,
            truncated: true,
            review_threads_truncated: true,
            reactions: json!([]),
            reactions_by_id: HashMap::new(),
            edited_at_by_id: HashMap::new(),
            reviewers: Vec::new(),
            actors: Actors::default(),
            commits: Vec::new(),
        }
    }
}

async fn review_threads_read(
    settings: &Value,
    host: &str,
    owner: &str,
    name: &str,
    number: u64,
    requested: u64,
    refusal: Option<&AtomicBool>,
) -> Result<Value, GitHubError> {
    github::graphql_tolerating(
        settings,
        host,
        "listReviewThreadComments",
        docs::REVIEW_THREADS,
        json!({
            "owner": owner,
            "name": name,
            "number": number,
            "requestedReviewers": requested,
        }),
        true,
        |errors| match refusal {
            Some(flag)
                if errors.iter().all(|e| {
                    super::pr_detail::is_missing_pull_ref(e)
                        || super::pr_detail::is_refused_reviewer(e)
                }) =>
            {
                flag.store(true, Ordering::Relaxed);
                true
            }
            _ => false,
        },
    )
    .await
}

/// `readRequestedReviewers(50)` over `ReviewThreads`: retried without reviewers when GitHub
/// refuses a team the viewer cannot see.
async fn first_thread_page(
    settings: &Value,
    project: &ListProject,
    owner: &str,
    name: &str,
    number: u64,
) -> Result<Value, GitHubError> {
    let host = project.host.as_str();
    let key = format!("{host}\0{}\0{number}", project.repository.to_lowercase());
    let now = crate::time::now_ms();
    let refused = super::pr_detail::refused_reviewers()
        .lock()
        .expect("refused reviewers")
        .get(&key)
        .is_some_and(|at| now - at < REFUSED_REVIEWERS_TTL_MS);
    if refused {
        return review_threads_read(settings, host, owner, name, number, 0, None).await;
    }
    let refusal = AtomicBool::new(false);
    let result = review_threads_read(settings, host, owner, name, number, 50, Some(&refusal)).await;
    if refusal.load(Ordering::Relaxed) {
        super::pr_detail::refused_reviewers()
            .lock()
            .expect("refused reviewers")
            .insert(key, now);
        return review_threads_read(settings, host, owner, name, number, 0, None).await;
    }
    result
}

/// `listReviewThreadComments`: the first page carries the pull request's people, reactions and
/// commits; later pages the threads alone; then the review dismissals past the first hundred.
async fn threads(
    settings: &Value,
    project: &ListProject,
    number: u64,
) -> Result<Threads, GitHubError> {
    let operation = "listReviewThreadComments";
    let host = project.host.as_str();
    let (owner, name) = owner_name(&project.repository);
    let first = first_thread_page(settings, project, &owner, &name, number).await?;
    let pr = &first["repository"]["pullRequest"];
    if !pr.is_object() {
        return Err(not_found(host, operation));
    }
    let viewer = trimmed(&first["viewer"]["login"]);
    let (mut entries, mut cursor, page_authors) =
        thread_entries(&pr["reviewThreads"], viewer.as_deref());
    let requested: Vec<&Value> = nodes_of(&pr["reviewRequests"])
        .into_iter()
        .map(|n| &n["requestedReviewer"])
        .collect();
    let latest: Vec<&Value> = nodes_of(&pr["latestReviews"])
        .into_iter()
        .filter(|n| n["isMinimized"] != json!(true))
        .collect();
    let comments = nodes_of(&pr["comments"]);
    let reviews = nodes_of(&pr["reviews"]);
    let mut actors = Actors::default();
    actors.collect(
        std::iter::once(&pr["author"])
            .chain(comments.iter().map(|n| &n["author"]))
            .chain(reviews.iter().map(|n| &n["author"]))
            .chain(requested.iter().copied())
            .chain(latest.iter().map(|n| &n["author"]))
            .chain(page_authors),
    );
    let mut reviewers: Vec<Value> = Vec::new();
    for raw in requested
        .iter()
        .copied()
        .chain(latest.iter().map(|n| &n["author"]))
    {
        let person = actor(raw);
        let person = if person.is_null() {
            requested_team(raw)
        } else {
            person
        };
        if let Some(login) = person["login"].as_str()
            && !reviewers.iter().any(|r| r["login"] == login)
        {
            reviewers.push(person);
        }
    }
    let mut commits = Vec::new();
    for node in nodes_of(&pr["commits"]) {
        let commit = &node["commit"];
        let (Some(oid), Some(committed)) =
            (trimmed(&commit["oid"]), trimmed(&commit["committedDate"]))
        else {
            continue;
        };
        commits.push(json!({
            "oid": oid,
            "messageHeadline": commit["messageHeadline"],
            "committedDate": committed,
            "authors": nodes_of(&commit["authors"])
                .into_iter()
                .filter_map(graphql_commit_actor)
                .collect::<Vec<_>>(),
        }));
    }
    let mut reactions_by_id = HashMap::new();
    let mut edited_at_by_id = HashMap::new();
    for node in comments.iter().chain(reviews.iter()) {
        let Some(id) = trimmed(&node["id"]) else {
            continue;
        };
        if let Some(edited) = trimmed(&node["lastEditedAt"]) {
            edited_at_by_id.insert(id.clone(), edited);
        }
        let held = reactions(&node["reactionGroups"], viewer.as_deref());
        if held.as_array().is_some_and(|r| !r.is_empty()) {
            reactions_by_id.insert(id, held);
        }
    }
    let mut dismissed = HashMap::new();
    dismissals(&pr["reviewDismissals"], &mut dismissed);
    let dismissal_cursor = next_cursor(&pr["reviewDismissals"]["pageInfo"]);
    let pr_reactions = reactions(&pr["reactionGroups"], viewer.as_deref());

    let mut page = 1;
    while let Some(after) = cursor.clone() {
        if page >= REVIEW_THREAD_PAGES {
            break;
        }
        let later = github::graphql(
            settings,
            host,
            operation,
            docs::REVIEW_THREAD_PAGES,
            json!({"owner": owner, "name": name, "number": number, "after": after}),
            true,
        )
        .await?;
        let threads = &later["repository"]["pullRequest"]["reviewThreads"];
        if threads.is_null() {
            return Err(not_found(host, operation));
        }
        let later_viewer = trimmed(&later["viewer"]["login"]);
        let (more, next, authors) = thread_entries(threads, later_viewer.as_deref());
        actors.collect(authors);
        entries.extend(more);
        cursor = next;
        page += 1;
    }

    let mut after = dismissal_cursor;
    let mut seen = HashSet::new();
    let mut pages = 0;
    while let Some(cursor) = after.clone() {
        if pages >= REVIEW_THREAD_PAGES || !seen.insert(cursor.clone()) {
            break;
        }
        let read = github::graphql(
            settings,
            host,
            operation,
            docs::REVIEW_DISMISSALS,
            json!({"owner": owner, "name": name, "number": number, "after": cursor}),
            true,
        )
        .await?;
        let items = &read["repository"]["pullRequest"]["timelineItems"];
        if items.is_null() {
            return Err(not_found(host, operation));
        }
        dismissals(items, &mut dismissed);
        after = next_cursor(&items["pageInfo"]);
        pages += 1;
    }

    let truncated = cursor.is_some() || entries.iter().any(|e| e.next_comment_cursor.is_some());
    let comment_count = entries.iter().map(|e| e.comment_count).sum();
    let review_threads: Vec<Value> = entries
        .into_iter()
        .map(|entry| {
            let mut thread = entry.thread;
            thread["commentCount"] = json!(entry.comment_count);
            if let Some(next) = entry.next_comment_cursor {
                thread["nextCommentsCursor"] = json!(next);
            }
            thread
        })
        .collect();
    Ok(Threads {
        comments: conversation_of(&review_threads),
        dismissals: dismissed,
        review_threads,
        comment_count,
        truncated,
        review_threads_truncated: cursor.is_some(),
        reactions: pr_reactions,
        reactions_by_id,
        edited_at_by_id,
        reviewers,
        actors,
        commits,
    })
}

/// `toRequestedTeam`.
fn requested_team(raw: &Value) -> Value {
    if raw.get("combinedSlug").is_none() {
        return Value::Null;
    }
    match trimmed(&raw["combinedSlug"]) {
        Some(login) => json!({
            "login": login,
            "name": trimmed(&raw["teamName"]),
            "avatarUrl": trimmed(&raw["teamAvatarUrl"]),
        }),
        None => Value::Null,
    }
}

/// `reviewThreadConversation`.
fn conversation_of(threads: &[Value]) -> Vec<Value> {
    threads
        .iter()
        .flat_map(|thread| {
            thread["comments"].as_array().into_iter().flatten().map(|c| {
                json!({
                    "id": c["id"],
                    "kind": "review-comment",
                    "author": c["author"],
                    "body": c["body"],
                    "createdAt": c["createdAt"],
                    "editedAt": c["editedAt"],
                    "url": c["url"],
                    "path": thread["path"],
                    "reviewState": null,
                    "reactions": if c["reactions"].is_null() { json!([]) } else { c["reactions"].clone() },
                })
            })
        })
        .collect()
}

/// `rendersEmpty`: nothing left once HTML comments are cut.
fn renders_empty(body: &str) -> bool {
    let mut rest = body;
    let mut kept = String::new();
    while let Some(start) = rest.find("<!--") {
        let Some(end) = rest[start + 4..].find("-->") else {
            break;
        };
        kept.push_str(&rest[..start]);
        rest = &rest[start + 4 + end + 3..];
    }
    kept.push_str(rest);
    kept.trim().is_empty()
}

fn join(host: &str, pr: Conversation, threads: Threads) -> Value {
    let actors = &threads.actors;
    let mut stats: HashMap<String, serde_json::Map<String, Value>> = HashMap::new();
    for commit in &pr.commits {
        let mut entry = serde_json::Map::new();
        if !commit["additions"].is_null() {
            entry.insert("additions".into(), commit["additions"].clone());
            entry.insert("deletions".into(), commit["deletions"].clone());
        }
        if !commit["changedFiles"].is_null() {
            entry.insert("changedFiles".into(), commit["changedFiles"].clone());
        }
        if let Some(oid) = commit["oid"].as_str() {
            stats.insert(oid.to_owned(), entry);
        }
    }
    let source = if threads.commits.is_empty() {
        &pr.commits
    } else {
        &threads.commits
    };
    let commits: Vec<Value> = source
        .iter()
        .map(|commit| {
            let mut commit = commit.clone();
            let oid = commit["oid"].as_str().unwrap_or_default().to_owned();
            if let (Some(object), Some(stats)) = (commit.as_object_mut(), stats.get(&oid)) {
                object.extend(stats.clone());
            }
            if let Some(authors) = commit["authors"].as_array() {
                commit["authors"] = json!(
                    authors
                        .iter()
                        .map(|a| actors.with_avatar(a, host))
                        .collect::<Vec<_>>()
                );
            }
            commit
        })
        .collect();
    let comment_count = pr.comments.len() as u64 + threads.comment_count;
    let mut comments: Vec<Value> = pr
        .comments
        .into_iter()
        .chain(threads.comments)
        .map(|mut comment| {
            let id = comment["id"].as_str().unwrap_or_default().to_owned();
            let dismissed = comment["kind"] == "review"
                && comment["reviewState"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("DISMISSED"))
                && renders_empty(comment["body"].as_str().unwrap_or_default());
            if dismissed && let Some(reason) = threads.dismissals.get(&id) {
                comment["body"] = json!(reason);
            }
            comment["author"] = actors.with_avatar(&comment["author"], host);
            if comment["reactions"].is_null() {
                comment["reactions"] = threads
                    .reactions_by_id
                    .get(&id)
                    .cloned()
                    .unwrap_or(json!([]));
            }
            if let Some(edited) = threads.edited_at_by_id.get(&id) {
                comment["editedAt"] = json!(edited);
            }
            comment
        })
        .collect();
    comments.sort_by(|a, b| created_at(a).cmp(created_at(b)));
    let review_threads: Vec<Value> = threads
        .review_threads
        .into_iter()
        .map(|mut thread| {
            if let Some(list) = thread["comments"].as_array() {
                thread["comments"] = json!(
                    list.iter()
                        .map(|c| {
                            let mut c = c.clone();
                            c["author"] = actors.with_avatar(&c["author"], host);
                            c
                        })
                        .collect::<Vec<_>>()
                );
            }
            thread
        })
        .collect();
    json!({
        "author": actors.with_avatar(&pr.author, host),
        "reviewers": threads.reviewers,
        "comments": comments,
        "commentCount": comment_count,
        "commentsTruncated": pr.truncated || threads.truncated,
        "reviewThreadsTruncated": threads.review_threads_truncated,
        "reviewThreads": review_threads,
        "commits": commits,
        "reactions": threads.reactions,
    })
}

/// `activity`: held a minute per pull request.
pub async fn activity(state: &SharedState, reference: &Ref) -> Result<Value, Value> {
    let project = github_project(state, reference).await?;
    let key = super::pr_reads::ref_key(
        &project.project_id,
        Some(&project.host),
        &project.repository,
        reference.number,
    );
    let now = crate::time::now_ms();
    if let Some((at, value)) = cache().lock().expect("activity cache").get(&key).cloned()
        && now - at < ACTIVITY_TTL_MS
    {
        return Ok(value);
    }
    let settings = crate::forge::settings(state);
    let (pr, threads) = tokio::join!(
        conversation(&settings, &project, reference.number),
        threads(&settings, &project, reference.number)
    );
    let threads = match threads {
        Ok(threads) => Ok(threads),
        Err(error)
            if !matches!(
                error.tag(),
                "GitHubApiRateLimitError" | "SourceControlRateLimitPausedError"
            ) =>
        {
            Ok(Threads::unread())
        }
        Err(error) => Err(error),
    };
    let value = match (pr, threads) {
        (Ok(pr), Ok(threads)) => join(&project.host, pr, threads),
        (Err(error), _) | (_, Err(error)) => {
            return Err(github_failure(
                "activity",
                "getChangeRequestActivity",
                &error,
            ));
        }
    };
    cache()
        .lock()
        .expect("activity cache")
        .insert(key, (crate::time::now_ms(), value.clone()));
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_empty_ignores_html_comments() {
        assert!(renders_empty("  <!-- bot -->\n"));
        assert!(!renders_empty("<!-- a --> kept"));
        assert!(renders_empty(""));
    }

    #[test]
    fn guesses_avatars_only_for_user_logins() {
        assert_eq!(
            login_avatar_url("octocat", "github.com").as_deref(),
            Some("https://github.com/octocat.png?size=80")
        );
        assert_eq!(login_avatar_url("app[bot]", "github.com"), None);
    }
}
