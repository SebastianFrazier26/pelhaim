//! Plan Task 17: `doctor`'s launch checks, and spec §13's M2 done-when run end to end.
//!
//! Every CLI here is the `pelhaim-fakes` binary or a recorder: no real `claude`, `codex`,
//! `gh`, terminal or editor ever runs. Repositories, the bare `origin`, homes, the data
//! dir, the config, the worktree root and plan files all live in one tempdir, and git runs
//! through a wrapper that pins `HOME` and the global config. No test opens a window.
#![cfg(unix)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, Output, Stdio};
use std::time::{Duration, Instant};

use pelhaim::config::{Config, ProjectEntry};
use pelhaim::engine_task::EngineHandle;
use pelhaim::env::MapEnv;
use pelhaim::keep_awake::Holder;
use pelhaim::run::{BoardMode, start_board_engine};
use pelhaim_board::scene::line_trains;
use pelhaim_core::{
    Alert, AlertId, AlertKind, Answer, AnswerOutcome, Choice, Command, Event, FlagReason, Input,
    LineKey, Origin, RepoRef, RuntimeRef, SessionKey, SignoffFlag, Snapshot, StationId,
    StationStatus, Tool, Train, TrainState, Who,
};
use pelhaim_remote::RemoteApi;
use pelhaim_store::Store;
use serde_json::{Value, json};
use tempfile::TempDir;

/// A guard against a hung test, never a synchronisation point.
const LIMIT: Duration = Duration::from_secs(60);
const THREAD: &str = "00000000-0000-4000-8000-0000000000c7";
const BYPASS: [&str; 4] = [
    "dangerously",
    "bypasspermissions",
    "danger-full-access",
    "skip-permissions",
];

fn write_exec(p: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    // Copied into place: a sibling test that forks while the file is open for writing
    // would otherwise make exec fail (ETXTBSY).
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

/// The files and wrappers every rig shares: the fakes, a pinned git, and a gate that holds
/// `git worktree add` while `<root>/hold-worktrees` exists.
struct Base {
    tmp: TempDir,
    fake: PathBuf,
    bin: PathBuf,
    home: PathBuf,
}

impl Base {
    fn new() -> Base {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let fake = pelhaim_fakes::install(&root.join("fake"), &["claude", "codex", "gh"]);
        let bin = root.join("bin");
        let home = root.join("home");
        for d in [
            &bin,
            &home,
            &root.join("claude-home"),
            &root.join("codex-home"),
        ] {
            std::fs::create_dir_all(d).unwrap();
        }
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
                 GIT_CONFIG_NOSYSTEM=1; export GIT_CONFIG_NOSYSTEM\n\
                 case \" $* \" in *' worktree add '*) \
                 while [ -e '{r}/hold-worktrees' ]; do sleep 0.01; done;; esac\n\
                 exec '{g}' \"$@\"\n",
                h = home.display(),
                c = gitconfig.display(),
                r = root.display(),
                g = real_git().display()
            ),
        );
        write_exec(
            &bin.join("terminal"),
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}/terminal-argv.log'\n",
                root.display()
            ),
        );
        Base {
            tmp,
            fake,
            bin,
            home,
        }
    }

    fn root(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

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

    /// `proj` with one commit on `main`, and a bare `origin` holding that `main`.
    fn repo(&self) -> (PathBuf, PathBuf) {
        let (repo, origin) = (self.root().join("proj"), self.root().join("origin.git"));
        std::fs::create_dir_all(&repo).unwrap();
        self.git(
            &self.root(),
            &["init", "-q", "--bare", origin.to_str().unwrap()],
        );
        self.git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "initial\n").unwrap();
        self.git(&repo, &["add", "README.md"]);
        self.git(&repo, &["commit", "-q", "-m", "initial"]);
        self.git(
            &repo,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        // `gh pr create --repo` comes from this URL; git's `insteadOf` sends pushes to the
        // local bare repo.
        self.git(
            &repo,
            &[
                "remote",
                "set-url",
                "origin",
                "https://github.com/demo/proj.git",
            ],
        );
        self.git(
            &repo,
            &[
                "config",
                "--global",
                &format!("url.{}.insteadOf", origin.display()),
                "https://github.com/demo/proj.git",
            ],
        );
        self.git(&repo, &["push", "-q", "origin", "main"]);
        (repo, origin)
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

    fn argv(&self, name: &str) -> Vec<Vec<String>> {
        self.log(&format!("argv-{name}.log"))
            .iter()
            .map(|l| serde_json::from_value(l["argv"].clone()).unwrap())
            .collect()
    }

    fn pids(&self) -> Vec<u32> {
        ["claude", "codex", "gh"]
            .iter()
            .flat_map(|n| self.log(&format!("argv-{n}.log")))
            .map(|l| l["pid"].as_u64().unwrap() as u32)
            .collect()
    }

    fn terminal_argv(&self) -> Vec<String> {
        std::fs::read_to_string(self.root().join("terminal-argv.log"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

// ---------------------------------------------------------------------------------------
// doctor

const CLAUDE_HELP: &str = "Usage: claude [options] [command] [prompt]

Options:
  -p, --print                         Print the response and exit
  --output-format <format>            text, json or stream-json
  --input-format <format>             text or stream-json
  --verbose                           Verbose output
  --session-id <uuid>                 Use this session id
  -r, --resume [value]                Resume a session
  -n, --name <name>                   Name the session
  --mcp-config <configs...>           Load MCP servers from these files
  --strict-mcp-config                 Only use servers from --mcp-config
  --allowedTools <tools...>           Tools to allow
  --disallowedTools <tools...>        Tools to deny
  --permission-mode <mode>            acceptEdits, auto, manual, dontAsk or plan
  --permission-prompts <host|none>    Where permission prompts go: host (the SDK host
                                      or --permission-prompt-tool) or none
  --model <model>                     Model for the session
  --max-budget-usd <amount>           Spend cap
  --json-schema <schema>              Structured output schema
";

const CODEX_EXEC_HELP: &str = "Run Codex non-interactively

Usage: codex exec [OPTIONS] [PROMPT]

Options:
  -c, --config <key=value>        Override a config value
  -m, --model <MODEL>             Model
  -s, --sandbox <SANDBOX_MODE>    read-only, workspace-write
      --approve-for-me            Route approval requests through automatic review
  -C, --cd <DIR>                  Working root
      --output-schema <FILE>      Final message schema
      --json                      Print events as JSONL
";

const CODEX_RESUME_HELP: &str = "Resume a session

Usage: codex exec resume [OPTIONS] [SESSION_ID] [PROMPT]

Options:
  -c, --config <key=value>        Override a config value
      --last                      Resume the most recent session
      --output-schema <FILE>      Final message schema
      --json                      Print events as JSONL
";

const S4_LINE: &str = "claude auto mode: network and outside-worktree actions are not asked \
                       (accepted risk, spec §10.1 R17)";
const KEYS_OK: &str = "codex resume approval keys ok";
const KEYS_WARN: &str = "codex resume approval keys not recognised (approvals_reviewer): \
                         resumed Codex trains would run with approval_policy=never";
const KEYS_UNVERIFIED: &str = "could not verify Codex resume keys";
const KEYS_REMINDER: &str =
    "codex resume uses undocumented -c approvals_reviewer (unverified on this Codex)";

struct DoctorRig {
    base: Base,
}

impl DoctorRig {
    /// Fakes that answer `--version` and `--help` like the tested CLIs, and a `codex
    /// doctor --json` whose `config.load` check passes.
    fn new() -> DoctorRig {
        let base = Base::new();
        let rig = DoctorRig { base };
        rig.canned(
            "claude",
            "cli-version",
            json!([{"emit": "2.1.332 (Claude Code)"}]),
        );
        rig.canned("claude", "cli-help", json!([{"emit": CLAUDE_HELP}]));
        rig.canned(
            "codex",
            "cli-version",
            json!([{"emit": "codex-cli 0.162.1"}]),
        );
        rig.canned("codex", "cli-exec-help", json!([{"emit": CODEX_EXEC_HELP}]));
        rig.canned(
            "codex",
            "cli-exec-resume-help",
            json!([{"emit": CODEX_RESUME_HELP}]),
        );
        rig.codex_doctor(json!([{"emit": doctor_json("ok", &[])}]));
        std::fs::write(rig.config(), "mode = [\"observe\", \"launch\"]\n").unwrap();
        rig
    }

    /// Canned replies live under `scripts/<cli>/`: one fake directory serves every name.
    fn canned(&self, cli: &str, name: &str, steps: Value) {
        let dir = self.base.fake.join("scripts").join(cli);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(format!("{name}.json")),
            serde_json::to_vec(&steps).unwrap(),
        )
        .unwrap();
    }

    fn codex_doctor(&self, steps: Value) {
        self.canned("codex", "cli-doctor", steps);
    }

    fn config(&self) -> PathBuf {
        self.base.root().join("config.toml")
    }

    fn run(&self) -> Output {
        let root = self.base.root();
        let path = format!("{}:{}", self.base.fake.display(), self.base.bin.display());
        StdCommand::new(env!("CARGO_BIN_EXE_pelhaim"))
            .arg("doctor")
            .env_clear()
            .env("HOME", &self.base.home)
            .env("PATH", path)
            .env("CLAUDE_CONFIG_DIR", root.join("claude-home"))
            .env("CODEX_HOME", root.join("codex-home"))
            .env("PELHAIM_DATA_DIR", root.join("data"))
            .env("PELHAIM_CONFIG", self.config())
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn text(&self) -> String {
        let out = self.run();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "doctor failed: {text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }
}

fn doctor_json(config_load: &str, details: &[&str]) -> String {
    json!({
        "checks": [
            {"id": "auth.login", "status": "ok", "details": []},
            {"id": "config.load", "status": config_load, "details": details},
            {"id": "updates.check", "status": "ok", "details": []}
        ]
    })
    .to_string()
}

#[test]
fn doctor_reports_missing_flag() {
    let rig = DoctorRig::new();
    let text = rig.text();
    assert!(!text.contains("missing flag"), "{text}");
    assert!(text.contains("claude: 2.1.332 (tested 2.1.332)"), "{text}");

    rig.canned(
        "claude",
        "cli-help",
        json!([{"emit": CLAUDE_HELP
            .replace("  --strict-mcp-config                 Only use servers from --mcp-config\n", "")
            .replace("or --permission-prompt-tool", "or a tool")}]),
    );
    rig.canned(
        "codex",
        "cli-exec-help",
        json!([{"emit": CODEX_EXEC_HELP.replace("--approve-for-me", "--full-auto")}]),
    );
    rig.canned(
        "codex",
        "cli-exec-resume-help",
        json!([{"emit": CODEX_RESUME_HELP.replace("--output-schema", "--schema")}]),
    );
    let text = rig.text();
    for line in [
        "missing flag --strict-mcp-config in claude --help (launch will fail)",
        "missing flag --permission-prompt-tool in claude --help (launch will fail)",
        "missing flag --approve-for-me in codex exec --help (launch will fail)",
        "missing flag --output-schema in codex exec resume --help (launch will fail)",
    ] {
        assert!(text.lines().any(|l| l == line), "{line:?} in\n{text}");
    }
    assert_eq!(text.matches("missing flag").count(), 4, "{text}");
    // `--mcp-config` is still listed: a prefix of a missing flag is not a match for it.
    assert!(!text.contains("missing flag --mcp-config"), "{text}");

    let argv = rig.base.argv("claude");
    assert!(argv.contains(&vec!["--help".to_string()]), "{argv:?}");
    let codex = rig.base.argv("codex");
    assert!(codex.contains(&vec!["exec".to_string(), "--help".to_string()]));
    assert!(codex.contains(&vec![
        "exec".to_string(),
        "resume".to_string(),
        "--help".to_string()
    ]));
}

#[test]
fn doctor_reports_project_git_health() {
    let rig = DoctorRig::new();
    let (repo, _origin) = rig.base.repo();
    let bare = rig.base.root().join("bare-no-origin");
    std::fs::create_dir_all(&bare).unwrap();
    rig.base.git(&bare, &["init", "-q", "-b", "trunk"]);
    std::fs::write(bare.join("x"), "x\n").unwrap();
    rig.base.git(&bare, &["add", "x"]);
    rig.base.git(&bare, &["commit", "-q", "-m", "x"]);
    let not_repo = rig.base.root().join("plain-dir");
    std::fs::create_dir_all(&not_repo).unwrap();
    std::fs::write(
        rig.config(),
        format!(
            "mode = [\"observe\", \"launch\"]\n\
             [[project]]\nslug = \"proj\"\nname = \"Proj\"\npath = \"{}\"\n\
             [[project]]\nslug = \"lone\"\nname = \"Lone\"\npath = \"{}\"\n\
             [[project]]\nslug = \"plain\"\nname = \"Plain\"\npath = \"{}\"\n\
             [[project]]\nslug = \"nopath\"\nname = \"No path\"\n",
            repo.display(),
            bare.display(),
            not_repo.display()
        ),
    )
    .unwrap();
    let text = rig.text();
    for line in [
        "project proj: git repo yes, base branch main yes, origin yes",
        "project lone: git repo yes, base branch main no, origin no",
        "project plain: git repo no, base branch main no, origin no",
    ] {
        assert!(text.lines().any(|l| l == line), "{line:?} in\n{text}");
    }
    assert!(!text.contains("project nopath"), "{text}");
    assert!(
        !text.contains(rig.base.root().join("origin.git").to_str().unwrap()),
        "the origin URL is never printed: {text}"
    );

    // `gh auth status` as yes or no, never its output.
    assert!(text.lines().any(|l| l == "gh auth: yes"), "{text}");
    assert!(!text.contains("example.invalid"), "{text}");
    std::fs::write(rig.base.fake.join("gh-fail"), "").unwrap();
    let text = rig.text();
    assert!(text.lines().any(|l| l == "gh auth: no"), "{text}");
    let gh = rig.base.argv("gh");
    assert!(gh.iter().all(|a| a == &["auth", "status"]), "{gh:?}");
}

#[test]
fn doctor_checks_codex_resume_keys() {
    let rig = DoctorRig::new();
    let has = |text: &str, line: &str| text.lines().any(|l| l == line);

    let text = rig.text();
    assert!(has(&text, KEYS_OK), "{text}");
    let doctor_runs: Vec<Vec<String>> = rig
        .base
        .argv("codex")
        .into_iter()
        .filter(|a| a.first().map(String::as_str) == Some("doctor"))
        .collect();
    assert_eq!(
        doctor_runs,
        vec![
            [
                "doctor",
                "--json",
                "-c",
                "approval_policy=\"on-request\"",
                "-c",
                "approvals_reviewer=\"auto_review\""
            ]
            .map(String::from)
            .to_vec()
        ],
        "offline: no exec, no prompt, just the keys"
    );

    // Codex's "unrecognized configuration setting" startup warning.
    rig.codex_doctor(json!([{"emit": doctor_json(
        "ok",
        &["`approvals_reviewer` is ignored: unknown configuration key"]
    )}]));
    assert!(has(&rig.text(), KEYS_WARN));

    rig.codex_doctor(json!([{"emit": doctor_json("fail", &["invalid value"])}]));
    assert!(has(&rig.text(), KEYS_WARN));

    // Another check failing (exit 1) says nothing about the keys.
    rig.codex_doctor(json!([
        {"emit": json!({"checks": [
            {"id": "auth.login", "status": "fail", "details": ["not logged in"]},
            {"id": "config.load", "status": "ok", "details": []}
        ]}).to_string()},
        {"exit": 1}
    ]));
    let text = rig.text();
    assert!(has(&text, KEYS_OK), "{text}");

    for steps in [
        json!([{"emit": "not json at all"}]),
        json!([{"emit": json!({"checks": [{"id": "auth.login", "status": "ok"}]}).to_string()}]),
    ] {
        rig.codex_doctor(steps);
        let out = rig.run();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "a warning, not a failure: {text}");
        assert!(has(&text, KEYS_UNVERIFIED), "{text}");
        assert!(
            !text.contains(KEYS_OK) && !text.contains(KEYS_WARN),
            "{text}"
        );
    }

    // A Codex without `doctor`: the fake answers like clap, exit 2.
    std::fs::remove_file(rig.base.fake.join("scripts/codex/cli-doctor.json")).unwrap();
    let text = rig.text();
    assert!(has(&text, KEYS_REMINDER), "{text}");
    assert!(!text.contains(KEYS_UNVERIFIED), "{text}");
}

#[test]
fn doctor_states_auto_mode_risk() {
    let rig = DoctorRig::new();
    assert!(rig.text().lines().any(|l| l == S4_LINE));
    // Always: with launch off, and with no CLI installed at all.
    std::fs::write(rig.config(), "mode = [\"observe\"]\n").unwrap();
    for name in ["claude", "codex", "gh"] {
        std::fs::remove_file(rig.base.fake.join(name)).unwrap();
    }
    let text = rig.text();
    assert!(text.lines().any(|l| l == S4_LINE), "{text}");
    assert!(text.contains("claude: not found"), "{text}");
    assert!(text.lines().any(|l| l == "gh: not found"), "{text}");
    assert!(!text.contains("missing flag"), "{text}");

    let readme =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md"))
            .unwrap();
    let guarantees = &readme[readme.find("## Guarantees").expect("a Guarantees section")..];
    for words in [
        "`network = \"ask\"`",
        "`outside_worktree = \"ask\"`",
        "not enforced",
        "`git push`",
        "`gh pr merge`",
        "hard-denied",
    ] {
        assert!(guarantees.contains(words), "README Guarantees: {words}");
    }
}

// ---------------------------------------------------------------------------------------
// §13 done-when

struct Run {
    base: Base,
    repo: PathBuf,
    origin: PathBuf,
    data: PathBuf,
    cfg: Config,
}

fn result(text: &str) -> Value {
    json!({"type":"result","subtype":"success","is_error":false,"result":text})
}

fn complete(step: &str, summary: &str) -> Value {
    let signal = json!({"pelhaim":"step_complete","station":step,"summary":summary,"notes":null});
    result(&format!("{summary}\n{signal}"))
}

fn commit(git: &Path, file: &str, subject: &str) -> Value {
    json!({"run": ["/bin/sh", "-c", format!(
        "echo {file} > {file} && '{g}' add {file} && '{g}' commit -q -m '{subject}'",
        g = git.display()
    )]})
}

fn wire(id: &str, title: &str, deps: &[&str], tool: &str, hours: f64) -> Value {
    json!({"id": id, "title": title, "detail": "Keep it small.", "depends_on": deps,
           "tool": tool, "estimate_hours": hours, "design": false, "security": false,
           "signoff": [], "acceptance": [{"command": ["/bin/test", "-f", format!("{id}.txt")]}]})
}

impl Run {
    fn new() -> Run {
        let base = Base::new();
        let (repo, origin) = base.repo();
        let data = base.root().join("data");
        std::os::unix::fs::symlink(base.fake.join("gh"), base.bin.join("gh")).unwrap();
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
        cfg.launch.claude_bin = base.fake.join("claude").to_string_lossy().into_owned();
        cfg.launch.codex_bin = base.fake.join("codex").to_string_lossy().into_owned();
        cfg.launch.takeover_terminal =
            vec![base.bin.join("terminal").to_string_lossy().into_owned()];
        let log = base.root().join("DECISION-LOG.md");
        std::fs::write(
            &log,
            "# Decision log\n\n## Proj\n\n### Decided\n\n---\n\n## Standing rules\n",
        )
        .unwrap();
        cfg.decision_log.path = log.to_string_lossy().into_owned();
        cfg.observe.claude_home = Some(
            base.root()
                .join("claude-home")
                .to_string_lossy()
                .into_owned(),
        );
        cfg.observe.codex_home = Some(
            base.root()
                .join("codex-home")
                .to_string_lossy()
                .into_owned(),
        );
        Run {
            base,
            repo,
            origin,
            data,
            cfg,
        }
    }

    /// The rig's `bin` is the whole PATH: a name the orchestrator resolves and does not
    /// find there would be spawned bare and found on this process's own PATH.
    fn env(&self) -> MapEnv {
        for name in ["git", "gh"] {
            assert!(
                self.base.bin.join(name).is_file(),
                "{name} in the rig's bin"
            );
        }
        let path = self.base.bin.display().to_string();
        MapEnv::new(&self.base.home)
            .with("PELHAIM_DATA_DIR", self.data.to_str().unwrap())
            .with("PATH", &path)
            .with("SHELL", "/bin/sh")
    }

    /// plan4: a → (b, c) → d. `c` is Codex with `security = true`; `d` has only a Manual
    /// check; every step has an estimate.
    fn scripts(&self) {
        let mut c = wire("c", "Harden the input checks", &["a"], "codex", 1.0);
        c["security"] = json!(true);
        let mut d = wire("d", "Wire the pieces together", &["b", "c"], "claude", 0.5);
        d["acceptance"] = json!([{"manual": "Try it by hand"}]);
        let plan = json!({"steps": [
            wire("a", "Lay the groundwork", &[], "claude", 1.0),
            wire("b", "Build the parser", &["a"], "claude", 2.0),
            c,
            d,
        ]});
        self.base.script(
            "planner",
            json!([
                {"emit": {"type":"result","subtype":"success","is_error":false,
                          "structured_output": plan}},
                {"exit": 0}
            ]),
        );
        let git = self.base.bin.join("git");
        self.base.script(
            "lay-the-groundwork",
            json!([
                commit(&git, "a.txt", "Lay the groundwork"),
                {"emit": complete("a", "Groundwork laid.")}
            ]),
        );
        let ask = json!({"pelhaim":"ask","questions":[{"header":"Parser",
            "question":"Which grammar should the parser take?","multi_select":false,
            "options":[{"label":"PEG","description":"A PEG grammar"},
                       {"label":"LR","description":"An LR grammar"}]}]});
        self.base.script(
            "build-the-parser",
            json!([
                commit(&git, "b.txt", "Build the parser"),
                {"await_file": "release-b"},
                {"emit": result(&format!("One question first.\n{ask}"))},
                {"await_stdin": "user"},
                {"emit": complete("b", "Parser built.")}
            ]),
        );
        self.base.script(
            "harden-the-input-checks",
            json!([
                {"emit": {"type":"thread.started","thread_id":THREAD}},
                {"emit": {"type":"turn.started"}},
                commit(&git, "c.txt", "Harden the input checks"),
                {"await_file": "never"}
            ]),
        );
        self.base.script(
            "wire-the-pieces-together",
            json!([
                commit(&git, "d.txt", "Wire the pieces together"),
                {"emit": complete("d", "Pieces wired.")}
            ]),
        );
    }

    fn hold(&self, path: &str) -> PathBuf {
        self.base.root().join(path)
    }
}

struct Board {
    handle: EngineHandle,
}

impl Board {
    fn snap(&self) -> std::sync::Arc<Snapshot> {
        self.handle.snapshot()
    }

    /// On a timeout the open alerts are printed: they say what the run is stuck on.
    fn wait(&self, what: &str, pred: impl Fn(&Snapshot) -> bool) -> std::sync::Arc<Snapshot> {
        let deadline = Instant::now() + LIMIT;
        loop {
            let snap = self.snap();
            if pred(&snap) {
                return snap;
            }
            if Instant::now() >= deadline {
                let open: Vec<_> = snap.alerts.iter().filter(|a| a.is_open()).collect();
                panic!("timed out waiting for {what}; open alerts: {open:#?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn alert(&self, what: &str, pred: impl Fn(&Alert) -> bool) -> Alert {
        let snap = self.wait(what, |s| s.alerts.iter().any(|a| a.is_open() && pred(a)));
        snap.alerts
            .iter()
            .find(|a| a.is_open() && pred(a))
            .unwrap()
            .clone()
    }

    fn answer(&self, alert: &AlertId, choice: Choice, origin: Origin) -> AnswerOutcome {
        self.handle
            .answer(Answer {
                alert_id: alert.clone(),
                choice,
                origin,
            })
            .unwrap()
    }

    fn station(&self, step: &str) -> StationId {
        let snap = self.snap();
        snap.stations
            .values()
            .find(|s| s.plan.as_ref().is_some_and(|(_, id)| id == step))
            .unwrap_or_else(|| panic!("no station for {step}"))
            .id
    }

    fn status(snap: &Snapshot, step: &str) -> Option<StationStatus> {
        snap.stations
            .values()
            .find(|s| s.plan.as_ref().is_some_and(|(_, id)| id == step))
            .map(|s| s.status)
    }

    fn agent(snap: &Snapshot, step: &str) -> Option<Train> {
        snap.trains
            .values()
            .find(|t| {
                t.worktree
                    .as_ref()
                    .is_some_and(|w| w.branch.ends_with(&format!("/{step}-{}", t.number)))
            })
            .cloned()
    }

    fn wait_status(&self, step: &str, want: StationStatus) {
        self.wait(&format!("{step} {want:?}"), |s| {
            Board::status(s, step) == Some(want)
        });
    }

    fn agent_now(&self, step: &str) -> Train {
        let snap = self.wait(&format!("{step}'s agent"), |s| {
            Board::agent(s, step).is_some()
        });
        Board::agent(&snap, step).unwrap()
    }
}

/// Spec §13's M2 done-when, run with the fakes against a temp repo and a bare `origin`
/// (plan Task 17, steps 1–8), and the fixed rules (§7.8, §10.1) checked end to end.
#[test]
fn m2_done_when_with_fakes() {
    let run = Run::new();
    run.scripts();
    let main_before = run.base.git(&run.origin, &["rev-parse", "refs/heads/main"]);
    let local_main = run.base.git(&run.repo, &["rev-parse", "refs/heads/main"]);
    std::fs::write(run.hold("hold-worktrees"), "").unwrap();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let handle = start_board_engine(
        rt.handle(),
        &run.cfg,
        &run.env(),
        Holder::new(None, std::process::id(), false),
        &BoardMode::Plan {
            project: "proj".into(),
            goal: "Add a sub function".into(),
        },
    )
    .unwrap();
    let board = Board { handle };

    // 1. PlanGoal → the planner's plan4 → PlanReview with c's Security flag → approve.
    let review = board.alert("the plan review", |a| {
        matches!(a.kind, AlertKind::PlanReview { .. })
    });
    let AlertKind::PlanReview { plan, errors, .. } = review.kind.clone() else {
        unreachable!()
    };
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!((review.train, &review.line), (None, &LineKey::Dispatch));
    let snap = board.snap();
    let view = &snap.plans[&plan];
    let c_def = view.plan.steps.iter().find(|s| s.id == "c").unwrap();
    assert!(c_def.signoff.contains(&SignoffFlag::Security));
    assert_eq!(c_def.tool, Tool::Codex);
    assert!(
        view.derived["c"].contains(&(SignoffFlag::Security, FlagReason::SecurityField)),
        "{:?}",
        view.derived
    );
    assert_eq!(view.etas.len(), 4, "every step's clock is in the review");
    assert_eq!(
        board.answer(&review.id, Choice::Options(vec![0]), Origin::Local),
        AnswerOutcome::Accepted
    );
    let snap = board.wait("four planned stations", |s| {
        s.stations
            .values()
            .filter(|st| st.plan.as_ref().is_some_and(|(p, _)| *p == plan))
            .count()
            == 4
    });
    let planned: Vec<_> = snap
        .stations
        .values()
        .filter(|st| st.plan.as_ref().is_some_and(|(p, _)| *p == plan))
        .collect();
    assert!(
        planned.iter().all(|st| snap.plans[&plan]
            .etas
            .contains_key(&st.plan.as_ref().unwrap().1)),
        "every planned station has its clock"
    );
    assert!(
        snap.trains.values().all(|t| t.worktree.is_none()),
        "no agent before the first worktree exists"
    );
    assert_eq!(run.base.argv("claude").len(), 1, "only the planner has run");
    assert!(run.base.argv("codex").is_empty());
    std::fs::remove_file(run.hold("hold-worktrees")).unwrap();

    // 2. a completes; b (claude) and c (codex) run in parallel on a's branch.
    board.wait_status("a", StationStatus::Done);
    let a = board.agent_now("a");
    let a_branch = a.worktree.clone().unwrap().branch;
    let snap = board.wait("b and c working, c's thread known", |s| {
        let (Some(b), Some(c)) = (Board::agent(s, "b"), Board::agent(s, "c")) else {
            return false;
        };
        b.state == TrainState::Working
            && c.state == TrainState::Working
            && matches!(c.runtime, RuntimeRef::LaunchedCodex { thread_id: Some(_) })
    });
    let (b, c) = (
        Board::agent(&snap, "b").unwrap(),
        Board::agent(&snap, "c").unwrap(),
    );
    for t in [&b, &c] {
        assert_eq!(t.worktree.as_ref().unwrap().base, a_branch, "stacked on a");
    }
    assert_ne!(
        b.worktree.as_ref().unwrap().path,
        c.worktree.as_ref().unwrap().path
    );
    let dispatch = snap
        .lines
        .iter()
        .find(|l| l.key == LineKey::Dispatch)
        .unwrap();
    assert_eq!(
        dispatch.running, 0,
        "launched agents never count on DISPATCH"
    );
    let proj = LineKey::Project("proj".into());
    let trains: Vec<_> = line_trains(&snap)
        .into_iter()
        .filter(|lt| lt.line == proj)
        .collect();
    assert_eq!(trains.len(), 1, "one train on the project line");
    assert!(trains[0].has(b.id) && trains[0].has(c.id));
    assert_eq!(trains[0].running, 2, "two agents inside it");
    assert_eq!(trains[0].state(&snap), &TrainState::Working);
    assert!(
        snap.lines.iter().filter(|l| l.key == proj).count() == 1,
        "one project line"
    );

    // 3. b asks; the answer reaches the fake on stdin; b completes.
    std::fs::write(run.hold("fake/release-b"), "").unwrap();
    let question = board.alert("b's question", |a| {
        a.train == Some(b.id) && matches!(a.kind, AlertKind::Question { .. })
    });
    assert_eq!(
        board.answer(&question.id, Choice::Options(vec![0]), Origin::Local),
        AnswerOutcome::Accepted
    );
    board.wait_status("b", StationStatus::Done);
    let b_pid = run
        .base
        .log("argv-claude.log")
        .iter()
        .find(|l| {
            serde_json::from_value::<Vec<String>>(l["argv"].clone())
                .unwrap()
                .iter()
                .any(|a| a.ends_with(" b"))
        })
        .map(|l| l["pid"].as_u64().unwrap())
        .unwrap();
    let to_b: Vec<String> = run
        .base
        .log("stdin-claude.log")
        .iter()
        .filter(|l| l["pid"].as_u64() == Some(b_pid))
        .map(|l| l["line"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(to_b.len(), 2, "the prompt, then the answer: {to_b:?}");
    let answer: Value = serde_json::from_str(&to_b[1]).unwrap();
    assert_eq!(answer["type"], "user");
    assert!(
        answer["message"]["content"]
            .as_str()
            .unwrap()
            .contains("PEG"),
        "{answer}"
    );

    // 4. Take over c: the terminal gets the resume script, c is Detached, no Stopped.
    let c_wt = c.worktree.clone().unwrap().path;
    wait_until("c's commit", || {
        run.base.git(&c_wt, &["log", "-1", "--format=%s"]) == "Harden the input checks"
    });
    board.handle.send(Input::Command(Command::TakeOver {
        train: c.id,
        force: true,
        at: chrono::Utc::now(),
    }));
    board.wait("c detached", |s| {
        s.trains[&c.id].state == TrainState::Detached
    });
    wait_until("the take-over terminal", || {
        run.base.terminal_argv().len() == 1
    });
    let script = std::fs::read_to_string(&run.base.terminal_argv()[0]).unwrap();
    assert!(
        script.contains(&format!("cd '{}' || exit 1", c_wt.display())),
        "{script}"
    );
    assert!(
        script.contains(&format!(
            "exec '{}' 'resume' '{THREAD}'",
            run.cfg.launch.codex_bin
        )),
        "{script}"
    );
    let stopped_for_c =
        |a: &Alert| a.train == Some(c.id) && matches!(a.kind, AlertKind::Stopped { .. });
    assert!(
        !board.snap().alerts.iter().any(stopped_for_c),
        "no Stopped on take-over"
    );
    let key = SessionKey(format!("codex:{THREAD}"));
    let now = chrono::Utc::now();
    board.handle.send(Input::Event(Event::SessionDiscovered {
        key: key.clone(),
        tool: Tool::Codex,
        parent: None,
        path: run.base.root().join("codex-home/sessions/rollout-c.jsonl"),
        cwd: Some(c_wt.to_string_lossy().into_owned()),
        repo: Some(RepoRef {
            name: "proj".into(),
            root: run.repo.clone(),
        }),
        version: None,
        started: now,
    }));
    board.handle.send(Input::Event(Event::TurnEnded {
        key,
        final_text: None,
        at: now,
    }));
    let stopped = board.alert("c's Stopped", |a| stopped_for_c(a));
    assert!(
        matches!(
            stopped.kind,
            AlertKind::Stopped {
                can_send: false,
                ..
            }
        ),
        "{stopped:?}"
    );
    assert_eq!(
        board.answer(&stopped.id, Choice::Options(vec![0]), Origin::Local),
        AnswerOutcome::Accepted
    );
    let c_station = board.station("c");
    let signoff_c = board.alert(
        "c's sign-off",
        |a| matches!(a.kind, AlertKind::Signoff { station, .. } if station == c_station),
    );
    let AlertKind::Signoff { flags, checks, .. } = &signoff_c.kind else {
        unreachable!()
    };
    assert!(flags.contains(&SignoffFlag::Security));
    assert_eq!(checks.len(), 1);
    assert!(checks[0].passed && checks[0].argv == ["/bin/test", "-f", "c.txt"]);
    assert_eq!(
        board.answer(
            &signoff_c.id,
            Choice::Options(vec![0]),
            Origin::Remote {
                device_id: "phone".into()
            }
        ),
        AnswerOutcome::ViewOnlyFromRemote,
        "a security sign-off is answered at the Mac only"
    );

    // 5. Sign off c.
    assert_eq!(
        board.answer(&signoff_c.id, Choice::Options(vec![0]), Origin::Local),
        AnswerOutcome::Accepted
    );
    board.wait_status("c", StationStatus::Done);

    // 6. d starts from b's branch with c merged in, completes, and waits for sign-off.
    let d = board.agent_now("d");
    let (b_branch, c_branch, d_branch) = (
        b.worktree.clone().unwrap().branch,
        c.worktree.clone().unwrap().branch,
        d.worktree.clone().unwrap().branch,
    );
    assert_eq!(d.worktree.as_ref().unwrap().base, b_branch);
    let d_station = board.station("d");
    let signoff_d = board.alert(
        "d's sign-off",
        |a| matches!(a.kind, AlertKind::Signoff { station, .. } if station == d_station),
    );
    let AlertKind::Signoff { manual, .. } = &signoff_d.kind else {
        unreachable!()
    };
    assert_eq!(manual, &["Try it by hand"]);
    let d_wt = d.worktree.clone().unwrap().path;
    for f in ["a.txt", "b.txt", "c.txt", "d.txt"] {
        assert!(d_wt.join(f).is_file(), "{f} in d's worktree");
    }
    let merged = run
        .base
        .git(&d_wt, &["merge-base", "--is-ancestor", &c_branch, "HEAD"]);
    assert_eq!(merged, "");

    // Nothing is pushed before an approved GitApproval.
    assert!(run.base.argv("gh").is_empty(), "no gh before approval");
    assert_eq!(
        run.base
            .git(&run.origin, &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main"
    );
    assert_eq!(
        board.answer(&signoff_d.id, Choice::Options(vec![0]), Origin::Local),
        AnswerOutcome::Accepted
    );

    // 7. GitApprovals in chain order: [a, b, d], then [c] once a's PR is open.
    let git_alert = |a: &Alert| matches!(a.kind, AlertKind::GitApproval { .. });
    let first = board.alert("the [a, b, d] approval", |a| git_alert(a));
    let AlertKind::GitApproval { prs } = &first.kind else {
        unreachable!()
    };
    let pairs: Vec<(&str, &str)> = prs
        .iter()
        .map(|p| (p.branch.as_str(), p.base.as_str()))
        .collect();
    assert_eq!(
        pairs,
        [
            (a_branch.as_str(), "main"),
            (b_branch.as_str(), a_branch.as_str()),
            (d_branch.as_str(), b_branch.as_str())
        ]
    );
    assert!(
        prs.iter().all(|p| !p.commits.is_empty()),
        "filled before the alert"
    );
    assert!(run.base.argv("gh").is_empty(), "filling pushes nothing");
    assert_eq!(
        run.base
            .git(&run.origin, &["for-each-ref", "--format=%(refname)"]),
        "refs/heads/main"
    );
    assert!(
        !board
            .snap()
            .alerts
            .iter()
            .any(|a| git_alert(a) && a.id != first.id),
        "c's PR waits for a's"
    );
    assert_eq!(
        board.answer(
            &first.id,
            Choice::Options(vec![0]),
            Origin::Remote {
                device_id: "phone".into()
            }
        ),
        AnswerOutcome::ViewOnlyFromRemote
    );
    assert_eq!(
        board.answer(&first.id, Choice::Options(vec![0]), Origin::Local),
        AnswerOutcome::Accepted
    );
    board.alert("the first PRs opened", |a| {
        a.id.0 == format!("prs-opened:{}", first.id.0)
    });
    let second = board.alert("the [c] approval", |a| git_alert(a) && a.id != first.id);
    let AlertKind::GitApproval { prs } = &second.kind else {
        unreachable!()
    };
    assert_eq!(prs.len(), 1);
    assert_eq!(
        (prs[0].branch.as_str(), prs[0].base.as_str()),
        (c_branch.as_str(), a_branch.as_str())
    );
    assert_eq!(
        board.answer(&second.id, Choice::Options(vec![0]), Origin::Local),
        AnswerOutcome::Accepted
    );
    board.alert("the second PR opened", |a| {
        a.id.0 == format!("prs-opened:{}", second.id.0)
    });

    let gh = run.base.argv("gh");
    let bases: Vec<(String, String)> = gh
        .iter()
        .map(|a| {
            let at = |f: &str| {
                a.iter()
                    .find_map(|x| x.strip_prefix(&format!("{f}=")))
                    .unwrap()
                    .to_string()
            };
            assert_eq!(at("--repo"), "github.com/demo/proj");
            (at("--head"), at("--base"))
        })
        .collect();
    assert_eq!(
        bases,
        [
            (a_branch.clone(), "main".to_string()),
            (b_branch.clone(), a_branch.clone()),
            (d_branch.clone(), b_branch.clone()),
            (c_branch.clone(), a_branch.clone()),
        ],
        "each PR on its predecessor's branch"
    );
    assert!(gh.iter().all(|a| a[..2] == ["pr", "create"]), "{gh:?}");
    assert!(
        gh.iter().flatten().all(|a| a != "merge"),
        "gh pr merge never runs: {gh:?}"
    );
    let origin_refs: BTreeSet<String> = run
        .base
        .git(&run.origin, &["for-each-ref", "--format=%(refname)"])
        .lines()
        .map(str::to_string)
        .collect();
    let want: BTreeSet<String> = ["main", &a_branch, &b_branch, &c_branch, &d_branch]
        .iter()
        .map(|b| format!("refs/heads/{b}"))
        .collect();
    assert_eq!(origin_refs, want);
    assert_eq!(
        run.base.git(&run.origin, &["rev-parse", "refs/heads/main"]),
        main_before,
        "the base branch on origin never moves"
    );
    assert_eq!(
        run.base.git(&run.repo, &["rev-parse", "refs/heads/main"]),
        local_main,
        "nor the local base branch"
    );

    // 8. Decision rows, all the owner's.
    let snap = board.snap();
    let rows: Vec<_> = snap.decisions_recent.iter().collect();
    let sources: BTreeSet<String> = rows
        .iter()
        .filter_map(|d| d.source_alert.as_ref().map(|a| a.0.clone()))
        .collect();
    let want: BTreeSet<String> = [
        &review.id,
        &question.id,
        &signoff_c.id,
        &signoff_d.id,
        &first.id,
        &second.id,
    ]
    .iter()
    .map(|a| a.0.clone())
    .collect();
    assert_eq!(sources, want, "{rows:#?}");
    assert_eq!(rows.len(), 6, "{rows:#?}");
    assert!(rows.iter().all(|d| d.who == Who::Owner), "{rows:#?}");
    assert!(rows.iter().all(|d| d.project == "proj"), "{rows:#?}");

    // No permission-bypass flag reached any CLI.
    for name in ["claude", "codex", "gh"] {
        for argv in run.base.argv(name) {
            for a in &argv {
                let a = a.to_ascii_lowercase();
                assert!(!BYPASS.iter().any(|b| a.contains(b)), "{name}: {argv:?}");
            }
        }
    }
    assert!(!script.to_ascii_lowercase().contains("dangerously"));

    // Quit: every fake process pelhaim started goes with it.
    let pids = run.base.pids();
    drop(board);
    wait_until("every fake process to exit", || {
        pids.iter().all(|&p| !alive(p))
    });
    rt.shutdown_timeout(Duration::from_secs(5));

    let restored = Store::open(&run.data.join("pelhaim.db"))
        .unwrap()
        .load()
        .unwrap();
    let mut timed: Vec<String> = restored.timings.iter().map(|t| t.key.clone()).collect();
    timed.sort_unstable();
    let plan_key = |s: &str| format!("plan:{}/{s}", plan.0);
    assert_eq!(
        timed,
        [plan_key("a"), plan_key("b"), plan_key("d")],
        "c was marked complete by the owner and records nothing"
    );
    assert!(restored.decisions.iter().all(|d| d.who == Who::Owner));
    assert_eq!(restored.decisions.len(), 6);
}
