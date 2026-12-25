//! Word, Excel and PowerPoint files (`OpenXmlOfficeViewer.tsx`), laid out and drawn by the
//! betteroffice engine, the native form of the packages the web draws them with.

mod crypto;
mod fonts;
mod sheets;
mod slides;
mod word;

use crate::archive::Archive;
use crate::image::swap_red_blue;
use crate::protocol::{Failure, Reply, Request};
use crate::{Answer, Document, Opened};

const MAX_ENTRIES: usize = 2048;
/// What the parts may hold once unpacked; a workbook's rows take more room than text.
const MAX_BYTES: u64 = 50 * 1024 * 1024;
const MAX_WORKBOOK_BYTES: u64 = 128 * 1024 * 1024;
/// `maxBitmapPixels` and what the engines draw at most in one page.
const MAX_PIXELS: f64 = 3840. * 2160.;
const MAX_SIDE: f64 = 16_384.;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Word,
    Sheets,
    Slides,
}

pub fn open(name: &str, bytes: Vec<u8>) -> Opened {
    let name = name.to_ascii_lowercase();
    let format = match name.rsplit('.').next() {
        Some("docx") => Some(Format::Word),
        Some("xlsx") => Some(Format::Sheets),
        Some("pptx") => Some(Format::Slides),
        _ => None,
    };
    if crypto::is_compound(&bytes) {
        let streams = crypto::streams(&bytes)?;
        // An unsupported cipher is refused before anyone is asked for a password.
        crypto::decrypt(&streams, None)?;
        let locked = Locked {
            streams,
            format,
            open: None,
        };
        let reply = Reply::Password { incorrect: false };
        return Ok((Box::new(locked), reply, Vec::new()));
    }
    unpacked(format, bytes)
}

/// `format` is what the file's name says; without one, its parts tell.
fn unpacked(format: Option<Format>, bytes: Vec<u8>) -> Opened {
    let limit = match format {
        Some(Format::Word | Format::Slides) => MAX_BYTES,
        Some(Format::Sheets) | None => MAX_WORKBOOK_BYTES,
    };
    let archive =
        Archive::package_within(bytes, MAX_ENTRIES, limit).map_err(|failure| match failure {
            Failure::ArchiveTooManyEntries => Failure::OfficeTooManyEntries,
            Failure::ArchiveExpandedTooLarge => Failure::OfficeTooLargeExpanded,
            _ => Failure::OfficeInvalid,
        })?;
    if archive.is_locked() {
        return Err(Failure::EncryptionUnsupported);
    }
    let roots = [
        (Format::Word, "word/document.xml"),
        (Format::Sheets, "xl/workbook.xml"),
        (Format::Slides, "ppt/presentation.xml"),
    ];
    let holds = |(kind, root): &(Format, &str)| {
        format.is_none_or(|format| format == *kind) && archive.has(root)
    };
    let found = roots.into_iter().find(holds);
    let (format, _) = found.ok_or(Failure::OfficeNotOpenXml)?;
    fonts::install();
    let bytes = archive.into_bytes();
    match format {
        Format::Word => word::open(&bytes),
        Format::Sheets => sheets::open(&bytes),
        Format::Slides => slides::open(&bytes),
    }
}

/// A file that waits for its password, and then answers for it.
struct Locked {
    streams: crypto::Streams,
    format: Option<Format>,
    open: Option<Box<dyn Document>>,
}

impl Document for Locked {
    fn answer(&mut self, request: Request) -> Answer {
        let Request::Unlock { password } = request else {
            let open = self.open.as_mut().ok_or(Failure::PreviewFailed)?;
            return open.answer(request);
        };
        let Some(bytes) = crypto::decrypt(&self.streams, Some(&password))? else {
            return Ok((Reply::Password { incorrect: true }, Vec::new()));
        };
        let (open, reply, bytes) = unpacked(self.format, bytes)?;
        self.open = Some(open);
        Ok((reply, bytes))
    }
}

/// How much larger than its own size a page is drawn to be `width` pixels wide.
fn scale(size: [f32; 2], width: u32) -> f32 {
    let [w, h] = size.map(|side| f64::from(side).max(1.));
    let wanted = f64::from(width) / w;
    let most = (MAX_PIXELS / (w * h)).sqrt().min(MAX_SIDE / w.max(h));
    wanted.min(most) as f32
}

/// The engines hand their drawings over as PNG files.
fn picture(png: &[u8]) -> Answer {
    let failed = |_| Failure::ImageDecodeFailed;
    let image = ::image::load_from_memory_with_format(png, ::image::ImageFormat::Png);
    let image = image.map_err(failed)?.into_rgba8();
    let (width, height) = image.dimensions();
    let mut pixels = image.into_raw();
    swap_red_blue(&mut pixels);
    let reply = Reply::Picture {
        width,
        height,
        natural: [width, height],
        delays: Vec::new(),
    };
    Ok((reply, pixels))
}

/// The schemes a document's link may open (`externalUrl`).
fn is_external(address: &str) -> bool {
    let address = address.trim().to_ascii_lowercase();
    ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| address.starts_with(scheme))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCKED: &[u8] =
        include_bytes!("../../../../apps/web/test/fixtures/file-passwords/locked.docx");

    fn unlock(document: &mut dyn Document, password: &str) -> Reply {
        let password = password.to_owned();
        let answer = document.answer(Request::Unlock { password });
        answer.expect("an answer").0
    }

    #[test]
    fn opens_a_word_file_with_its_password() {
        let (mut document, asked, _) = open("locked.docx", LOCKED.to_vec()).expect("a lock");
        assert_eq!(asked, Reply::Password { incorrect: false });
        let wrong = unlock(document.as_mut(), "wrong");
        assert_eq!(wrong, Reply::Password { incorrect: true });
        let Reply::Office { slides, pages } = unlock(document.as_mut(), "open me") else {
            panic!("no pages");
        };
        assert_eq!((slides, pages.len()), (false, 1));
        let text = document.answer(Request::PageText { index: 0 });
        let Ok((Reply::PageText(text), _)) = text else {
            panic!("no text");
        };
        let text: String = text.runs.into_iter().map(|run| run.text).collect();
        assert!(text.contains("Unlocked Word"), "{text}");
    }

    #[test]
    fn refuses_files_that_are_something_else() {
        let failure = |name: &str, bytes: &[u8]| open(name, bytes.to_vec()).err();
        assert_eq!(failure("a.docx", b"plain"), Some(Failure::OfficeInvalid));
        let cut = &LOCKED[..LOCKED.len() / 2];
        assert!(failure("a.docx", cut).is_some());
    }
}
