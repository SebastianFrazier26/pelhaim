use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::engine::{
    Effect, Engine, EngineConfig, Input, LaunchEngineCfg, ProjectCfg, ProjectLaunch, RestoredState,
};
use crate::event::{Event, QOption, Question, Tool, Ts};
use crate::ids::{SessionKey, StationId};
use crate::milestone::parse_milestones;
use crate::orch::{CheckResult, Job, OrchEvent, Signal};
use crate::plan::{Check, PlanStep};
use crate::snapshot::Snapshot;
use crate::tag::parse_tag;

pub fn ts(s: &str) -> Ts {
    chrono::DateTime::parse_from_rfc3339(s)
        .unwrap_or_else(|e| panic!("bad RFC 3339 timestamp {s:?}: {e}"))
        .to_utc()
}

pub fn secs(n: i64) -> chrono::TimeDelta {
    chrono::TimeDelta::seconds(n)
}

pub fn cfg(slugs: &[&str]) -> EngineConfig {
    EngineConfig {
        projects: slugs
            .iter()
            .enumerate()
            .map(|(i, s)| ProjectCfg {
                slug: s.to_string(),
                name: s.to_uppercase(),
                order: i as i32,
                path: None,
                color: None,
            })
            .collect(),
        ..EngineConfig::default()
    }
}

/// Launch on, every project configured at `/repos/<slug>` on `main`, checked by `cargo test`.
pub fn launch_cfg(slugs: &[&str]) -> EngineConfig {
    let mut c = cfg(slugs);
    for p in &mut c.projects {
        p.path = Some(PathBuf::from(format!("/repos/{}", p.slug)));
    }
    c.launch = Some(LaunchEngineCfg {
        max_concurrent: 4,
        max_check_attempts: 3,
        branch_prefix: "pelhaim/".into(),
        remove_worktrees: false,
        projects: slugs
            .iter()
            .map(|s| {
                (
                    s.to_string(),
                    ProjectLaunch {
                        base_branch: "main".into(),
                        default_check: Some(vec!["cargo".into(), "test".into()]),
                        park_when_blocked: false,
                        policy_loosened: Vec::new(),
                    },
                )
            })
            .collect(),
    });
    c
}

/// A plain Claude step with no flags; `estimate_hours` as given.
pub fn step(id: &str, title: &str, deps: &[&str], hours: f64) -> PlanStep {
    PlanStep {
        id: id.into(),
        title: title.into(),
        detail: format!("Do {title}."),
        depends_on: deps.iter().map(|d| d.to_string()).collect(),
        tool: Tool::Claude,
        model: None,
        estimate_hours: Some(hours),
        design: false,
        security: false,
        signoff: Vec::new(),
        acceptance: Vec::new(),
        keyword_override: false,
        skip: false,
    }
}

/// a → (b, c) → d: a 1h, b 2h, c 1h with `security = true`, d 30m with a Manual check.
pub fn plan4() -> Vec<PlanStep> {
    let mut c = step("c", "Harden the input checks", &["a"], 1.0);
    c.security = true;
    let mut d = step("d", "Wire the pieces together", &["b", "c"], 0.5);
    d.acceptance = vec![Check::Manual {
        text: "Try it by hand".into(),
    }];
    vec![
        step("a", "Lay the groundwork", &[], 1.0),
        step("b", "Build the parser", &["a"], 2.0),
        c,
        d,
    ]
}

pub fn engine(slugs: &[&str]) -> Engine {
    Engine::new(cfg(slugs), RestoredState::default())
}

/// `auto_projects` off: tags only, as before 2026-11-24, so mis-tags exist.
pub fn engine_tags_only(slugs: &[&str]) -> Engine {
    let cfg = EngineConfig {
        auto_projects: false,
        ..cfg(slugs)
    };
    Engine::new(cfg, RestoredState::default())
}

/// A Claude main session with session id `key`.
pub fn discover(key: &str, at: &str) -> Input {
    Input::Event(Event::SessionDiscovered {
        key: SessionKey::claude(key),
        tool: Tool::Claude,
        parent: None,
        path: PathBuf::from(format!("/fixtures/claude/{key}.jsonl")),
        cwd: None,
        repo: None,
        version: None,
        started: ts(at),
    })
}

pub fn ev(e: Event) -> Input {
    Input::Event(e)
}

pub fn discover_in(e: &mut Engine, key: &SessionKey, parent: Option<&SessionKey>, at: Ts) {
    let tool = if key.0.starts_with("codex:") {
        Tool::Codex
    } else {
        Tool::Claude
    };
    e.apply(ev(Event::SessionDiscovered {
        key: key.clone(),
        tool,
        parent: parent.cloned(),
        path: PathBuf::from(format!("/fixtures/{}.jsonl", key.0)),
        cwd: None,
        repo: None,
        version: None,
        started: at,
    }));
}

/// The session's first user message; its first line may carry the tag.
pub fn tag(e: &mut Engine, key: &SessionKey, text: &str) -> Vec<Effect> {
    e.apply(ev(Event::SessionTag {
        key: key.clone(),
        tag: parse_tag(text),
    }))
}

pub fn prompt(e: &mut Engine, key: &SessionKey, title: &str, at: Ts) -> Vec<Effect> {
    e.apply(ev(Event::PromptStarted {
        key: key.clone(),
        title: title.into(),
        at,
    }))
}

/// Every `pelhaim-milestone:` line in `text`, as an adapter would send them.
pub fn milestone(e: &mut Engine, key: &SessionKey, text: &str, at: Ts) -> Vec<Effect> {
    parse_milestones(text)
        .into_iter()
        .flat_map(|m| {
            e.apply(ev(Event::Milestone {
                key: key.clone(),
                name: m.name,
                estimate_secs: m.estimate_secs,
                at,
            }))
        })
        .collect()
}

pub fn tool_open(e: &mut Engine, key: &SessionKey, call: &str, name: &str, at: Ts) -> Vec<Effect> {
    e.apply(ev(Event::ToolOpened {
        key: key.clone(),
        call_id: call.into(),
        name: name.into(),
        at,
    }))
}

pub fn tool_close(e: &mut Engine, key: &SessionKey, call: &str, at: Ts) -> Vec<Effect> {
    e.apply(ev(Event::ToolClosed {
        key: key.clone(),
        call_id: call.into(),
        launched_only: false,
        at,
    }))
}

pub fn background_launched(e: &mut Engine, key: &SessionKey, call: &str, at: Ts) -> Vec<Effect> {
    e.apply(ev(Event::ToolClosed {
        key: key.clone(),
        call_id: call.into(),
        launched_only: true,
        at,
    }))
}

pub fn activity(e: &mut Engine, key: &SessionKey, at: Ts) -> Vec<Effect> {
    e.apply(ev(Event::Activity {
        key: key.clone(),
        at,
    }))
}

pub fn turn_end(e: &mut Engine, key: &SessionKey, final_text: Option<&str>, at: Ts) -> Vec<Effect> {
    e.apply(ev(Event::TurnEnded {
        key: key.clone(),
        final_text: final_text.map(str::to_string),
        at,
    }))
}

pub fn tick(e: &mut Engine, at: Ts) -> Vec<Effect> {
    e.apply(Input::Tick(at))
}

pub fn question(header: &str, text: &str, labels: &[&str]) -> Question {
    Question {
        header: header.into(),
        question: text.into(),
        multi_select: false,
        options: labels
            .iter()
            .map(|l| QOption {
                label: l.to_string(),
                description: format!("{l} description"),
            })
            .collect(),
    }
}

pub fn ask(
    e: &mut Engine,
    key: &SessionKey,
    call: &str,
    questions: Vec<Question>,
    at: Ts,
) -> Vec<Effect> {
    e.apply(ev(Event::QuestionAsked {
        key: key.clone(),
        call_id: call.into(),
        questions,
        at,
    }))
}

pub fn answered(e: &mut Engine, key: &SessionKey, call: &str, answer: &str, at: Ts) -> Vec<Effect> {
    e.apply(ev(Event::QuestionAnswered {
        key: key.clone(),
        call_id: call.into(),
        answer: answer.into(),
        at,
    }))
}

/// The parent's `Agent` tool_use: opens the call and records the spawn.
pub fn spawn(e: &mut Engine, parent: &SessionKey, call: &str, desc: &str, tag_text: &str, at: Ts) {
    tool_open(e, parent, call, "Agent", at);
    e.apply(ev(Event::SpawnRequested {
        parent: parent.clone(),
        tool_use_id: call.into(),
        description: desc.into(),
        tag: parse_tag(tag_text),
        at,
    }));
}

pub fn link(e: &mut Engine, child: &SessionKey, parent: &SessionKey, call: &str) {
    e.apply(ev(Event::SubagentLinked {
        child: child.clone(),
        parent: parent.clone(),
        tool_use_id: Some(call.into()),
        description: None,
    }));
}

/// Drives an Active planned station through the real §7.9 flow at `at`: its agent
/// declares it complete and every check it runs passes. It ends Done, or
/// AwaitingSignoff for a flagged step.
pub fn finish_station(e: &mut Engine, station: StationId, at: Ts) -> Vec<Effect> {
    finish_station_with(e, station, at, "Done.")
}

/// `finish_station` with the agent's own completion summary.
pub fn finish_station_with(
    e: &mut Engine,
    station: StationId,
    at: Ts,
    summary: &str,
) -> Vec<Effect> {
    let mut fx = tick(e, at);
    let s = e.snapshot();
    let step = s.stations[&station]
        .plan
        .clone()
        .expect("a planned station")
        .1;
    let train = s
        .trains
        .values()
        .find(|t| {
            t.worktree
                .as_ref()
                .is_some_and(|w| w.branch.ends_with(&format!("/{step}-{}", t.number)))
        })
        .expect("the station's agent")
        .id;
    let done = e.apply(Input::Orch(OrchEvent::Signal {
        train,
        signal: Signal::StepComplete {
            station: step,
            summary: summary.into(),
            notes: None,
        },
    }));
    let run = done.iter().find_map(|f| match f {
        Effect::Job(Job::RunChecks {
            checks, attempt, ..
        }) => Some((checks.clone(), *attempt)),
        _ => None,
    });
    fx.extend(done);
    if let Some((checks, attempt)) = run {
        let results = checks
            .into_iter()
            .map(|argv| CheckResult {
                argv,
                passed: true,
                exit: Some(0),
                timed_out: false,
                output_tail: String::new(),
            })
            .collect();
        fx.extend(e.apply(Input::Orch(OrchEvent::ChecksFinished {
            station,
            attempt,
            results,
            diffstat: String::new(),
        })));
    }
    fx
}

/// The scripted board Tasks 14–16 draw and test against (see the Task 4 brief).
pub fn sample_board() -> Snapshot {
    let t = |hm: &str| ts(&format!("2026-11-23T{hm}Z"));
    let mut e = Engine::new(
        cfg(&["safeascent", "ethica", "cabn", "loosy-goose", "stringcan"]),
        RestoredState::default(),
    );
    e.apply(ev(Event::KeepAwakeEnv {
        mechanism: Some("caffeinate".into()),
        on_battery: Some(false),
    }));

    let d1 = SessionKey::claude("D1");
    discover_in(&mut e, &d1, None, t("13:30:00"));
    tag(&mut e, &d1, "pelhaim-project: dispatch\nRun the M1 board");
    prompt(&mut e, &d1, "Run the M1 board", t("13:30:05"));
    let (a1, a2) = (
        SessionKey::claude_sub("D1", "a1"),
        SessionKey::claude_sub("D1", "a2"),
    );
    spawn(
        &mut e,
        &d1,
        "toolu_e",
        "Ethica scenarios",
        "pelhaim-project: ethica",
        t("13:31:00"),
    );
    discover_in(&mut e, &a1, Some(&d1), t("13:31:02"));
    link(&mut e, &a1, &d1, "toolu_e");
    milestone(
        &mut e,
        &a1,
        "pelhaim-milestone: scenarios ~15m",
        t("13:31:10"),
    );
    milestone(
        &mut e,
        &a1,
        "pelhaim-milestone: corpus pass ~20m",
        t("13:50:00"),
    );
    tool_open(&mut e, &a1, "toolu_a1r", "Read", t("13:50:30"));
    tool_close(&mut e, &a1, "toolu_a1r", t("13:50:40"));
    spawn(
        &mut e,
        &d1,
        "toolu_c",
        "cabn tile set",
        "pelhaim-project: cabn",
        t("13:32:00"),
    );
    discover_in(&mut e, &a2, Some(&d1), t("13:32:02"));
    link(&mut e, &a2, &d1, "toolu_c");
    turn_end(&mut e, &a2, None, t("13:40:00"));
    tool_close(&mut e, &d1, "toolu_c", t("13:40:01"));

    let e1 = SessionKey::claude("E1");
    discover_in(&mut e, &e1, None, t("13:50:00"));
    tag(&mut e, &e1, "pelhaim-project: ethica\nReview the corpus");
    prompt(&mut e, &e1, "Review the corpus", t("13:50:05"));
    tool_open(&mut e, &e1, "toolu_r", "Read", t("13:51:00"));
    tool_close(&mut e, &e1, "toolu_r", t("13:51:01"));
    activity(&mut e, &e1, t("13:55:00"));

    let l1 = SessionKey::codex("L1");
    discover_in(&mut e, &l1, None, t("14:00:00"));
    tag(
        &mut e,
        &l1,
        "pelhaim-project: loosy-goose\nRun the slot experiment",
    );
    e.apply(ev(Event::WorkStarted {
        key: l1.clone(),
        at: t("14:00:05"),
    }));
    for (i, name) in [
        "baseline", "slots", "rerun", "ablate", "plots", "write-up", "review",
    ]
    .iter()
    .enumerate()
    {
        let at = t("14:00:10") + secs(30 * i as i64);
        milestone(&mut e, &l1, &format!("pelhaim-milestone: {name}"), at);
    }
    e.apply(ev(Event::Failed {
        key: l1.clone(),
        reason: "aborted".into(),
        at: t("14:05:00"),
    }));

    let u1 = SessionKey::claude("U1a2b3c4d5");
    discover_in(&mut e, &u1, None, t("14:10:00"));
    tag(&mut e, &u1, "Tidy the notes");
    prompt(&mut e, &u1, "Tidy the notes", t("14:10:05"));
    turn_end(&mut e, &u1, None, t("14:11:00"));

    let s1 = SessionKey::claude("S1");
    discover_in(&mut e, &s1, None, t("14:23:00"));
    tag(
        &mut e,
        &s1,
        "pelhaim-project: safeascent\nStage C1 rehearsal",
    );
    prompt(&mut e, &s1, "Stage C1 rehearsal", t("14:23:10"));
    milestone(&mut e, &s1, "pelhaim-milestone: plan ~5m", t("14:23:15"));
    tool_open(&mut e, &s1, "toolu_p", "Read", t("14:23:20"));
    tool_close(&mut e, &s1, "toolu_p", t("14:23:25"));
    milestone(
        &mut e,
        &s1,
        "pelhaim-milestone: rehearse ~1h",
        t("14:23:40"),
    );
    let b1 = SessionKey::claude_sub("S1", "b1");
    spawn(
        &mut e,
        &s1,
        "toolu_b",
        "Risk model check",
        "pelhaim-project: safeascent",
        t("14:23:45"),
    );
    discover_in(&mut e, &b1, Some(&s1), t("14:23:47"));
    link(&mut e, &b1, &s1, "toolu_b");
    tool_open(&mut e, &b1, "toolu_b1", "Grep", t("14:29:00"));
    tool_close(&mut e, &b1, "toolu_b1", t("14:29:30"));
    tool_open(&mut e, &s1, "toolu_q", "AskUserQuestion", t("14:24:00"));
    ask(
        &mut e,
        &s1,
        "toolu_q",
        vec![question(
            "Stage C1",
            "Proceed to C1?",
            &["Proceed to C1 rehearsal", "Hold at B"],
        )],
        t("14:24:00"),
    );

    activity(&mut e, &a1, t("14:28:00"));
    e.apply(ev(Event::OpenDecisionCounts {
        counts: BTreeMap::from([("safeascent".to_string(), 2)]),
    }));
    tick(&mut e, t("14:30:00"));
    e.snapshot()
}

/// M3b: a planned stop's review with a changed file, a new file, a binary file, two commits
/// and two checks; times are 2026-11-23.
pub fn sample_review(
    plan: crate::ids::PlanId,
    step: &str,
    seq: u64,
) -> crate::review::StationReview {
    use crate::review::{DiffLine, Hunk, LineKind, ReviewCommit, ReviewFile, ReviewKey};
    let line = |kind, text: &str| DiffLine {
        kind,
        text: text.into(),
    };
    let t = |hm: &str| ts(&format!("2026-11-23T{hm}Z"));
    crate::review::StationReview {
        key: ReviewKey::Planned {
            plan,
            step: step.into(),
        },
        head: "4f2a9c1e0b7d3a5f6e8c9d0a1b2c3d4e5f6a7b8c".into(),
        base: "main".into(),
        summary: "Parser handles quoted fields and CRLF line ends; tests cover both.".into(),
        notes: Some("The error path for an unterminated quote returns the line number.".into()),
        started: t("10:00:00"),
        closed: Some(t("11:42:00")),
        estimate_secs: Some(7200),
        files: vec![
            ReviewFile {
                path: "src/parse.rs".into(),
                old_path: None,
                added: 6,
                removed: 2,
                binary: false,
                hunks: vec![Hunk {
                    header: "@@ -10,6 +10,13 @@ pub fn parse(input: &str) -> Result<Vec<Row>>"
                        .into(),
                    old_start: 10,
                    new_start: 10,
                    lines: vec![
                        line(LineKind::Ctx, "    let mut rows = Vec::new();"),
                        line(LineKind::Del, "    for l in input.split('\\n') {"),
                        line(LineKind::Del, "        rows.push(row(l)?);"),
                        line(LineKind::Add, "    for l in input.lines() {"),
                        line(
                            LineKind::Add,
                            "        let l = l.strip_suffix('\\r').unwrap_or(l);",
                        ),
                        line(LineKind::Add, "        if l.is_empty() {"),
                        line(LineKind::Add, "            continue;"),
                        line(LineKind::Add, "        }"),
                        line(
                            LineKind::Add,
                            "        rows.push(row(l).map_err(|e| e.at(n))?);",
                        ),
                        line(LineKind::Ctx, "    }"),
                        line(LineKind::Ctx, "    Ok(rows)"),
                    ],
                }],
            },
            ReviewFile {
                path: "tests/parse.rs".into(),
                old_path: None,
                added: 3,
                removed: 1,
                binary: false,
                hunks: vec![Hunk {
                    header: "@@ -1,2 +1,4 @@".into(),
                    old_start: 1,
                    new_start: 1,
                    lines: vec![
                        line(LineKind::Del, "#[test] fn empty() {}"),
                        line(
                            LineKind::Add,
                            "#[test] fn crlf() { assert_eq!(parse(\"a\\r\\n\"), ok(\"a\")); }",
                        ),
                        line(
                            LineKind::Add,
                            "#[test] fn quoted() { assert!(parse(\"\\\"a,b\\\"\").is_ok()); }",
                        ),
                        line(
                            LineKind::Add,
                            "#[test] fn unterminated() { assert!(parse(\"\\\"a\").is_err()); }",
                        ),
                        line(LineKind::Meta, "\\ No newline at end of file"),
                    ],
                }],
            },
            ReviewFile {
                path: "assets/logo.png".into(),
                old_path: None,
                added: 0,
                removed: 0,
                binary: true,
                hunks: Vec::new(),
            },
        ],
        commits: vec![
            ReviewCommit {
                sha: "4f2a9c1e0b7d3a5f6e8c9d0a1b2c3d4e5f6a7b8c".into(),
                short: "4f2a9c1".into(),
                author: "Pelhaim Test".into(),
                committed: t("11:40:00"),
                subject: "parse: skip CRLF and blank lines".into(),
            },
            ReviewCommit {
                sha: "9b8a7c6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0b".into(),
                short: "9b8a7c6".into(),
                author: "Pelhaim Test".into(),
                committed: t("10:55:00"),
                subject: "parse: quoted fields".into(),
            },
        ],
        checks: vec![
            CheckResult {
                argv: vec!["cargo".into(), "test".into()],
                passed: true,
                exit: Some(0),
                timed_out: false,
                output_tail: "test result: ok. 14 passed; 0 failed".into(),
            },
            CheckResult {
                argv: vec!["cargo".into(), "clippy".into()],
                passed: false,
                exit: Some(101),
                timed_out: false,
                output_tail: "error: unused variable `n`\n  --> src/parse.rs:16:9".into(),
            },
        ],
        truncated: false,
        approximate: false,
        uncommitted: Some(0),
        capture_seq: seq,
        max_diff: Some(2 << 20),
    }
}

/// M3b: `proj` with plan4 approved, `a` Done at 10:00 and `c` (security) awaiting sign-off
/// since 10:30; `b` is Active. Returns the engine and the ids of `a`, `c` and the sign-off.
pub fn review_board() -> (Engine, StationId, StationId, crate::ids::AlertId) {
    use crate::engine::Answer;
    use crate::model::{AlertKind, Origin};
    let at = |hms: &str| ts(&format!("2026-11-23T{hms}Z"));
    let mut e = Engine::new(launch_cfg(&["proj"]), RestoredState::default());
    tick(&mut e, at("09:00:00"));
    let fx = e.apply(Input::Command(crate::engine::Command::PlanGoal {
        project: "proj".into(),
        goal: "Ship the parser".into(),
        at: at("09:00:00"),
    }));
    let req = fx
        .iter()
        .find_map(|f| match f {
            Effect::Job(Job::Plan(r)) => Some(r.id),
            _ => None,
        })
        .expect("a planner job");
    e.apply(Input::Orch(OrchEvent::PlanDrafted {
        req,
        steps: plan4(),
    }));
    let alert = |e: &Engine, plan_review: bool| {
        e.snapshot()
            .alerts
            .iter()
            .find(|a| {
                a.is_open()
                    && (plan_review == matches!(a.kind, AlertKind::PlanReview { .. }))
                    && (plan_review || matches!(a.kind, AlertKind::Signoff { .. }))
            })
            .expect("the alert")
            .id
            .clone()
    };
    let review = alert(&e, true);
    e.answer(
        Answer {
            alert_id: review,
            choice: crate::Choice::Options(vec![0]),
            origin: Origin::Local,
        },
        at("09:05:00"),
    );
    let station = |e: &Engine, step: &str| {
        e.snapshot()
            .stations
            .values()
            .find(|s| s.plan.as_ref().is_some_and(|(_, id)| id == step))
            .expect("the step's station")
            .id
    };
    let ready = |e: &mut Engine, step: &str| {
        let station = station(e, step);
        e.apply(Input::Orch(OrchEvent::WorktreeReady {
            station,
            path: PathBuf::from(format!("/wt/proj/{step}")),
            refs: crate::orch::RefSnapshot::default(),
        }));
    };
    ready(&mut e, "a");
    let a = station(&e, "a");
    finish_station_with(&mut e, a, at("10:00:00"), "Laid the groundwork.");
    ready(&mut e, "b");
    ready(&mut e, "c");
    let c = station(&e, "c");
    finish_station_with(&mut e, c, at("10:30:00"), "Hardened the input checks.");
    let signoff = alert(&e, false);
    (e, a, c, signoff)
}
