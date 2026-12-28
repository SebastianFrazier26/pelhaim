#![cfg(unix)]
//! The conversation writer against tempdir data dirs and fake homes; never the real home.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pelhaim::conversations::perms::{self, PermError};
use pelhaim::conversations::{
    ConvCmd, ConvHandle, ConvInit, IndexSink, RESET_MARKER, WriterCfg, apply_ops, command_channel,
    record_json,
};
use pelhaim_adapters::conv::{Origin, RawLine};
use pelhaim_core::conversation::{ConvKind, Record, Src};
use pelhaim_core::testkit::ts;
use pelhaim_core::{OrchEvent, SessionKey, Tool, TrainId, Ts};
use pelhaim_store::Store;
use tokio::sync::mpsc;

/// Made up; matches the AWS key shape only.
const FAKE_AWS: &str = "AKIAFAKEFAKEFAKEFAKE";

struct Rig {
    dir: tempfile::TempDir,
    clock: Arc<Mutex<Ts>>,
    save: bool,
    redact: bool,
    keep_days: u32,
    max_total: u64,
}

struct Running {
    handle: ConvHandle,
    events: mpsc::Receiver<OrchEvent>,
}

impl Rig {
    fn new() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        for d in ["home/.claude", "home/.codex", "data", "src"] {
            fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        Rig {
            dir,
            clock: Arc::new(Mutex::new(ts("2026-12-28T10:00:00Z"))),
            save: true,
            redact: true,
            keep_days: 90,
            max_total: 2 << 30,
        }
    }

    fn p(&self, rel: &str) -> PathBuf {
        self.dir.path().join(rel)
    }

    fn data(&self) -> PathBuf {
        self.p("data")
    }

    fn root(&self) -> PathBuf {
        self.data().join("conversations")
    }

    fn db(&self) -> PathBuf {
        self.data().join("pelhaim.db")
    }

    fn set_now(&self, t: &str) {
        *self.clock.lock().unwrap() = ts(t);
    }

    fn cfg(&self) -> WriterCfg {
        let clock = self.clock.clone();
        WriterCfg {
            root: self.root(),
            homes: vec![self.p("home/.claude"), self.p("home/.codex")],
            save: self.save,
            redact: self.redact,
            keep_days: self.keep_days,
            max_total: self.max_total,
            local_offset: chrono::FixedOffset::east_opt(0).unwrap(),
            now: Arc::new(move || *clock.lock().unwrap()),
        }
    }

    /// The writer with the store as its index, as after a (re)start.
    fn start(&self) -> Running {
        let store = Store::open(&self.db()).unwrap();
        let init = ConvInit::load(&store).unwrap();
        let mut store = store;
        let sink: IndexSink = Box::new(move |ops| apply_ops(&mut store, &ops).unwrap());
        self.start_with(init, sink)
    }

    fn start_with(&self, init: ConvInit, sink: IndexSink) -> Running {
        let (tx, events) = mpsc::channel(64);
        let handle = ConvHandle::spawn(self.cfg(), init, sink, tx, None, command_channel());
        Running { handle, events }
    }

    fn store(&self) -> Store {
        Store::open(&self.db()).unwrap()
    }

    fn file(&self, key: &str) -> PathBuf {
        let name = pelhaim_core::conversation::key_file_name(&SessionKey(key.into())).unwrap();
        self.root().join("_unsorted").join(name)
    }
}

impl Running {
    fn send(&self, l: RawLine) {
        self.handle.sink().blocking_send(l).unwrap();
    }

    fn cmd(&self, c: ConvCmd) {
        self.handle.commands().blocking_send(c).unwrap();
    }

    fn flush(&self) {
        self.handle.flush_blocking();
    }

    fn failures(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        while let Ok(e) = self.events.try_recv() {
            match e {
                OrchEvent::ConversationsFailed { reason } => out.push(reason),
                OrchEvent::ConversationsResumed => out.push("resumed".into()),
                _ => {}
            }
        }
        out
    }
}

fn mode(p: &Path) -> u32 {
    fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777
}

fn chmod(p: &Path, m: u32) {
    fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
}

fn observe(source: &Path, identity: (u64, u64), offset: u64, line: &str) -> RawLine {
    RawLine {
        origin: Origin::Observe {
            tool: Tool::Claude,
            source: source.to_path_buf(),
            identity: Some(identity),
            offset,
            end: offset + line.len() as u64 + 1,
        },
        key: Some(SessionKey::claude("S1")),
        line: line.as_bytes().to_vec(),
    }
}

/// Lines as a tailer would send them, from offset 0.
fn observe_all(source: &Path, identity: (u64, u64), lines: &[&str]) -> Vec<RawLine> {
    let mut off = 0;
    lines
        .iter()
        .map(|l| {
            let r = observe(source, identity, off, l);
            off += l.len() as u64 + 1;
            r
        })
        .collect()
}

fn owner(key: &str, text: &str) -> RawLine {
    RawLine {
        origin: Origin::Owner { train: None },
        key: Some(SessionKey(key.into())),
        line: serde_json::json!({ "text": text, "how": "message" })
            .to_string()
            .into_bytes(),
    }
}

fn launch(key: Option<&str>, line: &str) -> RawLine {
    RawLine {
        origin: Origin::Launch {
            kind: ConvKind::Launched,
            train: Some(TrainId(1)),
            project: None,
        },
        key: key.map(|k| SessionKey(k.into())),
        line: line.as_bytes().to_vec(),
    }
}

fn console(text: &str) -> RawLine {
    RawLine {
        origin: Origin::Console,
        key: None,
        line: serde_json::json!({ "text": text }).to_string().into_bytes(),
    }
}

fn lines_of(p: &Path) -> Vec<String> {
    fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn records(p: &Path) -> Vec<Record> {
    lines_of(p)
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn line_texts(p: &Path) -> Vec<String> {
    records(p)
        .into_iter()
        .map(|r| match r.rec {
            serde_json::Value::Object(o) if o.contains_key("text") => {
                o["text"].as_str().unwrap().to_string()
            }
            other => other.to_string(),
        })
        .collect()
}

#[test]
fn creates_tree_0700_files_0600() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(owner("claude:S1", "hello"));
    w.flush();
    assert_eq!(mode(&rig.root()), 0o700);
    assert_eq!(mode(&rig.root().join("_unsorted")), 0o700);
    assert_eq!(mode(&rig.file("claude:S1")), 0o600);
    assert_eq!(line_texts(&rig.file("claude:S1")), ["hello"]);
    let index = rig.store().conversation_index().unwrap();
    assert_eq!(index.len(), 1);
    assert_eq!(index[0].file, "_unsorted/claude%3AS1.jsonl");
    assert_eq!(index[0].records, 1);
    assert_eq!(index[0].conv.kind, ConvKind::Launched);
}

#[test]
fn group_readable_dir_refuses_and_fails() {
    let rig = Rig::new();
    fs::create_dir(rig.root()).unwrap();
    chmod(&rig.root(), 0o750);
    let mut w = rig.start();
    w.send(owner("claude:S1", "hello"));
    w.send(owner("claude:S1", "again"));
    w.flush();
    assert!(!rig.root().join("_unsorted").exists());
    let f = w.failures();
    assert_eq!(f.len(), 1, "{f:?}");
    assert!(f[0].contains("is readable by others"), "{}", f[0]);
    assert!(f[0].contains("chmod 700"), "{}", f[0]);
}

#[test]
fn world_readable_file_refuses() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(owner("claude:S1", "hello"));
    w.flush();
    drop(w);
    chmod(&rig.file("claude:S1"), 0o604);
    let mut w = rig.start();
    w.send(owner("claude:S1", "again"));
    w.flush();
    assert_eq!(line_texts(&rig.file("claude:S1")), ["hello"]);
    assert_eq!(w.failures().len(), 1);
}

#[test]
fn symlink_in_tree_refused() {
    let rig = Rig::new();
    fs::create_dir(rig.root()).unwrap();
    chmod(&rig.root(), 0o700);
    std::os::unix::fs::symlink(rig.p("src"), rig.root().join("proj")).unwrap();
    let mut w = rig.start();
    w.send(owner("claude:S1", "hello"));
    w.flush();
    let f = w.failures();
    assert_eq!(f.len(), 1);
    assert!(f[0].contains("is a symlink"), "{}", f[0]);
    assert!(fs::read_dir(rig.p("src")).unwrap().next().is_none());
}

#[test]
fn symlinked_file_not_followed() {
    let rig = Rig::new();
    let target = rig.p("src/target.txt");
    fs::write(&target, "untouched").unwrap();
    let link = rig.p("data/link.jsonl");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    assert!(matches!(
        perms::open_append(&link),
        Err(PermError::Symlink { .. })
    ));
    assert!(matches!(
        perms::open_rw(&link),
        Err(PermError::Symlink { .. })
    ));
    assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
}

#[test]
fn root_resolving_into_claude_home_refused() {
    let rig = Rig::new();
    let inside = rig.p("home/.claude/pelhaim-data");
    fs::create_dir(&inside).unwrap();
    let data = rig.p("linked-data");
    std::os::unix::fs::symlink(&inside, &data).unwrap();
    let mut cfg = rig.cfg();
    cfg.root = data.join("conversations");
    let (tx, mut events) = mpsc::channel(8);
    let h = ConvHandle::spawn(
        cfg,
        ConvInit::default(),
        Box::new(|_| {}),
        tx,
        None,
        command_channel(),
    );
    h.sink().blocking_send(owner("claude:S1", "hello")).unwrap();
    h.flush_blocking();
    drop(h);
    assert!(!inside.join("conversations").exists());
    match events.try_recv() {
        Ok(OrchEvent::ConversationsFailed { reason }) => {
            assert!(reason.contains("agent home"), "{reason}")
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn lines_redacted_before_write() {
    let rig = Rig::new();
    let w = rig.start();
    let line = format!(r#"{{"type":"user","message":{{"content":"key {FAKE_AWS} here"}}}}"#);
    w.send(observe(&rig.p("src/S1.jsonl"), (1, 1), 0, &line));
    w.send(owner("claude:S1", &format!("use {FAKE_AWS}")));
    w.send(launch(Some("claude:S1"), &format!("plain {FAKE_AWS}")));
    w.flush();
    let text = fs::read_to_string(rig.file("claude:S1")).unwrap();
    assert!(!text.contains(FAKE_AWS), "{text}");
    assert_eq!(text.matches("[redacted:aws]").count(), 3, "{text}");
}

#[test]
fn unmasked_line_bytes_identical() {
    let rig = Rig::new();
    let w = rig.start();
    let raw = r#"{"z":1,  "a" : "x\u00e9", "n":[1.50, true]}"#;
    w.send(observe(&rig.p("src/S1.jsonl"), (1, 1), 0, raw));
    w.flush();
    let saved = lines_of(&rig.file("claude:S1"));
    assert!(
        saved[0].ends_with(&format!("\"rec\":{raw}}}")),
        "{}",
        saved[0]
    );
    assert_eq!(record_json(raw.as_bytes(), true), raw);
}

#[test]
fn json_stays_valid_after_masking() {
    let rig = Rig::new();
    let w = rig.start();
    let line = format!(r#"{{"a":["API_KEY=fake-value", {{"b":"{FAKE_AWS}"}}], "c": 5}}"#);
    w.send(observe(&rig.p("src/S1.jsonl"), (1, 1), 0, &line));
    w.flush();
    let r = records(&rig.file("claude:S1"));
    assert_eq!(r.len(), 1);
    assert_eq!(r[0].rec["a"][0], "API_KEY=[redacted:env]");
    assert_eq!(r[0].rec["a"][1]["b"], "[redacted:aws]");
    assert_eq!(r[0].rec["c"], 5);
}

#[test]
fn non_json_line_wrapped_as_text() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(launch(Some("claude:S1"), "not json at all"));
    w.send(launch(Some("claude:S1"), &format!("token {FAKE_AWS}")));
    w.flush();
    assert_eq!(
        line_texts(&rig.file("claude:S1")),
        ["not json at all", "token [redacted:aws]"]
    );
}

#[test]
fn redact_false_writes_as_received() {
    let mut rig = Rig::new();
    rig.redact = false;
    let w = rig.start();
    let line = format!(r#"{{"k":"{FAKE_AWS}"}}"#);
    w.send(observe(&rig.p("src/S1.jsonl"), (1, 1), 0, &line));
    w.flush();
    let saved = lines_of(&rig.file("claude:S1"));
    assert!(saved[0].ends_with(&format!("\"rec\":{line}}}")));
}

#[test]
fn restart_skips_saved_offsets() {
    let rig = Rig::new();
    let src = rig.p("src/S1.jsonl");
    let w = rig.start();
    for l in observe_all(&src, (1, 1), &["{\"n\":1}", "{\"n\":2}"]) {
        w.send(l);
    }
    w.flush();
    drop(w);
    let w = rig.start();
    for l in observe_all(&src, (1, 1), &["{\"n\":1}", "{\"n\":2}", "{\"n\":3}"]) {
        w.send(l);
    }
    w.flush();
    let n: Vec<_> = records(&rig.file("claude:S1"))
        .iter()
        .map(|r| r.rec["n"].as_i64().unwrap())
        .collect();
    assert_eq!(n, [1, 2, 3]);
    let src_rows = rig.store().sources().unwrap();
    assert_eq!(src_rows.len(), 1);
    assert_eq!(src_rows[0].saved_to, 24);
}

#[test]
fn new_inode_starts_over_with_reset_marker() {
    let rig = Rig::new();
    let src = rig.p("src/S1.jsonl");
    let w = rig.start();
    for l in observe_all(&src, (1, 1), &["{\"n\":1}", "{\"n\":2}"]) {
        w.send(l);
    }
    w.send(observe(&src, (1, 2), 0, "{\"n\":9}"));
    w.flush();
    assert_eq!(
        line_texts(&rig.file("claude:S1")),
        ["{\"n\":1}", "{\"n\":2}", RESET_MARKER, "{\"n\":9}"]
    );
    let r = records(&rig.file("claude:S1"));
    assert_eq!(r[2].src, Src::Pelhaim);
    let rows = rig.store().sources().unwrap();
    assert_eq!(rows[0].identity, Some((1, 2)));
    assert_eq!(rows[0].saved_to, 8);
}

#[test]
fn crash_between_append_and_index_no_duplicates() {
    let rig = Rig::new();
    let src = rig.p("src/S1.jsonl");
    let lines = ["{\"n\":1}", "{\"n\":2}", "{\"n\":3}"];
    // Every index batch is lost, as in a crash right after the appends.
    let w = rig.start_with(ConvInit::default(), Box::new(|_| {}));
    for l in observe_all(&src, (1, 1), &lines) {
        w.send(l);
    }
    w.flush();
    drop(w);
    assert!(rig.store().sources().unwrap().is_empty());
    let w = rig.start();
    for l in observe_all(&src, (1, 1), &[lines[0], lines[1], lines[2], "{\"n\":4}"]) {
        w.send(l);
    }
    w.flush();
    let n: Vec<_> = records(&rig.file("claude:S1"))
        .iter()
        .map(|r| r.rec["n"].as_i64().unwrap())
        .collect();
    assert_eq!(n, [1, 2, 3, 4]);
    assert_eq!(rig.store().conversation_index().unwrap()[0].records, 4);
}

#[test]
fn torn_last_line_truncated_before_append() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(owner("claude:S1", "one"));
    w.flush();
    drop(w);
    let f = rig.file("claude:S1");
    let whole = fs::read(&f).unwrap();
    let mut torn = whole.clone();
    torn.extend_from_slice(b"{\"v\":1,\"at\":\"20");
    fs::write(&f, &torn).unwrap();
    let w = rig.start();
    w.send(owner("claude:S1", "two"));
    w.flush();
    assert_eq!(line_texts(&f), ["one", "two"]);
    assert!(fs::read(&f).unwrap().starts_with(&whole));
}

#[test]
fn stopped_writer_never_blocks_observe() {
    let rig = Rig::new();
    fs::create_dir(rig.root()).unwrap();
    chmod(&rig.root(), 0o755);
    let mut w = rig.start();
    let src = rig.p("src/S1.jsonl");
    let started = Instant::now();
    let sink = w.handle.sink();
    let mut off = 0;
    for _ in 0..10_000 {
        sink.blocking_send(observe(&src, (1, 1), off, "{\"n\":0}"))
            .unwrap();
        off += 8;
    }
    w.flush();
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(w.failures().len(), 1);
    assert_eq!(fs::read_dir(rig.root()).unwrap().count(), 0);
}

/// Stops saving after `line 1` by making the console's folder group-readable.
fn stopped_after_first_line(rig: &Rig) -> (Running, PathBuf) {
    let src = rig.p("src/S1.jsonl");
    fs::write(&src, "{\"n\":1}\n{\"n\":2}\n{\"n\":3}\n").unwrap();
    let id = identity(&src);
    let w = rig.start();
    w.send(observe(&src, id, 0, "{\"n\":1}"));
    w.flush();
    fs::create_dir(rig.root().join("_pelhaim")).unwrap();
    chmod(&rig.root().join("_pelhaim"), 0o750);
    w.send(console("this stops it"));
    w.send(observe(&src, id, 8, "{\"n\":2}"));
    w.send(launch(Some("claude:L1"), "{\"type\":\"lost\"}"));
    w.flush();
    (w, src)
}

fn identity(p: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let m = fs::metadata(p).unwrap();
    (m.dev(), m.ino())
}

#[test]
fn retry_rereads_observed_from_saved_to() {
    let rig = Rig::new();
    let (mut w, src) = stopped_after_first_line(&rig);
    assert_eq!(w.failures().len(), 1);
    chmod(&rig.root().join("_pelhaim"), 0o700);
    w.cmd(ConvCmd::Retry);
    w.flush();
    assert_eq!(w.failures(), ["resumed"]);
    let id = identity(&src);
    for l in observe_all(&src, id, &["{\"n\":1}", "{\"n\":2}", "{\"n\":3}"]) {
        w.send(l);
    }
    w.flush();
    let n: Vec<_> = records(&rig.file("claude:S1"))
        .iter()
        .map(|r| r.rec["n"].as_i64().unwrap())
        .collect();
    assert_eq!(n, [1, 2, 3], "caught up once, no line twice");
}

#[test]
fn retry_marks_lost_launch_lines() {
    let rig = Rig::new();
    let (mut w, _) = stopped_after_first_line(&rig);
    chmod(&rig.root().join("_pelhaim"), 0o700);
    w.cmd(ConvCmd::Retry);
    w.flush();
    assert_eq!(w.failures().last().map(String::as_str), Some("resumed"));
    let texts = line_texts(&rig.file("claude:L1"));
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(texts[0].starts_with("(saving was stopped from 2026-12-28 10:00 to 2026-12-28 10:00)"));
    let console = rig.root().join("_pelhaim/console%3A2026-12.jsonl");
    assert!(line_texts(&console)[0].starts_with("(saving was stopped"));
}

fn old_file(rig: &Rig, key: &str, at: &str) {
    rig.set_now(at);
    let w = rig.start();
    w.send(owner(key, &"x".repeat(100)));
    w.flush();
}

#[test]
fn retention_by_age() {
    let rig = Rig::new();
    old_file(&rig, "claude:OLD", "2026-09-01T00:00:00Z");
    old_file(&rig, "claude:NEW", "2026-12-20T00:00:00Z");
    rig.set_now("2026-12-28T00:00:00Z");
    let w = rig.start();
    w.cmd(ConvCmd::Retain);
    w.flush();
    assert!(!rig.file("claude:OLD").exists());
    assert!(rig.file("claude:NEW").exists());
    let keys: Vec<_> = rig
        .store()
        .conversations()
        .unwrap()
        .into_iter()
        .map(|c| c.key.0)
        .collect();
    assert_eq!(keys, ["claude:NEW"]);
}

#[test]
fn retention_by_size_oldest_first() {
    let mut rig = Rig::new();
    rig.max_total = 450;
    old_file(&rig, "claude:A", "2026-12-01T00:00:00Z");
    old_file(&rig, "claude:B", "2026-12-02T00:00:00Z");
    old_file(&rig, "claude:C", "2026-12-03T00:00:00Z");
    rig.set_now("2026-12-04T00:00:00Z");
    let src = rig.p("src/S1.jsonl");
    let w = rig.start();
    w.send(observe(&src, (1, 1), 0, "{}"));
    w.cmd(ConvCmd::Retain);
    w.flush();
    drop(w);
    assert!(rig.file("claude:S1").exists(), "newest stays");
    let sizes: u64 = rig
        .store()
        .conversations()
        .unwrap()
        .iter()
        .map(|c| c.bytes)
        .sum();
    assert!(sizes <= 450, "{sizes}");
    assert!(!rig.file("claude:A").exists());
    assert!(rig.file("claude:C").exists());
}

#[test]
fn retention_runs_at_startup() {
    let rig = Rig::new();
    old_file(&rig, "claude:OLD", "2026-01-01T00:00:00Z");
    let src = rig.p("src/S1.jsonl");
    fs::write(&src, "").unwrap();
    rig.set_now("2026-12-28T00:00:00Z");
    {
        let mut s = rig.store();
        s.source_save(&pelhaim_store::SourceRow {
            source: src.to_string_lossy().into_owned(),
            path_hash: pelhaim_core::conversation::path_hash(src.to_string_lossy().as_bytes()),
            identity: Some((1, 1)),
            session_key: SessionKey("claude:OLD".into()),
            saved_to: 50,
            state: pelhaim_store::SourceState::Saving,
        })
        .unwrap();
    }
    let w = rig.start();
    w.flush();
    assert!(!rig.file("claude:OLD").exists());
    assert!(rig.store().conversations().unwrap().is_empty());
    assert_eq!(
        rig.store().sources().unwrap()[0].state,
        pelhaim_store::SourceState::Expired
    );
}

#[test]
fn console_rotates_monthly() {
    let rig = Rig::new();
    let w = rig.start();
    rig.set_now("2026-12-31T23:59:00Z");
    w.send(console("december"));
    w.flush();
    rig.set_now("2027-01-01T00:01:00Z");
    w.send(console("january"));
    w.flush();
    let dir = rig.root().join("_pelhaim");
    assert_eq!(
        line_texts(&dir.join("console%3A2026-12.jsonl")),
        ["december"]
    );
    assert_eq!(
        line_texts(&dir.join("console%3A2027-01.jsonl")),
        ["january"]
    );
    let index = rig.store().conversation_index().unwrap();
    assert!(
        index
            .iter()
            .all(|r| r.conv.kind == ConvKind::Console && r.conv.tool.is_none())
    );
}

#[test]
fn orphan_file_indexed_on_startup() {
    let rig = Rig::new();
    let w = rig.start_with(ConvInit::default(), Box::new(|_| {}));
    w.send(owner("claude:S1", "one"));
    w.send(owner("claude:S1", "two"));
    w.flush();
    drop(w);
    assert!(rig.store().conversations().unwrap().is_empty());
    let w = rig.start();
    w.flush();
    let index = rig.store().conversation_index().unwrap();
    assert_eq!(index.len(), 1);
    assert_eq!(index[0].records, 2);
    assert_eq!(index[0].conv.key, SessionKey("claude:S1".into()));
    assert_eq!(
        index[0].conv.bytes,
        fs::metadata(rig.file("claude:S1")).unwrap().len()
    );
}

#[test]
fn row_without_file_dropped_on_startup() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(owner("claude:S1", "one"));
    w.flush();
    drop(w);
    fs::remove_file(rig.file("claude:S1")).unwrap();
    let w = rig.start();
    w.flush();
    assert!(rig.store().conversations().unwrap().is_empty());
}

#[test]
fn save_false_writes_nothing() {
    let mut rig = Rig::new();
    rig.save = false;
    let w = rig.start();
    w.send(owner("claude:S1", "one"));
    w.send(console("two"));
    w.cmd(ConvCmd::Retain);
    w.flush();
    assert!(!rig.root().exists());
}

#[test]
fn held_codex_lines_saved_once_key_known() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(launch(None, "{\"type\":\"thread.started\"}"));
    w.send(launch(Some("codex:T1"), "{\"type\":\"turn.started\"}"));
    w.flush();
    assert_eq!(records(&rig.file("codex:T1")).len(), 2);
}

const LOG_CHILD: &str = "PELHAIM_TEST_LOG_CHILD";

/// Runs `log_child_scenario` alone in a child process with a global `trace` subscriber: a
/// scoped one misses events whose callsites parallel tests hit first.
#[test]
fn conversation_text_never_in_log() {
    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("trace.log");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "log_child_scenario", "--test-threads=1"])
        .env_clear()
        .env(LOG_CHILD, &log)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let text = fs::read_to_string(&log).unwrap();
    assert!(text.contains("conversation store checked"), "{text}");
    assert!(text.contains("saving conversations stopped"), "{text}");
    assert!(!text.contains("SENTINEL"), "{text}");
}

#[test]
fn log_child_scenario() {
    let Some(log) = std::env::var_os(LOG_CHILD) else {
        return;
    };
    let file = fs::File::create(&log).unwrap();
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_writer(Mutex::new(file))
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish(),
    )
    .unwrap();
    let sentinel = "SENTINEL_CONVERSATION_TEXT";
    let rig = Rig::new();
    let (mut w, _) = stopped_after_first_line(&rig);
    w.send(owner("claude:S1", sentinel));
    w.send(console(sentinel));
    chmod(&rig.root().join("_pelhaim"), 0o700);
    w.cmd(ConvCmd::Retry);
    w.send(owner("claude:S1", sentinel));
    w.send(launch(Some("claude:S2"), sentinel));
    w.flush();
    assert!(!w.failures().is_empty());
    drop(w);
    let text = fs::read_to_string(&log).unwrap();
    assert!(!text.contains(sentinel), "{text}");
    let root = rig.dir.path().to_string_lossy().into_owned();
    assert!(!text.contains(&root), "{text}");
}

#[test]
fn session_moving_lines_moves_its_file() {
    use pelhaim_core::testkit::{discover_in, engine, tag};
    let rig = Rig::new();
    let mut e = engine(&["proj"]);
    let (snap_tx, snap_rx) = tokio::sync::watch::channel(Arc::new(e.snapshot()));
    let store = Store::open(&rig.db()).unwrap();
    let init = ConvInit::load(&store).unwrap();
    let mut store = store;
    let (tx, _events) = mpsc::channel(8);
    let h = ConvHandle::spawn(
        rig.cfg(),
        init,
        Box::new(move |ops| apply_ops(&mut store, &ops).unwrap()),
        tx,
        Some(snap_rx),
        command_channel(),
    );
    let k = SessionKey::claude("S1");
    h.sink().blocking_send(owner("claude:S1", "one")).unwrap();
    h.flush_blocking();
    assert!(rig.file("claude:S1").exists());
    discover_in(&mut e, &k, None, ts("2026-12-28T10:00:00Z"));
    tag(&mut e, &k, "pelhaim-project: proj\nGo");
    snap_tx.send(Arc::new(e.snapshot())).unwrap();
    h.sink().blocking_send(owner("claude:S1", "two")).unwrap();
    h.flush_blocking();
    drop(h);
    let moved = rig.root().join("proj/claude%3AS1.jsonl");
    assert!(!rig.file("claude:S1").exists());
    assert_eq!(mode(&rig.root().join("proj")), 0o700);
    assert_eq!(line_texts(&moved), ["one", "two"]);
    let index = rig.store().conversation_index().unwrap();
    assert_eq!(index[0].file, "proj/claude%3AS1.jsonl");
    assert_eq!(index[0].conv.project, "proj");
}

// M3c Task 6: launched keys, take-over and the console.

fn transcript_line(sid: &str, text: &str) -> String {
    serde_json::json!({
        "type": "user", "uuid": format!("u-{text}"), "sessionId": sid,
        "timestamp": "2026-12-28T09:00:00.000Z", "cwd": "/w", "version": "2.1.331",
        "message": {"role": "user", "content": text},
    })
    .to_string()
}

fn restored_with_session(key: &str, taken_over: bool) -> pelhaim_core::RestoredPlan {
    use pelhaim_core::{Plan, PlanId, PlanStatus, RestoredPlan, RestoredStation, StationStatus};
    RestoredPlan {
        plan: Plan {
            id: PlanId(1),
            project: "proj".into(),
            goal: "g".into(),
            steps: pelhaim_core::testkit::plan4(),
            status: PlanStatus::Approved,
            revision: 1,
        },
        approved_at: None,
        stations: vec![RestoredStation {
            step: "a".into(),
            status: StationStatus::Active,
            branch: None,
            base: None,
            session: Some(SessionKey(key.into())),
            worktree: None,
            attempts: 1,
            train_number: Some(1),
            refs: None,
            conflict: false,
            taken_over,
        }],
        prs_opened: Default::default(),
        prs_declined: Vec::new(),
        pushed: Vec::new(),
    }
}

#[test]
fn restart_does_not_resave_launched_transcript() {
    use pelhaim_adapters::SessionAdapter;
    use pelhaim_adapters::observe::{ObserveClaude, ObserveOptions};
    let rig = Rig::new();
    let project = rig.p("home/.claude/projects/-w");
    fs::create_dir_all(&project).unwrap();
    for sid in ["L1", "O1", "T1"] {
        let body = format!(
            "{}\n{}\n",
            transcript_line(sid, "one"),
            transcript_line(sid, "two")
        );
        fs::write(project.join(format!("{sid}.jsonl")), body).unwrap();
    }
    let restored = pelhaim_core::RestoredState {
        plans: vec![
            restored_with_session("claude:L1", false),
            restored_with_session("claude:T1", true),
        ],
        ..Default::default()
    };
    let mut init = ConvInit::load(&rig.store()).unwrap();
    init.launched = pelhaim::run::restored_launched_keys(&restored);
    let mut store = rig.store();
    let w = rig.start_with(
        init,
        Box::new(move |ops| apply_ops(&mut store, &ops).unwrap()),
    );

    let rt = tokio::runtime::Runtime::new().unwrap();
    let opts = ObserveOptions {
        once: true,
        ..ObserveOptions::new(rig.p("home/.claude"), Duration::from_secs(86_400))
    };
    let adapter = Box::new(ObserveClaude::with_sink(opts, w.handle.sink()));
    rt.block_on(async {
        let (tx, mut rx) = mpsc::channel(64);
        let (_cmds, crx) = mpsc::channel(1);
        let run = tokio::spawn(adapter.run(tx, crx));
        while rx.recv().await.is_some() {}
        run.await.unwrap().unwrap();
    });
    w.flush();
    assert!(
        !rig.file("claude:L1").exists(),
        "launched: from its stream only"
    );
    assert_eq!(line_texts(&rig.file("claude:O1")).len(), 2);
    assert_eq!(
        line_texts(&rig.file("claude:T1")).len(),
        2,
        "a taken-over station is saved from observe"
    );
}

#[test]
fn taken_over_session_saved_from_observe() {
    let rig = Rig::new();
    let w = rig.start();
    let src = rig.p("src/S1.jsonl");
    let lines = observe_all(&src, (1, 1), &["{\"a\":1}", "{\"a\":2}"]);
    w.cmd(ConvCmd::Launched(SessionKey::claude("S1")));
    w.send(lines[0].clone());
    w.flush();
    assert!(!rig.file("claude:S1").exists());
    w.cmd(ConvCmd::TakenOver(SessionKey::claude("S1")));
    w.send(lines[1].clone());
    w.flush();
    assert_eq!(line_texts(&rig.file("claude:S1")), ["{\"a\":2}"]);
}

#[test]
fn console_log_restored_after_restart() {
    use pelhaim::conversations::read::{ConsoleRow, console_history, console_record};
    let rig = Rig::new();
    let w = rig.start();
    let row = |i: usize| {
        let r = ConsoleRow {
            text: format!("row {i}"),
            owner: i.is_multiple_of(2),
            mark: Some("plain".into()),
        };
        RawLine {
            origin: Origin::Console,
            key: None,
            line: console_record(&r).to_string().into_bytes(),
        }
    };
    rig.set_now("2026-11-30T12:00:00Z");
    for i in 0..300 {
        w.send(row(i));
    }
    w.flush();
    rig.set_now("2026-12-28T12:00:00Z");
    for i in 300..600 {
        w.send(row(i));
    }
    w.flush();
    drop(w);

    let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 28).unwrap();
    let rows = console_history(&rig.root(), today, 500);
    assert_eq!(rows.len(), 500);
    assert_eq!(rows[0].text, "row 100");
    assert_eq!(rows[499].text, "row 599");
    assert!(rows[0].owner && !rows[1].owner);
    assert_eq!(rows[0].mark.as_deref(), Some("plain"));
    // Three months on, nothing from two months back is read.
    let later = chrono::NaiveDate::from_ymd_opt(2027, 2, 1).unwrap();
    assert!(console_history(&rig.root(), later, 500).is_empty());
}

// M3c Task 8: forget.

use pelhaim::conversations::forget::Selector;

#[test]
fn forgotten_source_not_resaved_after_restart() {
    let rig = Rig::new();
    let src = rig.p("src/S1.jsonl");
    let lines = observe_all(&src, (1, 1), &["{\"a\":1}", "{\"a\":2}"]);
    let w = rig.start();
    w.send(lines[0].clone());
    w.cmd(ConvCmd::Forget(Selector::Session(SessionKey::claude("S1"))));
    w.flush();
    assert!(!rig.file("claude:S1").exists());
    drop(w);
    // A restart's catch-up re-reads the source from 0.
    let w = rig.start();
    for l in &lines {
        w.send(l.clone());
    }
    w.flush();
    assert!(!rig.file("claude:S1").exists());
    assert!(rig.store().conversations().unwrap().is_empty());
}

#[test]
fn forgotten_source_new_inode_not_resaved() {
    let rig = Rig::new();
    let src = rig.p("src/S1.jsonl");
    let w = rig.start();
    w.send(observe(&src, (1, 1), 0, "{\"a\":1}"));
    w.cmd(ConvCmd::Forget(Selector::Session(SessionKey::claude("S1"))));
    w.send(observe(&src, (1, 2), 0, "{\"a\":1}"));
    w.send(observe(
        &src.with_file_name("other.jsonl"),
        (1, 3),
        0,
        "{\"b\":1}",
    ));
    w.flush();
    assert!(!rig.file("claude:S1").exists());
}

#[test]
fn forgotten_launched_session_not_resaved() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(launch(Some("claude:L1"), "{\"type\":\"turn.started\"}"));
    w.send(owner("claude:L1", "hello"));
    w.flush();
    assert!(rig.file("claude:L1").exists());
    w.cmd(ConvCmd::Forget(Selector::Session(SessionKey(
        "claude:L1".into(),
    ))));
    w.send(launch(Some("claude:L1"), "{\"type\":\"turn.completed\"}"));
    w.send(owner("claude:L1", "again"));
    w.flush();
    assert!(!rig.file("claude:L1").exists());
    drop(w);
    let w = rig.start();
    w.send(launch(Some("claude:L1"), "{\"type\":\"turn.started\"}"));
    w.flush();
    assert!(!rig.file("claude:L1").exists());
    assert!(
        rig.store()
            .forgotten()
            .unwrap()
            .contains(&SessionKey("claude:L1".into()))
    );
}

/// `[Forget]` in a running board: the console's file goes but saving goes on in a new one,
/// and a session not saved yet is tombstoned too.
#[test]
fn writer_forget_all_keeps_console_and_tombstones_sessions() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(console("before"));
    w.send(owner("claude:S1", "one"));
    w.flush();
    w.cmd(ConvCmd::Forget(Selector::All));
    // A command applies after the lines queued when it is handled, so the flush is the
    // point after which a row belongs to the fresh file.
    w.flush();
    w.send(console("after"));
    w.send(owner("claude:S1", "two"));
    w.flush();
    let console_file = rig.root().join("_pelhaim/console%3A2026-12.jsonl");
    assert_eq!(line_texts(&console_file), ["after"]);
    assert!(!rig.file("claude:S1").exists());
    w.cmd(ConvCmd::Forget(Selector::Session(SessionKey::claude("S9"))));
    w.send(owner("claude:S9", "never"));
    w.flush();
    assert!(!rig.file("claude:S9").exists());
    let forgotten = rig.store().forgotten().unwrap();
    assert!(forgotten.contains(&SessionKey::claude("S1")));
    assert!(forgotten.contains(&SessionKey::claude("S9")));
    assert!(!forgotten.iter().any(|k| k.0.starts_with("console:")));
}

// M3c Task 9: the live ring.

#[test]
fn live_ring_keeps_watched_appends_at_file_offsets() {
    let rig = Rig::new();
    let w = rig.start();
    let live = w.handle.live();
    let (k1, k2) = (SessionKey::claude("S1"), SessionKey::claude("S2"));
    w.send(owner("claude:S1", "before watching"));
    w.flush();
    live.watch(&k1);
    w.send(owner("claude:S1", "one"));
    w.send(owner("claude:S2", "unwatched"));
    w.send(owner("claude:S1", "two"));
    w.flush();
    let got = live.since(&k1, 0).unwrap();
    let texts: Vec<&str> = got
        .records
        .iter()
        .map(|(_, r)| r.rec["text"].as_str().unwrap())
        .collect();
    assert_eq!(texts, ["one", "two"]);
    let bytes = fs::read(rig.file("claude:S1")).unwrap();
    for (off, rec) in &got.records {
        let line = bytes[*off as usize..]
            .split(|b| *b == b'\n')
            .next()
            .unwrap();
        assert_eq!(&serde_json::from_slice::<Record>(line).unwrap(), rec);
    }
    assert_eq!(got.row.unwrap().conv.key, k1);
    assert!(
        live.since(&k2, 0).is_none(),
        "an unwatched key keeps nothing"
    );
}

#[test]
fn writer_forget_clears_live_ring() {
    let rig = Rig::new();
    let w = rig.start();
    let live = w.handle.live();
    let k = SessionKey::claude("S1");
    let epoch = live.watch(&k);
    w.send(owner("claude:S1", "one"));
    w.flush();
    assert_eq!(live.since(&k, 0).unwrap().records.len(), 1);
    w.cmd(ConvCmd::Forget(Selector::Session(k.clone())));
    w.send(owner("claude:S1", "after"));
    w.flush();
    let after = live.since(&k, 0).unwrap();
    assert!(after.records.is_empty() && after.row.is_none());
    assert_ne!(
        after.epoch, epoch,
        "a reader can tell its copy predates the forget"
    );
}

/// Review fix: the start-up repair raises `saved_to` only from ends after the source's last
/// reset marker. The replaced file's larger ends would otherwise skip the new file's lines.
#[test]
fn repair_ignores_ends_from_before_a_reset() {
    let long = "{\"old\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}";
    let new = ["{\"n\":1}", "{\"n\":2}", "{\"n\":3}"];
    for indexed in [true, false] {
        let rig = Rig::new();
        let src = rig.p("src/S1.jsonl");
        let first = if indexed {
            rig.start()
        } else {
            // A crash before any index batch: the restart has only the file to go by.
            rig.start_with(ConvInit::default(), Box::new(|_| {}))
        };
        for l in observe_all(&src, (1, 1), &[long, long, long]) {
            first.send(l);
        }
        first.send(observe(&src, (1, 2), 0, new[0]));
        first.flush();
        drop(first);

        let w = rig.start();
        for l in observe_all(&src, (1, 2), &new) {
            w.send(l);
        }
        w.flush();
        let texts = line_texts(&rig.file("claude:S1"));
        let after: Vec<&str> = texts
            .iter()
            .skip_while(|t| *t != RESET_MARKER)
            .skip(1)
            .map(String::as_str)
            .collect();
        assert_eq!(after, new, "indexed: {indexed}");
    }
}

/// Review fix: Claude Code persists the planner's session, and no restored station names
/// it; its index row keeps a restart's catch-up from saving it again from observe.
#[test]
fn restart_does_not_resave_planner_transcript() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(RawLine {
        origin: Origin::Launch {
            kind: ConvKind::Planner,
            train: None,
            project: Some("proj".into()),
        },
        key: Some(SessionKey::claude("P1")),
        line: br#"{"type":"result","subtype":"success"}"#.to_vec(),
    });
    w.flush();
    drop(w);
    let planner_file = rig
        .root()
        .join("proj")
        .join(pelhaim_core::conversation::key_file_name(&SessionKey::claude("P1")).unwrap());
    let before = fs::read(&planner_file).unwrap();

    let w = rig.start();
    let mut line = observe(&rig.p("src/P1.jsonl"), (1, 1), 0, "{\"a\":1}");
    line.key = Some(SessionKey::claude("P1"));
    w.send(line);
    w.flush();
    assert_eq!(fs::read(&planner_file).unwrap(), before);
    assert!(!rig.file("claude:P1").exists());
}

/// Review fix: in a running board too, a failed delete leaves the session tombstoned.
#[test]
fn writer_forget_tombstones_before_deleting() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(owner("claude:S1", "one"));
    w.flush();
    let dir = rig.file("claude:S1").parent().unwrap().to_path_buf();
    chmod(&dir, 0o500);
    w.cmd(ConvCmd::Forget(Selector::Session(SessionKey::claude("S1"))));
    w.flush();
    chmod(&dir, 0o700);
    assert!(rig.file("claude:S1").exists(), "the delete failed");
    assert!(
        rig.store()
            .forgotten()
            .unwrap()
            .contains(&SessionKey::claude("S1"))
    );
    w.send(owner("claude:S1", "two"));
    w.flush();
    assert_eq!(line_texts(&rig.file("claude:S1")), ["one"]);
}

/// Review nit: a Codex train that ends without naming its thread frees the lines held for it.
#[test]
fn held_lines_dropped_when_train_ends_without_a_key() {
    let rig = Rig::new();
    let w = rig.start();
    w.send(launch(None, "{\"type\":\"turn.started\"}"));
    w.cmd(ConvCmd::TrainEnded(TrainId(1)));
    w.flush();
    // The same train's next process names a thread: only its own lines are saved.
    w.send(launch(Some("codex:T2"), "{\"type\":\"thread.started\"}"));
    w.flush();
    assert_eq!(line_texts(&rig.file("codex:T2")).len(), 1);
}
