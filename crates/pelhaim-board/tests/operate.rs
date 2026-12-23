//! M3a: messaging, redirecting and cancelling queued messages from the board.

use pelhaim_board::{
    Compose, Hit, InsetAction, InsetState, Layout, Mods, PaletteKind, Scene, SceneInput, UiAction,
    UiInput, UiKey, ViewState, board_layout, build_scene, on_input,
};
use pelhaim_core::testkit::sample_board;
use pelhaim_core::{
    Command, QueuedMessage, RuntimeRef, Snapshot, TrainId, TrainState, format_train_number,
};

const VP: (f32, f32) = (1600.0, 900.0);
const T: TrainId = TrainId(1);

fn launched_board() -> Snapshot {
    let mut snap = sample_board();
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

fn inset_view() -> ViewState {
    ViewState {
        selected: Some(T),
        inset: Some(InsetState {
            train: T,
            opened_s: 0.0,
        }),
        ..ViewState::default()
    }
}

fn type_and_send(view: &mut ViewState, snap: &Snapshot, text: &str) -> Vec<UiAction> {
    send(view, snap, UiInput::Text(text.into()));
    key(view, snap, UiKey::Enter)
}

#[test]
fn m_in_the_inset_addresses_the_console_to_the_train() {
    let snap = launched_board();
    let mut view = inset_view();
    key(&mut view, &snap, UiKey::Char('m'));
    assert_eq!(
        view.compose,
        Some(Compose {
            train: T,
            redirect: false
        })
    );
    assert!(view.console_focused);
    let acts = type_and_send(&mut view, &snap, "check the README too");
    assert_eq!(
        acts,
        [UiAction::Command(Command::SendToTrain {
            train: T,
            text: "check the README too".into(),
            at: snap.now,
        })]
    );
    assert_eq!(view.compose, None);
    let n = format_train_number(snap.trains[&T].number);
    assert_eq!(
        view.radio_log.last().unwrap().text,
        format!("▸ to {n}: check the README too")
    );
}

#[test]
fn d_redirects_and_esc_cancels() {
    let snap = launched_board();
    let mut view = inset_view();
    key(&mut view, &snap, UiKey::Char('D'));
    assert!(view.compose.is_some_and(|c| c.redirect));
    key(&mut view, &snap, UiKey::Esc);
    assert_eq!(view.compose, None);
    assert!(!view.console_focused);

    key(&mut view, &snap, UiKey::Char('d'));
    let acts = type_and_send(&mut view, &snap, "stop, do the tests first");
    assert_eq!(
        acts,
        [UiAction::Command(Command::Redirect {
            train: T,
            text: "stop, do the tests first".into(),
            at: snap.now,
        })]
    );
}

#[test]
fn an_empty_message_sends_nothing() {
    let snap = launched_board();
    let mut view = inset_view();
    key(&mut view, &snap, UiKey::Char('m'));
    assert!(key(&mut view, &snap, UiKey::Enter).is_empty());
    assert!(view.compose.is_some(), "still addressed, waiting for text");
}

#[test]
fn a_selected_train_takes_m_without_the_inset() {
    let snap = launched_board();
    let mut view = ViewState {
        selected: Some(T),
        ..ViewState::default()
    };
    key(&mut view, &snap, UiKey::Char('m'));
    assert_eq!(view.compose.map(|c| c.train), Some(T));
}

#[test]
fn observed_trains_cannot_be_messaged() {
    let snap = sample_board();
    let mut view = inset_view();
    key(&mut view, &snap, UiKey::Char('m'));
    assert_eq!(view.compose, None);
    assert!(!view.console_focused);
}

#[test]
fn inset_lists_message_and_redirect_for_a_driven_train() {
    let snap = launched_board();
    let s = scene(&snap, &inset_view());
    for act in [InsetAction::Message, InsetAction::Redirect] {
        assert!(
            s.hits.iter().any(|(_, h)| *h == Hit::InsetAction(act)),
            "{act:?}"
        );
    }
    let observed = scene(&sample_board(), &inset_view());
    assert!(
        !observed
            .hits
            .iter()
            .any(|(_, h)| *h == Hit::InsetAction(InsetAction::Message))
    );
}

fn with_queue(mut snap: Snapshot) -> Snapshot {
    snap.queued = vec![
        QueuedMessage {
            id: 7,
            train: T,
            text: "first".into(),
            at: snap.now,
            redirect: false,
        },
        QueuedMessage {
            id: 9,
            train: T,
            text: "second".into(),
            at: snap.now,
            redirect: false,
        },
    ];
    snap
}

#[test]
fn queued_rows_cancel_on_click_and_x_cancels_the_newest() {
    let snap = with_queue(launched_board());
    let mut view = inset_view();
    let s = scene(&snap, &view);
    let (r, _) = s
        .hits
        .iter()
        .find(|(_, h)| *h == Hit::InsetAction(InsetAction::CancelQueued(T, 7)))
        .expect("a row for the first queued message");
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
        [UiAction::Command(Command::CancelQueued { train: T, id: 7 })]
    );
    assert_eq!(
        key(&mut view, &snap, UiKey::Char('x')),
        [UiAction::Command(Command::CancelQueued { train: T, id: 9 })]
    );
}
