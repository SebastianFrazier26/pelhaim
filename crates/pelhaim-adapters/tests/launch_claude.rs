use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use pelhaim_adapters::launch::{
    ClaudeLaunch, ClaudeStreamParser, Grace, TrainHandle, claude_argv, spawn_claude,
    write_mcp_config,
};
use pelhaim_core::{
    Event, LaunchSpec, OrchEvent, PlanStep, SessionKey, Signal, StationId, Tool, TrainId, Ts,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const SID: &str = "00000000-0000-4000-8000-0000000000aa";
const PROMPT: &str = "pelhaim-project: proj\npelhaim-milestone: Migrate the schema ~2h\n\nYou are train 042 working on one step.\nKeep \"quotes\", tabs\tand $HOME as data.";
const SCRIPT: &str = "migrate-the-schema";
/// A guard against a hung test, never a synchronisation point.
const LIMIT: Duration = Duration::from_secs(20);

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/launch/claude")
        .join(name)
}

fn fixture_lines(name: &str) -> Vec<String> {
    fs::read_to_string(fixture(name))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_string)
        .collect()
}

fn auto_permission_args() -> Vec<String> {
    [
        "--permission-mode",
        "auto",
        "--permission-prompts",
        "none",
        "--disallowedTools",
        "Bash(git push *)",
        "Bash(gh pr *)",
        "Bash(gh api *)",
        "Bash(git merge *)",
    ]
    .map(String::from)
    .to_vec()
}

fn manual_permission_args() -> Vec<String> {
    [
        "--permission-mode",
        "manual",
        "--permission-prompt-tool",
        "stdio",
        "--disallowedTools",
        "Bash(git push *)",
        "Bash(gh pr *)",
        "Bash(gh api *)",
        "Bash(git merge *)",
        "AskUserQuestion",
    ]
    .map(String::from)
    .to_vec()
}

fn step(id: &str, title: &str) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: title.into(),
        detail: String::new(),
        depends_on: Vec::new(),
        tool: Tool::Claude,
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
        train: TrainId(7),
        station: StationId(3),
        tool: Tool::Claude,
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

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn now() -> Ts {
    Ts::from(SystemTime::now())
}

/// A fake `claude` in a tempdir, a separate worktree tempdir, and an MCP config dir.
struct Rig {
    _tmp: TempDir,
    bin_dir: PathBuf,
    worktree: PathBuf,
    mcp_dir: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = pelhaim_fakes::install(&tmp.path().join("fake"), &["claude"]);
        let worktree = tmp.path().join("worktree");
        fs::create_dir_all(&worktree).unwrap();
        let mcp_dir = tmp.path().join("mcp");
        Self {
            _tmp: tmp,
            bin_dir,
            worktree,
            mcp_dir,
        }
    }

    fn launch(&self) -> ClaudeLaunch {
        ClaudeLaunch {
            bin: self.bin_dir.join("claude"),
            exe: PathBuf::from("/nonexistent/pelhaim"),
            mcp_dir: self.mcp_dir.clone(),
            permission_args: auto_permission_args(),
            env: Vec::new(),
            max_budget_usd: None,
        }
    }

    fn script(&self, name: &str, steps: Value) {
        let dir = self.bin_dir.join("scripts");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(format!("{name}.json")),
            serde_json::to_vec(&steps).unwrap(),
        )
        .unwrap();
    }

    fn log(&self, name: &str) -> Vec<Value> {
        fs::read_to_string(self.bin_dir.join(name))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn fake_events(&self) -> Vec<String> {
        fs::read_to_string(self.bin_dir.join("events-claude.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The pid of the n-th fake invocation, from the fake's own argv log.
    fn pid(&self, n: usize) -> u32 {
        self.log("argv-claude.log")[n]["pid"].as_u64().unwrap() as u32
    }

    async fn spawn(&self) -> (TrainHandle, mpsc::Receiver<OrchEvent>) {
        let (tx, rx) = mpsc::channel(256);
        let handle = spawn_claude(&self.launch(), &spec(&self.worktree), SID, PROMPT, tx, None)
            .await
            .unwrap();
        (handle, rx)
    }
}

fn init() -> Value {
    json!({"type":"system","subtype":"init","session_id":SID})
}

fn tool_use(id: &str, name: &str) -> Value {
    json!({"type":"assistant","parent_tool_use_id":null,"message":{"role":"assistant","content":[
        {"type":"tool_use","id":id,"name":name,"input":{"command":"sleep 20"}}]}})
}

fn text(t: &str) -> Value {
    json!({"type":"assistant","parent_tool_use_id":null,"message":{"role":"assistant","content":[
        {"type":"text","text":t}]}})
}

fn result(t: &str) -> Value {
    json!({"type":"result","subtype":"success","is_error":false,"result":t,"session_id":SID})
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

/// Everything until the supervisor drops its sender, which it does only after reporting the exit.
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

fn is_tool_opened(e: &OrchEvent) -> bool {
    matches!(
        e,
        OrchEvent::Train {
            event: Event::ToolOpened { .. },
            ..
        }
    )
}

fn is_turn_ended(e: &OrchEvent) -> bool {
    matches!(e, OrchEvent::TurnEnded { .. })
}

fn is_text(e: &OrchEvent, want: &str) -> bool {
    matches!(e, OrchEvent::Train { event: Event::TranscriptTail { line, .. }, .. } if line == want)
}

fn count(events: &[OrchEvent], pred: impl Fn(&OrchEvent) -> bool) -> usize {
    events.iter().filter(|e| pred(e)).count()
}

fn stopped(events: &[OrchEvent], alive: bool) -> usize {
    count(
        events,
        |e| matches!(e, OrchEvent::Stopped { session_alive, .. } if *session_alive == alive),
    )
}

fn parse(train: TrainId, station: &str, lines: &[String]) -> (Vec<OrchEvent>, ClaudeStreamParser) {
    let mut p = ClaudeStreamParser::new(train, SessionKey::claude(SID), station.into());
    let mut out = Vec::new();
    for l in lines {
        out.extend(p.feed(l.as_bytes(), now()));
    }
    (out, p)
}

#[test]
fn claude_argv_exact() {
    let mut l = ClaudeLaunch {
        bin: "/bin/claude".into(),
        exe: "/x/pelhaim".into(),
        mcp_dir: "/tmp/mcp".into(),
        permission_args: auto_permission_args(),
        env: Vec::new(),
        max_budget_usd: None,
    };
    let mut sp = spec(Path::new("/w"));
    let mcp = Path::new("/tmp/mcp/mcp-s1.json");
    let head = s(&[
        "-p",
        "--output-format",
        "stream-json",
        "--input-format",
        "stream-json",
        "--verbose",
        "--session-id",
        SID,
        "-n",
        "pelhaim 042 s1",
        "--mcp-config",
        "/tmp/mcp/mcp-s1.json",
        "--strict-mcp-config",
        "--allowedTools",
        "mcp__pelhaim__step_complete",
        "mcp__pelhaim__request_push",
    ]);
    let mut want = head.clone();
    want.extend(auto_permission_args());
    assert_eq!(claude_argv(&l, &sp, SID, mcp), want);

    sp.park_allowed = true;
    sp.step.model = Some("haiku".into());
    l.max_budget_usd = Some(2.5);
    l.permission_args = manual_permission_args();
    let mut want = head;
    want.push("mcp__pelhaim__park_decision".into());
    want.extend(manual_permission_args());
    want.extend(s(&["--model", "haiku", "--max-budget-usd", "2.5"]));
    let argv = claude_argv(&l, &sp, SID, mcp);
    assert_eq!(argv, want);
    let strict = argv
        .iter()
        .position(|a| a == "--strict-mcp-config")
        .unwrap();
    assert_eq!(argv[strict - 2], "--mcp-config");
    assert!(
        !argv.iter().any(|a| a.contains("pelhaim-project")),
        "the prompt never goes on argv"
    );
    assert!(!argv.iter().any(|a| a == "--add-dir"));
}

#[test]
fn claude_argv_resume_replaces_session_id() {
    let l = ClaudeLaunch {
        bin: "/bin/claude".into(),
        exe: "/x/pelhaim".into(),
        mcp_dir: "/tmp/mcp".into(),
        permission_args: auto_permission_args(),
        env: Vec::new(),
        max_budget_usd: None,
    };
    let mut sp = spec(Path::new("/w"));
    let old = "00000000-0000-4000-8000-0000000000bb";
    sp.resume = Some(SessionKey::claude(old));
    let argv = claude_argv(&l, &sp, SID, Path::new("/m.json"));
    let at = argv.iter().position(|a| a == "--resume").unwrap();
    assert_eq!(argv[at + 1], old);
    assert!(!argv.iter().any(|a| a == "--session-id" || a == SID));
}

#[tokio::test]
async fn claude_argv_never_bypasses_permissions() {
    let rig = Rig::new();
    for args in [auto_permission_args(), manual_permission_args()] {
        let mut l = rig.launch();
        l.permission_args = args;
        let argv = claude_argv(&l, &spec(&rig.worktree), SID, Path::new("/m.json"));
        assert!(
            argv.iter()
                .all(|a| !a.contains("dangerously") && !a.contains("bypassPermissions"))
        );
    }

    let bad: [Vec<String>; 4] = [
        s(&["--dangerously-skip-permissions"]),
        s(&["--permission-mode", "bypassPermissions"]),
        s(&["--permission-mode=bypassPermissions"]),
        s(&[
            "--allow-dangerously-skip-permissions",
            "--permission-mode",
            "auto",
        ]),
    ];
    for args in bad {
        let mut l = rig.launch();
        l.permission_args = args.clone();
        let (tx, _rx) = mpsc::channel(8);
        let err = spawn_claude(&l, &spec(&rig.worktree), SID, PROMPT, tx, None)
            .await
            .err()
            .unwrap_or_else(|| panic!("{args:?} was spawned"));
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    }
    let mut sp = spec(&rig.worktree);
    sp.step.model = Some("--dangerously-skip-permissions".into());
    let (tx, _rx) = mpsc::channel(8);
    assert!(
        spawn_claude(&rig.launch(), &sp, SID, PROMPT, tx, None)
            .await
            .is_err()
    );
    sp.step.model = Some("-x".into());
    let (tx, _rx) = mpsc::channel(8);
    assert!(
        spawn_claude(&rig.launch(), &sp, SID, PROMPT, tx, None)
            .await
            .is_err()
    );
    assert!(rig.log("argv-claude.log").is_empty(), "nothing was spawned");
}

#[tokio::test]
async fn first_stdin_message_is_the_prompt_verbatim() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([{"emit": init()}, {"emit": result("ok")}, {"exit": 0}]),
    );
    let (_h, mut rx) = rig.spawn().await;
    let events = drain(&mut rx).await;
    assert!(events.iter().any(is_turn_ended));

    let stdin = rig.log("stdin-claude.log");
    let first: Value = serde_json::from_str(stdin[0]["line"].as_str().unwrap()).unwrap();
    assert_eq!(first["message"]["content"].as_str(), Some(PROMPT));
    let recorded: Value =
        serde_json::from_str(&fs::read_to_string(fixture("stdin_user_message.json")).unwrap())
            .unwrap();
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&first), keys(&recorded));
    assert_eq!(keys(&first["message"]), keys(&recorded["message"]));
    assert_eq!(first["type"], "user");
    assert_eq!(first["message"]["role"], "user");
}

#[test]
fn parser_basic_fixture() {
    let (events, p) = parse(TrainId(1), "s1", &fixture_lines("basic.jsonl"));
    let opened: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            OrchEvent::Train {
                event: Event::ToolOpened { name, .. },
                train,
            } => {
                assert_eq!(*train, TrainId(1));
                Some(name.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(opened, ["Read", "Edit", "Bash", "Bash"]);
    let closed = count(&events, |e| {
        matches!(
            e,
            OrchEvent::Train {
                event: Event::ToolClosed {
                    launched_only: false,
                    ..
                },
                ..
            }
        )
    });
    assert_eq!(closed, 4);
    assert!(events.iter().any(|e| is_text(e, "<text>")));
    assert_eq!(
        events.last(),
        Some(&OrchEvent::TurnEnded {
            train: TrainId(1),
            final_text: Some("<text>".into())
        })
    );
    assert_eq!(count(&events, is_turn_ended), 1);
    assert_eq!(count(&events, |e| matches!(e, OrchEvent::Signal { .. })), 0);
    for e in &events {
        if let OrchEvent::Train { event, .. } = e {
            assert_eq!(event.session(), Some(&SessionKey::claude(SID)));
        }
    }
    assert!(
        p.skipped() > 0,
        "hooks, init and rate-limit lines are skipped"
    );
}

#[test]
fn parser_mcp_step_complete_fixture() {
    let lines = fixture_lines("mcp_step.jsonl");
    let (events, _) = parse(TrainId(2), "s1", &lines);
    let signals: Vec<&OrchEvent> = events
        .iter()
        .filter(|e| matches!(e, OrchEvent::Signal { .. }))
        .collect();
    assert_eq!(
        signals,
        [&OrchEvent::Signal {
            train: TrainId(2),
            signal: Signal::StepComplete {
                station: "s1".into(),
                summary: "<text>".into(),
                notes: None
            }
        }]
    );
    let at = events
        .iter()
        .position(|e| matches!(e, OrchEvent::Signal { .. }))
        .unwrap();
    assert!(matches!(
        &events[at - 1],
        OrchEvent::Train { event: Event::ToolOpened { name, .. }, .. } if name == "mcp__pelhaim__step_complete"
    ));
    assert!(at < events.iter().position(is_turn_ended).unwrap());

    // The MCP server answered "unknown station" to this train, so nothing completes.
    let (other, _) = parse(TrainId(2), "s2", &lines);
    assert_eq!(count(&other, |e| matches!(e, OrchEvent::Signal { .. })), 0);

    let park = json!({"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"toolu_9",
        "name":"mcp__pelhaim__park_decision","input":{"question":"Q?","default":"D","why":"W"}}]}});
    let (parked, _) = parse(TrainId(2), "s1", &[park.to_string()]);
    assert!(parked.contains(&OrchEvent::Signal {
        train: TrainId(2),
        signal: Signal::Park {
            question: "Q?".into(),
            default: "D".into(),
            why: "W".into()
        }
    }));
}

#[test]
fn parser_final_line_signal() {
    let done = r#"{"pelhaim":"step_complete","station":"s1","summary":"All green."}"#;
    let body = format!("Migrated.\n{done}");
    let lines = [
        init().to_string(),
        text(&body).to_string(),
        result(&body).to_string(),
    ];
    let (events, _) = parse(TrainId(3), "s1", &lines);
    let n = events.len();
    assert_eq!(
        events[n - 2..],
        [
            OrchEvent::Signal {
                train: TrainId(3),
                signal: Signal::StepComplete {
                    station: "s1".into(),
                    summary: "All green.".into(),
                    notes: None
                }
            },
            OrchEvent::TurnEnded {
                train: TrainId(3),
                final_text: Some(body.clone())
            }
        ]
    );

    let fenced = format!("Here:\n```\n{done}\n```");
    let (events, _) = parse(TrainId(3), "s1", &[result(&fenced).to_string()]);
    assert_eq!(count(&events, |e| matches!(e, OrchEvent::Signal { .. })), 0);
    assert_eq!(count(&events, is_turn_ended), 1);

    // No `result` text: the turn's kept assistant text is the final message.
    let bare = json!({"type":"result","subtype":"success","is_error":false});
    let (events, _) = parse(
        TrainId(3),
        "s1",
        &[text(&body).to_string(), bare.to_string()],
    );
    assert_eq!(count(&events, |e| matches!(e, OrchEvent::Signal { .. })), 1);
}

#[test]
fn parser_skips_subagent_lines() {
    let lines = fixture_lines("subagent.jsonl");
    let (events, p) = parse(TrainId(4), "s1", &lines);
    let child_ids = ["toolu_02", "toolu_03"];
    for e in &events {
        if let OrchEvent::Train {
            event: Event::ToolOpened { call_id, .. } | Event::ToolClosed { call_id, .. },
            ..
        } = e
        {
            assert!(
                !child_ids.contains(&call_id.as_str()),
                "subagent call {call_id} leaked"
            );
        }
    }
    let opened = count(&events, is_tool_opened);
    assert_eq!(opened, 1, "only the parent's Agent call");
    assert_eq!(
        count(&events, |e| matches!(
            e,
            OrchEvent::Train {
                event: Event::Milestone { .. },
                ..
            }
        )),
        0
    );
    let child_lines = lines
        .iter()
        .filter(|l| {
            let v: Value = serde_json::from_str(l).unwrap();
            !v["parent_tool_use_id"].is_null()
                || v["subtype"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("task_"))
        })
        .count();
    assert!(child_lines > 0);
    assert!(
        p.skipped() >= child_lines as u64,
        "{} < {child_lines}",
        p.skipped()
    );
    assert_eq!(count(&events, is_turn_ended), 1);
}

#[test]
fn parser_permission_fixture() {
    let (events, _) = parse(TrainId(5), "s1", &fixture_lines("permission.jsonl"));
    let perms: Vec<&OrchEvent> = events
        .iter()
        .filter(|e| matches!(e, OrchEvent::PermissionRequested { .. }))
        .collect();
    assert_eq!(
        perms,
        [&OrchEvent::PermissionRequested {
            train: TrainId(5),
            request_id: "00000000-0000-4000-9000-000000000034".into(),
            tool: "Bash".into(),
            input_summary: "curl -sI https://example.com".into(),
        }]
    );

    let (denied, p) = parse(TrainId(5), "s1", &fixture_lines("permission_denied.jsonl"));
    assert_eq!(
        count(&denied, |e| matches!(
            e,
            OrchEvent::PermissionRequested { .. }
        )),
        0
    );
    assert_eq!(
        count(&denied, |e| matches!(
            e,
            OrchEvent::Train {
                event: Event::ToolClosed { .. },
                ..
            }
        )),
        1
    );
    assert!(p.skipped() > 0);

    let (asked, _) = parse(TrainId(5), "s1", &fixture_lines("question.jsonl"));
    assert!(asked.iter().any(|e| matches!(
        e,
        OrchEvent::PermissionRequested { tool, input_summary, .. }
            if tool == "AskUserQuestion" && input_summary == "Should the new helper be named `sub` or `minus`?"
    )));
}

#[test]
fn parser_skips_garbage_lines() {
    let mut p = ClaudeStreamParser::new(TrainId(6), SessionKey::claude(SID), "s1".into());
    let garbage: [&[u8]; 7] = [
        b"not json",
        b"[1,2,3]",
        b"\"just a string\"",
        b"{\"type\":\"mystery\"}",
        b"{\"no_type\":true}",
        b"{\"type\":\"assistant\",\"message\":",
        &[0xff, 0xfe, b'{', b'}'],
    ];
    for line in garbage {
        assert!(
            p.feed(line, now()).is_empty(),
            "{:?}",
            String::from_utf8_lossy(line)
        );
    }
    assert!(p.feed(b"   ", now()).is_empty());
    assert_eq!(p.skipped(), garbage.len() as u64);
}

#[tokio::test]
async fn spawn_fake_claude_round_trip() {
    let rig = Rig::new();
    let mut steps: Vec<Value> = fixture_lines("mcp_step.jsonl")
        .into_iter()
        .map(|l| json!({"emit": serde_json::from_str::<Value>(&l).unwrap()}))
        .collect();
    steps.extend([
        json!({"await_stdin": "user"}),
        json!({"emit": text("second turn")}),
        json!({"emit": result("second")}),
    ]);
    rig.script(SCRIPT, Value::Array(steps));
    let (handle, mut rx) = rig.spawn().await;
    assert_eq!(handle.session(), Some(SessionKey::claude(SID)));

    let first = until(&mut rx, is_turn_ended).await;
    assert!(first.contains(&OrchEvent::Signal {
        train: TrainId(7),
        signal: Signal::StepComplete {
            station: "s1".into(),
            summary: "<text>".into(),
            notes: None
        }
    }));
    handle.send("Carry on.").await.unwrap();
    let second = until(&mut rx, is_turn_ended).await;
    assert!(second.iter().any(|e| is_text(e, "second turn")));
    handle.close().await;
    let rest = drain(&mut rx).await;
    assert_eq!(
        rest,
        [OrchEvent::Exited {
            train: TrainId(7),
            code: Some(0)
        }]
    );

    let argv = rig.log("argv-claude.log");
    assert_eq!(argv.len(), 1);
    let mcp = rig.mcp_dir.join("mcp-s1.json");
    let want = claude_argv(&rig.launch(), &spec(&rig.worktree), SID, &mcp);
    assert_eq!(argv[0]["argv"], json!(want));
    assert_eq!(
        Path::new(argv[0]["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        rig.worktree.canonicalize().unwrap()
    );
    assert!(mcp.exists());
    let stdin = rig.log("stdin-claude.log");
    let second_msg: Value = serde_json::from_str(stdin[1]["line"].as_str().unwrap()).unwrap();
    assert_eq!(
        second_msg,
        json!({"type":"user","message":{"role":"user","content":"Carry on."}})
    );
}

#[tokio::test]
async fn reply_permission_writes_recorded_control_response() {
    let rig = Rig::new();
    let request = fixture_lines("permission.jsonl")
        .into_iter()
        .find(|l| l.contains("can_use_tool"))
        .unwrap();
    let request: Value = serde_json::from_str(&request).unwrap();
    rig.script(
        SCRIPT,
        json!([
            {"emit": init()},
            {"emit": request},
            {"await_stdin": "control_response"},
            {"emit": result("done")},
        ]),
    );
    let (handle, mut rx) = rig.spawn().await;
    let seen = until(&mut rx, |e| {
        matches!(e, OrchEvent::PermissionRequested { .. })
    })
    .await;
    let Some(OrchEvent::PermissionRequested { request_id, .. }) = seen.last() else {
        unreachable!()
    };
    assert!(
        handle
            .reply_permission("no-such-request", true)
            .await
            .is_err()
    );
    handle.reply_permission(request_id, true).await.unwrap();
    until(&mut rx, is_turn_ended).await;
    handle.close().await;
    drain(&mut rx).await;

    let stdin = rig.log("stdin-claude.log");
    let reply: Value = serde_json::from_str(stdin[1]["line"].as_str().unwrap()).unwrap();
    let recorded: Value = serde_json::from_str(&fixture_lines("stdin_control.jsonl")[0]).unwrap();
    let mut want = recorded.clone();
    want["response"]["request_id"] = json!(request_id);
    assert_eq!(reply, want);
}

#[tokio::test]
async fn interrupt_in_band_reports_stopped_alive() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"on_interrupt": "ack"},
            {"emit": init()},
            {"emit": tool_use("toolu_01", "Bash")},
            {"await_stdin": "user"},
            {"emit": text("after the stop")},
            {"emit": result("resumed")},
        ]),
    );
    let (handle, mut rx) = rig.spawn().await;
    let mut events = until(&mut rx, is_tool_opened).await;
    let pid = rig.pid(0);
    handle.interrupt().await;
    handle.interrupt().await;
    events.extend(until(&mut rx, |e| matches!(e, OrchEvent::Stopped { .. })).await);
    assert_eq!(
        events.last(),
        Some(&OrchEvent::Stopped {
            train: TrainId(7),
            session_alive: true
        })
    );
    assert_eq!(count(&events, is_turn_ended), 0);
    assert!(
        alive(pid),
        "the session stays open after an in-band interrupt"
    );

    handle.send("Go on.").await.unwrap();
    let after = until(&mut rx, is_turn_ended).await;
    assert!(after.iter().any(|e| is_text(e, "after the stop")));
    handle.close().await;
    let rest = drain(&mut rx).await;
    assert_eq!(stopped(&after, true) + stopped(&rest, true), 0);
    assert_eq!(
        rest,
        [OrchEvent::Exited {
            train: TrainId(7),
            code: Some(0)
        }]
    );

    let stdin = rig.log("stdin-claude.log");
    assert!(
        stdin
            .iter()
            .all(|l| l["pid"].as_u64() == Some(u64::from(pid)))
    );
    let lines: Vec<Value> = stdin
        .iter()
        .map(|l| serde_json::from_str(l["line"].as_str().unwrap()).unwrap())
        .collect();
    let interrupts: Vec<&Value> = lines
        .iter()
        .filter(|l| l["type"] == "control_request")
        .collect();
    assert_eq!(
        interrupts.len(),
        1,
        "a second interrupt while one is pending is a no-op"
    );
    assert_eq!(interrupts[0]["request"], json!({"subtype":"interrupt"}));
    assert!(interrupts[0]["request_id"].is_string());
    assert_eq!(lines.last().unwrap()["message"]["content"], "Go on.");
}

/// Owner ruling 2026-12-21: an interrupt that lands after the turn's `result` does nothing to
/// the process (no control request, no SIGINT); it is reported as Stopped with the session
/// alive, and the next message runs as a turn.
#[tokio::test]
async fn interrupt_after_the_turn_ended_is_a_no_op() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"on_interrupt": "ignore"},
            {"emit": init()},
            {"emit": result("first")},
            {"await_stdin": "user"},
            {"emit": text("the redirect")},
            {"emit": result("second")},
        ]),
    );
    let (handle, mut rx) = rig.spawn().await;
    handle.set_grace(Grace {
        interrupt_ack: Duration::from_millis(200),
        ..Grace::default()
    });
    until(&mut rx, is_turn_ended).await;
    let pid = rig.pid(0);
    handle.interrupt().await;
    let events = until(&mut rx, |e| matches!(e, OrchEvent::Stopped { .. })).await;
    assert_eq!(
        events.last(),
        Some(&OrchEvent::Stopped {
            train: TrainId(7),
            session_alive: true
        })
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(alive(pid), "no SIGINT after the ack deadline");

    handle.send("Do this instead.").await.unwrap();
    let after = until(&mut rx, is_turn_ended).await;
    assert!(after.iter().any(|e| is_text(e, "the redirect")));
    handle.close().await;
    drain(&mut rx).await;
    let control = rig
        .log("stdin-claude.log")
        .iter()
        .filter(|l| {
            l["line"]
                .as_str()
                .is_some_and(|t| t.contains("control_request"))
        })
        .count();
    assert_eq!(control, 0, "no interrupt request was written");
}

#[tokio::test]
async fn interrupt_falls_back_to_sigint_without_ack() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"on_interrupt": "ignore"},
            {"emit": init()},
            {"emit": tool_use("toolu_01", "Bash")},
            {"await_stdin": "user"},
        ]),
    );
    let (handle, mut rx) = rig.spawn().await;
    handle.set_grace(Grace {
        interrupt_ack: Duration::from_millis(200),
        ..Grace::default()
    });
    until(&mut rx, is_tool_opened).await;
    let pid = rig.pid(0);
    handle.interrupt().await;
    let events = drain(&mut rx).await;
    assert_eq!(
        events,
        [OrchEvent::Stopped {
            train: TrainId(7),
            session_alive: false
        }]
    );
    assert!(!alive(pid));
    let fake = rig.fake_events();
    assert!(fake.contains(&"sigint".to_string()), "{fake:?}");
    assert!(
        fake.contains(&"result after sigint".to_string()),
        "{fake:?}"
    );
}

#[tokio::test]
async fn ack_without_result_falls_back_after_timeout() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"on_interrupt": "ack-only"},
            {"emit": init()},
            {"emit": tool_use("toolu_01", "Bash")},
            {"await_stdin": "user"},
        ]),
    );
    let (handle, mut rx) = rig.spawn().await;
    handle.set_grace(Grace {
        interrupt_ack: Duration::from_millis(200),
        ..Grace::default()
    });
    until(&mut rx, is_tool_opened).await;
    handle.interrupt().await;
    let events = drain(&mut rx).await;
    assert_eq!(
        events,
        [OrchEvent::Stopped {
            train: TrainId(7),
            session_alive: false
        }]
    );
    assert!(rig.fake_events().contains(&"sigint".to_string()));
}

#[tokio::test]
async fn result_before_ack_reports_single_stopped_dead() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"on_interrupt": "result-then-ack"},
            {"emit": init()},
            {"emit": tool_use("toolu_01", "Bash")},
            {"await_stdin": "user"},
        ]),
    );
    let (handle, mut rx) = rig.spawn().await;
    until(&mut rx, is_tool_opened).await;
    handle.interrupt().await;
    let events = drain(&mut rx).await;
    assert_eq!(
        events,
        [OrchEvent::Stopped {
            train: TrainId(7),
            session_alive: false
        }]
    );
    let fake = rig.fake_events();
    let acked = fake
        .iter()
        .position(|e| e == "acked")
        .expect("the late ack was sent");
    let sig = fake
        .iter()
        .position(|e| e == "sigint")
        .expect("SIGINT fallback");
    assert!(fake.iter().position(|e| e == "result before ack").unwrap() < acked);
    assert!(acked < sig, "{fake:?}");
    assert!(
        fake.contains(&"result after sigint".to_string()),
        "{fake:?}"
    );
}

#[tokio::test]
async fn cleared_closing_mark_restores_exit_reporting() {
    let rig = Rig::new();
    rig.script(SCRIPT, json!([{"emit": init()}, {"emit": result("idle")}]));

    let (handle, mut rx) = rig.spawn().await;
    until(&mut rx, is_turn_ended).await;
    handle.mark_closing_for_takeover();
    handle.clear_closing_for_takeover();
    handle.close().await;
    assert_eq!(
        drain(&mut rx).await,
        [OrchEvent::Exited {
            train: TrainId(7),
            code: Some(0)
        }]
    );

    let (handle, mut rx) = rig.spawn().await;
    until(&mut rx, is_turn_ended).await;
    handle.mark_closing_for_takeover();
    assert_eq!(handle.shutdown(false).await.unwrap(), Some(0));
    assert_eq!(
        drain(&mut rx).await,
        [],
        "a take-over exit is the orchestrator's TakenOver"
    );
}

#[tokio::test]
async fn shutdown_escalates_until_exit() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"emit": init()},
            {"ignore": ["stdin_eof", "sigint"]},
            {"emit": text("ready")},
        ]),
    );
    let (handle, mut rx) = rig.spawn().await;
    handle.set_grace(Grace {
        close: Duration::from_millis(800),
        sigint: Duration::from_millis(800),
        ..Grace::default()
    });
    until(&mut rx, |e| is_text(e, "ready")).await;
    let pid = rig.pid(0);
    handle.mark_closing_for_takeover();
    let code = handle.shutdown(false).await.unwrap();
    assert_eq!(code, None, "only SIGKILL ends it");
    assert!(!alive(pid), "shutdown returns only after the pid is reaped");
    let fake = rig.fake_events();
    let eof = fake
        .iter()
        .position(|e| e == "eof ignored")
        .expect("stdin closed first");
    let sig = fake
        .iter()
        .position(|e| e == "sigint ignored")
        .expect("then SIGINT");
    assert!(eof < sig, "{fake:?}");
    assert_eq!(drain(&mut rx).await, []);
    assert_eq!(
        handle.shutdown(true).await.unwrap(),
        None,
        "an exited process returns at once"
    );
}

#[tokio::test]
async fn shutdown_force_skips_stdin_close() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([{"emit": init()}, {"ignore": ["stdin_eof"]}, {"emit": text("ready")}]),
    );
    let (handle, mut rx) = rig.spawn().await;
    handle.set_grace(Grace {
        close: Duration::from_secs(600),
        ..Grace::default()
    });
    until(&mut rx, |e| is_text(e, "ready")).await;
    assert_eq!(handle.shutdown(true).await.unwrap(), Some(0));
    assert!(!rig.fake_events().iter().any(|e| e == "eof ignored"));
    assert_eq!(
        drain(&mut rx).await,
        [OrchEvent::Exited {
            train: TrainId(7),
            code: Some(0)
        }]
    );
}

#[tokio::test]
async fn shutdown_failure_hook_leaves_the_process() {
    let rig = Rig::new();
    rig.script(SCRIPT, json!([{"emit": init()}, {"emit": text("ready")}]));
    let (handle, mut rx) = rig.spawn().await;
    until(&mut rx, |e| is_text(e, "ready")).await;
    handle.fail_next_shutdown();
    assert!(handle.shutdown(true).await.is_err());
    assert!(alive(rig.pid(0)));
    assert_eq!(handle.shutdown(true).await.unwrap(), Some(0));
}

#[tokio::test]
async fn dropping_handle_kills_child() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"emit": init()},
            {"ignore": ["stdin_eof", "sigint"]},
            {"run": ["/bin/sleep", "600"], "background": true},
            {"emit": text("ready")},
        ]),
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
            train: TrainId(7),
            code: None
        }]
    );
    assert!(!alive(pid));
}

#[tokio::test]
async fn fake_planner_mode() {
    let rig = Rig::new();
    let planned = fixture_lines("planner.jsonl").remove(0);
    rig.script(
        "planner",
        json!([{"emit": serde_json::from_str::<Value>(&planned).unwrap()}, {"exit": 0}]),
    );
    let mut child = tokio::process::Command::new(rig.bin_dir.join("claude"))
        .args([
            "-p",
            "--output-format",
            "json",
            "--json-schema",
            "{}",
            "--permission-mode",
            "plan",
            "--session-id",
            SID,
        ])
        .current_dir(&rig.worktree)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin
        .write_all(b"pelhaim-project: dispatch\nPlan the goal.\n")
        .await
        .unwrap();
    drop(stdin);
    let mut out = String::new();
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut out)
        .await
        .unwrap();
    assert!(child.wait().await.unwrap().success());
    let got: Value = serde_json::from_str(out.trim()).unwrap();
    let want: Value = serde_json::from_str(&planned).unwrap();
    assert_eq!(got, want);
    assert!(got["structured_output"].is_object() || got["result"].is_string());
    let argv = rig.log("argv-claude.log");
    assert!(
        argv[0]["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a == "--json-schema")
    );
    let stdin = rig.log("stdin-claude.log");
    assert_eq!(stdin[0]["line"], "pelhaim-project: dispatch");
}

#[test]
fn mcp_config_file_shape() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("mcp");
    let path =
        write_mcp_config(&dir, Path::new("/tmp/pelhaim-w/bin/pelhaim"), "s1", false).unwrap();
    assert_eq!(path, dir.join("mcp-s1.json"));
    let got: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let recorded: Value =
        serde_json::from_slice(&fs::read(fixture("mcp_config.json")).unwrap()).unwrap();
    assert_eq!(got, recorded);

    let parked = write_mcp_config(&dir, Path::new("/x/pelhaim"), "step-2", true).unwrap();
    let got: Value = serde_json::from_slice(&fs::read(parked).unwrap()).unwrap();
    assert_eq!(
        got["mcpServers"]["pelhaim"]["args"],
        json!(["mcp-step", "--station", "step-2", "--park"])
    );
    assert_eq!(got["mcpServers"]["pelhaim"]["command"], "/x/pelhaim");

    for bad in ["", "../x", "a/b", "S1", "s 1"] {
        let err = write_mcp_config(&dir, Path::new("/x/pelhaim"), bad, false).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
    }
    let names: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2, "no temp files left behind: {names:?}");
}

/// Review finding F (2026-12-21): a long or multi-line command reaches the alert whole.
#[test]
fn permission_summary_keeps_the_whole_command() {
    let long = format!("echo start && {} && echo TAIL_END", "true".repeat(100));
    let multi = "cat <<EOF > x\nline two\nEOF";
    for (cmd, want) in [(long.as_str(), long.clone()), (multi, multi.to_string())] {
        let lines: Vec<String> = fixture_lines("permission.jsonl")
            .into_iter()
            .map(|l| {
                let mut v: Value = serde_json::from_str(&l).unwrap();
                if v["request"]["input"]["command"].is_string() {
                    v["request"]["input"]["command"] = Value::String(cmd.into());
                }
                v.to_string()
            })
            .collect();
        let (events, _) = parse(TrainId(5), "s1", &lines);
        let got = events
            .iter()
            .find_map(|e| match e {
                OrchEvent::PermissionRequested { input_summary, .. } => Some(input_summary.clone()),
                _ => None,
            })
            .expect("a permission request");
        assert_eq!(got, want);
    }
}

/// Owner ruling 2026-12-21: the `request_push` tool call is the train's push request.
#[test]
fn parser_reads_request_push_tool_use() {
    let line = serde_json::json!({
        "type": "assistant",
        "parent_tool_use_id": null,
        "message": {"role": "assistant", "content": [{
            "type": "tool_use", "id": "toolu_rp", "name": "mcp__pelhaim__request_push",
            "input": {"reason": "reviewer asked"}
        }]}
    })
    .to_string();
    let (events, _) = parse(TrainId(5), "s1", &[line]);
    assert!(
        events.iter().any(|e| matches!(
            e,
            OrchEvent::Signal {
                signal: pelhaim_core::Signal::RequestPush { reason },
                ..
            } if reason == "reviewer asked"
        )),
        "{events:?}"
    );
}

/// Owner ruling 2026-12-21: a tool result carrying the block's mark is reported.
#[test]
fn parser_reports_a_blocked_push() {
    let rec = |content: serde_json::Value| {
        serde_json::json!({"type":"user","message":{"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_1","content":content}]}})
        .to_string()
    };
    for c in [
        serde_json::json!("fatal: '/dev/null/pelhaim-push-blocked/x' does not appear"),
        serde_json::json!([{"type":"text","text":"pelhaim-push-blocked: gh is not available"}]),
    ] {
        let (events, _) = parse(TrainId(5), "s1", &[rec(c)]);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, OrchEvent::PushBlocked { train } if *train == TrainId(5))),
            "{events:?}"
        );
    }
    let (events, _) = parse(TrainId(5), "s1", &[rec(serde_json::json!("all good"))]);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OrchEvent::PushBlocked { .. }))
    );
}

/// M3c: a launched train's `TodoWrite` is its checklist, as in an observed transcript.
#[test]
fn todowrite_in_stream_emits_checklist() {
    let line = json!({"type":"assistant","parent_tool_use_id":null,"message":{"role":"assistant","content":[
        {"type":"tool_use","id":"tu_1","name":"TodoWrite","input":{"todos":[
            {"content":"Write it","status":"in_progress","activeForm":"Writing it"},
            {"content":"Test it","status":"pending","activeForm":"Testing it"}]}}]}})
    .to_string();
    let (events, _) = parse(TrainId(3), "s1", &[line]);
    let items = events
        .iter()
        .find_map(|e| match e {
            OrchEvent::Train {
                train: TrainId(3),
                event: Event::Checklist { items, .. },
            } => Some(items.clone()),
            _ => None,
        })
        .expect("a checklist");
    let texts: Vec<_> = items.iter().map(|i| i.text.as_str()).collect();
    assert_eq!(texts, ["Write it", "Test it"]);
}

/// M3c Task 6: every stdout line goes to the conversation sink as received, with the key
/// chosen before spawn and the step's project.
#[tokio::test]
async fn sink_gets_stream_lines() {
    let rig = Rig::new();
    let lines = vec![init(), text("hello"), result("done")];
    let mut steps: Vec<Value> = lines.iter().map(|l| json!({"emit": l})).collect();
    steps.push(json!({"exit": 0}));
    rig.script(SCRIPT, Value::Array(steps));
    let (sink, mut got) = mpsc::channel(64);
    let (tx, mut rx) = mpsc::channel(256);
    let sp = spec(&rig.worktree);
    let handle = spawn_claude(&rig.launch(), &sp, SID, PROMPT, tx, Some(sink))
        .await
        .unwrap();
    while let Ok(Some(e)) = tokio::time::timeout(LIMIT, rx.recv()).await {
        if matches!(e, OrchEvent::Exited { .. }) {
            break;
        }
    }
    drop(handle);
    let mut saved = Vec::new();
    while let Ok(Some(l)) = tokio::time::timeout(LIMIT, got.recv()).await {
        saved.push(l);
    }
    let bodies: Vec<Value> = saved
        .iter()
        .map(|l| serde_json::from_slice(&l.line).unwrap())
        .collect();
    assert_eq!(bodies, lines);
    assert!(saved.iter().all(|l| l.key == Some(SessionKey::claude(SID))));
}
