//! `pelhaim-fake-cli`: acts as `claude`, `codex` or `gh`, chosen by `PELHAIM_FAKE_NAME`
//! (set by the wrapper `install` writes) or else by its argv[0] basename.
//!
//! Every run appends `{"pid","cwd","argv"}` to `<dir>/argv-<name>.log`.
//!
//! - `gh` prints `https://example.invalid/pr/<n>` (n = its own run count), or fails when
//!   `<dir>/gh-fail` exists.
//! - `claude` with `--json-schema` reads stdin to EOF and plays `scripts/planner.json` (F27).
//! - Otherwise the step title comes from the `pelhaim-milestone:` line (estimate stripped):
//!   from the first stdin message for `claude`, from the prompt argument for `codex`. The
//!   fake plays `<dir>/scripts/<title, lowercased, non-alphanumerics as '-'>.json`.
//! - `codex exec resume` whose text has no marker plays `scripts/resume-<text, same rule>.json`.
//! - `codex` notes `stdin null` or `stdin not null`, then reads stdin to EOF as `codex exec`
//!   does when stdin is not a TTY (S15), noting `stdin <n> bytes`.
//!
//! A script is a JSON list of steps:
//! - `{"emit": v}`: one stdout line, `v` itself when it is a string, else its JSON.
//! - `{"await_stdin": "<type>"}`: reads stdin until a JSON line of that `type` arrives.
//! - `{"run": [argv…], "background": bool}`: runs a command, waiting unless `background`.
//! - `{"sleep_ms": n}`, `{"exit": n}`.
//! - `{"await_file": "<name>"}`: waits until `<dir>/<name>` exists, so a test can hold a
//!   process in mid-turn and release it.
//! - `{"on_interrupt": "ack" | "ignore" | "result-then-ack" | "ack-only"}`: how an in-band
//!   interrupt control request is answered (default `ack`, as Claude 2.1.332 does).
//! - `{"ignore": ["stdin_eof", "sigint"]}`: survive those, to reach later shutdown rungs.
//!
//! `claude` or `codex` run with `--help`, with `--version`, or as `doctor` (as
//! `pelhaim doctor` runs them) plays a canned reply instead; see `canned_name`.
//!
//! After the last step the fake idles like Claude between turns: stdin EOF exits 0.
//! A SIGINT that is not ignored emits Claude's aborted `result` and exits 0 (S9); as `codex`
//! it exits 130 with no output (Codex's own SIGINT output was not recorded in the spike).
//! Every stdin line goes to `stdin-<name>.log` as `{"pid","line"}`; lifecycle notes
//! (`eof`, `sigint`, `acked`, …) go to `events-<name>.log`.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::mpsc;

const NO_SCRIPT: i32 = 98;
const NO_TITLE: i32 = 97;

#[derive(Clone, Copy, PartialEq)]
enum OnInterrupt {
    Ack,
    Ignore,
    ResultThenAck,
    AckOnly,
}

struct Fake {
    name: String,
    dir: PathBuf,
    pid: u32,
    session: Option<String>,
}

impl Fake {
    fn append(&self, file: &str, line: &str) {
        append(&self.dir, file, line);
    }

    fn note(&self, what: &str) {
        self.append(&format!("events-{}.log", self.name), what);
    }

    fn emit(&self, v: &Value) {
        let line = match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }

    fn aborted_result(&self) -> Value {
        json!({"type":"result","subtype":"error_during_execution","is_error":true,
               "terminal_reason":"aborted_streaming","session_id":self.session})
    }

    fn ack(&self, id: &str) -> Value {
        json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":{}}})
    }

    fn script(&self, name: &str) -> Vec<Value> {
        let path = self.dir.join("scripts").join(format!("{name}.json"));
        let Ok(bytes) = fs::read(&path) else {
            eprintln!("pelhaim-fake-cli: no script {}", path.display());
            finish(NO_SCRIPT);
        };
        match serde_json::from_slice(&bytes) {
            Ok(Value::Array(steps)) => steps,
            _ => {
                eprintln!(
                    "pelhaim-fake-cli: {} is not a list of steps",
                    path.display()
                );
                finish(NO_SCRIPT);
            }
        }
    }
}

struct Player<'a> {
    fake: &'a Fake,
    stdin: mpsc::UnboundedReceiver<Option<String>>,
    sigint: Signal,
    on_interrupt: OnInterrupt,
    ignore_eof: bool,
    ignore_sigint: bool,
    eof: bool,
    /// Kept, never waited: they live until the test kills the fake's process group.
    background: Vec<std::process::Child>,
}

impl Player<'_> {
    /// Reads stdin until a line of type `want` (or, with `None`, until EOF), answering
    /// interrupts and SIGINT on the way.
    async fn wait_for(&mut self, want: Option<&str>) {
        loop {
            tokio::select! {
                msg = self.stdin.recv(), if !self.eof => match msg.flatten() {
                    Some(line) => {
                        let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                        if v["type"] == "control_request" && v["request"]["subtype"] == "interrupt" {
                            self.interrupt(v["request_id"].as_str().unwrap_or(""));
                        } else if want.is_some_and(|w| v["type"] == w) {
                            return;
                        }
                    }
                    None => {
                        self.eof = true;
                        if self.ignore_eof {
                            self.fake.note("eof ignored");
                        } else {
                            self.fake.note("eof");
                            finish(0);
                        }
                    }
                },
                _ = self.sigint.recv() => self.on_sigint(),
            }
        }
    }

    fn interrupt(&self, id: &str) {
        self.fake.note("interrupt");
        match self.on_interrupt {
            OnInterrupt::Ignore => self.fake.note("interrupt ignored"),
            OnInterrupt::Ack => {
                self.fake.emit(&self.fake.ack(id));
                self.fake.note("acked");
                self.fake.emit(&self.fake.aborted_result());
            }
            OnInterrupt::AckOnly => {
                self.fake.emit(&self.fake.ack(id));
                self.fake.note("acked");
            }
            OnInterrupt::ResultThenAck => {
                self.fake.emit(&json!({"type":"result","subtype":"success","is_error":false,
                    "terminal_reason":"completed","result":"<text>","session_id":self.fake.session}));
                self.fake.note("result before ack");
                self.fake.emit(&self.fake.ack(id));
                self.fake.note("acked");
            }
        }
    }

    fn on_sigint(&self) {
        if self.ignore_sigint {
            self.fake.note("sigint ignored");
            return;
        }
        self.fake.note("sigint");
        if self.fake.name == "codex" {
            finish(130);
        }
        self.fake.emit(&self.fake.aborted_result());
        self.fake.note("result after sigint");
        finish(0);
    }

    async fn play(&mut self, steps: &[Value]) {
        for step in steps {
            // `background` is a modifier of `run`, never a step of its own.
            let Some((kind, arg)) = step
                .as_object()
                .and_then(|o| o.iter().find(|(k, _)| k.as_str() != "background"))
            else {
                continue;
            };
            match kind.as_str() {
                "emit" => self.fake.emit(arg),
                "await_stdin" => self.wait_for(Some(arg.as_str().unwrap_or("user"))).await,
                "sleep_ms" => {
                    let ms = arg.as_u64().unwrap_or(0);
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_millis(ms)) => {}
                        _ = self.sigint.recv() => self.on_sigint(),
                    }
                }
                "await_file" => {
                    let path = self.fake.dir.join(arg.as_str().unwrap_or("release"));
                    while !path.exists() {
                        tokio::select! {
                            () = tokio::time::sleep(Duration::from_millis(10)) => {}
                            _ = self.sigint.recv() => self.on_sigint(),
                        }
                    }
                }
                "exit" => finish(i32::try_from(arg.as_i64().unwrap_or(0)).unwrap_or(1)),
                "run" => self.run(arg, step["background"] == true),
                "on_interrupt" => {
                    self.on_interrupt = match arg.as_str() {
                        Some("ignore") => OnInterrupt::Ignore,
                        Some("result-then-ack") => OnInterrupt::ResultThenAck,
                        Some("ack-only") => OnInterrupt::AckOnly,
                        _ => OnInterrupt::Ack,
                    }
                }
                "ignore" => {
                    for what in arg.as_array().into_iter().flatten() {
                        match what.as_str() {
                            Some("stdin_eof") => self.ignore_eof = true,
                            Some("sigint") => self.ignore_sigint = true,
                            _ => {}
                        }
                    }
                }
                other => {
                    eprintln!("pelhaim-fake-cli: unknown step {other}");
                    finish(NO_SCRIPT);
                }
            }
        }
    }

    fn run(&mut self, argv: &Value, background: bool) {
        let argv: Vec<&str> = argv
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let Some((program, args)) = argv.split_first() else {
            return;
        };
        let mut cmd = Command::new(program);
        cmd.args(args);
        if background {
            self.background
                .push(cmd.spawn().expect("spawn background step"));
        } else {
            let _ = cmd.status();
        }
    }
}

/// One whole line per write, so concurrent fakes appending to one log never interleave.
fn append(dir: &Path, file: &str, line: &str) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(file))
        .expect("open fake log");
    f.write_all(format!("{line}\n").as_bytes())
        .expect("write fake log");
}

/// Exits at once: tokio's stdin reader sits on a blocking thread a runtime drop would wait for.
fn finish(code: i32) -> ! {
    let _ = std::io::stdout().flush();
    std::process::exit(code)
}

fn script_name(title: &str) -> String {
    title
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

fn title_in(text: &str) -> Option<String> {
    pelhaim_core::parse_milestones(text)
        .into_iter()
        .next()
        .map(|m| m.name)
}

fn message_text(line: &str) -> String {
    let v: Value = serde_json::from_str(line).unwrap_or(Value::Null);
    match &v["message"]["content"] {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let at = args.iter().position(|a| a == flag)?;
    args.get(at + 1).cloned()
}

async fn agent(fake: &Fake, args: &[String]) {
    let sigint = signal(SignalKind::interrupt()).expect("install the SIGINT handler");
    let (tx, rx) = mpsc::unbounded_channel();
    if fake.name == "claude" {
        let log = format!("stdin-{}.log", fake.name);
        let (dir, pid) = (fake.dir.clone(), fake.pid);
        tokio::spawn(async move {
            let mut lines = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                append(&dir, &log, &json!({"pid": pid, "line": line}).to_string());
                if tx.send(Some(line)).is_err() {
                    return;
                }
            }
            let _ = tx.send(None);
        });
    } else {
        // A pipe the parent closes at once reads the same as /dev/null, so compare devices.
        let null = |p: &str| fs::metadata(p).map(|m| (m.file_type().is_char_device(), m.rdev()));
        if null("/dev/stdin").ok() == null("/dev/null").ok() {
            fake.note("stdin null");
        } else {
            fake.note("stdin not null");
        }
        let mut piped = Vec::new();
        let n = std::io::stdin().read_to_end(&mut piped).unwrap_or(0);
        fake.note(&format!("stdin {n} bytes"));
        let _ = tx.send(None);
    }
    let mut player = Player {
        fake,
        stdin: rx,
        sigint,
        on_interrupt: OnInterrupt::Ack,
        ignore_eof: false,
        ignore_sigint: false,
        eof: false,
        background: Vec::new(),
    };

    let script = if fake.name == "claude" && args.iter().any(|a| a == "--json-schema") {
        while player.stdin.recv().await.flatten().is_some() {}
        player.eof = true;
        "planner".to_string()
    } else {
        let text = if fake.name == "claude" {
            player
                .stdin
                .recv()
                .await
                .flatten()
                .map(|l| message_text(&l))
                .unwrap_or_default()
        } else {
            args.iter()
                .rev()
                .find(|a| title_in(a).is_some())
                .cloned()
                .unwrap_or_default()
        };
        let resume =
            fake.name == "codex" && args.get(..2) == Some(&["exec".into(), "resume".into()]);
        match title_in(&text) {
            Some(title) => script_name(&title),
            None if resume => {
                let text = args.last().cloned().unwrap_or_default();
                format!("resume-{}", script_name(&text))
            }
            None => {
                eprintln!("pelhaim-fake-cli: no pelhaim-milestone line in the prompt");
                finish(NO_TITLE);
            }
        }
    };
    let steps = fake.script(&script);
    player.play(&steps).await;
    player.wait_for(None).await;
    // Reached only with stdin EOF ignored and SIGINT handled: park until killed.
    loop {
        player.sigint.recv().await;
        player.on_sigint();
    }
}

/// `--help`, `--version` and `doctor` runs, which a launch never makes: `cli`, then the
/// leading subcommand words, then `help` or `version` (`exec resume --help` →
/// `cli-exec-resume-help`, `doctor --json -c …` → `cli-doctor`).
fn canned_name(args: &[String]) -> Option<String> {
    let flag = if args.iter().any(|a| a == "--help") {
        Some("help")
    } else if args.iter().any(|a| a == "--version") {
        Some("version")
    } else if args.first().is_some_and(|a| a == "doctor") {
        None
    } else {
        return None;
    };
    let words = args.iter().take_while(|a| !a.starts_with('-'));
    let parts: Vec<&str> = std::iter::once("cli")
        .chain(words.map(String::as_str))
        .chain(flag)
        .collect();
    Some(parts.join("-"))
}

/// Plays `<dir>/scripts/<name>/<canned>.json` (`emit`, `exit` and `sleep_ms` steps); with
/// no such script it fails as clap does for an unknown subcommand.
fn canned(fake: &Fake, canned: &str, args: &[String]) -> i32 {
    let path = fake
        .dir
        .join("scripts")
        .join(&fake.name)
        .join(format!("{canned}.json"));
    let Ok(bytes) = fs::read(&path) else {
        let word = args.first().map_or("", String::as_str);
        eprintln!("error: unrecognized subcommand '{word}'");
        return 2;
    };
    let Ok(Value::Array(steps)) = serde_json::from_slice(&bytes) else {
        eprintln!(
            "pelhaim-fake-cli: {} is not a list of steps",
            path.display()
        );
        return NO_SCRIPT;
    };
    for step in &steps {
        if let Some(v) = step.get("emit") {
            fake.emit(v);
        } else if let Some(code) = step.get("exit").and_then(Value::as_i64) {
            return i32::try_from(code).unwrap_or(1);
        } else if let Some(ms) = step.get("sleep_ms").and_then(Value::as_u64) {
            std::thread::sleep(Duration::from_millis(ms));
        }
    }
    0
}

fn gh(fake: &Fake) -> i32 {
    if fake.dir.join("gh-fail").exists() {
        eprintln!("gh: failure requested by the test");
        return 1;
    }
    let runs = fs::read_to_string(fake.dir.join("argv-gh.log"))
        .map(|s| s.lines().count())
        .unwrap_or(1);
    println!("https://example.invalid/pr/{runs}");
    0
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let argv0 = args.first().cloned().unwrap_or_default();
    let name = std::env::var("PELHAIM_FAKE_NAME").unwrap_or_else(|_| {
        Path::new(&argv0)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let dir = std::env::var_os("PELHAIM_FAKE_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            Path::new(&argv0)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| {
            eprintln!("pelhaim-fake-cli: no PELHAIM_FAKE_DIR and no directory in argv[0]");
            finish(2);
        });
    let rest = &args[1.min(args.len())..];
    let fake = Fake {
        session: flag_value(rest, "--session-id").or_else(|| flag_value(rest, "--resume")),
        name,
        dir,
        pid: std::process::id(),
    };
    let cwd = std::env::current_dir().unwrap_or_default();
    fake.append(
        &format!("argv-{}.log", fake.name),
        &json!({"pid": fake.pid, "cwd": cwd, "argv": rest}).to_string(),
    );

    match fake.name.as_str() {
        "gh" => finish(gh(&fake)),
        "claude" | "codex" if let Some(name) = canned_name(rest) => {
            finish(canned(&fake, &name, rest));
        }
        "claude" | "codex" => {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build the fake's runtime");
            rt.block_on(agent(&fake, rest));
            finish(0);
        }
        other => {
            eprintln!("pelhaim-fake-cli: cannot act as {other:?}");
            finish(2);
        }
    }
}
