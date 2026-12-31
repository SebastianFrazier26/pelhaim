use std::path::PathBuf;

use pelhaim_board::scene::{popup, tray};
use pelhaim_board::{
    A11yRole, AlertButton, Hit, InsetAction, InsetState, Layout, Mark, Mods, PaletteKind,
    PopupState, R, Scene, SceneInput, UiAction, UiInput, UiKey, ViewState, a11y_tree, board_layout,
    build_scene, fit, on_input, sync,
};
use pelhaim_core::testkit::{sample_board, secs};
use pelhaim_core::{
    Alert, AlertId, AlertKind, AlertState, Answer, AnsweredBy, Choice, LineKey, Origin, Snapshot,
    TagResolution, TrainId, TrainState,
};

const VP: (f32, f32) = (1600.0, 900.0);
const QUESTION: &str = "q:claude:S1:toolu_q";
const ASSIGN: &str = "assign:claude:U1a2b3c4d5";
const STALLED: &str = "stalled:claude:E1:0";

fn id(s: &str) -> AlertId {
    AlertId(s.into())
}

fn layout(snap: &Snapshot, _view: &ViewState) -> Layout {
    board_layout(snap, 1600.0)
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

/// Sends one input against a freshly built scene, as the app does each frame.
fn send(view: &mut ViewState, snap: &Snapshot, ev: UiInput) -> Vec<UiAction> {
    let s = scene(snap, view);
    let l = layout(snap, view);
    on_input(view, &s, snap, &l, VP, 5.0, ev)
}

fn key(view: &mut ViewState, snap: &Snapshot, k: UiKey) -> Vec<UiAction> {
    send(view, snap, UiInput::Key(k, Mods::default()))
}

fn cmd(view: &mut ViewState, snap: &Snapshot, k: UiKey) -> Vec<UiAction> {
    send(
        view,
        snap,
        UiInput::Key(
            k,
            Mods {
                shift: false,
                cmd: true,
            },
        ),
    )
}

fn centre(r: R) -> (f32, f32) {
    (r.x + r.w / 2.0, r.y + r.h / 2.0)
}

fn hit_rect(s: &Scene, h: &Hit) -> R {
    s.hits
        .iter()
        .rev()
        .find(|(_, x)| x == h)
        .unwrap_or_else(|| panic!("no hit {h:?}"))
        .0
}

fn click_hit(view: &mut ViewState, snap: &Snapshot, h: Hit, double: bool) -> Vec<UiAction> {
    let s = scene(snap, view);
    let (x, y) = centre(hit_rect(&s, &h));
    assert_eq!(s.hit_at(x, y), Some(&h), "{h:?} is covered");
    send(view, snap, UiInput::Click { x, y, double })
}

fn popup_id(view: &ViewState) -> Option<&str> {
    view.popup.as_ref().map(|p| p.alert.0.as_str())
}

fn set_state(snap: &mut Snapshot, alert: &str, state: AlertState) {
    snap.alerts
        .iter_mut()
        .find(|a| a.id.0 == alert)
        .unwrap()
        .state = state;
}

fn answered() -> AlertState {
    AlertState::Answered {
        answer: "x".into(),
        by: AnsweredBy::Local,
        at: sample_board().now,
    }
}

#[test]
fn only_one_popup_and_no_focus_steal() {
    let mut snap = sample_board();
    let base = snap
        .alerts
        .iter()
        .find(|a| a.id.0 == ASSIGN)
        .unwrap()
        .clone();
    snap.alerts = (0..30)
        .map(|i| {
            let mut a = base.clone();
            a.id = id(&format!("assign:{i:02}"));
            a.created = base.created + secs(i);
            a
        })
        .collect();
    let mut view = ViewState {
        console_focused: true,
        ..ViewState::default()
    };
    sync(&mut view, &snap);
    assert_eq!(popup_id(&view), Some("assign:00"));
    assert!(view.console_focused);
    assert_eq!(view.shown.len(), 1);
    sync(&mut view, &snap);
    assert_eq!(popup_id(&view), Some("assign:00"));
    assert_eq!(tray::queued_count(&snap, &view), 29);

    assert!(send(&mut view, &snap, UiInput::Text("j".into())).is_empty());
    key(&mut view, &snap, UiKey::Char('j'));
    key(&mut view, &snap, UiKey::Char('1'));
    assert_eq!(view.console.text(), "j");
    assert_eq!(view.selected, None);
    assert_eq!(view.popup.as_ref().unwrap().highlighted, None);
    assert!(view.console_focused);

    // Dismissing one surfaces exactly the next, still without touching focus.
    view.console_focused = false;
    assert_eq!(
        key(&mut view, &snap, UiKey::Esc),
        [UiAction::Dismiss(id("assign:00"))]
    );
    set_state(&mut snap, "assign:00", AlertState::Tray);
    view.console_focused = true;
    sync(&mut view, &snap);
    assert_eq!(popup_id(&view), Some("assign:01"));
    assert!(view.console_focused);
}

#[test]
fn esc_on_popup_dismisses_to_tray() {
    let mut snap = sample_board();
    let mut view = ViewState::default();
    sync(&mut view, &snap);
    assert_eq!(popup_id(&view), Some(ASSIGN));
    assert_eq!(
        key(&mut view, &snap, UiKey::Esc),
        [UiAction::Dismiss(id(ASSIGN))]
    );
    assert_eq!(view.popup, None);

    set_state(&mut snap, ASSIGN, AlertState::Tray);
    sync(&mut view, &snap);
    assert_eq!(
        popup_id(&view),
        Some(QUESTION),
        "the dismissed one stays in the tray"
    );

    // ✕ does the same.
    let close = Hit::Alert {
        id: id(QUESTION),
        button: AlertButton::Close,
    };
    assert_eq!(
        click_hit(&mut view, &snap, close, false),
        [UiAction::Dismiss(id(QUESTION))]
    );
    assert_eq!(view.popup, None);

    // Clicking the tray entry reopens it.
    assert_eq!(
        click_hit(&mut view, &snap, Hit::TrayItem(id(ASSIGN)), false),
        [UiAction::Reopen(id(ASSIGN))]
    );
    assert_eq!(popup_id(&view), Some(ASSIGN));

    // With no popup, Esc closes the inset, then clears the selection.
    view.popup = None;
    view.selected = Some(TrainId(1));
    view.inset = Some(InsetState {
        train: TrainId(1),
        opened_s: 0.0,
    });
    assert!(key(&mut view, &snap, UiKey::Esc).is_empty());
    assert_eq!(
        (view.inset.is_none(), view.selected),
        (true, Some(TrainId(1)))
    );
    key(&mut view, &snap, UiKey::Esc);
    assert_eq!(view.selected, None);
}

#[test]
fn closing_an_answered_popup_sends_no_dismiss() {
    let mut snap = sample_board();
    set_state(&mut snap, QUESTION, answered());
    let mut view = ViewState {
        popup: Some(PopupState::new(id(QUESTION))),
        ..ViewState::default()
    };
    assert!(key(&mut view, &snap, UiKey::Esc).is_empty());
    assert_eq!(view.popup, None);
}

#[test]
fn digit_enter_answers_assign_locally() {
    let snap = sample_board();
    let mut view = ViewState::default();
    sync(&mut view, &snap);
    assert_eq!(popup_id(&view), Some(ASSIGN));
    key(&mut view, &snap, UiKey::Char('2'));
    key(&mut view, &snap, UiKey::Char('9'));
    assert_eq!(view.popup.as_ref().unwrap().highlighted, Some(1));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [UiAction::Answer(Answer {
            alert_id: id(ASSIGN),
            choice: Choice::Options(vec![1]),
            origin: Origin::Local,
        })]
    );

    // A click on an option answers in one go.
    let opt = Hit::Alert {
        id: id(ASSIGN),
        button: AlertButton::Option(5),
    };
    assert_eq!(
        click_hit(&mut view, &snap, opt, false),
        [UiAction::Answer(Answer {
            alert_id: id(ASSIGN),
            choice: Choice::Options(vec![5]),
            origin: Origin::Local,
        })]
    );
}

#[test]
fn digits_ignored_on_observed_question() {
    let snap = sample_board();
    let mut view = ViewState {
        popup: Some(PopupState::new(id(QUESTION))),
        ..ViewState::default()
    };
    key(&mut view, &snap, UiKey::Char('1'));
    assert_eq!(view.popup.as_ref().unwrap().highlighted, None);
    assert!(key(&mut view, &snap, UiKey::Enter).is_empty());
    assert_eq!(view.inset, None, "Enter on a popup never opens the inset");
}

#[test]
fn tab_cycles_open_alerts_oldest_first() {
    let mut snap = sample_board();
    set_state(&mut snap, STALLED, AlertState::Tray);
    let mut view = ViewState::default();
    let mut seen = Vec::new();
    let mut actions = Vec::new();
    for _ in 0..4 {
        actions.push(key(&mut view, &snap, UiKey::Tab));
        seen.push((
            view.selected.unwrap().0,
            popup_id(&view).unwrap().to_string(),
        ));
    }
    assert_eq!(
        seen,
        [
            (6, ASSIGN.to_string()),
            (7, QUESTION.to_string()),
            (4, STALLED.to_string()),
            (6, ASSIGN.to_string()),
        ]
    );
    assert_eq!(
        actions[2],
        [UiAction::Reopen(id(STALLED))],
        "a tray alert reopens"
    );
    let back = send(
        &mut view,
        &snap,
        UiInput::Key(
            UiKey::Tab,
            Mods {
                shift: true,
                cmd: false,
            },
        ),
    );
    assert_eq!(view.selected, Some(TrainId(4)));
    assert_eq!(back, [UiAction::Reopen(id(STALLED))]);
}

#[test]
fn jk_next_prev_in_layout_order() {
    let snap = sample_board();
    let mut view = ViewState::default();
    let mut order = Vec::new();
    for _ in 0..6 {
        key(&mut view, &snap, UiKey::Char('j'));
        order.push(view.selected.unwrap().0);
    }
    assert_eq!(
        order,
        [7, 2, 3, 5, 6, 7],
        "one line train each, by lead; the orchestrator (1) draws no train"
    );
    // From a non-lead member, J steps on from its line train.
    view.selected = Some(TrainId(8));
    key(&mut view, &snap, UiKey::Char('j'));
    assert_eq!(view.selected, Some(TrainId(2)));
    view.selected = Some(TrainId(7));
    key(&mut view, &snap, UiKey::Char('k'));
    assert_eq!(view.selected, Some(TrainId(6)));
    view.selected = None;
    key(&mut view, &snap, UiKey::Char('K'));
    assert_eq!(view.selected, Some(TrainId(6)));
}

#[test]
fn click_yellow_tag_opens_alert_double_click_opens_train_view() {
    let mut snap = sample_board();
    let mut view = ViewState::default();
    click_hit(&mut view, &snap, Hit::Train(TrainId(2)), false);
    assert_eq!(
        (view.selected, view.popup.is_none()),
        (Some(TrainId(2)), true)
    );

    click_hit(&mut view, &snap, Hit::Train(TrainId(7)), false);
    assert_eq!(view.selected, Some(TrainId(7)));
    assert_eq!(popup_id(&view), Some(QUESTION));

    // Ethica's line train shows its working subagent (2) over stalled E1 (4).
    view.popup = None;
    click_hit(&mut view, &snap, Hit::Train(TrainId(2)), false);
    assert!(view.popup.is_none());
    snap.trains.get_mut(&TrainId(2)).unwrap().state = TrainState::Idle;
    click_hit(&mut view, &snap, Hit::Train(TrainId(2)), false);
    assert_eq!(
        popup_id(&view),
        Some(STALLED),
        "stalled is yellow too, and opens the stalled member's alert"
    );

    // M3c answer 1(a): a double-click opens the train view now; `Enter` the inset.
    view.popup = None;
    click_hit(&mut view, &snap, Hit::Train(TrainId(2)), true);
    assert_eq!(
        view.train_view.as_ref().map(|tv| tv.target.clone()),
        Some(pelhaim_core::conversation::ConvTarget::Train(TrainId(2)))
    );
    assert!(view.inset.is_none() && view.popup.is_none());
    pelhaim_board::close_train_view(&mut view);

    // Enter with a selection and no popup opens the inset.
    view.inset = None;
    view.selected = Some(TrainId(3));
    key(&mut view, &snap, UiKey::Enter);
    assert_eq!(view.inset.as_ref().map(|i| i.train), Some(TrainId(3)));
}

#[test]
fn popup_background_click_is_swallowed() {
    let snap = sample_board();
    let mut view = ViewState {
        popup: Some(PopupState::new(id(QUESTION))),
        ..ViewState::default()
    };
    view.selected = Some(TrainId(1));
    let s = scene(&snap, &view);
    let rect = popup::plan(
        &SceneInput {
            snap: &snap,
            view: &view,
            viewport: VP,
            now_s: 0.0,
            palette: PaletteKind::Matte,
            reduced_motion: false,
            review: None,
        },
        &layout(&snap, &view),
    )
    .unwrap()
    .rect;
    let k = 1.5;
    // The navy band, and the tab 4 units above the rect.
    for (ux, uy) in [(rect.x + 3.0, rect.y + 3.0), (rect.x + 14.0, rect.y - 2.0)] {
        let (x, y) = (ux * k, uy * k);
        assert_eq!(s.hit_at(x, y), Some(&Hit::Blocker));
        assert!(
            send(
                &mut view,
                &snap,
                UiInput::Click {
                    x,
                    y,
                    double: false
                }
            )
            .is_empty()
        );
    }
    assert_eq!(view.selected, Some(TrainId(1)));
    assert_eq!(popup_id(&view), Some(QUESTION));

    // A tag under the popup cannot be reached through it.
    let mut under = 0;
    for (r, h) in &s.hits {
        let Hit::Train(_) = h else { continue };
        let (x, y) = centre(*r);
        let ext = R {
            x: (rect.x - 7.0) * k,
            y: (rect.y - 9.0) * k,
            w: (rect.w + 7.0) * k,
            h: (rect.h + 9.0) * k,
        };
        if ext.contains(x, y) {
            under += 1;
            assert!(!matches!(s.hit_at(x, y), Some(Hit::Train(_))));
        }
    }
    assert!(under > 0, "the sample popup covers at least one tag");

    // Its buttons still work.
    let copy = Hit::Alert {
        id: id(QUESTION),
        button: AlertButton::CopySessionId,
    };
    assert_eq!(
        click_hit(&mut view, &snap, copy, false),
        [UiAction::CopyToClipboard("S1".into())]
    );
}

#[test]
fn inset_background_blocks_and_actions_work() {
    let mut snap = sample_board();
    snap.trains.get_mut(&TrainId(1)).unwrap().cwd = Some("/work/pelhaim".into());
    let mut view = ViewState {
        selected: Some(TrainId(2)),
        inset: Some(InsetState {
            train: TrainId(1),
            opened_s: 0.0,
        }),
        ..ViewState::default()
    };
    let s = scene(&snap, &view);
    let blocker = hit_rect(&s, &Hit::Blocker);
    let (x, y) = (blocker.x + 2.0, blocker.y + 2.0);
    assert_eq!(s.hit_at(x, y), Some(&Hit::Blocker));
    assert!(
        send(
            &mut view,
            &snap,
            UiInput::Click {
                x,
                y,
                double: false
            }
        )
        .is_empty()
    );
    assert_eq!(view.selected, Some(TrainId(2)));

    assert_eq!(
        click_hit(
            &mut view,
            &snap,
            Hit::InsetAction(InsetAction::OpenCwd),
            false
        ),
        [UiAction::Reveal(PathBuf::from("/work/pelhaim"))]
    );
    assert_eq!(
        click_hit(
            &mut view,
            &snap,
            Hit::InsetAction(InsetAction::CopySessionId),
            false
        ),
        [UiAction::CopyToClipboard("D1".into())]
    );
    click_hit(
        &mut view,
        &snap,
        Hit::InsetAction(InsetAction::Close),
        false,
    );
    assert_eq!(view.inset, None);

    snap.trains.get_mut(&TrainId(1)).unwrap().cwd = None;
    view.inset = Some(InsetState {
        train: TrainId(1),
        opened_s: 0.0,
    });
    assert!(
        click_hit(
            &mut view,
            &snap,
            Hit::InsetAction(InsetAction::OpenCwd),
            false
        )
        .is_empty()
    );
}

#[test]
fn log_decision_on_dispatch_asks_project_first() {
    let mut snap = sample_board();
    set_state(&mut snap, ASSIGN, answered());
    let mut view = ViewState {
        popup: Some(PopupState::new(id(ASSIGN))),
        ..ViewState::default()
    };
    let log = Hit::Alert {
        id: id(ASSIGN),
        button: AlertButton::LogDecision,
    };
    assert!(click_hit(&mut view, &snap, log.clone(), false).is_empty());
    assert!(view.popup.as_ref().unwrap().picking_project);
    let pick = Hit::Alert {
        id: id(ASSIGN),
        button: AlertButton::ProjectPick(1),
    };
    assert_eq!(
        click_hit(&mut view, &snap, pick, false),
        [UiAction::LogDecision {
            alert: id(ASSIGN),
            project: Some("ethica".into()),
        }]
    );
    assert!(!view.popup.as_ref().unwrap().picking_project);

    // By keyboard: a digit picks, Enter logs.
    click_hit(&mut view, &snap, log.clone(), false);
    key(&mut view, &snap, UiKey::Char('3'));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [UiAction::LogDecision {
            alert: id(ASSIGN),
            project: Some("cabn".into()),
        }]
    );

    // F39: the train's current line decides, not the alert's (still Unsorted) line.
    let track = snap.trains[&TrainId(6)].track;
    snap.tracks.get_mut(&track).unwrap().line = LineKey::Project("cabn".into());
    view.popup = Some(PopupState::new(id(ASSIGN)));
    assert_eq!(
        click_hit(&mut view, &snap, log, false),
        [UiAction::LogDecision {
            alert: id(ASSIGN),
            project: None,
        }]
    );
    assert!(!view.popup.as_ref().unwrap().picking_project);
}

#[test]
fn space_freezes_board_snapshot_only() {
    let snap = sample_board();
    let mut view = ViewState::default();
    key(&mut view, &snap, UiKey::Space);
    assert!(view.paused);
    assert_eq!(view.frozen.as_deref(), Some(&snap));

    let mut live = snap.clone();
    live.version += 1;
    live.trains.get_mut(&TrainId(1)).unwrap().state = TrainState::Done;
    sync(&mut view, &live);
    assert_eq!(
        view.frozen.as_deref(),
        Some(&snap),
        "the board stays frozen"
    );
    assert_eq!(
        popup_id(&view),
        Some(ASSIGN),
        "popups follow the live snapshot"
    );

    key(&mut view, &live, UiKey::Space);
    assert!(!view.paused);
    assert_eq!(view.frozen, None);
}

#[test]
fn zero_fits_and_cmd_plus_zooms_clamped() {
    let snap = sample_board();
    let mut view = ViewState {
        k: 3.0,
        ox: -500.0,
        oy: 40.0,
        ..ViewState::default()
    };
    key(&mut view, &snap, UiKey::Char('0'));
    let f = fit(layout(&snap, &view).content, VP);
    assert_eq!((view.k, view.ox, view.oy), (f.k, f.ox, f.oy));

    let c = (VP.0 / 2.0, VP.1 / 2.0);
    let before = view.view().inv(c.0, c.1);
    let k0 = view.k;
    cmd(&mut view, &snap, UiKey::Char('='));
    assert!((view.k - k0 * 1.25).abs() < 1e-4);
    let after = view.view().inv(c.0, c.1);
    assert!((before.0 - after.0).abs() < 1e-3 && (before.1 - after.1).abs() < 1e-3);
    for _ in 0..40 {
        cmd(&mut view, &snap, UiKey::Char('='));
    }
    assert_eq!(view.k, 8.0);
    for _ in 0..40 {
        cmd(&mut view, &snap, UiKey::Char('-'));
    }
    assert_eq!(view.k, 0.25);

    // F fits the selected train's track; with no selection it does nothing.
    let unchanged = view.clone();
    key(&mut view, &snap, UiKey::Char('f'));
    assert_eq!(view, unchanged);
    view.selected = Some(TrainId(7));
    key(&mut view, &snap, UiKey::Char('F'));
    let l = layout(&snap, &view);
    let g = l.geom_of(TrainId(7)).unwrap();
    let y = view.view().y(g.pts[0].1);
    assert!(view.k > 0.25 && y > 0.0 && y < VP.1);

    // Pointer zoom keeps the point under the cursor.
    let at = (300.0, 200.0);
    let before = view.view().inv(at.0, at.1);
    send(&mut view, &snap, UiInput::Zoom { factor: 0.5, at });
    let after = view.view().inv(at.0, at.1);
    assert!((before.0 - after.0).abs() < 1e-3 && (before.1 - after.1).abs() < 1e-3);
    let (ox, oy) = (view.ox, view.oy);
    send(&mut view, &snap, UiInput::Drag { dx: 10.0, dy: -4.0 });
    send(&mut view, &snap, UiInput::Scroll { dx: 1.0, dy: 2.0 });
    assert_eq!((view.ox, view.oy), (ox + 11.0, oy - 2.0));
}

#[test]
fn console_commands_reply_in_the_radio_log() {
    let snap = sample_board();
    let mut view = ViewState::default();
    key(&mut view, &snap, UiKey::Char('/'));
    assert!(view.console_focused);
    assert_eq!(view.console.text(), "/");
    send(&mut view, &snap, UiInput::Text("mode".into()));
    assert!(key(&mut view, &snap, UiKey::Enter).is_empty());
    assert_eq!(view.console.text(), "");
    assert!(view.radio_log_open);
    let log: Vec<_> = view
        .radio_log
        .iter()
        .map(|c| (c.mark, c.text.as_str()))
        .collect();
    assert_eq!(
        log,
        [
            (Mark::Done, "observe"),
            (Mark::Pending, "launch (M2)"),
            (Mark::Pending, "direct (M4)"),
        ]
    );

    let run = |view: &mut ViewState, s: &str| {
        send(view, &snap, UiInput::Text(s.into()));
        key(view, &snap, UiKey::Enter)
    };
    run(&mut view, "@1148 hi");
    run(&mut view, "/bogus");
    let tail: Vec<_> = view.radio_log[3..]
        .iter()
        .map(|c| (c.mark, c.text.clone()))
        .collect();
    assert_eq!(
        tail,
        [
            (
                Mark::Needs,
                "observed sessions are answered in their own terminal".to_string()
            ),
            (Mark::Failed, "unknown command: /bogus".to_string()),
        ]
    );
    assert_eq!(
        run(&mut view, "/decisions export"),
        [UiAction::ExportPending]
    );

    view.oy = 123.0;
    view.k = 2.0;
    run(&mut view, "/goto ethica");
    let l = layout(&snap, &view);
    let top = l
        .lines
        .iter()
        .find(|b| b.key == LineKey::Project("ethica".into()))
        .unwrap()
        .top;
    assert_eq!(view.view().y(top), 0.0);

    // Editing keys, then Esc unfocuses; cmd+Up toggles the radio log.
    send(&mut view, &snap, UiInput::Text("ab".into()));
    key(&mut view, &snap, UiKey::Left);
    key(&mut view, &snap, UiKey::Backspace);
    assert_eq!(view.console.text(), "b");
    send(&mut view, &snap, UiInput::Preedit(Some("に".into())));
    assert_eq!(view.console.preedit.as_deref(), Some("に"));
    cmd(&mut view, &snap, UiKey::Up);
    assert!(!view.radio_log_open);
    key(&mut view, &snap, UiKey::Esc);
    assert!(!view.console_focused);
    send(&mut view, &snap, UiInput::Text("zz".into()));
    assert_eq!(
        view.console.text(),
        "b",
        "text never lands in an unfocused console"
    );

    let s = scene(&snap, &view);
    let (x, y) = centre(hit_rect(&s, &Hit::Console));
    send(
        &mut view,
        &snap,
        UiInput::Click {
            x,
            y,
            double: false,
        },
    );
    assert!(view.console_focused);
}

#[test]
fn decisions_command_lists_up_to_ten() {
    let mut snap = sample_board();
    let mut view = ViewState {
        console_focused: true,
        ..ViewState::default()
    };
    let d = pelhaim_core::Decision {
        id: pelhaim_core::DecisionId(1),
        project: "ethica".into(),
        date: sample_board().now.date_naive(),
        title: "Ship v0".into(),
        why: "ok".into(),
        who: pelhaim_core::Who::Owner,
        origin: Origin::Local,
        source_alert: None,
        written_to_md: true,
        project_name: None,
        plan_step: None,
        session: None,
    };
    snap.decisions_recent = (0..12)
        .map(|i| pelhaim_core::Decision {
            written_to_md: i != 0,
            ..d.clone()
        })
        .collect();
    send(&mut view, &snap, UiInput::Text("/decisions".into()));
    key(&mut view, &snap, UiKey::Enter);
    assert_eq!(view.radio_log.len(), 10);
    assert_eq!(view.radio_log[0].mark, Mark::Pending);
    assert_eq!(view.radio_log[1].mark, Mark::Done);
    assert!(view.radio_log[0].text.contains("ethica: Ship v0"));
}

#[test]
fn lamp_pauses_keep_awake() {
    let snap = sample_board();
    let mut view = ViewState::default();
    assert_eq!(
        click_hit(&mut view, &snap, Hit::Lamp, false),
        [UiAction::PauseKeepAwake]
    );
}

#[test]
fn move_sets_hover_and_redraws_on_change() {
    let snap = sample_board();
    let mut view = ViewState::default();
    let s = scene(&snap, &view);
    let (x, y) = centre(hit_rect(&s, &Hit::Lamp));
    assert_eq!(
        send(&mut view, &snap, UiInput::Move { x, y }),
        [UiAction::Redraw]
    );
    assert_eq!(view.hover, Some(Hit::Lamp));
    assert!(send(&mut view, &snap, UiInput::Move { x, y }).is_empty());
    send(&mut view, &snap, UiInput::Move { x: -5.0, y: -5.0 });
    assert_eq!(view.hover, None);
}

#[test]
fn sync_closes_popups_for_gone_alerts() {
    let mut snap = sample_board();
    let mut view = ViewState::default();
    sync(&mut view, &snap);
    assert_eq!(popup_id(&view), Some(ASSIGN));
    snap.alerts.retain(|a| a.id.0 != ASSIGN);
    sync(&mut view, &snap);
    assert_eq!(popup_id(&view), Some(QUESTION));
    assert!(!view.shown.contains(&id(ASSIGN)));
}

#[test]
fn a11y_train_name_format() {
    let mut snap = sample_board();
    let view = ViewState {
        popup: Some(PopupState {
            highlighted: Some(0),
            ..PopupState::new(id(QUESTION))
        }),
        ..ViewState::default()
    };
    let tree = a11y_tree(&snap, &view);
    let by_id = |i: &str| tree.iter().find(|n| n.id == i).unwrap();
    assert_eq!(tree[0].role, A11yRole::Window);
    let t7 = by_id("train:7");
    assert_eq!(t7.role, A11yRole::Train);
    assert_eq!(
        t7.name,
        "Train 1423, SAFEASCENT, waiting on you: Proceed to C1?, 2 agents: \
         1423 Claude session (waiting on you: Proceed to C1?); 1424 Risk model check (working)"
    );
    assert_eq!(
        by_id("train:5").name,
        "Train 1400, LOOSY-GOOSE, failed: aborted"
    );

    let groups: Vec<_> = tree[0]
        .children
        .iter()
        .map(|c| by_id(c))
        .filter(|n| n.role == A11yRole::Group)
        .collect();
    assert_eq!(groups.len(), snap.lines.len());
    let ethica = groups.iter().find(|g| g.name == "ETHICA").unwrap();
    assert_eq!(ethica.children, ["train:2"], "one train per line");
    assert!(
        by_id("train:2").name.contains("2 agents: "),
        "{}",
        by_id("train:2").name
    );

    let dialog = tree.iter().find(|n| n.role == A11yRole::Dialog).unwrap();
    assert!(dialog.name.contains("Proceed to C1?"), "{}", dialog.name);
    let opts: Vec<_> = dialog
        .children
        .iter()
        .map(|c| by_id(c))
        .filter(|n| n.role == A11yRole::Checkbox)
        .map(|n| n.name.as_str())
        .collect();
    assert_eq!(opts, ["1 Proceed to C1 rehearsal, selected", "2 Hold at B"]);
    assert!(tree[0].children.contains(&dialog.id));
    let console = by_id(tree[0].children.last().unwrap());
    assert_eq!(console.role, A11yRole::TextInput);

    // F31: a mis-tag names the slug it asked for.
    snap.trains.get_mut(&TrainId(6)).unwrap().tag = TagResolution::MisTagged("ethca".into());
    let tree = a11y_tree(&snap, &ViewState::default());
    let t6 = tree.iter().find(|n| n.id == "train:6").unwrap();
    assert_eq!(
        t6.name,
        "Train 1410, UNSORTED, idle, tag: ethca (unknown project)"
    );
    assert!(tree.iter().all(|n| n.role != A11yRole::Dialog));
}

// ---- M2 actions (Task 16) ----

mod m2 {
    use std::path::PathBuf;

    use pelhaim_core::testkit::{self, launch_cfg, plan4, step};
    use pelhaim_core::{
        AlertId, Answer, Choice, Command, Effect, Engine, Input, Job, OrchEvent, Origin, PlanStep,
        RefSnapshot, RestoredState, Snapshot, StationId, Ts,
    };

    pub fn t(hms: &str) -> Ts {
        testkit::ts(&format!("2026-12-17T{hms}Z"))
    }

    pub fn drafted(steps: Vec<PlanStep>) -> (Engine, AlertId) {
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
        e.apply(Input::Orch(OrchEvent::PlanDrafted { req, steps }));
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

    pub fn plan4_draft() -> (Engine, AlertId) {
        drafted(plan4())
    }

    pub fn approve(e: &mut Engine, alert: AlertId) {
        e.answer(
            Answer {
                alert_id: alert,
                choice: Choice::Options(vec![0]),
                origin: Origin::Local,
            },
            t("09:05:00"),
        );
    }

    pub fn station(s: &Snapshot, step: &str) -> StationId {
        s.stations
            .values()
            .find(|st| st.plan.as_ref().is_some_and(|(_, id)| id == step))
            .unwrap()
            .id
    }

    pub fn ready(e: &mut Engine, step: &str) {
        let station = station(&e.snapshot(), step);
        e.apply(Input::Orch(OrchEvent::WorktreeReady {
            station,
            path: PathBuf::from(format!("/wt/proj/{step}")),
            refs: RefSnapshot::default(),
        }));
    }

    /// Two independent steps, both running: two launched agents on one line.
    pub fn two_agents() -> Engine {
        let (mut e, alert) = drafted(vec![
            step("x", "First part", &[], 1.0),
            step("y", "Second part", &[], 1.0),
        ]);
        approve(&mut e, alert);
        ready(&mut e, "x");
        ready(&mut e, "y");
        e
    }

    /// plan4 approved, `a` done, `c` (security) finished and waiting for sign-off.
    pub fn awaiting_signoff() -> (Snapshot, AlertId) {
        let (mut e, alert) = plan4_draft();
        approve(&mut e, alert);
        ready(&mut e, "a");
        let a = station(&e.snapshot(), "a");
        testkit::finish_station(&mut e, a, t("10:00:00"));
        ready(&mut e, "c");
        let c = station(&e.snapshot(), "c");
        testkit::finish_station(&mut e, c, t("10:30:00"));
        let s = e.snapshot();
        let id = s
            .alerts
            .iter()
            .find(|a| matches!(a.kind, pelhaim_core::AlertKind::Signoff { .. }) && a.is_open())
            .unwrap()
            .id
            .clone();
        (s, id)
    }
}

fn open_popup(id: &AlertId) -> ViewState {
    ViewState {
        popup: Some(PopupState::new(id.clone())),
        ..ViewState::default()
    }
}

fn local(alert: &AlertId, choice: Choice) -> UiAction {
    UiAction::Answer(Answer {
        alert_id: alert.clone(),
        choice,
        origin: Origin::Local,
    })
}

fn row_rect(view: &ViewState, snap: &Snapshot, prefix: &str) -> R {
    let inp = SceneInput {
        snap,
        view,
        viewport: VP,
        now_s: 0.0,
        palette: PaletteKind::Matte,
        reduced_motion: false,
        review: None,
    };
    let p = popup::plan(&inp, &layout(snap, view)).unwrap();
    let i = p
        .rows
        .iter()
        .position(|r| r.text().starts_with(prefix))
        .unwrap_or_else(|| panic!("no row {prefix:?}"));
    // The overlay is drawn at 1.5×, rows from the body top (band 8, top pad 16, row 11).
    R {
        x: (p.rect.x + 10.0) * 1.5,
        y: (p.rect.y + 8.0 + 16.0 + i as f32 * 11.0) * 1.5,
        w: (p.rect.w - 20.0) * 1.5,
        h: 11.0 * 1.5,
    }
}

fn click_at(view: &mut ViewState, snap: &Snapshot, (x, y): (f32, f32)) -> Vec<UiAction> {
    send(
        view,
        snap,
        UiInput::Click {
            x,
            y,
            double: false,
        },
    )
}

fn alert_with(snap: &mut Snapshot, id: &str, kind: AlertKind, train: Option<TrainId>) -> AlertId {
    snap.alerts.push(pelhaim_core::Alert {
        id: AlertId(id.into()),
        train,
        line: LineKey::Project("safeascent".into()),
        kind,
        created: snap.now,
        state: AlertState::Open,
        answerable: true,
        decision: None,
    });
    AlertId(id.into())
}

#[test]
fn plan_review_rows_are_read_only() {
    let (e, alert) = m2::plan4_draft();
    let snap = e.snapshot();
    let mut view = open_popup(&alert);
    for prefix in ["☑ a ", "☑ c ", "plan ETA", "* added by pelhaim"] {
        let r = row_rect(&view, &snap, prefix);
        let s = scene(&snap, &view);
        let c = centre(r);
        assert_eq!(s.hit_at(c.0, c.1), Some(&Hit::Blocker), "{prefix}");
        assert!(click_at(&mut view, &snap, c).is_empty(), "{prefix}");
    }
    assert_eq!(view.popup.as_ref().unwrap().highlighted, None);
    // Approve through the button still works.
    let c = centre(row_rect(&view, &snap, "[1] Approve"));
    assert_eq!(
        click_at(&mut view, &snap, c),
        [local(&alert, Choice::Options(vec![0]))]
    );
}

#[test]
fn plan_review_approve_disabled_and_edit_sends_command() {
    let (e, alert) = m2::plan4_draft();
    let mut snap = e.snapshot();
    let plan_id = *snap.plans.keys().next().unwrap();
    let mut view = open_popup(&alert);
    assert_eq!(
        key(&mut view, &snap, UiKey::Char('e')),
        [UiAction::Command(pelhaim_core::Command::EditPlan {
            plan: plan_id,
            at: snap.now,
        })]
    );
    key(&mut view, &snap, UiKey::Char('2'));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [local(&alert, Choice::Options(vec![1]))]
    );

    // Errors: `1` neither highlights nor sends.
    let a = snap.alerts.iter_mut().find(|a| a.id == alert).unwrap();
    if let AlertKind::PlanReview { errors, .. } = &mut a.kind {
        errors.push("steps a, b form a cycle".into());
    }
    let mut view = open_popup(&alert);
    key(&mut view, &snap, UiKey::Char('1'));
    assert_eq!(view.popup.as_ref().unwrap().highlighted, None);
    assert!(key(&mut view, &snap, UiKey::Enter).is_empty());
    let c = centre(row_rect(&view, &snap, "[1] Approve"));
    assert!(click_at(&mut view, &snap, c).is_empty());

    // A superseded revision offers nothing.
    let mut snap = e.snapshot();
    snap.plans.values_mut().next().unwrap().plan.revision += 1;
    let mut view = open_popup(&alert);
    key(&mut view, &snap, UiKey::Char('1'));
    assert!(key(&mut view, &snap, UiKey::Enter).is_empty());
    assert!(key(&mut view, &snap, UiKey::Char('e')).is_empty());
}

fn git_snap() -> (Snapshot, AlertId) {
    let mut snap = sample_board();
    let id = alert_with(
        &mut snap,
        "git:1:a",
        AlertKind::GitApproval {
            prs: vec![pelhaim_core::PrSpec {
                branch: "pelhaim/safeascent/a-1001".into(),
                base: "main".into(),
                title: "t".into(),
                body: "b".into(),
                commits: vec!["abc123 First".into()],
                diffstat: " 1 file changed".into(),
                head: String::new(),
                push_url: String::new(),
                open_pr: String::new(),
            }],
        },
        None,
    );
    (snap, id)
}

#[test]
fn git_approval_close_never_approves() {
    let (snap, id) = git_snap();
    let approve = |acts: &[UiAction]| acts.iter().any(|a| matches!(a, UiAction::Answer(_)));

    let mut view = open_popup(&id);
    let acts = click_hit(
        &mut view,
        &snap,
        Hit::Alert {
            id: id.clone(),
            button: AlertButton::Close,
        },
        false,
    );
    assert_eq!(acts, [UiAction::Dismiss(id.clone())]);

    let mut view = open_popup(&id);
    let acts = key(&mut view, &snap, UiKey::Esc);
    assert_eq!(acts, [UiAction::Dismiss(id.clone())]);

    let mut view = open_popup(&id);
    let acts = key(&mut view, &snap, UiKey::Char('n'));
    assert_eq!(acts, [UiAction::Dismiss(id.clone())]);
    assert!(view.popup.is_none());

    let mut view = open_popup(&id);
    let c = centre(row_rect(&view, &snap, "[N] Not now"));
    let acts = click_at(&mut view, &snap, c);
    assert_eq!(acts, [UiAction::Dismiss(id.clone())]);
    assert!(!approve(&acts));

    // Only `[1] Approve` approves.
    let mut view = open_popup(&id);
    key(&mut view, &snap, UiKey::Char('1'));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [local(&id, Choice::Options(vec![0]))]
    );
}

#[test]
fn git_approval_decline_answers_option_two() {
    let (snap, id) = git_snap();
    let mut view = open_popup(&id);
    key(&mut view, &snap, UiKey::Char('2'));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [local(&id, Choice::Options(vec![1]))]
    );

    let mut view = open_popup(&id);
    let c = centre(row_rect(&view, &snap, "[2] Decline"));
    assert_eq!(
        click_at(&mut view, &snap, c),
        [local(&id, Choice::Options(vec![1]))]
    );

    // Not answerable: Decline is drawn disabled and does nothing.
    let mut snap = snap;
    snap.alerts
        .iter_mut()
        .find(|a| a.id == id)
        .unwrap()
        .answerable = false;
    let mut view = open_popup(&id);
    key(&mut view, &snap, UiKey::Char('2'));
    assert!(key(&mut view, &snap, UiKey::Enter).is_empty());
}

#[test]
fn permission_keys_map_to_options() {
    let mut snap = sample_board();
    let id = alert_with(
        &mut snap,
        "perm:1",
        AlertKind::Permission {
            tool: "Bash".into(),
            input_summary: "cargo publish".into(),
            request_id: "r1".into(),
        },
        Some(TrainId(7)),
    );
    for (k, i) in [('1', 0), ('2', 1), ('3', 2)] {
        let mut view = open_popup(&id);
        assert!(key(&mut view, &snap, UiKey::Char(k)).is_empty());
        assert_eq!(view.popup.as_ref().unwrap().highlighted, Some(i));
        assert_eq!(
            key(&mut view, &snap, UiKey::Enter),
            [local(&id, Choice::Options(vec![i]))]
        );
    }
    let mut view = open_popup(&id);
    assert!(key(&mut view, &snap, UiKey::Char('4')).is_empty());
    assert_eq!(view.popup.as_ref().unwrap().highlighted, None);
    let acts = click_hit(
        &mut view,
        &snap,
        Hit::Alert {
            id: id.clone(),
            button: AlertButton::Option(2),
        },
        false,
    );
    assert_eq!(acts, [local(&id, Choice::Options(vec![2]))]);
}

#[test]
fn reject_with_note_sends_text() {
    let (snap, id) = m2::awaiting_signoff();
    let mut view = open_popup(&id);
    assert!(key(&mut view, &snap, UiKey::Char('r')).is_empty());
    assert!(view.console_focused, "the note is typed in the console");
    assert_eq!(view.field.as_ref(), Some(&id));
    assert!(
        key(&mut view, &snap, UiKey::Enter).is_empty(),
        "empty note sends nothing"
    );
    send(
        &mut view,
        &snap,
        UiInput::Text("needs a test for /x".into()),
    );
    // The field row echoes the note.
    let inp = SceneInput {
        snap: &snap,
        view: &view,
        viewport: VP,
        now_s: 0.0,
        palette: PaletteKind::Matte,
        reduced_motion: false,
        review: None,
    };
    let p = popup::plan(&inp, &layout(&snap, &view)).unwrap();
    assert!(
        p.rows
            .iter()
            .any(|r| r.highlight && r.text() == "[R] Reject with note: needs a test for /x"),
        "{:#?}",
        p.rows.iter().map(|r| r.text()).collect::<Vec<_>>()
    );
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [local(&id, Choice::Text("needs a test for /x".into()))]
    );
    assert_eq!(view.field, None);

    // By mouse, and Esc in the console drops the field.
    let mut view = open_popup(&id);
    let acts = click_hit(
        &mut view,
        &snap,
        Hit::Alert {
            id: id.clone(),
            button: AlertButton::Field,
        },
        false,
    );
    assert!(acts.is_empty());
    assert!(view.console_focused && view.field.is_some());
    key(&mut view, &snap, UiKey::Esc);
    assert!(!view.console_focused);
    assert_eq!(view.field, None);

    // `[1] Sign off`.
    let mut view = open_popup(&id);
    key(&mut view, &snap, UiKey::Char('1'));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [local(&id, Choice::Options(vec![0]))]
    );
}

#[test]
fn nudge_field_only_when_the_train_can_be_sent_to() {
    let mut snap = sample_board();
    let off = alert_with(
        &mut snap,
        "stopped:off",
        AlertKind::Stopped {
            summary: "s".into(),
            can_send: false,
        },
        Some(TrainId(7)),
    );
    let on = alert_with(
        &mut snap,
        "stopped:on",
        AlertKind::Stopped {
            summary: "s".into(),
            can_send: true,
        },
        Some(TrainId(7)),
    );
    let mut view = open_popup(&off);
    assert!(key(&mut view, &snap, UiKey::Char('n')).is_empty());
    assert!(!view.console_focused && view.field.is_none());
    key(&mut view, &snap, UiKey::Char('1'));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [local(&off, Choice::Options(vec![0]))]
    );

    let mut view = open_popup(&on);
    key(&mut view, &snap, UiKey::Char('n'));
    assert_eq!(view.field.as_ref(), Some(&on));
    send(&mut view, &snap, UiInput::Text("keep going".into()));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [local(&on, Choice::Text("keep going".into()))]
    );
}

#[test]
fn failure_popup_retry_station_sends_retry() {
    let (mut e, alert) = m2::plan4_draft();
    m2::approve(&mut e, alert);
    let a = m2::station(&e.snapshot(), "a");
    e.apply(pelhaim_core::Input::Orch(
        pelhaim_core::OrchEvent::WorktreeFailed {
            station: a,
            reason: "branch exists".into(),
        },
    ));
    let snap = e.snapshot();
    let f = AlertId(format!("station-failed:{}", a.0));
    let retry = UiAction::Command(pelhaim_core::Command::RetryStation {
        station: a,
        at: snap.now,
    });
    let mut view = open_popup(&f);
    assert_eq!(
        key(&mut view, &snap, UiKey::Char('r')),
        std::slice::from_ref(&retry)
    );
    let mut view = open_popup(&f);
    let acts = click_hit(
        &mut view,
        &snap,
        Hit::Alert {
            id: f.clone(),
            button: AlertButton::RetryStation,
        },
        false,
    );
    assert_eq!(acts, [retry]);
}

/// Owner, 2026-12-21: `[R] Retry` on a failed fill or refs check re-runs its job.
#[test]
fn failure_popup_retry_job_sends_retry() {
    let mut snap = sample_board();
    let f = AlertId("fill-failed:git:1:a".into());
    snap.alerts.push(Alert {
        id: f.clone(),
        train: None,
        line: LineKey::Project("proj".into()),
        kind: AlertKind::Failure {
            reason: "fill pull requests failed: git log: timed out after 2m".into(),
        },
        created: snap.now,
        state: AlertState::Open,
        answerable: false,
        decision: None,
    });
    let retry = UiAction::Command(pelhaim_core::Command::RetryJob { alert: f.clone() });
    let mut view = open_popup(&f);
    assert_eq!(
        key(&mut view, &snap, UiKey::Char('r')),
        std::slice::from_ref(&retry)
    );
    let mut view = open_popup(&f);
    let acts = click_hit(
        &mut view,
        &snap,
        Hit::Alert {
            id: f.clone(),
            button: AlertButton::RetryJob,
        },
        false,
    );
    assert_eq!(acts, [retry]);
}

#[test]
fn launched_question_options_answer_by_digit() {
    let mut snap = sample_board();
    let q = pelhaim_core::testkit::question("Input", "Reject or clamp?", &["Reject", "Clamp"]);
    let id = alert_with(
        &mut snap,
        "q:launched",
        AlertKind::Question { questions: vec![q] },
        Some(TrainId(7)),
    );
    let mut view = open_popup(&id);
    key(&mut view, &snap, UiKey::Char('2'));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [local(&id, Choice::Options(vec![1]))]
    );
}

fn inset_on(t: TrainId) -> ViewState {
    ViewState {
        inset: Some(InsetState {
            train: t,
            opened_s: 0.0,
        }),
        ..ViewState::default()
    }
}

fn shift(view: &mut ViewState, snap: &Snapshot, c: char) -> Vec<UiAction> {
    send(
        view,
        snap,
        UiInput::Key(
            UiKey::Char(c),
            Mods {
                shift: true,
                cmd: false,
            },
        ),
    )
}

#[test]
fn inset_lists_agents_and_acts_on_selected() {
    use pelhaim_core::Command;
    let e = m2::two_agents();
    let snap = e.snapshot();
    let by_label = |l: &str| snap.trains.values().find(|t| t.label == l).unwrap();
    let (x, y) = (by_label("First part"), by_label("Second part"));
    let num = |t: &pelhaim_core::Train| pelhaim_core::format_train_number(t.number);
    let lines: Vec<String> = pelhaim_board::scene::inset::info_lines(
        &snap,
        x,
        &pelhaim_board::palette(PaletteKind::Matte),
    )
    .into_iter()
    .map(|(s, _)| s)
    .collect();
    assert!(
        lines.contains(&format!("{} claude First part ▸", num(x))),
        "{lines:#?}"
    );
    assert!(
        lines.contains(&format!("{} claude Second part ▸", num(y))),
        "{lines:#?}"
    );

    let mut view = inset_on(x.id);
    let now = snap.now;
    assert_eq!(
        key(&mut view, &snap, UiKey::Char('t')),
        [UiAction::Command(Command::TakeOver {
            train: x.id,
            force: false,
            at: now
        })]
    );
    key(&mut view, &snap, UiKey::Down);
    assert_eq!(
        key(&mut view, &snap, UiKey::Char('t')),
        [UiAction::Command(Command::TakeOver {
            train: y.id,
            force: false,
            at: now
        })]
    );
    assert_eq!(
        shift(&mut view, &snap, 'T'),
        [UiAction::Command(Command::TakeOver {
            train: y.id,
            force: true,
            at: now
        })]
    );
    assert_eq!(
        key(&mut view, &snap, UiKey::Char('s')),
        [UiAction::Command(Command::StopTrain {
            train: y.id,
            at: now
        })]
    );
    assert_eq!(
        key(&mut view, &snap, UiKey::Char('o')),
        [UiAction::Command(Command::OpenWorktree { train: y.id })]
    );
    assert!(
        key(&mut view, &snap, UiKey::Char('r')).is_empty(),
        "retry only on a failed station"
    );
    key(&mut view, &snap, UiKey::Down);
    assert_eq!(view.inset_agent, Some(y.id), "the last row stays selected");
    key(&mut view, &snap, UiKey::Up);
    assert_eq!(view.inset_agent, Some(x.id));

    // Clicking a row selects it; the inset's buttons act on the selection.
    let s = scene(&snap, &view);
    assert!(
        s.hits
            .iter()
            .any(|(_, h)| *h == Hit::InsetAction(InsetAction::TakeOver))
    );
    click_hit(
        &mut view,
        &snap,
        Hit::InsetAction(InsetAction::Agent(y.id)),
        false,
    );
    assert_eq!(view.inset_agent, Some(y.id));
    assert_eq!(
        click_hit(&mut view, &snap, Hit::InsetAction(InsetAction::Stop), false),
        [UiAction::Command(Command::StopTrain {
            train: y.id,
            at: now
        })]
    );
    assert_eq!(
        click_hit(
            &mut view,
            &snap,
            Hit::InsetAction(InsetAction::OpenWorktree),
            false
        ),
        [UiAction::Command(Command::OpenWorktree { train: y.id })]
    );

    // A failed station is retried; a taken-over agent is no longer driven.
    let mut snap2 = snap.clone();
    let ys = m2::station(&snap2, "y");
    snap2.stations.get_mut(&ys).unwrap().status = pelhaim_core::StationStatus::Failed;
    snap2.trains.get_mut(&y.id).unwrap().state = TrainState::Detached;
    let mut view = inset_on(x.id);
    key(&mut view, &snap2, UiKey::Down);
    assert_eq!(
        key(&mut view, &snap2, UiKey::Char('r')),
        [UiAction::Command(Command::RetryStation {
            station: ys,
            at: now
        })]
    );
    assert!(key(&mut view, &snap2, UiKey::Char('t')).is_empty());
    assert!(key(&mut view, &snap2, UiKey::Char('s')).is_empty());

    // A taken-over agent whose station is still Active offers Retry too; the engine asks
    // the owner to confirm before it runs anything.
    snap2.stations.get_mut(&ys).unwrap().status = pelhaim_core::StationStatus::Active;
    let mut view = inset_on(x.id);
    key(&mut view, &snap2, UiKey::Down);
    assert_eq!(
        key(&mut view, &snap2, UiKey::Char('r')),
        [UiAction::Command(Command::RetryStation {
            station: ys,
            at: now
        })]
    );
}

#[test]
fn confirm_retry_popup_retries_on_one_and_closes_on_not_now() {
    let (e, _) = m2::plan4_draft();
    let mut snap = e.snapshot();
    let a = m2::station(&snap, "a");
    snap.stations.get_mut(&a).unwrap().status = pelhaim_core::StationStatus::Active;
    let id = alert_with(
        &mut snap,
        "confirm-retry:1",
        AlertKind::ConfirmRetry {
            station: a,
            summary: "Train 941 was taken over in a terminal.".into(),
        },
        None,
    );
    let mut view = open_popup(&id);
    key(&mut view, &snap, UiKey::Char('1'));
    assert_eq!(
        key(&mut view, &snap, UiKey::Enter),
        [local(&id, Choice::Options(vec![0]))]
    );
    let mut view = open_popup(&id);
    assert_eq!(
        key(&mut view, &snap, UiKey::Char('n')),
        [UiAction::Dismiss(id.clone())]
    );

    let tree = a11y_tree(&snap, &open_popup(&id));
    let dialog = tree.iter().find(|n| n.role == A11yRole::Dialog).unwrap();
    let got: Vec<(A11yRole, String)> = std::iter::once((dialog.role, dialog.name.clone()))
        .chain(dialog.children.iter().map(|c| {
            let n = tree.iter().find(|n| &n.id == c).unwrap();
            (n.role, n.name.clone())
        }))
        .collect();
    assert!(got[0].1.starts_with("Retry alert"), "{got:#?}");
    assert!(got[0].1.contains("taken over in a terminal"), "{got:#?}");
    assert!(
        got.contains(&(A11yRole::Checkbox, "1 Retry".into())),
        "{got:#?}"
    );
    assert!(got.contains(&(A11yRole::Button, "Not now".into())));

    // Once the station has moved on (e.g. marked complete), Retry is disabled.
    snap.stations.get_mut(&a).unwrap().status = pelhaim_core::StationStatus::Checking;
    let mut view = open_popup(&id);
    key(&mut view, &snap, UiKey::Char('1'));
    assert!(key(&mut view, &snap, UiKey::Enter).is_empty());
}

#[test]
fn observed_inset_keeps_m1_actions() {
    let snap = sample_board();
    let mut view = inset_on(TrainId(7));
    for c in ['t', 's', 'r', 'o'] {
        assert!(key(&mut view, &snap, UiKey::Char(c)).is_empty(), "{c}");
    }
    assert!(shift(&mut view, &snap, 'T').is_empty());
    assert!(key(&mut view, &snap, UiKey::Down).is_empty());
    assert_eq!(view.inset_agent, None);
}

fn run_console(view: &mut ViewState, snap: &Snapshot, s: &str) -> Vec<UiAction> {
    view.console_focused = true;
    send(view, snap, UiInput::Text(s.into()));
    key(view, snap, UiKey::Enter)
}

#[test]
fn console_plan_and_train_send() {
    use pelhaim_core::Command;
    let e = m2::two_agents();
    let snap = e.snapshot();
    let mut view = ViewState::default();
    assert_eq!(
        run_console(&mut view, &snap, "/plan proj  Ship the parser fast"),
        [UiAction::Command(Command::PlanGoal {
            project: "proj".into(),
            goal: "Ship the parser fast".into(),
            at: snap.now,
        })]
    );
    let x = snap
        .trains
        .values()
        .find(|t| t.label == "First part")
        .unwrap();
    let n = pelhaim_core::format_train_number(x.number);
    assert_eq!(
        run_console(&mut view, &snap, &format!("@{n} also add docs")),
        [UiAction::Command(Command::SendToTrain {
            train: x.id,
            text: "also add docs".into(),
            at: snap.now,
        })]
    );
    let before = view.radio_log.len();
    assert!(run_console(&mut view, &snap, "hello there").is_empty());
    assert_eq!(
        view.radio_log[before..]
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>(),
        ["type /plan <project> <goal>, or @<train> <text>"]
    );
    let before = view.radio_log.len();
    run_console(&mut view, &snap, "/mode");
    let log: Vec<_> = view.radio_log[before..]
        .iter()
        .map(|c| (c.mark, c.text.as_str()))
        .collect();
    assert_eq!(
        log,
        [
            (Mark::Done, "observe"),
            (Mark::Done, "launch"),
            (Mark::Pending, "direct (M4)"),
        ]
    );

    // An observed train keeps M1's card.
    let snap = sample_board();
    let mut view = ViewState::default();
    assert!(run_console(&mut view, &snap, "@1148 hi").is_empty());
    assert_eq!(
        view.radio_log.last().unwrap().text,
        "observed sessions are answered in their own terminal"
    );
}

#[test]
fn bare_text_revises_open_plan_review() {
    let (e, alert) = m2::plan4_draft();
    let snap = e.snapshot();
    let mut view = ViewState::default();
    sync(&mut view, &snap);
    assert_eq!(view.popup.as_ref().map(|p| &p.alert), Some(&alert));
    assert_eq!(
        run_console(&mut view, &snap, "split step b in two"),
        [local(&alert, Choice::Text("split step b in two".into()))]
    );
    // Slash commands still run as commands.
    assert!(run_console(&mut view, &snap, "/mode").is_empty());
}

#[test]
fn a11y_dialog_names_for_new_kinds() {
    let names = |snap: &Snapshot, view: &ViewState| -> Vec<(A11yRole, String)> {
        let tree = a11y_tree(snap, view);
        let dialog = tree.iter().find(|n| n.role == A11yRole::Dialog).unwrap();
        std::iter::once((dialog.role, dialog.name.clone()))
            .chain(dialog.children.iter().map(|c| {
                let n = tree.iter().find(|n| &n.id == c).unwrap();
                (n.role, n.name.clone())
            }))
            .collect()
    };

    let (e, alert) = m2::plan4_draft();
    let mut snap = e.snapshot();
    let got = names(&snap, &open_popup(&alert));
    assert_eq!(
        got[0],
        (A11yRole::Dialog, "Plan alert, PROJ: Ship the parser".into())
    );
    assert!(
        got.contains(&(
            A11yRole::Checkbox,
            "☑ c Harden the input checks  ~1h  ETA 11:00  [security*], read-only".into()
        )),
        "{got:#?}"
    );
    assert!(got.contains(&(A11yRole::Checkbox, "1 Approve & depart".into())));
    assert!(got.contains(&(A11yRole::Button, "Edit".into())));
    assert!(got.contains(&(A11yRole::Checkbox, "2 Discard".into())));
    let a = snap.alerts.iter_mut().find(|a| a.id == alert).unwrap();
    if let AlertKind::PlanReview { errors, .. } = &mut a.kind {
        errors.push("the plan has no steps".into());
    }
    let got = names(&snap, &open_popup(&alert));
    assert_eq!(
        got[0].1,
        "Plan alert, PROJ: Ship the parser, 1 error: the plan has no steps"
    );
    assert!(got.contains(&(A11yRole::Checkbox, "1 Approve & depart, unavailable".into())));

    let (snap, id) = m2::awaiting_signoff();
    let got = names(&snap, &open_popup(&id));
    assert!(got[0].1.starts_with("Sign-off alert, Train "), "{got:#?}");
    assert!(
        got[0].1.ends_with(": sign off Harden the input checks"),
        "{got:#?}"
    );
    assert!(got.contains(&(A11yRole::Checkbox, "1 Sign off".into())));
    assert!(got.contains(&(A11yRole::Button, "Reject with note".into())));
    assert!(got.contains(&(A11yRole::Button, "Close to tray".into())));

    let (snap, id) = git_snap();
    let got = names(&snap, &open_popup(&id));
    assert_eq!(got[0].1, "Pull request alert, SAFEASCENT: 1 pull request");
    assert!(got.contains(&(A11yRole::Checkbox, "1 Approve".into())));
    assert!(got.contains(&(A11yRole::Checkbox, "2 Decline".into())));
    assert!(got.contains(&(A11yRole::Button, "Not now".into())));

    let mut snap = sample_board();
    let perm = alert_with(
        &mut snap,
        "perm:1",
        AlertKind::Permission {
            tool: "Bash".into(),
            input_summary: "cargo publish".into(),
            request_id: "r".into(),
        },
        Some(TrainId(7)),
    );
    let got = names(&snap, &open_popup(&perm));
    assert_eq!(
        got[0].1,
        "Permission alert, Train 1423, SAFEASCENT: Bash: cargo publish"
    );
    assert!(got.contains(&(A11yRole::Checkbox, "3 Always for this train".into())));

    let refs = alert_with(
        &mut snap,
        "refs",
        AlertKind::RefsMoved {
            moved: vec!["refs/heads/main".into()],
        },
        Some(TrainId(7)),
    );
    let got = names(&snap, &open_popup(&refs));
    assert_eq!(
        got,
        [
            (
                A11yRole::Dialog,
                "Violation alert, Train 1423, SAFEASCENT: refs moved: refs/heads/main".into()
            ),
            (A11yRole::Button, "Close to tray".into())
        ]
    );

    // The inset's agent rows and actions, only for a line with launched agents.
    let e = m2::two_agents();
    let snap = e.snapshot();
    let x = snap
        .trains
        .values()
        .find(|t| t.label == "First part")
        .unwrap();
    let tree = a11y_tree(&snap, &inset_on(x.id));
    let inset = tree.iter().find(|n| n.id == "inset").expect("inset node");
    let kids: Vec<(A11yRole, String)> = inset
        .children
        .iter()
        .map(|c| {
            let n = tree.iter().find(|n| &n.id == c).unwrap();
            (n.role, n.name.clone())
        })
        .collect();
    let n = pelhaim_core::format_train_number(x.number);
    assert!(
        kids.contains(&(
            A11yRole::Checkbox,
            format!("{n} claude First part ▸, selected")
        )),
        "{kids:#?}"
    );
    for b in ["Take over", "Stop", "Open worktree"] {
        assert!(
            kids.contains(&(A11yRole::Button, b.into())),
            "{b}: {kids:#?}"
        );
    }
    assert!(tree[0].children.contains(&"inset".to_string()));
    let observed = a11y_tree(&sample_board(), &inset_on(TrainId(7)));
    assert!(
        observed.iter().all(|n| n.id != "inset"),
        "observe-only tree is M1's"
    );
}

#[test]
fn page_keys_scroll_a_long_popup_and_stop_at_the_end() {
    let mut snap = sample_board();
    let mut a = snap.alerts[0].clone();
    a.id = id("git-page");
    a.state = AlertState::Open;
    a.kind = AlertKind::GitApproval {
        prs: vec![pelhaim_core::PrSpec {
            branch: "b".into(),
            base: "main".into(),
            title: "t".into(),
            body: (0..40).map(|i| format!("line {i}\n")).collect(),
            commits: vec![],
            diffstat: String::new(),
            head: String::new(),
            push_url: String::new(),
            open_pr: String::new(),
        }],
    };
    snap.alerts.push(a);
    let mut view = open_popup(&id("git-page"));
    key(&mut view, &snap, UiKey::PageDown);
    assert_eq!(view.popup.as_ref().unwrap().scroll, 10);
    for _ in 0..10 {
        key(&mut view, &snap, UiKey::PageDown);
    }
    let last = popup::paged_len(&snap, view.popup.as_ref().unwrap()) - 1;
    assert_eq!(view.popup.as_ref().unwrap().scroll, last);
    key(&mut view, &snap, UiKey::PageUp);
    assert_eq!(view.popup.as_ref().unwrap().scroll, last - 10);
}

/// M3c: the app hands each new reply-log row to the conversation store once, also after
/// old rows were dropped past `LOG_KEEP`.
#[test]
fn log_since_returns_each_new_row_once() {
    use pelhaim_board::input::LOG_KEEP;
    use pelhaim_board::{CardRow, log_push, log_since};
    let row = |i: usize| CardRow {
        mark: Mark::Plain,
        text: format!("row {i}"),
    };
    let mut view = ViewState::default();
    log_push(&mut view, (0..3).map(row));
    assert_eq!(log_since(&view, 0).len(), 3);
    let seen = view.radio_log_pushed;
    assert!(log_since(&view, seen).is_empty());
    log_push(&mut view, (3..LOG_KEEP + 10).map(row));
    let new = log_since(&view, seen);
    assert_eq!(new.len(), LOG_KEEP);
    assert_eq!(new.last().unwrap().text, format!("row {}", LOG_KEEP + 9));
    assert_eq!(view.radio_log_pushed, (LOG_KEEP + 10) as u64);
}
