use std::path::PathBuf;

use pelhaim_board::font::{Cut, advance, draw_text, line_height, text_width};
use pelhaim_board::scene::inset::info_lines;
use pelhaim_board::scene::lines::{
    LINE_INSET_FRAC, MARKER, ahead_rgba, earlier_label, station_label, station_label_at,
};
use pelhaim_board::scene::{LABEL_PX, TRACK_THICK};
use pelhaim_board::{
    A11yRole, DisplayList, Hit, Layout, LineColor, PaletteKind, Prim, R, Rgba, Scene, SceneInput,
    UiInput, View, ViewState, a11y_tree, assign_line_colors, board_layout, build_scene, line_rgba,
    line_train_of, line_trains, on_input, palette, state_rank, tag_rect,
};
use pelhaim_core::testkit::{self, sample_board, ts};
use pelhaim_core::{
    AlertId, AlertKind, Answer, AnswerOutcome, Choice, Command, Effect, Engine, Input, Job,
    LineKey, OrchEvent, Origin, RefSnapshot, RestoredState, SessionKey, Signal, Snapshot,
    StationId, StationStatus, TagResolution, TrainId, TrainState, Ts, format_train_number,
};

const W: f32 = 1600.0;

fn input<'a>(snap: &'a Snapshot, view: &'a ViewState) -> SceneInput<'a> {
    SceneInput {
        snap,
        view,
        viewport: (W, 900.0),
        now_s: 0.0,
        palette: PaletteKind::Matte,
        reduced_motion: false,
        review: None,
    }
}

fn scene(snap: &Snapshot) -> Scene {
    build_scene(&input(snap, &ViewState::default()))
}

fn layout(snap: &Snapshot) -> Layout {
    board_layout(snap, W)
}

fn project(s: &str) -> LineKey {
    LineKey::Project(s.into())
}

fn rect_color(list: &DisplayList, r: R) -> Option<Rgba> {
    list.prims.iter().find_map(|p| match p {
        Prim::Rect { r: pr, color, .. } if *pr == r => Some(*color),
        _ => None,
    })
}

fn tag_color(list: &DisplayList, layout: &Layout, snap: &Snapshot, id: TrainId) -> Rgba {
    let r = tag_rect(layout, &snap.trains[&id]);
    list.prims
        .iter()
        .find_map(|p| match p {
            Prim::Tri { p, color } if p[0].x == r.x + r.w => Some(*color),
            _ => None,
        })
        .expect("tag arrowhead")
}

/// Compared through serde, which rounds coordinates to 0.01, so summed text advances match.
fn contains_run(hay: &[Prim], needle: &[Prim]) -> bool {
    let j = |ps: &[Prim]| -> Vec<serde_json::Value> {
        ps.iter()
            .map(|p| serde_json::to_value(p).unwrap())
            .collect()
    };
    let (hay, needle) = (j(hay), j(needle));
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

fn has_text(snap: &Snapshot, s: &str, x: f32, y: f32, cut: Cut, color: Rgba) -> bool {
    let v = View {
        k: 1.0,
        ox: 0.0,
        oy: 0.0,
    };
    let mut want = DisplayList::default();
    draw_text(&mut want, &v, s, x, y, cut, LABEL_PX, color);
    contains_run(&scene(snap).list.prims, &want.prims)
}

fn train_hits(s: &Scene) -> Vec<TrainId> {
    s.hits
        .iter()
        .filter_map(|(_, h)| match h {
            Hit::Train(id) => Some(*id),
            _ => None,
        })
        .collect()
}

/// `n` Claude main sessions on `safeascent`, a minute apart.
fn crowded(n: usize) -> Snapshot {
    let mut e = testkit::engine(&["safeascent"]);
    for i in 0..n {
        let k = SessionKey::claude(&format!("C{i}"));
        let t = ts(&format!("2026-11-23T10:{i:02}:00Z"));
        testkit::discover_in(&mut e, &k, None, t);
        testkit::tag(&mut e, &k, "pelhaim-project: safeascent\nWork");
        testkit::prompt(&mut e, &k, "Work", t);
    }
    e.snapshot()
}

fn ids_by_start(snap: &Snapshot) -> Vec<TrainId> {
    let mut v: Vec<_> = snap.trains.values().collect();
    v.sort_by_key(|t| t.counters.started);
    v.into_iter().map(|t| t.id).collect()
}

#[test]
fn sample_board_scene_snapshot() {
    insta::assert_ron_snapshot!(scene(&sample_board()).list);
}

#[test]
fn one_train_per_line_no_matter_how_many_sessions() {
    let snap = crowded(6);
    let lts = line_trains(&snap);
    assert_eq!(lts.len(), 1);
    assert_eq!(lts[0].members.len(), 6);
    let s = scene(&snap);
    assert_eq!(train_hits(&s), vec![lts[0].lead]);
    let tags = s
        .list
        .prims
        .iter()
        .filter(|p| matches!(p, Prim::Tri { .. }))
        .count();
    assert_eq!(tags, 1, "one tag, no sub-tracks");

    // The sample board: one hit per drawn line, each the line's lead.
    let snap = sample_board();
    let l = layout(&snap);
    let mut hits = train_hits(&scene(&snap));
    hits.sort();
    let mut leads: Vec<TrainId> = l
        .geoms
        .iter()
        .map(|g| g.train.as_ref().unwrap().lead)
        .collect();
    leads.sort();
    assert_eq!(hits, leads);
    assert_eq!(
        l.geoms.len(),
        5,
        "safeascent, ethica, cabn, loosy-goose, unsorted"
    );
    let ethica = l.geom(&project("ethica")).unwrap();
    assert_eq!(
        ethica.train.as_ref().unwrap().members.len(),
        2,
        "the subagent and E1 share one train"
    );
    let sa = l.geom(&project("safeascent")).unwrap();
    assert_eq!(
        sa.train.as_ref().unwrap().members.len(),
        2,
        "S1 and its subagent b1"
    );
}

#[test]
fn state_precedence_waiting_failed_working_stalled_idle_done() {
    let base = crowded(6);
    let ids = ids_by_start(&base);
    let states = [
        TrainState::Done,
        TrainState::Idle,
        TrainState::Stalled,
        TrainState::Working,
        TrainState::Failed("x".into()),
        TrainState::Waiting(pelhaim_core::AlertId("a".into())),
    ];
    let ranks: Vec<u8> = states.iter().map(state_rank).collect();
    // Done is 6: Detached (M2) ranks between idle and done.
    assert_eq!(ranks, [6, 4, 3, 2, 1, 0]);
    assert_eq!(state_rank(&TrainState::ProbablyWaiting), 0);
    // Add states one by one, highest last: each new one must win.
    for n in 1..=states.len() {
        let mut snap = base.clone();
        for (id, st) in ids.iter().zip(states.iter().take(n)) {
            snap.trains.get_mut(id).unwrap().state = st.clone();
        }
        for id in &ids[n..] {
            snap.trains.get_mut(id).unwrap().state = TrainState::Done;
        }
        let lt = line_train_of(&snap, ids[0]).unwrap();
        assert_eq!(lt.state(&snap), &states[n - 1], "with {n} states");
    }
}

#[test]
fn tag_number_is_the_earliest_active_session() {
    let mut snap = crowded(3);
    let ids = ids_by_start(&snap);
    let n = |snap: &Snapshot| line_trains(snap)[0].number;
    assert_eq!(n(&snap), snap.trains[&ids[0]].number);
    snap.trains.get_mut(&ids[0]).unwrap().state = TrainState::Done;
    assert_eq!(
        n(&snap),
        snap.trains[&ids[1]].number,
        "a done session gives way"
    );
    for id in &ids {
        snap.trains.get_mut(id).unwrap().state = TrainState::Done;
    }
    assert_eq!(
        n(&snap),
        snap.trains[&ids[0]].number,
        "all done: the earliest"
    );
}

/// Two sessions on one line whose milestones interleave in time.
fn interleaved(max_stations: usize) -> Snapshot {
    let mut c = testkit::cfg(&["safeascent"]);
    c.max_stations = max_stations;
    let mut e = pelhaim_core::engine::Engine::new(c, Default::default());
    let (a, b) = (SessionKey::claude("A"), SessionKey::claude("B"));
    let t = |m: u32| ts(&format!("2026-11-23T10:{m:02}:00Z"));
    for (k, m) in [(&a, 0), (&b, 1)] {
        testkit::discover_in(&mut e, k, None, t(m));
        testkit::tag(&mut e, k, "pelhaim-project: safeascent\nWork");
        testkit::prompt(&mut e, k, "Work", t(m));
    }
    for (k, name, m) in [
        (&a, "a1", 2),
        (&b, "b1", 3),
        (&a, "a2 ~1h", 4),
        (&b, "b2 ~2h", 5),
    ] {
        testkit::milestone(&mut e, k, &format!("pelhaim-milestone: {name}"), t(m));
    }
    e.snapshot()
}

fn titles(snap: &Snapshot) -> Vec<String> {
    line_trains(snap)[0]
        .stations
        .iter()
        .map(|s| snap.stations[s].title.clone())
        .collect()
}

#[test]
fn stations_from_every_agent_in_time_order_with_fold() {
    let snap = interleaved(5);
    assert_eq!(titles(&snap), ["a1", "b1", "a2", "b2"]);
    let lt = &line_trains(&snap)[0];
    assert_eq!(lt.folded, 0);
    assert_eq!(lt.next, Some(2), "a2 is the oldest station still running");

    let snap = interleaved(3);
    assert_eq!(titles(&snap), ["b1", "a2", "b2"]);
    let l = layout(&snap);
    let g = &l.geoms[0];
    assert_eq!(g.stops.folded, 1);
    let (s, x, y, _) = earlier_label(g).unwrap();
    assert_eq!(s, "+1 earlier");
    assert!(has_text(
        &snap,
        "+1 earlier",
        x,
        y,
        Cut::C5x7,
        palette(PaletteKind::Matte).glyph
    ));
}

#[test]
fn arrival_clock_only_on_the_next_station() {
    let snap = interleaved(5);
    let l = layout(&snap);
    let g = &l.geoms[0];
    let with_clock: Vec<usize> = (0..g.station_s.len())
        .filter(|&i| station_label(&snap, g, i).unwrap().1.is_some())
        .collect();
    assert_eq!(with_clock, [2], "b2 has an estimate but is not next");

    let p = palette(PaletteKind::Matte);
    let snap = sample_board();
    let l = layout(&snap);
    let adv = advance(Cut::C5x7, LABEL_PX);
    let clock = |key: &str, title: &str, arr: &str, color: Rgba| {
        let g = l.geom(&project(key)).unwrap();
        let i = g.stops.next.unwrap();
        let (t, a) = station_label(&snap, g, i).unwrap();
        assert_eq!((t.as_str(), a.as_deref()), (title, Some(arr)));
        let (x, y, _) = station_label_at(&snap, g, i).unwrap();
        has_text(
            &snap,
            arr,
            x + text_width(title, Cut::C5x7, LABEL_PX) + adv,
            y,
            Cut::C5x7,
            color,
        )
    };
    assert!(clock("safeascent", "rehearse", "ARR 15:23", p.glyph));
    assert!(
        clock("ethica", "corpus pass", "ARR 14:10", p.wait),
        "overdue is amber"
    );
}

#[test]
fn station_markers_show_done_overdue_and_arrival() {
    let p = palette(PaletteKind::Matte);
    let snap = sample_board();
    let marker = |snap: &Snapshot, key: &str, i: usize| {
        let l = layout(snap);
        let (x, y) = l.geom(&project(key)).unwrap().station_xy(i);
        rect_color(
            &scene(snap).list,
            R {
                x: x - MARKER / 2.0,
                y: y - MARKER / 2.0,
                w: MARKER,
                h: MARKER,
            },
        )
        .expect("station marker")
    };
    assert_eq!(marker(&snap, "safeascent", 0), p.done);
    assert_eq!(marker(&snap, "safeascent", 1), p.idle);
    assert_eq!(marker(&snap, "ethica", 1), p.wait, "overdue");

    let mut snap = snap;
    let sa = line_train_of(&snap, TrainId(7)).unwrap();
    assert_eq!(sa.next, Some(1));
    let t = snap.trains.get_mut(&TrainId(7)).unwrap();
    t.position.block = pelhaim_core::LEG_BLOCKS - 1;
    t.position.berthed = true;
    t.state = TrainState::Working;
    snap.trains.get_mut(&TrainId(8)).unwrap().state = TrainState::Idle;
    assert_eq!(
        marker(&snap, "safeascent", 1),
        p.work,
        "a train at the station lights it"
    );
}

#[test]
fn line_colour_is_per_slug_with_config_override() {
    let snap = sample_board();
    let l = layout(&snap);
    let assigned = assign_line_colors(snap.lines.iter().filter_map(|lv| match &lv.key {
        LineKey::Project(s) => Some((s.as_str(), None)),
        _ => None,
    }));
    for b in &l.lines {
        let want = match &b.key {
            LineKey::Project(s) => assigned[s],
            _ => LineColor::Neutral,
        };
        assert_eq!(b.color, want);
    }
    let projects: Vec<_> = l
        .lines
        .iter()
        .filter(|b| matches!(b.key, LineKey::Project(_)))
        .map(|b| b.color)
        .collect();
    let distinct: std::collections::BTreeSet<_> = projects.iter().collect();
    assert_eq!(
        distinct.len(),
        projects.len(),
        "no two lines share a colour"
    );
    assert_eq!(layout(&snap), layout(&snap), "stable across frames");

    let mut snap = snap;
    let sa = snap
        .lines
        .iter_mut()
        .find(|lv| lv.key == project("safeascent"))
        .unwrap();
    sa.color = Some("#123456".into());
    let l = layout(&snap);
    let g = l.geom(&project("safeascent")).unwrap();
    assert_eq!(g.color, LineColor::Rgb(0x123456));
    let list = scene(&snap).list;
    let (s0, _) = g.blocks[0];
    let (a, _) = g.pieces(s0, g.blocks[0].1)[0];
    let first = list.prims.iter().find_map(|p| match p {
        Prim::Rect { r, color, .. } if r.x == a.0 && r.h == TRACK_THICK => Some(*color),
        _ => None,
    });
    assert_eq!(
        first,
        Some(Rgba::hex(0x123456)),
        "behind the train: the line colour"
    );

    // State is on the tag, never the line: a waiting line keeps its own colour.
    let p = palette(PaletteKind::Matte);
    assert_eq!(tag_color(&list, &l, &snap, TrainId(7)), p.wait);
    assert!(!list.prims.iter().any(|pr| matches!(
        pr,
        Prim::Rect { r, color, .. } if r.h == TRACK_THICK && *color == p.wait
    )));

    let hc = line_rgba(PaletteKind::HighContrast, LineColor::Palette(0));
    assert_ne!(hc, line_rgba(PaletteKind::Matte, LineColor::Palette(0)));
}

#[test]
fn geometry_is_deterministic_with_45_degree_turns() {
    let snap = sample_board();
    let a = layout(&snap);
    let b = layout(&sample_board());
    assert_eq!(a.geoms, b.geoms);
    let paths: Vec<_> = a.geoms.iter().map(|g| g.pts.clone()).collect();
    let mut turns = 0;
    for g in &a.geoms {
        for w in g.pts.windows(2) {
            let (dx, dy) = (w[1].0 - w[0].0, w[1].1 - w[0].1);
            assert!(dx > 0.0, "x increases along {:?}", g.key);
            if dy != 0.0 {
                assert!((dy.abs() - dx).abs() < 1e-3, "45°: {dx} {dy}");
                turns += 1;
            }
        }
    }
    assert!(turns >= 3 * a.geoms.len(), "every line has at least 3 jogs");
    // Two lines with the same slug-relative position still get different shapes.
    let rel = |g: &pelhaim_board::LineGeom| -> Vec<(i32, i32)> {
        g.pts
            .iter()
            .map(|p| (p.0.round() as i32, (p.1 - g.pts[0].1).round() as i32))
            .collect()
    };
    let shapes: std::collections::BTreeSet<_> = a.geoms.iter().map(rel).collect();
    assert!(shapes.len() > 1, "{paths:?}");
}

fn seg_hits_rect(a: (f32, f32), b: (f32, f32), r: R) -> bool {
    (0..=64).any(|i| {
        let f = i as f32 / 64.0;
        let (x, y) = (a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f);
        let t = TRACK_THICK / 2.0;
        x + t > r.x && x - t < r.x + r.w && y + t > r.y && y - t < r.y + r.h
    })
}

#[test]
fn no_line_crosses_any_label() {
    for snap in [sample_board(), interleaved(5), crowded(4)] {
        let l = layout(&snap);
        let h = line_height(Cut::C5x7, LABEL_PX);
        let mut labels: Vec<(String, R)> = Vec::new();
        for (lv, lb) in snap.lines.iter().zip(&l.lines) {
            labels.push((
                lv.name.clone(),
                R {
                    x: l.line_x0(),
                    y: lb.top + 2.0,
                    w: text_width(&lv.name, Cut::C7x9, LABEL_PX) + 40.0,
                    h: line_height(Cut::C7x9, LABEL_PX),
                },
            ));
        }
        for g in &l.geoms {
            for i in 0..g.station_s.len() {
                let (x, y, w) = station_label_at(&snap, g, i).unwrap();
                labels.push((format!("station {i} of {:?}", g.key), R { x, y, w, h }));
            }
            if let Some((s, x, y, w)) = earlier_label(g) {
                labels.push((s, R { x, y, w, h }));
            }
        }
        for g in &l.geoms {
            for w in g.pts.windows(2) {
                for (name, r) in &labels {
                    assert!(!seg_hits_rect(w[0], w[1], *r), "{:?} crosses {name}", g.key);
                }
            }
        }
    }
}

#[test]
fn lines_span_most_of_the_width_and_the_train_maps_along_it() {
    for w in [800.0, 1600.0, 2560.0] {
        for snap in [sample_board(), crowded(1)] {
            let l = board_layout(&snap, w);
            for g in &l.geoms {
                let span = (g.x1() - g.x0()) / w;
                assert!(
                    (span - (1.0 - 2.0 * LINE_INSET_FRAC)).abs() < 1e-4,
                    "{span}"
                );
                assert!((0.85..=0.9).contains(&span));
                let n = g.station_s.len();
                for (i, &s) in g.station_s.iter().enumerate() {
                    let want = g.len() * (i + 1) as f32 / (n + 1) as f32;
                    assert!(
                        (s - want).abs() < 1e-2,
                        "stations spread over the full length"
                    );
                }
                let at = g.stops.at / (n + 1) as f32;
                assert!((g.head_s - g.len() * at).abs() < 1e-2);
            }
        }
    }
    // A line with no stations still spans the width; its train is part way along.
    let snap = crowded(1);
    let l = layout(&snap);
    let g = &l.geoms[0];
    assert!(g.station_s.is_empty());
    assert!(g.x1() - g.x0() > 0.85 * W);
}

#[test]
fn forks_are_not_drawn() {
    let snap = sample_board();
    assert!(!snap.forks.is_empty(), "the engine still records the fork");
    let l = layout(&snap);
    let list = scene(&snap).list;
    let on_a_path = |p: (f32, f32)| {
        l.geoms.iter().any(|g| {
            g.pts.windows(2).any(|w| {
                let (dx, dy) = (w[1].0 - w[0].0, w[1].1 - w[0].1);
                let f = ((p.0 - w[0].0) / dx).clamp(0.0, 1.0);
                ((w[0].0 + dx * f - p.0).abs() + (w[0].1 + dy * f - p.1).abs()) < 0.05
            })
        })
    };
    for pr in &list.prims {
        if let Prim::Seg { a, b, width, .. } = pr
            && *width == TRACK_THICK
        {
            assert!(
                on_a_path((a.x, a.y)) && on_a_path((b.x, b.y)),
                "{a:?}–{b:?}"
            );
        }
    }
}

#[test]
fn dispatch_is_a_one_row_count_strip() {
    let p = palette(PaletteKind::Matte);
    let snap = sample_board();
    let l = layout(&snap);
    let d = &l.lines[0];
    assert_eq!(d.key, LineKey::Dispatch);
    assert_eq!(d.h, 16.0);
    assert!(l.geom(&LineKey::Dispatch).is_none());
    let x0 = l.line_x0();
    let after = x0 + text_width("DISPATCH", Cut::C7x9, LABEL_PX) + advance(Cut::C7x9, LABEL_PX);
    assert!(has_text(
        &snap,
        "DISPATCH",
        x0,
        d.top + 2.0,
        Cut::C7x9,
        p.label
    ));
    assert!(has_text(
        &snap,
        "· 1 agent running",
        after,
        d.top + 2.0,
        Cut::C7x9,
        p.glyph
    ));
}

#[test]
fn waiting_pulses_unless_reduced_motion() {
    let p = palette(PaletteKind::Matte);
    let snap = sample_board();
    let l = layout(&snap);
    let view = ViewState::default();
    let at = |now_s, reduced_motion| {
        let list = build_scene(&SceneInput {
            now_s,
            reduced_motion,
            review: None,
            ..input(&snap, &view)
        })
        .list;
        tag_color(&list, &l, &snap, TrainId(7))
    };
    assert_eq!(at(0.0, false), p.wait);
    assert_eq!(at(0.5, false), p.wait_dim);
    assert_eq!(at(0.5, true), p.wait);
    assert_eq!(at(0.25, true), p.wait);
}

#[test]
fn inactive_line_folds_to_a_full_width_thin_line() {
    let snap = sample_board();
    let key = project("stringcan");
    assert!(!snap.lines.iter().find(|l| l.key == key).unwrap().active);
    let l = layout(&snap);
    let b = l.lines.iter().find(|b| b.key == key).unwrap();
    assert_eq!(b.h, 16.0 + 10.0);
    let list = scene(&snap).list;
    let inside = |y: f32| y >= b.top && y < b.top + b.h;
    let tracks: Vec<_> = list
        .prims
        .iter()
        .filter_map(|p| match p {
            Prim::Rect { r, color, .. } if inside(r.y) && r.w > 100.0 => Some((*r, *color)),
            _ => None,
        })
        .collect();
    assert_eq!(tracks.len(), 1);
    assert!((tracks[0].0.w - (l.line_x1() - l.line_x0())).abs() < 1e-3);
    assert_eq!(tracks[0].0.h, 1.5);
    let c = line_rgba(PaletteKind::Matte, b.color);
    assert_eq!(tracks[0].1, c.alpha(0.5));
}

#[test]
fn badges_on_line_label() {
    let mut snap = sample_board();
    let key = project("safeascent");
    let v = View {
        k: 1.0,
        ox: 0.0,
        oy: 0.0,
    };
    let p = palette(PaletteKind::Matte);
    let x0 = layout(&snap).line_x0();
    let badge = |snap: &Snapshot, s: &str, x: f32, color| {
        let top = layout(snap)
            .lines
            .iter()
            .find(|b| b.key == key)
            .unwrap()
            .top;
        let mut want = DisplayList::default();
        draw_text(&mut want, &v, s, x, top + 2.0, Cut::C7x9, LABEL_PX, color);
        contains_run(&scene(snap).list.prims, &want.prims)
    };
    let after = |s: &str| x0 + text_width(s, Cut::C7x9, LABEL_PX);
    assert!(badge(&snap, "SAFEASCENT", x0, p.label));
    assert!(badge(&snap, "●2", after("SAFEASCENT "), p.wait));
    let line = snap.lines.iter_mut().find(|l| l.key == key).unwrap();
    line.format_untested = true;
    assert!(badge(&snap, "⚠", after("SAFEASCENT ●2 "), p.glyph));
}

#[test]
fn selecting_any_session_outlines_its_line_train() {
    let snap = sample_board();
    let l = layout(&snap);
    let wait = palette(PaletteKind::Matte).wait;
    let r = tag_rect(&l, &snap.trains[&TrainId(7)]);
    assert_eq!(
        r,
        tag_rect(&l, &snap.trains[&TrainId(8)]),
        "members share the tag"
    );
    let top_edge = R {
        x: r.x - 4.0,
        y: r.y - 3.5,
        w: r.w + 8.0,
        h: 1.0,
    };
    assert_eq!(rect_color(&scene(&snap).list, top_edge), None);
    for id in [TrainId(7), TrainId(8)] {
        let view = ViewState {
            selected: Some(id),
            ..ViewState::default()
        };
        let list = build_scene(&input(&snap, &view)).list;
        assert_eq!(rect_color(&list, top_edge), Some(wait), "{id:?}");
    }
}

#[test]
fn any_mistagged_member_outlines_the_tag() {
    let mut snap = sample_board();
    let fail = palette(PaletteKind::Matte).fail;
    let l = layout(&snap);
    let r = tag_rect(&l, &snap.trains[&TrainId(8)]);
    let top_edge = R {
        x: r.x - 1.0,
        y: r.y - 1.0,
        w: r.w + 2.0,
        h: 1.0,
    };
    assert_eq!(rect_color(&scene(&snap).list, top_edge), None);
    snap.trains.get_mut(&TrainId(8)).unwrap().tag = TagResolution::MisTagged("safeascnet".into());
    assert_eq!(rect_color(&scene(&snap).list, top_edge), Some(fail));
}

#[test]
fn hit_map_pads_every_tag_and_content_covers_it() {
    let snap = sample_board();
    let l = layout(&snap);
    let view = ViewState {
        k: 2.0,
        ox: 10.0,
        oy: -5.0,
        ..ViewState::default()
    };
    let s = build_scene(&input(&snap, &view));
    assert!(
        !train_hits(&s).contains(&TrainId(1)),
        "the orchestrator draws no train"
    );
    let v = view.view();
    for (r, h) in &s.hits {
        if let Hit::Train(id) = h {
            let t = v.rect(tag_rect(&l, &snap.trains[id]));
            assert!((r.w - t.w - 12.0).abs() < 1e-3, "3-unit pad at k = 2");
        }
    }
    let c = l.content;
    for g in &l.geoms {
        let r = tag_rect(&l, &snap.trains[&g.train.as_ref().unwrap().lead]);
        assert!(
            r.x >= c.x && r.x + r.w <= c.x + c.w,
            "content covers {:?}",
            g.key
        );
    }
}

// ---- Task 15: planned stations, aggregated tag states, marks and clocks ----

fn pt(hms: &str) -> Ts {
    ts(&format!("2026-12-17T{hms}Z"))
}

fn proj() -> LineKey {
    project("proj")
}

fn plan_cfg(max_concurrent: u32, loosened: &[&str]) -> pelhaim_core::EngineConfig {
    let mut c = testkit::launch_cfg(&["proj"]);
    let l = c.launch.as_mut().unwrap();
    l.max_concurrent = max_concurrent;
    l.projects.get_mut("proj").unwrap().policy_loosened =
        loosened.iter().map(|s| s.to_string()).collect();
    c
}

fn plan_engine(max_concurrent: u32) -> Engine {
    let mut e = Engine::new(plan_cfg(max_concurrent, &[]), RestoredState::default());
    testkit::tick(&mut e, pt("09:00:00"));
    e
}

fn plan_goal(e: &mut Engine) -> Vec<Effect> {
    e.apply(Input::Command(Command::PlanGoal {
        project: "proj".into(),
        goal: "Ship the parser".into(),
        at: pt("09:00:00"),
    }))
}

/// plan4 drafted on `proj`; returns its review alert.
fn draft(e: &mut Engine) -> AlertId {
    let req = plan_goal(e)
        .iter()
        .find_map(|f| match f {
            Effect::Job(Job::Plan(r)) => Some(r.id),
            _ => None,
        })
        .unwrap();
    e.apply(Input::Orch(OrchEvent::PlanDrafted {
        req,
        steps: testkit::plan4(),
    }));
    e.snapshot()
        .alerts
        .iter()
        .find(|a| a.is_open() && matches!(a.kind, AlertKind::PlanReview { .. }))
        .unwrap()
        .id
        .clone()
}

fn approve(e: &mut Engine, alert: AlertId) {
    let (out, _) = e.answer(
        Answer {
            alert_id: alert,
            choice: Choice::Options(vec![0]),
            origin: Origin::Local,
        },
        pt("09:05:00"),
    );
    assert_eq!(out, AnswerOutcome::Accepted);
}

fn station_of(snap: &Snapshot, step: &str) -> StationId {
    snap.stations
        .values()
        .find(|s| s.plan.as_ref().is_some_and(|(_, id)| id == step))
        .unwrap()
        .id
}

fn ready_step(e: &mut Engine, step: &str) {
    let station = station_of(&e.snapshot(), step);
    e.apply(Input::Orch(OrchEvent::WorktreeReady {
        station,
        path: PathBuf::from(format!("/wt/proj/{step}")),
        refs: RefSnapshot::default(),
    }));
}

/// plan4 approved; a done at 10:00; b (2h) and c (1h) Active from 10:00.
fn running() -> Engine {
    let mut e = plan_engine(4);
    let alert = draft(&mut e);
    approve(&mut e, alert);
    ready_step(&mut e, "a");
    let a = station_of(&e.snapshot(), "a");
    testkit::finish_station(&mut e, a, pt("10:00:00"));
    ready_step(&mut e, "b");
    ready_step(&mut e, "c");
    e
}

fn agent_of(snap: &Snapshot, step: &str) -> TrainId {
    snap.trains
        .values()
        .find(|t| t.session.0.contains(&format!("/{step}-")))
        .unwrap()
        .id
}

/// The station's index on the proj line as drawn.
fn index_of(snap: &Snapshot, step: &str) -> usize {
    let id = station_of(snap, step);
    layout(snap)
        .geom(&proj())
        .unwrap()
        .stops
        .stations
        .iter()
        .position(|s| *s == id)
        .unwrap()
}

fn marker_rect(snap: &Snapshot, i: usize) -> R {
    let (x, y) = layout(snap).geom(&proj()).unwrap().station_xy(i);
    R {
        x: x - MARKER / 2.0,
        y: y - MARKER / 2.0,
        w: MARKER,
        h: MARKER,
    }
}

fn marker_of(snap: &Snapshot, step: &str) -> Option<Rgba> {
    rect_color(&scene(snap).list, marker_rect(snap, index_of(snap, step)))
}

fn clock_of(snap: &Snapshot, step: &str) -> Option<String> {
    let l = layout(snap);
    station_label(snap, l.geom(&proj()).unwrap(), index_of(snap, step))
        .unwrap()
        .1
}

/// Whether the clock text is drawn after the station's title in `color`.
fn clock_drawn(snap: &Snapshot, step: &str, color: Rgba) -> bool {
    let l = layout(snap);
    let g = l.geom(&proj()).unwrap();
    let i = index_of(snap, step);
    let (title, clock) = station_label(snap, g, i).unwrap();
    let (x, y, _) = station_label_at(snap, g, i).unwrap();
    let adv = advance(Cut::C5x7, LABEL_PX);
    has_text(
        snap,
        &clock.unwrap(),
        x + text_width(&title, Cut::C5x7, LABEL_PX) + adv,
        y,
        Cut::C5x7,
        color,
    )
}

fn hhmm(t: Ts) -> String {
    t.format("%H:%M").to_string()
}

fn tags(list: &DisplayList) -> usize {
    list.prims
        .iter()
        .filter(|p| matches!(p, Prim::Tri { .. }))
        .count()
}

/// Every block colour on the line, in draw order.
fn line_block_colors(snap: &Snapshot) -> Vec<Rgba> {
    let l = layout(snap);
    let g = l.geom(&proj()).unwrap();
    let (top, bottom) = g
        .pts
        .iter()
        .fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
    scene(snap)
        .list
        .prims
        .iter()
        .filter_map(|p| match p {
            Prim::Rect { r, color, .. }
                if r.h == TRACK_THICK && r.y >= top - TRACK_THICK && r.y <= bottom =>
            {
                Some(*color)
            }
            Prim::Seg {
                a, width, color, ..
            } if *width == TRACK_THICK && a.y >= top - 1.0 && a.y <= bottom + 1.0 => Some(*color),
            _ => None,
        })
        .collect()
}

fn tag_text_drawn(snap: &Snapshot, s: &str) -> bool {
    let l = layout(snap);
    let lead = l.geom(&proj()).unwrap().train.as_ref().unwrap().lead;
    let r = tag_rect(&l, &snap.trains[&lead]);
    let v = View {
        k: 1.0,
        ox: 0.0,
        oy: 0.0,
    };
    let mut want = DisplayList::default();
    draw_text(
        &mut want,
        &v,
        s,
        r.x + 2.0,
        r.y + 1.0,
        Cut::C5x7,
        1.0,
        palette(PaletteKind::Matte).bg,
    );
    contains_run(&scene(snap).list.prims, &want.prims)
}

#[test]
fn draft_plan_dim_stations_on_line() {
    let p = palette(PaletteKind::Matte);
    let mut e = plan_engine(4);
    draft(&mut e);
    let snap = e.snapshot();
    let l = layout(&snap);
    assert_eq!(l.geoms.len(), 1, "one track: the proj line");
    let g = l.geom(&proj()).unwrap();
    assert!(g.train.is_none(), "owner A: a draft has no train");
    assert_eq!(g.stops.stations.len(), 4);
    let list = scene(&snap).list;
    assert_eq!(tags(&list), 0);
    for step in ["a", "b", "c", "d"] {
        let i = index_of(&snap, step);
        assert_eq!(
            rect_color(&list, marker_rect(&snap, i)),
            Some(p.idle.alpha(0.6)),
            "{step}: dim idle mark"
        );
        assert_eq!(clock_of(&snap, step), None, "a draft has no clocks");
        let (title, _) = station_label(&snap, g, i).unwrap();
        let (x, y, _) = station_label_at(&snap, g, i).unwrap();
        assert!(has_text(&snap, &title, x, y, Cut::C5x7, p.label.alpha(0.6)));
    }
    let base = line_rgba(PaletteKind::Matte, g.color);
    let blocks = line_block_colors(&snap);
    assert!(!blocks.is_empty());
    assert!(
        blocks.iter().all(|c| *c == base || *c == ahead_rgba(base)),
        "the line keeps its own colour: {blocks:?}"
    );
    insta::assert_ron_snapshot!(list);
}

#[test]
fn approved_plan_stations_show_before_any_agent() {
    let p = palette(PaletteKind::Matte);
    // No free slot, so nothing departs: the approved plan stands on its own.
    let mut e = plan_engine(0);
    let alert = draft(&mut e);
    let draft_blocks = line_block_colors(&e.snapshot());
    approve(&mut e, alert);
    let snap = e.snapshot();
    assert!(snap.trains.is_empty());
    let l = layout(&snap);
    let g = l.geom(&proj()).unwrap();
    assert!(g.train.is_none());
    assert_eq!(tags(&scene(&snap).list), 0, "no tag until a starts");
    let titles: Vec<&str> = g
        .stops
        .stations
        .iter()
        .map(|s| snap.stations[s].title.as_str())
        .collect();
    assert_eq!(
        titles,
        [
            "Lay the groundwork",
            "Harden the input checks",
            "Build the parser",
            "Wire the pieces together"
        ],
        "the engine's order, by ETA"
    );
    let etas = &snap.plans.values().next().unwrap().etas;
    for step in ["a", "b", "c", "d"] {
        assert_eq!(
            clock_of(&snap, step),
            Some(format!("ETA {}", hhmm(etas[step]))),
            "{step}"
        );
        assert!(clock_drawn(&snap, step, p.label.alpha(0.6)), "{step}: dim");
        assert_eq!(marker_of(&snap, step), Some(p.idle), "{step}");
    }
    assert_eq!(clock_of(&snap, "a").as_deref(), Some("ETA 10:05"));
    assert_eq!(line_block_colors(&snap), draft_blocks);

    let mut e = plan_engine(4);
    let alert = draft(&mut e);
    approve(&mut e, alert);
    let snap = e.snapshot();
    assert_eq!(
        tags(&scene(&snap).list),
        1,
        "a is Ready: its agent is the tag"
    );
    assert!(clock_of(&snap, "a").unwrap().starts_with("ETA "));
}

#[test]
fn parallel_agents_show_one_tag_with_count() {
    let snap = running().snapshot();
    let list = scene(&snap).list;
    assert_eq!(tags(&list), 1, "owner F: one tag");
    let lt = line_trains(&snap)
        .into_iter()
        .find(|lt| lt.line == proj())
        .unwrap();
    assert_eq!(lt.running, 2);
    assert!(tag_text_drawn(
        &snap,
        &format!("{}×2", format_train_number(lt.number))
    ));
    let arr: Vec<&str> = ["a", "b", "c", "d"]
        .into_iter()
        .filter(|s| clock_of(&snap, s).is_some_and(|c| c.starts_with("ARR ")))
        .collect();
    assert_eq!(arr, ["b", "c"], "b and c each show their own ARR");
    assert_eq!(clock_of(&snap, "a"), None, "done: no clock");
}

#[test]
fn running_plan_station_marks_by_status() {
    let p = palette(PaletteKind::Matte);
    let mut e = running();
    let c = station_of(&e.snapshot(), "c");
    testkit::finish_station(&mut e, c, pt("10:30:00"));
    let snap = e.snapshot();
    let status = |s: &str| snap.stations[&station_of(&snap, s)].status;
    assert_eq!(
        status("c"),
        StationStatus::AwaitingSignoff,
        "c is flagged security"
    );
    assert_eq!(marker_of(&snap, "a"), Some(p.done));
    assert_eq!(marker_of(&snap, "b"), Some(p.work));
    assert_eq!(marker_of(&snap, "c"), Some(p.wait));
    assert_eq!(marker_of(&snap, "d"), Some(p.idle), "Pending");

    let set = |snap: &mut Snapshot, step: &str, st: StationStatus| {
        let id = station_of(snap, step);
        snap.stations.get_mut(&id).unwrap().status = st;
    };
    let mut s = snap.clone();
    set(&mut s, "b", StationStatus::Checking);
    set(&mut s, "d", StationStatus::Ready);
    assert_eq!(marker_of(&s, "b"), Some(p.work), "Checking");
    assert_eq!(marker_of(&s, "d"), Some(p.idle), "Ready");
    set(&mut s, "d", StationStatus::Failed);
    assert_eq!(marker_of(&s, "d"), Some(p.fail));

    set(&mut s, "d", StationStatus::Skipped);
    assert_eq!(marker_of(&s, "d"), None, "skipped: a gap");
    let (x, y) = layout(&s)
        .geom(&proj())
        .unwrap()
        .station_xy(index_of(&s, "d"));
    let w = text_width("–", Cut::C5x7, LABEL_PX);
    assert!(has_text(
        &s,
        "–",
        x - w / 2.0,
        y - 3.5 * LABEL_PX,
        Cut::C5x7,
        p.label.alpha(0.6)
    ));
    assert_eq!(clock_of(&s, "d"), None);
}

#[test]
fn active_plan_station_arr_and_overdue_amber() {
    let p = palette(PaletteKind::Matte);
    let mut e = running();
    testkit::tick(&mut e, pt("10:30:00"));
    let snap = e.snapshot();
    assert_eq!(clock_of(&snap, "b").as_deref(), Some("ARR 12:00"));
    assert_eq!(clock_of(&snap, "c").as_deref(), Some("ARR 11:00"));
    assert!(clock_drawn(&snap, "c", p.glyph));
    assert_eq!(marker_of(&snap, "c"), Some(p.work));

    testkit::tick(&mut e, pt("11:30:00"));
    let snap = e.snapshot();
    assert!(clock_drawn(&snap, "c", p.wait), "F4: overdue is amber");
    assert_eq!(marker_of(&snap, "c"), Some(p.wait));
    assert!(clock_drawn(&snap, "b", p.glyph), "b is not due until 12:00");
    assert_eq!(marker_of(&snap, "b"), Some(p.work));
    let d = clock_of(&snap, "d").unwrap();
    assert!(d.starts_with("ETA "), "{d}");
}

#[test]
fn line_colour_never_changes_with_state() {
    let p = palette(PaletteKind::Matte);
    let snap = running().snapshot();
    let mut failed = snap.clone();
    let b = agent_of(&snap, "b");
    failed.trains.get_mut(&b).unwrap().state = TrainState::Failed("checks failed".into());
    let l = layout(&failed);
    assert_eq!(tag_color(&scene(&failed).list, &l, &failed, b), p.fail);
    assert_eq!(
        tag_color(&scene(&snap).list, &layout(&snap), &snap, b),
        p.work
    );
    let base = line_rgba(PaletteKind::Matte, l.geom(&proj()).unwrap().color);
    let blocks = line_block_colors(&failed);
    assert_eq!(
        blocks,
        line_block_colors(&snap),
        "owner F: state is on the tag"
    );
    assert!(blocks.iter().all(|c| *c == base || *c == ahead_rgba(base)));
}

#[test]
fn checking_glyph_and_a11y() {
    let mut e = running();
    let snap = e.snapshot();
    let (b, c) = (agent_of(&snap, "b"), agent_of(&snap, "c"));
    e.apply(Input::Orch(OrchEvent::Signal {
        train: b,
        signal: Signal::StepComplete {
            station: "b".into(),
            summary: "Parser built.".into(),
            notes: None,
        },
    }));
    e.apply(Input::Orch(OrchEvent::Signal {
        train: c,
        signal: Signal::Ask {
            questions: vec![testkit::question("Input", "Reject or clamp?", &["Reject"])],
        },
    }));
    let snap = e.snapshot();
    assert_eq!(snap.trains[&b].state, TrainState::Checking);
    let lt = line_train_of(&snap, b).unwrap();
    assert!(
        matches!(lt.state(&snap), TrainState::Waiting(_)),
        "waiting wins"
    );
    assert!(lt.checking);
    assert!(tag_text_drawn(
        &snap,
        &format!("{}×2✓", format_train_number(lt.number))
    ));
    let tree = a11y_tree(&snap, &ViewState::default());
    let name = &tree
        .iter()
        .find(|n| n.id == format!("train:{}", lt.lead.0))
        .unwrap()
        .name;
    assert!(name.contains("waiting on you"), "{name}");
    assert!(name.contains("checking"), "{name}");

    let snap = running().snapshot();
    let lt = line_train_of(&snap, agent_of(&snap, "b")).unwrap();
    assert!(!lt.checking);
    let tree = a11y_tree(&snap, &ViewState::default());
    assert!(!tree.iter().any(|n| n.name.contains("checking")));
}

#[test]
fn detached_agent_tints_tag_not_line() {
    let p = palette(PaletteKind::Matte);
    let mut e = plan_engine(4);
    let alert = draft(&mut e);
    approve(&mut e, alert);
    ready_step(&mut e, "a");
    let snap = e.snapshot();
    let a = agent_of(&snap, "a");
    let mut detached = snap.clone();
    detached.trains.get_mut(&a).unwrap().state = TrainState::Detached;
    let l = layout(&detached);
    assert_eq!(tag_color(&scene(&detached).list, &l, &detached, a), p.fork);
    assert_eq!(line_block_colors(&detached), line_block_colors(&snap));
}

#[test]
fn conflict_draws_red_x_on_station() {
    let p = palette(PaletteKind::Matte);
    let mut e = plan_engine(4);
    let alert = draft(&mut e);
    approve(&mut e, alert);
    let a = station_of(&e.snapshot(), "a");
    let crosses = |snap: &Snapshot| {
        let (x, y) = layout(snap)
            .geom(&proj())
            .unwrap()
            .station_xy(index_of(snap, "a"));
        scene(snap)
            .list
            .prims
            .iter()
            .filter(|pr| match pr {
                Prim::Seg { a, b, color, .. } => {
                    *color == p.fail
                        && ((a.x + b.x) / 2.0 - x).abs() < 1e-3
                        && ((a.y + b.y) / 2.0 - y).abs() < 1e-3
                }
                _ => false,
            })
            .count()
    };
    assert_eq!(crosses(&e.snapshot()), 0);
    e.apply(Input::Orch(OrchEvent::MergeConflict {
        station: a,
        path: PathBuf::from("/wt/proj/a"),
        other: "pelhaim/proj/b-1".into(),
        files: vec!["src/lib.rs".into()],
    }));
    let snap = e.snapshot();
    assert_eq!(snap.stations[&a].status, StationStatus::Failed);
    assert_eq!(crosses(&snap), 2, "a red X");
    assert_eq!(marker_of(&snap, "a"), Some(p.fail));
}

#[test]
fn base_moved_and_policy_badges() {
    let p = palette(PaletteKind::Matte);
    let bang = |snap: &Snapshot| {
        let l = layout(snap);
        let top = l.lines.iter().find(|b| b.key == proj()).unwrap().top;
        has_text(
            snap,
            "!",
            l.line_x0() + text_width("PROJ ", Cut::C7x9, LABEL_PX),
            top + 2.0,
            Cut::C7x9,
            p.fail,
        )
    };
    let e = Engine::new(plan_cfg(4, &["network"]), RestoredState::default());
    let snap = e.snapshot();
    let line = snap.lines.iter().find(|l| l.key == proj()).unwrap();
    assert!(
        line.policy_loosened,
        "F35: from ProjectLaunch.policy_loosened"
    );
    assert!(bang(&snap), "a red ! on the line label");

    let snap = plan_engine(4).snapshot();
    assert!(!snap.lines.iter().any(|l| l.policy_loosened));
    assert!(!bang(&snap));
    let snap = sample_board();
    assert!(
        !snap.lines.iter().any(|l| l.policy_loosened),
        "observe only"
    );
    // `base_moved` has no engine state to draw from yet (Task 7 report, item 12).
}

#[test]
fn dispatch_strip_counts_planner() {
    let p = palette(PaletteKind::Matte);
    let mut e = plan_engine(4);
    plan_goal(&mut e);
    let snap = e.snapshot();
    assert_eq!(snap.lines[0].key, LineKey::Dispatch);
    assert_eq!(snap.lines[0].running, 1, "the planner in flight");
    let l = layout(&snap);
    assert!(l.geom(&LineKey::Dispatch).is_none(), "no DISPATCH train");
    assert_eq!(tags(&scene(&snap).list), 0);
    let x =
        l.line_x0() + text_width("DISPATCH", Cut::C7x9, LABEL_PX) + advance(Cut::C7x9, LABEL_PX);
    assert!(has_text(
        &snap,
        "· 1 agent running",
        x,
        l.lines[0].top + 2.0,
        Cut::C7x9,
        p.glyph
    ));
}

#[test]
fn planned_stations_are_hit_tested_and_named() {
    let mut e = plan_engine(0);
    let alert = draft(&mut e);
    let snap = e.snapshot();
    let s = scene(&snap);
    let l = layout(&snap);
    let g = l.geom(&proj()).unwrap();
    for (i, id) in g.stops.stations.iter().enumerate() {
        let (x, y) = g.station_xy(i);
        assert_eq!(s.hit_at(x, y), Some(&Hit::Station(*id)));
    }
    let named = |snap: &Snapshot| -> Vec<String> {
        let tree = a11y_tree(snap, &ViewState::default());
        let li = snap.lines.iter().position(|l| l.key == proj()).unwrap();
        let group = tree.iter().find(|n| n.id == format!("line:{li}")).unwrap();
        group
            .children
            .iter()
            .map(|c| tree.iter().find(|n| &n.id == c).unwrap())
            .filter(|n| n.role == A11yRole::Station)
            .map(|n| n.name.clone())
            .collect()
    };
    let names = named(&snap);
    assert_eq!(names.len(), 4);
    assert!(
        names.contains(&"Station Lay the groundwork, draft".to_string()),
        "{names:?}"
    );

    let mut view = ViewState::default();
    let (x, y) = g.station_xy(0);
    let acts = on_input(
        &mut view,
        &s,
        &snap,
        &l,
        (W, 900.0),
        0.0,
        UiInput::Click {
            x,
            y,
            double: false,
        },
    );
    assert!(acts.is_empty());

    approve(&mut e, alert);
    let names = named(&e.snapshot());
    assert!(
        names.contains(&"Station Lay the groundwork, pending, ETA 10:05".to_string()),
        "{names:?}"
    );
    // Observe-only lines name no stations: their a11y tree is M1's.
    assert!(!named_any_station(&sample_board()));
}

fn named_any_station(snap: &Snapshot) -> bool {
    a11y_tree(snap, &ViewState::default())
        .iter()
        .any(|n| n.role == A11yRole::Station)
}

#[test]
fn planned_stations_sit_among_observed_stations() {
    let mut e = plan_engine(0);
    let k = SessionKey::claude("O1");
    testkit::discover_in(&mut e, &k, None, pt("08:50:00"));
    testkit::tag(&mut e, &k, "pelhaim-project: proj\nTriage");
    testkit::prompt(&mut e, &k, "Triage", pt("08:50:00"));
    testkit::milestone(&mut e, &k, "pelhaim-milestone: triage ~10m", pt("08:55:00"));
    let alert = draft(&mut e);
    approve(&mut e, alert);
    let snap = e.snapshot();
    let l = layout(&snap);
    let g = l.geom(&proj()).unwrap();
    let titles: Vec<&str> = g
        .stops
        .stations
        .iter()
        .map(|s| snap.stations[s].title.as_str())
        .collect();
    assert_eq!(
        titles,
        [
            "triage",
            "Lay the groundwork",
            "Harden the input checks",
            "Build the parser",
            "Wire the pieces together"
        ]
    );
    let lt = g.train.as_ref().unwrap();
    assert_eq!(lt.members.len(), 1, "the observed session is the train");
    assert_eq!(g.stops.next, Some(0), "it runs to its own station");
    assert_eq!(clock_of(&snap, "a").as_deref(), Some("ETA 10:05"));
}

#[test]
fn inset_shows_arrives_from_projected_arrival() {
    let snap = running().snapshot();
    let arrival = snap
        .trains
        .values()
        .filter_map(|t| t.projected_arrival)
        .max()
        .unwrap();
    let p = palette(PaletteKind::Matte);
    let b = &snap.trains[&agent_of(&snap, "b")];
    let lines = info_lines(&snap, b, &p);
    let want = format!("arrives {}", hhmm(arrival));
    assert!(lines.iter().any(|(s, _)| *s == want), "{lines:?}");
    let sample = sample_board();
    for t in sample.trains.values() {
        assert!(
            !info_lines(&sample, t, &p)
                .iter()
                .any(|(s, _)| s.starts_with("arrives ")),
            "observe only: M1's inset"
        );
    }
}
