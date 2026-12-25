//! Packs the web client's and the Electron shell's translation files (`gt generate`'s output) into
//! one catalog per language. A message is stored under its English text, with values written as
//! `{name}` and choices as their `other` branch, so the app names a message by what it says.

use std::collections::{BTreeMap, HashMap};
use std::io::Write as _;
use std::path::Path;

use serde_json::Value;

#[path = "../src/i18n/key.rs"]
mod keys;
use keys::*;

const SOURCES: [&str; 2] = [
    "../../../apps/web/src/i18n/translations",
    "../../../apps/desktop/src/i18n/translations",
];

type Messages = serde_json::Map<String, Value>;

/// A message's English text and the names of its values. Values of markup have no name; they
/// are numbered from 0 in the order English shows them, which `order` keeps by their mark.
#[derive(Default)]
struct English {
    text: String,
    names: Vec<String>,
    order: Vec<u64>,
}

impl English {
    fn value(&mut self, name: &str, shown: bool) {
        if !self.names.iter().any(|known| known == name) {
            self.names.push(name.to_owned());
        }
        if shown {
            self.text.push('{');
            if !name.starts_with(|first: char| first.is_ascii_digit()) {
                self.text.push_str(name);
            }
            self.text.push('}');
        }
    }

    fn numbered(&mut self, mark: u64, shown: bool) {
        self.order.push(mark);
        let name = (self.order.len() - 1).to_string();
        self.value(&name, shown);
    }

    /// `counted` names the value a bare number in a plural stands for.
    fn read(&mut self, tree: &Value, counted: &str) {
        match tree {
            Value::String(text) => self.text.push_str(text),
            Value::Number(_) => self.value(counted, true),
            Value::Array(items) => {
                for item in items {
                    match item.as_array().map(Vec::as_slice) {
                        Some([Value::String(name)]) => self.value(name, true),
                        Some([Value::String(name), Value::String(_), branches]) => {
                            self.value(name, false);
                            self.read(&branches["other"], name);
                        }
                        _ => self.read(item, counted),
                    }
                }
            }
            Value::Object(element) => {
                let mark = element["i"].as_u64().unwrap_or_default();
                if let Some(children) = element.get("c") {
                    self.read(children, counted);
                } else if let Some(choice) = element.get("d") {
                    self.numbered(mark, false);
                    self.read(&choice["b"]["other"], counted);
                } else {
                    self.numbered(mark, true);
                }
            }
            _ => {}
        }
    }
}

fn number(mark: u64, order: &[u64]) -> usize {
    order.iter().position(|known| *known == mark).unwrap_or(0)
}

fn choice(kind: &str, name: &str, branches: &Value, order: &[u64], out: &mut String) {
    out.push(CHOICE);
    out.push_str(match kind {
        "plural" => "p",
        "selectordinal" => "o",
        _ => "s",
    });
    out.push_str(name);
    out.push(NAME_END);
    for (branch, body) in branches.as_object().into_iter().flatten() {
        out.push_str(branch);
        out.push(NAME_END);
        pack(body, order, name, out);
        out.push(BRANCH_END);
    }
    out.push(CHOICE_END);
}

fn pack(tree: &Value, order: &[u64], counted: &str, out: &mut String) {
    match tree {
        Value::String(text) => out.push_str(text),
        Value::Number(_) => {
            out.push(VALUE);
            out.push_str(counted);
            out.push(NAME_END);
        }
        Value::Array(items) => {
            for item in items {
                match item.as_array().map(Vec::as_slice) {
                    Some([Value::String(name)]) => {
                        out.push(VALUE);
                        out.push_str(name);
                        out.push(NAME_END);
                    }
                    Some([Value::String(name), Value::String(kind), branches]) => {
                        choice(kind, name, branches, order, out);
                    }
                    _ => pack(item, order, counted, out),
                }
            }
        }
        Value::Object(element) => {
            let mark = element["i"].as_u64().unwrap_or_default();
            if let Some(children) = element.get("c") {
                out.push(ELEMENT);
                out.push_str(&mark.to_string());
                out.push(NAME_END);
                pack(children, order, counted, out);
                out.push(ELEMENT_END);
            } else if let Some(options) = element.get("d") {
                let name = number(mark, order).to_string();
                choice("select", &name, &options["b"], order, out);
            } else {
                out.push(VALUE);
                out.push_str(&number(mark, order).to_string());
                out.push(NAME_END);
            }
        }
        _ => {}
    }
}

fn load(language: &str) -> Messages {
    let mut all = Messages::new();
    for source in SOURCES {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(source)
            .join(format!("{language}.json"));
        println!("cargo:rerun-if-changed={}", path.display());
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        let messages: Messages = serde_json::from_str(&text).expect("translation file");
        for (id, message) in messages {
            all.entry(id).or_insert(message);
        }
    }
    all
}

/// `{name}` as `{}`.
fn nameless(text: &str) -> String {
    let mut parts = text.split('{');
    let mut out = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        out.push_str("{}");
        out.push_str(part.split_once('}').map_or("", |(_, rest)| rest));
    }
    out
}

/// Where a message is found: by its text, by its text with the names of its values, by its text
/// without any names, and by its own id, for the few English texts that have more than one
/// meaning.
fn places(id: &str, english: &English, taken: &mut HashMap<u64, ()>) -> Vec<u64> {
    let own = u64::from_str_radix(id, 16).expect("message id");
    let mut names = english.names.clone();
    names.sort();
    let named = key(&format!("{}{FIELD}{}", english.text, names.join(",")));
    let nameless = key(&format!("{}{FIELD}", nameless(&english.text)));
    [own, named, key(&english.text), nameless]
        .into_iter()
        .filter(|place| taken.insert(*place, ()).is_none())
        .collect()
}

pub fn write(out: &Path) {
    println!("cargo:rerun-if-changed=build");
    println!("cargo:rerun-if-changed=src/i18n/key.rs");
    let english = load("en");
    let mut taken = HashMap::new();
    let read: BTreeMap<&str, (English, Vec<u64>)> = english
        .iter()
        .map(|(id, tree)| {
            let mut english = English::default();
            english.read(tree, "");
            let places = places(id, &english, &mut taken);
            (id.as_str(), (english, places))
        })
        .collect();
    let record = |places: &[u64], text: &str, all: &mut String| {
        let places: Vec<String> = places.iter().map(|place| format!("{place:x}")).collect();
        all.push_str(&places.join(","));
        all.push(FIELD);
        all.push_str(text);
        all.push(RECORD);
    };

    // English needs its file only for texts that change with a value or carry markup.
    let mut all = String::new();
    for (id, (source, places)) in &read {
        let mut text = String::new();
        pack(&english[*id], &source.order, "", &mut text);
        if text.contains([CHOICE, ELEMENT]) {
            record(places, &text, &mut all);
        }
    }
    std::fs::write(out.join("en.catalog"), &all).expect("write catalog");
    // Every message there is, for the test that keeps the app's texts equal to the web's.
    let known: Vec<String> = read
        .values()
        .flat_map(|(_, places)| places.iter().map(|place| format!("{place:x}")))
        .collect();
    std::fs::write(out.join("known.txt"), known.join("\n")).expect("write known messages");

    for language in LANGUAGES {
        let mut all = String::new();
        for (id, tree) in load(language) {
            let Some((source, places)) = read.get(id.as_str()) else {
                continue;
            };
            let mut text = String::new();
            pack(&tree, &source.order, "", &mut text);
            record(places, &text, &mut all);
        }
        let mut packed =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
        packed.write_all(all.as_bytes()).expect("pack");
        std::fs::write(
            out.join(format!("{language}.catalog")),
            packed.finish().expect("pack"),
        )
        .expect("write catalog");
    }
}
