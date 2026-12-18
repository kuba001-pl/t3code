use std::io::Write;

use super::*;

/// A stored (uncompressed) ZIP of `files`, as the archive reader takes it.
fn zip(files: &[(&str, &str)]) -> Vec<u8> {
    let mut data = Vec::new();
    let mut directory = Vec::new();
    for (name, body) in files {
        let offset = u32::try_from(data.len()).unwrap_or(0);
        let crc = 0u32;
        let size = u32::try_from(body.len()).unwrap_or(0);
        let name_len = u16::try_from(name.len()).unwrap_or(0);
        data.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        data.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        data.extend_from_slice(&crc.to_le_bytes());
        data.extend_from_slice(&size.to_le_bytes());
        data.extend_from_slice(&size.to_le_bytes());
        data.extend_from_slice(&name_len.to_le_bytes());
        data.extend_from_slice(&0u16.to_le_bytes());
        data.extend_from_slice(name.as_bytes());
        data.extend_from_slice(body.as_bytes());
        directory.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        directory.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        directory.extend_from_slice(&crc.to_le_bytes());
        directory.extend_from_slice(&size.to_le_bytes());
        directory.extend_from_slice(&size.to_le_bytes());
        directory.extend_from_slice(&name_len.to_le_bytes());
        directory.extend_from_slice(&[0; 12]);
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name.as_bytes());
    }
    let start = u32::try_from(data.len()).unwrap_or(0);
    let count = u16::try_from(files.len()).unwrap_or(0);
    let length = u32::try_from(directory.len()).unwrap_or(0);
    data.extend_from_slice(&directory);
    data.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    data.extend_from_slice(&[0, 0, 0, 0]);
    data.extend_from_slice(&count.to_le_bytes());
    data.extend_from_slice(&count.to_le_bytes());
    data.extend_from_slice(&length.to_le_bytes());
    data.extend_from_slice(&start.to_le_bytes());
    data.extend_from_slice(&[0, 0]);
    data
}

fn extract_bytes(extension: &str, bytes: &[u8]) -> Result<String, Stop> {
    let mut file = tempfile::Builder::new()
        .suffix(extension)
        .tempfile()
        .expect("temp file");
    file.write_all(bytes).expect("write");
    extract(file.path(), extension)
}

#[test]
fn a_word_document_reads_headings_tables_and_notes() {
    let w = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main""#;
    let document = format!(
        r#"<?xml version="1.0"?><w:document {w}><w:body><w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Title</w:t></w:r></w:p><w:p><w:r><w:t xml:space="preserve">Hello </w:t></w:r><w:r><w:t>world</w:t></w:r><w:r><w:footnoteReference w:id="1"/></w:r></w:p><w:tbl><w:tr><w:tc><w:p><w:r><w:t>a</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>b</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:body></w:document>"#
    );
    let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="r1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/></Relationships>"#;
    let notes = format!(
        r#"<w:footnotes {w}><w:footnote w:id="1"><w:p><w:r><w:t>A note.</w:t></w:r></w:p></w:footnote></w:footnotes>"#
    );
    let bytes = zip(&[
        ("word/document.xml", &document),
        ("word/_rels/document.xml.rels", rels),
        ("word/footnotes.xml", &notes),
    ]);
    let text = extract_bytes(".docx", &bytes).expect("text");
    assert_eq!(text, "# Title\nHello world[Note: A note.]\na\tb");
}

#[test]
fn rtf_reads_code_pages_unicode_and_cells() {
    let source = concat!(
        "{",
        r"\rtf1\ansi\ansicpg1252{\fonttbl{\f0 Arial;}}\f0 caf\'e9 \",
        "u8364?",
        r"\par x\cell y\cell\row}"
    )
    .as_bytes();
    assert_eq!(extract_bytes(".rtf", source).expect("text"), "café €\nx\ty");
}

#[test]
fn a_notebook_lists_cells_and_collapses_progress_bars() {
    let book = r#"{"cells":[{"cell_type":"code","source":["print(1)"],"outputs":[{"output_type":"stream","name":"stdout","text":["10%\r50%\r100%\n"]}]}]}"#;
    assert_eq!(
        extract_bytes(".ipynb", book.as_bytes()).expect("text"),
        "## Cell 1 (code)\nprint(1)\nOutput:\n100%\n"
    );
}

#[test]
fn malformed_parts_are_skipped_and_empty_documents_rejected() {
    let bytes = zip(&[("content.xml", "<office:document-content><p>")]);
    assert!(
        matches!(extract_bytes(".odt", &bytes), Ok(text) if text.contains("Skipped document part: content.xml"))
    );
    assert!(matches!(
        extract_bytes(".rtf", b"not rtf"),
        Err(Stop::Fail(_))
    ));
}
