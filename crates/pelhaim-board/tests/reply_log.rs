//! M3a: the reply log's scroll-back and its planning rows.

use pelhaim_board::input::{LOG_KEEP, LOG_PAGE, log_push};
use pelhaim_board::scene::console::log_window;
use pelhaim_board::scene::lines::planning_words;
use pelhaim_board::{
    CardRow, Hit, Layout, Mark, Mods, PaletteKind, Scene, SceneInput, UiInput, UiKey, ViewState,
    board_layout, build_scene, on_input, sync,
};
use pelhaim_core::testkit::sample_board;
use pelhaim_core::{Planning, Snapshot};

const VP: (f32, f32) = (1600.0, 900.0);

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

fn send(view: &mut ViewState, snap: &Snapshot, ev: UiInput) {
    let s = scene(snap, view);
    let l: Layout = board_layout(snap, VP.0);
    on_input(view, &s, snap, &l, VP, 5.0, ev);
}

fn rows(n: usize) -> Vec<CardRow> {
    (0..n)
        .map(|i| CardRow {
            mark: Mark::Plain,
            text: format!("row {i}"),
        })
        .collect()
}

#[test]
fn the_log_keeps_the_newest_rows_only() {
    let mut view = ViewState::default();
    log_push(&mut view, rows(LOG_KEEP + 20));
    assert_eq!(view.radio_log.len(), LOG_KEEP);
    assert_eq!(view.radio_log[0].text, "row 20");
}

#[test]
fn page_up_scrolls_back_and_new_rows_keep_the_place() {
    let snap = sample_board();
    let mut view = ViewState {
        radio_log_open: true,
        ..ViewState::default()
    };
    log_push(&mut view, rows(100));
    let w = log_window(&view.radio_log, view.radio_log_back, 20);
    assert_eq!(w.rows.last().unwrap().text, "row 99");
    assert_eq!((w.earlier, w.rows.len(), w.later), (Some(81), 19, 0));

    send(
        &mut view,
        &snap,
        UiInput::Key(UiKey::PageUp, Mods::default()),
    );
    assert_eq!(view.radio_log_back, LOG_PAGE);
    let w = log_window(&view.radio_log, view.radio_log_back, 20);
    assert_eq!(
        w.rows.last().unwrap().text,
        format!("row {}", 99 - LOG_PAGE)
    );
    assert_eq!(w.later, LOG_PAGE);
    assert_eq!(log_window(&view.radio_log[..5], 0, 20).earlier, None);

    log_push(&mut view, rows(3));
    assert_eq!(
        view.radio_log_back,
        LOG_PAGE + 3,
        "the same rows stay in view"
    );

    for _ in 0..5 {
        send(
            &mut view,
            &snap,
            UiInput::Key(UiKey::PageDown, Mods::default()),
        );
    }
    assert_eq!(view.radio_log_back, 0);
}

#[test]
fn the_wheel_scrolls_the_log_only_while_over_it() {
    let snap = sample_board();
    let mut view = ViewState {
        radio_log_open: true,
        ..ViewState::default()
    };
    log_push(&mut view, rows(100));
    let s = scene(&snap, &view);
    let (r, _) = s
        .hits
        .iter()
        .find(|(_, h)| *h == Hit::RadioLog)
        .expect("the open log is a hit");
    let r = *r;
    send(
        &mut view,
        &snap,
        UiInput::Move {
            x: r.x + 4.0,
            y: r.y + 4.0,
        },
    );
    send(&mut view, &snap, UiInput::Scroll { dx: 0.0, dy: 33.0 });
    assert_eq!(view.radio_log_back, 3);
    assert_eq!((view.ox, view.oy), (0.0, 0.0), "the board did not pan");
}

fn planning(id: u32, goal: &str) -> Planning {
    Planning {
        id,
        project: "safeascent".into(),
        goal: goal.into(),
        revising: false,
    }
}

#[test]
fn planning_shows_in_the_log_and_on_dispatch_until_it_ends() {
    let mut snap = sample_board();
    let mut view = ViewState::default();
    snap.planning = vec![planning(1, "Ship the parser")];
    sync(&mut view, &snap);
    sync(&mut view, &snap);
    assert_eq!(
        view.radio_log
            .iter()
            .map(|r| (r.mark, r.text.as_str()))
            .collect::<Vec<_>>(),
        [(Mark::Pending, "… planning safeascent: Ship the parser")]
    );
    assert_eq!(planning_words(&snap).as_deref(), Some("· planning 1…"));

    snap.planning.clear();
    sync(&mut view, &snap);
    let last = view.radio_log.last().unwrap();
    assert_eq!(last.mark, Mark::Failed);
    assert!(last.text.contains("without a plan"), "{}", last.text);
    assert_eq!(planning_words(&snap), None);
}
