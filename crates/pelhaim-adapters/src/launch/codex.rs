use std::collections::{HashSet, VecDeque};
use std::io::{Error, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use pelhaim_core::{
    Event, LaunchSpec, OrchEvent, PUSH_BLOCKED_MARK, SessionKey, TrainId, Ts, sanitize_line,
    truncate_chars,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout};

use super::{
    CodexLaunch, Grace, Inner, SIGNAL_SCHEMA, Sig, TrainHandle, parse_signal, send_signal,
};
use crate::conv::{ConvSink, Origin, RawLine, feed, strip_newline};
use crate::observe::{milestones, transcript_tail};
use pelhaim_core::conversation::ConvKind;

const CONTINUE: &str = "Continue the step.";
const SCHEMA_FILE: &str = "signal-schema.json";
const APPROVE_FOR_ME: &str = "--approve-for-me";
const NETWORK_ON: &str = "sandbox_workspace_write.network_access=true";
/// S12 (owner decision 2026-11-24): a plain `exec resume` records `approval_policy = "never"`;
/// these restore what `--approve-for-me` recorded. `approvals_reviewer` is undocumented.
const RESUME_APPROVAL: [&str; 4] = [
    "-c",
    "approval_policy=\"on-request\"",
    "-c",
    "approvals_reviewer=\"auto_review\"",
];
/// S10: the item types that are tool activity. `collab_tool_call` is a sub-agent call; the
/// sub-agent's own items never reach the parent's `--json`.
const TOOL_ITEMS: [&str; 3] = ["command_execution", "file_change", "collab_tool_call"];
const REASON_MAX: usize = 160;

/// S10/S11/S13. Only flags confirmed in the spike appear here; the prompt is the last argv
/// element, one piece of data, never shell text.
pub fn codex_argv(l: &CodexLaunch, spec: &LaunchSpec, prompt: &str, schema: &Path) -> Vec<String> {
    let mut argv: Vec<String> = ["exec", "--json", "-C"].map(String::from).to_vec();
    argv.push(spec.worktree.to_string_lossy().into_owned());
    argv.extend(l.permission_args.iter().cloned());
    if let Some(model) = &spec.step.model {
        argv.extend(["-m".into(), model.clone()]);
    }
    argv.extend([
        "--output-schema".into(),
        schema.to_string_lossy().into_owned(),
        prompt.to_string(),
    ]);
    argv
}

/// S12: `exec resume` has no `-C`, `-s` or `--approve-for-me`; its cwd is the process's,
/// the sandbox carries over, and the approval posture is restored through `-c` keys
/// derived from `l.permission_args`.
pub fn codex_resume_argv(
    l: &CodexLaunch,
    thread_id: &str,
    text: &str,
    schema: &Path,
) -> Vec<String> {
    let mut argv: Vec<String> = ["exec", "resume", "--json"].map(String::from).to_vec();
    if l.permission_args.iter().any(|a| a == APPROVE_FOR_ME) {
        argv.extend(RESUME_APPROVAL.map(String::from));
    }
    if l.permission_args
        .windows(2)
        .any(|w| w[0] == "-c" && w[1] == NETWORK_ON)
    {
        argv.extend(["-c".into(), NETWORK_ON.into()]);
    }
    argv.extend([
        "--output-schema".into(),
        schema.to_string_lossy().into_owned(),
        thread_id.to_string(),
        text.to_string(),
    ]);
    argv
}

fn invalid<T>(what: &str) -> std::io::Result<T> {
    Err(Error::new(ErrorKind::InvalidInput, what.to_string()))
}

/// Refuses flags that lift Codex's sandbox or approvals, whatever the config says (§5.2:
/// never `--dangerously-bypass-approvals-and-sandbox` or `danger-full-access`), and S13's
/// `--approve-for-me` with `-s`, which Codex rejects anyway.
fn check_flags(flags: &[String]) -> std::io::Result<()> {
    if flags.iter().any(|a| {
        let a = a.to_ascii_lowercase();
        a.contains("dangerously") || a.contains("danger-full-access")
    }) {
        return invalid("refusing to launch Codex with its sandbox or approvals bypassed");
    }
    let sandbox = flags
        .iter()
        .any(|a| a == "-s" || a == "--sandbox" || a.starts_with("--sandbox="));
    if sandbox && flags.iter().any(|a| a == APPROVE_FOR_ME) {
        return invalid("--approve-for-me cannot be combined with -s (S13)");
    }
    Ok(())
}

/// A positional that starts with `-` would be parsed by Codex as a flag. The text is not
/// rewritten (rulings needed: `--` is not confirmed for `codex exec`), so it is refused.
fn check_text(text: &str) -> std::io::Result<()> {
    if text.starts_with('-') {
        return invalid("a Codex prompt or message may not start with '-'");
    }
    Ok(())
}

fn check_thread(id: &str) -> std::io::Result<()> {
    if id.is_empty()
        || id.starts_with('-')
        || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    {
        return invalid("the Codex thread id must be a uuid");
    }
    Ok(())
}

fn check_exec(argv: &[String], spec: &LaunchSpec, prompt: &str) -> std::io::Result<()> {
    check_flags(&argv[..argv.len() - 1])?;
    check_text(prompt)?;
    if spec
        .step
        .model
        .as_ref()
        .is_some_and(|m| m.is_empty() || m.starts_with('-'))
    {
        return invalid("the step's model name is not a model name");
    }
    Ok(())
}

fn check_resume(
    argv: &[String],
    l: &CodexLaunch,
    thread_id: &str,
    text: &str,
) -> std::io::Result<()> {
    // The resume argv never carries the permission args themselves; checking them keeps a
    // refused policy refused on every path.
    check_flags(&l.permission_args)?;
    check_flags(&argv[..argv.len() - 2])?;
    check_thread(thread_id)?;
    check_text(text)
}

/// The strict-mode schema Codex constrains the final message with (S11), shared by all trains.
fn write_schema(dir: &Path) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(SCHEMA_FILE);
    // Written aside and renamed, so a Codex starting for another train never reads half a file.
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let tmp = dir.join(format!(
        ".{SCHEMA_FILE}.{}.{}.tmp",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&tmp, SIGNAL_SCHEMA)?;
    std::fs::rename(&tmp, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(path)
}

fn str_of<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// Turns `codex exec --json` lines into `OrchEvent`s for one train, across all of its
/// exec and resume processes.
pub struct CodexStreamParser {
    train: TrainId,
    key: Option<SessionKey>,
    skipped: u64,
    /// The turn's latest `agent_message`: earlier ones are progress commentary (S10).
    turn_text: Option<String>,
    open: HashSet<String>,
}

impl CodexStreamParser {
    pub fn new(train: TrainId) -> Self {
        Self {
            train,
            key: None,
            skipped: 0,
            turn_text: None,
            open: HashSet::new(),
        }
    }

    pub fn skipped(&self) -> u64 {
        self.skipped
    }

    pub fn feed(&mut self, line: &[u8], now: Ts) -> Vec<OrchEvent> {
        if line.trim_ascii().is_empty() {
            return Vec::new();
        }
        let record = match serde_json::from_slice::<Value>(line) {
            Ok(v @ Value::Object(_)) => v,
            _ => return self.skip(),
        };
        let item = record.get("item").unwrap_or(&Value::Null);
        match (str_of(&record, "type"), str_of(item, "type")) {
            (Some("thread.started"), _) => self.thread(&record),
            (Some("turn.started"), _) => {
                self.turn_text = None;
                Vec::new()
            }
            (Some("item.started"), Some(kind)) if TOOL_ITEMS.contains(&kind) => {
                self.tool(item, kind, now, false)
            }
            (Some("item.completed"), Some(kind)) if TOOL_ITEMS.contains(&kind) => {
                self.tool(item, kind, now, true)
            }
            (Some("item.completed"), Some("agent_message")) => self.message(item, now),
            (Some("turn.completed"), _) => self.turn_completed(),
            (Some("turn.failed"), _) => self.turn_failed(&record, now),
            // Includes `item.completed` of type `error`, a non-fatal warning (S10), and the
            // top-level `error` that precedes `turn.failed`.
            _ => self.skip(),
        }
    }

    fn skip(&mut self) -> Vec<OrchEvent> {
        self.skipped += 1;
        Vec::new()
    }

    /// Events before `thread.started` (always the first line, S10) get a placeholder key;
    /// the engine re-keys every launched stream event to the train's session anyway.
    fn key(&self) -> SessionKey {
        self.key.clone().unwrap_or_else(|| SessionKey::codex(""))
    }

    fn train_event(&self, event: Event) -> OrchEvent {
        OrchEvent::Train {
            train: self.train,
            event,
        }
    }

    fn thread(&mut self, record: &Value) -> Vec<OrchEvent> {
        let Some(id) = str_of(record, "thread_id").filter(|id| check_thread(id).is_ok()) else {
            return self.skip();
        };
        let key = SessionKey::codex(id);
        if self.key.as_ref() == Some(&key) {
            return Vec::new();
        }
        self.key = Some(key.clone());
        vec![OrchEvent::ThreadKnown {
            train: self.train,
            key,
        }]
    }

    fn tool(&mut self, item: &Value, kind: &str, now: Ts, completed: bool) -> Vec<OrchEvent> {
        let Some(id) = str_of(item, "id") else {
            return self.skip();
        };
        let opened = self.train_event(Event::ToolOpened {
            key: self.key(),
            call_id: id.to_string(),
            name: kind.to_string(),
            at: now,
        });
        if !completed {
            self.open.insert(id.to_string());
            return vec![opened];
        }
        let mut out = Vec::new();
        // A completed item with no started line still opened, so the engine can close it.
        if !self.open.remove(id) {
            out.push(opened);
        }
        out.push(self.train_event(Event::ToolClosed {
            key: self.key(),
            call_id: id.to_string(),
            launched_only: false,
            at: now,
        }));
        if str_of(item, "aggregated_output").is_some_and(|o| o.contains(PUSH_BLOCKED_MARK)) {
            out.push(OrchEvent::PushBlocked { train: self.train });
        }
        out
    }

    fn message(&mut self, item: &Value, now: Ts) -> Vec<OrchEvent> {
        let text = str_of(item, "text").unwrap_or_default();
        let key = self.key();
        let out = transcript_tail(&key, text)
            .into_iter()
            .chain(milestones(&key, text, now))
            .map(|e| self.train_event(e))
            .collect();
        self.turn_text = Some(text.to_string());
        out
    }

    fn turn_completed(&mut self) -> Vec<OrchEvent> {
        self.open.clear();
        let final_text = self.turn_text.take();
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

    fn turn_failed(&mut self, record: &Value, now: Ts) -> Vec<OrchEvent> {
        self.open.clear();
        self.turn_text = None;
        let message = record
            .get("error")
            .and_then(|e| str_of(e, "message"))
            .map(sanitize_line)
            .filter(|m| !m.is_empty());
        let reason = match message {
            Some(m) => format!("codex turn failed: {}", truncate_chars(&m, REASON_MAX)),
            None => "codex turn failed".to_string(),
        };
        vec![self.train_event(Event::Failed {
            key: self.key(),
            reason,
            at: now,
        })]
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> Ts {
    Ts::from(SystemTime::now())
}

struct Shared {
    thread: Mutex<Option<String>>,
    takeover: AtomicBool,
    grace: Mutex<Grace>,
}

#[derive(Clone, Copy)]
struct Status {
    running: bool,
    /// The last reaped process's exit code, once there has been one.
    last: Option<Option<i32>>,
}

enum Ctl {
    Send {
        text: String,
        reply: oneshot::Sender<std::io::Result<()>>,
    },
    Interrupt,
    /// No further process may start; queued sends are dropped.
    Close {
        reply: oneshot::Sender<()>,
    },
    Sigint,
    KillGroup,
}

pub(super) struct CodexHandle {
    shared: Arc<Shared>,
    ctl: mpsc::UnboundedSender<Ctl>,
    status: watch::Receiver<Status>,
    fail_next: AtomicBool,
}

fn gone() -> Error {
    Error::new(
        ErrorKind::BrokenPipe,
        "the Codex train's supervisor has ended",
    )
}

impl CodexHandle {
    pub(super) fn session(&self) -> Option<SessionKey> {
        lock(&self.shared.thread).as_deref().map(SessionKey::codex)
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

    /// Runs `exec resume` with `text`, or queues it while an exec or resume is running.
    pub(super) async fn send(&self, text: &str) -> std::io::Result<()> {
        check_text(text)?;
        let (reply, rx) = oneshot::channel();
        self.ctl
            .send(Ctl::Send {
                text: text.to_string(),
                reply,
            })
            .map_err(|_| gone())?;
        rx.await.map_err(|_| gone())?
    }

    pub(super) async fn interrupt(&self) {
        let _ = self.ctl.send(Ctl::Interrupt);
    }

    pub(super) async fn close(&self) {
        let (reply, rx) = oneshot::channel();
        if self.ctl.send(Ctl::Close { reply }).is_ok() {
            let _ = rx.await;
        }
    }

    async fn wait_idle(&self) -> std::io::Result<Option<i32>> {
        let mut status = self.status.clone();
        let s = status
            .wait_for(|s| !s.running)
            .await
            .map_err(|_| Error::other("the train's supervisor ended without an exit status"))?;
        Ok(s.last.flatten())
    }

    /// Closing first means no queued send can start a process behind the take-over.
    pub(super) async fn shutdown(&self, force: bool) -> std::io::Result<Option<i32>> {
        if self.fail_next.swap(false, Ordering::SeqCst) {
            return Err(Error::other("shutdown failed (test hook)"));
        }
        self.close().await;
        let grace = *lock(&self.shared.grace);
        if !force && let Ok(code) = timeout(grace.close, self.wait_idle()).await {
            return code;
        }
        let _ = self.ctl.send(Ctl::Sigint);
        if let Ok(code) = timeout(grace.sigint, self.wait_idle()).await {
            return code;
        }
        let _ = self.ctl.send(Ctl::KillGroup);
        self.wait_idle().await
    }
}

/// F33: with `spec.resume` set, the first process is `exec resume` of that thread with the
/// feedback (or "Continue the step.") instead of a fresh `exec`. Every process runs in the
/// worktree, in its own process group, with a null stdin (S15).
pub async fn spawn_codex(
    l: &CodexLaunch,
    spec: &LaunchSpec,
    prompt: &str,
    tx: mpsc::Sender<OrchEvent>,
    sink: Option<ConvSink>,
) -> std::io::Result<TrainHandle> {
    let schema = l.schema_dir.join(SCHEMA_FILE);
    let (argv, thread) = match &spec.resume {
        Some(key) => {
            if !key.0.starts_with("codex:") {
                return invalid("a Codex train can only resume a Codex thread");
            }
            let thread = key.session_id();
            let text = spec.feedback.as_deref().unwrap_or(CONTINUE);
            let argv = codex_resume_argv(l, thread, text, &schema);
            check_resume(&argv, l, thread, text)?;
            (argv, Some(thread.to_string()))
        }
        None => {
            let argv = codex_argv(l, spec, prompt, &schema);
            check_exec(&argv, spec, prompt)?;
            (argv, None)
        }
    };
    write_schema(&l.schema_dir)?;
    let (child, stdout) = start(&l.bin, &argv, &spec.worktree, &l.env)?;

    let shared = Arc::new(Shared {
        thread: Mutex::new(thread),
        takeover: AtomicBool::new(false),
        grace: Mutex::new(Grace::default()),
    });
    let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
    let (status_tx, status_rx) = watch::channel(Status {
        running: true,
        last: None,
    });
    tokio::spawn(supervise(Supervisor {
        train: spec.train,
        project: spec.project.clone(),
        sink,
        launch: CodexLaunch {
            bin: l.bin.clone(),
            schema_dir: l.schema_dir.clone(),
            permission_args: l.permission_args.clone(),
            env: l.env.clone(),
        },
        schema,
        worktree: spec.worktree.clone(),
        child,
        stdout,
        tx,
        shared: shared.clone(),
        ctl: ctl_rx,
        status: status_tx,
    }));
    Ok(TrainHandle {
        inner: Inner::Codex(CodexHandle {
            shared,
            ctl: ctl_tx,
            status: status_rx,
            fail_next: AtomicBool::new(false),
        }),
    })
}

fn start(
    bin: &Path,
    argv: &[String],
    worktree: &Path,
    env: &super::TrainEnv,
) -> std::io::Result<(Child, ChildStdout)> {
    let mut cmd = Command::new(bin);
    super::apply_env(&mut cmd, env);
    cmd.args(argv)
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::other("the child has no stdout pipe"))?;
    Ok((child, stdout))
}

struct Supervisor {
    train: TrainId,
    project: String,
    sink: Option<ConvSink>,
    launch: CodexLaunch,
    schema: PathBuf,
    worktree: PathBuf,
    child: Child,
    stdout: ChildStdout,
    tx: mpsc::Sender<OrchEvent>,
    shared: Arc<Shared>,
    ctl: mpsc::UnboundedReceiver<Ctl>,
    status: watch::Sender<Status>,
}

/// Holds the running leader's pid while it is unreaped; dropping it (the task is torn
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

async fn read_line(
    reader: &mut Option<BufReader<ChildStdout>>,
    buf: &mut Vec<u8>,
) -> std::io::Result<usize> {
    match reader {
        Some(r) => r.read_until(b'\n', buf).await,
        None => std::future::pending().await,
    }
}

async fn wait_child(child: &mut Option<Child>) -> std::io::Result<ExitStatus> {
    match child {
        Some(c) => c.wait().await,
        None => std::future::pending().await,
    }
}

/// One process of the train at a time. `reaped` is set when the leader has been waited,
/// and the process is finished once its stdout is also closed or the drain grace ran out.
struct Proc {
    child: Option<Child>,
    reader: Option<BufReader<ChildStdout>>,
    reaped: Option<Option<i32>>,
    drain_until: Option<Instant>,
}

impl Proc {
    fn new(child: Child, stdout: ChildStdout) -> Self {
        Self {
            child: Some(child),
            reader: Some(BufReader::new(stdout)),
            reaped: None,
            drain_until: None,
        }
    }

    fn in_flight(&self) -> bool {
        self.child.is_some() || self.reader.is_some() || self.reaped.is_some()
    }
}

/// Owns the train's processes: reads their stdout, queues sends, signals a process only
/// while it is unreaped, and reports each exit exactly once.
async fn supervise(s: Supervisor) {
    let Supervisor {
        train,
        project,
        mut sink,
        launch,
        schema,
        worktree,
        child,
        stdout,
        tx,
        shared,
        mut ctl,
        status,
    } = s;
    let mut parser = CodexStreamParser::new(train);
    let pid = child.id();
    let mut proc = Proc::new(child, stdout);
    // Declared after `proc`, so it drops first, while the leader still holds the group id.
    let mut group = GroupGuard(pid);
    let mut buf = Vec::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut ctl_open = true;
    let mut closed = false;
    // Set by `interrupt`: the process's exit is reported as Stopped.
    let mut interrupting = false;
    // Set at shutdown's SIGINT rung, or by `interrupt`: the aborted turn's end, signal or
    // failure is not reported.
    let mut aborting = false;

    loop {
        if proc.reaped.is_some() && proc.reader.is_none() {
            let code = proc.reaped.take().flatten();
            proc.drain_until = None;
            let event = if shared.takeover.load(Ordering::SeqCst) {
                None
            } else if interrupting {
                Some(OrchEvent::Stopped {
                    train,
                    session_alive: lock(&shared.thread).is_some(),
                })
            } else {
                Some(OrchEvent::Exited { train, code })
            };
            interrupting = false;
            aborting = false;
            if let Some(e) = event {
                let _ = tx.send(e).await;
            }
            if !closed && let Some(text) = queue.pop_front() {
                match resume(&launch, &shared, &schema, &worktree, &text) {
                    Ok((child, stdout)) => {
                        group.0 = child.id();
                        proc = Proc::new(child, stdout);
                        status.send_replace(Status {
                            running: true,
                            last: Some(code),
                        });
                    }
                    Err(e) => {
                        queue.clear();
                        let _ = tx
                            .send(OrchEvent::JobFailed {
                                what: format!("resume codex train {}", train.0),
                                train: Some(train),
                                reason: e.to_string(),
                            })
                            .await;
                    }
                }
            }
        }
        if !ctl_open && !proc.in_flight() {
            break;
        }
        tokio::select! {
            // `read_until` keeps a partial line in `buf` when another branch wins.
            n = read_line(&mut proc.reader, &mut buf), if proc.reader.is_some() => {
                if !matches!(n, Ok(n) if n > 0) {
                    proc.reader = None;
                    continue;
                }
                let events = parser.feed(&buf, now());
                if sink.is_some() {
                    // `thread.started` itself names the key. Lines before it go keyless: the
                    // writer holds them under the train until a keyed line arrives.
                    let known = events.iter().find_map(|e| match e {
                        OrchEvent::ThreadKnown { key, .. } => Some(key.clone()),
                        _ => None,
                    });
                    let key = known.or_else(|| lock(&shared.thread).as_deref().map(SessionKey::codex));
                    let raw = RawLine {
                        origin: Origin::Launch {
                            kind: ConvKind::Launched,
                            train: Some(train),
                            project: Some(project.clone()),
                        },
                        key,
                        line: strip_newline(&buf),
                    };
                    feed(&mut sink, raw).await;
                }
                buf.clear();
                for e in events {
                    if let OrchEvent::ThreadKnown { key, .. } = &e {
                        *lock(&shared.thread) = Some(key.session_id().to_string());
                    }
                    let aborted = matches!(
                        e,
                        OrchEvent::TurnEnded { .. }
                            | OrchEvent::Signal { .. }
                            | OrchEvent::Train { event: Event::Failed { .. }, .. }
                    );
                    if !(aborting && aborted) {
                        let _ = tx.send(e).await;
                    }
                }
            }
            s = wait_child(&mut proc.child), if proc.child.is_some() => {
                proc.child = None;
                group.0 = None;
                let code = s.ok().and_then(|s| s.code());
                proc.reaped = Some(code);
                status.send_replace(Status { running: false, last: Some(code) });
                proc.drain_until = Some(Instant::now() + lock(&shared.grace).drain);
            }
            c = ctl.recv(), if ctl_open => match c {
                None => {
                    ctl_open = false;
                    closed = true;
                    queue.clear();
                    group.signal(Sig::Kill, true);
                }
                Some(Ctl::Send { text, reply }) => {
                    let result = if closed {
                        Err(Error::new(ErrorKind::BrokenPipe, "the Codex train is closed"))
                    } else if proc.in_flight() {
                        queue.push_back(text);
                        Ok(())
                    } else {
                        resume(&launch, &shared, &schema, &worktree, &text).map(|(child, stdout)| {
                            group.0 = child.id();
                            proc = Proc::new(child, stdout);
                            status.send_modify(|s| s.running = true);
                        })
                    };
                    let _ = reply.send(result);
                }
                Some(Ctl::Interrupt) => {
                    if !proc.in_flight() {
                        let _ = tx.send(OrchEvent::Stopped { train, session_alive: true }).await;
                    } else if !interrupting {
                        interrupting = true;
                        aborting = true;
                        queue.clear();
                        group.signal(Sig::Int, false);
                    }
                }
                Some(Ctl::Close { reply }) => {
                    closed = true;
                    queue.clear();
                    let _ = reply.send(());
                }
                Some(Ctl::Sigint) => {
                    aborting = true;
                    group.signal(Sig::Int, false);
                }
                Some(Ctl::KillGroup) => group.signal(Sig::Kill, true),
            },
            () = sleep_until(proc.drain_until.unwrap_or_else(Instant::now)), if proc.drain_until.is_some() => {
                proc.reader = None;
            }
        }
    }
}

fn resume(
    launch: &CodexLaunch,
    shared: &Shared,
    schema: &Path,
    worktree: &Path,
    text: &str,
) -> std::io::Result<(Child, ChildStdout)> {
    let Some(thread) = lock(&shared.thread).clone() else {
        return invalid("no Codex thread to resume yet");
    };
    let argv = codex_resume_argv(launch, &thread, text, schema);
    check_resume(&argv, launch, &thread, text)?;
    start(&launch.bin, &argv, worktree, &launch.env)
}
