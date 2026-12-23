//! Which replies a folded run keeps in view besides its last one
//! (`packages/shared/src/turnFoldReplies.ts`).

use std::sync::LazyLock;

use regex::Regex;

/// One entry of a settled run, reduced to what decides which replies stay.
#[derive(Debug, Clone, Copy)]
pub enum Entry<'a> {
    Reply(Reply<'a>),
    Steer,
    Answer,
    /// A question or approval the run waited on.
    Pause,
    Reasoning,
    Work {
        tool: Option<&'a str>,
    },
}

#[derive(Debug, Clone, Copy)]
pub struct Reply<'a> {
    /// The reply's place among the thread's rows.
    pub at: usize,
    pub text: &'a str,
    pub phase: Option<&'a str>,
    /// Sent to the user in the middle of the run.
    pub mid_run: bool,
}

const MAX_HOUSEKEEPING: usize = 4;
const MIN_ANSWER: usize = 180;

struct Patterns {
    rich: Regex,
    list: Regex,
    narration: Regex,
    opener: Regex,
    question: Regex,
    pause: Regex,
    housekeeping: Regex,
}

static PATTERNS: LazyLock<Patterns> = LazyLock::new(|| {
    let new = |pattern: &str| Regex::new(pattern).expect("valid regex");
    Patterns {
        rich: new(r"(?m)(?:^#{1,6}\s+\S|^```|^\|.+\|\s*$)"),
        list: new(r"(?m)^\s*(?:[-*+]|\d+\.)\s+\S"),
        narration: new(
            r"(?i)^(?:now )?(?:let me|i(?:['’]ll| will| am|['’]m) (?:now |going to )?(?:check|read|look|inspect|run|search|edit|update|fix|test|verify|start|open|create|write|build|investigate|fetch|pull|push|commit|wait|watch|review|compare|trace|find|grep|scan|query|continue|proceed|try|clean|kill|stop)|i(?:['’]m| am) (?:now |still |currently )?(?:checking|reading|looking|inspecting|running|searching|editing|updating|fixing|testing|verifying|starting|opening|creating|writing|building|investigating|fetching|pulling|pushing|committing|waiting|watching|reviewing|comparing|tracing|finding|grepping|scanning|querying|continuing|proceeding|trying|cleaning|killing|stopping))\b",
        ),
        opener: new(
            r"(?i)^(?:now )?let me\s+(?:just |briefly )?(?:take a (?:moment|second) to )?(?:know|be (?:clear|honest|direct|upfront|explicit)|summari[sz]e|explain|clarify|recap|answer|restate|reiterate)\b",
        ),
        question: new(r"(?i)(?:^|[._:/-])(?:askuserquestion|ask_question)$"),
        pause: new(r"(?i)(?:^|[._:/-])(?:askuserquestion|ask_question|request_secret)$"),
        housekeeping: new(
            r"(?i)(?:^|[._:/-])(?:watch_pull_request|unwatch_pull_request|link_pull_requests?|link_issue|t3_background_wait|taskstop|manage_task|t3_preview_close|preview_close|device_close|t3_thread_organize)$",
        ),
    }
});

/// UTF-16 length, as JavaScript counts.
fn length(text: &str) -> usize {
    text.encode_utf16().count()
}

fn is_narration(text: &str) -> bool {
    let patterns = &*PATTERNS;
    length(text) < 320
        && !text.contains("\n\n")
        && !patterns.rich.is_match(text)
        && !patterns.list.is_match(text)
        && patterns.narration.is_match(text)
        && !patterns.opener.is_match(text)
}

/// A short sign-off with no headings, code, tables or real list.
fn is_thin(text: &str) -> bool {
    let patterns = &*PATTERNS;
    length(text) <= 260
        && !patterns.rich.is_match(text)
        && patterns.list.find_iter(text).count() < 2
}

fn uses(entry: &Entry<'_>, pattern: &Regex) -> bool {
    matches!(entry, Entry::Work { tool: Some(tool) } if pattern.is_match(tool))
}

fn is_mid_run(entry: &Entry<'_>) -> bool {
    matches!(entry, Entry::Reply(reply) if reply.mid_run)
}

/// The reply reached by walking back from the end of `entries` past thoughts and what `skip` takes.
fn reply_before<'a>(
    entries: &[Entry<'a>],
    mut skip: impl FnMut(&Entry<'a>) -> bool,
) -> Option<Reply<'a>> {
    for entry in entries.iter().rev() {
        if matches!(entry, Entry::Reasoning) || skip(entry) {
            continue;
        }
        return match entry {
            Entry::Reply(reply) => Some(*reply),
            _ => None,
        };
    }
    None
}

/// `selectRetainedTurnFoldAssistantIds`, as places among the thread's rows.
pub fn retained(entries: &[Entry<'_>]) -> Vec<usize> {
    let patterns = &*PATTERNS;
    let mut kept = Vec::new();
    for (ix, entry) in entries.iter().enumerate() {
        match entry {
            Entry::Reply(reply) if reply.mid_run || reply.phase == Some("final_answer") => {
                kept.push(reply.at);
            }
            Entry::Answer => {
                let reply = reply_before(&entries[..ix], |entry| {
                    is_mid_run(entry) || uses(entry, &patterns.question)
                });
                kept.extend(
                    reply
                        .filter(|reply| reply.phase != Some("commentary"))
                        .map(|reply| reply.at),
                );
            }
            Entry::Steer => {
                let mut paused = false;
                let reply = reply_before(&entries[..ix], |entry| {
                    if is_mid_run(entry) {
                        return true;
                    }
                    let pause = matches!(entry, Entry::Pause | Entry::Answer)
                        || uses(entry, &patterns.pause);
                    paused |= pause;
                    pause
                });
                if let Some(reply) = reply.filter(|reply| reply.phase != Some("commentary")) {
                    let text = reply.text.trim();
                    if paused || (length(text) >= 120 && !is_narration(text)) {
                        kept.push(reply.at);
                    }
                }
            }
            _ => {}
        }
    }
    let last = entries
        .iter()
        .enumerate()
        .rev()
        .find_map(|(ix, entry)| match entry {
            Entry::Reply(reply) if !reply.mid_run => Some((ix, reply.text.trim())),
            _ => None,
        });
    let Some((ix, last)) = last.filter(|(_, text)| is_thin(text)) else {
        return kept;
    };
    let mut housekeeping = 0;
    let answer = reply_before(&entries[..ix], |entry| match entry {
        Entry::Reply(reply) => reply.mid_run || length(reply.text.trim()) < MIN_ANSWER,
        _ if uses(entry, &patterns.housekeeping) => {
            housekeeping += 1;
            housekeeping <= MAX_HOUSEKEEPING
        }
        _ => false,
    });
    if let Some(answer) = answer.filter(|answer| answer.phase.is_none()) {
        let text = answer.text.trim();
        if length(text) * 2 >= length(last) * 3 && !is_narration(text) {
            kept.push(answer.at);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(at: usize, text: &str) -> Entry<'_> {
        Entry::Reply(Reply {
            at,
            text,
            phase: None,
            mid_run: false,
        })
    }

    #[test]
    fn an_answer_before_a_short_sign_off_stays() {
        let answer = "The cache is written by two threads. ".repeat(8);
        let work = Entry::Work {
            tool: Some("mcp__t3-code__watch_pull_request"),
        };
        assert_eq!(retained(&[reply(1, &answer), work, reply(3, "Done.")]), [1]);
        let real = Entry::Work { tool: Some("Bash") };
        assert!(retained(&[reply(1, &answer), real, reply(3, "Done.")]).is_empty());
        let note = format!("Let me check this. {}", "a ".repeat(100));
        assert!(retained(&[reply(1, &note), reply(3, "Done.")]).is_empty());
    }
}
