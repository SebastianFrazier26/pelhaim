use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use pelhaim_adapters::observe::{CLAUDE_TESTED, CODEX_TESTED, is_untested};
use pelhaim_core::Event;
use serde_json::Value;

use crate::config::{Config, ConfigError, Loaded};
use crate::env::{Env, expand_tilde};
use crate::keep_awake::detect;
use crate::run::{CATCH_UP_TIMEOUT, adapters, catch_up, keep_awake_search, runtime, this_os};

const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
const HELP_TIMEOUT: Duration = Duration::from_secs(5);
const CODEX_DOCTOR_TIMEOUT: Duration = Duration::from_secs(10);
const GIT_TIMEOUT: Duration = Duration::from_secs(5);
/// After the child exits, how long a descendant may hold its output pipes open.
const DRAIN: Duration = Duration::from_secs(1);

/// Every flag a launched or planning Claude is given (Tasks 12–14, S5's
/// `--strict-mcp-config`); `flag_lists_cover_every_launch_argv` keeps this in step.
pub const CLAUDE_FLAGS: &[&str] = &[
    "-p",
    "--output-format",
    "--input-format",
    "--verbose",
    "--session-id",
    "--resume",
    "-n",
    "--mcp-config",
    "--strict-mcp-config",
    "--allowedTools",
    "--disallowedTools",
    "--permission-mode",
    "--permission-prompts",
    PERMISSION_PROMPT_TOOL,
    "--model",
    "--max-budget-usd",
    "--json-schema",
];
/// S2: hidden from `claude --help`'s option list; only `--permission-prompts`'
/// description names it, so that description is where it is looked for.
const PERMISSION_PROMPT_TOOL: &str = "--permission-prompt-tool";
pub const CODEX_EXEC_FLAGS: &[&str] = &[
    "--json",
    "-C",
    "-c",
    "-s",
    "--approve-for-me",
    "-m",
    "--output-schema",
];
pub const CODEX_RESUME_FLAGS: &[&str] = &["--json", "-c", "--output-schema"];

/// S12: what `codex_resume_argv` passes; undocumented, so checked offline on this Codex.
const RESUME_KEYS: [&str; 4] = [
    "-c",
    "approval_policy=\"on-request\"",
    "-c",
    "approvals_reviewer=\"auto_review\"",
];
const KEYS_OK: &str = "codex resume approval keys ok";
const KEYS_UNVERIFIED: &str = "could not verify Codex resume keys";
const KEYS_REMINDER: &str =
    "codex resume uses undocumented -c approvals_reviewer (unverified on this Codex)";

/// S4 (owner decision 2026-11-24): printed on every run, launch on or off.
const AUTO_MODE_RISK: &str = "claude auto mode: network and outside-worktree actions are not \
                              asked (accepted risk, spec §10.1 R17)";

/// One line per check. Prints paths, versions and session ids only, never a value from
/// the environment or a transcript.
pub fn doctor(cfg: &Loaded, env: &dyn Env) -> String {
    let config = match &cfg.source {
        Some(p) => format!("config: {} ok", p.display()),
        None => "config: defaults ok".to_string(),
    };
    report(&cfg.config, config, env)
}

/// The report for a config that failed to load: the error, then every other check run
/// against the defaults.
pub fn doctor_config_error(err: &ConfigError, env: &dyn Env) -> String {
    report(&Config::default(), format!("config: error: {err}"), env)
}

fn report(cfg: &Config, config_line: String, env: &dyn Env) -> String {
    let claude = find_bin(&cfg.launch.claude_bin, env);
    let codex = find_bin(&cfg.launch.codex_bin, env);
    let mut lines = vec![
        cli_line("claude", claude.as_deref(), CLAUDE_TESTED),
        cli_line("codex", codex.as_deref(), CODEX_TESTED),
    ];
    if let Some(bin) = &claude {
        lines.extend(flag_lines("claude", bin, &["--help"], CLAUDE_FLAGS));
    }
    if let Some(bin) = &codex {
        lines.extend(flag_lines(
            "codex exec",
            bin,
            &["exec", "--help"],
            CODEX_EXEC_FLAGS,
        ));
        lines.extend(flag_lines(
            "codex exec resume",
            bin,
            &["exec", "resume", "--help"],
            CODEX_RESUME_FLAGS,
        ));
    }
    lines.push(resume_keys_line(codex.as_deref()));
    lines.push(gh_line(env));
    lines.push(AUTO_MODE_RISK.to_string());
    lines.extend(project_lines(cfg, env));
    lines.extend([
        config_line,
        data_dir_line(&Config::data_dir(env)),
        decision_log_line(&cfg.decision_log_path(env)),
        keep_awake_line(cfg, env),
        format!(
            "gpu: {}",
            pelhaim_gpu::adapter_info().unwrap_or_else(|| "none".into())
        ),
        untested_line(cfg, env),
    ]);
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

fn highest(tested: &[&str]) -> String {
    tested
        .iter()
        .find(|t| !tested.iter().any(|o| is_untested(o, &[t])))
        .map_or_else(|| "none".into(), |t| t.to_string())
}

fn cli_line(name: &str, bin: Option<&Path>, tested: &[&str]) -> String {
    let found = bin
        .and_then(version_of)
        .unwrap_or_else(|| "not found".into());
    format!("{name}: {found} (tested {})", highest(tested))
}

/// The binary launch would run (`[launch].claude_bin`, …), found only on `env`'s PATH: a
/// bare name is never handed to the OS, which would search this process's own PATH.
fn find_bin(name: &str, env: &dyn Env) -> Option<PathBuf> {
    if name.contains('/') {
        return Some(expand_tilde(name, env)).filter(|p| p.is_file());
    }
    let path = env.var("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

struct Captured {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs `bin args` in its own process group with no stdin; `None` when it cannot start or
/// outlives `timeout`, in which case the whole group is killed.
fn capture(bin: &Path, args: &[&str], timeout: Duration) -> Option<Captured> {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    let mut child = cmd.spawn().ok()?;
    // Read while the child runs: a help text larger than the pipe buffer would otherwise
    // block it until the timeout.
    let (tx, rx) = mpsc::channel();
    for (i, pipe) in [
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .enumerate()
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let _ = p.read_to_end(&mut buf);
            }
            let _ = tx.send((i, buf));
        });
    }
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                kill_group(&mut child);
                return None;
            }
        }
    };
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let drained = Instant::now() + DRAIN;
    for _ in 0..2 {
        let left = drained.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok((0, b)) => stdout = b,
            Ok((_, b)) => stderr = b,
            Err(_) => break,
        }
    }
    Some(Captured {
        code: status.code(),
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    if let Ok(raw) = i32::try_from(child.id())
        && let Some(pgid) = rustix::process::Pid::from_raw(raw)
    {
        let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs `<bin> --version`, which only reads. The first token shaped like a version wins:
/// `2.1.331 (Claude Code)`, `codex-cli 0.158.0`.
fn version_of(bin: &Path) -> Option<String> {
    parse_version(&capture(bin, &["--version"], VERSION_TIMEOUT)?.stdout)
}

/// One line per launch flag `<what> --help` does not list; `ok` when it lists them all.
fn flag_lines(what: &str, bin: &Path, args: &[&str], flags: &[&str]) -> Vec<String> {
    let Some(help) = capture(bin, args, HELP_TIMEOUT) else {
        return vec![format!("{what} --help: could not run it")];
    };
    let text = format!("{}\n{}", help.stdout, help.stderr);
    let missing: Vec<String> = flags
        .iter()
        .filter(|f| !help_lists(&text, f))
        .map(|f| format!("missing flag {f} in {what} --help (launch will fail)"))
        .collect();
    if missing.is_empty() {
        vec![format!("{what} launch flags: ok")]
    } else {
        missing
    }
}

fn help_lists(help: &str, flag: &str) -> bool {
    if flag == PERMISSION_PROMPT_TOOL {
        return has_token(&option_text(help, "--permission-prompts"), flag);
    }
    has_token(help, flag)
}

/// The option's own line and its wrapped description, up to the next option. A wrapped
/// line is one indented deeper than the option's: a wrapped line can itself start with a
/// flag (`--print: "host" …` in claude 2.1.353).
fn option_text(help: &str, option: &str) -> String {
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut lines = help.lines().skip_while(|l| !has_token(l, option));
    let Some(first) = lines.next() else {
        return String::new();
    };
    let own = indent(first);
    std::iter::once(first)
        .chain(lines.take_while(|l| !l.trim().is_empty() && indent(l) > own))
        .collect::<Vec<_>>()
        .join("\n")
}

/// `flag` as a whole token: `--mcp-config` is not found in `--strict-mcp-config`, nor
/// `-c` in `--config`.
fn has_token(text: &str, flag: &str) -> bool {
    let part = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
    text.match_indices(flag).any(|(i, _)| {
        let before = text[..i].chars().next_back();
        let after = text[i + flag.len()..].chars().next();
        !before.is_some_and(part) && !after.is_some_and(part)
    })
}

/// S12 (owner decision 2026-11-24, check revised 2026-11-25): `codex doctor --json` loads
/// the config with the resume keys and makes no model call, though it may look for updates
/// over the network. Only its `config.load` check and the "is ignored" startup warning
/// count: auth, update and runtime checks say nothing about the keys.
fn resume_keys_line(codex: Option<&Path>) -> String {
    let Some(bin) = codex else {
        return "codex resume approval keys: not checked (codex not found)".to_string();
    };
    let mut args = vec!["doctor", "--json"];
    args.extend(RESUME_KEYS);
    let Some(out) = capture(bin, &args, CODEX_DOCTOR_TIMEOUT) else {
        return KEYS_UNVERIFIED.to_string();
    };
    resume_keys_verdict(&out)
}

fn resume_keys_verdict(out: &Captured) -> String {
    let Some(checks) = doctor_json(&out.stdout) else {
        // A guess at an older Codex: clap's usage error, exit 2.
        let unknown = out.stderr.contains("unrecognized subcommand")
            || out.stderr.contains("unexpected argument");
        return if out.code == Some(2) && unknown {
            KEYS_REMINDER.to_string()
        } else {
            KEYS_UNVERIFIED.to_string()
        };
    };
    let Some(load) = checks.iter().find(|c| c["id"] == "config.load") else {
        return KEYS_UNVERIFIED.to_string();
    };
    let mut ignored: Vec<&str> = ["approval_policy", "approvals_reviewer"]
        .into_iter()
        .filter(|k| {
            let warning = format!("`{k}` is ignored");
            checks
                .iter()
                .any(|c| strings(&c["details"]).any(|s| s.contains(&warning)))
        })
        .collect();
    if load["status"] == "fail" && ignored.is_empty() {
        ignored.push("approvals_reviewer");
    }
    if ignored.is_empty() {
        KEYS_OK.to_string()
    } else {
        format!(
            "codex resume approval keys not recognised ({}): resumed Codex trains would run \
             with approval_policy=never",
            ignored.join(", ")
        )
    }
}

/// The checks of the JSON object on stdout (the whole output, else its last line). Codex
/// 0.158.0 keys `checks` by id; the spike notes had an array of objects with an `id`.
fn doctor_json(stdout: &str) -> Option<Vec<Value>> {
    let parsed = serde_json::from_str::<Value>(stdout.trim())
        .ok()
        .or_else(|| {
            stdout
                .lines()
                .rev()
                .find_map(|l| serde_json::from_str::<Value>(l.trim()).ok())
        })?;
    match parsed.get("checks")? {
        Value::Array(a) => Some(a.clone()),
        Value::Object(o) => Some(
            o.iter()
                .map(|(id, c)| {
                    let mut c = c.clone();
                    if let Value::Object(m) = &mut c {
                        m.entry("id").or_insert_with(|| Value::String(id.clone()));
                    }
                    c
                })
                .collect(),
        ),
        _ => None,
    }
}

fn strings(v: &Value) -> Box<dyn Iterator<Item = &str> + '_> {
    match v {
        Value::String(s) => Box::new(std::iter::once(s.as_str())),
        Value::Array(a) => Box::new(a.iter().flat_map(strings)),
        Value::Object(o) => Box::new(o.values().flat_map(strings)),
        _ => Box::new(std::iter::empty()),
    }
}

/// Yes or no only: `gh auth status` prints the account and token scopes.
fn gh_line(env: &dyn Env) -> String {
    let Some(gh) = find_bin("gh", env) else {
        return "gh: not found".to_string();
    };
    let ok = capture(&gh, &["auth", "status"], VERSION_TIMEOUT).is_some_and(|o| o.code == Some(0));
    format!("gh auth: {}", if ok { "yes" } else { "no" })
}

/// Read-only git per configured project with a path. The origin's URL is never printed:
/// it can carry a token.
fn project_lines(cfg: &Config, env: &dyn Env) -> Vec<String> {
    let with_path: Vec<_> = cfg
        .project
        .iter()
        .filter_map(|p| Some((p, expand_tilde(p.path.as_deref()?, env))))
        .collect();
    if with_path.is_empty() {
        return Vec::new();
    }
    let Some(git) = find_bin("git", env) else {
        return vec!["projects: git not found".to_string()];
    };
    let yes = |b: bool| if b { "yes" } else { "no" };
    with_path
        .into_iter()
        .map(|(p, root)| {
            let root = root.to_string_lossy();
            let run = |args: &[&str]| {
                let mut all = vec!["-C", root.as_ref()];
                all.extend(args);
                capture(&git, &all, GIT_TIMEOUT).filter(|o| o.code == Some(0))
            };
            let repo = run(&["rev-parse", "--git-dir"]).is_some();
            let base_ref = format!("refs/heads/{}", p.base_branch);
            let base = repo && run(&["rev-parse", "--verify", "--quiet", &base_ref]).is_some();
            let origin = repo
                && run(&["remote"]).is_some_and(|o| o.stdout.lines().any(|l| l.trim() == "origin"));
            format!(
                "project {}: git repo {}, base branch {} {}, origin {}",
                p.slug,
                yes(repo),
                p.base_branch,
                yes(base),
                yes(origin)
            )
        })
        .collect()
}

fn parse_version(out: &str) -> Option<String> {
    out.split_whitespace()
        .find(|t| {
            t.starts_with(|c: char| c.is_ascii_digit())
                && t.contains('.')
                && t.chars().all(|c| c.is_ascii_digit() || c == '.')
        })
        .map(str::to_string)
}

fn data_dir_line(dir: &Path) -> String {
    let ok = std::fs::create_dir_all(dir).is_ok() && tempfile_probe(dir);
    let state = if ok { "writable" } else { "not writable" };
    format!("data dir: {} {state}", dir.display())
}

fn tempfile_probe(dir: &Path) -> bool {
    let probe = dir.join(format!(".pelhaim-doctor-{}", std::process::id()));
    let ok = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// Never opens the log for writing: the owner's real file has a second writer (§7.6).
fn decision_log_line(path: &Path) -> String {
    let state = match std::fs::metadata(path) {
        Ok(m) if m.permissions().readonly() => "not writable",
        Ok(_) => "found",
        Err(_) => "not found",
    };
    format!("decision log: {} {state}", path.display())
}

fn keep_awake_line(cfg: &Config, env: &dyn Env) -> String {
    let os = this_os();
    let name = match detect(&keep_awake_search(os, env), os) {
        Some(crate::keep_awake::Mechanism::Caffeinate(_)) => "caffeinate",
        Some(crate::keep_awake::Mechanism::SystemdInhibit(_)) => "systemd-inhibit",
        None => "none",
    };
    if cfg.keep_awake.enabled {
        format!("keep awake: {name}")
    } else {
        format!("keep awake: {name} (disabled in config)")
    }
}

/// Explains the ⚠ tick: sessions whose CLI version is newer than any tested one.
fn untested_line(cfg: &Config, env: &dyn Env) -> String {
    let events = runtime()
        .map_err(anyhow::Error::from)
        .and_then(|rt| rt.block_on(catch_up(adapters(cfg, env, true), CATCH_UP_TIMEOUT)));
    match events {
        Ok(events) => {
            let ids: BTreeSet<&str> = events
                .iter()
                .filter_map(|e| match e {
                    Event::FormatUntested { key, .. } => Some(key.session_id()),
                    _ => None,
                })
                .collect();
            if ids.is_empty() {
                "format untested: none".into()
            } else {
                format!(
                    "format untested: {}",
                    ids.into_iter().collect::<Vec<_>>().join(", ")
                )
            }
        }
        Err(e) => format!("format untested: unknown ({e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parsing() {
        assert_eq!(
            parse_version("2.1.331 (Claude Code)\n").as_deref(),
            Some("2.1.331")
        );
        assert_eq!(
            parse_version("codex-cli 0.162.1").as_deref(),
            Some("0.162.1")
        );
        assert_eq!(parse_version("no version here"), None);
        assert_eq!(parse_version("v1"), None);
    }

    fn flags_in(argv: &[String]) -> BTreeSet<String> {
        argv.iter()
            .filter(|a| a.starts_with('-'))
            .cloned()
            .collect()
    }

    /// Doctor checks exactly what launch passes: every flag in every argv Tasks 12–14
    /// build, for both permission postures, is in the lists `doctor` looks for.
    #[test]
    fn flag_lists_cover_every_launch_argv() {
        use crate::config::Rule;
        use pelhaim_adapters::launch::{
            ClaudeLaunch, CodexLaunch, claude_argv, codex_argv, codex_resume_argv,
        };
        use pelhaim_core::{LaunchSpec, PlanStep, SessionKey, StationId, Tool, TrainId};

        let auto = Config::default();
        let mut asks = Config::default();
        asks.approval.worktree_exec = Rule::Ask;
        asks.approval.network = Rule::Allow;
        let step = PlanStep {
            id: "a".into(),
            title: "Lay the groundwork".into(),
            detail: String::new(),
            depends_on: Vec::new(),
            tool: Tool::Claude,
            model: Some("m".into()),
            estimate_hours: Some(1.0),
            design: false,
            security: false,
            signoff: Vec::new(),
            acceptance: Vec::new(),
            keyword_override: false,
            skip: false,
        };
        let spec = LaunchSpec {
            train: TrainId(1),
            station: StationId(1),
            tool: Tool::Claude,
            project: "proj".into(),
            step,
            goal: "g".into(),
            base_branch: "main".into(),
            worktree: PathBuf::from("/w"),
            train_number: 1,
            resume: None,
            park_allowed: true,
            feedback: None,
        };
        let resumed = LaunchSpec {
            resume: Some(SessionKey::claude("00000000-0000-4000-8000-000000000001")),
            ..spec.clone()
        };
        let (mut claude, mut exec, mut resume) =
            (BTreeSet::new(), BTreeSet::new(), BTreeSet::new());
        for cfg in [&auto, &asks] {
            let policy = crate::policy::resolve(cfg, "proj");
            let l = ClaudeLaunch {
                bin: PathBuf::from("claude"),
                exe: PathBuf::from("pelhaim"),
                mcp_dir: PathBuf::from("/m"),
                permission_args: crate::policy::claude_permission_args(&policy),
                env: Vec::new(),
                max_budget_usd: Some(1.0),
            };
            for s in [&spec, &resumed] {
                claude.extend(flags_in(&claude_argv(&l, s, "id", Path::new("/m/c.json"))));
            }
            let l = CodexLaunch {
                bin: PathBuf::from("codex"),
                schema_dir: PathBuf::from("/s"),
                permission_args: crate::policy::codex_permission_args(&policy),
                env: Vec::new(),
            };
            exec.extend(flags_in(&codex_argv(&l, &spec, "p", Path::new("/s/x"))));
            resume.extend(flags_in(&codex_resume_argv(
                &l,
                "t",
                "p",
                Path::new("/s/x"),
            )));
        }
        let src = include_str!("orchestrator.rs");
        let planner = &src[src.find("async fn run_planner").unwrap()..];
        let planner = &planner[..planner.find(".current_dir(root)").unwrap()];
        claude.extend(
            planner
                .split('"')
                .skip(1)
                .step_by(2)
                .filter(|s| s.starts_with('-'))
                .map(str::to_string),
        );
        let set = |l: &[&str]| l.iter().map(|s| s.to_string()).collect::<BTreeSet<_>>();
        assert_eq!(claude, set(CLAUDE_FLAGS));
        assert_eq!(exec, set(CODEX_EXEC_FLAGS));
        assert_eq!(resume, set(CODEX_RESUME_FLAGS));
        assert!(
            RESUME_KEYS.iter().all(|k| codex_resume_argv(
                &CodexLaunch {
                    bin: PathBuf::from("codex"),
                    schema_dir: PathBuf::from("/s"),
                    permission_args: vec!["--approve-for-me".into()],
                    env: Vec::new(),
                },
                "t",
                "p",
                Path::new("/s/x")
            )
            .contains(&k.to_string())),
            "doctor checks the keys resume passes"
        );
    }

    #[test]
    fn whole_token_flag_match() {
        assert!(has_token("  --mcp-config <c>", "--mcp-config"));
        assert!(!has_token("  --strict-mcp-config", "--mcp-config"));
        assert!(!has_token("  -c, --config", "-C"));
        assert!(has_token("  -C, --cd <DIR>", "-C"));
        assert!(!has_token("--permission-prompts", "--permission-prompt"));
        let help = "  --permission-prompts <m>   host (the SDK host\n      or --permission-prompt-tool)\n  --model <m>   x\n";
        assert!(help_lists(help, PERMISSION_PROMPT_TOOL));
        let elsewhere =
            "  --permission-prompts <m>   host\n  --model <m>  see --permission-prompt-tool\n";
        assert!(
            !help_lists(elsewhere, PERMISSION_PROMPT_TOOL),
            "only the --permission-prompts description counts"
        );
    }

    #[test]
    fn wrapped_description_line_starting_with_a_flag() {
        let help =
            include_str!("../tests/fixtures/doctor/claude-2.1.353-help-permission-prompts.txt");
        assert!(help_lists(help, PERMISSION_PROMPT_TOOL));
        let text = option_text(help, "--permission-prompts");
        assert!(text.ends_with("\"host\")"), "{text}");
        assert!(!text.contains("--plugin-dir"), "{text}");
    }

    fn codex_doctor(load_status: &str, load_details: &Value) -> Captured {
        let doc = serde_json::json!({
            "schemaVersion": 1,
            "overallStatus": "warning",
            "codexVersion": "0.158.0",
            "checks": {
                "config.load": {
                    "id": "config.load",
                    "category": "config",
                    "status": load_status,
                    "summary": "config loaded",
                    "details": load_details,
                    "remediation": null,
                    "durationMs": 3
                },
                "mcp.config": {
                    "id": "mcp.config",
                    "category": "mcp",
                    "status": "warning",
                    "summary": "an MCP server could not be reached",
                    "details": {"server": "example"},
                    "remediation": "check the server",
                    "durationMs": 12
                },
                "state.rollout_db_parity": {
                    "id": "state.rollout_db_parity",
                    "category": "state",
                    "status": "warning",
                    "summary": "rollout files and state db differ",
                    "details": {},
                    "remediation": null,
                    "durationMs": 1
                }
            }
        });
        Captured {
            code: Some(0),
            stdout: doc.to_string(),
            stderr: String::new(),
        }
    }

    /// The shape and the three outcomes recorded against codex 0.158.0 (synthetic values).
    #[test]
    fn resume_keys_on_codex_0_158_doctor_shape() {
        let none = serde_json::json!({});
        assert_eq!(resume_keys_verdict(&codex_doctor("ok", &none)), KEYS_OK);

        let ignored = |key: &str| {
            serde_json::json!({
                "startup warning": format!(
                    "Codex is ignoring 1 unrecognized configuration setting. Check for typos \
                     or deprecated settings.\n  session-flags: `{key}` is ignored."
                ),
                "startup warnings": "1"
            })
        };
        let verdict = resume_keys_verdict(&codex_doctor("warning", &ignored("approvals_reviewer")));
        assert!(
            verdict.starts_with("codex resume approval keys not recognised (approvals_reviewer)"),
            "{verdict}"
        );
        assert_eq!(
            resume_keys_verdict(&codex_doctor("warning", &ignored("some_other_key"))),
            KEYS_OK,
            "a warning about another key says nothing about ours"
        );
        assert_eq!(
            resume_keys_verdict(&codex_doctor("warning", &ignored("approvals_reviewerX"))),
            KEYS_OK,
            "a key that only starts like ours is not ours"
        );

        let mut failed = codex_doctor("fail", &none);
        failed.code = Some(1);
        failed.stdout = failed
            .stdout
            .replace("\"config loaded\"", "\"config could not be loaded\"");
        assert!(
            resume_keys_verdict(&failed).starts_with("codex resume approval keys not recognised"),
        );

        let without_load = Captured {
            code: Some(0),
            stdout: r#"{"checks": {"auth.login": {"status": "ok", "details": {}}}}"#.into(),
            stderr: String::new(),
        };
        assert_eq!(resume_keys_verdict(&without_load), KEYS_UNVERIFIED);
        let keyed_without_id = Captured {
            code: Some(0),
            stdout: r#"{"checks": {"config.load": {"status": "ok", "details": {}}}}"#.into(),
            stderr: String::new(),
        };
        assert_eq!(resume_keys_verdict(&keyed_without_id), KEYS_OK);
    }

    #[test]
    fn highest_tested_version() {
        assert_eq!(highest(CODEX_TESTED), "0.162.1");
        assert_eq!(highest(&["0.162.1", "0.158.0"]), "0.162.1");
        assert_eq!(highest(CLAUDE_TESTED), "2.1.332");
    }
}
