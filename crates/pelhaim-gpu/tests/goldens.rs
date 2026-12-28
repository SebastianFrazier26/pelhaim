#![cfg(feature = "gpu-goldens")]

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use pelhaim_board::cmdpal::{PaletteState, Stage, TrainAct};
use pelhaim_board::{
    CardRow, Compose, DisplayList, InsetState, Mark, PaletteKind, PopupState, Prim, R, ReviewTab,
    ReviewView, SceneInput, TextStyle, ViewState, build_scene, palette,
};
use pelhaim_core::review::{BranchScope, LoadedReview, ReviewKey};
use pelhaim_core::testkit::{review_board, sample_board, sample_review};
use pelhaim_core::{AlertId, Planning, QueuedMessage, RuntimeRef, Snapshot, TrainId, TrainState};
use pelhaim_gpu::{adapter_info, render_offscreen};

const W: u32 = 1600;
const H: u32 = 900;
/// A pixel differs when any channel is off by more than this.
const CHANNEL_TOL: u8 = 2;
/// At most this fraction of pixels may differ.
const MAX_DIFF_FRACTION: f64 = 0.001;

// Lavapipe (CI's software Vulkan) segfaults intermittently when test threads create and drop
// wgpu instances and devices at the same time, so every test holds this for its GPU work.
static GPU: Mutex<()> = Mutex::new(());

fn gpu() -> MutexGuard<'static, ()> {
    GPU.lock().unwrap_or_else(PoisonError::into_inner)
}

fn render_scene(snap: &Snapshot, view: &ViewState, now_s: f64) -> Vec<u8> {
    render_review(snap, view, now_s, None)
}

fn render_review(
    snap: &Snapshot,
    view: &ViewState,
    now_s: f64,
    review: Option<&LoadedReview>,
) -> Vec<u8> {
    let scene = build_scene(&SceneInput {
        snap,
        view,
        viewport: (W as f32, H as f32),
        now_s,
        palette: PaletteKind::Matte,
        reduced_motion: false,
        review,
    });
    let bg = palette(PaletteKind::Matte).bg;
    render_offscreen(&scene.list, W, H, 1.0, bg).expect("offscreen render")
}

fn golden_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/goldens")
        .join(format!("{name}.png"))
}

fn write_png(path: &PathBuf, rgba: &[u8], w: u32, h: u32) {
    let file = std::fs::File::create(path).expect("create png");
    let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w, h);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut wr = enc.write_header().expect("png header");
    wr.write_image_data(rgba).expect("png data");
}

fn read_png(path: &PathBuf) -> (Vec<u8>, u32, u32) {
    let file = std::fs::File::open(path)
        .unwrap_or_else(|e| panic!("{}: {e} (bless with PELHAIM_BLESS=1)", path.display()));
    let mut dec = png::Decoder::new(std::io::BufReader::new(file));
    dec.set_transformations(png::Transformations::EXPAND);
    let mut rd = dec.read_info().expect("png info");
    let mut buf = vec![0; rd.output_buffer_size().expect("png size")];
    let info = rd.next_frame(&mut buf).expect("png frame");
    assert_eq!(
        (info.color_type, info.bit_depth),
        (png::ColorType::Rgba, png::BitDepth::Eight)
    );
    buf.truncate(info.buffer_size());
    (buf, info.width, info.height)
}

fn check_golden(name: &str, actual: &[u8]) {
    let path = golden_path(name);
    if std::env::var_os("PELHAIM_BLESS").is_some_and(|v| v == "1") {
        write_png(&path, actual, W, H);
        return;
    }
    let (want, w, h) = read_png(&path);
    assert_eq!((w, h), (W, H), "{name}: golden size");
    let differing = want
        .as_chunks::<4>()
        .0
        .iter()
        .zip(actual.as_chunks::<4>().0)
        .filter(|(a, b)| {
            a.iter()
                .zip(b.iter())
                .any(|(x, y)| x.abs_diff(*y) > CHANNEL_TOL)
        })
        .count();
    let total = (W * H) as usize;
    if differing as f64 > total as f64 * MAX_DIFF_FRACTION {
        let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-actual.png"));
        write_png(&out, actual, W, H);
        panic!(
            "{name}: {differing} of {total} pixels differ by more than {CHANNEL_TOL}; actual written to {}",
            out.display()
        );
    }
}

#[test]
fn adapter_is_reported() {
    let _gpu = gpu();
    let info = adapter_info().expect("an adapter");
    assert!(info.ends_with(')') && info.contains(" ("), "{info}");
    eprintln!("adapter: {info}");
}

#[test]
fn work_colour_is_exact() {
    let _gpu = gpu();
    let p = palette(PaletteKind::Matte);
    let dl = DisplayList {
        prims: vec![Prim::Rect {
            r: R {
                x: 0.0,
                y: 0.0,
                w: 64.0,
                h: 64.0,
            },
            color: p.work,
            aa: true,
        }],
    };
    let px = render_offscreen(&dl, 64, 64, 1.0, p.bg).expect("offscreen render");
    let i = (32 * 64 + 32) * 4;
    let centre = &px[i..i + 4];
    for (got, want) in centre.iter().zip([0x76u8, 0xA9, 0x6F, 255]) {
        assert!(got.abs_diff(want) <= 1, "centre {centre:02X?}");
    }
}

#[test]
fn board_golden() {
    let _gpu = gpu();
    let px = render_scene(&sample_board(), &ViewState::default(), 0.0);
    check_golden("board", &px);
}

#[test]
fn alert_golden() {
    let _gpu = gpu();
    let view = ViewState {
        popup: Some(PopupState::new(AlertId("q:claude:S1:toolu_q".into()))),
        ..ViewState::default()
    };
    let px = render_scene(&sample_board(), &view, 0.0);
    check_golden("alert", &px);
}

#[test]
fn inset_golden() {
    let _gpu = gpu();
    let mut snap = sample_board();
    let train = TrainId(7);
    let t = snap.trains.get_mut(&train).expect("train 7");
    t.cwd = Some("/Users/me/Developer/safeascent".into());
    t.tail = (0..12).map(|i| format!("tail line {i}")).collect();
    let view = ViewState {
        inset: Some(InsetState {
            train,
            opened_s: 0.0,
        }),
        ..ViewState::default()
    };
    // Past the inset's open animation, so the golden shows it settled.
    let px = render_scene(&snap, &view, 1.0);
    check_golden("inset", &px);
}

#[test]
fn console_golden() {
    let _gpu = gpu();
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
        radio_log_open: true,
        console_focused: true,
        ..ViewState::default()
    };
    view.console.insert("/goto eth");
    view.console.preedit = Some("ica".into());
    let px = render_scene(&sample_board(), &view, 0.0);
    check_golden("console", &px);
}

/// M3a: a launched train's inset with Message / Redirect, two queued messages, and the
/// console addressed to the train for a redirect.
#[test]
fn inset_launched_golden() {
    let _gpu = gpu();
    let mut snap = sample_board();
    let train = TrainId(7);
    let t = snap.trains.get_mut(&train).expect("train 7");
    t.runtime = RuntimeRef::LaunchedClaude {
        session_id: "S".into(),
    };
    t.state = TrainState::Working;
    snap.queued = vec![
        QueuedMessage {
            id: 1,
            train,
            text: "also update the README".into(),
            at: snap.now,
            redirect: false,
        },
        QueuedMessage {
            id: 2,
            train,
            text: "run the tests before anything else".into(),
            at: snap.now,
            redirect: true,
        },
    ];
    let mut view = ViewState {
        inset: Some(InsetState {
            train,
            opened_s: 0.0,
        }),
        compose: Some(Compose {
            train,
            redirect: true,
        }),
        console_focused: true,
        ..ViewState::default()
    };
    view.console.insert("stop and fix the failing test");
    let px = render_scene(&snap, &view, 1.0);
    check_golden("inset_launched", &px);
}

/// M3a: the reply log scrolled back, with a running planner on DISPATCH.
#[test]
fn reply_log_golden() {
    let _gpu = gpu();
    let mut snap = sample_board();
    snap.planning = vec![Planning {
        id: 1,
        project: "safeascent".into(),
        goal: "Add the Stage C3 register".into(),
        revising: false,
    }];
    let mut view = ViewState {
        radio_log: (0..60)
            .map(|i| CardRow {
                mark: if i % 7 == 0 { Mark::Done } else { Mark::Plain },
                text: format!("reply row {i}"),
            })
            .collect(),
        radio_log_open: true,
        radio_log_back: 5,
        ..ViewState::default()
    };
    view.radio_log.push(CardRow {
        mark: Mark::Pending,
        text: "… planning safeascent: Add the Stage C3 register".into(),
    });
    let px = render_scene(&snap, &view, 0.0);
    check_golden("reply_log", &px);
}

/// M3a: the command palette's train picker, filtered.
#[test]
fn palette_golden() {
    let _gpu = gpu();
    let mut snap = sample_board();
    snap.launch_enabled = true;
    for id in [TrainId(7), TrainId(8)] {
        if let Some(t) = snap.trains.get_mut(&id) {
            t.runtime = RuntimeRef::LaunchedClaude {
                session_id: format!("S{}", id.0),
            };
            t.state = TrainState::Working;
        }
    }
    let view = ViewState {
        cmd_palette: Some(PaletteState {
            stage: Stage::Train(TrainAct::Message),
            filter: "14".into(),
            highlighted: 0,
            ..PaletteState::default()
        }),
        ..ViewState::default()
    };
    let px = render_scene(&snap, &view, 0.0);
    check_golden("palette", &px);
}

/// M3a: the palette's first page of actions, in launch mode.
#[test]
fn palette_actions_golden() {
    let _gpu = gpu();
    let mut snap = sample_board();
    snap.launch_enabled = true;
    let view = ViewState {
        cmd_palette: Some(PaletteState {
            highlighted: 1,
            ..PaletteState::default()
        }),
        ..ViewState::default()
    };
    let px = render_scene(&snap, &view, 0.0);
    check_golden("palette_actions", &px);
}

/// Review finding B (2026-12-21): the pull-request approval shows the public title and the
/// body, paged.
#[test]
fn pr_approval_golden() {
    let _gpu = gpu();
    let mut snap = sample_board();
    let mut a = snap.alerts[0].clone();
    a.id = AlertId("git:1:a".into());
    a.state = pelhaim_core::AlertState::Open;
    a.answerable = true;
    a.kind = pelhaim_core::AlertKind::GitApproval {
        prs: vec![pelhaim_core::PrSpec {
            branch: "pelhaim/safeascent/a-1423".into(),
            base: "main".into(),
            title: "safeascent: Add the Stage C3 register".into(),
            body: format!(
                "Build the register of paid weather pulls.\n\nSummary: Added the register, cc \u{FF20}someone. {}\n\nChecks:\n- `cargo test --workspace`: passed\n\n🤖 Opened by pelhaim after owner approval.",
                "Details of the change. ".repeat(30)
            ),
            commits: vec![
                "abc1234 Add the C3 register table".into(),
                "def5678 Test the register".into(),
            ],
            diffstat: " 3 files changed, 120 insertions(+), 4 deletions(-)".into(),
            head: String::new(),
            push_url: "git@github.com:demo/safeascent.git".into(),
            open_pr: String::new(),
        }],
    };
    snap.alerts.push(a);
    let view = ViewState {
        popup: Some(PopupState::new(AlertId("git:1:a".into()))),
        ..ViewState::default()
    };
    let px = render_scene(&snap, &view, 0.0);
    check_golden("pr_approval", &px);
}

fn text_prim(x: f32, y: f32, w: f32, text: &str, color: pelhaim_board::Rgba) -> Prim {
    Prim::Text {
        r: R { x, y, w, h: 20.0 },
        text: text.into(),
        style: TextStyle {
            size: 15.0,
            color,
            mono: true,
        },
    }
}

/// M3b: normal lettering from the bundled font only (ASCII and Latin-1, since fallback fonts
/// are live-app only), diff-style `+` / `−` lines, and text cut by a clip.
#[test]
fn text_sample_golden() {
    let _gpu = gpu();
    let p = palette(PaletteKind::Matte);
    let mut prims = vec![Prim::Rect {
        r: R {
            x: 80.0,
            y: 80.0,
            w: 900.0,
            h: 300.0,
        },
        color: p.frame_navy,
        aa: false,
    }];
    let lines = [
        ("REVIEW 1148 pelhaim · text layer", p.label),
        (
            "fn main() { println!(\"hello, {}\", 42); } // ASCII",
            p.label,
        ),
        ("+ added line: the quick brown fox", p.work),
        ("− removed line: jumps over the lazy dog", p.fail),
        (
            "  context: Ça va? Müller, Øresund, señor, naïve façade",
            p.label,
        ),
        ("+12 −3 in 4 files", p.label),
    ];
    for (i, (t, c)) in lines.iter().enumerate() {
        prims.push(text_prim(100.0, 100.0 + i as f32 * 24.0, 860.0, t, *c));
    }
    prims.push(Prim::Clip(R {
        x: 100.0,
        y: 260.0,
        w: 200.0,
        h: 100.0,
    }));
    prims.push(text_prim(
        100.0,
        260.0,
        860.0,
        "this line is cut by its clip at 200 units",
        p.label,
    ));
    prims.push(Prim::Unclip);
    let dl = DisplayList { prims };
    let px = render_offscreen(&dl, W, H, 1.0, p.bg).expect("offscreen render");
    check_golden("text_sample", &px);
}

fn region_is(px: &[u8], w: u32, r: [u32; 4], want: [u8; 4]) -> Result<(), String> {
    for y in r[1]..r[3] {
        for x in r[0]..r[2] {
            let i = ((y * w + x) * 4) as usize;
            let got = &px[i..i + 4];
            if got.iter().zip(want).any(|(g, w)| g.abs_diff(w) > 1) {
                return Err(format!("({x},{y}) is {got:02X?}, want {want:02X?}"));
            }
        }
    }
    Ok(())
}

/// Draw order (review focus 5): text drawn before an opaque popup never shows through it,
/// and text is cut at its clip by glyphon's per-area bounds.
#[test]
fn text_under_popup_is_hidden() {
    let _gpu = gpu();
    let p = palette(PaletteKind::Matte);
    let [r, g, b, _] = p.frame_white.0;
    let white = [r, g, b, 255];
    let [r, g, b, _] = p.bg.0;
    let bg = [r, g, b, 255];
    let line = "MMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMMM";
    let dl = DisplayList {
        prims: vec![
            text_prim(10.0, 10.0, 380.0, line, p.label),
            Prim::Rect {
                r: R {
                    x: 0.0,
                    y: 0.0,
                    w: 200.0,
                    h: 60.0,
                },
                color: p.frame_white,
                aa: false,
            },
            Prim::Clip(R {
                x: 0.0,
                y: 100.0,
                w: 100.0,
                h: 40.0,
            }),
            text_prim(10.0, 110.0, 380.0, line, p.label),
            Prim::Unclip,
        ],
    };
    let px = render_offscreen(&dl, 400, 200, 1.0, p.bg).expect("offscreen render");
    region_is(&px, 400, [0, 0, 200, 60], white).expect("popup covers the text");
    region_is(&px, 400, [10, 10, 390, 30], bg).expect_err("text right of the popup is drawn");
    region_is(&px, 400, [100, 100, 400, 140], bg).expect("text past its clip is cut");
    region_is(&px, 400, [10, 110, 100, 130], bg).expect_err("text inside its clip is drawn");
}

fn review_view(station: pelhaim_core::StationId, tab: ReviewTab) -> ViewState {
    ViewState {
        review: Some(ReviewView {
            station,
            tab,
            file: 0,
            scroll: 0,
            restore: None,
            missing: None,
        }),
        ..ViewState::default()
    }
}

fn planned_review(snap: &Snapshot, station: pelhaim_core::StationId) -> LoadedReview {
    let (plan, step) = snap.stations[&station].plan.clone().expect("planned");
    let mut decision = snap.decisions_recent.first().cloned();
    if let Some(d) = decision.as_mut() {
        d.plan_step = Some((plan, step.clone()));
    }
    LoadedReview {
        review: sample_review(plan, &step, 1),
        decisions: decision.into_iter().collect(),
    }
}

/// M3b: the review modal on a stop awaiting sign-off, Summary tab, with its sign-off buttons.
#[test]
fn review_summary_golden() {
    let _gpu = gpu();
    let (e, _, c, _) = review_board();
    let snap = e.snapshot();
    let l = planned_review(&snap, c);
    let px = render_review(&snap, &review_view(c, ReviewTab::Summary), 0.0, Some(&l));
    check_golden("review_summary", &px);
}

#[test]
fn review_changes_golden() {
    let _gpu = gpu();
    let (e, _, c, _) = review_board();
    let snap = e.snapshot();
    let mut l = planned_review(&snap, c);
    l.review.uncommitted = Some(2);
    let px = render_review(&snap, &review_view(c, ReviewTab::Changes), 0.0, Some(&l));
    check_golden("review_changes", &px);
}

/// An observed stop's History: its commits under the spec's approximate label, no diff.
#[test]
fn review_history_observed_golden() {
    let _gpu = gpu();
    let snap = sample_board();
    let st = snap
        .stations
        .values()
        .find(|s| s.plan.is_none() && pelhaim_board::reviewable(&snap, s.id))
        .expect("a closed observed stop")
        .id;
    let mut review = sample_review(pelhaim_core::PlanId(0), "", 0);
    review.key = ReviewKey::Observed {
        repo_dir: "/work/ethica".into(),
        from: review.started,
        to: review.closed.expect("closed"),
        branch_scope: BranchScope::Head,
    };
    review.approximate = true;
    review.files.clear();
    review.checks.clear();
    review.summary.clear();
    review.notes = None;
    let l = LoadedReview {
        review,
        decisions: Vec::new(),
    };
    let px = render_review(&snap, &review_view(st, ReviewTab::History), 0.0, Some(&l));
    check_golden("review_history_observed", &px);
}

/// M3b: a planned stop's arrival card, in the pixel font beside the stop.
#[test]
fn arrival_card_golden() {
    let _gpu = gpu();
    let (mut e, ..) = review_board();
    let b = e
        .snapshot()
        .stations
        .values()
        .find(|s| s.plan.as_ref().is_some_and(|(_, id)| id == "b"))
        .expect("step b")
        .id;
    pelhaim_core::testkit::finish_station_with(
        &mut e,
        b,
        pelhaim_core::testkit::ts("2026-11-23T10:45:00Z"),
        "Parser built.",
    );
    let mut snap = e.snapshot();
    snap.stations.get_mut(&b).expect("b").review = Some(pelhaim_core::review::ReviewBrief {
        files: 4,
        added: 12,
        removed: 3,
    });
    let view = ViewState {
        arrivals: vec![pelhaim_board::ArrivalCard {
            station: b,
            at_s: 0.0,
        }],
        ..ViewState::default()
    };
    let px = render_scene(&snap, &view, 1.0);
    check_golden("arrival_card", &px);
}

// M3c: the train view, full screen in normal lettering, and the saved-conversations picker.

/// Ethica's working agent, launched, with a checklist, a current tool and a queued message.
fn train_view_board(launched: bool) -> Snapshot {
    use pelhaim_core::conversation::{Checklist, ChecklistItem, ChecklistState};
    let mut snap = sample_board();
    let t = snap.trains.get_mut(&TrainId(2)).expect("ethica's agent");
    if launched {
        t.runtime = RuntimeRef::LaunchedClaude {
            session_id: "a1".into(),
        };
        t.state = TrainState::Working;
    }
    t.checklist = Some(Checklist {
        items: [
            ("read the corpus", ChecklistState::Done),
            ("score each scenario", ChecklistState::Active),
            ("write up the pilot", ChecklistState::Pending),
        ]
        .into_iter()
        .map(|(text, state)| ChecklistItem {
            text: text.into(),
            state,
        })
        .collect(),
    });
    t.current_tool = Some("Read scenarios/pilot.toml".into());
    if launched {
        snap.queued.push(QueuedMessage {
            id: 1,
            train: TrainId(2),
            text: "also note the seed".into(),
            at: pelhaim_core::testkit::ts("2026-11-23T14:29:00Z"),
            redirect: false,
        });
    }
    snap
}

fn conversation(snap: &Snapshot) -> pelhaim_core::conversation::ConvStatus {
    use pelhaim_core::conversation::{
        ConvFile, ConvKind, ConvRow, ConvStatus, LoadedConversation, RowKind,
    };
    let at = pelhaim_core::testkit::ts("2026-11-23T14:00:00Z");
    let row = |kind, text: &str, fold: Option<&str>| {
        std::sync::Arc::new(ConvRow {
            at,
            kind,
            text: text.into(),
            fold: fold.map(str::to_owned),
        })
    };
    ConvStatus::Ready(std::sync::Arc::new(LoadedConversation {
        file: ConvFile {
            key: snap.trains[&TrainId(2)].session.clone(),
            project: "ethica".into(),
            kind: ConvKind::Launched,
            tool: Some(pelhaim_core::Tool::Claude),
            bytes: 4096,
            first_at: at,
            last_at: at,
        },
        rows: vec![
            row(
                RowKind::Owner,
                "Score the pilot scenarios, six seeds.",
                None,
            ),
            row(
                RowKind::Agent,
                "I'll read the corpus first, then score each scenario against the rubric and write the results up.",
                None,
            ),
            row(RowKind::ToolCall, "Read scenarios/pilot.toml", None),
            row(
                RowKind::ToolResult,
                "48 lines",
                Some("[[scenario]]\nid = \"s1\"\nseeds = 6\n[[scenario]]\nid = \"s2\""),
            ),
            row(
                RowKind::Agent,
                "Two scenarios, six seeds each. Scoring now.",
                None,
            ),
            row(
                RowKind::Marker,
                "(session file replaced; saved again from its start)",
                None,
            ),
        ],
        earlier: true,
        earlier_records: 212,
        trimmed: 0,
        load: 1,
        decisions: vec![pelhaim_core::Decision {
            id: pelhaim_core::DecisionId(1),
            project: "ethica".into(),
            date: at.date_naive(),
            title: "Corpus: synthetic".into(),
            why: "Real transcripts stay out of the pilot.".into(),
            who: pelhaim_core::Who::Owner,
            origin: pelhaim_core::Origin::Local,
            source_alert: None,
            written_to_md: true,
            project_name: None,
            plan_step: None,
            session: None,
        }],
    }))
}

fn train_view_state(snap: &Snapshot, open_rows: bool) -> ViewState {
    let mut view = ViewState::default();
    pelhaim_board::open_train_view(
        &mut view,
        snap,
        pelhaim_core::conversation::ConvTarget::Train(TrainId(2)),
    );
    if open_rows {
        let tv = view.train_view.as_mut().unwrap();
        tv.row = Some(3);
        tv.opened = vec![3];
    }
    pelhaim_board::clamp_train_view(&mut view, snap, conversation(snap), (W as f32, H as f32));
    view
}

#[test]
fn train_view_launched_golden() {
    let _gpu = gpu();
    let snap = train_view_board(true);
    let px = render_scene(&snap, &train_view_state(&snap, false), 0.0);
    check_golden("train_view_launched", &px);
}

#[test]
fn train_view_observed_golden() {
    let _gpu = gpu();
    let snap = train_view_board(false);
    let px = render_scene(&snap, &train_view_state(&snap, false), 0.0);
    check_golden("train_view_observed", &px);
}

#[test]
fn train_view_folded_open_golden() {
    let _gpu = gpu();
    let snap = train_view_board(true);
    let px = render_scene(&snap, &train_view_state(&snap, true), 0.0);
    check_golden("train_view_folded_open", &px);
}

#[test]
fn saved_conversations_picker_golden() {
    use pelhaim_core::conversation::{ConvFile, ConvKind, SavedConversation};
    let _gpu = gpu();
    let snap = sample_board();
    let at = |d: &str| pelhaim_core::testkit::ts(&format!("2026-11-{d}T12:00:00Z"));
    let saved: Vec<SavedConversation> = [
        (
            "claude:P1",
            "22",
            Some("Score the pilot scenarios, six seeds, and write it up"),
        ),
        ("codex:P2", "20", Some("Draft the rubric")),
        ("claude:P3", "18", None),
    ]
    .into_iter()
    .map(|(k, d, first)| SavedConversation {
        file: ConvFile {
            key: pelhaim_core::SessionKey(k.into()),
            project: "ethica".into(),
            kind: ConvKind::Observed,
            tool: Some(if k.starts_with("codex") {
                pelhaim_core::Tool::Codex
            } else {
                pelhaim_core::Tool::Claude
            }),
            bytes: 1000,
            first_at: at(d),
            last_at: at(d),
        },
        first: first.map(str::to_owned),
    })
    .collect();
    let view = ViewState {
        cmd_palette: Some(PaletteState {
            stage: Stage::Saved("ethica".into()),
            saved: std::sync::Arc::new(saved),
            ..PaletteState::default()
        }),
        ..ViewState::default()
    };
    let px = render_scene(&snap, &view, 0.0);
    check_golden("saved_conversations_picker", &px);
}
