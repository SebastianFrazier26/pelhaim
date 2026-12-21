use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use pelhaim::mcp_step::serve;
use serde_json::{Value, json};

fn run(station: &str, park: bool, lines: &[Value]) -> Vec<Value> {
    let mut input = String::new();
    for l in lines {
        input.push_str(&l.to_string());
        input.push('\n');
    }
    run_raw(station, park, &input)
}

fn run_raw(station: &str, park: bool, input: &str) -> Vec<Value> {
    let mut out = Vec::new();
    serve(station, park, input.as_bytes(), &mut out).unwrap();
    String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn call(id: Value, name: &str, arguments: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}})
}

fn tool_names(resp: &Value) -> Vec<&str> {
    resp["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect()
}

fn handshake() -> Vec<(String, Value)> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../pelhaim-adapters/tests/fixtures/launch/claude/mcp_handshake.jsonl");
    std::fs::read_to_string(path)
        .unwrap()
        .lines()
        .map(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            (v["from"].as_str().unwrap().to_owned(), v["msg"].clone())
        })
        .collect()
}

#[test]
fn mcp_handshake_matches_recorded_client() {
    let recorded = handshake();
    let client: Vec<Value> = recorded
        .iter()
        .filter(|(from, _)| from == "client")
        .map(|(_, m)| m.clone())
        .collect();
    let expected: Vec<&Value> = recorded
        .iter()
        .filter(|(from, _)| from == "server")
        .map(|(_, m)| m)
        .collect();
    let got = run("s1", false, &client);
    assert_eq!(
        got.len(),
        expected.len(),
        "one reply per request, none per notification"
    );

    // server/discover, with its string id echoed.
    assert_eq!(&got[0], expected[0]);

    let mut init = expected[1].clone();
    init["result"]["serverInfo"]["version"] = json!(env!("CARGO_PKG_VERSION"));
    assert_eq!(got[1], init);

    // The probe's tools/list was a stand-in; ours keeps its shape and adds the optional fields.
    assert_eq!(got[2]["id"], expected[2]["id"]);
    assert_eq!(tool_names(&got[2]), ["step_complete", "request_push"]);
    let schema = &got[2]["result"]["tools"][0]["inputSchema"];
    assert_eq!(schema["type"], "object");
    assert_eq!(schema["required"], json!(["station_id", "summary"]));
    for key in ["station_id", "summary", "artifacts", "notes_for_owner"] {
        assert!(schema["properties"].get(key).is_some(), "{key}");
    }

    assert_eq!(&got[3], expected[3]);
}

#[test]
fn mcp_wrong_station_is_error() {
    let got = run(
        "s1",
        false,
        &[
            call(
                json!(7),
                "step_complete",
                json!({"station_id":"s2","summary":"done"}),
            ),
            call(
                json!("a"),
                "step_complete",
                json!({"station_id":"s1","summary":"done","artifacts":["x.rs"],"notes_for_owner":"n"}),
            ),
            call(json!(8), "step_complete", json!({"station_id":"s1"})),
            call(
                json!(9),
                "step_complete",
                json!({"station_id":"s1","summary":5}),
            ),
            call(
                json!(10),
                "step_complete",
                json!({"station_id":"s1","summary":"x","artifacts":"x.rs"}),
            ),
            call(json!(11), "step_complete", json!("not an object")),
        ],
    );
    assert_eq!(got.len(), 6);
    assert_eq!(got[0]["id"], 7);
    assert_eq!(got[0]["result"]["isError"], true);
    assert_eq!(got[0]["result"]["content"][0]["text"], "unknown station s2");

    assert_eq!(got[1]["id"], "a");
    assert_eq!(
        got[1]["result"],
        json!({"content":[{"type":"text","text":"Recorded. End your turn now."}]})
    );
    for bad in &got[2..] {
        assert_eq!(bad["result"]["isError"], true, "{bad}");
        assert_ne!(
            bad["result"]["content"][0]["text"],
            "Recorded. End your turn now."
        );
    }

    // An oversized id in the reply text is cut, not echoed whole.
    let long = "z".repeat(10_000);
    let got = run(
        "s1",
        false,
        &[call(
            json!(1),
            "step_complete",
            json!({"station_id":long,"summary":"x"}),
        )],
    );
    let text = got[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.starts_with("unknown station z") && text.len() < 200,
        "{text}"
    );
}

#[test]
fn mcp_park_tool_only_with_flag() {
    let list = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    let park = call(
        json!(2),
        "park_decision",
        json!({"question":"Rename it?","default":"keep","why":"no callers"}),
    );

    let without = run("s1", false, &[list.clone(), park.clone()]);
    assert_eq!(tool_names(&without[0]), ["step_complete", "request_push"]);
    assert_eq!(without[1]["error"]["code"], -32602);
    assert!(without[1].get("result").is_none());

    let with = run("s1", true, &[list, park]);
    assert_eq!(
        tool_names(&with[0]),
        ["step_complete", "request_push", "park_decision"]
    );
    let schema = &with[0]["result"]["tools"][2]["inputSchema"];
    assert_eq!(schema["required"], json!(["question", "default", "why"]));
    assert!(with[1]["result"].get("isError").is_none(), "{}", with[1]);
    let text = with[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(text.starts_with("Recorded."), "{text}");

    let bad = run(
        "s1",
        true,
        &[call(json!(3), "park_decision", json!({"question":"q"}))],
    );
    assert_eq!(bad[0]["result"]["isError"], true);
}

#[test]
fn mcp_unknown_method_errors() {
    let got = run_raw(
        "s1",
        false,
        concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"resources/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/cancelled\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"something/else\"}\n",
            "\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"rm_rf\",\"arguments\":{}}}\n",
            "this is not json\n",
            "{\"jsonrpc\":\"2.0\",\"id\":{\"x\":1},\"method\":\"tools/list\"}\n",
            "[{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}]\n",
            "{\"jsonrpc\":\"2.0\",\"id\":4,\"result\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"ping\"}\n",
        ),
    );
    assert_eq!(got.len(), 6, "{got:?}");
    assert_eq!(got[0]["id"], 1);
    assert_eq!(got[0]["error"]["code"], -32601);
    assert_eq!(got[1]["id"], 2);
    assert_eq!(got[1]["error"]["code"], -32602);
    assert_eq!(got[2]["id"], Value::Null);
    assert_eq!(got[2]["error"]["code"], -32700);
    assert_eq!(got[3]["id"], Value::Null);
    assert_eq!(got[3]["error"]["code"], -32600);
    assert_eq!(got[4]["id"], Value::Null);
    assert_eq!(got[4]["error"]["code"], -32600);
    assert_eq!(got[5], json!({"jsonrpc":"2.0","id":5,"result":{}}));

    let huge = format!(
        "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\",\"pad\":\"{}\"}}\n{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}}\n",
        "x".repeat(4 << 20)
    );
    let got = run_raw("s1", false, &huge);
    assert_eq!(got.len(), 2);
    assert_eq!(got[0]["error"]["code"], -32600);
    assert_eq!(got[1]["id"], 2);
    assert!(got[1]["result"]["tools"].is_array());
}

#[test]
fn mcp_step_subcommand_serves_stdio_and_exits_on_eof() {
    let data = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pelhaim"))
        .args(["mcp-step", "--station", "s1"])
        .env("HOME", data.path())
        .env("PELHAIM_DATA_DIR", data.path())
        .env("PELHAIM_CONFIG", data.path().join("missing.toml"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for (from, msg) in handshake() {
        if from == "client" {
            writeln!(stdin, "{msg}").unwrap();
        }
    }
    drop(stdin);
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut stdout)
        .unwrap();
    let status = child.wait().unwrap();
    assert!(status.success());
    assert_eq!(stdout.lines().count(), 4, "{stdout}");
    let last: Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(
        last["result"]["content"][0]["text"],
        "Recorded. End your turn now."
    );
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(!stderr.contains("probe done"), "arguments are never logged");
    assert_eq!(
        std::fs::read_dir(data.path()).unwrap().count(),
        0,
        "the server writes no files"
    );
}

/// Owner ruling 2026-12-21: `request_push` is always offered and only asks.
#[test]
fn mcp_request_push_only_asks() {
    let ok = call(
        json!(1),
        "request_push",
        json!({"reason":"the reviewer needs it"}),
    );
    let bad = call(json!(2), "request_push", json!({"reason": 3}));
    let got = run("s1", false, &[ok, bad]);
    let text = got[0]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("Nothing is pushed until they press Approve"),
        "{text}"
    );
    assert_eq!(got[1]["result"]["isError"], json!(true));
}
