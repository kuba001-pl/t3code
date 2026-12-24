//! Pull requests read and changed through another machine trusted with them ("Pull request
//! sharing", `pullRequestRouting.ts`). Credentials stay on their machines: a request only goes to
//! one that is signed in to the same host with the same account.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::join_all;
use serde_json::{Value, json};
use t3_client::t3_protocol::shell::ServerKey;
use t3_client::{CallError, Client};
use tokio::time::timeout;

use super::Session;
use crate::environments::Sharing;
use crate::i18n::t;

const READS: [&str; 12] = [
    "pullRequests.summary",
    "pullRequests.stack",
    "pullRequests.detail",
    "pullRequests.preview",
    "pullRequests.checks",
    "pullRequests.activity",
    "pullRequests.threadComments",
    "pullRequests.diffFileContents",
    "pullRequests.filesViewed",
    "pullRequests.changeBreakdown",
    "pullRequests.reviewerCandidates",
    "pullRequests.labelCandidates",
];

/// Review guides are not among them: every server keeps its own.
const WRITES: [&str; 11] = [
    "pullRequests.setFilesViewed",
    "pullRequests.runAction",
    "pullRequests.update",
    "pullRequests.comment",
    "pullRequests.updateComment",
    "pullRequests.submitReview",
    "pullRequests.replyToThread",
    "pullRequests.setReaction",
    "pullRequests.setThreadResolution",
    "pullRequests.requestReviewers",
    "pullRequests.setLabels",
];

const INVALIDATE: &str = "pullRequests.invalidate";
const VIEWED: &str = "pullRequests.setFilesViewed";
const PROBE: Duration = Duration::from_secs(2);
const READ: Duration = Duration::from_secs(30);
const REMEMBERED: usize = 256;

type Answer = Result<Value, CallError>;

/// Which machines answered for a pull request, so a change can tell them to read it again.
pub(super) struct Used {
    origin: ServerKey,
    reference: Value,
    targets: Vec<ServerKey>,
}

pub(super) type Memory = Arc<Mutex<VecDeque<Used>>>;

#[derive(Clone)]
struct Other {
    key: ServerKey,
    client: Client,
    local: bool,
    writes: bool,
    checks: bool,
}

/// A machine's client whose pull request calls may go through the machines sharing theirs.
#[derive(Clone)]
pub struct PullClient {
    key: ServerKey,
    origin: Client,
    local: bool,
    others: Vec<Other>,
    memory: Memory,
}

impl Session {
    pub fn pull_client(&self, server: ServerKey) -> Option<PullClient> {
        let machine = self.machine(server);
        let source = machine.saved.sharing();
        let others = self.machines.iter().filter_map(|other| {
            let target = other.saved.sharing();
            let trusted = source != Sharing::Off && target != Sharing::Off;
            if other.key == server || !trusted || !other.saved.enabled || !other.is_connected() {
                return None;
            }
            Some(Other {
                key: other.key,
                client: other.client()?.clone(),
                local: other.is_local(),
                writes: source == Sharing::ReadWrite && target == Sharing::ReadWrite,
                checks: other.supports("pullRequestChecks"),
            })
        });
        Some(PullClient {
            key: server,
            origin: machine.client()?.clone(),
            local: machine.is_local(),
            others: others.collect(),
            memory: self.pull_memory.clone(),
        })
    }
}

fn same(one: &Value, other: &Value, field: &str) -> bool {
    match (one[field].as_str(), other[field].as_str()) {
        (Some(one), Some(other)) => one.eq_ignore_ascii_case(other),
        _ => false,
    }
}

/// `matchesReference`
fn matches(reference: &Value, filter: &Value) -> bool {
    reference["projectId"] == filter["projectId"]
        && reference["number"] == filter["number"]
        && same(reference, filter, "repository")
        && (filter["host"].is_null() || same(reference, filter, "host"))
}

/// The fields of a `PullRequestRef` in a request, `None` when it names no pull request.
fn reference_of(input: &Value) -> Option<Value> {
    let mut reference = json!({
        "projectId": input["projectId"].as_str()?,
        "repository": input["repository"].as_str()?,
        "number": input["number"].as_u64()?,
    });
    if let Some(host) = input["host"].as_str() {
        reference["host"] = json!(host);
    }
    Some(reference)
}

fn with(input: &Value, fields: &[(&str, Value)]) -> Value {
    let mut input = input.clone();
    for (field, value) in fields {
        input[*field] = value.clone();
    }
    input
}

/// `rejectedBeforeDispatch`: nothing was changed yet, so another machine may try.
fn untouched(error: &CallError) -> bool {
    match error {
        CallError::Closed => true,
        CallError::Failed(error) => serde_json::to_value(error).is_ok_and(|error| {
            error["_tag"] == "PullRequestOperationError" && error["operation"] == "routeIdentity"
        }),
        _ => false,
    }
}

async fn within(call: impl Future<Output = Answer>) -> Answer {
    timeout(READ, call).await.unwrap_or_else(|_| {
        let error = json!({
            "_tag": "EnvironmentRpcUnavailableError",
            "message": t("The environment did not respond to the PR request."),
        });
        Err(CallError::Failed(Box::new(
            t3_client::t3_protocol::errors::RpcError::Other(error),
        )))
    })
}

async fn probe(client: &Client, method: &str, input: &Value) -> Option<Value> {
    let answer = timeout(PROBE, client.call::<Value>(method, input)).await;
    answer.ok()?.ok().filter(Value::is_object)
}

impl PullClient {
    pub async fn call(&self, method: &'static str, input: Value) -> Answer {
        if method == INVALIDATE {
            return self.invalidate(input).await;
        }
        let read = READS.contains(&method);
        let Some(reference) = reference_of(&input).filter(|_| read || WRITES.contains(&method))
        else {
            return self.origin.call(method, input).await;
        };
        if !read {
            let answer = self.routed(method, &input, &reference, None).await;
            // Some of the files may have been marked before it failed.
            if answer.is_ok() || method == VIEWED {
                self.changed(method, &reference).await;
            }
            return answer;
        }
        if self.others.is_empty() {
            return self.origin.call(method, input).await;
        }
        let strict = with(&input, &[("allowStale", json!(false))]);
        let failed = if self.local {
            match within(self.origin.call(method, &strict)).await {
                Ok(answer) => return Ok(answer),
                Err(error) => Some(error),
            }
        } else {
            None
        };
        let answer = self.routed(method, &strict, &reference, failed).await;
        let stale = matches!(method, "pullRequests.summary" | "pullRequests.detail");
        if answer.is_err() && stale && input["allowStale"] != false {
            return self.origin.call(method, input).await;
        }
        answer
    }

    /// `routedRequest`: machines on this computer first, the pull request's own one last to read
    /// and before the remote ones to change. `failed` is its answer when it was already asked.
    async fn routed(
        &self,
        method: &'static str,
        input: &Value,
        reference: &Value,
        mut failed: Option<CallError>,
    ) -> Answer {
        let read = READS.contains(&method);
        let ask = |input: Value| async move {
            let call = self.origin.call(method, input);
            if read { within(call).await } else { call.await }
        };
        let others: Vec<&Other> = (self.others.iter())
            .filter(|other| {
                (read || other.writes) && (method != "pullRequests.checks" || other.checks)
            })
            .collect();
        let identity = if others.is_empty() {
            None
        } else {
            probe(&self.origin, "pullRequests.routing", reference).await
        };
        let Some(identity) = identity else {
            return match failed {
                Some(error) => Err(error),
                None => ask(input.clone()).await,
            };
        };
        let guarded = with(
            input,
            &[
                ("host", identity["host"].clone()),
                ("expectedAccountId", identity["accountId"].clone()),
            ],
        );
        // What was asked for already carries no account when this machine answers a read itself.
        let own = if read { input.clone() } else { guarded.clone() };
        let (near, far): (Vec<&Other>, Vec<&Other>) = others.into_iter().partition(|o| o.local);
        let mut order: Vec<Option<&Other>> = near.into_iter().map(Some).collect();
        if read {
            order.extend(far.into_iter().map(Some));
            order.push(None);
        } else {
            order.insert(if self.local { 0 } else { order.len() }, None);
            order.extend(far.into_iter().map(Some));
        }
        for (index, candidate) in order.iter().enumerate() {
            let answer = match candidate {
                None => match failed.take() {
                    Some(error) => Err(error),
                    None => ask(own.clone()).await,
                },
                Some(other) => {
                    let host = json!({ "host": identity["host"] });
                    let theirs = probe(&other.client, "pullRequests.routingIdentity", &host).await;
                    let trusted = theirs.is_some_and(|theirs| {
                        theirs["provider"] == identity["provider"]
                            && theirs["accountId"] == identity["accountId"]
                            && same(&theirs, &identity, "host")
                    });
                    if !trusted {
                        continue;
                    }
                    let call = other.client.call(method, &guarded);
                    if read { within(call).await } else { call.await }
                }
            };
            match answer {
                Ok(answer) => {
                    let known = with(reference, &[("host", identity["host"].clone())]);
                    self.remember(known, candidate.map_or(self.key, |other| other.key));
                    return Ok(match candidate {
                        None => answer,
                        Some(_) => self.presented(method, answer, reference, &identity),
                    });
                }
                Err(error) => {
                    let next = index + 1 < order.len() && (read || untouched(&error));
                    if !next {
                        return Err(error);
                    }
                    if candidate.is_none() {
                        failed = Some(error);
                    }
                }
            }
        }
        match failed {
            Some(error) => Err(error),
            None => ask(own).await,
        }
    }

    /// Another machine's answer as the pull request's own one would give it, which also hears the
    /// state that was seen.
    fn presented(
        &self,
        method: &str,
        mut answer: Value,
        reference: &Value,
        identity: &Value,
    ) -> Value {
        if answer["state"].is_string() {
            let mut seen = json!({ "reference": reference, "state": answer["state"] });
            if answer["isDraft"].is_boolean() {
                seen["isDraft"] = answer["isDraft"].clone();
            }
            let origin = self.origin.clone();
            drop(tokio::spawn(async move {
                let report = origin.call::<Value>("pullRequests.reportState", seen);
                let _ = timeout(Duration::from_secs(5), report).await;
            }));
        }
        if answer["projectId"].is_string() {
            answer["projectId"] = reference["projectId"].clone();
            if method == "pullRequests.detail" {
                answer["projectTitle"] = identity["projectTitle"].clone();
                answer["workspaceRoot"] = identity["workspaceRoot"].clone();
            }
        }
        answer
    }

    fn remember(&self, reference: Value, target: ServerKey) {
        let mut memory = self.memory.lock().unwrap_or_else(PoisonError::into_inner);
        let known = (memory.iter_mut())
            .find(|used| used.origin == self.key && matches(&used.reference, &reference));
        match known {
            Some(used) if used.targets.contains(&target) => {}
            Some(used) => used.targets.push(target),
            None => {
                memory.truncate(REMEMBERED - 1);
                memory.push_front(Used {
                    origin: self.key,
                    reference,
                    targets: vec![target],
                });
            }
        }
    }

    /// The machines that answered for a pull request (for any of them without one), and as which.
    fn readers(&self, reference: Option<&Value>) -> Vec<(ServerKey, Value)> {
        let memory = self.memory.lock().unwrap_or_else(PoisonError::into_inner);
        let mut readers: Vec<(ServerKey, Value)> = Vec::new();
        for used in memory.iter().filter(|used| used.origin == self.key) {
            if reference.is_some_and(|reference| !matches(&used.reference, reference)) {
                continue;
            }
            let own = reference.is_some().then_some(self.key);
            for target in used.targets.iter().copied().chain(own) {
                if !readers.iter().any(|(key, _)| *key == target) {
                    readers.push((target, used.reference.clone()));
                }
            }
        }
        readers
    }

    /// A machine that stopped sharing is no longer told anything.
    async fn tell(&self, target: ServerKey, inputs: Vec<Value>) {
        let client = if target == self.key {
            &self.origin
        } else if let Some(other) = self.others.iter().find(|other| other.key == target) {
            &other.client
        } else {
            return;
        };
        join_all(inputs.into_iter().map(|input| {
            timeout(
                Duration::from_secs(1),
                client.call::<Value>(INVALIDATE, input),
            )
        }))
        .await;
    }

    async fn invalidate(&self, input: Value) -> Answer {
        let answer = self.origin.call(INVALIDATE, &input).await?;
        let reference = input.get("reference").filter(|it| it.is_object());
        let readers = self.readers(reference);
        join_all(readers.into_iter().map(|(target, known)| {
            let input = match reference {
                Some(_) => with(&input, &[("reference", known)]),
                None => input.clone(),
            };
            self.tell(target, vec![input])
        }))
        .await;
        Ok(answer)
    }

    /// After a change, everyone who read the pull request reads it again.
    async fn changed(&self, method: &str, reference: &Value) {
        let readers = self.readers(Some(reference));
        join_all(readers.into_iter().map(|(target, known)| {
            let inputs = if method == VIEWED {
                vec![json!({ "reference": known, "filesViewedOnly": true })]
            } else {
                vec![json!({ "reference": known }), json!({})]
            };
            self.tell(target, inputs)
        }))
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reference_matches_whatever_its_case_and_with_or_without_a_host() {
        let known =
            json!({"projectId": "p", "repository": "Acme/Web", "number": 7, "host": "github.com"});
        let asked = json!({"projectId": "p", "repository": "acme/web", "number": 7, "action": "x"});
        assert!(matches(&known, &reference_of(&asked).unwrap()));
        let elsewhere = with(&asked, &[("host", json!("ghe.acme.dev"))]);
        assert!(!matches(&known, &reference_of(&elsewhere).unwrap()));
        assert!(reference_of(&json!({"projectId": "p"})).is_none());
    }
}
