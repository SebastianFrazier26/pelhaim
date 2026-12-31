//! The conversation feed from observe (M3c Task 5), against tempdir copies of the fixture
//! homes; never the real home.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{Running, append, files_under, live_home, opts, run_once};
use pelhaim_adapters::conv::{Origin, RawLine};
use pelhaim_adapters::observe::{ObserveClaude, ObserveCodex, ObserveOptions};
use pelhaim_core::{Event, SessionKey};
use tokio::sync::mpsc;

fn once(home: &Path) -> ObserveOptions {
    ObserveOptions {
        once: true,
        ..opts(home)
    }
}

fn live(home: &Path) -> ObserveOptions {
    ObserveOptions {
        poll: Duration::from_millis(100),
        sweep: Duration::from_millis(300),
        ..opts(home)
    }
}

fn drain(rx: &mut mpsc::Receiver<RawLine>) -> Vec<RawLine> {
    let mut out = Vec::new();
    while let Ok(l) = rx.try_recv() {
        out.push(l);
    }
    out
}

async fn wait_lines(
    rx: &mut mpsc::Receiver<RawLine>,
    within: Duration,
    done: impl Fn(&[RawLine]) -> bool,
) -> Vec<RawLine> {
    let deadline = tokio::time::Instant::now() + within;
    let mut got = Vec::new();
    while !done(&got) {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(l)) => got.push(l),
            _ => panic!("sink did not get the lines in time; got {got:#?}"),
        }
    }
    got
}

fn span(l: &RawLine) -> (PathBuf, u64, u64) {
    match &l.origin {
        Origin::Observe {
            source,
            offset,
            end,
            ..
        } => (source.clone(), *offset, *end),
        o => panic!("not an observe line: {o:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sink_gets_every_line_with_offsets() {
    let home = live_home("claude");
    let (tx, mut rx) = mpsc::channel(100_000);
    run_once(Box::new(ObserveClaude::with_sink(once(home.path()), tx))).await;
    let got = drain(&mut rx);
    let mut checked = 0;
    for path in files_under(home.path()) {
        if path.extension().is_none_or(|e| e != "jsonl") {
            continue;
        }
        let bytes = fs::read(&path).unwrap();
        let mine: Vec<&RawLine> = got.iter().filter(|l| span(l).0 == path).collect();
        // Every complete non-empty line, in order, each naming its own bytes.
        let expected: Vec<&[u8]> = bytes
            .split_inclusive(|b| *b == b'\n')
            .filter(|l| l.ends_with(b"\n") && l.len() > 1)
            .collect();
        assert_eq!(mine.len(), expected.len(), "{}", path.display());
        for l in &mine {
            let (_, off, end) = span(l);
            let raw = &bytes[off as usize..end as usize];
            assert_eq!(raw.strip_suffix(b"\n").unwrap(), l.line.as_slice());
            assert!(l.key.is_some(), "every fixture line is keyed");
            checked += 1;
        }
    }
    assert!(checked >= 30, "{checked}");
    let s1: Vec<_> = got
        .iter()
        .filter(|l| l.key == Some(SessionKey::claude("S1")))
        .collect();
    assert!(!s1.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn no_sink_changes_nothing() {
    for tool in ["claude", "codex"] {
        let home = live_home(tool);
        let (plain, fed): (Vec<Event>, Vec<Event>) = if tool == "claude" {
            let (tx, _rx) = mpsc::channel(100_000);
            (
                run_once(Box::new(ObserveClaude::new(once(home.path())))).await,
                run_once(Box::new(ObserveClaude::with_sink(once(home.path()), tx))).await,
            )
        } else {
            let (tx, _rx) = mpsc::channel(100_000);
            (
                run_once(Box::new(ObserveCodex::new(once(home.path())))).await,
                run_once(Box::new(ObserveCodex::with_sink(once(home.path()), tx))).await,
            )
        };
        assert!(plain.len() > 3);
        assert_eq!(plain, fed, "{tool}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn sink_gone_keeps_observing() {
    let home = live_home("claude");
    let (tx, rx) = mpsc::channel(1);
    drop(rx);
    let plain = run_once(Box::new(ObserveClaude::new(once(home.path())))).await;
    let fed = run_once(Box::new(ObserveClaude::with_sink(once(home.path()), tx))).await;
    assert_eq!(plain, fed);
}

fn codex_line(at: &str, body: &str) -> String {
    format!(r#"{{"timestamp":"{at}",{body}}}"#)
}

#[tokio::test(flavor = "multi_thread")]
async fn codex_lines_before_key_held_then_sent() {
    let home = tempfile::tempdir().unwrap();
    let day = home.path().join("sessions/2026/12/28");
    fs::create_dir_all(&day).unwrap();
    let file = day.join("rollout-2026-12-28T10-00-00-K1.jsonl");
    let early = codex_line(
        "2026-12-28T10:00:00Z",
        r#""type":"event_msg","payload":{"type":"task_started"}"#,
    );
    fs::write(&file, format!("{early}\n")).unwrap();

    let (tx, mut rx) = mpsc::channel(1024);
    let mut run = Running::start(Box::new(ObserveCodex::with_sink(live(home.path()), tx)), 64);
    run.caught_up().await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(drain(&mut rx).is_empty(), "held until the key is known");

    let meta = codex_line(
        "2026-12-28T10:00:01Z",
        r#""type":"session_meta","payload":{"id":"K1","timestamp":"2026-12-28T10:00:01Z","cwd":"/w","cli_version":"0.158.0"}"#,
    );
    append(&file, &meta);
    let got = wait_lines(&mut rx, Duration::from_secs(10), |g| g.len() >= 2).await;
    let key = Some(SessionKey::codex("K1"));
    assert_eq!(got[0].key, key);
    assert_eq!(got[0].line, early.as_bytes());
    assert_eq!(span(&got[0]).1, 0);
    assert_eq!(got[1].key, key);
    assert_eq!(got[1].line, meta.as_bytes());
    assert_eq!(span(&got[1]).1, early.len() as u64 + 1);
    run.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn reset_sends_marker() {
    let home = live_home("claude");
    let path = home.path().join("projects/-Users-owner/S2.jsonl");
    let (tx, mut rx) = mpsc::channel(100_000);
    let mut run = Running::start(
        Box::new(ObserveClaude::with_sink(live(home.path()), tx)),
        64,
    );
    run.caught_up().await;
    let key = SessionKey::claude("S2");
    let before = wait_lines(&mut rx, Duration::from_secs(10), |g| {
        g.iter().filter(|l| l.key.as_ref() == Some(&key)).count() >= 3
    })
    .await;
    assert!(before.iter().all(|l| !l.line.is_empty()));

    // Replaced by a shorter file: a reset whether or not the disk reuses the inode.
    let text = fs::read_to_string(&path).unwrap();
    let first = text.lines().next().unwrap();
    fs::remove_file(&path).unwrap();
    fs::write(&path, format!("{first}\n")).unwrap();
    let got = wait_lines(&mut rx, Duration::from_secs(10), |g| {
        g.iter()
            .any(|l| l.line.is_empty() && l.key.as_ref() == Some(&key))
    })
    .await;
    let marker = got
        .iter()
        .find(|l| l.line.is_empty() && l.key.as_ref() == Some(&key))
        .unwrap();
    match &marker.origin {
        Origin::Observe { source, offset, .. } => {
            assert_eq!(source, &path);
            assert_eq!(*offset, 0);
        }
        o => panic!("{o:?}"),
    }
    run.shutdown().await;
}
