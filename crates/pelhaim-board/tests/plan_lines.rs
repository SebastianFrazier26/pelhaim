use std::path::PathBuf;

use pelhaim_board::scene::inset::info_lines;
use pelhaim_board::{
    Mods, PaletteKind, SceneInput, UiInput, UiKey, ViewState, a11y_tree, board_layout, build_scene,
    line_trains, on_input, palette, state_rank, sync,
};
use pelhaim_core::testkit::{self, launch_cfg, plan4, ts};
use pelhaim_core::{
    AlertId, Answer, AnswerOutcome, Choice, Command, Effect, Engine, Input, Job, LineKey,
    OrchEvent, Origin, RefSnapshot, RestoredState, Signal, Snapshot, StationStatus, TrainState, Ts,
};

fn t(hms: &str) -> Ts {
    ts(&format!("2026-12-17T{hms}Z"))
}

fn proj() -> LineKey {
    LineKey::Project("proj".into())
}

/// A drafted plan4 on `proj`: one plan track with four stations and no train.
fn drafted() -> (Engine, AlertId) {
    let mut e = Engine::new(launch_cfg(&["proj"]), RestoredState::default());
    testkit::tick(&mut e, t("09:00:00"));
    let fx = e.apply(Input::Command(Command::PlanGoal {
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
    e.apply(Input::Orch(OrchEvent::PlanDrafted {
        req,
        steps: plan4(),
    }));
    let alert = e
        .snapshot()
        .alerts
        .iter()
        .find(|a| a.is_open())
        .unwrap()
        .id
        .clone();
    (e, alert)
}

fn ready(e: &mut Engine, step: &str) {
    let station = e
        .snapshot()
        .stations
        .values()
        .find(|s| s.plan.as_ref().is_some_and(|(_, id)| id == step))
        .unwrap()
        .id;
    e.apply(Input::Orch(OrchEvent::WorktreeReady {
        station,
        path: PathBuf::from(format!("/wt/proj/{step}")),
        refs: RefSnapshot::default(),
    }));
}

/// Every board entry point a frame runs, so a track with no train cannot panic any of them.
fn frame(snap: &Snapshot) {
    let mut view = ViewState::default();
    sync(&mut view, snap);
    let inp = SceneInput {
        snap,
        view: &view,
        viewport: (1600.0, 900.0),
        now_s: 0.0,
        palette: PaletteKind::Matte,
        reduced_motion: false,
    };
    let scene = build_scene(&inp);
    let layout = board_layout(snap, 1600.0);
    a11y_tree(snap, &view);
    let p = palette(PaletteKind::Matte);
    for t in snap.trains.values() {
        info_lines(snap, t, &p);
    }
    for key in [UiKey::Tab, UiKey::Down, UiKey::Up, UiKey::Enter, UiKey::Esc] {
        let ev = UiInput::Key(key, Mods::default());
        on_input(&mut view, &scene, snap, &layout, (1600.0, 900.0), 0.0, ev);
    }
    for (x, y) in [(800.0, 100.0), (800.0, 300.0)] {
        let ev = UiInput::Click {
            x,
            y,
            double: false,
        };
        on_input(&mut view, &scene, snap, &layout, (1600.0, 900.0), 0.0, ev);
    }
}

#[test]
fn a_line_with_only_planned_stations_draws_without_a_train() {
    let (e, _) = drafted();
    let s = e.snapshot();
    let l = s.lines.iter().find(|l| l.key == proj()).unwrap();
    assert_eq!(l.tracks.len(), 1);
    assert!(l.active);
    assert!(s.trains.is_empty());
    assert!(
        line_trains(&s).iter().all(|lt| lt.line != proj()),
        "owner A: no train until an agent runs"
    );
    frame(&s);
}

#[test]
fn parallel_chains_fold_into_one_line_train() {
    let (mut e, alert) = drafted();
    let (out, _) = e.answer(
        Answer {
            alert_id: alert,
            choice: Choice::Options(vec![0]),
            origin: Origin::Local,
        },
        t("09:05:00"),
    );
    assert_eq!(out, AnswerOutcome::Accepted);
    frame(&e.snapshot());
    ready(&mut e, "a");
    let a = e
        .snapshot()
        .stations
        .values()
        .find(|s| s.title == "Lay the groundwork")
        .unwrap()
        .id;
    e.settle_station_for_test(a, StationStatus::Done, t("10:00:00"));
    ready(&mut e, "b");
    ready(&mut e, "c");

    let s = e.snapshot();
    let working = s
        .trains
        .values()
        .filter(|t| t.state == TrainState::Working)
        .count();
    assert_eq!(working, 2, "b and c are two agents");
    let lts: Vec<_> = line_trains(&s)
        .into_iter()
        .filter(|lt| lt.line == proj())
        .collect();
    assert_eq!(lts.len(), 1, "owner F: one train on the line");
    assert_eq!(lts[0].members.len(), 3, "a (done), b and c");
    assert_eq!(lts[0].state(&s), &TrainState::Working);
    frame(&s);
}

#[test]
fn waiting_agent_makes_line_train_waiting() {
    let (mut e, alert) = drafted();
    e.answer(
        Answer {
            alert_id: alert,
            choice: Choice::Options(vec![0]),
            origin: Origin::Local,
        },
        t("09:05:00"),
    );
    ready(&mut e, "a");
    let a = e
        .snapshot()
        .stations
        .values()
        .find(|s| s.title == "Lay the groundwork")
        .unwrap()
        .id;
    e.settle_station_for_test(a, StationStatus::Done, t("10:00:00"));
    ready(&mut e, "b");
    ready(&mut e, "c");
    let c = e
        .snapshot()
        .trains
        .values()
        .find(|t| t.session.0.contains("/c-"))
        .unwrap()
        .id;
    e.apply(Input::Orch(OrchEvent::Signal {
        train: c,
        signal: Signal::Ask {
            questions: vec![testkit::question("Input", "Reject or clamp?", &["Reject"])],
        },
    }));

    let s = e.snapshot();
    assert!(matches!(s.trains[&c].state, TrainState::Waiting(_)));
    let lts: Vec<_> = line_trains(&s)
        .into_iter()
        .filter(|lt| lt.line == proj())
        .collect();
    assert_eq!(lts.len(), 1);
    assert!(
        matches!(lts[0].state(&s), TrainState::Waiting(_)),
        "owner F: waiting beats working"
    );
    frame(&s);
}

#[test]
fn m2_states_rank_in_the_owner_order() {
    let order = [
        TrainState::DoneAwaitingSignoff(AlertId("s".into())),
        TrainState::Failed("x".into()),
        TrainState::Checking,
        TrainState::Stalled,
        TrainState::Idle,
        TrainState::Detached,
        TrainState::Done,
    ];
    for w in order.windows(2) {
        assert!(state_rank(&w[0]) < state_rank(&w[1]), "{w:?}");
    }
    assert_eq!(
        state_rank(&TrainState::DoneAwaitingSignoff(AlertId("s".into()))),
        state_rank(&TrainState::Waiting(AlertId("q".into())))
    );
    assert_eq!(
        state_rank(&TrainState::Checking),
        state_rank(&TrainState::Working)
    );
}
