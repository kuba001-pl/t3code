//! One run (`WorkflowRunFeed.tsx`): its header, the timeline of its steps and the card of the
//! step shown beside it.

use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, Hsla, InteractiveElement, IntoElement, ParentElement, Pixels,
    SharedString, StatefulInteractiveElement, Styled, div, px, rgb, svg,
};

use super::WorkflowsView;
use super::model::{self, Beat, Node, ResultLine, Row, Run, Subject, ThreadTarget, Tone};
use super::runs::{ago, info, prose, sm, xs};
use crate::i18n::t;
use crate::prefs::dp;
use crate::settings::widgets::{ghost_button, outline_button};
use crate::theme::Theme;
use crate::time::{now_ms, parse_iso_ms};
use crate::ui::{ButtonKind, button, icon};

/// An agent that wrote a page gets a few lines of it; the rest is a click away.
const SAID_SHOWN: usize = 320;

/// `WorkflowChip`: the same letters and colour for a workflow wherever it shows.
pub(super) fn workflow_chip(name: &str, theme: &Theme) -> AnyElement {
    let (letters, tone) = model::chip(name);
    // sky, violet, amber, emerald, rose: 500 for the fill, 300 or 700 for the letters.
    let (fill, dark, light) = [
        (0x00a6f4, 0x74d4ff, 0x0069a8),
        (0x8e51ff, 0xc4b4ff, 0x7008e7),
        (0xfe9a00, 0xffd230, 0xbb4d00),
        (0x00bc7d, 0x5ee9b5, 0x007a55),
        (0xff2056, 0xffa1ad, 0xc70036),
    ][tone];
    div()
        .flex()
        .flex_none()
        .items_center()
        .justify_center()
        .size(dp(16.))
        .rounded(dp(4.))
        .bg(Hsla::from(rgb(fill)).opacity(0.15))
        .text_size(dp(8.))
        .line_height(dp(8.))
        .font_weight(FontWeight::BOLD)
        .text_color(rgb(if theme.is_dark() { dark } else { light }))
        .child(letters)
        .into_any_element()
}

/// `WorkflowStateWord`.
pub(super) fn state_word(node: &Node, theme: &Theme) -> AnyElement {
    let (word, tone) = model::run_state(node);
    let ink = match tone {
        Tone::Input => theme.warning_foreground,
        Tone::Failed => theme.destructive,
        Tone::Working => theme.info_foreground,
        Tone::Quiet => theme.muted_foreground,
        Tone::Done => theme.success_foreground,
    };
    xs(ink)
        .flex()
        .flex_none()
        .items_center()
        .gap_1()
        .whitespace_nowrap()
        .font_weight(FontWeight::MEDIUM)
        .when(tone == Tone::Working, |state| {
            state.child(div().size(dp(6.)).rounded_full().bg(info()))
        })
        .when(tone == Tone::Done, |state| {
            state.child(icon("check", dp(12.), ink))
        })
        .child(word)
        .into_any_element()
}

/// The mark and ink of a reference (`referenceGlyph`).
fn reference_mark(reference: &Subject, theme: &Theme) -> (&'static str, Hsla) {
    let muted = theme.muted_foreground;
    let state = reference.state.as_deref();
    let merged: Hsla = rgb(if theme.is_dark() { 0xc4b4ff } else { 0x7f22fe }).into();
    let (glyph, ink) = if reference.is_pull_request() {
        match state {
            Some("merged") => ("git-merge", merged),
            Some("closed") => ("git-pull-request-closed", theme.error_foreground),
            _ => ("git-pull-request", theme.success_foreground),
        }
    } else if reference.is_issue() {
        match state {
            Some("closed") => ("circle-check", merged),
            _ => ("circle-dot", theme.success_foreground),
        }
    } else {
        return ("link", muted);
    };
    let subject = reference.origin.is_none();
    (glyph, if subject { muted } else { ink })
}

/// `WorkflowReferencePanel` for a kind with no view of its own: what the run knows of it.
pub(super) fn reference_card(reference: &Subject, theme: &Theme) -> AnyElement {
    let muted = theme.muted_foreground;
    let title = if reference.title.is_empty() {
        reference.label()
    } else {
        reference.title.clone()
    };
    let (glyph, ink) = reference_mark(reference, theme);
    div()
        .p_4()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_base()
                .line_height(dp(24.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(title),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(dp(6.))
                .child(icon(glyph, dp(12.), ink))
                .child(xs(muted).child(reference.kind.clone()))
                .children(
                    reference
                        .state
                        .as_ref()
                        .map(|state| xs(muted).child(format!("· {state}"))),
                ),
        )
        .children(reference.url.clone().map(|url| {
            div().flex().child(
                outline_button(
                    "workflow-reference-open",
                    None,
                    crate::i18n::meaning(0x115c_69de_3202_f664, "Open"),
                    false,
                    theme,
                )
                .child(icon("external-link", dp(16.), muted).mx(dp(-2.)))
                .on_click(move |_, _, cx| cx.open_url(&url)),
            )
        }))
        .into_any_element()
}

/// `formatModelSlugName`.
fn model_name(slug: &str) -> String {
    let (prefix, name) = match slug.rfind('/') {
        Some(at) => slug.split_at(at + 1),
        None => ("", slug),
    };
    let lower = name.to_lowercase();
    let after = |family: &str| {
        lower
            .strip_prefix(family)
            .is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    };
    let capital = |part: &str| {
        let mut chars = part.chars();
        chars.next().map_or_else(String::new, |first| {
            first.to_uppercase().chain(chars).collect()
        })
    };
    if after("gpt-") {
        let parts: Vec<_> = name[4..].split('-').map(capital).collect();
        return format!("{prefix}GPT-{}", parts.join("-"));
    }
    let claude = ["opus", "sonnet", "haiku", "fable"]
        .iter()
        .any(|family| after(&format!("claude-{family}-")));
    if !claude
        && !["gemini-", "grok-", "composer-"]
            .iter()
            .any(|family| after(family))
    {
        return slug.to_owned();
    }
    let mut parts: Vec<String> = name.split('-').map(capital).collect();
    // `claude-opus-4-5` is version 4.5; a longer number is a date.
    if claude && parts.len() > 3 {
        let digits = parts[3].bytes().take_while(u8::is_ascii_digit).count();
        let ends = parts[3].len() == digits || parts[3].as_bytes().get(digits) == Some(&b'[');
        if (1..=2).contains(&digits) && ends {
            let minor = parts.remove(3);
            parts[2] = format!("{}.{minor}", parts[2]);
        }
    }
    format!("{prefix}{}", parts.join(" "))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepTone {
    Working,
    Input,
    Quiet,
    Done,
    Failed,
    Ended,
}

impl StepTone {
    fn live(self) -> bool {
        matches!(self, Self::Working | Self::Input)
    }
}

/// `StepMark`: a ring on the rail, filled while it works, ticked when it is done.
fn step_mark(tone: StepTone, theme: &Theme) -> AnyElement {
    let muted = theme.muted_foreground;
    let (ring, inner, ink) = match tone {
        StepTone::Working => (info(), "step-dot", info()),
        StepTone::Input => (theme.warning, "step-dot", theme.warning),
        StepTone::Quiet => (muted.opacity(0.6), "step-dot", muted.opacity(0.6)),
        StepTone::Done => (muted.opacity(0.45), "step-check", muted),
        StepTone::Failed => (theme.destructive, "step-failed", theme.destructive),
        StepTone::Ended => (muted.opacity(0.6), "step-ended", muted),
    };
    let ring_glyph = if tone == StepTone::Input {
        "step-ring-asks"
    } else {
        "step-ring"
    };
    div()
        .relative()
        .flex_none()
        .size(dp(20.))
        .child(
            div()
                .absolute()
                .inset(dp(1.8))
                .rounded_full()
                .bg(theme.background),
        )
        .child(icon(ring_glyph, dp(20.), ring).absolute().inset_0())
        .child(icon(inner, dp(20.), ink).absolute().inset_0())
        .into_any_element()
}

/// One line of the run (`TimelineRow`).
struct Line {
    key: String,
    tone: StepTone,
    lead: Option<AnyElement>,
    name: String,
    /// What came of it, or a quieter word such as the agent's model.
    note: Option<String>,
    note_failed: bool,
    verb: Option<(String, Hsla)>,
    duration: String,
}

impl Line {
    fn new(key: String, tone: StepTone, name: String) -> Self {
        Self {
            key,
            tone,
            lead: None,
            name,
            note: None,
            note_failed: false,
            verb: None,
            duration: String::new(),
        }
    }
}

fn rail(first: bool, last: bool, theme: &Theme) -> Option<AnyElement> {
    (!(first && last)).then(|| {
        div()
            .absolute()
            .left(dp(9.))
            .w(dp(2.))
            .bg(theme.border)
            .top(dp(if first { 16. } else { 0. }))
            .map(|rail| {
                if last {
                    rail.h(dp(16.))
                } else {
                    rail.bottom_0()
                }
            })
            .into_any_element()
    })
}

fn branch(name: &'static str, height: f32, theme: &Theme) -> gpui_kit::Svg {
    svg()
        .path(SharedString::from(format!("icons/{name}.svg")))
        .absolute()
        .w(dp(32.))
        .h(px(height))
        .text_color(theme.border)
}

/// `CardHead`.
fn card_head(
    mark: Option<AnyElement>,
    name: impl Into<SharedString>,
    sub: Option<String>,
    action: Option<AnyElement>,
    theme: &Theme,
) -> AnyElement {
    div()
        .min_w_0()
        .child(
            div()
                .flex()
                .min_w_0()
                .items_center()
                .gap_2()
                .children(mark.map(|mark| {
                    div()
                        .flex()
                        .flex_none()
                        .h(dp(24.))
                        .items_center()
                        .child(mark)
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_base()
                        .line_height(dp(24.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(name.into()),
                )
                .children(action.map(|action| div().flex_none().child(action))),
        )
        .children(
            sub.filter(|sub| !sub.is_empty())
                .map(|sub| xs(theme.muted_foreground).mt(dp(2.)).child(sub)),
        )
        .into_any_element()
}

/// `ResultLines`: what a step left behind, as sentences or as names and values.
fn result_view(lines: &[ResultLine], theme: &Theme) -> Option<AnyElement> {
    if lines.is_empty() {
        return None;
    }
    if lines.iter().all(|line| line.label.is_none()) {
        return Some(
            div()
                .mt_3()
                .flex()
                .flex_col()
                .gap_1()
                .children(
                    lines
                        .iter()
                        .map(|line| sm(theme.foreground).child(line.value.clone())),
                )
                .into_any_element(),
        );
    }
    let labels = lines
        .iter()
        .map(|line| sm(theme.muted_foreground).child(line.label.clone().unwrap_or_default()));
    let values = lines
        .iter()
        .map(|line| sm(theme.foreground).child(line.value.clone()));
    let short = lines.iter().all(|line| line.value.chars().count() < 24);
    let facts = div().mt_3();
    Some(if short {
        // One column as wide as its longest name, as the web's `max-content` track.
        facts
            .flex()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .gap(dp(6.))
                    .children(labels),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(dp(6.))
                    .children(values),
            )
            .into_any_element()
    } else {
        facts
            .flex()
            .flex_col()
            .gap(dp(6.))
            .children(labels.zip(values).map(|(label, value)| {
                div()
                    .flex()
                    .gap_4()
                    .child(label.w(gpui_kit::relative(0.4)).flex_none().truncate())
                    .child(value.flex_1().min_w_0())
            }))
            .into_any_element()
    })
}

fn queued(beat: &Beat) -> String {
    match beat.ahead {
        None | Some(0) => t("queued, next in line").into(),
        Some(ahead) => tr!("queued, {count} ahead", count = ahead),
    }
}

/// When a sleeping step wakes, in words.
fn wakes(beat: &Beat, now: i64) -> String {
    match beat.detail.as_deref().and_then(parse_iso_ms) {
        Some(at) if at > now => {
            tr!(
                "wakes in {duration}",
                duration = model::duration(model::whole_seconds(at - now))
            )
        }
        _ => t("about to wake").into(),
    }
}

impl WorkflowsView {
    /// `WorkflowReferenceChip`.
    pub(super) fn reference_chip(
        &self,
        reference: &Subject,
        small: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let label = reference.label();
        let title = (!small && !reference.title.is_empty() && reference.title != label)
            .then(|| reference.title.clone());
        let (glyph, ink) = reference_mark(reference, theme);
        let open = self.is_linked(reference);
        let (hover, target) = (theme.accent, reference.clone());
        let id = SharedString::from(format!("workflow-reference-{small}-{}", reference.id()));
        div()
            .id(id)
            .flex()
            .min_w_0()
            .max_w(dp(288.))
            .items_center()
            .gap(dp(6.))
            .rounded_full()
            .border_1()
            .border_color(if open { theme.primary } else { theme.border })
            .bg(theme.card)
            .cursor_pointer()
            .hover(move |style| style.bg(hover))
            .map(|chip| {
                if small {
                    chip.py(px(1.))
                        .pl(dp(6.))
                        .pr_2()
                        .text_size(dp(11.))
                        .line_height(dp(16.))
                } else {
                    chip.py(dp(2.))
                        .pl_2()
                        .pr(dp(10.))
                        .text_xs()
                        .line_height(dp(16.))
                }
            })
            .child(icon(glyph, dp(12.), ink))
            .child(
                div()
                    .flex_none()
                    .text_color(theme.muted_foreground)
                    .child(label),
            )
            .children(title.map(|title| div().min_w_0().truncate().child(title)))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_linked(target.clone(), window, cx);
            }))
            .into_any_element()
    }

    /// The agent's thread, when it is one of this server's.
    fn agent_thread<'a>(
        &self,
        thread: Option<&ThreadTarget>,
        cx: &'a Context<Self>,
    ) -> Option<&'a t3_client::t3_protocol::shell::ThreadShell> {
        let thread = thread.filter(|thread| thread.environment_id.is_none())?;
        self.session.read(cx).shell.threads.get(&thread.thread_id)
    }

    /// What an agent under way is at: its own question or approval needs a person too.
    fn agent_word(&self, beat: &Beat, cx: &Context<Self>) -> (&'static str, bool) {
        let Some(shell) = self.agent_thread(beat.thread.as_ref(), cx) else {
            return ("working", false);
        };
        let indicator = self.session.read(cx).shell.family.indicator(shell);
        if indicator == t3_client::status::ThreadIndicator::Input {
            (t("Asks you"), true)
        } else if indicator == t3_client::status::ThreadIndicator::Approval {
            (t("waits for your approval"), true)
        } else if matches!(
            shell
                .activity_run_status
                .as_ref()
                .and_then(Option::as_deref),
            Some("preparing" | "starting")
        ) {
            ("starting", false)
        } else {
            ("working", false)
        }
    }

    fn beat_line(
        &self,
        beat: &Beat,
        node: &Node,
        now: i64,
        theme: &Theme,
        cx: &Context<Self>,
    ) -> Line {
        let under = beat.running();
        let muted = theme.muted_foreground;
        let asks = node.questions.iter().any(|asked| asked.name == beat.name);
        let child = beat.child.as_ref().and_then(|run| {
            node.children
                .iter()
                .find(|child| child.run.run_id == run.run_id)
        });
        let agent = (beat.kind == "agent" && under).then(|| self.agent_word(beat, cx));
        let needs_you =
            (under && (asks || beat.kind == "ask")) || agent.is_some_and(|agent| agent.1);
        let said = (beat.kind == "agent")
            .then(|| model::agent_summary(beat).0)
            .flatten();
        let verb = match beat.kind.as_str() {
            _ if !under => None,
            "agent" => agent.map(|agent| agent.0.to_owned()),
            "ask" => asks.then(|| t("Asks you").into()),
            "sleep" => Some(wakes(beat, now)),
            "wait" => Some("waiting".into()),
            "queue" => Some(queued(beat)),
            "run" => Some(child.map_or_else(|| "running".into(), model::run_now)),
            _ => Some("running".into()),
        };
        let shell = self.agent_thread(beat.thread.as_ref(), cx);
        let note = if beat.failed() {
            Some(model::one_line(beat.detail.as_deref().unwrap_or("failed")))
        } else if under || (beat.kind == "agent" && said.is_none()) {
            shell
                .filter(|_| beat.kind == "agent")
                .map(|shell| model_name(&shell.model_selection.model))
        } else {
            match beat.kind.as_str() {
                "agent" => said.as_deref().map(model::one_line),
                "ask" => Some(match model::answer(&beat.result) {
                    Some(answer) => tr!(
                        "{who} said {choice}",
                        who = self.who(&answer),
                        choice = answer.choice
                    ),
                    None => model::withdrawal(&beat.result).map_or_else(
                        || t("nobody answered").into(),
                        |(by, _)| tr!("withdrawn by {by}", by),
                    ),
                }),
                "run" => child.map(model::run_now),
                "step" => model::result_lines(&beat.result)
                    .first()
                    .map(ResultLine::text),
                _ => None,
            }
        };
        let mut line = Line::new(
            beat.key(),
            if beat.failed() {
                StepTone::Failed
            } else if needs_you {
                StepTone::Input
            } else if !under {
                StepTone::Done
            } else if beat.idle_kind() {
                StepTone::Quiet
            } else {
                StepTone::Working
            },
            beat.child
                .as_ref()
                .map_or_else(|| beat.name.clone(), |run| run.title.clone()),
        );
        line.lead = match beat.kind.as_str() {
            "agent" => shell.map(|shell| {
                let glyph = crate::ui::provider_icon(
                    &shell.provider_instance_id,
                    self.session.read(cx).machine(shell.server),
                    dp(14.),
                    theme,
                );
                div()
                    .flex()
                    .h(dp(24.))
                    .items_center()
                    .child(glyph)
                    .into_any_element()
            }),
            "run" => Some(workflow_chip(
                beat.child.as_ref().map_or(&beat.name, |run| &run.workflow),
                theme,
            )),
            _ => None,
        };
        line.note = note;
        line.note_failed = beat.failed();
        let ink = if needs_you {
            theme.warning_foreground
        } else if beat.idle_kind() {
            muted
        } else {
            theme.info_foreground
        };
        line.verb = verb.map(|verb| (verb, ink));
        line.duration = model::step_time(beat.elapsed());
        line
    }

    /// Who answered: "You" for an answer given in this window, else the name it was given under.
    fn who(&self, answer: &model::Answer) -> String {
        let own = answer.answered_by.is_none()
            || (answer.session.is_some() && answer.session == self.own_session);
        match &answer.answered_by {
            Some(name) if !own => name.clone(),
            _ => t("You").into(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn timeline_row(
        &self,
        run_id: &str,
        line: Line,
        focus: Option<&str>,
        current: Option<&str>,
        sub: bool,
        wide: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let selected = focus == Some(line.key.as_str());
        let current = current == Some(line.key.as_str());
        let (muted, hover) = (
            theme.muted_foreground,
            theme.accent.opacity(theme.accent.a * 0.6),
        );
        let mark = if sub {
            let (ring, fill) = match line.tone {
                StepTone::Done => (gpui_kit::transparent_black(), muted.opacity(0.45)),
                StepTone::Failed => (theme.destructive, theme.destructive),
                StepTone::Input => (theme.warning, theme.warning),
                StepTone::Working => (info(), info()),
                StepTone::Quiet | StepTone::Ended => (muted.opacity(0.5), theme.background),
            };
            div()
                .relative()
                .flex()
                .flex_none()
                .size(dp(20.))
                .items_center()
                .justify_center()
                .child(
                    div()
                        .size(dp(10.))
                        .rounded_full()
                        .border_2()
                        .border_color(ring)
                        .bg(fill),
                )
                .into_any_element()
        } else {
            step_mark(line.tone, theme)
        };
        let strong = line.tone.live() || selected || current;
        let group = SharedString::from(format!("step-{}", line.key));
        let pick = (run_id.to_owned(), line.key.clone());
        div()
            .id(SharedString::from(format!("workflow-{}", line.key)))
            .group(group.clone())
            .relative()
            .flex()
            .w_full()
            .min_w_0()
            .items_center()
            .gap(dp(10.))
            .pr_2()
            .cursor_pointer()
            .map(|row| {
                if sub {
                    row.py_1().pl_1()
                } else {
                    row.py(dp(6.))
                }
            })
            // The highlight starts past the mark, so the rail and the branch stay whole.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right_0()
                    .left(dp(24.))
                    .rounded(dp(8.))
                    .map(|fill| {
                        if selected {
                            fill.bg(theme.accent)
                        } else {
                            fill.group_hover(group, move |style| style.bg(hover))
                        }
                    }),
            )
            .child(mark)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .max_w(gpui_kit::relative(0.6))
                            .min_w_0()
                            .items_center()
                            .gap(dp(6.))
                            .children(line.lead)
                            .child(
                                sm(if strong {
                                    theme.foreground
                                } else {
                                    theme.foreground.opacity(0.75)
                                })
                                .min_w_0()
                                .truncate()
                                .when(strong, |name| name.font_weight(FontWeight::MEDIUM))
                                .child(line.name),
                            ),
                    )
                    .children(line.note.map(|note| {
                        // On the name's baseline: 12px text sits 1px lower in a centred line.
                        xs(if line.note_failed {
                            theme.destructive
                        } else {
                            muted
                        })
                        .min_w_0()
                        .pt(dp(2.))
                        .truncate()
                        .child(note)
                    })),
            )
            .children(line.verb.map(|(verb, ink)| {
                xs(ink)
                    .relative()
                    .max_w(gpui_kit::relative(0.4))
                    .flex_none()
                    .truncate()
                    .child(verb)
            }))
            .child(
                xs(muted)
                    .relative()
                    .min_w(dp(48.))
                    .flex_none()
                    .text_right()
                    .child(line.duration),
            )
            .when(wide, |row| {
                row.child(
                    div()
                        .relative()
                        .flex()
                        .w(dp(12.))
                        .flex_none()
                        .justify_center()
                        .when(selected || current, |slot| {
                            let ink = if selected { theme.foreground } else { muted };
                            slot.child(icon("chevron-right", dp(12.), ink))
                        }),
                )
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.runs.step = Some(pick.clone());
                cx.notify();
            }))
            .into_any_element()
    }

    /// `WorkflowTimeline`: one line per step that took time or involved someone.
    #[allow(clippy::too_many_arguments)]
    fn timeline(
        &self,
        rows: &[Row],
        node: &Node,
        now: i64,
        focus: Option<&str>,
        current: Option<&str>,
        extra: Vec<Line>,
        wide: bool,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let run_id = node.run.run_id.clone();
        let mut items: Vec<(AnyElement, bool)> = Vec::new();
        for row in rows {
            match row {
                Row::Quick {
                    steps,
                    start_ms,
                    end_ms,
                } => {
                    let names: Vec<&str> = steps.iter().map(|step| step.name.as_str()).collect();
                    let name = match names.as_slice() {
                        [first, second, rest @ ..] if !rest.is_empty() => {
                            format!(
                                "{first} · {second} {}",
                                tr!("and {count} more", count = rest.len())
                            )
                        }
                        few => few.join(" · "),
                    };
                    let mut line =
                        Line::new(row.quick_key().unwrap_or_default(), StepTone::Done, name);
                    line.duration = model::step_time((end_ms - start_ms).max(0));
                    items.push((
                        self.timeline_row(&run_id, line, focus, current, false, wide, theme, cx),
                        false,
                    ));
                }
                Row::Beat(beat) => {
                    let line = self.beat_line(beat, node, now, theme, cx);
                    items.push((
                        self.timeline_row(&run_id, line, focus, current, false, wide, theme, cx),
                        false,
                    ));
                }
                Row::Together(beats) => {
                    let last = beats.len() - 1;
                    let forks: Vec<AnyElement> = beats
                        .iter()
                        .enumerate()
                        .map(|(index, beat)| {
                            let line = self.beat_line(beat, node, now, theme, cx);
                            let row = self
                                .timeline_row(&run_id, line, focus, current, true, wide, theme, cx);
                            div()
                                .relative()
                                .child(
                                    div()
                                        .absolute()
                                        .left(dp(13.))
                                        .w(dp(2.))
                                        .bg(theme.border)
                                        .top(dp(if index == 0 { 14. } else { 0. }))
                                        .map(|rail| {
                                            if index == last {
                                                rail.h(dp(14.))
                                            } else {
                                                rail.bottom_0()
                                            }
                                        }),
                                )
                                .when(index == last, |fork| {
                                    fork.child(
                                        branch("branch-back", 14., theme)
                                            .left(dp(-16.))
                                            .top(dp(14.)),
                                    )
                                    .child(
                                        div()
                                            .absolute()
                                            .left(dp(-16.))
                                            .top(dp(28.))
                                            .bottom_0()
                                            .w(dp(2.))
                                            .bg(theme.border),
                                    )
                                })
                                .child(row)
                                .into_any_element()
                        })
                        .collect();
                    items.push((self.together_head(beats, node, forks, wide, theme), true));
                }
            }
        }
        for line in extra {
            items.push((
                self.timeline_row(&run_id, line, focus, current, false, wide, theme, cx),
                false,
            ));
        }
        let live = node.run.ended_at.is_none();
        let last = items.len().saturating_sub(1);
        div()
            .flex_none()
            .children(items.into_iter().enumerate().map(|(index, (body, forks))| {
                div()
                    .relative()
                    .children(rail(index == 0, forks || (index == last && !live), theme))
                    .child(body)
            }))
            .when(live, |steps| {
                steps.child(
                    div()
                        .ml(dp(9.))
                        .w(dp(2.))
                        .flex()
                        .flex_col()
                        .gap(dp(2.))
                        .h(dp(20.))
                        .children((0..4).map(|_| div().w(dp(2.)).h(dp(3.5)).bg(theme.border))),
                )
            })
            .into_any_element()
    }

    /// The line above steps that ran at once, and the branch they hang off.
    fn together_head(
        &self,
        beats: &[Beat],
        node: &Node,
        forks: Vec<AnyElement>,
        wide: bool,
        theme: &Theme,
    ) -> AnyElement {
        let muted = theme.muted_foreground;
        let running = beats.iter().filter(|beat| beat.running()).count();
        let working = beats.iter().any(|beat| beat.running() && !beat.idle_kind());
        let asks = beats.iter().any(|beat| {
            beat.running()
                && node
                    .questions
                    .iter()
                    .any(|question| question.name == beat.name)
        });
        let tone = if asks {
            StepTone::Input
        } else if working {
            StepTone::Working
        } else if running > 0 {
            StepTone::Quiet
        } else if beats.iter().any(Beat::failed) {
            StepTone::Failed
        } else {
            StepTone::Done
        };
        let start = beats.iter().map(|beat| beat.start_ms).min().unwrap_or(0);
        let end = beats.iter().map(|beat| beat.end_ms).max().unwrap_or(0);
        let took = if running > 0 {
            model::whole_seconds(end - start)
        } else {
            end - start
        };
        div()
            .relative()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(dp(10.))
                    .py(dp(6.))
                    .pr_2()
                    .child(step_mark(tone, theme))
                    .child(
                        sm(if running > 0 { theme.foreground } else { muted })
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .when(running > 0, |name| name.font_weight(FontWeight::MEDIUM))
                            .child(tr!("{count} in parallel", count = beats.len())),
                    )
                    .when(working, |head| {
                        head.child(
                            xs(theme.info_foreground)
                                .child(tr!("{count} running", count = running)),
                        )
                    })
                    .child(
                        xs(muted)
                            .min_w(dp(48.))
                            .flex_none()
                            .text_right()
                            .child(model::step_time(took)),
                    )
                    .when(wide, |head| head.child(div().w(dp(12.)).flex_none())),
            )
            .child(branch("branch-out", 20., theme).left(dp(9.)).top(dp(26.)))
            .child(div().relative().ml(dp(9.)).pl_4().children(forks))
            .into_any_element()
    }

    /// `WorkflowPauseCard`.
    fn pause_card(
        &self,
        run: &Run,
        beat: Option<&Beat>,
        kept: bool,
        now: i64,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let attempts = beat.map_or(run.pauses, |beat| beat.attempts);
        let reason = beat
            .and_then(|beat| beat.detail.clone())
            .or_else(|| run.detail.clone());
        let next = if run.retired {
            t("cannot go on until its workflow version is registered again").into()
        } else {
            match run.resumes_at.as_deref().and_then(parse_iso_ms) {
                None => t("waits for you to resume it").into(),
                Some(at) if at > now => tr!(
                    "tries again by itself in {duration}",
                    duration = model::duration(model::whole_seconds(at - now))
                ),
                Some(_) => t("about to try again by itself").into(),
            }
        };
        let tries = if attempts > 0 {
            format!("{} · ", model::nth_try(attempts))
        } else {
            String::new()
        };
        let can_resume = !self.runs.busy && !run.retired;
        let run_id = run.run_id.clone();
        let resume = button(
            "workflow-resume",
            t("Resume"),
            if can_resume {
                ButtonKind::Primary
            } else {
                ButtonKind::PrimaryDisabled
            },
            theme,
        )
        .px_2()
        .rounded(dp(6.))
        .when(can_resume, |resume| {
            resume.on_click(cx.listener(move |this, _, _, cx| {
                this.act_on_run(
                    "workflows.resume",
                    run_id.clone(),
                    t("Could not resume the run"),
                    cx,
                );
            }))
        });
        div()
            .relative()
            .min_w_0()
            // The steps load after the run: the card counts as new once it names one.
            .child(self.reveal(format!("{}:{}", run.run_id, beat.is_some()), cx))
            .child(card_head(
                Some(icon("circle-alert", dp(14.), theme.destructive).into_any_element()),
                beat.map_or_else(
                    || t("Paused").into(),
                    |beat| tr!("Paused at {step}", step = beat.name),
                ),
                Some(format!("{tries}{} · {next}", ago(&run.updated_at))),
                Some(resume.into_any_element()),
                theme,
            ))
            .children(reason.map(|reason| sm(theme.foreground).mt_3().child(reason)))
            .when(kept, |card| {
                card.child(xs(theme.muted_foreground).mt_2().child(t(
                    "Only the failed step runs again; what finished before it is kept.",
                )))
            })
            .into_any_element()
    }

    /// `WorkflowBeatCard`.
    fn beat_card(
        &self,
        beat: &Beat,
        node: &Node,
        now: i64,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let under = beat.running();
        let length = model::duration(beat.elapsed());
        let muted = theme.muted_foreground;
        let tries = if beat.attempts > 1 {
            format!(" · {}", model::nth_try(beat.attempts))
        } else {
            String::new()
        };
        let note = |sub: String, detail: Option<AnyElement>| {
            div()
                .min_w_0()
                .child(card_head(None, beat.name.clone(), Some(sub), None, theme))
                .children(detail)
                .into_any_element()
        };
        let quiet = |glyph: &'static str, sub: String| {
            let mark = icon(glyph, dp(14.), muted).into_any_element();
            card_head(Some(mark), beat.name.clone(), Some(sub), None, theme)
        };
        match beat.kind.as_str() {
            "agent" => self.agent_card(beat, &length, theme, cx),
            "ask" => {
                let Some(answer) = model::answer(&beat.result) else {
                    return match model::withdrawal(&beat.result) {
                        None => note(format!("{} · {length}", t("nobody answered")), None),
                        Some((by, reason)) => {
                            let line = match reason {
                                None => tr!("Withdrawn by {by}.", by),
                                Some(reason) => tr!("Withdrawn by {by}: {reason}", by, reason),
                            };
                            let detail = sm(theme.foreground).mt_3().child(line);
                            note(
                                format!("{} · {length}", t("withdrawn")),
                                Some(detail.into_any_element()),
                            )
                        }
                    };
                };
                let who = self.who(&answer);
                let choice = who.len() + 6..who.len() + 6 + answer.choice.len();
                let said = match &answer.reason {
                    None => tr!("{} said {}.", _ = who, _ = answer.choice),
                    Some(reason) => tr!("{} said {}: {}", _ = who, _ = answer.choice, _ = reason),
                };
                let said = gpui_kit::StyledText::new(said)
                    .with_highlights(vec![(choice, FontWeight::SEMIBOLD.into())]);
                let detail = div()
                    .child(sm(theme.foreground).mt_3().child(said))
                    .children(
                        answer
                            .answered_at
                            .map(|at| xs(muted).mt_1().child(tr!("answered {}", _ = ago(&at)))),
                    );
                note(length, Some(detail.into_any_element()))
            }
            "sleep" if !under => note(format!("{} · {length}", t("slept")), None),
            "sleep" => quiet("moon", wakes(beat, now)),
            "wait" if !under => note(format!("{} · {length}", t("waited")), None),
            "wait" => quiet("hourglass", tr!("{duration} so far", duration = length)),
            "queue" if !under => note(format!("{} · {length}", t("queued")), None),
            "queue" => quiet("hourglass", format!("{} · {length}", queued(beat))),
            "run" => {
                let run = beat.child.as_ref();
                let child = run.and_then(|run| {
                    node.children
                        .iter()
                        .find(|child| child.run.run_id == run.run_id)
                });
                let workflow = run.map_or("", |run| run.workflow.as_str());
                let sub = match child {
                    None => format!("{workflow} · {length}"),
                    Some(child) => format!("{workflow} · {}", model::run_now(child)),
                };
                let open = run.map(|run| run.run_id.clone()).map(|run_id| {
                    outline_button("workflow-open-child", None, t("Open run"), false, theme)
                        .px(dp(7.))
                        .rounded(dp(6.))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_run(run_id.clone(), cx);
                        }))
                });
                let action = div()
                    .children(child.map(|child| state_word(child, theme)))
                    .children(open);
                card_head(
                    Some(workflow_chip(
                        run.map_or(&beat.name, |run| &run.workflow),
                        theme,
                    )),
                    run.map_or_else(|| beat.name.clone(), |run| run.title.clone()),
                    Some(sub),
                    Some(action.into_any_element()),
                    theme,
                )
            }
            _ if under => {
                let mark = div().size(dp(6.)).rounded_full().bg(info());
                card_head(
                    Some(mark.into_any_element()),
                    beat.name.clone(),
                    Some(format!(
                        "{}{tries}",
                        tr!("running for {duration}", duration = length)
                    )),
                    None,
                    theme,
                )
            }
            _ => note(
                if beat.failed() {
                    format!("{} · {length}{tries}", t("failed"))
                } else {
                    format!("{length}{tries}")
                },
                result_view(&model::result_lines(&beat.result), theme),
            ),
        }
    }

    /// `WorkflowAgentCard`: what an agent said and found, and the way to its thread.
    fn agent_card(
        &self,
        beat: &Beat,
        length: &str,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let under = beat.running();
        let muted = theme.muted_foreground;
        let shell = self.agent_thread(beat.thread.as_ref(), cx);
        let mark = match shell {
            Some(shell) => crate::ui::provider_icon(
                &shell.provider_instance_id,
                self.session.read(cx).machine(shell.server),
                dp(14.),
                theme,
            ),
            None => {
                let ink = if under { theme.info_foreground } else { muted };
                icon("bot", dp(16.), ink).into_any_element()
            }
        };
        let sub = [
            shell.map(|shell| model_name(&shell.model_selection.model)),
            under.then(|| self.agent_word(beat, cx).0.to_owned()),
            Some(length.to_owned()),
            (beat.attempts > 1).then(|| model::nth_try(beat.attempts)),
        ];
        let sub: Vec<String> = sub.into_iter().flatten().collect();
        let action = beat
            .thread
            .as_ref()
            .map(|thread| match &thread.environment_id {
                // Another server's thread opens from that server's own window.
                Some(environment) => xs(muted)
                    .child(tr!("Thread on {machine}", machine = environment))
                    .into_any_element(),
                None => {
                    let id = thread.thread_id.clone();
                    let label = if under {
                        t("Watch live")
                    } else {
                        t("Transcript")
                    };
                    let open = self.shows_agent(&id);
                    ghost_button("workflow-transcript", None, None, 28., theme)
                        .when(open, |button| button.bg(theme.accent))
                        .w_auto()
                        .px_2()
                        .gap(dp(6.))
                        .rounded(dp(6.))
                        .text_sm()
                        .line_height(dp(20.))
                        .text_color(muted)
                        .child(label)
                        .child(icon("arrow-up-right", dp(14.), muted).mx(dp(-2.)))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_agent(id.clone(), window, cx);
                        }))
                        .into_any_element()
                }
            });
        let (said, facts) = model::agent_summary(beat);
        let start = said
            .as_deref()
            .and_then(|said| model::said_start(said, SAID_SHOWN));
        let all = self.runs.expanded.contains(&beat.key());
        let failure = beat.detail.as_ref().filter(|_| beat.failed());
        div()
            .min_w_0()
            .child(card_head(
                Some(mark),
                beat.name.clone(),
                Some(sub.join(" · ")),
                action,
                theme,
            ))
            .children(failure.map(|detail| {
                sm(theme.destructive)
                    .mt_3()
                    .flex()
                    .gap(dp(6.))
                    .child(icon("circle-alert", dp(14.), theme.destructive).mt(dp(2.)))
                    .child(div().min_w_0().child(detail.clone()))
            }))
            .children(said.map(|said| {
                let (key, hover) = (beat.key(), theme.foreground);
                let shown = start.clone().filter(|_| !all).unwrap_or(said);
                div()
                    .mt_3()
                    .border_t_1()
                    .border_color(theme.border.opacity(theme.border.a * 0.6))
                    .pt_3()
                    .child(prose(format!("workflow-said-{key}-{all}"), &shown, theme))
                    .when(start.is_some(), |said| {
                        said.child(
                            xs(muted)
                                .id("workflow-said-more")
                                .mt_1()
                                .underline()
                                .cursor_pointer()
                                .hover(move |style| style.text_color(hover))
                                .child(if all { t("Show less") } else { t("Show more") })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if !this.runs.expanded.remove(&key) {
                                        this.runs.expanded.insert(key.clone());
                                    }
                                    cx.notify();
                                })),
                        )
                    })
            }))
            .children(result_view(&facts, theme))
            .into_any_element()
    }

    /// The whole run: header, timeline and the card beside it.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_feed(
        &self,
        node: &Node,
        parent: Option<Run>,
        context: Option<AnyElement>,
        actions: Vec<AnyElement>,
        width: Pixels,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let run = &node.run;
        let muted = theme.muted_foreground;
        let ended = run.ended_at.as_deref().and_then(parse_iso_ms);
        let now = ended.unwrap_or_else(now_ms);
        let detail = self.runs.details.get(&run.run_id);
        let (loaded, error) = match detail {
            Some(Ok(detail)) => (Some(detail), None),
            Some(Err(error)) => (None, Some(error.clone())),
            None => (None, None),
        };
        let references = loaded.map_or(&[][..], |detail| detail.references.as_slice());
        let page = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .px(dp(20.))
            .pt(dp(20.))
            .pb(dp(40.))
            .child(self.run_header(node, parent, context, references, actions, now, theme, cx));
        let Some(detail) = loaded else {
            return page
                .child(match error {
                    Some(error) => xs(theme.destructive).mt_4().child(error),
                    None => xs(muted).mt_4().child(t("Loading steps…")),
                })
                .when(run.status == "paused", |page| {
                    page.child(
                        div()
                            .mt_4()
                            .border_t_1()
                            .border_color(theme.border)
                            .pt_4()
                            .child(self.pause_card(run, None, false, now, theme, cx)),
                    )
                })
                .into_any_element();
        };
        // The detail reaches past the list's window, and the list's copies are live.
        let mut children = detail.children.clone();
        for child in &node.children {
            children.retain(|known| known.run_id != child.run.run_id);
            children.push(child.run.clone());
        }
        let rows = model::feed(run, &detail.steps, &children, now);
        let beats = model::beats(&rows);
        let kept = detail.steps.iter().any(|step| step.status == "completed");
        let paused_at = model::paused_beat(&rows, &run.status);
        let paused_apart = run.status == "paused" && paused_at.is_none();
        let asks_at = |beat: &Beat| {
            beat.kind == "ask"
                && beat.running()
                && node
                    .questions
                    .iter()
                    .any(|question| question.name == beat.name)
        };
        let end_word = match run.status.as_str() {
            "completed" => crate::i18n::meaning(0x96e2_61ec_462a_e465, "Finished"),
            "stopped" => crate::i18n::meaning(0x68bb_d009_a6d1_b2d9, "Stopped"),
            "skipped" => crate::i18n::meaning(0x942c_f857_5f9f_220f, "Skipped"),
            _ => t("Cancelled"),
        };
        let mut extra: Vec<Line> = node
            .questions
            .iter()
            .filter(|question| {
                !beats
                    .iter()
                    .any(|beat| asks_at(beat) && beat.name == question.name)
            })
            .map(|question| {
                let mut line = Line::new(
                    format!("question:{}", question.name),
                    StepTone::Input,
                    question.name.clone(),
                );
                line.verb = Some((t("Asks you").into(), theme.warning_foreground));
                line
            })
            .collect();
        if paused_apart {
            extra.push(Line::new(
                "pause".into(),
                StepTone::Failed,
                t("Paused").into(),
            ));
        }
        // A finished run needs no closing row: the header says so, and the last step is the end.
        if ended.is_some() && run.status != "completed" {
            let mut line = Line::new("end".into(), StepTone::Ended, end_word.into());
            line.note = run.detail.clone();
            extra.push(line);
        }
        let known: Vec<String> = rows
            .iter()
            .filter_map(Row::quick_key)
            .chain(beats.iter().map(|beat| beat.key()))
            .chain(extra.iter().map(|line| line.key.clone()))
            .chain(ended.map(|_| "end".to_owned()))
            .collect();
        // A question is answered where it is, so picking its step picks nothing.
        let picked = self
            .runs
            .step
            .as_ref()
            .filter(|(id, key)| *id == run.run_id && known.contains(key))
            .map(|(_, key)| key.clone())
            .filter(|key| {
                !key.starts_with("question:")
                    && !beats.iter().any(|beat| beat.key() == *key && asks_at(beat))
            });
        let result = model::result_lines(if detail.run.result.is_null() {
            &run.result
        } else {
            &detail.run.result
        });
        let latest = |test: &dyn Fn(&Beat) -> bool| {
            beats
                .iter()
                .filter(|beat| test(beat))
                .max_by_key(|beat| beat.end_ms)
                .copied()
        };
        let focus = picked.clone().or_else(|| {
            if ended.is_none() {
                return model::flow_focus(&rows, &run.status, &node.questions);
            }
            // A finished run opens on its result when that says more than the last answer, else on
            // the last agent's reply.
            let answered = beats
                .iter()
                .rfind(|beat| beat.kind == "ask" && beat.status == "completed")
                .and_then(|beat| model::answer(&beat.result));
            let echoes = result.len() == 1
                && answered.is_some_and(|answer| answer.choice == result[0].value);
            let says_more = !result.is_empty() && !echoes;
            let agent = latest(&|beat| beat.kind == "agent" && beat.status == "completed");
            Some(match agent {
                Some(agent) if run.status == "completed" && !says_more => agent.key(),
                _ => "end".into(),
            })
        });
        let asking = focus.as_ref().is_some_and(|focus| {
            focus.starts_with("question:")
                || beats
                    .iter()
                    .any(|beat| beat.key() == *focus && beat.kind == "ask" && beat.running())
        });
        // While a question waits, the panel shows what led up to it: the latest agent's reply, or
        // the last step that left something behind.
        let shown = if asking {
            latest(&|beat| beat.kind == "agent" && !beat.running())
                .or_else(|| {
                    beats
                        .iter()
                        .rfind(|beat| !beat.running() && beat.kind != "ask" && !beat.idle_kind())
                        .copied()
                })
                .map(Beat::key)
                .or_else(|| rows.iter().rev().find_map(Row::quick_key))
        } else {
            focus.clone()
        };
        let shown_beat = beats.iter().find(|beat| Some(beat.key()) == shown);
        let shown_quick = rows
            .iter()
            .find(|row| row.quick_key().is_some() && row.quick_key() == shown);
        let card = if let Some(beat) = shown_beat {
            let card = self.beat_card(beat, node, now, theme, cx);
            let paused = paused_at.is_some_and(|paused| paused.name == beat.name);
            let touched: Vec<AnyElement> = references
                .iter()
                .filter(|reference| references.len() > 1 && reference.steps.contains(&beat.name))
                .map(|reference| self.reference_chip(reference, true, theme, cx))
                .collect();
            div()
                .flex()
                .flex_col()
                .gap_3()
                .when(paused, |cards| {
                    cards.child(self.pause_card(run, Some(beat), kept, now, theme, cx))
                })
                .child(card)
                .when(!touched.is_empty(), |cards| {
                    cards.child(
                        div()
                            .mt_1()
                            .flex()
                            .flex_wrap()
                            .gap(dp(6.))
                            .children(touched),
                    )
                })
                .into_any_element()
        } else if let Some(Row::Quick { steps, .. }) = shown_quick {
            div()
                .flex()
                .flex_col()
                .gap(dp(6.))
                .children(steps.iter().map(|step| {
                    div()
                        .child(
                            sm(theme.foreground)
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(step.name.clone()),
                        )
                        .children(result_view(&model::result_lines(&step.result), theme))
                }))
                .into_any_element()
        } else if asking {
            div().into_any_element()
        } else if focus.as_deref() == Some("pause") {
            self.pause_card(run, None, kept, now, theme, cx)
        } else if focus.as_deref() == Some("end") {
            let done = run.status == "completed";
            let mark =
                done.then(|| icon("check", dp(14.), theme.success_foreground).into_any_element());
            let since = ago(run.ended_at.as_ref().unwrap_or(&run.updated_at));
            div()
                .min_w_0()
                .child(card_head(mark, end_word, Some(since), None, theme))
                .children(
                    run.detail
                        .as_ref()
                        .filter(|_| !done)
                        .map(|detail| sm(theme.foreground).mt_3().child(detail.clone())),
                )
                .children(result_view(&result, theme))
                .into_any_element()
        } else {
            xs(muted).child(t("Nothing yet.")).into_any_element()
        };
        // `@2xl/feed`: the card sits beside the timeline from 42rem.
        let wide = width >= px(672.);
        let inner = f32::from(width) - 40.;
        let timeline = self.timeline(
            &rows,
            node,
            now,
            picked.as_deref(),
            shown.as_deref(),
            extra,
            wide,
            theme,
            cx,
        );
        page.child(
            div()
                .mt_4()
                .flex()
                .gap_4()
                .when(!wide, Styled::flex_col)
                .child(
                    div()
                        .flex_none()
                        .when(wide, |steps| steps.w(px((inner * 0.4).max(384.))))
                        .child(timeline),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .border_color(theme.border)
                        .map(|panel| {
                            if wide {
                                panel.border_l_1().pl(dp(24.)).pt_1()
                            } else {
                                panel.border_t_1().pt_4()
                            }
                        })
                        .child(card),
                ),
        )
        .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn run_header(
        &self,
        node: &Node,
        parent: Option<Run>,
        context: Option<AnyElement>,
        references: &[Subject],
        actions: Vec<AnyElement>,
        now: i64,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let run = &node.run;
        let (muted, hover) = (theme.muted_foreground, theme.foreground);
        let ran = now - parse_iso_ms(&run.started_at).unwrap_or(now);
        let took = if run.ended_at.is_some() {
            tr!("took {duration}", duration = model::duration(ran))
        } else {
            tr!(
                "{duration} so far",
                duration = model::duration(model::whole_seconds(ran))
            )
        };
        let mut facts = vec![tr!("started {}", _ = ago(&run.started_at))];
        if run.status != "paused" {
            facts.push(took);
        }
        if run.retired {
            facts.push(t("its version is no longer registered").into());
        }
        let stop = run.ended_at.is_none().then(|| {
            let (run_id, title) = (run.run_id.clone(), run.title.clone());
            let (accent, red) = (theme.accent, theme.destructive);
            div()
                .id("workflow-stop")
                .flex()
                .flex_none()
                .items_center()
                .gap(dp(6.))
                .h(dp(24.))
                .px_2()
                .rounded(dp(8.))
                .text_xs()
                .line_height(dp(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted)
                .cursor_pointer()
                .hover(move |style| style.bg(accent).text_color(red))
                .child(div().size(dp(8.5)).mx(px(-1.25)).rounded(px(1.)).bg(muted))
                .child(t("Stop"))
                .on_click(cx.listener(move |this, _, _, cx| this.stop_run(&run_id, &title, cx)))
        });
        // Its padding stays without a chip in it, as the web's does.
        let chips = {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(dp(6.))
                .pt(dp(6.))
                .when(!references.is_empty(), |row| row.pb(dp(2.)))
                .children(references.iter().map(|reference| {
                    let known = !reference.title.is_empty() && run.title.contains(&reference.title);
                    self.reference_chip(reference, known, theme, cx)
                }))
                .children(actions)
        };
        div()
            .flex()
            .flex_col()
            .gap_1()
            .children(context)
            .children(parent.map(|parent| {
                let id = parent.run_id.clone();
                div().flex().child(
                    xs(muted)
                        .id("workflow-parent")
                        .underline()
                        .cursor_pointer()
                        .hover(move |style| style.text_color(hover))
                        .child(tr!("Part of {}", _ = parent.title))
                        .on_click(cx.listener(move |this, _, _, cx| this.open_run(id.clone(), cx))),
                )
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_base()
                            .line_height(dp(24.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(run.title.clone()),
                    )
                    .child(state_word(node, theme))
                    .children(stop),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x(dp(6.))
                    .child(workflow_chip(&run.workflow, theme))
                    .child(xs(muted).child(run.workflow.clone()))
                    .children(
                        facts
                            .into_iter()
                            .flat_map(|fact| [xs(muted).child("·"), xs(muted).child(fact)]),
                    ),
            )
            .child(chips)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::model_name;

    #[test]
    fn model_slugs_read_as_names() {
        let names = [
            "claude-opus-4-5",
            "claude-haiku-4-20250514",
            "gpt-5.2-codex",
            "openai/gpt-5",
            "custom-model",
        ]
        .map(model_name);
        assert_eq!(
            names,
            [
                "Claude Opus 4.5",
                "Claude Haiku 4 20250514",
                "GPT-5.2-Codex",
                "openai/GPT-5",
                "custom-model"
            ]
        );
    }
}
