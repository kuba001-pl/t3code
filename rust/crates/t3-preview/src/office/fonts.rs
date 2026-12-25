//! The faces office files are drawn with (`office/fonts.ts`): the engine's own substitutes for
//! Office's fonts. Its Chinese, Japanese and Korean faces take 26 MB, so those scripts use the
//! machine's.

use std::sync::{Arc, OnceLock};

use betteroffice_fonts::{
    BundledFontOptions, BundledFonts, FontError, FontFaceHandle, FontProvider, FontSource,
    LastResortOffice, set_default_font_source,
};
use resvg::usvg::fontdb::{Database, Family, Query, Style, Weight};
use skrifa::MetadataProvider;
use skrifa::raw::TableProvider;

use crate::binary::{be16, be32};

struct Fonts {
    bundled: Arc<dyn FontProvider>,
}

/// Makes these the fonts of every file the worker opens.
pub fn install() {
    if let Some(source) = source() {
        // Only a second document in the same process finds them installed already.
        let _ = set_default_font_source(source);
    }
}

pub fn source() -> Option<FontSource> {
    let bundled = BundledFonts::new(BundledFontOptions::default()).ok()?;
    let bundled = FontSource::Provider(Arc::new(bundled)).provider().ok()??;
    Some(FontSource::Provider(Arc::new(Fonts { bundled })))
}

impl FontProvider for Fonts {
    fn resolve_family(&self, family: &str, bold: bool, italic: bool) -> Option<FontFaceHandle> {
        self.bundled.resolve_family(family, bold, italic)
    }

    fn resolve_script_fallback(
        &self,
        script: &str,
        bold: bool,
        italic: bool,
    ) -> Option<FontFaceHandle> {
        if script.starts_with("cjk") {
            return system_face(script, bold);
        }
        self.bundled.resolve_script_fallback(script, bold, italic)
    }

    fn resolve_family_script_fallback(
        &self,
        family: &str,
        script: &str,
        bold: bool,
        italic: bool,
    ) -> Option<FontFaceHandle> {
        if script.starts_with("cjk") {
            return system_face(script, bold);
        }
        self.bundled
            .resolve_family_script_fallback(family, script, bold, italic)
    }

    fn resolve_glyph_fallback(
        &self,
        family: &str,
        bold: bool,
        italic: bool,
        office: LastResortOffice,
    ) -> Option<FontFaceHandle> {
        self.bundled
            .resolve_glyph_fallback(family, bold, italic, office)
    }

    fn resolve_last_resort(
        &self,
        family: &str,
        bold: bool,
        italic: bool,
        office: LastResortOffice,
    ) -> FontFaceHandle {
        self.bundled
            .resolve_last_resort(family, bold, italic, office)
    }
}

/// The machine's fonts, looked up when a document first needs one of them.
fn system() -> &'static Database {
    static SYSTEM: OnceLock<Database> = OnceLock::new();
    SYSTEM.get_or_init(|| {
        let mut fonts = Database::new();
        fonts.load_system_fonts();
        fonts
    })
}

fn system_face(script: &str, bold: bool) -> Option<FontFaceHandle> {
    let families: &[&str] = match script {
        "cjk-jp" => &[
            "Noto Sans CJK JP",
            "Noto Sans JP",
            "Source Han Sans JP",
            "Hiragino Sans",
            "Yu Gothic",
            "MS Gothic",
            "IPAGothic",
        ],
        "cjk-kr" => &[
            "Noto Sans CJK KR",
            "Noto Sans KR",
            "Source Han Sans KR",
            "Apple SD Gothic Neo",
            "Malgun Gothic",
            "NanumGothic",
        ],
        "cjk-tc" => &[
            "Noto Sans CJK TC",
            "Noto Sans TC",
            "Source Han Sans TC",
            "PingFang TC",
            "Microsoft JhengHei",
            "AR PL UMing TW",
        ],
        _ => &[
            "Noto Sans CJK SC",
            "Noto Sans SC",
            "Source Han Sans SC",
            "PingFang SC",
            "Microsoft YaHei",
            "WenQuanYi Micro Hei",
            "WenQuanYi Zen Hei",
            "SimSun",
        ],
    };
    let families: Vec<Family> = families.iter().map(|name| Family::Name(name)).collect();
    let fonts = system();
    let face = fonts.query(&Query {
        families: &families,
        weight: if bold { Weight::BOLD } else { Weight::NORMAL },
        ..Query::default()
    })?;
    let info = fonts.face(face)?;
    let name = info.families.first()?.0.clone();
    let is_bold = info.weight >= Weight::SEMIBOLD;
    Some(FontFaceHandle::new(name, is_bold, false, move || {
        let unreadable = || FontError::InvalidFontData("not a readable font collection".into());
        fonts
            .with_face_data(face, single)
            .flatten()
            .ok_or_else(unreadable)
    }))
}

/// The machine's fonts that between them have these characters, upright and plain ones first.
pub fn covering(characters: &[char]) -> Vec<Vec<u8>> {
    const MOST: usize = 8;
    let mut missing = characters.to_vec();
    let mut found = Vec::new();
    let fonts = system();
    let mut faces: Vec<_> = fonts.faces().filter(|face| !face.monospaced).collect();
    faces.sort_by_key(|face| {
        let sans = (face.families.first()).is_some_and(|(name, _)| name.contains("Sans"));
        let weight = face.weight.0.abs_diff(Weight::NORMAL.0);
        (face.style != Style::Normal, weight, !sans)
    });
    for face in faces {
        if missing.is_empty() || found.len() == MOST {
            break;
        }
        let bytes = fonts.with_face_data(face.id, |bytes, index| {
            let font = skrifa::FontRef::from_index(bytes, index).ok()?;
            // A colour font has pictures and no outlines to draw.
            if font.glyf().is_err() && font.cff().is_err() && font.cff2().is_err() {
                return None;
            }
            let map = font.charmap();
            let before = missing.len();
            missing.retain(|c| map.map(*c).is_none_or(|glyph| glyph.to_u32() == 0));
            (missing.len() < before).then(|| single(bytes, index))?
        });
        found.extend(bytes.flatten());
    }
    found
}

/// One font of a collection as a file of its own; the engine reads only a file's first font.
fn single(bytes: &[u8], index: u32) -> Option<Vec<u8>> {
    if !bytes.starts_with(b"ttcf") {
        return Some(bytes.to_vec());
    }
    let start = be32(bytes, 12 + index as usize * 4)? as usize;
    let count = usize::from(be16(bytes, start + 4)?);
    let mut font = bytes.get(start..start + 12 + count * 16)?.to_vec();
    for table in 0..count {
        let record = start + 12 + table * 16;
        let (from, length) = (be32(bytes, record + 8)?, be32(bytes, record + 12)?);
        let content = bytes.get(from as usize..)?.get(..length as usize)?;
        let at = 12 + table * 16 + 8;
        let place = u32::try_from(font.len()).ok()?.to_be_bytes();
        font.get_mut(at..at + 4)?.copy_from_slice(&place);
        font.extend(content);
        font.resize(font.len().next_multiple_of(4), 0);
    }
    Some(font)
}
