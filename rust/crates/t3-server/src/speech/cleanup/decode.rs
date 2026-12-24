//! From the model's scores to a line: which words go, which spans become numbers or code, and
//! which punctuation and casing changes.

use super::atoms::{Atom, Atoms, DASHES, is_cjk};
use super::clock::format_clock_text;
use super::config::{Asr, Config, Decode, PAIR_WIDTH};
use super::crf::{action_crf, span_crf};
use super::itn::{Kind, format_with_context, norm};
use super::safety::{
    Action, ProtectedTerms, case_locked, enforce, starts_uppercase, surface_locked,
};
use super::text::{contains_any, ends_with_any, trim_end, trim_start};

/// The scores of one atom, read at its first token.
#[derive(Clone, Default)]
pub(crate) struct Scores {
    pub action: Vec<f32>,
    pub left: Vec<f32>,
    pub right: Vec<f32>,
    pub case: Vec<f32>,
    pub span: Vec<f32>,
}

fn action_of(state: usize) -> Action {
    match state {
        0 => Action::Keep,
        1 | 2 => Action::Opener,
        3..=6 => Action::Filler,
        7..=10 => Action::Restart,
        _ => Action::Correction,
    }
}

/// The best class when its probability reaches `floor`, else 0.
fn winner(scores: &[f32], floor: f64) -> usize {
    let peak = scores.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let total: f64 = scores
        .iter()
        .map(|score| libm::exp(f64::from(score - peak)))
        .sum();
    if 1.0 / total >= floor {
        scores.iter().position(|score| *score == peak).unwrap_or(0)
    } else {
        0
    }
}

const CAPITALIZE: usize = 1;
const LOWER: usize = 2;
const ALL_CAPS: usize = 3;

fn casing(raw: &str, edit: usize) -> String {
    let mut rest = raw.chars();
    match (edit, rest.next()) {
        (CAPITALIZE, Some(head)) => head.to_uppercase().chain(rest).collect(),
        (LOWER, Some(head)) => head.to_lowercase().chain(rest).collect(),
        (ALL_CAPS, _) => raw.to_uppercase(),
        _ => raw.to_owned(),
    }
}

const QUOTE_CLOSERS: &str = "\"'”’)]}";
const NEWLINE: usize = 7;
const BULLET: usize = 8;

fn punctuation(
    core: String,
    separator: &str,
    edit: usize,
    next: Option<&str>,
) -> (String, String) {
    if edit == 0 || (next.is_none() && matches!(edit, NEWLINE | BULLET)) {
        return (core, separator.to_owned());
    }
    let end = trim_end(&core, QUOTE_CLOSERS).len();
    let bare = core[..end].trim_end_matches(|c| ",.?!;:".contains(c) || DASHES.contains(c));
    let mark = ["", "", ",", ".", "?", "!", ":", "", ""][edit];
    let mut gap: String = separator
        .chars()
        .filter(|c| !DASHES.contains(*c) && *c != '-')
        .collect();
    if edit == NEWLINE {
        gap = "\n".into();
    } else if edit == BULLET {
        gap = "\n- ".into();
    } else if gap.is_empty()
        && !separator.is_empty()
        && next.is_some_and(|next| !next.starts_with(is_cjk))
        && !bare.ends_with(is_cjk)
    {
        gap = " ".into();
    }
    (format!("{bare}{mark}{}", &core[end..]), gap)
}

const PREPOSITIONS: &[&str] = &[
    "about", "against", "among", "at", "between", "by", "despite", "during", "for", "from", "in",
    "into", "of", "on", "onto", "through", "to", "toward", "towards", "under", "upon", "via",
    "with", "within", "without",
];
const AUXILIARIES: &[&str] = &[
    "am",
    "is",
    "are",
    "was",
    "were",
    "be",
    "isn't",
    "aren't",
    "wasn't",
    "weren't",
    "do",
    "does",
    "did",
    "don't",
    "doesn't",
    "didn't",
    "have",
    "has",
    "had",
    "haven't",
    "hasn't",
    "hadn't",
    "can",
    "can't",
    "cannot",
    "could",
    "couldn't",
    "should",
    "shouldn't",
    "would",
    "wouldn't",
    "will",
    "won't",
    "shall",
    "may",
    "might",
    "must",
];

/// Whether a sentence cannot end after `left`.
fn dangles(left: &str, sentence_start: bool, right: &str, clause_has_wh: bool) -> bool {
    let word = norm(left);
    if word == "the" || word == "an" || left == "a" || (sentence_start && left == "A") {
        return true;
    }
    !clause_has_wh
        && PREPOSITIONS.contains(&word.as_str())
        && AUXILIARIES.contains(&norm(right).replace('’', "'").as_str())
}

const CLI_COMMANDS: &[&str] = &[
    "bunx",
    "chmod",
    "chown",
    "journalctl",
    "kubectl",
    "mkdir",
    "npm",
    "npx",
    "pnpm",
    "podman",
    "pytest",
    "rustc",
    "rustup",
    "sudo",
    "systemctl",
];
const CLI_SUBCOMMANDS: &[&str] = &[
    "branch", "build", "check", "checkout", "clippy", "clone", "commit", "diff", "fetch", "fmt",
    "install", "log", "merge", "nextest", "pull", "push", "rebase", "run", "stash", "status",
    "test",
];
const SENTENCE_CLOSERS: &str = ",?!;:\"”)]";

/// Commands stay in lower case at the start of a sentence ("npm install", "git status").
fn starts_in_lower_case(word: &str, next: Option<&str>) -> bool {
    let rest = trim_end(trim_start(word, "([{\"'“‘«"), SENTENCE_CLOSERS);
    let core = rest
        .strip_suffix('.')
        .filter(|stem| !stem.contains('.'))
        .unwrap_or(rest);
    if core == "etc" || core == "vs" || CLI_COMMANDS.contains(&core) {
        return true;
    }
    matches!(core, "git" | "cargo")
        && next.is_some_and(|next| {
            let argument = trim_end(trim_end(next, SENTENCE_CLOSERS), ".");
            argument.starts_with('-') || CLI_SUBCOMMANDS.contains(&argument)
        })
}

const SPAN_KINDS: [Kind; 5] = [
    Kind::Number,
    Kind::Email,
    Kind::Url,
    Kind::Code,
    Kind::Unit,
];

fn is_wh(atom: &Atom) -> bool {
    matches!(
        norm(atom.core).as_str(),
        "what" | "which" | "who" | "whom" | "where" | "whatever" | "whichever"
    )
}

fn has_dash(separator: &str) -> bool {
    contains_any(separator, DASHES) || separator.contains("--")
}

fn has_punctuation(atom: &Atom) -> bool {
    ends_with_any(trim_end(atom.core, QUOTE_CLOSERS), ",.?!;:") || has_dash(atom.separator)
}

struct Line<'a> {
    items: &'a [Atom<'a>],
    scores: &'a [Scores],
    actions: &'a [Action],
    spans: &'a [usize],
    config: &'a Config,
    decode: &'a Decode,
    punctuated: bool,
    terms: &'a ProtectedTerms,
}

/// The two sides of a possible punctuation change.
struct Seam {
    at: usize,
    next: Option<usize>,
    deleted: bool,
    punctuated: bool,
}

impl Line<'_> {
    /// The span that starts at `start`, formatted, and the atom after it.
    fn format(&self, start: usize, previous: Option<usize>) -> Option<(String, usize)> {
        let tag = self.spans[start];
        if !self.decode.use_itn || tag.is_multiple_of(2) {
            return None;
        }
        let end = (start + 1..self.spans.len())
            .find(|&at| self.spans[at] != tag + 1)
            .unwrap_or(self.spans.len());
        let words: Vec<_> = self.items[start..end]
            .iter()
            .map(|atom| atom.core)
            .collect();
        let intact = !words.iter().any(|word| self.terms.contains(word))
            && self.actions[start..end]
                .iter()
                .all(|action| *action == Action::Keep)
            && !self.items[start..end - 1].iter().any(has_punctuation);
        if !intact {
            return None;
        }
        let next = self.next_kept(end);
        format_with_context(
            SPAN_KINDS[(tag - 1) / 2],
            &words,
            previous.map(|at| self.items[at].core),
            next.map(|at| self.items[at].core),
        )
        .map(|formatted| (formatted, end))
    }

    fn next_kept(&self, from: usize) -> Option<usize> {
        (from..self.actions.len()).find(|&at| self.actions[at] == Action::Keep)
    }

    fn punctuation_edit(&self, seam: &Seam, floor: f64) -> usize {
        let atom = &self.items[seam.at];
        let mut features = [0_f32; PAIR_WIDTH];
        features[..64].copy_from_slice(&self.scores[seam.at].left);
        if let Some(next) = seam.next {
            features[64..128].copy_from_slice(&self.scores[next].right);
        }
        let flag = |on: bool| if on { 1.0 } else { 0.0 };
        let right = seam.next.unwrap_or(self.items.len());
        features[128] = flag(seam.deleted);
        features[129] = flag(atom.core.ends_with(',') || has_dash(atom.separator));
        features[130] = flag(
            self.items[seam.at + 1..right]
                .iter()
                .any(|atom| ends_with_any(trim_end(atom.core, QUOTE_CLOSERS), ".?!")),
        );
        let scores: Vec<f32> = self
            .config
            .pair_weight
            .iter()
            .zip(&self.config.pair_bias)
            .enumerate()
            .map(|(edit, (row, bias))| {
                let allowed = edit == 0
                    || if self.punctuated {
                        (seam.deleted || seam.punctuated) && edit <= 4
                    } else {
                        seam.deleted || (!seam.punctuated && (2..=4).contains(&edit))
                    };
                if !allowed || (seam.next.is_none() && matches!(edit, NEWLINE | BULLET)) {
                    return f32::NEG_INFINITY;
                }
                let sum = row
                    .iter()
                    .zip(&features)
                    .fold(-0.0_f32, |sum, (weight, feature)| sum + weight * feature);
                bias + sum
            })
            .collect();
        winner(&scores, floor)
    }

    fn render(&self, leading: &str) -> String {
        let items = self.items;
        let mut out = leading.to_owned();
        let mut sentence_start = true;
        let mut prose_start = true;
        let mut clause_has_wh = false;
        let mut previous: Option<usize> = None;
        let mut kept = self.next_kept(0);
        while let Some(start) = kept {
            let (core, after) = self
                .format(start, previous)
                .unwrap_or_else(|| (items[start].core.to_owned(), start + 1));
            let run = &items[start..after];
            let at = after - 1;
            clause_has_wh |= run.iter().any(is_wh);
            let next = self.next_kept(after);
            let next_core = next.map(|next| items[next].core);
            let seam = Seam {
                at,
                next,
                deleted: next.unwrap_or(items.len()) > after,
                punctuated: has_punctuation(&items[at]),
            };
            let locked =
                surface_locked(&core) || run.iter().any(|atom| surface_locked(atom.core));
            let mut edit = if locked {
                0
            } else {
                let floor = if self.punctuated && !seam.deleted {
                    self.decode.min_punctuation_inside
                } else {
                    self.decode.min_punctuation
                };
                self.punctuation_edit(&seam, floor)
            };
            if !seam.deleted
                && !seam.punctuated
                && matches!(edit, 3 | 4)
                && next_core.is_some_and(|next| {
                    dangles(items[at].core, sentence_start, next, clause_has_wh)
                })
            {
                edit = 0;
            }
            let mut case_edit = 0;
            if !case_locked(&core)
                && !run
                    .iter()
                    .any(|atom| case_locked(atom.core) || self.terms.contains(atom.core))
            {
                case_edit = winner(&self.scores[start].case, self.decode.min_case);
                let stays_lower = starts_in_lower_case(&core, next_core);
                if (!sentence_start || stays_lower) && case_edit == CAPITALIZE {
                    case_edit = 0;
                }
                let deleted_from = previous.map_or(0, |previous| previous + 1);
                if prose_start
                    && case_edit != ALL_CAPS
                    && !stays_lower
                    && items[deleted_from..start]
                        .iter()
                        .any(|atom| starts_uppercase(atom.core))
                {
                    case_edit = CAPITALIZE;
                }
            }
            let separator = if next.is_none() && seam.deleted {
                items[items.len() - 1].separator
            } else {
                items[at].separator
            };
            let (text, gap) = punctuation(casing(&core, case_edit), separator, edit, next_core);
            let stem = text.trim_end_matches(|c| QUOTE_CLOSERS.contains(c) || c == '»');
            prose_start = gap.contains('\n') || ends_with_any(stem, ".?!。？！");
            sentence_start = prose_start || ends_with_any(stem, ":：");
            if sentence_start {
                clause_has_wh = false;
            }
            previous = Some(at);
            out.push_str(&text);
            out.push_str(&gap);
            kept = next;
        }
        if self.decode.use_itn {
            format_clock_text(&out, self.terms)
        } else {
            out
        }
    }
}

/// Cleans one line from its atoms and their scores.
pub(crate) fn decode_line(
    atoms: &Atoms,
    scores: &[Scores],
    config: &Config,
    asr: Asr,
    terms: &ProtectedTerms,
) -> String {
    let decode = config.decode(asr);
    let wide = |row: &[f32]| row.iter().copied().map(f64::from).collect::<Vec<_>>();
    let emissions: Vec<_> = scores
        .iter()
        .map(|scores| {
            let mut row = wide(&scores.action);
            if !decode.delete_openers {
                row[1..3].fill(f64::NEG_INFINITY);
            }
            row
        })
        .collect();
    let states = action_crf(&config.actions, decode.keep_bias).gated(&emissions, decode.min_span);
    let spans: Vec<_> = scores.iter().map(|scores| wide(&scores.span)).collect();
    let spans = span_crf().gated_bio(&spans, decode.min_span);
    let mut actions: Vec<_> = states.iter().map(|state| action_of(*state)).collect();
    let paired: Vec<_> = states.iter().map(|state| *state >= 11).collect();
    let words: Vec<_> = atoms.items.iter().map(|atom| atom.core).collect();
    enforce(&words, &mut actions, &paired, terms);
    Line {
        items: &atoms.items,
        scores,
        actions: &actions,
        spans: &spans,
        config,
        decode,
        punctuated: asr != Asr::Parakeet,
        terms,
    }
    .render(atoms.leading)
}
