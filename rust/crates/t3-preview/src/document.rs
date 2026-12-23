//! Text documents (`DocumentPages.tsx`): their pages as simple HTML, and the pictures in them.

use crate::archive::Archive;
use crate::image;
use crate::protocol::{DocumentPage, Failure, Reply, Request};
use crate::{Answer, Document, Opened, odf, rtf};

/// Where a page's HTML is cut, so that only the pieces on screen are laid out.
const PIECE: usize = 6 * 1024;
/// `imageData`: the largest picture shown.
const MAX_PICTURE: usize = 4 * 1024 * 1024;

pub struct Pages {
    pub archive: Option<Archive>,
    /// The pictures' paths in the archive, as `<img src="picture:0">` counts them.
    pub pictures: Vec<String>,
}

pub fn open(name: &str, bytes: Vec<u8>) -> Opened {
    let name = name.to_ascii_lowercase();
    if name.ends_with(".rtf") {
        let pages = rtf::pages(&bytes)?;
        let shown = Pages {
            archive: None,
            pictures: Vec::new(),
        };
        let reply = Reply::Document {
            slides: false,
            pages,
        };
        return Ok((Box::new(shown), reply, Vec::new()));
    }
    let archive = Archive::package(bytes, 2048)?;
    if archive.is_locked() {
        return Err(Failure::EncryptionUnsupported);
    }
    odf::open(&name, archive)
}

impl Document for Pages {
    fn answer(&mut self, request: Request) -> Answer {
        let Request::Image { index } = request else {
            return Err(Failure::PreviewFailed);
        };
        let failed = || Failure::ImageDecodeFailed;
        let path = self.pictures.get(index).ok_or_else(failed)?;
        let archive = self.archive.as_ref().ok_or_else(failed)?;
        let bytes = archive.file(path).ok_or_else(failed)??;
        if bytes.len() > MAX_PICTURE {
            return Err(failed());
        }
        let (_, reply, pixels) = image::open(path, bytes, &[])?;
        Ok((reply, pixels))
    }
}

/// The formats a document's picture may have.
pub fn is_picture(path: &str) -> bool {
    let extension = path.rsplit('.').next().unwrap_or_default();
    ["png", "jpg", "jpeg", "gif", "webp"]
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

pub fn escape(text: &str, out: &mut String) {
    for char in text.chars() {
        match char {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            char => out.push(char),
        }
    }
}

/// A page from its blocks, which are put together again up to a readable size.
pub fn page(title: Option<String>, blocks: Vec<String>) -> DocumentPage {
    let mut pieces: Vec<String> = Vec::new();
    for block in blocks {
        match pieces.last_mut() {
            Some(piece) if piece.len() + block.len() <= PIECE => piece.push_str(&block),
            _ => pieces.push(block),
        }
    }
    DocumentPage { title, pieces }
}
