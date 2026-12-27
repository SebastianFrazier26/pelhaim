//! M3b: the review modal (spec §8.1): opening it, its tabs and keys, sign-off from it.

use pelhaim_board::scene::review::{APPROXIMATE, CUT_NOTE_UNKNOWN, LOADING, NO_COMMITS, size_text};
use pelhaim_board::{
    A11yRole, AlertButton, Hit, InsetState, Layout, Mods, PaletteKind, PopupState, Prim, ReviewTab,
    Scene, SceneInput, UiAction, UiInput, UiKey, ViewState, a11y_tree_with, board_layout,
    build_scene, clamp_review, on_input, reviewable,
};
use pelhaim_core::review::{BranchScope, LoadedReview, ReviewKey};
use pelhaim_core::testkit::{review_board, sample_board, sample_review};
use pelhaim_core::{
    AlertId, Answer, Choice, LineKey, Origin, Snapshot, StationId, StationStatus, TrainId,
};

const VP: (f32, f32) = (1600.0, 900.0);

struct Board {
    snap: Snapshot,
    a: StationId,
    c: StationId,
    signoff: AlertId,
}

fn board() -> Board {
    let (e, a, c, signoff) = review_board();
    Board {
        snap: e.snapshot(),
        a,
        c,
        signoff,
    }
}

fn loaded_for(snap: &Snapshot, station: StationId) -> LoadedReview {
    let (plan, step) = snap.stations[&station].plan.clone().unwrap();
    LoadedReview {
        review: sample_review(plan, &step, 1),
        decisions: Vec::new(),
    }
}

fn scene(snap: &Snapshot, view: &ViewState, loaded: Option<&LoadedReview>) -> Scene {
    build_scene(&SceneInput {
        snap,
        view,
        viewport: VP,
        now_s: 0.0,
        palette: PaletteKind::Matte,
        reduced_motion: false,
        review: loaded,
    })
}

fn send(
    view: &mut ViewState,
    snap: &Snapshot,
    loaded: Option<&LoadedReview>,
    ev: UiInput,
) -> Vec<UiAction> {
    clamp_review(view, snap, loaded, None, VP.0);
    let s = scene(snap, view, loaded);
    let l: Layout = board_layout(snap, VP.0);
    let out = on_input(view, &s, snap, &l, VP, 5.0, ev);
    clamp_review(view, snap, loaded, None, VP.0);
    out
}

fn key(view: &mut ViewState, snap: &Snapshot, k: UiKey) -> Vec<UiAction> {
    send(view, snap, None, UiInput::Key(k, Mods::default()))
}

fn key_l(view: &mut ViewState, snap: &Snapshot, l: &LoadedReview, k: UiKey) -> Vec<UiAction> {
    send(view, snap, Some(l), UiInput::Key(k, Mods::default()))
}

/// A point where `want` is the topmost hit: a train tag can sit over part of its stop.
fn hit_point(s: &Scene, want: &Hit) -> (f32, f32) {
    let (r, _) = s
        .hits
        .iter()
        .rev()
        .find(|(_, h)| h == want)
        .unwrap_or_else(|| panic!("no hit {want:?}"));
    for i in 0..=8 {
        for j in 0..=8 {
            let (x, y) = (r.x + r.w * i as f32 / 8.0, r.y + r.h * j as f32 / 8.0);
            if r.contains(x, y) && s.hit_at(x, y) == Some(want) {
                return (x, y);
            }
        }
    }
    panic!("{want:?} is covered everywhere")
}

fn click(
    view: &mut ViewState,
    snap: &Snapshot,
    loaded: Option<&LoadedReview>,
    h: &Hit,
) -> Vec<UiAction> {
    let s = scene(snap, view, loaded);
    let (x, y) = hit_point(&s, h);
    send(
        view,
        snap,
        loaded,
        UiInput::Click {
            x,
            y,
            double: false,
        },
    )
}

fn texts(s: &Scene) -> Vec<String> {
    s.list
        .prims
        .iter()
        .filter_map(|p| match p {
            Prim::Text { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn opened(b: &Board, station: StationId) -> ViewState {
    let mut view = ViewState::default();
    click(&mut view, &b.snap, None, &Hit::Station(station));
    assert_eq!(view.review.as_ref().map(|r| r.station), Some(station));
    view
}

fn proj_train(snap: &Snapshot) -> TrainId {
    snap.trains
        .values()
        .find(|t| snap.tracks[&t.track].line == LineKey::Project("proj".into()))
        .unwrap()
        .id
}

#[test]
fn click_done_station_opens_review() {
    let b = board();
    assert_eq!(b.snap.stations[&b.a].status, StationStatus::Done);
    let view = opened(&b, b.a);
    assert_eq!(view.review.unwrap().tab, ReviewTab::Summary);
    let view = opened(&b, b.c);
    let s = scene(&b.snap, &view, None);
    assert!(
        texts(&s).contains(&LOADING.to_string()),
        "loading row while None"
    );
}

#[test]
fn click_pending_station_does_nothing() {
    let b = board();
    let d = b
        .snap
        .stations
        .values()
        .find(|s| s.plan.as_ref().is_some_and(|(_, id)| id == "d"))
        .unwrap()
        .id;
    assert_eq!(b.snap.stations[&d].status, StationStatus::Pending);
    let mut view = ViewState::default();
    click(&mut view, &b.snap, None, &Hit::Station(d));
    assert_eq!(view.review, None);
    assert!(!reviewable(&b.snap, d));
}

#[test]
fn observed_station_hit_and_approximate_label() {
    let snap = sample_board();
    let st = snap
        .stations
        .values()
        .find(|s| s.plan.is_none() && reviewable(&snap, s.id))
        .expect("a closed observed stop")
        .id;
    let open = snap
        .stations
        .values()
        .find(|s| s.plan.is_none() && !reviewable(&snap, s.id))
        .expect("an observed stop still open")
        .id;
    let mut view = ViewState::default();
    click(&mut view, &snap, None, &Hit::Station(open));
    assert_eq!(view.review, None, "an open stop has no window yet");
    click(&mut view, &snap, None, &Hit::Station(st));
    assert_eq!(view.review.as_ref().map(|r| r.station), Some(st));

    let mut review = sample_review(pelhaim_core::PlanId(0), "", 0);
    review.key = ReviewKey::Observed {
        repo_dir: "/work/proj".into(),
        from: review.started,
        to: review.closed.unwrap(),
        branch_scope: BranchScope::Head,
    };
    review.approximate = true;
    review.files.clear();
    review.summary.clear();
    review.notes = None;
    let loaded = LoadedReview {
        review,
        decisions: Vec::new(),
    };
    view.review.as_mut().unwrap().tab = ReviewTab::History;
    let t = texts(&scene(&snap, &view, Some(&loaded)));
    assert!(t.contains(&APPROXIMATE.to_string()), "{t:#?}");
    assert!(t.iter().any(|s| s.contains("parse: quoted fields")));
    let mut none = loaded.clone();
    none.review.commits.clear();
    let t = texts(&scene(&snap, &view, Some(&none)));
    assert!(t.contains(&NO_COMMITS.to_string()));
}

#[test]
fn tabs_switch_by_arrows_tab_and_click() {
    let b = board();
    let mut view = opened(&b, b.a);
    let tab = |v: &ViewState| v.review.as_ref().unwrap().tab;
    key(&mut view, &b.snap, UiKey::Right);
    assert_eq!(tab(&view), ReviewTab::Changes);
    key(&mut view, &b.snap, UiKey::Tab);
    assert_eq!(tab(&view), ReviewTab::History);
    send(
        &mut view,
        &b.snap,
        None,
        UiInput::Key(
            UiKey::Tab,
            Mods {
                shift: true,
                cmd: false,
            },
        ),
    );
    assert_eq!(tab(&view), ReviewTab::Changes);
    key(&mut view, &b.snap, UiKey::Left);
    key(&mut view, &b.snap, UiKey::Left);
    assert_eq!(tab(&view), ReviewTab::Decisions, "wraps");
    click(&mut view, &b.snap, None, &Hit::ReviewTab(ReviewTab::Checks));
    assert_eq!(tab(&view), ReviewTab::Checks);
    key(&mut view, &b.snap, UiKey::Char('3'));
    assert_eq!(tab(&view), ReviewTab::Checks, "digits are not tab keys");
}

#[test]
fn file_select_shows_its_hunks() {
    let b = board();
    let l = loaded_for(&b.snap, b.a);
    let mut view = opened(&b, b.a);
    key_l(&mut view, &b.snap, &l, UiKey::Right);
    let t = texts(&scene(&b.snap, &view, Some(&l)));
    assert!(
        t.iter().any(|s| s.contains("for l in input.lines()")),
        "{t:#?}"
    );
    key_l(&mut view, &b.snap, &l, UiKey::Down);
    assert_eq!(view.review.as_ref().unwrap().file, 1);
    let t = texts(&scene(&b.snap, &view, Some(&l)));
    assert!(
        t.iter().any(|s| s.starts_with("+#[test] fn crlf()")),
        "{t:#?}"
    );
    assert!(!t.iter().any(|s| s.contains("for l in input.lines()")));
    for _ in 0..5 {
        key_l(&mut view, &b.snap, &l, UiKey::Down);
    }
    assert_eq!(
        view.review.as_ref().unwrap().file,
        2,
        "clamped to the last file"
    );
    let t = texts(&scene(&b.snap, &view, Some(&l)));
    assert!(t.contains(&"binary file: no diff shown".to_string()));
    click(&mut view, &b.snap, Some(&l), &Hit::ReviewRow(0));
    assert_eq!(view.review.as_ref().unwrap().file, 0);
    let s = scene(&b.snap, &view, Some(&l));
    let add = s
        .list
        .prims
        .iter()
        .find_map(|p| match p {
            Prim::Text { text, style, .. } if text.starts_with("+    for l") => Some(style.color),
            _ => None,
        })
        .unwrap();
    assert_eq!(add, pelhaim_board::palette(PaletteKind::Matte).work);
}

#[test]
fn esc_closes_and_restores_selection() {
    let b = board();
    let t = proj_train(&b.snap);
    let mut view = ViewState {
        selected: Some(t),
        ..ViewState::default()
    };
    click(&mut view, &b.snap, None, &Hit::Station(b.a));
    assert!(view.review.is_some());
    view.selected = None;
    key(&mut view, &b.snap, UiKey::Esc);
    assert_eq!(view.review, None);
    assert_eq!(
        view.selected,
        Some(t),
        "Esc closed the modal, not the selection"
    );
}

#[test]
fn modal_swallows_board_keys() {
    let b = board();
    let mut view = opened(&b, b.a);
    let before = view.clone();
    for k in [
        UiKey::Char('j'),
        UiKey::Char('0'),
        UiKey::Char('f'),
        UiKey::Space,
        UiKey::Enter,
        UiKey::Char('m'),
    ] {
        assert!(key(&mut view, &b.snap, k).is_empty());
    }
    assert_eq!(view, before);
    let s = scene(&b.snap, &view, None);
    assert_eq!(
        s.hit_at(5.0, 5.0),
        Some(&Hit::Blocker),
        "the board is behind a blocker"
    );
}

#[test]
fn truncated_note_shown() {
    let b = board();
    let mut l = loaded_for(&b.snap, b.a);
    let mut view = opened(&b, b.a);
    key_l(&mut view, &b.snap, &l, UiKey::Right);
    let cut = |t: &[String]| t.iter().find(|s| s.starts_with("diff cut at")).cloned();
    assert_eq!(cut(&texts(&scene(&b.snap, &view, Some(&l)))), None);
    l.review.truncated = true;
    l.review.max_diff = Some(512 << 10);
    let t = texts(&scene(&b.snap, &view, Some(&l)));
    assert_eq!(
        cut(&t).as_deref(),
        Some("diff cut at 512 KiB: open the worktree for the rest"),
        "the limit the review was captured under"
    );
    assert!(t.contains(&"+9 −3 in 3 files".to_string()));
    l.review.max_diff = None;
    let t = texts(&scene(&b.snap, &view, Some(&l)));
    assert_eq!(
        cut(&t).as_deref(),
        Some(CUT_NOTE_UNKNOWN),
        "a row saved before the limit was"
    );
    assert_eq!(size_text(2 << 20), "2 MiB");
    assert_eq!(size_text(1 << 30), "1 GiB");
    assert_eq!(size_text(1500), "1500 B");
}

#[test]
fn dirty_note_row_shown() {
    let b = board();
    let mut l = loaded_for(&b.snap, b.a);
    let mut view = opened(&b, b.a);
    key_l(&mut view, &b.snap, &l, UiKey::Right);
    for (n, want) in [
        (Some(2), Some("2 files changed but not committed")),
        (Some(1), Some("1 file changed but not committed")),
        (Some(0), None),
        (None, None),
    ] {
        l.review.uncommitted = n;
        let t = texts(&scene(&b.snap, &view, Some(&l)));
        let shown = t.iter().any(|s| s.contains("but not committed"));
        match want {
            Some(w) => assert!(t.contains(&w.to_string()), "{n:?}: {t:#?}"),
            None => assert!(!shown, "{n:?}"),
        }
    }
}

#[test]
fn signoff_from_review_sends_command() {
    let b = board();
    let mut view = opened(&b, b.c);
    let sign = UiAction::Answer(Answer {
        alert_id: b.signoff.clone(),
        choice: Choice::Options(vec![0]),
        origin: Origin::Local,
    });
    assert_eq!(
        key(&mut view, &b.snap, UiKey::Char('1')),
        std::slice::from_ref(&sign)
    );
    let mut view = opened(&b, b.c);
    let button = Hit::Alert {
        id: b.signoff.clone(),
        button: AlertButton::Option(0),
    };
    assert_eq!(click(&mut view, &b.snap, None, &button), [sign]);
    assert!(view.review.is_some(), "the modal stays open");

    let view = opened(&b, b.a);
    let s = scene(&b.snap, &view, None);
    assert!(
        !s.hits.iter().any(|(_, h)| matches!(h, Hit::Alert { .. })),
        "a Done stop shows no sign-off buttons"
    );
}

#[test]
fn reject_from_review_needs_note() {
    let b = board();
    let mut view = opened(&b, b.c);
    assert!(key(&mut view, &b.snap, UiKey::Char('R')).is_empty());
    assert_eq!(view.field, Some(b.signoff.clone()));
    assert!(view.console_focused);
    assert!(
        key(&mut view, &b.snap, UiKey::Enter).is_empty(),
        "no empty note"
    );
    send(
        &mut view,
        &b.snap,
        None,
        UiInput::Text("redo the tests".into()),
    );
    assert_eq!(
        key(&mut view, &b.snap, UiKey::Enter),
        [UiAction::Answer(Answer {
            alert_id: b.signoff.clone(),
            choice: Choice::Text("redo the tests".into()),
            origin: Origin::Local,
        })]
    );
    let mut view = opened(&b, b.a);
    assert!(key(&mut view, &b.snap, UiKey::Char('r')).is_empty());
    assert_eq!(
        view.field, None,
        "R is neither Reject nor Retry without a sign-off"
    );
}

#[test]
fn popup_button_opens_review() {
    let b = board();
    let mut view = ViewState {
        popup: Some(PopupState::new(b.signoff.clone())),
        ..ViewState::default()
    };
    key(&mut view, &b.snap, UiKey::Char('v'));
    assert_eq!(view.review.as_ref().map(|r| r.station), Some(b.c));
    assert!(
        view.popup.is_some(),
        "the popup is still there under the modal"
    );
    let mut view = ViewState {
        popup: Some(PopupState::new(b.signoff.clone())),
        ..ViewState::default()
    };
    click(
        &mut view,
        &b.snap,
        None,
        &Hit::Alert {
            id: b.signoff.clone(),
            button: AlertButton::OpenReview,
        },
    );
    assert_eq!(view.review.as_ref().map(|r| r.station), Some(b.c));
}

#[test]
fn r_opens_newest_reviewable_stop_of_selected_train() {
    let b = board();
    let mut view = ViewState {
        selected: Some(proj_train(&b.snap)),
        ..ViewState::default()
    };
    key(&mut view, &b.snap, UiKey::Char('r'));
    assert_eq!(view.review.as_ref().map(|r| r.station), Some(b.c));
    let mut none = ViewState::default();
    key(&mut none, &b.snap, UiKey::Char('R'));
    assert_eq!(none.review, None, "no selection, nothing to open");
}

#[test]
fn r_ignored_with_inset_open() {
    let b = board();
    let t = proj_train(&b.snap);
    let mut view = ViewState {
        selected: Some(t),
        inset: Some(InsetState {
            train: t,
            opened_s: 0.0,
        }),
        ..ViewState::default()
    };
    key(&mut view, &b.snap, UiKey::Char('r'));
    assert_eq!(view.review, None, "R stays Retry in the inset");
}

#[test]
fn brackets_move_between_stops() {
    let b = board();
    let mut view = opened(&b, b.c);
    let at = |v: &ViewState| v.review.as_ref().unwrap().station;
    key(&mut view, &b.snap, UiKey::Char('['));
    assert_eq!(at(&view), b.a);
    key(&mut view, &b.snap, UiKey::Char('['));
    assert_eq!(at(&view), b.a, "no stop before the first");
    key(&mut view, &b.snap, UiKey::Char(']'));
    assert_eq!(at(&view), b.c);
    key(&mut view, &b.snap, UiKey::Char(']'));
    assert_eq!(at(&view), b.c, "b is still running, so c is the last");
}

#[test]
fn a11y_dialog_lists_tabs_and_files() {
    let b = board();
    let l = loaded_for(&b.snap, b.c);
    let mut view = opened(&b, b.c);
    key_l(&mut view, &b.snap, &l, UiKey::Right);
    let tree = a11y_tree_with(&b.snap, &view, Some(&l));
    let dialog = tree
        .iter()
        .find(|n| n.role == A11yRole::Dialog && n.id.starts_with("review:"))
        .unwrap();
    assert!(dialog.name.starts_with("REVIEW "), "{}", dialog.name);
    assert!(
        dialog.name.ends_with("· Harden the input checks"),
        "{}",
        dialog.name
    );
    let names: Vec<&str> = dialog
        .children
        .iter()
        .map(|c| tree.iter().find(|n| &n.id == c).unwrap().name.as_str())
        .collect();
    for want in [
        "Summary tab",
        "Changes tab, selected",
        "History tab",
        "Checks tab",
        "Decisions tab",
        "Sign off",
        "Reject with note",
        "+9 −3 in 3 files",
        "src/parse.rs, 6 added, 2 removed, selected",
        "tests/parse.rs, 3 added, 1 removed",
        "assets/logo.png, binary",
    ] {
        assert!(names.contains(&want), "{want:?} in {names:#?}");
    }
    let window = &tree[0];
    assert!(
        window.children.contains(&dialog.id)
            || tree.iter().any(|n| n.children.contains(&dialog.id))
    );
}

#[test]
fn review_snapshot_changes_tab() {
    let b = board();
    let l = loaded_for(&b.snap, b.c);
    let mut view = opened(&b, b.c);
    key_l(&mut view, &b.snap, &l, UiKey::Right);
    let s = scene(&b.snap, &view, Some(&l));
    let from = s
        .list
        .prims
        .iter()
        .rposition(|p| matches!(p, Prim::Rect { r, .. } if r.x == 0.0 && r.y == 0.0 && r.w == VP.0))
        .unwrap();
    insta::assert_ron_snapshot!(&s.list.prims[from..]);
}

#[test]
fn scroll_is_clamped_to_the_content() {
    let b = board();
    let l = loaded_for(&b.snap, b.a);
    let mut view = opened(&b, b.a);
    key_l(&mut view, &b.snap, &l, UiKey::Char('x'));
    for _ in 0..10 {
        key_l(&mut view, &b.snap, &l, UiKey::PageDown);
    }
    let rows = view.review.as_ref().unwrap().scroll;
    assert!(rows < 10, "Summary has a handful of rows: {rows}");
    key_l(&mut view, &b.snap, &l, UiKey::PageUp);
    assert_eq!(view.review.as_ref().unwrap().scroll, 0);
}

/// Follow-up 2026-12-23: "loading…" ends; a stop with no review says why (proposal texts).
#[test]
fn missing_review_shows_why() {
    use pelhaim_board::scene::review::{NOT_SAVED, UNREADABLE};
    use pelhaim_core::review::ReviewMissing;
    let b = board();
    let mut view = opened(&b, b.a);
    for (missing, want) in [
        (None, LOADING),
        (Some(ReviewMissing::NotSaved), NOT_SAVED),
        (Some(ReviewMissing::Unreadable), UNREADABLE),
    ] {
        clamp_review(&mut view, &b.snap, None, missing, VP.0);
        let t = texts(&scene(&b.snap, &view, None));
        assert!(t.contains(&want.to_string()), "{missing:?}: {t:#?}");
        let tree = a11y_tree_with(&b.snap, &view, None);
        assert!(
            tree.iter().any(|n| n.name == want),
            "{missing:?} in the a11y tree"
        );
    }
    let l = loaded_for(&b.snap, b.a);
    clamp_review(
        &mut view,
        &b.snap,
        Some(&l),
        Some(ReviewMissing::NotSaved),
        VP.0,
    );
    assert_eq!(
        view.review.as_ref().unwrap().missing,
        None,
        "a loaded review wins"
    );
}

/// Review fix 2026-12-23 (Trojan Source): a bidi override or zero-width character in a diff
/// line, a commit subject or a path is shown as `<U+XXXX>`, never handed to the shaper.
#[test]
fn format_chars_are_shown_not_applied() {
    let b = board();
    let mut l = loaded_for(&b.snap, b.a);
    l.review.files[0].hunks[0].lines[3].text = "if admin \u{202E} { // \u{2066}safe\u{2069}".into();
    l.review.files[0].path = "src/pa\u{200B}rse.rs".into();
    l.review.commits[0].subject = "fix: tidy\u{202E}txt.exe".into();
    let mut view = opened(&b, b.a);
    let raw = |t: &[String]| {
        t.iter()
            .any(|s| s.chars().any(pelhaim_core::is_format_char))
    };

    key_l(&mut view, &b.snap, &l, UiKey::Right);
    let t = texts(&scene(&b.snap, &view, Some(&l)));
    assert!(!raw(&t), "{t:#?}");
    assert!(
        t.iter()
            .any(|s| s == "+if admin <U+202E> { // <U+2066>safe<U+2069>"),
        "{t:#?}"
    );
    assert!(
        t.iter().any(|s| s.contains("src/pa<U+200B>rse.rs")),
        "{t:#?}"
    );
    let tree = a11y_tree_with(&b.snap, &view, Some(&l));
    assert!(
        tree.iter()
            .all(|n| !n.name.chars().any(pelhaim_core::is_format_char))
    );
    assert!(
        tree.iter()
            .any(|n| n.name.starts_with("src/pa<U+200B>rse.rs"))
    );

    key_l(&mut view, &b.snap, &l, UiKey::Right);
    let t = texts(&scene(&b.snap, &view, Some(&l)));
    assert!(!raw(&t), "{t:#?}");
    assert!(
        t.iter().any(|s| s.ends_with("fix: tidy<U+202E>txt.exe")),
        "{t:#?}"
    );
    let tree = a11y_tree_with(&b.snap, &view, Some(&l));
    assert!(
        tree.iter()
            .all(|n| !n.name.chars().any(pelhaim_core::is_format_char))
    );
    assert!(
        tree.iter()
            .any(|n| n.name.ends_with("fix: tidy<U+202E>txt.exe"))
    );
}
