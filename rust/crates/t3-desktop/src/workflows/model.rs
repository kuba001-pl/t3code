//! Runs, steps and questions as the page reads them, ported from
//! `packages/client-runtime/src/workflows.ts` and `workflowInbox.logic.ts`.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::i18n::t;
use crate::time::{format_duration, parse_iso_ms};

#[derive(Clone, Debug, Deserialize)]
pub struct Subject {
    pub kind: String,
    pub key: String,
    #[serde(default)]
    pub address: Value,
    #[serde(default)]
    pub title: String,
    pub url: Option<String>,
    pub state: Option<String>,
    /// Only a run's reference has one; a run's subject says nothing of where it stands.
    pub origin: Option<String>,
    #[serde(default)]
    pub steps: Vec<String>,
}

impl Subject {
    pub fn id(&self) -> String {
        format!("{}:{}", self.kind, self.key)
    }

    pub fn is_pull_request(&self) -> bool {
        self.kind == "pullRequest" && self.address["number"].is_u64()
    }

    pub fn is_issue(&self) -> bool {
        self.kind == "issue" && self.address["key"].is_string()
    }

    pub fn thread_id(&self) -> Option<&str> {
        (self.kind == "thread")
            .then(|| self.address["threadId"].as_str())
            .flatten()
    }

    pub fn pull_request(&self) -> Option<crate::pr_detail::PrRef> {
        let project = self.address["projectId"].as_str()?;
        crate::pr_detail::PrRef::from_url(project, self.url.as_deref()?)
            .filter(|_| self.is_pull_request())
    }

    /// What the Issues page lists for it, as far as the run knows.
    pub fn issue_entry(&self) -> Value {
        let mut entry = self.address.clone();
        entry["title"] = self.title.clone().into();
        entry["displayKey"] = self.label().into();
        entry["url"] = self.url.clone().into();
        entry
    }

    /// Whether it has a page of its own (`useOpenReferencePage`).
    pub fn has_page(&self) -> bool {
        self.is_pull_request() || self.is_issue()
    }

    pub fn opens_in_app(&self) -> bool {
        self.is_pull_request() || self.is_issue() || self.thread_id().is_some()
    }

    /// `workflowReferenceLabel`.
    pub fn label(&self) -> String {
        if self.is_pull_request() {
            return format!("#{}", self.address["number"]);
        }
        if self.is_issue() {
            let key = self.address["key"].as_str().unwrap_or_default();
            return if !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_digit()) {
                format!("#{key}")
            } else {
                key.to_owned()
            };
        }
        if !self.title.is_empty() {
            return self.title.clone();
        }
        self.url
            .as_deref()
            .and_then(|url| url::Url::parse(url).ok())
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_else(|| self.kind.clone())
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressStep {
    pub name: String,
    pub started_at: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Progress {
    pub done: usize,
    pub step: Option<ProgressStep>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub run_id: String,
    pub workflow: String,
    pub title: String,
    pub status: String,
    pub detail: Option<String>,
    #[serde(default)]
    pub result: Value,
    #[serde(default)]
    pub pauses: u64,
    #[serde(default)]
    pub retired: bool,
    pub resumes_at: Option<String>,
    pub parent_run_id: Option<String>,
    pub parent_step: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub subject: Option<Subject>,
    pub progress: Option<Progress>,
    pub started_at: String,
    pub updated_at: String,
    pub ended_at: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub name: String,
    pub kind: String,
    pub status: String,
    #[serde(default)]
    pub attempts: u64,
    pub detail: Option<String>,
    pub thread_id: Option<String>,
    pub environment_id: Option<String>,
    #[serde(default)]
    pub result: Value,
    pub said: Option<String>,
    pub ahead: Option<u64>,
    pub started_at: String,
    pub ended_at: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadTarget {
    pub thread_id: String,
    pub environment_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Question {
    pub run_id: String,
    pub name: String,
    #[serde(default)]
    pub request: Value,
    #[serde(default)]
    pub kind: String,
    pub asked_at: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AskKind {
    pub kind: String,
    pub label: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Summary {
    #[serde(default)]
    pub asks: Vec<AskKind>,
}

/// `WorkflowRunsSnapshot`.
#[derive(Clone, Debug, Default, Deserialize)]
pub struct Snapshot {
    pub workflows: Vec<Summary>,
    pub runs: Vec<Run>,
    pub questions: Vec<Question>,
    #[serde(default)]
    pub definition: Value,
}

/// `WorkflowRunDetail`.
#[derive(Clone, Debug, Deserialize)]
pub struct Detail {
    pub run: Run,
    pub steps: Vec<Step>,
    #[serde(default)]
    pub references: Vec<Subject>,
    #[serde(default)]
    pub questions: Vec<Question>,
    #[serde(default)]
    pub children: Vec<Run>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub value: String,
    pub description: Option<String>,
    pub require_reason: bool,
}

/// `WorkflowQuestionView`.
#[derive(Clone, Debug)]
pub struct QuestionView {
    pub title: String,
    pub choices: Vec<Choice>,
    pub body: Option<String>,
    pub links: Vec<(String, String)>,
}

fn text(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

impl Question {
    /// `workflowQuestionKey`.
    pub fn key(&self) -> String {
        serde_json::json!([self.run_id, self.name]).to_string()
    }

    /// `readWorkflowQuestion`: parts missing or of another shape are left out.
    pub fn view(&self) -> QuestionView {
        let list = |name: &str| self.request[name].as_array().cloned().unwrap_or_default();
        let details = list("choiceDetails");
        QuestionView {
            title: text(&self.request["title"]).unwrap_or_else(|| self.name.clone()),
            choices: list("choices")
                .iter()
                .filter_map(Value::as_str)
                .map(|value| {
                    let detail = details.iter().find(|detail| detail["value"] == value);
                    Choice {
                        value: value.to_owned(),
                        description: detail.and_then(|detail| text(&detail["description"])),
                        require_reason: detail
                            .is_some_and(|detail| detail["requireReason"] == true),
                    }
                })
                .collect(),
            body: text(&self.request["data"]["body"]),
            links: list("links")
                .iter()
                .filter_map(|link| {
                    let url = link["url"].as_str()?;
                    let web = url::Url::parse(url)
                        .is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
                    web.then_some((text(&link["label"])?, url.to_owned()))
                })
                .collect(),
        }
    }
}

/// `WorkflowRunNode`: a run, the runs it invoked in the order they started, and its questions.
#[derive(Clone, Debug)]
pub struct Node {
    pub run: Run,
    pub children: Vec<Node>,
    pub questions: Vec<Question>,
}

impl Node {
    fn needs_person(&self) -> bool {
        !self.questions.is_empty()
            || self.run.status == "paused"
            || self.children.iter().any(Self::needs_person)
    }

    /// The runs below this one, parents first.
    pub fn below(&self) -> Vec<&Node> {
        self.children
            .iter()
            .flat_map(|child| std::iter::once(child).chain(child.below()))
            .collect()
    }

    pub fn find(&self, run_id: &str) -> Option<&Node> {
        if self.run.run_id == run_id {
            return Some(self);
        }
        self.children.iter().find_map(|child| child.find(run_id))
    }

    /// `workflowRunInvolves`.
    pub fn involves(&self, workflow: &str) -> bool {
        self.run.workflow == workflow || self.children.iter().any(|child| child.involves(workflow))
    }

    fn first_question(&self) -> Option<&Question> {
        self.questions
            .first()
            .or_else(|| self.children.iter().find_map(Self::first_question))
    }
}

/// Every piece of work: what waits on a person, then what is under way, then what ended, each by
/// newest change (`groupWorkflowRuns` with `workflowRunLists(...).all`).
pub fn all_nodes(snapshot: &Snapshot) -> Vec<Node> {
    let listed: HashSet<&str> = snapshot
        .runs
        .iter()
        .map(|run| run.run_id.as_str())
        .collect();
    let mut below: HashMap<&str, Vec<&Run>> = HashMap::new();
    let mut roots = Vec::new();
    for run in &snapshot.runs {
        match run.parent_run_id.as_deref() {
            Some(parent) if listed.contains(parent) => below.entry(parent).or_default().push(run),
            _ => roots.push(run),
        }
    }
    fn node(run: &Run, below: &HashMap<&str, Vec<&Run>>, questions: &[Question]) -> Node {
        let mut children = below.get(run.run_id.as_str()).cloned().unwrap_or_default();
        children.sort_by(|a, b| a.started_at.cmp(&b.started_at));
        Node {
            run: run.clone(),
            children: children
                .into_iter()
                .map(|child| node(child, below, questions))
                .collect(),
            questions: questions
                .iter()
                .filter(|question| question.run_id == run.run_id)
                .cloned()
                .collect(),
        }
    }
    let mut nodes: Vec<Node> = roots
        .into_iter()
        .map(|run| node(run, &below, &snapshot.questions))
        .collect();
    let rank = |node: &Node| match (node.needs_person(), &node.run.ended_at) {
        (true, _) => 0,
        (false, None) => 1,
        (false, Some(_)) => 2,
    };
    nodes.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| b.run.updated_at.cmp(&a.run.updated_at))
    });
    nodes
}

/// The workflows that have run, busiest first, as the picker lists them.
pub fn workflow_names(snapshot: &Snapshot, nodes: &[Node]) -> Vec<String> {
    let mut names: Vec<&str> = Vec::new();
    for run in &snapshot.runs {
        if !names.contains(&run.workflow.as_str()) {
            names.push(&run.workflow);
        }
    }
    let rank = |name: &str| {
        let calm = || {
            nodes
                .iter()
                .filter(|node| node.run.workflow == name && !node.needs_person())
        };
        if calm().any(|node| node.run.ended_at.is_none()) {
            0
        } else if calm().next().is_some() {
            1
        } else {
            2
        }
    };
    names.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
    });
    names.into_iter().map(str::to_owned).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Input,
    Failed,
    Working,
    Quiet,
    Done,
}

/// `workflowRunState`: a run's state as one word.
pub fn run_state(node: &Node) -> (&'static str, Tone) {
    if !node.questions.is_empty() {
        return (t("Needs you"), Tone::Input);
    }
    let detail = node.run.detail.as_deref().unwrap_or_default();
    match node.run.status.as_str() {
        "paused" => (t("Paused"), Tone::Failed),
        "completed" => (
            crate::i18n::meaning(0xec64_197f_38b8_217c, "Done"),
            Tone::Done,
        ),
        "stopped" => (
            crate::i18n::meaning(0x68bb_d009_a6d1_b2d9, "Stopped"),
            Tone::Quiet,
        ),
        "skipped" => (
            crate::i18n::meaning(0x942c_f857_5f9f_220f, "Skipped"),
            Tone::Quiet,
        ),
        "cancelled" => (t("Cancelled"), Tone::Quiet),
        _ if node.children.iter().any(Node::needs_person) => (t("Needs you"), Tone::Input),
        "running" => (t("Working"), Tone::Working),
        _ if detail.starts_with("agent ") => (t("Working"), Tone::Working),
        _ if detail.starts_with("sleep ") => (t("Sleeping"), Tone::Quiet),
        _ if detail.starts_with("queue ") => (t("Queued"), Tone::Quiet),
        _ => (
            crate::i18n::meaning(0x5502_3ba0_bf45_e03e, "Waiting"),
            Tone::Quiet,
        ),
    }
}

fn first_line(text: &str) -> String {
    text.trim()
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// `workflowRunNow`: what a run is at right now.
pub fn run_now(node: &Node) -> String {
    let run = &node.run;
    let detail = run.detail.as_deref().unwrap_or_default().trim();
    if let Some(asked) = node.questions.first() {
        let question = asked.view().title;
        return match node.questions.len() - 1 {
            0 => tr!("Asks: {question}", question),
            more => tr!("Asks: {question} and {more} more", question, more),
        };
    }
    let below = node.below();
    match run.status.as_str() {
        "paused" if detail.is_empty() => t("A step failed").into(),
        "paused" => first_line(detail),
        "running" | "waiting" => {
            let holding = below
                .iter()
                .find(|child| !child.questions.is_empty() || child.run.status == "paused");
            if let Some(holding) = holding {
                return format!("{}: {}", holding.run.title, run_now(holding));
            }
            if run.status == "running" {
                return t("Running its own steps").into();
            }
            if let Some(step) = detail.strip_prefix("agent ") {
                return tr!("{step} is working", step);
            }
            if let Some(step) = detail.strip_prefix("sleep ") {
                return tr!("Sleeping at {step}", step);
            }
            if let Some(pool) = detail.strip_prefix("queue ") {
                return tr!("Queued for {pool}", pool);
            }
            let open: Vec<_> = below
                .iter()
                .filter(|child| child.run.ended_at.is_none())
                .collect();
            match open.as_slice() {
                [] if detail.is_empty() => {
                    crate::i18n::meaning(0x5502_3ba0_bf45_e03e, "Waiting").into()
                }
                [] => tr!("Waiting for {step}", step = detail),
                [only] => tr!("Runs {run}", run = only.run.title),
                many => tr!("{count} runs under way", count = many.len()),
            }
        }
        "completed" => match result_lines(&run.result).first() {
            None => crate::i18n::meaning(0x96e2_61ec_462a_e465, "Finished").into(),
            Some(line) => first_line(&line.text()),
        },
        _ if detail.is_empty() => t("Ended early").into(),
        _ => first_line(detail),
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResultLine {
    pub label: Option<String>,
    pub value: String,
}

impl ResultLine {
    pub fn text(&self) -> String {
        match &self.label {
            None => self.value.clone(),
            Some(label) => format!("{label}: {}", self.value),
        }
    }
}

/// `workflowResultLines`: a sentence, or the fields of an object.
pub fn result_lines(result: &Value) -> Vec<ResultLine> {
    let plain = |value: &Value| match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    match result {
        Value::Null => Vec::new(),
        Value::Object(fields) => fields
            .iter()
            .map(|(label, value)| ResultLine {
                label: Some(label.clone()),
                value: plain(value),
            })
            .collect(),
        other => vec![ResultLine {
            label: None,
            value: plain(other),
        }],
    }
}

const QUICK_STEP_MS: i64 = 1_000;

/// `WorkflowBeat`: a step that took time or involved someone.
#[derive(Clone, Debug)]
pub struct Beat {
    /// The step's kind, or `run` for a run it invoked.
    pub kind: String,
    pub name: String,
    pub status: String,
    pub attempts: u64,
    pub detail: Option<String>,
    pub result: Value,
    pub said: Option<String>,
    pub ahead: Option<u64>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub thread: Option<ThreadTarget>,
    pub child: Option<Run>,
    parallel: bool,
}

impl Beat {
    pub fn running(&self) -> bool {
        self.status == "running"
    }

    pub fn failed(&self) -> bool {
        self.status == "failed"
    }

    pub fn idle_kind(&self) -> bool {
        matches!(self.kind.as_str(), "sleep" | "wait" | "queue")
    }

    pub fn key(&self) -> String {
        format!("step:{}", self.name)
    }

    /// When it stops overlapping what starts after it: one under way never does.
    fn open_end(&self) -> i64 {
        if self.running() {
            i64::MAX
        } else {
            self.end_ms
        }
    }

    /// Told to the second while it counts: its tenths would only flicker.
    pub fn elapsed(&self) -> i64 {
        let elapsed = self.end_ms - self.start_ms;
        if self.running() {
            whole_seconds(elapsed)
        } else {
            elapsed
        }
    }
}

pub fn whole_seconds(ms: i64) -> i64 {
    ((ms as f64 / 1000.).round() as i64 * 1000).max(1000)
}

/// `WorkflowFeedRow`.
#[derive(Clone, Debug)]
pub enum Row {
    Beat(Box<Beat>),
    Quick {
        steps: Vec<Step>,
        start_ms: i64,
        end_ms: i64,
    },
    /// Steps under way at the same time, shown side by side.
    Together(Vec<Beat>),
}

impl Row {
    pub fn quick_key(&self) -> Option<String> {
        match self {
            Row::Quick { steps, .. } => Some(format!("quick:{}", steps.first()?.name)),
            _ => None,
        }
    }
}

/// `buildWorkflowTimeline` then `buildWorkflowFeed`.
pub fn feed(run: &Run, steps: &[Step], children: &[Run], now_ms: i64) -> Vec<Row> {
    let at = |iso: &str| parse_iso_ms(iso).unwrap_or(0);
    let by_step: HashMap<&str, &Run> = children
        .iter()
        .filter(|child| child.parent_run_id.as_deref() == Some(run.run_id.as_str()))
        .filter_map(|child| Some((child.parent_step.as_deref()?, child)))
        .collect();
    let now_ms = steps
        .iter()
        .map(|step| at(step.ended_at.as_deref().unwrap_or(&step.started_at)))
        .fold(now_ms.max(at(&run.started_at)), i64::max);
    let mut rows: Vec<Row> = Vec::new();
    let mut quick: Vec<Step> = Vec::new();
    let flush = |quick: &mut Vec<Step>, rows: &mut Vec<Row>| {
        let (Some(first), Some(last)) = (quick.first(), quick.last()) else {
            return;
        };
        let start_ms = at(&first.started_at);
        let end_ms = at(last.ended_at.as_deref().unwrap_or(&last.started_at));
        rows.push(Row::Quick {
            steps: std::mem::take(quick),
            start_ms,
            end_ms,
        });
    };
    for step in steps {
        // The wait that follows tells of an invoked run; the step that started it says nothing.
        if step.kind == "step"
            && step
                .name
                .strip_suffix("/start")
                .is_some_and(|name| by_step.contains_key(name))
        {
            continue;
        }
        let start_ms = at(&step.started_at);
        let end_ms = step.ended_at.as_deref().map_or(now_ms, at);
        let child = (step.kind == "wait")
            .then(|| by_step.get(step.name.as_str()).copied())
            .flatten();
        let is_beat = !matches!(step.kind.as_str(), "step" | "queue")
            || step.status != "completed"
            || step.attempts > 1
            || end_ms - start_ms >= QUICK_STEP_MS;
        if !is_beat {
            quick.push(step.clone());
            continue;
        }
        flush(&mut quick, &mut rows);
        rows.push(Row::Beat(Box::new(Beat {
            kind: if child.is_some() {
                "run".into()
            } else {
                step.kind.clone()
            },
            name: step.name.clone(),
            status: step.status.clone(),
            attempts: step.attempts,
            detail: step.detail.clone(),
            result: step.result.clone(),
            said: step.said.clone(),
            ahead: step.ahead,
            start_ms,
            end_ms: end_ms.max(start_ms),
            thread: step.thread_id.clone().map(|thread_id| ThreadTarget {
                thread_id,
                environment_id: step.environment_id.clone(),
            }),
            child: child.cloned(),
            parallel: false,
        })));
    }
    flush(&mut quick, &mut rows);
    let spans: Vec<(i64, i64)> = rows
        .iter()
        .map(|row| match row {
            Row::Beat(beat) => (beat.start_ms, beat.open_end()),
            _ => (0, 0),
        })
        .collect();
    let is_beat: Vec<bool> = rows.iter().map(|row| matches!(row, Row::Beat(_))).collect();
    for (index, row) in rows.iter_mut().enumerate() {
        if let Row::Beat(beat) = row {
            beat.parallel = spans.iter().enumerate().any(|(other, (start, end))| {
                other != index && is_beat[other] && beat.start_ms < *end && *start < spans[index].1
            });
        }
    }
    together(rows)
}

fn together(rows: Vec<Row>) -> Vec<Row> {
    let mut fed: Vec<Row> = Vec::new();
    let mut group: Vec<Beat> = Vec::new();
    let mut until = 0;
    let flush = |group: &mut Vec<Beat>, fed: &mut Vec<Row>| {
        let mut beats = std::mem::take(group);
        match beats.len() {
            0 => {}
            1 => fed.extend(beats.pop().map(|beat| Row::Beat(Box::new(beat)))),
            _ => fed.push(Row::Together(beats)),
        }
    };
    for row in rows {
        match row {
            Row::Beat(beat) => {
                if !group.is_empty() && beat.parallel && beat.start_ms < until {
                    until = until.max(beat.open_end());
                    group.push(*beat);
                    continue;
                }
                flush(&mut group, &mut fed);
                until = beat.open_end();
                group = vec![*beat];
            }
            other => {
                flush(&mut group, &mut fed);
                fed.push(other);
            }
        }
    }
    flush(&mut group, &mut fed);
    fed
}

pub fn beats(rows: &[Row]) -> Vec<&Beat> {
    rows.iter()
        .flat_map(|row| match row {
            Row::Beat(beat) => vec![&**beat],
            Row::Together(beats) => beats.iter().collect(),
            Row::Quick { .. } => Vec::new(),
        })
        .collect()
}

/// `workflowPausedBeat`: the step a paused run stopped at, unless the run went on after it.
pub fn paused_beat<'a>(rows: &'a [Row], status: &str) -> Option<&'a Beat> {
    if status != "paused" {
        return None;
    }
    let failed = beats(rows).into_iter().rfind(|beat| beat.failed())?;
    let went_on = rows.iter().any(|row| match row {
        Row::Beat(beat) => beat.name != failed.name && beat.start_ms >= failed.end_ms,
        Row::Quick { start_ms, .. } => *start_ms >= failed.end_ms,
        Row::Together(beats) => beats
            .iter()
            .any(|beat| beat.name != failed.name && beat.start_ms >= failed.end_ms),
    });
    (!went_on).then_some(failed)
}

/// `workflowFlowFocus`: the part of a run that has not ended to open on.
pub fn flow_focus(rows: &[Row], status: &str, questions: &[Question]) -> Option<String> {
    let beats = beats(rows);
    if let Some(asked) = questions.first() {
        let at = beats.iter().find(|beat| {
            beat.kind == "ask"
                && beat.running()
                && questions.iter().any(|question| question.name == beat.name)
        });
        return Some(at.map_or_else(|| format!("question:{}", asked.name), |beat| beat.key()));
    }
    if status == "paused" {
        return Some(paused_beat(rows, status).map_or_else(|| "pause".into(), Beat::key));
    }
    beats
        .iter()
        .rfind(|beat| beat.running())
        .or(beats.last())
        .map(|beat| beat.key())
}

/// `workflowAnswer`.
pub struct Answer {
    pub choice: String,
    pub reason: Option<String>,
    pub answered_by: Option<String>,
    pub session: Option<String>,
    pub answered_at: Option<String>,
}

pub fn answer(result: &Value) -> Option<Answer> {
    Some(Answer {
        choice: result["choice"].as_str()?.to_owned(),
        reason: text(&result["reason"]),
        answered_by: text(&result["answeredBy"]),
        session: text(&result["answeredBySession"]),
        answered_at: text(&result["answeredAt"]),
    })
}

/// `workflowWithdrawal`: who withdrew a question unanswered, and why.
pub fn withdrawal(result: &Value) -> Option<(String, Option<String>)> {
    let withdrawn = &result["withdrawn"];
    Some((
        withdrawn["by"].as_str()?.to_owned(),
        text(&withdrawn["reason"]),
    ))
}

const FACT_LENGTH: usize = 48;
const FACTS_SHOWN: usize = 6;
const PROSE_LENGTH: usize = 80;

/// `words`: `camelCase` and `snake_case` as plain words.
fn words(key: &str) -> String {
    let mut out = String::new();
    let mut previous = ' ';
    for char in key.chars() {
        if matches!(char, '_' | '-') {
            if !matches!(previous, '_' | '-') {
                out.push(' ');
            }
        } else {
            if char.is_ascii_uppercase()
                && (previous.is_ascii_lowercase() || previous.is_ascii_digit())
            {
                out.push(' ');
            }
            out.extend(char.to_lowercase());
        }
        previous = char;
    }
    out
}

fn fact_value(value: &Value) -> Option<String> {
    match value {
        Value::Bool(yes) => Some(if *yes { "yes" } else { "no" }.into()),
        Value::Number(number) => Some(number.to_string()),
        Value::String(text) => {
            let text = text.trim();
            (!text.is_empty() && text.chars().count() <= FACT_LENGTH && !text.contains('\n'))
                .then(|| text.to_owned())
        }
        Value::Array(items) if (1..=4).contains(&items.len()) => {
            let parts: Option<Vec<_>> = items.iter().map(fact_value).collect();
            Some(parts?.join(", ")).filter(|joined| joined.chars().count() <= FACT_LENGTH)
        }
        _ => None,
    }
}

/// `workflowAgentSummary`: an agent's closing words, and the short facts of its result.
pub fn agent_summary(beat: &Beat) -> (Option<String>, Vec<ResultLine>) {
    let kept = beat
        .said
        .as_deref()
        .map(str::trim)
        .filter(|said| !said.is_empty())
        .map(str::to_owned);
    match &beat.result {
        Value::String(text) => {
            let text = text.trim();
            (
                kept.or_else(|| (!text.is_empty()).then(|| text.to_owned())),
                Vec::new(),
            )
        }
        Value::Object(fields) => {
            let prose = || {
                fields
                    .values()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|text| text.chars().count() >= PROSE_LENGTH)
                    .fold(None::<&str>, |best, text| match best {
                        Some(best) if best.len() >= text.len() => Some(best),
                        _ => Some(text),
                    })
                    .map(str::to_owned)
            };
            let facts = fields
                .iter()
                .filter_map(|(key, value)| {
                    Some(ResultLine {
                        label: Some(words(key)),
                        value: fact_value(value)?,
                    })
                })
                .take(FACTS_SHOWN)
                .collect();
            (kept.or_else(prose), facts)
        }
        _ => (kept, Vec::new()),
    }
}

/// `workflowSaidStart`: the start of what an agent said, cut where a paragraph ends and never
/// inside a code block. `None` when all of it fits.
pub fn said_start(said: &str, limit: usize) -> Option<String> {
    let length = |text: &str| text.chars().count();
    let said = said.replace("\r\n", "\n").replace('\r', "\n");
    if length(&said) <= limit {
        return None;
    }
    let mut paragraphs: Vec<String> = Vec::new();
    let mut fenced = false;
    for part in said.split("\n\n") {
        match paragraphs.last_mut() {
            Some(open) if fenced => {
                open.push_str("\n\n");
                open.push_str(part);
            }
            _ => paragraphs.push(part.trim_start_matches('\n').to_owned()),
        }
        for line in part.lines() {
            let line = line.trim_start();
            if line.starts_with("```") || line.starts_with("~~~") {
                fenced = !fenced;
            }
        }
    }
    let mut paragraphs = paragraphs.into_iter();
    let mut kept = paragraphs.next()?;
    for paragraph in paragraphs {
        if length(&kept) + length(&paragraph) + 2 > limit {
            break;
        }
        kept = format!("{kept}\n\n{paragraph}");
    }
    if length(&kept) > limit * 2 {
        let cut: String = kept.chars().take(limit).collect();
        let cut = cut
            .rsplit_once(' ')
            .map_or(cut.as_str(), |(start, _)| start);
        kept = format!("{cut}…");
    }
    (kept != said).then_some(kept)
}

/// `workflowOneLine`: the first prose sentence of a reply, as plain text.
pub fn one_line(text: &str) -> String {
    static MARKS: LazyLock<[(Regex, &str); 5]> = LazyLock::new(|| {
        [
            (r"^(?:>\s*)+", ""),
            (r"^(?:[-*]|\d+\.)\s+", ""),
            (r"!?\[([^\]]*)\]\([^)]*\)", "$1"),
            (r"\*{1,3}([^\s*](?:[^*]*[^\s*])?)\*{1,3}", "$1"),
            (
                r"(^|[^\w/])_{1,2}([^\s_](?:.*?[^\s_])?)_{1,2}($|[^\w/])",
                "$1$2$3",
            ),
        ]
        .map(|(mark, with)| (Regex::new(mark).expect("a valid pattern"), with))
    });
    static CODE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"`+([^`]+)`+").expect("a valid pattern"));
    static END: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"[.!?]["'”’]?(?:\s|$)|[。！？]["'”’）」』]?"#).expect("a valid pattern")
    });
    let mut fenced = false;
    let mut indented = None;
    let line = text.lines().find(|line| {
        let content = line.trim_start_matches(['>', ' ']);
        if content.starts_with("```") || content.starts_with("~~~") {
            fenced = !fenced;
            return false;
        }
        if fenced || content.is_empty() || content.starts_with('#') || content.starts_with('|') {
            return false;
        }
        if line.starts_with("    ") || line.starts_with('\t') {
            indented.get_or_insert(*line);
            return false;
        }
        true
    });
    let line = line.or(indented).unwrap_or_default().trim();
    // Code keeps its text whatever marks it holds, so it steps aside while they are taken off.
    let mut code = Vec::new();
    let mut plain = CODE
        .replace_all(line, |found: &regex::Captures| {
            code.push(found[1].to_owned());
            format!("\0{}\0", code.len() - 1)
        })
        .into_owned();
    for (mark, with) in MARKS.iter() {
        plain = mark.replace_all(&plain, *with).into_owned();
    }
    if let Some(end) = END.find(&plain) {
        plain.truncate(end.end());
    }
    for (index, inner) in code.iter().enumerate() {
        plain = plain.replace(&format!("\0{index}\0"), inner);
    }
    plain.trim().to_owned()
}

/// `workflowStepTime`: 0.3s, 9.7s, 12s, then minutes.
pub fn step_time(ms: i64) -> String {
    if ms < 9_950 && ms % 1000 != 0 {
        let seconds = format!("{:.1}", ms.max(100) as f64 / 1000.);
        return meant!(0x714f_c585_94f9_60e9, "{seconds}s", seconds);
    }
    let seconds = (ms as f64 / 1000.).round() as i64;
    if seconds < 60 {
        return meant!(0x714f_c585_94f9_60e9, "{seconds}s", seconds);
    }
    format_duration(ms as f64 / 1000.)
}

pub fn duration(ms: i64) -> String {
    format_duration(ms as f64 / 1000.)
}

/// `nthTry`.
pub fn nth_try(count: u64) -> String {
    tr!("{count}th try", count)
}

/// `workflowChip`: two letters and one of five colours, the same every time.
pub fn chip(name: &str) -> (String, usize) {
    let parts: Vec<&str> = name
        .split(|char: char| !char.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect();
    let letters: String = match parts.as_slice() {
        [first, second, ..] => first
            .chars()
            .take(1)
            .chain(second.chars().take(1))
            .collect(),
        [only] => only.chars().take(2).collect(),
        [] => name.chars().take(2).collect(),
    };
    let hash = name
        .chars()
        .fold(0u64, |hash, char| (hash * 31 + u64::from(char)) % 9973);
    (letters.to_uppercase(), (hash % 5) as usize)
}

/// `WorkflowInboxAsk`.
#[derive(Clone, Debug)]
pub struct Ask {
    pub key: String,
    pub question: Question,
    pub view: QuestionView,
}

impl Ask {
    fn new(question: &Question) -> Self {
        Self {
            key: question.key(),
            view: question.view(),
            question: question.clone(),
        }
    }
}

/// `WorkflowInboxRow`: an open question with its run, or a whole piece of work.
#[derive(Clone, Debug)]
pub struct InboxRow {
    pub key: String,
    pub run_id: String,
    pub run: Option<Run>,
    pub ask: Option<Ask>,
}

impl InboxRow {
    /// The glyph for what it is about: a pull request, an issue, or a workflow.
    pub fn glyph(&self) -> &'static str {
        let Some(subject) = self.run.as_ref().and_then(|run| run.subject.as_ref()) else {
            return "workflow";
        };
        let path = subject.url.as_deref().unwrap_or_default();
        let numbered = |marks: &[&str]| {
            marks.iter().any(|mark| {
                path.split_once(mark)
                    .is_some_and(|(_, rest)| rest.starts_with(|c: char| c.is_ascii_digit()))
            })
        };
        if subject.kind == "pullRequest" || numbered(&["/pull/", "/pulls/"]) {
            "git-pull-request"
        } else if subject.kind == "issue" || numbered(&["/issues/"]) {
            "circle-dot"
        } else {
            "workflow"
        }
    }

    pub fn title(&self) -> String {
        match (&self.run, &self.ask) {
            (Some(run), _) => run.title.clone(),
            (None, Some(ask)) => ask.view.title.clone(),
            (None, None) => self.run_id.clone(),
        }
    }

    pub fn matches(&self, filter: &str) -> bool {
        let mut haystack = vec![
            self.ask
                .as_ref()
                .map(|ask| ask.view.title.clone())
                .unwrap_or_default(),
        ];
        if let Some(run) = &self.run {
            haystack.push(run.title.clone());
            haystack.push(run.workflow.clone());
            haystack.extend(run.tags.iter().cloned());
        }
        let haystack = haystack.join(" ").to_lowercase();
        filter
            .to_lowercase()
            .split_whitespace()
            .all(|word| haystack.contains(word))
    }

    /// `workflowInboxLinks`: what the app opens, and what only opens on the web.
    pub fn links(&self, references: &[Subject]) -> (Vec<Subject>, Vec<(String, String)>) {
        let subject = self.run.as_ref().and_then(|run| run.subject.clone());
        let mut seen = HashSet::new();
        let (in_app, other): (Vec<_>, Vec<_>) = subject
            .into_iter()
            .chain(references.iter().cloned())
            .filter(|reference| seen.insert(reference.id()))
            .partition(Subject::opens_in_app);
        let mut covered: HashSet<String> = in_app
            .iter()
            .filter_map(|reference| reference.url.clone())
            .collect();
        let asked = self.ask.iter().flat_map(|ask| ask.view.links.clone());
        let external = other
            .into_iter()
            .filter_map(|reference| Some((reference.label(), reference.url?)))
            .chain(asked)
            .filter(|(_, url)| covered.insert(url.clone()))
            .collect();
        (in_app, external)
    }
}

/// `workflowInboxRows`: the open questions, each with its run.
pub fn question_rows(snapshot: &Snapshot) -> Vec<InboxRow> {
    snapshot
        .questions
        .iter()
        .map(|question| {
            let ask = Ask::new(question);
            InboxRow {
                key: ask.key.clone(),
                run_id: question.run_id.clone(),
                run: snapshot
                    .runs
                    .iter()
                    .find(|run| run.run_id == question.run_id)
                    .cloned(),
                ask: Some(ask),
            }
        })
        .collect()
}

/// `workflowInboxRunRows`: one per piece of work, with the first question open in it.
pub fn run_row(node: &Node) -> InboxRow {
    InboxRow {
        key: format!("run:{}", node.run.run_id),
        run_id: node.run.run_id.clone(),
        run: Some(node.run.clone()),
        ask: node.first_question().map(Ask::new),
    }
}

/// `workflowInboxNext`: the next open row after `from`, else the nearest open one before it.
pub fn next_open(
    rows: &[InboxRow],
    from: &str,
    open: impl Fn(&InboxRow) -> bool,
) -> Option<String> {
    let at = rows.iter().position(|row| row.key == from);
    let (before, after) = match at {
        Some(at) => (&rows[..at], &rows[at + 1..]),
        None => (&rows[..0], rows),
    };
    after
        .iter()
        .find(|row| open(row))
        .or_else(|| before.iter().rfind(|row| open(row)))
        .map(|row| row.key.clone())
}

/// `workflowInboxStep`: the open row one away from `from`; stays put at either end.
pub fn step_open(
    rows: &[InboxRow],
    from: Option<&str>,
    forward: bool,
    open: impl Fn(&InboxRow) -> bool,
) -> Option<String> {
    let stops: Vec<&InboxRow> = rows
        .iter()
        .filter(|row| open(row) || Some(row.key.as_str()) == from)
        .collect();
    let at = stops.iter().position(|row| Some(row.key.as_str()) == from);
    let next = match (at, forward) {
        (None, true) => stops.first(),
        (None, false) => stops.last(),
        (Some(at), true) => stops.get((at + 1).min(stops.len() - 1)),
        (Some(at), false) => stops.get(at.saturating_sub(1)),
    };
    next.map(|row| row.key.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(extra: Value) -> Run {
        let mut run = json!({
            "runId": "r", "workflow": "release", "title": "Release", "status": "running",
            "startedAt": "2026-12-12T12:00:00.000Z", "updatedAt": "2026-12-12T12:00:00.000Z",
        });
        run.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(run).unwrap()
    }

    fn step(name: &str, kind: &str, start: u32, end: Option<u32>) -> Step {
        let at = |second: u32| format!("2026-12-12T12:00:{second:02}.000Z");
        serde_json::from_value(json!({
            "name": name, "kind": kind,
            "status": if end.is_some() { "completed" } else { "running" },
            "startedAt": at(start), "endedAt": end.map(at),
        }))
        .unwrap()
    }

    #[test]
    fn a_feed_folds_quick_steps_and_joins_parallel_ones() {
        let child = run(json!({"runId": "c", "parentRunId": "r", "parentStep": "checks"}));
        let steps = [
            step("read", "step", 0, Some(0)),
            step("bump", "step", 0, Some(0)),
            step("linux", "step", 1, Some(4)),
            step("macos", "step", 1, Some(3)),
            step("checks/start", "step", 5, Some(5)),
            step("checks", "wait", 5, Some(9)),
            step("ship", "ask", 10, None),
        ];
        let now = parse_iso_ms("2026-12-12T12:00:20.000Z").unwrap();
        let rows = feed(&run(json!({})), &steps, &[child], now);
        let shape: Vec<String> = rows
            .iter()
            .map(|row| match row {
                Row::Beat(beat) => format!("{} {}", beat.kind, beat.name),
                Row::Quick { steps, .. } => format!("quick {}", steps.len()),
                Row::Together(beats) => format!("together {}", beats.len()),
            })
            .collect();
        assert_eq!(shape, ["quick 2", "together 2", "run checks", "ask ship"]);
        assert_eq!(
            flow_focus(&rows, "waiting", &[]).as_deref(),
            Some("step:ship")
        );
    }

    #[test]
    fn replies_and_times_read_like_the_web() {
        let reply = "# Done\n\n- **Fixed** the `a.b` test in [run.rs](x). More follows.";
        assert_eq!(one_line(reply), "Fixed the a.b test in run.rs.");
        assert_eq!(
            one_line("Keep snake_case_names whole"),
            "Keep snake_case_names whole"
        );
        assert_eq!(words("filesChanged_total"), "files changed total");
        assert_eq!(
            [300, 9_700, 12_000, 75_000].map(step_time),
            ["0.3s", "9.7s", "12s", "1m 15s"]
        );
        assert_eq!(
            [1, 2, 11, 23].map(nth_try),
            ["1st try", "2nd try", "11th try", "23rd try"]
        );
        assert_eq!(said_start("short", 320), None);
        let long = format!("{}\n\n{}", "a".repeat(200), "b".repeat(200));
        assert_eq!(said_start(&long, 320), Some("a".repeat(200)));
    }
}
