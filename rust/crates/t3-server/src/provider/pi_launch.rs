//! How T3 launches Pi (`packages/provider-pi/src/server/mcpInjection.ts`): the user's launch
//! arguments checked against the flags T3 controls, T3's Pi extension written to the cache, and
//! the `--mode rpc` argv and environment for sessions and status probes.

use std::path::{Path, PathBuf};

use crate::mcp::sessions::McpProviderSessionConfig;

/// `PI_T3_MCP_EXTENSION_SOURCE`, generated from `mcpExtensionSource.ts`.
const EXTENSION_SOURCE: &str = include_str!("pi_t3_mcp_extension.ts");
const EXTENSION_FILENAME: &str = "pi-t3-mcp-extension.ts";

const T3_MCP_URL_ENV: &str = "T3_MCP_URL";
const T3_MCP_BEARER_ENV: &str = "T3_MCP_BEARER_TOKEN";
const T3_MCP_BROWSER_TOOLS_ENV: &str = "T3_MCP_BROWSER_TOOLS";
const T3_PI_RUNTIME_MODE_ENV: &str = "T3_PI_RUNTIME_MODE";
const T3_PI_MCP_EXTENSION_PATH_ENV: &str = "T3_PI_MCP_EXTENSION_PATH";

const RESERVED: &[&str] = &[
    "--continue",
    "-c",
    "--export",
    "--fork",
    "--help",
    "-h",
    "--list-models",
    "--mode",
    "--no-session",
    "--print",
    "-p",
    "--resume",
    "-r",
    "--session",
    "--session-id",
    "--version",
    "-v",
];

/// `PI_ARGUMENTS_WITH_VALUES`.
pub const WITH_VALUES: &[&str] = &[
    "--api-key",
    "--append-system-prompt",
    "--exclude-tools",
    "-xt",
    "--extension",
    "-e",
    "--model",
    "--models",
    "--name",
    "-n",
    "--prompt-template",
    "--provider",
    "--session-dir",
    "--skill",
    "--system-prompt",
    "--theme",
    "--thinking",
    "--tools",
    "-t",
    "--tui-mode",
    "--use-theme",
];

const WITHOUT_VALUES: &[&str] = &[
    "--approve",
    "-a",
    "--no-approve",
    "-na",
    "--no-builtin-tools",
    "-nbt",
    "--no-context-files",
    "-nc",
    "--no-extensions",
    "-ne",
    "--no-mcp",
    "--no-prompt-templates",
    "-np",
    "--no-skills",
    "-ns",
    "--no-themes",
    "--no-tools",
    "-nt",
    "--offline",
    "--verbose",
];

/// `trimUnescapedCliArgEdges`: a trailing backslash-escaped space stays part of the last argument.
pub fn trim_unescaped_cli_arg_edges(launch_args: &str) -> &str {
    let start = launch_args.trim_start();
    let trimmed = start.trim_end();
    if trimmed.len() < start.len() && trimmed.ends_with('\\') {
        let end = trimmed.len()
            + start[trimmed.len()..]
                .chars()
                .next()
                .map_or(0, char::len_utf8);
        &start[..end]
    } else {
        trimmed
    }
}

/// `tokenizeCliArgs`: shell-like words with single and double quotes and backslash escapes.
pub fn tokenize_cli_args(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut quoted = false;
    let mut index = 0;
    while index < chars.len() {
        let char = chars[index];
        if let Some(open) = quote {
            if char == open {
                quote = None;
                quoted = true;
            } else if char == '\\' && open == '"' {
                match chars.get(index + 1) {
                    Some(next @ ('"' | '\\' | '$' | '`')) => {
                        current.push(*next);
                        index += 1;
                    }
                    _ => current.push(char),
                }
            } else {
                current.push(char);
            }
            index += 1;
            continue;
        }
        if char == '\'' || char == '"' {
            quote = Some(char);
            quoted = true;
        } else if matches!(char, ' ' | '\t' | '\n' | '\r' | '\x0c' | '\x0b') {
            if !current.is_empty() || quoted {
                tokens.push(std::mem::take(&mut current));
                quoted = false;
            }
        } else if char == '\\' {
            match chars.get(index + 1) {
                Some(next) if next.is_whitespace() || *next == '\'' || *next == '"' => {
                    current.push(*next);
                    index += 1;
                }
                _ => current.push(char),
            }
        } else {
            current.push(char);
        }
        index += 1;
    }
    if !current.is_empty() || quoted {
        tokens.push(current);
    }
    tokens
}

fn reserved_argument(arg: &str) -> Option<&'static str> {
    RESERVED.iter().copied().find(|reserved| {
        arg == *reserved
            || (reserved.starts_with("--")
                && arg
                    .strip_prefix(reserved)
                    .is_some_and(|rest| rest.starts_with('=')))
    })
}

/// `resolvePiLaunchArgs`: the instance's `launchArgs`, or why T3 refuses them.
pub fn resolve_launch_args(launch_args: &str) -> Result<Vec<String>, String> {
    let args: Vec<String> = tokenize_cli_args(trim_unescaped_cli_arg_edges(launch_args))
        .into_iter()
        .flat_map(|arg| match arg.find('=') {
            Some(at) if at > 0 && WITH_VALUES.contains(&&arg[..at]) => {
                vec![arg[..at].to_owned(), arg[at + 1..].to_owned()]
            }
            _ => vec![arg],
        })
        .collect();
    let (mut has_provider, mut has_model) = (false, false);
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if let Some(reserved) = reserved_argument(arg) {
            return Err(format!(
                "Pi launch argument '{reserved}' is controlled by T3 Code and cannot be overridden."
            ));
        }
        if arg == "--" {
            return Err("Pi launch arguments cannot include positional prompts.".into());
        }
        if WITH_VALUES.contains(&arg) {
            if index + 1 >= args.len() {
                return Err(format!("Pi launch argument '{arg}' requires a value."));
            }
            has_provider |= arg == "--provider";
            has_model |= arg == "--model";
            index += 2;
            continue;
        }
        if WITHOUT_VALUES.contains(&arg) || (arg.starts_with("--") && arg.contains('=')) {
            index += 1;
            continue;
        }
        if arg.starts_with("--") {
            if args
                .get(index + 1)
                .is_some_and(|next| !next.starts_with('-') && !next.starts_with('@'))
            {
                index += 1;
            }
            index += 1;
            continue;
        }
        if arg.starts_with('-') {
            return Err(format!(
                "Pi launch argument '{arg}' is not supported by T3 Code."
            ));
        }
        return Err(format!(
            "Pi launch arguments cannot include positional prompt '{arg}'."
        ));
    }
    if has_provider && !has_model {
        return Err("Pi launch argument '--provider' requires '--model'.".into());
    }
    Ok(args)
}

/// `materializePiT3McpExtension`: T3's extension in the provider cache, rewritten when stale.
pub fn materialize_extension(cache_dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(cache_dir)?;
    let dest = cache_dir.join(EXTENSION_FILENAME);
    if std::fs::read_to_string(&dest).ok().as_deref() != Some(EXTENSION_SOURCE) {
        let staging = tempfile::Builder::new()
            .prefix(".pi-extension-")
            .tempdir_in(cache_dir)?;
        let staged = staging.path().join(EXTENSION_FILENAME);
        std::fs::write(&staged, EXTENSION_SOURCE)?;
        std::fs::rename(&staged, &dest)?;
    }
    Ok(dest)
}

fn normalized(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
}

/// How one Pi process starts (`buildPiRpcLaunch`'s input).
#[derive(Default)]
pub struct RpcLaunch<'a> {
    pub launch_args: &'a [String],
    pub mcp: Option<&'a McpProviderSessionConfig>,
    pub extension_path: Option<&'a str>,
    pub session_path: Option<&'a str>,
    pub ephemeral: bool,
    pub short_lived: bool,
    pub disable_extensions: bool,
    pub disable_tools: bool,
    pub runtime_mode: Option<&'a str>,
}

/// The argv, the variables set and the variables removed from the inherited environment.
pub struct Built {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub env_remove: Vec<&'static str>,
}

impl RpcLaunch<'_> {
    pub fn build(&self) -> Built {
        let has_extension = !self.disable_extensions && self.extension_path.is_some();
        let has_mcp = has_extension && self.mcp.is_some();
        let mut launch: Vec<String> = Vec::new();
        let mut index = 0;
        let source = self.launch_args;
        while index < source.len() {
            let arg = source[index].as_str();
            if self.disable_extensions {
                if arg == "--extension" || arg == "-e" {
                    index += 2;
                    continue;
                }
                if arg.starts_with("--extension=") || arg.starts_with("-e=") {
                    index += 1;
                    continue;
                }
            }
            launch.push(arg.to_owned());
            index += 1;
        }
        if self.disable_tools {
            let mut kept = Vec::new();
            let mut index = 0;
            while index < launch.len() {
                let arg = launch[index].as_str();
                if matches!(arg, "--tools" | "-t" | "--exclude-tools" | "-xt") {
                    index += 2;
                    continue;
                }
                let dropped = matches!(arg, "--no-tools" | "-nt" | "--no-builtin-tools" | "-nbt")
                    || ["--tools=", "-t=", "--exclude-tools=", "-xt="]
                        .iter()
                        .any(|prefix| arg.starts_with(prefix));
                if !dropped {
                    kept.push(arg.to_owned());
                }
                index += 1;
            }
            launch = kept;
        }
        let mut args = vec!["--mode".to_owned(), "rpc".to_owned()];
        if self.ephemeral {
            args.push("--no-session".into());
        } else if let Some(session) = self.session_path {
            args.extend(["--session".into(), session.to_owned()]);
        }
        let offline_given = launch.iter().any(|arg| arg == "--offline");
        args.extend(launch);
        if self.short_lived && !offline_given {
            args.push("--offline".into());
        }
        if self.disable_extensions {
            args.push("--no-extensions".into());
        }
        if self.disable_tools {
            args.push("--no-tools".into());
        }
        if let (true, Some(extension)) = (has_extension, self.extension_path) {
            let wanted = normalized(extension);
            let mut explicit = false;
            let mut index = 0;
            while index < args.len() {
                if (args[index] == "--extension" || args[index] == "-e")
                    && args
                        .get(index + 1)
                        .is_some_and(|configured| normalized(configured) == wanted)
                {
                    explicit = true;
                }
                index += 1;
            }
            if !explicit {
                args.extend(["--extension".into(), extension.to_owned()]);
            }
        }
        let mut env = Vec::new();
        if let (true, Some(extension)) = (has_extension, self.extension_path) {
            env.push((
                T3_PI_MCP_EXTENSION_PATH_ENV.to_owned(),
                extension.to_owned(),
            ));
            if let Some(mode) = self.runtime_mode {
                let mode = if mode == "auto" {
                    "approval-required"
                } else {
                    mode
                };
                env.push((T3_PI_RUNTIME_MODE_ENV.to_owned(), mode.to_owned()));
            }
        }
        if let (true, Some(mcp)) = (has_mcp, self.mcp) {
            env.push((T3_MCP_URL_ENV.to_owned(), mcp.endpoint.clone()));
            let browser = mcp.capabilities.iter().any(|c| c == "preview");
            env.push((
                T3_MCP_BROWSER_TOOLS_ENV.to_owned(),
                if browser { "1" } else { "0" }.to_owned(),
            ));
            let header = &mcp.authorization_header;
            env.push((
                T3_MCP_BEARER_ENV.to_owned(),
                header.strip_prefix("Bearer ").unwrap_or(header).to_owned(),
            ));
        }
        Built {
            args,
            env,
            env_remove: vec![
                T3_MCP_URL_ENV,
                T3_MCP_BEARER_ENV,
                T3_MCP_BROWSER_TOOLS_ENV,
                T3_PI_MCP_EXTENSION_PATH_ENV,
            ],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_args_split_like_the_shell() {
        assert_eq!(
            tokenize_cli_args(r#"--provider openrouter --name "a b" 'c d' e\ f"#),
            vec!["--provider", "openrouter", "--name", "a b", "c d", "e f"]
        );
        assert_eq!(trim_unescaped_cli_arg_edges("  --x a\\  "), "--x a\\ ");
    }

    #[test]
    fn reserved_and_positional_arguments_are_refused() {
        assert!(
            resolve_launch_args("--session x")
                .unwrap_err()
                .contains("'--session' is controlled by T3 Code")
        );
        assert!(
            resolve_launch_args("hello")
                .unwrap_err()
                .contains("positional prompt 'hello'")
        );
        assert!(
            resolve_launch_args("--provider x")
                .unwrap_err()
                .contains("requires '--model'")
        );
        assert_eq!(
            resolve_launch_args("--model=a/b --approve").unwrap(),
            vec!["--model", "a/b", "--approve"]
        );
    }

    #[test]
    fn probes_drop_extensions_and_tools() {
        let args: Vec<String> = ["--extension", "x.ts", "--tools", "read", "--approve"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        let built = RpcLaunch {
            launch_args: &args,
            ephemeral: true,
            short_lived: true,
            disable_extensions: true,
            disable_tools: true,
            ..Default::default()
        }
        .build();
        assert_eq!(
            built.args,
            vec![
                "--mode",
                "rpc",
                "--no-session",
                "--approve",
                "--offline",
                "--no-extensions",
                "--no-tools"
            ]
        );
    }
}
