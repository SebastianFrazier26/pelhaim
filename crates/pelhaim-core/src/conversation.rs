//! Saved conversations (spec §5): the record envelope, rows for the train view, file names,
//! the retention planner and the agent's checklist. Pure: the files live in
//! `pelhaim::conversations`.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{Tool, Ts};
use crate::ids::SessionKey;
use crate::text::{sanitize_line, truncate_chars};

pub const RECORD_VERSION: u32 = 1;

/// The console's reserved project folder; slugs never start with `_`.
pub const CONSOLE_PROJECT: &str = "_pelhaim";

const NAME_MAX: usize = 200;
const SUMMARY_CHARS: usize = 120;

/// Where a record came from. An observed source is named by `path_hash`, so saved files hold
/// no path under `~/.claude` or `~/.codex`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Src {
    Observe {
        path_hash: String,
        /// The line's first byte in the source file.
        off: u64,
        /// The byte just past the line's newline.
        end: u64,
    },
    Launch,
    Owner,
    Planner,
    Console,
    /// pelhaim's own markers: a source reset, a gap while saving was stopped.
    Pelhaim,
}

/// One line of a conversation file. `rec` is the CLI's own JSON line as received, or
/// `{"text": …}` for owner messages, markers and non-JSON lines.
#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct Record {
    pub v: u32,
    pub at: Ts,
    pub src: Src,
    pub rec: Value,
}

impl Record {
    pub fn new(at: Ts, src: Src, rec: Value) -> Self {
        Self {
            v: RECORD_VERSION,
            at,
            src,
            rec,
        }
    }
}

/// The envelope around raw record bytes, so a line with nothing masked is saved byte for byte.
/// `rec_json` must already be one valid JSON value; no newline is added.
pub fn envelope(at: Ts, src: &Src, rec_json: &str) -> String {
    let at = serde_json::to_string(&at).unwrap_or_else(|_| "null".into());
    let src = serde_json::to_string(src).unwrap_or_else(|_| "null".into());
    format!("{{\"v\":{RECORD_VERSION},\"at\":{at},\"src\":{src},\"rec\":{rec_json}}}")
}

/// FNV-1a, 64-bit, lower-case hex. Written here rather than `DefaultHasher`, whose output may
/// change between Rust releases, so a saved hash keeps matching its source.
pub fn path_hash(bytes: &[u8]) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Debug)]
pub enum ConvKind {
    Launched,
    Observed,
    Planner,
    Console,
}

impl ConvKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ConvKind::Launched => "launched",
            ConvKind::Observed => "observed",
            ConvKind::Planner => "planner",
            ConvKind::Console => "console",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "launched" => ConvKind::Launched,
            "observed" => ConvKind::Observed,
            "planner" => ConvKind::Planner,
            "console" => ConvKind::Console,
            _ => return None,
        })
    }
}

/// One saved conversation file, as indexed. `tool` is `None` for the console.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct ConvFile {
    pub key: SessionKey,
    pub project: String,
    pub kind: ConvKind,
    pub tool: Option<Tool>,
    pub bytes: u64,
    pub first_at: Ts,
    pub last_at: Ts,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum RowKind {
    Owner,
    Agent,
    ToolCall,
    ToolResult,
    System,
    Marker,
}

/// One row of the train view's conversation panel. `fold` is the body shown when the row is
/// opened; owner and agent text are never folded.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct ConvRow {
    pub at: Ts,
    pub kind: RowKind,
    pub text: String,
    pub fold: Option<String>,
}

pub const UNKNOWN_RECORD: &str = "(unknown record)";

pub fn rows_from_record(r: &Record) -> Vec<ConvRow> {
    let at = r.at;
    let row = |kind, text: String, fold| ConvRow {
        at,
        kind,
        text,
        fold,
    };
    let text_of = |v: &Value| v.get("text").and_then(Value::as_str).map(str::to_owned);
    match &r.src {
        Src::Owner => match text_of(&r.rec) {
            Some(t) => vec![row(RowKind::Owner, t, None)],
            None => unknown(at),
        },
        Src::Pelhaim => match text_of(&r.rec) {
            Some(t) => vec![row(RowKind::Marker, t, None)],
            None => unknown(at),
        },
        Src::Console => match text_of(&r.rec) {
            Some(t) => {
                let owner = r.rec.get("who").and_then(Value::as_str) == Some("owner");
                let kind = if owner {
                    RowKind::Owner
                } else {
                    RowKind::System
                };
                vec![row(kind, t, None)]
            }
            None => unknown(at),
        },
        Src::Observe { .. } | Src::Launch | Src::Planner => cli_rows(at, &r.rec),
    }
}

fn unknown(at: Ts) -> Vec<ConvRow> {
    vec![ConvRow {
        at,
        kind: RowKind::System,
        text: UNKNOWN_RECORD.into(),
        fold: None,
    }]
}

fn cli_rows(at: Ts, rec: &Value) -> Vec<ConvRow> {
    let Some(obj) = rec.as_object() else {
        return unknown(at);
    };
    let ty = obj.get("type").and_then(Value::as_str);
    if ty.is_none()
        && obj.len() == 1
        && let Some(t) = obj.get("text").and_then(Value::as_str)
    {
        return vec![ConvRow {
            at,
            kind: RowKind::System,
            text: t.to_owned(),
            fold: None,
        }];
    }
    let mut out = Vec::new();
    match ty {
        Some("user" | "assistant") if obj.contains_key("message") => {
            claude_rows(at, rec, &mut out);
        }
        Some("response_item") => codex_item_rows(at, rec.get("payload"), &mut out),
        Some(t) if t.starts_with("item.") => codex_exec_rows(at, t, rec.get("item"), &mut out),
        Some("error" | "turn.failed") => {
            let msg = rec
                .get("message")
                .or_else(|| rec.pointer("/error/message"))
                .and_then(Value::as_str)
                .unwrap_or("error");
            out.push(ConvRow {
                at,
                kind: RowKind::System,
                text: msg.to_owned(),
                fold: None,
            });
        }
        Some(t) if QUIET_TYPES.contains(&t) => {}
        _ => return unknown(at),
    }
    out
}

/// Record types with nothing to read: hooks, system notices, results, token counts, the
/// session header, turn boundaries, titles.
const QUIET_TYPES: &[&str] = &[
    "system",
    "result",
    "rate_limit_event",
    "ai-title",
    "summary",
    "session_meta",
    "turn_context",
    "event_msg",
    "compacted",
    "thread.started",
    "turn.started",
    "turn.completed",
    "control_request",
    "control_response",
    "stream_event",
    "file-history-snapshot",
];

/// Exec item types handled above at another stage (started vs completed), or never shown.
const QUIET_ITEMS: &[&str] = &[
    "agent_message",
    "command_execution",
    "file_change",
    "mcp_tool_call",
    "web_search",
    "error",
    "reasoning",
    "todo_list",
];

fn one_line(s: &str) -> String {
    truncate_chars(
        &sanitize_line(s.lines().next().unwrap_or("")),
        SUMMARY_CHARS,
    )
}

fn folded(kind: RowKind, at: Ts, body: String) -> ConvRow {
    ConvRow {
        at,
        kind,
        text: one_line(&body),
        fold: Some(body),
    }
}

/// A tool call's one-line summary: its name and the input field that says most.
pub fn tool_summary(name: &str, input: Option<&Value>) -> String {
    let arg = input.and_then(|i| {
        if let Some(s) = i.as_str() {
            return Some(s.to_owned());
        }
        let o = i.as_object()?;
        [
            "command",
            "cmd",
            "file_path",
            "path",
            "pattern",
            "description",
            "url",
            "query",
            "prompt",
        ]
        .iter()
        .find_map(|k| o.get(*k))
        .or_else(|| o.values().find(|v| v.is_string()))
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Array(a) => a
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" "),
            other => other.to_string(),
        })
    });
    match arg {
        Some(a) if !a.trim().is_empty() => one_line(&format!("{name} {a}")),
        _ => one_line(name),
    }
}

fn result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Claude transcript lines and `stream-json` events share this shape.
fn claude_rows(at: Ts, rec: &Value, out: &mut Vec<ConvRow>) {
    let user = rec.get("type").and_then(Value::as_str) == Some("user");
    let meta = rec.get("isMeta").and_then(Value::as_bool) == Some(true);
    let content = rec.pointer("/message/content");
    let plain = |kind, text: &str| ConvRow {
        at,
        kind,
        text: text.to_owned(),
        fold: None,
    };
    match content {
        Some(Value::String(s)) if user && meta => out.push(folded(RowKind::System, at, s.clone())),
        Some(Value::String(s)) if user => out.push(plain(RowKind::Owner, s)),
        Some(Value::String(s)) => out.push(plain(RowKind::Agent, s)),
        Some(Value::Array(items)) => {
            for it in items {
                match it.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let t = it.get("text").and_then(Value::as_str).unwrap_or("");
                        if meta {
                            out.push(folded(RowKind::System, at, t.to_owned()));
                        } else if user {
                            out.push(plain(RowKind::Owner, t));
                        } else {
                            out.push(plain(RowKind::Agent, t));
                        }
                    }
                    Some("tool_use" | "server_tool_use") => {
                        let name = it.get("name").and_then(Value::as_str).unwrap_or("tool");
                        out.push(plain(
                            RowKind::ToolCall,
                            &tool_summary(name, it.get("input")),
                        ));
                    }
                    Some("tool_result") => {
                        out.push(folded(
                            RowKind::ToolResult,
                            at,
                            result_text(it.get("content")),
                        ));
                    }
                    Some("thinking" | "redacted_thinking" | "image") => {}
                    _ => out.extend(unknown(at)),
                }
            }
        }
        _ => out.extend(unknown(at)),
    }
}

/// A Codex rollout file's `response_item` payload.
fn codex_item_rows(at: Ts, payload: Option<&Value>, out: &mut Vec<ConvRow>) {
    let Some(p) = payload else {
        out.extend(unknown(at));
        return;
    };
    let plain = |kind, text: String| ConvRow {
        at,
        kind,
        text,
        fold: None,
    };
    match p.get("type").and_then(Value::as_str) {
        Some("message") => {
            let text = result_text(p.get("content"));
            match p.get("role").and_then(Value::as_str) {
                Some("user") => out.push(plain(RowKind::Owner, text)),
                Some("assistant") => out.push(plain(RowKind::Agent, text)),
                _ => out.push(folded(RowKind::System, at, text)),
            }
        }
        Some("function_call" | "custom_tool_call" | "local_shell_call") => {
            let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
            let input = p.get("input").cloned().or_else(|| {
                let args = p.get("arguments")?.as_str()?;
                serde_json::from_str(args)
                    .ok()
                    .or_else(|| Some(Value::String(args.to_owned())))
            });
            out.push(plain(RowKind::ToolCall, tool_summary(name, input.as_ref())));
        }
        Some("function_call_output" | "custom_tool_call_output") => {
            let body = match p.get("output") {
                Some(Value::String(s)) => s.clone(),
                other => result_text(other),
            };
            out.push(folded(RowKind::ToolResult, at, body));
        }
        Some("reasoning") => {}
        _ => out.extend(unknown(at)),
    }
}

/// `codex exec --json` item events. A command shows as a call when it starts and as a
/// result when it completes; other items once, when they complete.
fn codex_exec_rows(at: Ts, ty: &str, item: Option<&Value>, out: &mut Vec<ConvRow>) {
    let Some(item) = item else {
        out.extend(unknown(at));
        return;
    };
    let started = ty == "item.started";
    let completed = ty == "item.completed";
    let plain = |kind, text: String| ConvRow {
        at,
        kind,
        text,
        fold: None,
    };
    match item.get("type").and_then(Value::as_str) {
        Some("agent_message") if completed => {
            let t = item.get("text").and_then(Value::as_str).unwrap_or("");
            out.push(plain(RowKind::Agent, t.to_owned()));
        }
        Some("command_execution") if started => {
            let cmd = item.get("command").and_then(Value::as_str).unwrap_or("");
            out.push(plain(RowKind::ToolCall, one_line(&format!("$ {cmd}"))));
        }
        Some("command_execution") if completed => {
            let body = item
                .get("aggregated_output")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            out.push(folded(RowKind::ToolResult, at, body));
        }
        Some("file_change") if completed => {
            let paths: Vec<&str> = item
                .get("changes")
                .and_then(Value::as_array)
                .map(|c| {
                    c.iter()
                        .filter_map(|ch| ch.get("path").and_then(Value::as_str))
                        .collect()
                })
                .unwrap_or_default();
            out.push(plain(
                RowKind::ToolCall,
                one_line(&format!("edit {}", paths.join(" "))),
            ));
        }
        Some("mcp_tool_call") if completed => {
            let name = item.get("tool").and_then(Value::as_str).unwrap_or("mcp");
            out.push(plain(
                RowKind::ToolCall,
                tool_summary(name, item.get("arguments")),
            ));
        }
        Some("web_search") if completed => {
            let q = item.get("query").and_then(Value::as_str).unwrap_or("");
            out.push(plain(RowKind::ToolCall, one_line(&format!("search {q}"))));
        }
        Some("error") if completed => {
            let m = item.get("message").and_then(Value::as_str).unwrap_or("");
            out.push(plain(RowKind::System, m.to_owned()));
        }
        Some(t) if QUIET_ITEMS.contains(&t) => {}
        _ => out.extend(unknown(at)),
    }
}

fn keep_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')
}

/// Percent-encodes every byte outside `[A-Za-z0-9._-]`; `None` for an empty name, `.`, `..`,
/// or an encoded name over 200 bytes.
pub fn encode_name(s: &str) -> Option<String> {
    if s.is_empty() || s == "." || s == ".." {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if keep_byte(b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    (out.len() <= NAME_MAX).then_some(out)
}

pub fn decode_name(s: &str) -> Option<String> {
    if s.is_empty() || s == "." || s == ".." || s.len() > NAME_MAX {
        return None;
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = s.get(i + 1..i + 3)?;
                // Only the upper-case form `encode_name` writes, so one name has one file.
                if !hex
                    .bytes()
                    .all(|c| c.is_ascii_digit() || (b'A'..=b'F').contains(&c))
                {
                    return None;
                }
                let v = u8::from_str_radix(hex, 16).ok()?;
                if keep_byte(v) {
                    return None;
                }
                out.push(v);
                i += 3;
            }
            c if keep_byte(c) => {
                out.push(c);
                i += 1;
            }
            _ => return None,
        }
    }
    let name = String::from_utf8(out).ok()?;
    (name != "." && name != "..").then_some(name)
}

pub fn key_file_name(key: &SessionKey) -> Option<String> {
    let name = encode_name(&key.0)?;
    let file = format!("{name}.jsonl");
    (file.len() <= NAME_MAX).then_some(file)
}

pub fn key_from_file_name(file: &str) -> Option<SessionKey> {
    let stem = file.strip_suffix(".jsonl")?;
    decode_name(stem).map(SessionKey)
}

/// The project folder's name; the console uses `CONSOLE_PROJECT`.
pub fn project_dir_name(project: &str) -> Option<String> {
    encode_name(project)
}

/// One console file per month, so retention drops old months whole.
pub fn console_key(month: chrono::NaiveDate) -> SessionKey {
    SessionKey(format!("console:{}", month.format("%Y-%m")))
}

pub fn is_console_key(key: &SessionKey) -> bool {
    key.0.starts_with("console:")
}

/// What retention deletes, whole files only (spec §5): every file not written for
/// `keep_days`, then the oldest by `last_at` until the total is at or under `max_total`. A key
/// in `live` is never chosen by the size rule.
pub fn retention_plan(
    files: &[ConvFile],
    live: &BTreeSet<SessionKey>,
    now: Ts,
    keep_days: u32,
    max_total: u64,
) -> Vec<SessionKey> {
    let cutoff = now - chrono::Duration::days(i64::from(keep_days));
    let mut chosen = Vec::new();
    let mut rest = Vec::new();
    for f in files {
        if f.last_at < cutoff {
            chosen.push(f.key.clone());
        } else {
            rest.push(f);
        }
    }
    let mut total: u64 = rest.iter().map(|f| f.bytes).sum();
    rest.sort_by(|a, b| a.last_at.cmp(&b.last_at).then_with(|| a.key.cmp(&b.key)));
    for f in rest {
        if total <= max_total {
            break;
        }
        if live.contains(&f.key) {
            continue;
        }
        total -= f.bytes;
        chosen.push(f.key.clone());
    }
    chosen
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum ChecklistState {
    Pending,
    Active,
    Done,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct ChecklistItem {
    pub text: String,
    pub state: ChecklistState,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
pub struct Checklist {
    pub items: Vec<ChecklistItem>,
}

/// What the train view shows a conversation for: a train on the board, or a past session
/// picked from the saved list.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ConvTarget {
    Train(crate::ids::TrainId),
    Saved(SessionKey),
}

/// A conversation loaded for the window: the tail of its file, and its train's decisions.
#[derive(Clone, PartialEq, Debug)]
pub struct LoadedConversation {
    pub file: ConvFile,
    /// Oldest first. Shared, so adding live rows copies pointers, not text.
    pub rows: Vec<std::sync::Arc<ConvRow>>,
    /// The read started past the file's beginning: older rows are not loaded.
    pub earlier: bool,
    /// How many saved records those are (from the index), for the `+N earlier` row.
    pub earlier_records: u64,
    /// Rows dropped from the front since the load (the live cap); only goes up, so a view can
    /// shift its row indices by the change.
    pub trimmed: u64,
    /// Which read of the file this is. A new one numbers its rows afresh, so a view's row
    /// indices from an earlier read mean nothing in it.
    pub load: u64,
    /// Newest first.
    pub decisions: Vec<crate::model::Decision>,
}

#[derive(Clone, PartialEq, Debug)]
pub enum ConvStatus {
    Loading,
    /// Nothing saved for it.
    Missing,
    Ready(std::sync::Arc<LoadedConversation>),
}

/// One entry of the saved-conversations picker.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SavedConversation {
    pub file: ConvFile,
    /// The first owner or agent text in the file, if one is near its start.
    pub first: Option<String>,
}
