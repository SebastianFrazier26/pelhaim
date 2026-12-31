use std::path::PathBuf;

use pelhaim_core::testkit::*;
use pelhaim_core::{
    Alert, AlertId, AlertKind, Answer, AnswerOutcome, Choice, Command, Effect, Engine,
    EngineConfig, Event, Input, Job, LineKey, OrchEvent, Origin, OwnerEvent, PlanStep, RepoRef,
    RestoredState, RuntimeRef, SessionKey, Signal, Snapshot, StationId, StationStatus,
    TagResolution, Tool, Train, TrainId, TrainState, Ts, Who,
};
use pelhaim_core::{TagParse, format_train_number};

fn t(hms: &str) -> Ts {
    ts(&format!("2026-12-17T{hms}Z"))
}

fn proj() -> LineKey {
    LineKey::Project("proj".into())
}

fn eng_with(f: impl FnOnce(&mut EngineConfig)) -> Engine {
    let mut c = launch_cfg(&["proj"]);
    f(&mut c);
    Engine::new(c, RestoredState::default())
}

fn eng() -> Engine {
    eng_with(|_| {})
}

fn jobs(fx: &[Effect]) -> Vec<Job> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Job(j) => Some(j.clone()),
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

fn agent(s: &Snapshot, step: &str) -> Train {
    s.trains
        .values()
        .find(|t| {
            t.worktree
                .as_ref()
                .is_some_and(|w| w.branch.contains(&format!("/{step}-")))
        })
        .or_else(|| {
            s.trains
                .values()
                .find(|t| t.session.0.contains(&format!("/{step}-")))
        })
        .unwrap_or_else(|| panic!("no agent for {step}"))
        .clone()
}

fn ready(e: &mut Engine, step: &str) -> Vec<Effect> {
    let station = station_of(&e.snapshot(), step);
    orch(
        e,
        OrchEvent::WorktreeReady {
            station,
            path: PathBuf::from(format!("/wt/proj/{step}")),
            refs: Default::default(),
        },
    )
}

/// Drafts and approves `steps` at 09:05.
fn approve(e: &mut Engine, steps: Vec<PlanStep>) {
    tick(e, t("09:00:00"));
    let fx = cmd(
        e,
        Command::PlanGoal {
            project: "proj".into(),
            goal: "Ship the parser".into(),
            at: t("09:00:00"),
        },
    );
    let req = jobs(&fx)
        .into_iter()
        .find_map(|j| match j {
            Job::Plan(r) => Some(r.id),
            _ => None,
        })
        .unwrap();
    orch(e, OrchEvent::PlanDrafted { req, steps });
    let alert = e
        .snapshot()
        .alerts
        .iter()
        .find(|a| matches!(a.kind, AlertKind::PlanReview { .. }))
        .unwrap()
        .id
        .clone();
    let (out, _) = answer(e, &alert, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
}

/// Step `a` (Claude, or `tool`) Active and launched as `key`: (engine, a's train).
fn running_as(tool: Tool, key: Option<SessionKey>) -> (Engine, TrainId) {
    running_in(eng(), tool, key)
}

fn running_in(mut e: Engine, tool: Tool, key: Option<SessionKey>) -> (Engine, TrainId) {
    let mut a = step("a", "Lay the groundwork", &[], 1.0);
    a.tool = tool;
    approve(&mut e, vec![a, step("b", "Build the parser", &["a"], 1.0)]);
    ready(&mut e, "a");
    let train = agent(&e.snapshot(), "a").id;
    orch(&mut e, OrchEvent::Launched { train, key });
    (e, train)
}

fn running() -> (Engine, TrainId) {
    running_as(Tool::Claude, Some(SessionKey::claude("S")))
}

fn answer(e: &mut Engine, alert: &AlertId, choice: Choice) -> (AnswerOutcome, Vec<Effect>) {
    e.answer(
        Answer {
            alert_id: alert.clone(),
            choice,
            origin: Origin::Local,
        },
        t("09:30:00"),
    )
}

fn open_alerts(s: &Snapshot) -> Vec<Alert> {
    s.alerts.iter().filter(|a| a.is_open()).cloned().collect()
}

fn alert_of(s: &Snapshot, pick: impl Fn(&AlertKind) -> bool) -> Alert {
    open_alerts(s)
        .into_iter()
        .find(|a| pick(&a.kind))
        .unwrap_or_else(|| panic!("no such open alert in {:?}", s.alerts))
}

fn stopped_alerts(s: &Snapshot) -> Vec<Alert> {
    open_alerts(s)
        .into_iter()
        .filter(|a| matches!(a.kind, AlertKind::Stopped { .. }))
        .collect()
}

fn signal(e: &mut Engine, train: TrainId, signal: Signal) -> Vec<Effect> {
    orch(e, OrchEvent::Signal { train, signal })
}

fn complete(station: &str) -> Signal {
    Signal::StepComplete {
        station: station.into(),
        summary: format!("{station} is done"),
        notes: None,
    }
}

fn stream(e: &mut Engine, train: TrainId, event: Event) -> Vec<Effect> {
    orch(e, OrchEvent::Train { train, event })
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

fn decisions(fx: &[Effect]) -> Vec<pelhaim_core::Decision> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Persist(OwnerEvent::DecisionLogged(d), _) => Some(d.clone()),
            _ => None,
        })
        .collect()
}

fn discover_at(e: &mut Engine, key: &SessionKey, path: &str, repo: Option<RepoRef>, at: Ts) {
    let tool = if key.0.starts_with("codex:") {
        Tool::Codex
    } else {
        Tool::Claude
    };
    e.apply(ev(Event::SessionDiscovered {
        key: key.clone(),
        tool,
        parent: key
            .0
            .split_once('/')
            .map(|(p, _)| SessionKey(p.to_string())),
        path: PathBuf::from(path),
        cwd: repo.as_ref().map(|r| r.root.display().to_string()),
        repo,
        version: None,
        started: at,
    }));
}

fn take_over(e: &mut Engine, train: TrainId) {
    let fx = cmd(
        e,
        Command::TakeOver {
            train,
            force: false,
            at: t("09:20:00"),
        },
    );
    assert_eq!(
        jobs(&fx),
        [Job::TakeOver {
            train,
            force: false
        }]
    );
    orch(e, OrchEvent::TakenOver { train });
}

#[test]
fn launched_key_dedups_observe_but_keeps_path() {
    let (mut e, train) = running();
    let s = e.snapshot();
    let k = SessionKey::claude("S");
    assert_eq!(
        s.trains[&train].session, k,
        "re-keyed from the synthetic key"
    );
    assert_eq!(
        s.trains[&train].runtime,
        RuntimeRef::LaunchedClaude {
            session_id: "S".into()
        }
    );
    let trains = s.trains.len();
    let (dropped, deduped) = (e.dropped_events(), e.deduped_events());

    let path = "/home/u/.claude/projects/wt-proj-a/S.jsonl";
    discover_at(&mut e, &k, path, None, t("09:06:00"));
    tag(
        &mut e,
        &k,
        "pelhaim-project: proj\npelhaim-milestone: Lay the groundwork ~1h",
    );
    prompt(&mut e, &k, "Lay the groundwork", t("09:06:01"));
    tool_open(&mut e, &k, "c1", "Read", t("09:06:02"));
    turn_end(&mut e, &k, None, t("09:06:03"));

    let s = e.snapshot();
    assert_eq!(s.trains.len(), trains, "observe adds no second train");
    assert_eq!(
        s.trains[&train].counters.tool_calls, 0,
        "observe folds nothing"
    );
    assert_eq!(s.trains[&train].state, TrainState::Working);
    assert_eq!(e.deduped_events() - deduped, 4, "all but the discovery");
    assert_eq!(e.dropped_events(), dropped);
    assert!(open_alerts(&s).is_empty());

    // The stored path is what take-over switches the runtime to.
    take_over(&mut e, train);
    assert_eq!(
        e.snapshot().trains[&train].runtime,
        RuntimeRef::ObservedClaude {
            path: PathBuf::from(path),
            session_id: "S".into(),
            agent_id: None,
        }
    );
}

#[test]
fn late_thread_id_merges_observed_duplicate() {
    let (mut e, train) = running_as(Tool::Codex, None);
    let s = e.snapshot();
    assert!(s.trains[&train].session.0.starts_with("pelhaim-plan:"));
    assert_eq!(
        s.trains[&train].runtime,
        RuntimeRef::LaunchedCodex { thread_id: None }
    );

    // Observe sees the thread before the stream reports its id.
    let k = SessionKey::codex("T");
    let path = "/home/u/.codex/sessions/2026/12/17/rollout-T.jsonl";
    discover_at(&mut e, &k, path, None, t("09:06:00"));
    tag(&mut e, &k, "pelhaim-project: proj\nLay the groundwork");
    ask(
        &mut e,
        &k,
        "q1",
        vec![question("Store", "Which store?", &["A", "B"])],
        t("09:06:05"),
    );
    let s = e.snapshot();
    let dup = s.trains.values().find(|t| t.session == k).unwrap().id;
    assert_ne!(dup, train);
    assert_eq!(open_alerts(&s).len(), 1);

    let fx = orch(
        &mut e,
        OrchEvent::ThreadKnown {
            train,
            key: k.clone(),
        },
    );
    assert!(
        fx.iter().any(|f| matches!(
            f,
            Effect::Alert(pelhaim_core::AlertEvent::Updated(a))
                if a.state == pelhaim_core::AlertState::Expired
        )),
        "the duplicate's alert expires"
    );
    let s = e.snapshot();
    assert!(
        !s.trains.contains_key(&dup),
        "the observed duplicate is gone"
    );
    assert!(open_alerts(&s).is_empty());
    assert_eq!(s.trains[&train].session, k);
    assert_eq!(
        s.trains[&train].runtime,
        RuntimeRef::LaunchedCodex {
            thread_id: Some("T".into())
        }
    );
    assert_eq!(s.tracks[&s.trains[&train].track].session, k);

    let before = e.deduped_events();
    activity(&mut e, &k, t("09:07:00"));
    assert_eq!(e.deduped_events(), before + 1);
    assert_eq!(e.snapshot().trains.len(), s.trains.len());

    // Take-over uses the path the duplicate was discovered with.
    take_over(&mut e, train);
    assert_eq!(
        e.snapshot().trains[&train].runtime,
        RuntimeRef::ObservedCodex {
            path: PathBuf::from(path),
            session_id: "T".into(),
        }
    );
}

#[test]
fn launched_subagent_lands_on_project_by_repo() {
    let (mut e, train) = running();
    let child = SessionKey::claude_sub("S", "a1");
    let repo = RepoRef {
        name: "proj".into(),
        root: PathBuf::from("/repos/proj"),
    };
    let before = e.deduped_events();
    discover_at(
        &mut e,
        &child,
        "/home/u/.claude/projects/wt/S/subagents/agent-a1.jsonl",
        Some(repo),
        t("09:07:00"),
    );
    e.apply(ev(Event::SubagentLinked {
        child: child.clone(),
        parent: SessionKey::claude("S"),
        tool_use_id: None,
        description: Some("Read the parser".into()),
    }));
    tool_open(&mut e, &child, "c1", "Grep", t("09:07:10"));

    let s = e.snapshot();
    assert_eq!(e.deduped_events(), before, "subagent keys are not claimed");
    let sub = s.trains.values().find(|t| t.session == child).unwrap();
    assert_eq!(sub.tag, TagResolution::Repo("proj".into()));
    assert_eq!(s.tracks[&sub.track].line, proj());
    assert_eq!(sub.parent, Some(train));
    assert_eq!(sub.counters.tool_calls, 1);
    assert!(
        !open_alerts(&s)
            .iter()
            .any(|a| matches!(a.kind, AlertKind::AssignProject { .. }))
    );
}

#[test]
fn plan_agent_milestone_does_not_touch_stations() {
    let (mut e, train) = running();
    let before = e.snapshot();
    for name in ["Other", "Lay the groundwork"] {
        stream(
            &mut e,
            train,
            Event::Milestone {
                key: SessionKey::claude("S"),
                name: name.into(),
                estimate_secs: Some(600),
                at: t("09:10:00"),
            },
        );
    }
    stream(
        &mut e,
        train,
        Event::PromptStarted {
            key: SessionKey::claude("S"),
            title: "Something else".into(),
            at: t("09:10:01"),
        },
    );
    let s = e.snapshot();
    assert_eq!(
        s.stations, before.stations,
        "F8: markers never touch stations"
    );
    assert!(s.tracks[&s.trains[&train].track].stations.is_empty());
    assert_eq!(status(&e, "a"), StationStatus::Active);
    assert_eq!(s.trains[&train].state, TrainState::Working);
}

#[test]
fn plan_agent_never_changes_line() {
    let (mut e, train) = running();
    let k = SessionKey::claude("S");
    stream(
        &mut e,
        train,
        Event::SessionTag {
            key: k.clone(),
            tag: TagParse::Tagged("other".into()),
        },
    );
    let s = e.snapshot();
    let tr = &s.trains[&train];
    assert_eq!(s.tracks[&tr.track].line, proj());
    assert_eq!(tr.tag, TagResolution::Tagged("proj".into()));
    assert!(
        !s.lines
            .iter()
            .any(|l| l.key == LineKey::Project("other".into()))
    );

    // Nor once observe follows it after a take-over.
    take_over(&mut e, train);
    tag(&mut e, &k, "pelhaim-project: other\nkeep going");
    discover_at(
        &mut e,
        &k,
        "/x/S.jsonl",
        Some(RepoRef {
            name: "elsewhere".into(),
            root: PathBuf::from("/src/elsewhere"),
        }),
        t("09:21:00"),
    );
    let s = e.snapshot();
    assert_eq!(s.tracks[&s.trains[&train].track].line, proj());
}

#[test]
fn waiting_agent_makes_line_train_waiting() {
    let mut e = eng();
    approve(&mut e, plan4());
    ready(&mut e, "a");
    let a = station_of(&e.snapshot(), "a");
    finish_station(&mut e, a, t("10:00:00"));
    ready(&mut e, "b");
    ready(&mut e, "c");
    let s = e.snapshot();
    let (b, c) = (agent(&s, "b").id, agent(&s, "c").id);
    orch(
        &mut e,
        OrchEvent::Launched {
            train: c,
            key: Some(SessionKey::claude("C")),
        },
    );
    stream(
        &mut e,
        c,
        Event::QuestionAsked {
            key: SessionKey::claude("C"),
            call_id: "q1".into(),
            questions: vec![question("Input", "Reject or clamp?", &["Reject", "Clamp"])],
            at: t("10:05:00"),
        },
    );
    let s = e.snapshot();
    assert_eq!(s.trains[&b].state, TrainState::Working);
    assert!(matches!(s.trains[&c].state, TrainState::Waiting(_)));
    let l = s.lines.iter().find(|l| l.key == proj()).unwrap();
    for id in [b, c] {
        assert!(l.tracks.contains(&s.trains[&id].track), "one line");
    }
    assert!(l.has_open_alert);
    // The board's aggregate: crates/pelhaim-board/tests/plan_lines.rs.
}

#[test]
fn launched_question_is_answerable_and_sends_answer() {
    let (mut e, train) = running();
    stream(
        &mut e,
        train,
        Event::QuestionAsked {
            key: SessionKey::claude("S"),
            call_id: "q1".into(),
            questions: vec![question("Store", "Which store?", &["Postgres", "SQLite"])],
            at: t("09:10:00"),
        },
    );
    let s = e.snapshot();
    let q = alert_of(&s, |k| matches!(k, AlertKind::Question { .. }));
    assert!(
        q.answerable,
        "a launched question is answered from the board"
    );
    assert_eq!(q.train, Some(train));
    assert_eq!(s.trains[&train].state, TrainState::Waiting(q.id.clone()));

    let (out, fx) = answer(&mut e, &q.id, Choice::Options(vec![1]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(sends(&fx), [(train, "SQLite".to_string())]);
    let d = decisions(&fx);
    assert_eq!(d.len(), 1, "logged automatically");
    assert_eq!(d[0].title, "Store: SQLite");
    assert_eq!(d[0].why, "Which store?");
    assert_eq!(d[0].who, Who::Owner);
    assert_eq!(d[0].project, "proj");
    assert_eq!(d[0].source_alert, Some(q.id.clone()));
    let s = e.snapshot();
    assert_eq!(s.trains[&train].state, TrainState::Working);
    let q = s.alerts.iter().find(|a| a.id == q.id).unwrap();
    assert_eq!(q.decision, Some(d[0].id));

    // A signalled question is the same alert kind, and free text is sent as typed.
    signal(
        &mut e,
        train,
        Signal::Ask {
            questions: vec![question("Port", "Which port?", &["8080"])],
        },
    );
    let q = alert_of(&e.snapshot(), |k| matches!(k, AlertKind::Question { .. }));
    assert!(q.answerable);
    let (out, fx) = answer(&mut e, &q.id, Choice::Text("Use 9000".into()));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(sends(&fx), [(train, "Use 9000".to_string())]);
    assert_eq!(decisions(&fx)[0].title, "Port: Use 9000");
}

#[test]
fn permission_yes_no_always() {
    let (mut e, train) = running();
    let request = |e: &mut Engine, id: &str, tool: &str| {
        orch(
            e,
            OrchEvent::PermissionRequested {
                train,
                request_id: id.into(),
                tool: tool.into(),
                input_summary: format!("{tool} input"),
            },
        )
    };
    let replies = |fx: &[Effect]| -> Vec<(String, bool)> {
        jobs(fx)
            .into_iter()
            .filter_map(|j| match j {
                Job::ReplyPermission {
                    train: t,
                    request_id,
                    allow,
                } if t == train => Some((request_id, allow)),
                _ => None,
            })
            .collect()
    };
    let perm = |e: &Engine| alert_of(&e.snapshot(), |k| matches!(k, AlertKind::Permission { .. }));

    request(&mut e, "r1", "Bash");
    let p = perm(&e);
    assert!(p.answerable);
    assert_eq!(
        p.kind,
        AlertKind::Permission {
            tool: "Bash".into(),
            input_summary: "Bash input".into(),
            request_id: "r1".into(),
        }
    );
    assert_eq!(
        e.snapshot().trains[&train].state,
        TrainState::Waiting(p.id.clone())
    );
    assert_eq!(
        answer(&mut e, &p.id, Choice::Options(vec![3])).0,
        AnswerOutcome::InvalidChoice
    );
    assert_eq!(
        answer(&mut e, &p.id, Choice::Text("maybe".into())).0,
        AnswerOutcome::InvalidChoice
    );
    let (out, fx) = answer(&mut e, &p.id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(replies(&fx), [("r1".to_string(), true)]);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Working);

    request(&mut e, "r2", "Bash");
    let p = perm(&e).id;
    let (_, fx) = answer(&mut e, &p, Choice::Options(vec![1]));
    assert_eq!(replies(&fx), [("r2".to_string(), false)]);

    request(&mut e, "r3", "Bash");
    let p = perm(&e).id;
    let (_, fx) = answer(&mut e, &p, Choice::Options(vec![2]));
    assert_eq!(replies(&fx), [("r3".to_string(), true)]);

    // Always: the same tool on this train is allowed without asking.
    let fx = request(&mut e, "r4", "Bash");
    assert_eq!(replies(&fx), [("r4".to_string(), true)]);
    assert!(open_alerts(&e.snapshot()).is_empty());
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Working);
    // Another tool still asks.
    let fx = request(&mut e, "r5", "WebFetch");
    assert!(replies(&fx).is_empty());
    assert_eq!(
        perm(&e).kind,
        AlertKind::Permission {
            tool: "WebFetch".into(),
            input_summary: "WebFetch input".into(),
            request_id: "r5".into(),
        }
    );
}

#[test]
fn step_complete_for_other_station_is_ignored() {
    let mut e = eng();
    approve(
        &mut e,
        vec![
            step("a", "Lay the groundwork", &[], 1.0),
            step("b", "Build the parser", &[], 1.0),
        ],
    );
    let s = e.snapshot();
    let (ta, tb) = (agent(&s, "a").id, agent(&s, "b").id);
    // Ready (worktree not made yet): nothing is Active to complete.
    signal(&mut e, ta, complete("a"));
    assert_eq!(status(&e, "a"), StationStatus::Ready);

    ready(&mut e, "a");
    ready(&mut e, "b");
    for other in ["b", "zz", ""] {
        let v = e.version();
        let fx = signal(&mut e, ta, complete(other));
        assert!(fx.is_empty());
        assert_eq!(e.version(), v);
        assert_eq!(status(&e, "a"), StationStatus::Active);
        assert_eq!(status(&e, "b"), StationStatus::Active);
    }
    signal(&mut e, tb, complete("b"));
    assert_eq!(status(&e, "a"), StationStatus::Active);
    assert_eq!(status(&e, "b"), StationStatus::Checking);
    assert_eq!(e.snapshot().trains[&tb].state, TrainState::Checking);
}

#[test]
fn second_completion_in_turn_is_ignored() {
    let (mut e, train) = running();
    signal(&mut e, train, complete("a"));
    assert_eq!(status(&e, "a"), StationStatus::Checking);
    let v = e.version();
    let fx = signal(
        &mut e,
        train,
        Signal::StepComplete {
            station: "a".into(),
            summary: "said again on the final line".into(),
            notes: None,
        },
    );
    assert!(fx.is_empty(), "{fx:?}");
    assert_eq!(e.version(), v, "one Checking entry");
    assert_eq!(status(&e, "a"), StationStatus::Checking);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Checking);
    orch(
        &mut e,
        OrchEvent::TurnEnded {
            train,
            final_text: None,
        },
    );
    assert!(stopped_alerts(&e.snapshot()).is_empty());
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Checking);
}

#[test]
fn turn_end_without_signal_raises_stopped() {
    let (mut e, train) = running();
    orch(
        &mut e,
        OrchEvent::TurnEnded {
            train,
            final_text: Some("I looked around.".into()),
        },
    );
    let s = e.snapshot();
    let st = stopped_alerts(&s);
    assert_eq!(st.len(), 1);
    let number = format_train_number(s.trains[&train].number);
    assert_eq!(
        st[0].kind,
        AlertKind::Stopped {
            summary: format!("Train {number} stopped without declaring the step complete"),
            can_send: true,
        }
    );
    assert!(st[0].answerable);
    assert_eq!(st[0].train, Some(train));
    assert_eq!(st[0].line, proj());
    assert_eq!(status(&e, "a"), StationStatus::Active);
    assert_eq!(s.trains[&train].state, TrainState::Idle);

    // The process exiting cleanly after that turn raises nothing more.
    orch(
        &mut e,
        OrchEvent::Exited {
            train,
            code: Some(0),
        },
    );
    assert_eq!(stopped_alerts(&e.snapshot()).len(), 1);

    // Text nudges the train.
    let (out, fx) = answer(&mut e, &st[0].id, Choice::Text("Finish the tests".into()));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(sends(&fx), [(train, "Finish the tests".to_string())]);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Working);

    // The next silent turn raises a new one; [0] marks the step complete.
    orch(
        &mut e,
        OrchEvent::TurnEnded {
            train,
            final_text: None,
        },
    );
    let st = stopped_alerts(&e.snapshot());
    assert_eq!(st.len(), 1);
    let (out, fx) = answer(&mut e, &st[0].id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert!(sends(&fx).is_empty());
    assert_eq!(status(&e, "a"), StationStatus::Checking);

    // A clean exit with no completion and no turn end also raises it.
    let (mut e, train) = running();
    orch(
        &mut e,
        OrchEvent::Exited {
            train,
            code: Some(0),
        },
    );
    assert_eq!(stopped_alerts(&e.snapshot()).len(), 1);
    assert_eq!(status(&e, "a"), StationStatus::Active);
}

#[test]
fn nonzero_exit_fails_station() {
    for (code, reason) in [(Some(2), "exit 2"), (None, "killed")] {
        let (mut e, train) = running();
        orch(&mut e, OrchEvent::Exited { train, code });
        let s = e.snapshot();
        assert_eq!(s.trains[&train].state, TrainState::Failed(reason.into()));
        assert_eq!(status(&e, "a"), StationStatus::Failed);
        let f = alert_of(&s, |k| matches!(k, AlertKind::Failure { .. }));
        assert_eq!(f.line, proj());
        assert_eq!(f.train, Some(train));
        let AlertKind::Failure { reason: text } = &f.kind else {
            unreachable!()
        };
        assert!(text.contains(reason) && text.contains("Retry"), "{text}");
        assert!(stopped_alerts(&s).is_empty());

        // Retry resumes the session in the same worktree (F32).
        let station = station_of(&s, "a");
        let fx = cmd(
            &mut e,
            Command::RetryStation {
                station,
                at: t("09:40:00"),
            },
        );
        match &jobs(&fx)[..] {
            [Job::Launch(l)] => {
                assert_eq!(l.resume, Some(SessionKey::claude("S")));
                assert_eq!(l.worktree, PathBuf::from("/wt/proj/a"));
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn take_over_raises_no_stopped_alert() {
    let (mut e, train) = running();
    take_over(&mut e, train);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Detached);
    for code in [Some(0), Some(1), None] {
        let fx = orch(&mut e, OrchEvent::Exited { train, code });
        assert!(fx.is_empty(), "{fx:?}");
    }
    let s = e.snapshot();
    assert!(open_alerts(&s).is_empty());
    assert_eq!(s.trains[&train].state, TrainState::Detached);
    assert_eq!(status(&e, "a"), StationStatus::Active);
}

#[test]
fn take_over_detaches_and_observe_resumes() {
    let (mut e, train) = running();
    let k = SessionKey::claude("S");
    discover_at(
        &mut e,
        &k,
        "/home/u/.claude/projects/wt/S.jsonl",
        None,
        t("09:06:00"),
    );
    stream(
        &mut e,
        train,
        Event::QuestionAsked {
            key: k.clone(),
            call_id: "q1".into(),
            questions: vec![question("Store", "Which store?", &["A", "B"])],
            at: t("09:10:00"),
        },
    );
    assert!(alert_of(&e.snapshot(), |k| matches!(k, AlertKind::Question { .. })).answerable);

    take_over(&mut e, train);
    let s = e.snapshot();
    let tr = &s.trains[&train];
    assert_eq!(tr.state, TrainState::Detached);
    assert!(matches!(tr.runtime, RuntimeRef::ObservedClaude { .. }));
    let q = alert_of(&s, |k| matches!(k, AlertKind::Question { .. }));
    assert!(!q.answerable, "pelhaim no longer answers for it");
    assert_eq!(
        answer(&mut e, &q.id, Choice::Options(vec![0])).0,
        AnswerOutcome::NotAnswerable
    );

    // Observe events now fold into the same train.
    let trains = s.trains.len();
    let deduped = e.deduped_events();
    tool_open(&mut e, &k, "c9", "Edit", t("09:21:00"));
    tool_close(&mut e, &k, "c9", t("09:21:05"));
    let s = e.snapshot();
    assert_eq!(s.trains.len(), trains);
    assert_eq!(e.deduped_events(), deduped);
    assert_eq!(s.trains[&train].counters.tool_calls, 1);
    assert_eq!(s.trains[&train].state, TrainState::Detached);

    // Nothing drives it any more.
    for c in [
        Command::SendToTrain {
            train,
            text: "hello".into(),
            at: t("09:22:00"),
        },
        Command::StopTrain {
            train,
            at: t("09:22:00"),
        },
        Command::TakeOver {
            train,
            force: true,
            at: t("09:22:00"),
        },
    ] {
        assert!(jobs(&cmd(&mut e, c)).is_empty());
    }
    let fx = signal(&mut e, train, complete("a"));
    assert!(fx.is_empty());
    assert_eq!(status(&e, "a"), StationStatus::Active);
}

#[test]
fn detached_turn_end_offers_mark_complete() {
    let (mut e, train) = running();
    let k = SessionKey::claude("S");
    take_over(&mut e, train);
    turn_end(&mut e, &k, None, t("09:30:00"));
    let s = e.snapshot();
    let st = stopped_alerts(&s);
    assert_eq!(st.len(), 1);
    let AlertKind::Stopped { can_send, .. } = &st[0].kind else {
        unreachable!()
    };
    assert!(!can_send, "pelhaim cannot send to a taken-over session");
    assert!(st[0].answerable, "F13: Mark complete only");
    assert_eq!(
        answer(&mut e, &st[0].id, Choice::Text("go on".into())).0,
        AnswerOutcome::InvalidChoice
    );
    assert_eq!(
        answer(&mut e, &st[0].id, Choice::Options(vec![1])).0,
        AnswerOutcome::InvalidChoice
    );
    let (out, fx) = answer(&mut e, &st[0].id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert!(sends(&fx).is_empty());
    assert_eq!(status(&e, "a"), StationStatus::Checking);
}

#[test]
fn owner_stop_alive_pauses_train_without_alert() {
    let (mut e, train) = running();
    let fx = cmd(
        &mut e,
        Command::StopTrain {
            train,
            at: t("09:20:00"),
        },
    );
    assert_eq!(jobs(&fx), [Job::Stop { train }]);
    let label = e.snapshot().trains[&train].label.clone();
    orch(
        &mut e,
        OrchEvent::Stopped {
            train,
            session_alive: true,
        },
    );
    let s = e.snapshot();
    assert_eq!(s.trains[&train].state, TrainState::Idle);
    assert_eq!(s.trains[&train].label, "stopped by owner");
    assert_eq!(status(&e, "a"), StationStatus::Active);
    assert!(open_alerts(&s).is_empty(), "nothing failed: no alert");

    let fx = cmd(
        &mut e,
        Command::SendToTrain {
            train,
            text: "carry on".into(),
            at: t("09:25:00"),
        },
    );
    assert_eq!(sends(&fx), [(train, "carry on".to_string())]);
    let s = e.snapshot();
    assert_eq!(s.trains[&train].state, TrainState::Working);
    assert_eq!(s.trains[&train].label, label);

    // Take-over stays available on a paused train.
    orch(
        &mut e,
        OrchEvent::Stopped {
            train,
            session_alive: true,
        },
    );
    take_over(&mut e, train);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Detached);
}

#[test]
fn owner_stop_dead_fails_with_retry() {
    let (mut e, train) = running();
    orch(
        &mut e,
        OrchEvent::Stopped {
            train,
            session_alive: false,
        },
    );
    let s = e.snapshot();
    assert_eq!(
        s.trains[&train].state,
        TrainState::Failed("stopped by owner".into())
    );
    assert_eq!(status(&e, "a"), StationStatus::Failed);
    assert!(stopped_alerts(&s).is_empty(), "F12: no Stopped alert");
    let f = alert_of(&s, |k| matches!(k, AlertKind::Failure { .. }));
    let AlertKind::Failure { reason } = &f.kind else {
        unreachable!()
    };
    assert!(reason.contains("stopped by owner") && reason.contains("Retry"));
    // A late exit changes nothing.
    assert!(orch(&mut e, OrchEvent::Exited { train, code: None }).is_empty());

    let station = station_of(&s, "a");
    let fx = cmd(
        &mut e,
        Command::RetryStation {
            station,
            at: t("09:40:00"),
        },
    );
    assert!(
        matches!(&jobs(&fx)[..], [Job::Launch(l)] if l.resume == Some(SessionKey::claude("S")))
    );
    assert_eq!(status(&e, "a"), StationStatus::Active);
}

#[test]
fn park_only_when_project_allows() {
    let park = || Signal::Park {
        question: "Which date format?".into(),
        default: "ISO 8601".into(),
        why: "It sorts".into(),
    };

    // Off (the default): a park is a question, its default the first option.
    let (mut e, train) = running();
    let fx = signal(&mut e, train, park());
    assert!(decisions(&fx).is_empty());
    let s = e.snapshot();
    let q = alert_of(&s, |k| matches!(k, AlertKind::Question { .. }));
    let AlertKind::Question { questions } = &q.kind else {
        unreachable!()
    };
    assert_eq!(questions[0].question, "Which date format?");
    assert_eq!(questions[0].options[0].label, "ISO 8601");
    assert!(q.answerable);
    assert!(matches!(s.trains[&train].state, TrainState::Waiting(_)));
    assert!(
        !open_alerts(&s)
            .iter()
            .any(|a| matches!(a.kind, AlertKind::ParkedDefault { .. }))
    );

    // On: a non-blocking alert and an unconfirmed decision row.
    let on = eng_with(|c| {
        c.launch
            .as_mut()
            .unwrap()
            .projects
            .get_mut("proj")
            .unwrap()
            .park_when_blocked = true
    });
    let (mut e, train) = running_in(on, Tool::Claude, Some(SessionKey::claude("S")));
    let fx = signal(&mut e, train, park());
    let d = decisions(&fx);
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].who, Who::AgentDefaultUnconfirmed);
    assert_eq!(d[0].title, "Which date format?: ISO 8601");
    assert_eq!(d[0].why, "It sorts");
    let s = e.snapshot();
    assert_eq!(s.trains[&train].state, TrainState::Working, "non-blocking");
    let p = alert_of(&s, |k| matches!(k, AlertKind::ParkedDefault { .. }));
    assert_eq!(
        p.kind,
        AlertKind::ParkedDefault {
            question: "Which date format?".into(),
            default: "ISO 8601".into(),
            decision: d[0].id,
        }
    );
    assert!(p.answerable);
    let (out, fx) = answer(&mut e, &p.id, Choice::Options(vec![0]));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert!(sends(&fx).is_empty());
    let row = |e: &Engine, id| {
        e.snapshot()
            .decisions_recent
            .into_iter()
            .find(|x| x.id == id)
            .unwrap()
    };
    assert_eq!(row(&e, d[0].id).who, Who::AgentDefaultOwnerConfirmed);
    assert_eq!(row(&e, d[0].id).title, "Which date format?: ISO 8601");
    assert_eq!(
        default_answered(&fx),
        [(d[0].id, true)],
        "persisted, so a restart keeps the confirmation"
    );
    // Owner decision 2026-12-20: a new dated row, exported like any other; the old
    // entry is never rewritten.
    let confirm = decisions(&fx);
    assert_eq!(confirm.len(), 1);
    assert_ne!(confirm[0].id, d[0].id);
    assert_eq!(confirm[0].title, "Confirmed: Which date format?: ISO 8601");
    assert_eq!(
        confirm[0].why,
        "Owner confirmed the agent default logged 2026-12-17"
    );
    assert_eq!(confirm[0].who, Who::Owner);
    assert_eq!(confirm[0].project, "proj");
    assert_eq!(
        confirm[0].source_alert,
        Some(AlertId(format!("{}:answer", p.id.0)))
    );
    assert_eq!(exported(&fx), [confirm[0].id]);

    // Overriding it logs a new row naming the default, leaves the old one, and tells the train.
    let fx = signal(
        &mut e,
        train,
        Signal::Park {
            question: "Which port?".into(),
            default: "8080".into(),
            why: "Common".into(),
        },
    );
    let d2 = decisions(&fx)[0].id;
    let p = alert_of(
        &e.snapshot(),
        |k| matches!(k, AlertKind::ParkedDefault { decision, .. } if *decision == d2),
    );
    let (out, fx) = answer(&mut e, &p.id, Choice::Text("9000".into()));
    assert_eq!(out, AnswerOutcome::Accepted);
    assert_eq!(
        sends(&fx),
        [(
            train,
            "Owner overrides the parked default: 9000".to_string()
        )]
    );
    let r = row(&e, d2);
    assert_eq!(r.title, "Which port?: 8080");
    assert_eq!(r.who, Who::AgentDefaultUnconfirmed);
    assert_eq!(default_answered(&fx), [(d2, false)]);
    let over = decisions(&fx);
    assert_eq!(over.len(), 1);
    assert_eq!(over[0].title, "Which port?: 8080 → owner: 9000");
    assert_eq!(
        over[0].why,
        "Owner overrode the agent default logged 2026-12-17"
    );
    assert_eq!(over[0].who, Who::Owner);
    assert_eq!(exported(&fx), [over[0].id]);

    // Answered once: a second answer neither logs nor persists anything.
    let (out, fx) = answer(&mut e, &p.id, Choice::Text("9001".into()));
    assert_ne!(out, AnswerOutcome::Accepted);
    assert!(decisions(&fx).is_empty() && default_answered(&fx).is_empty());
}

fn default_answered(fx: &[Effect]) -> Vec<(pelhaim_core::DecisionId, bool)> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::Persist(
                OwnerEvent::DefaultAnswered {
                    original,
                    confirmed,
                },
                _,
            ) => Some((*original, *confirmed)),
            _ => None,
        })
        .collect()
}

fn exported(fx: &[Effect]) -> Vec<pelhaim_core::DecisionId> {
    fx.iter()
        .filter_map(|f| match f {
            Effect::ExportDecision(d) => Some(d.id),
            _ => None,
        })
        .collect()
}

#[test]
fn send_to_observed_train_does_nothing() {
    let mut e = eng();
    let k = SessionKey::claude("O");
    discover_in(&mut e, &k, None, t("09:00:00"));
    tag(&mut e, &k, "pelhaim-project: proj\nDo things");
    prompt(&mut e, &k, "Do things", t("09:00:01"));
    let train = e.snapshot().trains.values().next().unwrap().id;
    let before = e.snapshot();
    let fx = cmd(
        &mut e,
        Command::SendToTrain {
            train,
            text: "hello".into(),
            at: t("09:01:00"),
        },
    );
    assert!(fx.is_empty());
    let s = e.snapshot();
    assert_eq!(s.trains, before.trains);
    assert_eq!(s.alerts, before.alerts);
    // Stream input for a train pelhaim never launched is ignored too.
    assert!(
        orch(
            &mut e,
            OrchEvent::TurnEnded {
                train,
                final_text: None
            }
        )
        .is_empty()
    );
    assert!(open_alerts(&e.snapshot()).is_empty());
}

#[test]
fn checking_holds_keep_awake() {
    let quiet = eng_with(|c| c.include_observed = false);
    let (mut e, train) = running_in(quiet, Tool::Claude, Some(SessionKey::claude("S")));
    assert_eq!(
        e.snapshot().keep_awake.count,
        1,
        "§8.6: a launched Working train holds"
    );
    orch(
        &mut e,
        OrchEvent::TurnEnded {
            train,
            final_text: None,
        },
    );
    tick(&mut e, t("09:30:00"));
    let s = e.snapshot();
    assert_eq!(s.keep_awake.count, 0);
    assert!(!s.keep_awake.held, "released 60 s after the last train");

    let st = stopped_alerts(&s)[0].id.clone();
    answer(&mut e, &st, Choice::Options(vec![0]));
    let fx = tick(&mut e, t("09:30:01"));
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Checking);
    assert_eq!(e.snapshot().keep_awake.count, 1);
    assert!(e.snapshot().keep_awake.held);
    assert!(fx.contains(&Effect::KeepAwake(pelhaim_core::KeepAwakeAction::Hold)));
}

/// Task 14: a job the orchestrator cannot carry out is never silent. One that leaves its
/// train unable to run (no process, spawn failure) fails the station, with Retry; any other
/// raises a Failure and leaves the station alone.
#[test]
fn job_failed_is_a_visible_failure() {
    let (mut e, train) = running();
    orch(
        &mut e,
        OrchEvent::JobFailed {
            what: "fill pull requests".into(),
            train: None,
            reason: "git log: bad revision".into(),
        },
    );
    let s = e.snapshot();
    let f = alert_of(&s, |k| matches!(k, AlertKind::Failure { .. }));
    assert_eq!(f.line, LineKey::Dispatch);
    let AlertKind::Failure { reason } = &f.kind else {
        unreachable!()
    };
    assert!(
        reason.contains("fill pull requests") && reason.contains("bad revision"),
        "{reason}"
    );
    assert_eq!(
        status(&e, "a"),
        StationStatus::Active,
        "not a station failure"
    );

    orch(
        &mut e,
        OrchEvent::JobFailed {
            what: "launch".into(),
            train: Some(train),
            reason: "No such file or directory".into(),
        },
    );
    let s = e.snapshot();
    assert_eq!(status(&e, "a"), StationStatus::Failed);
    assert!(matches!(s.trains[&train].state, TrainState::Failed(_)));
    let failures: Vec<Alert> = open_alerts(&s)
        .into_iter()
        .filter(|a| a.train == Some(train))
        .collect();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].line, proj());
    let AlertKind::Failure { reason } = &failures[0].kind else {
        unreachable!()
    };
    assert!(
        reason.contains("launch") && reason.contains("Retry"),
        "{reason}"
    );

    // Once the station is no longer Active, a train's failed job is only reported.
    orch(
        &mut e,
        OrchEvent::JobFailed {
            what: "send".into(),
            train: Some(train),
            reason: "no process".into(),
        },
    );
    let s = e.snapshot();
    assert_eq!(status(&e, "a"), StationStatus::Failed);
    assert!(
        open_alerts(&s).iter().any(|a| matches!(&a.kind,
        AlertKind::Failure { reason } if reason.contains("send") && reason.contains("no process")))
    );
}

/// Owner 2026-12-21: a failed train takes no sends until its station is retried; the
/// refusal is a Failure the owner sees, and Retry clears it.
#[test]
fn send_to_failed_train_is_refused_until_retry() {
    let (mut e, train) = running();
    orch(
        &mut e,
        OrchEvent::Exited {
            train,
            code: Some(2),
        },
    );
    assert_eq!(status(&e, "a"), StationStatus::Failed);

    let fx = cmd(
        &mut e,
        Command::SendToTrain {
            train,
            text: "try again".into(),
            at: t("09:25:00"),
        },
    );
    assert!(jobs(&fx).is_empty(), "{:?}", jobs(&fx));
    let refused = AlertId(format!("send-refused:{}", train.0));
    let s = e.snapshot();
    let a = open_alerts(&s)
        .into_iter()
        .find(|a| a.id == refused)
        .expect("the refusal is shown");
    let AlertKind::Failure { reason } = &a.kind else {
        panic!("{a:?}")
    };
    assert!(reason.contains("Retry the station"), "{reason}");
    assert_eq!(a.train, Some(train));
    assert_eq!(status(&e, "a"), StationStatus::Failed);

    let station = station_of(&e.snapshot(), "a");
    let fx = cmd(
        &mut e,
        Command::RetryStation {
            station,
            at: t("09:26:00"),
        },
    );
    assert!(jobs(&fx).iter().any(|j| matches!(j, Job::Launch(_))));
    assert!(
        !open_alerts(&e.snapshot()).iter().any(|a| a.id == refused),
        "Retry clears the refusal"
    );
    let fx = cmd(
        &mut e,
        Command::SendToTrain {
            train,
            text: "and this".into(),
            at: t("09:27:00"),
        },
    );
    // The retried turn is running, so the message waits for it to end.
    assert!(sends(&fx).is_empty());
    let fx = orch(
        &mut e,
        OrchEvent::TurnEnded {
            train,
            final_text: None,
        },
    );
    assert_eq!(sends(&fx), [(train, "and this".to_string())]);
}

fn queued(e: &Engine) -> Vec<(String, bool)> {
    e.snapshot()
        .queued
        .into_iter()
        .map(|m| (m.text, m.redirect))
        .collect()
}

fn send_text(e: &mut Engine, train: TrainId, text: &str) -> Vec<Effect> {
    cmd(
        e,
        Command::SendToTrain {
            train,
            text: text.into(),
            at: t("09:25:00"),
        },
    )
}

fn end_turn(e: &mut Engine, train: TrainId) -> Vec<Effect> {
    orch(
        e,
        OrchEvent::TurnEnded {
            train,
            final_text: None,
        },
    )
}

#[test]
fn messages_to_a_busy_train_queue_and_go_one_per_turn() {
    let (mut e, train) = running();
    assert!(sends(&send_text(&mut e, train, "first")).is_empty());
    assert!(sends(&send_text(&mut e, train, "second")).is_empty());
    assert_eq!(
        queued(&e),
        [("first".to_string(), false), ("second".to_string(), false)]
    );
    assert_eq!(
        sends(&end_turn(&mut e, train)),
        [(train, "first".to_string())]
    );
    assert_eq!(queued(&e), [("second".to_string(), false)]);
    assert_eq!(
        sends(&end_turn(&mut e, train)),
        [(train, "second".to_string())]
    );
    assert!(queued(&e).is_empty());
    assert!(sends(&end_turn(&mut e, train)).is_empty());
    // Idle now: a message goes straight out.
    assert_eq!(
        sends(&send_text(&mut e, train, "third")),
        [(train, "third".to_string())]
    );
}

#[test]
fn a_queued_message_can_be_cancelled() {
    let (mut e, train) = running();
    send_text(&mut e, train, "keep");
    send_text(&mut e, train, "drop");
    let id = e.snapshot().queued[1].id;
    cmd(&mut e, Command::CancelQueued { train, id });
    assert_eq!(queued(&e), [("keep".to_string(), false)]);
    assert_eq!(
        sends(&end_turn(&mut e, train)),
        [(train, "keep".to_string())]
    );
    assert!(sends(&end_turn(&mut e, train)).is_empty());
}

#[test]
fn redirect_interrupts_and_sends_when_stopped() {
    let (mut e, train) = running();
    send_text(&mut e, train, "later");
    let fx = cmd(
        &mut e,
        Command::Redirect {
            train,
            text: "do this instead".into(),
            at: t("09:25:00"),
        },
    );
    assert!(
        jobs(&fx)
            .iter()
            .any(|j| matches!(j, Job::Stop { train: t } if *t == train))
    );
    assert!(sends(&fx).is_empty());
    assert_eq!(
        queued(&e),
        [
            ("do this instead".to_string(), true),
            ("later".to_string(), false)
        ]
    );
    let fx = orch(
        &mut e,
        OrchEvent::Stopped {
            train,
            session_alive: true,
        },
    );
    assert_eq!(sends(&fx), [(train, "do this instead".to_string())]);
    assert!(
        jobs(&fx)
            .iter()
            .any(|j| matches!(j, Job::Send { redirect: true, .. }))
    );
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Working);
    let fx = end_turn(&mut e, train);
    assert_eq!(sends(&fx), [(train, "later".to_string())]);
    assert!(jobs(&fx).iter().any(|j| matches!(
        j,
        Job::Send {
            redirect: false,
            ..
        }
    )));
}

/// Review H: the turn ends on its own just before the redirect's interrupt lands. The
/// redirect waits for that late `Stopped`, so the train is not left showing "stopped by
/// owner" and idle while the redirect's turn runs, and later messages still queue.
#[test]
fn redirect_racing_a_turn_end_waits_for_the_late_stop() {
    let (mut e, train) = running();
    let fx = cmd(
        &mut e,
        Command::Redirect {
            train,
            text: "do this instead".into(),
            at: t("09:25:00"),
        },
    );
    assert_eq!(
        jobs(&fx)
            .iter()
            .filter(|j| matches!(j, Job::Stop { .. }))
            .count(),
        1
    );
    assert!(sends(&end_turn(&mut e, train)).is_empty());
    // Not yet Stopped: a plain message and a second redirect queue, and no second interrupt.
    assert!(sends(&send_text(&mut e, train, "later")).is_empty());
    let fx = cmd(
        &mut e,
        Command::Redirect {
            train,
            text: "and this".into(),
            at: t("09:25:30"),
        },
    );
    assert!(jobs(&fx).is_empty(), "{:?}", jobs(&fx));
    assert_eq!(
        queued(&e),
        [
            ("do this instead".to_string(), true),
            ("and this".to_string(), true),
            ("later".to_string(), false)
        ]
    );

    let fx = orch(
        &mut e,
        OrchEvent::Stopped {
            train,
            session_alive: true,
        },
    );
    assert_eq!(sends(&fx), [(train, "do this instead".to_string())]);
    let s = e.snapshot();
    assert_eq!(s.trains[&train].state, TrainState::Working);
    assert_ne!(s.trains[&train].label, "stopped by owner");
    // Re-review 2026-12-21: the turn's "stopped without declaring" alert is answered by it.
    assert!(
        !s.alerts
            .iter()
            .any(|a| a.is_open() && matches!(a.kind, AlertKind::Stopped { .. })),
        "{:?}",
        s.alerts
    );
    // The redirect's turn is running: the next message waits for it.
    assert!(sends(&send_text(&mut e, train, "last")).is_empty());
    assert_eq!(
        sends(&end_turn(&mut e, train)),
        [(train, "and this".to_string())]
    );
}

/// Re-review 2026-12-21: a plain Stop racing a turn that ends on its own waits for the late
/// `Stopped` too, so a queued message is not sent into a turn that then reads as stopped.
#[test]
fn stop_racing_a_turn_end_waits_for_the_late_stop() {
    let (mut e, train) = running();
    send_text(&mut e, train, "later");
    let fx = cmd(
        &mut e,
        Command::StopTrain {
            train,
            at: t("09:25:00"),
        },
    );
    assert!(jobs(&fx).iter().any(|j| matches!(j, Job::Stop { .. })));
    assert!(
        sends(&end_turn(&mut e, train)).is_empty(),
        "held for the Stopped"
    );
    assert!(sends(&send_text(&mut e, train, "more")).is_empty());
    let fx = orch(
        &mut e,
        OrchEvent::Stopped {
            train,
            session_alive: true,
        },
    );
    assert!(
        sends(&fx).is_empty(),
        "a plain stop sends nothing by itself"
    );
    assert_eq!(
        queued(&e),
        [("later".to_string(), false), ("more".to_string(), false)]
    );
    assert_eq!(
        sends(&send_text(&mut e, train, "now")),
        [(train, "later".to_string())]
    );
}

/// Re-review 2026-12-21: a stop with no process to interrupt fails as a job, not the station,
/// and ends the wait; the redirect goes out when the turn ends.
#[test]
fn a_failed_stop_job_ends_the_wait() {
    let (mut e, train) = running();
    cmd(
        &mut e,
        Command::Redirect {
            train,
            text: "go".into(),
            at: t("09:25:00"),
        },
    );
    orch(
        &mut e,
        OrchEvent::JobFailed {
            what: "stop".into(),
            train: Some(train),
            reason: "no process".into(),
        },
    );
    let s = e.snapshot();
    assert!(!matches!(s.trains[&train].state, TrainState::Failed(_)));
    assert!(
        s.alerts
            .iter()
            .any(|a| a.is_open() && a.id.0 == format!("job-failed:stop:{}", train.0))
    );
    assert_eq!(sends(&end_turn(&mut e, train)), [(train, "go".to_string())]);
}

/// Re-review 2026-12-21: a failed Stop on an idle train sends nothing; queued messages wait,
/// as after any plain Stop.
#[test]
fn a_failed_stop_on_an_idle_train_keeps_the_queue_waiting() {
    let (mut e, train) = running();
    send_text(&mut e, train, "later");
    cmd(
        &mut e,
        Command::StopTrain {
            train,
            at: t("09:25:00"),
        },
    );
    orch(
        &mut e,
        OrchEvent::Stopped {
            train,
            session_alive: true,
        },
    );
    cmd(
        &mut e,
        Command::StopTrain {
            train,
            at: t("09:26:00"),
        },
    );
    let fx = orch(
        &mut e,
        OrchEvent::JobFailed {
            what: "stop".into(),
            train: Some(train),
            reason: "no process".into(),
        },
    );
    assert!(sends(&fx).is_empty(), "{:?}", sends(&fx));
    assert_eq!(queued(&e), [("later".to_string(), false)]);
}

/// Owner ruling 2026-12-22: Stop with no process to interrupt raises nothing; the wait ends and
/// a waiting redirect goes out when the turn ends.
#[test]
fn nothing_to_stop_is_silent_and_ends_the_wait() {
    let (mut e, train) = running();
    cmd(
        &mut e,
        Command::Redirect {
            train,
            text: "go".into(),
            at: t("09:25:00"),
        },
    );
    let open_before = e.snapshot().alerts.iter().filter(|a| a.is_open()).count();
    let fx = orch(&mut e, OrchEvent::NothingToStop { train });
    assert!(sends(&fx).is_empty());
    let s = e.snapshot();
    assert!(!matches!(s.trains[&train].state, TrainState::Failed(_)));
    assert_eq!(
        s.alerts.iter().filter(|a| a.is_open()).count(),
        open_before,
        "no alert: {:?}",
        s.alerts
    );
    assert_eq!(sends(&end_turn(&mut e, train)), [(train, "go".to_string())]);
}

#[test]
fn nothing_to_stop_on_an_idle_train_keeps_the_queue_waiting() {
    let (mut e, train) = running();
    send_text(&mut e, train, "later");
    cmd(
        &mut e,
        Command::StopTrain {
            train,
            at: t("09:25:00"),
        },
    );
    orch(
        &mut e,
        OrchEvent::Stopped {
            train,
            session_alive: true,
        },
    );
    cmd(
        &mut e,
        Command::StopTrain {
            train,
            at: t("09:26:00"),
        },
    );
    let fx = orch(&mut e, OrchEvent::NothingToStop { train });
    assert!(sends(&fx).is_empty(), "{:?}", sends(&fx));
    assert_eq!(queued(&e), [("later".to_string(), false)]);
    assert!(
        !e.snapshot()
            .alerts
            .iter()
            .any(|a| a.is_open() && matches!(a.kind, AlertKind::Failure { .. }))
    );
}

/// An exit instead of the interrupt's `Stopped` leaves nothing to wait for.
#[test]
fn an_exit_clears_a_pending_redirect_interrupt() {
    let (mut e, train) = running();
    cmd(
        &mut e,
        Command::Redirect {
            train,
            text: "go".into(),
            at: t("09:25:00"),
        },
    );
    end_turn(&mut e, train);
    orch(
        &mut e,
        OrchEvent::Exited {
            train,
            code: Some(0),
        },
    );
    let fx = cmd(
        &mut e,
        Command::Redirect {
            train,
            text: "again".into(),
            at: t("09:26:00"),
        },
    );
    assert_eq!(sends(&fx), [(train, "go".to_string())]);
}

#[test]
fn a_plain_stop_keeps_queued_messages_waiting() {
    let (mut e, train) = running();
    send_text(&mut e, train, "later");
    cmd(
        &mut e,
        Command::StopTrain {
            train,
            at: t("09:25:00"),
        },
    );
    let fx = orch(
        &mut e,
        OrchEvent::Stopped {
            train,
            session_alive: true,
        },
    );
    assert!(sends(&fx).is_empty());
    assert_eq!(queued(&e), [("later".to_string(), false)]);
    // The owner's next message goes behind it, and the older one is sent first.
    assert_eq!(
        sends(&send_text(&mut e, train, "now")),
        [(train, "later".to_string())]
    );
}

#[test]
fn redirect_to_an_idle_train_sends_at_once() {
    let (mut e, train) = running();
    end_turn(&mut e, train);
    let fx = cmd(
        &mut e,
        Command::Redirect {
            train,
            text: "go".into(),
            at: t("09:25:00"),
        },
    );
    assert!(!jobs(&fx).iter().any(|j| matches!(j, Job::Stop { .. })));
    assert_eq!(sends(&fx), [(train, "go".to_string())]);
}

fn awake(e: &Engine) -> (bool, u32) {
    let k = e.snapshot().keep_awake;
    (k.held, k.count)
}

/// Owner 2026-12-21: a taken-over train stays Detached but holds keep-awake while observe
/// sees its session working; a turn left open by a closed terminal ages out.
#[test]
fn taken_over_train_holds_keep_awake_while_its_session_works() {
    let (mut e, train) = running();
    let k = SessionKey::claude("S");
    assert_eq!(awake(&e), (true, 1));
    take_over(&mut e, train);
    assert_eq!(awake(&e).1, 0, "nothing seen working yet");

    prompt(&mut e, &k, "carry on", t("09:21:00"));
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Detached);
    assert_eq!(awake(&e), (true, 1));
    tool_open(&mut e, &k, "c1", "Edit", t("09:22:00"));
    tool_close(&mut e, &k, "c1", t("09:22:05"));
    assert_eq!(awake(&e).1, 1);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Detached);

    turn_end(&mut e, &k, None, t("09:23:00"));
    assert_eq!(awake(&e).1, 0);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Detached);
    tick(&mut e, t("09:23:30"));
    let fx = tick(&mut e, t("09:24:01"));
    assert!(fx.contains(&Effect::KeepAwake(pelhaim_core::KeepAwakeAction::Release)));

    let fx = prompt(&mut e, &k, "more", t("09:25:00"));
    assert!(fx.contains(&Effect::KeepAwake(pelhaim_core::KeepAwakeAction::Hold)));
    // No write for the stall timeout (10 min): the turn no longer holds.
    tick(&mut e, t("09:34:59"));
    assert_eq!(awake(&e).1, 1);
    tick(&mut e, t("09:35:00"));
    assert_eq!(awake(&e).1, 0);
    assert_eq!(e.snapshot().trains[&train].state, TrainState::Detached);
}
