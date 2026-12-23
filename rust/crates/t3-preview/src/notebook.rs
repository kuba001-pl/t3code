//! Saved Jupyter notebooks (`openNotebook`): their cells and saved outputs.

use serde_json::Value;

use crate::protocol::{CellKind, Failure, Notebook, NotebookCell, NotebookOutput, Reply, Request};
use crate::{Answer, Document, Opened};

const MAX_CELLS: usize = 500;
const MAX_OUTPUTS: usize = 100;
/// A cell's text and an image output, in characters.
const MAX_TEXT: usize = 256_000;
const MAX_IMAGE: usize = 4 * 1024 * 1024;

struct Read;

impl Document for Read {
    fn answer(&mut self, _: Request) -> Answer {
        Err(Failure::PreviewFailed)
    }
}

pub fn open(bytes: &[u8]) -> Opened {
    Ok((Box::new(Read), Reply::Notebook(read(bytes)?), Vec::new()))
}

fn read(bytes: &[u8]) -> Result<Notebook, Failure> {
    let notebook: Value = serde_json::from_slice(bytes).map_err(|_| Failure::ParseFailed)?;
    let cells = notebook["cells"]
        .as_array()
        .filter(|cells| notebook["nbformat"] == 4 && cells.len() <= MAX_CELLS)
        .ok_or(Failure::NotebookUnsupported)?;
    Ok(Notebook {
        language: language(&notebook["metadata"]),
        cells: cells.iter().map(cell).collect::<Result<_, _>>()?,
    })
}

fn language(metadata: &Value) -> String {
    let kernel = &metadata["kernelspec"];
    let named = [&metadata["language_info"]["name"], &kernel["language"]]
        .into_iter()
        .filter_map(Value::as_str)
        .find(|name| !name.is_empty());
    let kernel = kernel["name"].as_str().unwrap_or_default().to_lowercase();
    let named = named.unwrap_or(match kernel.as_str() {
        "python3" => "python",
        name if name == "julia" || name.starts_with("julia-") => "julia",
        _ => "",
    });
    let language: String = named
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '#' | '-'))
        .take(40)
        .collect();
    if language.is_empty() {
        "text".into()
    } else {
        language
    }
}

/// `notebookText`: a string, or the strings of a list joined.
fn text(value: &Value, limit: usize) -> Result<String, Failure> {
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    };
    if text.len() > limit && text.encode_utf16().count() > limit {
        return Err(Failure::NotebookCellTooLarge);
    }
    Ok(text)
}

fn cell(cell: &Value) -> Result<NotebookCell, Failure> {
    let mut outputs = Vec::new();
    let mut groups = 0;
    let mut stream: Option<(&str, String)> = None;
    for output in cell["outputs"].as_array().into_iter().flatten() {
        let next = stream_name(output);
        if let Some((name, text)) = stream.take_if(|(name, _)| next != Some(*name)) {
            let _ = name;
            outputs.push(NotebookOutput::Text(printed(&text)));
            groups += 1;
        }
        if let Some(name) = next {
            let more = text(&output["text"], MAX_TEXT)?;
            stream
                .get_or_insert_with(|| (name, String::new()))
                .1
                .push_str(&more);
        } else {
            outputs.push(shown(output)?);
            groups += 1;
        }
    }
    if let Some((_, text)) = stream {
        outputs.push(NotebookOutput::Text(printed(&text)));
        groups += 1;
    }
    if groups > MAX_OUTPUTS {
        return Err(Failure::NotebookTooManyOutputs);
    }
    outputs.retain(|output| match output {
        NotebookOutput::Text(text) | NotebookOutput::Html(text) | NotebookOutput::Image(text) => {
            !text.trim().is_empty()
        }
    });
    Ok(NotebookCell {
        kind: match cell["cell_type"].as_str() {
            Some("markdown") => CellKind::Markdown,
            Some("code") => CellKind::Code,
            _ => CellKind::Raw,
        },
        source: text(&cell["source"], MAX_TEXT)?,
        outputs,
    })
}

fn stream_name(output: &Value) -> Option<&str> {
    let named = output["output_type"] == "stream" && output.get("data").is_none();
    let text = output["text"].is_string() || output["text"].is_array();
    output["name"]
        .as_str()
        .filter(|name| named && text && matches!(*name, "stdout" | "stderr"))
}

fn shown(output: &Value) -> Result<NotebookOutput, Failure> {
    let data = &output["data"];
    for mime in ["image/png", "image/jpeg", "image/gif", "image/webp"] {
        if data[mime].as_str().is_some_and(|image| !image.is_empty()) || data[mime].is_array() {
            let mut image = text(&data[mime], MAX_IMAGE)?;
            image.retain(|c| !c.is_ascii_whitespace());
            return Ok(NotebookOutput::Image(image));
        }
    }
    let html = text(&data["text/html"], MAX_TEXT)?;
    if !html.trim().is_empty() {
        return Ok(NotebookOutput::Html(html));
    }
    let plain = text(&data["text/plain"], MAX_TEXT)?;
    let raw = if !output["text"].is_null() {
        text(&output["text"], MAX_TEXT)?
    } else if !printed(&plain).trim().is_empty() {
        plain
    } else if !data["text/markdown"].is_null() {
        text(&data["text/markdown"], MAX_TEXT)?
    } else {
        traceback(&output["traceback"])?
    };
    let raw = printed(&raw);
    if !raw.trim().is_empty() || output["output_type"] != "error" {
        return Ok(NotebookOutput::Text(raw));
    }
    let summary: Vec<String> = [&output["ename"], &output["evalue"]]
        .into_iter()
        .filter_map(Value::as_str)
        .map(printed)
        .filter(|part| !part.trim().is_empty())
        .collect();
    Ok(NotebookOutput::Text(summary.join(": ")))
}

/// IPython's frames may leave out their last newline.
fn traceback(frames: &Value) -> Result<String, Failure> {
    let mut text = String::new();
    for frame in frames
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(frame);
    }
    if text.len() > MAX_TEXT * 4 {
        return Err(Failure::NotebookCellTooLarge);
    }
    Ok(text)
}

/// What a terminal would leave of saved output (`notebookStreamText`): no colours or titles, and
/// of a line drawn again and again (a progress bar) only its last state.
fn printed(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut line, mut column): (Vec<char>, usize) = (Vec::new(), 0);
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\n' => {
                out.extend(line.drain(..));
                out.push('\n');
                column = 0;
            }
            '\r' => column = 0,
            '\u{8}' => column = column.saturating_sub(1),
            '\u{1b}' if chars.peek() == Some(&'[') => {
                chars.next();
                control(&mut chars, &mut line, &mut column);
            }
            '\u{9b}' => control(&mut chars, &mut line, &mut column),
            '\u{1b}' if matches!(chars.peek(), Some(']' | 'P' | '_' | '^' | 'X')) => {
                chars.next();
                string(&mut chars);
            }
            '\u{9d}' => string(&mut chars),
            '\u{1b}' => {
                while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
                chars.next();
            }
            c if c.is_control() && c != '\t' => {}
            c => {
                if column < line.len() {
                    line[column] = c;
                } else {
                    line.push(c);
                }
                column = (column + 1).min(line.len());
            }
        }
    }
    out.extend(line);
    out
}

type Chars<'a> = std::iter::Peekable<std::str::Chars<'a>>;

/// A cursor or colour command; the ones that edit their own line are followed.
fn control(chars: &mut Chars<'_>, line: &mut Vec<char>, column: &mut usize) {
    let mut parameters = String::new();
    let command = loop {
        match chars.next() {
            Some(c @ '0'..='?') => parameters.push(c),
            Some(' '..='/') => {}
            Some(c) => break c,
            None => return,
        }
    };
    let count = parameters.parse::<usize>().ok();
    match command {
        'C' => *column = (*column + count.unwrap_or(1).max(1)).min(line.len()),
        'D' => *column = column.saturating_sub(count.unwrap_or(1).max(1)),
        'G' => *column = count.unwrap_or(1).saturating_sub(1).min(line.len()),
        'K' if count.unwrap_or(0) == 0 => line.truncate(*column),
        'K' if count == Some(2) => {
            line.fill(' ');
        }
        'K' => line.iter_mut().take(*column).for_each(|cell| *cell = ' '),
        _ => {}
    }
}

/// A title or other string command, up to its end.
fn string(chars: &mut Chars<'_>) {
    while let Some(c) = chars.next() {
        match c {
            '\u{7}' | '\u{9c}' => return,
            '\u{1b}' => {
                chars.next_if_eq(&'\\');
                return;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_a_terminal_would_show() {
        assert_eq!(printed("10%\r55%\r100% done\nnext"), "100% done\nnext");
        assert_eq!(
            printed("\u{1b}[31mred\u{1b}[0m\u{1b}]0;title\u{7}!"),
            "red!"
        );
        assert_eq!(printed("abcdef\r\u{1b}[Kxy"), "xy");
        assert_eq!(printed("ab\u{8}c\r\nd"), "ac\nd");
    }

    #[test]
    fn reads_outputs_as_jupyter_shows_them() {
        let notebook = read(
            br#"{"nbformat":4,"metadata":{"kernelspec":{"name":"python3"}},"cells":[
              {"cell_type":"code","source":["a\n","b"],"outputs":[
                {"output_type":"stream","name":"stdout","text":"1\n"},
                {"output_type":"stream","name":"stdout","text":["2\n"]},
                {"output_type":"stream","name":"stderr","text":"bad"},
                {"output_type":"execute_result","data":{"text/plain":["42"]}},
                {"output_type":"error","ename":"E","evalue":"v","traceback":[]},
                {"output_type":"display_data","data":{"image/png":"iVBO\nRw=="}}]},
              {"cell_type":"markdown","source":"Hi"}]}"#,
        )
        .expect("a notebook");
        assert_eq!(notebook.language, "python");
        let text = |text: &str| NotebookOutput::Text(text.into());
        assert_eq!(
            notebook.cells[0].outputs,
            [
                text("1\n2\n"),
                text("bad"),
                text("42"),
                text("E: v"),
                NotebookOutput::Image("iVBORw==".into())
            ]
        );
        assert_eq!(notebook.cells[1].kind, CellKind::Markdown);
        assert_eq!(read(b"[1]"), Err(Failure::NotebookUnsupported));
    }
}
