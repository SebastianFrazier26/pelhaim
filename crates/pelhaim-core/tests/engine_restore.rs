use std::collections::BTreeMap;
use std::path::PathBuf;

use pelhaim_core::testkit::*;
use pelhaim_core::{
    AlertKind, Answer, AnswerOutcome, Choice, Command, Effect, Engine, EngineConfig, Event, Input,
    Job, LineKey, OrchEvent, Origin, OwnerEvent, PlanId, PlanStatus, PlanStep, RefSnapshot,
    RepoRef, RestoredPlan, RestoredState, RestoredStation, SessionKey, Signal, SignoffFlag,
    Snapshot, StationId, StationStatus, TagParse, TrainState, Ts,
};

fn t(hms: &str) -> Ts {
    ts(&format!("2026-12-17T{hms}Z"))
}

fn cfg() -> EngineConfig {
    launch_cfg(&["proj"])
}

/// An engine plus every effect it produced, so a test can restart from what it persisted.
struct Run {
    e: Engine,
    fx: Vec<Effect>,
}

impl Run {
    fn new(restored: RestoredState) -> Run {
        Run {
            e: Engine::new(cfg(), restored),
            fx: Vec::new(),
        }
    }

    fn apply(&mut self, i: Input) -> Vec<Effect> {
        let fx = self.e.apply(i);
        self.fx.extend(fx.clone());
        fx
    }

    fn orch(&mut self, o: OrchEvent) -> Vec<Effect> {
        self.apply(Input::Orch(o))
    }

    fn cmd(&mut self, c: Command) -> Vec<Effect> {
        self.apply(Input::Command(c))
    }

    fn tick(&mut self, at: Ts) -> Vec<Effect> {
        self.apply(Input::Tick(at))
    }

    fn answer(&mut self, alert: &pelhaim_core::AlertId, choice: Choice, at: Ts) -> AnswerOutcome {
        let (out, fx) = self.e.answer(
            Answer {
                alert_id: alert.clone(),
                choice,
                origin: Origin::Local,
            },
            at,
        );
        self.fx.extend(fx);
        out
    }

    fn finish(&mut self, station: StationId, at: Ts) {
        let fx = finish_station(&mut self.e, station, at);
        self.fx.extend(fx);
    }

    /// What the store would load: the latest save of every plan and station row.
    fn persisted(&self) -> RestoredState {
        let mut plans: BTreeMap<PlanId, RestoredPlan> = BTreeMap::new();
        let mut timings = Vec::new();
        let mut decisions = Vec::new();
        for f in &self.fx {
            let Effect::Persist(ev, _) = f else { continue };
            match ev.clone() {
                OwnerEvent::PlanSaved(p) => {
                    let row = plans.entry(p.plan.id).or_insert_with(|| RestoredPlan {
                        plan: p.plan.clone(),
                        approved_at: None,
                        stations: Vec::new(),
                        prs_opened: BTreeMap::new(),
                        prs_declined: Vec::new(),
                        pushed: Vec::new(),
                    });
                    row.plan = p.plan;
                    row.approved_at = p.approved_at;
                    row.prs_opened = p.prs_opened;
                    row.prs_declined = p.prs_declined;
                }
                OwnerEvent::StationChanged {
                    plan,
                    step,
                    status,
                    branch,
                    base,
                    session,
                    worktree,
                    attempts,
                    train_number,
                    refs,
                    conflict,
                    taken_over,
                } => {
                    let row = RestoredStation {
                        step: step.clone(),
                        status,
                        branch,
                        base,
                        session,
                        worktree,
                        attempts,
                        train_number,
                        refs,
                        conflict,
                        taken_over,
                    };
                    let stations = &mut plans.get_mut(&plan).expect("plan saved first").stations;
                    match stations.iter_mut().find(|s| s.step == step) {
                        Some(s) => *s = row,
                        None => stations.push(row),
                    }
                }
                OwnerEvent::BranchPushed(h) => {
                    let pushed = &mut plans.get_mut(&h.plan).expect("plan saved first").pushed;
                    pushed.retain(|p| (&p.alert_key, &p.branch) != (&h.alert_key, &h.branch));
                    pushed.push(h);
                }
                OwnerEvent::StationTimed(t) => timings.push(t),
                OwnerEvent::DecisionLogged(d) => decisions.push(d),
                _ => {}
            }
        }
        RestoredState {
            timings,
            decisions,
            plans: plans.into_values().collect(),
            ..RestoredState::default()
        }
    }

    fn restart(&self) -> Run {
        Run::new(self.persisted())
    }
}

/// Review captures (a restart recaptures closed steps) are left out: `engine_review.rs`
/// covers them.
fn jobs(fx: &[Effect]) -> Vec<Job> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Job(Job::CaptureReview { .. }) => None,
            Effect::Job(j) => Some(j.clone()),
            _ => None,
        })
        .collect()
}

fn station_of(s: &Snapshot, step: &str) -> StationId {
    s.stations
        .values()
        .find(|st| st.plan.as_ref().is_some_and(|(_, id)| id == step))
        .unwrap_or_else(|| panic!("no planned station {step}"))
        .id
}

fn status(e: &Engine, step: &str) -> StationStatus {
    let s = e.snapshot();
    s.stations[&station_of(&s, step)].status
}

fn agent_of(s: &Snapshot, step: &str) -> pelhaim_core::Train {
    s.trains
        .values()
        .find(|t| {
            t.worktree
                .as_ref()
                .is_some_and(|w| w.branch.contains(&format!("/{step}-")))
                || t.session.0.contains(&format!("/{step}-"))
        })
        .unwrap_or_else(|| panic!("no agent for {step}"))
        .clone()
}

fn agent_by_session(s: &Snapshot, key: &SessionKey) -> pelhaim_core::Train {
    s.trains
        .values()
        .find(|t| &t.session == key)
        .unwrap_or_else(|| panic!("no train for {}", key.0))
        .clone()
}

fn ready(r: &mut Run, step: &str) {
    let station = station_of(&r.e.snapshot(), step);
    r.orch(OrchEvent::WorktreeReady {
        station,
        path: PathBuf::from(format!("/wt/proj/{step}")),
        refs: RefSnapshot {
            refs: BTreeMap::from([("refs/heads/main".into(), "c0ffee".into())]),
            root_status: String::new(),
        },
    });
}

fn launched(r: &mut Run, step: &str, key: SessionKey) {
    let train = agent_of(&r.e.snapshot(), step).id;
    r.orch(OrchEvent::Launched {
        train,
        key: Some(key),
    });
}

fn draft(r: &mut Run, steps: Vec<PlanStep>) -> pelhaim_core::AlertId {
    r.tick(t("09:00:00"));
    let fx = r.cmd(Command::PlanGoal {
        project: "proj".into(),
        goal: "Ship the parser".into(),
        at: t("09:00:00"),
    });
    let req = jobs(&fx)
        .into_iter()
        .find_map(|j| match j {
            Job::Plan(r) => Some(r.id),
            _ => None,
        })
        .unwrap();
    r.orch(OrchEvent::PlanDrafted { req, steps });
    review_alert(&r.e.snapshot())
}

fn review_alert(s: &Snapshot) -> pelhaim_core::AlertId {
    s.alerts
        .iter()
        .find(|a| a.is_open() && matches!(a.kind, AlertKind::PlanReview { .. }))
        .expect("an open plan review")
        .id
        .clone()
}

fn approve(r: &mut Run, steps: Vec<PlanStep>) {
    let alert = draft(r, steps);
    assert_eq!(
        r.answer(&alert, Choice::Options(vec![0]), t("09:05:00")),
        AnswerOutcome::Accepted
    );
}

fn failure_text(s: &Snapshot, station: StationId) -> Option<String> {
    s.alerts.iter().find_map(|a| match &a.kind {
        AlertKind::Failure { .. }
            if a.is_open() && a.id.0 == format!("station-failed:{}", station.0) =>
        {
            Some(format!("{:?}", a.kind))
        }
        _ => None,
    })
}

/// a, c and d are roots; b waits on a. a runs as `claude:S`, d reaches Checking,
/// c is still Ready (its worktree never came back).
fn mid_run() -> Run {
    let mut r = Run::new(RestoredState::default());
    approve(
        &mut r,
        vec![
            step("a", "Lay the groundwork", &[], 1.0),
            step("b", "Build the parser", &["a"], 2.0),
            step("c", "Write the docs", &[], 1.0),
            step("d", "Tidy the tests", &[], 1.0),
        ],
    );
    ready(&mut r, "a");
    launched(&mut r, "a", SessionKey::claude("S"));
    ready(&mut r, "d");
    launched(&mut r, "d", SessionKey::claude("D"));
    r.tick(t("09:30:00"));
    let d = agent_of(&r.e.snapshot(), "d").id;
    r.orch(OrchEvent::Signal {
        train: d,
        signal: Signal::StepComplete {
            station: "d".into(),
            summary: "Tidied.".into(),
            notes: None,
        },
    });
    assert_eq!(status(&r.e, "a"), StationStatus::Active);
    assert_eq!(status(&r.e, "c"), StationStatus::Ready);
    assert_eq!(status(&r.e, "d"), StationStatus::Checking);
    r
}

#[test]
fn restart_marks_active_stations_interrupted() {
    let before = mid_run();
    let old = before.e.snapshot();
    let (old_a, old_c) = (agent_of(&old, "a"), agent_of(&old, "c"));

    let mut r = before.restart();
    let s = r.e.snapshot();
    for step in ["a", "c", "d"] {
        let sid = station_of(&s, step);
        assert_eq!(s.stations[&sid].status, StationStatus::Failed, "{step}");
        let text = failure_text(&s, sid).unwrap_or_else(|| panic!("no failure for {step}"));
        assert!(text.contains("interrupted by restart"), "{text}");
    }
    assert_eq!(status(&r.e, "b"), StationStatus::Pending);
    let a = agent_of(&s, "a");
    assert_eq!(a.session, SessionKey::claude("S"));
    assert_eq!(a.number, old_a.number);
    assert!(matches!(a.state, TrainState::Failed(_)));
    assert_eq!(a.worktree, old_a.worktree);

    // Nothing departs on its own, and the interruption is persisted on the next input.
    let fx = r.tick(t("10:00:00"));
    assert!(jobs(&fx).is_empty(), "{:?}", jobs(&fx));
    assert!(fx.iter().any(|f| matches!(
        f,
        Effect::Persist(OwnerEvent::StationChanged { step, status: StationStatus::Failed, .. }, _)
            if step == "a"
    )));

    // F32: a worktree and a session resume in place; no worktree or branch is made.
    let a_station = station_of(&r.e.snapshot(), "a");
    let fx = r.cmd(Command::RetryStation {
        station: a_station,
        at: t("10:01:00"),
    });
    let js = jobs(&fx);
    assert_eq!(js.len(), 1, "{js:?}");
    let Job::Launch(spec) = &js[0] else {
        panic!("{js:?}")
    };
    assert_eq!(spec.resume, Some(SessionKey::claude("S")));
    assert_eq!(spec.worktree, PathBuf::from("/wt/proj/a"));
    assert_eq!(spec.train, a.id);
    assert_eq!(status(&r.e, "a"), StationStatus::Active);

    // A Checking station had its worktree too: resumed, and its refs are still verified.
    let d_station = station_of(&r.e.snapshot(), "d");
    let fx = r.cmd(Command::RetryStation {
        station: d_station,
        at: t("10:02:00"),
    });
    assert!(
        matches!(&jobs(&fx)[..], [Job::Launch(spec)] if spec.resume == Some(SessionKey::claude("D")))
    );
    let d = agent_of(&r.e.snapshot(), "d").id;
    let fx = r.orch(OrchEvent::Signal {
        train: d,
        signal: Signal::StepComplete {
            station: "d".into(),
            summary: "Tidied.".into(),
            notes: None,
        },
    });
    assert!(jobs(&fx).iter().any(|j| matches!(j, Job::VerifyRefs { before, .. } if before.refs.contains_key("refs/heads/main"))));

    // Ready at restart had no worktree: back to Pending, then a fresh number and branch.
    let c_station = station_of(&r.e.snapshot(), "c");
    let fx = r.cmd(Command::RetryStation {
        station: c_station,
        at: t("10:03:00"),
    });
    let prep = jobs(&fx)
        .into_iter()
        .find_map(|j| match j {
            Job::PrepareWorktree(req) => Some(req),
            _ => None,
        })
        .expect("c departs again");
    let old_branch = format!("pelhaim/proj/c-{}", old_c.number);
    assert_ne!(prep.branch, old_branch);
    assert!(prep.branch.starts_with("pelhaim/proj/c-"));
}

#[test]
fn restart_reclaims_sessions() {
    let mut r = mid_run().restart();
    let before = r.e.snapshot();
    let deduped = r.e.deduped_events();
    let key = SessionKey::claude("S");
    let at = t("10:00:00");
    // F24: observe finds the launched session again: in the project's worktree,
    // tagged, with the step's marker in its JSONL.
    for e in [
        Event::SessionDiscovered {
            key: key.clone(),
            tool: pelhaim_core::Tool::Claude,
            parent: None,
            path: PathBuf::from("/home/u/.claude/projects/wt/S.jsonl"),
            cwd: Some("/wt/proj/a".into()),
            repo: Some(RepoRef {
                name: "proj".into(),
                root: PathBuf::from("/repos/proj"),
            }),
            version: None,
            started: t("09:06:00"),
        },
        Event::SessionTag {
            key: key.clone(),
            tag: TagParse::Tagged("proj".into()),
        },
        Event::PromptStarted {
            key: key.clone(),
            title: "pelhaim-project: proj".into(),
            at,
        },
        Event::Milestone {
            key: key.clone(),
            name: "Lay the groundwork".into(),
            estimate_secs: Some(3600),
            at,
        },
    ] {
        r.apply(Input::Event(e));
    }
    let after = r.e.snapshot();
    assert_eq!(after.trains.len(), before.trains.len());
    assert_eq!(after.stations.len(), before.stations.len());
    assert_eq!(after.tracks.len(), before.tracks.len());
    assert!(r.e.deduped_events() > deduped);
    assert_eq!(
        after.trains.values().filter(|t| t.session == key).count(),
        1
    );
    let a = agent_by_session(&after, &key);
    assert_eq!(after.tracks[&a.track].line, LineKey::Project("proj".into()));
    assert!(after.tracks.values().all(|tr| tr.line != LineKey::Unsorted));
    // Still pelhaim's train, so Retry resumes it rather than observe taking it over.
    assert!(
        matches!(a.runtime, pelhaim_core::RuntimeRef::LaunchedClaude { ref session_id } if session_id == "S")
    );
}

#[test]
fn restart_keeps_done_and_reraises_signoff() {
    let mut r = Run::new(RestoredState::default());
    let mut b = step("b", "Build the parser", &["a"], 2.0);
    b.signoff = vec![SignoffFlag::Decision];
    approve(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0), b]);
    ready(&mut r, "a");
    launched(&mut r, "a", SessionKey::claude("A"));
    let a_station = station_of(&r.e.snapshot(), "a");
    r.finish(a_station, t("09:40:00"));
    assert_eq!(status(&r.e, "a"), StationStatus::Done);
    ready(&mut r, "b");
    launched(&mut r, "b", SessionKey::claude("B"));
    let b_station = station_of(&r.e.snapshot(), "b");
    r.finish(b_station, t("10:20:00"));
    assert_eq!(status(&r.e, "b"), StationStatus::AwaitingSignoff);
    let old_attempt =
        r.e.snapshot()
            .alerts
            .iter()
            .find_map(|a| match a.kind {
                AlertKind::Signoff { attempt, .. } => Some(attempt),
                _ => None,
            })
            .unwrap();
    assert_eq!(r.persisted().timings.len(), 1, "a's sample");

    let mut r = r.restart();
    let s = r.e.snapshot();
    assert_eq!(status(&r.e, "a"), StationStatus::Done);
    assert!(failure_text(&s, station_of(&s, "a")).is_none());
    assert_eq!(agent_of(&s, "a").state, TrainState::Done);
    assert_eq!(status(&r.e, "b"), StationStatus::AwaitingSignoff);
    let signoff = s
        .alerts
        .iter()
        .find(|a| a.is_open() && matches!(a.kind, AlertKind::Signoff { .. }))
        .expect("sign-off re-raised");
    let AlertKind::Signoff {
        attempt,
        checks,
        summary,
        ..
    } = &signoff.kind
    else {
        unreachable!()
    };
    assert_eq!(*attempt, old_attempt);
    assert!(
        !summary.contains("Done."),
        "the agent's summary is not kept"
    );
    assert!(!checks.is_empty());
    assert!(
        checks
            .iter()
            .all(|c| c.passed && c.output_tail == "from before restart")
    );
    assert_eq!(
        agent_of(&s, "b").state,
        TrainState::DoneAwaitingSignoff(signoff.id.clone())
    );

    let id = signoff.id.clone();
    assert_eq!(
        r.answer(&id, Choice::Options(vec![0]), t("10:30:00")),
        AnswerOutcome::Accepted
    );
    assert_eq!(status(&r.e, "b"), StationStatus::Done);
    // Its Active time before the restart is unknown, so no sample is recorded.
    assert!(
        !r.fx
            .iter()
            .any(|f| matches!(f, Effect::Persist(OwnerEvent::StationTimed(_), _)))
    );
}

#[test]
fn reject_after_restart_resumes_the_session() {
    let mut r = Run::new(RestoredState::default());
    let mut a = step("a", "Lay the groundwork", &[], 1.0);
    a.signoff = vec![SignoffFlag::Decision];
    approve(&mut r, vec![a]);
    ready(&mut r, "a");
    launched(&mut r, "a", SessionKey::claude("A"));
    let station = station_of(&r.e.snapshot(), "a");
    r.finish(station, t("09:40:00"));

    let mut r = r.restart();
    let id =
        r.e.snapshot()
            .alerts
            .iter()
            .find(|a| matches!(a.kind, AlertKind::Signoff { .. }))
            .unwrap()
            .id
            .clone();
    let start = r.fx.len();
    assert_eq!(
        r.answer(&id, Choice::Text("Add a test".into()), t("10:00:00")),
        AnswerOutcome::Accepted
    );
    let js = jobs(&r.fx[start..]);
    assert!(
        !js.iter().any(|j| matches!(j, Job::Send { .. })),
        "no process to send to: {js:?}"
    );
    let spec = js
        .iter()
        .find_map(|j| match j {
            Job::Launch(s) => Some(s.clone()),
            _ => None,
        })
        .expect("the session is resumed");
    assert_eq!(spec.resume, Some(SessionKey::claude("A")));
    assert_eq!(
        spec.feedback.as_deref(),
        Some("Owner rejected the step: Add a test")
    );
    assert_eq!(status(&r.e, "a"), StationStatus::Active);
}

#[test]
fn plan_ids_continue_after_restore() {
    let mut r = Run::new(RestoredState::default());
    approve(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    approve(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    let mut r = r.restart();
    assert_eq!(
        r.e.snapshot().plans.keys().copied().collect::<Vec<_>>(),
        vec![PlanId(1), PlanId(2)]
    );
    draft(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    assert!(r.e.snapshot().plans.contains_key(&PlanId(3)));
}

/// Owner 2026-12-21: a draft persists, and its review comes back after a restart.
#[test]
fn drafts_persist_and_their_review_returns_after_restart() {
    let mut r = Run::new(RestoredState::default());
    draft(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    let p = r.persisted();
    assert_eq!(p.plans.len(), 1);
    assert_eq!(p.plans[0].plan.status, PlanStatus::Draft);
    assert_eq!(p.plans[0].approved_at, None);
    assert!(
        p.plans[0].stations.is_empty(),
        "no station rows for a draft"
    );

    let mut back = r.restart();
    let s = back.e.snapshot();
    let review = review_alert(&s);
    assert_eq!(review.0, "plan:1:r1");
    assert_eq!(s.plans[&PlanId(1)].plan.status, PlanStatus::Draft);
    assert_eq!(status(&back.e, "a"), StationStatus::Pending);
    assert!(
        jobs(&back.tick(t("09:30:00"))).is_empty(),
        "nothing departs"
    );

    // The restored review answers as the original would have.
    assert_eq!(
        back.answer(&review, Choice::Options(vec![0]), t("09:31:00")),
        AnswerOutcome::Accepted
    );
    let p = back.persisted();
    assert_eq!(p.plans[0].plan.status, PlanStatus::Running);
    assert_eq!(p.plans[0].approved_at, Some(t("09:31:00")));
}

#[test]
fn discarded_drafts_do_not_come_back() {
    let mut r = Run::new(RestoredState::default());
    let review = draft(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    assert_eq!(
        r.answer(&review, Choice::Options(vec![1]), t("09:05:00")),
        AnswerOutcome::Accepted
    );
    assert_eq!(r.persisted().plans[0].plan.status, PlanStatus::Abandoned);
    let back = r.restart();
    let s = back.e.snapshot();
    assert!(
        !s.alerts
            .iter()
            .any(|a| a.is_open() && matches!(a.kind, AlertKind::PlanReview { .. }))
    );
    assert!(s.stations.is_empty());
}

#[test]
fn restored_draft_reraises_its_review() {
    let mut r = Run::new(RestoredState::default());
    draft(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    let plan = r.e.snapshot().plans.values().next().unwrap().plan.clone();
    let e = Engine::new(
        cfg(),
        RestoredState {
            plans: vec![RestoredPlan {
                plan: plan.clone(),
                approved_at: None,
                stations: Vec::new(),
                prs_opened: BTreeMap::new(),
                prs_declined: Vec::new(),
                pushed: Vec::new(),
            }],
            ..RestoredState::default()
        },
    );
    let s = e.snapshot();
    let review = review_alert(&s);
    assert_eq!(review.0, format!("plan:{}:r{}", plan.id.0, plan.revision));
    assert_eq!(status(&e, "a"), StationStatus::Pending);
}

#[test]
fn opened_prs_are_not_asked_again_after_restart() {
    let mut r = Run::new(RestoredState::default());
    approve(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    ready(&mut r, "a");
    launched(&mut r, "a", SessionKey::claude("A"));
    let station = station_of(&r.e.snapshot(), "a");
    r.finish(station, t("09:40:00"));
    let (key, prs) = jobs(&r.fx)
        .into_iter()
        .find_map(|j| match j {
            Job::FillPrs { alert_key, prs, .. } => Some((alert_key, prs)),
            _ => None,
        })
        .expect("PRs asked for");
    r.orch(OrchEvent::PrsFilled {
        alert_key: key.clone(),
        prs,
    });
    let alert = pelhaim_core::AlertId(key.clone());
    assert_eq!(
        r.answer(&alert, Choice::Options(vec![0]), t("09:50:00")),
        AnswerOutcome::Accepted
    );
    r.orch(OrchEvent::PrsOpened {
        alert: alert.clone(),
        urls: vec!["https://example.invalid/pr/1".into()],
    });

    let mut done = r.restart();
    assert_eq!(
        done.e.snapshot().plans[&PlanId(1)].plan.status,
        PlanStatus::Done
    );
    let fx = done.tick(t("10:00:00"));
    assert!(!jobs(&fx).iter().any(|j| matches!(j, Job::FillPrs { .. })));

    // Without the opened mark (and the pushed heads, which also mark it) the same Done plan
    // would be asked again.
    let mut p = r.persisted();
    p.plans[0].prs_opened.clear();
    p.plans[0].pushed.clear();
    let mut again = Run::new(p);
    let fx = again.tick(t("10:00:00"));
    assert!(jobs(&fx).iter().any(|j| matches!(j, Job::FillPrs { .. })));
}

#[test]
fn declined_prs_are_not_asked_again_after_restart() {
    let mut r = Run::new(RestoredState::default());
    approve(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    ready(&mut r, "a");
    launched(&mut r, "a", SessionKey::claude("A"));
    let station = station_of(&r.e.snapshot(), "a");
    r.finish(station, t("09:40:00"));
    let (key, prs) = jobs(&r.fx)
        .into_iter()
        .find_map(|j| match j {
            Job::FillPrs { alert_key, prs, .. } => Some((alert_key, prs)),
            _ => None,
        })
        .expect("PRs asked for");
    r.orch(OrchEvent::PrsFilled {
        alert_key: key.clone(),
        prs,
    });
    let alert = pelhaim_core::AlertId(key.clone());
    assert_eq!(
        r.answer(&alert, Choice::Options(vec![1]), t("09:50:00")),
        AnswerOutcome::Accepted
    );
    assert_eq!(r.persisted().plans[0].prs_declined, vec![key]);

    let mut again = r.restart();
    let fx = again.tick(t("10:00:00"));
    assert!(!jobs(&fx).iter().any(|j| matches!(j, Job::FillPrs { .. })));
}

fn taken_over_run() -> Run {
    let mut r = Run::new(RestoredState::default());
    approve(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    ready(&mut r, "a");
    launched(&mut r, "a", SessionKey::claude("S"));
    let train = agent_of(&r.e.snapshot(), "a").id;
    r.cmd(Command::TakeOver {
        train,
        force: false,
        at: t("09:20:00"),
    });
    r.orch(OrchEvent::TakenOver { train });
    r.tick(t("09:21:00"));
    r
}

/// Owner 2026-12-21: a station taken over before a restart comes back Detached, not
/// Failed, and observe follows its session; Retry asks for confirmation first.
#[test]
fn taken_over_station_comes_back_detached_and_retry_asks_first() {
    let before = taken_over_run();
    let rows = &before.persisted().plans[0].stations;
    assert!(rows.iter().any(|r| r.step == "a" && r.taken_over));

    let mut r = before.restart();
    let s = r.e.snapshot();
    let a = agent_by_session(&s, &SessionKey::claude("S"));
    assert_eq!(a.state, TrainState::Detached);
    assert_eq!(status(&r.e, "a"), StationStatus::Active);
    let station = station_of(&s, "a");
    assert!(failure_text(&s, station).is_none());

    // Observe follows the session into the same train, which stays Detached.
    let k = SessionKey::claude("S");
    let trains = s.trains.len();
    r.apply(Input::Event(Event::PromptStarted {
        key: k.clone(),
        title: "go on".into(),
        at: t("10:00:00"),
    }));
    let s = r.e.snapshot();
    assert_eq!(s.trains.len(), trains);
    assert_eq!(s.trains[&a.id].state, TrainState::Detached);
    assert_eq!(s.keep_awake.count, 1);
    assert_eq!(r.e.deduped_events(), 0);

    // Retry raises a confirmation and runs nothing yet.
    let fx = r.cmd(Command::RetryStation {
        station,
        at: t("10:01:00"),
    });
    assert!(jobs(&fx).is_empty(), "{:?}", jobs(&fx));
    let s = r.e.snapshot();
    let confirm = s
        .alerts
        .iter()
        .find(|al| al.is_open() && matches!(al.kind, AlertKind::ConfirmRetry { .. }))
        .expect("a confirmation")
        .clone();
    assert_eq!(confirm.train, Some(a.id));
    assert!(!confirm.kind.remote_answerable());
    assert_eq!(
        r.answer(&confirm.id, Choice::Options(vec![1]), t("10:01:30")),
        AnswerOutcome::InvalidChoice
    );
    let n = r.fx.len();
    assert_eq!(
        r.answer(&confirm.id, Choice::Options(vec![0]), t("10:02:00")),
        AnswerOutcome::Accepted
    );
    let js = jobs(&r.fx[n..]);
    let [Job::Launch(spec)] = js.as_slice() else {
        panic!("{js:?}")
    };
    assert_eq!(spec.resume, Some(k.clone()));
    assert_eq!(spec.train, a.id);
    let s = r.e.snapshot();
    assert_eq!(s.trains[&a.id].state, TrainState::Working);
    assert_eq!(status(&r.e, "a"), StationStatus::Active);
    assert!(r.fx[n..].iter().any(|f| matches!(
        f,
        Effect::Persist(OwnerEvent::StationChanged { step, taken_over: false, .. }, _)
            if step == "a"
    )));

    // Driven again: observe input for its session is deduped once more.
    r.apply(Input::Event(Event::Activity {
        key: k,
        at: t("10:03:00"),
    }));
    assert_eq!(r.e.deduped_events(), 1);
}

#[test]
fn a_plain_failed_station_retries_without_asking() {
    let before = mid_run();
    let mut r = before.restart();
    let station = station_of(&r.e.snapshot(), "a");
    let fx = r.cmd(Command::RetryStation {
        station,
        at: t("10:01:00"),
    });
    assert!(jobs(&fx).iter().any(|j| matches!(j, Job::Launch(_))));
    assert!(
        !r.e.snapshot()
            .alerts
            .iter()
            .any(|a| matches!(a.kind, AlertKind::ConfirmRetry { .. }))
    );
}

/// A restored train has no process: signing off its station stops nothing.
#[test]
fn restored_signoff_stops_no_process() {
    let mut r = Run::new(RestoredState::default());
    let mut a = step("a", "Lay the groundwork", &[], 1.0);
    a.signoff = vec![SignoffFlag::Decision];
    approve(&mut r, vec![a]);
    ready(&mut r, "a");
    launched(&mut r, "a", SessionKey::claude("A"));
    let station = station_of(&r.e.snapshot(), "a");
    r.finish(station, t("09:40:00"));
    assert_eq!(status(&r.e, "a"), StationStatus::AwaitingSignoff);

    let mut r = r.restart();
    let s = r.e.snapshot();
    let alert = s
        .alerts
        .iter()
        .find(|a| a.is_open() && matches!(a.kind, AlertKind::Signoff { .. }))
        .unwrap()
        .id
        .clone();
    let n = r.fx.len();
    assert_eq!(
        r.answer(&alert, Choice::Options(vec![0]), t("10:00:00")),
        AnswerOutcome::Accepted
    );
    assert_eq!(status(&r.e, "a"), StationStatus::Done);
    assert!(
        !jobs(&r.fx[n..])
            .iter()
            .any(|j| matches!(j, Job::EndProcess { .. }))
    );
}

#[test]
fn finished_plan_stations_come_back_done_after_restart() {
    let mut r = Run::new(RestoredState::default());
    approve(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    ready(&mut r, "a");
    let key = SessionKey::claude("A");
    launched(&mut r, "a", key.clone());
    let station = station_of(&r.e.snapshot(), "a");
    r.finish(station, t("09:40:00"));
    assert_eq!(
        r.e.snapshot().plans[&PlanId(1)].plan.status,
        PlanStatus::Done
    );

    let mut done = r.restart();
    let s = done.e.snapshot();
    assert_eq!(s.plans[&PlanId(1)].plan.status, PlanStatus::Done);
    assert_eq!(status(&done.e, "a"), StationStatus::Done);
    let st = &s.stations[&station_of(&s, "a")];
    assert_eq!(s.tracks[&st.track].line, LineKey::Project("proj".into()));
    assert_eq!(agent_of(&s, "a").state, TrainState::Done);

    // The finished session stays pelhaim's: observe finding it adds no train.
    let trains = s.trains.len();
    done.apply(Input::Event(Event::SessionDiscovered {
        key,
        tool: pelhaim_core::Tool::Claude,
        parent: None,
        path: PathBuf::from("/home/u/.claude/projects/wt/A.jsonl"),
        cwd: Some("/wt/proj/a".into()),
        repo: None,
        version: None,
        started: t("09:06:00"),
    }));
    assert_eq!(done.e.snapshot().trains.len(), trains);
    let fx = done.tick(t("10:00:00"));
    assert!(
        !jobs(&fx)
            .iter()
            .any(|j| matches!(j, Job::PrepareWorktree(_) | Job::Launch(_)))
    );
}

/// Review I: a message the train cannot take (a restored train with no Active station to
/// resume) stays queued instead of being dropped.
#[test]
fn a_message_a_restored_train_cannot_take_stays_queued() {
    let mut r = Run::new(RestoredState::default());
    let mut a = step("a", "Lay the groundwork", &[], 1.0);
    a.signoff = vec![SignoffFlag::Decision];
    approve(&mut r, vec![a]);
    ready(&mut r, "a");
    launched(&mut r, "a", SessionKey::claude("A"));
    let station = station_of(&r.e.snapshot(), "a");
    r.finish(station, t("09:40:00"));

    let mut r = r.restart();
    let train = agent_of(&r.e.snapshot(), "a").id;
    let fx = r.cmd(Command::SendToTrain {
        train,
        text: "one more thing".into(),
        at: t("10:00:00"),
    });
    assert!(jobs(&fx).is_empty(), "{:?}", jobs(&fx));
    let queued: Vec<_> = r.e.snapshot().queued.into_iter().map(|m| m.text).collect();
    assert_eq!(queued, ["one more thing"]);
}

const PR_URL: &str = "https://example.invalid/pr/1";
const HEAD: &str = "1111111111111111111111111111111111111111";

fn fill_job(fx: &[Effect]) -> Option<(String, Vec<pelhaim_core::PrSpec>)> {
    jobs(fx).into_iter().find_map(|j| match j {
        Job::FillPrs { alert_key, prs, .. } => Some((alert_key, prs)),
        _ => None,
    })
}

/// What the orchestrator fills in: the branch still holds the commit pushed earlier.
fn filled_unchanged(prs: Vec<pelhaim_core::PrSpec>) -> Vec<pelhaim_core::PrSpec> {
    prs.into_iter()
        .map(|p| pelhaim_core::PrSpec {
            commits: vec!["abc1234 Work".into()],
            diffstat: "1 file changed".into(),
            head: HEAD.into(),
            push_url: "https://example.invalid/o/r.git".into(),
            ..p
        })
        .collect()
}

/// Step a's train asks for a push through `request_push`; the owner approves and its PR opens.
fn pushed_by_request() -> Run {
    let mut r = Run::new(RestoredState::default());
    approve(&mut r, vec![step("a", "Lay the groundwork", &[], 1.0)]);
    ready(&mut r, "a");
    launched(&mut r, "a", SessionKey::claude("A"));
    let train = agent_of(&r.e.snapshot(), "a").id;
    let fx = r.orch(OrchEvent::Signal {
        train,
        signal: Signal::RequestPush {
            reason: "review".into(),
        },
    });
    let (key, prs) = fill_job(&fx).expect("request_push fills");
    r.orch(OrchEvent::PrsFilled {
        alert_key: key.clone(),
        prs: filled_unchanged(prs),
    });
    let alert = pelhaim_core::AlertId(key);
    assert_eq!(
        r.answer(&alert, Choice::Options(vec![0]), t("09:30:00")),
        AnswerOutcome::Accepted
    );
    r.orch(OrchEvent::PrsOpened {
        alert,
        urls: vec![PR_URL.into()],
    });
    r
}

fn git_approval_open(e: &Engine) -> bool {
    e.snapshot()
        .alerts
        .iter()
        .any(|a| a.is_open() && matches!(a.kind, AlertKind::GitApproval { .. }))
}

/// Owner ruling 2026-12-22: after a restart the end-of-plan batch still knows the branch is
/// pushed as it is, with its PR, and raises nothing for it.
#[test]
fn pushed_heads_survive_a_restart_and_the_batch_drops_the_unchanged_branch() {
    let mut r = pushed_by_request();
    let pushed = &r.persisted().plans[0].pushed;
    assert_eq!(pushed.len(), 1);
    assert_eq!(pushed[0].head, HEAD);
    assert_eq!(pushed[0].pr_url, PR_URL);
    assert_eq!(pushed[0].push_url, "https://example.invalid/o/r.git");
    let station = station_of(&r.e.snapshot(), "a");
    r.finish(station, t("09:40:00"));

    let check = |mut back: Run| -> bool {
        let fx = back.tick(t("10:00:00"));
        let (key, prs) = fill_job(&fx).expect("the batch is asked again");
        let open_pr = prs[0].open_pr.clone();
        back.orch(OrchEvent::PrsFilled {
            alert_key: key,
            prs: filled_unchanged(prs),
        });
        assert_eq!(open_pr.is_empty(), git_approval_open(&back.e));
        git_approval_open(&back.e)
    };
    assert!(!check(r.restart()), "nothing new: nothing raised");

    // Without the stored heads the same restart asks again (the bug this fixes).
    let mut forgot = r.persisted();
    forgot.plans[0].pushed.clear();
    assert!(check(Run::new(forgot)));
}

/// Owner ruling 2026-12-22: a train's second `request_push` after a restart, with nothing new,
/// is answered "nothing new" with the pull request's address.
#[test]
fn nothing_new_after_a_restart_names_the_pull_request() {
    let mut r = pushed_by_request().restart();
    let station = station_of(&r.e.snapshot(), "a");
    let fx = r.cmd(Command::RetryStation {
        station,
        at: t("10:01:00"),
    });
    assert!(jobs(&fx).iter().any(|j| matches!(j, Job::Launch(_))));
    launched(&mut r, "a", SessionKey::claude("A2"));
    let train = agent_of(&r.e.snapshot(), "a").id;
    let fx = r.orch(OrchEvent::Signal {
        train,
        signal: Signal::RequestPush {
            reason: "again".into(),
        },
    });
    let (key, prs) = fill_job(&fx).expect("request_push fills");
    assert_eq!(prs[0].open_pr, PR_URL);
    r.orch(OrchEvent::PrsFilled {
        alert_key: key,
        prs: filled_unchanged(prs),
    });
    assert!(!git_approval_open(&r.e));
    let queued = r.e.snapshot().queued;
    assert!(
        queued
            .iter()
            .any(|q| q.train == train && q.text.contains("nothing new") && q.text.contains(PR_URL)),
        "{queued:?}"
    );
}
