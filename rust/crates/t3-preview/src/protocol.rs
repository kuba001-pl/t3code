//! What the app and a preview worker say to each other: a JSON message and the bytes that go
//! with it, each with its length in front.

use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Image,
    Mermaid,
    Pdf,
    Font,
    Notebook,
    Archive,
    Sound,
    Sqlite,
    /// OpenDocument files and rich text.
    Document,
    Epub,
    /// Word, Excel and PowerPoint files.
    Office,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Request {
    /// The file, whose bytes follow.
    Open {
        kind: Kind,
        name: String,
    },
    Unlock {
        password: String,
    },
    /// An SVG file drawn at this width, in device pixels.
    Draw {
        width: u32,
    },
    /// A diagram for a column of this width (none when 0), with the values of its CSS variables.
    Diagram {
        source: String,
        width: f32,
        scale: f32,
        colors: Vec<(String, String)>,
    },
    /// A page at this width, in device pixels.
    Page {
        index: usize,
        width: u32,
    },
    PageText {
        index: usize,
    },
    /// Where a bookmark of a document is.
    Bookmark {
        name: String,
    },
    /// The pages that hold the text.
    Find {
        query: String,
    },
    /// The font's sample at this width and scale, in this colour (`rrggbb`).
    Sample {
        width: f32,
        scale: f32,
        color: String,
    },
    Entry {
        path: String,
    },
    Rows {
        table: String,
        page: u64,
    },
    /// A document's or a book's picture.
    Image {
        index: usize,
    },
    /// A book's chapter.
    Chapter {
        index: usize,
    },
    /// Shows a workbook's sheet.
    Sheet {
        index: u32,
    },
    /// The cells of a sheet from this scroll position on, in its own pixels, drawn at `scale`.
    /// Frozen panes stay in the top left corner.
    Frame {
        sheet: u32,
        at: [f32; 2],
        size: [f32; 2],
        scale: f32,
    },
    /// Where a cell starts, and the one after it, as scroll positions.
    Cell {
        sheet: u32,
        row: u32,
        column: u32,
    },
    /// Makes a row or column larger, in the preview only.
    Resize {
        sheet: u32,
        track: Track,
        index: u32,
        by: f32,
    },
    /// Cells as tab-separated text.
    Copy {
        sheet: u32,
        cells: Cells,
    },
    /// The sound's next piece, from this second when given.
    Samples {
        from: Option<f64>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Reply {
    Error {
        failure: Failure,
    },
    Password {
        incorrect: bool,
    },
    /// Straight BGRA pixels, one frame after another.
    Picture {
        width: u32,
        height: u32,
        /// The file's own size, larger than the pixels of a very large picture.
        natural: [u32; 2],
        /// Each frame's time in milliseconds; empty for a still picture.
        delays: Vec<u32>,
    },
    /// A drawing with its natural size, drawn on request.
    Drawing {
        width: f32,
        height: f32,
    },
    Pdf {
        /// The first page's width in points.
        width: f32,
        /// Every page's height over its width.
        ratios: Vec<f32>,
    },
    PageText(PageText),
    Found {
        pages: Vec<usize>,
    },
    Notebook(Notebook),
    Archive {
        entries: Vec<ArchiveEntry>,
    },
    Bytes,
    Sqlite {
        tables: Vec<Table>,
    },
    Rows {
        columns: Vec<String>,
        rows: Vec<Vec<String>>,
    },
    Document {
        slides: bool,
        pages: Vec<DocumentPage>,
    },
    Sheets {
        sheets: Vec<Sheet>,
    },
    /// A Word file's pages or a PowerPoint file's slides, drawn on request.
    Office {
        slides: bool,
        pages: Vec<OfficePage>,
    },
    /// The page a bookmark is on and how far down it, in the page's own pixels.
    Place {
        place: Option<(usize, f32)>,
    },
    Workbook {
        tabs: Vec<SheetTab>,
        grid: Grid,
    },
    Grid(Grid),
    /// Straight BGRA pixels of a sheet's cells.
    Frame(SheetFrame),
    Cell {
        start: [f32; 2],
        next: [f32; 2],
    },
    Book(Book),
    Chapter(Chapter),
    /// A sound that can be played, in seconds.
    Sound {
        duration: f64,
        rate: u32,
        channels: u16,
    },
    /// Interleaved 16-bit samples, little endian, from this second.
    Samples {
        at: f64,
        last: bool,
    },
    Ready,
}

/// A page as simple HTML, cut between its blocks. `<img src="picture:0">` names a picture to
/// ask for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentPage {
    pub title: Option<String>,
    pub pieces: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OfficePage {
    pub size: [f32; 2],
    /// A slide left out of the show.
    pub hidden: bool,
    /// What a slide's speaker reads.
    pub notes: Option<String>,
}

/// A sheet of a workbook that is not hidden.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SheetTab {
    pub index: u32,
    pub name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Track {
    Row,
    Column,
}

/// A block of cells, counted from 0, with its last row and column.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cells {
    pub top: u32,
    pub left: u32,
    pub bottom: u32,
    pub right: u32,
}

impl Cells {
    /// A cell or range by its letters and numbers, such as `B2` or `$A$1:F20`.
    pub fn parse(name: &str) -> Option<Self> {
        let cell = |name: &str| {
            let name = name.strip_prefix('$').unwrap_or(name);
            let letters = name.find(|c: char| !c.is_ascii_alphabetic())?;
            let (letters, row) = name.split_at(letters);
            let row = row.strip_prefix('$').unwrap_or(row);
            if !(1..=3).contains(&letters.len()) || !row.starts_with(|c: char| c.is_ascii_digit()) {
                return None;
            }
            let digit = |c: u8| u32::from(c.to_ascii_uppercase() - b'A') + 1;
            let column = letters.bytes().fold(0, |sum, c| sum * 26 + digit(c));
            let row = row.parse::<u32>().ok()?;
            ((1..=16_384).contains(&column) && (1..=1_048_576).contains(&row))
                .then(|| (row - 1, column - 1))
        };
        let (first, last) = name.split_once(':').unwrap_or((name, name));
        let ((a, b), (c, d)) = (cell(first)?, cell(last)?);
        Some(Self {
            top: a.min(c),
            left: b.min(d),
            bottom: a.max(c),
            right: b.max(d),
        })
    }
}

/// What a sheet's grid needs before its first frame, in the sheet's own pixels.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Grid {
    pub sheet: u32,
    pub name: String,
    /// How far its cells and charts reach.
    pub content: [f32; 2],
    /// Rows and columns that stay in place.
    pub frozen: [u32; 2],
    /// Where it was scrolled to when saved.
    pub start: [f32; 2],
    pub used: Option<Cells>,
    pub merges: Vec<Cells>,
    /// Runs of hidden rows and columns, with their last one.
    pub hidden_rows: Vec<(u32, u32)>,
    pub hidden_columns: Vec<(u32, u32)>,
}

/// Which rows or columns a frame shows, and where each starts and the last one ends.
pub type Tracks = (Vec<u32>, Vec<f32>);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SheetFrame {
    pub width: u32,
    pub height: u32,
    pub columns: Tracks,
    pub rows: Tracks,
    /// The frozen panes' size.
    pub panes: [f32; 2],
    /// The furthest a frame may reach.
    pub end: Option<[f32; 2]>,
    pub links: Vec<CellLink>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellLink {
    pub cells: Cells,
    pub url: Option<String>,
    /// A place in the workbook: its sheet, row and column.
    pub place: Option<(u32, u32, u32)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    /// The chapter a reader begins with.
    pub first: usize,
    /// Its pages turn from right to left.
    pub rtl: bool,
    /// Each chapter's title in the contents, and whether it is part of the reading order.
    pub chapters: Vec<(Option<String>, bool)>,
    pub contents: Vec<BookPlace>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookPlace {
    pub index: usize,
    pub anchor: Option<String>,
    pub title: String,
}

/// A chapter as simple HTML, like a `DocumentPage`. Links to `chapter:2#name` stay in the book.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chapter {
    pub title: Option<String>,
    pub pieces: Vec<String>,
    /// The piece each name in the chapter is in.
    pub anchors: Vec<(String, usize)>,
    /// The book sets this chapter with style sheets of its own.
    pub styled: bool,
    /// The chapter is this picture and nothing else.
    pub picture: Option<usize>,
    /// That picture is drawn inside a page rather than being the page itself.
    pub cover: bool,
}

/// A sheet's cells as they read.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sheet {
    pub name: Option<String>,
    pub rows: Vec<Vec<String>>,
    pub columns: usize,
    pub truncated: bool,
    /// The rows' and columns' own places, from 0, where hidden ones are left out.
    pub row_numbers: Option<Vec<u64>>,
    pub column_numbers: Option<Vec<u64>>,
}

/// A page's text and links. Boxes are `x, y, width, height` as fractions of the page.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PageText {
    pub runs: Vec<TextRun>,
    pub links: Vec<Link>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TextRun {
    pub text: String,
    /// The run's box, and how far each character reaches as a fraction of the run's width.
    pub bounds: [f32; 4],
    pub edges: Vec<f32>,
    /// It reads from the box's right side.
    pub rtl: bool,
    /// The run ends its line.
    pub ends_line: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub bounds: [f32; 4],
    pub target: LinkTarget,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum LinkTarget {
    Url(String),
    Page(usize),
    Bookmark(String),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Notebook {
    pub language: String,
    pub cells: Vec<NotebookCell>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellKind {
    Markdown,
    Code,
    Raw,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct NotebookCell {
    pub kind: CellKind,
    pub source: String,
    pub outputs: Vec<NotebookOutput>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum NotebookOutput {
    Text(String),
    /// An HTML output, with the plain text saved beside it.
    Html(String),
    /// An encoded picture in base64.
    Image(String),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchiveEntry {
    pub path: String,
    pub size: u64,
    /// Seconds since 1970; a ZIP's own clock time read as UTC.
    pub modified: Option<i64>,
    /// `modified` has no time zone (ZIP).
    pub wall_clock: bool,
    pub directory: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Table {
    pub name: String,
    pub count: u64,
}

macro_rules! failures {
    ($($name:ident = $text:literal,)*) => {
        /// `PREVIEW_FAILURE_MESSAGES`, for what the workers can say.
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        pub enum Failure {
            $($name,)*
            /// A diagram's own error.
            Diagram(String),
        }

        impl Failure {
            pub fn text(&self) -> String {
                match self {
                    $(Self::$name => $text.to_owned(),)*
                    Self::Diagram(message) => message.clone(),
                }
            }
        }
    };
}

failures! {
    PreviewFailed = "Could not preview this file.",
    ParseFailed = "Could not parse this file.",
    ImageDecodeFailed = "Could not decode this image.",
    ImageTooLarge = "Image previews are limited to 32 megapixels and 16,384 pixels per side.",
    PdfInvalid = "Unable to open PDF.",
    PdfTooManyPages = "Preview limited to 2,000 pages. Save this PDF to read it in full.",
    PdfPage = "This PDF page could not render.",
    PdfTooMuchText = "This PDF has too much text to search. Save it to search in another app.",
    FontDamaged = "The font is damaged or unsupported.",
    FontTooLarge = "Font previews are limited to 10 MB.",
    NotebookUnsupported = "Preview supports version 4 notebooks with up to 500 cells.",
    NotebookCellTooLarge = "A notebook cell is too large to preview.",
    NotebookTooManyOutputs = "A notebook cell has too many outputs to preview.",
    ArchiveTooManyEntries = "This archive contains more than 2,048 entries.",
    ArchivePathTooLong = "An archive path is too long to preview.",
    ArchiveExpandedTooLarge = "The expanded archive exceeds the preview size or compression ratio limit.",
    EncryptionUnsupported = "This file uses encryption that the preview cannot open.",
    ZipUnreadable = "This is not a readable ZIP archive.",
    ZipDirectoryDamaged = "This ZIP directory is damaged.",
    Zip64Unsupported = "Unsupported ZIP64 directory.",
    TarNumericFormat = "This TAR uses an unsupported numeric format.",
    TarHeaderDamaged = "The TAR header is damaged.",
    TarMetadataDamaged = "The TAR metadata is damaged.",
    ArchiveMetadataTooLarge = "Archive metadata is too large.",
    ArchiveEntryDamaged = "An archive entry is too large or damaged.",
    ArchiveEmpty = "This archive has no readable entries.",
    ArchiveEntryUnavailable = "This archive entry is unavailable.",
    ArchiveEntryTooLarge = "Entry previews are limited to 10 MB.",
    TableUnavailable = "This table is unavailable.",
    XmlInvalid = "This document contains invalid or unsupported XML.",
    XmlTooDeep = "This document is nested too deeply to preview.",
    XmlTooMuchContent = "This document has too much content to preview.",
    RenderedTooLarge = "The rendered document is too large to preview.",
    RepeatedContentInvalid = "This document contains invalid repeated content.",
    OdfNoContent = "This OpenDocument file has no readable content.",
    OdfPageCount = "This document has no pages or too many pages to preview.",
    OdsSheetCount = "This workbook has no sheets or too many sheets to preview.",
    OdsCellTooLarge = "A spreadsheet cell is too large to preview.",
    OdsTooMuchText = "This spreadsheet has too much text to preview.",
    RtfInvalid = "This is not a valid rich text document.",
    RtfTooManyPages = "Rich text preview limited to 500 pages.",
    RtfTooMuchContent = "This rich text document has too much content to preview.",
    RtfTooDeep = "This rich text document is nested too deeply.",
    RtfDamaged = "This rich text document is damaged.",
    RtfByteEscape = "Invalid rich text byte escape.",
    RtfBinaryData = "Invalid rich text binary data.",
    RtfCodePage = "This rich text code page is not supported.",
    OfficeTooLargeExpanded = "The expanded document is too large to preview safely.",
    OfficeDecryptionLimit = "This document requires too much work to decrypt in the preview.",
    OfficeInvalid = "This file is damaged or is not a valid Office document.",
    OfficeTooManyEntries = "This file contains too many archive entries to preview.",
    OfficeNotOpenXml = "This is not a valid Office Open XML file.",
    OfficeRender = "Could not render this Office document.",
    PresentationSlideCount = "Preview limited to presentations with 1 to 500 slides.",
    SlideFailed = "This slide could not be drawn.",
    WorkbookNoSheets = "This workbook has no visible sheets.",
    SheetFailed = "This sheet could not be opened.",
    CellsFailed = "These cells could not be drawn. Try scrolling to another area.",
    CellsNotCopied = "The selected cells could not be copied.",
    TrackFailed = "This row or column could not be resized.",
    WordNoPages = "The document produced no pages",
    WordTooManyPages = "Preview limited to 1,000 pages.",
    EpubNoPackage = "This EPUB has no readable package.",
    EpubChapterCount = "This EPUB has no chapters or too many chapters to preview.",
    EpubNoChapters = "This EPUB has no readable chapters or image pages.",
    EpubDrm = "This ebook requires a reader that supports its DRM.",
    DatabaseTooManyTables = "Database previews are limited to 100 tables.",
}

/// The longest message and payload either side accepts; a longer one means a broken peer.
const MAX_MESSAGE: u32 = 256 * 1024 * 1024;
const MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// The bytes in front of a message: its length and its payload's.
pub const HEADER_BYTES: usize = 12;

/// The lengths of a message and its payload, from the bytes in front of them.
pub fn frame_lengths(header: [u8; HEADER_BYTES]) -> io::Result<(usize, usize)> {
    let [a, b, c, d, rest @ ..] = header;
    let (message, bytes) = (u32::from_le_bytes([a, b, c, d]), u64::from_le_bytes(rest));
    if message > MAX_MESSAGE || bytes > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((message as usize, bytes as usize))
}

/// The header and message in front of a payload of `length` bytes.
pub fn frame_head(message: &impl Serialize, length: usize) -> io::Result<Vec<u8>> {
    let json = serde_json::to_vec(message)?;
    let size = u32::try_from(json.len()).map_err(|_| io::ErrorKind::InvalidData)?;
    let mut head = Vec::with_capacity(HEADER_BYTES + json.len());
    head.extend(size.to_le_bytes());
    head.extend((length as u64).to_le_bytes());
    head.extend(json);
    Ok(head)
}

pub(crate) fn read_frame<T: DeserializeOwned>(
    input: &mut impl Read,
) -> io::Result<Option<(T, Vec<u8>)>> {
    let mut header = [0; HEADER_BYTES];
    match input.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let (message, length) = frame_lengths(header)?;
    let mut json = vec![0; message];
    input.read_exact(&mut json)?;
    let mut bytes = vec![0; length];
    input.read_exact(&mut bytes)?;
    Ok(Some((serde_json::from_slice(&json)?, bytes)))
}

pub(crate) fn write_frame(
    output: &mut impl Write,
    message: &impl Serialize,
    bytes: &[u8],
) -> io::Result<()> {
    output.write_all(&frame_head(message, bytes.len())?)?;
    output.write_all(bytes)
}
