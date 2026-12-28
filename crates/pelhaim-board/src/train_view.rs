//! M3c: the full-screen train view (spec §8.2): its state, keys and clicks. Drawn by
//! `scene::train_view`.

use std::sync::Arc;

use pelhaim_core::conversation::{ConvStatus, ConvTarget};
use pelhaim_core::{AlertId, Command, SessionKey, Snapshot, TrainId, format_train_number};

use crate::cards::{CardRow, Mark};
use crate::input::{
    Compose, InsetState, Mods, UiAction, UiKey, ViewState, close_popup,
    console_key_talk as console_key, log_push, open_alert, open_stop_review, popup_key, review_key,
    start_compose,
};
use crate::scene::{Layout, inset, line_train_of};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Panel {
    Progress,
    Conversation,
    Decisions,
}

/// Mouse targets in the view other than rows, stops and alerts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TvAct {
    Close,
    Forget,
    ForgetYes,
    ForgetNo,
    Message,
    Redirect,
    Stop,
    /// The strip's waiting train: as `Tab`.
    OtherTrain,
    Talk,
}

/// The board as it was when the view opened, put back exactly when it closes.
#[derive(Clone, PartialEq, Debug)]
pub struct Restore {
    pub selected: Option<TrainId>,
    pub inset: Option<InsetState>,
    pub inset_agent: Option<TrainId>,
    pub k: f32,
    pub ox: f32,
    pub oy: f32,
}

/// The conversation's display lines, kept between frames: wrapping every row costs too much
/// to do per frame and per key.
#[derive(Clone, Default, Debug)]
pub struct LinesCache {
    key: Option<LinesKey>,
    pub lines: Arc<Vec<crate::scene::train_view::TvLine>>,
}

/// Compared by key alone, so `ViewState`'s change check never walks the lines.
impl PartialEq for LinesCache {
    fn eq(&self, o: &Self) -> bool {
        self.key == o.key
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct LinesKey {
    status: StatusKey,
    width: usize,
    opened: Vec<usize>,
    all_open: bool,
    row: Option<usize>,
    focus: Panel,
}

/// The status by identity: a new load or a live append is a new `Arc`. The key keeps the
/// `Arc` itself, so its address cannot be reused by a later one while the key lives.
#[derive(Clone, Debug)]
enum StatusKey {
    Loading,
    Missing,
    Ready(Arc<pelhaim_core::conversation::LoadedConversation>),
}

impl PartialEq for StatusKey {
    fn eq(&self, o: &Self) -> bool {
        match (self, o) {
            (StatusKey::Loading, StatusKey::Loading) | (StatusKey::Missing, StatusKey::Missing) => {
                true
            }
            (StatusKey::Ready(a), StatusKey::Ready(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

impl Eq for StatusKey {}

fn status_key(s: &ConvStatus) -> StatusKey {
    match s {
        ConvStatus::Loading => StatusKey::Loading,
        ConvStatus::Missing => StatusKey::Missing,
        ConvStatus::Ready(l) => StatusKey::Ready(l.clone()),
    }
}

fn lines_key(tv: &TrainView, width: usize) -> LinesKey {
    LinesKey {
        status: status_key(&tv.status),
        width,
        opened: tv.opened.clone(),
        all_open: tv.all_open,
        row: tv.row,
        focus: tv.focus,
    }
}

/// The cached lines when they still match, else freshly built (the scene, which cannot
/// store them).
pub fn cached_lines(tv: &TrainView, width: usize) -> Arc<Vec<crate::scene::train_view::TvLine>> {
    if tv.lines.key.as_ref() == Some(&lines_key(tv, width)) {
        return tv.lines.lines.clone();
    }
    Arc::new(crate::scene::train_view::conv_lines(tv, width))
}

fn refresh_lines(tv: &mut TrainView, width: usize) -> Arc<Vec<crate::scene::train_view::TvLine>> {
    let key = lines_key(tv, width);
    if tv.lines.key.as_ref() != Some(&key) {
        tv.lines = LinesCache {
            lines: Arc::new(crate::scene::train_view::conv_lines(tv, width)),
            key: Some(key),
        };
    }
    tv.lines.lines.clone()
}

#[derive(Clone, Debug)]
pub struct TrainView {
    pub target: ConvTarget,
    /// The session shown, so a train that leaves the board stays open as a saved session.
    pub key: Option<SessionKey>,
    pub focus: Panel,
    /// The selected conversation row; `None` follows the newest.
    pub row: Option<usize>,
    /// Opened rows, in the order opened (`Esc` folds the last).
    pub opened: Vec<usize>,
    /// `F`: every row open.
    pub all_open: bool,
    /// Conversation lines scrolled up from the newest; 0 keeps the view pinned to the bottom.
    pub back: usize,
    /// Conversation lines at the last frame, so new rows keep a scrolled-up view in place.
    pub seen_lines: usize,
    pub progress_sel: usize,
    pub decisions_sel: usize,
    pub confirm_forget: bool,
    /// Set each frame from the backend.
    pub status: ConvStatus,
    pub restore: Restore,
    pub lines: LinesCache,
    /// The conversation rows on screen at the last layout, `start..end`: the a11y tree
    /// lists only these.
    pub visible: (usize, usize),
    /// `LoadedConversation::trimmed` as last seen: rows dropped from the front since then
    /// shift `row` and `opened` down by as many.
    pub trimmed_seen: u64,
    /// `LoadedConversation::load` as last seen: a new read renumbers the rows.
    pub load_seen: Option<u64>,
}

/// By hand: the status compares by identity, so the per-input change check is cheap.
impl PartialEq for TrainView {
    fn eq(&self, o: &Self) -> bool {
        self.target == o.target
            && self.key == o.key
            && self.focus == o.focus
            && self.row == o.row
            && self.opened == o.opened
            && self.all_open == o.all_open
            && self.back == o.back
            && self.seen_lines == o.seen_lines
            && self.progress_sel == o.progress_sel
            && self.decisions_sel == o.decisions_sel
            && self.confirm_forget == o.confirm_forget
            && status_key(&self.status) == status_key(&o.status)
            && self.restore == o.restore
            && self.lines == o.lines
            && self.visible == o.visible
            && self.trimmed_seen == o.trimmed_seen
            && self.load_seen == o.load_seen
    }
}

impl TrainView {
    pub fn train(&self) -> Option<TrainId> {
        match self.target {
            ConvTarget::Train(t) => Some(t),
            ConvTarget::Saved(_) => None,
        }
    }

    pub fn is_open(&self, row: usize) -> bool {
        self.all_open || self.opened.contains(&row)
    }
}

/// Wheel pixels per conversation line.
const SCROLL_PX: f32 = 18.0;
pub const PAGE: usize = 20;

/// Opens the view over the board; the inset, if open, is set aside and restored on close.
pub fn open_train_view(view: &mut ViewState, snap: &Snapshot, target: ConvTarget) {
    let key = match &target {
        ConvTarget::Train(t) => match snap.trains.get(t) {
            Some(tr) => Some(tr.session.clone()),
            None => return,
        },
        ConvTarget::Saved(k) => Some(k.clone()),
    };
    let restore = match view.train_view.take() {
        Some(tv) => tv.restore,
        None => Restore {
            selected: view.selected,
            inset: view.inset.take(),
            inset_agent: view.inset_agent,
            k: view.k,
            ox: view.ox,
            oy: view.oy,
        },
    };
    view.inset = None;
    view.cmd_palette = None;
    view.console_focused = false;
    view.compose = None;
    view.plan_for = None;
    view.train_view = Some(TrainView {
        target,
        key,
        focus: Panel::Conversation,
        row: None,
        opened: Vec::new(),
        all_open: false,
        back: 0,
        seen_lines: 0,
        progress_sel: 0,
        decisions_sel: 0,
        confirm_forget: false,
        status: ConvStatus::Loading,
        restore,
        lines: LinesCache::default(),
        visible: (0, 0),
        trimmed_seen: 0,
        load_seen: None,
    });
}

pub fn close_train_view(view: &mut ViewState) {
    let Some(tv) = view.train_view.take() else {
        return;
    };
    let train = tv.train();
    let r = tv.restore;
    view.selected = r.selected;
    view.inset = r.inset;
    view.inset_agent = r.inset_agent;
    (view.k, view.ox, view.oy) = (r.k, r.ox, r.oy);
    if view.compose.is_some_and(|c| Some(c.train) == train) {
        view.compose = None;
        view.console_focused = false;
    }
}

/// The train the view's talk box addresses, while pelhaim drives it.
fn talk_train(view: &ViewState, snap: &Snapshot) -> Option<TrainId> {
    let t = view.train_view.as_ref()?.train()?;
    snap.trains
        .get(&t)
        .filter(|t| inset::drives(t))
        .map(|t| t.id)
}

fn focus_talk(view: &mut ViewState, snap: &Snapshot, redirect: bool) {
    if let Some(t) = talk_train(view, snap) {
        start_compose(view, snap, t, redirect);
    }
}

/// The oldest open alert that is not this train's, for the strip and `Tab`: another
/// train's, or one with no train on the board (a Failure, such as saving stopped). A saved session has no
/// train, so every open alert counts.
pub fn other_waiting(view: &ViewState, snap: &Snapshot) -> Option<(Option<TrainId>, AlertId)> {
    let tv = view.train_view.as_ref()?;
    let members = members(snap, tv);
    snap.alerts
        .iter()
        .filter(|a| a.is_open())
        .find_map(|a| match a.train {
            Some(t) if members.contains(&t) => None,
            // A train that left the board: as an alert with no train.
            Some(t) if !snap.trains.contains_key(&t) => Some((None, a.id.clone())),
            t => Some((t, a.id.clone())),
        })
}

/// The view's train and its line train's agents: whose alerts and decisions it lists.
pub fn members(snap: &Snapshot, tv: &TrainView) -> Vec<TrainId> {
    match tv.train() {
        Some(t) => line_train_of(snap, t).map_or_else(|| vec![t], |lt| lt.members.clone()),
        None => Vec::new(),
    }
}

/// Turns a train that left the board into its saved session (or closes the view), and
/// returns what the view shows. The window calls this before asking the backend for the
/// conversation, so a departed train never shows "no saved conversation" for a frame.
pub fn train_view_target(view: &mut ViewState, snap: &Snapshot) -> Option<ConvTarget> {
    let tv = view.train_view.as_mut()?;
    if let ConvTarget::Train(t) = tv.target
        && !snap.trains.contains_key(&t)
    {
        match tv.key.clone() {
            Some(k) => tv.target = ConvTarget::Saved(k),
            None => {
                close_train_view(view);
                return None;
            }
        }
    }
    view.train_view.as_ref().map(|tv| tv.target.clone())
}

/// Called each frame before the scene is built: takes the backend's status and keeps a
/// scrolled-up conversation in place as rows arrive.
pub fn clamp_train_view(
    view: &mut ViewState,
    snap: &Snapshot,
    status: ConvStatus,
    viewport: (f32, f32),
) {
    if train_view_target(view, snap).is_none() {
        return;
    }
    let mut reloaded = false;
    if let Some(tv) = view.train_view.as_mut() {
        if let ConvStatus::Ready(l) = &status {
            if tv.load_seen.is_some_and(|seen| seen != l.load) {
                // A fresh read (the file grew past the tail window, or a decisions or
                // forget reload): its rows are numbered anew, so the selection and the
                // opened rows cannot be carried over. The scroll stays bottom-relative.
                reloaded = true;
                tv.row = None;
                tv.opened.clear();
                tv.trimmed_seen = l.trimmed;
            }
            tv.load_seen = Some(l.load);
            shift_for_trim(tv, l.trimmed, l.earlier);
        }
        tv.status = status;
        if let ConvStatus::Ready(l) = &tv.status {
            let n = l.rows.len();
            tv.row = tv.row.filter(|r| *r < n);
            tv.opened.retain(|r| *r < n);
        }
    }
    relayout(view, snap, viewport, !reloaded);
}

/// The live cap dropped rows from the front: the selection and the opened rows keep pointing
/// at the same rows, and the lines those rows had leave the count, so a scrolled-up view does
/// not jump. A reload starts the count again.
fn shift_for_trim(tv: &mut TrainView, trimmed: u64, earlier: bool) {
    if trimmed < tv.trimmed_seen {
        tv.trimmed_seen = trimmed;
        return;
    }
    let delta = usize::try_from(trimmed - tv.trimmed_seen).unwrap_or(usize::MAX);
    tv.trimmed_seen = trimmed;
    if delta == 0 {
        return;
    }
    let old = &tv.lines.lines;
    let removed = old
        .iter()
        .filter(|l| l.row.is_some_and(|r| r < delta))
        .count();
    let had_header =
        matches!(tv.status, ConvStatus::Ready(_)) && old.first().is_some_and(|l| l.row.is_none());
    tv.seen_lines = tv.seen_lines.saturating_sub(removed) + usize::from(earlier && !had_header);
    tv.row = tv.row.and_then(|r| r.checked_sub(delta));
    tv.opened = tv
        .opened
        .iter()
        .filter_map(|r| r.checked_sub(delta))
        .collect();
}

/// Rebuilds the lines if needed, then clamps the scroll. `new_rows`: lines added since the
/// last layout are rows that arrived, so a scrolled-up view moves with them; otherwise
/// (a fold or `F`) the count is just taken.
fn relayout(view: &mut ViewState, snap: &Snapshot, viewport: (f32, f32), new_rows: bool) {
    let g = crate::scene::train_view::geom_for(snap, view, viewport);
    let Some(tv) = view.train_view.as_mut() else {
        return;
    };
    let lines = refresh_lines(tv, g.conv_chars);
    let total = lines.len();
    if new_rows && tv.back > 0 && total > tv.seen_lines {
        tv.back += total - tv.seen_lines;
    }
    tv.seen_lines = total;
    tv.back = tv.back.min(total.saturating_sub(g.conv_rows));
    let first = total.saturating_sub(g.conv_rows + tv.back);
    let mut rows = lines
        .iter()
        .skip(first)
        .take(g.conv_rows)
        .filter_map(|l| l.row);
    tv.visible = match rows.next() {
        Some(a) => (a, rows.next_back().unwrap_or(a) + 1),
        None => (0, 0),
    };
}

fn row_count(tv: &TrainView) -> usize {
    match &tv.status {
        ConvStatus::Ready(l) => l.rows.len(),
        _ => 0,
    }
}

fn foldable(tv: &TrainView, row: usize) -> bool {
    match &tv.status {
        ConvStatus::Ready(l) => l.rows.get(row).is_some_and(|r| r.fold.is_some()),
        _ => false,
    }
}

fn toggle_row(tv: &mut TrainView, row: usize) {
    if !foldable(tv, row) {
        return;
    }
    if let Some(i) = tv.opened.iter().position(|r| *r == row) {
        tv.opened.remove(i);
    } else {
        tv.opened.push(row);
    }
}

/// Scrolls so the selected row's lines are on screen.
fn show_selected(view: &mut ViewState, snap: &Snapshot, viewport: (f32, f32)) {
    let g = crate::scene::train_view::geom_for(snap, view, viewport);
    let Some(tv) = view.train_view.as_mut() else {
        return;
    };
    let Some(row) = tv.row else {
        tv.back = 0;
        relayout(view, snap, viewport, false);
        return;
    };
    let lines = refresh_lines(tv, g.conv_chars);
    let total = lines.len();
    let (Some(first), Some(last)) = (
        lines.iter().position(|l| l.row == Some(row)),
        lines.iter().rposition(|l| l.row == Some(row)),
    ) else {
        return;
    };
    let shown = g.conv_rows.max(1);
    let top = total.saturating_sub(shown + tv.back);
    if first < top {
        tv.back = total.saturating_sub(shown + first);
    } else if last >= top + shown {
        tv.back = total.saturating_sub(last + 1);
    }
    relayout(view, snap, viewport, false);
}

/// Proposal (M3c build): the reply-log echo of `S` in the train view.
pub fn stop_note(train_number: &str) -> String {
    format!("▸ stop {train_number}")
}

fn note(view: &mut ViewState, text: String) {
    log_push(
        view,
        [CardRow {
            mark: Mark::Plain,
            text,
        }],
    );
    view.radio_log_back = 0;
}

fn stop(view: &mut ViewState, snap: &Snapshot) -> Vec<UiAction> {
    let Some(t) = talk_train(view, snap) else {
        return vec![];
    };
    let n = format_train_number(snap.trains[&t].number);
    note(view, stop_note(&n));
    vec![UiAction::Command(Command::StopTrain {
        train: t,
        at: snap.now,
    })]
}

/// `Tab` and the strip: closes the view and opens the other train's alert, as `Tab` does on
/// the board.
fn go_other(view: &mut ViewState, snap: &Snapshot) -> Vec<UiAction> {
    let Some((t, id)) = other_waiting(view, snap) else {
        return vec![];
    };
    close_train_view(view);
    if t.is_some() {
        view.selected = t;
    }
    open_alert(view, snap, &id)
}

fn forget(view: &mut ViewState) -> Vec<UiAction> {
    let Some(tv) = view.train_view.as_mut() else {
        return vec![];
    };
    tv.confirm_forget = false;
    tv.opened.clear();
    tv.row = None;
    vec![UiAction::Forget(tv.target.clone())]
}

/// `Esc` closes the topmost thing only (plan Task 10's order); the palette is handled
/// before this is reached.
fn escape(view: &mut ViewState, snap: &Snapshot) -> Vec<UiAction> {
    if view.popup.is_some() {
        let out = close_popup(view, snap);
        if view.compose.is_none() {
            view.console_focused = false;
        }
        return out;
    }
    if view.review.is_some() {
        return review_key(view, snap, UiKey::Esc, Mods::default());
    }
    let Some(tv) = view.train_view.as_mut() else {
        return vec![];
    };
    let layer_closed = if tv.confirm_forget {
        tv.confirm_forget = false;
        true
    } else if tv.all_open {
        tv.all_open = false;
        true
    } else {
        tv.opened.pop().is_some()
    };
    if layer_closed {
        return vec![];
    }
    if view.console_focused {
        console_key(view, snap, UiKey::Esc, Mods::default());
    } else {
        close_train_view(view);
    }
    vec![]
}

pub(crate) fn train_view_key(
    view: &mut ViewState,
    snap: &Snapshot,
    _layout: &Layout,
    viewport: (f32, f32),
    k: UiKey,
    m: Mods,
) -> Vec<UiAction> {
    if k == UiKey::Esc && !m.cmd {
        return escape(view, snap);
    }
    // The forget question comes before talk, so its `1` is never typed into the field.
    let asking = view.popup.is_none()
        && view.review.is_none()
        && view.train_view.as_ref().is_some_and(|tv| tv.confirm_forget);
    if asking {
        let tv = view.train_view.as_mut().expect("asking");
        return match k {
            _ if m.cmd => vec![],
            UiKey::Char('1') => forget(view),
            UiKey::Char('n' | 'N') => {
                tv.confirm_forget = false;
                vec![]
            }
            _ => vec![],
        };
    }
    if view.console_focused {
        let to = view.compose;
        let out = console_key(view, snap, k, m);
        // After a send the talk box stays addressed to this train, as a message.
        if let Some(c) = to
            && view.compose.is_none()
            && view.console_focused
            && view.field.is_none()
        {
            view.compose = Some(Compose {
                train: c.train,
                redirect: false,
            });
        }
        return out;
    }
    if view.popup.is_some() {
        return popup_key(view, snap, k, m);
    }
    if view.review.is_some() {
        return review_key(view, snap, k, m);
    }
    if m.cmd {
        return vec![];
    }
    let driven = talk_train(view, snap).is_some();
    let Some(tv) = view.train_view.as_mut() else {
        return vec![];
    };
    match k {
        UiKey::Left => {
            tv.focus = match tv.focus {
                Panel::Decisions => Panel::Conversation,
                _ => Panel::Progress,
            }
        }
        UiKey::Right => {
            tv.focus = match tv.focus {
                Panel::Progress => Panel::Conversation,
                _ => Panel::Decisions,
            }
        }
        UiKey::Up | UiKey::Down => {
            let down = k == UiKey::Down;
            match tv.focus {
                Panel::Conversation => {
                    let n = row_count(tv);
                    if n > 0 {
                        tv.row = Some(match (tv.row, down) {
                            (None, _) => n - 1,
                            (Some(r), true) => (r + 1).min(n - 1),
                            (Some(r), false) => r.saturating_sub(1),
                        });
                        show_selected(view, snap, viewport);
                    }
                }
                Panel::Progress => {
                    let n = crate::scene::train_view::progress_stops(snap, tv).len();
                    tv.progress_sel = step_sel(tv.progress_sel, n, down);
                }
                Panel::Decisions => {
                    let n = crate::scene::train_view::decision_items(snap, tv).len();
                    tv.decisions_sel = step_sel(tv.decisions_sel, n, down);
                }
            }
        }
        UiKey::Enter => match tv.focus {
            Panel::Conversation => {
                if let Some(r) = tv.row {
                    toggle_row(tv, r);
                    show_selected(view, snap, viewport);
                }
            }
            Panel::Progress => {
                let stops = crate::scene::train_view::progress_stops(snap, tv);
                if let Some(&st) = stops.get(tv.progress_sel) {
                    open_stop_review(view, snap, st);
                }
            }
            Panel::Decisions => {
                let items = crate::scene::train_view::decision_items(snap, tv);
                if let Some(crate::scene::train_view::DecisionItem::Alert(id)) =
                    items.get(tv.decisions_sel).cloned()
                {
                    return open_alert(view, snap, &id);
                }
            }
        },
        UiKey::PageUp => tv.back += PAGE,
        UiKey::PageDown => tv.back = tv.back.saturating_sub(PAGE),
        UiKey::End => {
            tv.back = 0;
            tv.row = None;
        }
        UiKey::Home => tv.back = usize::MAX / 2,
        UiKey::Tab => return go_other(view, snap),
        UiKey::Char(c) => match c.to_ascii_lowercase() {
            'f' => {
                tv.all_open = !tv.all_open;
                if !tv.all_open {
                    tv.opened.clear();
                }
                relayout(view, snap, viewport, false);
            }
            'm' | 't' if driven => focus_talk(view, snap, false),
            'd' if driven => focus_talk(view, snap, true),
            's' if driven => return stop(view, snap),
            _ => {}
        },
        _ => {}
    }
    vec![]
}

fn step_sel(cur: usize, n: usize, down: bool) -> usize {
    if n == 0 {
        return 0;
    }
    if down {
        (cur + 1).min(n - 1)
    } else {
        cur.saturating_sub(1).min(n - 1)
    }
}

pub(crate) fn train_view_scroll(view: &mut ViewState, dy: f32) {
    if let Some(tv) = view.train_view.as_mut() {
        let rows = (dy / SCROLL_PX).round() as isize;
        tv.back = (tv.back as isize + rows).max(0) as usize;
    }
}

pub(crate) fn train_view_click(
    view: &mut ViewState,
    snap: &Snapshot,
    viewport: (f32, f32),
    h: &crate::scene::Hit,
) -> Option<Vec<UiAction>> {
    use crate::scene::Hit;
    let tv = view.train_view.as_mut()?;
    Some(match h {
        Hit::TrainViewRow(r) => {
            tv.focus = Panel::Conversation;
            if tv.row == Some(*r) {
                toggle_row(tv, *r);
            } else {
                tv.row = Some(*r);
            }
            show_selected(view, snap, viewport);
            vec![]
        }
        Hit::TrainViewPanel(p) => {
            tv.focus = *p;
            vec![]
        }
        Hit::TrainViewAct(a) => match a {
            TvAct::Close => {
                close_train_view(view);
                vec![]
            }
            TvAct::Forget => {
                tv.confirm_forget = true;
                // Text kept; the question takes the keys until it is answered.
                view.console_focused = false;
                view.compose = None;
                vec![]
            }
            TvAct::ForgetYes => forget(view),
            TvAct::ForgetNo => {
                tv.confirm_forget = false;
                vec![]
            }
            TvAct::Message | TvAct::Talk => {
                focus_talk(view, snap, false);
                vec![]
            }
            TvAct::Redirect => {
                focus_talk(view, snap, true);
                vec![]
            }
            TvAct::Stop => stop(view, snap),
            TvAct::OtherTrain => go_other(view, snap),
        },
        Hit::Console => {
            focus_talk(view, snap, false);
            vec![]
        }
        _ => return None,
    })
}
