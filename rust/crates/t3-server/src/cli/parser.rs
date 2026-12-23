//! What `effect/cli` makes of an argument list: which command it names, the texts given for each
//! flag and argument, and every complaint in Node's words and order.

use std::collections::HashMap;

use super::output::CliError;
use super::spec::{Command, Kind, Param, Type};
use super::values::{self, Value};

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Flag {
        name: String,
        long: bool,
        raw: String,
        value: Option<String>,
    },
    Value(String),
}

fn is_negative_number(text: &str) -> bool {
    static PATTERN: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^-(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$").expect("number pattern")
    });
    PATTERN.is_match(text)
}

/// The tokens, and the operands after `--`.
fn lex(args: &[String]) -> (Vec<Token>, Vec<String>) {
    let end = args.iter().position(|arg| arg == "--");
    let trailing = end.map_or_else(Vec::new, |end| args[end + 1..].to_vec());
    let mut tokens = Vec::new();
    for arg in &args[..end.unwrap_or(args.len())] {
        let flag = |name: &str, long, raw: String, value: Option<&str>| Token::Flag {
            name: name.to_owned(),
            long,
            raw,
            value: value.map(str::to_owned),
        };
        if !arg.starts_with('-') || arg == "-" || is_negative_number(arg) {
            tokens.push(Token::Value(arg.clone()));
        } else if let Some(name) = arg.strip_prefix("--") {
            tokens.push(match name.split_once('=') {
                Some(("", _)) => Token::Value(arg.clone()),
                Some((name, value)) => flag(name, true, arg.clone(), Some(value)),
                None => flag(name, true, arg.clone(), None),
            });
        } else {
            let (cluster, value) = match arg[1..].split_once('=') {
                Some((cluster, value)) => (cluster, Some(value)),
                None => (&arg[1..], None),
            };
            let mut letters: Vec<String> = cluster.chars().map(String::from).collect();
            let last = letters.pop().unwrap_or_default();
            for letter in letters {
                tokens.push(flag(&letter, false, format!("-{letter}"), None));
            }
            tokens.push(flag(&last, false, format!("-{last}"), value));
        }
    }
    (tokens, trailing)
}

/// Candidates within two edits of `input`, the nearest ones only.
fn suggest<'a>(input: &str, candidates: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let distance = |other: &str| {
        let (a, b): (Vec<char>, Vec<char>) = (input.chars().collect(), other.chars().collect());
        let mut row: Vec<usize> = (0..=b.len()).collect();
        for (i, from) in a.iter().enumerate() {
            let mut diagonal = std::mem::replace(&mut row[0], i + 1);
            for (j, to) in b.iter().enumerate() {
                let next = (diagonal + usize::from(from != to))
                    .min(row[j] + 1)
                    .min(row[j + 1] + 1);
                diagonal = std::mem::replace(&mut row[j + 1], next);
            }
        }
        row[b.len()]
    };
    let near: Vec<_> = candidates
        .map(|candidate| (distance(candidate), candidate))
        .filter(|(distance, _)| *distance <= 2)
        .collect();
    let least = near.iter().map(|(distance, _)| *distance).min();
    near.into_iter()
        .filter(|(distance, _)| Some(*distance) == least)
        .map(|(_, candidate)| candidate)
        .collect()
}

type Given = HashMap<&'static str, Vec<String>>;

struct Cursor<'a> {
    tokens: &'a [Token],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn new(tokens: &'a [Token]) -> Self {
        Self { tokens, at: 0 }
    }
    fn take(&mut self) -> Option<&'a Token> {
        let token = self.tokens.get(self.at)?;
        self.at += 1;
        Some(token)
    }
    /// The next token when it is a value `wanted` accepts.
    fn take_value(&mut self, wanted: impl Fn(&str) -> bool) -> Option<&'a str> {
        match self.tokens.get(self.at) {
            Some(Token::Value(value)) if wanted(value) => {
                self.at += 1;
                Some(value)
            }
            _ => None,
        }
    }
    fn rest(&self) -> &'a [Token] {
        &self.tokens[self.at..]
    }
}

/// The flag a token names, and whether by its negation.
fn resolve<'p>(
    name: &str,
    long: bool,
    flags: impl Iterator<Item = &'p Param> + Clone,
) -> Option<(&'p Param, bool)> {
    if let Some(flag) = flags.clone().find(|flag| flag.name == name) {
        return Some((flag, false));
    }
    if long
        && let Some(flag) = flags
            .clone()
            .find(|flag| flag.negation.as_deref() == Some(name))
    {
        return Some((flag, true));
    }
    flags
        .into_iter()
        .find(|flag| flag.aliases.iter().any(|alias| alias == name))
        .map(|flag| (flag, false))
}

fn consume(
    cursor: &mut Cursor<'_>,
    raw: &str,
    value: Option<&str>,
    param: &Param,
    negated: bool,
) -> Result<String, CliError> {
    if negated {
        return match value.or_else(|| cursor.take_value(values::is_boolean_literal)) {
            Some(value) => Err(CliError::invalid(
                param,
                value,
                &format!(
                    "omit the value and use {raw} by itself to set --{} to false",
                    param.name
                ),
            )),
            None => Ok("false".into()),
        };
    }
    if let Some(value) = value {
        return Ok(value.to_owned());
    }
    if param.kind_of_value == Type::Boolean {
        let literal = cursor.take_value(values::is_boolean_literal);
        return Ok(literal.unwrap_or("true").to_owned());
    }
    cursor
        .take_value(|_| true)
        .map(str::to_owned)
        .ok_or_else(|| {
            let expected = if param.values.is_empty() {
                param.shown.clone()
            } else {
                param.values.join(" | ")
            };
            CliError::invalid(param, "", &expected)
        })
}

/// Takes the global flags out of `tokens`, wherever they stand. A command's own flag of the same
/// name wins at its level.
fn take_globals(
    tokens: &[Token],
    command: &'static Command,
    globals: &'static [Param],
    given: &mut Given,
    errors: &mut Vec<CliError>,
) -> Vec<Token> {
    let mut cursor = Cursor::new(tokens);
    let mut rest = Vec::new();
    let mut first = true;
    while let Some(token) = cursor.take() {
        let (name, long, raw, value) = match token {
            Token::Flag {
                name,
                long,
                raw,
                value,
            } => (name, *long, raw, value.as_deref()),
            Token::Value(value) => {
                rest.push(token.clone());
                if std::mem::take(&mut first)
                    && let Some(sub) = command.subcommand(value)
                {
                    rest.extend(take_globals(cursor.rest(), sub, globals, given, errors));
                    return rest;
                }
                continue;
            }
        };
        let global = resolve(name, long, globals.iter());
        if let Some((flag, negated)) = resolve(name, long, command.flags())
            && (global.is_none()
                || !first
                || !precedes_subcommand(&cursor, token, flag, negated, command, globals))
        {
            rest.push(token.clone());
            let from = cursor.at;
            let _ = consume(&mut cursor, raw, value, flag, negated);
            rest.extend(cursor.tokens[from..cursor.at].iter().cloned());
            continue;
        }
        match global {
            Some((flag, negated)) => match consume(&mut cursor, raw, value, flag, negated) {
                Ok(text) => given.entry(&flag.name).or_default().push(text),
                Err(error) => errors.push(error),
            },
            None => rest.push(token.clone()),
        }
    }
    rest
}

/// Whether the first value after this flag names a subcommand.
fn precedes_subcommand(
    cursor: &Cursor<'_>,
    token: &Token,
    flag: &Param,
    negated: bool,
    command: &'static Command,
    globals: &'static [Param],
) -> bool {
    let mut cursor = Cursor::new(cursor.rest());
    let skip = |token: &Token, known: Option<(&Param, bool)>, cursor: &mut Cursor<'_>| {
        if let (Token::Flag { raw, value, .. }, Some((flag, negated))) = (token, known) {
            let _ = consume(cursor, raw, value.as_deref(), flag, negated);
        }
    };
    skip(token, Some((flag, negated)), &mut cursor);
    while let Some(token) = cursor.take() {
        match token {
            Token::Value(value) => return command.subcommand(value).is_some(),
            Token::Flag { name, long, .. } => {
                let known = resolve(name, *long, command.flags())
                    .or_else(|| resolve(name, *long, globals.iter()));
                skip(token, known, &mut cursor);
            }
        }
    }
    false
}

/// An argument list taken apart, values not yet checked.
#[derive(Debug)]
pub struct Parsed {
    /// From `t3` to the selected command.
    pub path: Vec<&'static Command>,
    given: Given,
    operands: Vec<String>,
    globals: Given,
    pub global_errors: Vec<CliError>,
    pub errors: Vec<CliError>,
}

pub fn parse(args: &[String]) -> Parsed {
    let (tokens, trailing) = lex(args);
    let mut globals = Given::new();
    let mut global_errors = Vec::new();
    let root = super::spec::root();
    let tokens = take_globals(
        &tokens,
        root,
        super::spec::globals(),
        &mut globals,
        &mut global_errors,
    );
    let mut parsed = Parsed {
        path: vec![root],
        given: Given::new(),
        operands: Vec::new(),
        globals,
        global_errors,
        errors: Vec::new(),
    };
    parsed.scan(&tokens);
    parsed.operands.extend(trailing);
    parsed
}

impl Parsed {
    pub fn command(&self) -> &'static Command {
        self.path.last().expect("at least the root")
    }

    pub fn names(&self) -> Vec<&'static str> {
        self.path.iter().map(|command| &*command.name).collect()
    }

    fn scan(&mut self, tokens: &[Token]) {
        let command = self.command();
        let mut cursor = Cursor::new(tokens);
        while let Some(token) = cursor.take() {
            match token {
                Token::Flag {
                    name,
                    long,
                    raw,
                    value,
                } => match resolve(name, *long, command.flags()) {
                    None => {
                        let error = self.unrecognized(name, *long, command);
                        self.errors.push(error);
                    }
                    Some((flag, negated)) => {
                        match consume(&mut cursor, raw, value.as_deref(), flag, negated) {
                            Ok(text) => self.given.entry(&flag.name).or_default().push(text),
                            Err(error) => self.errors.push(error),
                        }
                    }
                },
                Token::Value(value) => {
                    if self.operands.is_empty() {
                        if let Some(sub) = command.subcommand(value) {
                            self.path.push(sub);
                            let names = self.names();
                            for flag in command.flags() {
                                if self.given.contains_key(&*flag.name) {
                                    self.errors.push(CliError::unrecognized(
                                        &format!("--{}", flag.name),
                                        &names,
                                        &[],
                                    ));
                                }
                            }
                            self.given.clear();
                            return self.scan(cursor.rest());
                        }
                        if command.arguments().next().is_none() && !command.subcommands.is_empty() {
                            let known = command
                                .subcommands
                                .iter()
                                .filter(|sub| !sub.unlisted)
                                .flat_map(|sub| {
                                    [Some(&*sub.name), sub.alias.as_deref()]
                                        .into_iter()
                                        .flatten()
                                });
                            self.errors.push(CliError::unknown_subcommand(
                                value,
                                &self.names(),
                                &suggest(value, known),
                            ));
                        }
                    }
                    self.operands.push(value.clone());
                }
            }
        }
    }

    fn unrecognized(&self, name: &str, long: bool, command: &'static Command) -> CliError {
        let known = command
            .flags()
            .filter(|flag| !flag.hidden)
            .flat_map(|flag| {
                std::iter::once(&*flag.name)
                    .chain(flag.negation.as_deref())
                    .chain(flag.aliases.iter().map(|alias| &**alias))
            });
        let near: Vec<String> = suggest(name, known)
            .into_iter()
            .map(|name| dashed(name))
            .collect();
        let shown = format!("{}{name}", if long { "--" } else { "-" });
        CliError::unrecognized(&shown, &self.names(), &near)
    }

    /// The value of a global flag, when given.
    pub fn global(&self, flag: &'static Param) -> Option<Result<Value, CliError>> {
        let texts = self.globals.get(&*flag.name)?;
        Some(one(flag, texts).map(|value| value.expect("a given flag")))
    }

    /// Checks every value in declared order; the first complaint ends it.
    pub fn values(&self) -> Result<Args, CliError> {
        let mut args = Args(HashMap::new());
        let mut operands = self.operands.as_slice();
        for param in &self.command().params {
            let mut values = Vec::new();
            match (param.kind, &param.variadic) {
                (Kind::Argument, Some(variadic)) => {
                    for text in operands {
                        values.push(
                            values::read(param, text)
                                .map_err(|expected| CliError::invalid(param, text, &expected))?,
                        );
                    }
                    operands = &[];
                    if values.is_empty() && variadic.min > 0 {
                        return Err(CliError::missing(param));
                    }
                }
                (Kind::Argument, None) => match operands.split_first() {
                    Some((text, rest)) => {
                        values.push(
                            values::read(param, text)
                                .map_err(|expected| CliError::invalid(param, text, &expected))?,
                        );
                        operands = rest;
                    }
                    None if param.required => return Err(CliError::missing(param)),
                    None => {}
                },
                (Kind::Flag, variadic) => {
                    let texts = self.given.get(&*param.name).map_or(&[][..], Vec::as_slice);
                    if variadic.is_some() {
                        for text in texts {
                            values.push(
                                values::read(param, text).map_err(|expected| {
                                    CliError::invalid(param, text, &expected)
                                })?,
                            );
                        }
                        if values.is_empty() && param.required {
                            return Err(CliError::missing(param));
                        }
                    } else if let Some(value) = one(param, texts)? {
                        values.push(value);
                    } else if param.required {
                        return Err(CliError::missing(param));
                    }
                }
            }
            args.0.insert((param.kind, &param.name), values);
        }
        if operands.is_empty() {
            Ok(args)
        } else {
            Err(CliError::unexpected(operands))
        }
    }
}

fn dashed(name: &str) -> String {
    if name.chars().count() == 1 {
        format!("-{name}")
    } else {
        format!("--{name}")
    }
}

/// The value of a flag that may be given once.
fn one(param: &Param, texts: &[String]) -> Result<Option<Value>, CliError> {
    match texts {
        [] => Ok(None),
        [text] => values::read(param, text)
            .map(Some)
            .map_err(|expected| CliError::invalid(param, text, &expected)),
        texts => Err(CliError::invalid(
            param,
            &format!("{} occurrences", texts.len()),
            "at most 1 value",
        )),
    }
}

/// The checked values of the selected command.
#[derive(Debug, Default)]
pub struct Args(HashMap<(Kind, &'static str), Vec<Value>>);

impl Args {
    /// The first value of the flag, or else the argument, called `name`.
    fn first(&self, name: &str) -> Option<&Value> {
        let find = |kind| self.0.iter().find(|(key, _)| **key == (kind, name));
        let values = find(Kind::Flag).or_else(|| find(Kind::Argument));
        debug_assert!(values.is_some(), "no parameter named {name}");
        values?.1.first()
    }

    pub fn declares(&self, name: &str) -> bool {
        self.0.keys().any(|(_, known)| *known == name)
    }

    pub fn text(&self, name: &str) -> Option<&str> {
        match self.first(name)? {
            Value::Text(text) => Some(text),
            _ => None,
        }
    }

    pub fn owned(&self, name: &str) -> Option<String> {
        self.text(name).map(str::to_owned)
    }

    /// The argument `name`, when a flag has the same name.
    pub fn argument(&self, name: &str) -> Option<&str> {
        let values = self
            .0
            .iter()
            .find(|(key, _)| **key == (Kind::Argument, name));
        match values?.1.first()? {
            Value::Text(text) => Some(text),
            _ => None,
        }
    }

    pub fn int(&self, name: &str) -> Option<i64> {
        match self.first(name)? {
            Value::Int(number) => Some(*number),
            _ => None,
        }
    }

    pub fn port(&self, name: &str) -> Option<u16> {
        self.int(name).and_then(|port| u16::try_from(port).ok())
    }

    pub fn given_flag(&self, name: &str) -> Option<bool> {
        match self.first(name)? {
            Value::Flag(on) => Some(*on),
            _ => None,
        }
    }

    pub fn flag(&self, name: &str) -> bool {
        self.given_flag(name).unwrap_or(false)
    }

    /// Every value of a flag that may be repeated.
    pub fn all(&self, name: &str) -> Vec<String> {
        let values = self.0.iter().find(|(key, _)| **key == (Kind::Flag, name));
        values
            .into_iter()
            .flat_map(|(_, values)| values)
            .filter_map(|value| match value {
                Value::Text(text) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }
}
