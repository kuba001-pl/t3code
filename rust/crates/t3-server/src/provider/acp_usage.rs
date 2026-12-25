//! What an ACP prompt used, for agents whose answers count exactly that prompt
//! (`reportsPerTurnPromptUsage`).

use serde_json::{Map, Value, json};

#[derive(Default)]
pub struct Usage(Option<Map<String, Value>>);

impl Usage {
    /// `addAcpUsage`: a steered turn spans several prompts, each with its own counters.
    pub fn add(&mut self, usage: &Value) {
        let Some(usage) = usage.as_object() else {
            return;
        };
        let Some(total) = &mut self.0 else {
            self.0 = Some(usage.clone());
            return;
        };
        for key in [
            "inputTokens",
            "outputTokens",
            "thoughtTokens",
            "cachedReadTokens",
            "cachedWriteTokens",
        ] {
            let count = |usage: &Map<String, Value>| usage.get(key).and_then(Value::as_u64);
            let (left, right) = (count(total), count(usage));
            if left.is_some() || right.is_some() {
                let sum = left.unwrap_or(0) + right.unwrap_or(0);
                total.insert(key.into(), json!(sum));
            }
        }
    }

    /// `acpPerTurnPromptUsage`. `gemini` (`geminiUsage`): input is reported without what the
    /// cache read.
    pub fn report(
        &self,
        completed: bool,
        has_subagents: bool,
        model: Option<&str>,
        gemini: bool,
    ) -> Value {
        let Some(usage) = &self.0 else {
            let mut report = json!({"usageScope": "main_agent", "usageStatus": "unavailable",
                "hasSubagents": has_subagents});
            if let Some(model) = model {
                report["models"] = json!([model]);
            }
            return report;
        };
        let count = |key: &str| usage.get(key).and_then(Value::as_u64);
        let cached = count("cachedReadTokens");
        let input = count("inputTokens").unwrap_or(0) + cached.filter(|_| gemini).unwrap_or(0);
        let output = count("outputTokens").unwrap_or(0);
        let mut report = json!({
            "usageScope": "main_agent",
            "usageStatus": if completed { "complete" } else { "partial" },
            "hasSubagents": has_subagents,
            "inputTokens": input,
            "outputTokens": output,
        });
        if let Some(cached) = cached {
            report["cachedInputTokens"] = json!(cached.min(input));
        }
        if let Some(written) = count("cachedWriteTokens") {
            report["cacheCreationTokens"] =
                json!(written.min(input - cached.unwrap_or(0).min(input)));
        }
        if let Some(thought) = count("thoughtTokens") {
            report["reasoningTokens"] = json!(thought.min(output));
        }
        if let Some(model) = model {
            report["models"] = json!([model]);
        }
        report
    }
}
