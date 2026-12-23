//! SVG files and drawn diagrams, painted at the size they are shown at.

use std::sync::Arc;

use resvg::tiny_skia::{Pixmap, Transform};
use resvg::usvg::{Options, Tree, fontdb};

use crate::image::{fitted, swap_red_blue};
use crate::protocol::{Failure, Reply, Request};
use crate::{Answer, Document, Opened};

struct Drawing {
    tree: Tree,
}

/// The app's fonts, and the system's when a file asks for others.
pub fn fonts(own: &[&[u8]], system: bool) -> Arc<fontdb::Database> {
    let mut database = fontdb::Database::new();
    if system {
        database.load_system_fonts();
    }
    for face in own {
        database.load_font_data(face.to_vec());
    }
    // `fontdb` starts with Windows' names for the generic families.
    database.set_sans_serif_family("Inter");
    let mono = [
        "Liberation Mono",
        "DejaVu Sans Mono",
        "Noto Sans Mono",
        "Menlo",
        "Consolas",
    ];
    let has = |name: &str| {
        let mut families = database.faces().flat_map(|face| &face.families);
        families.any(|(family, _)| family == name)
    };
    if let Some(name) = mono.into_iter().find(|name| has(name)) {
        database.set_monospace_family(name);
    }
    Arc::new(database)
}

pub fn parse(bytes: &[u8], fonts: Arc<fontdb::Database>) -> Result<Tree, Failure> {
    let mut options = Options {
        fontdb: fonts,
        font_family: "Inter".into(),
        ..Options::default()
    };
    // The file may not read others from this disk.
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    Tree::from_data(bytes, &options).map_err(|_| Failure::ImageDecodeFailed)
}

pub fn open(bytes: &[u8], own: &'static [&'static [u8]]) -> Opened {
    let has_text = bytes.windows(5).any(|part| part == b"<text");
    let tree = parse(bytes, fonts(own, has_text))?;
    let size = tree.size();
    let reply = Reply::Drawing {
        width: size.width(),
        height: size.height(),
    };
    Ok((Box::new(Drawing { tree }), reply, Vec::new()))
}

impl Document for Drawing {
    fn answer(&mut self, request: Request) -> Answer {
        match request {
            Request::Draw { width } => paint(&self.tree, width),
            _ => Err(Failure::PreviewFailed),
        }
    }
}

/// The drawing `width` pixels wide, or as wide as a texture allows.
/// Gives the clear pixels around a shape its colour: they are black otherwise, and a picture
/// that is drawn between device pixels would mix that into every edge.
fn bleed(pixels: &mut [u8], width: usize) {
    let stride = width * 4;
    let source = pixels.to_vec();
    for at in (0..source.len())
        .step_by(4)
        .filter(|at| source[at + 3] == 0)
    {
        let column = at % stride;
        let beside = [
            (column > 0).then(|| at - 4),
            (column + 4 < stride).then_some(at + 4),
            at.checked_sub(stride),
            Some(at + stride).filter(|below| *below < source.len()),
        ];
        let filled = beside.into_iter().flatten().find(|at| source[at + 3] != 0);
        if let Some(from) = filled {
            pixels[at..at + 3].copy_from_slice(&source[from..from + 3]);
        }
    }
}

pub fn paint(tree: &Tree, width: u32) -> Answer {
    let size = tree.size();
    let height = (f64::from(size.height()) * f64::from(width) / f64::from(size.width()))
        .ceil()
        .clamp(1., f64::from(u32::MAX));
    let (width, height) = fitted(width.max(1), height as u32);
    let scale = (width as f32 / size.width()).min(height as f32 / size.height());
    let mut pixmap = Pixmap::new(width, height).ok_or(Failure::ImageDecodeFailed)?;
    resvg::render(
        tree,
        Transform::from_scale(scale, scale),
        &mut pixmap.as_mut(),
    );
    let mut pixels = Vec::with_capacity(pixmap.data().len());
    for pixel in pixmap.pixels() {
        let color = pixel.demultiply();
        pixels.extend([color.red(), color.green(), color.blue(), color.alpha()]);
    }
    swap_red_blue(&mut pixels);
    bleed(&mut pixels, width as usize);
    let reply = Reply::Picture {
        width,
        height,
        natural: [size.width().ceil() as u32, size.height().ceil() as u32],
        delays: Vec::new(),
    };
    Ok((reply, pixels))
}
