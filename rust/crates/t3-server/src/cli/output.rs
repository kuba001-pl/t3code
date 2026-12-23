//! What `effect/cli` prints: help, complaints and the version, plain or in colour.

use std::fmt::Write as _;
use std::io::IsTerminal as _;

use unicode_width::UnicodeWidthStr as _;

use super::spec::{Command, Kind, Param, Type};

/// A complaint about the arguments; `kind` groups them in a list.
#[derive(Debug, Clone, PartialEq)]
pub struct CliError {
    kind: &'static str,
    pub message: String,
}

fn did_you_mean(near: &[impl AsRef<str>]) -> String {
    if near.is_empty() {
        return String::new();
    }
    let near: Vec<&str> = near.iter().map(AsRef::as_ref).collect();
    format!("\n\n  Did you mean this?\n    {}", near.join("\n    "))
}

impl CliError {
    pub fn user(message: impl Into<String>) -> Self {
        Self {
            kind: "UserError",
            message: message.into(),
        }
    }

    pub fn unrecognized(flag: &str, path: &[&str], near: &[String]) -> Self {
        Self {
            kind: "UnrecognizedOption",
            message: format!(
                "Unrecognized flag: {flag} in command {}{}",
                path.join(" "),
                did_you_mean(near)
            ),
        }
    }

    pub fn unknown_subcommand(name: &str, path: &[&str], near: &[&str]) -> Self {
        Self {
            kind: "UnknownSubcommand",
            message: format!(
                "Unknown subcommand \"{name}\" for \"{}\"{}",
                path.join(" "),
                did_you_mean(near)
            ),
        }
    }

    pub fn missing(param: &Param) -> Self {
        match param.kind {
            Kind::Flag => Self {
                kind: "MissingOption",
                message: format!("Missing required flag: --{}", param.name),
            },
            Kind::Argument => Self {
                kind: "MissingArgument",
                message: format!("Missing required argument: {}", param.name),
            },
        }
    }

    pub fn invalid(param: &Param, value: &str, expected: &str) -> Self {
        let expected = if expected.starts_with("Expected ") || expected.starts_with("Expected:") {
            expected.to_owned()
        } else {
            format!("Expected: {expected}")
        };
        let name = &param.name;
        Self {
            kind: "InvalidValue",
            message: match (param.kind, value) {
                (Kind::Argument, _) => {
                    format!("Invalid value for argument <{name}>: \"{value}\". {expected}")
                }
                (Kind::Flag, "") => format!("Missing value for flag --{name}. {expected}"),
                (Kind::Flag, _) => {
                    format!("Invalid value for flag --{name}: \"{value}\". {expected}")
                }
            },
        }
    }

    pub fn unexpected(operands: &[String]) -> Self {
        let shown: Vec<String> = operands
            .iter()
            .map(|operand| serde_json::Value::from(&**operand).to_string())
            .collect();
        let plural = if operands.len() == 1 { "" } else { "s" };
        Self {
            kind: "UnexpectedArgument",
            message: format!(
                "Unexpected positional argument{plural}: {}",
                shown.join(", ")
            ),
        }
    }
}

/// `TerminalCapabilities` for one of the output streams' readers.
#[derive(Debug, Clone, Copy)]
pub struct Terminal {
    pub color: bool,
    /// Whether questions can be asked.
    pub prompt: bool,
}

impl Terminal {
    pub fn detect() -> Self {
        let set = |name| std::env::var(name).ok().filter(|value| !value.is_empty());
        if set("TERM").as_deref() == Some("dumb") {
            return Self {
                color: false,
                prompt: false,
            };
        }
        let stdout = std::io::stdout().is_terminal();
        let forced = set("FORCE_COLOR")
            .is_some_and(|value| value != "0" && !value.eq_ignore_ascii_case("false"));
        Self {
            color: set("NO_COLOR").is_none() && (forced || stdout),
            prompt: stdout && std::io::stdin().is_terminal(),
        }
    }

    pub fn paint(self, code: u8, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    fn bold(self, text: &str) -> String {
        self.paint(1, text)
    }
    fn dim(self, text: &str) -> String {
        self.paint(2, text)
    }
    fn green(self, text: &str) -> String {
        self.paint(32, text)
    }
    fn cyan(self, text: &str) -> String {
        self.paint(36, text)
    }
}

/// Rows of `(shown, columns taken, text)`, aligned past the widest first column.
fn table(rows: &[(String, usize, String)], cap: Option<usize>) -> String {
    let widest = rows.iter().map(|(_, width, _)| *width).max().unwrap_or(0) + 4;
    let column = cap.map_or(widest, |cap| widest.min(cap));
    let lines: Vec<String> = rows
        .iter()
        .map(|(left, width, right)| {
            let gap = column.max(width + 1) - width;
            format!("  {left}{}{right}", " ".repeat(gap))
        })
        .collect();
    lines.join("\n")
}

fn flag_rows(flags: &[&Param], terminal: Terminal) -> Vec<(String, usize, String)> {
    flags
        .iter()
        .map(|flag| {
            let mut names = vec![format!("--{}", flag.name)];
            names.extend(flag.aliases.iter().map(|alias| {
                if alias.chars().count() == 1 {
                    format!("-{alias}")
                } else {
                    format!("--{alias}")
                }
            }));
            let plain = names.join(", ");
            let mut width = plain.width();
            let shown: Vec<String> = names.iter().map(|name| terminal.green(name)).collect();
            let mut left = shown.join(", ");
            if flag.shown != "boolean" {
                let _ = write!(left, " {}", terminal.dim(&flag.shown));
                width += 1 + flag.shown.width();
            }
            let mut description = flag.description.clone();
            if flag.kind_of_value == Type::Choice {
                if !description.is_empty() {
                    description.push(' ');
                }
                let _ = write!(description, "(choices: {})", flag.values.join(", "));
            }
            (left, width, description)
        })
        .collect()
}

/// The help of the last command in `path`.
pub fn help(path: &[&'static Command], terminal: Terminal) -> String {
    let command = path.last().expect("at least the root");
    let mut sections = Vec::new();
    if !command.description.is_empty() {
        sections.push(terminal.bold("DESCRIPTION"));
        sections.push(format!("  {}", command.description));
        sections.push(String::new());
    }

    let listed: Vec<&Command> = command
        .subcommands
        .iter()
        .filter(|sub| !sub.unlisted)
        .collect();
    let names: Vec<&str> = path.iter().map(|command| &*command.name).collect();
    let mut usage = names.join(" ");
    if !listed.is_empty() {
        usage.push_str(" <subcommand>");
    }
    usage.push_str(" [flags]");
    for argument in command.arguments() {
        let dots = if argument.variadic.is_some() {
            "..."
        } else {
            ""
        };
        let name = format!("<{}{dots}>", argument.name);
        let _ = if argument.required {
            write!(usage, " {name}")
        } else {
            write!(usage, " [{name}]")
        };
    }
    sections.push(terminal.bold("USAGE"));
    sections.push(format!("  {}", terminal.cyan(&usage)));
    sections.push(String::new());

    let arguments: Vec<_> = command
        .arguments()
        .map(|argument| {
            let dots = if argument.variadic.is_some() {
                "..."
            } else {
                ""
            };
            let name = format!("{}{dots}", argument.name);
            let optional = if argument.required {
                String::new()
            } else {
                terminal.dim(" (optional)")
            };
            (
                format!(
                    "{} {}",
                    terminal.green(&name),
                    terminal.dim(&argument.shown)
                ),
                name.width() + 1 + argument.shown.width(),
                format!("{}{optional}", argument.description),
            )
        })
        .collect();
    if !arguments.is_empty() {
        sections.push(terminal.bold("ARGUMENTS"));
        sections.push(table(&arguments, Some(25)));
        sections.push(String::new());
    }

    let flags: Vec<&Param> = command.flags().filter(|flag| !flag.hidden).collect();
    let globals: Vec<&Param> = super::spec::globals().iter().collect();
    for (title, flags) in [("FLAGS", flags), ("GLOBAL FLAGS", globals)] {
        if !flags.is_empty() {
            sections.push(terminal.bold(title));
            sections.push(table(&flag_rows(&flags, terminal), None));
            sections.push(String::new());
        }
    }

    if !listed.is_empty() {
        let rows: Vec<_> = listed
            .iter()
            .map(|sub| {
                let name = match &sub.alias {
                    Some(alias) => format!("{}, {alias}", sub.name),
                    None => sub.name.clone(),
                };
                let text = sub.short_description.as_ref().unwrap_or(&sub.description);
                (terminal.cyan(&name), name.width(), text.clone())
            })
            .collect();
        sections.push(terminal.bold("SUBCOMMANDS"));
        sections.push(table(&rows, Some(20)));
    }

    if !command.examples.is_empty() {
        sections.push(terminal.bold("EXAMPLES"));
        let mut described_before = false;
        for (index, example) in command.examples.iter().enumerate() {
            if let Some(description) = &example.description {
                if index > 0 {
                    sections.push(String::new());
                }
                sections.push(format!("  {}", terminal.dim(&format!("# {description}"))));
            } else if described_before {
                sections.push(String::new());
            }
            sections.push(format!("  {}", terminal.cyan(&example.command)));
            described_before = example.description.is_some();
        }
        sections.push(String::new());
    }
    if sections.last().is_some_and(String::is_empty) {
        sections.pop();
    }
    sections.join("\n")
}

fn escaped(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        match c {
            '\t' | '\n' | '\r' => out.push(c),
            c if c.is_ascii_control() => {
                let _ = write!(out, "\\x{:02x}", u32::from(c));
            }
            c => out.push(c),
        }
    }
    out
}

pub fn errors(errors: &[CliError], terminal: Terminal) -> String {
    let (bold_red, reset) = if terminal.color {
        ("\x1b[1m\x1b[31m", "\x1b[0m")
    } else {
        ("", "")
    };
    if let [error] = errors {
        return format!(
            "\n{bold_red}ERROR{reset}\n  {}{reset}",
            escaped(&error.message)
        );
    }
    let mut kinds: Vec<&str> = Vec::new();
    for error in errors {
        if !kinds.contains(&error.kind) {
            kinds.push(error.kind);
        }
    }
    let mut out = format!("\n{bold_red}ERRORS{reset}");
    for kind in kinds {
        for error in errors.iter().filter(|error| error.kind == kind) {
            let _ = write!(out, "\n  {}{reset}", escaped(&error.message));
        }
    }
    out
}

pub fn version(terminal: Terminal) -> String {
    format!(
        "{} {}{}",
        terminal.bold("t3"),
        terminal.dim("v"),
        terminal.bold(crate::server_version())
    )
}

/// `Number.toFixed` of a number that is not negative: a tie rounds up.
pub fn fixed(value: f64, digits: usize) -> String {
    // Only a value with exactly one binary digit more than fits can lie half way.
    let scaled = value * (2 << digits) as f64;
    if scaled % 2.0 == 1.0 {
        let power = 10_f64.powi(i32::try_from(digits).unwrap_or(0));
        return format!("{:.digits$}", (value * power).ceil() / power);
    }
    format!("{value:.digits$}")
}
