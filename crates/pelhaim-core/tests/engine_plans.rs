use std::path::PathBuf;

use pelhaim_core::testkit::*;
use pelhaim_core::{
    AlertId, AlertKind, Answer, AnswerOutcome, Choice, Command, Effect, Engine, EngineConfig,
    Event, FlagReason, Input, Job, LaunchSpec, LineKey, OrchEvent, Origin, OwnerEvent, PlanId,
    PlanRequest, PlanStatus, PlanStep, RefSnapshot, RepoRef, RestoredState, SessionKey,
    SignoffFlag, Snapshot, Station, StationId, StationStatus, StationTiming, Tool, Train,
    TrainState, Ts, Who, WorktreeReq,
};

fn t(hms: &str) -> Ts {
    ts(&format!("2026-12-17T{hms}Z"))
}

fn proj() -> LineKey {
    LineKey::Project("proj".into())
}

fn eng() -> Engine {
    Engine::new(launch_cfg(&["proj"]), RestoredState::default())
}

fn eng_with(f: impl FnOnce(&mut EngineConfig)) -> Engine {
    let mut c = launch_cfg(&["proj"]);
    f(&mut c);
    Engine::new(c, RestoredState::default())
}

fn jobs(fx: &[Effect]) -> Vec<Job> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Job(j) => Some(j.clone()),
            _ => None,
        })
        .collect()
}

fn prepares(fx: &[Effect]) -> Vec<WorktreeReq> {
    jobs(fx)
        .into_iter()
        .filter_map(|j| match j {
            Job::PrepareWorktree(r) => Some(r),
            _ => None,
        })
        .collect()
}

fn launches(fx: &[Effect]) -> Vec<LaunchSpec> {
    jobs(fx)
        .into_iter()
        .filter_map(|j| match j {
            Job::Launch(l) => Some(l),
            _ => None,
        })
        .collect()
}

fn orch(e: &mut Engine, o: OrchEvent) -> Vec<Effect> {
    e.apply(Input::Orch(o))
}

fn cmd(e: &mut Engine, c: Command) -> Vec<Effect> {
    e.apply(Input::Command(c))
}

fn plan_goal(e: &mut Engine, project: &str, goal: &str) -> Vec<Effect> {
    cmd(
        e,
        Command::PlanGoal {
            project: project.into(),
            goal: goal.into(),
            at: t("09:00:00"),
        },
    )
}

fn request(fx: &[Effect]) -> PlanRequest {
    jobs(fx)
        .into_iter()
        .find_map(|j| match j {
            Job::Plan(r) => Some(r),
            _ => None,
        })
        .expect("a Job::Plan")
}

fn review(s: &Snapshot) -> (AlertId, PlanId, u32, Vec<String>) {
    s.alerts
        .iter()
        .filter(|a| a.is_open())
        .find_map(|a| match &a.kind {
            AlertKind::PlanReview {
                plan,
                revision,
                errors,
            } => Some((a.id.clone(), *plan, *revision, errors.clone())),
            _ => None,
        })
        .expect("an open PlanReview")
}

/// Ticks to 09:00, asks for a plan and drafts `steps`: (plan, review alert).
fn draft(e: &mut Engine, steps: Vec<PlanStep>) -> (PlanId, AlertId) {
    tick(e, t("09:00:00"));
    let req = request(&plan_goal(e, "proj", "Ship the parser"));
    orch(e, OrchEvent::PlanDrafted { req: req.id, steps });
    let (alert, plan, _, _) = review(&e.snapshot());
    (plan, alert)
}

fn answer(e: &mut Engine, alert: &AlertId, choice: Choice) -> (AnswerOutcome, Vec<Effect>) {
    e.answer(
        Answer {
            alert_id: alert.clone(),
            choice,
            origin: Origin::Local,
        },
        t("09:05:00"),
    )
}

/// Drafts and approves `steps`; returns the plan and the approval's effects.
fn approved(e: &mut Engine, steps: Vec<PlanStep>) -> (PlanId, Vec<Effect>) {
    let (plan, alert) = draft(e, steps);
    let (out, fx) = answer(e, &alert, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    (plan, fx)
}

fn station<'a>(s: &'a Snapshot, step: &str) -> &'a Station {
    s.stations
        .values()
        .find(|st| st.plan.as_ref().is_some_and(|(_, id)| id == step))
        .unwrap_or_else(|| panic!("no planned station {step}"))
}

fn sid(e: &Engine, step: &str) -> StationId {
    station(&e.snapshot(), step).id
}

fn status(e: &Engine, step: &str) -> StationStatus {
    station(&e.snapshot(), step).status
}

fn agents(s: &Snapshot) -> Vec<&Train> {
    s.trains
        .values()
        .filter(|t| t.session.0.starts_with("pelhaim-plan:"))
        .collect()
}

fn agent_for<'a>(s: &'a Snapshot, branch_leaf: &str) -> &'a Train {
    agents(s)
        .into_iter()
        .find(|t| t.session.0.contains(branch_leaf))
        .unwrap_or_else(|| panic!("no agent for {branch_leaf}"))
}

fn ready(e: &mut Engine, step: &str) -> Vec<Effect> {
    let station = sid(e, step);
    orch(
        e,
        OrchEvent::WorktreeReady {
            station,
            path: PathBuf::from(format!("/wt/proj/{step}")),
            refs: RefSnapshot::default(),
        },
    )
}

/// Declared complete at `at` and every check passes (testkit `finish_station`).
fn finish(e: &mut Engine, step: &str, at: Ts) -> Vec<Effect> {
    let station = sid(e, step);
    finish_station(e, station, at)
}

fn line<'a>(s: &'a Snapshot, key: &LineKey) -> &'a pelhaim_core::LineView {
    s.lines.iter().find(|l| &l.key == key).expect("line")
}

fn failures(s: &Snapshot) -> Vec<(LineKey, String)> {
    s.alerts
        .iter()
        .filter(|a| a.is_open())
        .filter_map(|a| match &a.kind {
            AlertKind::Failure { reason } => Some((a.line.clone(), reason.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn plan_goal_emits_job_and_no_train() {
    let mut e = eng();
    let fx = plan_goal(&mut e, "proj", "Ship the parser");
    let req = request(&fx);
    assert_eq!(req.project, "proj");
    assert_eq!(req.goal, "Ship the parser");
    assert_eq!(req.revise, None);
    let s = e.snapshot();
    assert!(s.trains.is_empty(), "owner A: the planner gets no train");
    assert_eq!(s.lines[0].key, LineKey::Dispatch);
    assert_eq!(s.lines[0].running, 1);
    assert!(s.lines[0].active);
    assert!(s.lines[0].tracks.is_empty());

    orch(
        &mut e,
        OrchEvent::PlanDrafted {
            req: req.id,
            steps: plan4(),
        },
    );
    let s = e.snapshot();
    assert_eq!(s.lines[0].running, 0, "the planner is no longer in flight");
    assert!(!s.lines[0].active);
}

/// Owner, 2026-12-21: a planner killed at `planner_timeout` fails its request, so DISPATCH
/// stops counting it and a Failure says why.
#[test]
fn failed_planner_stops_counting_on_dispatch() {
    let mut e = eng();
    let req = request(&plan_goal(&mut e, "proj", "Ship the parser"));
    assert_eq!(e.snapshot().lines[0].running, 1);

    orch(
        &mut e,
        OrchEvent::PlannerFailed {
            req: req.id,
            reason: "timed out after 10m".into(),
        },
    );
    let s = e.snapshot();
    assert_eq!(s.lines[0].running, 0);
    assert!(!s.lines[0].active);
    let failure = s
        .alerts
        .iter()
        .find_map(|a| match &a.kind {
            AlertKind::Failure { reason } if a.is_open() => Some(reason.clone()),
            _ => None,
        })
        .expect("a Failure");
    assert_eq!(failure, "The planner failed: timed out after 10m");
}

#[test]
fn launched_trains_do_not_count_on_dispatch() {
    let mut e = eng();
    approved(&mut e, plan4());
    ready(&mut e, "a");
    let s = e.snapshot();
    assert_eq!(agents(&s).len(), 1);
    assert_eq!(agents(&s)[0].state, TrainState::Working);
    assert_eq!(s.lines[0].running, 0, "owner F3: planners in flight only");
    assert!(!s.lines[0].active);
    assert!(line(&s, &proj()).active);
}

#[test]
fn plan_goal_on_auto_line_fails_with_fix() {
    let mut e = eng_with(|c| {
        c.projects.push(pelhaim_core::ProjectCfg {
            slug: "nopath".into(),
            name: "NOPATH".into(),
            order: 9,
            path: None,
            color: None,
        })
    });
    let k = SessionKey::claude("R1");
    e.apply(ev(Event::SessionDiscovered {
        key: k.clone(),
        tool: Tool::Claude,
        parent: None,
        path: PathBuf::from("/fixtures/R1.jsonl"),
        cwd: Some("/src/other".into()),
        repo: Some(RepoRef {
            name: "other".into(),
            root: PathBuf::from("/src/other"),
        }),
        version: None,
        started: t("08:00:00"),
    }));
    tag(&mut e, &k, "Tidy up");
    assert!(
        e.snapshot()
            .lines
            .iter()
            .any(|l| l.key == LineKey::Project("other".into())),
        "the auto line exists"
    );

    let fx = plan_goal(&mut e, "other", "Do a thing");
    assert!(jobs(&fx).is_empty());
    let f = failures(&e.snapshot());
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].0, LineKey::Dispatch);
    assert!(f[0].1.contains("add one with path"), "{}", f[0].1);

    let fx = plan_goal(&mut e, "nopath", "Do a thing");
    assert!(jobs(&fx).is_empty());
    assert!(
        failures(&e.snapshot())
            .iter()
            .any(|(l, r)| *l == LineKey::Dispatch && r.contains("add its path")),
        "a configured project without a path names its own fix"
    );
    assert!(e.snapshot().plans.is_empty());
}

#[test]
fn planner_session_is_claimed() {
    let mut e = eng();
    let req = request(&plan_goal(&mut e, "proj", "Ship the parser"));
    let p = SessionKey::claude("P");
    orch(
        &mut e,
        OrchEvent::PlannerStarted {
            req: req.id,
            key: p.clone(),
        },
    );
    let before = e.dropped_events();
    discover_in(&mut e, &p, None, t("09:00:01"));
    tag(&mut e, &p, "pelhaim-project: dispatch\nPlan it");
    let a1 = SessionKey::claude_sub("P", "a1");
    discover_in(&mut e, &a1, Some(&p), t("09:00:02"));
    tool_open(&mut e, &a1, "c1", "Read", t("09:00:03"));
    turn_end(&mut e, &a1, None, t("09:00:04"));

    let s = e.snapshot();
    assert!(
        s.trains.is_empty(),
        "no train for the planner or its subagent"
    );
    assert!(s.alerts.is_empty(), "no UNSORTED assign alert");
    assert_eq!(e.dropped_events() - before, 5);
    assert_eq!(s.lines[0].running, 1);
}

#[test]
fn drafted_plan_raises_review_and_adds_planned_stations() {
    let mut e = eng();
    let (plan, alert) = draft(&mut e, plan4());
    let s = e.snapshot();
    let a = s.alerts.iter().find(|a| a.id == alert).unwrap();
    assert_eq!(a.train, None);
    assert_eq!(a.line, LineKey::Dispatch);
    assert!(a.answerable);
    let (_, p, revision, errors) = review(&s);
    assert_eq!((p, revision), (plan, 1));
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(s.plans[&plan].plan.status, PlanStatus::Draft);
    assert_eq!(s.plans[&plan].plan.revision, 1);

    let l = line(&s, &proj());
    assert_eq!(l.tracks.len(), 1, "one track, no train");
    assert!(l.active);
    assert!(s.trains.is_empty());
    let track = &s.tracks[&l.tracks[0]];
    let got: Vec<(String, StationStatus, Option<u32>)> = track
        .stations
        .iter()
        .map(|id| {
            let st = &s.stations[id];
            assert_eq!(st.plan.as_ref().unwrap().0, plan);
            (st.title.clone(), st.status, st.estimate_secs)
        })
        .collect();
    // a 1h, c 2h, b 3h, d 3h30 from now.
    assert_eq!(
        got,
        [
            (
                "Lay the groundwork".into(),
                StationStatus::Pending,
                Some(3600)
            ),
            (
                "Harden the input checks".into(),
                StationStatus::Pending,
                Some(3600)
            ),
            (
                "Build the parser".into(),
                StationStatus::Pending,
                Some(7200)
            ),
            (
                "Wire the pieces together".into(),
                StationStatus::Pending,
                Some(1800)
            ),
        ]
    );
    let etas = &s.plans[&plan].etas;
    assert_eq!(etas["a"], t("10:00:00"));
    assert_eq!(etas["c"], t("11:00:00"));
    assert_eq!(etas["b"], t("12:00:00"));
    assert_eq!(etas["d"], t("12:30:00"));
}

#[test]
fn derived_flags_added_and_listed() {
    let mut e = eng();
    let (plan, _) = draft(
        &mut e,
        vec![step("x", "Rotate the API token", &[], 1.0), {
            let mut s = step("y", "Rotate the API token", &["x"], 1.0);
            s.keyword_override = true;
            s
        }],
    );
    let v = &e.snapshot().plans[&plan];
    assert!(v.plan.steps[0].signoff.contains(&SignoffFlag::Security));
    assert_eq!(
        v.derived["x"],
        [(
            SignoffFlag::Security,
            FlagReason::SecurityKeyword("token".into())
        )]
    );
    assert!(v.plan.steps[1].signoff.is_empty(), "keyword_override");
    assert!(!v.derived.contains_key("y"));
    // c in plan4 has `security = true`: a field-derived flag is added too.
    let mut e = eng();
    let (plan, _) = draft(&mut e, plan4());
    let v = &e.snapshot().plans[&plan];
    assert_eq!(
        v.derived["c"],
        [(SignoffFlag::Security, FlagReason::SecurityField)]
    );
}

#[test]
fn invalid_draft_cannot_be_approved() {
    let mut e = eng();
    let (plan, alert) = draft(
        &mut e,
        vec![
            step("a", "Lay the groundwork", &[], 1.0),
            step("b", "Build the parser", &["zz"], 1.0),
        ],
    );
    let (_, _, _, errors) = review(&e.snapshot());
    assert_eq!(errors, ["step \"b\": depends on unknown step \"zz\""]);
    let (out, fx) = answer(&mut e, &alert, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::InvalidChoice);
    assert!(fx.is_empty());
    let s = e.snapshot();
    assert_eq!(s.plans[&plan].plan.status, PlanStatus::Draft);
    assert!(s.alerts.iter().any(|a| a.id == alert && a.is_open()));
    assert!(agents(&s).is_empty());
}

#[test]
fn approve_logs_decision_and_dispatches_root() {
    let mut e = eng();
    let (plan, alert) = draft(&mut e, plan4());
    let (out, fx) = answer(&mut e, &alert, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    let decisions: Vec<_> = fx
        .iter()
        .filter_map(|f| match f {
            Effect::Persist(OwnerEvent::DecisionLogged(d), _) => Some(d.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(decisions.len(), 1);
    let d = &decisions[0];
    assert_eq!(d.who, Who::Owner);
    assert_eq!(d.project, "proj");
    assert_eq!(d.title, "Plan approved: Ship the parser");
    assert_eq!(d.why, "4 steps, revision 1");
    assert_eq!(d.origin, Origin::Local);
    assert_eq!(d.source_alert, Some(alert.clone()));

    let s = e.snapshot();
    assert_eq!(s.plans[&plan].plan.status, PlanStatus::Running);
    assert_eq!(s.plans[&plan].approved_at, Some(t("09:05:00")));
    assert_eq!(status(&e, "a"), StationStatus::Ready);
    for later in ["b", "c", "d"] {
        assert_eq!(status(&e, later), StationStatus::Pending);
    }
    let a = agent_for(&s, "/a-").clone();
    assert_eq!(a.state, TrainState::Idle);
    assert_eq!(a.tag, pelhaim_core::TagResolution::Tagged("proj".into()));
    assert_eq!(a.parent, None);
    assert_eq!(s.tracks[&a.track].line, proj());
    let reqs = prepares(&fx);
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0],
        WorktreeReq {
            station: sid(&e, "a"),
            project: "proj".into(),
            branch: format!("pelhaim/proj/a-{}", a.number),
            path_leaf: format!("a-{}", a.number),
            base: "main".into(),
            merge: vec![],
        }
    );
    assert_eq!(
        a.session.0,
        format!("pelhaim-plan:{}/a-{}", plan.0, a.number)
    );
}

#[test]
fn approved_plan_shows_stations_and_clocks_before_any_agent() {
    let mut e = eng();
    let (plan, _) = approved(&mut e, plan4());
    let s = e.snapshot();
    let planned: Vec<&Station> = s.stations.values().filter(|st| st.plan.is_some()).collect();
    assert_eq!(planned.len(), 4);
    assert!(planned.iter().all(|st| st.eta.is_some()), "{planned:?}");
    let track = planned[0].track;
    assert!(planned.iter().all(|st| st.track == track), "one plan track");
    assert!(line(&s, &proj()).tracks.contains(&track));
    assert!(
        !s.trains.values().any(|t| t.track == track),
        "the plan track has no train"
    );
    assert_eq!(agents(&s).len(), 1, "only a has an agent");
    // Anchored at the approval (09:05): a 10:05, c 11:05, b 12:05, d 12:35.
    assert_eq!(station(&s, "d").eta, Some(t("12:35:00")));
    assert_eq!(s.plans[&plan].etas["d"], t("12:35:00"));
    assert_eq!(agents(&s)[0].projected_arrival, Some(t("12:35:00")));
}

#[test]
fn parallel_chains_fold_into_one_line_train() {
    let mut e = eng();
    approved(&mut e, plan4());
    ready(&mut e, "a");
    finish(&mut e, "a", t("10:00:00"));
    assert_eq!(status(&e, "b"), StationStatus::Ready);
    assert_eq!(status(&e, "c"), StationStatus::Ready);
    ready(&mut e, "b");
    ready(&mut e, "c");
    let s = e.snapshot();
    assert_eq!(status(&e, "b"), StationStatus::Active);
    assert_eq!(status(&e, "c"), StationStatus::Active);
    let working: Vec<&Train> = agents(&s)
        .into_iter()
        .filter(|t| t.state == TrainState::Working)
        .collect();
    assert_eq!(working.len(), 2, "b and c run as separate agents");
    let l = line(&s, &proj());
    for t in &working {
        assert_eq!(s.tracks[&t.track].line, proj());
        assert!(l.tracks.contains(&t.track));
    }
    assert_ne!(working[0].track, working[1].track);
    // The board folds them into one line train: crates/pelhaim-board/tests/plan_lines.rs.
}

#[test]
fn approving_superseded_revision_is_refused() {
    let mut e = eng();
    let (plan, old) = draft(&mut e, plan4());
    let fx = cmd(
        &mut e,
        Command::EditPlan {
            plan,
            at: t("09:01:00"),
        },
    );
    assert!(matches!(&jobs(&fx)[..], [Job::EditPlan(p)] if p.id == plan && p.revision == 1));
    let mut steps = plan4();
    steps[3].title = "Join the pieces".into();
    orch(
        &mut e,
        OrchEvent::PlanEdited {
            plan,
            revision: 1,
            steps,
        },
    );
    let (new, _, revision, _) = review(&e.snapshot());
    assert_eq!(revision, 2);
    assert_ne!(new, old);

    let (out, fx) = answer(&mut e, &old, Choice::Options(vec![0]));
    assert!(
        matches!(
            out,
            AnswerOutcome::UnknownAlert | AnswerOutcome::InvalidChoice
        ),
        "{out:?}"
    );
    assert!(prepares(&fx).is_empty());
    assert_eq!(e.snapshot().plans[&plan].plan.status, PlanStatus::Draft);

    // A stale edit (made against revision 1) changes nothing.
    orch(
        &mut e,
        OrchEvent::PlanEdited {
            plan,
            revision: 1,
            steps: plan4(),
        },
    );
    assert_eq!(e.snapshot().plans[&plan].plan.revision, 2);
    assert_eq!(station(&e.snapshot(), "d").title, "Join the pieces");

    let (out, fx) = answer(&mut e, &new, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(prepares(&fx).len(), 1);
}

#[test]
fn dependants_branch_off_predecessor() {
    let mut e = eng();
    approved(&mut e, plan4());
    ready(&mut e, "a");
    let fx = finish(&mut e, "a", t("10:00:00"));
    let reqs = prepares(&fx);
    assert_eq!(reqs.len(), 2);
    let a_branch = |s: &Snapshot| {
        let a = agent_for(s, "/a-");
        format!("pelhaim/proj/a-{}", a.number)
    };
    let s = e.snapshot();
    assert!(
        reqs.iter()
            .all(|r| r.base == a_branch(&s) && r.merge.is_empty())
    );
    let b = reqs
        .iter()
        .find(|r| r.branch.contains("/b-"))
        .unwrap()
        .branch
        .clone();
    let c = reqs
        .iter()
        .find(|r| r.branch.contains("/c-"))
        .unwrap()
        .branch
        .clone();
    ready(&mut e, "b");
    ready(&mut e, "c");
    finish(&mut e, "c", t("11:00:00"));
    let signoff = e
        .snapshot()
        .alerts
        .iter()
        .find(|a| matches!(a.kind, AlertKind::Signoff { .. }))
        .expect("c is a security step")
        .id
        .clone();
    let (_, fx) = answer(&mut e, &signoff, Choice::Options(vec![0]));
    assert_eq!(status(&e, "c"), StationStatus::Done);
    assert!(prepares(&fx).is_empty(), "d still waits on b");
    let fx = finish(&mut e, "b", t("12:00:00"));
    let reqs = prepares(&fx);
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].branch.starts_with("pelhaim/proj/d-"));
    assert_eq!(reqs[0].base, b, "the first effective dependency");
    assert_eq!(reqs[0].merge, [c]);
}

#[test]
fn max_concurrent_counts_ready_and_active() {
    let mut e = eng_with(|c| c.launch.as_mut().unwrap().max_concurrent = 1);
    let (_, fx) = approved(
        &mut e,
        vec![
            step("x", "First root", &[], 1.0),
            step("y", "Second root", &[], 1.0),
        ],
    );
    assert_eq!(prepares(&fx).len(), 1);
    assert_eq!(status(&e, "x"), StationStatus::Ready);
    assert_eq!(status(&e, "y"), StationStatus::Pending);
    let fx = tick(&mut e, t("09:06:00"));
    assert!(prepares(&fx).is_empty(), "Ready holds the slot");
    let fx = ready(&mut e, "x");
    assert!(prepares(&fx).is_empty(), "Active holds the slot");
    assert_eq!(status(&e, "y"), StationStatus::Pending);
    let fx = finish(&mut e, "x", t("10:00:00"));
    assert_eq!(prepares(&fx).len(), 1);
    assert_eq!(status(&e, "y"), StationStatus::Ready);
    assert_eq!(agents(&e.snapshot()).len(), 2);
}

#[test]
fn awaiting_signoff_does_not_release_dependants() {
    let mut e = eng();
    let mut steps = plan4();
    steps[0].signoff = vec![SignoffFlag::Decision];
    approved(&mut e, steps);
    ready(&mut e, "a");
    let fx = finish(&mut e, "a", t("10:00:00"));
    assert!(prepares(&fx).is_empty());
    assert_eq!(status(&e, "a"), StationStatus::AwaitingSignoff);
    assert_eq!(status(&e, "b"), StationStatus::Pending);
    assert_eq!(status(&e, "c"), StationStatus::Pending);
    let signoff = e
        .snapshot()
        .alerts
        .iter()
        .find(|a| matches!(a.kind, AlertKind::Signoff { .. }))
        .expect("a sign-off")
        .id
        .clone();
    let (out, fx) = answer(&mut e, &signoff, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(prepares(&fx).len(), 2);
}

#[test]
fn skipped_step_releases_dependants() {
    let mut e = eng();
    let mut steps = vec![
        step("a", "Lay the groundwork", &[], 1.0),
        step("b", "Build the parser", &["a"], 2.0),
        step("c", "Wire it up", &["b"], 1.0),
    ];
    steps[1].skip = true;
    let (plan, fx) = approved(&mut e, steps);
    let s = e.snapshot();
    assert_eq!(
        s.stations.values().filter(|st| st.plan.is_some()).count(),
        2,
        "no station for a skipped step"
    );
    assert!(!s.plans[&plan].etas.contains_key("b"));
    assert_eq!(prepares(&fx).len(), 1);
    ready(&mut e, "a");
    let fx = finish(&mut e, "a", t("10:00:00"));
    let reqs = prepares(&fx);
    assert_eq!(reqs.len(), 1, "c's only effective dependency is a");
    assert!(reqs[0].branch.starts_with("pelhaim/proj/c-"));
    assert!(reqs[0].base.starts_with("pelhaim/proj/a-"));

    // A skipped root leaves its dependant a root.
    let mut e = eng();
    let mut steps = vec![
        step("a", "Lay the groundwork", &[], 1.0),
        step("b", "Build the parser", &["a"], 2.0),
    ];
    steps[0].skip = true;
    let (_, fx) = approved(&mut e, steps);
    let reqs = prepares(&fx);
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].base, "main");
}

#[test]
fn retry_after_worktree_failure_uses_next_number() {
    let mut e = eng();
    let (_, fx) = approved(&mut e, plan4());
    let first = prepares(&fx)[0].branch.clone();
    let a = sid(&e, "a");
    let train = agent_for(&e.snapshot(), "/a-").id;
    orch(
        &mut e,
        OrchEvent::WorktreeFailed {
            station: a,
            reason: "branch exists".into(),
        },
    );
    let s = e.snapshot();
    assert_eq!(status(&e, "a"), StationStatus::Failed);
    assert_eq!(
        s.trains[&train].state,
        TrainState::Failed("branch exists".into())
    );
    let f = failures(&s);
    assert_eq!(f.len(), 1);
    assert!(f[0].1.contains("branch exists"), "{}", f[0].1);
    assert_eq!(f[0].0, proj());

    // Same minute: the number the failed attempt used is not given out again.
    let fx = cmd(
        &mut e,
        Command::RetryStation {
            station: a,
            at: t("09:06:00"),
        },
    );
    let reqs = prepares(&fx);
    assert_eq!(reqs.len(), 1);
    assert_ne!(reqs[0].branch, first);
    assert!(reqs[0].branch.starts_with("pelhaim/proj/a-"));
    let s = e.snapshot();
    assert_eq!(status(&e, "a"), StationStatus::Ready);
    assert_eq!(agents(&s).len(), 1, "the failed attempt's train is gone");
    assert!(failures(&s).is_empty(), "the failure alert expires");
    assert!(!s.trains.contains_key(&train));
}

#[test]
fn retry_table() {
    let retry = |e: &mut Engine, step: &str| {
        let station = sid(e, step);
        cmd(
            e,
            Command::RetryStation {
                station,
                at: t("10:30:00"),
            },
        )
    };

    // A station that has not failed is not retried.
    let mut e = eng();
    approved(&mut e, plan4());
    ready(&mut e, "a");
    assert!(jobs(&retry(&mut e, "a")).is_empty());
    assert!(jobs(&retry(&mut e, "b")).is_empty());

    // Conflict: the merge is retried in the same worktree.
    let mut e = eng();
    let (_, fx) = approved(
        &mut e,
        vec![
            step("x", "First root", &[], 1.0),
            step("y", "Second root", &[], 1.0),
            step("z", "Join them", &["x", "y"], 1.0),
        ],
    );
    assert_eq!(prepares(&fx).len(), 2);
    for s in ["x", "y"] {
        ready(&mut e, s);
        finish(&mut e, s, t("10:00:00"));
    }
    let z = sid(&e, "z");
    assert_eq!(status(&e, "z"), StationStatus::Ready);
    let fx = orch(
        &mut e,
        OrchEvent::MergeConflict {
            station: z,
            path: PathBuf::from("/wt/proj/z"),
            other: "pelhaim/proj/y-1".into(),
            files: vec!["src/lib.rs".into()],
        },
    );
    assert!(jobs(&fx).is_empty());
    assert_eq!(status(&e, "z"), StationStatus::Failed);
    let fx = retry(&mut e, "z");
    match &jobs(&fx)[..] {
        [Job::RetryMerge { req, path }] => {
            assert_eq!(req.station, z);
            assert!(req.branch.starts_with("pelhaim/proj/z-"));
            assert!(req.base.starts_with("pelhaim/proj/x-"));
            assert_eq!(req.merge.len(), 1);
            assert_eq!(path, &PathBuf::from("/wt/proj/z"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(status(&e, "z"), StationStatus::Ready);

    // Worktree and session: resumed in the same worktree.
    let mut e = eng();
    approved(&mut e, plan4());
    ready(&mut e, "a");
    let train = agent_for(&e.snapshot(), "/a-").id;
    let key = SessionKey::claude("S-a");
    orch(
        &mut e,
        OrchEvent::Launched {
            train,
            key: Some(key.clone()),
        },
    );
    orch(
        &mut e,
        OrchEvent::Exited {
            train,
            code: Some(1),
        },
    );
    assert_eq!(status(&e, "a"), StationStatus::Failed);
    let fx = retry(&mut e, "a");
    let l = launches(&fx);
    assert_eq!(l.len(), 1, "{fx:?}");
    assert_eq!(l[0].resume, Some(key));
    assert_eq!(l[0].worktree, PathBuf::from("/wt/proj/a"));
    assert_eq!(l[0].train, train);
    assert!(prepares(&fx).is_empty());
    assert_eq!(status(&e, "a"), StationStatus::Active);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Working);

    // Worktree, no session yet: a fresh launch in the same worktree.
    let mut e = eng();
    approved(&mut e, plan4());
    ready(&mut e, "a");
    let train = agent_for(&e.snapshot(), "/a-").id;
    orch(&mut e, OrchEvent::Exited { train, code: None });
    assert_eq!(status(&e, "a"), StationStatus::Failed);
    let fx = retry(&mut e, "a");
    let l = launches(&fx);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].resume, None);
    assert_eq!(l[0].worktree, PathBuf::from("/wt/proj/a"));
    assert!(prepares(&fx).is_empty());

    // No worktree: back to Pending, so it dispatches afresh.
    let mut e = eng();
    approved(&mut e, plan4());
    let a = sid(&e, "a");
    orch(
        &mut e,
        OrchEvent::WorktreeFailed {
            station: a,
            reason: "path exists".into(),
        },
    );
    let fx = retry(&mut e, "a");
    assert!(launches(&fx).is_empty());
    assert_eq!(prepares(&fx).len(), 1);
}

#[test]
fn fold_keeps_non_done_plan_stations() {
    let mut e = eng();
    let ids = ["s1", "s2", "s3", "s4", "s5", "s6", "s7"];
    let steps: Vec<PlanStep> = ids
        .iter()
        .enumerate()
        .map(|(i, id)| {
            let deps: Vec<&str> = if i == 0 { vec![] } else { vec![ids[i - 1]] };
            step(id, &format!("Part {}", i + 1), &deps, 1.0)
        })
        .collect();
    let (plan, alert) = draft(&mut e, steps);
    let track_len = |e: &Engine| {
        let s = e.snapshot();
        let tr = station(&s, "s7").track;
        (s.tracks[&tr].stations.len(), s.tracks[&tr].folded)
    };
    assert_eq!(track_len(&e), (7, 0), "max_stations 5, nothing Done");
    answer(&mut e, &alert, Choice::Options(vec![0]));
    assert_eq!(track_len(&e), (7, 0));
    for (i, id) in ids[..2].iter().enumerate() {
        ready(&mut e, id);
        finish(&mut e, id, t(&format!("1{i}:00:00")));
    }
    assert_eq!(track_len(&e), (5, 2), "only leading Done stations fold");
    let s = e.snapshot();
    for id in &ids[2..] {
        let st = station(&s, id);
        assert_ne!(st.status, StationStatus::Done);
    }
    assert_eq!(status(&e, "s3"), StationStatus::Ready);
    // Folded stations still count as Done for the scheduler.
    assert_eq!(s.plans[&plan].plan.steps.len(), 7);
}

#[test]
fn launch_one_single_step_and_estimate() {
    let mut e = eng();
    tick(&mut e, t("09:00:00"));
    let fx = cmd(
        &mut e,
        Command::LaunchOne {
            project: "proj".into(),
            tool: Tool::Codex,
            prompt: "pelhaim-project: proj\nFix the flaky retry test in the scheduler module"
                .into(),
            estimate_secs: None,
            at: t("09:00:00"),
        },
    );
    let decision = fx
        .iter()
        .find_map(|f| match f {
            Effect::Persist(OwnerEvent::DecisionLogged(d), _) => Some(d.clone()),
            _ => None,
        })
        .expect("a decision row");
    let title = "Fix the flaky retry test in the…";
    assert_eq!(decision.title, format!("Launched one train: {title}"));
    assert_eq!(decision.why, "pelhaim launch");
    assert_eq!(decision.who, Who::Owner);
    let s = e.snapshot();
    let (_, view) = s.plans.iter().next().unwrap();
    assert_eq!(view.plan.status, PlanStatus::Running);
    assert_eq!(view.plan.steps.len(), 1);
    let st = &view.plan.steps[0];
    assert_eq!(st.id, "task");
    assert_eq!(st.title, title);
    assert_eq!(st.tool, Tool::Codex);
    assert_eq!(st.estimate_hours, None);
    assert_eq!(
        st.acceptance,
        [pelhaim_core::Check::Command {
            argv: vec!["cargo".into(), "test".into()]
        }]
    );
    assert!(st.detail.contains("Fix the flaky retry test"));
    assert_eq!(prepares(&fx).len(), 1);
    ready(&mut e, "task");
    let s = e.snapshot();
    assert_eq!(station(&s, "task").eta, None, "no estimate, no clock");
    assert_eq!(agents(&s)[0].projected_arrival, None);

    let mut e = eng();
    tick(&mut e, t("09:00:00"));
    cmd(
        &mut e,
        Command::LaunchOne {
            project: "proj".into(),
            tool: Tool::Claude,
            prompt: "Tidy the docs".into(),
            estimate_secs: Some(7200),
            at: t("09:00:00"),
        },
    );
    tick(&mut e, t("09:10:00"));
    ready(&mut e, "task");
    let s = e.snapshot();
    let st = station(&s, "task");
    assert_eq!(st.estimate_secs, Some(7200));
    assert_eq!(st.started, t("09:10:00"));
    assert_eq!(st.eta, Some(t("11:10:00")));

    // An invalid one-step plan never departs.
    let mut e = eng();
    let fx = cmd(
        &mut e,
        Command::LaunchOne {
            project: "proj".into(),
            tool: Tool::Claude,
            prompt: "Tidy the docs".into(),
            estimate_secs: Some(200 * 3600),
            at: t("09:00:00"),
        },
    );
    assert!(jobs(&fx).is_empty());
    assert!(e.snapshot().plans.is_empty());
    assert_eq!(failures(&e.snapshot()).len(), 1);
}

#[test]
fn etas_use_learned_factor() {
    let timings = (0..5)
        .map(|i| StationTiming {
            key: format!("k{i}"),
            project: Some("proj".into()),
            estimate_secs: 600,
            actual_secs: 1200,
        })
        .collect();
    let mut e = Engine::new(
        launch_cfg(&["proj"]),
        RestoredState {
            timings,
            ..RestoredState::default()
        },
    );
    approved(&mut e, plan4());
    tick(&mut e, t("09:30:00"));
    ready(&mut e, "a");
    let s = e.snapshot();
    let a = station(&s, "a");
    assert_eq!(a.status, StationStatus::Active);
    assert_eq!(a.started, t("09:30:00"));
    assert_eq!(a.eta, Some(t("11:30:00")), "1h × 2.0");
    // b 4h, c 2h, d 1h after a: d lands at 11:30 + 4h + 1h.
    let view = s.plans.values().next().unwrap();
    assert_eq!(view.factor, 2.0);
    assert_eq!(view.etas["b"], t("15:30:00"));
    assert_eq!(view.etas["c"], t("13:30:00"));
    assert_eq!(view.etas["d"], t("16:30:00"));
    assert_eq!(station(&s, "d").eta, Some(t("16:30:00")));
    assert_eq!(agents(&s)[0].projected_arrival, Some(t("16:30:00")));

    // Overdue Active: the projection moves with now, the Active eta does not.
    tick(&mut e, t("12:00:00"));
    let s = e.snapshot();
    assert_eq!(station(&s, "a").eta, Some(t("11:30:00")));
    assert!(station(&s, "a").overdue(s.now));
    assert_eq!(s.plans.values().next().unwrap().etas["d"], t("17:00:00"));
}

#[test]
fn edit_invalid_raises_failure_with_lines() {
    let mut e = eng();
    let (plan, alert) = draft(&mut e, plan4());
    orch(
        &mut e,
        OrchEvent::PlanEditInvalid {
            plan,
            errors: vec![
                (Some(12), "estimate_hours must be a number".into()),
                (None, "the plan has no steps".into()),
            ],
        },
    );
    let s = e.snapshot();
    let f = failures(&s);
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].0, LineKey::Dispatch);
    assert!(
        f[0].1.contains("line 12: estimate_hours must be a number"),
        "{}",
        f[0].1
    );
    assert!(f[0].1.contains("the plan has no steps"));
    assert!(
        s.alerts.iter().any(|a| a.id == alert && a.is_open()),
        "the review stays"
    );
    assert_eq!(s.plans[&plan].plan.revision, 1);
}

#[test]
fn edit_bumps_revision_and_re_reviews() {
    let mut e = eng();
    let (plan, old) = draft(&mut e, plan4());
    let mut steps = plan4();
    steps.pop();
    steps.push(step("e", "Rotate the API token", &["b"], 1.0));
    orch(
        &mut e,
        OrchEvent::PlanEdited {
            plan,
            revision: 1,
            steps,
        },
    );
    let s = e.snapshot();
    assert!(
        !s.alerts.iter().any(|a| a.id == old),
        "the old review expires"
    );
    let (_, p, revision, errors) = review(&s);
    assert_eq!((p, revision), (plan, 2));
    assert!(errors.is_empty());
    let v = &s.plans[&plan];
    assert!(v.derived.contains_key("e"), "flags re-derived on edit");
    assert!(v.derived.contains_key("c"), "earlier derived marks survive");
    let titles: Vec<&str> = s
        .stations
        .values()
        .filter(|st| st.plan.is_some())
        .map(|st| st.title.as_str())
        .collect();
    assert_eq!(titles.len(), 4);
    assert!(titles.contains(&"Rotate the API token"));
    assert!(!titles.contains(&"Wire the pieces together"));
    assert_eq!(line(&s, &proj()).tracks.len(), 1);
}

#[test]
fn discard_and_revise_from_the_review() {
    let mut e = eng();
    let (plan, alert) = draft(&mut e, plan4());
    let (out, fx) = answer(&mut e, &alert, Choice::Text("Split b in two".into()));
    assert_eq!(out, AnswerOutcome::Accepted);
    let req = request(&fx);
    assert_eq!(
        req.revise.map(|(draft, feedback)| (draft.id, feedback)),
        Some((plan, "Split b in two".into()))
    );
    assert_eq!(e.snapshot().lines[0].running, 1);
    orch(
        &mut e,
        OrchEvent::PlanDrafted {
            req: req.id,
            steps: plan4(),
        },
    );
    let (alert, p, revision, _) = review(&e.snapshot());
    assert_eq!((p, revision), (plan, 2), "a revision, not a new plan");
    assert_eq!(e.snapshot().plans.len(), 1);

    let (out, _) = answer(&mut e, &alert, Choice::Options(vec![1]));
    assert_eq!(out, AnswerOutcome::Accepted);
    let s = e.snapshot();
    assert_eq!(s.plans[&plan].plan.status, PlanStatus::Abandoned);
    assert!(s.stations.values().all(|st| st.plan.is_none()));
    assert!(line(&s, &proj()).tracks.is_empty());
    assert!(!line(&s, &proj()).active);
}

#[test]
fn plan_done_when_all_stations_done() {
    let mut e = eng();
    let mut steps = vec![
        step("a", "Lay the groundwork", &[], 1.0),
        step("b", "Build the parser", &["a"], 2.0),
    ];
    steps[1].skip = true;
    let (plan, _) = approved(&mut e, steps);
    ready(&mut e, "a");
    finish(&mut e, "a", t("10:00:00"));
    let s = e.snapshot();
    assert_eq!(s.plans[&plan].plan.status, PlanStatus::Done);
    assert_eq!(agents(&s)[0].state, TrainState::Done);
}

fn invalid_edit(e: &mut Engine, plan: PlanId) {
    orch(
        e,
        OrchEvent::PlanEditInvalid {
            plan,
            errors: vec![(Some(3), "estimate_hours must be a number".into())],
        },
    );
    assert_eq!(failures(&e.snapshot()).len(), 1);
}

/// Live run 2026-12-21: a valid save after an invalid one left "Plan edit not applied"
/// open. A valid save, an approval or a discard closes it.
#[test]
fn plan_edit_failure_closes_on_valid_save_approve_or_discard() {
    let mut e = eng();
    let (plan, _) = draft(&mut e, plan4());
    invalid_edit(&mut e, plan);
    orch(
        &mut e,
        OrchEvent::PlanEdited {
            plan,
            revision: 1,
            steps: plan4(),
        },
    );
    assert!(failures(&e.snapshot()).is_empty(), "a valid save closes it");

    invalid_edit(&mut e, plan);
    let alert = e
        .snapshot()
        .alerts
        .iter()
        .find(|a| a.is_open() && matches!(a.kind, AlertKind::PlanReview { .. }))
        .unwrap()
        .id
        .clone();
    assert_eq!(
        answer(&mut e, &alert, Choice::Options(vec![0])).0,
        AnswerOutcome::Accepted
    );
    assert!(failures(&e.snapshot()).is_empty(), "approving closes it");

    let mut e = eng();
    let (plan, alert) = draft(&mut e, plan4());
    invalid_edit(&mut e, plan);
    assert_eq!(
        answer(&mut e, &alert, Choice::Options(vec![1])).0,
        AnswerOutcome::Accepted
    );
    assert!(failures(&e.snapshot()).is_empty(), "discarding closes it");
}

#[test]
fn snapshot_lists_running_planners_until_they_end() {
    let mut e = eng();
    tick(&mut e, t("09:00:00"));
    let req = request(&plan_goal(&mut e, "proj", "Ship the parser"));
    assert_eq!(
        e.snapshot().planning,
        [pelhaim_core::Planning {
            id: req.id,
            project: "proj".into(),
            goal: "Ship the parser".into(),
            revising: false,
        }]
    );
    orch(
        &mut e,
        OrchEvent::PlannerFailed {
            req: req.id,
            reason: "timed out after 10m".into(),
        },
    );
    assert!(e.snapshot().planning.is_empty());
}
