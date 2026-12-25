//! What a voice says for a reply (`packages/shared/src/readAloud.ts`): plain text with one sentence
//! per line, and where each spoken character came from in the markdown.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::LazyLock;

use markdown::mdast::Node;
use markdown::unist::Position;
use regex::Regex;

/// Marks a spoken character that the markdown does not contain, such as an added full stop.
const ADDED: usize = usize::MAX;

/// A host and one short path segment, such as `t3.codes/docs`, is read whole.
const SHORT_URL: usize = 32;
/// Longer lead-ins delay the picked word by more speech than they are worth.
const MAX_LEAD_IN: usize = 400;
/// `SPEECH_SYNTHESIS_MAX_TEXT`, in UTF-16 units.
pub const MAX_TEXT: usize = 32_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Block {
    pub spoken: Range<usize>,
    pub source: Range<usize>,
}

/// Offsets are bytes, in the spoken text as in the markdown.
#[derive(Debug, Default)]
pub struct Speech {
    pub text: String,
    sources: Vec<usize>,
    pub blocks: Vec<Block>,
    /// Where the markdown has links, which keep their own clicks.
    links: Vec<Range<usize>>,
}

/// Words for what a reply shows as something other than text.
#[derive(Default)]
pub struct Words {
    /// By the formula's TeX, for a reply that draws its formulas.
    pub math: Option<HashMap<String, String>>,
}

pub struct Formula {
    pub tex: String,
    pub display: bool,
}

#[derive(Default)]
struct Run {
    text: String,
    sources: Vec<usize>,
}

impl Run {
    fn added(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            sources: vec![ADDED; text.len()],
        }
    }

    /// Words that stand for the source at `over`, spread over it.
    fn spread(text: &str, over: Range<usize>) -> Self {
        let span = over.len().max(1);
        let length = text.len().max(1);
        Self {
            text: text.to_owned(),
            sources: (0..text.len())
                .map(|index| over.start + index * span / length)
                .collect(),
        }
    }

    fn push(&mut self, other: Self) {
        self.text.push_str(&other.text);
        self.sources.extend(other.sources);
    }

    fn part(&self, range: Range<usize>) -> Self {
        Self {
            text: self.text[range.clone()].to_owned(),
            sources: self.sources[range].to_vec(),
        }
    }

    fn trimmed(&self) -> Self {
        let start = self.text.len() - self.text.trim_start_matches(is_space).len();
        let end = self.text.trim_end_matches(is_space).len();
        self.part(start.min(end)..end)
    }

    /// Set apart by spaces the reply does not have.
    fn padded(self) -> Self {
        let mut run = Self::added(" ");
        run.push(self);
        run.push(Self::added(" "));
        run
    }
}

/// `\s` of the web's patterns.
fn is_space(letter: char) -> bool {
    letter == '\u{feff}' || (letter.is_whitespace() && letter != '\u{85}')
}

fn is_pause(letter: char) -> bool {
    ",.;:!?…".contains(letter)
}

/// Whether `text` already ends a sentence, closing quotes or brackets after the mark allowed.
fn ends_sentence(text: &str) -> bool {
    text.trim_end_matches(|letter| "\"'”’)]".contains(letter))
        .ends_with(|letter| ".!?؟۔…:;。！？：；".contains(letter))
}

/// Apple's names for the key symbols in shortcuts such as ⌘K or ⌥⇧↓.
fn key_name(key: char) -> &'static str {
    match key {
        '⌘' => "Command",
        '⌥' => "Option",
        '⇧' => "Shift",
        '⌃' => "Control",
        '⎋' => "Escape",
        '⏎' | '↵' => "Return",
        '⌫' => "Delete",
        '⌦' => "Forward Delete",
        '⇥' => "Tab",
        '↑' => "Up",
        '↓' => "Down",
        '←' => "Left",
        _ => "Right",
    }
}

/// An arrow is a key only after a modifier; elsewhere, as in "a → b", the voice reads it.
static KEYS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("[⌘⌥⇧⌃]+[↑↓←→]?|[⎋⏎↵⌫⌦⇥]").expect("key pattern"));

static EMOJI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\p{Regional_Indicator}{2}|[#*0-9]\x{FE0F}?\x{20E3}|\p{Extended_Pictographic}[\x{FE0F}\p{Emoji_Modifier}]*(?:\x{200D}\p{Extended_Pictographic}[\x{FE0F}\p{Emoji_Modifier}]*)*",
    )
    .expect("emoji pattern")
});

/// Unicode's short names, as screen readers say them (`emojibase-data`, MIT).
static EMOJI_NAMES: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    include_str!("emoji.tsv")
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .collect()
});

fn emoji_name(emoji: &str) -> Option<&'static str> {
    // Presentation selectors and skin tones do not change an emoji's name.
    let plain: String = emoji
        .chars()
        .filter(|letter| !matches!(letter, '\u{fe0f}' | '\u{1f3fb}'..='\u{1f3ff}'))
        .collect();
    EMOJI_NAMES.get(plain.as_str()).copied()
}

/// Says each match of `pattern` that `words_for` has words for, spread over the match's source.
fn say_as(run: Run, pattern: &Regex, words_for: impl Fn(&str) -> Option<String>) -> Run {
    let mut out = Run::default();
    let mut from = 0;
    for found in pattern.find_iter(&run.text) {
        let Some(said) = words_for(found.as_str()) else {
            continue;
        };
        let sources = &run.sources[found.range()];
        out.push(run.part(from..found.start()));
        let said = Run {
            sources: (0..said.len())
                .map(|index| sources[index * sources.len() / said.len()])
                .collect(),
            text: said,
        };
        out.push(said.padded());
        from = found.end();
    }
    if from == 0 {
        return run;
    }
    out.push(run.part(from..run.text.len()));
    out
}

static WEB_URL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^https?://(?:[^@/?#]*@)?(\[[0-9a-f.]*:[0-9a-f:.]*\]|[^/?#:\[\]]+)(?::\d*)?(/[^?#]*)?([?#].*)?$",
    )
    .expect("web address pattern")
});

/// A bare web address as words: a place on a code host, a short address, or else its host.
fn spoken_url(href: &str) -> String {
    let Some(found) = WEB_URL.captures(href) else {
        return href.to_owned();
    };
    let host = found[1].to_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let path: Vec<&str> = found
        .get(2)
        .map_or("", |path| path.as_str())
        .split('/')
        .filter(|part| !part.is_empty())
        .collect();
    if let Some(place) = source_control_place(host, &path) {
        return place;
    }
    let short = std::iter::once(host)
        .chain(path.iter().copied())
        .collect::<Vec<_>>()
        .join("/");
    if found.get(3).is_none() && path.len() <= 1 && units(&short) <= SHORT_URL {
        short
    } else {
        host.to_owned()
    }
}

fn source_control_place(host: &str, path: &[&str]) -> Option<String> {
    let site = match host {
        "github.com" => "GitHub",
        "gitlab.com" => "GitLab",
        _ => return None,
    };
    // GitLab nests groups, and puts `-` between a project and its pages.
    let dash = path
        .iter()
        .position(|part| *part == "-")
        .filter(|at| *at > 0 && site == "GitLab");
    let (project, place) = match dash {
        Some(dash) => (&path[..dash], &path[dash + 1..]),
        None if site == "GitLab" => (path, &[][..]),
        None => path.split_at(path.len().min(2)),
    };
    let repo = project.last()?;
    Some(match place {
        ["pull", id, ..] => format!("{repo} pull request {id}"),
        ["merge_requests", id, ..] => format!("{repo} merge request {id}"),
        ["issues", id, ..] => format!("{repo} issue {id}"),
        ["commit", id, ..] => format!("{repo} commit {}", id.chars().take(7).collect::<String>()),
        ["blob", _, .., file] => format!("{file} in {repo}"),
        _ => format!("{repo} on {site}"),
    })
}

/// Where `path` holds the file's name and lines, in order, or none when it spells one otherwise.
fn file_parts(path: &str, name: &str, lines: &[String]) -> Option<Vec<Range<usize>>> {
    // The name is the last segment, so a folder spelled like it is passed over.
    let mut from = path.rfind(['/', '\\']).map_or(0, |at| at + 1);
    std::iter::once(name)
        .chain(lines.iter().map(String::as_str))
        .map(|part| {
            let start = from + path[from..].find(part)?;
            from = start + part.len();
            Some(start..from)
        })
        .collect()
}

fn alert_marker(text: &str) -> Option<(usize, bool)> {
    static MARKER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\[!(?i:NOTE|TIP|IMPORTANT|WARNING|CAUTION|t3-insight)\](\r\n|\r|\n|$)")
            .expect("alert pattern")
    });
    let found = MARKER.captures(text)?;
    Some((found[0].len(), !found[1].is_empty()))
}

/// Takes the marker off a quote that is a GitHub alert (`remarkGithubAlerts`).
fn unmark(quote: &mut [Node]) {
    for node in quote.iter_mut() {
        if let Some(children) = node.children_mut() {
            unmark(children);
        }
        if let Node::Blockquote(quote) = node {
            strip_marker(&mut quote.children);
        }
    }
}

fn strip_marker(children: &mut Vec<Node>) {
    let Some(Node::Paragraph(paragraph)) = children.first_mut() else {
        return;
    };
    let alone = paragraph.children.len() == 1;
    let Some(Node::Text(text)) = paragraph.children.first_mut() else {
        return;
    };
    let Some((marker, ends_line)) = alert_marker(&text.value) else {
        return;
    };
    if text.value.len() > marker {
        text.value.drain(..marker);
        if let Some(position) = &mut text.position {
            position.start.offset += marker;
        }
    } else if ends_line || alone {
        paragraph.children.remove(0);
        if alone {
            children.remove(0);
        }
    }
}

fn place(position: Option<&Position>) -> Option<Range<usize>> {
    position.map(|position| position.start.offset..position.end.offset)
}

fn tree(source: &str, math: bool) -> Option<Node> {
    let mut options = markdown::ParseOptions::gfm();
    options.constructs.math_text = math;
    options.constructs.math_flow = math;
    // The parser panics on some texts (wooorm/markdown-rs#275), as the text view knows too.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        markdown::to_mdast(source, &options)
    }))
    .ok()?
    .ok()
}

/// `$5 and $10`: a space before the closing dollar leaves both as prose.
fn is_prose(source: &str, range: &Range<usize>) -> bool {
    let formula = &source[range.clone()];
    !formula.starts_with("$$") && formula.strip_suffix('$').is_some_and(|f| f.ends_with(' '))
}

/// The formulas of a reply that draws them, to ask for their words.
pub fn formulas(source: &str) -> Vec<Formula> {
    fn visit(node: &Node, source: &str, out: &mut Vec<Formula>) {
        let (tex, display) = match node {
            Node::InlineMath(math) => {
                let Some(range) = place(math.position.as_ref()) else {
                    return;
                };
                if is_prose(source, &range) {
                    return;
                }
                (&math.value, source[range].starts_with("$$"))
            }
            Node::Math(math) => (&math.value, true),
            Node::Code(code) if code.lang.as_deref() == Some("math") => (&code.value, true),
            _ => {
                for child in node.children().into_iter().flatten() {
                    visit(child, source, out);
                }
                return;
            }
        };
        if out.iter().all(|formula| formula.tex != *tex) {
            out.push(Formula {
                tex: tex.clone(),
                display,
            });
        }
    }
    let mut out = Vec::new();
    if source.contains('$') || source.contains("math") {
        if let Some(tree) = tree(source, true) {
            visit(&tree, source, &mut out);
        }
    }
    out
}

struct Reader<'a> {
    source: &'a str,
    words: &'a Words,
    skip_code: bool,
    speech: Speech,
}

impl Reader<'_> {
    fn formula(&self, tex: &str) -> String {
        let words = self.words.math.as_ref().and_then(|words| words.get(tex));
        words.map_or(tex, String::as_str).to_owned()
    }

    /// A node's text with the markdown offset of each character.
    fn located(&self, value: &str, position: Option<&Position>) -> Run {
        let Some(range) = place(position) else {
            return Run::added(value);
        };
        let at = self.source[range.clone()]
            .find(value)
            .map(|at| range.start + at);
        match at {
            Some(at) => Run {
                text: value.to_owned(),
                sources: (at..at + value.len()).collect(),
            },
            // Escapes and entities change the text, so its characters spread over the source.
            None => Run::spread(value, range),
        }
    }

    /// A file's name and lines keep their place in its path; the words between are only said.
    fn file(&self, name: &str, lines: &[String], position: Option<&Position>) -> Run {
        let mut words = vec![name];
        for (index, line) in lines.iter().enumerate() {
            words.push(match (index, lines.len()) {
                (0, 1) => "line",
                (0, _) => "lines",
                _ => "to",
            });
            words.push(line);
        }
        let Some(range) = place(position) else {
            return Run::added(&words.join(" "));
        };
        let Some(parts) = file_parts(&self.source[range.clone()], name, lines) else {
            return Run::spread(&words.join(" "), range);
        };
        let mut run = Run::default();
        for (index, word) in words.iter().enumerate() {
            if index > 0 {
                run.text.push(' ');
                run.sources
                    .push(run.sources.last().copied().unwrap_or(range.start));
            }
            run.text.push_str(word);
            let part = (index % 2 == 0).then(|| &parts[index / 2]);
            run.sources.extend(
                (0..word.len()).map(|at| range.start + part.map_or(0, |part| part.start + at)),
            );
        }
        run
    }

    fn inline(&self, node: &Node) -> Run {
        match node {
            Node::Break(_) => Run::added("\n"),
            Node::InlineMath(math) => {
                let Some(range) = place(math.position.as_ref()) else {
                    return Run::added(&math.value);
                };
                if is_prose(self.source, &range) {
                    let raw = &self.source[range.clone()];
                    return self.symbols(self.located(raw, math.position.as_ref()));
                }
                Run::spread(&self.formula(&math.value), range).padded()
            }
            Node::InlineCode(code) => {
                if let Some((name, lines)) = crate::file_link::spoken_code(&code.value) {
                    return self.file(&name, &lines, code.position.as_ref());
                }
                say_as(
                    self.located(&code.value, code.position.as_ref()),
                    &KEYS,
                    key_names,
                )
            }
            Node::Text(text) => self.symbols(self.located(&text.value, text.position.as_ref())),
            Node::Link(link) => {
                let label = node.to_string();
                if let Some((name, lines)) = crate::file_link::spoken_link(&label, &link.url) {
                    return self.file(&name, &lines, link.position.as_ref());
                }
                let bare = [
                    label.clone(),
                    format!("http://{label}"),
                    format!("https://{label}"),
                ];
                if WEB_URL.is_match(&link.url) && bare.contains(&link.url) {
                    let said = spoken_url(&link.url);
                    return match place(link.position.as_ref()) {
                        Some(range) => Run::spread(&said, range),
                        None => Run::added(&said),
                    }
                    .padded();
                }
                self.all(&link.children)
            }
            Node::Html(_) | Node::Image(_) | Node::ImageReference(_) => Run::default(),
            _ => node
                .children()
                .map(|children| self.all(children))
                .unwrap_or_default(),
        }
    }

    fn symbols(&self, run: Run) -> Run {
        let run = say_as(run, &KEYS, key_names);
        say_as(run, &EMOJI, |emoji| emoji_name(emoji).map(str::to_owned))
    }

    fn all(&self, nodes: &[Node]) -> Run {
        let mut run = Run::default();
        for node in nodes {
            run.push(self.inline(node));
        }
        run
    }

    fn speak(&mut self, run: &Run, position: Option<&Position>) {
        let mut spoken = None;
        let mut start = 0;
        for text in run.text.split('\n') {
            let sentence = line(&run.part(start..start + text.len()));
            start += text.len() + 1;
            if sentence.text.is_empty() {
                continue;
            }
            if !self.speech.text.is_empty() {
                self.push(Run::added("\n"));
            }
            spoken.get_or_insert(self.speech.text.len());
            let ended = ends_sentence(&sentence.text);
            self.push(sentence);
            if !ended {
                self.push(Run::added("."));
            }
        }
        if let Some((start, source)) = spoken.zip(place(position)) {
            self.speech.blocks.push(Block {
                spoken: start..self.speech.text.len(),
                source,
            });
        }
    }

    fn push(&mut self, run: Run) {
        self.speech.text.push_str(&run.text);
        self.speech.sources.extend(run.sources);
    }

    fn block(&mut self, node: &Node) {
        match node {
            Node::Paragraph(paragraph) => {
                let run = self.all(&paragraph.children);
                self.speak(&run, paragraph.position.as_ref());
            }
            Node::Heading(heading) => {
                let run = self.all(&heading.children);
                self.speak(&run, heading.position.as_ref());
            }
            Node::Table(table) => {
                for row in &table.children {
                    let columns = match table.align.len() {
                        0 => usize::MAX,
                        columns => columns,
                    };
                    let cells = row.children().into_iter().flatten().take(columns);
                    let mut run = Run::default();
                    for cell in cells {
                        let cell = self.inline(cell).trimmed();
                        if cell.text.is_empty() {
                            continue;
                        }
                        if !run.text.is_empty() {
                            run.push(Run::added(", "));
                        }
                        run.push(cell);
                    }
                    self.speak(&run, row.position());
                }
            }
            Node::Math(math) => self.block_formula(&math.value, math.position.as_ref()),
            Node::Code(code)
                if self.words.math.is_some() && code.lang.as_deref() == Some("math") =>
            {
                self.block_formula(&code.value, code.position.as_ref());
            }
            Node::Code(code) => {
                // A diagram's source says nothing a listener can follow.
                if !self.skip_code && code.lang.as_deref() != Some("mermaid") {
                    let run = self.located(&code.value, code.position.as_ref());
                    self.speak(&run, code.position.as_ref());
                }
            }
            _ => {
                for child in node.children().into_iter().flatten() {
                    self.block(child);
                }
            }
        }
    }

    fn block_formula(&mut self, tex: &str, position: Option<&Position>) {
        let said = self.formula(tex);
        let run = match place(position) {
            Some(range) => Run::spread(&said, range),
            None => Run::added(&said),
        };
        self.speak(&run, position);
    }
}

fn key_names(keys: &str) -> Option<String> {
    Some(keys.chars().map(key_name).collect::<Vec<_>>().join(" "))
}

/// One line as it is said: single spaces, and none before a mark that only padding put there.
fn line(run: &Run) -> Run {
    let mut line = Run::default();
    let mut letters = run.text.char_indices().peekable();
    while let Some((at, letter)) = letters.next() {
        let source = run.sources[at];
        let space = is_space(letter);
        if space && line.text.ends_with(' ') {
            // A space the reply has after padding is its own, so it keeps the place.
            if source != ADDED {
                if let Some(last) = line.sources.last_mut() {
                    *last = source;
                }
            }
            continue;
        }
        let next = letters.peek().map_or(' ', |(_, next)| *next);
        // A space after a mark, as between table cells, is no padding.
        let own_space = line.sources.last().is_some_and(|source| *source != ADDED)
            || line.text.chars().rev().nth(1).is_some_and(is_pause);
        if is_pause(letter) && is_space(next) && line.text.ends_with(' ') && !own_space {
            line.text.pop();
            line.sources.pop();
        }
        if space {
            line.text.push(' ');
            line.sources.push(source);
        } else {
            line.text.push(letter);
            line.sources
                .extend(&run.sources[at..at + letter.len_utf8()]);
        }
    }
    line.trimmed()
}

/// `readAloudSpeech`.
pub fn speech(source: &str, skip_code: bool, words: &Words) -> Speech {
    let mut reader = Reader {
        source,
        words,
        skip_code,
        speech: Speech::default(),
    };
    if let Some(mut tree) = tree(source, words.math.is_some()) {
        if let Some(children) = tree.children_mut() {
            unmark(children);
        }
        reader.block(&tree);
        links(&tree, &mut reader.speech.links);
    }
    reader.speech
}

fn links(node: &Node, out: &mut Vec<Range<usize>>) {
    if matches!(node, Node::Link(_) | Node::LinkReference(_)) {
        out.extend(place(node.position()));
    }
    for child in node.children().into_iter().flatten() {
        links(child, out);
    }
}

/// What is being read, as ranges of the markdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reading {
    pub block: Range<usize>,
    pub word: Range<usize>,
}

impl Speech {
    pub fn is_link(&self, at: usize) -> bool {
        self.links.iter().any(|link| link.contains(&at))
    }

    /// The block and word at a spoken range, or none when the range has no markdown source.
    pub fn reading(&self, spoken: Range<usize>) -> Option<Reading> {
        let block = self
            .blocks
            .iter()
            .find(|block| block.spoken.contains(&spoken.start))?;
        let sources = self.sources.get(spoken)?.iter();
        let sources = sources.filter(|source| **source != ADDED);
        let start = *sources.clone().min()?;
        let end = *sources.max()? + 1;
        Some(Reading {
            block: block.source.clone(),
            word: start..end,
        })
    }

    /// The first block that ends after `from` in the markdown: where reading from it starts.
    pub fn block_from(&self, from: usize) -> Option<&Block> {
        self.blocks.iter().find(|block| block.source.end > from)
    }

    /// Where the word at or after `from` in the markdown starts in the speech.
    pub fn word_from(&self, from: usize) -> Option<usize> {
        let at = self
            .sources
            .iter()
            .position(|source| *source != ADDED && *source >= from)?;
        Some(word_at(&self.text, self.text.floor_char_boundary(at)).start)
    }

    /// The markdown offset of the first spoken character at or after `spoken`.
    pub fn source_from(&self, spoken: usize) -> Option<usize> {
        let mut sources = self.sources.get(spoken..)?.iter();
        sources.find(|source| **source != ADDED).copied()
    }

    /// Where to start speech that should be heard from `at`: the start of its sentence, so that
    /// the voice reads the word in context, unless that sentence runs too long before it.
    pub fn sentence_start(&self, at: usize) -> usize {
        let before = &self.text[..at];
        let mut start = 0;
        let mut letters = before.char_indices().peekable();
        while let Some((from, letter)) = letters.next() {
            let ends = ".!?؟۔。！？".contains(letter)
                && letters.peek().is_some_and(|(_, next)| is_space(*next));
            if ends {
                while letters.next_if(|(_, next)| is_space(*next)).is_some() {}
                start = letters.peek().map_or(before.len(), |(at, _)| *at);
            } else if letter == '\n' {
                start = from + 1;
            }
        }
        if units(&before[start..]) > MAX_LEAD_IN {
            at
        } else {
            start
        }
    }
}

/// The whitespace-delimited word of `text` at `index`, or the next one.
pub fn word_at(text: &str, index: usize) -> Range<usize> {
    let index = index.min(text.len());
    let at = index + (text[index..].len() - text[index..].trim_start_matches(is_space).len());
    let start = text[..at]
        .char_indices()
        .rfind(|(_, letter)| is_space(*letter))
        .map_or(0, |(space, letter)| space + letter.len_utf8());
    let end = text[at..].find(is_space).map_or(text.len(), |end| at + end);
    start..end
}

/// Splits at the ends of sentences into pieces of at most `limit` UTF-16 units.
pub fn split(text: &str, limit: usize) -> Vec<Range<usize>> {
    let mut spans = Vec::new();
    let end = text.trim_end_matches(is_space).len();
    let skip = |from: usize| {
        let rest = &text[from.min(end)..end];
        from.min(end) + rest.len() - rest.trim_start_matches(is_space).len()
    };
    let mut start = skip(0);
    while units(&text[start..end]) > limit {
        let part = start..start + byte_at(&text[start..end], limit);
        let at = last_sentence_end(&text[part.clone()], units(&text[part.clone()]) == limit)
            .or_else(|| text[part.clone()].rfind(' ').filter(|at| *at > 0))
            .map_or(part.end, |at| start + at);
        spans.push(start..start + text[start..at].trim_end_matches(is_space).len());
        start = skip(at);
    }
    if start < end {
        spans.push(start..end);
    }
    spans
}

/// The end of the last sentence in `part`; `whole` when the text may end with it.
fn last_sentence_end(part: &str, whole: bool) -> Option<usize> {
    let mut end = None;
    let mut letters = part.char_indices().peekable();
    while let Some((at, letter)) = letters.next() {
        let after = at + letter.len_utf8();
        let next = letters.peek().map(|(_, next)| *next);
        if ".!?؟۔".contains(letter) {
            match next {
                Some(space) if is_space(space) => end = Some(after + space.len_utf8()),
                None if whole => end = Some(after),
                _ => {}
            }
        } else if "。！？".contains(letter) {
            let closer = next.filter(|next| "\"'”’）」』".contains(*next));
            end = Some(after + closer.map_or(0, char::len_utf8));
        }
    }
    end
}

/// The length of `text` in UTF-16 units, in which the environment counts.
pub fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

/// Where the first `count` UTF-16 units of `text` end, never inside a character.
pub fn byte_at(text: &str, count: usize) -> usize {
    let mut length = 0;
    text.char_indices()
        .find(|(_, letter)| {
            length += letter.len_utf16();
            length > count
        })
        .map_or(text.len(), |(at, _)| at)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{MAX_TEXT, Speech, Words, formulas, speech, split, word_at};

    fn said(source: &str) -> String {
        speech(source, true, &Words::default()).text
    }

    fn at(speech: &Speech, source: &str, word: &str) -> Option<(String, String)> {
        let start = speech.text.rfind(word)?;
        let reading = speech.reading(start..start + word.len())?;
        Some((
            source[reading.block].to_owned(),
            source[reading.word].to_owned(),
        ))
    }

    #[test]
    fn reads_what_the_web_reads() {
        let text = "# Findings\n\nUse **readAloud** and `message.id`. [Details](https://example.com/private).\n\n```ts\nsecret();\n```\n\nDone.";
        assert_eq!(
            said(text),
            "Findings.\nUse readAloud and message.id. Details.\nDone."
        );
        assert!(
            speech(text, false, &Words::default())
                .text
                .contains("secret();")
        );
        for (source, words) in [
            ("![image](https://example.com/image)\n\n<!-- hidden -->", ""),
            (
                "Hello  \nworld.\n\n> First.\n>\n> Second.",
                "Hello.\nworld.\nFirst.\nSecond.",
            ),
            (
                "> [!NOTE]\n> Check the logs.\n\n> [!TIP] Keep this.",
                "Check the logs.\n[!TIP] Keep this.",
            ),
            (
                "Open `apps/server/src/SpeechAligner.ts:120`, [`a.ts:4`](/repo/a.ts#L4), `b.ts:10-20`, and [the reader](src/reader.ts).",
                "Open SpeechAligner.ts line 120, a.ts line 4, b.ts lines 10 to 20, and the reader.",
            ),
            (
                "https://github.com/pingdotgg/t3code/pull/35910, https://github.com/pingdotgg/t3code/commit/7ff4ccb5231f9e0a8d6c4b2e1f0a9b8c7d6e5f4a, https://github.com/pingdotgg/t3code/blob/main/apps/web/src/index.css#L4, https://gitlab.com/group/sub/proj/-/merge_requests/7, <https://t3.codes/docs>, https://example.com/api/v2/users?filter=active, [labeled](https://example.com/a/b/c), <http://[::1]:5173/settings>, <https://example.com:/api/v2?token=secret>",
                "t3code pull request 35910, t3code commit 7ff4ccb, index.css in t3code, proj merge request 7, t3.codes/docs, example.com, labeled, [::1]/settings, example.com.",
            ),
            (
                "Press ⌘K or `⌥⇧↓`, then ⎋. A → B.",
                "Press Command K or Option Shift Down, then Escape. A → B.",
            ),
            (
                "Done 🎉, all pass 👍🏽.",
                "Done party popper, all pass thumbs up.",
            ),
            (
                "## Next steps\n\n1. Run the tests\n2. Push the branch:\n   - check CI\n\n| File | Change |\n| --- | --- |\n| a.ts | Adds `x` |\n\nSee (the docs)",
                "Next steps.\nRun the tests.\nPush the branch:\ncheck CI.\nFile, Change.\na.ts, Adds x.\nSee (the docs).",
            ),
            (
                "| Type | Meaning |\n| --- | --- |\n| a | b | extra |\n| only |",
                "Type, Meaning.\na, b.\nonly.",
            ),
            ("Tout est prêt&nbsp;?", "Tout est prêt ?"),
            ("Go to https://example.com, now", "Go to example.com, now."),
            ("| a | ? |\n| - | - |\n| b | c |", "a, ?\nb, c."),
        ] {
            assert_eq!(said(source), words, "{source}");
        }
    }

    #[test]
    fn formulas_are_read_as_the_words_given_for_them() {
        let source = "Area is $\\pi r^2$ here.\n\n$$\n\\frac{a}{b}\n$$\n\nCosts $5 or $10.\n\n```mermaid\nA-->B\n```";
        let asked: Vec<_> = formulas(source)
            .into_iter()
            .map(|formula| (formula.tex, formula.display))
            .collect();
        assert_eq!(
            asked,
            [
                ("\\pi r^2".to_owned(), false),
                ("\\frac{a}{b}".to_owned(), true)
            ]
        );
        let words = Words {
            math: Some(HashMap::from([
                ("\\pi r^2".to_owned(), "pi r squared".to_owned()),
                ("\\frac{a}{b}".to_owned(), "a over b".to_owned()),
            ])),
        };
        let speech = speech(source, false, &words);
        assert_eq!(
            speech.text,
            "Area is pi r squared here.\na over b.\nCosts $5 or $10."
        );
        let start = speech.text.find("squared").unwrap();
        let word = speech.reading(start..start + 7).unwrap().word;
        assert!(word.start >= 8 && word.end <= source.find(" here").unwrap());
        assert!(said(source).contains("$\\pi r^2$"));
    }

    #[test]
    fn a_spoken_word_leads_back_to_its_markdown() {
        let source = "Intro.\n\nTom &amp; Jerry saw the **żółw** 🎉.\n\n| a | b |\n| - | - |\n| c | d |\n\nSee `lib/b.ts:10-20`";
        let speech = speech(source, true, &Words::default());
        let found = |word| at(&speech, source, word);
        let paragraph = "Tom &amp; Jerry saw the **żółw** 🎉.";
        assert_eq!(found("żółw"), Some((paragraph.into(), "żółw".into())));
        assert_eq!(found("d"), Some(("| c | d |".into(), "d".into())));
        assert_eq!(found("20").unwrap().1, "20");
        assert_eq!(found("b.ts").unwrap().1, "b.ts");
        let from = |place: &str| {
            let start = speech.word_from(source.find(place).unwrap()).unwrap();
            &speech.text[word_at(&speech.text, start)]
        };
        assert_eq!(from("ółw"), "żółw");
        assert_eq!(from("| d"), "d.");
        assert_eq!(speech.block_from(source.len()), None);
    }

    #[test]
    fn a_long_text_is_cut_between_sentences() {
        let text = format!("  First sentence. {} tail\n", "🙂".repeat(15));
        let pieces: Vec<_> = split(&text, 20)
            .into_iter()
            .map(|range| &text[range])
            .collect();
        assert_eq!(pieces[0], "First sentence.");
        assert!(pieces.iter().all(|piece| super::units(piece) <= 20));
        assert_eq!(
            pieces.concat().replace(' ', ""),
            text.trim().replace(' ', "")
        );
        assert_eq!(
            split("我修复了这个错误。测试全部通过。现在可以合并了。", 20).len(),
            2
        );
        assert!(split(" ", MAX_TEXT).is_empty());
        let speech = Speech {
            text: "Done.\nReads the manifest first. Streams a terminal result.".into(),
            ..Speech::default()
        };
        let start = |word| speech.sentence_start(speech.text.find(word).unwrap());
        assert_eq!(start("terminal"), speech.text.find("Streams").unwrap());
        assert_eq!(start("manifest"), 6);
    }
}
