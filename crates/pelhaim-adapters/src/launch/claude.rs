use std::collections::HashMap;
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use pelhaim_core::{
    Event, LaunchSpec, OrchEvent, PUSH_BLOCKED_MARK, SessionKey, Signal, TrainId, Ts,
    format_train_number, sanitize_line,
};
use serde_json::{Map, Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until, timeout};

use crate::conv::{ConvSink, Origin, RawLine, feed, strip_newline};
use pelhaim_core::conversation::ConvKind;

use super::{ClaudeLaunch, Grace, Inner, Sig, TrainHandle, parse_signal, send_signal};
use crate::observe::{checklist, milestones, transcript_tail};

const STEP_COMPLETE: &str = "mcp__pelhaim__step_complete";
const PARK_DECISION: &str = "mcp__pelhaim__park_decision";
const REQUEST_PUSH: &str = "mcp__pelhaim__request_push";
/// Review finding F (2026-12-21): the owner sees the whole command before allowing it. Past
/// this the alert says how much is hidden, so a cut is never silent.
pub const SUMMARY_MAX: usize = 20_000;
const DENY_MESSAGE: &str = "The owner denied this in pelhaim.";

/// S1/S5/S9 and the 2026-11-25 rulings. Only flags confirmed in the spike appear here; the
/// prompt is never an argument, it is the first stdin message.
pub fn claude_argv(
    l: &ClaudeLaunch,
    spec: &LaunchSpec,
    session_id: &str,
    mcp_config: &Path,
) -> Vec<String> {
    let mut argv: Vec<String> = [
        "-p",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--verbose",
    ]
    .map(String::from)
    .to_vec();
    match &spec.resume {
        Some(key) => argv.extend(["--resume".into(), key.session_id().to_string()]),
        None => argv.extend(["--session-id".into(), session_id.to_string()]),
    }
    argv.extend([
        "-n".into(),
        format!(
            "pelhaim {} {}",
            format_train_number(spec.train_number),
            spec.step.id
        ),
        "--mcp-config".into(),
        mcp_config.to_string_lossy().into_owned(),
        "--strict-mcp-config".into(),
        "--allowedTools".into(),
        STEP_COMPLETE.into(),
        REQUEST_PUSH.into(),
    ]);
    if spec.park_allowed {
        argv.push(PARK_DECISION.into());
    }
    argv.extend(l.permission_args.iter().cloned());
    if let Some(model) = &spec.step.model {
        argv.extend(["--model".into(), model.clone()]);
    }
    if let Some(budget) = l.max_budget_usd {
        argv.extend(["--max-budget-usd".into(), budget.to_string()]);
    }
    argv
}

/// Refuses an argv that could lift Claude's permission checks or smuggle a flag in through
/// a value, whatever the config or plan says (§5.2: never `--dangerously-skip-permissions`
/// or `bypassPermissions`).
fn check_argv(
    argv: &[String],
    l: &ClaudeLaunch,
    spec: &LaunchSpec,
    session_id: &str,
) -> std::io::Result<()> {
    let invalid = |what: &str| Err(Error::new(ErrorKind::InvalidInput, what.to_string()));
    if argv.iter().any(|a| {
        let a = a.to_ascii_lowercase();
        a.contains("dangerously") || a.contains("bypasspermissions")
    }) {
        return invalid("refusing to launch Claude with its permission checks bypassed");
    }
    let sid = spec
        .resume
        .as_ref()
        .map_or(session_id, |key| key.session_id());
    if sid.is_empty()
        || !sid.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
        || sid.starts_with('-')
    {
        return invalid("the Claude session id must be a uuid");
    }
    if spec
        .step
        .model
        .as_ref()
        .is_some_and(|m| m.is_empty() || m.starts_with('-'))
    {
        return invalid("the step's model name is not a model name");
    }
    if l.max_budget_usd.is_some_and(|b| !b.is_finite() || b <= 0.0) {
        return invalid("max_budget_usd must be a positive number");
    }
    Ok(())
}

fn valid_station(station: &str) -> bool {
    !station.is_empty()
        && station
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn mcp_config_path(dir: &Path, station: &str) -> std::io::Result<PathBuf> {
    if !valid_station(station) {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            "a station id is a-z, 0-9 and - only",
        ));
    }
    Ok(dir.join(format!("mcp-{station}.json")))
}

/// S5: the stdio MCP server is pelhaim itself (`<exe> mcp-step --station <id> [--park]`).
/// The station becomes a file name, so it must be a plan step id.
pub fn write_mcp_config(
    dir: &Path,
    exe: &Path,
    station: &str,
    park: bool,
) -> std::io::Result<PathBuf> {
    let path = mcp_config_path(dir, station)?;
    let mut args = vec!["mcp-step", "--station", station];
    if park {
        args.push("--park");
    }
    let config = json!({"mcpServers": {"pelhaim": {
        "type": "stdio",
        "command": exe.to_string_lossy(),
        "args": args,
    }}});
    std::fs::create_dir_all(dir)?;
    // Written aside and renamed, so a Claude starting for the same step never reads half a file.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".mcp-{station}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, config.to_string())?;
    std::fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(path)
}

/// What the handle needs to know about a line beyond its events.
pub(super) enum Line {
    Result,
    Ack(String),
    Permission { request_id: String, input: Value },
    Other,
}

/// Turns Claude's `--output-format stream-json` lines into `OrchEvent`s for one train.
pub struct ClaudeStreamParser {
    train: TrainId,
    key: SessionKey,
    station: String,
    skipped: u64,
    /// The latest assistant message's text this turn: the final message if `result` has none.
    turn_text: Option<String>,
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

impl ClaudeStreamParser {
    pub fn new(train: TrainId, key: SessionKey, station: String) -> Self {
        Self {
            train,
            key,
            station,
            skipped: 0,
            turn_text: None,
        }
    }

    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    pub fn feed(&mut self, line: &[u8], now: Ts) -> Vec<OrchEvent> {
        self.classify(line, now).0
    }

    pub(super) fn classify(&mut self, line: &[u8], now: Ts) -> (Vec<OrchEvent>, Line) {
        if line.trim_ascii().is_empty() {
            return (Vec::new(), Line::Other);
        }
        let record = match serde_json::from_slice::<Value>(line) {
            Ok(v @ Value::Object(_)) => v,
            _ => return self.skip(),
        };
        // F14: observe is the only source of subagent trains.
        if record
            .get("parent_tool_use_id")
            .is_some_and(|p| !p.is_null())
        {
            return self.skip();
        }
        match str_of(&record, "type") {
            Some("assistant") => (self.assistant(&record, now), Line::Other),
            Some("user") => (self.user(&record, now), Line::Other),
            Some("result") => (self.result(&record), Line::Result),
            Some("control_response") => {
                let id = record
                    .get("response")
                    .and_then(|r| str_of(r, "request_id"))
                    .unwrap_or_default();
                (Vec::new(), Line::Ack(id.to_string()))
            }
            Some("control_request") => self.control_request(&record),
            _ => self.skip(),
        }
    }

    fn skip(&mut self) -> (Vec<OrchEvent>, Line) {
        self.skipped += 1;
        (Vec::new(), Line::Other)
    }

    fn train_event(&self, event: Event) -> OrchEvent {
        OrchEvent::Train {
            train: self.train,
            event,
        }
    }

    fn assistant(&mut self, record: &Value, now: Ts) -> Vec<OrchEvent> {
        let blocks = record
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut out = Vec::new();
        let mut texts = Vec::new();
        for block in blocks {
            match str_of(block, "type") {
                Some("tool_use") => {
                    let Some(id) = str_of(block, "id") else {
                        continue;
                    };
                    let name = str_of(block, "name").unwrap_or_default();
                    out.push(self.train_event(Event::ToolOpened {
                        key: self.key.clone(),
                        call_id: id.to_string(),
                        name: name.to_string(),
                        at: now,
                    }));
                    if name == "TodoWrite"
                        && let Some(e) = checklist(
                            &self.key,
                            block.get("input").and_then(|i| i.get("todos")),
                            "content",
                            now,
                        )
                    {
                        out.push(self.train_event(e));
                    }
                    let input = block.get("input").and_then(Value::as_object);
                    if let Some(signal) = input.and_then(|i| self.tool_signal(name, i)) {
                        out.push(OrchEvent::Signal {
                            train: self.train,
                            signal,
                        });
                    }
                }
                Some("text") => {
                    let text = str_of(block, "text").unwrap_or_default();
                    texts.push(text);
                    out.extend(
                        transcript_tail(&self.key, text)
                            .into_iter()
                            .chain(milestones(&self.key, text, now))
                            .map(|e| self.train_event(e)),
                    );
                }
                _ => {}
            }
        }
        if !texts.is_empty() {
            self.turn_text = Some(texts.join("\n"));
        }
        out
    }

    /// Mirrors `mcp_step`'s checks, so a signal goes out exactly when the server answered
    /// "Recorded" to this train.
    fn tool_signal(&self, name: &str, input: &Map<String, Value>) -> Option<Signal> {
        let string = |k: &str| input.get(k).and_then(Value::as_str).map(str::to_string);
        let optional = |k: &str| match input.get(k) {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(s)) => Some(Some(s.clone())),
            Some(_) => None,
        };
        match name {
            STEP_COMPLETE => {
                if string("station_id")? != self.station {
                    return None;
                }
                match input.get("artifacts") {
                    None | Some(Value::Null) => {}
                    Some(Value::Array(items)) if items.iter().all(Value::is_string) => {}
                    Some(_) => return None,
                }
                Some(Signal::StepComplete {
                    station: self.station.clone(),
                    summary: string("summary")?,
                    notes: optional("notes_for_owner")?,
                })
            }
            PARK_DECISION => Some(Signal::Park {
                question: string("question")?,
                default: string("default")?,
                why: string("why")?,
            }),
            REQUEST_PUSH => Some(Signal::RequestPush {
                reason: string("reason")?,
            }),
            _ => None,
        }
    }

    fn user(&mut self, record: &Value, now: Ts) -> Vec<OrchEvent> {
        let blocked = record
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|b| str_of(b, "type") == Some("tool_result"))
            .any(|b| result_text(b).contains(PUSH_BLOCKED_MARK));
        let mut out: Vec<OrchEvent> = record
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|b| str_of(b, "type") == Some("tool_result"))
            .filter_map(|b| str_of(b, "tool_use_id"))
            .map(|id| {
                self.train_event(Event::ToolClosed {
                    key: self.key.clone(),
                    call_id: id.to_string(),
                    launched_only: false,
                    at: now,
                })
            })
            .collect();
        if blocked {
            out.push(OrchEvent::PushBlocked { train: self.train });
        }
        out
    }

    fn result(&mut self, record: &Value) -> Vec<OrchEvent> {
        let kept = self.turn_text.take();
        // An aborted turn (S9) has no final message; its earlier text is not one.
        let kept = kept.filter(|_| str_of(record, "subtype") == Some("success"));
        let final_text = str_of(record, "result")
            .filter(|t| !t.is_empty())
            .map(str::to_string)
            .or(kept);
        let mut out = Vec::new();
        // The engine reads a turn's signal before its end (`signalled`), so the order matters.
        if let Some(signal) = final_text.as_deref().and_then(parse_signal) {
            out.push(OrchEvent::Signal {
                train: self.train,
                signal,
            });
        }
        out.push(OrchEvent::TurnEnded {
            train: self.train,
            final_text,
        });
        out
    }

    fn control_request(&mut self, record: &Value) -> (Vec<OrchEvent>, Line) {
        let request = record.get("request").unwrap_or(&Value::Null);
        let (Some(request_id), Some("can_use_tool")) =
            (str_of(record, "request_id"), str_of(request, "subtype"))
        else {
            return self.skip();
        };
        let tool = str_of(request, "tool_name").unwrap_or_default();
        let input = request.get("input").cloned().unwrap_or(Value::Null);
        let event = OrchEvent::PermissionRequested {
            train: self.train,
            request_id: request_id.to_string(),
            tool: sanitize_line(tool),
            input_summary: summarize(&input),
        };
        (
            vec![event],
            Line::Permission {
                request_id: request_id.to_string(),
                input,
            },
        )
    }
}

/// The field that says what the tool will touch, never a whole input (a `Write` carries file
/// contents). Line breaks are kept, each line sanitised, so a multi-line command reads as it
/// will run.
fn summarize(input: &Value) -> String {
    let picked = ["command", "file_path", "path", "url", "pattern", "query"]
        .iter()
        .find_map(|k| str_of(input, k))
        .or_else(|| {
            input
                .get("questions")
                .and_then(|q| q.get(0))
                .and_then(|q| str_of(q, "question"))
        })
        .unwrap_or_default();
    let clean: String = picked
        .lines()
        .map(sanitize_line)
        .collect::<Vec<_>>()
        .join("\n");
    let n = clean.chars().count();
    if n <= SUMMARY_MAX {
        return clean;
    }
    let mut out: String = clean.chars().take(SUMMARY_MAX).collect();
    out.push_str(&format!(
        "\n[{} more characters not shown: answer No if you need to see them]",
        n - SUMMARY_MAX
    ));
    out
}

/// A tool result's text: a string, or the text blocks of a list.
fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| str_of(p, "text"))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> Ts {
    Ts::from(SystemTime::now())
}

/// One interrupt's progress (S9, rulings 2026-11-25, round 3).
enum Stop {
    Idle,
    /// The ack must arrive before the turn's `result` for the session to stay alive.
    Pending {
        id: String,
        acked: bool,
    },
    /// SIGINT sent: every further `result` is swallowed and the exit is reported as Stopped.
    Dead,
}

struct Shared {
    stop: Mutex<Stop>,
    /// A turn is running: from the prompt or a send until its `result`. Changed only while
    /// `stop` is locked, so `interrupt` and the turn's end cannot cross.
    in_turn: AtomicBool,
    takeover: AtomicBool,
    grace: Mutex<Grace>,
    /// Tool inputs of open permission requests, echoed back as `updatedInput` on allow.
    permissions: Mutex<HashMap<String, Value>>,
}

enum Ctl {
    /// An interrupt found no running turn.
    Idle,
    ArmAck {
        id: String,
        at: Instant,
    },
    WriteFailed {
        id: String,
    },
    Sigint,
    KillGroup,
}

pub(super) struct ClaudeHandle {
    key: SessionKey,
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    shared: Arc<Shared>,
    ctl: mpsc::UnboundedSender<Ctl>,
    exit: watch::Receiver<Option<Option<i32>>>,
    fail_next: AtomicBool,
    requests: AtomicU64,
}

impl ClaudeHandle {
    pub(super) fn session(&self) -> SessionKey {
        self.key.clone()
    }

    pub(super) fn set_takeover(&self, on: bool) {
        self.shared.takeover.store(on, Ordering::SeqCst);
    }

    pub(super) fn set_grace(&self, grace: Grace) {
        *lock(&self.shared.grace) = grace;
    }

    pub(super) fn fail_next_shutdown(&self) {
        self.fail_next.store(true, Ordering::SeqCst);
    }

    fn grace(&self) -> Grace {
        *lock(&self.shared.grace)
    }

    fn exited(&self) -> Option<Option<i32>> {
        *self.exit.borrow()
    }

    async fn write(&self, message: &Value) -> std::io::Result<()> {
        let mut guard = self.stdin.lock().await;
        let stdin = guard
            .as_mut()
            .ok_or_else(|| Error::new(ErrorKind::BrokenPipe, "the train's stdin is closed"))?;
        let mut line = message.to_string();
        line.push('\n');
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    }

    pub(super) async fn send(&self, text: &str) -> std::io::Result<()> {
        {
            let _stop = lock(&self.shared.stop);
            self.shared.in_turn.store(true, Ordering::SeqCst);
        }
        self.write(&user_message(text)).await
    }

    pub(super) async fn reply_permission(
        &self,
        request_id: &str,
        allow: bool,
    ) -> std::io::Result<()> {
        let input = lock(&self.shared.permissions)
            .remove(request_id)
            .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "no such permission request"))?;
        let response = if allow {
            json!({"behavior": "allow", "updatedInput": input})
        } else {
            json!({"behavior": "deny", "message": DENY_MESSAGE})
        };
        self.write(&json!({"type": "control_response", "response": {
            "subtype": "success", "request_id": request_id, "response": response,
        }}))
        .await
    }

    pub(super) async fn close(&self) {
        self.stdin.lock().await.take();
    }

    pub(super) async fn interrupt(&self) {
        if self.exited().is_some() {
            return;
        }
        let id = format!(
            "pelhaim-interrupt-{}",
            self.requests.fetch_add(1, Ordering::Relaxed) + 1
        );
        {
            let mut stop = lock(&self.shared.stop);
            if !matches!(*stop, Stop::Idle) {
                return;
            }
            // Owner ruling 2026-12-21: an interrupt that finds no running turn does nothing to
            // the process (before, the unanswered ack killed it). It is reported as Stopped,
            // as Codex does, so the engine sends a waiting redirect as the next message.
            if !self.shared.in_turn.load(Ordering::SeqCst) {
                let _ = self.ctl.send(Ctl::Idle);
                return;
            }
            *stop = Stop::Pending {
                id: id.clone(),
                acked: false,
            };
        }
        let wait = self.grace().interrupt_ack;
        let _ = self.ctl.send(Ctl::ArmAck {
            id: id.clone(),
            at: Instant::now() + wait,
        });
        let request = json!({"type": "control_request", "request_id": id, "request": {"subtype": "interrupt"}});
        // A child that stopped reading stdin would block the write; the ack deadline bounds it.
        if !matches!(timeout(wait, self.write(&request)).await, Ok(Ok(()))) {
            let _ = self.ctl.send(Ctl::WriteFailed { id });
        }
    }

    async fn wait_exit(&self) -> std::io::Result<Option<i32>> {
        let mut exit = self.exit.clone();
        let status = exit
            .wait_for(Option::is_some)
            .await
            .map_err(|_| Error::other("the train's supervisor ended without an exit status"))?;
        Ok(status.flatten())
    }

    pub(super) async fn shutdown(&self, force: bool) -> std::io::Result<Option<i32>> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(Error::other("shutdown failed (test hook)"));
        }
        if let Some(code) = self.exited() {
            return Ok(code);
        }
        let grace = self.grace();
        if !force {
            let closed = async {
                self.close().await;
                self.wait_exit().await
            };
            if let Ok(code) = timeout(grace.close, closed).await {
                return code;
            }
        }
        let _ = self.ctl.send(Ctl::Sigint);
        if let Ok(code) = timeout(grace.sigint, self.wait_exit()).await {
            return code;
        }
        let _ = self.ctl.send(Ctl::KillGroup);
        self.wait_exit().await
    }
}

fn user_message(text: &str) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": text}})
}

/// S1/S2/S5/S9. The prompt is written as the first stdin message, verbatim, before any
/// output is read; the process runs in the worktree in its own process group.
pub async fn spawn_claude(
    l: &ClaudeLaunch,
    spec: &LaunchSpec,
    session_id: &str,
    prompt: &str,
    tx: mpsc::Sender<OrchEvent>,
    sink: Option<ConvSink>,
) -> std::io::Result<TrainHandle> {
    let station = spec.step.id.as_str();
    let mcp = mcp_config_path(&l.mcp_dir, station)?;
    let argv = claude_argv(l, spec, session_id, &mcp);
    check_argv(&argv, l, spec, session_id)?;
    write_mcp_config(&l.mcp_dir, &l.exe, station, spec.park_allowed)?;

    let mut cmd = Command::new(&l.bin);
    super::apply_env(&mut cmd, &l.env);
    cmd.args(&argv)
        .current_dir(&spec.worktree)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(Error::other("the child has no stdio pipes"));
    };
    let mut first = user_message(prompt).to_string();
    first.push('\n');
    stdin.write_all(first.as_bytes()).await?;
    stdin.flush().await?;

    let key = spec
        .resume
        .clone()
        .unwrap_or_else(|| SessionKey::claude(session_id));
    let shared = Arc::new(Shared {
        stop: Mutex::new(Stop::Idle),
        in_turn: AtomicBool::new(true),
        takeover: AtomicBool::new(false),
        grace: Mutex::new(Grace::default()),
        permissions: Mutex::new(HashMap::new()),
    });
    let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
    let (exit_tx, exit_rx) = watch::channel(None);
    let parser = ClaudeStreamParser::new(spec.train, key.clone(), station.to_string());
    tokio::spawn(supervise(Supervisor {
        train: spec.train,
        project: spec.project.clone(),
        sink,
        child,
        stdout,
        parser,
        tx,
        shared: shared.clone(),
        ctl: ctl_rx,
        exit: exit_tx,
    }));
    Ok(TrainHandle {
        inner: Inner::Claude(ClaudeHandle {
            key,
            stdin: tokio::sync::Mutex::new(Some(stdin)),
            shared,
            ctl: ctl_tx,
            exit: exit_rx,
            fail_next: AtomicBool::new(false),
            requests: AtomicU64::new(0),
        }),
    })
}

struct Supervisor {
    train: TrainId,
    project: String,
    sink: Option<ConvSink>,
    child: Child,
    stdout: ChildStdout,
    parser: ClaudeStreamParser,
    tx: mpsc::Sender<OrchEvent>,
    shared: Arc<Shared>,
    ctl: mpsc::UnboundedReceiver<Ctl>,
    exit: watch::Sender<Option<Option<i32>>>,
}

/// Holds the leader's pid while it is unreaped; dropping it (the handle's task is torn
/// down) SIGKILLs the whole group, which `kill_on_drop` alone would not.
struct GroupGuard(Option<u32>);

impl GroupGuard {
    fn signal(&self, sig: Sig, group: bool) {
        if let Some(pid) = self.0 {
            send_signal(pid, sig, group);
        }
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.signal(Sig::Kill, true);
    }
}

fn go_dead(stop: &mut Stop, group: &GroupGuard) {
    *stop = Stop::Dead;
    group.signal(Sig::Int, false);
}

/// Owns the child: reads its stdout, applies the stop rules, signals it only while it is
/// unreaped, and reports its exit exactly once.
async fn supervise(s: Supervisor) {
    let Supervisor {
        train,
        project,
        mut sink,
        mut child,
        stdout,
        mut parser,
        tx,
        shared,
        mut ctl,
        exit,
    } = s;
    // Declared after `child`, so it drops first, while the leader still holds the group id.
    let mut group = GroupGuard(child.id());
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    let mut stdout_open = true;
    let mut ctl_open = true;
    let mut status: Option<Option<i32>> = None;
    let mut ack: Option<(String, Instant)> = None;
    let mut drain_until: Option<Instant> = None;
    // Set at shutdown's SIGINT rung: the aborted turn's `result` is not a turn end.
    let mut shutting_down = false;

    loop {
        if status.is_some() && !stdout_open {
            break;
        }
        tokio::select! {
            // `read_until` keeps a partial line in `buf` when another branch wins.
            n = reader.read_until(b'\n', &mut buf), if stdout_open => {
                if !matches!(n, Ok(n) if n > 0) {
                    stdout_open = false;
                    continue;
                }
                if sink.is_some() {
                    let raw = RawLine {
                        origin: Origin::Launch {
                            kind: ConvKind::Launched,
                            train: Some(train),
                            project: Some(project.clone()),
                        },
                        key: Some(parser.key.clone()),
                        line: strip_newline(&buf),
                    };
                    feed(&mut sink, raw).await;
                }
                let (events, line) = parser.classify(&buf, now());
                buf.clear();
                let events = {
                    let mut stop = lock(&shared.stop);
                    match line {
                        Line::Ack(id) => {
                            if let Stop::Pending { id: pending, acked } = &mut *stop
                                && *pending == id
                            {
                                *acked = true;
                            }
                            events
                        }
                        Line::Permission { request_id, input } => {
                            lock(&shared.permissions).insert(request_id, input);
                            events
                        }
                        Line::Result => match &*stop {
                            Stop::Idle if shutting_down => {
                                shared.in_turn.store(false, Ordering::SeqCst);
                                Vec::new()
                            }
                            Stop::Idle => {
                                shared.in_turn.store(false, Ordering::SeqCst);
                                events
                            }
                            Stop::Pending { acked: true, .. } => {
                                shared.in_turn.store(false, Ordering::SeqCst);
                                *stop = Stop::Idle;
                                ack = None;
                                vec![OrchEvent::Stopped { train, session_alive: true }]
                            }
                            Stop::Pending { acked: false, .. } => {
                                ack = None;
                                go_dead(&mut stop, &group);
                                Vec::new()
                            }
                            Stop::Dead => Vec::new(),
                        },
                        Line::Other => events,
                    }
                };
                for e in events {
                    let _ = tx.send(e).await;
                }
            }
            s = child.wait(), if status.is_none() => {
                group.0 = None;
                let code = s.ok().and_then(|s| s.code());
                status = Some(code);
                exit.send_replace(Some(code));
                drain_until = Some(Instant::now() + lock(&shared.grace).drain);
            }
            c = ctl.recv(), if ctl_open => match c {
                None => {
                    ctl_open = false;
                    group.signal(Sig::Kill, true);
                }
                Some(Ctl::Sigint) => {
                    shutting_down = true;
                    group.signal(Sig::Int, false);
                }
                Some(Ctl::KillGroup) => group.signal(Sig::Kill, true),
                Some(Ctl::Idle) => {
                    let _ = tx.send(OrchEvent::Stopped { train, session_alive: true }).await;
                }
                Some(Ctl::ArmAck { id, at }) => {
                    if matches!(&*lock(&shared.stop), Stop::Pending { id: p, .. } if *p == id) {
                        ack = Some((id, at));
                    }
                }
                Some(Ctl::WriteFailed { id }) => {
                    let mut stop = lock(&shared.stop);
                    if matches!(&*stop, Stop::Pending { id: p, .. } if *p == id) {
                        ack = None;
                        go_dead(&mut stop, &group);
                    }
                }
            },
            () = sleep_until(ack.as_ref().map_or_else(Instant::now, |a| a.1)), if ack.is_some() => {
                ack = None;
                let mut stop = lock(&shared.stop);
                // Also an ack with no `result` behind it (ruling 2026-11-25).
                if matches!(*stop, Stop::Pending { .. }) {
                    go_dead(&mut stop, &group);
                }
            }
            () = sleep_until(drain_until.unwrap_or_else(Instant::now)), if drain_until.is_some() => break,
        }
    }

    lock(&shared.permissions).clear();
    let stopped = !matches!(*lock(&shared.stop), Stop::Idle);
    let event = if shared.takeover.load(Ordering::SeqCst) {
        None
    } else if stopped {
        Some(OrchEvent::Stopped {
            train,
            session_alive: false,
        })
    } else {
        Some(OrchEvent::Exited {
            train,
            code: status.flatten(),
        })
    };
    if let Some(e) = event {
        let _ = tx.send(e).await;
    }
}
