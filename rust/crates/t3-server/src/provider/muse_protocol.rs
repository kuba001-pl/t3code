//! What Muse's notifications must carry before T3 reads them (`packages/provider-muse`'s
//! `protocol.ts`): one that does not fit fails the host, or is skipped when it only informs.

use serde_json::Value;

/// `INFORMATIONAL_NOTIFICATIONS`: an unreadable one is skipped.
pub(super) fn is_informational(method: &str) -> bool {
    matches!(
        method,
        "session/contextUsage"
            | "session/tokenUsage"
            | "session/todoListChanged"
            | "turn/retryScheduled"
            | "turn/modelRetryScheduled"
    )
}

type Check = fn(&Value) -> bool;

fn has(value: &Value, fields: &[(&str, Check)]) -> bool {
    fields
        .iter()
        .all(|(key, check)| value.get(key).is_some_and(check))
}

fn may_have(value: &Value, fields: &[(&str, Check)]) -> bool {
    fields
        .iter()
        .all(|(key, check)| value.get(key).is_none_or(check))
}

fn name(value: &Value) -> bool {
    value.as_str().is_some_and(|text| !text.is_empty())
}

fn int(value: &Value) -> bool {
    value.as_f64().is_some_and(|number| number.fract() == 0.0)
}

fn count(value: &Value) -> bool {
    int(value) && value.as_f64().is_some_and(|number| number >= 0.0)
}

fn positive(value: &Value) -> bool {
    int(value) && value.as_f64().is_some_and(|number| number > 0.0)
}

fn each(value: &Value, check: impl Fn(&Value) -> bool) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(check))
}

fn usage(value: &Value) -> bool {
    has(
        value,
        &[
            ("inputTokens", count),
            ("outputTokens", count),
            ("cachedTokens", count),
            ("reasoningTokens", count),
        ],
    ) && may_have(
        value,
        &[("cacheReadTokens", count), ("cacheWriteTokens", count)],
    )
}

fn child(value: &Value) -> bool {
    has(
        value,
        &[
            ("childId", name),
            ("attempt", int),
            ("status", Value::is_string),
        ],
    ) && may_have(
        value,
        &[
            ("label", Value::is_string),
            ("terminal", Value::is_string),
            ("durationMs", Value::is_number),
            ("failureKind", Value::is_string),
            ("failureReason", Value::is_string),
        ],
    )
}

fn item(value: &Value) -> bool {
    const TEXTS: &[&str] = &[
        "entryId",
        "finalSummary",
        "text",
        "tool",
        "args",
        "visibleOutput",
        "failureReason",
        "fallbackText",
        "commandText",
        "subagentId",
        "childSessionId",
        "objective",
        "role",
        "controlStatus",
        "outcome",
        "trigger",
        "reason",
    ];
    has(
        value,
        &[
            ("itemId", name),
            ("kind", name),
            ("revision", positive),
            ("status", name),
        ],
    ) && TEXTS
        .iter()
        .all(|key| value.get(key).is_none_or(Value::is_string))
        && may_have(
            value,
            &[
                ("turnId", |id| id.is_null() || id.is_string()),
                ("summary", |parts| each(parts, Value::is_string)),
                ("truncated", Value::is_boolean),
                ("exitCode", int),
                ("durationMs", Value::is_number),
                ("children", |children| each(children, child)),
                ("usage", usage),
                ("result", |result| {
                    has(result, &[("summary", Value::is_string)])
                        && may_have(result, &[("text", Value::is_string)])
                }),
            ],
        )
}

fn approval(value: &Value) -> bool {
    has(
        value,
        &[
            ("approvalId", name),
            ("sessionId", name),
            ("currentRequirementId", |id| {
                has(id, &[("approvalId", name), ("sourceIndex", int)])
            }),
            ("availableChoices", |choices| {
                each(choices, |choice| {
                    has(
                        choice,
                        &[
                            ("choiceId", name),
                            ("label", Value::is_string),
                            ("decision", name),
                            ("scope", Value::is_string),
                        ],
                    )
                })
            }),
            ("subject", |subject| {
                has(subject, &[("kind", Value::is_string)])
                    && ["access", "command", "path", "host", "target"]
                        .iter()
                        .all(|key| subject.get(key).is_none_or(Value::is_string))
            }),
        ],
    ) && may_have(
        value,
        &[
            ("protectedWrite", Value::is_boolean),
            ("judgeEscalated", Value::is_boolean),
            ("turnId", Value::is_string),
            ("itemId", Value::is_string),
            ("toolName", Value::is_string),
            ("rawArgs", Value::is_string),
            ("subagentOrigin", |origin| {
                has(origin, &[("subagentId", name)])
            }),
        ],
    )
}

fn question(value: &Value) -> bool {
    has(
        value,
        &[
            ("id", name),
            ("header", Value::is_string),
            ("question", Value::is_string),
            ("options", |options| {
                each(options, |option| {
                    has(option, &[("label", Value::is_string)])
                        && may_have(option, &[("description", Value::is_string)])
                })
            }),
            ("selection", |selection| {
                matches!(selection["mode"].as_str(), Some("single" | "multiple"))
                    && may_have(selection, &[("minSelections", int), ("maxSelections", int)])
            }),
        ],
    )
}

/// Whether a notification T3 is about to act on has the shape it needs.
pub(super) fn readable(method: &str, params: &Value) -> bool {
    match method {
        "item/started" | "item/updated" | "item/completed" => has(params, &[("item", item)]),
        "item/delta" => {
            has(params, &[("itemId", name), ("delta", Value::is_string)])
                && may_have(params, &[("field", Value::is_string)])
        }
        "turn/completed" => {
            has(params, &[("turnId", name), ("terminal", name)])
                && may_have(
                    params,
                    &[
                        ("reason", Value::is_string),
                        ("usage", usage),
                        ("error", |error| {
                            has(error, &[("message", Value::is_string)])
                                && may_have(
                                    error,
                                    &[("quota", |quota| {
                                        has(quota, &[("resetsAtMs", Value::is_number)])
                                    })],
                                )
                        }),
                    ],
                )
        }
        "approval/requested" | "approval/updated" => approval(params),
        "userInput/requested" => has(
            params,
            &[
                ("userInputId", name),
                ("sessionId", name),
                ("turnId", name),
                ("questions", |questions| each(questions, question)),
            ],
        ),
        "session/contextUsage" => {
            has(params, &[("usedTokens", count)]) && may_have(params, &[("windowTokens", positive)])
        }
        "session/tokenUsage" => has(
            params,
            &[("turnId", name), ("promptTokens", count), ("usage", usage)],
        ),
        "session/todoListChanged" => has(
            params,
            &[("items", |items| {
                each(items, |item| {
                    has(
                        item,
                        &[("text", Value::is_string), ("status", Value::is_string)],
                    )
                })
            })],
        ),
        "turn/retryScheduled" | "turn/modelRetryScheduled" => {
            has(
                params,
                &[
                    ("turnId", name),
                    ("attempt", positive),
                    ("nextAttempt", positive),
                    ("maxAttempts", positive),
                    ("retryDelayMs", |delay| {
                        delay.as_f64().is_some_and(|ms| ms >= 0.0)
                    }),
                    ("sourceRange", |range| {
                        has(range, &[("first", |first| has(first, &[("id", name)]))])
                    }),
                ],
            ) && may_have(
                params,
                &[
                    ("reason", name),
                    ("errorKind", Value::is_string),
                    ("httpStatus", int),
                ],
            )
        }
        _ => true,
    }
}
