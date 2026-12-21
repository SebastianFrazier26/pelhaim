use std::path::Path;

use pelhaim_adapters::launch::{SIGNAL_SCHEMA, parse_signal};
use pelhaim_core::{QOption, Question, Signal};
use serde_json::Value;

const DONE: &str = r#"{"pelhaim":"step_complete","station":"s1","summary":"Tests pass."}"#;

fn done(station: &str, summary: &str, notes: Option<&str>) -> Signal {
    Signal::StepComplete {
        station: station.into(),
        summary: summary.into(),
        notes: notes.map(Into::into),
    }
}

#[test]
fn signal_last_line_step_complete() {
    let text = format!("I migrated the schema.\n\nAll checks pass.\n{DONE}\n");
    assert_eq!(parse_signal(&text), Some(done("s1", "Tests pass.", None)));

    let with_notes = "Done.\n{\"pelhaim\":\"step_complete\",\"station\":\"s2\",\"summary\":\"ok\",\"notes\":\"check the index\"}  \r\n\n";
    assert_eq!(
        parse_signal(with_notes),
        Some(done("s2", "ok", Some("check the index")))
    );

    // S11: a JSON null is the same as an absent field.
    let null_notes = "{\"pelhaim\":\"step_complete\",\"station\":\"s3\",\"summary\":\"ok\",\"notes\":null,\"questions\":null,\"question\":null,\"default\":null,\"why\":null}";
    assert_eq!(parse_signal(null_notes), Some(done("s3", "ok", None)));

    assert_eq!(parse_signal(""), None);
    assert_eq!(parse_signal("All done, no signal."), None);
}

#[test]
fn signal_ask_and_park() {
    let ask = concat!(
        "I need a decision.\n",
        r#"{"pelhaim":"ask","questions":[{"header":"DB","question":"Which database?","multi_select":false,"options":[{"label":"Postgres","description":"relational"},{"label":"Mongo","description":"documents"}]}]}"#
    );
    assert_eq!(
        parse_signal(ask),
        Some(Signal::Ask {
            questions: vec![Question {
                header: "DB".into(),
                question: "Which database?".into(),
                multi_select: false,
                options: vec![
                    QOption {
                        label: "Postgres".into(),
                        description: "relational".into(),
                    },
                    QOption {
                        label: "Mongo".into(),
                        description: "documents".into(),
                    },
                ],
            }],
        })
    );

    let park = "Parking this.\n{\"pelhaim\":\"park\",\"question\":\"Rename the table?\",\"default\":\"keep the name\",\"why\":\"no callers depend on it\"}";
    assert_eq!(
        parse_signal(park),
        Some(Signal::Park {
            question: "Rename the table?".into(),
            default: "keep the name".into(),
            why: "no callers depend on it".into(),
        })
    );

    // Each kind's own required fields are required, with the right types.
    for bad in [
        r#"{"pelhaim":"ask","questions":[]}"#,
        r#"{"pelhaim":"ask"}"#,
        r#"{"pelhaim":"ask","questions":[{"header":"h","question":"q","multi_select":"no","options":[]}]}"#,
        r#"{"pelhaim":"park","question":"q","default":"d"}"#,
        r#"{"pelhaim":"park","question":"q","default":7,"why":"w"}"#,
        r#"{"pelhaim":"step_complete","station":"s1"}"#,
        r#"{"pelhaim":"step_complete","station":"","summary":"x"}"#,
        r#"{"pelhaim":"step_complete","station":1,"summary":"x"}"#,
        // Another kind's field, non-null, is not an exact signal line.
        r#"{"pelhaim":"step_complete","station":"s1","summary":"x","why":"because"}"#,
        r#"{"pelhaim":"step_complete","station":"s1","summary":"x","extra":true}"#,
    ] {
        assert_eq!(parse_signal(bad), None, "{bad}");
    }
}

#[test]
fn signal_rejects_lookalikes() {
    let cases: Vec<(&str, String)> = vec![
        ("backtick fence", format!("Example:\n```json\n{DONE}\n```")),
        ("tilde fence", format!("Example:\n~~~\n{DONE}\n~~~\n")),
        ("unclosed fence", format!("Example:\n```\n{DONE}\n")),
        (
            "long fence holding a short one",
            format!("````\n```\n{DONE}\n"),
        ),
        (
            "mid-message",
            format!("{DONE}\nThen I tidied up the README."),
        ),
        ("inline in a sentence", format!("Signal: {DONE}")),
        ("trailing text on the line", format!("{DONE} done")),
        (
            "malformed",
            r#"{"pelhaim":"step_complete","station":"s1","summary":"x""#.to_string(),
        ),
        (
            "not an object",
            r#"["pelhaim","step_complete"]"#.to_string(),
        ),
        (
            "unknown kind",
            r#"{"pelhaim":"merge_now","station":"s1","summary":"x"}"#.to_string(),
        ),
        (
            "non-string kind",
            r#"{"pelhaim":1,"station":"s1","summary":"x"}"#.to_string(),
        ),
        ("indented code block", format!("Example:\n\n    {DONE}")),
        ("quoted", format!("> {DONE}")),
    ];
    for (why, text) in cases {
        assert_eq!(parse_signal(&text), None, "{why}");
    }

    let huge = format!(
        "{{\"pelhaim\":\"step_complete\",\"station\":\"s1\",\"summary\":\"{}\"}}",
        "x".repeat(1 << 20)
    );
    assert_eq!(parse_signal(&huge), None, "oversized line");
    let deep = format!("{}{}", "[".repeat(10_000), "]".repeat(10_000));
    assert_eq!(parse_signal(&deep), None, "deep nesting must not panic");
}

#[test]
fn signal_two_objects_rejected() {
    let other = r#"{"pelhaim":"step_complete","station":"s2","summary":"also"}"#;
    assert_eq!(parse_signal(&format!("{DONE}\n{DONE}")), None);
    assert_eq!(parse_signal(&format!("{other}\nok\n{DONE}")), None);
    // A quoted example earlier in the message still makes the message ambiguous (F25).
    assert_eq!(
        parse_signal(&format!("Format:\n```\n{other}\n```\nDone.\n{DONE}")),
        None
    );
    // An unknown-kind object is still signal-shaped.
    assert_eq!(
        parse_signal(&format!("{{\"pelhaim\":\"note\"}}\n{DONE}")),
        None
    );
    // A JSON line that is not signal-shaped does not count.
    assert_eq!(
        parse_signal(&format!("{{\"status\":\"ok\"}}\n{DONE}")),
        Some(done("s1", "Tests pass.", None))
    );
}

#[test]
fn signal_whole_message_object_for_codex_schema() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/launch/codex/output_schema.jsonl");
    let last_message = std::fs::read_to_string(fixture)
        .unwrap()
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["item"]["type"] == "agent_message")
        .filter_map(|v| v["item"]["text"].as_str().map(str::to_owned))
        .next()
        .unwrap();
    assert_eq!(
        parse_signal(&last_message),
        Some(done(
            "s1",
            "cargo test -q passed: 2 tests, 0 failures.",
            None
        ))
    );

    let pretty = "{\n  \"pelhaim\": \"park\",\n  \"question\": \"q\",\n  \"default\": \"d\",\n  \"why\": \"w\",\n  \"station\": null,\n  \"summary\": null,\n  \"notes\": null,\n  \"questions\": null\n}\n";
    assert_eq!(
        parse_signal(pretty),
        Some(Signal::Park {
            question: "q".into(),
            default: "d".into(),
            why: "w".into(),
        })
    );
    assert_eq!(parse_signal("{\n  \"pelhaim\": \"park\"\n"), None);
}

fn assert_strict(schema: &Value, path: &str) {
    match schema {
        Value::Object(map) => {
            if let Some(props) = map.get("properties") {
                let props = props.as_object().unwrap();
                assert_eq!(
                    map.get("additionalProperties"),
                    Some(&Value::Bool(false)),
                    "{path}: additionalProperties"
                );
                let mut required: Vec<&str> = map["required"]
                    .as_array()
                    .unwrap_or_else(|| panic!("{path}: required must be an array"))
                    .iter()
                    .map(|v| v.as_str().unwrap())
                    .collect();
                required.sort_unstable();
                let mut keys: Vec<&str> = props.keys().map(String::as_str).collect();
                keys.sort_unstable();
                assert_eq!(required, keys, "{path}: every property is required");
            }
            for (k, v) in map {
                assert_strict(v, &format!("{path}/{k}"));
            }
        }
        Value::Array(items) => {
            for (i, v) in items.iter().enumerate() {
                assert_strict(v, &format!("{path}/{i}"));
            }
        }
        _ => {}
    }
}

#[test]
fn signal_schema_is_valid_json() {
    let schema: Value = serde_json::from_str(SIGNAL_SCHEMA).unwrap();
    assert_eq!(
        schema["type"], "object",
        "OpenAI strict wants an object root"
    );
    assert!(schema.get("anyOf").is_none(), "no anyOf at the root");
    assert_strict(&schema, "");
    let kinds: Vec<&str> = schema["properties"]["pelhaim"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["step_complete", "ask", "park", "request_push"]);
    let notes = &schema["properties"]["notes"]["type"];
    assert_eq!(notes, &serde_json::json!(["string", "null"]));
}

/// Owner ruling 2026-12-21: a Codex train asks for a push with its final message.
#[test]
fn request_push_signal_parses_and_needs_its_reason() {
    assert_eq!(
        parse_signal(r#"{"pelhaim":"request_push","reason":"reviewer asked"}"#),
        Some(Signal::RequestPush {
            reason: "reviewer asked".into()
        })
    );
    assert_eq!(parse_signal(r#"{"pelhaim":"request_push"}"#), None);
    assert_eq!(
        parse_signal(r#"{"pelhaim":"request_push","reason":"x","summary":"y"}"#),
        None,
        "no fields of other kinds"
    );
}
