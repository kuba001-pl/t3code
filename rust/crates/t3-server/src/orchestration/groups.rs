//! `threadGroups.ts`: the group an ungrouped thread forms with the thread it launched or forked.

use serde_json::{Value, json};
use unicode_segmentation::UnicodeSegmentation;

use super::str_field;

pub const GROUP_NAME_MAX_LENGTH: usize = 80;

/// `groupName`: a thread title as a group name, one line, within the length limit.
pub fn group_name(title: &str) -> String {
    let mut collapsed = String::new();
    let mut in_gap = false;
    for c in title.chars() {
        if c.is_control() || c.is_whitespace() {
            if !in_gap {
                collapsed.push(' ');
            }
            in_gap = true;
        } else {
            collapsed.push(c);
            in_gap = false;
        }
    }
    let mut kept = String::new();
    let mut length = 0;
    for segment in collapsed.trim().graphemes(true) {
        let units = segment.encode_utf16().count();
        if length + units > GROUP_NAME_MAX_LENGTH {
            break;
        }
        kept.push_str(segment);
        length += units;
    }
    let kept = kept.trim();
    if kept.is_empty() {
        "Thread group".into()
    } else {
        kept.to_owned()
    }
}

/// `newGroupFor`: a new group for a listed thread, named after it.
pub fn new_group_for(thread: &Value) -> Option<Value> {
    let lineage = &thread["lineage"];
    let listed = lineage["relationshipToParent"] != "subagent"
        && lineage["sideChat"] != true
        && lineage["workflowStep"] != true;
    (listed && thread["delegatedFrom"].is_null() && thread["workflowRun"].is_null()).then(|| {
        json!({
            "id": uuid::Uuid::new_v4().to_string(),
            "name": group_name(str_field(thread, "title").unwrap_or_default()),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_names_are_one_short_line() {
        assert_eq!(group_name("  a\n\tb  "), "a b");
        assert_eq!(group_name(" \n"), "Thread group");
        assert_eq!(group_name(&"x".repeat(100)).len(), GROUP_NAME_MAX_LENGTH);
    }
}
