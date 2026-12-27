//! M3b: review captures at station close, their ordering, and the worktree-removal gate.

use std::collections::BTreeMap;
use std::path::PathBuf;

use pelhaim_core::review::{Captured, ReviewBrief, ReviewFile, ReviewKey, observed_window};
use pelhaim_core::testkit::*;
use pelhaim_core::{
    AlertId, AlertKind, Answer, AnswerOutcome, CheckResult, Choice, Command, Effect, Engine,
    EngineConfig, Input, Job, OrchEvent, Origin, OwnerEvent, PlanId, PlanStep, RefSnapshot,
    RestoredPlan, RestoredState, RestoredStation, SessionKey, Signal, SignoffFlag, StationId,
    StationStatus, TrainId, Ts,
};

fn t(hms: &str) -> Ts {
    ts(&format!("2026-12-23T{hms}Z"))
}

fn conf(remove: bool) -> EngineConfig {
    let mut c = launch_cfg(&["proj"]);
    c.launch.as_mut().unwrap().remove_worktrees = remove;
    c
}

#[derive(Clone, PartialEq, Debug)]
struct Capture {
    station: StationId,
    step: String,
    attempt: u32,
    seq: u64,
    base: String,
    worktree: PathBuf,
}

/// An engine and every effect it produced, so a test can restart from what was saved.
struct Run {
    e: Engine,
    fx: Vec<Effect>,
    remove: bool,
}

impl Run {
    fn new(remove: bool, restored: RestoredState) -> Run {
        Run::with(conf(remove), remove, restored)
    }

    fn with(cfg: EngineConfig, remove: bool, restored: RestoredState) -> Run {
        Run {
            e: Engine::new(cfg, restored),
            fx: Vec::new(),
            remove,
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

    fn tick(&mut self, at: Ts) -> Vec<Effect> {
        self.apply(Input::Tick(at))
    }

    fn answer(&mut self, alert: &AlertId, choice: Choice) -> Vec<Effect> {
        let now = self.e.snapshot().now;
        let (out, fx) = self.e.answer(
            Answer {
                alert_id: alert.clone(),
                choice,
                origin: Origin::Local,
            },
            now,
        );
        assert_eq!(out, AnswerOutcome::Accepted);
        self.fx.extend(fx.clone());
        fx
    }

    fn sid(&self, step: &str) -> StationId {
        self.e
            .snapshot()
            .stations
            .values()
            .find(|s| s.plan.as_ref().is_some_and(|(_, id)| id == step))
            .unwrap_or_else(|| panic!("no station {step}"))
            .id
    }

    fn status(&self, step: &str) -> StationStatus {
        self.e.snapshot().stations[&self.sid(step)].status
    }

    fn agent(&self, step: &str) -> TrainId {
        let s = self.e.snapshot();
        let leaf = format!("/{step}-");
        s.trains
            .values()
            .find(|t| {
                t.worktree
                    .as_ref()
                    .is_some_and(|w| w.branch.contains(&leaf))
            })
            .unwrap_or_else(|| panic!("no agent for {step}"))
            .id
    }

    fn approve(&mut self, steps: Vec<PlanStep>) -> PlanId {
        self.tick(t("09:00:00"));
        let fx = self.apply(Input::Command(Command::PlanGoal {
            project: "proj".into(),
            goal: "Ship the parser".into(),
            at: t("09:00:00"),
        }));
        let req = fx
            .iter()
            .find_map(|f| match f {
                Effect::Job(Job::Plan(r)) => Some(r.id),
                _ => None,
            })
            .unwrap();
        self.orch(OrchEvent::PlanDrafted { req, steps });
        let s = self.e.snapshot();
        let (alert, plan) = s
            .alerts
            .iter()
            .find_map(|a| match a.kind {
                AlertKind::PlanReview { plan, .. } => Some((a.id.clone(), plan)),
                _ => None,
            })
            .unwrap();
        self.answer(&alert, Choice::Options(vec![0]));
        self.tick(t("09:10:00"));
        plan
    }

    fn ready(&mut self, step: &str) -> Vec<Effect> {
        let station = self.sid(step);
        self.orch(OrchEvent::WorktreeReady {
            station,
            path: PathBuf::from(format!("/wt/proj/{step}")),
            refs: RefSnapshot::default(),
        })
    }

    /// The agent declares the step complete: Checking, with checks asked for.
    fn complete(&mut self, step: &str, at: Ts) -> Vec<Effect> {
        self.tick(at);
        let train = self.agent(step);
        self.orch(OrchEvent::Signal {
            train,
            signal: Signal::StepComplete {
                station: step.into(),
                summary: format!("{step} is done"),
                notes: Some("look at the parser".into()),
            },
        })
    }

    fn pass_checks(&mut self, step: &str, attempt: u32) -> Vec<Effect> {
        let station = self.sid(step);
        self.orch(OrchEvent::ChecksFinished {
            station,
            attempt,
            results: vec![pass()],
            diffstat: String::new(),
        })
    }

    fn reply(&mut self, c: &Capture, head: &str) -> Vec<Effect> {
        self.orch(OrchEvent::ReviewCaptured {
            station: c.station,
            attempt: c.attempt,
            capture_seq: c.seq,
            captured: Box::new(captured(head)),
        })
    }

    fn fail(&mut self, c: &Capture) -> Vec<Effect> {
        self.orch(OrchEvent::ReviewCaptureFailed {
            station: c.station,
            attempt: c.attempt,
            capture_seq: c.seq,
            error: "git diff: timed out after 2m".into(),
        })
    }

    fn signoff_alert(&self) -> AlertId {
        self.e
            .snapshot()
            .alerts
            .iter()
            .find(|a| a.is_open() && matches!(a.kind, AlertKind::Signoff { .. }))
            .expect("a sign-off alert")
            .id
            .clone()
    }

    /// What the store would load: plan and station rows, decisions, and review briefs.
    fn persisted(&self) -> RestoredState {
        let mut plans: BTreeMap<PlanId, RestoredPlan> = BTreeMap::new();
        let mut briefs: BTreeMap<(PlanId, String), (ReviewBrief, u64)> = BTreeMap::new();
        for f in &self.fx {
            match f {
                Effect::Persist(OwnerEvent::PlanSaved(p), _) => {
                    let row = plans.entry(p.plan.id).or_insert_with(|| RestoredPlan {
                        plan: p.plan.clone(),
                        approved_at: None,
                        stations: Vec::new(),
                        prs_opened: BTreeMap::new(),
                        prs_declined: Vec::new(),
                        pushed: Vec::new(),
                    });
                    row.plan = p.plan.clone();
                    row.approved_at = p.approved_at;
                }
                Effect::Persist(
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
                    },
                    _,
                ) => {
                    let row = RestoredStation {
                        step: step.clone(),
                        status: *status,
                        branch: branch.clone(),
                        base: base.clone(),
                        session: session.clone(),
                        worktree: worktree.clone(),
                        attempts: *attempts,
                        train_number: *train_number,
                        refs: refs.clone(),
                        conflict: *conflict,
                        taken_over: *taken_over,
                    };
                    let stations = &mut plans.get_mut(plan).expect("plan first").stations;
                    match stations.iter_mut().find(|s| &s.step == step) {
                        Some(s) => *s = row,
                        None => stations.push(row),
                    }
                }
                Effect::SaveReview(r) => {
                    let ReviewKey::Planned { plan, step } = &r.key else {
                        panic!("a planned review")
                    };
                    let slot = briefs
                        .entry((*plan, step.clone()))
                        .or_insert((r.brief(), r.capture_seq));
                    if r.capture_seq >= slot.1 {
                        *slot = (r.brief(), r.capture_seq);
                    }
                }
                _ => {}
            }
        }
        RestoredState {
            plans: plans.into_values().collect(),
            review_briefs: briefs
                .into_iter()
                .map(|((p, s), (b, seq))| (p, s, b, seq))
                .collect(),
            ..RestoredState::default()
        }
    }

    fn restart(&self, keep_reviews: bool) -> Run {
        let mut restored = self.persisted();
        if !keep_reviews {
            restored.review_briefs.clear();
        }
        Run::new(self.remove, restored)
    }
}

fn pass() -> CheckResult {
    CheckResult {
        argv: vec!["cargo".into(), "test".into()],
        passed: true,
        exit: Some(0),
        timed_out: false,
        output_tail: "test result: ok".into(),
    }
}

fn captured(head: &str) -> Captured {
    Captured {
        head: head.into(),
        files: vec![ReviewFile {
            path: "src/a.rs".into(),
            old_path: None,
            added: 12,
            removed: 3,
            binary: false,
            hunks: Vec::new(),
        }],
        commits: Vec::new(),
        uncommitted: Some(1),
        truncated: false,
        max_diff: 512 << 10,
    }
}

fn captures(fx: &[Effect]) -> Vec<Capture> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Job(Job::CaptureReview {
                station,
                step,
                worktree,
                base,
                attempt,
                capture_seq,
                ..
            }) => Some(Capture {
                station: *station,
                step: step.clone(),
                attempt: *attempt,
                seq: *capture_seq,
                base: base.clone(),
                worktree: worktree.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn one(fx: &[Effect]) -> Capture {
    match &captures(fx)[..] {
        [c] => c.clone(),
        other => panic!("one capture job, got {other:?}"),
    }
}

fn saved(fx: &[Effect]) -> Vec<pelhaim_core::review::StationReview> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::SaveReview(r) => Some((**r).clone()),
            _ => None,
        })
        .collect()
}

fn removals(fx: &[Effect]) -> Vec<String> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Job(Job::RemoveWorktree { step, .. }) => Some(step.clone()),
            _ => None,
        })
        .collect()
}

fn signed(id: &str) -> PlanStep {
    let mut s = step(id, "Lay the groundwork", &[], 1.0);
    s.signoff = vec![SignoffFlag::Decision];
    s
}

/// Step `a` (sign-off when `signoff`), Active from 09:10.
fn started(remove: bool, signoff: bool) -> (Run, PlanId) {
    let mut r = Run::new(remove, RestoredState::default());
    let a = if signoff {
        signed("a")
    } else {
        step("a", "Lay the groundwork", &[], 1.0)
    };
    let plan = r.approve(vec![a]);
    r.ready("a");
    (r, plan)
}

#[test]
fn checking_emits_capture_job() {
    let (mut r, _) = started(false, false);
    let fx = r.complete("a", t("10:00:00"));
    assert_eq!(r.status("a"), StationStatus::Checking);
    let c = one(&fx);
    assert_eq!(
        c,
        Capture {
            station: r.sid("a"),
            step: "a".into(),
            attempt: 1,
            seq: 1,
            base: "main".into(),
            worktree: PathBuf::from("/wt/proj/a"),
        }
    );
}

#[test]
fn awaiting_signoff_and_done_capture_again() {
    let (mut r, _) = started(false, true);
    let c1 = one(&r.complete("a", t("10:00:00")));
    let c2 = one(&r.pass_checks("a", 1));
    assert_eq!(r.status("a"), StationStatus::AwaitingSignoff);
    let alert = r.signoff_alert();
    let c3 = one(&r.answer(&alert, Choice::Options(vec![0])));
    assert_eq!(r.status("a"), StationStatus::Done);
    assert_eq!((c1.seq, c2.seq, c3.seq), (1, 2, 3));
    assert!([&c1, &c2, &c3].iter().all(|c| c.attempt == 1));
}

/// Plan review fix 1: no "same head" skip, so the sign-off capture carries the checks.
#[test]
fn checks_present_after_signoff_capture() {
    let (mut r, _) = started(false, true);
    let c1 = one(&r.complete("a", t("10:00:00")));
    let first = saved(&r.reply(&c1, "abc"));
    assert!(first[0].checks.is_empty(), "no checks while Checking");
    let c2 = one(&r.pass_checks("a", 1));
    let second = saved(&r.reply(&c2, "abc"));
    assert_eq!(second[0].head, first[0].head);
    assert_eq!(second[0].checks, [pass()]);
    assert_eq!(second[0].capture_seq, 2);
}

#[test]
fn stale_attempt_capture_ignored() {
    let (mut r, _) = started(false, true);
    one(&r.complete("a", t("10:00:00")));
    let c2 = one(&r.pass_checks("a", 1));
    let alert = r.signoff_alert();
    r.answer(&alert, Choice::Text("add a test".into()));
    assert_eq!(r.status("a"), StationStatus::Active);
    let c3 = one(&r.complete("a", t("10:30:00")));
    assert_eq!((c3.attempt, c3.seq), (2, 3));
    assert!(saved(&r.reply(&c2, "old")).is_empty(), "attempt 1 is stale");
    assert_eq!(saved(&r.reply(&c3, "new"))[0].head, "new");
}

/// Plan review fix 2: replies can arrive out of order.
#[test]
fn out_of_order_captures_keep_latest() {
    let (mut r, _) = started(false, true);
    let c1 = one(&r.complete("a", t("10:00:00")));
    let c2 = one(&r.pass_checks("a", 1));
    assert_eq!(saved(&r.reply(&c2, "two")).len(), 1);
    let brief = r.e.snapshot().stations[&r.sid("a")].review;
    assert!(saved(&r.reply(&c1, "one")).is_empty(), "seq 1 after seq 2");
    assert_eq!(r.e.snapshot().stations[&r.sid("a")].review, brief);
}

#[test]
fn captured_review_sets_brief_and_saves() {
    let (mut r, plan) = started(false, false);
    one(&r.complete("a", t("10:00:00")));
    let done = one(&r.pass_checks("a", 1));
    assert_eq!(r.status("a"), StationStatus::Done);
    let fx = r.reply(&done, "abc123");
    let [review] = &saved(&fx)[..] else {
        panic!("one save: {fx:?}")
    };
    assert_eq!(
        review.key,
        ReviewKey::Planned {
            plan,
            step: "a".into()
        }
    );
    assert_eq!(review.summary, "a is done");
    assert_eq!(review.notes.as_deref(), Some("look at the parser"));
    assert_eq!(review.base, "main");
    assert_eq!(review.started, t("09:10:00"));
    assert_eq!(review.closed, Some(t("10:00:00")));
    assert_eq!(review.estimate_secs, Some(3600));
    assert_eq!(review.uncommitted, Some(1));
    assert_eq!(review.max_diff, Some(512 << 10));
    assert!(!review.approximate);
    let brief = ReviewBrief {
        files: 1,
        added: 12,
        removed: 3,
    };
    let s = r.e.snapshot();
    assert_eq!(s.stations[&r.sid("a")].review, Some(brief));
    assert_eq!(s.stations[&r.sid("a")].review_seq, review.capture_seq);
    assert_eq!(s.stations[&r.sid("a")].closed, Some(t("10:00:00")));
}

#[test]
fn capture_failure_leaves_no_brief_no_alert() {
    let (mut r, _) = started(false, false);
    one(&r.complete("a", t("10:00:00")));
    let done = one(&r.pass_checks("a", 1));
    let alerts = r.e.snapshot().alerts.len();
    let fx = r.fail(&done);
    assert!(saved(&fx).is_empty());
    assert!(!fx.iter().any(|f| matches!(f, Effect::Alert(_))));
    let s = r.e.snapshot();
    assert_eq!(s.alerts.len(), alerts);
    assert_eq!(s.stations[&r.sid("a")].review, None);
}

#[test]
fn remove_worktree_waits_for_capture() {
    let (mut r, _) = started(true, false);
    let c1 = one(&r.complete("a", t("10:00:00")));
    let done = one(&r.pass_checks("a", 1));
    let train = r.agent("a");
    let fx = r.orch(OrchEvent::ProcessEnded { train });
    assert!(
        removals(&fx).is_empty(),
        "the newest capture has not replied"
    );
    assert!(removals(&r.reply(&c1, "x")).is_empty(), "an older reply");
    assert_eq!(removals(&r.fail(&done)), ["a"], "a failure opens it too");
}

/// Plan review fix 3: the gate across a restart.
#[test]
fn restore_with_review_row_removes() {
    let (mut r, _) = started(true, false);
    one(&r.complete("a", t("10:00:00")));
    let done = one(&r.pass_checks("a", 1));
    r.reply(&done, "abc");
    let mut r2 = r.restart(true);
    let fx = r2.tick(t("11:00:00"));
    assert!(
        captures(&fx).is_empty(),
        "a saved review is not captured again"
    );
    assert_eq!(removals(&fx), ["a"]);
}

/// Review fix (2026-12-23): a saved row opens the gate only until the next capture is asked
/// for; a step that reaches Done after the restart waits for that capture's reply.
#[test]
fn restore_with_saved_row_waits_for_a_later_capture() {
    let (mut r, _) = started(true, true);
    one(&r.complete("a", t("10:00:00")));
    let awaiting = one(&r.pass_checks("a", 1));
    r.reply(&awaiting, "abc");
    assert_eq!(r.status("a"), StationStatus::AwaitingSignoff);
    let mut r2 = r.restart(true);
    let fx = r2.tick(t("11:00:00"));
    assert!(captures(&fx).is_empty() && removals(&fx).is_empty());
    let alert = r2.signoff_alert();
    let fx = r2.answer(&alert, Choice::Options(vec![0]));
    assert_eq!(r2.status("a"), StationStatus::Done);
    let c = one(&fx);
    assert!(c.seq > awaiting.seq, "resumes above the saved seq");
    assert!(
        removals(&fx).is_empty(),
        "the saved row is older than this capture"
    );
    let fx = r2.reply(&c, "def");
    assert_eq!(removals(&fx), ["a"]);
}

#[test]
fn restore_without_review_recaptures_then_removes() {
    let (mut r, _) = started(true, false);
    one(&r.complete("a", t("10:00:00")));
    one(&r.pass_checks("a", 1));
    let mut r2 = r.restart(false);
    let fx = r2.tick(t("11:00:00"));
    let c = one(&fx);
    assert_eq!((c.step.as_str(), c.attempt), ("a", 1));
    assert!(
        removals(&fx).is_empty(),
        "removed only after the capture replies"
    );
    let fx = r2.reply(&c, "abc");
    assert_eq!(saved(&fx).len(), 1);
    assert_eq!(removals(&fx), ["a"]);
}

#[test]
fn restore_without_worktree_emits_no_job() {
    let (mut r, plan) = started(true, false);
    one(&r.complete("a", t("10:00:00")));
    let done = one(&r.pass_checks("a", 1));
    let train = r.agent("a");
    r.orch(OrchEvent::ProcessEnded { train });
    assert_eq!(removals(&r.fail(&done)), ["a"]);
    r.orch(OrchEvent::WorktreeRemoved {
        plan,
        step: "a".into(),
    });
    let mut r2 = r.restart(false);
    let fx = r2.tick(t("11:00:00"));
    assert!(captures(&fx).is_empty());
    assert!(removals(&fx).is_empty());
}

#[test]
fn restored_brief_shows_after_restart() {
    let (mut r, _) = started(false, false);
    one(&r.complete("a", t("10:00:00")));
    let done = one(&r.pass_checks("a", 1));
    r.reply(&done, "abc");
    let brief = r.e.snapshot().stations[&r.sid("a")].review;
    assert!(brief.is_some());
    let mut r2 = r.restart(true);
    let fx = r2.tick(t("11:00:00"));
    assert!(captures(&fx).is_empty());
    assert_eq!(r2.e.snapshot().stations[&r2.sid("a")].review, brief);
}

#[test]
fn signoff_decision_names_plan_step() {
    let (mut r, plan) = started(false, true);
    one(&r.complete("a", t("10:00:00")));
    r.pass_checks("a", 1);
    let alert = r.signoff_alert();
    r.answer(&alert, Choice::Options(vec![0]));
    let s = r.e.snapshot();
    let d = s
        .decisions_recent
        .iter()
        .find(|d| d.title.starts_with("Signed off"))
        .expect("the sign-off decision");
    assert_eq!(d.plan_step, Some((plan, "a".to_string())));
    let approved = s
        .decisions_recent
        .iter()
        .find(|d| d.title.starts_with("Plan approved"))
        .unwrap();
    assert_eq!(approved.plan_step, None, "not a train's decision");
}

#[test]
fn park_decision_names_plan_step() {
    let mut c = conf(false);
    let launch = c.launch.as_mut().unwrap();
    launch.projects.get_mut("proj").unwrap().park_when_blocked = true;
    let mut r = Run::with(c, false, RestoredState::default());
    let plan = r.approve(vec![step("a", "Lay the groundwork", &[], 1.0)]);
    r.ready("a");
    let train = r.agent("a");
    r.orch(OrchEvent::Signal {
        train,
        signal: Signal::Park {
            question: "Which parser?".into(),
            default: "nom".into(),
            why: "smallest".into(),
        },
    });
    let s = r.e.snapshot();
    let d = s
        .decisions_recent
        .iter()
        .find(|d| d.title.starts_with("Which parser?"))
        .expect("the parked default");
    assert_eq!(d.plan_step, Some((plan, "a".to_string())));
}

fn observed_session(e: &mut Engine) -> SessionKey {
    let k = SessionKey::claude("S1");
    discover_in(e, &k, None, t("10:00:00"));
    tag(e, &k, "pelhaim-project: proj\nGo");
    prompt(e, &k, "Go", t("10:00:01"));
    k
}

fn stations_of(e: &Engine, k: &SessionKey) -> Vec<StationId> {
    let s = e.snapshot();
    let tr = s.trains.values().find(|x| &x.session == k).unwrap().track;
    s.tracks[&tr].stations.clone()
}

#[test]
fn observed_close_sets_closed() {
    let mut e = engine(&["proj"]);
    let k = observed_session(&mut e);
    milestone(&mut e, &k, "pelhaim-milestone: parser", t("10:01:00"));
    milestone(&mut e, &k, "pelhaim-milestone: tests", t("10:20:00"));
    let ids = stations_of(&e, &k);
    let s = e.snapshot();
    assert_eq!(s.stations[&ids[0]].status, StationStatus::Done);
    assert_eq!(s.stations[&ids[0]].closed, Some(t("10:20:00")));
    assert_eq!(s.stations[&ids[1]].closed, None);
}

#[test]
fn observed_window_prev_closed_or_started() {
    let mut e = engine(&["proj"]);
    let k = observed_session(&mut e);
    milestone(&mut e, &k, "pelhaim-milestone: parser", t("10:01:00"));
    milestone(&mut e, &k, "pelhaim-milestone: tests", t("10:20:00"));
    milestone(&mut e, &k, "pelhaim-milestone: docs", t("10:40:00"));
    let ids = stations_of(&e, &k);
    let mut s = e.snapshot();
    assert_eq!(
        observed_window(&s, ids[0]),
        Some((t("10:01:00"), t("10:20:00"))),
        "the first stop starts at its own start"
    );
    assert_eq!(
        observed_window(&s, ids[1]),
        Some((t("10:20:00"), t("10:40:00"))),
        "from the previous stop's close"
    );
    s.stations.get_mut(&ids[0]).unwrap().closed = None;
    assert_eq!(
        observed_window(&s, ids[1]).map(|w| w.0),
        Some(t("10:20:00")),
        "no previous close: this stop's start"
    );
}

#[test]
fn observed_window_to_closed_or_next_started() {
    let mut e = engine(&["proj"]);
    let k = observed_session(&mut e);
    milestone(&mut e, &k, "pelhaim-milestone: parser", t("10:01:00"));
    milestone(&mut e, &k, "pelhaim-milestone: tests", t("10:20:00"));
    let ids = stations_of(&e, &k);
    let mut s = e.snapshot();
    assert_eq!(
        observed_window(&s, ids[1]),
        None,
        "the last stop is still open"
    );
    s.stations.get_mut(&ids[0]).unwrap().closed = None;
    assert_eq!(
        observed_window(&s, ids[0]).map(|w| w.1),
        Some(t("10:20:00")),
        "no close: the next stop's start"
    );
    s.stations.get_mut(&ids[1]).unwrap().closed = Some(t("10:30:00"));
    assert_eq!(
        observed_window(&s, ids[1]).map(|w| w.1),
        Some(t("10:30:00"))
    );
    assert_eq!(observed_window(&s, StationId(9999)), None);
}
