//! M3b: the arrival card (spec §8.1, answers 1(b) and 5(a)).

use pelhaim_board::scene::arrival::{ARRIVAL_S, CLICK, MAX_CARDS, card_lines};
use pelhaim_board::{
    ArrivalCard, Hit, Layout, Mods, PaletteKind, Scene, SceneInput, UiAction, UiInput, UiKey,
    ViewState, board_layout, build_scene, next_arrival_expiry, on_input, sync_arrivals,
};
use pelhaim_core::review::ReviewBrief;
use pelhaim_core::testkit::{finish_station_with, review_board, sample_board, ts};
use pelhaim_core::{Engine, Snapshot, StationId, StationStatus};

const VP: (f32, f32) = (1600.0, 900.0);

fn scene(snap: &Snapshot, view: &ViewState, now_s: f64) -> Scene {
    build_scene(&SceneInput {
        snap,
        view,
        viewport: VP,
        now_s,
        palette: PaletteKind::Matte,
        reduced_motion: true,
        review: None,
    })
}

fn step_station(e: &Engine, step: &str) -> StationId {
    e.snapshot()
        .stations
        .values()
        .find(|s| s.plan.as_ref().is_some_and(|(_, id)| id == step))
        .unwrap()
        .id
}

/// `b` finishes at 10:45: (before, after, b).
fn b_arrives() -> (Snapshot, Snapshot, StationId) {
    let (mut e, ..) = review_board();
    let b = step_station(&e, "b");
    let before = e.snapshot();
    assert_eq!(before.stations[&b].status, StationStatus::Active);
    finish_station_with(&mut e, b, ts("2026-11-23T10:45:00Z"), "Parser built.");
    let after = e.snapshot();
    assert_eq!(after.stations[&b].status, StationStatus::Done);
    (before, after, b)
}

#[test]
fn arrival_card_appears_on_transition_only() {
    let (before, after, b) = b_arrives();
    let mut view = ViewState::default();
    sync_arrivals(&mut view, &before, &before, 1.0);
    assert!(view.arrivals.is_empty(), "no transition, no card");
    sync_arrivals(&mut view, &before, &after, 2.0);
    assert_eq!(
        view.arrivals,
        [ArrivalCard {
            station: b,
            at_s: 2.0
        }]
    );
    sync_arrivals(&mut view, &after, &after, 3.0);
    assert_eq!(view.arrivals.len(), 1, "seen once");
    let s = scene(&after, &view, 3.0);
    assert!(s.hits.iter().any(|(_, h)| *h == Hit::Arrival(b)));
}

#[test]
fn catch_up_shows_no_card() {
    let (before, after, b) = b_arrives();
    let mut view = ViewState::default();
    let mut restarted = before.clone();
    restarted.stations.remove(&b);
    sync_arrivals(&mut view, &restarted, &after, 1.0);
    assert!(view.arrivals.is_empty(), "a stop new in this snapshot");

    let mut stale = after.clone();
    stale.now += chrono::TimeDelta::minutes(5);
    sync_arrivals(&mut view, &before, &stale, 1.0);
    assert!(
        view.arrivals.is_empty(),
        "a replayed stop that closed long before now"
    );
}

#[test]
fn card_expires_after_5s() {
    let (before, after, b) = b_arrives();
    let mut view = ViewState::default();
    sync_arrivals(&mut view, &before, &after, 10.0);
    assert_eq!(next_arrival_expiry(&view), Some(10.0 + ARRIVAL_S));
    let shown = |view: &ViewState, t: f64| {
        scene(&after, view, t)
            .hits
            .iter()
            .any(|(_, h)| *h == Hit::Arrival(b))
    };
    assert!(shown(&view, 14.9));
    assert!(!shown(&view, 15.0), "gone at 5 s even before the next sync");
    sync_arrivals(&mut view, &after, &after, 15.0);
    assert!(view.arrivals.is_empty());
    assert_eq!(next_arrival_expiry(&view), None);
}

#[test]
fn click_card_opens_review() {
    let (before, after, b) = b_arrives();
    let mut view = ViewState::default();
    sync_arrivals(&mut view, &before, &after, 1.0);
    let s = scene(&after, &view, 1.5);
    let (r, _) = s
        .hits
        .iter()
        .rev()
        .find(|(_, h)| *h == Hit::Arrival(b))
        .unwrap();
    let (x, y) = (r.x + r.w / 2.0, r.y + r.h / 2.0);
    assert_eq!(s.hit_at(x, y), Some(&Hit::Arrival(b)));
    let l: Layout = board_layout(&after, VP.0);
    let acts = on_input(
        &mut view,
        &s,
        &after,
        &l,
        VP,
        1.5,
        UiInput::Click {
            x,
            y,
            double: false,
        },
    );
    assert_eq!(acts, Vec::<UiAction>::new());
    assert_eq!(view.review.as_ref().map(|r| r.station), Some(b));
    assert!(view.arrivals.is_empty(), "the clicked card goes");
    let s = scene(&after, &view, 1.6);
    let _ = on_input(
        &mut view,
        &s,
        &after,
        &l,
        VP,
        1.6,
        UiInput::Key(UiKey::Esc, Mods::default()),
    );
    assert_eq!(view.review, None);
}

#[test]
fn card_text_counts() {
    let (_, mut after, b) = b_arrives();
    assert_eq!(
        card_lines(&after, b),
        ["Build the parser", CLICK],
        "no brief yet: no counts"
    );
    after.stations.get_mut(&b).unwrap().review = Some(ReviewBrief {
        files: 4,
        added: 12,
        removed: 3,
    });
    assert_eq!(
        card_lines(&after, b),
        ["Build the parser", "+12 −3 in 4 files", CLICK]
    );

    let snap = sample_board();
    let observed = snap
        .stations
        .values()
        .find(|s| s.plan.is_none())
        .unwrap()
        .id;
    let mut with_brief = snap.clone();
    with_brief.stations.get_mut(&observed).unwrap().review = Some(ReviewBrief {
        files: 1,
        added: 1,
        removed: 1,
    });
    let lines = card_lines(&with_brief, observed);
    assert_eq!(
        lines.len(),
        2,
        "answer 5(a): title and click to review only"
    );
    assert_eq!(lines[1], CLICK);
}

#[test]
fn at_most_three_cards_newest_on_top() {
    let (_, after, _) = b_arrives();
    let ids: Vec<StationId> = after.stations.keys().copied().take(5).collect();
    let view = ViewState {
        arrivals: ids
            .iter()
            .enumerate()
            .map(|(i, &station)| ArrivalCard {
                station,
                at_s: i as f64 * 0.1,
            })
            .collect(),
        ..ViewState::default()
    };
    let s = scene(&after, &view, 1.0);
    let cards: Vec<StationId> = s
        .hits
        .iter()
        .filter_map(|(_, h)| match h {
            Hit::Arrival(id) => Some(*id),
            _ => None,
        })
        .collect();
    assert!(cards.len() <= MAX_CARDS);
    assert_eq!(cards.last(), ids.last(), "the newest is drawn last, on top");
}
