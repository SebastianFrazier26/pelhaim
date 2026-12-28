use std::collections::BTreeSet;

use pelhaim_core::conversation::{
    ConvFile, ConvKind, ConvRow, Record, RowKind, Src, UNKNOWN_RECORD, console_key, envelope,
    key_file_name, key_from_file_name, path_hash, retention_plan, rows_from_record,
};
use pelhaim_core::testkit::ts;
use pelhaim_core::{SessionKey, Tool, Ts};
use serde_json::{Value, json};

fn at() -> Ts {
    ts("2026-12-28T10:00:00Z")
}

fn rec(src: Src, v: Value) -> Record {
    Record::new(at(), src, v)
}

fn observe() -> Src {
    Src::Observe {
        path_hash: path_hash(b"/fixtures/S1.jsonl"),
        off: 0,
        end: 10,
    }
}

fn kinds(rows: &[ConvRow]) -> Vec<RowKind> {
    rows.iter().map(|r| r.kind).collect()
}

fn line_rows(src: Src, line: &str) -> Vec<ConvRow> {
    rows_from_record(&rec(src, serde_json::from_str(line).unwrap()))
}

#[test]
fn envelope_round_trips() {
    let raw = r#"{"z":1,  "a" : "x"}"#;
    let src = observe();
    let line = envelope(at(), &src, raw);
    assert!(line.ends_with(&format!("\"rec\":{raw}}}")), "{line}");
    let back: Record = serde_json::from_str(&line).unwrap();
    assert_eq!(back, rec(src, json!({"z": 1, "a": "x"})));
    let r = rec(Src::Owner, json!({"text": "hi"}));
    let s = serde_json::to_string(&r).unwrap();
    assert_eq!(serde_json::from_str::<Record>(&s).unwrap(), r);
}

#[test]
fn observe_src_has_no_path() {
    let line = envelope(at(), &observe(), "{}");
    assert!(!line.contains("fixtures"), "{line}");
    assert!(!line.contains(".jsonl"), "{line}");
    let v: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(v["src"]["kind"], "observe");
    assert_eq!(v["src"]["path_hash"].as_str().unwrap().len(), 16);
}

#[test]
fn path_hash_is_fnv1a_test_vector() {
    assert_eq!(path_hash(b""), "cbf29ce484222325");
    assert_eq!(path_hash(b"a"), "af63dc4c8601ec8c");
    assert_eq!(path_hash(b"foobar"), "85944171f73967e8");
}

#[test]
fn claude_transcript_rows() {
    let user = r#"{"type":"user","message":{"role":"user","content":"Plan the week"}}"#;
    let rows = line_rows(observe(), user);
    assert_eq!(kinds(&rows), [RowKind::Owner]);
    assert_eq!(rows[0].text, "Plan the week");
    assert_eq!(rows[0].fold, None);

    let asst = r#"{"type":"assistant","message":{"role":"assistant","content":[
        {"type":"thinking","thinking":""},
        {"type":"text","text":"Running it.\nSecond line."},
        {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test\n--all","description":"x"}}]}}"#;
    let rows = line_rows(observe(), asst);
    assert_eq!(kinds(&rows), [RowKind::Agent, RowKind::ToolCall]);
    assert_eq!(rows[0].text, "Running it.\nSecond line.");
    assert_eq!(rows[1].text, "Bash cargo test");
    assert_eq!(rows[1].fold, None);

    let result = r#"{"type":"user","message":{"role":"user","content":[
        {"type":"tool_result","tool_use_id":"t1","content":[{"type":"text","text":"ok 3 passed\nmore"}]}]}}"#;
    let rows = line_rows(observe(), result);
    assert_eq!(kinds(&rows), [RowKind::ToolResult]);
    assert_eq!(rows[0].text, "ok 3 passed");
    assert_eq!(rows[0].fold.as_deref(), Some("ok 3 passed\nmore"));

    let title = r#"{"type":"ai-title","sessionId":"S1","aiTitle":"x"}"#;
    assert!(line_rows(observe(), title).is_empty());
}

#[test]
fn claude_stream_rows() {
    let lines = [
        r#"{"type":"system","subtype":"init","session_id":"S"}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Read","input":{"file_path":"/w/src/lib.rs"}}]},"session_id":"S"}"#,
        r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"t","type":"tool_result","content":"fn main() {}"}]},"session_id":"S"}"#,
        r#"{"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]},"session_id":"S"}"#,
        r#"{"type":"result","subtype":"success","result":"Done.","session_id":"S"}"#,
    ];
    let rows: Vec<ConvRow> = lines
        .iter()
        .flat_map(|l| line_rows(Src::Launch, l))
        .collect();
    assert_eq!(
        kinds(&rows),
        [RowKind::ToolCall, RowKind::ToolResult, RowKind::Agent]
    );
    assert_eq!(rows[0].text, "Read /w/src/lib.rs");
}

#[test]
fn codex_rollout_rows() {
    let lines = [
        r#"{"timestamp":"t","type":"session_meta","payload":{"id":"C1"}}"#,
        r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Run judge"}]}}"#,
        r#"{"timestamp":"t","type":"response_item","payload":{"type":"reasoning","summary":[]}}"#,
        r#"{"timestamp":"t","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Running."}]}}"#,
        r#"{"timestamp":"t","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"uv run judge\"}","call_id":"c"}}"#,
        r#"{"timestamp":"t","type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":"exit 0"}}"#,
        r#"{"timestamp":"t","type":"event_msg","payload":{"type":"token_count"}}"#,
    ];
    let rows: Vec<ConvRow> = lines.iter().flat_map(|l| line_rows(observe(), l)).collect();
    assert_eq!(
        kinds(&rows),
        [
            RowKind::Owner,
            RowKind::Agent,
            RowKind::ToolCall,
            RowKind::ToolResult
        ]
    );
    assert_eq!(rows[2].text, "exec_command uv run judge");
    assert_eq!(rows[3].fold.as_deref(), Some("exit 0"));
}

#[test]
fn codex_exec_rows() {
    let lines = [
        r#"{"type":"thread.started","thread_id":"T"}"#,
        r#"{"type":"turn.started"}"#,
        r#"{"type":"item.completed","item":{"id":"i1","type":"agent_message","text":"Looking."}}"#,
        r#"{"type":"item.started","item":{"id":"i2","type":"command_execution","command":"ls","aggregated_output":"","status":"in_progress"}}"#,
        r#"{"type":"item.completed","item":{"id":"i2","type":"command_execution","command":"ls","aggregated_output":"a\nb","exit_code":0}}"#,
        r#"{"type":"item.completed","item":{"id":"i3","type":"file_change","changes":[{"path":"src/lib.rs","kind":"update"}]}}"#,
        r#"{"type":"turn.completed"}"#,
    ];
    let rows: Vec<ConvRow> = lines
        .iter()
        .flat_map(|l| line_rows(Src::Launch, l))
        .collect();
    assert_eq!(
        kinds(&rows),
        [
            RowKind::Agent,
            RowKind::ToolCall,
            RowKind::ToolResult,
            RowKind::ToolCall
        ]
    );
    assert_eq!(rows[1].text, "$ ls");
    assert_eq!(rows[2].fold.as_deref(), Some("a\nb"));
    assert_eq!(rows[3].text, "edit src/lib.rs");
}

#[test]
fn owner_and_console_rows() {
    let r = rows_from_record(&rec(
        Src::Owner,
        json!({"text": "Use the fast path", "to": "1148", "how": "message"}),
    ));
    assert_eq!(kinds(&r), [RowKind::Owner]);
    assert_eq!(r[0].text, "Use the fast path");
    let r = rows_from_record(&rec(
        Src::Console,
        json!({"text": "/plan x", "who": "owner"}),
    ));
    assert_eq!(kinds(&r), [RowKind::Owner]);
    let r = rows_from_record(&rec(Src::Console, json!({"text": "planning"})));
    assert_eq!(kinds(&r), [RowKind::System]);
    let r = rows_from_record(&rec(Src::Pelhaim, json!({"text": "(source reset)"})));
    assert_eq!(kinds(&r), [RowKind::Marker]);
    let r = rows_from_record(&rec(Src::Launch, json!({"text": "not json"})));
    assert_eq!(kinds(&r), [RowKind::System]);
    assert_eq!(r[0].text, "not json");
}

#[test]
fn unknown_record_is_one_system_row() {
    for v in [
        json!({"type": "brand_new_thing"}),
        json!([1, 2]),
        json!("text"),
        json!({"type": "user", "message": {"content": 5}}),
        json!({"no_type": true, "x": 1}),
    ] {
        let r = rows_from_record(&rec(observe(), v.clone()));
        assert_eq!(r.len(), 1, "{v}");
        assert_eq!(r[0].kind, RowKind::System);
        assert_eq!(r[0].text, UNKNOWN_RECORD);
    }
    let r = rows_from_record(&rec(Src::Owner, json!({"x": 1})));
    assert_eq!(r[0].text, UNKNOWN_RECORD);
}

#[test]
fn key_file_name_round_trips() {
    let k = SessionKey("claude:abc/agent-1".into());
    assert_eq!(key_file_name(&k).unwrap(), "claude%3Aabc%2Fagent-1.jsonl");
    for k in [
        k,
        SessionKey::codex("019a-ff.e_1"),
        SessionKey("claude:é %/..".into()),
    ] {
        let f = key_file_name(&k).unwrap();
        assert!(!f.contains('/'));
        assert_eq!(key_from_file_name(&f), Some(k));
    }
}

#[test]
fn key_file_name_refuses_dotdot_and_long() {
    assert_eq!(key_file_name(&SessionKey("..".into())), None);
    assert_eq!(key_file_name(&SessionKey(".".into())), None);
    assert_eq!(key_file_name(&SessionKey(String::new())), None);
    assert_eq!(key_file_name(&SessionKey("x".repeat(201))), None);
    assert_eq!(key_file_name(&SessionKey("/".repeat(70))), None);
    assert!(key_file_name(&SessionKey("x".repeat(190))).is_some());
    assert_eq!(key_from_file_name("...jsonl"), None);
    assert_eq!(key_from_file_name("..jsonl"), None);
    assert_eq!(key_from_file_name("a/b.jsonl"), None);
    assert_eq!(key_from_file_name("a%2.jsonl"), None);
    assert_eq!(key_from_file_name("a%41.jsonl"), None, "non-canonical");
    assert_eq!(
        key_from_file_name("claude%3aS1.jsonl"),
        None,
        "lower-case hex"
    );
    assert_eq!(
        key_from_file_name("claude%3AS1.jsonl"),
        Some(SessionKey("claude:S1".into()))
    );
    assert_eq!(key_from_file_name("a.json"), None);
}

#[test]
fn console_key_is_monthly() {
    let d = chrono::NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
    let k = console_key(d);
    assert_eq!(k.0, "console:2026-12");
    assert_eq!(key_file_name(&k).unwrap(), "console%3A2026-12.jsonl");
    let d2 = chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
    assert_eq!(console_key(d2), k);
}

fn file(key: &str, bytes: u64, last: &str) -> ConvFile {
    ConvFile {
        key: SessionKey(key.into()),
        project: "p".into(),
        kind: ConvKind::Observed,
        tool: Some(Tool::Claude),
        bytes,
        first_at: ts(last),
        last_at: ts(last),
    }
}

fn keys(v: &[SessionKey]) -> Vec<&str> {
    v.iter().map(|k| k.0.as_str()).collect()
}

#[test]
fn retention_age_first_then_size() {
    let now = ts("2026-12-28T00:00:00Z");
    let files = [
        file("old", 10, "2026-09-01T00:00:00Z"),
        file("mid", 50, "2026-12-01T00:00:00Z"),
        file("new", 50, "2026-12-27T00:00:00Z"),
        file("newer", 50, "2026-12-27T12:00:00Z"),
    ];
    let plan = retention_plan(&files, &BTreeSet::new(), now, 90, 100);
    assert_eq!(keys(&plan), ["old", "mid"]);
    let plan = retention_plan(&files, &BTreeSet::new(), now, 90, 1000);
    assert_eq!(keys(&plan), ["old"]);
}

#[test]
fn retention_never_size_cuts_live_file() {
    let now = ts("2026-12-28T00:00:00Z");
    let files = [
        file("live", 100, "2026-12-01T00:00:00Z"),
        file("other", 100, "2026-12-02T00:00:00Z"),
        file("live-old", 1, "2026-01-01T00:00:00Z"),
    ];
    let live: BTreeSet<SessionKey> = [SessionKey("live".into()), SessionKey("live-old".into())]
        .into_iter()
        .collect();
    let plan = retention_plan(&files, &live, now, 90, 50);
    assert_eq!(keys(&plan), ["live-old", "other"]);
}

#[test]
fn retention_whole_files_only() {
    let now = ts("2026-12-28T00:00:00Z");
    let files = [
        file("a", 60, "2026-12-20T00:00:00Z"),
        file("b", 60, "2026-12-21T00:00:00Z"),
    ];
    let plan = retention_plan(&files, &BTreeSet::new(), now, 90, 100);
    assert_eq!(keys(&plan), ["a"]);
    let plan = retention_plan(&files, &BTreeSet::new(), now, 90, 120);
    assert!(plan.is_empty());
    let plan = retention_plan(&files, &BTreeSet::new(), now, 90, 0);
    assert_eq!(keys(&plan), ["a", "b"]);
}
