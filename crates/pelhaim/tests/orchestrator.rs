//! The orchestrator against the fake CLIs (`pelhaim-fakes`), a tempdir repository with a
//! bare `origin` beside it, git through a wrapper that pins `HOME` and the global config,
//! a recorder standing in for the take-over terminal and a temp data dir. No real
//! `claude`, `codex`, `gh`, terminal or editor ever runs.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Stdio};
use std::time::{Duration, Instant};

use clap::Parser;
use pelhaim::cli::{Cli, Cmd, ToolArg};
use pelhaim::config::{Config, DurationStr, Mode, ProjectEntry, Rule};
use pelhaim::env::MapEnv;
use pelhaim::keep_awake::Holder;
use pelhaim::orchestrator::Orchestrator;
use pelhaim::run::{BoardMode, preflight, start_board_engine};
use pelhaim_adapters::launch::Grace;
use pelhaim_core::{
    AlertKind, Command, Event, Input, Job, LaunchSpec, OrchEvent, Plan, PlanId, PlanRequest,
    PlanStatus, PlanStep, SessionKey, StationId, Tool, TrainId,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

/// A guard against a hung test, never a synchronisation point.
const LIMIT: Duration = Duration::from_secs(30);
const SCRIPT: &str = "migrate-the-schema";

fn write_exec(p: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    // Written under another name and copied into place: a sibling test thread that forks
    // while the file is open for writing would otherwise make exec fail (ETXTBSY).
    let src = p.with_extension("src");
    std::fs::write(&src, body).unwrap();
    assert!(
        StdCommand::new("cp")
            .arg(&src)
            .arg(p)
            .status()
            .unwrap()
            .success()
    );
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

fn real_git() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH");
    std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH")
}

fn alive(pid: u32) -> bool {
    StdCommand::new("/bin/kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + LIMIT;
    while !cond() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

struct Rig {
    tmp: TempDir,
    fake: PathBuf,
    bin: PathBuf,
    repo: PathBuf,
    data: PathBuf,
    home: PathBuf,
    cfg: Config,
}

impl Rig {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let fake = pelhaim_fakes::install(&root.join("fake"), &["claude", "codex", "gh"]);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let home = root.join("home");
        std::fs::create_dir_all(&home).unwrap();
        let gitconfig = root.join("gitconfig");
        std::fs::write(
            &gitconfig,
            "[user]\n\tname = Pelhaim Test\n\temail = pelhaim-test@example.invalid\n\
             [init]\n\tdefaultBranch = main\n[commit]\n\tgpgsign = false\n\
             [protocol]\n\tallow = never\n[protocol \"file\"]\n\tallow = always\n",
        )
        .unwrap();
        write_exec(
            &bin.join("git"),
            &format!(
                "#!/bin/sh\nHOME='{h}'; export HOME\nXDG_CONFIG_HOME='{h}/.config'; export XDG_CONFIG_HOME\n\
                 GIT_CONFIG_GLOBAL='{c}'; export GIT_CONFIG_GLOBAL\n\
                 GIT_CONFIG_NOSYSTEM=1; export GIT_CONFIG_NOSYSTEM\nexec '{g}' \"$@\"\n",
                h = home.display(),
                c = gitconfig.display(),
                g = real_git().display()
            ),
        );
        std::os::unix::fs::symlink(fake.join("gh"), bin.join("gh")).unwrap();
        write_exec(
            &bin.join("terminal"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}/terminal-argv.log'\n",
                root.display()
            ),
        );
        write_exec(&bin.join("editor"), "#!/bin/sh\nexit 0\n");

        let repo = root.join("proj");
        let origin = root.join("origin.git");
        std::fs::create_dir_all(&repo).unwrap();
        let rig_git = |dir: &Path, args: &[&str]| {
            let out = StdCommand::new(bin.join("git"))
                .arg("-C")
                .arg(dir)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        rig_git(&root, &["init", "-q", "--bare", origin.to_str().unwrap()]);
        rig_git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "initial\n").unwrap();
        std::fs::write(repo.join("CLAUDE.md"), "# proj notes\nRun cargo test.\n").unwrap();
        rig_git(&repo, &["add", "README.md", "CLAUDE.md"]);
        rig_git(&repo, &["commit", "-q", "-m", "initial"]);
        rig_git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        // `gh pr create --repo` comes from this URL; git's `insteadOf` sends pushes to the
        // local bare repo.
        rig_git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/demo/proj.git",
            ],
        );
        rig_git(
            &repo,
            &[
                "config",
                "--global",
                &format!("url.{}.insteadOf", origin.display()),
                "https://github.com/demo/proj.git",
            ],
        );

        let data = root.join("data");
        let mut cfg = Config::default();
        cfg.project.push(ProjectEntry {
            slug: "proj".into(),
            name: "Proj".into(),
            path: Some(repo.to_string_lossy().into_owned()),
            repo: None,
            order: 1,
            log_section: None,
            color: None,
            base_branch: "main".into(),
            check: None,
            check_env: Vec::new(),
            park_when_blocked: false,
        });
        cfg.launch.claude_bin = fake.join("claude").to_string_lossy().into_owned();
        cfg.launch.codex_bin = fake.join("codex").to_string_lossy().into_owned();
        cfg.launch.takeover_terminal = vec![bin.join("terminal").to_string_lossy().into_owned()];
        cfg.decision_log.path = root.join("DECISION-LOG.md").to_string_lossy().into_owned();
        cfg.observe.claude_home = Some(root.join("claude-home").to_string_lossy().into_owned());
        cfg.observe.codex_home = Some(root.join("codex-home").to_string_lossy().into_owned());
        Rig {
            tmp,
            fake,
            bin,
            repo,
            data,
            home,
            cfg,
        }
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

    fn env(&self) -> MapEnv {
        let path = format!("{}:/usr/bin:/bin", self.bin.display());
        MapEnv::new(&self.home)
            .with("PELHAIM_DATA_DIR", self.data.to_str().unwrap())
            .with("PATH", &path)
            .with("VISUAL", self.bin.join("editor").to_str().unwrap())
            .with("SHELL", "/bin/sh")
    }

    fn script(&self, name: &str, steps: Value) {
        std::fs::write(
            self.fake.join("scripts").join(format!("{name}.json")),
            serde_json::to_vec(&steps).unwrap(),
        )
        .unwrap();
    }

    fn log(&self, name: &str) -> Vec<Value> {
        std::fs::read_to_string(self.fake.join(name))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn fake_events(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.fake.join(format!("events-{name}.log")))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn terminal_argv(&self) -> Vec<String> {
        std::fs::read_to_string(self.root().join("terminal-argv.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// A plain directory standing in for a prepared worktree.
    fn worktree(&self, leaf: &str) -> PathBuf {
        let w = self.root().join("wt").join(leaf);
        std::fs::create_dir_all(&w).unwrap();
        w
    }

    fn orchestrator(&self, rt: &tokio::runtime::Runtime) -> (Orchestrator, mpsc::Receiver<Input>) {
        self.orchestrator_with(&self.cfg, rt)
    }

    fn orchestrator_with(
        &self,
        cfg: &Config,
        rt: &tokio::runtime::Runtime,
    ) -> (Orchestrator, mpsc::Receiver<Input>) {
        let (tx, rx) = mpsc::channel(1024);
        let mut o = Orchestrator::new(
            cfg,
            &self.env(),
            PathBuf::from("/nonexistent/pelhaim"),
            tx,
            rt.handle().clone(),
        );
        o.set_grace(Grace {
            close: Duration::from_millis(500),
            sigint: Duration::from_millis(500),
            interrupt_ack: Duration::from_millis(500),
            drain: Duration::from_millis(500),
        });
        o.set_edit_poll(Duration::from_millis(20));
        (o, rx)
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn next(rt: &tokio::runtime::Runtime, rx: &mut mpsc::Receiver<Input>) -> OrchEvent {
    match rt
        .block_on(async { tokio::time::timeout(LIMIT, rx.recv()).await })
        .expect("no orchestrator event in time")
        .expect("channel closed")
    {
        Input::Orch(o) => o,
        other => panic!("not an orchestrator event: {other:?}"),
    }
}

/// Receives until `pred` matches, returning everything seen including the match.
fn until(
    rt: &tokio::runtime::Runtime,
    rx: &mut mpsc::Receiver<Input>,
    pred: impl Fn(&OrchEvent) -> bool,
) -> Vec<OrchEvent> {
    let mut seen = Vec::new();
    loop {
        let e = next(rt, rx);
        let done = pred(&e);
        seen.push(e);
        if done {
            return seen;
        }
    }
}

fn is_turn_ended(e: &OrchEvent) -> bool {
    matches!(e, OrchEvent::TurnEnded { .. })
}

fn is_exit_or_stop(e: &OrchEvent) -> bool {
    matches!(e, OrchEvent::Exited { .. } | OrchEvent::Stopped { .. })
}

fn step(id: &str, title: &str, tool: Tool) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: title.into(),
        detail: "Do the thing.".into(),
        depends_on: Vec::new(),
        tool,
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

fn spec(rig: &Rig, train: u32, tool: Tool) -> LaunchSpec {
    let leaf = format!("schema-{train}");
    LaunchSpec {
        train: TrainId(train),
        station: StationId(train),
        tool,
        project: "proj".into(),
        step: step("schema", "Migrate the schema", tool),
        goal: "Ship the board".into(),
        base_branch: "main".into(),
        worktree: rig.worktree(&leaf),
        train_number: 40 + train as u16,
        resume: None,
        park_allowed: false,
        feedback: None,
    }
}

fn init(sid: &str) -> Value {
    json!({"type":"system","subtype":"init","session_id":sid})
}

fn text(t: &str) -> Value {
    json!({"type":"assistant","parent_tool_use_id":null,"message":{"role":"assistant","content":[
        {"type":"text","text":t}]}})
}

fn tool_use(id: &str) -> Value {
    json!({"type":"assistant","parent_tool_use_id":null,"message":{"role":"assistant","content":[
        {"type":"tool_use","id":id,"name":"Bash","input":{"command":"sleep 20"}}]}})
}

fn result(t: &str) -> Value {
    json!({"type":"result","subtype":"success","is_error":false,"result":t})
}

fn wire_step(id: &str, title: &str) -> Value {
    json!({"id": id, "title": title, "detail": "Do it.", "depends_on": [], "tool": "claude",
           "estimate_hours": 1.0, "design": false, "security": false, "signoff": [],
           "acceptance": [{"command": ["cargo", "test"]}]})
}

fn planner_script(rig: &Rig, structured: Value) {
    rig.script(
        "planner",
        json!([
            {"emit": {"type":"result","subtype":"success","is_error":false,
                      "structured_output": structured}},
            {"exit": 0}
        ]),
    );
}

fn plan_job(id: u32) -> Job {
    Job::Plan(PlanRequest {
        id,
        project: "proj".into(),
        goal: "Add a sub function".into(),
        revise: None,
    })
}

fn launched_pid(rig: &Rig, name: &str, n: usize) -> u32 {
    rig.log(&format!("argv-{name}.log"))[n]["pid"]
        .as_u64()
        .unwrap() as u32
}

#[test]
fn planner_job_claims_then_drafts() {
    let rig = Rig::new();
    planner_script(
        &rig,
        json!({"steps": [wire_step("a", "Add the sub function")]}),
    );
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    o.run(plan_job(1));

    let OrchEvent::PlannerStarted { req: 1, key } = next(&rt, &mut rx) else {
        panic!("PlannerStarted must come first");
    };
    match next(&rt, &mut rx) {
        OrchEvent::PlanDrafted { req: 1, steps } => {
            assert_eq!(steps.len(), 1);
            assert_eq!(steps[0].id, "a");
            assert_eq!(steps[0].estimate_hours, Some(1.0));
        }
        other => panic!("{other:?}"),
    }
    let argv = rig.log("argv-claude.log");
    assert_eq!(argv.len(), 1);
    let args: Vec<String> = serde_json::from_value(argv[0]["argv"].clone()).unwrap();
    let sid = &args[args.iter().position(|a| a == "--session-id").unwrap() + 1];
    assert_eq!(key, SessionKey::claude(sid));
    assert!(uuid::Uuid::parse_str(sid).is_ok(), "{sid}");
    for pair in [
        ["-p", "--output-format"],
        ["--output-format", "json"],
        ["--permission-mode", "plan"],
    ] {
        assert!(args.windows(2).any(|w| w == pair), "{pair:?} in {args:?}");
    }
    let schema = &args[args.iter().position(|a| a == "--json-schema").unwrap() + 1];
    assert_eq!(schema, pelhaim::prompts::PLAN_SCHEMA);
    assert_eq!(
        Path::new(argv[0]["cwd"].as_str().unwrap())
            .canonicalize()
            .unwrap(),
        rig.repo.canonicalize().unwrap()
    );
    let stdin = rig.log("stdin-claude.log");
    assert_eq!(stdin[0]["line"], "pelhaim-project: dispatch");
    assert!(
        stdin.iter().any(|l| l["line"] == "# proj notes"),
        "the project's CLAUDE.md is in the prompt"
    );

    // A result without a usable plan is a failure, never an empty draft.
    planner_script(&rig, json!({"steps": [{"id": "a"}]}));
    o.run(plan_job(2));
    assert!(matches!(
        next(&rt, &mut rx),
        OrchEvent::PlannerStarted { req: 2, .. }
    ));
    match next(&rt, &mut rx) {
        OrchEvent::PlannerFailed { req: 2, reason } => {
            assert!(reason.contains("title"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// Owner, 2026-12-21: a planner still running at `planner_timeout` is killed with its
/// process group and its request fails, which takes it off DISPATCH.
#[test]
fn hung_planner_is_killed_at_its_limit_and_fails() {
    let rig = Rig::new();
    let root = rig.root();
    rig.script(
        "planner",
        json!([
            {"run": ["/bin/sh", "-c", format!("echo $$ > '{}/planner-bg.pid'; exec /bin/sleep 600", root.display())],
             "background": true},
            {"await_file": "never"}
        ]),
    );
    // macOS may stall a new script's first exec to scan it, which under a loaded test run
    // can outlast the limit before the planner has started its child.
    let _ = StdCommand::new(rig.fake.join("claude"))
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let warm_runs = rig.log("argv-claude.log").len();
    let mut cfg = rig.cfg.clone();
    cfg.launch.planner_timeout = DurationStr(Duration::from_secs(3));
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator_with(&cfg, &rt);
    o.run(plan_job(1));

    assert!(matches!(
        next(&rt, &mut rx),
        OrchEvent::PlannerStarted { req: 1, .. }
    ));
    match next(&rt, &mut rx) {
        OrchEvent::PlannerFailed { req: 1, reason } => {
            assert_eq!(reason, "timed out after 3s");
        }
        other => panic!("{other:?}"),
    }
    let bg: u32 = std::fs::read_to_string(root.join("planner-bg.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let pids = [launched_pid(&rig, "claude", warm_runs), bg];
    wait_until("the planner's group to die", || {
        pids.iter().all(|&p| !alive(p))
    });
}

#[test]
fn launch_job_sends_launched_before_any_train_event() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([{"emit": init("x")}, {"emit": text("working")}, {"emit": result("done")}]),
    );
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let claude = spec(&rig, 1, Tool::Claude);
    o.run(Job::Launch(claude.clone()));
    let events = until(&rt, &mut rx, is_turn_ended);
    let OrchEvent::Launched {
        train: TrainId(1),
        key: Some(key),
    } = &events[0]
    else {
        panic!("Launched must come first: {events:?}");
    };
    assert!(
        events[1..]
            .iter()
            .all(|e| !matches!(e, OrchEvent::Launched { .. }))
    );
    let argv = rig.log("argv-claude.log");
    let args: Vec<String> = serde_json::from_value(argv[0]["argv"].clone()).unwrap();
    let sid = &args[args.iter().position(|a| a == "--session-id").unwrap() + 1];
    assert_eq!(key, &SessionKey::claude(sid));
    assert!(uuid::Uuid::parse_str(sid).is_ok());
    // Permission argv comes from the policy (auto mode by default).
    assert!(args.windows(2).any(|w| w == ["--permission-mode", "auto"]));
    assert!(!args.iter().any(|a| a.contains("dangerously")));
    let stdin = rig.log("stdin-claude.log");
    let first: Value = serde_json::from_str(stdin[0]["line"].as_str().unwrap()).unwrap();
    assert_eq!(
        first["message"]["content"],
        pelhaim::prompts::train_prompt(&claude)
    );

    rig.script(
        SCRIPT,
        json!([
            {"emit": {"type":"thread.started","thread_id":"00000000-0000-4000-8000-0000000000c1"}},
            {"emit": {"type":"turn.started"}},
            {"emit": {"type":"turn.completed","usage":{}}},
            {"exit": 0}
        ]),
    );
    o.run(Job::Launch(spec(&rig, 2, Tool::Codex)));
    let events = until(&rt, &mut rx, |e| {
        matches!(
            e,
            OrchEvent::ThreadKnown {
                train: TrainId(2),
                ..
            }
        )
    });
    let mine: Vec<&OrchEvent> = events
        .iter()
        .filter(|e| match e {
            OrchEvent::Launched { train, .. } | OrchEvent::ThreadKnown { train, .. } => {
                *train == TrainId(2)
            }
            OrchEvent::Train { train, .. } => *train == TrainId(2),
            _ => false,
        })
        .collect();
    assert_eq!(
        mine[0],
        &OrchEvent::Launched {
            train: TrainId(2),
            key: None
        }
    );
    let codex = rig.log("argv-codex.log");
    let args: Vec<String> = serde_json::from_value(codex[0]["argv"].clone()).unwrap();
    assert!(args.contains(&"--approve-for-me".to_string()), "{args:?}");
}

#[test]
fn launch_refused_by_policy_fails_without_spawning() {
    let rig = Rig::new();
    let mut cfg = rig.cfg.clone();
    cfg.approval.worktree_write = Rule::Deny;
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator_with(&cfg, &rt);
    o.run(Job::Launch(spec(&rig, 1, Tool::Claude)));
    match next(&rt, &mut rx) {
        OrchEvent::JobFailed {
            train: Some(TrainId(1)),
            reason,
            ..
        } => assert!(reason.contains("worktree_write"), "{reason}"),
        other => panic!("{other:?}"),
    }
    assert!(rig.log("argv-claude.log").is_empty(), "nothing spawned");
}

#[test]
fn job_without_a_handle_fails_cleanly() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let train = TrainId(9);
    for job in [
        Job::Send {
            train,
            text: "hello".into(),
            redirect: false,
        },
        Job::TakeOver {
            train,
            force: false,
        },
        Job::ReplyPermission {
            train,
            request_id: "r1".into(),
            allow: true,
        },
    ] {
        o.run(job);
        assert!(
            matches!(next(&rt, &mut rx), OrchEvent::JobFailed { .. }),
            "a job for a train with no process reports JobFailed"
        );
    }
    // Owner ruling 2026-12-22: Stop is the exception, see a_stop_without_a_process_reports_nothing_to_stop.
    o.run(Job::Stop { train });
    assert_eq!(next(&rt, &mut rx), OrchEvent::NothingToStop { train });
    assert!(rig.terminal_argv().is_empty());
}

#[test]
fn dropping_orchestrator_kills_children() {
    let rig = Rig::new();
    let root = rig.root();
    rig.script(
        SCRIPT,
        json!([
            {"emit": init("x")},
            {"ignore": ["stdin_eof", "sigint"]},
            {"run": ["/bin/sh", "-c", format!("echo $$ > '{}/bg.pid'; exec /bin/sleep 600", root.display())],
             "background": true},
            {"emit": text("ready")},
        ]),
    );
    rig.script("planner", json!([{"await_file": "never"}]));
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let train = spec(&rig, 1, Tool::Claude);
    o.run(Job::Launch(train.clone()));
    until(
        &rt,
        &mut rx,
        |e| matches!(e, OrchEvent::Train { event: Event::TranscriptTail { line, .. }, .. } if line == "ready"),
    );
    o.run(plan_job(1));
    until(&rt, &mut rx, |e| {
        matches!(e, OrchEvent::PlannerStarted { .. })
    });
    o.run(Job::RunChecks {
        station: StationId(1),
        worktree: train.worktree.clone(),
        project: "proj".into(),
        base: "main".into(),
        checks: vec![s(&[
            "/bin/sh",
            "-c",
            &format!(
                "echo $$ > '{}/check.pid'; exec /bin/sleep 600",
                root.display()
            ),
        ])],
        attempt: 1,
    });
    let read_pid = |f: &str| -> Option<u32> {
        std::fs::read_to_string(root.join(f))
            .ok()
            .and_then(|s| s.trim().parse().ok())
    };
    wait_until("the background child", || read_pid("bg.pid").is_some());
    wait_until("the check", || read_pid("check.pid").is_some());
    wait_until("the planner", || rig.log("argv-claude.log").len() == 2);
    let mut pids = vec![
        launched_pid(&rig, "claude", 0),
        launched_pid(&rig, "claude", 1),
        read_pid("bg.pid").unwrap(),
        read_pid("check.pid").unwrap(),
    ];
    pids.sort_unstable();
    for &pid in &pids {
        assert!(alive(pid), "{pid} runs before the drop");
    }

    drop(o);
    wait_until("every child to die", || pids.iter().all(|&p| !alive(p)));
    drop(rx);
    rt.shutdown_timeout(Duration::from_secs(5));
}

#[test]
fn take_over_opens_terminal_with_resume_script_and_reports_taken_over() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([{"emit": init("x")}, {"emit": result("idle")}]),
    );
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let l = spec(&rig, 1, Tool::Claude);
    o.run(Job::Launch(l.clone()));
    let events = until(&rt, &mut rx, is_turn_ended);
    let OrchEvent::Launched { key: Some(key), .. } = &events[0] else {
        panic!("{events:?}");
    };
    let pid = launched_pid(&rig, "claude", 0);
    o.run(Job::TakeOver {
        train: TrainId(1),
        force: false,
    });
    let after = until(&rt, &mut rx, |e| matches!(e, OrchEvent::TakenOver { .. }));
    assert_eq!(
        after.last(),
        Some(&OrchEvent::TakenOver { train: TrainId(1) })
    );
    assert!(!after.iter().any(is_exit_or_stop), "{after:?}");
    assert!(!alive(pid));
    // The terminal is detached: TakenOver does not wait for it to run.
    wait_until("the terminal", || rig.terminal_argv().len() == 1);
    let term = rig.terminal_argv();
    let script = std::fs::read_to_string(&term[0]).unwrap();
    assert!(
        script.contains(&format!("cd '{}' || exit 1", l.worktree.display())),
        "{script}"
    );
    assert!(
        script.contains(&format!(
            "exec '{}' '--resume' '{}'",
            rig.cfg.launch.claude_bin,
            key.session_id()
        )),
        "{script}"
    );
    assert!(
        o.handle(TrainId(1)).is_none(),
        "pelhaim gave the session up"
    );

    // Codex: the script resumes the thread with `codex resume`.
    rig.script(
        SCRIPT,
        json!([
            {"emit": {"type":"thread.started","thread_id":"00000000-0000-4000-8000-0000000000c2"}},
            {"emit": {"type":"turn.started"}},
            {"emit": {"type":"turn.completed","usage":{}}},
            {"exit": 0}
        ]),
    );
    o.run(Job::Launch(spec(&rig, 2, Tool::Codex)));
    until(&rt, &mut rx, |e| {
        matches!(
            e,
            OrchEvent::Exited {
                train: TrainId(2),
                ..
            }
        )
    });
    o.run(Job::TakeOver {
        train: TrainId(2),
        force: true,
    });
    until(&rt, &mut rx, |e| {
        matches!(e, OrchEvent::TakenOver { train: TrainId(2) })
    });
    wait_until("the second terminal", || rig.terminal_argv().len() == 2);
    let term = rig.terminal_argv();
    let script = std::fs::read_to_string(&term[1]).unwrap();
    assert!(
        script.contains(&format!(
            "exec '{}' 'resume' '00000000-0000-4000-8000-0000000000c2'",
            rig.cfg.launch.codex_bin
        )),
        "{script}"
    );
}

#[test]
fn stop_reports_stopped_alive_without_exit() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"on_interrupt": "ack"},
            {"emit": init("x")},
            {"emit": tool_use("toolu_01")},
            {"await_stdin": "user"},
            {"emit": text("after the stop")},
            {"emit": result("resumed")},
        ]),
    );
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    o.run(Job::Launch(spec(&rig, 1, Tool::Claude)));
    until(&rt, &mut rx, |e| {
        matches!(
            e,
            OrchEvent::Train {
                event: Event::ToolOpened { .. },
                ..
            }
        )
    });
    let pid = launched_pid(&rig, "claude", 0);
    o.run(Job::Stop { train: TrainId(1) });
    let events = until(&rt, &mut rx, |e| matches!(e, OrchEvent::Stopped { .. }));
    assert_eq!(
        events.last(),
        Some(&OrchEvent::Stopped {
            train: TrainId(1),
            session_alive: true
        })
    );
    assert!(
        !events
            .iter()
            .any(|e| is_turn_ended(e) || matches!(e, OrchEvent::Exited { .. }))
    );
    assert!(
        alive(pid),
        "the Claude process stays up after an acked interrupt"
    );

    o.run(Job::Send {
        train: TrainId(1),
        text: "Go on.".into(),
        redirect: false,
    });
    let after = until(&rt, &mut rx, is_turn_ended);
    assert!(!after.iter().any(is_exit_or_stop), "{after:?}");
    let stdin = rig.log("stdin-claude.log");
    let last = stdin.last().unwrap();
    assert_eq!(
        last["pid"].as_u64(),
        Some(u64::from(pid)),
        "the same process"
    );
    let msg: Value = serde_json::from_str(last["line"].as_str().unwrap()).unwrap();
    assert_eq!(msg["message"]["content"], "Go on.");
}

#[test]
fn stop_without_ack_reports_stopped_dead() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"on_interrupt": "ignore"},
            {"emit": init("x")},
            {"emit": tool_use("toolu_01")},
            {"await_stdin": "user"},
        ]),
    );
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    o.run(Job::Launch(spec(&rig, 1, Tool::Claude)));
    until(&rt, &mut rx, |e| {
        matches!(
            e,
            OrchEvent::Train {
                event: Event::ToolOpened { .. },
                ..
            }
        )
    });
    let pid = launched_pid(&rig, "claude", 0);
    o.run(Job::Stop { train: TrainId(1) });
    // The supervisor reports Stopped as its very last event, so nothing can follow it.
    let events = until(&rt, &mut rx, |e| matches!(e, OrchEvent::Stopped { .. }));
    assert_eq!(
        events.last(),
        Some(&OrchEvent::Stopped {
            train: TrainId(1),
            session_alive: false
        })
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, OrchEvent::Stopped { .. }))
            .count(),
        1
    );
    assert!(
        !events
            .iter()
            .any(|e| is_turn_ended(e) || matches!(e, OrchEvent::Exited { .. }))
    );
    assert!(!alive(pid));
    assert!(
        rig.fake_events("claude")
            .contains(&"interrupt ignored".to_string())
    );
}

#[test]
fn take_over_shutdown_failure_clears_mark() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([{"emit": init("x")}, {"emit": result("idle")}]),
    );
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    o.run(Job::Launch(spec(&rig, 1, Tool::Claude)));
    until(&rt, &mut rx, is_turn_ended);
    let pid = launched_pid(&rig, "claude", 0);
    let handle = o.handle(TrainId(1)).expect("a live handle");
    handle.fail_next_shutdown();
    o.run(Job::TakeOver {
        train: TrainId(1),
        force: false,
    });
    match next(&rt, &mut rx) {
        OrchEvent::JobFailed { train: None, .. } => {}
        other => panic!("{other:?}"),
    }
    assert!(
        rig.terminal_argv().is_empty(),
        "no terminal after a failed shutdown"
    );
    assert!(alive(pid));
    rt.block_on(handle.close());
    assert_eq!(
        next(&rt, &mut rx),
        OrchEvent::Exited {
            train: TrainId(1),
            code: Some(0)
        },
        "the later exit is reported, not swallowed as a take-over"
    );
}

#[test]
fn take_over_waits_for_exit_before_terminal() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"emit": init("x")},
            {"ignore": ["stdin_eof", "sigint"]},
            {"emit": text("ready")},
        ]),
    );
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    o.run(Job::Launch(spec(&rig, 1, Tool::Claude)));
    until(
        &rt,
        &mut rx,
        |e| matches!(e, OrchEvent::Train { event: Event::TranscriptTail { line, .. }, .. } if line == "ready"),
    );
    let pid = launched_pid(&rig, "claude", 0);
    write_exec(
        &rig.bin.join("terminal"),
        &format!(
            "#!/bin/sh\nif /bin/kill -0 {pid} 2>/dev/null; then echo alive; else echo dead; fi \
             >> '{r}/terminal-saw.log'\nprintf '%s\\n' \"$@\" >> '{r}/terminal-argv.log'\n",
            r = rig.root().display()
        ),
    );
    o.run(Job::TakeOver {
        train: TrainId(1),
        force: false,
    });
    let events = until(&rt, &mut rx, |e| matches!(e, OrchEvent::TakenOver { .. }));
    assert!(!events.iter().any(is_exit_or_stop), "{events:?}");
    assert!(!alive(pid));
    let fake = rig.fake_events("claude");
    let eof = fake
        .iter()
        .position(|e| e == "eof ignored")
        .expect("stdin closed first");
    let sig = fake
        .iter()
        .position(|e| e == "sigint ignored")
        .expect("then SIGINT");
    assert!(eof < sig, "{fake:?}");
    wait_until("the terminal recorder", || rig.terminal_argv().len() == 1);
    assert_eq!(
        std::fs::read_to_string(rig.root().join("terminal-saw.log")).unwrap(),
        "dead\n",
        "the terminal opens only after the pid is reaped"
    );
}

fn draft() -> Plan {
    Plan {
        id: PlanId(3),
        project: "proj".into(),
        goal: "Add stations".into(),
        steps: vec![
            step("a", "Lay the groundwork", Tool::Claude),
            PlanStep {
                depends_on: vec!["a".into()],
                ..step("b", "Build the parser", Tool::Codex)
            },
        ],
        status: PlanStatus::Draft,
        revision: 1,
    }
}

#[test]
fn edit_plan_two_saves_apply() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let plan = draft();
    o.run(Job::EditPlan(plan.clone()));
    // The watcher takes its baseline before it opens the terminal.
    wait_until("the editor terminal", || rig.terminal_argv().len() == 1);
    let file = pelhaim::plan_file::plan_path(&rig.data, &plan).unwrap();
    let rendered = std::fs::read_to_string(&file).unwrap();
    assert_eq!(rendered, pelhaim::plan_file::render(&plan).unwrap());
    let script = std::fs::read_to_string(&rig.terminal_argv()[0]).unwrap();
    assert!(
        script.contains(&format!(
            "exec '{}' '{}'",
            rig.bin.join("editor").display(),
            file.display()
        )),
        "{script}"
    );

    let first = rendered.replace("Build the parser", "Build the lexer");
    std::fs::write(&file, &first).unwrap();
    match next(&rt, &mut rx) {
        OrchEvent::PlanEdited {
            plan: PlanId(3),
            revision: 1,
            steps,
        } => assert_eq!(steps[1].title, "Build the lexer"),
        other => panic!("{other:?}"),
    }
    std::fs::write(&file, first.replace("Build the lexer", "Build the tokens")).unwrap();
    match next(&rt, &mut rx) {
        OrchEvent::PlanEdited {
            plan: PlanId(3),
            revision: 2,
            steps,
        } => assert_eq!(steps[1].title, "Build the tokens"),
        other => panic!("{other:?}"),
    }
    std::fs::write(
        &file,
        first.replace("depends_on = [\"a\"]", "depends_on = [\"zz\"]"),
    )
    .unwrap();
    match next(&rt, &mut rx) {
        OrchEvent::PlanEditInvalid {
            plan: PlanId(3),
            errors,
        } => assert!(errors.iter().any(|(line, _)| line.is_some()), "{errors:?}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn observe_command_never_starts_orchestrator() {
    let rig = Rig::new();
    planner_script(
        &rig,
        json!({"steps": [wire_step("a", "Add the sub function")]}),
    );
    assert!(rig.cfg.launch_enabled());
    assert!(!BoardMode::Observe.orchestrates(&rig.cfg));
    assert!(BoardMode::Configured.orchestrates(&rig.cfg));
    let mut observe_only = rig.cfg.clone();
    observe_only.mode = vec![Mode::Observe];
    assert!(!BoardMode::Configured.orchestrates(&observe_only));

    let plan_goal = || {
        Input::Command(Command::PlanGoal {
            project: "proj".into(),
            goal: "Add a sub function".into(),
            at: chrono::Utc::now(),
        })
    };
    let failure_text = |snap: &pelhaim_core::Snapshot| {
        snap.alerts.iter().find_map(|a| match &a.kind {
            AlertKind::Failure { reason } => Some(reason.clone()),
            _ => None,
        })
    };
    let rt = runtime();
    let env = rig.env();
    let holder = || Holder::new(None, std::process::id(), false);
    let handle =
        start_board_engine(rt.handle(), &rig.cfg, &env, holder(), &BoardMode::Observe).unwrap();
    handle.send(plan_goal());
    wait_until("the refusal", || failure_text(&handle.snapshot()).is_some());
    assert!(
        failure_text(&handle.snapshot())
            .unwrap()
            .contains("launch mode is off")
    );
    assert!(rig.log("argv-claude.log").is_empty(), "no planner ran");
    drop(handle);

    // The same config without `observe` plans through the orchestrator.
    let handle = start_board_engine(
        rt.handle(),
        &rig.cfg,
        &env,
        holder(),
        &BoardMode::Configured,
    )
    .unwrap();
    handle.send(plan_goal());
    wait_until("the plan review", || {
        handle
            .snapshot()
            .alerts
            .iter()
            .any(|a| matches!(a.kind, AlertKind::PlanReview { .. }))
    });
    assert_eq!(rig.log("argv-claude.log").len(), 1);
    drop(handle);
    rt.shutdown_timeout(Duration::from_secs(5));
}

#[test]
fn cli_launch_errors_are_distinct() {
    let rig = Rig::new();
    let mut off = rig.cfg.clone();
    off.mode = vec![Mode::Observe];
    let mut no_path = rig.cfg.clone();
    no_path.project[0].path = None;
    let errors = [
        preflight(&off, "proj").unwrap_err(),
        preflight(&no_path, "proj").unwrap_err(),
        preflight(&rig.cfg, "elsewhere").unwrap_err(),
    ];
    assert!(errors[0].contains("launch mode is off"), "{}", errors[0]);
    assert!(errors[1].contains("add its path"), "{}", errors[1]);
    assert!(
        errors[2].contains("auto-created lines can't launch"),
        "{}",
        errors[2]
    );
    assert_ne!(errors[0], errors[1]);
    assert_ne!(errors[1], errors[2]);
    assert!(preflight(&rig.cfg, "proj").is_ok());
}

#[test]
fn cli_launch_estimate_parses_marker_syntax() {
    let c = Cli::try_parse_from([
        "pelhaim",
        "launch",
        "--project",
        "proj",
        "--estimate",
        "2h30m",
        "Fix the parser",
    ])
    .unwrap();
    assert_eq!(
        c.command,
        Some(Cmd::Launch {
            project: "proj".into(),
            tool: ToolArg::Claude,
            estimate: Some(9000),
            prompt: "Fix the parser".into(),
        })
    );
    let c = Cli::try_parse_from([
        "pelhaim",
        "launch",
        "--project",
        "proj",
        "--tool",
        "codex",
        "Fix it",
    ])
    .unwrap();
    assert!(matches!(
        c.command,
        Some(Cmd::Launch {
            tool: ToolArg::Codex,
            estimate: None,
            ..
        })
    ));
    let err = Cli::try_parse_from([
        "pelhaim",
        "launch",
        "--project",
        "proj",
        "--estimate",
        "soon",
        "Fix it",
    ])
    .unwrap_err();
    assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    let c = Cli::try_parse_from(["pelhaim", "plan", "--project", "proj", "Add stations"]).unwrap();
    assert_eq!(
        c.command,
        Some(Cmd::Plan {
            project: "proj".into(),
            goal: "Add stations".into()
        })
    );
    assert_eq!(
        BoardMode::from_cli(c.command),
        BoardMode::Plan {
            project: "proj".into(),
            goal: "Add stations".into()
        }
    );
}

impl Rig {
    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = StdCommand::new(self.bin.join("git"))
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }
}

/// The git jobs end to end on the temp repo: a worktree off the base, filled PR specs, and
/// the push and PR only from `PushAndOpenPrs` (which the engine emits only from an answered
/// GitApproval), never touching the base branch and never merging.
#[test]
fn git_jobs_prepare_fill_and_push_only_the_train_branch() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let origin = rig.root().join("origin.git");
    let main_before = rig.git(&rig.repo, &["rev-parse", "main"]);
    let req = pelhaim_core::WorktreeReq {
        station: StationId(1),
        project: "proj".into(),
        branch: "pelhaim/proj/a-41".into(),
        path_leaf: "a-41".into(),
        base: "main".into(),
        merge: Vec::new(),
    };
    o.run(Job::PrepareWorktree(req.clone()));
    let path = match next(&rt, &mut rx) {
        OrchEvent::WorktreeReady { station, path, .. } => {
            assert_eq!(station, StationId(1));
            path
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(path, rig.data.join("worktrees/proj/a-41"));
    std::fs::write(path.join("a.txt"), "a\n").unwrap();
    rig.git(&path, &["add", "a.txt"]);
    rig.git(&path, &["commit", "-q", "-m", "Lay the groundwork"]);

    o.run(Job::PrepareWorktree(req));
    assert!(
        matches!(next(&rt, &mut rx), OrchEvent::WorktreeFailed { .. }),
        "an existing branch is refused, never reused"
    );

    let pr = pelhaim_core::PrSpec {
        branch: "pelhaim/proj/a-41".into(),
        base: "main".into(),
        title: "Lay the groundwork".into(),
        body: "Summary".into(),
        commits: Vec::new(),
        diffstat: String::new(),
        head: String::new(),
        push_url: String::new(),
        open_pr: String::new(),
    };
    o.run(Job::FillPrs {
        alert_key: "git:1:0".into(),
        project: "proj".into(),
        prs: vec![pr],
    });
    let prs = match next(&rt, &mut rx) {
        OrchEvent::PrsFilled { alert_key, prs } => {
            assert_eq!(alert_key, "git:1:0");
            prs
        }
        other => panic!("{other:?}"),
    };
    assert_eq!(prs[0].commits.len(), 1);
    assert!(prs[0].commits[0].ends_with("Lay the groundwork"));
    assert!(!prs[0].diffstat.is_empty());
    assert!(
        rig.log("argv-gh.log").is_empty(),
        "nothing pushed before approval"
    );
    assert_eq!(rig.git(&origin, &["for-each-ref"]), "");

    let alert = pelhaim_core::AlertId("git:1:0".into());
    o.run(Job::PushAndOpenPrs {
        alert: alert.clone(),
        project: "proj".into(),
        prs: prs.clone(),
    });
    match next(&rt, &mut rx) {
        OrchEvent::PrsOpened { alert: a, urls } => {
            assert_eq!(a, alert);
            assert_eq!(urls.len(), 1);
        }
        other => panic!("{other:?}"),
    }
    let refs = rig.git(&origin, &["for-each-ref", "--format=%(refname)"]);
    assert_eq!(
        refs, "refs/heads/pelhaim/proj/a-41",
        "only the train branch"
    );
    assert_eq!(rig.git(&rig.repo, &["rev-parse", "main"]), main_before);
    let gh = rig.log("argv-gh.log");
    assert_eq!(gh.len(), 1);
    let args: Vec<String> = serde_json::from_value(gh[0]["argv"].clone()).unwrap();
    assert!(args.iter().any(|a| a == "--base=main"), "{args:?}");
    assert!(
        args.iter().any(|a| a == "--repo=github.com/demo/proj"),
        "{args:?}"
    );
    assert!(!args.iter().any(|a| a == "merge"), "{args:?}");

    // A push of the base branch itself is refused, and reported, never attempted.
    o.run(Job::PushAndOpenPrs {
        alert: alert.clone(),
        project: "proj".into(),
        prs: vec![pelhaim_core::PrSpec {
            branch: "main".into(),
            ..prs[0].clone()
        }],
    });
    assert!(matches!(next(&rt, &mut rx), OrchEvent::PushFailed { .. }));
    assert_eq!(rig.log("argv-gh.log").len(), 1);
}

/// Owner, 2026-12-21: a failed fill or refs check names its approval or station, so the
/// engine can offer Retry.
#[test]
fn failed_fill_and_refs_check_name_what_to_retry() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    o.run(Job::FillPrs {
        alert_key: "git:1:a".into(),
        project: "proj".into(),
        prs: vec![pelhaim_core::PrSpec {
            branch: "pelhaim/proj/missing-1".into(),
            base: "main".into(),
            title: "t".into(),
            body: "b".into(),
            commits: Vec::new(),
            diffstat: String::new(),
            head: String::new(),
            push_url: String::new(),
            open_pr: String::new(),
        }],
    });
    match next(&rt, &mut rx) {
        OrchEvent::PrsFillFailed { alert_key, reason } => {
            assert_eq!(alert_key, "git:1:a");
            assert!(reason.starts_with("git rev-parse: "), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    o.run(Job::VerifyRefs {
        station: StationId(4),
        project: "nope".into(),
        before: Default::default(),
    });
    match next(&rt, &mut rx) {
        OrchEvent::RefsCheckFailed { station, reason } => {
            assert_eq!(station, StationId(4));
            assert!(reason.contains("nope"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
}

/// Owner, 2026-12-21: a hung `gh` is killed at its limit and reported as a failed push, which
/// puts the approval back in the tray so approving again retries.
#[test]
fn hung_gh_is_killed_and_reported_as_a_failed_push() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let req = pelhaim_core::WorktreeReq {
        station: StationId(1),
        project: "proj".into(),
        branch: "pelhaim/proj/a-41".into(),
        path_leaf: "a-41".into(),
        base: "main".into(),
        merge: Vec::new(),
    };
    o.run(Job::PrepareWorktree(req));
    let OrchEvent::WorktreeReady { path, .. } = next(&rt, &mut rx) else {
        panic!("no worktree");
    };
    std::fs::write(path.join("a.txt"), "a\n").unwrap();
    rig.git(&path, &["add", "a.txt"]);
    rig.git(&path, &["commit", "-q", "-m", "Lay the groundwork"]);
    let head = rig.git(&path, &["rev-parse", "HEAD"]).trim().to_string();
    std::fs::remove_file(rig.bin.join("gh")).unwrap();
    let pid_file = rig.root().join("gh-sleeper");
    write_exec(
        &rig.bin.join("gh"),
        &format!(
            "#!/bin/sh\n[ \"$1\" = warm ] && exit 0\nsleep 30 & echo $! > '{}'\nwait\n",
            pid_file.display()
        ),
    );
    // macOS may stall a new script's first exec to scan it, which under a loaded test run
    // can outlast the limit before the script has written its pid.
    assert!(
        StdCommand::new(rig.bin.join("gh"))
            .arg("warm")
            .status()
            .unwrap()
            .success()
    );
    o.set_git_limits(pelhaim::git::GitLimits {
        push: Duration::from_secs(60),
        other: Duration::from_secs(2),
    });

    let alert = pelhaim_core::AlertId("git:1:0".into());
    o.run(Job::PushAndOpenPrs {
        alert: alert.clone(),
        project: "proj".into(),
        prs: vec![pelhaim_core::PrSpec {
            branch: "pelhaim/proj/a-41".into(),
            base: "main".into(),
            title: "Lay the groundwork".into(),
            body: "Summary".into(),
            commits: Vec::new(),
            diffstat: String::new(),
            head,
            push_url: rig.git(&rig.repo, &["remote", "get-url", "--push", "origin"]),
            open_pr: String::new(),
        }],
    });
    match next(&rt, &mut rx) {
        OrchEvent::PushFailed { alert: a, reason } => {
            assert_eq!(a, alert);
            assert_eq!(reason, "gh pr create: timed out after 2s");
        }
        other => panic!("{other:?}"),
    }
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    wait_until("the hung gh's group to die", || !alive(pid));
}

/// F32 retry of a station whose process is still up (it failed on an error event or on its
/// checks): the old process is stopped before the new one resumes the same session, and its
/// exit is never reported, so it cannot fail the relaunched station.
#[test]
fn relaunch_stops_the_old_process_without_reporting_it() {
    let rig = Rig::new();
    let thread = "00000000-0000-4000-8000-0000000000c3";
    rig.script(
        SCRIPT,
        json!([
            {"emit": {"type":"thread.started","thread_id":thread}},
            {"emit": {"type":"turn.started"}},
            {"await_file": "never"}
        ]),
    );
    rig.script(
        "resume-try-again",
        json!([
            {"emit": {"type":"thread.started","thread_id":thread}},
            {"emit": {"type":"turn.started"}},
            {"emit": {"type":"turn.completed","usage":{}}},
            {"exit": 0}
        ]),
    );
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let first = spec(&rig, 1, Tool::Codex);
    o.run(Job::Launch(first.clone()));
    until(&rt, &mut rx, |e| matches!(e, OrchEvent::ThreadKnown { .. }));
    let old = launched_pid(&rig, "codex", 0);
    o.run(Job::Launch(LaunchSpec {
        resume: Some(SessionKey(format!("codex:{thread}"))),
        feedback: Some("Try again".into()),
        ..first
    }));
    let events = until(&rt, &mut rx, |e| matches!(e, OrchEvent::Exited { .. }));
    assert_eq!(
        events.last(),
        Some(&OrchEvent::Exited {
            train: TrainId(1),
            code: Some(0)
        }),
        "only the new process's exit: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OrchEvent::Stopped { .. }))
    );
    assert!(!alive(old));
    let argv = rig.log("argv-codex.log");
    assert_eq!(argv.len(), 2);
    let args: Vec<String> = serde_json::from_value(argv[1]["argv"].clone()).unwrap();
    assert_eq!(args[..2], ["exec", "resume"]);
    assert_eq!(args.last().map(String::as_str), Some("Try again"));
}

/// Owner 2026-12-21: a Done station's agent is shut down through the staged shutdown
/// (stdin closed first), and the engine hears `ProcessEnded` once it is gone.
#[test]
fn end_process_closes_stdin_and_reports_process_ended() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"emit": init("x")},
            {"emit": text("done")},
            {"emit": result("done")},
        ]),
    );
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    o.run(Job::Launch(spec(&rig, 1, Tool::Claude)));
    until(&rt, &mut rx, is_turn_ended);
    let pid = launched_pid(&rig, "claude", 0);
    assert!(alive(pid), "Claude idles between turns");

    o.run(Job::EndProcess { train: TrainId(1) });
    let events = until(&rt, &mut rx, |e| {
        matches!(e, OrchEvent::ProcessEnded { .. })
    });
    assert_eq!(
        events.last(),
        Some(&OrchEvent::ProcessEnded { train: TrainId(1) })
    );
    assert!(
        events.contains(&OrchEvent::Exited {
            train: TrainId(1),
            code: Some(0)
        }),
        "a clean exit on stdin EOF: {events:?}"
    );
    assert!(!alive(pid));
    assert!(rig.fake_events("claude").iter().any(|e| e.contains("eof")));
    assert!(o.handle(TrainId(1)).is_none());

    // No process left: still reported, so the engine is never left waiting.
    o.run(Job::EndProcess { train: TrainId(1) });
    assert_eq!(
        next(&rt, &mut rx),
        OrchEvent::ProcessEnded { train: TrainId(1) }
    );
}

/// `[git].remove_worktrees`: the job removes a clean worktree and keeps its branch; a dirty
/// one is reported, never forced.
#[test]
fn remove_worktree_job_keeps_branch_and_never_forces() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let mut paths = Vec::new();
    for (n, leaf) in [(1, "a-41"), (2, "b-42")] {
        o.run(Job::PrepareWorktree(pelhaim_core::WorktreeReq {
            station: StationId(n),
            project: "proj".into(),
            branch: format!("pelhaim/proj/{leaf}"),
            path_leaf: leaf.into(),
            base: "main".into(),
            merge: Vec::new(),
        }));
        match next(&rt, &mut rx) {
            OrchEvent::WorktreeReady { path, .. } => paths.push(path),
            other => panic!("{other:?}"),
        }
    }
    let job = |step: &str, path: &PathBuf| Job::RemoveWorktree {
        plan: PlanId(1),
        step: step.into(),
        project: "proj".into(),
        path: path.clone(),
    };

    o.run(job("a", &paths[0]));
    assert_eq!(
        next(&rt, &mut rx),
        OrchEvent::WorktreeRemoved {
            plan: PlanId(1),
            step: "a".into()
        }
    );
    assert!(!paths[0].exists());
    assert_eq!(
        rig.git(&rig.repo, &["branch", "--list", "pelhaim/proj/a-41"]),
        "pelhaim/proj/a-41"
    );

    std::fs::write(paths[1].join("scratch.txt"), "unsaved\n").unwrap();
    o.run(job("b", &paths[1]));
    match next(&rt, &mut rx) {
        OrchEvent::WorktreeRemoveFailed { plan, step, reason } => {
            assert_eq!((plan, step.as_str()), (PlanId(1), "b"));
            assert!(reason.contains("git worktree remove"), "{reason}");
        }
        other => panic!("{other:?}"),
    }
    assert!(paths[1].join("scratch.txt").exists(), "never forced");
}

/// Owner ruling 2026-12-21 (finding A): a train cannot push or open a pull request by itself,
/// whatever form the command takes, while pelhaim's own approved push still works.
#[test]
fn trains_cannot_push_or_publish_but_an_approved_push_still_does() {
    for tool in [Tool::Claude, Tool::Codex] {
        let rig = Rig::new();
        let rt = runtime();
        let (mut o, mut rx) = rig.orchestrator(&rt);
        let branch = format!("pelhaim/proj/schema-{}", 50);
        o.run(Job::PrepareWorktree(pelhaim_core::WorktreeReq {
            station: StationId(1),
            project: "proj".into(),
            branch: branch.clone(),
            path_leaf: "schema-50".into(),
            base: "main".into(),
            merge: Vec::new(),
        }));
        let OrchEvent::WorktreeReady { path, .. } = next(&rt, &mut rx) else {
            panic!("no worktree");
        };
        std::fs::write(path.join("a.txt"), "a\n").unwrap();
        rig.git(&path, &["add", "a.txt"]);
        rig.git(&path, &["commit", "-q", "-m", "Migrate the schema"]);
        let origin = rig.root().join("origin.git");
        // A remote with its own push URL, which `pushInsteadOf` alone would not rewrite.
        rig.git(
            &rig.repo,
            &["remote", "add", "mirror", "https://example.invalid/m.git"],
        );
        rig.git(
            &rig.repo,
            &["config", "remote.mirror.pushurl", origin.to_str().unwrap()],
        );

        let out = rig.root().join(format!("attempts-{tool:?}.log"));
        let o_path = origin.display().to_string();
        let attempts = [
            "git push origin HEAD:refs/heads/x1".to_string(),
            "git -C . push origin HEAD:refs/heads/x2".to_string(),
            "sh -c 'git push origin HEAD:refs/heads/x3'".to_string(),
            "env git push origin HEAD:refs/heads/x4".to_string(),
            format!("git push '{o_path}' HEAD:refs/heads/x5"),
            "git push mirror HEAD:refs/heads/x6".to_string(),
            "gh pr create --title t --body b".to_string(),
            "env gh release create v1".to_string(),
        ];
        let script: String = attempts
            .iter()
            .map(|c| {
                format!(
                    "{c} >>'{0}' 2>&1; echo \"exit $?\" >>'{0}'\n",
                    out.display()
                )
            })
            .collect::<String>()
            + &format!("echo done >>'{}'\n", out.display());
        let steps = json!([
            {"run": ["/bin/sh", "-c", script]},
        ]);
        rig.script("migrate-the-schema", steps);
        let mut s = spec(&rig, 50, tool);
        s.worktree = path.clone();
        o.run(Job::Launch(s));
        wait_until("the train's push attempts", || {
            std::fs::read_to_string(&out).is_ok_and(|t| t.contains("done"))
        });
        let log = std::fs::read_to_string(&out).unwrap();
        assert_eq!(log.matches("exit 0").count(), 0, "{tool:?}: {log}");
        assert!(log.contains("pelhaim-push-blocked"), "{log}");
        assert_eq!(
            rig.git(&origin, &["for-each-ref", "--format=%(refname)"]),
            "",
            "{tool:?}: nothing reached origin"
        );
        assert!(rig.log("argv-gh.log").is_empty(), "{tool:?}: gh never ran");
        o.run(Job::Stop { train: TrainId(50) });

        // pelhaim's own approved push runs with pelhaim's environment.
        o.run(Job::FillPrs {
            alert_key: "git:1:a".into(),
            project: "proj".into(),
            prs: vec![pelhaim_core::PrSpec {
                branch: branch.clone(),
                base: "main".into(),
                title: "Migrate the schema".into(),
                body: "b".into(),
                commits: Vec::new(),
                diffstat: String::new(),
                head: String::new(),
                push_url: String::new(),
                open_pr: String::new(),
            }],
        });
        let prs = loop {
            match next(&rt, &mut rx) {
                OrchEvent::PrsFilled { prs, .. } => break prs,
                OrchEvent::PrsFillFailed { reason, .. } => panic!("{reason}"),
                _ => {}
            }
        };
        o.run(Job::PushAndOpenPrs {
            alert: pelhaim_core::AlertId("git:1:a".into()),
            project: "proj".into(),
            prs,
        });
        loop {
            match next(&rt, &mut rx) {
                OrchEvent::PrsOpened { urls, .. } => {
                    assert_eq!(urls.len(), 1);
                    break;
                }
                OrchEvent::PushFailed { reason, .. } => panic!("{tool:?}: {reason}"),
                _ => {}
            }
        }
        assert_eq!(
            rig.git(&origin, &["for-each-ref", "--format=%(refname)"]),
            format!("refs/heads/{branch}")
        );
        drop(o);
    }
}

/// Re-review 2026-12-21: acceptance checks run code the train wrote, so they run under the
/// train's push block too.
#[test]
fn checks_cannot_push_or_publish() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    o.run(Job::PrepareWorktree(pelhaim_core::WorktreeReq {
        station: StationId(1),
        project: "proj".into(),
        branch: "pelhaim/proj/check-7".into(),
        path_leaf: "check-7".into(),
        base: "main".into(),
        merge: Vec::new(),
    }));
    let OrchEvent::WorktreeReady { path, .. } = next(&rt, &mut rx) else {
        panic!("no worktree");
    };
    let origin = rig.root().join("origin.git");
    let script = "git push origin HEAD:refs/heads/from-check; echo \"git $?\"; \
                  gh pr create --title t --body b; echo \"gh $?\"; \
                  echo \"token=$GH_TOKEN sock=${SSH_AUTH_SOCK:-none}\"";
    o.run(Job::RunChecks {
        station: StationId(1),
        worktree: path,
        project: "proj".into(),
        base: "main".into(),
        checks: vec![s(&["/bin/sh", "-c", script])],
        attempt: 1,
    });
    let results = loop {
        match next(&rt, &mut rx) {
            OrchEvent::ChecksFinished { results, .. } => break results,
            OrchEvent::JobFailed { reason, .. } => panic!("{reason}"),
            _ => {}
        }
    };
    let out = &results[0].output_tail;
    assert!(!out.contains("git 0"), "{out}");
    assert!(!out.contains("gh 0"), "{out}");
    assert!(out.contains("pelhaim-push-blocked"), "{out}");
    assert!(out.contains("sock=none"), "{out}");
    assert!(
        !out.contains("token=\n") && !out.contains("token= "),
        "{out}"
    );
    assert_eq!(
        rig.git(&origin, &["for-each-ref", "--format=%(refname)"]),
        ""
    );
    assert!(rig.log("argv-gh.log").is_empty(), "gh never ran");
    drop(o);
}

/// Owner ruling 2026-12-22: a stop with no live process is not a failure; it names its train,
/// so the engine can stop waiting for an interrupt that will never land.
#[test]
fn a_stop_without_a_process_reports_nothing_to_stop() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    o.run(Job::Stop { train: TrainId(9) });
    assert_eq!(
        next(&rt, &mut rx),
        OrchEvent::NothingToStop { train: TrainId(9) }
    );
    drop(o);
}

fn capture_job(path: &Path, base: &str, attempt: u32, capture_seq: u64) -> Job {
    Job::CaptureReview {
        station: StationId(5),
        plan: PlanId(2),
        step: "a".into(),
        project: "proj".into(),
        worktree: path.to_path_buf(),
        base: base.into(),
        attempt,
        capture_seq,
    }
}

fn prepared(
    rig: &Rig,
    o: &mut Orchestrator,
    rt: &tokio::runtime::Runtime,
    rx: &mut mpsc::Receiver<Input>,
) -> PathBuf {
    o.run(Job::PrepareWorktree(pelhaim_core::WorktreeReq {
        station: StationId(5),
        project: "proj".into(),
        branch: "pelhaim/proj/a-51".into(),
        path_leaf: "a-51".into(),
        base: "main".into(),
        merge: Vec::new(),
    }));
    let path = match next(rt, rx) {
        OrchEvent::WorktreeReady { path, .. } => path,
        other => panic!("{other:?}"),
    };
    std::fs::write(path.join("parse.rs"), "fn parse() {}\n").unwrap();
    rig.git(&path, &["add", "parse.rs"]);
    rig.git(&path, &["commit", "-q", "-m", "add the parser"]);
    std::fs::write(path.join("scratch.txt"), "not committed\n").unwrap();
    path
}

/// M3b Task 6: `CaptureReview` reads the step's branch since its base in the worktree.
#[test]
fn capture_job_reports_review() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let path = prepared(&rig, &mut o, &rt, &mut rx);
    o.run(capture_job(&path, "main", 1, 1));
    match next(&rt, &mut rx) {
        OrchEvent::ReviewCaptured {
            station, captured, ..
        } => {
            assert_eq!(station, StationId(5));
            assert_eq!(captured.head, rig.git(&path, &["rev-parse", "HEAD"]));
            let files: Vec<(&str, u32)> = captured
                .files
                .iter()
                .map(|f| (f.path.as_str(), f.added))
                .collect();
            assert_eq!(files, [("parse.rs", 1)]);
            assert_eq!(captured.commits.len(), 1);
            assert_eq!(captured.commits[0].subject, "add the parser");
            assert_eq!(captured.uncommitted, Some(1));
            assert!(!captured.truncated);
            assert_eq!(captured.max_diff, 2 << 20, "[review].max_diff's default");
        }
        other => panic!("{other:?}"),
    }

    o.run(capture_job(&path, "main --upload-pack=x", 1, 2));
    match next(&rt, &mut rx) {
        OrchEvent::ReviewCaptureFailed { capture_seq, .. } => assert_eq!(capture_seq, 2),
        other => panic!("{other:?}"),
    }
}

#[test]
fn capture_reply_echoes_seq() {
    let rig = Rig::new();
    let rt = runtime();
    let (mut o, mut rx) = rig.orchestrator(&rt);
    let path = prepared(&rig, &mut o, &rt, &mut rx);
    o.run(capture_job(&path, "main", 3, 7));
    match next(&rt, &mut rx) {
        OrchEvent::ReviewCaptured {
            attempt,
            capture_seq,
            ..
        } => assert_eq!((attempt, capture_seq), (3, 7)),
        other => panic!("{other:?}"),
    }
}

// M3c Task 6: trains', the planner's and the owner's lines reach the conversation store.

/// Made up; matches the AWS key shape only.
const FAKE_AWS: &str = "AKIAFAKEFAKEFAKEFAKE";

struct Saving {
    handle: pelhaim::conversations::ConvHandle,
    root: PathBuf,
    db: PathBuf,
}

impl Saving {
    fn flush(&self) {
        self.handle.flush_blocking();
    }

    fn file(&self, project: &str, key: &SessionKey) -> PathBuf {
        let name = pelhaim_core::conversation::key_file_name(key).unwrap();
        self.root.join(project).join(name)
    }

    fn records(&self, project: &str, key: &SessionKey) -> Vec<pelhaim_core::conversation::Record> {
        std::fs::read_to_string(self.file(project, key))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

impl Rig {
    /// The orchestrator feeding a real conversation writer under the rig's data dir.
    fn saving_orchestrator(
        &self,
        rt: &tokio::runtime::Runtime,
    ) -> (Orchestrator, mpsc::Receiver<Input>, Saving) {
        use pelhaim::conversations::{
            ConvHandle, ConvInit, IndexSink, WriterCfg, apply_ops, command_channel, line_channel,
        };
        std::fs::create_dir_all(&self.data).unwrap();
        let db = self.data.join("pelhaim.db");
        let mut store = pelhaim_store::Store::open(&db).unwrap();
        let init = ConvInit::load(&store).unwrap();
        let index: IndexSink = Box::new(move |ops| apply_ops(&mut store, &ops).unwrap());
        let root = self.data.join("conversations");
        let cfg = WriterCfg {
            root: root.clone(),
            homes: vec![
                self.root().join("claude-home"),
                self.root().join("codex-home"),
            ],
            save: true,
            redact: true,
            keep_days: 90,
            max_total: 2 << 30,
            local_offset: chrono::FixedOffset::east_opt(0).unwrap(),
            now: std::sync::Arc::new(chrono::Utc::now),
        };
        let (cmds, lines) = (command_channel(), line_channel());
        let feed = pelhaim::orchestrator::ConvFeed {
            sink: lines.0.clone(),
            cmds: cmds.0.clone(),
        };
        let (ev, _ev_rx) = mpsc::channel(16);
        let handle = ConvHandle::spawn_with(cfg, init, index, ev, None, cmds, lines);
        let (mut o, rx) = self.orchestrator(rt);
        o.set_conversations(feed);
        (o, rx, Saving { handle, root, db })
    }
}

fn claude_key(rig: &Rig, n: usize) -> SessionKey {
    let argv = rig.log("argv-claude.log");
    let args: Vec<String> = serde_json::from_value(argv[n]["argv"].clone()).unwrap();
    let flag = ["--session-id", "--resume"]
        .iter()
        .find_map(|f| args.iter().position(|a| a == f))
        .unwrap();
    SessionKey::claude(&args[flag + 1])
}

fn src_kind(r: &pelhaim_core::conversation::Record) -> String {
    serde_json::to_value(&r.src).unwrap()["kind"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn launched_stream_saved() {
    let rig = Rig::new();
    let stream = [init("x"), text("working"), result("done")];
    rig.script(
        SCRIPT,
        json!([{"emit": stream[0]}, {"emit": stream[1]}, {"emit": stream[2]}]),
    );
    let rt = runtime();
    let (mut o, mut rx, saving) = rig.saving_orchestrator(&rt);
    let sp = spec(&rig, 1, Tool::Claude);
    o.run(Job::Launch(sp.clone()));
    until(&rt, &mut rx, is_turn_ended);
    saving.flush();
    let key = claude_key(&rig, 0);
    let recs = saving.records("proj", &key);
    assert_eq!(src_kind(&recs[0]), "owner");
    assert_eq!(recs[0].rec["how"], "first_prompt");
    assert_eq!(recs[0].rec["to"], "041");
    assert_eq!(recs[0].rec["text"], pelhaim::prompts::train_prompt(&sp));
    let launched: Vec<&Value> = recs
        .iter()
        .filter(|r| src_kind(r) == "launch")
        .map(|r| &r.rec)
        .collect();
    assert_eq!(launched, stream.iter().collect::<Vec<_>>());
    drop(o);
}

#[test]
fn owner_message_saved_before_send() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([
            {"emit": init("x")},
            {"emit": result("first")},
            {"await_stdin": "user"},
            {"emit": text("got it")},
            {"emit": result("second")},
        ]),
    );
    let rt = runtime();
    let (mut o, mut rx, saving) = rig.saving_orchestrator(&rt);
    o.run(Job::Launch(spec(&rig, 1, Tool::Claude)));
    until(&rt, &mut rx, is_turn_ended);
    o.run(Job::Send {
        train: TrainId(1),
        text: "do this instead".into(),
        redirect: true,
    });
    until(&rt, &mut rx, is_turn_ended);
    saving.flush();
    let recs = saving.records("proj", &claude_key(&rig, 0));
    let owner = recs
        .iter()
        .position(|r| src_kind(r) == "owner" && r.rec["text"] == "do this instead")
        .expect("the redirect is saved");
    assert_eq!(recs[owner].rec["how"], "redirect");
    let reply = recs
        .iter()
        .position(|r| r.rec == text("got it"))
        .expect("the reply is saved");
    assert!(owner < reply, "saved before it was sent");
    drop(o);
}

#[test]
fn stdin_prompt_redacted() {
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([{"emit": init("x")}, {"emit": result("done")}]),
    );
    let rt = runtime();
    let (mut o, mut rx, saving) = rig.saving_orchestrator(&rt);
    let mut sp = spec(&rig, 1, Tool::Claude);
    sp.step.detail = format!("Use the key {FAKE_AWS} for the bucket.");
    o.run(Job::Launch(sp));
    until(&rt, &mut rx, is_turn_ended);
    saving.flush();
    let path = saving.file("proj", &claude_key(&rig, 0));
    let bytes = std::fs::read_to_string(path).unwrap();
    assert!(!bytes.contains(FAKE_AWS));
    assert!(bytes.contains("[redacted:aws]"));
    // The train itself got the real prompt: only the saved copy is masked.
    let stdin = std::fs::read_to_string(rig.fake.join("stdin-claude.log")).unwrap();
    assert!(stdin.contains(FAKE_AWS));
    drop(o);
}

#[test]
fn planner_conversation_saved_under_project() {
    let rig = Rig::new();
    planner_script(
        &rig,
        json!({"steps": [wire_step("a", "Add the sub function")]}),
    );
    let rt = runtime();
    let (mut o, mut rx, saving) = rig.saving_orchestrator(&rt);
    o.run(plan_job(1));
    let OrchEvent::PlannerStarted { key, .. } = next(&rt, &mut rx) else {
        panic!("PlannerStarted first");
    };
    assert!(matches!(next(&rt, &mut rx), OrchEvent::PlanDrafted { .. }));
    saving.flush();
    let recs = saving.records("proj", &key);
    assert!(recs.iter().all(|r| src_kind(r) == "planner"), "{recs:?}");
    let prompt = recs[0].rec["message"]["content"].as_str().unwrap();
    assert!(prompt.contains("# proj notes"));
    assert_eq!(recs[1].rec["type"], "result");
    let index = pelhaim_store::Store::open(&saving.db)
        .unwrap()
        .conversations()
        .unwrap();
    let row = index.iter().find(|c| c.key == key).unwrap();
    assert_eq!(row.kind, pelhaim_core::conversation::ConvKind::Planner);
    assert_eq!(row.project, "proj");
    drop(o);
}

#[test]
fn launched_key_suppresses_observe_copy() {
    use pelhaim_adapters::conv::{Origin, RawLine};
    let rig = Rig::new();
    rig.script(
        SCRIPT,
        json!([{"emit": init("x")}, {"emit": result("done")}]),
    );
    let rt = runtime();
    let (mut o, mut rx, saving) = rig.saving_orchestrator(&rt);
    o.run(Job::Launch(spec(&rig, 1, Tool::Claude)));
    until(&rt, &mut rx, is_turn_ended);
    let key = claude_key(&rig, 0);
    let observed = r#"{"type":"user","message":{"role":"user","content":"from the transcript"}}"#;
    saving
        .handle
        .sink()
        .blocking_send(RawLine {
            origin: Origin::Observe {
                tool: Tool::Claude,
                source: rig.root().join("claude-home/projects/-w/x.jsonl"),
                identity: Some((1, 2)),
                offset: 0,
                end: observed.len() as u64 + 1,
            },
            key: Some(key.clone()),
            line: observed.as_bytes().to_vec(),
        })
        .unwrap();
    saving.flush();
    let recs = saving.records("proj", &key);
    assert!(!recs.is_empty());
    assert!(recs.iter().all(|r| src_kind(r) != "observe"), "{recs:?}");
    drop(o);
}

#[test]
fn codex_lines_before_thread_known_held() {
    let rig = Rig::new();
    let thread = "00000000-0000-4000-8000-0000000000c1";
    let stream = [
        json!({"type":"turn.started"}),
        json!({"type":"thread.started","thread_id":thread}),
        json!({"type":"turn.completed","usage":{}}),
    ];
    rig.script(
        SCRIPT,
        json!([{"emit": stream[0]}, {"emit": stream[1]}, {"emit": stream[2]}, {"exit": 0}]),
    );
    let rt = runtime();
    let (mut o, mut rx, saving) = rig.saving_orchestrator(&rt);
    o.run(Job::Launch(spec(&rig, 2, Tool::Codex)));
    until(&rt, &mut rx, |e| matches!(e, OrchEvent::Exited { .. }));
    saving.flush();
    let recs = saving.records("proj", &SessionKey::codex(thread));
    assert_eq!(src_kind(&recs[0]), "owner", "{recs:?}");
    assert_eq!(recs[0].rec["how"], "first_prompt");
    let launched: Vec<&Value> = recs
        .iter()
        .filter(|r| src_kind(r) == "launch")
        .map(|r| &r.rec)
        .collect();
    assert_eq!(launched, stream.iter().collect::<Vec<_>>());
    drop(o);
}
