use std::collections::BTreeMap;
use std::path::PathBuf;

use pelhaim_core::testkit::*;
use pelhaim_core::{
    Alert, AlertId, AlertKind, AlertState, Answer, AnswerOutcome, Check, CheckResult, Choice,
    Command, Decision, Effect, Engine, EngineConfig, Input, Job, OrchEvent, Origin, OwnerEvent,
    PlanId, PlanStep, PrSpec, RefSnapshot, RestoredState, RetryableJob, SessionKey, Signal,
    SignoffFlag, Snapshot, StationId, StationStatus, StationTiming, TrainId, TrainState, Ts, Who,
    WorktreeReq,
};

fn t(hms: &str) -> Ts {
    ts(&format!("2026-12-17T{hms}Z"))
}

fn eng_with(f: impl FnOnce(&mut EngineConfig)) -> Engine {
    let mut c = launch_cfg(&["proj"]);
    f(&mut c);
    Engine::new(c, RestoredState::default())
}

fn eng() -> Engine {
    eng_with(|_| {})
}

/// Review captures are left out: `engine_review.rs` covers them.
fn jobs(fx: &[Effect]) -> Vec<Job> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Job(Job::CaptureReview { .. }) => None,
            Effect::Job(j) => Some(j.clone()),
            _ => None,
        })
        .collect()
}

/// Replies to every capture job in `fx`, so the worktree-removal gate opens.
fn reply_captures(e: &mut Engine, fx: &[Effect]) -> Vec<Effect> {
    let mut out = Vec::new();
    for f in fx {
        if let Effect::Job(Job::CaptureReview {
            station,
            attempt,
            capture_seq,
            ..
        }) = f
        {
            out.extend(orch(
                e,
                OrchEvent::ReviewCaptureFailed {
                    station: *station,
                    attempt: *attempt,
                    capture_seq: *capture_seq,
                    error: "test".into(),
                },
            ));
        }
    }
    out
}

fn orch(e: &mut Engine, o: OrchEvent) -> Vec<Effect> {
    e.apply(Input::Orch(o))
}

fn station_of(s: &Snapshot, step: &str) -> StationId {
    s.stations
        .values()
        .find(|st| st.plan.as_ref().is_some_and(|(_, id)| id == step))
        .unwrap_or_else(|| panic!("no planned station {step}"))
        .id
}

fn sid(e: &Engine, step: &str) -> StationId {
    station_of(&e.snapshot(), step)
}

fn status(e: &Engine, step: &str) -> StationStatus {
    let s = e.snapshot();
    s.stations[&station_of(&s, step)].status
}

fn agent(e: &Engine, step: &str) -> TrainId {
    let s = e.snapshot();
    let leaf = format!("/{step}-");
    s.trains
        .values()
        .find(|t| {
            t.worktree
                .as_ref()
                .is_some_and(|w| w.branch.contains(&leaf))
        })
        .or_else(|| s.trains.values().find(|t| t.session.0.contains(&leaf)))
        .unwrap_or_else(|| panic!("no agent for {step}"))
        .id
}

fn branch(e: &Engine, step: &str) -> String {
    let s = e.snapshot();
    s.trains[&agent(e, step)]
        .worktree
        .as_ref()
        .expect("a worktree")
        .branch
        .clone()
}

fn refs() -> RefSnapshot {
    RefSnapshot {
        refs: BTreeMap::from([("refs/heads/main".to_string(), "abc123".to_string())]),
        root_status: "clean".into(),
    }
}

fn ready(e: &mut Engine, step: &str) -> Vec<Effect> {
    let station = sid(e, step);
    orch(
        e,
        OrchEvent::WorktreeReady {
            station,
            path: PathBuf::from(format!("/wt/proj/{step}")),
            refs: refs(),
        },
    )
}

fn answer_from(
    e: &mut Engine,
    alert: &AlertId,
    choice: Choice,
    origin: Origin,
) -> (AnswerOutcome, Vec<Effect>) {
    let now = e.snapshot().now;
    e.answer(
        Answer {
            alert_id: alert.clone(),
            choice,
            origin,
        },
        now,
    )
}

fn answer(e: &mut Engine, alert: &AlertId, choice: Choice) -> (AnswerOutcome, Vec<Effect>) {
    answer_from(e, alert, choice, Origin::Local)
}

fn phone() -> Origin {
    Origin::Remote {
        device_id: "phone".into(),
    }
}

/// Drafts and approves `steps` at 09:00: the plan and every effect so far.
fn approve(e: &mut Engine, steps: Vec<PlanStep>) -> (PlanId, Vec<Effect>) {
    let mut all = tick(e, t("09:00:00"));
    let fx = e.apply(Input::Command(Command::PlanGoal {
        project: "proj".into(),
        goal: "Ship the parser".into(),
        at: t("09:00:00"),
    }));
    let req = jobs(&fx)
        .into_iter()
        .find_map(|j| match j {
            Job::Plan(r) => Some(r.id),
            _ => None,
        })
        .unwrap();
    all.extend(fx);
    all.extend(orch(e, OrchEvent::PlanDrafted { req, steps }));
    let s = e.snapshot();
    let (alert, plan) = s
        .alerts
        .iter()
        .find_map(|a| match a.kind {
            AlertKind::PlanReview { plan, .. } => Some((a.id.clone(), plan)),
            _ => None,
        })
        .unwrap();
    let (out, fx) = answer(e, &alert, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    all.extend(fx);
    (plan, all)
}

fn signal(e: &mut Engine, train: TrainId, signal: Signal) -> Vec<Effect> {
    orch(e, OrchEvent::Signal { train, signal })
}

fn complete(e: &mut Engine, step: &str) -> Vec<Effect> {
    let train = agent(e, step);
    signal(
        e,
        train,
        Signal::StepComplete {
            station: step.into(),
            summary: format!("{step} is done"),
            notes: None,
        },
    )
}

fn run_checks(fx: &[Effect]) -> (Vec<Vec<String>>, u32, String, PathBuf) {
    jobs(fx)
        .into_iter()
        .find_map(|j| match j {
            Job::RunChecks {
                checks,
                attempt,
                base,
                worktree,
                ..
            } => Some((checks, attempt, base, worktree)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no RunChecks in {fx:?}"))
}

fn pass(argv: &[&str]) -> CheckResult {
    CheckResult {
        argv: argv.iter().map(|a| a.to_string()).collect(),
        passed: true,
        exit: Some(0),
        timed_out: false,
        output_tail: String::new(),
    }
}

fn fail(argv: &[&str], tail: &str) -> CheckResult {
    CheckResult {
        argv: argv.iter().map(|a| a.to_string()).collect(),
        passed: false,
        exit: Some(101),
        timed_out: false,
        output_tail: tail.into(),
    }
}

fn finished(e: &mut Engine, step: &str, attempt: u32, results: Vec<CheckResult>) -> Vec<Effect> {
    let station = sid(e, step);
    orch(
        e,
        OrchEvent::ChecksFinished {
            station,
            attempt,
            results,
            diffstat: "2 files changed, 10 insertions(+)".into(),
        },
    )
}

fn finish(e: &mut Engine, step: &str, at: Ts) -> Vec<Effect> {
    let station = sid(e, step);
    finish_station(e, station, at)
}

fn sends(fx: &[Effect]) -> Vec<(TrainId, String)> {
    jobs(fx)
        .into_iter()
        .filter_map(|j| match j {
            Job::Send { train, text, .. } => Some((train, text)),
            _ => None,
        })
        .collect()
}

fn timings(fx: &[Effect]) -> Vec<StationTiming> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Persist(OwnerEvent::StationTimed(t), _) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

fn decisions(fx: &[Effect]) -> Vec<Decision> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Persist(OwnerEvent::DecisionLogged(d), _) => Some(d.clone()),
            _ => None,
        })
        .collect()
}

fn open_alert(s: &Snapshot, pick: impl Fn(&AlertKind) -> bool) -> Alert {
    s.alerts
        .iter()
        .filter(|a| a.is_open())
        .find(|a| pick(&a.kind))
        .cloned()
        .unwrap_or_else(|| panic!("no such open alert in {:?}", s.alerts))
}

fn signoff(e: &Engine) -> Alert {
    open_alert(&e.snapshot(), |k| matches!(k, AlertKind::Signoff { .. }))
}

fn fills(fx: &[Effect]) -> Vec<(String, Vec<PrSpec>)> {
    jobs(fx)
        .into_iter()
        .filter_map(|j| match j {
            Job::FillPrs { alert_key, prs, .. } => Some((alert_key, prs)),
            _ => None,
        })
        .collect()
}

fn pushes(fx: &[Effect]) -> Vec<Job> {
    jobs(fx)
        .into_iter()
        .filter(|j| matches!(j, Job::PushAndOpenPrs { .. }))
        .collect()
}

/// What the orchestrator would report for a FillPrs: the same PRs with commits and a diffstat.
fn filled(prs: &[PrSpec]) -> Vec<PrSpec> {
    prs.iter()
        .map(|p| PrSpec {
            commits: vec![format!("abc1234 Work on {}", p.branch)],
            diffstat: "1 file changed, 3 insertions(+)".into(),
            head: "1111111111111111111111111111111111111111".into(),
            ..p.clone()
        })
        .collect()
}

fn flagged(id: &str, title: &str, deps: &[&str], flag: SignoffFlag) -> PlanStep {
    let mut s = step(id, title, deps, 1.0);
    s.signoff = vec![flag];
    s
}

/// One step `a`, approved and Active from 09:10, its checks the project default.
fn one(a: PlanStep) -> Engine {
    let mut e = eng();
    approve(&mut e, vec![a]);
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    e
}

/// A single done step `a` with its FillPrs filled: (engine, the GitApproval alert, the PRs).
fn awaiting_git_approval() -> (Engine, AlertId, Vec<PrSpec>) {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let fx = finish(&mut e, "a", t("10:00:00"));
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!("one FillPrs: {fx:?}")
    };
    let prs = filled(prs);
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: prs.clone(),
        },
    );
    (e, AlertId(key.clone()), prs)
}

#[test]
fn declare_check_done_unflagged() {
    let mut e = eng();
    let (plan, _) = approve(
        &mut e,
        vec![
            step("a", "Lay the groundwork", &[], 1.0),
            step("b", "Build the parser", &["a"], 1.0),
        ],
    );
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    let a = sid(&e, "a");
    let train = agent(&e, "a");

    tick(&mut e, t("10:10:00"));
    let fx = complete(&mut e, "a");
    assert_eq!(
        jobs(&fx),
        [
            Job::VerifyRefs {
                station: a,
                project: "proj".into(),
                before: refs(),
            },
            Job::RunChecks {
                station: a,
                worktree: PathBuf::from("/wt/proj/a"),
                project: "proj".into(),
                base: "main".into(),
                checks: vec![vec!["cargo".into(), "test".into()]],
                attempt: 1,
            },
        ],
        "the project default check, since the step has none"
    );
    assert_eq!(status(&e, "a"), StationStatus::Checking);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Checking);

    let fx = finished(&mut e, "a", 1, vec![pass(&["cargo", "test"])]);
    assert_eq!(status(&e, "a"), StationStatus::Done);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Done);
    assert_eq!(
        timings(&fx),
        [StationTiming {
            key: format!("plan:{}/a", plan.0),
            project: Some("proj".into()),
            estimate_secs: 3600,
            actual_secs: 3600,
        }]
    );
    assert!(
        jobs(&fx)
            .iter()
            .any(|j| matches!(j, Job::PrepareWorktree(r) if r.branch.contains("/b-"))),
        "the scheduler runs: b is released"
    );
    assert_eq!(status(&e, "b"), StationStatus::Ready);
    assert!(
        !e.snapshot()
            .alerts
            .iter()
            .any(|a| matches!(a.kind, AlertKind::Signoff { .. })),
        "an unflagged step needs no sign-off"
    );
}

#[test]
fn failing_check_retries_then_fails_at_three() {
    let mut a = step("a", "Lay the groundwork", &[], 1.0);
    a.acceptance = vec![
        Check::Command {
            argv: vec!["cargo".into(), "test".into()],
        },
        Check::Command {
            argv: vec!["cargo".into(), "clippy".into()],
        },
    ];
    let mut e = one(a);
    let train = agent(&e, "a");
    let mut all = Vec::new();
    for n in 1..=3u32 {
        let fx = complete(&mut e, "a");
        let (checks, attempt, _, _) = run_checks(&fx);
        assert_eq!(
            checks,
            [vec!["cargo", "test"], vec!["cargo", "clippy"]],
            "the step's own checks replace the default"
        );
        assert_eq!(attempt, n);
        let fx = finished(
            &mut e,
            "a",
            n,
            vec![
                fail(&["cargo", "test"], "test parse_empty ... FAILED"),
                pass(&["cargo", "clippy"]),
            ],
        );
        if n < 3 {
            assert_eq!(status(&e, "a"), StationStatus::Active);
            assert_eq!(e.snapshot().trains[&train].state, TrainState::Working);
            assert_eq!(
                sends(&fx),
                [(
                    train,
                    format!(
                        "Checks failed (attempt {n} of 3):\ncargo test: exit 101\ntest parse_empty ... FAILED"
                    )
                )],
                "only the failed check is reported"
            );
        } else {
            assert!(sends(&fx).is_empty());
        }
        all.extend(fx);
    }
    assert_eq!(status(&e, "a"), StationStatus::Failed);
    assert!(matches!(
        e.snapshot().trains[&train].state,
        TrainState::Failed(_)
    ));
    let f = open_alert(&e.snapshot(), |k| matches!(k, AlertKind::Failure { .. }));
    let AlertKind::Failure { reason } = &f.kind else {
        unreachable!()
    };
    assert!(reason.contains("Retry"), "{reason}");
    assert_eq!(f.train, Some(train));
    assert!(
        timings(&all).is_empty(),
        "F31: a Failed station records nothing"
    );

    // Retry resumes in the same worktree and gets fresh check attempts.
    let fx = e.apply(Input::Command(Command::RetryStation {
        station: sid(&e, "a"),
        at: t("11:00:00"),
    }));
    assert!(jobs(&fx).iter().any(|j| matches!(j, Job::Launch(_))));
    assert_eq!(status(&e, "a"), StationStatus::Active);
    let fx = complete(&mut e, "a");
    let (_, attempt, _, _) = run_checks(&fx);
    assert_eq!(attempt, 4);
    let fx = finished(&mut e, "a", 4, vec![fail(&["cargo", "test"], "again")]);
    assert_eq!(status(&e, "a"), StationStatus::Active);
    assert!(
        sends(&fx)[0]
            .1
            .starts_with("Checks failed (attempt 1 of 3):")
    );
}

#[test]
fn stale_check_result_ignored() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    complete(&mut e, "a");
    for attempt in [0, 2] {
        let v = e.version();
        let fx = finished(&mut e, "a", attempt, vec![pass(&["cargo", "test"])]);
        assert!(fx.is_empty(), "{fx:?}");
        assert_eq!(e.version(), v);
        assert_eq!(status(&e, "a"), StationStatus::Checking);
    }
    let fx = orch(
        &mut e,
        OrchEvent::ChecksFinished {
            station: StationId(999),
            attempt: 1,
            results: vec![],
            diffstat: String::new(),
        },
    );
    assert!(fx.is_empty());

    // A result that leaves out a check pelhaim asked for is not a pass.
    let fx = finished(&mut e, "a", 1, vec![]);
    assert_eq!(status(&e, "a"), StationStatus::Active);
    assert!(sends(&fx)[0].1.contains("cargo test: killed"), "{fx:?}");
    // A late duplicate of the attempt already handled changes nothing.
    let fx = finished(&mut e, "a", 1, vec![pass(&["cargo", "test"])]);
    assert!(fx.is_empty());
    assert_eq!(status(&e, "a"), StationStatus::Active);
}

#[test]
fn flagged_step_waits_for_signoff() {
    let mut e = eng();
    approve(
        &mut e,
        vec![
            flagged("a", "Lay the groundwork", &[], SignoffFlag::Decision),
            step("b", "Build the parser", &["a"], 1.0),
        ],
    );
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    let (a, train) = (sid(&e, "a"), agent(&e, "a"));
    tick(&mut e, t("10:10:00"));
    signal(
        &mut e,
        train,
        Signal::StepComplete {
            station: "a".into(),
            summary: "Groundwork laid".into(),
            notes: Some("Watch the cache size".into()),
        },
    );
    tick(&mut e, t("10:20:00"));
    let fx = finished(&mut e, "a", 1, vec![pass(&["cargo", "test"])]);
    assert!(timings(&fx).is_empty(), "not Done until signed off");
    assert_eq!(status(&e, "a"), StationStatus::AwaitingSignoff);
    assert_eq!(status(&e, "b"), StationStatus::Pending, "§7.5");
    let alert = signoff(&e);
    assert_eq!(
        e.snapshot().trains[&train].state,
        TrainState::DoneAwaitingSignoff(alert.id.clone())
    );
    let AlertKind::Signoff {
        station,
        attempt,
        flags,
        summary,
        checks,
        diffstat,
        manual,
    } = &alert.kind
    else {
        unreachable!()
    };
    assert_eq!((*station, *attempt), (a, 1));
    assert_eq!(flags, &[SignoffFlag::Decision]);
    assert!(summary.contains("Groundwork laid"), "{summary}");
    assert!(summary.contains("Watch the cache size"), "{summary}");
    assert_eq!(checks, &[pass(&["cargo", "test"])]);
    assert_eq!(diffstat, "2 files changed, 10 insertions(+)");
    assert!(manual.is_empty());
    assert!(alert.answerable);
    assert_eq!(alert.train, Some(train));
    assert!(alert.kind.remote_answerable());

    let (out, fx) = answer_from(&mut e, &alert.id, Choice::Options(vec![0]), phone());
    assert_eq!(
        out,
        AnswerOutcome::Accepted,
        "a decision sign-off works from the phone"
    );
    assert_eq!(status(&e, "a"), StationStatus::Done);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Done);
    assert_eq!(timings(&fx).len(), 1);
    assert_eq!(
        timings(&fx)[0].actual_secs,
        3600,
        "Checking and sign-off time excluded"
    );
    assert_eq!(status(&e, "b"), StationStatus::Ready);

    // A security sign-off is answered at the Mac only.
    let mut e = one(flagged(
        "a",
        "Lay the groundwork",
        &[],
        SignoffFlag::Security,
    ));
    finish(&mut e, "a", t("10:00:00"));
    let alert = signoff(&e);
    let (out, _) = answer_from(&mut e, &alert.id, Choice::Options(vec![0]), phone());
    assert_eq!(out, AnswerOutcome::ViewOnlyFromRemote);
    assert_eq!(status(&e, "a"), StationStatus::AwaitingSignoff);
    let (out, _) = answer(&mut e, &alert.id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(status(&e, "a"), StationStatus::Done);
}

#[test]
fn manual_check_forces_signoff() {
    let mut a = step("a", "Lay the groundwork", &[], 1.0);
    a.acceptance = vec![Check::Manual {
        text: "Try it by hand".into(),
    }];
    let mut e = one(a.clone());
    let fx = complete(&mut e, "a");
    let (checks, _, _, _) = run_checks(&fx);
    assert_eq!(
        checks,
        [vec!["cargo", "test"]],
        "no command checks of its own: the default runs"
    );
    finished(&mut e, "a", 1, vec![pass(&["cargo", "test"])]);
    assert_eq!(status(&e, "a"), StationStatus::AwaitingSignoff);
    let AlertKind::Signoff { flags, manual, .. } = signoff(&e).kind else {
        unreachable!()
    };
    assert!(flags.is_empty(), "no flag, yet it stops");
    assert_eq!(manual, ["Try it by hand"]);

    // No command checks at all: a passing result is synthesised at once.
    let mut e = eng_with(|c| {
        c.launch
            .as_mut()
            .unwrap()
            .projects
            .get_mut("proj")
            .unwrap()
            .default_check = None
    });
    approve(&mut e, vec![a]);
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    let fx = complete(&mut e, "a");
    assert!(
        !jobs(&fx).iter().any(|j| matches!(j, Job::RunChecks { .. })),
        "{fx:?}"
    );
    assert!(
        jobs(&fx)
            .iter()
            .any(|j| matches!(j, Job::VerifyRefs { .. }))
    );
    assert_eq!(status(&e, "a"), StationStatus::AwaitingSignoff);
    let AlertKind::Signoff { checks, manual, .. } = signoff(&e).kind else {
        unreachable!()
    };
    assert!(checks.is_empty());
    assert_eq!(manual, ["Try it by hand"]);
}

#[test]
fn signoff_after_reject_is_refused() {
    let mut e = one(flagged("a", "Lay the groundwork", &[], SignoffFlag::Merge));
    let train = agent(&e, "a");
    finish(&mut e, "a", t("10:00:00"));
    let first = signoff(&e);

    let (out, _) = answer(
        &mut e,
        &first.id,
        Choice::Text("Cover the empty input".into()),
    );
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(status(&e, "a"), StationStatus::Active, "running again");

    // The phone and the Mac both still show the first sign-off: neither lands.
    for origin in [Origin::Local, phone()] {
        let (out, fx) = answer_from(&mut e, &first.id, Choice::Options(vec![0]), origin);
        assert!(
            matches!(out, AnswerOutcome::AlreadyAnswered { .. }),
            "{out:?}"
        );
        assert!(fx.is_empty());
        assert_eq!(status(&e, "a"), StationStatus::Active);
    }

    let fx = complete(&mut e, "a");
    let (_, attempt, _, _) = run_checks(&fx);
    assert_eq!(attempt, 2);
    finished(&mut e, "a", 2, vec![pass(&["cargo", "test"])]);
    let second = signoff(&e);
    assert_ne!(second.id, first.id);
    assert!(matches!(second.kind, AlertKind::Signoff { attempt: 2, .. }));
    for bad in [Choice::Options(vec![2]), Choice::Text("  ".into())] {
        assert_eq!(
            answer(&mut e, &second.id, bad).0,
            AnswerOutcome::InvalidChoice
        );
    }
    let (out, _) = answer(&mut e, &second.id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(status(&e, "a"), StationStatus::Done);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Done);
    let (out, _) = answer(&mut e, &second.id, Choice::Options(vec![0]));
    assert!(matches!(out, AnswerOutcome::AlreadyAnswered { .. }));
}

#[test]
fn reject_with_note_resends_and_logs() {
    let mut e = one(flagged("a", "Lay the groundwork", &[], SignoffFlag::Prod));
    let train = agent(&e, "a");
    finish(&mut e, "a", t("10:00:00"));
    let alert = signoff(&e);
    let (out, fx) = answer(
        &mut e,
        &alert.id,
        Choice::Text("Cover the empty input".into()),
    );
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(
        sends(&fx),
        [(
            train,
            "Owner rejected the step: Cover the empty input".to_string()
        )]
    );
    let rows = decisions(&fx);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, "Rejected: Lay the groundwork");
    assert_eq!(rows[0].why, "Cover the empty input");
    assert_eq!(rows[0].who, Who::Owner);
    assert_eq!(rows[0].origin, Origin::Local);
    assert_eq!(rows[0].source_alert, Some(alert.id.clone()));
    assert_eq!(status(&e, "a"), StationStatus::Active);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Working);
    assert!(timings(&fx).is_empty());
    let answered = e
        .snapshot()
        .alerts
        .into_iter()
        .find(|a| a.id == alert.id)
        .unwrap();
    assert!(matches!(answered.state, AlertState::Answered { .. }));
    assert_eq!(answered.decision, Some(rows[0].id));
}

#[test]
fn done_station_records_active_time_only() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    // Active 09:10–10:10, Checking to 10:20, Active again 10:20–10:50, Checking to 11:00.
    tick(&mut e, t("10:10:00"));
    complete(&mut e, "a");
    tick(&mut e, t("10:20:00"));
    finished(&mut e, "a", 1, vec![fail(&["cargo", "test"], "boom")]);
    tick(&mut e, t("10:50:00"));
    complete(&mut e, "a");
    tick(&mut e, t("11:00:00"));
    let fx = finished(&mut e, "a", 2, vec![pass(&["cargo", "test"])]);
    let rec = timings(&fx);
    assert_eq!(rec.len(), 1);
    assert_eq!(rec[0].actual_secs, 5400);
    assert_eq!(rec[0].estimate_secs, 3600);
    assert_eq!(rec[0].project.as_deref(), Some("proj"));
}

#[test]
fn owner_marked_complete_records_nothing() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let train = agent(&e, "a");
    tick(&mut e, t("10:00:00"));
    orch(
        &mut e,
        OrchEvent::TurnEnded {
            train,
            final_text: None,
        },
    );
    let stopped = open_alert(&e.snapshot(), |k| matches!(k, AlertKind::Stopped { .. }));
    let (out, fx) = answer(&mut e, &stopped.id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    let (_, attempt, _, _) = run_checks(&fx);
    assert_eq!(status(&e, "a"), StationStatus::Checking);
    let mut all = fx;
    all.extend(finished(
        &mut e,
        "a",
        attempt,
        vec![pass(&["cargo", "test"])],
    ));
    assert_eq!(status(&e, "a"), StationStatus::Done, "checks still decide");
    assert!(
        timings(&all).is_empty(),
        "F31: owner-marked records nothing"
    );
}

#[test]
fn close_station_still_records_observed_timings() {
    let mut e = engine(&["proj"]);
    let k = SessionKey::claude("S");
    discover_in(&mut e, &k, None, t("10:00:00"));
    tag(&mut e, &k, "pelhaim-project: proj\nWork");
    milestone(&mut e, &k, "pelhaim-milestone: one ~10m", t("10:00:00"));
    let fx = milestone(&mut e, &k, "pelhaim-milestone: two ~5m", t("10:20:00"));
    assert_eq!(
        timings(&fx),
        [StationTiming {
            key: format!("{}#0", k.0),
            project: Some("proj".into()),
            estimate_secs: 600,
            actual_secs: 1200,
        }]
    );
    let fx = milestone(&mut e, &k, "pelhaim-milestone: three", t("10:30:00"));
    assert_eq!(timings(&fx).len(), 1, "two had an estimate");
    let fx = milestone(&mut e, &k, "pelhaim-milestone: four", t("10:40:00"));
    assert!(timings(&fx).is_empty(), "three had none");
}

#[test]
fn chain_approval_waits_for_base_pr() {
    let mut e = eng();
    let (plan, mut all) = approve(&mut e, plan4());
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    all.extend(finish(&mut e, "a", t("10:00:00")));
    ready(&mut e, "b");
    ready(&mut e, "c");
    all.extend(finish(&mut e, "c", t("11:00:00")));
    let c_signoff = signoff(&e).id;
    all.extend(answer(&mut e, &c_signoff, Choice::Options(vec![0])).1);
    assert_eq!(status(&e, "c"), StationStatus::Done);
    assert!(
        fills(&all).is_empty(),
        "c's base is a's branch, whose PR is not open"
    );
    all.extend(finish(&mut e, "b", t("12:00:00")));
    ready(&mut e, "d");
    all.extend(finish(&mut e, "d", t("12:30:00")));
    assert!(fills(&all).is_empty(), "d awaits its manual sign-off");
    let d_signoff = signoff(&e).id;
    all.extend(answer(&mut e, &d_signoff, Choice::Options(vec![0])).1);

    let (a, b, c, d) = (
        branch(&e, "a"),
        branch(&e, "b"),
        branch(&e, "c"),
        branch(&e, "d"),
    );
    let got = fills(&all);
    assert_eq!(got.len(), 1, "only the [a, b, d] chain: {got:?}");
    let (key, prs) = &got[0];
    let pairs: Vec<(String, String)> = prs
        .iter()
        .map(|p| (p.branch.clone(), p.base.clone()))
        .collect();
    assert_eq!(
        pairs,
        [
            (a.clone(), "main".to_string()),
            (b.clone(), a.clone()),
            (d.clone(), b.clone())
        ],
        "bottom-up, each on its own base"
    );
    assert_eq!(prs[0].title, "proj: Lay the groundwork");

    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    let alert = AlertId(key.clone());
    let (out, fx) = answer(&mut e, &alert, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert!(fills(&fx).is_empty(), "approved is not opened");
    let fx = orch(
        &mut e,
        OrchEvent::PrsOpened {
            alert: alert.clone(),
            urls: vec![
                "https://example.test/pr/1".into(),
                "https://example.test/pr/2".into(),
                "https://example.test/pr/3".into(),
            ],
        },
    );
    let result = open_alert(&e.snapshot(), |k| matches!(k, AlertKind::Result { .. }));
    let AlertKind::Result { summary } = &result.kind else {
        unreachable!()
    };
    assert!(summary.contains("https://example.test/pr/3"), "{summary}");
    let got = fills(&fx);
    assert_eq!(got.len(), 1, "now the [c] chain: {got:?}");
    assert_eq!(got[0].1.len(), 1);
    assert_eq!((&got[0].1[0].branch, &got[0].1[0].base), (&c, &a));
    assert_eq!(
        e.snapshot().plans[&plan].plan.status,
        pelhaim_core::PlanStatus::Done
    );
}

#[test]
fn git_approval_raised_after_prs_filled() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let fx = finish(&mut e, "a", t("10:00:00"));
    let a = branch(&e, "a");
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!("one FillPrs: {fx:?}")
    };
    assert!(
        jobs(&fx)
            .iter()
            .any(|j| matches!(j, Job::FillPrs { project, .. } if project == "proj"))
    );
    let [pr] = &prs[..] else { panic!() };
    assert_eq!((&pr.branch, pr.base.as_str()), (&a, "main"));
    assert_eq!(pr.title, "proj: Lay the groundwork");
    assert!(pr.body.contains("Do Lay the groundwork."), "{}", pr.body);
    assert!(pr.body.contains("Done."), "the summary: {}", pr.body);
    assert!(pr.body.contains("cargo test"), "the checks: {}", pr.body);
    assert!(
        pr.body
            .ends_with("🤖 Opened by pelhaim after owner approval."),
        "{}",
        pr.body
    );
    assert!(
        pr.commits.is_empty() && pr.diffstat.is_empty(),
        "filled by the orchestrator"
    );
    let gits = |e: &Engine| {
        e.snapshot()
            .alerts
            .into_iter()
            .filter(|a| matches!(a.kind, AlertKind::GitApproval { .. }))
            .count()
    };
    assert_eq!(gits(&e), 0, "F16b: raised once the PRs are filled");
    assert!(fills(&tick(&mut e, t("10:01:00"))).is_empty(), "asked once");

    // Filled PRs that are not the ones asked for are refused.
    let mut wrong = filled(prs);
    wrong[0].branch = "main".into();
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: wrong,
        },
    );
    assert_eq!(gits(&e), 0);

    let good = filled(prs);
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: good.clone(),
        },
    );
    let alert = open_alert(&e.snapshot(), |k| {
        matches!(k, AlertKind::GitApproval { .. })
    });
    assert_eq!(alert.id, AlertId(key.clone()));
    assert_eq!(alert.kind, AlertKind::GitApproval { prs: good.clone() });
    assert!(alert.answerable);
    assert_eq!(alert.train, None);
    assert_eq!(alert.line, pelhaim_core::LineKey::Project("proj".into()));
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: good,
        },
    );
    assert_eq!(gits(&e), 1);
}

#[test]
fn git_approval_runs_once() {
    let (mut e, alert, prs) = awaiting_git_approval();
    let (out, fx) = answer_from(&mut e, &alert, Choice::Options(vec![0]), phone());
    assert_eq!(out, AnswerOutcome::ViewOnlyFromRemote);
    assert!(fx.is_empty());
    for bad in [Choice::Options(vec![2]), Choice::Text("yes".into())] {
        assert_eq!(answer(&mut e, &alert, bad).0, AnswerOutcome::InvalidChoice);
    }

    let (out, fx) = answer(&mut e, &alert, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(
        pushes(&fx),
        [Job::PushAndOpenPrs {
            alert: alert.clone(),
            project: "proj".into(),
            prs: prs.clone(),
        }]
    );
    let rows = decisions(&fx);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, format!("Approved PRs: {}", prs[0].branch));
    assert_eq!(rows[0].who, Who::Owner);

    for origin in [Origin::Local, phone()] {
        let (out, fx) = answer_from(&mut e, &alert, Choice::Options(vec![0]), origin);
        assert!(
            matches!(out, AnswerOutcome::AlreadyAnswered { .. }),
            "{out:?}"
        );
        assert!(pushes(&fx).is_empty());
    }
    assert!(pushes(&tick(&mut e, t("10:05:00"))).is_empty());
}

#[test]
fn push_failure_keeps_approval_retryable() {
    let (mut e, alert, _) = awaiting_git_approval();
    let (_, fx) = answer(&mut e, &alert, Choice::Options(vec![0]));
    assert_eq!(pushes(&fx).len(), 1);

    let fx = orch(
        &mut e,
        OrchEvent::PushFailed {
            alert: AlertId("git:none".into()),
            reason: "nope".into(),
        },
    );
    assert!(fx.is_empty(), "an unknown approval is ignored");

    let fx = orch(
        &mut e,
        OrchEvent::PushFailed {
            alert: alert.clone(),
            reason: "git push: remote rejected\nremote: details".into(),
        },
    );
    // Finding D (2026-12-21): the details are filled again before the owner is asked again.
    let [(key, refill)] = &fills(&fx)[..] else {
        panic!("one re-fill: {:?}", jobs(&fx))
    };
    assert_eq!(key, &alert.0);
    assert!(pushes(&fx).is_empty(), "nothing is pushed on its own");
    assert!(
        !e.snapshot().alerts.iter().any(|a| a.id == alert),
        "the stale approval is gone until the details are back"
    );
    let mut prs = filled(refill);
    prs[0].commits.push("def5678 A later commit".into());
    prs[0].head = "f".repeat(40);
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: prs.clone(),
        },
    );
    let s = e.snapshot();
    let failures: Vec<String> = s
        .alerts
        .iter()
        .filter(|a| a.is_open())
        .filter_map(|a| match &a.kind {
            AlertKind::Failure { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert!(failures[0].contains("git push: remote rejected"));
    assert!(
        !failures[0].contains("remote: details"),
        "the first line only"
    );
    let back = s.alerts.iter().find(|a| a.id == alert).unwrap();
    assert_eq!(back.state, AlertState::Tray);
    assert!(back.answerable);
    assert_eq!(back.kind, AlertKind::GitApproval { prs: prs.clone() });
    assert!(pushes(&tick(&mut e, t("10:05:00"))).is_empty());

    let (out, fx) = answer(&mut e, &alert, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted, "retryable");
    assert_eq!(
        pushes(&fx),
        [Job::PushAndOpenPrs {
            alert: alert.clone(),
            project: "proj".into(),
            prs,
        }]
    );
    let (out, _) = answer(&mut e, &alert, Choice::Options(vec![0]));
    assert!(matches!(out, AnswerOutcome::AlreadyAnswered { .. }));
}

#[test]
fn refs_moved_raises_violation() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let (a, train) = (sid(&e, "a"), agent(&e, "a"));
    complete(&mut e, "a");
    let fx = orch(
        &mut e,
        OrchEvent::RefsChecked {
            station: a,
            moved: vec![],
        },
    );
    assert!(fx.is_empty(), "nothing moved: nothing to say");

    orch(
        &mut e,
        OrchEvent::RefsChecked {
            station: a,
            moved: vec!["refs/heads/main".into(), "working tree".into()],
        },
    );
    let v = open_alert(&e.snapshot(), |k| matches!(k, AlertKind::RefsMoved { .. }));
    assert_eq!(
        v.kind,
        AlertKind::RefsMoved {
            moved: vec!["refs/heads/main".into(), "working tree".into()]
        }
    );
    assert_eq!(v.kind.tab(), "Violation");
    assert!(!v.answerable);
    assert_eq!(v.train, Some(train));
    assert_eq!(
        status(&e, "a"),
        StationStatus::Checking,
        "it does not stop the station"
    );
    finished(&mut e, "a", 1, vec![pass(&["cargo", "test"])]);
    assert_eq!(status(&e, "a"), StationStatus::Done);
}

#[test]
fn conflict_alert_and_retry() {
    let mut e = eng();
    approve(
        &mut e,
        vec![
            step("x", "First root", &[], 1.0),
            step("y", "Second root", &[], 1.0),
            step("z", "Join them", &["x", "y"], 1.0),
        ],
    );
    for s in ["x", "y"] {
        ready(&mut e, s);
        finish(&mut e, s, t("10:00:00"));
    }
    let (z, train) = (sid(&e, "z"), agent(&e, "z"));
    let leaf = format!("z-{}", e.snapshot().trains[&train].number);
    let req = WorktreeReq {
        station: z,
        project: "proj".into(),
        branch: format!("pelhaim/proj/{leaf}"),
        path_leaf: leaf,
        base: branch(&e, "x"),
        merge: vec![branch(&e, "y")],
    };
    let path = PathBuf::from("/wt/proj/z");
    orch(
        &mut e,
        OrchEvent::MergeConflict {
            station: z,
            path: path.clone(),
            other: req.merge[0].clone(),
            files: vec!["src/lib.rs".into()],
        },
    );
    assert_eq!(status(&e, "z"), StationStatus::Failed);
    assert!(matches!(
        e.snapshot().trains[&train].state,
        TrainState::Failed(_)
    ));
    let alert = open_alert(&e.snapshot(), |k| {
        matches!(k, AlertKind::MergeConflict { .. })
    });
    assert_eq!(
        alert.kind,
        AlertKind::MergeConflict {
            station: z,
            branch: req.branch.clone(),
            other: req.merge[0].clone(),
            files: vec!["src/lib.rs".into()],
        }
    );
    assert_eq!(
        answer_from(&mut e, &alert.id, Choice::Options(vec![0]), phone()).0,
        AnswerOutcome::ViewOnlyFromRemote
    );

    let (out, fx) = answer(&mut e, &alert.id, Choice::Options(vec![1]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(jobs(&fx), [Job::OpenTerminal { cwd: path.clone() }]);
    let still = e
        .snapshot()
        .alerts
        .into_iter()
        .find(|a| a.id == alert.id)
        .unwrap();
    assert!(still.is_open(), "opening a terminal decides nothing");

    let (out, fx) = answer(&mut e, &alert.id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(jobs(&fx), [Job::RetryMerge { req, path }]);
    assert_eq!(status(&e, "z"), StationStatus::Ready);
    let (out, _) = answer(&mut e, &alert.id, Choice::Options(vec![0]));
    assert!(matches!(out, AnswerOutcome::AlreadyAnswered { .. }));
}

#[test]
fn every_owner_decision_is_logged() {
    let mut e = eng();
    let (_, mut all) = approve(
        &mut e,
        vec![flagged(
            "a",
            "Lay the groundwork",
            &[],
            SignoffFlag::Decision,
        )],
    );
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    let train = agent(&e, "a");
    orch(
        &mut e,
        OrchEvent::Launched {
            train,
            key: Some(SessionKey::claude("S")),
        },
    );
    signal(
        &mut e,
        train,
        Signal::Ask {
            questions: vec![question("Input", "Reject or clamp?", &["Reject", "Clamp"])],
        },
    );
    let q = open_alert(&e.snapshot(), |k| matches!(k, AlertKind::Question { .. }));
    all.extend(answer(&mut e, &q.id, Choice::Options(vec![1])).1);

    let a = sid(&e, "a");
    finish_station(&mut e, a, t("10:00:00"));
    let first = signoff(&e).id;
    all.extend(
        answer(
            &mut e,
            &first,
            Choice::Text("Clamp at the edges too".into()),
        )
        .1,
    );
    all.extend(finish_station(&mut e, a, t("10:30:00")));
    let second = signoff(&e).id;
    all.extend(answer(&mut e, &second, Choice::Options(vec![0])).1);
    let [(key, prs)] = &fills(&all)[..] else {
        panic!("one FillPrs")
    };
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    all.extend(answer(&mut e, &AlertId(key.clone()), Choice::Options(vec![0])).1);

    let rows = decisions(&all);
    let titles: Vec<&str> = rows.iter().map(|d| d.title.as_str()).collect();
    assert_eq!(rows.len(), 5, "{titles:?}");
    assert!(rows.iter().all(|d| d.who == Who::Owner), "{rows:?}");
    assert!(titles[0].starts_with("Plan approved: "));
    assert_eq!(titles[1], "Input: Clamp");
    assert_eq!(titles[2], "Rejected: Lay the groundwork");
    assert_eq!(titles[3], "Signed off: Lay the groundwork");
    assert!(titles[4].starts_with("Approved PRs: pelhaim/proj/a-"));
    let mut ids: Vec<_> = rows.iter().map(|d| d.id.0).collect();
    ids.dedup();
    assert_eq!(ids.len(), 5);
    assert_eq!(e.snapshot().decisions_recent.len(), 5);
}

#[test]
fn done_station_releasable_once_no_dependant_bases_on_it() {
    let mut e = eng();
    approve(&mut e, plan4());
    let releasable = |e: &Engine, step: &str| {
        let s = e.snapshot();
        s.stations[&station_of(&s, step)].releasable
    };
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    assert!(!releasable(&e, "a"), "Active: in use");
    finish(&mut e, "a", t("10:00:00"));
    assert!(!releasable(&e, "a"), "b and c are about to branch from it");
    ready(&mut e, "b");
    ready(&mut e, "c");
    assert!(!releasable(&e, "a"));
    finish(&mut e, "b", t("11:00:00"));
    assert!(!releasable(&e, "a"), "c still runs on it");
    finish(&mut e, "c", t("11:30:00"));
    assert_eq!(status(&e, "c"), StationStatus::AwaitingSignoff);
    assert!(releasable(&e, "a"));
    assert!(!releasable(&e, "b"), "d waits to branch from b");
    assert!(!releasable(&e, "c"), "not Done");
}

#[test]
fn signoff_stays_answerable_after_take_over() {
    let mut e = one(flagged(
        "a",
        "Lay the groundwork",
        &[],
        SignoffFlag::Decision,
    ));
    let train = agent(&e, "a");
    finish(&mut e, "a", t("10:00:00"));
    let alert = signoff(&e);
    e.apply(Input::Command(Command::TakeOver {
        train,
        force: false,
        at: t("10:01:00"),
    }));
    orch(&mut e, OrchEvent::TakenOver { train });
    let s = e.snapshot();
    assert_eq!(s.trains[&train].state, TrainState::Detached);
    assert!(
        s.alerts
            .iter()
            .find(|a| a.id == alert.id)
            .unwrap()
            .answerable
    );
    let (out, fx) = answer(&mut e, &alert.id, Choice::Text("One more case".into()));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert!(
        sends(&fx).is_empty(),
        "pelhaim cannot send to a taken-over session"
    );
    assert_eq!(status(&e, "a"), StationStatus::Active);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Detached);
}

/// Owner 2026-12-21: `[2] Decline` closes the approval, logs an owner decision, pushes
/// nothing, keeps the branches local and is never asked again.
#[test]
fn declined_pull_request_pushes_nothing_and_is_logged() {
    let (mut e, alert, prs) = awaiting_git_approval();
    let (out, fx) = answer_from(&mut e, &alert, Choice::Options(vec![1]), phone());
    assert_eq!(out, AnswerOutcome::ViewOnlyFromRemote, "as Approve");
    assert!(fx.is_empty());

    let (out, fx) = answer(&mut e, &alert, Choice::Options(vec![1]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert!(jobs(&fx).is_empty(), "{:?}", jobs(&fx));
    let rows = decisions(&fx);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].title, format!("Declined PRs: {}", prs[0].branch));
    assert_eq!(rows[0].who, Who::Owner);
    assert_eq!(rows[0].source_alert.as_ref(), Some(&alert));
    assert!(
        fx.iter()
            .any(|f| matches!(f, Effect::ExportDecision(d) if d.id == rows[0].id))
    );
    let saved = fx
        .iter()
        .find_map(|f| match f {
            Effect::Persist(OwnerEvent::PlanSaved(p), _) => Some(p.clone()),
            _ => None,
        })
        .expect("the decline is saved with the plan");
    assert_eq!(saved.prs_declined, vec![alert.0.clone()]);
    assert!(saved.prs_opened.is_empty());

    let s = e.snapshot();
    let a = s.alerts.iter().find(|a| a.id == alert).unwrap();
    assert!(!a.is_open());
    assert!(matches!(&a.state, AlertState::Answered { answer, .. } if answer == "Decline"));
    assert_eq!(a.decision, Some(rows[0].id));

    let (out, fx) = answer(&mut e, &alert, Choice::Options(vec![0]));
    assert!(
        matches!(out, AnswerOutcome::AlreadyAnswered { .. }),
        "{out:?}"
    );
    assert!(pushes(&fx).is_empty());
    let fx = tick(&mut e, t("10:05:00"));
    assert!(jobs(&fx).is_empty(), "never asked again: {:?}", jobs(&fx));
}

fn ends(fx: &[Effect]) -> Vec<TrainId> {
    jobs(fx)
        .into_iter()
        .filter_map(|j| match j {
            Job::EndProcess { train } => Some(train),
            _ => None,
        })
        .collect()
}

/// Owner 2026-12-21: once its station is Done (signed off where a sign-off is needed), the
/// agent's process is stopped, once.
#[test]
fn done_station_stops_its_agent_process() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let train = agent(&e, "a");
    let fx = finish(&mut e, "a", t("10:00:00"));
    assert_eq!(status(&e, "a"), StationStatus::Done);
    assert_eq!(ends(&fx), [train]);
    let v = e.version();
    assert!(jobs(&orch(&mut e, OrchEvent::ProcessEnded { train })).is_empty());
    assert!(e.version() > v);
    assert!(ends(&tick(&mut e, t("10:01:00"))).is_empty());

    let mut e = one(flagged(
        "a",
        "Lay the groundwork",
        &[],
        SignoffFlag::Decision,
    ));
    let train = agent(&e, "a");
    let fx = finish(&mut e, "a", t("10:00:00"));
    assert_eq!(status(&e, "a"), StationStatus::AwaitingSignoff);
    assert!(ends(&fx).is_empty(), "not before the sign-off");
    let id = signoff(&e).id;
    let (out, fx) = answer(&mut e, &id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(ends(&fx), [train]);
}

#[test]
fn rejected_signoff_keeps_the_process() {
    let mut e = one(flagged(
        "a",
        "Lay the groundwork",
        &[],
        SignoffFlag::Decision,
    ));
    finish(&mut e, "a", t("10:00:00"));
    let id = signoff(&e).id;
    let (_, fx) = answer(&mut e, &id, Choice::Text("add a test".into()));
    assert!(ends(&fx).is_empty());
    assert_eq!(sends(&fx).len(), 1);
}

fn removals(fx: &[Effect]) -> Vec<(String, PathBuf)> {
    jobs(fx)
        .into_iter()
        .filter_map(|j| match j {
            Job::RemoveWorktree { step, path, .. } => Some((step, path)),
            _ => None,
        })
        .collect()
}

fn removing() -> Engine {
    let mut e = eng_with(|c| c.launch.as_mut().unwrap().remove_worktrees = true);
    approve(
        &mut e,
        vec![
            step("a", "Lay the groundwork", &[], 1.0),
            step("b", "Build the parser", &["a"], 1.0),
        ],
    );
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    e
}

/// `[git].remove_worktrees`: only once the station is Done, its process gone, and no
/// dependant still waits for its own worktree; the branch is never touched.
#[test]
fn done_worktree_removed_after_process_and_dependants() {
    let mut e = removing();
    let a_train = agent(&e, "a");
    let fx = finish(&mut e, "a", t("10:00:00"));
    assert!(removals(&fx).is_empty(), "the process still runs");
    assert!(removals(&reply_captures(&mut e, &fx)).is_empty());
    let fx = orch(&mut e, OrchEvent::ProcessEnded { train: a_train });
    assert!(removals(&fx).is_empty(), "b's worktree is not made yet");
    assert_eq!(status(&e, "b"), StationStatus::Ready);

    let fx = ready(&mut e, "b");
    assert_eq!(
        removals(&fx),
        [("a".to_string(), PathBuf::from("/wt/proj/a"))]
    );
    let Some(Job::RemoveWorktree { project, .. }) = jobs(&fx)
        .into_iter()
        .find(|j| matches!(j, Job::RemoveWorktree { .. }))
    else {
        unreachable!()
    };
    assert_eq!(project, "proj");
    assert!(
        removals(&tick(&mut e, t("10:05:00"))).is_empty(),
        "asked once"
    );

    let plan = e.snapshot().plans.keys().next().copied().unwrap();
    let fx = orch(
        &mut e,
        OrchEvent::WorktreeRemoved {
            plan,
            step: "a".into(),
        },
    );
    assert!(fx.iter().any(|f| matches!(
        f,
        Effect::Persist(OwnerEvent::StationChanged { step, worktree: None, branch: Some(_), .. }, _)
            if step == "a"
    )), "the row forgets the worktree and keeps the branch");
    let fx = e.apply(Input::Command(Command::OpenWorktree { train: a_train }));
    assert!(jobs(&fx).is_empty(), "no terminal in a removed worktree");

    // b: a removal that fails is a Failure, and nothing retries it.
    let b_train = agent(&e, "b");
    let fx = finish(&mut e, "b", t("11:00:00"));
    reply_captures(&mut e, &fx);
    let fx = orch(&mut e, OrchEvent::ProcessEnded { train: b_train });
    assert_eq!(removals(&fx).len(), 1);
    orch(
        &mut e,
        OrchEvent::WorktreeRemoveFailed {
            plan,
            step: "b".into(),
            reason: "git worktree remove: contains modified or untracked files\nuse --force".into(),
        },
    );
    let failure = open_alert(&e.snapshot(), |k| matches!(k, AlertKind::Failure { .. }));
    let AlertKind::Failure { reason } = &failure.kind else {
        unreachable!()
    };
    assert!(reason.contains("modified or untracked"), "{reason}");
    assert!(!reason.contains("--force"), "the first line only");
    assert!(reason.contains("branch is kept"), "{reason}");
    assert!(removals(&tick(&mut e, t("11:05:00"))).is_empty());
}

#[test]
fn worktrees_kept_by_default_and_after_take_over() {
    let mut e = eng();
    approve(&mut e, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    let train = agent(&e, "a");
    finish(&mut e, "a", t("10:00:00"));
    let fx = orch(&mut e, OrchEvent::ProcessEnded { train });
    assert!(
        removals(&fx).is_empty(),
        "remove_worktrees is off by default"
    );

    let mut e = eng_with(|c| c.launch.as_mut().unwrap().remove_worktrees = true);
    approve(&mut e, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "a");
    let train = agent(&e, "a");
    orch(
        &mut e,
        OrchEvent::Launched {
            train,
            key: Some(SessionKey::claude("A")),
        },
    );
    orch(&mut e, OrchEvent::TakenOver { train });
    turn_end(&mut e, &SessionKey::claude("A"), None, t("09:50:00"));
    let stopped = open_alert(&e.snapshot(), |k| matches!(k, AlertKind::Stopped { .. }));
    let (out, _) = answer(&mut e, &stopped.id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    let fx = finished(&mut e, "a", 1, vec![pass(&["cargo", "test"])]);
    assert_eq!(status(&e, "a"), StationStatus::Done);
    assert!(removals(&fx).is_empty());
    assert!(
        removals(&tick(&mut e, t("10:30:00"))).is_empty(),
        "the owner's terminal may be in it"
    );
}

fn failure_reason(a: &Alert) -> &str {
    match &a.kind {
        AlertKind::Failure { reason } => reason,
        other => panic!("not a Failure: {other:?}"),
    }
}

fn retry(e: &mut Engine, alert: &AlertId) -> Vec<Effect> {
    e.apply(Input::Command(Command::RetryJob {
        alert: alert.clone(),
    }))
}

/// Owner, 2026-12-21: a failed fill raises a Failure whose `[R] Retry` asks for the same
/// PRs again; the approval is raised only once a fill succeeds.
#[test]
fn failed_fill_is_retried_from_its_failure() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let fx = finish(&mut e, "a", t("10:00:00"));
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!("one FillPrs: {fx:?}")
    };
    orch(
        &mut e,
        OrchEvent::PrsFillFailed {
            alert_key: key.clone(),
            reason: "git log: timed out after 2m".into(),
        },
    );
    let id = RetryableJob::FillPrs {
        alert_key: key.clone(),
    }
    .alert_id();
    let s = e.snapshot();
    let f = s.alerts.iter().find(|a| a.id == id && a.is_open()).unwrap();
    assert_eq!(
        failure_reason(f),
        "fill pull requests failed: git log: timed out after 2m. Retry to try again."
    );
    assert_eq!(f.line, pelhaim_core::LineKey::Project("proj".into()));
    assert!(
        !s.alerts
            .iter()
            .any(|a| matches!(a.kind, AlertKind::GitApproval { .. })),
        "nothing to approve before a fill succeeds"
    );
    assert!(
        fills(&tick(&mut e, t("10:01:00"))).is_empty(),
        "never re-asked by itself"
    );

    let fx = retry(&mut e, &id);
    assert_eq!(fills(&fx), [(key.clone(), prs.clone())]);
    assert!(
        !e.snapshot()
            .alerts
            .iter()
            .any(|a| a.id == id && a.is_open())
    );
    assert!(
        jobs(&retry(&mut e, &id)).is_empty(),
        "a fill already running"
    );

    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    open_alert(&e.snapshot(), |k| {
        matches!(k, AlertKind::GitApproval { .. })
    });
    assert!(jobs(&retry(&mut e, &id)).is_empty(), "a stale Retry");
}

/// Owner, 2026-12-21: a failed refs check raises a Failure whose `[R] Retry` checks again
/// against the snapshot taken when the worktree was made; the station carries on.
#[test]
fn failed_refs_check_is_retried_from_its_failure() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let a = sid(&e, "a");
    complete(&mut e, "a");
    orch(
        &mut e,
        OrchEvent::RefsCheckFailed {
            station: a,
            reason: "git for-each-ref: timed out after 2m".into(),
        },
    );
    assert_eq!(status(&e, "a"), StationStatus::Checking);
    let id = RetryableJob::VerifyRefs { station: a }.alert_id();
    let s = e.snapshot();
    let f = s.alerts.iter().find(|x| x.id == id && x.is_open()).unwrap();
    assert_eq!(
        failure_reason(f),
        "verify refs failed: git for-each-ref: timed out after 2m. Retry to try again."
    );

    let fx = retry(&mut e, &id);
    assert_eq!(
        jobs(&fx),
        [Job::VerifyRefs {
            station: a,
            project: "proj".into(),
            before: refs(),
        }]
    );
    assert!(
        !e.snapshot()
            .alerts
            .iter()
            .any(|x| x.id == id && x.is_open())
    );

    let unknown = RetryableJob::VerifyRefs {
        station: StationId(999),
    }
    .alert_id();
    assert!(jobs(&retry(&mut e, &unknown)).is_empty());
    assert!(jobs(&retry(&mut e, &AlertId("station-failed:1".into()))).is_empty());
}

#[test]
fn pr_text_neutralises_mentions_and_caps_the_agent_summary() {
    let mut e = one(step("a", "Ping @octocat about it", &[], 1.0));
    let station = sid(&e, "a");
    let long = format!(
        "Done, cc @someone and @org/team. Mail a@b.org. {}",
        "x".repeat(3000)
    );
    let fx = pelhaim_core::testkit::finish_station_with(&mut e, station, t("10:00:00"), &long);
    let [(_, prs)] = &fills(&fx)[..] else {
        panic!("one FillPrs: {fx:?}")
    };
    let pr = &prs[0];
    assert_eq!(pr.title, "proj: Ping \u{FF20}octocat about it");
    assert!(!pr.body.contains("@someone") && !pr.body.contains("@org/team"));
    assert!(pr.body.contains("\u{FF20}someone and \u{FF20}org/team"));
    assert!(pr.body.contains("a@b.org"), "addresses stay");
    let summary = pr.body.split("Summary: ").nth(1).unwrap();
    let summary = summary.split("\n\nChecks:").next().unwrap();
    assert!(summary.ends_with(" (truncated)"), "{summary}");
    assert_eq!(
        summary.chars().count(),
        pelhaim_core::engine::PR_SUMMARY_CHARS + " (truncated)".chars().count()
    );
}

/// Owner ruling 2026-12-21: a train's `request_push` raises the green-light approval for its
/// own branch; Decline is an owner decision and pushes nothing; Approve pushes; the train is
/// told either way; the end-of-plan flow does not ask again for a branch already opened.
#[test]
fn request_push_raises_the_approval_and_the_train_hears_the_answer() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let train = agent(&e, "a");
    let fx = signal(
        &mut e,
        train,
        Signal::RequestPush {
            reason: "the reviewer wants it, cc @someone".into(),
        },
    );
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!("one FillPrs: {:?}", jobs(&fx))
    };
    assert_eq!(key, "git:req:1:a:1");
    assert_eq!(prs[0].branch, branch(&e, "a"));
    assert!(
        prs[0]
            .body
            .contains("the reviewer wants it, cc \u{FF20}someone")
    );
    assert!(
        fills(&signal(
            &mut e,
            train,
            Signal::RequestPush {
                reason: "again".into()
            }
        ))
        .is_empty(),
        "one request at a time per branch"
    );
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    let alert = AlertId(key.clone());
    let a = open_alert(&e.snapshot(), |k| {
        matches!(k, AlertKind::GitApproval { .. })
    });
    assert_eq!(a.id, alert);

    let (out, fx) = answer(&mut e, &alert, Choice::Options(vec![1]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert!(pushes(&fx).is_empty(), "Decline pushes nothing");
    assert_eq!(decisions(&fx).len(), 1, "Decline is an owner decision");
    // The train is mid-turn, so the answer waits in its queue (M3a) rather than cutting in.
    let told = |e: &Engine, word: &str| {
        e.snapshot()
            .queued
            .iter()
            .any(|q| q.train == train && q.text.contains(word))
    };
    assert!(told(&e, "declined"), "{:?}", e.snapshot().queued);
    assert!(sends(&fx).is_empty());

    let fx = signal(
        &mut e,
        train,
        Signal::RequestPush {
            reason: "now?".into(),
        },
    );
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!("a second request after the decline")
    };
    assert_eq!(key, "git:req:1:a:2");
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    let alert = AlertId(key.clone());
    let (_, fx) = answer(&mut e, &alert, Choice::Options(vec![0]));
    assert_eq!(pushes(&fx).len(), 1);
    let fx = orch(
        &mut e,
        OrchEvent::PrsOpened {
            alert,
            urls: vec!["https://example.invalid/pr/1".into()],
        },
    );
    assert!(sends(&fx).is_empty());
    assert!(told(&e, "approved"));

    // Re-review 2026-12-21: at the end the branch is offered again, marked as already open;
    // with no commit since the push nothing is raised.
    let fx = finish(&mut e, "a", t("10:00:00"));
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!("the end-of-plan fill: {:?}", jobs(&fx))
    };
    assert_eq!(prs[0].open_pr, "https://example.invalid/pr/1");
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    assert!(
        !e.snapshot()
            .alerts
            .iter()
            .any(|a| a.id.0 == *key && a.is_open()),
        "nothing new to push"
    );
}

/// Re-review 2026-12-21: a second `request_push` with nothing new raises nothing, and the
/// train is told so.
#[test]
fn a_request_push_with_nothing_new_tells_the_train() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let train = agent(&e, "a");
    let fx = signal(
        &mut e,
        train,
        Signal::RequestPush {
            reason: "early".into(),
        },
    );
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!()
    };
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    let alert = AlertId(key.clone());
    answer(&mut e, &alert, Choice::Options(vec![0]));
    orch(
        &mut e,
        OrchEvent::PrsOpened {
            alert,
            urls: vec!["https://example.invalid/pr/1".into()],
        },
    );

    let fx = signal(
        &mut e,
        train,
        Signal::RequestPush {
            reason: "again".into(),
        },
    );
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!("{:?}", jobs(&fx))
    };
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    assert!(!e.snapshot().alerts.iter().any(|a| a.id.0 == *key));
    // The train is mid-turn, so the answer waits in its queue (M3a).
    let queued = e.snapshot().queued;
    assert!(
        queued
            .iter()
            .any(|q| q.train == train && q.text.contains("nothing new") && q.text.contains("pr/1")),
        "{queued:?}"
    );
}

/// Review nit 2026-12-21: with the PR's address unknown the answer does not end in an empty
/// "Its pull request:".
#[test]
fn a_nothing_new_answer_names_no_unknown_pull_request() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let train = agent(&e, "a");
    let fx = signal(
        &mut e,
        train,
        Signal::RequestPush {
            reason: "early".into(),
        },
    );
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!()
    };
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    let alert = AlertId(key.clone());
    answer(&mut e, &alert, Choice::Options(vec![0]));
    orch(
        &mut e,
        OrchEvent::PrsOpened {
            alert,
            urls: Vec::new(),
        },
    );

    let fx = signal(
        &mut e,
        train,
        Signal::RequestPush {
            reason: "again".into(),
        },
    );
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!("{:?}", jobs(&fx))
    };
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    // The train is mid-turn, so the answer waits in its queue (M3a).
    let queued = e.snapshot().queued;
    assert!(
        queued.iter().any(|q| q.train == train
            && q.text.contains("nothing new")
            && !q.text.contains("pull request:")),
        "{queued:?}"
    );
}

/// Re-review 2026-12-21: commits made after a `request_push` are offered for a push at the
/// end of the plan, and the approval says the PR is already open.
#[test]
fn commits_after_a_request_push_are_offered_at_the_end() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let train = agent(&e, "a");
    let fx = signal(
        &mut e,
        train,
        Signal::RequestPush {
            reason: "early".into(),
        },
    );
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!()
    };
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: filled(prs),
        },
    );
    let alert = AlertId(key.clone());
    answer(&mut e, &alert, Choice::Options(vec![0]));
    orch(
        &mut e,
        OrchEvent::PrsOpened {
            alert,
            urls: vec!["https://example.invalid/pr/1".into()],
        },
    );

    let fx = finish(&mut e, "a", t("10:00:00"));
    let [(key, prs)] = &fills(&fx)[..] else {
        panic!("{:?}", jobs(&fx))
    };
    let mut later = filled(prs);
    later[0].head = "2222222222222222222222222222222222222222".into();
    orch(
        &mut e,
        OrchEvent::PrsFilled {
            alert_key: key.clone(),
            prs: later,
        },
    );
    let a = open_alert(&e.snapshot(), |k| {
        matches!(k, AlertKind::GitApproval { .. })
    });
    assert_eq!(a.id.0, *key);
    let AlertKind::GitApproval { prs } = &a.kind else {
        unreachable!()
    };
    assert_eq!(prs[0].open_pr, "https://example.invalid/pr/1");
    let (_, fx) = answer(&mut e, &a.id, Choice::Options(vec![0]));
    assert_eq!(pushes(&fx).len(), 1);
}

/// Owner ruling 2026-12-21: a blocked attempt shows on the train, once per turn, and does not
/// fail its station.
#[test]
fn a_blocked_push_shows_on_the_train_once_per_turn() {
    let mut e = one(step("a", "Lay the groundwork", &[], 1.0));
    let train = agent(&e, "a");
    orch(&mut e, OrchEvent::PushBlocked { train });
    orch(&mut e, OrchEvent::PushBlocked { train });
    let s = e.snapshot();
    let blocked: Vec<_> = s
        .alerts
        .iter()
        .filter(|a| a.id.0.starts_with("push-blocked:"))
        .collect();
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].train, Some(train));
    let AlertKind::Failure { reason } = &blocked[0].kind else {
        panic!("{:?}", blocked[0].kind)
    };
    assert!(
        reason.contains("tried to push or publish by itself; blocked"),
        "{reason}"
    );
    assert_eq!(status(&e, "a"), StationStatus::Active);
}
