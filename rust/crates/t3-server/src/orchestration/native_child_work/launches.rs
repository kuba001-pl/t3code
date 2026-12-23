//! What a subagent tool call asked for (`antigravitySubagentLaunches`).

use serde_json::Value;

/// T3's title for a batch whose launch text it never saw.
pub(super) const UNNAMED_BATCH: &str = "Antigravity subagent batch";
const TOOL_TEXT_LIMIT: usize = 8_000;
const TRUNCATED: &str = "[Earlier output truncated]\n\n";
/// The tool input is untrusted; a huge count must not allocate a launch per requested worker.
const MAX_SWARM_LAUNCHES: usize = 64;

#[derive(Clone)]
pub(super) struct Launch {
    pub role: String,
    pub prompt: String,
}

fn text<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn launch(value: &Value) -> Option<Launch> {
    Some(Launch {
        role: text(value, "Role")?.to_owned(),
        prompt: text(value, "Prompt")?.to_owned(),
    })
}

/// `invoke_subagent`, one child per call or a batch, or a `swarm` call that adds workers.
pub(super) fn of_tool_input(input: &Value) -> Option<Vec<Launch>> {
    let batch = input
        .get("Subagents")
        .and_then(Value::as_array)
        .filter(|entries| !entries.is_empty())
        .and_then(|entries| entries.iter().map(launch).collect::<Option<Vec<_>>>());
    batch
        .or_else(|| Some(vec![launch(input)?]))
        .or_else(|| swarm_add(input))
}

fn swarm_add(input: &Value) -> Option<Vec<Launch>> {
    let optional_text = |key: &str| match input.get(key) {
        None => Some(None),
        Some(Value::String(text)) => Some(Some(text.trim())),
        Some(_) => None,
    };
    if !text(input, "action")?.trim().eq_ignore_ascii_case("add") {
        return None;
    }
    let name = optional_text("name")?.unwrap_or_default();
    let name = name.strip_prefix('@').unwrap_or(name);
    let brief = optional_text("brief")?.unwrap_or_default();
    let role = optional_text("role")?
        .filter(|role| !role.is_empty() && *role != "worker")
        .map(|role| format!(" ({role})"))
        .unwrap_or_default();
    let tasks: Vec<&str> = match input.get("tasks") {
        None => Vec::new(),
        Some(tasks) => tasks
            .as_array()?
            .iter()
            .map(|task| task.as_str().map(str::trim))
            .collect::<Option<_>>()?,
    };
    let requested = match input.get("n") {
        None => 0,
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(count) => count.as_f64()?.max(0.0) as usize,
    };
    let count = tasks.len().max(requested).clamp(1, MAX_SWARM_LAUNCHES);
    Some(
        (0..count)
            .map(|index| {
                let task = tasks.get(index).copied().unwrap_or_default();
                let number = if count == 1 {
                    String::new()
                } else if name.is_empty() {
                    format!(" {}", index + 1)
                } else {
                    format!("-{}", index + 1)
                };
                Launch {
                    role: if name.is_empty() {
                        format!("Swarm worker{number}{role}")
                    } else {
                        format!("@{name}{number}{role}")
                    },
                    prompt: match (brief.is_empty(), task.is_empty()) {
                        (false, false) => format!("{brief}\n\n{task}"),
                        (false, true) => brief.to_owned(),
                        (true, _) => task.to_owned(),
                    },
                }
            })
            .collect(),
    )
}

/// `describeAntigravitySubagentLaunches`: a batch's stored title and prompt, whose texts were
/// bounded when T3 stored them.
pub(super) fn describe(launches: &[Launch]) -> super::Batch {
    let bounded: Vec<Launch> = launches
        .iter()
        .map(|launch| Launch {
            role: bound(&launch.role),
            prompt: bound(&launch.prompt),
        })
        .collect();
    if let [only] = bounded.as_slice() {
        return super::Batch {
            title: Some(only.role.clone()),
            prompt: only.prompt.clone(),
        };
    }
    super::Batch {
        title: Some(
            bounded
                .iter()
                .map(|launch| launch.role.as_str())
                .collect::<Vec<_>>()
                .join(", "),
        ),
        prompt: bounded
            .iter()
            .map(|launch| format!("{}\n{}", launch.role, launch.prompt))
            .collect::<Vec<_>>()
            .join("\n\n"),
    }
}

fn bound(text: &str) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    if units.len() <= TOOL_TEXT_LIMIT {
        return text.to_owned();
    }
    let tail = String::from_utf16_lossy(&units[units.len() - TOOL_TEXT_LIMIT..]);
    format!("{TRUNCATED}{tail}")
}

pub(super) fn is_cut(text: &str) -> bool {
    text.contains(TRUNCATED)
}
