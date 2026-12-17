//! The palette differential against Node: `T3_PALETTE_CASES=<cases.json>
//! T3_PALETTE_OUT=<out.json> cargo test -p t3-server palette_differential -- --ignored` writes
//! Rust's answers for the cases a Node script answers too.

use serde_json::{Value, json};

use super::js::{self, U16, u16s};
use super::palette::{self, MessageMatcher, Subject, SubjectPullRequest};
use super::{fold_search_query, issues_of, message_search_tokens, number_text, text};

fn subject(value: &Value) -> Subject {
    Subject {
        id: value["id"].as_str().map(str::to_owned),
        title: value["title"].as_str().unwrap_or_default().to_owned(),
        branch: value["branch"].as_str().map(str::to_owned),
        project_title: value["projectTitle"].as_str().map(str::to_owned),
        environment_label: None,
        pull_requests: value["pullRequests"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|pr| SubjectPullRequest {
                number: number_text(&pr["number"]),
                title: pr["title"].as_str().map(str::to_owned),
                references: pr["references"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|r| r.as_str().map(str::to_owned))
                    .collect(),
            })
            .collect(),
        issues: issues_of(value),
        activity_at: value["activityAt"].as_f64(),
        opens: None,
        untouched_automated: false,
        settled: value["settled"] == true,
        pinned: value["pinned"] == true,
    }
}

fn strings(cases: &Value, key: &str) -> Vec<String> {
    cases[key]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

#[test]
#[ignore = "differential against Node; needs generated cases"]
fn palette_differential() {
    let (Ok(cases_path), Ok(out_path)) = (
        std::env::var("T3_PALETTE_CASES"),
        std::env::var("T3_PALETTE_OUT"),
    ) else {
        return;
    };
    let cases: Value =
        serde_json::from_str(&std::fs::read_to_string(cases_path).unwrap_or_default())
            .unwrap_or(Value::Null);
    let queries = strings(&cases, "queries");
    let texts = strings(&cases, "texts");
    let subjects: Vec<Subject> = cases["subjects"]
        .as_array()
        .into_iter()
        .flatten()
        .map(subject)
        .collect();
    let s = |units: &U16| js::string(units);
    let fold: Vec<Value> = queries
        .iter()
        .map(|q| json!(fold_search_query(q)))
        .collect();
    let tokens: Vec<Value> = queries
        .iter()
        .map(|q| {
            let t = message_search_tokens(q);
            json!([
                t.long.iter().map(s).collect::<Vec<_>>(),
                t.short.iter().map(s).collect::<Vec<_>>(),
                t.words.iter().map(s).collect::<Vec<_>>(),
                t.exact
            ])
        })
        .collect();
    let readable: Vec<Value> = texts
        .iter()
        .map(|t| {
            json!([
                text::readable_search_text(t),
                s(&text::plain_search_text(t))
            ])
        })
        .collect();
    let grades: Vec<Value> = queries
        .iter()
        .map(|q| {
            let matcher = MessageMatcher::new(q);
            Value::Array(
                texts
                    .iter()
                    .map(|raw| {
                        let plain = s(&text::plain_search_text(raw));
                        let text = u16s(&text::without_webhook_url_token(&plain));
                        matcher.grade(&text).map_or(Value::Null, |found| {
                            json!([
                                found.quality,
                                found.offset,
                                text::build_search_snippet(&text, found.offset)
                            ])
                        })
                    })
                    .collect(),
            )
        })
        .collect();
    let snippets: Vec<Value> = texts
        .iter()
        .map(|t| {
            let units = u16s(t);
            Value::Array(
                [0usize, 1, 7, 30, 100, 300, 700]
                    .into_iter()
                    .filter(|o| *o < units.len())
                    .map(|o| json!(text::build_search_snippet(&units, o)))
                    .collect(),
            )
        })
        .collect();
    let scores: Vec<Value> = queries
        .iter()
        .map(|q| {
            let nq = fold_search_query(q);
            Value::Array(
                subjects
                    .iter()
                    .map(|subject| {
                        Value::Array(
                            [false, true]
                                .into_iter()
                                .map(|typos| {
                                    palette::score_thread_search(&nq, subject, 0.0, typos, false)
                                        .map_or(Value::Null, |m| {
                                            json!([
                                                m.quality,
                                                m.score,
                                                m.whole_words,
                                                m.strong,
                                                m.group_quality,
                                                m.linked,
                                                m.use_
                                            ])
                                        })
                                })
                                .collect(),
                        )
                    })
                    .collect(),
            )
        })
        .collect();
    let out = json!({
        "fold": fold, "tokens": tokens, "readable": readable, "grades": grades,
        "snippets": snippets, "scores": scores,
    });
    std::fs::write(out_path, out.to_string()).unwrap_or_default();
}
