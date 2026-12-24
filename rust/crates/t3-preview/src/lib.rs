//! Decoders for the files the Files panel and attachments preview, run in a child process.
//!
//! A previewed file can be hostile, and a decoder that overflows its stack, runs out of memory or
//! never ends would take the app with it. So the app starts itself again as a worker (`run`) for
//! each open document, sends it the bytes and reads pixels, rows and text back; a worker that
//! crashes, hangs or grows past its memory limit costs one preview.

mod archive;
mod binary;
mod document;
mod epub;
pub mod find;
mod font;
mod image;
mod mermaid;
mod notebook;
mod odf;
mod odf_crypto;
mod office;
mod pdf;
pub mod protocol;
mod rtf;
pub mod sound;
mod sqlite;
mod sqlite_schema;
mod svg;
mod xml;
mod zip_crypto;

use std::io::{self, BufReader, BufWriter, Write};
use std::process::ExitCode;

use protocol::{Failure, Kind, Reply, Request, read_frame, write_frame};

/// What one worker may allocate. A page or picture at the largest size shown needs well under
/// half of it.
const MEMORY_LIMIT: u64 = 1536 * 1024 * 1024;
/// Deeply nested documents recurse; the default 8 MB would end some valid ones.
const STACK_SIZE: usize = 256 * 1024 * 1024;

/// An answer and the bytes that go with it.
pub(crate) type Answer = Result<(Reply, Vec<u8>), Failure>;

/// An open document.
pub(crate) trait Document {
    fn answer(&mut self, request: Request) -> Answer;
}

/// The worker: one document's requests from standard input, answered on standard output, until
/// the app closes them. `fonts` are the app's own fonts, for the text of diagrams and SVG files.
pub fn run(fonts: &'static [&'static [u8]]) -> ExitCode {
    limit_memory();
    let worker = std::thread::Builder::new()
        .stack_size(STACK_SIZE)
        .spawn(move || serve(fonts));
    match worker.map(std::thread::JoinHandle::join) {
        Ok(Ok(Ok(()))) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

#[cfg(unix)]
fn limit_memory() {
    use rustix::process::{Resource, Rlimit, setrlimit};
    let limit = Rlimit {
        current: Some(MEMORY_LIMIT),
        maximum: Some(MEMORY_LIMIT),
    };
    // Without the limit the worker still runs; the machine's own memory then ends it.
    let _ = setrlimit(Resource::Data, limit);
    let none = Rlimit {
        current: Some(0),
        maximum: Some(0),
    };
    let _ = setrlimit(Resource::Core, none);
}

#[cfg(not(unix))]
fn limit_memory() {}

fn serve(fonts: &'static [&'static [u8]]) -> io::Result<()> {
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = BufWriter::new(io::stdout().lock());
    let mut document: Option<Box<dyn Document>> = None;
    while let Some((request, bytes)) = read_frame::<Request>(&mut input)? {
        let answer = match request {
            Request::Open { kind, name } => match open(kind, &name, bytes, fonts) {
                Ok((opened, reply, bytes)) => {
                    document = Some(opened);
                    Ok((reply, bytes))
                }
                Err(failure) => Err(failure),
            },
            request => match &mut document {
                Some(document) => document.answer(request),
                None => Err(Failure::PreviewFailed),
            },
        };
        let (reply, bytes) =
            answer.unwrap_or_else(|failure| (Reply::Error { failure }, Vec::new()));
        write_frame(&mut output, &reply, &bytes)?;
        output.flush()?;
    }
    Ok(())
}

type Opened = Result<(Box<dyn Document>, Reply, Vec<u8>), Failure>;

fn open(kind: Kind, name: &str, bytes: Vec<u8>, fonts: &'static [&'static [u8]]) -> Opened {
    match kind {
        Kind::Image => image::open(name, bytes, fonts),
        Kind::Mermaid => mermaid::open(&bytes, fonts),
        Kind::Pdf => Ok(pdf::open(bytes)),
        Kind::Font => font::open(&bytes),
        Kind::Notebook => notebook::open(&bytes),
        Kind::Archive => archive::open(name, bytes),
        Kind::Document => document::open(name, bytes),
        Kind::Epub => epub::open(bytes, fonts),
        Kind::Office => office::open(name, bytes),
        Kind::Sound => sound::open(name, bytes),
        Kind::Sqlite => sqlite::open(bytes),
    }
}
#[cfg(test)]
mod fx;
