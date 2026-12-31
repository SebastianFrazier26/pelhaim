use pelhaim_board::scene::{console, inset, lamp, popup, tray, wrap};
use pelhaim_board::{
    AlertButton, CardRow, Hit, InsetAction, InsetState, Layout, Mark, PaletteKind, PopupState,
    Prim, Scene, SceneInput, ViewState, board_layout, build_scene, palette, tag_rect,
};
use pelhaim_core::testkit::{sample_board, secs, ts};
use pelhaim_core::{
    Alert, AlertId, AlertKind, AlertState, AnsweredBy, LineKey, QOption, Question, Snapshot,
    TagResolution, TrainId,
};

const VP: (f32, f32) = (1600.0, 900.0);
const OV: (f32, f32) = (VP.0 / 1.5, VP.1 / 1.5);

const QUESTION: &str = "q:claude:S1:toolu_q";
const ASSIGN: &str = "assign:claude:U1a2b3c4d5";
const S1_TRAIN: TrainId = TrainId(7);

fn input<'a>(snap: &'a Snapshot, view: &'a ViewState) -> SceneInput<'a> {
    SceneInput {
        snap,
        view,
        viewport: VP,
        now_s: 0.0,
        palette: PaletteKind::Matte,
        reduced_motion: false,
        review: None,
    }
}

fn layout(snap: &Snapshot, _view: &ViewState) -> Layout {
    board_layout(snap, 1600.0)
}

fn with_popup(id: &str) -> ViewState {
    ViewState {
        popup: Some(PopupState::new(AlertId(id.into()))),
        ..ViewState::default()
    }
}

fn plan(snap: &Snapshot, view: &ViewState) -> popup::PopupPlan {
    popup::plan(&input(snap, view), &layout(snap, view)).expect("popup plan")
}

fn popup_scene(snap: &Snapshot, view: &ViewState) -> Scene {
    let mut s = Scene::default();
    popup::draw(&mut s, &input(snap, view), &layout(snap, view));
    s
}

fn alert_buttons(s: &Scene) -> Vec<AlertButton> {
    s.hits
        .iter()
        .filter_map(|(_, h)| match h {
            Hit::Alert { button, .. } => Some(button.clone()),
            _ => None,
        })
        .collect()
}

fn texts(plan: &popup::PopupPlan) -> Vec<String> {
    plan.rows.iter().map(popup::Row::text).collect()
}

fn alert(id: &str, kind: AlertKind, created: &str, state: AlertState) -> Alert {
    Alert {
        id: AlertId(id.into()),
        train: Some(S1_TRAIN),
        line: LineKey::Project("safeascent".into()),
        kind,
        created: ts(created),
        state,
        answerable: false,
        decision: None,
    }
}

fn question(text: &str) -> AlertKind {
    AlertKind::Question {
        questions: vec![Question {
            header: "H".into(),
            question: text.into(),
            multi_select: false,
            options: vec![
                QOption {
                    label: "Yes".into(),
                    description: "go".into(),
                },
                QOption {
                    label: "No".into(),
                    description: String::new(),
                },
            ],
        }],
    }
}

/// The popup's tag rect in overlay units, for placement checks.
fn tag_overlay(snap: &Snapshot, view: &ViewState) -> pelhaim_board::R {
    let r = view
        .view()
        .rect(tag_rect(&layout(snap, view), &snap.trains[&S1_TRAIN]));
    pelhaim_board::R {
        x: r.x / 1.5,
        y: r.y / 1.5,
        w: r.w / 1.5,
        h: r.h / 1.5,
    }
}

#[test]
fn observed_question_popup_snapshot() {
    let snap = sample_board();
    let view = with_popup(QUESTION);
    let p = plan(&snap, &view);
    assert_eq!(p.tab, "Question");
    assert_eq!(
        texts(&p),
        [
            "1423 · SAFEASCENT / rehearse",
            "STATUS: WAITING ON YOU",
            "Proceed to C1?",
            "[1] ☐ Proceed to C1 rehearsal — Proceed to C1 r…",
            "[2] ☐ Hold at B — Hold at B description",
            "Answer in terminal  [Copy session id]",
        ]
    );
    insta::assert_ron_snapshot!(popup_scene(&snap, &view).list);
}

#[test]
fn observed_question_has_no_option_hits() {
    let snap = sample_board();
    let view = with_popup(QUESTION);
    let s = popup_scene(&snap, &view);
    assert_eq!(
        alert_buttons(&s),
        [AlertButton::Close, AlertButton::CopySessionId]
    );
    let p = plan(&snap, &view);
    let dim = palette(PaletteKind::Matte).done;
    for r in p.rows.iter().filter(|r| r.text().starts_with('[')) {
        assert!(r.hit.is_none());
        assert_eq!(r.spans[0].color, dim, "{}", r.text());
    }
}

#[test]
fn assign_popup_has_option_hits_and_prefill_highlight() {
    let mut snap = sample_board();
    let a = snap.alerts.iter_mut().find(|a| a.id.0 == ASSIGN).unwrap();
    if let AlertKind::AssignProject { prefill, .. } = &mut a.kind {
        *prefill = Some(2);
    }
    let view = with_popup(ASSIGN);
    let p = plan(&snap, &view);
    assert_eq!(p.tab, "Assign");
    let opts: Vec<_> = p.rows.iter().filter(|r| r.hit.is_some()).collect();
    assert_eq!(opts.len(), 6);
    assert_eq!(opts[2].text(), "[3] ☐ CABN");
    let lit: Vec<_> = p
        .rows
        .iter()
        .filter(|r| r.highlight)
        .map(|r| r.text())
        .collect();
    assert_eq!(lit, ["[3] ☐ CABN"]);

    let s = popup_scene(&snap, &view);
    let mut b = alert_buttons(&s);
    b.sort_by_key(|b| format!("{b:?}"));
    assert_eq!(
        b,
        [
            AlertButton::Close,
            AlertButton::Option(0),
            AlertButton::Option(1),
            AlertButton::Option(2),
            AlertButton::Option(3),
            AlertButton::Option(4),
            AlertButton::Option(5),
        ]
    );

    let mut view = view;
    view.popup.as_mut().unwrap().highlighted = Some(0);
    let p = plan(&snap, &view);
    let lit: Vec<_> = p
        .rows
        .iter()
        .filter(|r| r.highlight)
        .map(|r| r.text())
        .collect();
    assert_eq!(lit, ["[1] ☐ SAFEASCENT"]);
}

#[test]
fn project_picker_lists_configured_projects() {
    let snap = sample_board();
    let mut view = with_popup(QUESTION);
    view.popup.as_mut().unwrap().picking_project = true;
    let s = popup_scene(&snap, &view);
    let picks: Vec<_> = alert_buttons(&s)
        .into_iter()
        .filter(|b| matches!(b, AlertButton::ProjectPick(_)))
        .collect();
    assert_eq!(picks.len(), 5);
    assert_eq!(popup::pick_projects(&snap)[1].0, "ethica");
    assert!(texts(&plan(&snap, &view)).contains(&"[2] ☐ ETHICA".to_string()));
}

#[test]
fn popup_sits_below_the_tag_when_it_fits() {
    let snap = sample_board();
    let view = with_popup(QUESTION);
    let p = plan(&snap, &view);
    let tag = tag_overlay(&snap, &view);
    assert!(p.rect.y >= tag.y + tag.h, "{:?} vs {tag:?}", p.rect);
}

#[test]
fn popup_flips_above_when_no_room_below() {
    let snap = sample_board();
    let mut view = with_popup(QUESTION);
    let ty = tag_rect(&layout(&snap, &view), &snap.trains[&S1_TRAIN]).y;
    view.oy = 820.0 - ty;
    let p = plan(&snap, &view);
    let tag = tag_overlay(&snap, &view);
    assert!(p.rect.y + p.rect.h <= tag.y, "{:?} vs {tag:?}", p.rect);
    assert!(p.rect.y >= 10.0);
}

#[test]
fn popup_clamped_on_screen_for_offscreen_tag() {
    let snap = sample_board();
    for (ox, oy) in [(-10_000.0, 5_000.0), (10_000.0, -5_000.0)] {
        let mut view = with_popup(QUESTION);
        view.ox = ox;
        view.oy = oy;
        let p = plan(&snap, &view);
        let r = p.rect;
        assert!(r.x >= 10.0 && r.x + r.w <= OV.0 - 10.0, "{r:?}");
        assert!(r.y >= 10.0 && r.y + r.h <= OV.1 - 10.0, "{r:?}");
        let t = p.tag.expect("connector end");
        assert!((0.0..=OV.0).contains(&t.x) && (0.0..=OV.1).contains(&t.y));
        let s = popup_scene(&snap, &view);
        let seg = s
            .list
            .prims
            .iter()
            .find_map(|p| match p {
                Prim::Seg { a, b, .. } => Some((*a, *b)),
                _ => None,
            })
            .expect("connector");
        for pt in [seg.0, seg.1] {
            assert!((0.0..=VP.0).contains(&pt.x) && (0.0..=VP.1).contains(&pt.y));
        }
    }
}

#[test]
fn long_question_wraps_and_is_capped() {
    let mut snap = sample_board();
    let long = format!(
        "{} {} 長い質問がここに続きます長い質問がここに続きます長い質問がここに続きます長い質問がここに続きます",
        "word ".repeat(400),
        "x".repeat(120)
    );
    snap.alerts.push(alert(
        "q:long",
        question(&long),
        "2026-11-23T14:29:00Z",
        AlertState::Open,
    ));
    let view = with_popup("q:long");
    let p = plan(&snap, &view);
    let wc = popup::body_chars();
    for r in &p.rows {
        assert!(r.text().chars().count() <= wc, "{:?}", r.text());
    }
    assert!(p.rect.h <= OV.1 * 0.6, "{}", p.rect.h);
    let t = texts(&p);
    let text_rows: Vec<_> = p
        .rows
        .iter()
        .filter(|r| r.flow == popup::Flow::Text)
        .collect();
    assert!(text_rows.len() > 1);
    assert!(text_rows.last().unwrap().text().ends_with(popup::MORE));
    assert!(t.iter().any(|l| l.starts_with("[1] ☐ Yes — go")));
    assert!(t.iter().any(|l| l.starts_with("[2] ☐ No")));
}

#[test]
fn wrap_breaks_words_longer_than_the_line() {
    assert_eq!(wrap("ab cd ef", 5), ["ab cd", "ef"]);
    assert_eq!(wrap("abcdefghij k", 4), ["abcd", "efgh", "ij k"]);
    assert_eq!(wrap("長い質問です", 4), ["長い質問", "です"]);
    assert_eq!(wrap("one\n\ntwo\x1b[1m!", 20), ["one", "two !"]);
}

#[test]
fn tray_lists_newest_first_with_age() {
    let mut snap = sample_board();
    snap.alerts.clear();
    let answered = |at: &str| AlertState::Answered {
        answer: "Yes".into(),
        by: AnsweredBy::Terminal,
        at: ts(at),
    };
    snap.alerts = vec![
        alert(
            "shown",
            question("q"),
            "2026-11-23T14:29:59Z",
            AlertState::Open,
        ),
        alert(
            "old",
            question("q"),
            "2026-11-23T12:00:00Z",
            AlertState::Tray,
        ),
        alert(
            "recent",
            question("q"),
            "2026-11-23T14:29:15Z",
            AlertState::Open,
        ),
        alert(
            "ans",
            question("q"),
            "2026-11-23T13:00:00Z",
            answered("2026-11-23T14:20:00Z"),
        ),
        alert(
            "stale",
            question("q"),
            "2026-11-23T12:00:00Z",
            answered("2026-11-23T13:20:00Z"),
        ),
        alert(
            "gone",
            AlertKind::Stalled,
            "2026-11-23T14:00:00Z",
            AlertState::Expired,
        ),
        alert(
            "fail",
            AlertKind::Failure { reason: "x".into() },
            "2026-11-23T14:25:00Z",
            AlertState::Tray,
        ),
    ];
    let view = with_popup("shown");
    let rows = tray::rows(&snap, &view);
    let t: Vec<_> = rows.iter().map(tray::TrayRow::text).collect();
    assert_eq!(t, ["? 1423 45s", "! 1423 5m", "✓ 1423 10m", "? 1423 2h"]);
    assert_eq!(tray::queued_count(&snap, &view), 3);

    let mut s = Scene::default();
    tray::draw(&mut s, &input(&snap, &view));
    let ids: Vec<_> = s
        .hits
        .iter()
        .filter_map(|(_, h)| match h {
            Hit::TrayItem(id) => Some(id.0.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["recent", "fail", "ans", "old"]);

    for i in 0..10 {
        snap.alerts.push(alert(
            &format!("extra{i}"),
            question("q"),
            "2026-11-23T14:00:00Z",
            AlertState::Tray,
        ));
    }
    let mut s = Scene::default();
    tray::draw(&mut s, &input(&snap, &view));
    assert_eq!(
        s.hits
            .iter()
            .filter(|(_, h)| matches!(h, Hit::TrayItem(_)))
            .count(),
        tray::MAX_ROWS
    );
    assert_eq!(tray::rows(&snap, &view).len(), 14);
}

#[test]
fn tray_age_units() {
    assert_eq!(tray::age(-3), "0s");
    assert_eq!(tray::age(59), "59s");
    assert_eq!(tray::age(60), "1m");
    assert_eq!(tray::age(3599), "59m");
    assert_eq!(tray::age(7300), "2h");
}

fn console_scene(snap: &Snapshot, view: &ViewState) -> Scene {
    let mut s = Scene::default();
    let inp = input(snap, view);
    console::draw(&mut s, &inp);
    lamp::draw_tooltip(&mut s, &inp);
    s
}

#[test]
fn console_and_lamp_snapshot() {
    let mut snap = sample_board();
    let now = snap.now;
    let ka = &mut snap.keep_awake;
    assert_eq!(lamp::label(ka, now), "AWAKE 3");
    assert_eq!(lamp::tooltip(ka), ["held by 3 working trains"]);
    ka.held = false;
    ka.count = 0;
    ka.on_battery = Some(true);
    assert_eq!(
        lamp::tooltip(ka),
        ["not held", "on battery: lid-close will sleep"]
    );
    ka.paused_until = Some(now + secs(600));
    assert_eq!(lamp::label(ka, now), "AWAKE paused");
    ka.paused_until = Some(now - secs(1));
    assert_eq!(lamp::label(ka, now), "AWAKE 0");
    ka.mechanism = None;
    assert_eq!(lamp::label(ka, now), "AWAKE n/a");

    let p = palette(PaletteKind::Matte);
    let lamp_color = |s: &Scene| {
        s.list
            .prims
            .iter()
            .find_map(|pr| match pr {
                Prim::Rect { r, color, .. } if r.w == 9.0 && r.h == 9.0 => Some(*color),
                _ => None,
            })
            .expect("lamp square")
    };
    let view = ViewState {
        hover: Some(Hit::Lamp),
        ..ViewState::default()
    };
    let unheld = console_scene(&snap, &view);
    assert_eq!(lamp_color(&unheld), p.glyph.alpha(0.35));
    let held = console_scene(&sample_board(), &view);
    assert_eq!(lamp_color(&held), p.glyph);
    for s in [&held, &unheld] {
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::Lamp));
        assert!(s.hits.iter().any(|(_, h)| *h == Hit::Console));
    }
    let no_hover = console_scene(&snap, &ViewState::default());
    assert!(no_hover.list.prims.len() < unheld.list.prims.len());

    let mut snap = sample_board();
    snap.keep_awake.on_battery = Some(true);
    snap.decisions_unexported = 3;
    let mut view = view;
    view.console.insert("/goto eth");
    view.console.preedit = Some("ica".into());
    view.console_focused = true;
    let items: Vec<_> = console::status_items(&snap, &view)
        .into_iter()
        .map(|(s, _)| s)
        .collect();
    assert_eq!(
        items,
        ["ALERTS 3", "UNEXPORTED 3", "[obs]", "[launch]", "[direct]"]
    );
    insta::assert_ron_snapshot!(console_scene(&snap, &view).list);
}

#[test]
fn console_grows_to_six_rows_and_shows_selection_status() {
    let snap = sample_board();
    let mut view = ViewState {
        selected: Some(S1_TRAIN),
        ..ViewState::default()
    };
    let g1 = console::geom(&input(&snap, &view));
    assert_eq!(g1.rows, 1);
    assert_eq!(
        console::selection_status(&snap, &view).unwrap(),
        "1423 · SAFEASCENT · waiting on you: Proceed to C1? · 2 agents · rehearse"
    );
    view.console.insert(&"x".repeat(5000));
    let g6 = console::geom(&input(&snap, &view));
    assert_eq!(g6.rows, 6);
    assert!(g6.strip.h > g1.strip.h && g6.strip.y + g6.strip.h == g1.strip.y + g1.strip.h);
}

#[test]
fn radio_log_cards_draw_above_the_strip() {
    let snap = sample_board();
    let mut view = ViewState {
        radio_log: vec![
            CardRow {
                mark: Mark::Done,
                text: "observe".into(),
            },
            CardRow {
                mark: Mark::Needs,
                text: "observed sessions are answered in their own terminal".into(),
            },
        ],
        ..ViewState::default()
    };
    let closed = console_scene(&snap, &view).list.prims.len();
    view.radio_log_open = true;
    let s = console_scene(&snap, &view);
    assert!(s.list.prims.len() > closed);
    let strip_top = console::geom(&input(&snap, &view)).strip.y * 1.5;
    let needs = palette(PaletteKind::Matte).wait;
    assert!(s.list.prims.iter().any(|p| matches!(
        p,
        Prim::Rect { r, color, .. } if *color == needs && r.y < strip_top
    )));
}

fn inset_view() -> ViewState {
    ViewState {
        inset: Some(InsetState {
            train: S1_TRAIN,
            opened_s: 0.0,
        }),
        ..ViewState::default()
    }
}

#[test]
fn inset_snapshot_contains_clip_and_state_word() {
    let mut snap = sample_board();
    let t = snap.trains.get_mut(&S1_TRAIN).unwrap();
    t.cwd = Some("/Users/me/Developer/safeascent".into());
    t.tail = (0..12).map(|i| format!("tail line {i}")).collect();
    let view = inset_view();
    let inp = SceneInput {
        now_s: 1.0,
        ..input(&snap, &view)
    };
    let l = layout(&snap, &view);
    let mut s = Scene::default();
    inset::draw(&mut s, &inp, &l);

    let clip = s
        .list
        .prims
        .iter()
        .position(|p| matches!(p, Prim::Clip(_)))
        .expect("Clip");
    let unclip = s
        .list
        .prims
        .iter()
        .position(|p| matches!(p, Prim::Unclip))
        .expect("Unclip");
    assert!(clip + 100 < unclip, "the board is drawn inside the clip");

    let lines: Vec<String> =
        inset::info_lines(&snap, &snap.trains[&S1_TRAIN], &palette(PaletteKind::Matte))
            .into_iter()
            .map(|(s, _)| s)
            .collect();
    assert!(lines.contains(&"waiting on you: Proceed to C1?".to_string()));
    assert!(lines.contains(&"tail line 4".to_string()));
    assert!(!lines.contains(&"tail line 3".to_string()));
    assert!(lines.contains(&"☑ plan".to_string()));
    assert!(lines.contains(&"▸ rehearse ARR 15:23".to_string()));

    let Prim::Clip(cr) = s.list.prims[clip] else {
        unreachable!()
    };
    for (r, _) in s.hits.iter().filter(|(_, h)| matches!(h, Hit::Train(_))) {
        assert!(
            r.x >= cr.x && r.x + r.w <= cr.x + cr.w + 0.01,
            "{r:?} outside {cr:?}"
        );
    }
    let actions: Vec<_> = s
        .hits
        .iter()
        .filter_map(|(_, h)| match h {
            Hit::InsetAction(a) => Some(*a),
            _ => None,
        })
        .collect();
    assert_eq!(
        actions,
        [
            InsetAction::Close,
            InsetAction::TrainView,
            InsetAction::OpenCwd,
            InsetAction::CopySessionId
        ]
    );
    let hits: Vec<_> = s
        .hits
        .iter()
        .filter(|(_, h)| !matches!(h, Hit::Train(_)))
        .map(|(r, h)| (*r, format!("{h:?}")))
        .collect();
    insta::assert_ron_snapshot!((cr, lines, hits));
}

#[test]
fn inset_shows_mistagged_slug() {
    let mut snap = sample_board();
    snap.trains.get_mut(&S1_TRAIN).unwrap().tag = TagResolution::MisTagged("safeacsent".into());
    let lines = inset::info_lines(&snap, &snap.trains[&S1_TRAIN], &palette(PaletteKind::Matte));
    let p = palette(PaletteKind::Matte);
    assert!(lines.contains(&("tag: safeacsent (unknown project)".to_string(), p.fail)));
}

#[test]
fn inset_zoom_tweens_unless_reduced_motion() {
    assert_eq!(inset::inset_k(2.0, 10.0, 10.0, false), 2.0);
    assert!((inset::inset_k(2.0, 10.0, 10.075, false) - 3.4).abs() < 1e-4);
    assert!((inset::inset_k(2.0, 10.0, 11.0, false) - 4.8).abs() < 1e-4);
    assert!((inset::inset_k(2.0, 10.0, 10.0, true) - 4.8).abs() < 1e-4);
}

#[test]
fn result_alert_shows_cards_without_log_decision() {
    let mut snap = sample_board();
    snap.alerts.push(Alert {
        answerable: false,
        ..alert(
            "r:1",
            AlertKind::Result {
                summary: "- [x] judge run\n- [ ] corpus\nFailed: lint".into(),
            },
            "2026-11-23T14:29:00Z",
            AlertState::Answered {
                answer: "done".into(),
                by: AnsweredBy::Terminal,
                at: ts("2026-11-23T14:29:30Z"),
            },
        )
    });
    let view = with_popup("r:1");
    let p = plan(&snap, &view);
    let t = texts(&p);
    assert!(t.contains(&"☑ judge run".to_string()));
    assert!(t.contains(&"☐ corpus".to_string()));
    assert!(t.contains(&"✕ Failed: lint".to_string()));
    let pal = palette(PaletteKind::Matte);
    let failed = p
        .rows
        .iter()
        .find(|r| r.text() == "✕ Failed: lint")
        .unwrap();
    assert_eq!(failed.spans[0].color, pal.fail);
    assert!(!alert_buttons(&popup_scene(&snap, &view)).contains(&AlertButton::LogDecision));
}

#[test]
fn answered_question_offers_log_decision_and_stalled_reads_unknown() {
    let mut snap = sample_board();
    let q = snap.alerts.iter_mut().find(|a| a.id.0 == QUESTION).unwrap();
    q.state = AlertState::Answered {
        answer: "Hold at B".into(),
        by: AnsweredBy::Terminal,
        at: ts("2026-11-23T14:29:00Z"),
    };
    let view = with_popup(QUESTION);
    let t = texts(&plan(&snap, &view));
    assert_eq!(t[1], "STATUS: ANSWERED");
    assert!(alert_buttons(&popup_scene(&snap, &view)).contains(&AlertButton::LogDecision));

    let view = with_popup("stalled:claude:E1:0");
    let t = texts(&plan(&snap, &view));
    assert_eq!(
        &t[1..4],
        [
            "STATUS: UNKNOWN",
            "COMMUNICATION: NONE",
            "Trying to contact train 1350…"
        ]
    );
}

#[test]
fn overlays_come_after_the_board_and_popup_hits_are_on_top() {
    let snap = sample_board();
    let view = with_popup(QUESTION);
    let s = build_scene(&input(&snap, &view));
    let first_train = s
        .hits
        .iter()
        .position(|(_, h)| matches!(h, Hit::Train(_)))
        .unwrap();
    let last = s
        .hits
        .iter()
        .rposition(|(_, h)| matches!(h, Hit::Alert { .. }))
        .unwrap();
    let console = s.hits.iter().position(|(_, h)| *h == Hit::Console).unwrap();
    assert!(first_train < console && console < last);
}

#[test]
fn multi_select_question_renders_single_click_rows() {
    let mut snap = sample_board();
    let mut kind = question("Pick some");
    if let AlertKind::Question { questions } = &mut kind {
        questions[0].multi_select = true;
    }
    snap.alerts.push(Alert {
        answerable: true,
        ..alert("q:multi", kind, "2026-11-23T14:29:00Z", AlertState::Open)
    });
    let view = with_popup("q:multi");
    let p = plan(&snap, &view);
    let opts: Vec<_> = p.rows.iter().filter(|r| r.hit.is_some()).collect();
    assert_eq!(opts.len(), 2);
    assert!(opts.iter().all(|r| r.text().contains('☐')));
    let mut b = alert_buttons(&popup_scene(&snap, &view));
    b.sort_by_key(|b| format!("{b:?}"));
    assert_eq!(
        b,
        [
            AlertButton::Close,
            AlertButton::Option(0),
            AlertButton::Option(1)
        ]
    );
}

// ---- M2 popups (Task 16) ----

mod m2 {
    use std::path::PathBuf;

    use pelhaim_core::testkit::{self, launch_cfg, plan4};
    use pelhaim_core::{
        AlertId, Answer, Choice, Command, Effect, Engine, Input, Job, OrchEvent, Origin, PlanStep,
        RefSnapshot, RestoredState, Snapshot, StationId, Ts,
    };

    pub fn t(hms: &str) -> Ts {
        pelhaim_core::testkit::ts(&format!("2026-12-17T{hms}Z"))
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

fn plan_alert_kind_errors(snap: &mut Snapshot, id: &AlertId, errs: &[&str]) {
    let a = snap.alerts.iter_mut().find(|a| &a.id == id).unwrap();
    if let AlertKind::PlanReview { errors, .. } = &mut a.kind {
        *errors = errs.iter().map(|s| s.to_string()).collect();
    }
}

fn row_with<'a>(p: &'a popup::PopupPlan, prefix: &str) -> &'a popup::Row {
    p.rows
        .iter()
        .find(|r| r.text().starts_with(prefix))
        .unwrap_or_else(|| panic!("no row starting {prefix:?} in {:#?}", texts(p)))
}

#[test]
fn plan_review_popup_rows_and_disabled_approve() {
    let (e, alert) = m2::plan4_draft();
    let mut snap = e.snapshot();
    let view = with_popup(&alert.0);
    let p = plan(&snap, &view);
    assert_eq!(p.tab, "Plan");
    let t = texts(&p);
    assert_eq!(t[0], "PROJ / Ship the parser");
    assert_eq!(t[1], "STATUS: WAITING ON YOU");
    for id in ["a", "b", "c", "d"] {
        assert!(
            t.iter().any(|r| r.starts_with(&format!("☑ {id} "))),
            "{id} row in {t:#?}"
        );
    }
    let approve = row_with(&p, "[1] Approve & depart");
    assert_eq!(approve.hit, Some(AlertButton::Option(0)));
    assert_eq!(row_with(&p, "[E] Edit").hit, Some(AlertButton::Edit));
    assert_eq!(
        row_with(&p, "[2] Discard").hit,
        Some(AlertButton::Option(1))
    );
    let b = alert_buttons(&popup_scene(&snap, &view));
    assert!(b.contains(&AlertButton::Option(0)));
    insta::assert_ron_snapshot!(popup_scene(&snap, &view).list);

    // With errors: listed in `fail`, and Approve is drawn disabled with no hit.
    plan_alert_kind_errors(
        &mut snap,
        &alert,
        &["step \"b\": depends on unknown step \"z\""],
    );
    let p = plan(&snap, &view);
    let pal = palette(PaletteKind::Matte);
    let err = row_with(&p, "step \"b\": depends on unknown step");
    assert_eq!(err.spans[0].color, pal.fail);
    let approve = row_with(&p, "[1] Approve & depart");
    assert_eq!(approve.hit, None);
    assert_eq!(approve.spans[0].color, pal.done);
    assert_eq!(
        row_with(&p, "[2] Discard").hit,
        Some(AlertButton::Option(1))
    );
    let b = alert_buttons(&popup_scene(&snap, &view));
    assert!(!b.contains(&AlertButton::Option(0)), "{b:?}");
    assert!(b.contains(&AlertButton::Option(1)));
    assert!(b.contains(&AlertButton::Edit));

    // Order: steps, footer, errors, then buttons.
    let pos = |pre: &str| t_pos(&p, pre);
    assert!(pos("☑ d ") < pos("plan ETA"));
    assert!(pos("plan ETA") < pos("step \"b\""));
    assert!(pos("step \"b\"") < pos("[1] Approve"));
    assert!(pos("[1] Approve") < pos("[E] Edit"));
    assert!(pos("[E] Edit") < pos("[2] Discard"));
}

fn t_pos(p: &popup::PopupPlan, prefix: &str) -> usize {
    p.rows
        .iter()
        .position(|r| r.text().starts_with(prefix))
        .unwrap_or_else(|| panic!("no row {prefix:?}"))
}

#[test]
fn plan_review_shows_estimates_eta_footer_and_derived_marks() {
    let (e, alert) = m2::plan4_draft();
    let snap = e.snapshot();
    let view = with_popup(&alert.0);
    let t = texts(&plan(&snap, &view));
    // Drafted at 09:00 UTC with factor 1: a 10:00, b 12:00, c 11:00, d 12:30.
    assert!(
        t.contains(&"☑ a Lay the groundwork  ~1h  ETA 10:00".to_string()),
        "{t:#?}"
    );
    assert!(
        t.contains(&"☑ b Build the parser  ~2h  ETA 12:00".to_string()),
        "{t:#?}"
    );
    assert!(
        t.contains(&"☑ c Harden the input checks  ~1h  ETA 11:00  [security*]".to_string()),
        "{t:#?}"
    );
    assert!(
        t.contains(
            &"☑ d Wire the pieces together  ~30m  ETA 12:30  [manual: Try it by hand]".to_string()
        ),
        "{t:#?}"
    );
    assert!(t.contains(&"* added by pelhaim from the step's fields or keywords".to_string()));
    assert!(
        t.contains(&"plan ETA 12:30 (×1.0 learned)".to_string()),
        "{t:#?}"
    );

    // A skipped step reads `☐ … skip`, with no clock; no derived flag means no legend.
    let mut snap = snap;
    let pv = snap.plans.values_mut().next().unwrap();
    pv.plan.steps[1].skip = true;
    pv.etas.remove("b");
    pv.derived.clear();
    let t = texts(&plan(&snap, &view));
    assert!(
        t.contains(&"☐ b Build the parser  skip".to_string()),
        "{t:#?}"
    );
    assert!(!t.iter().any(|r| r.starts_with("* added by pelhaim")));
}

#[test]
fn signoff_popup_checklist() {
    let (mut snap, id) = m2::awaiting_signoff();
    let a = snap.alerts.iter_mut().find(|a| a.id == id).unwrap();
    assert_eq!(a.kind.tab(), "Sign-off");
    if let AlertKind::Signoff {
        checks,
        diffstat,
        manual,
        summary,
        ..
    } = &mut a.kind
    {
        *summary = "Hardened the input checks.".into();
        checks.push(pelhaim_core::CheckResult {
            argv: vec!["cargo".into(), "clippy".into()],
            passed: false,
            exit: Some(1),
            timed_out: false,
            output_tail: "warning".into(),
        });
        *diffstat = " src/input.rs | 12 ++++++------\n 1 file changed".into();
        *manual = vec!["Try it by hand".into()];
    }
    let view = with_popup(&id.0);
    let p = plan(&snap, &view);
    let pal = palette(PaletteKind::Matte);
    let t = texts(&p);
    assert!(
        t.contains(&"Hardened the input checks.".to_string()),
        "{t:#?}"
    );
    let ok = row_with(&p, "☑ cargo test");
    assert_eq!(ok.spans[0].color, pal.work);
    let bad = row_with(&p, "✕ cargo clippy");
    assert_eq!(bad.spans[0].color, pal.fail);
    assert!(
        t.contains(&"src/input.rs | 12 ++++++------".to_string()),
        "{t:#?}"
    );
    assert!(t.contains(&"1 file changed".to_string()));
    assert!(t.contains(&"☐ Try it by hand".to_string()));
    assert_eq!(
        row_with(&p, "[1] Sign off").hit,
        Some(AlertButton::Option(0))
    );
    assert_eq!(
        row_with(&p, "[R] Reject with note").hit,
        Some(AlertButton::Field)
    );
    assert!(pos_of(&t, "☑ cargo test") < pos_of(&t, "src/input.rs"));
    assert!(pos_of(&t, "src/input.rs") < pos_of(&t, "☐ Try it by hand"));
    assert!(pos_of(&t, "☐ Try it by hand") < pos_of(&t, "[1] Sign off"));
    insta::assert_ron_snapshot!(popup_scene(&snap, &view).list);
}

fn pos_of(t: &[String], prefix: &str) -> usize {
    t.iter().position(|r| r.starts_with(prefix)).unwrap()
}

fn launched_alert(id: &str, kind: AlertKind) -> Alert {
    Alert {
        answerable: true,
        ..alert(id, kind, "2026-11-23T14:29:00Z", AlertState::Open)
    }
}

#[test]
fn stopped_without_send_has_no_text_field() {
    let mut snap = sample_board();
    snap.alerts.push(launched_alert(
        "stopped:a",
        AlertKind::Stopped {
            summary: "Paused after the parser.".into(),
            can_send: false,
        },
    ));
    snap.alerts.push(launched_alert(
        "stopped:b",
        AlertKind::Stopped {
            summary: "Paused after the parser.".into(),
            can_send: true,
        },
    ));
    let view = with_popup("stopped:a");
    let p = plan(&snap, &view);
    let t = texts(&p);
    assert!(t.contains(&"Paused after the parser.".to_string()));
    assert_eq!(
        row_with(&p, "[1] Mark complete").hit,
        Some(AlertButton::Option(0))
    );
    assert!(!t.iter().any(|r| r.starts_with("[N] Nudge")), "{t:#?}");
    assert!(!alert_buttons(&popup_scene(&snap, &view)).contains(&AlertButton::Field));

    let view = with_popup("stopped:b");
    let p = plan(&snap, &view);
    assert_eq!(row_with(&p, "[N] Nudge…").hit, Some(AlertButton::Field));
}

#[test]
fn smaller_popups_show_their_fields_and_buttons() {
    let mut snap = sample_board();
    // The conflict's station must be Failed for `[1] Retry merge` to be offered.
    let failed = *snap.stations.keys().next().unwrap();
    snap.stations.get_mut(&failed).unwrap().status = pelhaim_core::StationStatus::Failed;
    snap.alerts.push(launched_alert(
        "perm",
        AlertKind::Permission {
            tool: "Bash".into(),
            input_summary: "rm -rf target".into(),
            request_id: "r1".into(),
        },
    ));
    snap.alerts.push(launched_alert(
        "conflict",
        AlertKind::MergeConflict {
            station: failed,
            branch: "pelhaim/proj/d-1003".into(),
            other: "pelhaim/proj/c-1002".into(),
            files: vec!["src/lib.rs".into(), "src/main.rs".into()],
        },
    ));
    snap.alerts.push(launched_alert(
        "parked",
        AlertKind::ParkedDefault {
            question: "Reject or clamp?".into(),
            default: "Reject".into(),
            decision: pelhaim_core::DecisionId(4),
        },
    ));
    snap.alerts.push(Alert {
        answerable: false,
        ..launched_alert(
            "refs",
            AlertKind::RefsMoved {
                moved: vec!["refs/heads/main".into()],
            },
        )
    });
    snap.alerts.push(Alert {
        answerable: false,
        train: None,
        ..launched_alert(
            "git",
            AlertKind::GitApproval {
                prs: vec![pelhaim_core::PrSpec {
                    branch: "pelhaim/proj/a-1001".into(),
                    base: "main".into(),
                    title: "proj: Lay the groundwork".into(),
                    body: "body".into(),
                    commits: vec!["abc123 Lay the groundwork".into()],
                    diffstat: " 2 files changed".into(),
                    head: String::new(),
                    push_url: String::new(),
                    open_pr: String::new(),
                }],
            },
        )
    });

    let p = plan(&snap, &with_popup("perm"));
    let t = texts(&p);
    assert!(t.contains(&"Bash: rm -rf target".to_string()), "{t:#?}");
    assert_eq!(row_with(&p, "[1] Yes").hit, Some(AlertButton::Option(0)));
    assert_eq!(row_with(&p, "[2] No").hit, Some(AlertButton::Option(1)));
    assert_eq!(
        row_with(&p, "[3] Always for this train").hit,
        Some(AlertButton::Option(2))
    );

    let p = plan(&snap, &with_popup("conflict"));
    let t = texts(&p);
    assert!(t.contains(&"src/lib.rs".to_string()) && t.contains(&"src/main.rs".to_string()));
    assert_eq!(
        row_with(&p, "[1] Retry merge").hit,
        Some(AlertButton::Option(0))
    );
    assert_eq!(
        row_with(&p, "[2] Open worktree in terminal").hit,
        Some(AlertButton::Option(1))
    );

    let p = plan(&snap, &with_popup("parked"));
    let t = texts(&p);
    assert!(t.contains(&"Reject or clamp?".to_string()));
    assert!(t.contains(&"Default: Reject".to_string()), "{t:#?}");
    assert_eq!(
        row_with(&p, "[1] Confirm").hit,
        Some(AlertButton::Option(0))
    );
    assert_eq!(row_with(&p, "[O] Override…").hit, Some(AlertButton::Field));

    let view = with_popup("refs");
    let p = plan(&snap, &view);
    assert!(texts(&p).contains(&"refs/heads/main".to_string()));
    assert_eq!(
        alert_buttons(&popup_scene(&snap, &view)),
        [AlertButton::Close],
        "dismiss only"
    );

    // Not answerable (e.g. pushing already): the GitApproval shows its PR, no Approve.
    let view = with_popup("git");
    let p = plan(&snap, &view);
    let t = texts(&p);
    assert!(
        t.contains(&"pelhaim/proj/a-1001 -> main".to_string()),
        "{t:#?}"
    );
    assert!(t.contains(&"abc123 Lay the groundwork".to_string()));
    assert!(t.contains(&"2 files changed".to_string()));
    assert_eq!(row_with(&p, "[1] Approve").hit, None);
    assert_eq!(row_with(&p, "[2] Decline").hit, None);
}

#[test]
fn failure_for_a_failed_station_offers_retry_station() {
    let (mut e, review) = m2::plan4_draft();
    m2::approve(&mut e, review);
    let a = m2::station(&e.snapshot(), "a");
    e.apply(pelhaim_core::Input::Orch(
        pelhaim_core::OrchEvent::WorktreeFailed {
            station: a,
            reason: "branch exists".into(),
        },
    ));
    let snap = e.snapshot();
    let f = snap
        .alerts
        .iter()
        .find(|x| matches!(x.kind, AlertKind::Failure { .. }) && x.is_open())
        .unwrap()
        .id
        .clone();
    assert_eq!(f.0, format!("station-failed:{}", a.0));
    let p = plan(&snap, &with_popup(&f.0));
    assert_eq!(
        row_with(&p, "[R] Retry station").hit,
        Some(AlertButton::RetryStation)
    );

    // An M1 failure (no station) has no Retry.
    let mut snap = sample_board();
    snap.alerts.push(alert(
        "log-error:x",
        AlertKind::Failure {
            reason: "Decision not logged".into(),
        },
        "2026-11-23T14:29:00Z",
        AlertState::Open,
    ));
    let p = plan(&snap, &with_popup("log-error:x"));
    assert!(!texts(&p).iter().any(|r| r.contains("Retry station")));

    // Owner, 2026-12-21: a failed fill or refs check offers a plain Retry.
    for id in ["fill-failed:git:1:a", "verify-failed:3"] {
        let mut snap = sample_board();
        snap.alerts.push(alert(
            id,
            AlertKind::Failure {
                reason: "fill pull requests failed: git log: timed out after 2m".into(),
            },
            "2026-11-23T14:29:00Z",
            AlertState::Open,
        ));
        let p = plan(&snap, &with_popup(id));
        assert_eq!(row_with(&p, "[R] Retry").hit, Some(AlertButton::RetryJob));
        assert!(!texts(&p).iter().any(|r| r.contains("Retry station")));
    }
}

#[test]
fn agent_text_in_popups_is_bounded_and_sanitised() {
    let mut snap = sample_board();
    let long = format!("\x1b[31mred\x1b[0m {}", "x".repeat(500));
    snap.alerts.push(launched_alert(
        "perm-long",
        AlertKind::Permission {
            tool: "Bash".into(),
            input_summary: long.clone(),
            request_id: "r".into(),
        },
    ));
    snap.alerts.push(launched_alert(
        "stopped-long",
        AlertKind::Stopped {
            summary: (0..200).map(|i| format!("line {i}\n")).collect(),
            can_send: false,
        },
    ));
    for id in ["perm-long", "stopped-long"] {
        let p = plan(&snap, &with_popup(id));
        let width = if id == "perm-long" {
            popup::wide_chars()
        } else {
            popup::body_chars()
        };
        for r in texts(&p) {
            assert!(r.chars().count() <= width, "{r:?}");
            assert!(!r.contains('\x1b'), "{r:?}");
        }
        assert!(p.rect.h <= OV.1 * popup::HEIGHT_CAP + 1.0, "{id}");
        assert!(
            texts(&p).iter().any(|r| r.starts_with("[1] ")),
            "buttons survive the cap"
        );
    }
}

fn git_approval(body: &str) -> Alert {
    launched_alert(
        "git-long",
        AlertKind::GitApproval {
            prs: vec![pelhaim_core::PrSpec {
                branch: "pelhaim/proj/a-1001".into(),
                base: "main".into(),
                title: "proj: Lay the groundwork".into(),
                body: body.into(),
                commits: vec!["abc1234 Lay the groundwork".into()],
                diffstat: " 2 files changed, 9 insertions(+)".into(),
                head: String::new(),
                push_url: String::new(),
                open_pr: String::new(),
            }],
        },
    )
}

/// Review finding B (2026-12-21): what will be posted publicly is shown in full, paged.
#[test]
fn pr_approval_shows_title_and_every_body_line_by_paging() {
    let mut snap = sample_board();
    let body: String = (1..=60).map(|i| format!("body line {i}\n")).collect();
    snap.alerts.push(Alert {
        train: None,
        ..git_approval(&body)
    });
    let mut view = with_popup("git-long");
    let p = plan(&snap, &view);
    let t = texts(&p);
    assert!(
        t.contains(&"Title: proj: Lay the groundwork".to_string()),
        "{t:#?}"
    );
    assert!(t.iter().any(|r| r.starts_with("lines 1-")), "{t:#?}");
    assert!(t.contains(&"body line 1".to_string()));
    assert!(
        !t.contains(&"body line 60".to_string()),
        "paged, not all at once"
    );
    assert!(
        t.iter().any(|r| r.starts_with("[1] Approve")),
        "buttons stay"
    );
    assert!(p.rect.h <= OV.1 * popup::HEIGHT_CAP + 1.0);

    let mut seen: std::collections::BTreeSet<String> = t.into_iter().collect();
    for _ in 0..20 {
        let ps = view.popup.as_mut().unwrap();
        ps.scroll = (ps.scroll + 10).min(popup::paged_len(&snap, ps) - 1);
        seen.extend(texts(&plan(&snap, &view)));
    }
    for i in 1..=60 {
        assert!(
            seen.contains(&format!("body line {i}")),
            "line {i} never shown"
        );
    }
    assert!(seen.contains("abc1234 Lay the groundwork"));
    assert!(seen.iter().any(|r| r.ends_with("(end)")), "{seen:#?}");
}

#[test]
fn a_short_pr_needs_no_paging() {
    let mut snap = sample_board();
    snap.alerts.push(Alert {
        train: None,
        ..git_approval("Short body.")
    });
    let t = texts(&plan(&snap, &with_popup("git-long")));
    assert!(t.contains(&"Short body.".to_string()));
    assert!(!t.iter().any(|r| r.starts_with("lines ")), "{t:#?}");
}

/// Review finding F (2026-12-21): a long command is shown whole, paged, never cut.
#[test]
fn permission_shows_the_whole_command() {
    let mut snap = sample_board();
    let cmd: String = (0..40).map(|i| format!("step{i} && ")).collect::<String>() + "TAIL_END";
    snap.alerts.push(launched_alert(
        "perm-whole",
        AlertKind::Permission {
            tool: "Bash".into(),
            input_summary: cmd.clone(),
            request_id: "r".into(),
        },
    ));
    let mut view = with_popup("perm-whole");
    let mut seen = String::new();
    for _ in 0..10 {
        for r in texts(&plan(&snap, &view)) {
            if !r.starts_with("lines ") && !r.starts_with('[') {
                seen.push_str(&r);
                seen.push(' ');
            }
        }
        let ps = view.popup.as_mut().unwrap();
        ps.scroll = (ps.scroll + 10).min(popup::paged_len(&snap, ps).saturating_sub(1));
    }
    assert!(seen.contains("TAIL_END"), "{seen}");
}
