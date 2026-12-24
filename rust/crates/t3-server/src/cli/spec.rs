//! The command tree, generated from Node's declarations by `rust/scripts/gen-cli.mjs`.

use std::sync::LazyLock;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Command {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "shortDescription")]
    pub short_description: Option<String>,
    pub alias: Option<String>,
    /// Runs, but neither help nor a suggestion names it.
    #[serde(default)]
    pub unlisted: bool,
    #[serde(default)]
    pub examples: Vec<Example>,
    /// In the order their values are checked.
    #[serde(default)]
    pub params: Vec<Param>,
    #[serde(default)]
    pub subcommands: Vec<Command>,
}

#[derive(Debug, Deserialize)]
pub struct Example {
    pub command: String,
    pub description: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Flag,
    Argument,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub enum Type {
    Boolean,
    String,
    Int,
    Choice,
}

/// What a value has to be beyond its type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Check {
    Port,
    Url,
    HttpUrl,
    Duration,
    NonBlank,
    NonNegative,
    Positive,
    #[serde(rename = "upTo500")]
    UpTo500,
}

#[derive(Debug, Deserialize)]
pub struct Variadic {
    #[serde(default)]
    pub min: usize,
}

#[derive(Debug, Deserialize)]
pub struct Param {
    pub kind: Kind,
    pub name: String,
    #[serde(default)]
    pub aliases: Vec<String>,
    #[serde(rename = "type")]
    pub kind_of_value: Type,
    #[serde(default)]
    pub values: Vec<String>,
    /// The type as help shows it.
    pub shown: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub required: bool,
    pub variadic: Option<Variadic>,
    /// The long name that sets a boolean flag to false.
    pub negation: Option<String>,
    pub check: Option<Check>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Tree {
    globals: Vec<Param>,
    tree: Command,
    connect_unavailable: Command,
}

static TREE: LazyLock<Tree> = LazyLock::new(|| {
    let mut tree: Tree =
        serde_json::from_str(include_str!("commands.json")).expect("the generated command tree");
    if !crate::cli::has_connect() {
        let unavailable = std::mem::replace(&mut tree.connect_unavailable, tree.tree.empty());
        for command in &mut tree.tree.subcommands {
            if command.name == "connect" {
                *command = unavailable;
                break;
            }
        }
    }
    tree
});

impl Command {
    fn empty(&self) -> Self {
        Self {
            name: String::new(),
            description: String::new(),
            short_description: None,
            alias: None,
            unlisted: true,
            examples: Vec::new(),
            params: Vec::new(),
            subcommands: Vec::new(),
        }
    }

    pub fn flags(&self) -> impl Iterator<Item = &Param> + Clone {
        self.params.iter().filter(|param| param.kind == Kind::Flag)
    }

    pub fn arguments(&self) -> impl Iterator<Item = &Param> {
        self.params
            .iter()
            .filter(|param| param.kind == Kind::Argument)
    }

    pub fn subcommand(&self, name: &str) -> Option<&Self> {
        self.subcommands
            .iter()
            .find(|command| command.name == name || command.alias.as_deref() == Some(name))
    }
}

pub fn root() -> &'static Command {
    &TREE.tree
}

/// The flags every command takes: `--help`, `--version`, `--wizard`, `--completions` and
/// `--log-level`.
pub fn globals() -> &'static [Param] {
    &TREE.globals
}

/// The completion script for `shell`.
pub fn completions(shell: &str) -> String {
    use std::io::Read as _;
    let mut text = String::new();
    flate2::read::GzDecoder::new(&include_bytes!("completions.json.gz")[..])
        .read_to_string(&mut text)
        .expect("the generated completions");
    let scripts: serde_json::Value =
        serde_json::from_str(&text).expect("the generated completions");
    let tree = if crate::cli::has_connect() {
        "withConnect"
    } else {
        "withoutConnect"
    };
    let shell = match shell {
        "sh" => "bash",
        "pwsh" => "powershell",
        shell => shell,
    };
    scripts[tree][shell].as_str().unwrap_or_default().to_owned()
}
