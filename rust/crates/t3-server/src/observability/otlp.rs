//! OTLP traces as browsers send them: read into the trace file's records (`decodeOtlpTraceRecords`)
//! and re-encoded for a collector that takes protobuf (Effect's `encodeTracesData`).

use serde_json::{Map, Value, json};

const MAX_NODES: usize = 10_000;
const MAX_LENGTH: usize = 500;
const TRUNCATED_LENGTH: usize = 200;
const SLOW_ROUTINE_SPAN_MS: f64 = 10.0;

/// The batch has another shape than OTLP. Nothing of it is recorded.
#[derive(Debug, PartialEq, Eq)]
pub struct Malformed;

type Read<T> = Result<T, Malformed>;

/// The members of a list that may be left out, as protobuf JSON leaves out empty ones.
fn optional_list(value: Option<&Value>) -> Read<&[Value]> {
    match value {
        None | Some(Value::Null) => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        Some(_) => Err(Malformed),
    }
}

/// A field of something that must not be null or absent itself.
fn field<'a>(value: &'a Value, key: &str) -> Read<Option<&'a Value>> {
    if value.is_null() {
        return Err(Malformed);
    }
    Ok(value.get(key))
}

fn non_empty<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str().filter(|text| !text.is_empty())
}

/// `BigInt(value)`, or `None` where that throws.
fn big_int(value: &Value) -> Option<i128> {
    match value {
        Value::Number(number) => number
            .as_i64()
            .map(i128::from)
            .or_else(|| number.as_u64().map(i128::from))
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|float| float.fract() == 0.0)
                    .map(|float| float as i128)
            }),
        Value::Bool(flag) => Some(i128::from(*flag)),
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                Some(0)
            } else if let Some(hex) = text.strip_prefix("0x") {
                i128::from_str_radix(hex, 16).ok()
            } else {
                text.parse().ok()
            }
        }
        _ => None,
    }
}

fn truncate(text: &str, length: usize) -> Option<String> {
    let units: Vec<u16> = text.encode_utf16().collect();
    let last = *units.get(length - 1)?;
    let end = length - usize::from((0xd800..=0xdbff).contains(&last));
    Some(format!(
        "{}…[truncated]",
        String::from_utf16_lossy(&units[..end])
    ))
}

/// `compactTraceAttributes` and `truncateTraceAttributes` on one value.
fn clamp(value: Value, nodes: &mut usize) -> Value {
    match value {
        Value::String(text) if text.encode_utf16().count() > MAX_LENGTH => {
            truncate(&text, MAX_LENGTH).map_or(Value::String(text), Value::String)
        }
        Value::Array(_) | Value::Object(_) if *nodes == 0 => json!("[Truncated]"),
        Value::Array(items) => {
            *nodes -= 1;
            items.into_iter().map(|item| clamp(item, nodes)).collect()
        }
        Value::Object(entries) => {
            *nodes -= 1;
            entries
                .into_iter()
                .map(|(key, value)| (key, clamp(value, nodes)))
                .collect()
        }
        other => other,
    }
}

fn decode_value(value: Option<&Value>) -> Read<Value> {
    let value = match value {
        None | Some(Value::Null) => return Ok(Value::Null),
        Some(value) if value.is_object() => value,
        Some(_) => return Err(Malformed),
    };
    for key in [
        "stringValue",
        "boolValue",
        "intValue",
        "doubleValue",
        "bytesValue",
    ] {
        if let Some(found) = value.get(key) {
            return Ok(found.clone());
        }
    }
    let present = |key: &str| value.get(key).filter(|found| !found.is_null());
    if let Some(array) = present("arrayValue") {
        return optional_list(array.get("values"))?
            .iter()
            .map(|entry| decode_value(Some(entry)))
            .collect();
    }
    if let Some(list) = present("kvlistValue") {
        return decode_attributes(list.get("values")).map(Value::Object);
    }
    Ok(Value::Null)
}

fn decode_attributes(attributes: Option<&Value>) -> Read<Map<String, Value>> {
    let mut entries = Map::new();
    for attribute in optional_list(attributes)? {
        let key = field(attribute, "key")?
            .and_then(Value::as_str)
            .unwrap_or("undefined");
        entries.insert(key.to_owned(), decode_value(attribute.get("value"))?);
    }
    let mut nodes = MAX_NODES;
    Ok(entries
        .into_iter()
        .map(|(key, value)| {
            let query = (key == "db.query.text")
                .then(|| value.as_str())
                .flatten()
                .filter(|text| text.encode_utf16().count() > TRUNCATED_LENGTH)
                .and_then(|text| truncate(text, TRUNCATED_LENGTH));
            let value = query.map_or_else(|| clamp(value, &mut nodes), Value::String);
            (key, value)
        })
        .collect())
}

/// Copies `keys` that are present, in this order.
fn copy(from: &Value, to: &mut Map<String, Value>, keys: &[&str]) {
    for key in keys {
        if let Some(value) = from.get(*key) {
            to.insert((*key).to_owned(), value.clone());
        }
    }
}

fn span_record(span: &Value, resource: &Value, scope: &Value) -> Read<Value> {
    let mut record = Map::new();
    record.insert("type".into(), json!("otlp-span"));
    field(span, "name")?;
    copy(span, &mut record, &["name", "traceId", "spanId"]);
    if let Some(parent) = non_empty(span, "parentSpanId") {
        record.insert("parentSpanId".into(), json!(parent));
    }
    record.insert("sampled".into(), json!(true));
    let kind = match span.get("kind").and_then(Value::as_u64) {
        Some(2) => "server",
        Some(3) => "client",
        Some(4) => "producer",
        Some(5) => "consumer",
        _ => "internal",
    };
    record.insert("kind".into(), json!(kind));
    copy(span, &mut record, &["startTimeUnixNano", "endTimeUnixNano"]);
    let nanos = |key: &str| span.get(key).and_then(big_int).unwrap_or(0);
    let duration = (nanos("endTimeUnixNano") - nanos("startTimeUnixNano")) as f64 / 1_000_000.0;
    record.insert("durationMs".into(), json!(duration));
    record.insert(
        "attributes".into(),
        Value::Object(decode_attributes(span.get("attributes"))?),
    );
    record.insert("resourceAttributes".into(), resource.clone());
    record.insert("scope".into(), scope.clone());
    let mut events = Vec::new();
    for event in optional_list(span.get("events"))? {
        let mut decoded = Map::new();
        field(event, "name")?;
        copy(event, &mut decoded, &["name", "timeUnixNano"]);
        decoded.insert(
            "attributes".into(),
            Value::Object(decode_attributes(event.get("attributes"))?),
        );
        events.push(Value::Object(decoded));
    }
    record.insert("events".into(), Value::Array(events));
    let mut links = Vec::new();
    for link in optional_list(span.get("links"))? {
        let mut decoded = Map::new();
        field(link, "traceId")?;
        copy(link, &mut decoded, &["traceId", "spanId"]);
        decoded.insert(
            "attributes".into(),
            Value::Object(decode_attributes(link.get("attributes"))?),
        );
        links.push(Value::Object(decoded));
    }
    record.insert("links".into(), Value::Array(links));
    let status = span.get("status").unwrap_or(&Value::Null);
    let code = match status.get("code") {
        None | Some(Value::Null) => "0".to_owned(),
        Some(Value::String(code)) => code.clone(),
        Some(code) => crate::host::usage::js_json(code),
    };
    let mut decoded = json!({ "code": code });
    if let Some(message) = non_empty(status, "message") {
        decoded["message"] = json!(message);
    }
    record.insert("status".into(), decoded);
    Ok(Value::Object(record))
}

/// `decodeOtlpTraceRecords`: every span of the batch, or none when part of it cannot be read.
pub fn decode_records(payload: &Value) -> Read<Vec<Value>> {
    let mut records = Vec::new();
    for resource_span in optional_list(field(payload, "resourceSpans")?)? {
        let resource =
            field(resource_span, "resource")?.and_then(|resource| resource.get("attributes"));
        let resource = Value::Object(decode_attributes(resource)?);
        for scope_span in optional_list(resource_span.get("scopeSpans"))? {
            let source = field(scope_span, "scope")?.unwrap_or(&Value::Null);
            let mut scope = Map::new();
            for key in ["name", "version"] {
                if let Some(text) = non_empty(source, key) {
                    scope.insert(key.into(), json!(text));
                }
            }
            let attributes = source.get("attributes").filter(|list| list.is_array());
            scope.insert(
                "attributes".into(),
                Value::Object(decode_attributes(attributes)?),
            );
            let scope = Value::Object(scope);
            for span in optional_list(scope_span.get("spans"))? {
                records.push(span_record(span, &resource, &scope)?);
            }
        }
    }
    Ok(records)
}

/// `isDroppableRoutineOtlpRecord`: a fast, successful bookkeeping span outside the kept sample.
pub fn is_droppable(record: &Value) -> bool {
    let attributes = &record["attributes"];
    attributes["t3.trace.routine"] == true
        && record["status"]["code"] == "0"
        && attributes["effect.fiber.interrupted"] != true
        && record["events"].as_array().is_some_and(Vec::is_empty)
        && record["durationMs"]
            .as_f64()
            .is_some_and(|duration| duration < SLOW_ROUTINE_SPAN_MS)
        && !record["spanId"]
            .as_str()
            .is_some_and(|id| id.ends_with("00"))
}

const VARINT: u64 = 0;
const I64: u64 = 1;
const LEN: u64 = 2;
const I32: u64 = 5;

/// A protobuf message under construction.
#[derive(Default)]
struct Message(Vec<u8>);

impl Message {
    fn varint(&mut self, mut value: u64) {
        while value > 0x7f {
            self.0.push((value & 0x7f) as u8 | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn tag(&mut self, field: u64, wire: u64) {
        self.varint(field * 8 + wire);
    }

    fn bytes(&mut self, field: u64, bytes: &[u8]) {
        self.tag(field, LEN);
        self.varint(bytes.len() as u64);
        self.0.extend_from_slice(bytes);
    }

    fn string(&mut self, field: u64, value: Option<&Value>) -> Read<()> {
        let text = value.and_then(Value::as_str).ok_or(Malformed)?;
        self.bytes(field, text.as_bytes());
        Ok(())
    }

    fn optional_string(&mut self, field: u64, from: &Value, key: &str) {
        if let Some(text) = non_empty(from, key) {
            self.bytes(field, text.as_bytes());
        }
    }

    fn id(&mut self, field: u64, value: Option<&Value>) -> Read<()> {
        let hex = value.and_then(Value::as_str).ok_or(Malformed)?;
        self.bytes(field, &hex_bytes(hex));
        Ok(())
    }

    fn number(&mut self, field: u64, value: u64) {
        self.tag(field, VARINT);
        self.varint(value);
    }

    fn fixed64(&mut self, field: u64, value: Option<&Value>) -> Read<()> {
        let value = value.and_then(big_int).ok_or(Malformed)?;
        self.tag(field, I64);
        self.0.extend_from_slice(&(value as u64).to_le_bytes());
        Ok(())
    }

    fn message(&mut self, field: u64, write: impl FnOnce(&mut Self) -> Read<()>) -> Read<()> {
        let mut inner = Self::default();
        write(&mut inner)?;
        self.bytes(field, &inner.0);
        Ok(())
    }

    fn messages(
        &mut self,
        field: u64,
        items: Option<&Value>,
        write: fn(&mut Self, &Value) -> Read<()>,
    ) -> Read<()> {
        for item in items.and_then(Value::as_array).ok_or(Malformed)? {
            self.message(field, |inner| write(inner, item))?;
        }
        Ok(())
    }

    fn dropped(&mut self, field: u64, from: &Value, key: &str) {
        let count = from.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        if count > 0.0 {
            self.number(field, u64::from(count as i64 as u32));
        }
    }

    fn flags(&mut self, field: u64, from: &Value) {
        if let Some(flags) = from.get("flags") {
            self.tag(field, I32);
            let flags = flags.as_f64().unwrap_or(0.0) as i64 as u32;
            self.0.extend_from_slice(&flags.to_le_bytes());
        }
    }
}

/// An id that is not valid hex is read pair by pair, as `parseInt` would.
fn hex_bytes(hex: &str) -> Vec<u8> {
    let characters: Vec<char> = hex.chars().collect();
    characters
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digit = |c: char| c.to_digit(16).map(|digit| digit as u8);
            match (digit(pair[0]), digit(pair[1])) {
                (Some(high), Some(low)) => high << 4 | low,
                (Some(only), None) => only,
                _ => 0,
            }
        })
        .collect()
}

/// `value | 0` widened as protobuf's `int32`: negative values take ten bytes.
fn int32(value: Option<&Value>) -> u64 {
    let number = match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(0.0),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    };
    i64::from(number as i64 as i32) as u64
}

fn write_any_value(message: &mut Message, value: &Value) -> Read<()> {
    let set = |key: &str| Ok(field(value, key)?.filter(|found| !found.is_null()));
    if let Some(text) = set("stringValue")? {
        message.string(1, Some(text))
    } else if let Some(flag) = set("boolValue")? {
        message.number(2, u64::from(flag == &json!(true)));
        Ok(())
    } else if let Some(number) = set("intValue")? {
        message.number(3, big_int(number).ok_or(Malformed)? as u64);
        Ok(())
    } else if let Some(number) = set("doubleValue")? {
        let number = match number {
            Value::String(text) => match text.as_str() {
                "Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                text => text.parse().unwrap_or(f64::NAN),
            },
            number => number.as_f64().unwrap_or(f64::NAN),
        };
        message.tag(4, I64);
        message.0.extend_from_slice(&number.to_le_bytes());
        Ok(())
    } else if let Some(array) = value.get("arrayValue") {
        message.message(5, |list| {
            list.messages(1, field(array, "values")?, write_any_value)
        })
    } else if let Some(entries) = value.get("kvlistValue") {
        message.message(6, |list| {
            list.messages(1, field(entries, "values")?, write_key_value)
        })
    } else if let Some(bytes) = value.get("bytesValue") {
        use base64::Engine as _;
        let bytes = bytes
            .as_str()
            .and_then(|text| base64::engine::general_purpose::STANDARD.decode(text).ok())
            .ok_or(Malformed)?;
        message.bytes(7, &bytes);
        Ok(())
    } else {
        Ok(())
    }
}

fn write_key_value(message: &mut Message, entry: &Value) -> Read<()> {
    message.string(1, field(entry, "key")?)?;
    let value = entry.get("value").ok_or(Malformed)?;
    message.message(2, |inner| write_any_value(inner, value))
}

fn write_scope(message: &mut Message, scope: &Value) -> Read<()> {
    message.string(1, field(scope, "name")?)?;
    message.optional_string(2, scope, "version");
    if let Some(attributes) = scope.get("attributes").filter(|list| !list.is_null()) {
        message.messages(3, Some(attributes), write_key_value)?;
    }
    message.dropped(4, scope, "droppedAttributesCount");
    Ok(())
}

fn write_event(message: &mut Message, event: &Value) -> Read<()> {
    message.fixed64(1, field(event, "timeUnixNano")?)?;
    message.string(2, event.get("name"))?;
    message.messages(3, event.get("attributes"), write_key_value)?;
    message.dropped(4, event, "droppedAttributesCount");
    Ok(())
}

fn write_link(message: &mut Message, link: &Value) -> Read<()> {
    message.id(1, field(link, "traceId")?)?;
    message.id(2, link.get("spanId"))?;
    message.optional_string(3, link, "traceState");
    message.messages(4, link.get("attributes"), write_key_value)?;
    message.dropped(5, link, "droppedAttributesCount");
    message.flags(6, link);
    Ok(())
}

fn write_span(message: &mut Message, span: &Value) -> Read<()> {
    message.id(1, field(span, "traceId")?)?;
    message.id(2, span.get("spanId"))?;
    message.optional_string(3, span, "traceState");
    if span.get("parentSpanId").is_some() {
        message.id(4, span.get("parentSpanId"))?;
    }
    message.string(5, span.get("name"))?;
    message.number(6, int32(span.get("kind")));
    message.fixed64(7, span.get("startTimeUnixNano"))?;
    message.fixed64(8, span.get("endTimeUnixNano"))?;
    message.messages(9, span.get("attributes"), write_key_value)?;
    message.dropped(10, span, "droppedAttributesCount");
    message.messages(11, span.get("events"), write_event)?;
    message.dropped(12, span, "droppedEventsCount");
    message.messages(13, span.get("links"), write_link)?;
    message.dropped(14, span, "droppedLinksCount");
    let status = span.get("status").ok_or(Malformed)?;
    message.message(15, |inner| {
        field(status, "message")?;
        inner.optional_string(2, status, "message");
        inner.number(3, int32(status.get("code")));
        Ok(())
    })?;
    message.flags(16, span);
    Ok(())
}

fn write_scope_spans(message: &mut Message, scope_spans: &Value) -> Read<()> {
    let scope = field(scope_spans, "scope")?.ok_or(Malformed)?;
    message.message(1, |inner| write_scope(inner, scope))?;
    message.messages(2, scope_spans.get("spans"), write_span)?;
    message.optional_string(3, scope_spans, "schemaUrl");
    Ok(())
}

fn write_resource_spans(message: &mut Message, resource_spans: &Value) -> Read<()> {
    let resource = field(resource_spans, "resource")?.ok_or(Malformed)?;
    message.message(1, |inner| {
        inner.messages(1, field(resource, "attributes")?, write_key_value)?;
        inner.dropped(2, resource, "droppedAttributesCount");
        Ok(())
    })?;
    message.messages(2, resource_spans.get("scopeSpans"), write_scope_spans)?;
    message.optional_string(3, resource_spans, "schemaUrl");
    Ok(())
}

/// `encodeTracesData`. A batch that leaves out a field its writer needs cannot be encoded.
pub fn encode_traces(payload: &Value) -> Read<Vec<u8>> {
    let mut message = Message::default();
    message.messages(1, field(payload, "resourceSpans")?, write_resource_spans)?;
    Ok(message.0)
}
