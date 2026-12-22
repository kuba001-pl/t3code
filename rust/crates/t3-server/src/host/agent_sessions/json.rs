//! `AgentSessionJson.ts`: reads one transcript record, keeping only the named fields. A record can
//! carry a screenshot of many megabytes that nobody asks for, so unnamed fields are never stored.

use std::cell::Cell;
use std::fmt;
use std::io::Read;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};

/// Which fields of a record are kept.
pub enum Select {
    /// The value itself; an object or array there keeps nothing of its content.
    Leaf,
    Any,
    Fields(&'static [(&'static str, Select)]),
    Items(&'static Select),
}

static ANY: Select = Select::Any;

impl Select {
    fn field(&'static self, key: &str) -> Option<&'static Select> {
        match self {
            Self::Any => Some(&ANY),
            Self::Fields(fields) => fields
                .iter()
                .find(|(name, _)| *name == key)
                .map(|(_, select)| select),
            Self::Leaf | Self::Items(_) => None,
        }
    }

    fn item(&'static self) -> Option<&'static Select> {
        match self {
            Self::Any => Some(&ANY),
            Self::Items(item) => Some(item),
            Self::Leaf | Self::Fields(_) => None,
        }
    }
}

/// Why a record gave nothing.
pub enum Unread {
    /// Not JSON: only this record is lost.
    Malformed,
    /// Past the memory budget, or nested too deeply: the whole transcript is given up.
    Limit,
}

struct Reader<'a> {
    select: &'static Select,
    /// Bytes the kept fields may still take, about what Node's reader charges for them.
    left: &'a Cell<u64>,
}

const OVER_BUDGET: &str = "transcript budget";

impl Reader<'_> {
    fn charge<E: serde::de::Error>(&self, tokens: u64, text: usize) -> Result<(), E> {
        let cost = 64 * tokens + 2 * text as u64;
        match self.left.get().checked_sub(cost) {
            Some(left) => {
                self.left.set(left);
                Ok(())
            }
            None => Err(E::custom(OVER_BUDGET)),
        }
    }
}

impl<'de> DeserializeSeed<'de> for Reader<'_> {
    type Value = Value;
    fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Value, D::Error> {
        input.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Reader<'_> {
    type Value = Value;

    fn expecting(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        out.write_str("JSON")
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Value, E> {
        self.charge(1, 0)?;
        Ok(value.into())
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Value, E> {
        self.charge(3, 8)?;
        Ok(value.into())
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Value, E> {
        self.charge(3, 8)?;
        Ok(value.into())
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Value, E> {
        self.charge(3, 8)?;
        Ok(value.into())
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> {
        self.charge(1, 0)?;
        Ok(Value::Null)
    }

    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Value, E> {
        self.charge(3, text.len())?;
        Ok(text.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
        self.charge(2, 0)?;
        let mut out = Vec::new();
        match self.select.item() {
            None => while input.next_element::<IgnoredAny>()?.is_some() {},
            Some(select) => {
                let left = self.left;
                while let Some(item) = input.next_element_seed(Reader { select, left })? {
                    out.push(item);
                }
            }
        }
        Ok(Value::Array(out))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
        self.charge(2, 0)?;
        let mut out = Map::new();
        while let Some(key) = input.next_key::<String>()? {
            match self.select.field(&key) {
                None => {
                    input.next_value::<IgnoredAny>()?;
                }
                Some(select) => {
                    self.charge(1, 2 * key.len())?;
                    let left = self.left;
                    let value = input.next_value_seed(Reader { select, left })?;
                    out.insert(key, value);
                }
            }
        }
        Ok(Value::Object(out))
    }
}

const MAX_DEPTH: usize = 128;

/// How deeply a record nests, skipped fields included: serde does not limit those.
#[derive(Default)]
struct Depth {
    now: usize,
    deepest: usize,
    in_string: bool,
    escaped: bool,
}

impl Depth {
    fn feed(&mut self, bytes: &[u8]) {
        for byte in bytes {
            if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if *byte == b'\\' {
                    self.escaped = true;
                } else if *byte == b'"' {
                    self.in_string = false;
                }
                continue;
            }
            match byte {
                b'"' => self.in_string = true,
                b'[' | b'{' => {
                    self.now += 1;
                    self.deepest = self.deepest.max(self.now);
                }
                b']' | b'}' => self.now = self.now.saturating_sub(1),
                _ => {}
            }
        }
    }

    fn check(&self, value: Value) -> Result<Value, Unread> {
        if self.deepest > MAX_DEPTH {
            Err(Unread::Limit)
        } else {
            Ok(value)
        }
    }
}

struct Measured<'a, R> {
    input: R,
    depth: &'a mut Depth,
}

impl<R: Read> Read for Measured<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.input.read(buffer)?;
        self.depth.feed(&buffer[..count]);
        Ok(count)
    }
}

fn finish(result: serde_json::Result<Value>) -> Result<Value, Unread> {
    result.map_err(|error| {
        let text = error.to_string();
        if text.starts_with(OVER_BUDGET) || text.starts_with("recursion limit") {
            Unread::Limit
        } else {
            Unread::Malformed
        }
    })
}

pub fn read_line(line: &[u8], select: &'static Select, left: &Cell<u64>) -> Result<Value, Unread> {
    let before = left.get();
    let read = |text: &str| {
        left.set(before);
        let mut input = serde_json::Deserializer::from_str(text);
        let value = Reader { select, left }.deserialize(&mut input);
        finish(value.and_then(|value| input.end().map(|()| value)))
    };
    let text = String::from_utf8_lossy(line);
    let value = match read(&text) {
        Err(Unread::Malformed) => match without_lone_surrogates(&text) {
            Some(text) => read(&text),
            None => Err(Unread::Malformed),
        },
        done => done,
    }?;
    let mut depth = Depth::default();
    depth.feed(line);
    depth.check(value)
}

/// Reads the value of the named field alone, without a budget.
pub fn fields_of<'de>(
    select: &'static Select,
    key: &str,
) -> impl DeserializeSeed<'de, Value = Value> {
    struct Free(Option<&'static Select>);
    impl<'de> DeserializeSeed<'de> for Free {
        type Value = Value;
        fn deserialize<D: Deserializer<'de>>(self, input: D) -> Result<Value, D::Error> {
            let left = Cell::new(1024 * 1024);
            let select = self.0.unwrap_or(&ANY);
            Reader {
                select,
                left: &left,
            }
            .deserialize(input)
        }
    }
    Free(select.field(key))
}

/// A record too long to hold, read as it arrives.
pub fn read_stream(
    input: impl Read,
    select: &'static Select,
    left: &Cell<u64>,
) -> Result<Value, Unread> {
    let mut depth = Depth::default();
    let measured = Measured {
        input,
        depth: &mut depth,
    };
    let mut input = serde_json::Deserializer::from_reader(measured);
    let value = Reader { select, left }.deserialize(&mut input);
    let value = finish(value.and_then(|value| input.end().map(|()| value)));
    drop(input);
    depth.check(value?)
}

/// JavaScript reads half an emoji (`\ud83d` alone), which serde refuses; it is stored as U+FFFD.
fn without_lone_surrogates(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let unit = |at: usize| -> Option<u16> {
        (bytes.get(at) == Some(&b'\\') && bytes.get(at + 1) == Some(&b'u'))
            .then(|| text.get(at + 2..at + 6))
            .flatten()
            .and_then(|hex| u16::from_str_radix(hex, 16).ok())
    };
    let mut out = String::new();
    let (mut at, mut copied) = (0, 0);
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        match unit(at) {
            Some(0xD800..=0xDBFF) if matches!(unit(at + 6), Some(0xDC00..=0xDFFF)) => at += 12,
            Some(0xD800..=0xDFFF) => {
                out.push_str(&text[copied..at]);
                out.push_str("\\ufffd");
                at += 6;
                copied = at;
            }
            Some(_) => at += 6,
            None => at += 2,
        }
    }
    if copied == 0 {
        return None;
    }
    out.push_str(&text[copied..]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    static SELECT: Select = Select::Fields(&[
        ("type", Select::Leaf),
        (
            "content",
            Select::Items(&Select::Fields(&[("text", Select::Leaf)])),
        ),
    ]);

    fn read(line: &str, budget: u64) -> Result<Value, Unread> {
        read_line(line.as_bytes(), &SELECT, &Cell::new(budget))
    }

    #[test]
    fn keeps_named_fields_only() {
        let line = r#"{"type":"user","big":{"a":["x\ud83d"]},"content":[{"text":"hi \ud83d","data":"zz"}]}"#;
        assert_eq!(
            read(line, 4096).ok(),
            Some(json!({"type": "user", "content": [{"text": "hi \u{fffd}"}]}))
        );
        assert!(matches!(read(line, 100), Err(Unread::Limit)));
        assert!(matches!(read("{\"type\":", 4096), Err(Unread::Malformed)));
        let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
        assert!(matches!(read(&deep, 4096), Err(Unread::Limit)));
    }
}
