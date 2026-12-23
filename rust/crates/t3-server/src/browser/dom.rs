//! Elements of a page and the actions on them. An action waits until its element is ready for
//! it, as Playwright's do, and in the page runs the script Playwright itself puts there.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::connection::{Session, lock};
use super::error::{Error, Kind, Result};
use super::frames::{ScriptContext, World};
use super::input::Button;
use super::page::{FileChooser, Page, exception_message};

const INJECTED: &str = include_str!("../../assets/browser/playwright-injected.js");
const HELPERS: &str = include_str!("../../assets/browser/helpers.js");

const CONTEXT_GONE: &str = "Execution context was destroyed, most likely because of a navigation.";
const NOT_ATTACHED: &str = "Element is not attached to the DOM";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The time one call has, and why its element was last not ready.
pub(super) struct Progress {
    deadline: Instant,
    timeout: Duration,
    seen: std::sync::Mutex<Option<String>>,
}

impl Progress {
    pub(super) fn new(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            timeout,
            seen: std::sync::Mutex::default(),
        }
    }

    fn saw(&self, what: impl Into<String>) {
        *lock(&self.seen) = Some(what.into());
    }

    fn expired(&self) -> Error {
        Error {
            kind: Kind::Timeout,
            message: format!("Timeout {}ms exceeded.", self.timeout.as_millis()),
            reason: lock(&self.seen).clone(),
        }
    }
}

/// Runs one API call under its time limit.
pub(super) async fn limited<T>(
    api: &str,
    progress: &Progress,
    call: impl Future<Output = Result<T>>,
) -> Result<T> {
    let answer = tokio::time::timeout_at(progress.deadline.into(), call).await;
    match answer {
        Ok(answer) => answer.map_err(|error| error.named(api)),
        Err(_) => Err(progress.expired().named(api)),
    }
}

/// Objects one call holds in the page; they are let go with it.
struct Handles {
    session: Session,
    group: String,
}

impl Handles {
    fn new(session: &Session) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self {
            session: session.clone(),
            group: format!("t3-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        }
    }
}

impl Drop for Handles {
    fn drop(&mut self) {
        drop(self.session.post(
            "Runtime.releaseObjectGroup",
            json!({"objectGroup": self.group}),
        ));
    }
}

pub struct Element {
    page: std::sync::Weak<Page>,
    context: ScriptContext,
    frame: String,
    object: String,
    /// Whether every frame around the element's own can be seen.
    frame_visible: bool,
    _handles: Arc<Handles>,
}

/// Why an action could not go on this time.
enum Blocked {
    NotConnected,
    /// Something else is where the element should be hit.
    Covered,
    Later,
}

enum Step<T> {
    Done(T),
    Again(Blocked),
}

fn numbers(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .collect()
}

fn script_error(details: &Value) -> Error {
    Error::new(Kind::Script, exception_message(details))
}

/// `rewriteError`: what a refused evaluation means.
fn evaluation_error(error: Error) -> Error {
    if error.kind != Kind::Protocol {
        return error;
    }
    let says = |text: &str| error.message.contains(text);
    if says("Object reference chain is too long") || says("CBOR: stack limit exceeded") {
        return Error::other("Cannot serialize result: object reference chain is too long.");
    }
    if says("Promise was collected") {
        return Error::other("Resulting promise was garbage collected.");
    }
    Error::other(CONTEXT_GONE)
}

pub(super) enum Argument<'a> {
    Value(Value),
    Object(&'a str),
}

impl ScriptContext {
    /// The injected script in this context, with T3's helpers around it.
    async fn helper(&self, seq: u32, world: World) -> Result<&str> {
        self.helper
            .get_or_try_init(|| async {
                let options = json!({
                    "isUnderTest": false,
                    "sdkLanguage": "javascript",
                    "frameSeq": seq,
                    "testIdAttributeName": "data-testid",
                    "stableRafCount": 1,
                    "browserName": "chromium",
                    "shouldPrependErrorPrefix": false,
                    "isUtilityWorld": world == World::Utility,
                    "customEngines": [],
                });
                let expression = format!(
                    "(() => {{\nconst module = {{}};\n{INJECTED}\n\
                     const injected = new (module.exports.InjectedScript())(globalThis, {options});\n\
                     {HELPERS}\n}})()"
                );
                let answer = self
                    .session
                    .send(
                        "Runtime.evaluate",
                        json!({"expression": expression, "contextId": self.id}),
                    )
                    .await
                    .map_err(evaluation_error)?;
                if answer["exceptionDetails"].is_object() {
                    return Err(script_error(&answer["exceptionDetails"]));
                }
                Ok(answer["result"]["objectId"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned())
            })
            .await
            .map(String::as_str)
    }

    /// Calls `function` with the helper object first. By value, the answer is JSON; else it is
    /// the remote object.
    async fn call(
        &self,
        helper: &str,
        function: &str,
        arguments: Vec<Argument<'_>>,
        group: Option<&str>,
    ) -> Result<Value> {
        let mut passed = vec![json!({"objectId": helper})];
        passed.extend(arguments.into_iter().map(|argument| match argument {
            Argument::Value(value) => json!({"value": value}),
            Argument::Object(id) => json!({"objectId": id}),
        }));
        let mut params = json!({
            "functionDeclaration": function,
            "objectId": helper,
            "arguments": passed,
            "returnByValue": group.is_none(),
            "awaitPromise": true,
            "userGesture": true,
        });
        if let Some(group) = group {
            params["objectGroup"] = json!(group);
        }
        let mut answer = self
            .session
            .send("Runtime.callFunctionOn", params)
            .await
            .map_err(evaluation_error)?;
        if answer["exceptionDetails"].is_object() {
            return Err(script_error(&answer["exceptionDetails"]));
        }
        Ok(if group.is_none() {
            answer["result"]["value"].take()
        } else {
            answer["result"].take()
        })
    }
}

impl Element {
    fn page(&self) -> Result<Arc<Page>> {
        self.page.upgrade().ok_or_else(Error::closed)
    }

    async fn run(&self, function: &str, argument: Value, group: Option<&str>) -> Result<Value> {
        let page = self.page()?;
        let (seq, world) = page.frame_seq(&self.frame, &self.context);
        let helper = self.context.helper(seq, world).await?;
        self.context
            .call(
                helper,
                function,
                vec![Argument::Object(&self.object), Argument::Value(argument)],
                group,
            )
            .await
    }

    /// Calls `(helper, node, argument) => …` in T3's world and gives its value.
    pub(super) async fn call(&self, function: &str, argument: Value) -> Result<Value> {
        self.run(function, argument, None).await
    }

    /// As `call`; `None` when the element's document is gone.
    async fn try_call(&self, function: &str, argument: Value) -> Result<Option<Value>> {
        match self.call(function, argument).await {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.is_final() => Err(error),
            Err(_) => Ok(None),
        }
    }

    /// The same node for the scripts of `world`.
    async fn into_world(self, world: World) -> Result<Self> {
        let page = self.page()?;
        let node = self
            .context
            .session
            .send("DOM.describeNode", json!({"objectId": self.object}))
            .await?;
        let node = node["node"]["backendNodeId"].as_i64().unwrap_or_default();
        page.adopt(node, &self.frame, world).await
    }

    /// Where the element is, in the page's own coordinates.
    pub(super) async fn bounding_box(&self) -> Result<Option<Rect>> {
        let answer = self
            .context
            .session
            .send("DOM.getBoxModel", json!({"objectId": self.object}))
            .await;
        let Ok(answer) = answer else {
            return Ok(None);
        };
        let quad = numbers(&answer["model"]["border"]);
        let Some(rect) = around(&quad) else {
            return Ok(None);
        };
        let page = self.page()?;
        Ok(page.frame_offset(&self.frame).await.map(|offset| Rect {
            x: rect.x + offset.x,
            y: rect.y + offset.y,
            ..rect
        }))
    }

    async fn scroll_into_view(&self) -> Result<Step<()>> {
        let answer = self
            .context
            .session
            .send(
                "DOM.scrollIntoViewIfNeeded",
                json!({"objectId": self.object}),
            )
            .await;
        match answer {
            Ok(_) => Ok(Step::Done(())),
            Err(error) if error.message.contains("Node does not have a layout object") => {
                Ok(Step::Again(Blocked::Later))
            }
            Err(error) if error.message.contains("Node is detached from document") => {
                Ok(Step::Again(Blocked::NotConnected))
            }
            Err(error) => Err(error),
        }
    }

    /// Waits for `states`; what is missing is noted for the timeout's text.
    async fn wait_for_states(
        &self,
        progress: &Progress,
        states: &[&str],
        frame_visible: bool,
    ) -> Result<Step<()>> {
        let missing = self
            .try_call(
                "(helper, node, { states, frameVisible }) => \
                 helper.injected.checkElementStates(node, states, frameVisible)",
                json!({"states": states, "frameVisible": frame_visible}),
            )
            .await?;
        Ok(match missing {
            None => Step::Again(Blocked::NotConnected),
            Some(missing) => blocked(progress, &missing),
        })
    }

    async fn clickable_point(&self, progress: &Progress) -> Result<Step<Point>> {
        let page = self.page()?;
        let quads = self
            .context
            .session
            .send("DOM.getContentQuads", json!({"objectId": self.object}));
        let (quads, view) = tokio::join!(quads, page.inner_size());
        let (width, height) = view?;
        let quads = match (quads, page.frame_offset(&self.frame).await) {
            (Ok(answer), Some(offset)) => answer["quads"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|quad| {
                    numbers(quad)
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|p| Point {
                            x: p[0] + offset.x,
                            y: p[1] + offset.y,
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        if quads.is_empty() {
            progress.saw("element is not visible");
            return Ok(Step::Again(Blocked::Later));
        }
        let within = quads
            .iter()
            .map(|quad| {
                quad.iter()
                    .map(|p| Point {
                        x: p.x.max(0.0).min(width),
                        y: p.y.max(0.0).min(height),
                    })
                    .collect::<Vec<_>>()
            })
            .find(|quad| area(quad) > 0.99);
        let Some(quad) = within else {
            progress.saw("element is outside of the viewport");
            return Ok(Step::Again(Blocked::Later));
        };
        let count = quad.len() as f64;
        Ok(Step::Done(Point {
            x: quad.iter().map(|p| p.x).sum::<f64>() / count,
            y: quad.iter().map(|p| p.y).sum::<f64>() / count,
        }))
    }

    /// Whether a click at `point` reaches the element through the frames around it. `None` for
    /// a point the frame cannot tell, inside a transformed one.
    async fn point_in_frame(&self, point: Point) -> Result<Step<Option<Point>>> {
        let page = self.page()?;
        let mut path = Vec::new();
        let mut frame = self.frame.clone();
        while let Some(parent) = page.frame_parent(&frame) {
            let holder = page.frame_element(&frame).await?;
            let bounds = holder.bounding_box().await?;
            let style = holder
                .try_call(
                    "(helper, node) => helper.injected.describeIFrameStyle(node)",
                    json!(null),
                )
                .await
                .unwrap_or(None);
            let (Some(bounds), Some(style)) = (bounds, style) else {
                return Ok(Step::Again(Blocked::NotConnected));
            };
            if style == "error:notconnected" {
                return Ok(Step::Again(Blocked::NotConnected));
            }
            if style == "transformed" {
                return Ok(Step::Done(None));
            }
            let inside = Point {
                x: point.x - bounds.x - style["left"].as_f64().unwrap_or_default(),
                y: point.y - bounds.y - style["top"].as_f64().unwrap_or_default(),
            };
            path.push((holder, inside));
            frame = parent;
        }
        for index in (0..path.len()).rev() {
            let hit = path.get(index + 1).map_or(point, |(_, inside)| *inside);
            let answer = path[index]
                .0
                .try_call(
                    "(helper, node, point) => helper.injected.expectHitTarget(point, node)",
                    json!({"x": hit.x, "y": hit.y}),
                )
                .await?;
            match answer {
                None => return Ok(Step::Again(Blocked::NotConnected)),
                Some(answer) if answer == "done" => {}
                Some(_) => return Ok(Step::Again(Blocked::Covered)),
            }
        }
        Ok(Step::Done(Some(
            path.first().map_or(point, |(_, inside)| *inside),
        )))
    }
}

fn around(quad: &[f64]) -> Option<Rect> {
    if quad.len() != 8 {
        return None;
    }
    let edge = |from: usize, pick: fn(f64, f64) -> f64| {
        quad.iter().skip(from).step_by(2).copied().reduce(pick)
    };
    let (x, y) = (edge(0, f64::min)?, edge(1, f64::min)?);
    Some(Rect {
        x,
        y,
        width: edge(0, f64::max)? - x,
        height: edge(1, f64::max)? - y,
    })
}

fn area(quad: &[Point]) -> f64 {
    let twice: f64 = quad
        .iter()
        .zip(quad.iter().cycle().skip(1))
        .map(|(a, b)| a.x * b.y - b.x * a.y)
        .sum();
    (twice / 2.0).abs()
}

/// Reads the injected script's word on why it did not act.
fn blocked(progress: &Progress, answer: &Value) -> Step<()> {
    if let Some(missing) = answer["missingState"].as_str() {
        progress.saw(format!("element is not {missing}"));
        return Step::Again(Blocked::Later);
    }
    match answer.as_str() {
        Some("error:notconnected") => Step::Again(Blocked::NotConnected),
        Some("error:notvisible") => {
            progress.saw("element is not visible");
            Step::Again(Blocked::Later)
        }
        Some("error:optionsnotfound" | "error:optionnotenabled") => Step::Again(Blocked::Later),
        _ => Step::Done(()),
    }
}

/// What a pointer action does once its point is known.
#[derive(Clone, Copy)]
enum Pointer {
    Click { button: Button, count: u32 },
    Hover,
    Press,
    Release { steps: u32 },
}

impl Pointer {
    fn needs_enabled(self) -> bool {
        matches!(self, Self::Click { .. })
    }

    fn hit_kind(self) -> &'static str {
        match self {
            Self::Release { .. } => "drag",
            Self::Hover => "hover",
            Self::Click { .. } | Self::Press => "mouse",
        }
    }
}

/// Ends the page-side check of what a click hit, also when the click is given up.
struct HitCheck {
    session: Session,
    object: String,
    armed: bool,
}

impl HitCheck {
    fn stop(&self) -> impl Future<Output = Result<Value>> + use<> {
        self.session.post(
            "Runtime.callFunctionOn",
            json!({
                "functionDeclaration": "function () { return this.stop(); }",
                "objectId": self.object,
                "returnByValue": true,
            }),
        )
    }
}

impl Drop for HitCheck {
    fn drop(&mut self) {
        if self.armed {
            drop(self.stop());
        }
    }
}

const RETRY_ACTION: [u64; 5] = [0, 20, 100, 100, 500];
const RETRY_QUERY: [u64; 5] = [20, 50, 100, 100, 500];

impl Page {
    pub(super) fn frame_seq(&self, frame: &str, context: &ScriptContext) -> (u32, World) {
        let state = lock(&self.state);
        state
            .tree
            .frames
            .get(frame)
            .map_or((0, World::Utility), |frame| {
                let is_main = frame.main.as_ref().is_some_and(|main| main.same(context));
                (
                    frame.seq,
                    if is_main { World::Main } else { World::Utility },
                )
            })
    }

    /// The frame's scripts in `world`, once it has them.
    pub(super) async fn script(&self, frame: &str, world: World) -> Result<ScriptContext> {
        self.wait(|state| {
            if state.closed {
                return Some(Err(Error::closed()));
            }
            if state.crashed {
                return Some(Err(Error::crashed()));
            }
            match state.tree.frames.get(frame) {
                None => Some(Err(Error::other("Frame was detached"))),
                Some(frame) => frame.context(world).cloned().map(Ok),
            }
        })
        .await
    }

    /// The element with the browser's node number, for the scripts of `world`.
    pub(super) async fn adopt(
        self: &Arc<Self>,
        node: i64,
        frame: &str,
        world: World,
    ) -> Result<Element> {
        let context = self.script(frame, world).await?;
        let handles = Handles::new(&context.session);
        let answer = context
            .session
            .send(
                "DOM.resolveNode",
                json!({
                    "backendNodeId": node,
                    "executionContextId": context.id,
                    "objectGroup": handles.group,
                }),
            )
            .await
            .ok()
            .filter(|answer| answer["object"]["subtype"] != "null")
            .and_then(|answer| answer["object"]["objectId"].as_str().map(str::to_owned))
            .ok_or_else(|| {
                Error::other("Unable to adopt element handle from a different document")
            })?;
        Ok(Element {
            page: Arc::downgrade(self),
            context,
            frame: frame.to_owned(),
            object: answer,
            frame_visible: true,
            _handles: Arc::new(handles),
        })
    }

    /// The `<iframe>` a frame is shown in.
    async fn frame_element(self: &Arc<Self>, frame: &str) -> Result<Element> {
        let detached = || Error::other("Frame has been detached.");
        let parent = self.frame_parent(frame).ok_or_else(detached)?;
        let (_, session) = self.session_for(&parent)?;
        let owner = session
            .send("DOM.getFrameOwner", json!({"frameId": frame}))
            .await
            .map_err(|error| {
                if error
                    .message
                    .contains("Frame with the given id was not found.")
                {
                    detached()
                } else {
                    error
                }
            })?;
        let node = owner["backendNodeId"].as_i64().unwrap_or_default();
        self.adopt(node, &parent, World::Utility).await
    }

    /// Where the process that draws `frame` has its corner on the page.
    async fn frame_offset(self: &Arc<Self>, frame: &str) -> Option<Point> {
        let (target, _) = self.session_for(frame).ok()?;
        if target == self.target {
            return Some(Point { x: 0.0, y: 0.0 });
        }
        let holder = self.frame_element(&target).await.ok()?;
        let bounds = Box::pin(holder.bounding_box()).await.ok()??;
        Some(Point {
            x: bounds.x,
            y: bounds.y,
        })
    }

    async fn inner_size(self: &Arc<Self>) -> Result<(f64, f64)> {
        let size = self
            .evaluate_in(World::Utility, "[innerWidth, innerHeight]")
            .await?;
        Ok((
            size[0].as_f64().unwrap_or_default(),
            size[1].as_f64().unwrap_or_default(),
        ))
    }

    pub(super) async fn evaluate_in(&self, world: World, expression: &str) -> Result<Value> {
        let main = self.main_frame().ok_or_else(Error::closed)?;
        self.evaluate_frame(&main, world, expression).await
    }

    /// Runs an expression in a frame and gives its value.
    pub async fn evaluate_frame(
        &self,
        frame: &str,
        world: World,
        expression: &str,
    ) -> Result<Value> {
        let context = self.script(frame, world).await?;
        let mut answer = context
            .session
            .send(
                "Runtime.evaluate",
                json!({
                    "expression": expression,
                    "contextId": context.id,
                    "returnByValue": true,
                    "awaitPromise": true,
                    "userGesture": true,
                }),
            )
            .await
            .map_err(evaluation_error)?;
        if answer["exceptionDetails"].is_object() {
            return Err(script_error(&answer["exceptionDetails"]));
        }
        Ok(answer["result"]["value"].take())
    }

    /// `page.evaluate` of an expression.
    pub async fn evaluate(&self, expression: &str) -> Result<Value> {
        self.evaluate_in(World::Main, expression)
            .await
            .map_err(|error| error.named("page.evaluate"))
    }

    /// Fails instead of hanging while a dialog or a navigation holds `frame`.
    pub(super) async fn unless_stalled<T>(
        &self,
        frame: &str,
        work: impl Future<Output = Result<T>>,
    ) -> Result<T> {
        let stalled = self.wait(|state| {
            if !state.dialogs.is_empty() {
                return Some("Open JavaScript dialog prevents evaluation");
            }
            state
                .tree
                .frames
                .get(frame)
                .is_none_or(|frame| frame.pending.is_some())
                .then_some("Frame is currently attempting a navigation")
        });
        tokio::select! {
            biased;
            reason = stalled => Err(Error::new(Kind::Stalled, reason)),
            done = work => done,
        }
    }

    /// A navigation of the page under way goes first; its document may not have the element.
    async fn settle_navigation(&self) {
        let from = {
            let state = lock(&self.state);
            if state
                .tree
                .main_frame()
                .is_none_or(|main| main.pending.is_none())
            {
                return;
            }
            state.tree.order
        };
        self.wait(|state| {
            let main = state.tree.main.clone();
            (state.closed
                || state.crashed
                || state
                    .tree
                    .navigation_after(from, |n| Some(&n.frame) == main.as_ref())
                    .is_some())
            .then_some(())
        })
        .await;
    }

    async fn in_frame(
        self: &Arc<Self>,
        frame: &str,
        main: bool,
        function: &str,
        arguments: Vec<Value>,
        group: Option<&str>,
    ) -> Result<(ScriptContext, Value)> {
        let world = if main { World::Main } else { World::Utility };
        let context = self.script(frame, world).await?;
        let (seq, _) = self.frame_seq(frame, &context);
        let helper = context.helper(seq, world).await?.to_owned();
        let arguments = arguments.into_iter().map(Argument::Value).collect();
        let answer = context.call(&helper, function, arguments, group).await?;
        Ok((context, answer))
    }

    /// Follows a selector into the frame its last part is about.
    async fn resolve(self: &Arc<Self>, selector: &str, strict: bool) -> Result<Option<Resolved>> {
        let mut frame = self.main_frame().ok_or_else(Error::closed)?;
        let (_, plan) = self
            .in_frame(
                &frame,
                false,
                "(helper, selector) => helper.plan(selector)",
                vec![json!(selector)],
                None,
            )
            .await?;
        if let Some(error) = plan["error"].as_str() {
            return Err(Error::new(Kind::Selector, error));
        }
        let chunks = plan["chunks"].as_array().cloned().unwrap_or_default();
        let mut visible = true;
        for (index, chunk) in chunks.iter().enumerate() {
            if let Some(seq) = chunk["frame"].as_u64() {
                frame = lock(&self.state)
                    .tree
                    .frames
                    .values()
                    .find(|frame| u64::from(frame.seq) == seq)
                    .map(|frame| frame.id.clone())
                    .ok_or_else(|| {
                        Error::new(
                            Kind::Selector,
                            format!("Invalid frame in aria-ref selector \"{selector}\""),
                        )
                    })?;
            }
            let main = chunk["main"] == true;
            if index + 1 == chunks.len() {
                return Ok(Some(Resolved {
                    frame,
                    index,
                    main,
                    visible,
                }));
            }
            let mut inner = None;
            for nth in 0.. {
                let (_, context, object, _handles) = self
                    .handle(
                        &frame,
                        main,
                        "(helper, ...args) => helper.iframe(...args)",
                        vec![json!(selector), json!(index), json!(strict), json!(nth)],
                    )
                    .await?;
                let Some(object) = object else { break };
                let node = context
                    .session
                    .send("DOM.describeNode", json!({"objectId": object}))
                    .await?;
                let id = node["node"]["frameId"].as_str().unwrap_or_default();
                if !lock(&self.state).tree.frames.contains_key(id) {
                    continue;
                }
                let seen = visible && {
                    let (seq, world) = self.frame_seq(&frame, &context);
                    let helper = context.helper(seq, world).await?;
                    context
                        .call(
                            helper,
                            "(helper, node) => helper.isVisible(node)",
                            vec![Argument::Object(&object)],
                            None,
                        )
                        .await?
                        == true
                };
                inner = Some((id.to_owned(), seen));
                break;
            }
            let Some((id, seen)) = inner else {
                return Ok(None);
            };
            (frame, visible) = (id, seen);
        }
        Ok(None)
    }

    async fn handle(
        self: &Arc<Self>,
        frame: &str,
        main: bool,
        function: &str,
        arguments: Vec<Value>,
    ) -> Result<(String, ScriptContext, Option<String>, Handles)> {
        let (_, session) = self.session_for(frame)?;
        let handles = Handles::new(&session);
        let (context, answer) = self
            .in_frame(frame, main, function, arguments, Some(&handles.group))
            .await?;
        let object = answer["objectId"].as_str().map(str::to_owned);
        Ok((frame.to_owned(), context, object, handles))
    }

    async fn query(
        self: &Arc<Self>,
        selector: &str,
        strict: bool,
        mark: bool,
    ) -> Result<Option<Element>> {
        let Some(at) = self.resolve(selector, strict).await? else {
            return Ok(None);
        };
        let function = if mark {
            "(helper, ...args) => helper.marked(...args)"
        } else {
            "(helper, ...args) => helper.first(...args)"
        };
        let (frame, context, object, handles) = self
            .handle(
                &at.frame,
                at.main,
                function,
                vec![json!(selector), json!(at.index), json!(strict)],
            )
            .await?;
        Ok(object.map(|object| Element {
            page: Arc::downgrade(self),
            context,
            frame,
            object,
            frame_visible: at.visible,
            _handles: Arc::new(handles),
        }))
    }

    /// Tries `step` until it has something, at Playwright's pace. A step that only failed
    /// because its document went away counts as nothing found yet.
    async fn until<T, F: Future<Output = Result<Option<T>>>>(
        &self,
        progress: &Progress,
        waits: &[u64],
        step: impl Fn() -> F,
    ) -> Result<T> {
        let most = u64::try_from(progress.timeout.as_millis() / 5).unwrap_or(u64::MAX);
        let waits: Vec<u64> = waits
            .iter()
            .copied()
            .take_while(|wait| waits == ARIA_WAITS || *wait <= most)
            .collect();
        let mut tries = 0;
        loop {
            if tries > 0
                && let Some(wait) = waits.get((tries - 1).min(waits.len().saturating_sub(1)))
            {
                tokio::time::sleep(Duration::from_millis(*wait)).await;
            }
            tries += 1;
            {
                let state = lock(&self.state);
                if state.closed {
                    return Err(Error::closed());
                }
                if state.crashed {
                    return Err(Error::other("Page crashed"));
                }
            }
            match step().await {
                Ok(Some(found)) => return Ok(found),
                Ok(None) => {}
                Err(error) if error.is_final() => return Err(error),
                Err(_) => {}
            }
            tokio::task::yield_now().await;
        }
    }

    /// Acts on the first match once it can: finds the element again whenever the page replaces it.
    async fn on_element<T, F: Future<Output = Result<Step<T>>>>(
        self: &Arc<Self>,
        progress: &Progress,
        selector: &str,
        see_frame: bool,
        checks: bool,
        action: impl Fn(Element) -> F,
    ) -> Result<T> {
        self.until(progress, &RETRY_QUERY, || async {
            if checks {
                self.settle_navigation().await;
            }
            let Some(element) = self.query(selector, true, true).await? else {
                return Ok(None);
            };
            if see_frame && !element.frame_visible {
                return Ok(None);
            }
            Ok(match action(element).await? {
                Step::Done(done) => Some(done),
                Step::Again(_) => None,
            })
        })
        .await
    }

    /// `_retryAction`: repeats a step on the same element until it goes through or the element
    /// leaves the document.
    async fn retry<T, F: Future<Output = Result<Step<T>>>>(
        &self,
        checks: bool,
        step: impl Fn(usize) -> F,
    ) -> Result<Step<T>> {
        let mut tries = 0;
        loop {
            if tries > 0 {
                let wait = RETRY_ACTION[(tries - 1).min(RETRY_ACTION.len() - 1)];
                if wait > 0 {
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                }
            }
            if checks {
                self.settle_navigation().await;
            }
            match step(tries).await? {
                Step::Again(Blocked::NotConnected) => {
                    return Ok(Step::Again(Blocked::NotConnected));
                }
                Step::Again(_) => tries += 1,
                done @ Step::Done(_) => return Ok(done),
            }
            tokio::task::yield_now().await;
        }
    }

    async fn pointer(
        self: &Arc<Self>,
        progress: &Progress,
        element: &Element,
        action: Pointer,
    ) -> Result<Step<()>> {
        let checks = !matches!(action, Pointer::Release { .. });
        self.retry(checks, |tries| async move {
            self.pointer_once(progress, element, action, tries).await
        })
        .await
    }

    async fn pointer_once(
        self: &Arc<Self>,
        progress: &Progress,
        element: &Element,
        action: Pointer,
        tries: usize,
    ) -> Result<Step<()>> {
        let scroll = || async {
            let place = match tries % 4 {
                0 => return element.scroll_into_view().await,
                1 => "end",
                2 => "center",
                _ => "start",
            };
            let done = element
                .try_call(
                    "(helper, node, place) => { if (node.nodeType === 1) node.scrollIntoView(\
                     { block: place, inline: place, behavior: \"instant\" }); return \"done\"; }",
                    json!(place),
                )
                .await?;
            Ok(done.map_or(Step::Again(Blocked::NotConnected), |_| Step::Done(())))
        };
        if self.frame_parent(&element.frame).is_some() {
            let _ = scroll().await;
        }
        let states: &[&str] = if action.needs_enabled() {
            &["visible", "enabled", "stable"]
        } else {
            &["visible", "stable"]
        };
        if let Step::Again(why) = element
            .wait_for_states(progress, states, element.frame_visible)
            .await?
        {
            return Ok(Step::Again(why));
        }
        progress.saw(if action.needs_enabled() {
            "element is visible, enabled and stable"
        } else {
            "element is visible and stable"
        });
        if let Step::Again(why) = scroll().await? {
            if matches!(why, Blocked::Later) {
                progress.saw("element is not visible");
            }
            return Ok(Step::Again(why));
        }
        let point = match element.clickable_point(progress).await? {
            Step::Done(point) => point,
            Step::Again(why) => return Ok(Step::Again(why)),
        };
        let cut = |value: f64| (value * 100.0).trunc() / 100.0;
        let point = Point {
            x: cut(point.x),
            y: cut(point.y),
        };
        let inside = match element.point_in_frame(point).await? {
            Step::Done(inside) => inside,
            Step::Again(why) => return Ok(Step::Again(why)),
        };
        let watching = element
            .run(
                "(helper, node, { kind, point }) => \
                 helper.injected.setupHitTargetInterceptor(node, kind, point ?? undefined, false)",
                json!({
                    "kind": action.hit_kind(),
                    "point": inside.map(|p| json!({"x": p.x, "y": p.y})),
                }),
                Some(&element._handles.group),
            )
            .await;
        let watching = match watching {
            Ok(watching) => watching,
            Err(error) if error.is_final() => return Err(error),
            Err(_) => return Ok(Step::Again(Blocked::NotConnected)),
        };
        let Some(object) = watching["objectId"].as_str() else {
            return Ok(Step::Again(if watching["value"] == "error:notconnected" {
                Blocked::NotConnected
            } else {
                Blocked::Covered
            }));
        };
        let mut check = HitCheck {
            session: element.context.session.clone(),
            object: object.to_owned(),
            armed: true,
        };
        let from = lock(&self.state).tree.order;
        self.perform(action, point).await?;
        // A dialog or a navigation the click caused may keep the page from answering.
        let hit = self
            .unless_stalled(&element.frame, check.stop())
            .await
            .map_or(json!("done"), |answer| answer["result"]["value"].clone());
        check.armed = false;
        if matches!(action, Pointer::Click { .. }) && hit != "done" {
            return Ok(match hit.as_str() {
                Some("error:notconnected") => Step::Again(Blocked::NotConnected),
                _ => Step::Again(Blocked::Covered),
            });
        }
        if matches!(action, Pointer::Click { .. }) {
            self.navigations_since(from).await;
        }
        Ok(Step::Done(()))
    }

    async fn perform(self: &Arc<Self>, action: Pointer, point: Point) -> Result<()> {
        let mut input = self.input.lock().await;
        match action {
            Pointer::Click { button, count } => input.click(self, point, button, count).await,
            Pointer::Hover => input.move_to(self, point, 1).await,
            Pointer::Press => {
                input.move_to(self, point, 1).await?;
                input.down(self, Button::Left, 1).await
            }
            Pointer::Release { steps } => {
                input.move_to(self, point, steps).await?;
                input.up(self, Button::Left, 1).await
            }
        }
    }

    /// `waitForSignalsCreatedBy`: lets the navigations an action asked for commit or fail.
    async fn navigations_since(&self, from: u64) {
        let _ = self.session.send("Page.enable", json!({})).await;
        self.wait(|state| {
            if state.closed || state.crashed {
                return Some(());
            }
            let main = state.tree.main.clone();
            state
                .tree
                .requested
                .iter()
                .filter(|(order, frame)| *order > from && Some(frame) == main.as_ref())
                .all(|(order, frame)| {
                    state
                        .tree
                        .navigation_after(*order, |n| n.frame == *frame)
                        .is_some()
                })
                .then_some(())
        })
        .await;
    }

    pub async fn click(
        self: &Arc<Self>,
        selector: &str,
        button: Button,
        count: u32,
        timeout: Duration,
    ) -> Result<()> {
        let progress = &Progress::new(timeout);
        limited("locator.click", progress, async {
            self.on_element(progress, selector, true, true, |element| async move {
                self.pointer(progress, &element, Pointer::Click { button, count })
                    .await
            })
            .await
        })
        .await
    }

    pub async fn hover(self: &Arc<Self>, selector: &str, timeout: Duration) -> Result<()> {
        let progress = &Progress::new(timeout);
        limited("locator.hover", progress, async {
            self.on_element(progress, selector, true, true, |element| async move {
                self.pointer(progress, &element, Pointer::Hover).await
            })
            .await
        })
        .await
    }

    pub async fn drag_to(
        self: &Arc<Self>,
        source: &str,
        target: &str,
        steps: u32,
        timeout: Duration,
    ) -> Result<()> {
        let progress = &Progress::new(timeout);
        limited("locator.dragTo", progress, async {
            self.on_element(progress, source, true, true, |element| async move {
                self.pointer(progress, &element, Pointer::Press).await
            })
            .await?;
            self.on_element(progress, target, true, false, |element| async move {
                self.pointer(progress, &element, Pointer::Release { steps })
                    .await
            })
            .await
        })
        .await
    }

    pub async fn fill(
        self: &Arc<Self>,
        selector: &str,
        value: &str,
        timeout: Duration,
    ) -> Result<()> {
        let progress = &Progress::new(timeout);
        limited("locator.fill", progress, async {
            self.on_element(progress, selector, true, true, |element| async move {
                self.retry(true, |_| async {
                    let answer = element
                        .try_call(
                            "async (helper, node, { value, frameVisible }) => \
                             (await helper.injected.checkElementStates(node, \
                             [\"visible\", \"enabled\", \"editable\"], frameVisible)) || \
                             helper.injected.fill(node, value)",
                            json!({"value": value, "frameVisible": element.frame_visible}),
                        )
                        .await?;
                    let Some(answer) = answer else {
                        return Ok(Step::Again(Blocked::NotConnected));
                    };
                    if answer == "needsinput" {
                        let mut input = self.input.lock().await;
                        if value.is_empty() {
                            input.press(self, "Delete").await?;
                        } else {
                            input.insert_text(self, value).await?;
                        }
                        return Ok(Step::Done(()));
                    }
                    Ok(blocked(progress, &answer))
                })
                .await
            })
            .await
        })
        .await
    }

    /// Selects options given as `{value}`, `{value, label}`, and gives the values now selected.
    pub async fn select_options(
        self: &Arc<Self>,
        selector: &str,
        options: &[Value],
        timeout: Duration,
    ) -> Result<Vec<String>> {
        let progress = &Progress::new(timeout);
        limited("locator.selectOption", progress, async {
            self.on_element(progress, selector, true, true, |element| async move {
                self.retry(true, |_| async {
                    let answer = element
                        .try_call(
                            "async (helper, node, { options, frameVisible }) => \
                             (await helper.injected.checkElementStates(node, \
                             [\"visible\", \"enabled\"], frameVisible)) || \
                             helper.injected.selectOptions(node, options)",
                            json!({"options": options, "frameVisible": element.frame_visible}),
                        )
                        .await?;
                    let Some(answer) = answer else {
                        return Ok(Step::Again(Blocked::NotConnected));
                    };
                    if let Some(selected) = answer.as_array() {
                        return Ok(Step::Done(
                            selected
                                .iter()
                                .filter_map(|value| value.as_str().map(str::to_owned))
                                .collect(),
                        ));
                    }
                    Ok(match blocked(progress, &answer) {
                        Step::Again(why) => Step::Again(why),
                        Step::Done(()) => Step::Done(Vec::new()),
                    })
                })
                .await
            })
            .await
        })
        .await
    }

    /// The first match once there is one, seen from `world`.
    async fn element(
        self: &Arc<Self>,
        progress: &Progress,
        selector: &str,
        world: World,
    ) -> Result<Element> {
        self.until(progress, &RETRY_QUERY, || async {
            self.settle_navigation().await;
            let Some(element) = self.query(selector, true, false).await? else {
                return Ok(None);
            };
            match world {
                World::Utility => Ok(Some(element)),
                // The node may have left with its document in between.
                World::Main => Ok(element.into_world(World::Main).await.ok()),
            }
        })
        .await
    }

    /// `locator.evaluate`: `function` gets the element and `argument`, among the page's scripts.
    pub async fn evaluate_on(
        self: &Arc<Self>,
        selector: &str,
        function: &str,
        argument: Value,
        timeout: Duration,
    ) -> Result<Value> {
        let progress = &Progress::new(timeout);
        limited("locator.evaluate", progress, async {
            let element = self.element(progress, selector, World::Main).await?;
            let mut answer = element
                .context
                .session
                .send(
                    "Runtime.callFunctionOn",
                    json!({
                        "functionDeclaration":
                            format!("function (argument) {{ return ({function})(this, argument); }}"),
                        "objectId": element.object,
                        "arguments": [{"value": argument}],
                        "returnByValue": true,
                        "awaitPromise": true,
                        "userGesture": true,
                    }),
                )
                .await
                .map_err(evaluation_error)?;
            if answer["exceptionDetails"].is_object() {
                return Err(script_error(&answer["exceptionDetails"]));
            }
            Ok(answer["result"]["value"].take())
        })
        .await
    }

    pub async fn scroll_to(self: &Arc<Self>, selector: &str, timeout: Duration) -> Result<()> {
        let progress = &Progress::new(timeout);
        limited("locator.scrollIntoViewIfNeeded", progress, async {
            let element = self.element(progress, selector, World::Utility).await?;
            let done = self
                .retry(true, |_| async {
                    match element.wait_for_states(progress, &["stable"], true).await? {
                        Step::Done(()) => {}
                        waiting @ Step::Again(_) => return Ok(waiting),
                    }
                    let scrolled = element.scroll_into_view().await?;
                    if matches!(scrolled, Step::Again(Blocked::Later)) {
                        progress.saw("element is not visible");
                    }
                    Ok(scrolled)
                })
                .await?;
            match done {
                Step::Done(()) => Ok(()),
                Step::Again(_) => Err(Error::other(NOT_ATTACHED)),
            }
        })
        .await
    }

    pub async fn bounding_box(
        self: &Arc<Self>,
        selector: &str,
        timeout: Duration,
    ) -> Result<Option<Rect>> {
        let progress = &Progress::new(timeout);
        limited("locator.boundingBox", progress, async {
            let element = self.element(progress, selector, World::Utility).await?;
            element.bounding_box().await
        })
        .await
    }

    pub async fn count(self: &Arc<Self>, selector: &str) -> Result<u64> {
        let counted = async {
            let Some(at) = self.resolve(selector, false).await? else {
                return Ok(0);
            };
            let (_, count) = self
                .in_frame(
                    &at.frame,
                    at.main,
                    "(helper, ...args) => helper.count(...args)",
                    vec![json!(selector), json!(at.index)],
                    None,
                )
                .await?;
            Ok(count.as_u64().unwrap_or_default())
        };
        counted
            .await
            .map_err(|error: Error| error.named("locator.count"))
    }

    /// The frame shown by the `<iframe>` a selector finds.
    pub async fn content_frame(
        self: &Arc<Self>,
        selector: &str,
        timeout: Duration,
    ) -> Result<Option<String>> {
        let progress = &Progress::new(timeout);
        limited("locator.elementHandle", progress, async {
            let element = self.element(progress, selector, World::Utility).await?;
            let node = element
                .context
                .session
                .send("DOM.describeNode", json!({"objectId": element.object}))
                .await?;
            Ok(node["node"]["frameId"]
                .as_str()
                .filter(|id| lock(&self.state).tree.frames.contains_key(*id))
                .map(str::to_owned))
        })
        .await
    }

    pub async fn set_input_files(
        self: &Arc<Self>,
        selector: &str,
        paths: &[String],
        timeout: Duration,
    ) -> Result<()> {
        all_exist(paths).await?;
        let progress = &Progress::new(timeout);
        limited("locator.setInputFiles", progress, async {
            self.on_element(progress, selector, false, true, |element| async move {
                match element.file_input(paths.len()).await? {
                    None => Ok(Step::Again(Blocked::NotConnected)),
                    Some(object) => {
                        element
                            .context
                            .session
                            .send(
                                "DOM.setFileInputFiles",
                                json!({"objectId": object, "files": paths}),
                            )
                            .await?;
                        Ok(Step::Done(()))
                    }
                }
            })
            .await
        })
        .await
    }

    /// What the page shows, as Playwright's indented list of roles with refs and boxes.
    pub async fn aria_snapshot(self: &Arc<Self>, timeout: Duration) -> Result<String> {
        let progress = &Progress::new(timeout);
        limited("page.ariaSnapshot", progress, async {
            let main = self.main_frame().ok_or_else(Error::closed)?;
            let tree = self.aria_tree(progress, "body,frameset").await?;
            let (_, rendered) = self
                .in_frame(
                    &main,
                    false,
                    "(helper, tree) => helper.renderAria(tree)",
                    vec![tree],
                    None,
                )
                .await?;
            Ok(rendered.as_str().unwrap_or_default().to_owned())
        })
        .await
    }

    async fn aria_tree(self: &Arc<Self>, progress: &Progress, selector: &str) -> Result<Value> {
        let mut found = self
            .until(progress, &ARIA_WAITS, || async {
                let Some(at) = self.resolve(selector, false).await? else {
                    return Ok(None);
                };
                let (_, tree) = self
                    .in_frame(
                        &at.frame,
                        at.main,
                        "(helper, ...args) => helper.aria(...args)",
                        vec![
                            json!(selector),
                            json!(at.index),
                            json!({"mode": "ai", "boxes": true}),
                        ],
                        None,
                    )
                    .await?;
                Ok((!tree.is_null()).then_some((at.frame, tree)))
            })
            .await?
            .1;
        let depths = found["iframeDepths"].take();
        let refs: Vec<String> = found["iframeRefs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|name| depths.get(name).is_some())
            .map(str::to_owned)
            .collect();
        let inner: Vec<_> = refs
            .iter()
            .map(|name| async move {
                let selector =
                    format!("aria-ref={name} >> internal:control=enter-frame >> body,frameset");
                let tree = Box::pin(self.aria_tree(progress, &selector)).await;
                (name.clone(), tree.unwrap_or_else(|_| json!([])))
            })
            .collect();
        let inner = futures_util::future::join_all(inner)
            .await
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        let mut tree = found["json"].take();
        fill_frames(&mut tree, &inner);
        Ok(tree)
    }
}

const ARIA_WAITS: [u64; 4] = [1000, 2000, 4000, 8000];

fn fill_frames(node: &mut Value, inner: &std::collections::HashMap<String, Value>) {
    if let Some(nodes) = node.as_array_mut() {
        for node in nodes {
            fill_frames(node, inner);
        }
        return;
    }
    if !node.is_object() {
        return;
    }
    if node["role"] == "iframe" && node["ref"].is_string() {
        let shown = node["ref"].as_str().and_then(|name| inner.get(name));
        if let Some(shown) = shown.filter(|shown| shown.as_array().is_some_and(|s| !s.is_empty())) {
            node["children"] = shown.clone();
        }
        return;
    }
    if let Some(children) = node.get_mut("children") {
        fill_frames(children, inner);
    }
}

struct Resolved {
    frame: String,
    /// Which part of the selector is about that frame.
    index: usize,
    main: bool,
    visible: bool,
}

/// A file a viewer sent for a picker.
#[derive(Debug, Clone)]
pub struct FilePayload {
    pub name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

impl Element {
    /// The file input this element stands for, checked against how many files it is to take.
    async fn file_input(&self, count: usize) -> Result<Option<String>> {
        let answer = self
            .run(
                "(helper, node, multiple) => {\
                   const input = helper.injected.retarget(node, \"follow-label\");\
                   if (!input) return null;\
                   const fail = (text) => { throw helper.injected.createStacklessError(text); };\
                   if (input.tagName !== \"INPUT\") fail(\"Node is not an HTMLInputElement\");\
                   if (multiple && !input.multiple && !input.webkitdirectory)\
                     fail(\"Non-multiple file input can only accept single file\");\
                   if (input.webkitdirectory)\
                     fail(\"[webkitdirectory] input requires passing a path to a directory\");\
                   return input;\
                 }",
                json!(count > 1),
                Some(&self._handles.group),
            )
            .await;
        match answer {
            Ok(answer) => Ok(answer["objectId"].as_str().map(str::to_owned)),
            Err(error) if error.is_final() => Err(error),
            Err(_) => Ok(None),
        }
    }
}

async fn all_exist(paths: &[String]) -> Result<()> {
    for path in paths {
        if let Err(error) = tokio::fs::metadata(path).await {
            return Err(Error::other(
                if error.kind() == std::io::ErrorKind::NotFound {
                    format!("ENOENT: no such file or directory, stat '{path}'")
                } else {
                    error.to_string()
                },
            ));
        }
    }
    Ok(())
}

impl FileChooser {
    /// The input's `accept`, or nothing when its document is gone. Not whether it is attached:
    /// upload helpers often click an input never added to the page.
    pub async fn accept(&self) -> Option<String> {
        let accept = self
            .element
            .call(
                "(helper, node) => node.ownerDocument === document\
                   ? node.getAttribute(\"accept\") ?? \"\" : null",
                Value::Null,
            )
            .await;
        accept.ok()?.as_str().map(str::to_owned)
    }

    pub async fn set_paths(&self, paths: &[String], timeout: Duration) -> Result<()> {
        all_exist(paths).await?;
        let progress = &Progress::new(timeout);
        limited("fileChooser.setFiles", progress, async {
            let object = self
                .element
                .file_input(paths.len())
                .await?
                .ok_or_else(|| Error::other(NOT_ATTACHED))?;
            self.element
                .context
                .session
                .send(
                    "DOM.setFileInputFiles",
                    json!({"objectId": object, "files": paths}),
                )
                .await?;
            Ok(())
        })
        .await
    }

    pub async fn set_files(&self, files: &[FilePayload]) -> Result<()> {
        let fail = |error: Error| error.named("fileChooser.setFiles");
        let detached = || Error::other(NOT_ATTACHED);
        let object = self
            .element
            .file_input(files.len())
            .await
            .map_err(fail)?
            .ok_or_else(|| fail(detached()))?;
        let payloads: Vec<Value> = files
            .iter()
            .map(|file| {
                use base64::Engine as _;
                json!({
                    "name": file.name,
                    "mimeType": file.mime_type,
                    "buffer": base64::engine::general_purpose::STANDARD.encode(&file.bytes),
                })
            })
            .collect();
        let page = self.element.page().map_err(fail)?;
        let context = &self.element.context;
        let (seq, world) = page.frame_seq(&self.element.frame, context);
        let helper = context.helper(seq, world).await.map_err(fail)?;
        context
            .call(
                helper,
                "(helper, node, files) => helper.injected.setInputFiles(node, files)",
                vec![Argument::Object(&object), Argument::Value(json!(payloads))],
                None,
            )
            .await
            .map_err(fail)?;
        Ok(())
    }
}

/// The mouse and keyboard as an agent uses them without an element.
impl Page {
    pub async fn mouse_click(
        self: &Arc<Self>,
        point: Point,
        button: Button,
        count: u32,
    ) -> Result<()> {
        let mut input = self.input.lock().await;
        input
            .click(self, point, button, count)
            .await
            .map_err(|error| error.named("mouse.click"))
    }

    pub async fn mouse_move(self: &Arc<Self>, point: Point) -> Result<()> {
        let mut input = self.input.lock().await;
        input
            .move_to(self, point, 1)
            .await
            .map_err(|error| error.named("mouse.move"))
    }

    pub async fn press(self: &Arc<Self>, keys: &str) -> Result<()> {
        let mut input = self.input.lock().await;
        input
            .press(self, keys)
            .await
            .map_err(|error| error.named("keyboard.press"))
    }

    pub async fn type_text(self: &Arc<Self>, text: &str) -> Result<()> {
        let mut input = self.input.lock().await;
        input
            .type_text(self, text)
            .await
            .map_err(|error| error.named("keyboard.type"))
    }

    pub async fn insert_text(self: &Arc<Self>, text: &str) -> Result<()> {
        let mut input = self.input.lock().await;
        input
            .insert_text(self, text)
            .await
            .map_err(|error| error.named("keyboard.insertText"))
    }
}
