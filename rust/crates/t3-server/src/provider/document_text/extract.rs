//! `extractDocumentText`'s consumer: parts become text within the output budget, with cell
//! whitespace collapsed, thematic breaks between paragraphs, image descriptions spaced from
//! the words around them, and notebook cells laid out.

use std::sync::LazyLock;

use super::text::{is_js_space, js_trim, js_trim_end, js_trim_start, u16_len, u16_prefix};
use super::{MAX_OUTPUT, Part, Sink, Stop};

const TRUNCATED: &str = "\n\n[Extracted text truncated at document extraction limits.]";
const NOTEBOOK_OUTPUT_HEADING: &str = "Output:\n";
const QUOTE_PAIRS: &[(char, char)] = &[('„', '“'), ('“', '”'), ('‚', '‘'), ('‘', '’')];

fn quote_closer(mark: char) -> Option<char> {
    QUOTE_PAIRS
        .iter()
        .find(|(open, _)| *open == mark)
        .map(|(_, close)| *close)
}

fn notebook_output_text(text: &str) -> bool {
    text.chars().any(|c| !is_js_space(c) && c != '\0')
}

/// `endsMidLine`: `None` when the text holds only spaces and tabs.
fn ends_mid_line(text: &str) -> Option<bool> {
    let trimmed = text.trim_end_matches([' ', '\t']);
    trimmed.chars().last().map(|c| c != '\n')
}

pub struct Consumer {
    extension: String,
    pub result: String,
    remaining: usize,
    cell_depth: i64,
    started: bool,
    space: bool,
    mid_line: bool,
    pending_thematic_break: Option<String>,
    rtf_note: Option<String>,
    ends_at_description_boundary: bool,
    quote_closers: Vec<char>,
    previous_character: String,
    after_image_description: bool,
    notebook_tail: String,
}

impl Consumer {
    pub fn new(extension: &str) -> Self {
        Self {
            extension: extension.to_owned(),
            result: String::new(),
            remaining: MAX_OUTPUT,
            cell_depth: 0,
            started: false,
            space: false,
            mid_line: false,
            pending_thematic_break: None,
            rtf_note: None,
            ends_at_description_boundary: false,
            quote_closers: Vec::new(),
            previous_character: String::new(),
            after_image_description: false,
            notebook_tail: "\n\n".into(),
        }
    }

    fn take_raw(&mut self, raw: &str) -> String {
        let value: String = u16_prefix(raw, self.remaining).replace('\0', "");
        self.remaining -= u16_len(raw).min(self.remaining);
        value
    }

    fn notebook_padding(&self, gap: &'static str) -> &'static str {
        let tail = &self.notebook_tail;
        let skip = if tail.ends_with("\n\n") || tail.ends_with("\n\r\n") {
            2
        } else if tail.ends_with('\n') {
            1
        } else {
            0
        };
        &gap[skip.min(gap.len())..]
    }

    fn append_notebook(&mut self, value: &str) {
        if value.is_empty() {
            return;
        }
        self.result.push_str(value);
        let tail: Vec<char> = self.notebook_tail.chars().chain(value.chars()).collect();
        self.notebook_tail = tail[tail.len().saturating_sub(3)..].iter().collect();
    }

    fn write_notebook(&mut self, raw: &str) -> Result<(), Stop> {
        let value = self.take_raw(raw);
        self.append_notebook(&value);
        if self.remaining == 0 {
            return Err(Stop::Truncation("Output budget"));
        }
        Ok(())
    }

    fn notebook_cell(
        &mut self,
        heading: &str,
        source: &[String],
        outputs: &[String],
    ) -> Result<(), Stop> {
        let padding = self.notebook_padding("\n\n");
        self.write_notebook(&format!("{padding}{heading}"))?;
        let mut first_source = true;
        for line in source {
            if line.is_empty() {
                continue;
            }
            if first_source && line.chars().any(|c| c != '\0') {
                self.write_notebook("\n")?;
                first_source = false;
            }
            self.write_notebook(line)?;
        }
        let heading = format!("{}{NOTEBOOK_OUTPUT_HEADING}", self.notebook_padding("\n"));
        let mut pending: Option<String> = Some(String::new());
        for output in outputs {
            if pending.is_some() && notebook_output_text(u16_prefix(output, self.remaining)) {
                let room = self.remaining.saturating_sub(u16_len(&heading));
                let fitting = if u16_len(output) < room {
                    output.as_str()
                } else {
                    u16_prefix(output, room)
                };
                if !notebook_output_text(fitting) {
                    return Err(Stop::Truncation("Output budget"));
                }
                self.write_notebook(&heading)?;
                let kept = pending.take().unwrap_or_default();
                self.append_notebook(&kept);
            }
            let value = self.take_raw(output);
            match pending.as_mut() {
                Some(pending) => pending.push_str(&value),
                None => self.append_notebook(&value),
            }
            if self.remaining == 0 {
                return Err(Stop::Truncation("Output budget"));
            }
        }
        Ok(())
    }

    /// The text after the last part: blank-line runs folded and trailing space trimmed.
    pub fn finish(mut self, truncated: bool) -> Result<String, Stop> {
        if let Some(note) = self.rtf_note.take() {
            self.result.push_str(&note);
        }
        if self.extension != ".ipynb" {
            self.result = js_trim_end(&fold_blank_lines(&self.result)).to_owned();
        }
        if self.result.is_empty() && !truncated {
            return Err(Stop::Fail("No text extracted".into()));
        }
        if !truncated {
            return Ok(self.result);
        }
        let prefix = if self.extension == ".ipynb" {
            self.result.as_str()
        } else {
            js_trim_end(&self.result)
        };
        Ok(format!("{prefix}{TRUNCATED}"))
    }
}

/// `replaceAll(/\n(?:[ \t]*\n){2,}/g, "\n\n")`.
fn fold_blank_lines(text: &str) -> String {
    static BLANKS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\n(?:[ \t]*\n){2,}").expect("blank lines"));
    BLANKS.replace_all(text, "\n\n").into_owned()
}

fn boundary_end(extension: &str, text: &str) -> bool {
    static EPUB: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"[\p{L}\p{M}\p{N}_]$").expect("epub boundary"));
    static OTHER: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"[\p{L}\p{M}\p{N}_\p{Sentence_Terminal}\p{Pe}\p{Pf},;:…]['"]?$"#)
            .expect("boundary")
    });
    if extension == ".epub" {
        EPUB.is_match(text)
    } else {
        OTHER.is_match(text)
    }
}

fn word_start(c: char) -> bool {
    static WORD: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^[\p{L}\p{M}\p{N}_\p{Ps}]$").expect("word start"));
    let mut buffer = [0u8; 4];
    WORD.is_match(c.encode_utf8(&mut buffer))
}

/// The last `count` UTF-16 units of `text[..end]` (by units).
fn units_before(text: &str, end_units: usize, count: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    let end = end_units.min(units.len());
    String::from_utf16_lossy(&units[end.saturating_sub(count)..end])
}

impl Sink for Consumer {
    fn put(&mut self, part: Part) -> Result<(), Stop> {
        let mut part = part;
        match part {
            Part::RtfNoteStart => {
                self.rtf_note = Some(String::new());
                return Ok(());
            }
            Part::RtfNoteEnd => {
                let content = self.rtf_note.take().unwrap_or_default();
                let trimmed = js_trim_end(&content).len();
                let bom = content
                    .rfind('\u{feff}')
                    .map_or(0, |at| at + '\u{feff}'.len_utf8());
                let end = trimmed.max(bom);
                if end == 0 {
                    return Ok(());
                }
                self.result.push_str(&content[..end]);
                part = Part::Text("]".into());
            }
            Part::CellStart => {
                if self.cell_depth == 0 {
                    self.started = false;
                    self.space = false;
                    self.quote_closers.clear();
                    self.previous_character.clear();
                } else if self.started {
                    self.space = true;
                }
                self.cell_depth += 1;
                return Ok(());
            }
            Part::CellEnd => {
                let pending = self
                    .pending_thematic_break
                    .take()
                    .map_or(0, |p| u16_len(&p));
                self.remaining = self.remaining.saturating_sub(pending);
                self.cell_depth -= 1;
                if self.cell_depth > 0 && self.started {
                    self.space = true;
                }
                return Ok(());
            }
            Part::ThematicBreak => {
                if self.mid_line && self.pending_thematic_break.is_none() {
                    self.pending_thematic_break = Some(String::new());
                }
                return Ok(());
            }
            Part::LineStart => {
                if !self.mid_line {
                    return Ok(());
                }
                part = Part::Text("\n".into());
            }
            Part::RtfNestedCellEnd => return Ok(()),
            _ => {}
        }
        let mut is_image_description = false;
        let mut is_column_gap = false;
        let mut raw = match part {
            Part::Text(text) => text,
            Part::ColumnGap(gap) => {
                is_column_gap = true;
                "\t".repeat(gap)
            }
            Part::ImageDescription(text) => {
                is_image_description = true;
                text
            }
            Part::NotebookCell {
                heading,
                source,
                outputs,
            } => return self.notebook_cell(&heading, &source, &outputs),
            Part::Fallback(text) => {
                if self.started {
                    return Ok(());
                }
                text
            }
            _ => return Ok(()),
        };
        if let Some(pending) = self.pending_thematic_break.take() {
            let next = format!("{pending}{raw}");
            let has_content = raw.chars().any(|c| c != ' ' && c != '\t');
            if !has_content && u16_len(&next) < self.remaining {
                self.pending_thematic_break = Some(next);
                return Ok(());
            }
            let starts_line = raw.trim_start_matches([' ', '\t']).starts_with('\n');
            raw = if has_content && !starts_line {
                format!("\n{next}")
            } else {
                next
            };
        }
        if (is_image_description || self.after_image_description)
            && self.ends_at_description_boundary
            && !(self.cell_depth > 0 && self.started && self.space)
        {
            let start = raw
                .trim_start_matches('\u{ad}')
                .chars()
                .next()
                .filter(|c| !is_js_space(*c));
            if let Some(start) = start
                && (is_image_description || self.quote_closers.last() != Some(&start))
                && (word_start(start) || quote_closer(start).is_some())
            {
                raw = format!(" {raw}");
            }
        }
        if self.rtf_note.as_deref() == Some("")
            && raw
                .replace('\0', "")
                .chars()
                .any(|c| !is_js_space(c) || c == '\u{feff}')
        {
            let note = self.take_raw("[Note: ");
            self.result.push_str(&note);
        }
        let mut value = self.take_raw(&raw);
        if self.cell_depth > 0 {
            value = super::text::collapse_js_space(&value);
            let trimmed = js_trim(&value).to_owned();
            if !trimmed.is_empty() {
                let separator = if self.started && (self.space || value.starts_with(' ')) {
                    " "
                } else {
                    ""
                };
                self.started = true;
                self.mid_line = true;
                self.space = value.ends_with(' ');
                value = format!("{separator}{trimmed}");
            } else {
                self.space = value.ends_with(' ') || (value.is_empty() && self.space);
                value = String::new();
            }
        } else {
            if self.result.is_empty() && !is_column_gap {
                value = js_trim_start(&value).to_owned();
            }
            if let Some(mid) = ends_mid_line(&value) {
                self.mid_line = mid;
            }
        }
        match self.rtf_note.as_mut() {
            None => self.result.push_str(&value),
            Some(note) => {
                if note.is_empty() {
                    note.push_str(value.trim_start_matches(|c| is_js_space(c) && c != '\u{feff}'));
                } else {
                    note.push_str(&value);
                }
            }
        }
        if matches!(self.extension.as_str(), ".epub" | ".odt" | ".ods" | ".odp") {
            let visible = value.trim_end_matches('\u{ad}');
            let end_units = u16_len(visible);
            if end_units > 0 {
                let mut ends_with_opening_quote = false;
                let mut units = 0;
                let closers = if is_image_description {
                    None
                } else {
                    Some(&mut self.quote_closers)
                };
                let mut local: Vec<char> = Vec::new();
                let closers = closers.unwrap_or(&mut local);
                for c in value.chars() {
                    let at = units;
                    units += c.len_utf16();
                    if !matches!(c, '„' | '“' | '”' | '‚' | '‘' | '’') {
                        continue;
                    }
                    if closers.last() == Some(&c) {
                        closers.pop();
                    } else if let Some(closer) = quote_closer(c) {
                        closers.push(closer);
                        ends_with_opening_quote = at == end_units - 1;
                    }
                }
                let preceding = if is_image_description {
                    String::new()
                } else {
                    self.previous_character.clone()
                };
                let tail = units_before(&value, end_units, 3);
                self.ends_at_description_boundary = !ends_with_opening_quote
                    && boundary_end(&self.extension, &format!("{preceding}{tail}"));
                self.after_image_description = is_image_description;
                self.previous_character = units_before(&value, end_units, 1);
            }
        }
        if self.remaining == 0 {
            return Err(Stop::Truncation("Output budget"));
        }
        Ok(())
    }
}
