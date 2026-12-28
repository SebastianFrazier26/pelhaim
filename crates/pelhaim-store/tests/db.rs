use chrono::{NaiveDate, TimeZone, Utc};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pelhaim_core::conversation::{ConvFile, ConvKind};
use pelhaim_core::review::{
    BranchScope, DiffLine, Hunk, LineKind, ReviewBrief, ReviewFile, ReviewKey, StationReview,
};
use pelhaim_core::{
    AlertId, AssignTarget, Check, Choice, Decision, DecisionId, Origin, OwnerEvent, Plan, PlanId,
    PlanStatus, PlanStep, PushedHead, RefSnapshot, RestoredPlan, RestoredState, RestoredStation,
    SavedPlan, SessionKey, StationStatus, StationTiming, Tool, Ts, Who,
};
use pelhaim_store::{SourceRow, SourceState, Store};
use rusqlite::Connection;

fn t(secs: i64) -> Ts {
    Utc.timestamp_opt(1_795_000_000 + secs, 123_456_789)
        .unwrap()
}

fn decision(id: i64, alert: &str) -> Decision {
    Decision {
        id: DecisionId(id),
        project: "pelhaim".into(),
        date: NaiveDate::from_ymd_opt(2026, 11, 23).unwrap(),
        title: format!("Decision {id}"),
        why: "because".into(),
        who: Who::Owner,
        origin: Origin::Local,
        source_alert: Some(AlertId(alert.into())),
        written_to_md: false,
        project_name: None,
        plan_step: None,
        session: None,
    }
}

fn open(dir: &tempfile::TempDir) -> Store {
    Store::open(&dir.path().join("nested/data/pelhaim.db")).unwrap()
}

#[test]
fn append_then_load_restores_assignments_tray_decisions() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    assert_eq!(s.load().unwrap(), RestoredState::default());

    let a = SessionKey::claude("S1");
    let b = SessionKey::claude("S2");
    s.append(
        &OwnerEvent::Assigned {
            session: a.clone(),
            target: AssignTarget::Dispatch,
        },
        t(1),
    )
    .unwrap();
    s.append(
        &OwnerEvent::Assigned {
            session: b.clone(),
            target: AssignTarget::Project("x".into()),
        },
        t(2),
    )
    .unwrap();
    // A reassignment replaces the earlier target and time.
    s.append(
        &OwnerEvent::Assigned {
            session: a.clone(),
            target: AssignTarget::Project("pelhaim".into()),
        },
        t(3),
    )
    .unwrap();
    s.append(
        &OwnerEvent::Dismissed {
            alert: AlertId("q:claude:S1:c1".into()),
        },
        t(4),
    )
    .unwrap();
    s.append(
        &OwnerEvent::Answered {
            alert: AlertId("q:claude:S1:c2".into()),
            choice: Choice::Options(vec![0]),
            origin: Origin::Remote {
                device_id: "phone".into(),
            },
        },
        t(5),
    )
    .unwrap();
    s.append(
        &OwnerEvent::DecisionLogged(decision(1, "q:claude:S1:c2")),
        t(6),
    )
    .unwrap();

    let r = s.load().unwrap();
    assert_eq!(
        r.assignments,
        vec![
            (a, AssignTarget::Project("pelhaim".into()), t(3)),
            (b, AssignTarget::Project("x".into()), t(2)),
        ]
    );
    assert_eq!(
        r.tray.into_iter().collect::<Vec<_>>(),
        vec![AlertId("q:claude:S1:c1".into())]
    );
    assert_eq!(r.decisions, vec![decision(1, "q:claude:S1:c2")]);
}

#[test]
fn reopen_removes_from_tray() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    let kept = AlertId("q:claude:S1:c1".into());
    let reopened = AlertId("assign:claude:S2".into());
    for alert in [&kept, &reopened] {
        s.append(
            &OwnerEvent::Dismissed {
                alert: alert.clone(),
            },
            t(1),
        )
        .unwrap();
    }
    s.append(
        &OwnerEvent::Reopened {
            alert: reopened.clone(),
        },
        t(2),
    )
    .unwrap();
    assert_eq!(
        s.load().unwrap().tray.into_iter().collect::<Vec<_>>(),
        vec![kept]
    );

    // Dismissing again after a reopen parks it again.
    s.append(
        &OwnerEvent::Dismissed {
            alert: reopened.clone(),
        },
        t(3),
    )
    .unwrap();
    assert!(s.load().unwrap().tray.contains(&reopened));
}

#[test]
fn decision_exported_flips_flag() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.append(&OwnerEvent::DecisionLogged(decision(1, "q:a")), t(1))
        .unwrap();
    s.append(&OwnerEvent::DecisionLogged(decision(2, "q:b")), t(2))
        .unwrap();
    s.append(&OwnerEvent::DecisionExported { id: DecisionId(1) }, t(3))
        .unwrap();

    let loaded = s.load().unwrap().decisions;
    assert_eq!(loaded.len(), 2);
    assert!(loaded[0].written_to_md);
    assert!(!loaded[1].written_to_md);

    let newest_first = s.decisions(10).unwrap();
    assert_eq!(
        newest_first.iter().map(|d| d.id).collect::<Vec<_>>(),
        vec![DecisionId(2), DecisionId(1)]
    );
    assert!(newest_first[1].written_to_md);
    assert_eq!(s.decisions(1).unwrap().len(), 1);
    assert_eq!(s.decisions(1).unwrap()[0].id, DecisionId(2));
}

#[test]
fn answered_default_keeps_the_original_row_and_logs_a_new_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    let parked = |id, alert: &str| {
        let mut d = decision(id, alert);
        d.who = Who::AgentDefaultUnconfirmed;
        d
    };
    s.append(&OwnerEvent::DecisionLogged(parked(1, "park:a:1")), t(1))
        .unwrap();
    s.append(&OwnerEvent::DecisionLogged(parked(2, "park:a:2")), t(2))
        .unwrap();
    s.append(&OwnerEvent::DecisionExported { id: DecisionId(1) }, t(3))
        .unwrap();
    for (original, confirmed, answer, at) in [(1, true, 3, 4), (2, false, 4, 5)] {
        s.append(
            &OwnerEvent::DefaultAnswered {
                original: DecisionId(original),
                confirmed,
            },
            t(at),
        )
        .unwrap();
        s.append(
            &OwnerEvent::DecisionLogged(decision(answer, &format!("park:a:{original}:answer"))),
            t(at),
        )
        .unwrap();
    }

    let check = |s: &Store| {
        let d = s.load().unwrap().decisions;
        assert_eq!(d.len(), 4);
        assert_eq!(d[0].who, Who::AgentDefaultOwnerConfirmed);
        assert_eq!(d[0].title, "Decision 1");
        assert!(d[0].written_to_md, "the export flag survives");
        assert_eq!(d[1].who, Who::AgentDefaultUnconfirmed, "an override");
        assert_eq!((d[2].id, d[2].who), (DecisionId(3), Who::Owner));
        assert_eq!((d[3].id, d[3].who), (DecisionId(4), Who::Owner));
    };
    check(&s);
    s.rebuild_projections().unwrap();
    check(&s);
    drop(s);
    check(&open(&dir));
}

#[test]
fn logging_the_same_alert_twice_keeps_one_decision() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.append(&OwnerEvent::DecisionLogged(decision(1, "q:a")), t(1))
        .unwrap();
    s.append(&OwnerEvent::DecisionLogged(decision(1, "q:a")), t(2))
        .unwrap();
    // After a restart the engine no longer knows the alert was logged and
    // may log it again under a fresh id.
    s.append(&OwnerEvent::DecisionLogged(decision(2, "q:a")), t(3))
        .unwrap();
    let mut unsourced = decision(3, "unused");
    unsourced.source_alert = None;
    let mut unsourced2 = decision(4, "unused");
    unsourced2.source_alert = None;
    s.append(&OwnerEvent::DecisionLogged(unsourced), t(4))
        .unwrap();
    s.append(&OwnerEvent::DecisionLogged(unsourced2), t(5))
        .unwrap();

    let ids: Vec<_> = s.load().unwrap().decisions.iter().map(|d| d.id).collect();
    assert_eq!(ids, vec![DecisionId(1), DecisionId(3), DecisionId(4)]);
    let before = s.load().unwrap();
    s.rebuild_projections().unwrap();
    assert_eq!(s.load().unwrap(), before);
}

#[test]
fn event_replay_equals_projections() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    let mut next_decision = 1;
    for i in 0..50i64 {
        let session = SessionKey::claude(&format!("S{}", i % 7));
        let alert = AlertId(format!("q:claude:S{}:c{}", i % 5, i % 3));
        let ev = match i % 6 {
            0 => OwnerEvent::Assigned {
                session,
                target: if i % 4 == 0 {
                    AssignTarget::Dispatch
                } else {
                    AssignTarget::Project(format!("p{}", i % 3))
                },
            },
            1 => OwnerEvent::Dismissed { alert },
            2 => OwnerEvent::Reopened { alert },
            3 => OwnerEvent::Answered {
                alert,
                choice: Choice::Text(format!("answer {i}")),
                origin: Origin::Local,
            },
            4 => {
                let d = decision(next_decision, &format!("q:{i}"));
                next_decision += 1;
                OwnerEvent::DecisionLogged(d)
            }
            _ => OwnerEvent::DecisionExported {
                id: DecisionId(i % 4 + 1),
            },
        };
        s.append(&ev, t(i)).unwrap();
    }
    let a = s.load().unwrap();
    assert!(!a.assignments.is_empty());
    assert!(!a.tray.is_empty());
    assert!(a.decisions.iter().any(|d| d.written_to_md));
    assert!(a.decisions.iter().any(|d| !d.written_to_md));

    s.rebuild_projections().unwrap();
    assert_eq!(s.load().unwrap(), a);

    let rows: i64 = Connection::open(dir.path().join("nested/data/pelhaim.db"))
        .unwrap()
        .query_row(
            "SELECT count(*) FROM events WHERE source = 'owner'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rows, 50);
}

#[test]
fn reopening_db_keeps_data_and_schema_version() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/data/pelhaim.db");
    {
        let mut s = Store::open(&path).unwrap();
        s.append(
            &OwnerEvent::Assigned {
                session: SessionKey::claude("S1"),
                target: AssignTarget::Dispatch,
            },
            t(1),
        )
        .unwrap();
        s.append(
            &OwnerEvent::Dismissed {
                alert: AlertId("q:x".into()),
            },
            t(2),
        )
        .unwrap();
        s.append(&OwnerEvent::DecisionLogged(decision(1, "q:x")), t(3))
            .unwrap();
    }
    let before = Store::open(&path).unwrap().load().unwrap();
    let s = Store::open(&path).unwrap();
    assert_eq!(s.load().unwrap(), before);
    assert_eq!(before.assignments.len(), 1);
    assert_eq!(before.tray.len(), 1);
    assert_eq!(before.decisions.len(), 1);
    drop(s);

    let conn = Connection::open(&path).unwrap();
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, 6);
    let kinds: Vec<String> = conn
        .prepare("SELECT kind FROM events ORDER BY id")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(kinds, vec!["Assigned", "Dismissed", "DecisionLogged"]);
}

#[test]
fn newer_schema_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA user_version = 99")
        .unwrap();
    assert!(Store::open(&path).is_err());
}

// A concurrent `pelhaim decisions` or `--headless` reader must not make the
// board's writes fail with SQLITE_BUSY.
#[test]
fn append_succeeds_while_another_connection_reads_or_briefly_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/data/pelhaim.db");
    let mut s = Store::open(&path).unwrap();
    let dismissed = |i: u32| OwnerEvent::Dismissed {
        alert: AlertId(format!("a{i}")),
    };

    let reader = Connection::open(&path).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let _: i64 = reader
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    s.append(&dismissed(1), t(1)).unwrap();
    reader.execute_batch("COMMIT").unwrap();

    let writer = Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        writer.execute_batch("COMMIT").unwrap();
    });
    s.append(&dismissed(2), t(2)).unwrap();
    release.join().unwrap();
    assert_eq!(s.load().unwrap().tray.len(), 2);
}

fn timing(key: &str, project: Option<&str>, est: u32, actual: u32) -> StationTiming {
    StationTiming {
        key: key.into(),
        project: project.map(str::to_string),
        estimate_secs: est,
        actual_secs: actual,
    }
}

#[test]
fn station_timings_load_in_order_once_and_survive_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    let a = timing("claude:S1#0", Some("ethica"), 600, 900);
    let b = timing("claude:S2#3", None, 60, 30);
    s.append(&OwnerEvent::StationTimed(a.clone()), t(1))
        .unwrap();
    s.append(&OwnerEvent::StationTimed(b.clone()), t(2))
        .unwrap();
    s.append(
        &OwnerEvent::StationTimed(timing("claude:S1#0", None, 1, 1)),
        t(3),
    )
    .unwrap();
    assert_eq!(s.load().unwrap().timings, [a.clone(), b.clone()]);
    s.rebuild_projections().unwrap();
    assert_eq!(s.load().unwrap().timings, [a, b]);
}

const V1_SQL: &str = "
CREATE TABLE events(id INTEGER PRIMARY KEY, ts TEXT NOT NULL, source TEXT NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL);
CREATE TABLE assignments(session_key TEXT PRIMARY KEY, target_json TEXT NOT NULL, at TEXT NOT NULL);
CREATE TABLE tray(alert_id TEXT PRIMARY KEY);
CREATE TABLE decisions(id INTEGER PRIMARY KEY, json TEXT NOT NULL, written_to_md INTEGER NOT NULL);
CREATE UNIQUE INDEX decisions_source_alert ON decisions(json_extract(json, '$.source_alert'));
PRAGMA user_version = 1;
";

const V2_SQL: &str = "
CREATE TABLE station_timings(sample_key TEXT PRIMARY KEY, project TEXT, estimate_secs INTEGER NOT NULL, actual_secs INTEGER NOT NULL, at TEXT NOT NULL);
PRAGMA user_version = 2;
";

const V3_SQL: &str = "
CREATE TABLE plans(id INTEGER PRIMARY KEY, project TEXT NOT NULL, json TEXT NOT NULL);
CREATE TABLE stations(plan_id INTEGER NOT NULL, step TEXT NOT NULL, json TEXT NOT NULL, PRIMARY KEY(plan_id, step));
PRAGMA user_version = 3;
";

fn user_version(path: &Path) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

/// Rows an older pelhaim wrote, through its own SQL rather than this build's `append`.
fn seed_v1_rows(conn: &Connection) {
    let d = decision(1, "q:old");
    conn.execute(
        "INSERT INTO decisions(id, json, written_to_md) VALUES (?1, ?2, 1)",
        rusqlite::params![d.id.0, serde_json::to_string(&d).unwrap()],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO assignments(session_key, target_json, at) VALUES ('claude:S1', ?1, '2026-11-23T10:00:00Z')",
        [serde_json::to_string(&AssignTarget::Project("ethica".into())).unwrap()],
    )
    .unwrap();
    conn.execute("INSERT INTO tray(alert_id) VALUES ('q:old')", [])
        .unwrap();
    conn.execute(
        "INSERT INTO events(ts, source, kind, payload_json) VALUES ('2026-11-23T10:00:00Z', 'owner', 'Dismissed', ?1)",
        [serde_json::to_string(&OwnerEvent::Dismissed { alert: AlertId("q:old".into()) }).unwrap()],
    )
    .unwrap();
}

fn plan(id: u32, status: PlanStatus) -> Plan {
    let step = |sid: &str, deps: &[&str]| PlanStep {
        id: sid.into(),
        title: format!("Step {sid}"),
        detail: format!("Do {sid}."),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        tool: Tool::Claude,
        model: None,
        estimate_hours: Some(1.0),
        design: false,
        security: false,
        signoff: Vec::new(),
        acceptance: vec![Check::Command {
            argv: vec!["cargo".into(), "test".into()],
        }],
        keyword_override: false,
        skip: false,
    };
    Plan {
        id: PlanId(id),
        project: "ethica".into(),
        goal: "Ship the parser".into(),
        steps: vec![step("a", &[]), step("b", &["a"])],
        status,
        revision: 2,
    }
}

fn saved(id: u32, status: PlanStatus) -> SavedPlan {
    SavedPlan {
        plan: plan(id, status),
        approved_at: Some(t(5)),
        prs_opened: BTreeMap::new(),
        prs_declined: Vec::new(),
    }
}

fn station(step: &str, status: StationStatus) -> RestoredStation {
    RestoredStation {
        step: step.into(),
        status,
        branch: Some(format!("pelhaim/ethica/{step}-1005")),
        base: Some("main".into()),
        session: Some(SessionKey::claude(&format!("S-{step}"))),
        worktree: Some(PathBuf::from(format!("/wt/ethica/{step}-1005"))),
        attempts: 2,
        train_number: Some(1005),
        refs: Some(RefSnapshot {
            refs: BTreeMap::from([("refs/heads/main".into(), "abc".into())]),
            root_status: String::new(),
        }),
        conflict: false,
        taken_over: false,
    }
}

fn changed(plan: u32, s: &RestoredStation) -> OwnerEvent {
    OwnerEvent::StationChanged {
        plan: PlanId(plan),
        step: s.step.clone(),
        status: s.status,
        branch: s.branch.clone(),
        base: s.base.clone(),
        session: s.session.clone(),
        worktree: s.worktree.clone(),
        attempts: s.attempts,
        train_number: s.train_number,
        refs: s.refs.clone(),
        conflict: s.conflict,
        taken_over: s.taken_over,
    }
}

#[test]
fn v1_database_migrates_to_v6() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(V1_SQL).unwrap();
        seed_v1_rows(&conn);
    }
    let mut s = Store::open(&path).unwrap();
    assert_eq!(user_version(&path), 6);
    let restored = s.load().unwrap();
    assert_eq!(
        restored.decisions,
        vec![Decision {
            written_to_md: true,
            ..decision(1, "q:old")
        }]
    );
    assert_eq!(restored.assignments.len(), 1);
    assert!(restored.tray.contains(&AlertId("q:old".into())));
    assert!(restored.plans.is_empty());

    s.append(&OwnerEvent::StationTimed(timing("k#0", None, 10, 20)), t(1))
        .unwrap();
    s.append(&OwnerEvent::PlanSaved(saved(1, PlanStatus::Running)), t(2))
        .unwrap();
    let restored = s.load().unwrap();
    assert_eq!(restored.timings.len(), 1);
    assert_eq!(restored.plans.len(), 1);
}

#[test]
fn v2_database_migrates_to_v6() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(V1_SQL).unwrap();
        conn.execute_batch(V2_SQL).unwrap();
        seed_v1_rows(&conn);
        for (key, project, est, actual) in [
            ("claude:S1#0", Some("ethica"), 600, 900),
            ("claude:S2#1", None, 60, 30),
        ] {
            conn.execute(
                "INSERT INTO station_timings(sample_key, project, estimate_secs, actual_secs, at) VALUES (?1, ?2, ?3, ?4, '2026-11-23T10:00:00Z')",
                rusqlite::params![key, project, est, actual],
            )
            .unwrap();
        }
    }
    let s = Store::open(&path).unwrap();
    assert_eq!(user_version(&path), 6);
    let restored = s.load().unwrap();
    assert_eq!(
        restored.timings,
        vec![
            timing("claude:S1#0", Some("ethica"), 600, 900),
            timing("claude:S2#1", None, 60, 30)
        ]
    );
    assert_eq!(restored.decisions.len(), 1);
    assert_eq!(restored.assignments.len(), 1);
    assert_eq!(restored.tray.len(), 1);
    drop(s);
    // Reopening a v4 store migrates nothing again.
    let again = Store::open(&path).unwrap().load().unwrap();
    assert_eq!(again, restored);
    let events: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(events, 1);
}

// Forward-only and transactional: a v3 step that fails leaves the v2 store as it was.
#[test]
fn failed_v3_migration_leaves_v2_intact() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(V1_SQL).unwrap();
        conn.execute_batch(V2_SQL).unwrap();
        seed_v1_rows(&conn);
        conn.execute_batch("CREATE TABLE stations(x TEXT);")
            .unwrap();
    }
    assert!(Store::open(&path).is_err());
    assert_eq!(user_version(&path), 2);
    let conn = Connection::open(&path).unwrap();
    let plans: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'plans'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(plans, 0);
    let decisions: i64 = conn
        .query_row("SELECT count(*) FROM decisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(decisions, 1);
}

#[test]
fn plans_and_stations_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    let first = saved(3, PlanStatus::Approved);
    s.append(&OwnerEvent::PlanSaved(first), t(1)).unwrap();
    let a_ready = station("a", StationStatus::Ready);
    s.append(&changed(3, &a_ready), t(2)).unwrap();
    // Later saves replace the row: the plan moves on, a station changes twice.
    let mut later = saved(3, PlanStatus::Running);
    later
        .prs_opened
        .insert("git:3:a".into(), vec!["pelhaim/ethica/a-1005".into()]);
    s.append(&OwnerEvent::PlanSaved(later.clone()), t(3))
        .unwrap();
    let a_active = station("a", StationStatus::Active);
    s.append(&changed(3, &a_active), t(4)).unwrap();
    let mut b = station("b", StationStatus::Pending);
    b.branch = None;
    b.base = None;
    b.session = None;
    b.worktree = None;
    b.attempts = 0;
    b.train_number = None;
    b.refs = None;
    b.conflict = true;
    b.taken_over = true;
    s.append(&changed(3, &b), t(5)).unwrap();
    s.append(&OwnerEvent::PlanSaved(saved(1, PlanStatus::Done)), t(6))
        .unwrap();

    let restored = s.load().unwrap();
    assert_eq!(
        restored.plans,
        vec![
            RestoredPlan {
                plan: plan(1, PlanStatus::Done),
                approved_at: Some(t(5)),
                stations: Vec::new(),
                prs_opened: BTreeMap::new(),
                prs_declined: Vec::new(),
                pushed: Vec::new(),
            },
            RestoredPlan {
                plan: later.plan,
                approved_at: later.approved_at,
                stations: vec![a_active, b],
                prs_opened: later.prs_opened,
                prs_declined: later.prs_declined,
                pushed: Vec::new(),
            },
        ]
    );
    let back: RestoredState =
        serde_json::from_str(&serde_json::to_string(&restored).unwrap()).unwrap();
    assert_eq!(back, restored);
}

#[test]
fn rebuild_projections_includes_plans() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    let mut s = Store::open(&path).unwrap();
    s.append(&OwnerEvent::PlanSaved(saved(2, PlanStatus::Running)), t(1))
        .unwrap();
    s.append(&changed(2, &station("a", StationStatus::Checking)), t(2))
        .unwrap();
    s.append(&changed(2, &station("a", StationStatus::Done)), t(3))
        .unwrap();
    s.append(&changed(2, &station("b", StationStatus::Active)), t(4))
        .unwrap();
    let before = s.load().unwrap();
    assert_eq!(before.plans.len(), 1);
    assert_eq!(before.plans[0].stations.len(), 2);

    Connection::open(&path)
        .unwrap()
        .execute_batch("DELETE FROM plans; DELETE FROM stations; INSERT INTO stations(plan_id, step, json) VALUES (9, 'zz', '{}');")
        .unwrap();
    s.rebuild_projections().unwrap();
    assert_eq!(s.load().unwrap(), before);
}

/// Review finding G (2026-12-21): a new data folder is 0700 and the database files 0600; an
/// existing database is narrowed to 0600.
#[cfg(unix)]
#[test]
fn data_folder_and_database_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let db = data.join("pelhaim.db");
    let mut s = Store::open(&db).unwrap();
    s.append(
        &OwnerEvent::Dismissed {
            alert: AlertId("a".into()),
        },
        t(1),
    )
    .unwrap();
    assert_eq!(mode(&data), 0o700);
    assert_eq!(mode(&db), 0o600);
    for suffix in ["-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{suffix}", db.display()));
        if p.exists() {
            assert_eq!(mode(&p), 0o600, "{suffix}");
        }
    }
    drop(s);
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
    Store::open(&db).unwrap();
    assert_eq!(mode(&db), 0o600, "an existing database is narrowed");
}

fn v2_file(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(V1_SQL).unwrap();
    conn.execute_batch(V2_SQL).unwrap();
    seed_v1_rows(&conn);
}

/// Review finding C (2026-12-21): the file as it was is kept before an upgrade, and an
/// existing backup is never overwritten.
#[test]
fn every_upgrade_keeps_its_own_backup_of_the_old_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    v2_file(&path);
    let bak = pelhaim_store::backup_path(&path, 2);
    assert_eq!(bak, dir.path().join("pelhaim.db.schema2.bak"));
    Store::open(&path).unwrap();
    assert_eq!(user_version(&path), 6);
    assert_eq!(user_version(&bak), 2, "the backup is the old schema");
    let n: i64 = Connection::open(&bak)
        .unwrap()
        .query_row("SELECT count(*) FROM decisions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1, "with the old rows");

    // A second v2 file (after a rollback, say) gets its own fresh backup beside the first,
    // which is left alone.
    std::fs::remove_file(&path).unwrap();
    for s in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{s}", path.display()));
    }
    std::fs::write(&bak, b"kept").unwrap();
    v2_file(&path);
    Store::open(&path).unwrap();
    assert_eq!(std::fs::read(&bak).unwrap(), b"kept");
    let second = dir.path().join("pelhaim.db.schema2.2.bak");
    assert_eq!(
        user_version(&second),
        2,
        "a new backup of the newer v2 file"
    );
    assert_eq!(
        pelhaim_store::new_backup_path(&path, 2),
        dir.path().join("pelhaim.db.schema2.3.bak")
    );
}

#[test]
fn a_fresh_database_makes_no_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    Store::open(&path).unwrap();
    assert_eq!(
        std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(".bak"))
            .count(),
        0
    );
}

/// Review finding C (2026-12-21): read-only commands never upgrade the store.
#[test]
fn read_only_open_reports_needs_upgrade_and_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    v2_file(&path);
    let before = std::fs::read(&path).unwrap();
    let err = Store::open_read_only(&path).err().expect("refused");
    assert!(
        matches!(err, pelhaim_store::StoreError::NeedsUpgrade(2)),
        "{err}"
    );
    assert!(err.to_string().contains("needs an upgrade"), "{err}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!pelhaim_store::backup_path(&path, 2).exists());

    Store::open(&path).unwrap();
    let s = Store::open_read_only(&path).unwrap();
    assert_eq!(s.load().unwrap().decisions.len(), 1);
    assert!(Store::open_read_only(&dir.path().join("missing.db")).is_err());
}

/// Review finding C (2026-12-21): one pelhaim per data folder; a crash's leftover lock file
/// does not block the next start.
#[test]
fn data_folder_lock_is_exclusive_and_stale_files_are_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    let lock = pelhaim_store::lock_data_dir(&data).unwrap();
    let pid = std::process::id().to_string();
    assert_eq!(std::fs::read_to_string(lock.path()).unwrap(), pid);
    let err = pelhaim_store::lock_data_dir(&data).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains("another pelhaim") && msg.contains(&format!("pid {pid}")),
        "{msg}"
    );
    drop(lock);
    let again = pelhaim_store::lock_data_dir(&data).unwrap();
    drop(again);

    std::fs::write(data.join(pelhaim_store::lock::LOCK_FILE), "999999").unwrap();
    let taken = pelhaim_store::lock_data_dir(&data).unwrap();
    assert_eq!(std::fs::read_to_string(taken.path()).unwrap(), pid);
}

fn pushed_head(plan: u32, key: &str, branch: &str, head: &str) -> PushedHead {
    PushedHead {
        plan: PlanId(plan),
        alert_key: key.into(),
        branch: branch.into(),
        head: head.into(),
        push_url: "https://github.com/o/r.git".into(),
        pr_url: "https://github.com/o/r/pull/7".into(),
    }
}

/// A v3 file as the previous pelhaim left it: a plan with an opened stack (branch names only).
fn v3_file(path: &Path) -> SavedPlan {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(V1_SQL).unwrap();
    conn.execute_batch(V2_SQL).unwrap();
    conn.execute_batch(V3_SQL).unwrap();
    seed_v1_rows(&conn);
    let mut p = saved(4, PlanStatus::Done);
    p.prs_opened
        .insert("git:req:4:a:1".into(), vec!["pelhaim/ethica/a-1005".into()]);
    conn.execute(
        "INSERT INTO plans(id, project, json) VALUES (4, 'ethica', ?1)",
        [serde_json::to_string(&p).unwrap()],
    )
    .unwrap();
    p
}

/// Owner ruling 2026-12-22: the pushed-heads upgrade keeps a backup of the v3 file under a
/// name of its own, keeps every v3 row, and adds an empty `pushed_heads`.
#[test]
fn v3_database_upgrades_with_a_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    let p = v3_file(&path);
    // An older backup of a v3 file is never overwritten.
    let first = pelhaim_store::backup_path(&path, 3);
    std::fs::write(&first, b"kept").unwrap();

    let mut s = Store::open(&path).unwrap();
    assert_eq!(user_version(&path), 6);
    assert_eq!(std::fs::read(&first).unwrap(), b"kept");
    let bak = dir.path().join("pelhaim.db.schema3.2.bak");
    assert_eq!(user_version(&bak), 3, "the backup is the old schema");
    let plans: i64 = Connection::open(&bak)
        .unwrap()
        .query_row("SELECT count(*) FROM plans", [], |r| r.get(0))
        .unwrap();
    assert_eq!(plans, 1, "with the old rows");

    let restored = s.load().unwrap();
    assert_eq!(restored.decisions.len(), 1);
    assert_eq!(restored.plans.len(), 1);
    assert_eq!(restored.plans[0].prs_opened, p.prs_opened);
    assert!(restored.plans[0].pushed.is_empty());

    let h = pushed_head(4, "git:req:4:a:1", "pelhaim/ethica/a-1005", "1111");
    s.append(&OwnerEvent::BranchPushed(h.clone()), t(9))
        .unwrap();
    drop(s);
    let back = Store::open(&path).unwrap().load().unwrap();
    assert_eq!(back.plans[0].pushed, vec![h]);
}

/// The latest push of a branch in a stack wins; rows stay with their plan and survive a
/// rebuild from the events.
#[test]
fn pushed_heads_load_per_plan_and_survive_rebuild() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    let mut s = Store::open(&path).unwrap();
    s.append(&OwnerEvent::PlanSaved(saved(1, PlanStatus::Done)), t(1))
        .unwrap();
    s.append(&OwnerEvent::PlanSaved(saved(2, PlanStatus::Running)), t(2))
        .unwrap();
    let old = pushed_head(2, "git:req:2:a:1", "pelhaim/ethica/a-1", "1111");
    let new = pushed_head(2, "git:req:2:a:1", "pelhaim/ethica/a-1", "2222");
    let other = pushed_head(2, "git:2:a", "pelhaim/ethica/b-1", "3333");
    for (i, h) in [&old, &new, &other].into_iter().enumerate() {
        s.append(&OwnerEvent::BranchPushed(h.clone()), t(3 + i as i64))
            .unwrap();
    }
    let before = s.load().unwrap();
    assert!(before.plans[0].pushed.is_empty());
    assert_eq!(before.plans[1].pushed, vec![other, new]);

    Connection::open(&path)
        .unwrap()
        .execute_batch("DELETE FROM pushed_heads;")
        .unwrap();
    s.rebuild_projections().unwrap();
    assert_eq!(s.load().unwrap(), before);
}

const V4_SQL: &str = "
CREATE TABLE pushed_heads(plan_id INTEGER NOT NULL, alert_key TEXT NOT NULL, branch TEXT NOT NULL, head TEXT NOT NULL, push_url TEXT NOT NULL, pr_url TEXT NOT NULL, PRIMARY KEY(plan_id, alert_key, branch));
PRAGMA user_version = 4;
";

fn v4_file(path: &Path) -> PushedHead {
    v3_file(path);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(V4_SQL).unwrap();
    let h = pushed_head(4, "git:req:4:a:1", "pelhaim/ethica/a-1005", "1111");
    conn.execute(
        "INSERT INTO pushed_heads(plan_id, alert_key, branch, head, push_url, pr_url) VALUES (4, ?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![h.alert_key, h.branch, h.head, h.push_url, h.pr_url],
    )
    .unwrap();
    h
}

fn review(plan: u32, step: &str, seq: u64, head: &str) -> StationReview {
    StationReview {
        key: ReviewKey::Planned {
            plan: PlanId(plan),
            step: step.into(),
        },
        head: head.into(),
        base: "main".into(),
        summary: "Parser done".into(),
        notes: Some("check the error path".into()),
        started: t(0),
        closed: Some(t(60)),
        estimate_secs: Some(3600),
        files: vec![ReviewFile {
            path: "src/parse.rs".into(),
            old_path: None,
            added: 12,
            removed: 3,
            binary: false,
            hunks: vec![Hunk {
                header: "@@ -1 +1 @@".into(),
                old_start: 1,
                new_start: 1,
                lines: vec![DiffLine {
                    kind: LineKind::Add,
                    text: "fn parse() {}".into(),
                }],
            }],
        }],
        commits: Vec::new(),
        checks: Vec::new(),
        truncated: false,
        approximate: false,
        uncommitted: Some(0),
        capture_seq: seq,
        max_diff: Some(2 << 20),
    }
}

/// M3b: the upgrade keeps a backup of the v4 file and every v4 row, pushed heads included.
#[test]
fn v4_database_migrates_to_v6_with_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    let h = v4_file(&path);
    let s = Store::open(&path).unwrap();
    assert_eq!(user_version(&path), 6);
    let bak = dir.path().join("pelhaim.db.schema4.bak");
    assert_eq!(user_version(&bak), 4, "the backup is the old schema");
    let restored = s.load().unwrap();
    assert_eq!(restored.plans[0].pushed, vec![h]);
    assert!(restored.review_briefs.is_empty());
}

#[test]
fn read_only_open_of_v4_needs_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    v4_file(&path);
    let before = std::fs::read(&path).unwrap();
    let err = Store::open_read_only(&path).err().expect("refused");
    assert!(
        matches!(err, pelhaim_store::StoreError::NeedsUpgrade(4)),
        "{err}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    Store::open(&path).unwrap();
    Connection::open(&path)
        .unwrap()
        .execute_batch("PRAGMA user_version = 7;")
        .unwrap();
    assert!(matches!(
        Store::open(&path).err(),
        Some(pelhaim_store::StoreError::NewerSchema(7))
    ));
}

#[test]
fn review_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    let r = review(3, "a", 1, "abc");
    s.save_review(&r, t(70), 0).unwrap();
    assert_eq!(s.review(PlanId(3), "a").unwrap(), Some(r.clone()));
    assert_eq!(s.review(PlanId(3), "b").unwrap(), None);
    let observed = StationReview {
        key: ReviewKey::Observed {
            repo_dir: "/r".into(),
            from: t(0),
            to: t(1),
            branch_scope: BranchScope::Head,
        },
        ..r
    };
    s.save_review(&observed, t(80), 0).unwrap();
    assert_eq!(
        s.review_briefs().unwrap().len(),
        1,
        "observed reviews are not saved"
    );
}

/// Plan review fix 2: a lower `capture_seq` loses even when it is written later.
#[test]
fn older_review_does_not_overwrite_newer() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.save_review(&review(3, "a", 2, "two"), t(10), 0).unwrap();
    s.save_review(&review(3, "a", 1, "one"), t(20), 0).unwrap();
    assert_eq!(s.review(PlanId(3), "a").unwrap().unwrap().head, "two");
    s.save_review(&review(3, "a", 3, "three"), t(5), 0).unwrap();
    assert_eq!(s.review(PlanId(3), "a").unwrap().unwrap().head, "three");
}

#[test]
fn briefs_load_without_bodies() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.save_review(&review(3, "b", 4, "x"), t(1), 0).unwrap();
    s.save_review(&review(3, "a", 2, "y"), t(1), 0).unwrap();
    let brief = ReviewBrief {
        files: 1,
        added: 12,
        removed: 3,
    };
    let want = vec![
        (PlanId(3), "a".to_string(), brief, 2),
        (PlanId(3), "b".to_string(), brief, 4),
    ];
    assert_eq!(s.review_briefs().unwrap(), want);
    assert_eq!(s.load().unwrap().review_briefs, want);
}

#[test]
fn review_not_in_events_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/data/pelhaim.db");
    let mut s = Store::open(&path).unwrap();
    s.save_review(&review(3, "a", 1, "abc"), t(1), 0).unwrap();
    let n: i64 = Connection::open(&path)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM events WHERE payload_json LIKE '%fn parse()%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 0);
    let events: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(events, 0);
}

/// Plan review fix 11: reviews are not derived from `events`, so a rebuild keeps them.
#[test]
fn rebuild_keeps_reviews() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.save_review(&review(3, "a", 1, "abc"), t(1), 0).unwrap();
    s.rebuild_projections().unwrap();
    assert_eq!(s.review_briefs().unwrap().len(), 1);
    assert!(s.review(PlanId(3), "a").unwrap().is_some());
}

#[test]
fn decisions_for_step() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    let with = |id: i64, alert: &str, plan_step: Option<(u32, &str)>| Decision {
        plan_step: plan_step.map(|(p, st)| (PlanId(p), st.to_string())),
        ..decision(id, alert)
    };
    for d in [
        with(1, "signoff:1:1", Some((3, "a"))),
        with(2, "signoff:2:1", Some((3, "b"))),
        with(3, "signoff:3:1", Some((4, "a"))),
        with(4, "q:old", None),
        with(5, "park:1", Some((3, "a"))),
    ] {
        s.append(&OwnerEvent::DecisionLogged(d), t(1)).unwrap();
    }
    let ids: Vec<i64> = s
        .decisions_for(PlanId(3), "a")
        .unwrap()
        .iter()
        .map(|d| d.id.0)
        .collect();
    assert_eq!(ids, [1, 5]);
    assert!(s.decisions_for(PlanId(9), "a").unwrap().is_empty());
}

const V5_SQL: &str = "
CREATE TABLE station_reviews(plan_id INTEGER NOT NULL, step TEXT NOT NULL, capture_seq INTEGER NOT NULL, head TEXT NOT NULL, brief_json TEXT NOT NULL, body_json TEXT NOT NULL, at TEXT NOT NULL, PRIMARY KEY(plan_id, step));
PRAGMA user_version = 5;
";

/// A v5 file as M3b left it, with one unmasked review row.
fn v5_file(path: &Path) -> StationReview {
    v4_file(path);
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(V5_SQL).unwrap();
    let r = review(4, "a", 1, "abc");
    conn.execute(
        "INSERT INTO station_reviews(plan_id, step, capture_seq, head, brief_json, body_json, at) VALUES (4, 'a', 1, 'abc', ?1, ?2, '2026-12-23T10:00:00Z')",
        rusqlite::params![
            serde_json::to_string(&r.brief()).unwrap(),
            serde_json::to_string(&r).unwrap()
        ],
    )
    .unwrap();
    r
}

fn masked_of(path: &Path, plan: u32, step: &str) -> i64 {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT masked FROM station_reviews WHERE plan_id = ?1 AND step = ?2",
            rusqlite::params![plan, step],
            |r| r.get(0),
        )
        .unwrap()
}

/// M3c: the upgrade keeps a backup of the v5 file, and its review rows stay, unmasked (0).
#[test]
fn v5_database_migrates_to_v6_with_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    let r = v5_file(&path);
    let s = Store::open(&path).unwrap();
    assert_eq!(user_version(&path), 6);
    let bak = dir.path().join("pelhaim.db.schema5.bak");
    assert_eq!(user_version(&bak), 5, "the backup is the old schema");
    assert_eq!(s.review(PlanId(4), "a").unwrap(), Some(r));
    assert_eq!(masked_of(&path, 4, "a"), 0);
    assert!(s.conversations().unwrap().is_empty());
    assert!(s.sources().unwrap().is_empty());
    assert!(s.forgotten().unwrap().is_empty());
}

#[test]
fn read_only_open_of_v5_needs_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    v5_file(&path);
    let before = std::fs::read(&path).unwrap();
    let err = Store::open_read_only(&path).err().expect("refused");
    assert!(
        matches!(err, pelhaim_store::StoreError::NeedsUpgrade(5)),
        "{err}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!pelhaim_store::backup_path(&path, 5).exists());
}

fn conv(key: &str, last: i64, bytes: u64) -> ConvFile {
    ConvFile {
        key: SessionKey(key.into()),
        project: "ethica".into(),
        kind: ConvKind::Observed,
        tool: Some(Tool::Claude),
        bytes,
        first_at: t(0),
        last_at: t(last),
    }
}

#[test]
fn conversation_index_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    let a = conv("claude:A", 20, 100);
    let console = ConvFile {
        key: SessionKey("console:2026-12".into()),
        project: "_pelhaim".into(),
        kind: ConvKind::Console,
        tool: None,
        ..conv("x", 10, 5)
    };
    s.conversation_upsert(&a, "ethica/claude%3AA.jsonl", 3)
        .unwrap();
    s.conversation_upsert(&console, "_pelhaim/console%3A2026-12.jsonl", 1)
        .unwrap();
    assert_eq!(s.conversations().unwrap(), vec![console.clone(), a.clone()]);
    let grown = ConvFile {
        bytes: 250,
        last_at: t(30),
        ..a.clone()
    };
    s.conversation_upsert(&grown, "ethica/claude%3AA.jsonl", 7)
        .unwrap();
    let index = s.conversation_index().unwrap();
    assert_eq!(index.len(), 2);
    assert_eq!(index[1].conv, grown);
    assert_eq!(index[1].file, "ethica/claude%3AA.jsonl");
    assert_eq!(index[1].records, 7);
    assert_eq!(index[0].conv, console);
}

#[test]
fn conversation_remove_drops_row() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.conversation_upsert(&conv("claude:A", 1, 1), "p/a.jsonl", 1)
        .unwrap();
    s.conversation_upsert(&conv("claude:B", 2, 1), "p/b.jsonl", 1)
        .unwrap();
    s.conversation_remove(&SessionKey("claude:A".into()))
        .unwrap();
    let keys: Vec<String> = s
        .conversations()
        .unwrap()
        .into_iter()
        .map(|c| c.key.0)
        .collect();
    assert_eq!(keys, ["claude:B"]);
}

fn source(saved_to: u64, identity: Option<(u64, u64)>) -> SourceRow {
    SourceRow {
        source: "/fixture-home/.claude/projects/p/S1.jsonl".into(),
        path_hash: "0011223344556677".into(),
        identity,
        session_key: SessionKey::claude("S1"),
        saved_to,
        state: SourceState::Saving,
    }
}

#[test]
fn source_offset_only_moves_forward() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.source_save(&source(100, Some((1, 7)))).unwrap();
    s.source_save(&source(40, Some((1, 7)))).unwrap();
    assert_eq!(s.sources().unwrap(), vec![source(100, Some((1, 7)))]);
    s.source_save(&source(160, Some((1, 7)))).unwrap();
    assert_eq!(s.sources().unwrap()[0].saved_to, 160);
    s.source_expire("/fixture-home/.claude/projects/p/S1.jsonl")
        .unwrap();
    assert_eq!(s.sources().unwrap()[0].state, SourceState::Expired);
}

#[test]
fn source_new_inode_replaces_offset() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.source_save(&source(100, Some((1, 7)))).unwrap();
    s.source_save(&source(10, Some((1, 8)))).unwrap();
    assert_eq!(s.sources().unwrap(), vec![source(10, Some((1, 8)))]);
    s.source_save(&source(5, None)).unwrap();
    assert_eq!(s.sources().unwrap(), vec![source(5, None)]);
    s.source_save(&source(3, None)).unwrap();
    assert_eq!(
        s.sources().unwrap()[0].saved_to,
        5,
        "same (unknown) identity"
    );
}

#[test]
fn forgotten_key_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.forget_key(&SessionKey::claude("S1"), t(1)).unwrap();
    s.forget_key(&SessionKey::claude("S1"), t(2)).unwrap();
    drop(s);
    let s = open(&dir);
    assert_eq!(
        s.forgotten().unwrap().into_iter().collect::<Vec<_>>(),
        [SessionKey::claude("S1")]
    );
}

#[test]
fn save_review_conflict_sets_masked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    let mut s = Store::open(&path).unwrap();
    s.save_review(&review(3, "a", 1, "one"), t(1), 0).unwrap();
    assert_eq!(masked_of(&path, 3, "a"), 0);
    s.save_review(&review(3, "a", 2, "two"), t(2), 1).unwrap();
    assert_eq!(masked_of(&path, 3, "a"), 1);
    s.save_review(&review(3, "a", 3, "three"), t(3), 0).unwrap();
    assert_eq!(masked_of(&path, 3, "a"), 0);
    s.save_review(&review(3, "a", 1, "old"), t(4), 1).unwrap();
    assert_eq!(
        masked_of(&path, 3, "a"),
        0,
        "an older capture changes nothing"
    );
}

#[test]
fn reviews_masked_below_lists_only_old_rows() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.save_review(&review(3, "a", 1, "x"), t(1), 0).unwrap();
    s.save_review(&review(3, "b", 1, "x"), t(1), 1).unwrap();
    s.save_review(&review(4, "a", 1, "x"), t(1), 2).unwrap();
    assert_eq!(
        s.reviews_masked_below(2).unwrap(),
        vec![(PlanId(3), "a".to_string()), (PlanId(3), "b".to_string())]
    );
    let n = s.mask_reviews(2, |r| r.summary = "masked".into()).unwrap();
    assert_eq!(n, 2);
    assert!(s.reviews_masked_below(2).unwrap().is_empty());
    assert_eq!(s.review(PlanId(3), "a").unwrap().unwrap().summary, "masked");
    assert_eq!(
        s.review(PlanId(4), "a").unwrap().unwrap().summary,
        "Parser done"
    );
}

#[test]
fn rebuild_keeps_conversations_sources_and_forgotten() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.conversation_upsert(&conv("claude:A", 1, 1), "p/a.jsonl", 1)
        .unwrap();
    s.source_save(&source(10, Some((1, 2)))).unwrap();
    s.forget_key(&SessionKey::claude("S9"), t(1)).unwrap();
    s.save_review(&review(3, "a", 1, "x"), t(1), 1).unwrap();
    s.rebuild_projections().unwrap();
    assert_eq!(s.conversations().unwrap().len(), 1);
    assert_eq!(s.sources().unwrap().len(), 1);
    assert_eq!(s.forgotten().unwrap().len(), 1);
    assert!(s.reviews_masked_below(1).unwrap().is_empty());
}

#[test]
fn conversations_not_in_events_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    let mut s = Store::open(&path).unwrap();
    s.conversation_upsert(&conv("claude:A", 1, 1), "p/a.jsonl", 1)
        .unwrap();
    s.source_save(&source(10, Some((1, 2)))).unwrap();
    s.forget_key(&SessionKey::claude("S9"), t(1)).unwrap();
    let events: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT count(*) FROM events", [], |r| r.get(0))
        .unwrap();
    assert_eq!(events, 0);
}

// M3c Task 7: masking saved reviews and the schema 5 backup.

/// Made up; matches the AWS key shape only.
const FAKE_AWS: &str = "AKIAFAKEFAKEFAKEFAKE";

fn secret_review(plan: u32, step: &str) -> StationReview {
    StationReview {
        notes: Some(format!("the deploy key is {FAKE_AWS}")),
        ..review(plan, step, 1, "abc")
    }
}

fn mask(r: &mut StationReview) {
    pelhaim_core::redact::redact_review(r);
}

fn bytes_contain(path: &Path, needle: &str) -> bool {
    std::fs::read(path)
        .map(|b| b.windows(needle.len()).any(|w| w == needle.as_bytes()))
        .unwrap_or(false)
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    p.into()
}

#[test]
fn masked_review_secret_absent_from_db_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    let mut s = Store::open(&path).unwrap();
    s.save_review(&secret_review(4, "a"), t(1), 0).unwrap();
    s.truncate_wal(Duration::from_millis(10), Duration::from_secs(1))
        .unwrap();
    assert!(
        bytes_contain(&path, FAKE_AWS),
        "the sentinel is on disk first"
    );

    assert_eq!(s.mask_reviews(1, mask).unwrap(), 1);
    assert!(
        s.truncate_wal(Duration::from_millis(10), Duration::from_secs(1))
            .unwrap()
    );
    assert!(!bytes_contain(&path, FAKE_AWS), "pelhaim.db still holds it");
    assert!(
        !bytes_contain(&sidecar(&path, "-wal"), FAKE_AWS),
        "the WAL still holds it"
    );
    let notes = s.review(PlanId(4), "a").unwrap().unwrap().notes.unwrap();
    assert!(notes.contains("[redacted:aws]"), "{notes}");
    assert!(s.reviews_masked_below(1).unwrap().is_empty());
}

#[test]
fn rules_version_bump_masks_again() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = open(&dir);
    s.save_review(&secret_review(4, "a"), t(1), 0).unwrap();
    let calls = std::cell::Cell::new(0);
    let count = |r: &mut StationReview| {
        calls.set(calls.get() + 1);
        mask(r);
    };
    assert_eq!(s.mask_reviews(1, count).unwrap(), 1);
    assert_eq!(s.mask_reviews(1, count).unwrap(), 0, "once per version");
    assert_eq!(
        s.mask_reviews(2, count).unwrap(),
        1,
        "a new rules version runs again"
    );
    assert_eq!(calls.get(), 2);
}

#[test]
fn wal_checkpoint_busy_retried() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    let mut s = Store::open(&path).unwrap();
    s.save_review(&secret_review(4, "a"), t(1), 0).unwrap();
    // A reader in a transaction pins the WAL, so the truncating checkpoint is busy.
    let reader = Connection::open(&path).unwrap();
    reader.busy_timeout(Duration::from_millis(1)).unwrap();
    reader.execute_batch("BEGIN").unwrap();
    let n: i64 = reader
        .query_row("SELECT count(*) FROM station_reviews", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
    s.save_review(&review(4, "b", 1, "def"), t(2), 0).unwrap();
    assert!(
        !s.truncate_wal(Duration::from_millis(20), Duration::from_millis(200))
            .unwrap(),
        "busy while the reader holds the WAL"
    );
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        reader.execute_batch("COMMIT").unwrap();
        drop(reader);
    });
    assert!(
        s.truncate_wal(Duration::from_millis(50), Duration::from_secs(10))
            .unwrap(),
        "truncated once the reader let go"
    );
    release.join().unwrap();
    assert_eq!(
        std::fs::metadata(sidecar(&path, "-wal")).unwrap().len(),
        0,
        "the WAL is empty"
    );
}

#[test]
fn schema5_backup_masked_after_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pelhaim.db");
    v5_file(&path);
    {
        let conn = Connection::open(&path).unwrap();
        let r = secret_review(4, "b");
        conn.execute(
            "INSERT INTO station_reviews(plan_id, step, capture_seq, head, brief_json, body_json, at) VALUES (4, 'b', 1, 'abc', ?1, ?2, '2026-12-23T10:00:00Z')",
            rusqlite::params![
                serde_json::to_string(&r.brief()).unwrap(),
                serde_json::to_string(&r).unwrap()
            ],
        )
        .unwrap();
    }
    drop(Store::open(&path).unwrap());
    let baks = pelhaim_store::schema5_backups(&path);
    assert_eq!(baks, [dir.path().join("pelhaim.db.schema5.bak")]);
    let bak = &baks[0];
    assert!(bytes_contain(bak, FAKE_AWS));

    let n = pelhaim_store::mask_backup(bak, pelhaim_core::redact::redact_review).unwrap();
    assert_eq!(n, 1, "only the row with a hit is rewritten");
    assert!(!bytes_contain(bak, FAKE_AWS), "the backup still holds it");
    assert_eq!(user_version(bak), 5, "still a schema 5 backup");
    for s in ["-wal", "-shm", "-journal"] {
        assert!(!sidecar(bak, s).exists(), "{s} left beside the backup");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(bak).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let body: String = Connection::open(bak)
        .unwrap()
        .query_row(
            "SELECT body_json FROM station_reviews WHERE step = 'b'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(body.contains("[redacted:aws]"));
    let again = pelhaim_store::mask_backup(bak, pelhaim_core::redact::redact_review).unwrap();
    assert_eq!(again, 0, "a second run changes nothing");
}
