//! SQLite databases, read straight from the file format (sqlite.org/fileformat2.html): the
//! tables, how many rows each has, and fifty rows at a time. Nothing in the file is run.

use std::ops::ControlFlow;

use crate::binary::{be16, be32};
use crate::protocol::{Failure, Reply, Request, Table};
use crate::sqlite_schema::{Schema, parse};
use crate::{Answer, Document, Opened};

const PAGE_ROWS: u64 = 50;
const MAX_TABLES: usize = 100;
const MAX_COLUMNS: usize = 50;
const MAX_CELL: usize = 1024;

struct Database {
    bytes: Vec<u8>,
    page_size: usize,
    /// A page's bytes without the space reserved at its end.
    usable: usize,
    encoding: u32,
    tables: Vec<Stored>,
}

struct Stored {
    name: String,
    root: u32,
    schema: Schema,
}

enum Value {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(usize),
}

pub fn open(bytes: Vec<u8>) -> Opened {
    let failed = || Failure::PreviewFailed;
    if !bytes.starts_with(b"SQLite format 3\0") {
        return Err(failed());
    }
    let page_size = match be16(&bytes, 16).ok_or_else(failed)? {
        1 => 65_536,
        size if size >= 512 && size.is_power_of_two() => usize::from(size),
        _ => return Err(failed()),
    };
    let usable = page_size - usize::from(bytes[20]);
    if usable < 480 {
        return Err(failed());
    }
    let mut database = Database {
        encoding: be32(&bytes, 56).ok_or_else(failed)?,
        bytes,
        page_size,
        usable,
        tables: Vec::new(),
    };
    let mut tables = Vec::new();
    database.rows(1, false, 0, &mut |rowid, payload| {
        let _ = rowid;
        if let Some(table) = database.schema_row(&payload.read()) {
            tables.push(table);
        }
        ControlFlow::Continue(())
    });
    tables.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    if tables.len() > MAX_TABLES {
        return Err(Failure::DatabaseTooManyTables);
    }
    let listed = tables
        .iter()
        .map(|table| Table {
            name: table.name.clone(),
            count: database.count(table.root, table.schema.without_rowid),
        })
        .collect();
    database.tables = tables;
    let reply = Reply::Sqlite { tables: listed };
    Ok((Box::new(database), reply, Vec::new()))
}

impl Document for Database {
    fn answer(&mut self, request: Request) -> Answer {
        let Request::Rows { table, page } = request else {
            return Err(Failure::PreviewFailed);
        };
        let table = self
            .tables
            .iter()
            .find(|stored| stored.name == table)
            .ok_or(Failure::TableUnavailable)?;
        let schema = &table.schema;
        let columns: Vec<usize> = (0..schema.columns.len())
            .filter(|index| !schema.columns[*index].computed)
            .take(MAX_COLUMNS)
            .collect();
        let mut rows = Vec::new();
        let skip = page.saturating_mul(PAGE_ROWS);
        self.rows(
            table.root,
            schema.without_rowid,
            skip,
            &mut |rowid, payload| {
                let values = self.record(&payload.read());
                let row = columns.iter().map(|index| {
                    let column = &schema.columns[*index];
                    match values.get(column.stored_at) {
                        Some(Value::Null) if column.rowid => rowid.to_string(),
                        Some(Value::Integer(value)) if column.real => real_text(*value as f64),
                        Some(value) => cell_text(value),
                        // A row written before the column was added has its default.
                        None => column.default.clone().unwrap_or_else(|| "NULL".into()),
                    }
                });
                rows.push(row.collect());
                if rows.len() as u64 == PAGE_ROWS {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            },
        );
        let reply = Reply::Rows {
            columns: columns
                .iter()
                .map(|index| schema.columns[*index].name.clone())
                .collect(),
            rows,
        };
        Ok((reply, Vec::new()))
    }
}

/// A record on its page and, for a long one, the pages it goes on to.
struct Payload<'a> {
    database: &'a Database,
    local: &'a [u8],
    total: usize,
    overflow: u32,
}

impl Payload<'_> {
    fn read(&self) -> Vec<u8> {
        let mut bytes = self.local.to_vec();
        let mut next = self.overflow;
        while bytes.len() < self.total && next != 0 {
            let Some(page) = self.database.page(next) else {
                break;
            };
            next = be32(page, 0).unwrap_or(0);
            let rest = self.total - bytes.len();
            let content = &page[4..self.database.usable];
            bytes.extend_from_slice(&content[..content.len().min(rest)]);
        }
        bytes
    }
}

impl Database {
    fn page(&self, number: u32) -> Option<&[u8]> {
        let start = (number as usize)
            .checked_sub(1)?
            .checked_mul(self.page_size)?;
        self.bytes.get(start..start.checked_add(self.page_size)?)
    }

    fn schema_row(&self, record: &[u8]) -> Option<Stored> {
        let mut values = self.record(record).into_iter();
        let (Value::Text(kind), Value::Text(name)) = (values.next()?, values.next()?) else {
            return None;
        };
        let (Value::Integer(root), Value::Text(sql)) = (values.nth(1)?, values.next()?) else {
            return None;
        };
        let shown = kind == "table"
            && !name.to_ascii_lowercase().starts_with("sqlite_")
            && !sql.to_ascii_uppercase().starts_with("CREATE VIRTUAL TABLE");
        Some(Stored {
            root: u32::try_from(root).ok().filter(|root| shown && *root > 0)?,
            schema: parse(&sql)?,
            name,
        })
    }

    fn count(&self, root: u32, index: bool) -> u64 {
        let mut count = 0;
        self.pages(root, &mut |page, start, leaf| {
            if leaf || index {
                count += u64::from(be16(page, start + 3).unwrap_or(0));
            }
        });
        count
    }

    /// Every page of a tree, in no particular order.
    fn pages(&self, root: u32, visit: &mut impl FnMut(&[u8], usize, bool)) {
        let mut left = self.bytes.len() / self.page_size + 1;
        let mut open = vec![root];
        while let Some(number) = open.pop() {
            let Some(page) = self.page(number) else {
                continue;
            };
            // A damaged tree can point back at itself.
            let Some(rest) = left.checked_sub(1) else {
                return;
            };
            left = rest;
            let start = if number == 1 { 100 } else { 0 };
            let leaf = matches!(page[start], 10 | 13);
            if !leaf && !matches!(page[start], 2 | 5) {
                continue;
            }
            visit(page, start, leaf);
            if !leaf {
                let cells = usize::from(be16(page, start + 3).unwrap_or(0));
                open.extend((0..cells).filter_map(|cell| {
                    be32(page, usize::from(be16(page, start + 12 + cell * 2)?))
                }));
                open.extend(be32(page, start + 8));
            }
        }
    }

    /// The rows of a tree in order, after `skip` of them: a table's leaves, or every cell of the
    /// index a table without row ids is stored as.
    fn rows(
        &self,
        root: u32,
        index: bool,
        skip: u64,
        visit: &mut impl FnMut(i64, &Payload<'_>) -> ControlFlow<()>,
    ) {
        /// A page's child or, in an index, the row between two of them.
        enum Step {
            Page(u32),
            Row(u32, usize),
        }
        let mut left = self.bytes.len() / self.page_size + 1;
        let mut skip = skip;
        let mut open = vec![Step::Page(root)];
        while let Some(step) = open.pop() {
            let number = match step {
                Step::Row(number, at) => {
                    if skip > 0 {
                        skip -= 1;
                    } else if let Some((rowid, payload)) = self.cell(number, at, index)
                        && visit(rowid, &payload).is_break()
                    {
                        return;
                    }
                    continue;
                }
                Step::Page(number) => number,
            };
            let Some(page) = self.page(number) else {
                continue;
            };
            let Some(rest) = left.checked_sub(1) else {
                return;
            };
            left = rest;
            let start = if number == 1 { 100 } else { 0 };
            let cells = usize::from(be16(page, start + 3).unwrap_or(0));
            let pointer =
                |cell: usize, from: usize| Some(usize::from(be16(page, start + from + cell * 2)?));
            match (page[start], index) {
                (13, false) | (10, true) => {
                    if skip >= cells as u64 {
                        skip -= cells as u64;
                        continue;
                    }
                    for cell in 0..cells {
                        if skip > 0 {
                            skip -= 1;
                            continue;
                        }
                        let found = pointer(cell, 8).and_then(|at| self.cell(number, at, index));
                        if let Some((rowid, payload)) = found
                            && visit(rowid, &payload).is_break()
                        {
                            return;
                        }
                    }
                }
                (5, false) | (2, true) => {
                    open.extend(be32(page, start + 8).map(Step::Page));
                    for at in (0..cells).rev().filter_map(|cell| pointer(cell, 12)) {
                        if index {
                            open.push(Step::Row(number, at + 4));
                        }
                        open.extend(be32(page, at).map(Step::Page));
                    }
                }
                _ => {}
            }
        }
    }

    fn cell(&self, number: u32, at: usize, index: bool) -> Option<(i64, Payload<'_>)> {
        let page = self.page(number)?;
        let mut at = at;
        let total = usize::try_from(varint(page, &mut at)?).ok()?;
        let rowid = if index { 0 } else { varint(page, &mut at)? };
        if total > self.bytes.len() {
            return None;
        }
        let usable = self.usable;
        let most = if index {
            (usable - 12) * 64 / 255 - 23
        } else {
            usable - 35
        };
        if total <= most {
            let local = page.get(at..at + total)?;
            return Some((
                rowid,
                Payload {
                    database: self,
                    local,
                    total,
                    overflow: 0,
                },
            ));
        }
        let least = (usable - 12) * 32 / 255 - 23;
        let fits = least + (total - least) % (usable - 4);
        let length = if fits <= most { fits } else { least };
        Some((
            rowid,
            Payload {
                database: self,
                local: page.get(at..at + length)?,
                total,
                overflow: be32(page, at + length)?,
            },
        ))
    }

    fn record(&self, record: &[u8]) -> Vec<Value> {
        let mut values = Vec::new();
        let mut head = 0;
        let Some(body) = varint(record, &mut head).and_then(|size| usize::try_from(size).ok())
        else {
            return values;
        };
        let mut body = body;
        let end = body.min(record.len());
        while head < end {
            let Some(kind) = varint(record, &mut head) else {
                break;
            };
            let size = match kind {
                0 | 8 | 9 => 0,
                1..=4 => kind as usize,
                5 => 6,
                6 | 7 => 8,
                12.. => ((kind - 12) / 2) as usize,
                _ => break,
            };
            let Some(bytes) = body.checked_add(size).and_then(|end| record.get(body..end)) else {
                break;
            };
            body += size;
            values.push(match kind {
                0 => Value::Null,
                8 => Value::Integer(0),
                9 => Value::Integer(1),
                1..=6 => {
                    let first = i64::from(bytes[0].cast_signed());
                    Value::Integer(
                        bytes[1..]
                            .iter()
                            .fold(first, |value, byte| value << 8 | i64::from(*byte)),
                    )
                }
                7 => {
                    let bits = bytes
                        .iter()
                        .fold(0, |bits, byte| bits << 8 | u64::from(*byte));
                    let value = f64::from_bits(bits);
                    if value.is_nan() {
                        Value::Null
                    } else {
                        Value::Real(value)
                    }
                }
                kind if kind % 2 == 0 => Value::Blob(size),
                _ => Value::Text(self.text(bytes)),
            });
        }
        values
    }

    fn text(&self, bytes: &[u8]) -> String {
        let units = |read: fn([u8; 2]) -> u16| {
            let units = bytes.as_chunks::<2>().0.iter().map(|pair| read(*pair));
            char::decode_utf16(units)
                .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect()
        };
        match self.encoding {
            2 => units(u16::from_le_bytes),
            3 => units(u16::from_be_bytes),
            _ => String::from_utf8_lossy(bytes).into_owned(),
        }
    }
}

fn varint(bytes: &[u8], at: &mut usize) -> Option<i64> {
    let mut value = 0_u64;
    for index in 0..9 {
        let byte = *bytes.get(*at)?;
        *at += 1;
        if index == 8 {
            return Some((value << 8 | u64::from(byte)).cast_signed());
        }
        value = value << 7 | u64::from(byte & 0x7f);
        if byte & 0x80 == 0 {
            break;
        }
    }
    Some(value.cast_signed())
}

fn cell_text(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Integer(value) => value.to_string(),
        Value::Real(value) => real_text(*value),
        Value::Text(text) => {
            // SQLite reads text up to its first NUL.
            let text = text.split('\0').next().unwrap_or_default();
            text.chars().take(MAX_CELL).collect()
        }
        Value::Blob(1) => "[blob: 1 byte]".into(),
        Value::Blob(size) => format!("[blob: {size} bytes]"),
    }
}

/// `CAST(value AS TEXT)`: fifteen digits and always a decimal point.
fn real_text(value: f64) -> String {
    if value.is_infinite() {
        return if value > 0. { "Inf" } else { "-Inf" }.into();
    }
    let scientific = format!("{value:.14e}");
    let (digits, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trimmed = |digits: &str| {
        let digits = digits.trim_end_matches('0');
        if digits.ends_with('.') {
            format!("{digits}0")
        } else {
            digits.to_owned()
        }
    };
    if (-4..15).contains(&exponent) {
        let places = usize::try_from(14 - exponent).unwrap_or(0).max(1);
        trimmed(&format!("{value:.places$}"))
    } else {
        let sign = if exponent < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trimmed(digits), exponent.abs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_numbers_as_sqlite_casts_them() {
        for (value, text) in [
            (1.0, "1.0"),
            (0.1, "0.1"),
            (-2.5, "-2.5"),
            (1.0 / 3.0, "0.333333333333333"),
            (1e20, "1.0e+20"),
            (123_456_789_012_345_680.0, "1.23456789012346e+17"),
            (0.000_01, "1.0e-05"),
        ] {
            assert_eq!(real_text(value), text);
        }
    }

    /// A tree that points at itself, and pages that are not there, end the walk.
    #[test]
    fn a_damaged_tree_ends() {
        let mut bytes = b"SQLite format 3\0".to_vec();
        bytes.resize(1024, 0);
        bytes[16..18].copy_from_slice(&512_u16.to_be_bytes());
        bytes[100] = 5;
        bytes[103..105].copy_from_slice(&1_u16.to_be_bytes());
        bytes[108..112].copy_from_slice(&1_u32.to_be_bytes());
        bytes[112..114].copy_from_slice(&200_u16.to_be_bytes());
        bytes[200..204].copy_from_slice(&77_u32.to_be_bytes());
        let (_, reply, _) = open(bytes).expect("an empty database");
        assert_eq!(reply, Reply::Sqlite { tables: Vec::new() });
    }
}
