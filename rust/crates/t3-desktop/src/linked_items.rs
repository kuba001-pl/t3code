//! The right panel's Linked items surface (`ThreadPullRequestsPanel.tsx`) and the "Link pull
//! request" dialog (`LinkPullRequestDialog.tsx`).
//!
//! Not ported: the merge and close buttons that show in the rows while Shift is held.

use std::collections::HashMap;

use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, ClickEvent, ClipboardItem, Context, Div, Entity,
    EventEmitter, FocusHandle, Focusable as _, FontWeight, InteractiveElement, IntoElement,
    KeyDownEvent, ListAlignment, ListState, MouseButton, ParentElement, Pixels, Point, Render,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Subscription, Window, div, list,
    px,
};
use serde_json::{Value, json};
use t3_client::t3_protocol::common::ThreadId;
use t3_client::t3_protocol::shell::ThreadShell;

use crate::branch_toolbar::pr_state_glyph;
use crate::context_menu::{self, Item, KeyOutcome, MenuState};
use crate::dialog::{self, Dismissed};
use crate::i18n::t;
use crate::pr_detail::{self, PrRef};
use crate::prefs::dp;
use crate::prefs::mono_font;
use crate::pull_requests::{RowLines, checks_icon, diff_stat, review_icon, row_lines};
use crate::session::{Session, request};
use crate::settings::widgets;
use crate::theme::Theme;
use crate::ui::{Tipped, host_mark, icon, middle_truncate, theme};

/// A pull request row: the link, how deep it sits in its stack, and on a stack's first row its
/// kind and size (`PullRequestListLine`).
#[derive(Clone, Debug, PartialEq)]
struct Line {
    link: Value,
    depth: usize,
    stack: Option<(bool, usize)>,
}

struct Chain {
    native: bool,
    layers: Vec<(Value, usize)>,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value[key].as_str().unwrap_or_default()
}

/// `threadPullRequestKeyOf`.
fn link_key(link: &Value) -> String {
    format!("{}#{}", repository_key(link), link["number"])
}

fn repository_key(link: &Value) -> String {
    format!("{}/{}", text(link, "host"), text(link, "repository")).to_lowercase()
}

fn instant(iso: &str) -> Option<i64> {
    crate::time::parse_iso_ms(iso)
}

/// `threadPullRequestUpdatedAtMs`.
fn updated_at(link: &Value) -> i64 {
    let at = link["snapshot"]["updatedAt"].as_str();
    instant(at.unwrap_or_else(|| text(link, "linkedAt"))).unwrap_or_default()
}

/// A layer that landed before its supposed parent was linked is not stacked on it.
fn landed_before_linked(link: &Value, parent: &Value) -> bool {
    let snapshot = &link["snapshot"];
    if text(snapshot, "state") == "open" {
        return false;
    }
    let landed = snapshot["mergedAt"]
        .as_str()
        .or(snapshot["closedAt"].as_str());
    landed
        .and_then(instant)
        .zip(instant(text(parent, "linkedAt")))
        .is_some_and(|(landed, linked)| landed < linked)
}

/// `resolveThreadPullRequestChains`: the host's own stacks, then links chained by base branch.
fn chains(links: &[Value]) -> Vec<Chain> {
    let mut native: Vec<(String, Vec<&Value>)> = Vec::new();
    let mut rest: Vec<&Value> = Vec::new();
    for link in links {
        if link["stack"].is_null() {
            rest.push(link);
            continue;
        }
        let key = format!("{}#stack:{}", repository_key(link), link["stack"]["id"]);
        match native.iter_mut().find(|(known, _)| *known == key) {
            Some((_, members)) => members.push(link),
            None => native.push((key, vec![link])),
        }
    }
    let mut chains: Vec<Chain> = native
        .into_iter()
        .map(|(_, mut members)| {
            let numbers: Vec<u64> = members
                .iter()
                .filter_map(|m| m["number"].as_u64())
                .collect();
            // Saved snapshots can lag behind newer members of the same stack.
            let mut order: Vec<u64> = Vec::new();
            let mut coverage = None;
            for member in &members {
                let layers: Vec<u64> = member["stack"]["layers"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|layer| layer["number"].as_u64())
                    .collect();
                let covered = layers.iter().filter(|n| numbers.contains(n)).count();
                if coverage.is_none_or(|best| (covered, layers.len()) > (best, order.len())) {
                    coverage = Some(covered);
                    order = layers;
                }
            }
            members.sort_by_key(|member| {
                let number = member["number"].as_u64();
                let at = order.iter().position(|layer| Some(*layer) == number);
                at.unwrap_or(order.len())
            });
            let layers = members.into_iter().cloned().enumerate();
            Chain {
                native: true,
                layers: layers.map(|(depth, link)| (link, depth)).collect(),
            }
        })
        .collect();

    let branch = |link: &Value, name: &str| {
        let branch = link["snapshot"][name].as_str()?;
        Some(format!("{}:{branch}", repository_key(link)))
    };
    // A head branch two links share names no parent.
    let mut heads: HashMap<String, Option<usize>> = HashMap::new();
    for (index, link) in rest.iter().enumerate() {
        if let Some(head) = branch(link, "headBranch") {
            heads
                .entry(head)
                .and_modify(|at| *at = None)
                .or_insert(Some(index));
        }
    }
    let parents: Vec<Option<usize>> = rest
        .iter()
        .enumerate()
        .map(|(index, link)| {
            let parent = heads.get(&branch(link, "baseBranch")?).copied().flatten()?;
            (parent != index && !landed_before_linked(link, rest[parent])).then_some(parent)
        })
        .collect();
    let mut placed = vec![false; rest.len()];
    let mut walk = |base: usize, chains: &mut Vec<Chain>| {
        let mut layers = Vec::new();
        let mut pending = vec![(base, 0)];
        while let Some((index, depth)) = pending.pop() {
            if std::mem::replace(&mut placed[index], true) {
                continue;
            }
            layers.push((rest[index].clone(), depth));
            let above = (0..rest.len())
                .rev()
                .filter(|child| parents[*child] == Some(index));
            pending.extend(above.map(|child| (child, depth + 1)));
        }
        if !layers.is_empty() {
            chains.push(Chain {
                native: false,
                layers,
            });
        }
    };
    for index in (0..rest.len()).filter(|index| parents[*index].is_none()) {
        walk(index, &mut chains);
    }
    // Links that name each other as their base have no bottom.
    for index in 0..rest.len() {
        walk(index, &mut chains);
    }
    chains
}

/// `pullRequestListLines`: the chain updated last first.
fn lines(links: &[Value]) -> Vec<Line> {
    let mut chains = chains(links);
    chains.sort_by_key(|chain| {
        let newest = chain.layers.iter().map(|(link, _)| updated_at(link)).max();
        std::cmp::Reverse(newest)
    });
    chains
        .into_iter()
        .flat_map(|chain| {
            let size = chain.layers.len();
            let native = chain.native;
            chain
                .layers
                .into_iter()
                .enumerate()
                .map(move |(index, (link, depth))| Line {
                    link,
                    depth,
                    stack: (index == 0 && size > 1).then_some((native, size)),
                })
        })
        .collect()
}

/// Whether several links are the layers of one stack.
pub fn is_one_chain(links: &[&Value]) -> bool {
    let links: Vec<Value> = links.iter().copied().cloned().collect();
    chains(&links).len() == 1
}

/// `LINKED_ITEMS_PREVIEW_LIMIT`.
pub const PREVIEW: usize = 8;

/// `ThreadPullRequestMiniListItem`: one line about a pull request.
pub fn mini_row(
    number: &Value,
    title: String,
    state: Option<&str>,
    depth: usize,
    theme: &Theme,
) -> Div {
    let (glyph, tone) = match state {
        Some(state) => pr_state_glyph(state, theme),
        None => (pr_state_glyph("open", theme).0, theme.muted_foreground),
    };
    div()
        .flex()
        .min_w_0()
        .items_center()
        .gap_2()
        .pl(dp(12. * depth.min(3) as f32))
        .child(icon(glyph, dp(12.), tone))
        .child(
            div()
                .flex_none()
                .font_family(mono_font())
                .child(format!("#{number}")),
        )
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(theme.foreground.opacity(0.75))
                .child(title),
        )
}

/// The lines of `ThreadPullRequestsMiniList`, each with its pull request's address, and how many
/// it leaves out.
pub fn mini_rows(links: &[Value], theme: &Theme) -> (Vec<(String, Div)>, usize) {
    let lines = lines(links);
    let hidden = lines.len().saturating_sub(PREVIEW);
    let rows = lines.into_iter().take(PREVIEW).map(|line| {
        let snapshot = &line.link["snapshot"];
        let state = match text(snapshot, "state") {
            "" => None,
            "open" if snapshot["isDraft"] == Value::Bool(true) => Some("draft"),
            state => Some(state),
        };
        let title = snapshot["title"]
            .as_str()
            .unwrap_or_else(|| text(&line.link, "repository"));
        let row = mini_row(
            &line.link["number"],
            title.to_owned(),
            state,
            line.depth,
            theme,
        )
        .children(line.stack.map(|(native, size)| {
            let kind = if native { "stack" } else { "chain" };
            div()
                .ml_auto()
                .flex_none()
                .pl_1()
                .text_size(dp(10.))
                .child(format!("{kind} · {size}"))
        }));
        (text(&line.link, "url").to_owned(), row)
    });
    (rows.collect(), hidden)
}

/// `ThreadPullRequestsMiniList`, the foot of a thread's hover card.
pub fn mini_list(links: &[Value], theme: &Theme) -> Option<Div> {
    let (rows, hidden) = mini_rows(links, theme);
    if rows.is_empty() {
        return None;
    }
    Some(
        div()
            .flex()
            .flex_col()
            .gap_1()
            .pt_2()
            .pl(dp(2.))
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .text_color(theme.muted_foreground)
            .children(rows.into_iter().map(|(_, row)| row))
            .when(hidden > 0, |list| {
                list.child(div().px_1().child(tr!("+{} more", _ = hidden)))
            }),
    )
}

/// `LinkedIssueRow` in a badge's hover list, from what the link and its last answer say.
pub fn issue_preview(
    index: usize,
    link: &Value,
    state: Option<&Value>,
    theme: &Theme,
) -> Stateful<Div> {
    let muted = theme.muted_foreground;
    let (glyph, tone) = match state {
        Some(state) => crate::issues::state_glyph(state, theme),
        None => ("circle-dot", muted),
    };
    row_frame(("issue-preview", index), theme)
        .pl_2()
        .child(icon(glyph, dp(16.), tone))
        .child(row_lines(
            RowLines {
                number: div()
                    .child(text(link, "displayKey").to_owned())
                    .into_any_element(),
                title: text(link, "title").to_owned(),
                signals: Vec::new(),
                status: None,
                meta: vec![
                    host_mark(text(link, "tracker"), dp(12.), muted).into_any_element(),
                    div()
                        .min_w_0()
                        .truncate()
                        .child(text(link, "scope").to_owned())
                        .into_any_element(),
                ],
                updated: crate::time::relative_ago(text(link, "linkedAt"), crate::time::now()),
            },
            theme,
        ))
}

pub enum LinkedItemsEvent {
    PullRequest(PrRef),
    Issue(Value),
    /// Open the "Link pull request" dialog.
    Link(ThreadId),
}

/// What one list entry shows.
#[derive(Clone, PartialEq)]
enum Entry {
    IssuesHeading,
    Issue(Value),
    PullRequestsHeading { below: bool },
    PullRequest(Line),
}

pub struct LinkedItems {
    session: Entity<Session>,
    pub thread: ThreadId,
    entries: Vec<Entry>,
    list: ListState,
    /// Issue details by the link's key; `None` while reading or when the read failed.
    issues: HashMap<String, Option<Value>>,
    /// The open row menu and its link.
    menu: Option<(MenuState, Value)>,
    focus: FocusHandle,
}

impl EventEmitter<LinkedItemsEvent> for LinkedItems {}

impl LinkedItems {
    pub fn new(session: Entity<Session>, thread: ThreadId, cx: &mut Context<Self>) -> Self {
        cx.observe(&session, |this, _, cx| this.refresh(cx))
            .detach();
        let mut this = Self {
            session,
            thread,
            entries: Vec::new(),
            list: ListState::new(0, ListAlignment::Top, dp(440.)),
            issues: HashMap::new(),
            menu: None,
            focus: cx.focus_handle(),
        };
        this.refresh(cx);
        this
    }

    fn shell<'a>(&self, cx: &'a App) -> Option<&'a ThreadShell> {
        self.session.read(cx).shell.threads.get(&self.thread)
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let Some(thread) = self.shell(cx) else {
            return;
        };
        let links: Vec<Value> = pr_detail::links(thread).cloned().collect();
        let issues = thread.extra.get("issues").and_then(Value::as_array);
        let issues = issues.cloned().unwrap_or_default();
        let mut entries = Vec::new();
        if !issues.is_empty() {
            entries.push(Entry::IssuesHeading);
            entries.extend(issues.iter().cloned().map(Entry::Issue));
            if !links.is_empty() {
                entries.push(Entry::PullRequestsHeading { below: true });
            }
        }
        entries.extend(lines(&links).into_iter().map(Entry::PullRequest));
        for link in &issues {
            self.read_issue(link, cx);
        }
        if entries != self.entries {
            if entries.len() == self.entries.len() {
                self.list.remeasure();
            } else {
                self.list.reset(entries.len());
            }
            self.entries = entries;
            cx.notify();
        }
    }

    fn read_issue(&mut self, link: &Value, cx: &mut Context<Self>) {
        let key = issue_key(link);
        if self.issues.contains_key(&key) {
            return;
        }
        self.issues.insert(key.clone(), None);
        let input = json!({
            "projectId": link["projectId"],
            "tracker": link["tracker"],
            "host": link["host"],
            "scope": link["scope"],
            "key": link["key"],
        });
        request(
            &self.session,
            "issues.detail",
            input,
            cx,
            move |this: &mut Self, result, cx| {
                this.issues.insert(key, result.ok());
                cx.notify();
            },
        );
    }

    /// `useOpenPrLink`.
    fn open_link(&self, link: &Value, event: Option<&ClickEvent>, cx: &mut Context<Self>) {
        let url = text(link, "url");
        let keys = event.map(ClickEvent::modifiers).unwrap_or_default();
        let external = keys.platform || keys.control || keys.shift || keys.alt;
        let in_app = crate::settings::store::client_value("pullRequestLinksOpenInApp", cx)
            != Value::Bool(false);
        let project = self.shell(cx).map(|thread| thread.project_id.clone());
        match project.and_then(|project| PrRef::from_url(&project, url)) {
            Some(reference) if in_app && !external => {
                cx.emit(LinkedItemsEvent::PullRequest(reference));
            }
            _ => cx.open_url(url),
        }
    }

    fn open_menu(
        &mut self,
        link: &Value,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let snapshot = &link["snapshot"];
        let open = snapshot.is_null() || text(snapshot, "state") == "open";
        let watching = !link["watch"].is_null();
        let watchable = self.session.read(cx).supports("threadPullRequestWatch")
            && open
            && (watching || self.shell(cx).is_some_and(can_start_watch));
        let mut items = vec![
            Item::new("copy", t("Copy link")).icon("link"),
            Item::new("open", crate::i18n::meaning(0x115c_69de_3202_f664, "Open"))
                .icon("arrow-up-right"),
        ];
        if watchable {
            items.push(if watching {
                Item::new("watch", t("Stop watching")).icon("eye-off")
            } else {
                Item::new("watch", t("Watch for changes")).icon("eye")
            });
        }
        let unlink = if text(link, "source") == "stack" {
            t("Dismiss from thread")
        } else {
            t("Unlink from thread")
        };
        items.push(Item::new("unlink", unlink).icon("unlink-2"));
        let mut menu = MenuState::new(items, position);
        menu.app_menu = true;
        self.menu = Some((menu, link.clone()));
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn pick(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some((_, link)) = self.menu.take() else {
            return;
        };
        cx.notify();
        let mut fields = json!({
            "host": link["host"],
            "repository": link["repository"],
            "number": link["number"],
        });
        let (kind, title) = match id {
            "copy" => {
                cx.write_to_clipboard(ClipboardItem::new_string(text(&link, "url").to_owned()));
                return;
            }
            "open" => return self.open_link(&link, None, cx),
            "watch" => {
                let watching = !link["watch"].is_null();
                fields["watching"] = json!(!watching);
                let title = if watching {
                    "Failed to stop watching the pull request"
                } else {
                    "Failed to watch the pull request"
                };
                ("thread.pull-request.watch", title)
            }
            _ => (
                "thread.pull-request.unlink",
                "Failed to unlink the pull request",
            ),
        };
        let thread = self.thread.clone();
        self.session.update(cx, |session, cx| {
            session.thread_command(kind, &thread, fields, cx, move |_, error, cx| {
                if let Some(error) = error {
                    pr_detail::toast_error(title, error, cx);
                }
            });
        });
    }

    fn on_key(&mut self, event: &KeyDownEvent, cx: &mut Context<Self>) {
        let Some((menu, _)) = self.menu.as_mut() else {
            return;
        };
        match menu.key(&event.keystroke.key) {
            KeyOutcome::Pick(id) => self.pick(&id, cx),
            KeyOutcome::Dismiss => self.menu = None,
            KeyOutcome::Moved | KeyOutcome::Ignored => {}
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn entry(&self, index: usize, theme: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let heading = |label: &'static str| {
            div()
                .py_1()
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.muted_foreground)
                .child(label)
        };
        let row = match self.entries.get(index) {
            Some(Entry::IssuesHeading) => heading(t("Issues")).px_2().into_any_element(),
            Some(Entry::PullRequestsHeading { below }) => heading(t("Pull requests"))
                .px_3()
                .when(*below, |row| {
                    row.mt_2()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border.opacity(0.6))
                })
                .into_any_element(),
            Some(Entry::Issue(link)) => self.issue_row(index, link, theme, cx),
            Some(Entry::PullRequest(line)) => self.pull_request_row(index, line, theme, cx),
            None => return div().into_any_element(),
        };
        div()
            .px(dp(6.))
            .when(index == 0, |row| row.pt(dp(6.)))
            .when(index + 1 == self.entries.len(), |row| row.pb(dp(6.)))
            .child(row)
            .into_any_element()
    }

    fn issue_row(
        &self,
        index: usize,
        link: &Value,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detail = self.issues.get(&issue_key(link)).and_then(Option::as_ref);
        let (glyph, tone) = match detail {
            Some(detail) => crate::issues::state_glyph(&detail["state"], theme),
            None => ("circle-dot", theme.muted_foreground),
        };
        let muted = theme.muted_foreground;
        let comments = detail
            .and_then(|d| d["commentCount"].as_u64())
            .filter(|n| *n > 0);
        let assignees: Vec<Value> = detail
            .and_then(|detail| detail["assignees"].as_array())
            .cloned()
            .unwrap_or_default();
        let status = (comments.is_some() || !assignees.is_empty()).then(|| {
            div()
                .flex()
                .items_center()
                .gap(dp(6.))
                .children(faces(&assignees, theme))
                .children(comments.map(|count| {
                    div()
                        .flex()
                        .items_center()
                        .gap(dp(2.))
                        .text_color(muted)
                        .child(icon("message-square", dp(12.), muted))
                        .child(count.to_string())
                }))
                .into_any_element()
        });
        let author = detail.and_then(|d| d["author"]["login"].as_str());
        let updated = detail.map_or(text(link, "linkedAt"), |d| text(d, "updatedAt"));
        let open = link.clone();
        row_frame(("linked-issue", index), theme)
            .pl_2()
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                let keys = event.modifiers();
                let external = keys.platform || keys.control || keys.shift || keys.alt;
                if external || !this.session.read(cx).supports("issues") {
                    cx.open_url(text(&open, "url"));
                } else {
                    cx.emit(LinkedItemsEvent::Issue(open.clone()));
                }
            }))
            .child(icon(glyph, dp(16.), tone))
            .child(row_lines(
                RowLines {
                    number: div()
                        .child(text(link, "displayKey").to_owned())
                        .into_any_element(),
                    title: detail
                        .map_or(text(link, "title"), |d| text(d, "title"))
                        .to_owned(),
                    signals: Vec::new(),
                    status,
                    meta: author
                        .map(|author| crate::issues::actor(author, theme).into_any_element())
                        .into_iter()
                        .chain([
                            host_mark(text(link, "tracker"), dp(12.), muted).into_any_element(),
                            div()
                                .min_w_0()
                                .truncate()
                                .child(text(link, "scope").to_owned())
                                .into_any_element(),
                        ])
                        .collect(),
                    updated: crate::time::relative_ago(updated, crate::time::now()),
                },
                theme,
            ))
            .into_any_element()
    }

    fn pull_request_row(
        &self,
        index: usize,
        line: &Line,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let link = &line.link;
        let snapshot = &link["snapshot"];
        let known = !snapshot.is_null();
        let draft = snapshot["isDraft"] == true;
        let open = !known || text(snapshot, "state") == "open";
        let muted = theme.muted_foreground;
        let (glyph, tone) = if known {
            let state = if open && draft {
                "draft"
            } else {
                text(snapshot, "state")
            };
            pr_state_glyph(state, theme)
        } else {
            ("git-pull-request-arrow", muted)
        };
        let conflicting = known && open && !draft && snapshot["mergeability"] == "conflicting";
        let source = match text(link, "source") {
            "created" => t("Created from this thread"),
            "agent" => t("Linked by the agent"),
            "stack" => t("Found in the stack"),
            _ => t("Linked by you"),
        };
        let now = crate::time::now();
        let linked = crate::time::relative_ago(text(link, "linkedAt"), now);
        let mut signals = Vec::new();
        if open {
            if !link["watch"].is_null() {
                signals.push(
                    div()
                        .id(("linked-watch", index))
                        .child(icon("eye", dp(14.), theme.foreground))
                        .tip(
                            t("Watching: the agent wakes when checks finish, someone comments, or the branch conflicts"),
                        )
                        .into_any_element(),
                );
            }
            signals.extend(checks_icon(
                ("linked-checks", index),
                &snapshot["checksState"],
                theme,
            ));
            signals.extend(review_icon(
                ("linked-review", index),
                &snapshot["reviewDecision"],
                theme,
            ));
        }
        let mut meta = Vec::new();
        if let Some((native, size)) = line.stack {
            let label = if native {
                tr!(
                    "{host} stack of {size}: merging a layer lands the ones below it.",
                    host = "GitHub",
                    size
                )
            } else {
                tr!(
                    "{size} pull requests chained by base branch.",
                    size,
                    terms = "other"
                )
            };
            let ink = theme.foreground.opacity(0.7);
            meta.push(
                div()
                    .id(("linked-stack", index))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(dp(2.))
                    .text_color(ink)
                    .child(icon("layers", dp(12.), ink))
                    .child(size.to_string())
                    .tip(label)
                    .into_any_element(),
            );
        }
        if let Some(author) = snapshot["author"]["login"].as_str() {
            meta.push(author_label(author, theme));
        }
        let repository = text(link, "repository").to_owned();
        if known {
            meta.push(
                div()
                    .id(("linked-repository", index))
                    .flex()
                    .min_w_0()
                    .max_w(dp(128.))
                    .font_family(mono_font())
                    .child(middle_truncate(repository.clone()))
                    .tip(repository.clone())
                    .into_any_element(),
            );
            meta.push(
                div()
                    .flex()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .font_family(mono_font())
                    .child(middle_truncate(text(snapshot, "headBranch").to_owned()))
                    .child(div().flex_none().child("\u{2192}"))
                    .child(
                        middle_truncate(text(snapshot, "baseBranch").to_owned())
                            .max_w(gpui_kit::relative(0.45))
                            .flex_none(),
                    )
                    .into_any_element(),
            );
        } else {
            meta.push(
                div()
                    .min_w_0()
                    .truncate()
                    .font_family(mono_font())
                    .child(format!("{}/{repository}", text(link, "host")))
                    .into_any_element(),
            );
        }
        let number = link["number"].as_u64().unwrap_or_default();
        let count = |key: &str| snapshot[key].as_u64().unwrap_or_default();
        let group: SharedString = format!("linked-row-{index}").into();
        let menu_open = self
            .menu
            .as_ref()
            .is_some_and(|(_, at)| link_key(at) == link_key(link));
        let mark = div()
            .relative()
            .flex()
            .flex_none()
            .child(icon(glyph, dp(16.), tone))
            .children(conflicting.then(|| {
                div()
                    .id(("linked-conflict", index))
                    .absolute()
                    .right(dp(-4.))
                    .bottom(dp(-4.))
                    .rounded(dp(3.))
                    .bg(theme.background)
                    .child(icon("triangle-alert", dp(12.), theme.destructive))
                    .tip(tr!(
                        "Conflicts with {baseBranch}",
                        baseBranch = text(snapshot, "baseBranch")
                    ))
            }));
        #[allow(clippy::cast_precision_loss)]
        let indent = dp(8. + line.depth.min(3) as f32 * 20.);
        let (click, right, dots) = (link.clone(), link.clone(), link.clone());
        row_frame(("linked-pr", index), theme)
            .group(group.clone())
            .relative()
            .pl(indent)
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                this.open_link(&click, Some(event), cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    this.open_menu(&right, event.position, window, cx);
                }),
            )
            .when(line.depth > 0, |row| {
                row.child(
                    div()
                        .flex_none()
                        .ml(dp(-8.))
                        .h(dp(24.))
                        .w(px(1.))
                        .bg(theme.border.opacity(0.7)),
                )
            })
            .child(mark)
            .child(row_lines(
                RowLines {
                    number: div()
                        .id(("linked-number", index))
                        .child(format!("#{number}"))
                        .tip(format!("{source} \u{b7} {linked}"))
                        .into_any_element(),
                    title: if known {
                        text(snapshot, "title").to_owned()
                    } else {
                        repository
                    },
                    signals,
                    status: diff_stat(count("additions"), count("deletions"), theme),
                    meta,
                    updated: snapshot["updatedAt"]
                        .as_str()
                        .map(|at| crate::time::relative_ago(at, now))
                        .unwrap_or_default(),
                },
                theme,
            ))
            .child(
                div()
                    .absolute()
                    .right(dp(4.))
                    .bottom(dp(2.))
                    .rounded(dp(6.))
                    .bg(theme.background)
                    .when(!menu_open, |dots| {
                        dots.invisible().group_hover(group, Styled::visible)
                    })
                    .child(
                        widgets::ghost_button(
                            ("linked-menu", index),
                            Some("ellipsis"),
                            None,
                            20.,
                            theme,
                        )
                        .on_click(cx.listener(
                            move |this, event: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                this.open_menu(&dots, event.position(), window, cx);
                            },
                        )),
                    ),
            )
            .into_any_element()
    }

    fn footer(&self, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let snapshots: Vec<&Value> = self
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::PullRequest(line) => Some(&line.link["snapshot"]),
                _ => None,
            })
            .collect();
        let linked = snapshots.len();
        let open = snapshots
            .iter()
            .filter(|snapshot| matches!(snapshot["state"].as_str(), None | Some("open")))
            .count();
        let synced = snapshots
            .iter()
            .filter_map(|s| s["syncedAt"].as_str())
            .max();
        let mut summary = String::new();
        if linked > 0 {
            summary = tr!(
                "{openCount} open · {linkCount} linked",
                openCount = open,
                linkCount = linked
            );
        }
        if let Some(at) = synced {
            let ago = crate::time::relative_ago(at, crate::time::now());
            summary.push_str(" \u{b7} ");
            summary.push_str(&tr!("synced {}", _ = ago));
        }
        div()
            .flex()
            .flex_none()
            .items_center()
            .justify_between()
            .px_2()
            .py(dp(6.))
            .border_t_1()
            .border_color(theme.border.opacity(0.6))
            .text_size(dp(11.))
            .line_height(dp(16.))
            .text_color(theme.muted_foreground)
            .child(summary)
            .child(
                widgets::ghost_button(
                    "link-pull-request",
                    Some("plus"),
                    Some(crate::i18n::meaning(0x7d16_0729_d1af_cd58, "Link pull request").into()),
                    24.,
                    theme,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.emit(LinkedItemsEvent::Link(this.thread.clone()));
                })),
            )
    }

    fn row_menu(&self, theme: &Theme, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (menu, _) = self.menu.as_ref()?;
        let (pick, hover, dismiss) = (cx.entity(), cx.entity(), cx.entity());
        Some(context_menu::render(
            menu,
            theme,
            move |id, _, cx| pick.update(cx, |this, cx| this.pick(id, cx)),
            move |target, _, cx| {
                hover.update(cx, |this, cx| {
                    if let Some((menu, _)) = this.menu.as_mut()
                        && menu.hover(target)
                    {
                        cx.notify();
                    }
                });
            },
            move |_, cx| {
                dismiss.update(cx, |this, cx| {
                    this.menu = None;
                    cx.notify();
                });
            },
        ))
    }
}

/// `canStartThreadPullRequestWatch`.
fn can_start_watch(thread: &ThreadShell) -> bool {
    thread.archived_at.is_none()
        && thread.settled_at.is_none()
        && thread.settled_override.as_deref() != Some("settled")
        && thread.lineage.relationship_to_parent.as_deref() != Some("subagent")
}

fn issue_key(link: &Value) -> String {
    ["tracker", "host", "scope", "key"]
        .map(|part| text(link, part))
        .join("\n")
}

/// `PULL_REQUEST_ROW_CLASS`.
fn row_frame(id: (&'static str, usize), theme: &Theme) -> Stateful<Div> {
    let hover = theme.accent.opacity(0.6);
    div()
        .id(id)
        .flex()
        .w_full()
        .items_center()
        .gap_2()
        .rounded(dp(6.))
        .py_1()
        .pr_1()
        .cursor_pointer()
        .hover(move |style| style.bg(hover))
}

/// The first three assignees' avatars and how many more there are.
pub fn faces(assignees: &[Value], theme: &Theme) -> Option<Stateful<Div>> {
    if assignees.is_empty() {
        return None;
    }
    let more = assignees.len().saturating_sub(3);
    let names: Vec<&str> = (assignees.iter())
        .map(|person| Some(text(person, "name")).filter(|name| !name.is_empty()))
        .zip(assignees)
        .map(|(name, person)| name.unwrap_or_else(|| text(person, "login")))
        .collect();
    let names = match names.as_slice() {
        [rest @ .., last] if rest.len() > 1 => {
            tr!("{first}, and {last}", first = rest.join(", "), last)
        }
        names => names.join(" and "),
    };
    let shown = assignees.iter().take(3).enumerate();
    Some(
        div()
            .id("assignees")
            .flex()
            .flex_none()
            .items_center()
            .children(shown.map(|(at, person)| {
                crate::issues::avatar(text(person, "login"), 14., theme)
                    .when(at > 0, |face| face.ml(dp(-4.)))
            }))
            .children((more > 0).then(|| div().ml_1().child(format!("+{more}"))))
            .tip(tr!("Assignees: {names}", names)),
    )
}

/// `PullRequestRowAuthor`.
fn author_label(login: &str, theme: &Theme) -> AnyElement {
    div()
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .child(crate::issues::avatar(login, 14., theme))
        .child(div().max_w(dp(112.)).truncate().child(login.to_owned()))
        .into_any_element()
}

impl Render for LinkedItems {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let root = div()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| this.on_key(event, cx)))
            .flex()
            .flex_col()
            .size_full()
            .min_h_0();
        if self.entries.is_empty() {
            return root
                .items_center()
                .justify_center()
                .gap_2()
                .p_6()
                .text_center()
                .child(icon("link-2", dp(24.), theme.muted_foreground.opacity(0.6)))
                .child(
                    div()
                        .text_sm()
                        .line_height(dp(20.))
                        .font_weight(FontWeight::MEDIUM)
                        .child(t("No linked pull requests")),
                )
                .child(
                    div()
                        .max_w(dp(240.))
                        .text_xs()
                        .line_height(dp(16.))
                        .text_color(theme.muted_foreground)
                        .child(t("Pull requests the agent opens from this thread land here. Link one yourself from a URL or a number.")),
                )
                .child(
                    widgets::outline_button(
                        "link-pull-request",
                        Some("plus"),
                        crate::i18n::meaning(0x7d16_0729_d1af_cd58, "Link pull request"),
                        false,
                        &theme,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.emit(LinkedItemsEvent::Link(this.thread.clone()));
                    })),
                )
                .into_any_element();
        }
        let view = cx.entity();
        let row_theme = theme.clone();
        let rows = list(self.list.clone(), move |index, _, cx| {
            view.update(cx, |this, cx| this.entry(index, &row_theme, cx))
        });
        root.child(div().flex_1().min_h_0().child(rows.size_full()))
            .child(self.footer(&theme, cx))
            .children(self.row_menu(&theme, cx))
            .into_any_element()
    }
}

/// `resolveLinkPullRequestInput`: a full URL, or a number in the thread's own repository.
fn resolve(
    reference: &str,
    project: &str,
    identity: &Value,
) -> Option<Result<(PrRef, String), String>> {
    let typed = reference.trim();
    if let Some(found) = PrRef::from_url(project, typed) {
        return Some(Ok((found, typed.to_owned())));
    }
    let number: u64 = typed.strip_prefix('#').unwrap_or(typed).parse().ok()?;
    if number == 0 {
        return None;
    }
    let repository = identity["displayName"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            let owner = identity["owner"].as_str()?;
            Some(format!("{owner}/{}", identity["name"].as_str()?))
        });
    let Some(repository) = repository else {
        return Some(Err(t("Paste the full pull request URL; this thread has no repository to resolve the number against.").into()));
    };
    let provider = text(identity, "provider");
    let site = identity["webUrl"]
        .as_str()
        .map(|url| url.trim_end_matches('/').to_owned())
        .or_else(|| {
            let host = match provider {
                "github" => "github.com",
                "gitlab" => "gitlab.com",
                _ => return None,
            };
            Some(format!("https://{host}/{repository}"))
        });
    let url = site.and_then(|site| match provider {
        "github" => Some(format!("{site}/pull/{number}")),
        "gitlab" => Some(format!("{site}/-/merge_requests/{number}")),
        "forgejo" => Some(format!("{site}/pulls/{number}")),
        "bitbucket" => Some(format!("{site}/pull-requests/{number}")),
        _ => None,
    });
    Some(
        match url.and_then(|url| Some((PrRef::from_url(project, &url)?, url))) {
            Some(found) => Ok(found),
            None => Err(tr!(
                "Paste a full URL; this project's host has no known {changeRequest} URL.",
                changeRequest = t("pull request")
            )),
        },
    )
}

pub struct LinkDialog {
    session: Entity<Session>,
    thread: ThreadId,
    project: String,
    identity: Value,
    input: Entity<InputState>,
    dirty: bool,
    pending: bool,
    error: Option<String>,
    /// Cancel and Link; the field comes first.
    stops: [FocusHandle; 2],
    _events: Subscription,
}

impl EventEmitter<Dismissed> for LinkDialog {}

impl LinkDialog {
    pub fn new(
        session: Entity<Session>,
        thread: ThreadId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input =
            cx.new(|cx| InputState::new(window, cx).placeholder(t("Pull request URL or #42")));
        let events = cx.subscribe(&input, |this, _, event: &InputEvent, cx| match event {
            InputEvent::Change => {
                this.dirty = true;
                this.error = None;
                cx.notify();
            }
            InputEvent::PressEnter { .. } => this.submit(cx),
            _ => cx.notify(),
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        let read = session.read(cx);
        let project = read
            .shell
            .threads
            .get(&thread)
            .map(|thread| thread.project_id.clone());
        let project = project.unwrap_or_default();
        let identity = read
            .shell
            .projects
            .iter()
            .find(|candidate| candidate.id.clone() == project)
            .and_then(|project| project.extra.get("repositoryIdentity"))
            .cloned()
            .unwrap_or_default();
        Self {
            session,
            thread,
            project,
            identity,
            input,
            dirty: false,
            pending: false,
            error: None,
            stops: [cx.focus_handle(), cx.focus_handle()],
            _events: events,
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        if self.pending {
            return;
        }
        self.dirty = true;
        let typed = self.input.read(cx).value();
        cx.notify();
        let Some(Ok((reference, url))) = resolve(&typed, &self.project, &self.identity) else {
            return;
        };
        self.pending = true;
        self.error = None;
        let command = json!({
            "type": "thread.pull-request.link",
            "commandId": crate::issues::uuid_v4(),
            "threadId": self.thread,
            "host": reference.host,
            "repository": reference.repository,
            "number": reference.number,
            "url": url,
            "source": "manual",
        });
        let method = "orchestration.dispatchCommand";
        request(
            &self.session,
            method,
            command,
            cx,
            |this: &mut Self, result, cx| {
                this.pending = false;
                match result {
                    Ok(_) => cx.emit(Dismissed),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            },
        );
    }

    fn close(&self, cx: &mut Context<Self>) {
        if !self.pending {
            cx.emit(Dismissed);
        }
    }
}

impl Render for LinkDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx).clone();
        let typed = self.input.read(cx).value();
        let resolved = resolve(&typed, &self.project, &self.identity);
        let problem = if !self.dirty {
            None
        } else if typed.trim().is_empty() {
            Some(t("Paste a pull request URL or enter 123 / #123.").to_owned())
        } else {
            match &resolved {
                None => Some(t("Use a pull request URL, 123, or #123.").to_owned()),
                Some(Err(error)) => Some(error.clone()),
                Some(Ok(_)) => None,
            }
        };
        let problem = problem.or_else(|| self.error.clone());
        let blocked = self.pending || !matches!(resolved, Some(Ok(_)));
        let note = |ink| {
            div()
                .truncate()
                .text_xs()
                .line_height(dp(16.))
                .text_color(ink)
        };
        let body = div()
            .flex()
            .flex_col()
            .gap_4()
            .child(crate::thread_details::script_editor::input_box(
                &self.input,
                window,
                &theme,
                cx,
            ))
            .children(resolved.and_then(Result::ok).map(|(found, _)| {
                note(theme.muted_foreground).child(format!(
                    "{}/{} #{}",
                    found.host.unwrap_or_default(),
                    found.repository,
                    found.number
                ))
            }))
            .children(
                problem.map(|problem| note(theme.destructive).whitespace_normal().child(problem)),
            );
        let [cancel, link] = &self.stops;
        let footer = dialog::footer(&theme)
            .child(
                dialog::cancel_button(true, cancel, &theme)
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .child(
                dialog::submit_button(
                    true,
                    if self.pending {
                        t("Linking...")
                    } else {
                        crate::i18n::meaning(0x3e42_814d_5a07_cf27, "Link")
                    },
                    blocked,
                    link,
                    &theme,
                )
                .when(!blocked, |button| {
                    button.on_click(cx.listener(|this, _, _, cx| this.submit(cx)))
                }),
            );
        let close = cx.entity().downgrade();
        dialog::Frame {
            id: "link-pull-request-dialog",
            width: 576.,
            title: crate::i18n::meaning(0x7d16_0729_d1af_cd58, "Link pull request").into(),
            description: Some(
                t("Attach a pull request to this thread by its URL, or by its number for this thread's repository.")
                    .into(),
            ),
            stops: vec![self.input.read(cx).focus_handle(cx), cancel.clone(), link.clone()],
            ..Default::default()
        }
        .render(body, footer, &theme, move |_, cx| {
            let _ = close.update(cx, |this, cx| this.close(cx));
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(number: u64, head: &str, base: &str, day: u32) -> Value {
        json!({
            "host": "github.com",
            "repository": "acme/widgets",
            "number": number,
            "url": format!("https://github.com/acme/widgets/pull/{number}"),
            "source": "manual",
            "linkedAt": "2026-01-01T00:00:00.000Z",
            "stack": null,
            "snapshot": {
                "state": "open",
                "headBranch": head,
                "baseBranch": base,
                "updatedAt": format!("2026-02-{day:02}T00:00:00.000Z"),
            },
        })
    }

    #[test]
    fn links_chained_by_base_branch_sit_under_their_parent() {
        let links = [
            link(3, "c", "b", 1),
            link(9, "z", "main", 5),
            link(1, "a", "main", 1),
            link(2, "b", "a", 9),
        ];
        let shown: Vec<_> = lines(&links)
            .into_iter()
            .map(|line| {
                (
                    line.link["number"].as_u64().unwrap(),
                    line.depth,
                    line.stack,
                )
            })
            .collect();
        assert_eq!(
            shown,
            [
                (1, 0, Some((false, 3))),
                (2, 1, None),
                (3, 2, None),
                (9, 0, None)
            ]
        );
        // Two links based on each other still show, once each.
        let ring = [link(1, "a", "b", 1), link(2, "b", "a", 1)];
        assert_eq!(lines(&ring).len(), 2);
    }

    #[test]
    fn a_number_resolves_in_the_threads_repository() {
        let github = json!({"provider": "github", "displayName": "acme/widgets"});
        let found = |typed: &str, identity: &Value| {
            resolve(typed, "p", identity).map(|result| result.map(|(_, url)| url))
        };
        let url = "https://github.com/acme/widgets/pull/42";
        assert_eq!(found("#42", &github), Some(Ok(url.into())));
        assert_eq!(found(url, &Value::Null), Some(Ok(url.into())));
        assert!(matches!(found("42", &Value::Null), Some(Err(_))));
        assert_eq!(found("abc", &github), None);
    }
}
