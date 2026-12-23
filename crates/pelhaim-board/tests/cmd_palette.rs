//! M3a: the command palette and its pickers.

use pelhaim_board::cmdpal::{Stage, TrainAct, entries};
use pelhaim_board::{
    Hit, Layout, Mods, PaletteKind, Scene, SceneInput, UiAction, UiInput, UiKey, ViewState,
    a11y_tree, board_layout, build_scene, on_input,
};
use pelhaim_core::testkit::sample_board;
use pelhaim_core::{Command, QueuedMessage, RuntimeRef, Snapshot, TrainId, TrainState};

const VP: (f32, f32) = (1600.0, 900.0);
const T: TrainId = TrainId(7);

fn board() -> Snapshot {
    let mut snap = sample_board();
    snap.launch_enabled = true;
    let t = snap.trains.get_mut(&T).unwrap();
    t.runtime = RuntimeRef::LaunchedClaude {
        session_id: "S".into(),
    };
    t.state = TrainState::Working;
    snap
}

fn scene(snap: &Snapshot, view: &ViewState) -> Scene {
    build_scene(&SceneInput {
        snap,
        view,
        viewport: VP,
        now_s: 0.0,
        palette: PaletteKind::Matte,
        reduced_motion: false,
        review: None,
    })
}

fn send(view: &mut ViewState, snap: &Snapshot, ev: UiInput) -> Vec<UiAction> {
    let s = scene(snap, view);
    let l: Layout = board_layout(snap, VP.0);
    on_input(view, &s, snap, &l, VP, 5.0, ev)
}

fn key(view: &mut ViewState, snap: &Snapshot, k: UiKey) -> Vec<UiAction> {
    send(view, snap, UiInput::Key(k, Mods::default()))
}

fn cmd_k(view: &mut ViewState, snap: &Snapshot) {
    send(
        view,
        snap,
        UiInput::Key(
            UiKey::Char('k'),
            Mods {
                shift: false,
                cmd: true,
            },
        ),
    );
}

fn typed(view: &mut ViewState, snap: &Snapshot, s: &str) {
    for c in s.chars() {
        key(view, snap, UiKey::Char(c));
    }
}

#[test]
fn cmd_k_opens_and_closes_and_esc_steps_back() {
    let snap = board();
    let mut view = ViewState::default();
    cmd_k(&mut view, &snap);
    assert_eq!(view.cmd_palette.as_ref().unwrap().stage, Stage::Actions);
    typed(&mut view, &snap, "message");
    key(&mut view, &snap, UiKey::Enter);
    assert_eq!(
        view.cmd_palette.as_ref().unwrap().stage,
        Stage::Train(TrainAct::Message)
    );
    key(&mut view, &snap, UiKey::Esc);
    assert_eq!(view.cmd_palette.as_ref().unwrap().stage, Stage::Actions);
    key(&mut view, &snap, UiKey::Esc);
    assert!(view.cmd_palette.is_none());
    cmd_k(&mut view, &snap);
    cmd_k(&mut view, &snap);
    assert!(view.cmd_palette.is_none());
}

#[test]
fn plan_a_goal_picks_the_project_from_a_list() {
    let snap = board();
    let mut view = ViewState::default();
    cmd_k(&mut view, &snap);
    key(&mut view, &snap, UiKey::Enter);
    assert_eq!(view.cmd_palette.as_ref().unwrap().stage, Stage::Project);
    let names: Vec<String> = entries(&snap, view.cmd_palette.as_ref().unwrap())
        .into_iter()
        .map(|e| e.label)
        .collect();
    assert!(names.iter().any(|n| n == "SAFEASCENT"), "{names:?}");
    typed(&mut view, &snap, "ethi");
    key(&mut view, &snap, UiKey::Enter);
    assert!(view.cmd_palette.is_none());
    assert_eq!(view.plan_for.as_deref(), Some("ethica"));
    assert!(view.console_focused);
    send(
        &mut view,
        &snap,
        UiInput::Text("Write the v2 scenarios".into()),
    );
    let acts = key(&mut view, &snap, UiKey::Enter);
    assert_eq!(
        acts,
        [UiAction::Command(Command::PlanGoal {
            project: "ethica".into(),
            goal: "Write the v2 scenarios".into(),
            at: snap.now,
        })]
    );
    assert_eq!(view.plan_for, None);
}

#[test]
fn train_pickers_list_only_driven_trains_and_stop_acts_at_once() {
    let snap = board();
    let mut view = ViewState::default();
    cmd_k(&mut view, &snap);
    typed(&mut view, &snap, "stop");
    key(&mut view, &snap, UiKey::Enter);
    let list = entries(&snap, view.cmd_palette.as_ref().unwrap());
    assert_eq!(list.len(), 1, "{list:?}");
    assert!(
        list[0].label.starts_with("1423 SAFEASCENT"),
        "{}",
        list[0].label
    );
    let acts = key(&mut view, &snap, UiKey::Enter);
    assert_eq!(
        acts,
        [UiAction::Command(Command::StopTrain {
            train: T,
            at: snap.now,
        })]
    );
    assert!(view.cmd_palette.is_none());
}

#[test]
fn message_from_the_palette_addresses_the_console() {
    let snap = board();
    let mut view = ViewState::default();
    cmd_k(&mut view, &snap);
    key(&mut view, &snap, UiKey::Down);
    key(&mut view, &snap, UiKey::Down);
    key(&mut view, &snap, UiKey::Enter);
    assert_eq!(
        view.cmd_palette.as_ref().unwrap().stage,
        Stage::Train(TrainAct::Redirect)
    );
    key(&mut view, &snap, UiKey::Enter);
    assert!(view.compose.is_some_and(|c| c.redirect && c.train == T));
}

#[test]
fn cancel_a_queued_message_from_the_list_by_click() {
    let mut snap = board();
    snap.queued = vec![QueuedMessage {
        id: 4,
        train: T,
        text: "also do the docs".into(),
        at: snap.now,
        redirect: false,
    }];
    let mut view = ViewState::default();
    cmd_k(&mut view, &snap);
    typed(&mut view, &snap, "cancel");
    key(&mut view, &snap, UiKey::Enter);
    assert_eq!(view.cmd_palette.as_ref().unwrap().stage, Stage::Queued);
    let s = scene(&snap, &view);
    let (r, _) = *s
        .hits
        .iter()
        .find(|(_, h)| *h == Hit::PaletteRow(0))
        .expect("a row");
    let acts = send(
        &mut view,
        &snap,
        UiInput::Click {
            x: r.x + 2.0,
            y: r.y + 2.0,
            double: false,
        },
    );
    assert_eq!(
        acts,
        [UiAction::Command(Command::CancelQueued { train: T, id: 4 })]
    );
}

#[test]
fn plan_is_not_offered_without_launch_mode_and_the_palette_is_accessible() {
    let snap = sample_board();
    let mut view = ViewState::default();
    cmd_k(&mut view, &snap);
    let list = entries(&snap, view.cmd_palette.as_ref().unwrap());
    assert!(!list.iter().any(|e| e.label.starts_with("Plan")));
    let tree = a11y_tree(&snap, &view);
    let dialog = tree.iter().find(|n| n.id == "palette").expect("a dialog");
    assert!(dialog.name.starts_with("Command palette: Palette"));
    assert_eq!(dialog.children.len(), list.len());
}
