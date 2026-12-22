//! The hidden `pelhaim mcp-step` stdio MCP server: newline-delimited JSON-RPC 2.0.
//!
//! It only answers. The completion itself reaches pelhaim through the CLI's own stream
//! (the `mcp__pelhaim__step_complete` tool use), so the server never writes files and
//! never logs, least of all tool arguments.

use std::io::{BufRead, Write};

use pelhaim_core::{sanitize_line, truncate_chars};
use serde_json::{Map, Value, json};

/// Claude's requests are a few KiB; a line past this is refused and skipped, not buffered.
pub const REQUEST_MAX_BYTES: usize = 1 << 20;

const STATION_ECHO_MAX: usize = 64;
const RECORDED: &str = "Recorded. End your turn now.";
const PARKED: &str = "Recorded. Continue with independent work.";
const PUSH_ASKED: &str = "Asked the owner in pelhaim. Nothing is pushed until they press Approve; \
pelhaim tells you the answer. Carry on with your step.";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

pub fn serve(
    station: &str,
    park: bool,
    mut input: impl BufRead,
    mut output: impl Write,
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    loop {
        let reply = match read_line(&mut input, &mut buf)? {
            Line::Eof => return Ok(()),
            Line::TooLong => Some(error(Value::Null, INVALID_REQUEST, "request too large")),
            Line::Ok => handle(station, park, &buf),
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut output, &reply)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
}

enum Line {
    Ok,
    TooLong,
    Eof,
}

fn read_line(input: &mut impl BufRead, buf: &mut Vec<u8>) -> std::io::Result<Line> {
    buf.clear();
    let mut too_long = false;
    let mut read_any = false;
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            return Ok(match (read_any, too_long) {
                (false, _) => Line::Eof,
                (true, true) => Line::TooLong,
                (true, false) => Line::Ok,
            });
        }
        read_any = true;
        let (take, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (i, true),
            None => (chunk.len(), false),
        };
        if !too_long {
            if buf.len() + take > REQUEST_MAX_BYTES {
                too_long = true;
                buf.clear();
            } else {
                buf.extend_from_slice(&chunk[..take]);
            }
        }
        input.consume(if done { take + 1 } else { take });
        if done {
            return Ok(if too_long { Line::TooLong } else { Line::Ok });
        }
    }
}

fn handle(station: &str, park: bool, line: &[u8]) -> Option<Value> {
    if line.trim_ascii().is_empty() {
        return None;
    }
    let msg: Value = match serde_json::from_slice(line) {
        Ok(v) => v,
        Err(_) => return Some(error(Value::Null, PARSE_ERROR, "parse error")),
    };
    let Value::Object(msg) = msg else {
        return Some(error(Value::Null, INVALID_REQUEST, "invalid request"));
    };
    let id = match msg.get("id") {
        None => None,
        Some(id @ (Value::String(_) | Value::Number(_))) => Some(id.clone()),
        Some(_) => return Some(error(Value::Null, INVALID_REQUEST, "invalid id")),
    };
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        if msg.contains_key("result") || msg.contains_key("error") {
            return None;
        }
        return Some(error(
            id.unwrap_or(Value::Null),
            INVALID_REQUEST,
            "no method",
        ));
    };
    // JSON-RPC never answers a notification, known or not.
    let id = id?;
    let params = msg.get("params");
    let result = match method {
        "initialize" => initialize(params),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools(park) })),
        "tools/call" => call(station, park, params),
        _ => Err((METHOD_NOT_FOUND, "method not found")),
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => error(id, code, message),
    })
}

fn error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

type Outcome = Result<Value, (i64, &'static str)>;

fn initialize(params: Option<&Value>) -> Outcome {
    let version = params
        .and_then(|p| p.get("protocolVersion"))
        .and_then(Value::as_str)
        .ok_or((INVALID_PARAMS, "protocolVersion required"))?;
    Ok(json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "pelhaim", "version": env!("CARGO_PKG_VERSION") },
    }))
}

fn tools(park: bool) -> Vec<Value> {
    let mut tools = vec![json!({
        "name": "step_complete",
        "description": "Report that your pelhaim step is complete: pass this step's station_id and a one-paragraph summary, then end your turn. pelhaim runs its own checks next.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "station_id": { "type": "string" },
                "summary": { "type": "string" },
                "artifacts": { "type": "array", "items": { "type": "string" } },
                "notes_for_owner": { "type": "string" },
            },
            "required": ["station_id", "summary"],
        },
    })];
    tools.push(json!({
        "name": "request_push",
        "description": "Ask the owner to push this train's branch and open its pull request now. Pushing or opening a pull request yourself always fails inside pelhaim; this is the only way. The owner sees the exact commits, diffstat, title and body, and presses Approve or Decline.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "reason": { "type": "string" },
            },
            "required": ["reason"],
        },
    }));
    if park {
        tools.push(json!({
            "name": "park_decision",
            "description": "Record a design question you are parking: the question, the default you are going ahead with, and why. The owner is alerted; continue with independent work.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": { "type": "string" },
                    "default": { "type": "string" },
                    "why": { "type": "string" },
                },
                "required": ["question", "default", "why"],
            },
        }));
    }
    tools
}

fn call(station: &str, park: bool, params: Option<&Value>) -> Outcome {
    let name = params
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .ok_or((INVALID_PARAMS, "tool name required"))?;
    let empty = Map::new();
    let args = match params.and_then(|p| p.get("arguments")) {
        None | Some(Value::Null) => Ok(&empty),
        Some(Value::Object(m)) => Ok(m),
        Some(_) => Err(BAD_ARGS.to_owned()),
    };
    let checked = match name {
        "step_complete" => args.and_then(|a| step_complete(station, a)),
        "park_decision" if park => args.and_then(park_decision),
        "request_push" => args.and_then(request_push),
        _ => return Err((INVALID_PARAMS, "unknown tool")),
    };
    Ok(match checked {
        Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
        Err(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": true }),
    })
}

const BAD_ARGS: &str = "invalid arguments: expected an object";

fn step_complete(station: &str, args: &Map<String, Value>) -> Result<&'static str, String> {
    let id = args
        .get("station_id")
        .and_then(Value::as_str)
        .ok_or("invalid arguments: station_id must be a string")?;
    if id != station {
        let head: String = id.chars().take(STATION_ECHO_MAX * 2).collect();
        return Err(format!(
            "unknown station {}",
            truncate_chars(&sanitize_line(&head), STATION_ECHO_MAX)
        ));
    }
    args.get("summary")
        .and_then(Value::as_str)
        .ok_or("invalid arguments: summary must be a string")?;
    match args.get("artifacts") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) if items.iter().all(Value::is_string) => {}
        Some(_) => return Err("invalid arguments: artifacts must be a list of strings".into()),
    }
    optional_string(args, "notes_for_owner")?;
    Ok(RECORDED)
}

fn park_decision(args: &Map<String, Value>) -> Result<&'static str, String> {
    for key in ["question", "default", "why"] {
        if !args.get(key).is_some_and(Value::is_string) {
            return Err(format!("invalid arguments: {key} must be a string"));
        }
    }
    Ok(PARKED)
}

fn request_push(args: &Map<String, Value>) -> Result<&'static str, String> {
    if !args.get("reason").is_some_and(Value::is_string) {
        return Err("invalid arguments: reason must be a string".into());
    }
    Ok(PUSH_ASKED)
}

fn optional_string(args: &Map<String, Value>, key: &str) -> Result<(), String> {
    match args.get(key) {
        None | Some(Value::Null | Value::String(_)) => Ok(()),
        Some(_) => Err(format!("invalid arguments: {key} must be a string")),
    }
}
