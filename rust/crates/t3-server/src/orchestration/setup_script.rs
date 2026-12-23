//! A thread's project scripts (`ProjectSetupScriptRunner.runForThread`): the one marked
//! `runOnWorktreeCreate` in its `setup-<id>` terminal, the one marked `runOnSettle` in a terminal
//! of its own. An observed command is wrapped so the shell prints a sentinel with its exit code.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, oneshot};

use super::engine::Engine;
use crate::workspace::task_folders::{Asker, ProjectCommands};
use crate::workspace::worktree_setup::Setup;

const SENTINEL_PREFIX: &str = "__T3_SETUP_DONE__";
const OUTPUT_LINE_MAX: usize = 400;
const PARTIAL_LINE_MAX: usize = 4_096;
const POSIX_MAX_LINE_BYTES: usize = 1_023;
const POSIX_APPEND: &str = "__t3_command=\"$__t3_command\"";
const BRACKETED_PASTE_ON: &str = "\x1b[?2004h";
const BRACKETED_PASTE_OFF: &str = "\x1b[?2004l";
const SHELL_QUIET_FALLBACK: Duration = Duration::from_secs(3);
/// A shell with an empty prompt never prints one.
const PROMPT_WAIT: Duration = Duration::from_secs(1);

/// Whether a link below full access started the thread. A project's own commands never run for
/// such work, and an unreadable origin counts as an error rather than as nobody's.
pub fn started_by_fenced_link(
    connection: &rusqlite::Connection,
    thread_id: &str,
) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension as _;
    let origin: Option<Option<String>> = connection
        .query_row(
            "SELECT json_extract(payload_json, '$.linkOrigin')
             FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
            [thread_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(origin
        .flatten()
        .and_then(|origin| serde_json::from_str::<Value>(&origin).ok())
        .is_some_and(|origin| crate::mcp::tools::access::is_fenced(&origin)))
}

/// `resolveProjectScripts`: the project's scripts as settings override them.
pub fn resolve_scripts(
    settings: &Map<String, Value>,
    project_id: &str,
    scripts: &Value,
) -> Vec<Value> {
    let defaults = || {
        settings
            .get("defaultProjectScripts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    if let Some(over) = settings
        .get("projectSettingsOverrides")
        .and_then(|o| o.get(project_id))
        .and_then(|o| o.get("defaultProjectScripts"))
        .and_then(Value::as_array)
    {
        return over.clone();
    }
    if settings.get("projectSettingsFolded") == Some(&json!(true)) {
        return defaults();
    }
    match settings
        .get("projectScriptOverrides")
        .and_then(|o| o.get(project_id))
    {
        Some(Value::Null) => defaults(),
        Some(Value::Array(legacy)) => legacy.clone(),
        _ => match scripts.as_array() {
            Some(own) if !own.is_empty() => own.clone(),
            _ => defaults(),
        },
    }
}

/// `setupProjectScript`.
pub fn setup_script(scripts: &[Value]) -> Option<Value> {
    scripts
        .iter()
        .find(|script| script["runOnWorktreeCreate"] == json!(true))
        .cloned()
}

/// `settleProjectScript`.
pub fn settle_script(scripts: &[Value]) -> Option<Value> {
    scripts
        .iter()
        .find(|script| script["runOnSettle"] == json!(true))
        .cloned()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CompletionShell {
    Posix,
    Fish,
    Nushell,
    PowerShell,
}

/// `resolveCompletionShell`: cmd has no wrapper, so its scripts run unobserved.
fn completion_shell(shell: &str) -> Option<CompletionShell> {
    let name = shell
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(shell)
        .to_lowercase();
    let name = name.trim_end_matches(".exe");
    match name {
        "cmd" => None,
        "fish" => Some(CompletionShell::Fish),
        "nu" => Some(CompletionShell::Nushell),
        "pwsh" | "powershell" => Some(CompletionShell::PowerShell),
        _ => Some(CompletionShell::Posix),
    }
}

/// `encodePosixScript`.
fn encode_posix(text: &str) -> String {
    let mut encoded = String::new();
    for c in text.chars() {
        let code = c as u32;
        if c == '\'' {
            encoded.push_str("'\\''");
        } else if c == '\\' || code <= 0x1f || code == 0x7f {
            encoded.push_str(&format!("\\0{code:03o}"));
        } else {
            encoded.push(c);
        }
    }
    encoded
}

/// `wrapPosixCommand`: every submitted line is a complete command.
fn wrap_posix(command: &str, sentinel: &str) -> String {
    let normalized = command.replace("\r\n", "\n");
    let evaluate = |payload: &str| {
        format!(
            "( __t3_command=$(printf '%b_' {payload}); eval \"${{__t3_command%_}}\" ); printf '\\n{sentinel}%s\\n' \"$?\""
        )
    };
    let inline = evaluate(&format!("'{}'", encode_posix(&normalized)));
    if format!(" {inline}\r").len() <= POSIX_MAX_LINE_BYTES {
        return inline;
    }
    let max_chunk = POSIX_MAX_LINE_BYTES - format!(" {POSIX_APPEND}''\r").len();
    let mut lines = Vec::new();
    let mut prefix = "__t3_command=";
    let mut chunk = String::new();
    for c in normalized.chars() {
        let encoded = encode_posix(&c.to_string());
        if chunk.len() + encoded.len() > max_chunk {
            lines.push(format!("{prefix}'{chunk}'"));
            prefix = POSIX_APPEND;
            chunk.clear();
        }
        chunk.push_str(&encoded);
    }
    lines.push(format!("{prefix}'{chunk}'"));
    lines.push(format!(
        "{}; unset __t3_command",
        evaluate("\"$__t3_command\"")
    ));
    lines.join("\r ")
}

fn wrap(command: &str, shell: CompletionShell, sentinel: &str) -> String {
    match shell {
        CompletionShell::Posix => wrap_posix(command, sentinel),
        CompletionShell::Fish => {
            let body = command.replace("\r\n", "\r").replace('\n', "\r");
            format!("begin\r{body}\rend; printf '\\n{sentinel}%s\\n' $status")
        }
        CompletionShell::PowerShell => {
            let body = command.replace("\r\n", "\r").replace('\n', "\r");
            format!(
                "$global:LASTEXITCODE = $null; & {{\r{body}\r}}; if ($null -ne $LASTEXITCODE) {{ $__t3c = $LASTEXITCODE }} elseif ($?) {{ $__t3c = 0 }} else {{ $__t3c = 1 }}; Write-Host \"{sentinel}$__t3c\""
            )
        }
        CompletionShell::Nushell => wrap_nushell(command, sentinel),
    }
}

/// Nu resolves imports before running cd, so the script is sourced from a file in the worktree.
fn wrap_nushell(command: &str, sentinel: &str) -> String {
    let mut escaped = String::new();
    for c in command.chars() {
        match c {
            '"' | '\\' => {
                escaped.push('\\');
                escaped.push(c);
            }
            c if (c as u32) <= 0x1f => escaped.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => escaped.push(c),
        }
    }
    [
        "$env.LAST_EXIT_CODE = 0".to_owned(),
        "let __t3f = try { mktemp --tmpdir-path $env.T3CODE_WORKTREE_PATH --suffix .nu .t3-setup-XXXXXXXX } catch {|e| print -e $e.msg; null }".to_owned(),
        format!("if $__t3f == null {{ $env.LAST_EXIT_CODE = 1 }} else {{ try {{ [$\"rm --permanent ($__t3f | to nuon)\" \"{escaped}\"] | str join (char newline) | save --force --raw $__t3f; ^$nu.current-exe --login --commands $\"cd $env.T3CODE_WORKTREE_PATH; source ($__t3f | to nuon)\" }} catch {{|e| if $e != null and $e.exit_code? == null {{ print -e $e.msg }}; if $env.LAST_EXIT_CODE == 0 {{ $env.LAST_EXIT_CODE = 1 }} }} }}"),
        "let __t3c = $env.LAST_EXIT_CODE".to_owned(),
        "try { if $__t3f != null and ($__t3f | path exists) { rm --permanent $__t3f } } catch {|e| print -e $e.msg }".to_owned(),
        format!("print $\"\\n{sentinel}($__t3c)\""),
    ]
    .join("; ")
}

static CONTROL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b(?:\[[0-?]*[ -/]*|\][^\x07\x1b]*\x1b?|[ -/]*)$|\x1b[ -/]*[0-~]")
        .expect("valid regex")
});
static CONTROL_CHARS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]").expect("valid regex"));

/// `stripTerminalControl`.
fn strip_control(text: &str) -> String {
    CONTROL_CHARS
        .replace_all(&CONTROL.replace_all(text, ""), "")
        .into_owned()
}

fn cut(text: &str, max: usize) -> String {
    let mut out = String::new();
    let mut units = 0;
    for c in text.chars() {
        if units + c.len_utf16() > max {
            break;
        }
        units += c.len_utf16();
        out.push(c);
    }
    out
}

/// `lineEditorReading`.
fn line_editor_reading(text: &str, previous: bool) -> bool {
    match (
        text.rfind(BRACKETED_PASTE_ON),
        text.rfind(BRACKETED_PASTE_OFF),
    ) {
        (None, None) => previous,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (Some(on), Some(off)) => on > off,
    }
}

/// What a script's terminal has shown: its output lines, its exit, and whether its shell reads.
struct Output {
    lines: Option<mpsc::UnboundedSender<String>>,
    sentinel: String,
    exit_code: Regex,
    /// The shell echoes typed input; lines ending with these are the wrapper, not output.
    echoed: Vec<String>,
    buffer: String,
    carry: String,
    reading: bool,
    line_editor: bool,
    busy: bool,
    exited: bool,
    /// Set once the script ended, with the exit code if it reported one.
    ended: Option<Option<i64>>,
    /// Closing before the prompt is redrawn would take the redraw for activity.
    prompt_returned: bool,
}

impl Output {
    fn event(&mut self, event: &Value) {
        match event["type"].as_str() {
            Some("activity") => self.busy = event["hasRunningSubprocess"] == true,
            Some("exited" | "closed") => {
                self.exited = true;
                self.prompt_returned = true;
                self.ended.get_or_insert(None);
            }
            // The first event, and later in place of output the listener fell too far behind for.
            Some("snapshot") => {
                let history = event["snapshot"]["history"].as_str().unwrap_or_default();
                if let Some(found) = self.exit_code.captures(history) {
                    self.ended.get_or_insert(found[1].parse().ok());
                }
            }
            Some("output") => self.output(event["data"].as_str().unwrap_or_default()),
            _ => {}
        }
    }

    fn output(&mut self, data: &str) {
        let text = format!("{}{data}", self.carry);
        self.reading = line_editor_reading(&text, self.reading);
        let kept = text
            .chars()
            .count()
            .saturating_sub(BRACKETED_PASTE_ON.len() - 1);
        self.carry = text.chars().skip(kept).collect();
        self.buffer.push_str(data);
        // A bare CR redraws progress in place; each redraw is a line.
        let normalized = self.buffer.replace("\r\n", "\n").replace('\r', "\n");
        let mut lines: Vec<&str> = normalized.split('\n').collect();
        self.buffer = lines.pop().unwrap_or_default().to_owned();
        for line in lines {
            self.line(line);
        }
        if self.buffer.len() > PARTIAL_LINE_MAX {
            let start = self
                .buffer
                .ceil_char_boundary(self.buffer.len() - PARTIAL_LINE_MAX);
            self.buffer.drain(..start);
        }
        if self.ended.is_some()
            && (self.reading || !self.line_editor)
            && !strip_control(&self.buffer).is_empty()
        {
            self.prompt_returned = true;
        }
    }

    fn line(&mut self, line: &str) {
        if let Some(found) = self.exit_code.captures(line) {
            self.ended.get_or_insert(found[1].parse().ok());
            return;
        }
        let Some(lines) = &self.lines else { return };
        let cleaned = strip_control(line).trim_end().to_owned();
        let wrapper = cleaned.contains(&self.sentinel)
            || self.echoed.iter().any(|echoed| cleaned.ends_with(echoed));
        if !cleaned.is_empty() && !wrapper {
            let _ = lines.send(cut(&cleaned, OUTPUT_LINE_MAX));
        }
    }

    /// Waits until the shell's line editor reads, which makes it `Some(true)`, or an idle shell
    /// goes quiet. `None` means the shell is gone. A startup prompt runs as a child process, so
    /// a busy shell keeps waiting for the user.
    async fn shell_ready(&mut self, events: &mut mpsc::Receiver<Vec<Value>>) -> Option<bool> {
        loop {
            match tokio::time::timeout(SHELL_QUIET_FALLBACK, events.recv()).await {
                Err(_) if self.busy => {
                    let partial = std::mem::take(&mut self.buffer);
                    self.line(&partial);
                }
                Err(_) => return Some(false),
                Ok(None) => return None,
                Ok(Some(batch)) => {
                    for event in &batch {
                        self.event(event);
                        if self.exited {
                            return None;
                        }
                        if self.reading {
                            self.line_editor = true;
                        }
                    }
                    if self.line_editor {
                        return Some(true);
                    }
                }
            }
        }
    }

    async fn follow(
        &mut self,
        events: &mut mpsc::Receiver<Vec<Value>>,
        until: impl Fn(&Self) -> bool,
    ) {
        while !until(self) {
            let Some(batch) = events.recv().await else {
                return;
            };
            for event in &batch {
                self.event(event);
            }
        }
    }
}

/// Whether the script may still run for whoever asked, read again when its command's turn comes:
/// a startup prompt can hold the shell for long (`canWriteCommand`).
pub struct Gate {
    pub engine: Arc<Engine>,
    pub asker: Asker,
}

impl Gate {
    async fn is_open(&self) -> bool {
        self.asker.now(&self.engine).await == ProjectCommands::Permitted
    }
}

enum Ended {
    /// With the exit code, if the script reported one.
    Exited(Option<i64>),
    /// The command was not typed, since its [`Gate`] closed.
    Skipped,
}

/// A started script: its terminal and, when observed, how it ends.
pub struct Started {
    pub name: String,
    pub command: String,
    pub terminal_id: String,
    pub run_async: bool,
    written: Option<oneshot::Receiver<bool>>,
    completion: Option<tokio::task::JoinHandle<Ended>>,
}

impl Started {
    /// Whether the command reaches the shell, which can follow a startup prompt.
    pub fn command_written(&mut self) -> impl Future<Output = bool> + Send + 'static {
        let written = self.written.take();
        async move {
            match written {
                Some(written) => written.await.unwrap_or(false),
                None => false,
            }
        }
    }

    /// How an observed script ends: its exit code, `Some(None)` without one, `None` unobserved.
    pub async fn exit_code(&mut self) -> Option<Option<i64>> {
        match self.completion.take()?.await {
            Ok(Ended::Exited(code)) => Some(code),
            Ok(Ended::Skipped) | Err(_) => Some(None),
        }
    }

    /// `awaitCompletion`: records the exit on the setup stage; a synchronous script that fails
    /// fails the preparation.
    pub async fn await_completion(&mut self, setup: Option<&Setup>) -> Result<(), String> {
        let ended = match self.completion.take() {
            Some(completion) => completion.await.unwrap_or(Ended::Exited(None)),
            None => {
                if let Some(setup) = setup {
                    setup.stage_status("setup-script", "done", None);
                }
                return Ok(());
            }
        };
        let Ended::Exited(exit) = ended else {
            if let Some(setup) = setup {
                setup.stage_status("setup-script", "skipped", None);
            }
            return Ok(());
        };
        let detail = format!(
            "exited with {}",
            exit.map_or("no exit code".to_owned(), |code| code.to_string())
        );
        if let Some(setup) = setup {
            setup.stage_status(
                "setup-script",
                if exit == Some(0) { "done" } else { "failed" },
                Some(Some(&detail)),
            );
        }
        if exit != Some(0) && !self.run_async {
            return Err(format!(
                "Setup script exited with {}.",
                exit.map_or("no exit code".to_owned(), |code| code.to_string())
            ));
        }
        Ok(())
    }
}

struct Worktree<'a> {
    project_root: &'a str,
    path: &'a str,
}

enum Mode {
    /// Lines go to the sender; without one the script runs unobserved.
    Setup(Option<mpsc::UnboundedSender<String>>),
    Settle,
}

/// Starts the setup script in its terminal; `observe` gets each output line and asks for a
/// completion (`observeCompletion`).
pub async fn start(
    thread_id: &str,
    project_root: &str,
    worktree_path: &str,
    script: &Value,
    observe: Option<mpsc::UnboundedSender<String>>,
    gate: Option<Gate>,
) -> Result<Started, String> {
    let terminal_id = format!("setup-{}", script["id"].as_str().unwrap_or_default());
    // A surviving setup shell may still hold a deleted worktree directory.
    crate::terminal::manager::get()
        .close(&json!({"threadId": thread_id, "terminalId": terminal_id}))
        .await;
    let worktree = Worktree {
        project_root,
        path: worktree_path,
    };
    run(
        thread_id,
        worktree,
        script,
        terminal_id,
        Mode::Setup(observe),
        gate,
    )
    .await
}

/// Starts the settle script and watches for its end. An earlier settle shell may still run a
/// program, so each run gets a terminal of its own.
pub async fn start_settle(
    thread_id: &str,
    project_root: &str,
    worktree_path: &str,
    script: &Value,
) -> Result<Started, String> {
    let terminal_id = format!(
        "settle-{}-{}",
        script["id"].as_str().unwrap_or_default(),
        &uuid::Uuid::new_v4().to_string()[..8]
    );
    let worktree = Worktree {
        project_root,
        path: worktree_path,
    };
    run(thread_id, worktree, script, terminal_id, Mode::Settle, None).await
}

async fn run(
    thread_id: &str,
    worktree: Worktree<'_>,
    script: &Value,
    terminal_id: String,
    mode: Mode,
    gate: Option<Gate>,
) -> Result<Started, String> {
    let manager = crate::terminal::manager::get();
    let input = json!({
        "threadId": thread_id,
        "terminalId": terminal_id,
        "cwd": worktree.path,
        "worktreePath": worktree.path,
        "stopOnSettle": script["stopOnSettle"] == json!(true),
        "env": {
            "T3CODE_PROJECT_ROOT": worktree.project_root,
            "T3CODE_WORKTREE_PATH": worktree.path,
            "COLORTERM": "",
            "T3CODE_TERMINAL_SHELL": "",
            "NO_COLOR": "1",
            "FORCE_COLOR": "0",
        },
    });
    let mut events = manager.attach(&input, true, None).map_err(|error| {
        error.to_wire()["message"]
            .as_str()
            .unwrap_or("Could not open the setup terminal.")
            .to_owned()
    })?;
    let shell = manager.shell(thread_id, &terminal_id);
    let completion_shell = shell
        .as_ref()
        .and_then(|(shell, _)| completion_shell(shell));
    let settles = matches!(mode, Mode::Settle);
    let (observed, lines) = match mode {
        Mode::Setup(lines) => (lines.is_some(), lines),
        Mode::Settle => (true, None),
    };
    let observed = observed && completion_shell.is_some();
    let command = script["command"].as_str().unwrap_or_default().to_owned();
    // A random token per run keeps the script's own output from posing as its completion.
    let sentinel = format!("{SENTINEL_PREFIX}_{}:", uuid::Uuid::new_v4().simple());
    let command_line = match completion_shell {
        Some(shell) if observed => wrap(&command, shell, &sentinel),
        _ => command.clone(),
    };
    let mut output = Output {
        lines,
        exit_code: Regex::new(&format!("{sentinel}(-?\\d+)")).map_err(|e| e.to_string())?,
        sentinel,
        echoed: command_line
            .split('\r')
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
        buffer: String::new(),
        carry: String::new(),
        reading: false,
        line_editor: false,
        busy: false,
        exited: false,
        ended: None,
        prompt_returned: false,
    };
    let (report_written, written) = oneshot::channel();
    let (thread, terminal) = (thread_id.to_owned(), terminal_id.clone());
    let completion = tokio::spawn(async move {
        // PowerShell and cmd have no line-editor signal.
        let ready = match completion_shell {
            None | Some(CompletionShell::PowerShell) => true,
            Some(_) => match output.shell_ready(&mut events).await {
                Some(ready) => ready,
                None => return Ended::Exited(None),
            },
        };
        let Some((_, pid)) = shell else {
            return Ended::Exited(None);
        };
        let data = if ready && completion_shell == Some(CompletionShell::Posix) {
            format!("\x1b[200~ {}\x1b[201~\r", command_line.replace('\r', "\n"))
        } else {
            format!(" {command_line}\r")
        };
        let mut write = json!({"threadId": thread, "terminalId": terminal, "data": data});
        // A shell that exited before this write would otherwise drop it without an error.
        write["expectedPid"] = json!(pid);
        if let Some(gate) = &gate
            && !gate.is_open().await
        {
            return Ended::Skipped;
        }
        if let Err(error) = manager.write(&write) {
            eprintln!(
                "project script command was not written: {thread} {terminal}: {}",
                error.to_wire()
            );
            return Ended::Exited(None);
        }
        let _ = report_written.send(true);
        if !observed {
            return Ended::Exited(None);
        }
        output.follow(&mut events, |o| o.ended.is_some()).await;
        let prompt = output.follow(&mut events, |o| o.prompt_returned);
        let _ = tokio::time::timeout(PROMPT_WAIT, prompt).await;
        let exit = output.ended.flatten();
        if exit == Some(0) {
            if settles {
                // Nothing closes a settle shell later, so a prompt hook still running must not
                // leave it holding the settled worktree.
                manager
                    .close(&json!({"threadId": thread, "terminalId": terminal}))
                    .await;
            } else {
                manager.close_idle(&thread, Some(&terminal)).await;
            }
        }
        Ended::Exited(exit)
    });
    Ok(Started {
        name: script["name"].as_str().unwrap_or_default().to_owned(),
        command,
        terminal_id,
        run_async: script["async"] != json!(false),
        written: Some(written),
        completion: observed.then_some(completion),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_powershell_and_nushell_like_t3() {
        // T3's wrappers for the same command (ProjectSetupScriptRunner.ts).
        let command = "echo \"a\\b\"\n\tnpm i";
        assert_eq!(
            wrap(command, CompletionShell::PowerShell, "S:"),
            "$global:LASTEXITCODE = $null; & {\recho \"a\\b\"\r\tnpm i\r}; if ($null -ne $LASTEXITCODE) { $__t3c = $LASTEXITCODE } elseif ($?) { $__t3c = 0 } else { $__t3c = 1 }; Write-Host \"S:$__t3c\""
        );
        assert_eq!(
            wrap(command, CompletionShell::Nushell, "S:"),
            "$env.LAST_EXIT_CODE = 0; let __t3f = try { mktemp --tmpdir-path $env.T3CODE_WORKTREE_PATH --suffix .nu .t3-setup-XXXXXXXX } catch {|e| print -e $e.msg; null }; if $__t3f == null { $env.LAST_EXIT_CODE = 1 } else { try { [$\"rm --permanent ($__t3f | to nuon)\" \"echo \\\"a\\\\b\\\"\\u{a}\\u{9}npm i\"] | str join (char newline) | save --force --raw $__t3f; ^$nu.current-exe --login --commands $\"cd $env.T3CODE_WORKTREE_PATH; source ($__t3f | to nuon)\" } catch {|e| if $e != null and $e.exit_code? == null { print -e $e.msg }; if $env.LAST_EXIT_CODE == 0 { $env.LAST_EXIT_CODE = 1 } } }; let __t3c = $env.LAST_EXIT_CODE; try { if $__t3f != null and ($__t3f | path exists) { rm --permanent $__t3f } } catch {|e| print -e $e.msg }; print $\"\\nS:($__t3c)\""
        );
        assert!(completion_shell("/usr/bin/pwsh") == Some(CompletionShell::PowerShell));
        assert!(completion_shell("/usr/bin/nu") == Some(CompletionShell::Nushell));
        assert!(completion_shell("cmd.exe").is_none());
    }

    #[test]
    fn posix_wrapping_matches_t3() {
        assert_eq!(
            wrap_posix("echo 'hi'\nexit 3", "S:"),
            "( __t3_command=$(printf '%b_' 'echo '\\''hi'\\''\\0012exit 3'); eval \"${__t3_command%_}\" ); printf '\\nS:%s\\n' \"$?\""
        );
        let long = "x".repeat(2_000);
        let wrapped = wrap_posix(&long, "S:");
        assert!(
            wrapped
                .split("\r ")
                .all(|line| line.len() + 2 <= POSIX_MAX_LINE_BYTES)
        );
        assert!(wrapped.ends_with("; unset __t3_command"));
    }

    #[test]
    fn scripts_resolve_like_t3() {
        let settings: Map<String, Value> = serde_json::from_value(json!({
            "defaultProjectScripts": [{"id": "d", "runOnWorktreeCreate": true}],
        }))
        .unwrap();
        let own = json!([{"id": "own", "runOnWorktreeCreate": true}]);
        assert_eq!(resolve_scripts(&settings, "p", &own)[0]["id"], "own");
        assert_eq!(resolve_scripts(&settings, "p", &json!([]))[0]["id"], "d");
        assert_eq!(strip_control("\x1b[1mbold\x1b[0m\x07"), "bold");
    }
}
