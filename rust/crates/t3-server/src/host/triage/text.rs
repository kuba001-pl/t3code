//! The generated triage text (`apps/server/src/triage/triagePrompt.ts`), byte for byte.

pub const TRIAGE_PROMPT_FILE_NAME: &str = "triage-playbook.md";

/// Identical to `TRIAGE_PLAYBOOK` and `.github/triage/PLAYBOOK.md`.
pub const TRIAGE_PLAYBOOK: &str = include_str!("playbook.md");

/// A clone the server made before the session started, or why it could not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceClone {
    Cloned(Located),
    Cloning(Located),
    Failed {
        server_version: String,
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub directory: String,
    pub reference: String,
    pub commit: String,
    pub server_version: String,
}

pub enum Entry {
    /// `t3 triage`.
    Cli {
        cli_version: String,
        launched_as: String,
    },
    App {
        client: String,
    },
}

pub struct ContextPaths {
    pub state_dir: String,
    pub db_path: String,
    pub settings_path: String,
    pub logs_dir: String,
    pub service_log_path: String,
    pub desktop_backend_log_glob: String,
    pub relay_client_log_path: String,
    pub server_trace_path: String,
    pub provider_event_log_path: String,
    pub terminal_logs_dir: String,
    pub provider_status_cache_dir: String,
    pub secrets_dir: String,
    pub source_cache_dir: String,
}

pub struct ContextInput<'a> {
    pub generated_at: &'a str,
    pub entry: &'a Entry,
    pub os: &'a str,
    pub node_version: &'a str,
    pub server: &'a str,
    pub source_clone: Option<&'a SourceClone>,
    pub paths: &'a ContextPaths,
}

/// `serializeComposerFileLink` for the absolute paths the server writes: a rooted path never
/// needs the `./` prefix.
pub fn serialize_composer_file_link(path: &str) -> String {
    let basename = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let rooted = path.starts_with(['/', '\\'])
        || matches!(path.as_bytes(), [d, b':', b'/' | b'\\', ..] if d.is_ascii_alphabetic());
    let prefix = if rooted { "" } else { "./" };
    format!(
        "[{}]({prefix}{})",
        escape_label(basename),
        encode_destination(path)
    )
}

fn escape_label(label: &str) -> String {
    let mut out = String::with_capacity(label.len());
    for ch in label.chars() {
        match ch {
            '[' => out.push_str("&#91;"),
            ']' => out.push_str("&#93;"),
            '\\' | '*' | '_' | '~' | '&' | '`' | '<' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// JS `encodeURI`, then the extra escapes `encodeMarkdownLinkDestination` adds.
fn encode_destination(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        let keep = byte.is_ascii_alphanumeric() || b";,/?:@&=+$-_.!~*'()#".contains(&byte);
        match byte {
            b'(' => out.push_str("%28"),
            b')' => out.push_str("%29"),
            b'&' => out.push_str("%26"),
            b'#' => out.push_str("%23"),
            b'?' => out.push_str("%3F"),
            _ if keep => out.push(char::from(byte)),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

pub fn build_app_prompt(prompt_file_path: &str) -> String {
    format!(
        "Read {} and follow it. ",
        serialize_composer_file_link(prompt_file_path)
    )
}

/// What `t3 triage` hands the agent it starts: the playbook's file, not its text, which would be
/// a very long argument.
pub fn build_launch_prompt(prompt_file_path: &str) -> String {
    format!(
        "Read the file \"{prompt_file_path}\" and follow its instructions exactly: it is your T3 Code triage playbook, and it starts with asking the user what went wrong."
    )
}

pub fn build_seed_prompt(context_file_path: &str, entry: &Entry) -> String {
    let (how, follow) = match entry {
        Entry::Cli { .. } => (
            "with `t3 triage`",
            "Follow the playbook below, starting by asking the user what went wrong.",
        ),
        Entry::App { .. } => (
            "from the T3 Code app",
            "Follow the playbook below. The message that sent you here may already describe what went wrong; if it does not, start by asking.",
        ),
    };
    format!(
        "A T3 Code user is having a problem with their install and started this session {how}.\n\nMachine facts (versions, OS, paths, server liveness) are in the triage context file:\n\n    {context_file_path}\n\n{follow}\n\n---\n\n{TRIAGE_PLAYBOOK}"
    )
}

const IN_APP_SECTION: &str = "
## This session runs inside T3 Code

You are a thread inside the T3 Code server described above. Stopping,
restarting, or killing that server, its service, or the desktop app ends this
session. When a fix needs one of those, give the user the exact steps and let
them do it. The database is in use by that server: read it, never lock it.
";

fn source_section(clone: &SourceClone) -> String {
    let (cloned, located) = match clone {
        SourceClone::Failed {
            server_version,
            reason,
        } => {
            return format!(
                "\n## Source\n\nThe server could not clone the source for its version ({server_version}): {reason}\nClone it as step 4 describes.\n"
            );
        }
        SourceClone::Cloned(located) => (true, located),
        SourceClone::Cloning(located) => (false, located),
    };
    let verb = if cloned {
        "The server cloned"
    } else {
        "The server is cloning"
    };
    let version = &located.server_version;
    let what = if located.reference == "main" {
        format!("main, since its version ({version}) has no release tag")
    } else {
        format!("the source for its own version ({version})")
    };
    let wait = if cloned {
        ""
    } else {
        "\nThe folder appears only when the clone is complete. Wait for it instead of\ncloning again. If it has not appeared after a few minutes, clone as step 4\ndescribes.\n"
    };
    let Located {
        directory,
        reference,
        commit,
        ..
    } = located;
    format!(
        "\n## Source\n\n{verb} {what}:\n\n    {directory}  ({reference}, commit {commit})\n{wait}\nUse it when the bug happened on this server's build. When it happened on another\nbuild, clone that version as step 4 describes.\n"
    )
}

pub fn build_context(input: &ContextInput<'_>) -> String {
    let (generated_by, before, after) = match input.entry {
        Entry::Cli {
            cli_version,
            launched_as,
        } => (
            "`t3 triage`",
            format!(
                "- Triage CLI version: {cli_version} (the `t3` that ran this command; the bug may have happened on another build)"
            ),
            Some(format!("- CLI launched as: {launched_as}")),
        ),
        Entry::App { client } => (
            "the T3 Code app",
            format!(
                "- Started from: {client} (the client the user pressed \"Triage an issue\" in; the bug may have happened on another device)"
            ),
            None,
        ),
    };
    let after = after.map(|line| format!("{line}\n")).unwrap_or_default();
    let in_app = if matches!(input.entry, Entry::App { .. }) {
        IN_APP_SECTION
    } else {
        ""
    };
    let source = input.source_clone.map(source_section).unwrap_or_default();
    let ContextInput {
        generated_at,
        os,
        node_version,
        server,
        paths,
        ..
    } = input;
    let ContextPaths {
        state_dir,
        db_path,
        settings_path,
        logs_dir,
        service_log_path,
        desktop_backend_log_glob,
        relay_client_log_path,
        server_trace_path,
        provider_event_log_path,
        terminal_logs_dir,
        provider_status_cache_dir,
        secrets_dir,
        source_cache_dir,
    } = paths;
    format!(
        "# T3 Code triage context

Generated by {generated_by} at {generated_at}.

{before}
- OS: {os}
- Node: {node_version}
{after}- Server process: {server}
- Repo: https://github.com/pingdotgg/t3code
{in_app}{source}
## Paths

- State dir: {state_dir}
- Database (SQLite; write only with the user's explicit permission): {db_path}
- Settings: {settings_path}
- Logs dir: {logs_dir}
- Service log (systemd/launchd service installs only): {service_log_path}
- Desktop backend logs (glob; one file per backend plus rotated copies; written only when a backend crashes or fails to start): {desktop_backend_log_glob}
- T3 Connect tunnel log (ndjson; what the server logged about its cloudflared connector, with rotated copies `.1` and `.2`): {relay_client_log_path}
- Server trace (ndjson): {server_trace_path}
- Provider event log: {provider_event_log_path}
- Terminal logs: {terminal_logs_dir}
- Provider status cache: {provider_status_cache_dir}
- Secrets dir (NEVER read this): {secrets_dir}
- Source cache dir (clone the repo here): {source_cache_dir}
"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> ContextPaths {
        ContextPaths {
            state_dir: "/h/.t3/userdata".into(),
            db_path: "/h/.t3/userdata/statev2.sqlite".into(),
            settings_path: "/h/.t3/userdata/settings.json".into(),
            logs_dir: "/h/.t3/userdata/logs".into(),
            service_log_path: "/h/.t3/userdata/logs/boot-service.log".into(),
            desktop_backend_log_glob: "/h/.t3/userdata/logs/server-child*.log*".into(),
            relay_client_log_path: "/h/.t3/userdata/logs/relay-client.ndjson".into(),
            server_trace_path: "/h/.t3/userdata/logs/server.trace.ndjson".into(),
            provider_event_log_path: "/h/.t3/userdata/logs/provider/events.log".into(),
            terminal_logs_dir: "/h/.t3/userdata/logs/terminals".into(),
            provider_status_cache_dir: "/h/.t3/caches".into(),
            secrets_dir: "/h/.t3/userdata/secrets".into(),
            source_cache_dir: "/h/.t3/source".into(),
        }
    }

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn context(entry: &Entry, clone: Option<&SourceClone>) -> String {
        build_context(&ContextInput {
            generated_at: "2026-12-14T10:11:12.123Z",
            entry,
            os: "linux x64 (6.1.0)",
            node_version: "v24.0.0",
            server: "running (pid 42, version 0.0.9); this session runs inside it",
            source_clone: clone,
            paths: &paths(),
        })
    }

    fn app() -> Entry {
        Entry::App {
            client: "T3 Code version 1.2.3 on macOS in Safari".into(),
        }
    }

    fn located(reference: &str, version: &str) -> Located {
        Located {
            directory: format!("/h/.t3/source/{SHA}"),
            reference: reference.into(),
            commit: SHA.into(),
            server_version: version.into(),
        }
    }

    #[test]
    fn context_matches_node() {
        assert_eq!(
            context(&app(), None),
            include_str!("fixtures/context_none.txt")
        );
        assert_eq!(
            context(
                &app(),
                Some(&SourceClone::Cloning(located("v0.0.9", "0.0.9")))
            ),
            include_str!("fixtures/context_cloning.txt")
        );
        assert_eq!(
            context(
                &app(),
                Some(&SourceClone::Cloned(located("main", "0.0.9-rust")))
            ),
            include_str!("fixtures/context_cloned_main.txt")
        );
        assert_eq!(
            context(
                &app(),
                Some(&SourceClone::Failed {
                    server_version: "0.0.9".into(),
                    reason: "the repository listed neither the release tag nor main.".into(),
                })
            ),
            include_str!("fixtures/context_failed.txt")
        );
        let cli = Entry::Cli {
            cli_version: "0.0.8".into(),
            launched_as: "npx t3 triage".into(),
        };
        assert_eq!(
            context(&cli, None),
            include_str!("fixtures/context_cli.txt")
        );
    }

    #[test]
    fn prompts_match_node() {
        assert_eq!(
            build_seed_prompt("/h/.t3/userdata/triage/x/context.md", &app()),
            include_str!("fixtures/seed_app.txt")
        );
        assert_eq!(
            build_app_prompt("/h/.t3/userdata/triage/2026-12-14T10-11-12-123Z/triage-playbook.md"),
            include_str!("fixtures/app_prompt.txt")
        );
        assert_eq!(
            serialize_composer_file_link("/h/my (odd) dir/é#x&y?z\\q/triage_[play].md"),
            include_str!("fixtures/link_odd.txt")
        );
    }
}
