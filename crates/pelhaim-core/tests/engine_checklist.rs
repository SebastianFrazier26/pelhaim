use std::path::PathBuf;

use pelhaim_core::conversation::{Checklist, ChecklistItem, ChecklistState};
use pelhaim_core::testkit::*;
use pelhaim_core::{
    AlertKind, AnswerOutcome, Choice, Command, Effect, Engine, Event, Input, Job, OrchEvent,
    Origin, OwnerEvent, RestoredState, SessionKey, Signal, Snapshot, TrainId, Ts,
};

fn t(hms: &str) -> Ts {
    ts(&format!("2026-12-28T{hms}Z"))
}

fn items() -> Vec<ChecklistItem> {
    vec![
        ChecklistItem {
            text: "Read the plan".into(),
            state: ChecklistState::Done,
        },
        ChecklistItem {
            text: "Write the tests".into(),
            state: ChecklistState::Active,
        },
        ChecklistItem {
            text: "Commit".into(),
            state: ChecklistState::Pending,
        },
    ]
}

fn observed(key: &SessionKey) -> Engine {
    let mut e = engine(&["proj"]);
    discover_in(&mut e, key, None, t("10:00:00"));
    e
}

fn train_of<'a>(s: &'a Snapshot, key: &SessionKey) -> &'a pelhaim_core::Train {
    s.trains.values().find(|t| &t.session == key).unwrap()
}

#[test]
fn checklist_event_sets_train_checklist() {
    let k = SessionKey::claude("S1");
    let mut e = observed(&k);
    e.apply(ev(Event::Checklist {
        key: k.clone(),
        items: items(),
        at: t("10:01:00"),
    }));
    let snap = e.snapshot();
    assert_eq!(
        train_of(&snap, &k).checklist,
        Some(Checklist { items: items() })
    );
    e.apply(ev(Event::Checklist {
        key: k.clone(),
        items: items()[..1].to_vec(),
        at: t("10:02:00"),
    }));
    let snap = e.snapshot();
    assert_eq!(
        train_of(&snap, &k).checklist.as_ref().unwrap().items.len(),
        1
    );
}

#[test]
fn current_tool_set_and_cleared_at_turn_end() {
    let k = SessionKey::claude("S1");
    let mut e = observed(&k);
    tool_open(&mut e, &k, "t1", "Bash", t("10:01:00"));
    assert_eq!(
        train_of(&e.snapshot(), &k).current_tool.as_deref(),
        Some("Bash")
    );
    tool_open(&mut e, &k, "t2", "Read", t("10:01:10"));
    assert_eq!(
        train_of(&e.snapshot(), &k).current_tool.as_deref(),
        Some("Read")
    );
    turn_end(&mut e, &k, None, t("10:02:00"));
    assert_eq!(train_of(&e.snapshot(), &k).current_tool, None);
}

fn orch(e: &mut Engine, o: OrchEvent) -> Vec<Effect> {
    e.apply(Input::Orch(o))
}

/// Step `a` Active and launched as `claude:S`, with parking allowed.
fn launched() -> (Engine, TrainId) {
    let mut c = launch_cfg(&["proj"]);
    c.launch
        .as_mut()
        .unwrap()
        .projects
        .get_mut("proj")
        .unwrap()
        .park_when_blocked = true;
    let mut e = Engine::new(c, RestoredState::default());
    tick(&mut e, t("09:00:00"));
    let fx = e.apply(Input::Command(Command::PlanGoal {
        project: "proj".into(),
        goal: "Ship".into(),
        at: t("09:00:00"),
    }));
    let req = fx
        .iter()
        .find_map(|f| match f {
            Effect::Job(Job::Plan(r)) => Some(r.id),
            _ => None,
        })
        .unwrap();
    orch(
        &mut e,
        OrchEvent::PlanDrafted {
            req,
            steps: vec![step("a", "Lay the groundwork", &[], 1.0)],
        },
    );
    let review = e
        .snapshot()
        .alerts
        .iter()
        .find(|a| matches!(a.kind, AlertKind::PlanReview { .. }))
        .unwrap()
        .id
        .clone();
    let (out, _) = e.answer(
        pelhaim_core::Answer {
            alert_id: review,
            choice: Choice::Options(vec![0]),
            origin: Origin::Local,
        },
        t("09:01:00"),
    );
    assert_eq!(out, AnswerOutcome::Accepted);
    let snap = e.snapshot();
    let station = snap
        .stations
        .values()
        .find(|s| s.plan.is_some())
        .unwrap()
        .id;
    orch(
        &mut e,
        OrchEvent::WorktreeReady {
            station,
            path: PathBuf::from("/wt/proj/a"),
            refs: Default::default(),
        },
    );
    let train = e
        .snapshot()
        .trains
        .values()
        .find(|t| t.worktree.is_some())
        .unwrap()
        .id;
    orch(
        &mut e,
        OrchEvent::Launched {
            train,
            key: Some(SessionKey::claude("S")),
        },
    );
    (e, train)
}

#[test]
fn launched_checklist_rekeyed() {
    let (mut e, train) = launched();
    orch(
        &mut e,
        OrchEvent::Train {
            train,
            event: Event::Checklist {
                key: SessionKey("stream:any".into()),
                items: items(),
                at: t("09:10:00"),
            },
        },
    );
    let snap = e.snapshot();
    assert_eq!(
        snap.trains[&train].checklist,
        Some(Checklist { items: items() })
    );
}

#[test]
fn decision_on_train_alert_names_session() {
    let k = SessionKey::claude("S1");
    let mut e = observed(&k);
    tag(&mut e, &k, "pelhaim-project: proj\nGo");
    tool_open(&mut e, &k, "q1", "AskUserQuestion", t("10:01:00"));
    ask(
        &mut e,
        &k,
        "q1",
        vec![question("Stage", "Proceed?", &["Yes", "No"])],
        t("10:01:00"),
    );
    answered(&mut e, &k, "q1", "Yes", t("10:02:00"));
    let alert = e
        .snapshot()
        .alerts
        .iter()
        .find(|a| matches!(a.kind, AlertKind::Question { .. }))
        .unwrap()
        .id
        .clone();
    e.apply(Input::Command(Command::LogDecision {
        alert,
        project: None,
        at: t("10:03:00"),
    }));
    let d = e.snapshot().decisions_recent;
    assert_eq!(d.len(), 1);
    assert_eq!(d[0].session, Some(k));

    // A parked default is recorded before its alert exists: the train is named directly.
    let (mut e, train) = launched();
    let fx = orch(
        &mut e,
        OrchEvent::Signal {
            train,
            signal: Signal::Park {
                question: "Which db?".into(),
                default: "sqlite".into(),
                why: "simplest".into(),
            },
        },
    );
    let logged = fx.iter().find_map(|f| match f {
        Effect::Persist(OwnerEvent::DecisionLogged(d), _) => Some(d.clone()),
        _ => None,
    });
    assert_eq!(logged.unwrap().session, Some(SessionKey::claude("S")));
}

fn failures(s: &Snapshot) -> Vec<String> {
    s.alerts
        .iter()
        .filter(|a| a.is_open())
        .filter_map(|a| match &a.kind {
            AlertKind::Failure { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn conversations_failed_raises_one_failure_and_resumed_clears() {
    let mut e = engine(&["proj"]);
    let reason = "saving conversations stopped: x is a symlink".to_string();
    orch(
        &mut e,
        OrchEvent::ConversationsFailed {
            reason: reason.clone(),
        },
    );
    orch(
        &mut e,
        OrchEvent::ConversationsFailed {
            reason: "again".into(),
        },
    );
    let snap = e.snapshot();
    assert_eq!(failures(&snap), [reason]);
    let alert = snap.alerts.iter().find(|a| a.is_open()).unwrap();
    assert_eq!(alert.id.0, pelhaim_core::orch::CONVERSATIONS_ALERT);
    orch(&mut e, OrchEvent::ConversationsResumed);
    assert!(failures(&e.snapshot()).is_empty());
    let fx = orch(&mut e, OrchEvent::ConversationsResumed);
    assert!(fx.is_empty());
}

#[test]
fn conversations_retry_runs_the_writer_retry() {
    let mut e = engine(&["proj"]);
    orch(
        &mut e,
        OrchEvent::ConversationsFailed {
            reason: "saving conversations stopped: x".into(),
        },
    );
    let alert = pelhaim_core::AlertId(pelhaim_core::orch::CONVERSATIONS_ALERT.into());
    assert_eq!(
        pelhaim_core::RetryableJob::from_alert(&alert),
        Some(pelhaim_core::RetryableJob::Conversations)
    );
    let fx = e.apply(Input::Command(Command::RetryJob {
        alert: alert.clone(),
    }));
    assert!(fx.contains(&Effect::Job(Job::RetryConversations)), "{fx:?}");
    assert!(failures(&e.snapshot()).is_empty());
    let fx = e.apply(Input::Command(Command::RetryJob { alert }));
    assert!(!fx.contains(&Effect::Job(Job::RetryConversations)));
}
