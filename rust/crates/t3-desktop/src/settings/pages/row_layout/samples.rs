//! The sample threads of the row layout editor (`threadRowPreviewThreads.ts`): eight fixed
//! examples that cover every status, or a random mix.

use serde_json::{Value, json};
use t3_client::t3_protocol::shell::{ProjectShell, ServerKey, ThreadShell};

use crate::i18n::{Word, t};
use crate::time;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Working,
    Waiting,
    Input,
    Approval,
    Failed,
    Done,
    Woke,
    Idle,
}

impl Status {
    fn runs(self) -> bool {
        matches!(
            self,
            Self::Working | Self::Waiting | Self::Input | Self::Approval
        )
    }
}

struct Spec {
    title: usize,
    status: Status,
    /// On the second of the two projects.
    site: bool,
    branch: Option<&'static str>,
    pull_request: Option<(u32, &'static str, bool)>,
    issues: usize,
    minutes: i64,
    remote: bool,
    subagents: usize,
    pinned: bool,
}

pub struct Sample {
    pub thread: ThreadShell,
    pub project: ProjectShell,
    pub pinned: bool,
    pub remote: bool,
}

const TITLES: [Word; 8] = [
    Word::plain("Add dynamic workflows to mobile"),
    Word::plain("Quick question about the sidebar"),
    Word::plain("Fix the flaky deploy check"),
    Word::plain("Rename the settings sections"),
    Word::plain("Speed up the build cache"),
    Word::plain("Review the onboarding copy"),
    Word::plain("Upgrade the editor to the new API"),
    Word::plain("Find out why the sidebar jumps when the window is resized in split view"),
];

const BRANCHES: [&str; 5] = [
    "t3/mobile-workflows",
    "fix/deploy-check",
    "feature/settings-rename",
    "perf/build-cache",
    "fix/sidebar-jumps-when-the-window-is-resized-in-split-view",
];

fn examples() -> Vec<Spec> {
    let spec = |title, status, site, minutes| Spec {
        title,
        status,
        site,
        branch: None,
        pull_request: None,
        issues: 0,
        minutes,
        remote: false,
        subagents: 0,
        pinned: false,
    };
    vec![
        Spec {
            branch: Some(BRANCHES[0]),
            pull_request: Some((18642, "open", false)),
            issues: 2,
            pinned: true,
            ..spec(0, Status::Working, false, 4)
        },
        Spec {
            branch: Some(BRANCHES[2]),
            remote: true,
            ..spec(3, Status::Input, true, 12)
        },
        Spec {
            branch: Some(BRANCHES[1]),
            pull_request: Some((18630, "merged", false)),
            issues: 1,
            ..spec(2, Status::Done, false, 35)
        },
        Spec {
            branch: Some(BRANCHES[3]),
            pull_request: Some((18660, "open", true)),
            remote: true,
            ..spec(6, Status::Approval, true, 50)
        },
        spec(5, Status::Woke, true, 180),
        Spec {
            branch: Some(BRANCHES[3]),
            issues: 3,
            remote: true,
            subagents: 2,
            ..spec(4, Status::Waiting, false, 9)
        },
        Spec {
            branch: Some(BRANCHES[4]),
            pull_request: Some((18501, "closed", false)),
            ..spec(7, Status::Failed, false, 300)
        },
        spec(1, Status::Idle, false, 2880),
    ]
}

/// Mulberry32, as the web's: one seed gives one mix.
struct Random(u32);

impl Random {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6d2b_79f5);
        let mut t = (self.0 ^ (self.0 >> 15)).wrapping_mul(self.0 | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        f64::from(t ^ (t >> 14)) / 4_294_967_296.
    }

    fn chance(&mut self, odds: f64) -> bool {
        self.next() < odds
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss
    )]
    fn below(&mut self, count: usize) -> usize {
        ((self.next() * count as f64) as usize).min(count - 1)
    }

    fn pick<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.below(values.len())]
    }
}

fn mixed(seed: u32) -> Vec<Spec> {
    const STATUSES: [Status; 9] = [
        Status::Working,
        Status::Waiting,
        Status::Input,
        Status::Approval,
        Status::Failed,
        Status::Done,
        Status::Woke,
        Status::Idle,
        Status::Idle,
    ];
    let mut random = Random(seed);
    // Each title once, in a random order.
    let mut titles: Vec<usize> = (0..TITLES.len()).collect();
    for last in (1..titles.len()).rev() {
        titles.swap(last, random.below(last + 1));
    }
    let build = |title: usize| {
        let status = random.pick(&STATUSES);
        Spec {
            title,
            status,
            site: !random.chance(0.6),
            branch: random.chance(0.7).then(|| random.pick(&BRANCHES)),
            pull_request: random.chance(0.5).then(|| {
                let number = 18000 + u32::try_from(random.below(900)).unwrap_or_default();
                let state = random.pick(&["open", "open", "merged", "closed"]);
                (number, state, random.chance(0.2))
            }),
            issues: if random.chance(0.4) {
                1 + random.below(3)
            } else {
                0
            },
            // A run in progress started minutes ago; anything else may be days old.
            minutes: if status.runs() {
                1 + i64::try_from(random.below(45)).unwrap_or_default()
            } else {
                2 + i64::try_from(random.below(4000)).unwrap_or_default()
            },
            remote: random.chance(0.4),
            subagents: if status == Status::Waiting {
                1 + random.below(3)
            } else {
                0
            },
            pinned: random.chance(0.15),
        }
    };
    titles.into_iter().map(build).collect()
}

fn project(site: bool, server: ServerKey) -> Option<ProjectShell> {
    let (id, title, text, color) = if site {
        ("preview-project-site", "website", "WS", "emerald")
    } else {
        ("preview-project-app", "t3code", "T3", "blue")
    };
    let mut project: ProjectShell = serde_json::from_value(json!({
        "id": id,
        "title": title,
        "workspaceRoot": format!("/preview/{id}"),
        "defaultModelSelection": null,
        // A monogram keeps the favicon from being looked up for a folder that doesn't exist.
        "projectIcon": { "kind": "monogram", "text": text, "color": color },
        "scripts": [],
        "createdAt": "2026-01-01T00:00:00.000Z",
        "updatedAt": "2026-01-01T00:00:00.000Z",
    }))
    .ok()?;
    project.server = server;
    Some(project)
}

fn sample(
    index: usize,
    spec: &Spec,
    provider: &str,
    server: ServerKey,
    now_ms: i64,
) -> Option<Sample> {
    let at = |minutes: i64| time::iso_from_ms(now_ms - minutes * 60_000);
    let project = project(spec.site, server)?;
    let title = TITLES[spec.title].shown();
    let (id, run) = (
        format!("preview-thread-{index}"),
        format!("preview-run-{index}"),
    );
    let runs = spec.status.runs();
    let ran = spec.status != Status::Idle || spec.minutes < 600;
    // Seen after the run ended, except where the status needs the run to be unseen.
    let unseen = matches!(spec.status, Status::Done | Status::Failed | Status::Woke);
    let asks = matches!(spec.status, Status::Input | Status::Approval);
    let status = if runs {
        "running"
    } else if spec.status == Status::Failed {
        "failed"
    } else {
        "completed"
    };
    let pull_requests: Vec<Value> = (spec.pull_request.iter())
        .map(|(number, state, draft)| {
            json!({
                "host": "github.com",
                "repository": "pingdotgg/t3code",
                "number": number,
                "url": format!("https://github.com/pingdotgg/t3code/pull/{number}"),
                "source": "manual",
                "linkedAt": at(spec.minutes),
                "snapshot": {
                    "state": state,
                    "title": title,
                    "headBranch": spec.branch.unwrap_or("main"),
                    "baseBranch": "main",
                    "isDraft": draft,
                    "updatedAt": at(spec.minutes),
                    "syncedAt": at(spec.minutes),
                },
                "stack": null,
            })
        })
        .collect();
    let issues: Vec<Value> = (41..41 + spec.issues)
        .map(|number| {
            json!({
                "tracker": "github",
                "host": "github.com",
                "scope": "pingdotgg/t3code",
                "key": number.to_string(),
                "projectId": project.id,
                "url": format!("https://github.com/pingdotgg/t3code/issues/{number}"),
                "source": "manual",
                "linkedAt": at(spec.minutes),
                "displayKey": format!("#{number}"),
                "title": title,
            })
        })
        .collect();
    let tasks: Vec<Value> = (0..spec.subagents)
        .map(|task| json!({ "taskId": format!("preview-task-{index}-{task}"), "kind": "subagent" }))
        .collect();
    let mut thread = json!({
        "id": id,
        "projectId": project.id,
        "title": title,
        "providerInstanceId": provider,
        "modelSelection": { "instanceId": provider, "model": "preview" },
        "runtimeMode": "full-access",
        "interactionMode": "default",
        "branch": spec.branch,
        "worktreePath": null,
        "activeProviderThreadId": null,
        "lineage": { "rootThreadId": id, "parentThreadId": null, "relationshipToParent": null },
        "forkedFrom": null,
        "createdBy": "user",
        "creationSource": "web",
        "latestRunId": ran.then_some(&run),
        "activeRunId": runs.then_some(&run),
        "status": status,
        "latestRunStartedAt": at(spec.minutes),
        // Waiting counts from when the agent's own turn ended, while its subagents work on.
        "latestRunCompletedAt":
            (!runs || spec.status == Status::Waiting).then(|| at(spec.minutes)),
        "pendingBackgroundTasks": tasks,
        "lastError":
            (spec.status == Status::Failed).then_some("The build cache could not be restored."),
        "pendingRuntimeRequest": asks.then(|| json!({
            "id": format!("preview-request-{index}"),
            "kind": if spec.status == Status::Input { "user_input" } else { "dynamic_tool_call" },
            "createdAt": at(spec.minutes),
        })),
        "latestVisibleMessage": null,
        "latestUserMessageAt": at(spec.minutes),
        "hasActionableProposedPlan": false,
        "itemCount": 1,
        "visibleItemCount": 1,
        "createdAt": at(spec.minutes + 30),
        "updatedAt": at(spec.minutes),
        "archivedAt": null,
        "settledOverride": null,
        "settledAt": null,
        "lastVisitedAt": if unseen { at(spec.minutes + 5) } else { at((spec.minutes - 1).max(0)) },
        "deletedAt": null,
        "pullRequests": pull_requests,
        "issues": issues,
    });
    if runs {
        thread["activityRunStartedAt"] = json!(at(spec.minutes));
    }
    if spec.status == Status::Woke {
        thread["snoozedAt"] = json!(at(spec.minutes));
        thread["snoozedUntil"] = json!(at(2));
    }
    let mut thread: ThreadShell = serde_json::from_value(thread).ok()?;
    thread.server = server;
    Some(Sample {
        thread,
        project,
        pinned: spec.pinned,
        remote: spec.remote,
    })
}

/// The fixed examples, or the mix of a seed.
pub fn of(seed: Option<u32>, provider: &str, server: ServerKey, now_ms: i64) -> Vec<Sample> {
    let specs = seed.map_or_else(examples, mixed);
    (specs.iter().enumerate())
        .filter_map(|(index, spec)| sample(index, spec, provider, server, now_ms))
        .collect()
}

/// `Studio Mac`, the second computer of the samples.
pub fn second_machine() -> (&'static str, String) {
    ("laptop", t("Studio Mac").to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sample_reads_as_a_thread() {
        // A field the protocol misses would drop its sample without a word.
        assert_eq!(of(None, "codex", 0, 1_800_000_000_000).len(), 8);
        assert_eq!(of(Some(7), "codex", 0, 1_800_000_000_000).len(), 8);
    }
}
