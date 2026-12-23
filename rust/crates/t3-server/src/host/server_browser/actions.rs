//! What agents do on a page (`ServerBrowserPage.ts`): clicks, typing, drags, scripts and waits.

use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{Value, json};

use super::control::start;
use super::failure::{Failure, Result, detailed, execution, operation, with_reason};
use super::scripts;
use super::tab::Tab;
use super::text::{prefix, utf16_len};
use crate::browser::{Button, Point, Session};

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
const TARGET_COUNT: Duration = Duration::from_millis(250);
const TARGET_CHARS: usize = 200;
const MAX_EVALUATION_BYTES: usize = 64_000;
const WAIT_POLL: Duration = Duration::from_millis(100);
const UNRESPONSIVE_PROBE: Duration = Duration::from_secs(1);
const SELECT_OPTIONS: &str = "(element) => element.tagName === \"SELECT\" ? \
    Array.from(element.options, ({ value, label }) => ({ value, label })) : null";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Move,
    Click,
}

/// One deadline across an action's steps, so its answer beats the caller's own.
#[derive(Clone, Copy)]
struct Deadline(Instant);

impl Deadline {
    fn of(timeout: Duration) -> Self {
        Self(Instant::now() + timeout)
    }

    fn left(self) -> Duration {
        self.0
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1))
    }

    fn is_past(self) -> bool {
        Instant::now() >= self.0
    }
}

fn timeout_of(input: &Value) -> Duration {
    input["timeoutMs"]
        .as_f64()
        .map_or(DEFAULT_TIMEOUT, |timeout| {
            Duration::from_secs_f64(timeout / 1000.0)
        })
}

fn point_of(input: &Value) -> Point {
    Point {
        x: input["x"].as_f64().unwrap_or_default(),
        y: input["y"].as_f64().unwrap_or_default(),
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|text| text.as_str().map(str::to_owned))
        .collect()
}

/// Whether the page still answers. A pending script ends if it does not: a navigation within the
/// same site never lands while one holds the renderer, and must not have begun yet for the browser
/// to deliver the request to stop.
pub async fn stop_unresponsive_script(session: &Session, budget: Option<Duration>) {
    let answered = session.send("Runtime.evaluate", json!({"expression": "0"}));
    let wait = budget.map_or(UNRESPONSIVE_PROBE, |budget| budget.min(UNRESPONSIVE_PROBE));
    if tokio::time::timeout(wait, answered).await.is_err() {
        drop(session.post("Runtime.terminateExecution", json!({})));
    }
}

/// Runs an agent's script. One that takes too long is stopped, so it cannot hold up the tab.
pub async fn evaluate(session: &Session, input: &Value, timeout: Duration) -> Result<Value> {
    let expression = input["expression"].as_str().unwrap_or_default();
    let mut params = json!({
        "expression": expression,
        "awaitPromise": input["awaitPromise"].as_bool().unwrap_or(true),
        "returnByValue": true,
    });
    let evaluation = async {
        let answer = session.send("Runtime.evaluate", params.clone()).await?;
        // The console's mode allows a top-level await but hands back a trailing promise as it is,
        // so it only retries what the parser refused. A parse error names a script but no stack.
        let failure = &answer["exceptionDetails"];
        let unparsed = failure["exception"]["className"] == "SyntaxError"
            && failure.get("scriptId").is_some()
            && failure.get("stackTrace").is_none();
        if unparsed && expression.contains("await") {
            params["replMode"] = json!(true);
            return session.send("Runtime.evaluate", params).await;
        }
        Ok(answer)
    };
    let Ok(answer) = tokio::time::timeout(timeout, evaluation).await else {
        drop(session.post("Runtime.terminateExecution", json!({})));
        return Err(operation(
            "PreviewAutomationTimeoutError",
            format!(
                "Evaluation did not finish within {}ms and was stopped.",
                timeout.as_millis()
            ),
        ));
    };
    let mut answer = answer?;
    if let Some(failure) = answer.get("exceptionDetails") {
        let said = failure["exception"]["description"]
            .as_str()
            .or_else(|| failure["text"].as_str());
        return Err(execution(said.unwrap_or_default()));
    }
    let result = &mut answer["result"];
    let value = match result.get_mut("value") {
        Some(value) => value.take(),
        None => result["description"].take(),
    };
    let bytes = value.to_string().len();
    if bytes > MAX_EVALUATION_BYTES {
        return Err(detailed(
            "PreviewAutomationResultTooLargeError",
            format!("Evaluation result is {bytes} bytes; the limit is {MAX_EVALUATION_BYTES}."),
            json!({"maximumBytes": MAX_EVALUATION_BYTES}),
        ));
    }
    Ok(value)
}

impl Tab {
    async fn scroll_into_view(&self, selector: &str, timeout: Duration) -> Result<()> {
        let deadline = Deadline::of(timeout);
        loop {
            match self.page.scroll_to(selector, deadline.left()).await {
                Ok(()) => return Ok(()),
                // The page put another element in its place; the actions after this look it up
                // again, so this does too.
                Err(error)
                    if error.first_line()
                        == "locator.scrollIntoViewIfNeeded: Element is not attached to the DOM"
                        && !deadline.is_past() => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    async fn target_point(
        &self,
        selector: Option<&str>,
        input: &Value,
        deadline: Deadline,
    ) -> Result<Point> {
        let Some(selector) = selector else {
            return Ok(point_of(input));
        };
        self.scroll_into_view(selector, deadline.left()).await?;
        if let Some(found) = self.page.bounding_box(selector, deadline.left()).await? {
            return Ok(Point {
                x: found.x + found.width / 2.0,
                y: found.y + found.height / 2.0,
            });
        }
        let half = |side: Option<u32>| f64::from(side.unwrap_or_default()) / 2.0;
        let size = self.page.viewport();
        Ok(Point {
            x: half(size.map(|size| size.width)),
            y: half(size.map(|size| size.height)),
        })
    }

    pub async fn click(self: &Arc<Self>, input: &Value) -> Result<()> {
        let deadline = Deadline::of(timeout_of(input));
        let selector = self.refs.selector(input)?;
        let clicked = self.click_target(selector.clone(), input, deadline).await;
        match (clicked, selector) {
            (Err(Failure::Browser(error)), Some(selector)) if error.is_timeout() => {
                Err(self.name_target(&selector, input, &error).await)
            }
            (clicked, _) => clicked,
        }
    }

    async fn click_target(
        self: &Arc<Self>,
        selector: Option<String>,
        input: &Value,
        deadline: Deadline,
    ) -> Result<()> {
        let point = self
            .target_point(selector.as_deref(), input, deadline)
            .await?;
        self.point_at(point, Phase::Click).await;
        let button = match input["button"].as_str() {
            Some("middle") => Button::Middle,
            Some("right") => Button::Right,
            _ => Button::Left,
        };
        let count = input["clickCount"].as_u64().unwrap_or(1) as u32;
        let page = self.page.clone();
        let mut dialogs = self.dialogs.subscribe();
        // A dialog holds the click until someone answers it, so the click goes on without this.
        let clicking = start(
            async move {
                match selector {
                    None => page.mouse_click(point, button, count).await,
                    Some(selector) => page.click(&selector, button, count, deadline.left()).await,
                }
                .map_err(Failure::from)
            },
            Err(Failure::TabNotFound),
        );
        tokio::select! {
            clicked = clicking => clicked,
            _ = dialogs.changed() => Ok(()),
        }
    }

    /// Playwright's timeout names neither the target nor why it waited. The count describes the
    /// page afterwards, not what the click did: it can have landed and then waited in vain for the
    /// navigation it began.
    async fn name_target(
        &self,
        selector: &str,
        input: &Value,
        error: &crate::browser::Error,
    ) -> Failure {
        let named = input.get("locator").or_else(|| input.get("selector"));
        let mut target = named.unwrap_or_default().to_string();
        if utf16_len(&target) > TARGET_CHARS {
            target = format!("{}...", prefix(&target, TARGET_CHARS));
        }
        let matches = tokio::time::timeout(TARGET_COUNT, self.page.count(selector)).await;
        let reason = match matches {
            Ok(Ok(0)) => format!(
                "The click may have happened and removed its target or navigated; check the page \
                 before retrying. No element matches {target} after the timeout; take a fresh \
                 snapshot and use its locator."
            ),
            Ok(Ok(_)) => format!(
                "The click may have happened; check the page before retrying. {target} still \
                 matches an element after the timeout."
            ),
            _ => format!(
                "The click may have happened; check the page before retrying. Whether {target} \
                 still matches an element is unknown."
            ),
        };
        let message = with_reason(&reason, error);
        detailed(
            "PreviewAutomationTimeoutError",
            message.clone(),
            json!({"reason": message}),
        )
    }

    /// Finding an element has a limit of its own; a page that stops answering does not.
    async fn page_answer(
        answer: impl Future<Output = crate::browser::Result<Value>>,
        timeout: Duration,
    ) -> Result<Value> {
        let Ok(answer) = tokio::time::timeout(timeout, answer).await else {
            let timeout = timeout.as_millis();
            return Err(detailed(
                "PreviewAutomationTimeoutError",
                format!("The page did not answer within {timeout}ms, so no text was typed."),
                json!({"timeoutMs": timeout}),
            ));
        };
        Ok(answer?)
    }

    /// Keys reach pages that build their value from them. Line breaks stay text, as Enter would
    /// send the form.
    async fn type_keys(&self, text: &str, timeout: Duration, deadline: Deadline) -> Result<()> {
        static PIECE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"[\r\n]+|[^\r\n]{1,64}").expect("valid pattern"));
        let mut typed = 0;
        for piece in PIECE.find_iter(text) {
            if deadline.is_past() {
                let reason = format!(
                    "Typing stopped after {typed} of {} characters, which the field now holds. \
                     Type the rest in another call or raise timeoutMs.",
                    utf16_len(text)
                );
                return Err(detailed(
                    "PreviewAutomationTimeoutError",
                    reason.clone(),
                    json!({"timeoutMs": timeout.as_millis(), "reason": reason}),
                ));
            }
            let piece = piece.as_str();
            if piece.starts_with(['\r', '\n']) {
                self.page.insert_text(piece).await?;
            } else {
                self.page.type_text(piece).await?;
            }
            typed += utf16_len(piece);
        }
        Ok(())
    }

    pub async fn type_into(&self, input: &Value) -> Result<()> {
        let timeout = timeout_of(input);
        let deadline = Deadline::of(timeout);
        let text = input["text"].as_str().unwrap_or_default();
        let clear = input["clear"] == true;
        let selector = self.refs.selector(input)?;
        if clear && let Some(selector) = &selector {
            // Pickers and sliders take a value such as 2026-01-31 only whole, and some refuse an
            // empty one.
            let left = deadline.left();
            let probe =
                self.page
                    .evaluate_on(selector, scripts::VALUE_ONLY_INPUT, Value::Null, left);
            if Self::page_answer(probe, left).await? == true {
                self.page.fill(selector, text, deadline.left()).await?;
                return Ok(());
            }
            // Filling follows a label to its control and leaves that focused for the keys.
            self.page.fill(selector, "", deadline.left()).await?;
            return self.type_keys(text, timeout, deadline).await;
        }
        let focused = match &selector {
            None => {
                let script = format!("({})(null)", scripts::FOCUS_TEXT);
                Self::page_answer(self.page.evaluate(&script), deadline.left()).await?
            }
            Some(selector) => {
                self.page
                    .evaluate_on(selector, scripts::FOCUS_TEXT, Value::Null, deadline.left())
                    .await?
            }
        };
        if focused != true {
            return Err(operation(
                "PreviewAutomationTargetNotEditableError",
                "The target is not an enabled text field, so no text was typed.",
            ));
        }
        if clear {
            self.page.press("ControlOrMeta+A").await?;
            self.page.press("Delete").await?;
        }
        self.type_keys(text, timeout, deadline).await
    }

    pub async fn hover(self: &Arc<Self>, input: &Value) -> Result<()> {
        let deadline = Deadline::of(timeout_of(input));
        let selector = self.refs.selector(input)?;
        let point = self
            .target_point(selector.as_deref(), input, deadline)
            .await?;
        self.point_at(point, Phase::Move).await;
        match selector {
            None => self.page.mouse_move(point).await?,
            Some(selector) => self.page.hover(&selector, deadline.left()).await?,
        }
        Ok(())
    }

    fn required(&self, input: &Value) -> Result<String> {
        self.refs
            .selector(input)?
            .ok_or_else(|| execution("A locator is required."))
    }

    pub async fn select(&self, input: &Value) -> Result<Value> {
        let selector = self.required(input)?;
        let timeout = timeout_of(input);
        let options = self
            .page
            .evaluate_on(&selector, SELECT_OPTIONS, Value::Null, timeout)
            .await?;
        let Some(options) = options.as_array() else {
            return Err(operation(
                "PreviewAutomationTargetNotEditableError",
                "This element is not a <select>. Click a custom dropdown, then click its option.",
            ));
        };
        let wanted = strings(&input["values"]);
        let label = |option: &Value| option["label"].as_str().unwrap_or_default().to_owned();
        // A label is sent with its value: options can share either, so one alone can pick an
        // earlier option.
        let choices: Vec<Option<Value>> = wanted
            .iter()
            .map(|entry| {
                if options.iter().any(|option| option["value"] == **entry) {
                    return Some(json!({"value": entry}));
                }
                options
                    .iter()
                    .find(|option| label(option) == *entry)
                    .or_else(|| {
                        options
                            .iter()
                            .find(|option| label(option).trim() == entry.trim())
                    })
                    .cloned()
            })
            .collect();
        let known: Option<Vec<Value>> = choices.iter().cloned().collect();
        // An option the page has not loaded yet is waited for by the text as it was given.
        let choices = known.unwrap_or_else(|| {
            choices
                .into_iter()
                .zip(&wanted)
                .map(|(choice, entry)| {
                    let entry =
                        choice.map_or_else(|| json!(entry), |choice| choice["value"].clone());
                    json!({"valueOrLabel": entry})
                })
                .collect()
        });
        let selected = self
            .page
            .select_options(&selector, &choices, timeout)
            .await?;
        Ok(json!({"selected": selected}))
    }

    pub async fn drag(self: &Arc<Self>, input: &Value) -> Result<()> {
        let deadline = Deadline::of(timeout_of(input));
        let source = self.required(&json!({"locator": input["source"]}))?;
        let target = self.required(&json!({"locator": input["target"]}))?;
        let from = self
            .target_point(Some(&source), &Value::Null, deadline)
            .await?;
        self.point_at(from, Phase::Move).await;
        // One move comes before the drag begins; the rest give the page moves during it.
        let dragging = self.page.drag_to(&source, &target, 5, deadline.left());
        let following = async {
            let end = self.page.bounding_box(&target, deadline.left()).await;
            if let Ok(Some(end)) = end {
                let point = Point {
                    x: end.x + end.width / 2.0,
                    y: end.y + end.height / 2.0,
                };
                self.point_at(point, Phase::Move).await;
            }
        };
        let (dragged, ()) = tokio::join!(dragging, following);
        Ok(dragged?)
    }

    pub async fn press(&self, input: &Value) -> Result<()> {
        let mut keys = strings(&input["modifiers"]);
        keys.push(input["key"].as_str().unwrap_or_default().to_owned());
        self.page.press(&keys.join("+")).await?;
        Ok(())
    }

    pub async fn scroll(&self, input: &Value) -> Result<()> {
        let by = |key: &str| match &input[key] {
            Value::Null => json!(0),
            by => by.clone(),
        };
        let (x, y) = (by("deltaX"), by("deltaY"));
        match self.refs.selector(input)? {
            None => {
                self.page.evaluate(&format!("scrollBy({x}, {y})")).await?;
            }
            Some(selector) => {
                self.page
                    .evaluate_on(
                        &selector,
                        "(element, [x, y]) => element.scrollBy(x, y)",
                        json!([x, y]),
                        DEFAULT_TIMEOUT,
                    )
                    .await?;
            }
        }
        Ok(())
    }

    pub async fn wait_for(&self, input: &Value) -> Result<()> {
        let timeout = timeout_of(input);
        let selector = self.refs.selector(input)?;
        let holds = || async {
            let found = async {
                match &selector {
                    Some(selector) => Ok(self.page.count(selector).await? > 0),
                    None => Ok(true),
                }
            };
            let shown = async {
                let Some(text) = input.get("text").filter(|text| text.is_string()) else {
                    return true;
                };
                let script = format!("(document.body?.innerText ?? \"\").includes({text})");
                // A navigation can end the document meanwhile; that counts as not yet.
                self.page
                    .evaluate(&script)
                    .await
                    .is_ok_and(|shown| shown == true)
            };
            let (found, shown): (Result<bool>, bool) = tokio::join!(found, shown);
            let there = input["urlIncludes"]
                .as_str()
                .is_none_or(|part| self.page.url().contains(part));
            Ok::<_, Failure>(found? && shown && there)
        };
        let waiting = async {
            while !holds().await? {
                tokio::time::sleep(WAIT_POLL).await;
            }
            Ok(())
        };
        tokio::time::timeout(timeout, waiting)
            .await
            .unwrap_or_else(|_| {
                Err(operation(
                    "PreviewAutomationTimeoutError",
                    format!(
                        "Waited {}ms without every condition holding.",
                        timeout.as_millis()
                    ),
                ))
            })
    }
}
