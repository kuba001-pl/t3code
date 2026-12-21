//! `GraphQLResolver.aliased`: lookups of one operation that arrive together share one request,
//! each under its own `_<i>_` prefix, and a missing pull request fails only its own slice.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use super::{GitHubError, Request, api_urls, graphql_failure, normalize_host, send};

/// `STAT_ALIASES_PER_REQUEST`, the `batchN` every T3 batch runs under.
const PER_REQUEST: usize = 25;

/// One operation's document, split where `renderSlices` repeats it.
pub struct Template {
    pub kind: &'static str,
    pub name: &'static str,
    /// Declarations in order, `(name, type)`.
    pub variables: &'static [(&'static str, &'static str)],
    /// The root field, aliased `_<i>_<root>`.
    pub root: &'static str,
    /// What follows the root field, its `$variable` references prefixed per slice.
    pub body: &'static str,
    /// Fragments without variable references, rendered once after the operation.
    pub fragments: &'static str,
}

#[derive(Clone, Copy)]
pub enum Delay {
    /// `Effect.yieldNow`, the resolver default.
    Yield,
    /// `setDelay(SUMMARY_BATCH_WINDOW)`.
    Window,
}

type Reply = oneshot::Sender<Result<Value, GitHubError>>;

struct Slice {
    canonical: String,
    variables: Value,
    operations: Vec<String>,
    replies: Vec<Reply>,
}

#[derive(Default)]
struct Pending {
    slices: Vec<Slice>,
    entries: usize,
}

fn pending() -> &'static Mutex<HashMap<String, Pending>> {
    static PENDING: OnceLock<Mutex<HashMap<String, Pending>>> = OnceLock::new();
    PENDING.get_or_init(Default::default)
}

fn canonical(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let fields: Vec<String> = keys
                .into_iter()
                .map(|k| format!("{}:{}", Value::String(k.clone()), canonical(&map[k])))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

fn prefix_references(body: &str, prefix: &str) -> String {
    let mut out = String::with_capacity(body.len() + 16);
    for (i, part) in body.split('$').enumerate() {
        if i > 0 {
            out.push('$');
            out.push_str(prefix);
        }
        out.push_str(part);
    }
    out
}

/// `renderSlices`.
pub fn render(template: &Template, count: usize) -> String {
    let prefixes: Vec<String> = (0..count).map(|i| format!("_{i}_")).collect();
    let mut out = format!("{} {}", template.kind, template.name);
    if !template.variables.is_empty() {
        out.push('(');
        for prefix in &prefixes {
            for (name, kind) in template.variables {
                out.push_str(&format!("${prefix}{name}:{kind}"));
            }
        }
        out.push(')');
    }
    out.push('{');
    for prefix in &prefixes {
        out.push_str(&format!(
            "{prefix}{root}:{root}{body}",
            root = template.root,
            body = prefix_references(template.body, prefix)
        ));
    }
    out.push('}');
    out.push_str(template.fragments);
    out
}

/// One lookup through the batch: the slice's `data` (`{root: ...}`), or how its slice failed.
pub async fn request(
    settings: &Value,
    host: &str,
    operation: &str,
    template: &'static Template,
    delay: Delay,
    variables: Value,
) -> Result<Value, GitHubError> {
    let key = format!("{}\u{0}{}", template.name, normalize_host(host));
    let canonical = canonical(&variables);
    let (tx, rx) = oneshot::channel();
    let leader = {
        let mut all = pending().lock().expect("aliased batches");
        let leader = !all.contains_key(&key);
        let batch = all.entry(key.clone()).or_default();
        match batch.slices.iter_mut().find(|s| s.canonical == canonical) {
            Some(slice) => {
                slice.replies.push(tx);
                slice.operations.push(operation.to_owned());
            }
            None => batch.slices.push(Slice {
                canonical,
                variables,
                operations: vec![operation.to_owned()],
                replies: vec![tx],
            }),
        }
        batch.entries += 1;
        leader
    };
    if leader {
        match delay {
            Delay::Yield => tokio::task::yield_now().await,
            Delay::Window => tokio::time::sleep(Duration::from_millis(10)).await,
        }
        loop {
            let taken = {
                let mut all = pending().lock().expect("aliased batches");
                match all.get_mut(&key) {
                    None => None,
                    Some(batch) if batch.entries <= PER_REQUEST => all.remove(&key),
                    Some(batch) => {
                        // `batchN`: the first entries go now, the rest in a later request.
                        let mut first = Pending::default();
                        while first.entries < PER_REQUEST && !batch.slices.is_empty() {
                            let slice = batch.slices.remove(0);
                            first.entries += slice.replies.len();
                            batch.entries -= slice.replies.len();
                            first.slices.push(slice);
                        }
                        Some(first)
                    }
                }
            };
            let Some(batch) = taken else { break };
            run(settings, host, operation, template, batch, false).await;
        }
    }
    rx.await.unwrap_or_else(|_| {
        Err(GitHubError::Request {
            host: normalize_host(host),
            operation: operation.to_owned(),
            detail: "batched request dropped".into(),
        })
    })
}

/// Every lookup in one request a user is waiting on (`batchN` of their count, `allowReserve`);
/// the first slice that failed fails them all.
pub async fn request_all(
    settings: &Value,
    host: &str,
    operation: &str,
    template: &Template,
    lookups: Vec<Value>,
) -> Result<Vec<Value>, GitHubError> {
    let mut batch = Pending::default();
    let mut answers = Vec::new();
    for variables in lookups {
        let (tx, rx) = oneshot::channel();
        batch.slices.push(Slice {
            canonical: String::new(),
            variables,
            operations: vec![operation.to_owned()],
            replies: vec![tx],
        });
        answers.push(rx);
    }
    run(settings, host, operation, template, batch, true).await;
    let mut out = Vec::new();
    for answer in answers {
        out.push(answer.await.expect("run answers every slice")?);
    }
    Ok(out)
}

async fn run(
    settings: &Value,
    host: &str,
    operation: &str,
    template: &Template,
    batch: Pending,
    interactive: bool,
) {
    let mut variables = Map::new();
    for (i, slice) in batch.slices.iter().enumerate() {
        if let Some(fields) = slice.variables.as_object() {
            for (name, value) in fields {
                variables.insert(format!("_{i}_{name}"), value.clone());
            }
        }
    }
    let (_, url) = api_urls(host);
    let answer = send(
        settings,
        Request {
            host,
            operation,
            method: reqwest::Method::POST,
            url,
            body: Some(json!({
                "query": render(template, batch.slices.len()),
                "variables": variables,
            })),
            interactive,
            graphql: true,
            accept: None,
        },
    )
    .await;
    let answer = match answer {
        Ok(answer) => answer,
        Err(error) => {
            for slice in batch.slices {
                for reply in slice.replies {
                    let _ = reply.send(Err(error.clone()));
                }
            }
            return;
        }
    };
    let prefixes: Vec<String> = (0..batch.slices.len()).map(|i| format!("_{i}_")).collect();
    let mut slice_errors: Vec<Vec<Value>> = vec![Vec::new(); prefixes.len()];
    let mut whole: Option<GitHubError> = None;
    let errors = answer.body["errors"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    for error in &errors {
        let index = error["path"][0]
            .as_str()
            .and_then(|key| prefixes.iter().position(|p| key.starts_with(p.as_str())));
        let Some(index) = index else {
            whole = Some(graphql_failure(host, operation, &answer, &errors));
            break;
        };
        let mut error = error.clone();
        let key = error["path"][0].as_str().unwrap_or_default()[prefixes[index].len()..].to_owned();
        error["path"][0] = json!(key);
        slice_errors[index].push(error);
    }
    let data = &answer.body["data"];
    for (i, slice) in batch.slices.into_iter().enumerate() {
        let result = match &whole {
            Some(error) => Err(error.clone()),
            None if !slice_errors[i].is_empty() => Err(graphql_failure(
                host,
                &slice.operations[0],
                &answer,
                &slice_errors[i],
            )),
            None if data.is_null() => Ok(Value::Null),
            None => {
                let mut out = Map::new();
                if let Some(value) = data.get(format!("{}{}", prefixes[i], template.root)) {
                    out.insert(template.root.to_owned(), value.clone());
                }
                Ok(Value::Object(out))
            }
        };
        for reply in slice.replies {
            let _ = reply.send(result.clone());
        }
    }
}

pub const SUMMARY_FIELDS: &str = "fragment PullRequestSummaryFields on PullRequest{number title url state isDraft mergeable reviewDecision additions deletions changedFiles updatedAt mergedAt closedAt headRefName baseRefName author{__typename login avatarUrl...on User{name}}latestReviews(first:20){nodes{state isMinimized author{__typename login}}}commits(last:1){nodes{commit{statusCheckRollup{state}}}}}";

const PULL_REQUEST_LOOKUP: &[(&str, &str)] = &[
    ("owner", "String!"),
    ("name", "String!"),
    ("number", "Int!"),
];

pub static SUMMARY: Template = Template {
    kind: "query",
    name: "PullRequestSummary",
    variables: PULL_REQUEST_LOOKUP,
    root: "repository",
    body: "(owner:$owner name:$name){pullRequest(number:$number){...PullRequestSummaryFields}}",
    fragments: SUMMARY_FIELDS,
};

pub static SUMMARY_WITH_STACKS: Template = Template {
    kind: "query",
    name: "PullRequestSummaryWithStacks",
    variables: PULL_REQUEST_LOOKUP,
    root: "repository",
    body: "(owner:$owner name:$name){pullRequest(number:$number){...PullRequestSummaryFields stack{number size baseRefName}stackEntry{position}}}",
    fragments: SUMMARY_FIELDS,
};

pub static STATS: Template = Template {
    kind: "query",
    name: "PullRequestStats",
    variables: PULL_REQUEST_LOOKUP,
    root: "repository",
    body: "(owner:$owner name:$name){pullRequest(number:$number){additions deletions}}",
    fragments: "",
};

pub static WATCH_FINGERPRINT: Template = Template {
    kind: "query",
    name: "PullRequestWatchFingerprint",
    variables: &[
        ("owner", "String!"),
        ("name", "String!"),
        ("number", "Int!"),
        ("mergeQueue", "Boolean!"),
    ],
    root: "repository",
    body: "(owner:$owner name:$name){pullRequest(number:$number){state mergeable headRefOid comments(first:100 orderBy:{field:UPDATED_AT direction:DESC}){totalCount nodes{lastEditedAt}}reviews(last:100){totalCount nodes{lastEditedAt}}reviewThreads{totalCount}mergeQueueRemovals:timelineItems(itemTypes:[REMOVED_FROM_MERGE_QUEUE_EVENT])@include(if:$mergeQueue){filteredCount}commits(last:1){nodes{commit{statusCheckRollup{contexts{checkRunCountsByState{state count}statusContextCountsByState{state count}}}}}}}}",
    fragments: "",
};

pub static STACK_MEMBERSHIP: Template = Template {
    kind: "query",
    name: "PullRequestStackMembership",
    variables: PULL_REQUEST_LOOKUP,
    root: "repository",
    body: "(owner:$owner name:$name){pullRequest(number:$number){stack{number size baseRefName}stackEntry{position}}}",
    fragments: "",
};

pub static BRANCH_ACCESS: Template = Template {
    kind: "query",
    name: "PullRequestBranchAccess",
    variables: PULL_REQUEST_LOOKUP,
    root: "repository",
    body: "(owner:$owner name:$name){pullRequest(number:$number){headRepository{viewerPermission}maintainerCanModify}}",
    fragments: "",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_slices_like_t3() {
        assert_eq!(
            render(&SUMMARY_WITH_STACKS, 1),
            format!(
                "query PullRequestSummaryWithStacks($_0_owner:String!$_0_name:String!$_0_number:Int!){{_0_repository:repository(owner:$_0_owner name:$_0_name){{pullRequest(number:$_0_number){{...PullRequestSummaryFields stack{{number size baseRefName}}stackEntry{{position}}}}}}}}{SUMMARY_FIELDS}"
            )
        );
        assert_eq!(
            render(&STATS, 2),
            "query PullRequestStats($_0_owner:String!$_0_name:String!$_0_number:Int!$_1_owner:String!$_1_name:String!$_1_number:Int!){_0_repository:repository(owner:$_0_owner name:$_0_name){pullRequest(number:$_0_number){additions deletions}}_1_repository:repository(owner:$_1_owner name:$_1_name){pullRequest(number:$_1_number){additions deletions}}}"
        );
        assert_eq!(
            canonical(&json!({"b": 1, "a": [{"d": 2, "c": "x"}]})),
            r#"{"a":[{"c":"x","d":2}],"b":1}"#
        );
    }
}
