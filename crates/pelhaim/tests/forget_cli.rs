#![cfg(unix)]
//! `pelhaim forget` as the built binary, with `env_clear()` and tempdir homes and data dir
//! only (plan Task 8). The saved files are made by the real writer, in process.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use pelhaim::conversations::{
    ConvHandle, ConvInit, IndexSink, WriterCfg, apply_ops, command_channel,
};
use pelhaim_adapters::conv::{Origin, RawLine};
use pelhaim_core::conversation::key_file_name;
use pelhaim_core::testkit::ts;
use pelhaim_core::{Decision, DecisionId, OwnerEvent, PlanId, SessionKey, Ts, Who};
use pelhaim_store::Store;
use tokio::sync::mpsc;

struct Rig {
    dir: tempfile::TempDir,
    clock: Arc<Mutex<Ts>>,
}

impl Rig {
    fn new() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        for d in ["home", "claude-home", "codex-home", "data", "bin"] {
            fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        Rig {
            dir,
            clock: Arc::new(Mutex::new(chrono::Utc::now())),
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

    fn file(&self, project: &str, key: &str) -> PathBuf {
        self.root()
            .join(project)
            .join(key_file_name(&SessionKey(key.into())).unwrap())
    }

    fn set_now(&self, t: Ts) {
        *self.clock.lock().unwrap() = t;
    }

    fn writer(&self) -> ConvHandle {
        let mut store = Store::open(&self.db()).unwrap();
        let init = ConvInit::load(&store).unwrap();
        let index: IndexSink = Box::new(move |ops| apply_ops(&mut store, &ops).unwrap());
        let clock = self.clock.clone();
        let cfg = WriterCfg {
            root: self.root(),
            homes: vec![self.p("claude-home"), self.p("codex-home")],
            save: true,
            redact: true,
            keep_days: 3650,
            max_total: 2 << 30,
            local_offset: chrono::FixedOffset::east_opt(0).unwrap(),
            now: Arc::new(move || *clock.lock().unwrap()),
        };
        let (tx, _rx) = mpsc::channel(16);
        ConvHandle::spawn(cfg, init, index, tx, None, command_channel())
    }

    /// One owner line for each `(key, project, at)`, written by the real writer.
    fn saved(&self, files: &[(&str, &str, Ts)]) {
        let w = self.writer();
        for (key, project, at) in files {
            self.set_now(*at);
            w.sink()
                .blocking_send(RawLine {
                    origin: Origin::Launch {
                        kind: pelhaim_core::conversation::ConvKind::Launched,
                        train: None,
                        project: Some((*project).into()),
                    },
                    key: Some(SessionKey((*key).into())),
                    line: br#"{"type":"user","message":{"role":"user","content":"hi"}}"#.to_vec(),
                })
                .unwrap();
            w.flush_blocking();
        }
    }

    fn console(&self, text: &str, at: Ts) {
        let w = self.writer();
        self.set_now(at);
        w.sink()
            .blocking_send(RawLine {
                origin: Origin::Console,
                key: None,
                line: serde_json::json!({ "text": text }).to_string().into_bytes(),
            })
            .unwrap();
        w.flush_blocking();
    }

    fn run(&self, args: &[&str]) -> Output {
        let config =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/config/fixture.toml");
        Command::new(env!("CARGO_BIN_EXE_pelhaim"))
            .arg("forget")
            .args(args)
            .env_clear()
            .env("HOME", self.p("home"))
            .env("PATH", self.p("bin"))
            .env("CLAUDE_CONFIG_DIR", self.p("claude-home"))
            .env("CODEX_HOME", self.p("codex-home"))
            .env("PELHAIM_DATA_DIR", self.data())
            .env("PELHAIM_CONFIG", config)
            .env("TZ", "UTC")
            .output()
            .unwrap()
    }

    fn keys(&self) -> Vec<String> {
        Store::open(&self.db())
            .unwrap()
            .conversations()
            .unwrap()
            .into_iter()
            .map(|c| c.key.0)
            .collect()
    }
}

fn out(o: &Output) -> String {
    assert!(
        o.status.success(),
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn days_ago(n: i64) -> Ts {
    chrono::Utc::now() - chrono::Duration::days(n)
}

#[test]
fn forget_session_removes_file_and_row() {
    let rig = Rig::new();
    rig.saved(&[
        ("claude:A", "ethica", days_ago(10)),
        ("claude:B", "ethica", days_ago(10)),
    ]);
    let text = out(&rig.run(&["--session", "claude:A"]));
    assert!(text.contains("removed ethica/claude:A ("), "{text}");
    assert!(text.contains("1 file, "), "{text}");
    assert!(
        text.contains("saved reviews and decisions are kept"),
        "{text}"
    );
    assert!(!rig.file("ethica", "claude:A").exists());
    assert!(rig.file("ethica", "claude:B").exists());
    assert_eq!(rig.keys(), ["claude:B"]);
    let forgotten = Store::open(&rig.db()).unwrap().forgotten().unwrap();
    assert!(forgotten.contains(&SessionKey("claude:A".into())));
}

#[test]
fn forget_project() {
    let rig = Rig::new();
    rig.saved(&[
        ("claude:A", "ethica", days_ago(10)),
        ("claude:B", "cabn", days_ago(10)),
        ("claude:C", "ethica", days_ago(9)),
    ]);
    let text = out(&rig.run(&["--project", "ethica"]));
    assert!(text.contains("2 files, "), "{text}");
    assert_eq!(rig.keys(), ["claude:B"]);
}

#[test]
fn forget_before_compares_last_at() {
    let rig = Rig::new();
    rig.saved(&[
        ("claude:Old", "ethica", ts("2026-11-30T23:59:00Z")),
        ("claude:New", "ethica", ts("2026-12-01T00:00:00Z")),
    ]);
    out(&rig.run(&["--before", "2026-12-01"]));
    assert_eq!(rig.keys(), ["claude:New"]);
}

#[test]
fn forget_all_includes_console() {
    let rig = Rig::new();
    rig.saved(&[("claude:A", "ethica", days_ago(10))]);
    rig.console("hello", ts("2026-12-28T10:00:00Z"));
    let text = out(&rig.run(&["--all"]));
    assert!(text.contains("removed _pelhaim/console:2026-12"), "{text}");
    assert!(rig.keys().is_empty());
    assert!(!rig.file("_pelhaim", "console:2026-12").exists());
    let forgotten = Store::open(&rig.db()).unwrap().forgotten().unwrap();
    assert_eq!(
        forgotten.into_iter().map(|k| k.0).collect::<Vec<_>>(),
        ["claude:A"],
        "the console is never tombstoned"
    );
}

#[test]
fn forget_all_console_keeps_saving_new_rows() {
    let rig = Rig::new();
    rig.console("before", ts("2026-12-28T10:00:00Z"));
    out(&rig.run(&["--all"]));
    rig.console("after", ts("2026-12-28T11:00:00Z"));
    let body = fs::read_to_string(rig.file("_pelhaim", "console:2026-12")).unwrap();
    assert!(body.contains("after") && !body.contains("before"), "{body}");
}

#[test]
fn forget_reports_live_sessions_stop_saving() {
    let rig = Rig::new();
    rig.saved(&[
        ("claude:Live", "ethica", chrono::Utc::now()),
        ("claude:Old", "ethica", days_ago(30)),
    ]);
    let text = out(&rig.run(&["--project", "ethica"]));
    assert!(
        text.contains("1 of these sessions are still running and will not be saved again"),
        "{text}"
    );
}

#[test]
fn forget_dry_run_deletes_nothing() {
    let rig = Rig::new();
    rig.saved(&[("claude:A", "ethica", days_ago(10))]);
    let before = fs::read(rig.file("ethica", "claude:A")).unwrap();
    let text = out(&rig.run(&["--all", "--dry-run"]));
    assert!(text.contains("removed ethica/claude:A"), "{text}");
    assert!(text.contains("dry run: nothing was deleted"), "{text}");
    assert_eq!(fs::read(rig.file("ethica", "claude:A")).unwrap(), before);
    assert_eq!(rig.keys(), ["claude:A"]);
    assert!(
        Store::open(&rig.db())
            .unwrap()
            .forgotten()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn forget_needs_exactly_one_selector() {
    let rig = Rig::new();
    for args in [
        &[][..],
        &["--all", "--session", "claude:A"][..],
        &["--dry-run"][..],
    ] {
        let o = rig.run(args);
        assert_eq!(o.status.code(), Some(2), "{args:?}");
    }
}

#[test]
fn forget_refuses_while_board_lock_held() {
    let rig = Rig::new();
    rig.saved(&[("claude:A", "ethica", days_ago(10))]);
    let _board = pelhaim_store::lock_data_dir(&rig.data()).unwrap();
    let o = rig.run(&["--all"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("pelhaim is running: use [Forget] in the train view, or quit pelhaim first"),
        "{err}"
    );
    assert!(rig.file("ethica", "claude:A").exists());
}

#[test]
fn forget_on_schema5_saves_nothing_and_does_not_upgrade() {
    let rig = Rig::new();
    {
        let conn = rusqlite::Connection::open(rig.db()).unwrap();
        conn.execute_batch("CREATE TABLE events(id INTEGER PRIMARY KEY); PRAGMA user_version = 5;")
            .unwrap();
    }
    let before = fs::read(rig.db()).unwrap();
    let text = out(&rig.run(&["--all"]));
    assert_eq!(text, "nothing saved yet\n");
    assert_eq!(fs::read(rig.db()).unwrap(), before);
    assert!(!pelhaim_store::backup_path(&rig.db(), 5).exists());
}

#[test]
fn forget_keeps_reviews_and_decisions() {
    let rig = Rig::new();
    rig.saved(&[("claude:A", "ethica", days_ago(10))]);
    {
        let mut s = Store::open(&rig.db()).unwrap();
        let r = pelhaim_core::testkit::sample_review(PlanId(4), "a", 1);
        s.save_review(&r, chrono::Utc::now(), 1).unwrap();
        s.append(
            &OwnerEvent::DecisionLogged(Decision {
                id: DecisionId(1),
                project: "ethica".into(),
                date: chrono::NaiveDate::from_ymd_opt(2026, 12, 28).unwrap(),
                title: "Corpus: synthetic".into(),
                why: "Which corpus?".into(),
                who: Who::Owner,
                origin: pelhaim_core::Origin::Local,
                source_alert: None,
                written_to_md: false,
                project_name: None,
                plan_step: None,
                session: Some(SessionKey("claude:A".into())),
            }),
            chrono::Utc::now(),
        )
        .unwrap();
    }
    out(&rig.run(&["--all"]));
    let s = Store::open(&rig.db()).unwrap();
    assert!(s.review(PlanId(4), "a").unwrap().is_some());
    assert_eq!(s.decisions(10).unwrap().len(), 1);
}

/// Review fix (Open question 2 (a)): an explicit session is tombstoned even when nothing
/// of it is saved yet.
#[test]
fn forget_unsaved_session_still_tombstones() {
    let rig = Rig::new();
    rig.saved(&[("claude:A", "ethica", days_ago(10))]);
    let dry = out(&rig.run(&["--session", "claude:Z", "--dry-run"]));
    assert!(dry.contains("dry run: nothing was deleted"), "{dry}");
    assert!(
        Store::open(&rig.db())
            .unwrap()
            .forgotten()
            .unwrap()
            .is_empty()
    );
    let text = out(&rig.run(&["--session", "claude:Z"]));
    assert_eq!(
        text,
        "claude:Z: nothing saved; it will not be saved from now on\n"
    );
    let forgotten = Store::open(&rig.db()).unwrap().forgotten().unwrap();
    assert!(forgotten.contains(&SessionKey("claude:Z".into())));
    assert_eq!(rig.keys(), ["claude:A"]);
}

/// Review fix: the tombstone is written before the file is deleted, so a delete that fails
/// still leaves the session never saved again.
#[test]
fn forget_tombstones_before_deleting() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new();
    rig.saved(&[("claude:A", "ethica", days_ago(10))]);
    let dir = rig.root().join("ethica");
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
    let o = rig.run(&["--session", "claude:A"]);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!o.status.success(), "the delete failed");
    assert!(rig.file("ethica", "claude:A").exists());
    let forgotten = Store::open(&rig.db()).unwrap().forgotten().unwrap();
    assert!(forgotten.contains(&SessionKey("claude:A".into())));
}
