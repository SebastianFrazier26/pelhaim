use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use pelhaim_adapters::launch::{
    CodexLaunch, CodexStreamParser, Grace, SIGNAL_SCHEMA, TrainHandle, codex_argv,
    codex_resume_argv, spawn_codex,
};
use pelhaim_core::{
    Event, LaunchSpec, OrchEvent, PlanStep, SessionKey, Signal, StationId, Tool, TrainId, Ts,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

const THREAD: &str = "00000000-0000-4000-8000-000000000001";
const PROMPT: &str = "pelhaim-project: proj\npelhaim-milestone: Migrate the schema ~2h\n\nYou are train 042 working on one step.\nKeep \"quotes\", tabs\tand $HOME as data; never ask for danger-full-access.";
const SCRIPT: &str = "migrate-the-schema";
const NETWORK_ON: &str = "sandbox_workspace_write.network_access=true";
const APPROVAL_POLICY: &str = "approval_policy=\"on-request\"";
const APPROVALS_REVIEWER: &str = "approvals_reviewer=\"auto_review\"";
/// A guard against a hung test, never a synchronisation point.
const LIMIT: Duration = Duration::from_secs(20);

fn fixture_lines(name: &str) -> Vec<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/launch/codex")
        .join(name);
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect()
}

fn emits(name: &str) -> Vec<Value> {
    fixture_lines(name)
        .into_iter()
        .map(|l| json!({"emit": serde_json::from_str::<Value>(&l).unwrap()}))
        .collect()
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// `policy::codex_permission_args` for the default auto policy (S13).
fn auto_args() -> Vec<String> {
    s(&["--approve-for-me"])
}

fn auto_network_args() -> Vec<String> {
    s(&["--approve-for-me", "-c", NETWORK_ON])
}

/// `policy::codex_permission_args` when the worktree classes ask.
fn sandbox_network_args() -> Vec<String> {
    s(&["-s", "workspace-write", "-c", NETWORK_ON])
}

fn step(id: &str, title: &str) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: title.into(),
        detail: String::new(),
        depends_on: Vec::new(),
        tool: Tool::Codex,
        model: None,
        estimate_hours: Some(2.0),
        design: false,
        security: false,
        signoff: Vec::new(),
        acceptance: Vec::new(),
        keyword_override: false,
        skip: false,
    }
}

fn spec(worktree: &Path) -> LaunchSpec {
    LaunchSpec {
        train: TrainId(9),
        station: StationId(4),
        tool: Tool::Codex,
        project: "proj".into(),
        step: step("s1", "Migrate the schema"),
        goal: "Ship it".into(),
        base_branch: "main".into(),
        worktree: worktree.to_path_buf(),
        train_number: 42,
        resume: None,
        park_allowed: false,
        feedback: None,
    }
}

fn now() -> Ts {
    Ts::from(SystemTime::now())
}

/// A fake `codex` in a tempdir, a separate worktree tempdir, and a schema dir.
struct Rig {
    _tmp: TempDir,
    bin_dir: PathBuf,
    worktree: PathBuf,
    schema_dir: PathBuf,
    permission_args: Vec<String>,
}

impl Rig {
    fn new() -> Self {
        Self::with_args(auto_args())
    }

    fn with_args(permission_args: Vec<String>) -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = pelhaim_fakes::install(&tmp.path().join("fake"), &["codex"]);
        let worktree = tmp.path().join("worktree");
        fs::create_dir_all(&worktree).unwrap();
        let worktree = worktree.canonicalize().unwrap();
        let schema_dir = tmp.path().join("schema");
        Self {
            _tmp: tmp,
            bin_dir,
            worktree,
            schema_dir,
            permission_args,
        }
    }

    fn launch(&self) -> CodexLaunch {
        CodexLaunch {
            bin: self.bin_dir.join("codex"),
            schema_dir: self.schema_dir.clone(),
            permission_args: self.permission_args.clone(),
            env: Vec::new(),
        }
    }

    fn script(&self, name: &str, steps: Vec<Value>) {
        fs::write(
            self.bin_dir.join("scripts").join(format!("{name}.json")),
            serde_json::to_vec(&steps).unwrap(),
        )
        .unwrap();
    }

    fn argv_log(&self) -> Vec<Value> {
        fs::read_to_string(self.bin_dir.join("argv-codex.log"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn argv(&self, n: usize) -> Vec<String> {
        serde_json::from_value(self.argv_log()[n]["argv"].clone()).unwrap()
    }

    fn cwd(&self, n: usize) -> PathBuf {
        Path::new(self.argv_log()[n]["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap()
    }

    fn pid(&self, n: usize) -> u32 {
        self.argv_log()[n]["pid"].as_u64().unwrap() as u32
    }

    fn fake_events(&self) -> Vec<String> {
        fs::read_to_string(self.bin_dir.join("events-codex.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn schema(&self) -> PathBuf {
        self.schema_dir.join("signal-schema.json")
    }

    async fn spawn_spec(&self, spec: &LaunchSpec) -> (TrainHandle, mpsc::Receiver<OrchEvent>) {
        let (tx, rx) = mpsc::channel(256);
        let handle = spawn_codex(&self.launch(), spec, PROMPT, tx, None)
            .await
            .unwrap();
        (handle, rx)
    }

    async fn spawn(&self) -> (TrainHandle, mpsc::Receiver<OrchEvent>) {
        self.spawn_spec(&spec(&self.worktree)).await
    }

    fn resume_spec(&self, feedback: Option<&str>) -> LaunchSpec {
        LaunchSpec {
            resume: Some(SessionKey::codex(THREAD)),
            feedback: feedback.map(str::to_string),
            ..spec(&self.worktree)
        }
    }
}

fn thread_started() -> Value {
    json!({"type":"thread.started","thread_id":THREAD})
}

fn agent_message(id: &str, text: &str) -> Value {
    json!({"type":"item.completed","item":{"id":id,"type":"agent_message","text":text}})
}

fn command_started(id: &str) -> Value {
    json!({"type":"item.started","item":{"id":id,"type":"command_execution",
        "command":"/bin/zsh -lc 'sleep 20'","aggregated_output":"","exit_code":null,"status":"in_progress"}})
}

fn alive(pid: u32) -> bool {
    std::process::Command::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

async fn next(rx: &mut mpsc::Receiver<OrchEvent>) -> OrchEvent {
    tokio::time::timeout(LIMIT, rx.recv())
        .await
        .expect("no event in time")
        .expect("channel closed")
}

/// Receives until `pred` matches, returning everything seen including the match.
async fn until(
    rx: &mut mpsc::Receiver<OrchEvent>,
    pred: impl Fn(&OrchEvent) -> bool,
) -> Vec<OrchEvent> {
    let mut seen = Vec::new();
    loop {
        let e = next(rx).await;
        let done = pred(&e);
        seen.push(e);
        if done {
            return seen;
        }
    }
}

/// Everything until the supervisor drops its sender, which it does once the handle is gone
/// and the last process has been reaped and reported.
async fn drain(rx: &mut mpsc::Receiver<OrchEvent>) -> Vec<OrchEvent> {
    let mut seen = Vec::new();
    while let Some(e) = tokio::time::timeout(LIMIT, rx.recv())
        .await
        .expect("channel not closed in time")
    {
        seen.push(e);
    }
    seen
}

fn is_exited(e: &OrchEvent) -> bool {
    matches!(e, OrchEvent::Exited { .. })
}

fn is_stopped(e: &OrchEvent) -> bool {
    matches!(e, OrchEvent::Stopped { .. })
}

fn is_turn_ended(e: &OrchEvent) -> bool {
    matches!(e, OrchEvent::TurnEnded { .. })
}

fn is_failed(e: &OrchEvent) -> bool {
    matches!(
        e,
        OrchEvent::Train {
            event: Event::Failed { .. },
            ..
        }
    )
}

fn is_text(e: &OrchEvent, want: &str) -> bool {
    matches!(e, OrchEvent::Train { event: Event::TranscriptTail { line, .. }, .. } if line == want)
}

fn is_tool_opened(e: &OrchEvent) -> bool {
    matches!(
        e,
        OrchEvent::Train {
            event: Event::ToolOpened { .. },
            ..
        }
    )
}

fn count(events: &[OrchEvent], pred: impl Fn(&OrchEvent) -> bool) -> usize {
    events.iter().filter(|e| pred(e)).count()
}

fn has_pair(argv: &[String], flag: &str, value: &str) -> bool {
    argv.windows(2).any(|w| w[0] == flag && w[1] == value)
}

fn parse(lines: &[String]) -> Vec<OrchEvent> {
    let mut p = CodexStreamParser::new(TrainId(9));
    lines
        .iter()
        .flat_map(|l| p.feed(l.as_bytes(), now()))
        .collect()
}

/// Tool events as (opened?, call id, name), in order.
fn tools(events: &[OrchEvent]) -> Vec<(bool, String, String)> {
    events
        .iter()
        .filter_map(|e| match e {
            OrchEvent::Train {
                event: Event::ToolOpened { call_id, name, .. },
                ..
            } => Some((true, call_id.clone(), name.clone())),
            OrchEvent::Train {
                event: Event::ToolClosed { call_id, .. },
                ..
            } => Some((false, call_id.clone(), String::new())),
            _ => None,
        })
        .collect()
}

#[test]
fn codex_argv_exact() {
    let rig = Rig::new();
    let mut sp = spec(Path::new("/w"));
    let schema = Path::new("/s/signal-schema.json");
    assert_eq!(
        codex_argv(&rig.launch(), &sp, PROMPT, schema),
        s(&[
            "exec",
            "--json",
            "-C",
            "/w",
            "--approve-for-me",
            "--output-schema",
            "/s/signal-schema.json",
            PROMPT,
        ])
    );

    sp.step.model = Some("gpt-5.5-codex".into());
    let mut l = rig.launch();
    l.permission_args = sandbox_network_args();
    assert_eq!(
        codex_argv(&l, &sp, PROMPT, schema),
        s(&[
            "exec",
            "--json",
            "-C",
            "/w",
            "-s",
            "workspace-write",
            "-c",
            NETWORK_ON,
            "-m",
            "gpt-5.5-codex",
            "--output-schema",
            "/s/signal-schema.json",
            PROMPT,
        ])
    );
}

#[test]
fn codex_resume_argv_has_no_cd_flag() {
    let rig = Rig::with_args(sandbox_network_args());
    let schema = Path::new("/s/signal-schema.json");
    let argv = codex_resume_argv(&rig.launch(), THREAD, "Fix the lint", schema);
    assert_eq!(
        argv,
        s(&[
            "exec",
            "resume",
            "--json",
            "-c",
            NETWORK_ON,
            "--output-schema",
            "/s/signal-schema.json",
            THREAD,
            "Fix the lint",
        ])
    );
    for flag in ["-C", "--cd", "-s", "--sandbox", "--approve-for-me"] {
        assert!(!argv.iter().any(|a| a == flag), "{flag} in {argv:?}");
    }
}

#[test]
fn codex_resume_argv_restores_approval_posture() {
    let schema = Path::new("/s/signal-schema.json");
    let cases = [
        (
            auto_args(),
            s(&[
                "exec",
                "resume",
                "--json",
                "-c",
                APPROVAL_POLICY,
                "-c",
                APPROVALS_REVIEWER,
                "--output-schema",
                "/s/signal-schema.json",
                THREAD,
                "Go on",
            ]),
        ),
        (
            auto_network_args(),
            s(&[
                "exec",
                "resume",
                "--json",
                "-c",
                APPROVAL_POLICY,
                "-c",
                APPROVALS_REVIEWER,
                "-c",
                NETWORK_ON,
                "--output-schema",
                "/s/signal-schema.json",
                THREAD,
                "Go on",
            ]),
        ),
        (
            s(&["-s", "workspace-write"]),
            s(&[
                "exec",
                "resume",
                "--json",
                "--output-schema",
                "/s/signal-schema.json",
                THREAD,
                "Go on",
            ]),
        ),
    ];
    for (args, want) in cases {
        let rig = Rig::with_args(args.clone());
        let argv = codex_resume_argv(&rig.launch(), THREAD, "Go on", schema);
        assert_eq!(argv, want, "{args:?}");
        for flag in ["-C", "--cd", "-s", "--sandbox", "--approve-for-me"] {
            assert!(!argv.iter().any(|a| a == flag), "{flag} in {argv:?}");
        }
    }
}

#[tokio::test]
async fn fake_codex_resume_receives_approval_keys() {
    let rig = Rig::with_args(auto_network_args());
    rig.script("resume-fix-the-lint", emits("resume.jsonl"));
    let (_handle, mut rx) = rig.spawn_spec(&rig.resume_spec(Some("Fix the lint"))).await;
    until(&mut rx, is_exited).await;

    let argv = rig.argv(0);
    assert_eq!(argv[..2], s(&["exec", "resume"]));
    assert!(has_pair(&argv, "-c", APPROVAL_POLICY), "{argv:?}");
    assert!(has_pair(&argv, "-c", APPROVALS_REVIEWER), "{argv:?}");
    assert!(has_pair(&argv, "-c", NETWORK_ON), "{argv:?}");
    assert!(!argv.iter().any(|a| a == "--approve-for-me" || a == "-s"));
}

#[test]
fn parser_basic_and_output_schema_fixtures() {
    let key = SessionKey::codex(THREAD);
    let basic = parse(&fixture_lines("basic.jsonl"));
    assert_eq!(
        basic[0],
        OrchEvent::ThreadKnown {
            train: TrainId(9),
            key: key.clone()
        }
    );
    assert_eq!(
        count(&basic, |e| matches!(e, OrchEvent::ThreadKnown { .. })),
        1
    );
    let t = |o: bool, id: &str, name: &str| (o, id.to_string(), name.to_string());
    assert_eq!(
        tools(&basic),
        [
            t(true, "item_2", "command_execution"),
            t(false, "item_2", ""),
            t(true, "item_3", "file_change"),
            t(false, "item_3", ""),
            t(true, "item_4", "command_execution"),
            t(false, "item_4", ""),
        ]
    );
    assert_eq!(
        basic.last(),
        Some(&OrchEvent::TurnEnded {
            train: TrainId(9),
            final_text: Some("<text>".into())
        })
    );
    // The `error` item is a non-fatal warning (S10).
    assert_eq!(count(&basic, is_failed), 0);
    assert_eq!(count(&basic, |e| matches!(e, OrchEvent::Signal { .. })), 0);
    for e in &basic {
        if let OrchEvent::Train { event, .. } = e {
            assert_eq!(event.session(), Some(&key), "{e:?}");
        }
    }

    let schema = parse(&fixture_lines("output_schema.jsonl"));
    let n = schema.len();
    let final_json = "{\"pelhaim\":\"step_complete\",\"station\":\"s1\",\"summary\":\"cargo test -q passed: 2 tests, 0 failures.\"}";
    assert_eq!(
        schema[n - 2..],
        [
            OrchEvent::Signal {
                train: TrainId(9),
                signal: Signal::StepComplete {
                    station: "s1".into(),
                    summary: "cargo test -q passed: 2 tests, 0 failures.".into(),
                    notes: None,
                }
            },
            OrchEvent::TurnEnded {
                train: TrainId(9),
                final_text: Some(final_json.into())
            },
        ]
    );

    // Sub-agents surface only as collab_tool_call items; a failed command still closes.
    let delegated = parse(&fixture_lines("delegated.jsonl"));
    assert_eq!(
        tools(&delegated),
        [
            t(true, "item_3", "collab_tool_call"),
            t(false, "item_3", "")
        ]
    );
    let approval = parse(&fixture_lines("approval.jsonl"));
    assert_eq!(tools(&approval).len(), 4);
    assert_eq!(count(&approval, is_failed), 0);
}

#[test]
fn parser_failure_fixture() {
    let events = parse(&fixture_lines("failure.jsonl"));
    assert_eq!(
        events[0],
        OrchEvent::ThreadKnown {
            train: TrainId(9),
            key: SessionKey::codex(THREAD)
        }
    );
    assert_eq!(count(&events, is_failed), 1);
    assert_eq!(count(&events, is_turn_ended), 0);
    assert_eq!(count(&events, |e| matches!(e, OrchEvent::Signal { .. })), 0);
    let reason = events
        .iter()
        .find_map(|e| match e {
            OrchEvent::Train {
                event: Event::Failed { reason, .. },
                ..
            } => Some(reason.clone()),
            _ => None,
        })
        .unwrap();
    assert!(!reason.is_empty());
}

#[test]
fn parser_skips_garbage_and_earlier_commentary() {
    let lines = s(&[
        "not json",
        "[1,2]",
        "{\"type\":\"error\",\"message\":\"<text>\"}",
        "{\"type\":\"item.completed\",\"item\":{\"id\":\"x\",\"type\":\"reasoning\",\"text\":\"t\"}}",
    ]);
    let mut p = CodexStreamParser::new(TrainId(9));
    for l in &lines {
        assert!(p.feed(l.as_bytes(), now()).is_empty(), "{l}");
    }
    assert_eq!(p.skipped(), 4);

    let turn = [
        thread_started(),
        json!({"type":"turn.started"}),
        agent_message(
            "i1",
            "{\"pelhaim\":\"step_complete\",\"station\":\"s1\",\"summary\":\"early\"}",
        ),
        agent_message("i2", "Still working on it."),
        json!({"type":"turn.completed"}),
    ]
    .map(|v| v.to_string());
    let events = parse(&turn);
    // Only the last agent_message before turn.completed is the final message.
    assert_eq!(count(&events, |e| matches!(e, OrchEvent::Signal { .. })), 0);
    assert_eq!(
        events.last(),
        Some(&OrchEvent::TurnEnded {
            train: TrainId(9),
            final_text: Some("Still working on it.".into())
        })
    );
}

#[tokio::test]
async fn spawn_fake_codex_then_resume() {
    let rig = Rig::new();
    rig.script(SCRIPT, emits("basic.jsonl"));
    rig.script("resume-fix-the-lint", emits("resume.jsonl"));
    let (handle, mut rx) = rig.spawn().await;

    let first = until(&mut rx, is_exited).await;
    assert_eq!(
        first[0],
        OrchEvent::ThreadKnown {
            train: TrainId(9),
            key: SessionKey::codex(THREAD)
        }
    );
    assert_eq!(count(&first, is_turn_ended), 1);
    assert_eq!(
        first.last(),
        Some(&OrchEvent::Exited {
            train: TrainId(9),
            code: Some(0)
        })
    );
    assert_eq!(handle.session(), Some(SessionKey::codex(THREAD)));

    let schema = rig.schema();
    assert_eq!(
        rig.argv(0),
        codex_argv(&rig.launch(), &spec(&rig.worktree), PROMPT, &schema)
    );
    assert_eq!(rig.cwd(0), rig.worktree);
    let written: Value = serde_json::from_slice(&fs::read(&schema).unwrap()).unwrap();
    assert_eq!(
        written,
        serde_json::from_str::<Value>(SIGNAL_SCHEMA).unwrap()
    );
    // S15: codex appends piped stdin to the prompt, so every child gets a null stdin.
    assert!(rig.fake_events().contains(&"stdin null".to_string()));

    handle.send("Fix the lint").await.unwrap();
    let second = until(&mut rx, is_exited).await;
    assert_eq!(count(&second, is_turn_ended), 1);
    assert_eq!(
        second.last(),
        Some(&OrchEvent::Exited {
            train: TrainId(9),
            code: Some(0)
        })
    );
    assert_eq!(rig.argv_log().len(), 2);
    assert_eq!(
        rig.argv(1),
        codex_resume_argv(&rig.launch(), THREAD, "Fix the lint", &schema)
    );
    assert_eq!(rig.cwd(1), rig.worktree);
}

#[tokio::test]
async fn spawn_codex_with_resume() {
    for (feedback, text, script) in [
        (None, "Continue the step.", "resume-continue-the-step-"),
        (
            Some("Fix the failing test"),
            "Fix the failing test",
            "resume-fix-the-failing-test",
        ),
    ] {
        let rig = Rig::new();
        rig.script(script, emits("resume.jsonl"));
        let (handle, mut rx) = rig.spawn_spec(&rig.resume_spec(feedback)).await;
        assert_eq!(handle.session(), Some(SessionKey::codex(THREAD)));
        let events = until(&mut rx, is_exited).await;
        assert_eq!(count(&events, is_turn_ended), 1);

        assert_eq!(rig.argv_log().len(), 1);
        assert_eq!(
            rig.argv(0),
            codex_resume_argv(&rig.launch(), THREAD, text, &rig.schema())
        );
        assert_eq!(rig.cwd(0), rig.worktree);
    }
}

#[tokio::test]
async fn sends_while_resuming_are_queued() {
    let rig = Rig::new();
    rig.script(SCRIPT, emits("basic.jsonl"));
    rig.script(
        "resume-first",
        vec![
            json!({"emit": thread_started()}),
            json!({"emit": {"type":"turn.started"}}),
            json!({"emit": agent_message("i1", "first running")}),
            json!({"await_file": "release"}),
            json!({"emit": agent_message("i2", "first done")}),
            json!({"emit": {"type":"turn.completed"}}),
        ],
    );
    for name in ["second", "third"] {
        rig.script(&format!("resume-{name}"), emits("resume.jsonl"));
    }
    let (handle, mut rx) = rig.spawn().await;
    until(&mut rx, is_exited).await;

    handle.send("first").await.unwrap();
    until(&mut rx, |e| is_text(e, "first running")).await;
    handle.send("second").await.unwrap();
    handle.send("third").await.unwrap();
    // Queued, not spawned: the first resume is still parked on its release file.
    assert_eq!(rig.argv_log().len(), 2);

    fs::write(rig.bin_dir.join("release"), "").unwrap();
    let mut events = Vec::new();
    while count(&events, is_exited) < 3 {
        events.push(next(&mut rx).await);
    }
    assert_eq!(count(&events, is_turn_ended), 3);
    assert_eq!(
        count(
            &events,
            |e| matches!(e, OrchEvent::Exited { code, .. } if *code == Some(0))
        ),
        3
    );
    let texts: Vec<String> = (1..4).map(|n| rig.argv(n).pop().unwrap()).collect();
    assert_eq!(texts, ["first", "second", "third"]);
    for n in 1..4 {
        assert_eq!(rig.argv(n)[..2], s(&["exec", "resume"]));
    }
    // Each resume began only after the previous one had exited.
    let first_done = events
        .iter()
        .position(|e| is_text(e, "first done"))
        .unwrap();
    let first_exit = events.iter().position(is_exited).unwrap();
    assert!(first_done < first_exit);
    assert_eq!(rig.argv_log().len(), 4);
}

#[tokio::test]
async fn codex_interrupt_sigints_running_exec_and_reports_alive() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        vec![
            json!({"emit": thread_started()}),
            json!({"emit": {"type":"turn.started"}}),
            json!({"emit": command_started("item_1")}),
            json!({"ignore": ["stdin_eof"]}),
        ],
    );
    rig.script("resume-carry-on", emits("resume.jsonl"));
    let (handle, mut rx) = rig.spawn().await;
    until(&mut rx, is_tool_opened).await;
    let pid = rig.pid(0);
    assert!(alive(pid));

    handle.interrupt().await;
    let events = until(&mut rx, is_stopped).await;
    assert_eq!(
        events.last(),
        Some(&OrchEvent::Stopped {
            train: TrainId(9),
            session_alive: true
        })
    );
    assert_eq!(count(&events, is_turn_ended), 0);
    assert_eq!(count(&events, is_exited), 0);
    assert_eq!(count(&events, is_failed), 0);
    assert!(rig.fake_events().contains(&"sigint".to_string()));
    // Reported only once the process was reaped.
    assert!(!alive(pid));

    handle.send("Carry on").await.unwrap();
    let resumed = until(&mut rx, is_exited).await;
    assert_eq!(count(&resumed, is_stopped), 0);
    assert_eq!(
        rig.argv(1),
        codex_resume_argv(&rig.launch(), THREAD, "Carry on", &rig.schema())
    );
}

#[tokio::test]
async fn codex_interrupt_before_thread_reports_dead_and_send_fails() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        vec![
            json!({"emit": agent_message("i0", "parked")}),
            json!({"ignore": ["stdin_eof"]}),
        ],
    );
    let (handle, mut rx) = rig.spawn().await;
    until(&mut rx, |e| is_text(e, "parked")).await;
    assert_eq!(handle.session(), None);
    handle.interrupt().await;
    let events = until(&mut rx, is_stopped).await;
    assert_eq!(
        events.last(),
        Some(&OrchEvent::Stopped {
            train: TrainId(9),
            session_alive: false
        })
    );
    let err = handle.send("Carry on").await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(rig.argv_log().len(), 1);
}

#[tokio::test]
async fn codex_interrupt_when_idle_reports_alive_at_once() {
    let rig = Rig::new();
    rig.script(SCRIPT, emits("basic.jsonl"));
    let (handle, mut rx) = rig.spawn().await;
    until(&mut rx, is_exited).await;
    handle.interrupt().await;
    assert_eq!(
        next(&mut rx).await,
        OrchEvent::Stopped {
            train: TrainId(9),
            session_alive: true
        }
    );
    // A permission reply has nothing to answer in `codex exec`.
    handle.reply_permission("req-1", true).await.unwrap();
    drop(handle);
    assert_eq!(drain(&mut rx).await, []);
    assert_eq!(rig.argv_log().len(), 1);
}

#[tokio::test]
async fn codex_argv_never_bypasses_permissions() {
    let rig = Rig::new();
    for args in [auto_args(), auto_network_args(), sandbox_network_args()] {
        let mut l = rig.launch();
        l.permission_args = args;
        let sp = spec(&rig.worktree);
        let argv = codex_argv(&l, &sp, "pelhaim-project: proj", Path::new("/s"));
        let resume = codex_resume_argv(&l, THREAD, "Go on", Path::new("/s"));
        for a in argv.iter().chain(&resume) {
            assert!(
                !a.contains("dangerously") && !a.contains("danger-full-access"),
                "{a}"
            );
        }
    }

    let bad: [Vec<String>; 7] = [
        s(&["--dangerously-bypass-approvals-and-sandbox"]),
        s(&["-s", "danger-full-access"]),
        s(&["--sandbox=danger-full-access"]),
        s(&["-c", "sandbox_mode=\"danger-full-access\""]),
        s(&["--approve-for-me", "-s", "workspace-write"]),
        s(&["--approve-for-me", "--sandbox", "workspace-write"]),
        s(&["--approve-for-me", "--sandbox=workspace-write"]),
    ];
    for args in bad {
        let mut l = rig.launch();
        l.permission_args = args.clone();
        for sp in [spec(&rig.worktree), rig.resume_spec(None)] {
            let (tx, _rx) = mpsc::channel(8);
            let err = spawn_codex(&l, &sp, PROMPT, tx, None)
                .await
                .err()
                .unwrap_or_else(|| panic!("{args:?} was spawned"));
            assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{args:?}");
        }
    }

    // Text that clap would read as a flag, and ids or models that are not ids or models.
    let l = rig.launch();
    let mut flagged = spec(&rig.worktree);
    flagged.step.model = Some("--dangerously-bypass-approvals-and-sandbox".into());
    let mut bad_thread = rig.resume_spec(None);
    bad_thread.resume = Some(SessionKey::codex("--last"));
    let mut claude_key = rig.resume_spec(None);
    claude_key.resume = Some(SessionKey::claude(THREAD));
    let dash_feedback = rig.resume_spec(Some("--sandbox danger-full-access"));
    for sp in [flagged, bad_thread, claude_key, dash_feedback] {
        let (tx, _rx) = mpsc::channel(8);
        let err = spawn_codex(&l, &sp, PROMPT, tx, None).await.err().unwrap();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{sp:?}");
    }
    let (tx, _rx) = mpsc::channel(8);
    let err = spawn_codex(&l, &spec(&rig.worktree), "-p", tx, None)
        .await
        .err()
        .unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert!(rig.argv_log().is_empty(), "nothing may be spawned");

    rig.script(SCRIPT, emits("basic.jsonl"));
    let (handle, mut rx) = rig.spawn().await;
    until(&mut rx, is_exited).await;
    let err = handle.send("--approve-for-me").await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(rig.argv_log().len(), 1);
}

#[tokio::test]
async fn dropping_codex_handle_kills_child() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        vec![
            json!({"emit": thread_started()}),
            json!({"ignore": ["stdin_eof", "sigint"]}),
            json!({"run": ["/bin/sleep", "600"], "background": true}),
            json!({"emit": agent_message("i1", "ready")}),
        ],
    );
    let (handle, mut rx) = rig.spawn().await;
    // The background sleep shares the fake's stdout, so with an unbounded drain the exit is
    // reported only once that pipe is closed, that is, once the whole group is dead.
    handle.set_grace(Grace {
        drain: Duration::from_secs(600),
        ..Grace::default()
    });
    until(&mut rx, |e| is_text(e, "ready")).await;
    let pid = rig.pid(0);
    drop(handle);
    assert_eq!(
        drain(&mut rx).await,
        [OrchEvent::Exited {
            train: TrainId(9),
            code: None
        }]
    );
    assert!(!alive(pid));
}

#[tokio::test]
async fn codex_shutdown_escalates_until_exit() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        vec![
            json!({"emit": thread_started()}),
            json!({"ignore": ["stdin_eof", "sigint"]}),
            json!({"emit": agent_message("i1", "ready")}),
        ],
    );
    let (handle, mut rx) = rig.spawn().await;
    handle.set_grace(Grace {
        close: Duration::from_millis(50),
        sigint: Duration::from_millis(50),
        ..Grace::default()
    });
    until(&mut rx, |e| is_text(e, "ready")).await;
    let pid = rig.pid(0);

    handle.fail_next_shutdown();
    assert!(handle.shutdown(false).await.is_err());
    assert!(alive(pid));

    handle.mark_closing_for_takeover();
    assert_eq!(handle.shutdown(false).await.unwrap(), None);
    assert!(!alive(pid));
    assert!(rig.fake_events().contains(&"sigint ignored".to_string()));
    // The session is released: nothing may resume it behind the take-over.
    let err = handle.send("Carry on").await.unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
    // Idle now: a second shutdown returns at once.
    assert_eq!(handle.shutdown(true).await.unwrap(), None);
    drop(handle);
    let rest = drain(&mut rx).await;
    assert_eq!(count(&rest, is_exited) + count(&rest, is_stopped), 0);
    assert_eq!(rig.argv_log().len(), 1);
}

#[tokio::test]
async fn cleared_closing_mark_restores_codex_exit_reporting() {
    let rig = Rig::new();
    rig.script(SCRIPT, emits("basic.jsonl"));
    let (handle, mut rx) = rig.spawn().await;
    handle.mark_closing_for_takeover();
    handle.clear_closing_for_takeover();
    let events = until(&mut rx, is_exited).await;
    assert_eq!(
        events.last(),
        Some(&OrchEvent::Exited {
            train: TrainId(9),
            code: Some(0)
        })
    );
}

/// Owner ruling 2026-12-21: a command whose output carries the block's mark is reported.
#[test]
fn parser_reports_a_blocked_push() {
    let done = |id: &str, out: &str| {
        json!({"type":"item.completed","item":{"id":id,"type":"command_execution",
            "command":"git push","aggregated_output":out,"exit_code":128,"status":"failed"}})
        .to_string()
    };
    let events = parse(&[
        done(
            "item_1",
            "fatal: '/dev/null/pelhaim-push-blocked/x' does not appear",
        ),
        done("item_2", "Everything up-to-date"),
    ]);
    let blocked: Vec<_> = events
        .iter()
        .filter(|e| matches!(e, OrchEvent::PushBlocked { train } if *train == TrainId(9)))
        .collect();
    assert_eq!(blocked.len(), 1, "{events:?}");
}

/// M3c Task 6: every stdout line goes to the conversation sink, as received, keyed from
/// `thread.started` on; a line before it goes keyless, for the writer to hold.
#[tokio::test]
async fn sink_gets_exec_events() {
    let rig = Rig::new();
    let early = json!({"type":"turn.started"});
    let lines = vec![
        early.clone(),
        thread_started(),
        agent_message("item_1", "hello"),
        json!({"type":"turn.completed","usage":{}}),
    ];
    let mut steps: Vec<Value> = lines.iter().map(|l| json!({"emit": l})).collect();
    steps.push(json!({"exit": 0}));
    rig.script(SCRIPT, steps);
    let (sink, mut got) = mpsc::channel(64);
    let (tx, mut rx) = mpsc::channel(256);
    let sp = spec(&rig.worktree);
    let handle = spawn_codex(&rig.launch(), &sp, PROMPT, tx, Some(sink))
        .await
        .unwrap();
    until(&mut rx, is_exited).await;
    drop(handle);
    drain(&mut rx).await;
    let mut saved = Vec::new();
    while let Ok(Some(l)) = tokio::time::timeout(LIMIT, got.recv()).await {
        saved.push(l);
    }
    let bodies: Vec<Value> = saved
        .iter()
        .map(|l| serde_json::from_slice(&l.line).unwrap())
        .collect();
    assert_eq!(bodies, lines);
    let key = Some(SessionKey::codex(THREAD));
    let keys: Vec<_> = saved.iter().map(|l| l.key.clone()).collect();
    assert_eq!(keys, [None, key.clone(), key.clone(), key]);
    for l in &saved {
        assert_eq!(
            l.origin,
            pelhaim_adapters::conv::Origin::Launch {
                kind: pelhaim_core::conversation::ConvKind::Launched,
                train: Some(sp.train),
                project: Some(sp.project.clone()),
            }
        );
    }
}
