//! M3c: the full-screen train view (spec §8.2): opening it, its panels, keys and talk box.

use std::sync::Arc;

use pelhaim_board::scene::train_view::{
    FORGET_ASK, NO_DECISIONS, NOTHING_SAVED, OBSERVED, PANELS, SAVED_READ_ONLY, waiting_strip,
};
use pelhaim_board::{
    A11yRole, Compose, Hit, InsetAction, InsetState, Layout, Mods, PaletteKind, Panel, Prim, Scene,
    SceneInput, TvAct, UiAction, UiInput, UiKey, ViewState, a11y_tree_with, board_layout,
    build_scene, clamp_train_view, on_input,
};
use pelhaim_core::conversation::{
    Checklist, ChecklistItem, ChecklistState, ConvFile, ConvKind, ConvRow, ConvStatus, ConvTarget,
    LoadedConversation, RowKind, SavedConversation,
};
use pelhaim_core::testkit::{sample_board, ts};
use pelhaim_core::{
    AlertId, Command, Decision, DecisionId, Origin, QueuedMessage, RuntimeRef, SessionKey,
    Snapshot, Tool, TrainId, TrainState, Who,
};

const VP: (f32, f32) = (1600.0, 900.0);
/// Ethica's line train: its working subagent.
const T: TrainId = TrainId(2);
/// SafeAscent's S1, waiting on a question.
const S1: TrainId = TrainId(7);
const QUESTION: &str = "q:claude:S1:toolu_q";

fn row(kind: RowKind, text: &str, fold: Option<&str>) -> Arc<ConvRow> {
    Arc::new(ConvRow {
        at: ts("2026-11-23T14:00:00Z"),
        kind,
        text: text.into(),
        fold: fold.map(str::to_owned),
    })
}

fn file(key: &SessionKey) -> ConvFile {
    ConvFile {
        key: key.clone(),
        project: "ethica".into(),
        kind: ConvKind::Launched,
        tool: Some(Tool::Claude),
        bytes: 100,
        first_at: ts("2026-11-23T13:31:00Z"),
        last_at: ts("2026-11-23T14:28:00Z"),
    }
}

fn decision() -> Decision {
    Decision {
        id: DecisionId(9),
        project: "ethica".into(),
        date: chrono::NaiveDate::from_ymd_opt(2026, 11, 23).unwrap(),
        title: "Corpus: synthetic".into(),
        why: "Which corpus?".into(),
        who: Who::Owner,
        origin: Origin::Local,
        source_alert: None,
        written_to_md: false,
        project_name: None,
        plan_step: None,
        session: None,
    }
}

fn loaded(snap: &Snapshot) -> ConvStatus {
    let key = snap.trains[&T].session.clone();
    ConvStatus::Ready(Arc::new(LoadedConversation {
        file: file(&key),
        rows: vec![
            row(RowKind::Owner, "fix the parser", None),
            row(RowKind::Agent, "Looking at it.\nSecond line.", None),
            row(RowKind::ToolCall, "Read src/main.rs", None),
            row(
                RowKind::ToolResult,
                "42 lines",
                Some("fn main() {}\nfn parse() {}"),
            ),
            row(RowKind::Agent, "Done.", None),
        ],
        earlier: false,
        earlier_records: 0,
        trimmed: 0,
        load: 1,
        decisions: vec![decision()],
    }))
}

/// A launched, working ethica agent with a checklist and a current tool.
fn board() -> Snapshot {
    let mut snap = sample_board();
    let t = snap.trains.get_mut(&T).unwrap();
    t.runtime = RuntimeRef::LaunchedClaude {
        session_id: "a1".into(),
    };
    t.state = TrainState::Working;
    t.checklist = Some(Checklist {
        items: vec![
            ChecklistItem {
                text: "read the corpus".into(),
                state: ChecklistState::Done,
            },
            ChecklistItem {
                text: "score it".into(),
                state: ChecklistState::Active,
            },
            ChecklistItem {
                text: "write up".into(),
                state: ChecklistState::Pending,
            },
        ],
    });
    t.current_tool = Some("Read src/main.rs".into());
    snap
}

struct Rig {
    snap: Snapshot,
    view: ViewState,
    status: ConvStatus,
}

impl Rig {
    fn new(snap: Snapshot) -> Rig {
        let status = loaded(&snap);
        Rig {
            snap,
            view: ViewState::default(),
            status,
        }
    }

    fn opened() -> Rig {
        let mut r = Rig::new(board());
        r.click(Hit::Train(T), true);
        assert!(r.view.train_view.is_some());
        r
    }

    fn clamp(&mut self) {
        clamp_train_view(&mut self.view, &self.snap, self.status.clone(), VP);
    }

    fn scene(&mut self) -> Scene {
        self.clamp();
        build_scene(&SceneInput {
            snap: &self.snap,
            view: &self.view,
            viewport: VP,
            now_s: 0.0,
            palette: PaletteKind::Matte,
            reduced_motion: false,
            review: None,
        })
    }

    fn send(&mut self, ev: UiInput) -> Vec<UiAction> {
        let s = self.scene();
        let l: Layout = board_layout(&self.snap, VP.0);
        let out = on_input(&mut self.view, &s, &self.snap, &l, VP, 5.0, ev);
        self.clamp();
        out
    }

    fn key(&mut self, k: UiKey) -> Vec<UiAction> {
        self.send(UiInput::Key(k, Mods::default()))
    }

    fn cmd(&mut self, k: UiKey) -> Vec<UiAction> {
        self.send(UiInput::Key(
            k,
            Mods {
                cmd: true,
                shift: false,
            },
        ))
    }

    fn click(&mut self, h: Hit, double: bool) -> Vec<UiAction> {
        let s = self.scene();
        let (x, y) = hit_point(&s, &h);
        self.send(UiInput::Click { x, y, double })
    }

    fn texts(&mut self) -> Vec<String> {
        texts(&self.scene())
    }

    fn tv(&self) -> &pelhaim_board::TrainView {
        self.view.train_view.as_ref().expect("the train view")
    }
}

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

fn text_y(s: &Scene, want: &str) -> f32 {
    s.list
        .prims
        .iter()
        .find_map(|p| match p {
            Prim::Text { r, text, .. } if text == want => Some(r.y),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no text {want}"))
}

#[test]
fn double_click_train_opens_train_view() {
    let mut r = Rig::new(board());
    r.click(Hit::Train(T), true);
    assert_eq!(r.tv().target, ConvTarget::Train(T));
    assert_eq!(r.view.selected, Some(T));
    let t = r.texts();
    assert!(
        t.iter()
            .any(|s| s.starts_with("TRAIN ") && s.contains("ETHICA")),
        "{t:?}"
    );
    for name in PANELS {
        assert!(t.iter().any(|s| s == name), "panel {name}");
    }
}

#[test]
fn single_click_still_selects() {
    let mut r = Rig::new(board());
    r.click(Hit::Train(T), false);
    assert_eq!(r.view.selected, Some(T));
    assert!(r.view.train_view.is_none() && r.view.inset.is_none());
    r.click(Hit::Train(S1), false);
    assert!(r.view.train_view.is_none());
    assert_eq!(
        r.view.popup.as_ref().map(|p| p.alert.0.as_str()),
        Some(QUESTION),
        "a waiting train's single click still opens its alert"
    );
}

fn inset_rig() -> Rig {
    let mut r = Rig::new(board());
    r.view.selected = Some(T);
    r.view.inset = Some(InsetState {
        train: T,
        opened_s: 0.0,
    });
    r
}

#[test]
fn v_in_inset_opens_train_view() {
    let mut r = inset_rig();
    r.key(UiKey::Char('v'));
    assert_eq!(r.tv().target, ConvTarget::Train(T));
    assert!(
        r.view.inset.is_none(),
        "the inset is set aside under the view"
    );

    let mut r = inset_rig();
    r.click(Hit::InsetAction(InsetAction::TrainView), false);
    assert_eq!(r.tv().target, ConvTarget::Train(T));
}

#[test]
fn enter_with_inset_open_opens_train_view() {
    let mut r = Rig::new(board());
    r.view.selected = Some(T);
    r.key(UiKey::Enter);
    assert_eq!(r.view.inset.as_ref().map(|i| i.train), Some(T));
    assert!(r.view.train_view.is_none());
    r.key(UiKey::Enter);
    assert_eq!(r.tv().target, ConvTarget::Train(T));
}

#[test]
fn esc_closes_topmost_first() {
    // The palette, an alert popup and a review, each above the last.
    let mut r = Rig::opened();
    let stop = reviewable_stop(&r.snap);
    r.click(Hit::Station(stop), false);
    assert!(r.view.review.is_some());
    r.view.popup = Some(pelhaim_board::PopupState::new(AlertId(QUESTION.into())));
    r.cmd(UiKey::Char('k'));
    assert!(r.view.cmd_palette.is_some());
    r.key(UiKey::Esc);
    assert!(r.view.cmd_palette.is_none() && r.view.popup.is_some());
    r.key(UiKey::Esc);
    assert!(r.view.popup.is_none() && r.view.review.is_some());
    r.key(UiKey::Esc);
    assert!(r.view.review.is_none() && r.view.train_view.is_some());

    // Then the forget question, an opened row and focus in talk, in that order. Asking to
    // forget takes focus from talk, so the question and talk are never open together.
    let mut r = Rig::opened();
    r.key(UiKey::Up);
    r.key(UiKey::Up);
    r.key(UiKey::Enter);
    assert_eq!(r.tv().opened, [3]);
    r.click(Hit::TrainViewAct(TvAct::Forget), false);
    assert!(r.tv().confirm_forget);
    r.key(UiKey::Esc);
    assert!(!r.tv().confirm_forget && r.tv().opened == [3]);
    r.key(UiKey::Char('m'));
    r.send(UiInput::Text("half a thought".into()));
    assert!(r.view.console_focused);
    r.key(UiKey::Esc);
    assert!(r.tv().opened.is_empty() && r.view.console_focused);
    r.key(UiKey::Esc);
    assert!(!r.view.console_focused && r.view.train_view.is_some());
    assert_eq!(r.view.console.text(), "half a thought", "text kept");
    r.key(UiKey::Esc);
    assert!(r.view.train_view.is_none());
}

fn reviewable_stop(snap: &Snapshot) -> pelhaim_core::StationId {
    let track = snap.trains[&T].track;
    *snap.tracks[&track]
        .stations
        .iter()
        .find(|s| pelhaim_board::reviewable(snap, **s))
        .expect("a closed stop")
}

#[test]
fn esc_restores_board_state() {
    let mut r = inset_rig();
    r.view.k = 1.7;
    r.view.ox = -120.0;
    r.view.oy = 40.0;
    r.view.inset_agent = Some(T);
    let before = r.view.clone();
    r.key(UiKey::Enter);
    assert!(r.view.train_view.is_some());
    r.key(UiKey::Esc);
    assert_eq!(
        r.view, before,
        "selection, inset and camera exactly as they were"
    );
}

#[test]
fn conversation_newest_at_bottom() {
    let mut r = Rig::opened();
    let s = r.scene();
    assert!(text_y(&s, "▸ fix the parser") < text_y(&s, "Looking at it."));
    assert!(text_y(&s, "Second line.") < text_y(&s, "Done."));
    assert!(text_y(&s, "· Read src/main.rs") < text_y(&s, "  42 lines ▸"));
}

#[test]
fn folded_row_opens_on_enter_and_click() {
    let mut r = Rig::opened();
    assert!(!r.texts().iter().any(|t| t.contains("fn parse()")));
    r.key(UiKey::Up);
    r.key(UiKey::Up);
    assert_eq!(r.tv().row, Some(3));
    r.key(UiKey::Enter);
    let t = r.texts();
    assert!(t.iter().any(|s| s == "  42 lines ▾"), "{t:?}");
    assert!(t.iter().any(|s| s == "    fn parse() {}"));
    r.key(UiKey::Enter);
    assert!(!r.texts().iter().any(|t| t.contains("fn parse()")));
    // A click selects; a click on the selected row opens it.
    r.key(UiKey::End);
    r.click(Hit::TrainViewRow(3), false);
    assert!(r.tv().opened.is_empty());
    r.click(Hit::TrainViewRow(3), false);
    assert_eq!(r.tv().opened, [3]);
    // Owner and agent text are never folded: Enter on them does nothing.
    r.key(UiKey::Down);
    r.key(UiKey::Enter);
    assert_eq!(r.tv().opened, [3]);
    r.key(UiKey::Char('f'));
    assert!(r.tv().all_open);
}

fn many(snap: &Snapshot, n: usize) -> ConvStatus {
    let ConvStatus::Ready(l) = loaded(snap) else {
        unreachable!()
    };
    let mut l = (*l).clone();
    l.rows = (0..n)
        .map(|i| row(RowKind::Agent, &format!("row {i}"), None))
        .collect();
    ConvStatus::Ready(Arc::new(l))
}

#[test]
fn pinned_to_bottom_only_when_at_bottom() {
    let mut r = Rig::opened();
    r.status = many(&r.snap, 100);
    assert!(r.texts().iter().any(|t| t == "row 99"));
    r.status = many(&r.snap, 105);
    let t = r.texts();
    assert!(t.iter().any(|s| s == "row 104"), "pinned: the newest shows");
    assert_eq!(r.tv().back, 0);
    r.key(UiKey::PageUp);
    let top_before: Vec<String> = r.texts();
    assert!(!top_before.iter().any(|s| s == "row 104"));
    r.status = many(&r.snap, 110);
    let after = r.texts();
    assert!(
        !after.iter().any(|s| s == "row 109"),
        "scrolled up: stays put"
    );
    let rows = |t: &[String]| -> Vec<String> {
        t.iter()
            .filter(|s| s.starts_with("row "))
            .cloned()
            .collect()
    };
    assert_eq!(rows(&top_before), rows(&after));
    r.key(UiKey::End);
    assert!(r.texts().iter().any(|s| s == "row 109"));
}

#[test]
fn progress_shows_checklist_and_current_tool() {
    let mut r = Rig::opened();
    let t = r.texts();
    for want in [
        "✓ read the corpus",
        "▸ score it",
        "□ write up",
        "now: Read src/main.rs",
        "✓ scenarios",
    ] {
        assert!(t.iter().any(|s| s == want), "{want}: {t:?}");
    }
}

#[test]
fn click_stop_in_progress_opens_review_above() {
    let mut r = Rig::opened();
    let stop = reviewable_stop(&r.snap);
    r.click(Hit::Station(stop), false);
    assert_eq!(r.view.review.as_ref().map(|rv| rv.station), Some(stop));
    assert!(
        r.view.train_view.is_some(),
        "the view stays under the review"
    );
    let s = r.scene();
    let pos = |prefix: &str| {
        texts(&s)
            .iter()
            .position(|t| t.starts_with(prefix))
            .unwrap_or_else(|| panic!("{prefix}"))
    };
    assert!(
        pos("TRAIN ") < pos("REVIEW "),
        "the review draws above the view"
    );
    r.key(UiKey::Esc);
    assert!(r.view.review.is_none() && r.view.train_view.is_some());
    // From the keyboard too: progress, then Enter on the selected stop.
    r.key(UiKey::Left);
    r.key(UiKey::Enter);
    assert!(r.view.review.is_some());
}

fn with_own_alert(mut snap: Snapshot) -> Snapshot {
    let mut a = snap
        .alerts
        .iter()
        .find(|a| a.id.0 == QUESTION)
        .unwrap()
        .clone();
    a.id = AlertId("q:own".into());
    a.train = Some(T);
    snap.alerts.push(a);
    snap
}

#[test]
fn decisions_panel_lists_train_decisions_and_alerts() {
    let mut r = Rig::new(with_own_alert(board()));
    r.view.shown.insert(AlertId("q:own".into()));
    r.click(Hit::Train(T), true);
    let t = r.texts();
    assert!(t.iter().any(|s| s == "▲ Question: Proceed to C1?"), "{t:?}");
    assert!(t.iter().any(|s| s == "2026-11-23 Corpus: synthetic"));
    assert!(t.iter().any(|s| s == "  Which corpus?"));
    assert!(!t.iter().any(|s| s == NO_DECISIONS));
    r.click(Hit::TrayItem(AlertId("q:own".into())), false);
    assert_eq!(
        r.view.popup.as_ref().map(|p| p.alert.0.as_str()),
        Some("q:own"),
        "the alert's popup opens over the view"
    );
    assert!(r.view.train_view.is_some());

    let mut snap = board();
    snap.alerts.clear();
    let mut r = Rig::new(snap);
    r.click(Hit::Train(T), true);
    r.status = ConvStatus::Missing;
    assert!(r.texts().iter().any(|s| s == NO_DECISIONS));
}

#[test]
fn talk_sends_message_redirect_stop() {
    let mut r = Rig::opened();
    r.key(UiKey::Char('m'));
    assert_eq!(
        r.view.compose,
        Some(Compose {
            train: T,
            redirect: false
        })
    );
    r.send(UiInput::Text("check the README".into()));
    let out = r.key(UiKey::Enter);
    assert!(matches!(
        &out[..],
        [UiAction::Command(Command::SendToTrain { train, text, .. })]
            if *train == T && text == "check the README"
    ));
    assert!(r.view.console_focused, "talk stays open after a send");
    assert_eq!(r.view.compose.map(|c| c.redirect), Some(false));

    r.key(UiKey::Esc);
    r.key(UiKey::Char('d'));
    assert_eq!(r.view.compose.map(|c| c.redirect), Some(true));
    r.send(UiInput::Text("stop and test first".into()));
    let out = r.key(UiKey::Enter);
    assert!(matches!(
        &out[..],
        [UiAction::Command(Command::Redirect { train, .. })] if *train == T
    ));

    r.key(UiKey::Esc);
    let out = r.key(UiKey::Char('s'));
    assert!(matches!(
        &out[..],
        [UiAction::Command(Command::StopTrain { train, .. })] if *train == T
    ));
    let out = r.click(Hit::TrainViewAct(TvAct::Stop), false);
    assert_eq!(out.len(), 1);
}

#[test]
fn letters_type_while_talk_focused() {
    let mut r = Rig::opened();
    r.key(UiKey::Char('t'));
    assert!(r.view.console_focused);
    for c in ['s', 'd', 'f'] {
        assert!(
            r.key(UiKey::Char(c)).is_empty(),
            "{c} is not a shortcut here"
        );
        r.send(UiInput::Text(c.to_string()));
    }
    assert_eq!(r.view.console.text(), "sdf");
    assert!(!r.tv().all_open);
}

#[test]
fn arrows_move_between_panels() {
    let mut r = Rig::opened();
    assert_eq!(r.tv().focus, Panel::Conversation);
    r.key(UiKey::Left);
    assert_eq!(r.tv().focus, Panel::Progress);
    r.key(UiKey::Left);
    assert_eq!(r.tv().focus, Panel::Progress);
    r.key(UiKey::Right);
    r.key(UiKey::Right);
    assert_eq!(r.tv().focus, Panel::Decisions);
    r.key(UiKey::Right);
    assert_eq!(r.tv().focus, Panel::Decisions);
    r.click(Hit::TrainViewPanel(Panel::Progress), false);
    assert_eq!(r.tv().focus, Panel::Progress);
}

#[test]
fn queued_message_cancel_from_view() {
    let mut snap = board();
    snap.queued.push(QueuedMessage {
        id: 4,
        train: T,
        text: "also bump the version".into(),
        at: ts("2026-11-23T14:29:00Z"),
        redirect: false,
    });
    let mut r = Rig::new(snap);
    r.click(Hit::Train(T), true);
    assert!(
        r.texts()
            .iter()
            .any(|s| s.contains("also bump the version"))
    );
    let out = r.click(Hit::InsetAction(InsetAction::CancelQueued(T, 4)), false);
    assert_eq!(
        out,
        [UiAction::Command(Command::CancelQueued { train: T, id: 4 })]
    );
}

#[test]
fn observed_train_read_only_text() {
    let mut r = Rig::new(sample_board());
    r.click(Hit::Train(T), true);
    let t = r.texts();
    assert!(t.iter().any(|s| s == OBSERVED), "{t:?}");
    for c in ['m', 'd', 's', 't'] {
        assert!(r.key(UiKey::Char(c)).is_empty());
        assert!(
            !r.view.console_focused,
            "{c} does nothing on an observed train"
        );
    }
    r.key(UiKey::Char('f'));
    assert!(r.tv().all_open, "F still folds and opens");
}

#[test]
fn saved_session_opens_from_palette() {
    let mut r = Rig::new(board());
    let key = SessionKey::claude("OLD");
    let saved = Arc::new(vec![SavedConversation {
        file: file(&key),
        first: Some("Draft the scoring rubric for the pilot study please".into()),
    }]);
    r.cmd(UiKey::Char('k'));
    let set = |r: &mut Rig| r.view.cmd_palette.as_mut().unwrap().saved = saved.clone();
    set(&mut r);
    for c in "saved".chars() {
        r.key(UiKey::Char(c));
    }
    r.key(UiKey::Enter);
    set(&mut r);
    let labels = |r: &Rig| -> Vec<String> {
        pelhaim_board::cmdpal::entries(&r.snap, r.view.cmd_palette.as_ref().unwrap())
            .into_iter()
            .map(|e| e.label)
            .collect()
    };
    let ethica = r
        .snap
        .lines
        .iter()
        .find(|l| l.name.eq_ignore_ascii_case("ethica"))
        .unwrap();
    assert_eq!(labels(&r), std::slice::from_ref(&ethica.name));
    r.key(UiKey::Enter);
    set(&mut r);
    assert_eq!(
        labels(&r),
        ["2026-11-23 claude Draft the scoring rubric for the pilot …"]
    );
    r.key(UiKey::Enter);
    assert_eq!(r.tv().target, ConvTarget::Saved(key));
    assert!(r.texts().iter().any(|s| s == SAVED_READ_ONLY));
    assert!(r.key(UiKey::Char('m')).is_empty() && !r.view.console_focused);
}

#[test]
fn forget_asks_then_calls_backend() {
    let mut r = Rig::opened();
    r.click(Hit::TrainViewAct(TvAct::Forget), false);
    assert!(r.texts().iter().any(|s| s == FORGET_ASK));
    r.key(UiKey::Char('n'));
    assert!(!r.tv().confirm_forget);
    r.click(Hit::TrainViewAct(TvAct::Forget), false);
    let out = r.key(UiKey::Char('1'));
    assert_eq!(out, [UiAction::Forget(ConvTarget::Train(T))]);
    assert!(!r.tv().confirm_forget);
    r.click(Hit::TrainViewAct(TvAct::Forget), false);
    let out = r.click(Hit::TrainViewAct(TvAct::ForgetYes), false);
    assert_eq!(out, [UiAction::Forget(ConvTarget::Train(T))]);
}

#[test]
fn other_train_waiting_strip_and_tab() {
    let mut snap = board();
    snap.alerts.retain(|a| a.id.0 == QUESTION);
    let mut r = Rig::new(snap.clone());
    r.view.shown.insert(AlertId(QUESTION.into()));
    r.click(Hit::Train(T), true);
    let strip = waiting_strip(&r.snap, Some(S1), &AlertId(QUESTION.into())).unwrap();
    assert!(
        strip.ends_with("SAFEASCENT waiting on you · Tab"),
        "{strip}"
    );
    assert!(r.texts().contains(&strip));
    r.key(UiKey::Tab);
    assert!(r.view.train_view.is_none());
    assert_eq!(r.view.selected, Some(S1));
    assert_eq!(
        r.view.popup.as_ref().map(|p| p.alert.0.as_str()),
        Some(QUESTION)
    );

    // A new alert of another train does not pop up over the view; it waits for it to close.
    let mut r = Rig::new(snap);
    r.click(Hit::Train(T), true);
    pelhaim_board::sync(&mut r.view, &r.snap);
    assert!(r.view.popup.is_none());
    r.key(UiKey::Esc);
    pelhaim_board::sync(&mut r.view, &r.snap);
    assert_eq!(
        r.view.popup.as_ref().map(|p| p.alert.0.as_str()),
        Some(QUESTION)
    );
}

#[test]
fn view_swallows_board_keys() {
    let mut r = Rig::opened();
    let before = r.view.clone();
    for k in [
        UiKey::Char('0'),
        UiKey::Char('j'),
        UiKey::Char('k'),
        UiKey::Char('r'),
        UiKey::Char('/'),
        UiKey::Space,
    ] {
        r.key(k);
    }
    r.cmd(UiKey::Char('='));
    r.cmd(UiKey::Up);
    r.send(UiInput::Drag { dx: 40.0, dy: 40.0 });
    r.send(UiInput::Zoom {
        factor: 2.0,
        at: (10.0, 10.0),
    });
    assert_eq!(r.view, before);
}

#[test]
fn a11y_dialog_regions() {
    let mut r = Rig::opened();
    r.clamp();
    let tree = a11y_tree_with(&r.snap, &r.view, None);
    let dialog = tree.iter().find(|n| n.id == "train-view").unwrap();
    assert_eq!(dialog.role, A11yRole::Dialog);
    assert!(dialog.name.starts_with("TRAIN "));
    let kid = |id: &str| tree.iter().find(|n| n.id == id).unwrap();
    let regions: Vec<&str> = dialog
        .children
        .iter()
        .map(|c| kid(c))
        .filter(|n| n.role == A11yRole::Group)
        .map(|n| n.name.as_str())
        .collect();
    assert_eq!(regions, ["progress", "conversation", "decisions"]);
    let conv = kid("train-view:conversation");
    let names: Vec<&str> = conv.children.iter().map(|c| kid(c).name.as_str()).collect();
    assert_eq!(
        names,
        [
            "you: fix the parser",
            "agent: Looking at it.",
            "tool call: Read src/main.rs",
            "tool output: 42 lines, collapsed",
            "agent: Done."
        ]
    );
    assert_eq!(kid("train-view:talk").role, A11yRole::TextInput);
    assert!(
        !tree[0].children.iter().any(|c| c.starts_with("line:")),
        "the hidden board leaves the tree"
    );
}

#[test]
fn train_view_snapshot() {
    let mut r = Rig::opened();
    let s = r.scene();
    let from = s
        .list
        .prims
        .iter()
        .rposition(|p| matches!(p, Prim::Rect { r, .. } if r.x == 0.0 && r.y == 0.0 && r.w == VP.0))
        .unwrap();
    insta::assert_ron_snapshot!(&s.list.prims[from..]);
}

// Review fixes, 2026-12-28.

#[test]
fn forget_question_takes_keys_from_talk() {
    let mut r = Rig::opened();
    r.key(UiKey::Char('m'));
    r.send(UiInput::Text("draft".into()));
    assert!(r.view.console_focused);
    r.click(Hit::TrainViewAct(TvAct::Forget), false);
    assert!(r.tv().confirm_forget);
    assert!(!r.view.console_focused, "asking takes focus from talk");
    // Even with talk focused again under the question, `1` answers it.
    r.click(Hit::TrainViewAct(TvAct::Talk), false);
    assert!(r.view.console_focused);
    let out = r.key(UiKey::Char('1'));
    assert_eq!(out, [UiAction::Forget(ConvTarget::Train(T))]);
    assert_eq!(
        r.view.console.text(),
        "draft",
        "nothing typed into the field"
    );
}

#[test]
fn train_leaving_the_board_keeps_the_view_in_place() {
    let mut r = Rig::opened();
    let key = r.snap.trains[&T].session.clone();
    r.status = many(&r.snap, 200);
    r.scene();
    r.key(UiKey::PageUp);
    let back = r.tv().back;
    assert!(back > 0);
    r.snap.trains.remove(&T);
    // The window switches the target before asking the backend, which keys by session.
    let target = pelhaim_board::train_view_target(&mut r.view, &r.snap);
    assert_eq!(target, Some(ConvTarget::Saved(key)));
    r.clamp();
    assert_eq!(r.tv().back, back, "the scroll survives the switch");
    assert!(r.texts().iter().any(|s| s == SAVED_READ_ONLY));
}

#[test]
fn held_popups_show_after_close() {
    let mut snap = board();
    let mut failure = snap
        .alerts
        .iter()
        .find(|a| a.id.0 == QUESTION)
        .unwrap()
        .clone();
    failure.id = AlertId("failure:saving".into());
    failure.train = None;
    snap.alerts = vec![failure];
    let mut r = Rig::new(snap);
    r.click(Hit::Train(T), true);
    pelhaim_board::sync(&mut r.view, &r.snap);
    assert!(r.view.popup.is_none(), "held while the view is open");
    let strip = r
        .texts()
        .into_iter()
        .find(|s| s.ends_with("waiting on you · Tab"))
        .expect("a train-less alert is in the strip");
    assert!(strip.contains("Question"), "{strip}");
    r.key(UiKey::Esc);
    pelhaim_board::sync(&mut r.view, &r.snap);
    assert_eq!(
        r.view.popup.as_ref().map(|p| p.alert.0.as_str()),
        Some("failure:saving")
    );

    // A saved session has no train of its own: every alert waits in the strip.
    let mut r = Rig::new(board());
    pelhaim_board::open_train_view(
        &mut r.view,
        &r.snap,
        ConvTarget::Saved(SessionKey::claude("OLD")),
    );
    pelhaim_board::sync(&mut r.view, &r.snap);
    assert!(r.view.popup.is_none());
    assert!(
        r.texts()
            .iter()
            .any(|s| s.ends_with("waiting on you · Tab"))
    );
    r.key(UiKey::Tab);
    assert!(r.view.train_view.is_none() && r.view.popup.is_some());
}

#[test]
fn scrolling_an_empty_conversation() {
    let mut r = Rig::opened();
    let ConvStatus::Ready(l) = loaded(&r.snap) else {
        unreachable!()
    };
    let mut l = (*l).clone();
    l.rows.clear();
    r.status = ConvStatus::Ready(Arc::new(l));
    for k in [
        UiKey::PageUp,
        UiKey::Home,
        UiKey::Up,
        UiKey::Down,
        UiKey::Enter,
        UiKey::End,
        UiKey::PageDown,
    ] {
        r.key(k);
    }
    r.send(UiInput::Scroll { dx: 0.0, dy: 400.0 });
    r.clamp();
    assert_eq!(r.tv().back, 0);
    assert_eq!(r.tv().row, None);
    assert!(r.texts().iter().any(|s| s == NOTHING_SAVED));
}

#[test]
fn scrolling_a_huge_conversation() {
    let mut r = Rig::opened();
    r.status = many(&r.snap, 20_000);
    assert!(r.texts().iter().any(|s| s == "row 19999"));
    r.key(UiKey::Home);
    let t = r.texts();
    assert!(
        t.iter().any(|s| s == "row 0"),
        "Home reaches the oldest loaded row"
    );
    let back = r.tv().back;
    r.send(UiInput::Scroll { dx: 0.0, dy: 1.0e6 });
    r.clamp();
    assert_eq!(r.tv().back, back, "the wheel cannot scroll past the top");
    r.key(UiKey::End);
    assert!(r.texts().iter().any(|s| s == "row 19999"));
    let (a, b) = r.tv().visible;
    assert!(
        b == 20_000 && b - a < 100,
        "only the rows on screen: {a}..{b}"
    );
}

#[test]
fn palette_board_commands_close_the_view() {
    let mut r = Rig::opened();
    r.cmd(UiKey::Char('k'));
    for c in "go to".chars() {
        r.key(if c == ' ' {
            UiKey::Space
        } else {
            UiKey::Char(c)
        });
    }
    r.key(UiKey::Enter);
    r.key(UiKey::Enter);
    assert!(
        r.view.train_view.is_none(),
        "Go to a line acts on the board, so the view closes"
    );
}

#[test]
fn console_prompt_addresses_the_viewed_train() {
    let r = Rig::opened();
    let n = pelhaim_core::format_train_number(r.snap.trains[&T].number);
    assert_eq!(
        pelhaim_board::scene::console::prompt(&r.snap, &r.view),
        format!("TO {n} ▸ ")
    );
}

/// Board re-check 2026-12-28: once the live cap drops rows from the front, the selection,
/// the opened rows and a scrolled-up view stay on the same rows.
#[test]
fn trimmed_rows_keep_selection_opened_and_place() {
    let mut r = Rig::opened();
    let ConvStatus::Ready(base) = loaded(&r.snap) else {
        unreachable!()
    };
    let build = |from: usize, to: usize, trimmed: u64| {
        let mut l = (*base).clone();
        l.rows = (from..to)
            .map(|i| {
                if i == 150 {
                    row(RowKind::ToolResult, "result 150", Some("body of 150"))
                } else {
                    row(RowKind::Agent, &format!("row {i}"), None)
                }
            })
            .collect();
        l.earlier = trimmed > 0;
        l.earlier_records = trimmed;
        l.trimmed = trimmed;
        ConvStatus::Ready(Arc::new(l))
    };
    r.status = build(0, 200, 0);
    r.scene();
    {
        let tv = r.view.train_view.as_mut().unwrap();
        tv.row = Some(150);
        tv.opened = vec![150];
    }
    r.key(UiKey::PageUp);
    r.key(UiKey::PageUp);
    let rows_shown = |r: &mut Rig| -> Vec<String> {
        r.texts()
            .into_iter()
            .filter(|s| s.starts_with("row ") || s.contains("150"))
            .collect()
    };
    let before = rows_shown(&mut r);
    assert!(
        before.iter().any(|s| s.contains("result 150")),
        "{before:?}"
    );
    r.status = build(7, 207, 7);
    let after = rows_shown(&mut r);
    assert_eq!(r.tv().row, Some(143), "the same row stays selected");
    assert_eq!(r.tv().opened, [143], "and stays open");
    assert!(after.iter().any(|s| s == "    body of 150"));
    assert_eq!(before, after, "a scrolled-up view stays put");
}

#[test]
fn alert_of_a_departed_train_waits_in_the_strip() {
    let mut snap = board();
    let mut gone = snap
        .alerts
        .iter()
        .find(|a| a.id.0 == QUESTION)
        .unwrap()
        .clone();
    gone.id = AlertId("q:gone".into());
    gone.train = Some(TrainId(999));
    snap.alerts = vec![gone];
    let mut r = Rig::new(snap);
    r.click(Hit::Train(T), true);
    pelhaim_board::sync(&mut r.view, &r.snap);
    assert!(r.view.popup.is_none());
    assert!(
        r.texts()
            .iter()
            .any(|s| s.ends_with("waiting on you · Tab"))
    );
    r.key(UiKey::Tab);
    assert!(r.view.train_view.is_none());
    assert_eq!(
        r.view.popup.as_ref().map(|p| p.alert.0.as_str()),
        Some("q:gone")
    );
}

/// A fresh read numbers its rows anew (the file grew past the tail window): the selection
/// and the opened rows are dropped rather than landing on other rows; the scroll stays.
#[test]
fn reload_clears_selection_and_opened_rows() {
    let mut r = Rig::opened();
    let ConvStatus::Ready(base) = loaded(&r.snap) else {
        unreachable!()
    };
    let read = |load: u64, from: usize| {
        let mut l = (*base).clone();
        l.rows = (from..from + 200)
            .map(|i| row(RowKind::ToolResult, &format!("row {i}"), Some("body")))
            .collect();
        l.load = load;
        ConvStatus::Ready(Arc::new(l))
    };
    r.status = read(1, 0);
    r.scene();
    {
        let tv = r.view.train_view.as_mut().unwrap();
        tv.row = Some(150);
        tv.opened = vec![150, 151];
    }
    r.key(UiKey::PageUp);
    let back = r.tv().back;
    r.status = read(1, 0);
    r.clamp();
    assert_eq!(r.tv().row, Some(150), "the same read keeps them");
    r.status = read(2, 40);
    r.clamp();
    assert_eq!(r.tv().row, None);
    assert!(r.tv().opened.is_empty());
    assert_eq!(r.tv().back, back, "the scroll stays bottom-relative");
}

/// New decisions arrive in the same read (`load`): the selection and opened rows stay.
#[test]
fn new_decision_keeps_the_selection() {
    let mut r = Rig::opened();
    r.key(UiKey::Up);
    r.key(UiKey::Up);
    r.key(UiKey::Enter);
    assert_eq!((r.tv().row, r.tv().opened.clone()), (Some(3), vec![3]));
    let ConvStatus::Ready(l) = r.status.clone() else {
        unreachable!()
    };
    let mut next = (*l).clone();
    let mut d = decision();
    d.id = DecisionId(10);
    d.title = "Seeds: six".into();
    next.decisions.insert(0, d);
    r.status = ConvStatus::Ready(Arc::new(next));
    let t = r.texts();
    assert!(t.iter().any(|s| s == "2026-11-23 Seeds: six"), "{t:?}");
    assert_eq!((r.tv().row, r.tv().opened.clone()), (Some(3), vec![3]));
}
