//! The element refs a snapshot gave out, good until the page or its controller changes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{Value, json};

use super::failure::{Result, detailed};
use super::lock;
use crate::host::preview::base36;

/// Keeps refs from before a restart from naming something else after it.
static NAMESPACE: LazyLock<String> =
    LazyLock::new(|| uuid::Uuid::new_v4().to_string()[..8].to_owned());
static SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> String {
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    format!("{}-{}", *NAMESPACE, base36(sequence))
}

struct State {
    generation: String,
    refs: HashMap<String, String>,
}

pub struct Refs(Mutex<State>);

impl Default for Refs {
    fn default() -> Self {
        Self(Mutex::new(State {
            generation: next_generation(),
            refs: HashMap::new(),
        }))
    }
}

impl Refs {
    pub fn revoke(&self) {
        let mut state = lock(&self.0);
        state.generation = next_generation();
        state.refs.clear();
    }

    pub fn generation(&self) -> String {
        lock(&self.0).generation.clone()
    }

    /// Replaces the browser's own refs in a tree by ones of this generation.
    pub fn issue(&self, tree: &str, generation: &str) -> String {
        static REF: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"\[ref=((?:f[0-9]+)?e[0-9]+)\]").expect("valid pattern")
        });
        let mut state = lock(&self.0);
        REF.replace_all(tree, |found: &regex::Captures| {
            let issued = format!("t3-{generation}-{}", &found[1]);
            let text = format!("[ref={issued}]");
            state.refs.insert(issued, found[1].to_owned());
            text
        })
        .into_owned()
    }

    /// The selector an action names its target by, with a ref put back into the browser's terms.
    pub fn selector(&self, input: &Value) -> Result<Option<String>> {
        static QUOTED: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"\\.|"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`"#)
                .expect("valid pattern")
        });
        static USES_REF: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?:^|>>)\s*\*?aria-ref\s*=").expect("valid pattern")
        });
        static ONLY_REF: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"^\s*aria-ref\s*=\s*(\S+)\s*$").expect("valid pattern")
        });
        let Some(selector) = input["locator"]
            .as_str()
            .or_else(|| input["selector"].as_str())
        else {
            return Ok(None);
        };
        if !USES_REF.is_match(&QUOTED.replace_all(selector, " ")) {
            return Ok(Some(selector.to_owned()));
        }
        let state = lock(&self.0);
        ONLY_REF
            .captures(selector)
            .and_then(|found| state.refs.get(&found[1]))
            .map(|native| Some(format!("aria-ref={native}")))
            .ok_or_else(|| {
                detailed(
                    "PreviewAutomationInvalidSelectorError",
                    "This element ref is stale or belongs to another tab. Take a fresh snapshot \
                     and use its locator.",
                    json!({"staleRef": true}),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ref_works_alone_until_it_is_revoked() {
        let refs = Refs::default();
        let tree = refs.issue("- button \"Go\" [ref=f1e2]", &refs.generation());
        let issued = tree.split("ref=").nth(1).unwrap().trim_end_matches(']');
        let locate = |locator: String| refs.selector(&json!({"locator": locator}));
        assert_eq!(
            locate(format!("aria-ref={issued}")).unwrap().as_deref(),
            Some("aria-ref=f1e2")
        );
        assert!(locate("aria-ref=e2".into()).is_err());
        assert!(locate(format!("aria-ref={issued} >> b")).is_err());
        assert!(locate("text=\">> aria-ref=e2\"".into()).is_ok());
        refs.revoke();
        assert!(locate(format!("aria-ref={issued}")).is_err());
    }
}
