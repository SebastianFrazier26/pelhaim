use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

use pelhaim_core::review::{LoadedReview, ReviewMissing};
use pelhaim_core::{
    Alert, AlertId, AlertKind, AlertState, Answer, Choice, Command, LineKey, Origin, Snapshot,
    StationId, StationStatus, TrainId, TrainState, format_train_number,
};

use crate::cards::{CardRow, Mark};
use crate::console_cmd::{ConsoleCmd, parse_console};
use crate::display::R;
use crate::scene::popup::{self, pick_projects};
use crate::scene::{
    AlertButton, Hit, InsetAction, Layout, Scene, TRACK_PITCH, inset, line_train_of,
};
use crate::textinput::TextInput;
use crate::view::{MAX_ZOOM, MIN_ZOOM, View, fit};

#[derive(Clone, PartialEq, Debug)]
pub struct ViewState {
    pub k: f32,
    pub ox: f32,
    pub oy: f32,
    /// Any session train of a line train; the line train is what is selected.
    pub selected: Option<TrainId>,
    pub hover: Option<Hit>,
    pub popup: Option<PopupState>,
    pub inset: Option<InsetState>,
    pub console: TextInput,
    pub console_focused: bool,
    pub radio_log_open: bool,
    pub radio_log: Vec<CardRow>,
    /// Rows scrolled back from the newest; 0 shows the newest.
    pub radio_log_back: usize,
    /// Rows ever pushed to the reply log, so the app can hand each new one to the
    /// conversation store once (M3c), even after old ones are dropped.
    pub radio_log_pushed: u64,
    /// Planner requests already announced in the log, so each start and end shows once.
    pub planning_seen: Vec<pelhaim_core::Planning>,
    pub paused: bool,
    /// The snapshot the board draws while paused; popups and the tray keep the live one.
    pub frozen: Option<Arc<Snapshot>>,
    /// Alerts already auto-opened once, so a dismissed one never pops up again by itself.
    pub shown: BTreeSet<AlertId>,
    /// The popup whose text field the console is typing into.
    pub field: Option<AlertId>,
    /// The inset's selected agent; `None` means its first row.
    pub inset_agent: Option<TrainId>,
    /// The console is addressed to one train, so its number is never typed.
    pub compose: Option<Compose>,
    /// The console takes a goal for this project, picked in the palette.
    pub plan_for: Option<String>,
    pub cmd_palette: Option<crate::cmdpal::PaletteState>,
    /// M3b: the open review modal.
    pub review: Option<ReviewView>,
    /// M3b: arrival cards, oldest first.
    pub arrivals: Vec<ArrivalCard>,
    /// M3c: the full-screen train view.
    pub train_view: Option<crate::train_view::TrainView>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct ArrivalCard {
    pub station: StationId,
    /// The window clock (`now_s`) when it arrived.
    pub at_s: f64,
}

/// Spec §8.1's tabs, in its order.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReviewTab {
    Summary,
    Changes,
    History,
    Checks,
    Decisions,
}

impl ReviewTab {
    pub const ALL: [ReviewTab; 5] = [
        ReviewTab::Summary,
        ReviewTab::Changes,
        ReviewTab::History,
        ReviewTab::Checks,
        ReviewTab::Decisions,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ReviewTab::Summary => "Summary",
            ReviewTab::Changes => "Changes",
            ReviewTab::History => "History",
            ReviewTab::Checks => "Checks",
            ReviewTab::Decisions => "Decisions",
        }
    }

    fn step(self, back: bool) -> ReviewTab {
        let n = Self::ALL.len();
        let i = Self::ALL.iter().position(|t| *t == self).unwrap_or(0);
        Self::ALL[if back { (i + n - 1) % n } else { (i + 1) % n }]
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ReviewView {
    pub station: StationId,
    pub tab: ReviewTab,
    /// The selected file in Changes.
    pub file: usize,
    /// First content row shown.
    pub scroll: usize,
    /// The selection when the modal opened, restored when it closes.
    pub restore: Option<TrainId>,
    /// Set each frame from the backend: there is no review to load.
    pub missing: Option<ReviewMissing>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Compose {
    pub train: TrainId,
    pub redirect: bool,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PopupState {
    pub alert: AlertId,
    pub highlighted: Option<usize>,
    pub picking_project: bool,
    /// First paged row shown (a PR's title and body, a command to permit).
    pub scroll: usize,
}

impl PopupState {
    pub fn new(alert: AlertId) -> Self {
        PopupState {
            alert,
            highlighted: None,
            picking_project: false,
            scroll: 0,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct InsetState {
    pub train: TrainId,
    pub opened_s: f64,
}

// By hand, not derived: a derived `k = 0` would collapse the whole board to a point (F30).
impl Default for ViewState {
    fn default() -> Self {
        ViewState {
            k: 1.0,
            ox: 0.0,
            oy: 0.0,
            selected: None,
            hover: None,
            popup: None,
            inset: None,
            console: TextInput::default(),
            console_focused: false,
            radio_log_open: false,
            radio_log: Vec::new(),
            radio_log_back: 0,
            radio_log_pushed: 0,
            planning_seen: Vec::new(),
            paused: false,
            frozen: None,
            shown: BTreeSet::new(),
            field: None,
            inset_agent: None,
            compose: None,
            plan_for: None,
            cmd_palette: None,
            review: None,
            arrivals: Vec::new(),
            train_view: None,
        }
    }
}

impl ViewState {
    pub fn view(&self) -> View {
        View {
            k: self.k,
            ox: self.ox,
            oy: self.oy,
        }
    }

    fn set_view(&mut self, v: View) {
        (self.k, self.ox, self.oy) = (v.k, v.ox, v.oy);
    }

    /// Zooms by `factor` keeping the board point under screen point `at` fixed.
    fn zoom_at(&mut self, factor: f32, at: (f32, f32)) {
        let k = (self.k * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let (u, w) = self.view().inv(at.0, at.1);
        self.set_view(View {
            k,
            ox: at.0 - u * k,
            oy: at.1 - w * k,
        });
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UiKey {
    Char(char),
    Enter,
    Esc,
    Tab,
    Backspace,
    Left,
    Right,
    Home,
    End,
    Up,
    Down,
    PageUp,
    PageDown,
    Space,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Mods {
    pub shift: bool,
    pub cmd: bool,
}

/// Printable console text arrives only as `Text` (F41); `Key(Char)` is for shortcuts.
#[derive(Clone, PartialEq, Debug)]
pub enum UiInput {
    Key(UiKey, Mods),
    Click { x: f32, y: f32, double: bool },
    Move { x: f32, y: f32 },
    Drag { dx: f32, dy: f32 },
    Scroll { dx: f32, dy: f32 },
    Zoom { factor: f32, at: (f32, f32) },
    Text(String),
    Preedit(Option<String>),
}

/// F40: no `Assign` action in M1; answering the Assign alert covers it.
/// F38: `Reveal` carries the raw cwd; the backend validates it before revealing.
/// `Command` carries the snapshot's `now` as `at`; the backend stamps the real time.
#[derive(Clone, PartialEq, Debug)]
pub enum UiAction {
    Command(Command),
    Answer(Answer),
    Dismiss(AlertId),
    Reopen(AlertId),
    LogDecision {
        alert: AlertId,
        project: Option<String>,
    },
    ExportPending,
    PauseKeepAwake,
    CopyToClipboard(String),
    Reveal(PathBuf),
    /// M3c `[Forget]`: deletes the saved conversation and never saves that session again.
    Forget(pelhaim_core::conversation::ConvTarget),
    Redraw,
}

pub const KEY_ZOOM: f32 = 1.25;
/// The reply log keeps this many rows; older ones are dropped.
pub const LOG_KEEP: usize = 500;
pub const LOG_PAGE: usize = 10;

/// Appends rows to the reply log, dropping the oldest past `LOG_KEEP`, and keeps a
/// scrolled-back view on the same rows.
pub fn log_push(view: &mut ViewState, rows: impl IntoIterator<Item = CardRow>) {
    let before = view.radio_log.len();
    view.radio_log.extend(rows);
    let added = view.radio_log.len() - before;
    view.radio_log_pushed += added as u64;
    if view.radio_log_back > 0 {
        view.radio_log_back += added;
    }
    let over = view.radio_log.len().saturating_sub(LOG_KEEP);
    view.radio_log.drain(..over);
    view.radio_log_back = view
        .radio_log_back
        .min(view.radio_log.len().saturating_sub(1));
}

/// The rows pushed since `seen` (a `radio_log_pushed` value) that are still in the log.
pub fn log_since(view: &ViewState, seen: u64) -> &[CardRow] {
    let new = view.radio_log_pushed.saturating_sub(seen);
    let n = usize::try_from(new)
        .unwrap_or(usize::MAX)
        .min(view.radio_log.len());
    &view.radio_log[view.radio_log.len() - n..]
}

fn log_scroll(view: &mut ViewState, rows: isize) {
    let max = view.radio_log.len().saturating_sub(1) as isize;
    view.radio_log_back = (view.radio_log_back as isize + rows).clamp(0, max) as usize;
}

/// Announces planner requests that started or ended since the last frame.
fn sync_planning(view: &mut ViewState, snap: &Snapshot) {
    let mut rows = Vec::new();
    for p in &snap.planning {
        if !view.planning_seen.iter().any(|s| s.id == p.id) {
            let what = if p.revising { "revising" } else { "planning" };
            rows.push(CardRow {
                mark: Mark::Pending,
                text: format!("… {what} {}: {}", p.project, p.goal),
            });
        }
    }
    for p in &view.planning_seen {
        if snap.planning.iter().any(|s| s.id == p.id) {
            continue;
        }
        let ready = snap.plans.values().any(|v| {
            v.plan.status == pelhaim_core::PlanStatus::Draft
                && v.plan.project == p.project
                && v.plan.goal == p.goal
        });
        rows.push(if ready {
            CardRow {
                mark: Mark::Done,
                text: format!("plan ready for review: {}", p.goal),
            }
        } else {
            CardRow {
                mark: Mark::Failed,
                text: format!("planner ended without a plan: {} (see alerts)", p.goal),
            }
        });
    }
    if !rows.is_empty() {
        log_push(view, rows);
    }
    view.planning_seen = snap.planning.clone();
}
pub const POPUP_PAGE: usize = 10;
pub const DECISION_CARDS: usize = 10;

pub fn sync(view: &mut ViewState, snap: &Snapshot) {
    sync_planning(view, snap);
    let present = |id: &AlertId| snap.alerts.iter().any(|a| &a.id == id);
    view.shown.retain(|id| present(id));
    if view.popup.as_ref().is_some_and(|p| !present(&p.alert)) {
        view.popup = None;
    }
    if view.popup.as_ref().map(|p| &p.alert) != view.field.as_ref() {
        view.field = None;
    }
    if view
        .inset
        .as_ref()
        .is_some_and(|i| !snap.trains.contains_key(&i.train))
    {
        view.inset = None;
    }
    if view.selected.is_some_and(|t| !snap.trains.contains_key(&t)) {
        view.selected = None;
    }
    // While a train view is open, another train's new alert shows in its strip instead,
    // and pops up once the view closes.
    let viewing = view
        .train_view
        .as_ref()
        .map(|tv| crate::train_view::members(snap, tv));
    if view.popup.is_none()
        && let Some(a) = snap.alerts.iter().find(|a| {
            a.state == AlertState::Open
                && !view.shown.contains(&a.id)
                && viewing
                    .as_ref()
                    .is_none_or(|m| a.train.is_some_and(|t| m.contains(&t)))
        })
    {
        view.popup = Some(PopupState::new(a.id.clone()));
        view.shown.insert(a.id.clone());
    }
}

pub fn on_input(
    view: &mut ViewState,
    scene: &Scene,
    snap: &Snapshot,
    layout: &Layout,
    viewport: (f32, f32),
    now_s: f64,
    ev: UiInput,
) -> Vec<UiAction> {
    match ev {
        UiInput::Key(k, m) if view.cmd_palette.is_some() => palette_key(view, snap, layout, k, m),
        UiInput::Key(UiKey::Char('k' | 'K'), m) if m.cmd => {
            open_palette(view);
            vec![]
        }
        UiInput::Key(k, m) if view.train_view.is_some() => {
            crate::train_view::train_view_key(view, snap, layout, viewport, k, m)
        }
        UiInput::Key(k, m) if view.console_focused => console_key(view, snap, layout, k, m),
        UiInput::Key(k, m) if view.review.is_some() => review_key(view, snap, k, m),
        UiInput::Key(k, m) => board_key(view, snap, layout, viewport, now_s, k, m),
        UiInput::Text(s) => {
            if view.console_focused {
                view.console.preedit = None;
                view.console.insert(&s);
            }
            vec![]
        }
        UiInput::Preedit(p) => {
            if view.console_focused {
                view.console.preedit = p;
            }
            vec![]
        }
        UiInput::Click { x, y, double } => match scene.hit_at(x, y).cloned() {
            Some(h) => {
                if let Some(out) = crate::train_view::train_view_click(view, snap, viewport, &h) {
                    return out;
                }
                click(view, snap, layout, h, double)
            }
            None => vec![],
        },
        UiInput::Move { x, y } => {
            let h = scene.hit_at(x, y).cloned();
            if h == view.hover {
                vec![]
            } else {
                view.hover = h;
                vec![UiAction::Redraw]
            }
        }
        UiInput::Scroll { dy, .. } if view.review.is_some() => {
            let rows = (-dy / REVIEW_SCROLL_PX).round() as isize;
            if let Some(rv) = view.review.as_mut() {
                rv.scroll = (rv.scroll as isize + rows).max(0) as usize;
            }
            vec![]
        }
        UiInput::Drag { .. } | UiInput::Zoom { .. } if view.review.is_some() => vec![],
        UiInput::Scroll { dy, .. } if view.train_view.is_some() => {
            crate::train_view::train_view_scroll(view, dy);
            vec![]
        }
        UiInput::Drag { .. } | UiInput::Zoom { .. } if view.train_view.is_some() => vec![],
        UiInput::Scroll { dy, .. } if view.radio_log_open && view.hover == Some(Hit::RadioLog) => {
            log_scroll(view, (dy / 11.0).round() as isize);
            vec![]
        }
        UiInput::Drag { dx, dy } | UiInput::Scroll { dx, dy } => {
            view.ox += dx;
            view.oy += dy;
            vec![]
        }
        UiInput::Zoom { factor, at } => {
            view.zoom_at(factor, at);
            vec![]
        }
    }
}

fn console_key(
    view: &mut ViewState,
    snap: &Snapshot,
    layout: &Layout,
    k: UiKey,
    m: Mods,
) -> Vec<UiAction> {
    console_key_in(view, snap, Some(layout), k, m)
}

/// The train view's talk box: compose and field keys only, so no layout (`/goto`) is needed.
pub(crate) fn console_key_talk(
    view: &mut ViewState,
    snap: &Snapshot,
    k: UiKey,
    m: Mods,
) -> Vec<UiAction> {
    console_key_in(view, snap, None, k, m)
}

fn console_key_in(
    view: &mut ViewState,
    snap: &Snapshot,
    layout: Option<&Layout>,
    k: UiKey,
    m: Mods,
) -> Vec<UiAction> {
    let c = &mut view.console;
    match k {
        UiKey::Esc => {
            view.console_focused = false;
            view.field = None;
            view.compose = None;
            view.plan_for = None;
        }
        UiKey::Enter => {
            if let Some(project) = view.plan_for.clone() {
                if c.text().trim().is_empty() {
                    return vec![];
                }
                let goal = c.take().trim().to_string();
                view.plan_for = None;
                log_push(
                    view,
                    [CardRow {
                        mark: Mark::Plain,
                        text: format!("▸ plan {project}: {}", pelhaim_core::sanitize_line(&goal)),
                    }],
                );
                view.radio_log_back = 0;
                return vec![UiAction::Command(Command::PlanGoal {
                    project,
                    goal,
                    at: snap.now,
                })];
            }
            if let Some(to) = view.compose {
                if c.text().trim().is_empty() {
                    return vec![];
                }
                let s = c.take();
                view.compose = None;
                return compose_send(view, snap, to, s);
            }
            let s = c.take();
            if let Some(id) = field_alert(view, snap) {
                // A note may start with `/` or `@`: the field takes the raw text.
                if s.trim().is_empty() {
                    return vec![];
                }
                view.field = None;
                return vec![UiAction::Answer(Answer {
                    alert_id: id,
                    choice: Choice::Text(s),
                    origin: Origin::Local,
                })];
            }
            view.field = None;
            return match layout {
                Some(layout) => run_command(view, snap, layout, parse_console(&s)),
                None => vec![],
            };
        }
        UiKey::Backspace => c.backspace(),
        UiKey::Left => c.left(),
        UiKey::Right => c.right(),
        UiKey::Home => c.home(),
        UiKey::End => c.end(),
        UiKey::Up if m.cmd => view.radio_log_open = !view.radio_log_open,
        UiKey::PageUp if view.radio_log_open => log_scroll(view, LOG_PAGE as isize),
        UiKey::PageDown if view.radio_log_open => log_scroll(view, -(LOG_PAGE as isize)),
        _ => {}
    }
    vec![]
}

fn run_command(
    view: &mut ViewState,
    snap: &Snapshot,
    layout: &Layout,
    cmd: ConsoleCmd,
) -> Vec<UiAction> {
    let card = |mark, text: &str| CardRow {
        mark,
        text: text.into(),
    };
    let cards = match cmd {
        ConsoleCmd::Empty => return vec![],
        ConsoleCmd::DecisionsExport => return vec![UiAction::ExportPending],
        ConsoleCmd::Goto(name) => match goto_top(snap, layout, &name) {
            Some(top) => {
                view.oy = -top * view.k;
                return vec![];
            }
            None => vec![card(Mark::Failed, &format!("no line named {name}"))],
        },
        ConsoleCmd::Decisions if snap.decisions_recent.is_empty() => {
            vec![card(Mark::Plain, "no decisions logged yet")]
        }
        ConsoleCmd::Decisions => snap
            .decisions_recent
            .iter()
            .take(DECISION_CARDS)
            .map(|d| {
                let mark = if d.written_to_md {
                    Mark::Done
                } else {
                    Mark::Pending
                };
                card(mark, &format!("{} {}: {}", d.date, d.project, d.title))
            })
            .collect(),
        ConsoleCmd::Mode => vec![
            card(Mark::Done, "observe"),
            if snap.launch_enabled {
                card(Mark::Done, "launch")
            } else {
                card(Mark::Pending, "launch (M2)")
            },
            card(Mark::Pending, "direct (M4)"),
        ],
        ConsoleCmd::Help => {
            let mut lines = vec!["/goto <line>", "/decisions", "/decisions export", "/mode"];
            if snap.launch_enabled {
                lines.push("/plan <project> <goal>");
            }
            lines.push("@<train> <text>");
            lines.into_iter().map(|s| card(Mark::Plain, s)).collect()
        }
        ConsoleCmd::Plan { project, goal } => {
            return vec![UiAction::Command(Command::PlanGoal {
                project,
                goal,
                at: snap.now,
            })];
        }
        ConsoleCmd::Train { number, text } => match driven_train(snap, &number) {
            Some(train) if !text.is_empty() => {
                return vec![UiAction::Command(Command::SendToTrain {
                    train,
                    text,
                    at: snap.now,
                })];
            }
            Some(_) => vec![card(Mark::Plain, HINT)],
            None => vec![card(
                Mark::Needs,
                "observed sessions are answered in their own terminal",
            )],
        },
        ConsoleCmd::Revise(text) => {
            if let Some(id) = open_review(view, snap) {
                return vec![UiAction::Answer(Answer {
                    alert_id: id,
                    choice: Choice::Text(text),
                    origin: Origin::Local,
                })];
            }
            if snap.launch_enabled {
                vec![card(Mark::Plain, HINT)]
            } else {
                vec![card(Mark::Failed, &format!("unknown command: {text}"))]
            }
        }
        ConsoleCmd::Unknown(s) => vec![card(Mark::Failed, &format!("unknown command: {s}"))],
    };
    log_push(view, cards);
    view.radio_log_back = 0;
    // The reply is only visible in the radio log, so a command that answers opens it.
    view.radio_log_open = true;
    vec![]
}

pub const HINT: &str = "type /plan <project> <goal>, or @<train> <text>";

/// Addresses the console to `train`, if pelhaim drives it.
pub fn start_compose(view: &mut ViewState, snap: &Snapshot, train: TrainId, redirect: bool) {
    if !snap.trains.get(&train).is_some_and(inset::drives) {
        return;
    }
    view.compose = Some(Compose { train, redirect });
    view.plan_for = None;
    view.field = None;
    view.console_focused = true;
}

fn compose_send(view: &mut ViewState, snap: &Snapshot, to: Compose, text: String) -> Vec<UiAction> {
    let Some(t) = snap.trains.get(&to.train).filter(|t| inset::drives(t)) else {
        log_push(
            view,
            [CardRow {
                mark: Mark::Failed,
                text: "not sent: pelhaim no longer drives that train".into(),
            }],
        );
        view.radio_log_open = true;
        return vec![];
    };
    let n = format_train_number(t.number);
    let (word, cmd) = if to.redirect {
        (
            "redirect",
            Command::Redirect {
                train: to.train,
                text: text.clone(),
                at: snap.now,
            },
        )
    } else {
        (
            "to",
            Command::SendToTrain {
                train: to.train,
                text: text.clone(),
                at: snap.now,
            },
        )
    };
    log_push(
        view,
        [CardRow {
            mark: Mark::Plain,
            text: format!("▸ {word} {n}: {}", pelhaim_core::sanitize_line(&text)),
        }],
    );
    view.radio_log_back = 0;
    vec![UiAction::Command(cmd)]
}

/// The agent a Message or Redirect from the board goes to: the inset's selected agent, else
/// the selected line train's first agent pelhaim drives.
fn compose_target(view: &ViewState, snap: &Snapshot) -> Option<TrainId> {
    if let Some(i) = &view.inset {
        return inset::selected_agent(snap, i.train, view.inset_agent)
            .filter(|id| snap.trains.get(id).is_some_and(inset::drives));
    }
    let sel = view.selected?;
    let members = line_train_of(snap, sel).map_or_else(|| vec![sel], |lt| lt.members.clone());
    members
        .into_iter()
        .find(|id| snap.trains.get(id).is_some_and(inset::drives))
}

/// `X` in the inset cancels the selected agent's newest queued message.
fn cancel_newest(view: &ViewState, snap: &Snapshot) -> Vec<UiAction> {
    let Some(train) = compose_target(view, snap) else {
        return vec![];
    };
    snap.queued
        .iter()
        .rev()
        .find(|q| q.train == train)
        .map(|q| UiAction::Command(Command::CancelQueued { train, id: q.id }))
        .into_iter()
        .collect()
}

/// A launched train pelhaim still drives (not taken over), by its shown number.
fn driven_train(snap: &Snapshot, number: &str) -> Option<TrainId> {
    snap.trains
        .values()
        .find(|t| format_train_number(t.number) == number && inset::drives(t))
        .map(|t| t.id)
}

/// The shown popup when it is a plan review the engine would still take an answer for.
fn open_review(view: &ViewState, snap: &Snapshot) -> Option<AlertId> {
    let ps = view.popup.as_ref()?;
    let a = find(snap, &ps.alert)?;
    let live = popup::buttons(snap, a)
        .iter()
        .any(|b| b.button == AlertButton::Edit && b.enabled);
    (matches!(a.kind, AlertKind::PlanReview { .. }) && live).then(|| a.id.clone())
}

/// The shown popup's field the console is typing into, while it still takes text.
fn field_alert(view: &ViewState, snap: &Snapshot) -> Option<AlertId> {
    let id = view.field.as_ref()?;
    let ps = view.popup.as_ref().filter(|p| &p.alert == id)?;
    let a = find(snap, &ps.alert)?;
    popup::buttons(snap, a)
        .iter()
        .any(|b| b.button == AlertButton::Field && b.enabled)
        .then(|| id.clone())
}

fn open_palette(view: &mut ViewState) {
    view.cmd_palette = Some(crate::cmdpal::PaletteState::default());
    view.console_focused = false;
}

fn palette_key(
    view: &mut ViewState,
    snap: &Snapshot,
    layout: &Layout,
    k: UiKey,
    m: Mods,
) -> Vec<UiAction> {
    use crate::cmdpal::{Stage, entries};
    let Some(st) = view.cmd_palette.as_mut() else {
        return vec![];
    };
    let n = entries(snap, st).len();
    match k {
        UiKey::Char('k' | 'K') if m.cmd => view.cmd_palette = None,
        _ if m.cmd => {}
        UiKey::Esc if st.stage == Stage::Actions => view.cmd_palette = None,
        UiKey::Esc => *st = crate::cmdpal::PaletteState::default(),
        UiKey::Up => st.highlighted = st.highlighted.saturating_sub(1),
        UiKey::Down => st.highlighted = (st.highlighted + 1).min(n.saturating_sub(1)),
        UiKey::Backspace => {
            st.filter.pop();
            st.highlighted = 0;
        }
        UiKey::Space => {
            st.filter.push(' ');
            st.highlighted = 0;
        }
        UiKey::Char(c) => {
            st.filter.push(c);
            st.highlighted = 0;
        }
        UiKey::Enter => {
            let i = st.highlighted;
            return palette_pick(view, snap, layout, i);
        }
        _ => {}
    }
    vec![]
}

fn palette_pick(view: &mut ViewState, snap: &Snapshot, layout: &Layout, i: usize) -> Vec<UiAction> {
    use crate::cmdpal::{Action, Pick, Stage, TrainAct, entries};
    let Some(st) = view.cmd_palette.as_mut() else {
        return vec![];
    };
    let Some(e) = entries(snap, st).into_iter().nth(i) else {
        return vec![];
    };
    let next = |stage| crate::cmdpal::PaletteState {
        stage,
        ..Default::default()
    };
    let cmd = match e.pick {
        Pick::Action(Action::PlanGoal) => {
            *st = next(Stage::Project);
            return vec![];
        }
        Pick::Action(Action::Train(a)) => {
            *st = next(Stage::Train(a));
            return vec![];
        }
        Pick::Action(Action::CancelQueued) => {
            *st = next(Stage::Queued);
            return vec![];
        }
        Pick::Action(Action::GotoLine) => {
            *st = next(Stage::Line);
            return vec![];
        }
        Pick::Action(Action::SavedConversations) => {
            let saved = st.saved.clone();
            *st = crate::cmdpal::PaletteState {
                saved,
                ..next(Stage::SavedProject)
            };
            return vec![];
        }
        Pick::SavedProject(ref p) => {
            let saved = st.saved.clone();
            *st = crate::cmdpal::PaletteState {
                saved,
                ..next(Stage::Saved(p.clone()))
            };
            return vec![];
        }
        Pick::Action(Action::Decisions) => Some(ConsoleCmd::Decisions),
        Pick::Action(Action::ExportDecisions) => Some(ConsoleCmd::DecisionsExport),
        Pick::Action(Action::Mode) => Some(ConsoleCmd::Mode),
        Pick::Action(Action::Help) => Some(ConsoleCmd::Help),
        _ => None,
    };
    view.cmd_palette = None;
    // Everything but a saved conversation or a queued message acts on the board (the
    // camera, the console, the reply log), so the train view closes first.
    if !matches!(e.pick, Pick::Saved(_) | Pick::Queued(..)) {
        crate::train_view::close_train_view(view);
    }
    if let Some(c) = cmd {
        return run_command(view, snap, layout, c);
    }
    let note = |view: &mut ViewState, text: String| {
        log_push(
            view,
            [CardRow {
                mark: Mark::Plain,
                text,
            }],
        );
        view.radio_log_back = 0;
    };
    match e.pick {
        Pick::Project(slug) => {
            view.plan_for = Some(slug);
            view.compose = None;
            view.field = None;
            view.console_focused = true;
            vec![]
        }
        Pick::Train(TrainAct::Stop, train) => {
            note(view, format!("▸ stop {}", e.label));
            vec![UiAction::Command(Command::StopTrain {
                train,
                at: snap.now,
            })]
        }
        Pick::Train(act, train) => {
            start_compose(view, snap, train, act == TrainAct::Redirect);
            vec![]
        }
        Pick::Queued(train, id) => {
            note(view, format!("▸ cancelled {}", e.label));
            vec![UiAction::Command(Command::CancelQueued { train, id })]
        }
        Pick::Line(key) => {
            if let Some(b) = layout.lines.iter().find(|b| b.key == key) {
                view.oy = -b.top * view.k;
            }
            vec![]
        }
        Pick::Saved(key) => {
            crate::train_view::open_train_view(
                view,
                snap,
                pelhaim_core::conversation::ConvTarget::Saved(key),
            );
            vec![]
        }
        Pick::Action(_) | Pick::SavedProject(_) => vec![],
    }
}

fn goto_top(snap: &Snapshot, layout: &Layout, name: &str) -> Option<f32> {
    let line = snap.lines.iter().find(|l| {
        l.name.eq_ignore_ascii_case(name)
            || match &l.key {
                LineKey::Project(slug) => slug.eq_ignore_ascii_case(name),
                LineKey::Dispatch => name.eq_ignore_ascii_case("dispatch"),
                LineKey::Unsorted => name.eq_ignore_ascii_case("unsorted"),
            }
    })?;
    layout
        .lines
        .iter()
        .find(|b| b.key == line.key)
        .map(|b| b.top)
}

fn board_key(
    view: &mut ViewState,
    snap: &Snapshot,
    layout: &Layout,
    viewport: (f32, f32),
    now_s: f64,
    k: UiKey,
    m: Mods,
) -> Vec<UiAction> {
    let centre = (viewport.0 / 2.0, viewport.1 / 2.0);
    if !m.cmd
        && let UiKey::Char(c) = k
        && let Some(b) = popup_letter(view, snap, c)
    {
        return press(view, snap, b);
    }
    if !m.cmd && view.popup.is_none() && view.inset.is_some() {
        match k {
            UiKey::Up => return select_agent(view, snap, -1),
            UiKey::Down => return select_agent(view, snap, 1),
            UiKey::Char(c) => {
                match c.to_ascii_lowercase() {
                    'm' | 'd' => {
                        if let Some(t) = compose_target(view, snap) {
                            start_compose(view, snap, t, c.eq_ignore_ascii_case(&'d'));
                        }
                        return vec![];
                    }
                    'x' => return cancel_newest(view, snap),
                    'v' => {
                        open_inset_train_view(view, snap);
                        return vec![];
                    }
                    _ => {}
                }
                let act = match c.to_ascii_lowercase() {
                    't' => Some(InsetAction::TakeOver),
                    's' => Some(InsetAction::Stop),
                    'r' => Some(InsetAction::Retry),
                    'o' => Some(InsetAction::OpenWorktree),
                    _ => None,
                };
                if let Some(act) = act {
                    return inset_act(view, snap, act, m.shift);
                }
            }
            _ => {}
        }
    }
    if !m.cmd
        && view.inset.is_none()
        && matches!(k, UiKey::Char('r' | 'R'))
        && let Some(sel) = view.selected
    {
        if let Some(st) = newest_reviewable(snap, sel) {
            open_stop_review(view, snap, st);
        }
        return vec![];
    }
    match k {
        UiKey::Char('=' | '+') if m.cmd => view.zoom_at(KEY_ZOOM, centre),
        UiKey::Char('-') if m.cmd => view.zoom_at(1.0 / KEY_ZOOM, centre),
        UiKey::Up if m.cmd => view.radio_log_open = !view.radio_log_open,
        _ if m.cmd => {}
        UiKey::Char('/') => {
            view.console_focused = true;
            view.console.insert("/");
        }
        UiKey::Char(c @ '1'..='9') => {
            let i = c as usize - '1' as usize;
            let ok = view
                .popup
                .as_ref()
                .is_some_and(|ps| option_enabled(snap, ps, i));
            if let Some(ps) = view.popup.as_mut().filter(|_| ok) {
                ps.highlighted = Some(i);
            }
        }
        UiKey::Char(c @ ('m' | 'M' | 'd' | 'D')) if view.popup.is_none() => {
            if let Some(t) = compose_target(view, snap) {
                start_compose(view, snap, t, c.eq_ignore_ascii_case(&'d'));
            }
        }
        UiKey::Char('0') => view.set_view(fit(layout.content, viewport)),
        UiKey::Char('f' | 'F') => {
            if let Some(r) = selection_rect(view, layout) {
                view.set_view(fit(r, viewport));
            }
        }
        UiKey::Char('j' | 'J') => step_selection(view, layout, 1),
        UiKey::Char('k' | 'K') => step_selection(view, layout, -1),
        UiKey::Space => {
            view.paused = !view.paused;
            view.frozen = view.paused.then(|| Arc::new(snap.clone()));
        }
        UiKey::Tab => return cycle_alerts(view, snap, m.shift),
        UiKey::PageDown | UiKey::PageUp if view.popup.is_some() => {
            let ps = view.popup.as_mut().expect("popup");
            let last = popup::paged_len(snap, ps).saturating_sub(1);
            ps.scroll = if k == UiKey::PageDown {
                (ps.scroll + POPUP_PAGE).min(last)
            } else {
                ps.scroll.saturating_sub(POPUP_PAGE)
            };
        }
        // An open popup takes the page keys first; the reply log gets them otherwise.
        UiKey::PageUp if view.radio_log_open => log_scroll(view, LOG_PAGE as isize),
        UiKey::PageDown if view.radio_log_open => log_scroll(view, -(LOG_PAGE as isize)),
        UiKey::Enter if view.popup.is_some() => return send_popup(view, snap),
        UiKey::Enter if view.inset.is_some() => open_inset_train_view(view, snap),
        UiKey::Enter => {
            if let Some(t) = view.selected.filter(|t| snap.trains.contains_key(t)) {
                view.inset = Some(InsetState {
                    train: t,
                    opened_s: now_s,
                });
                view.inset_agent = None;
            }
        }
        UiKey::Esc => {
            if view.popup.is_some() {
                return close_popup(view, snap);
            } else if view.inset.is_some() {
                view.inset = None;
            } else {
                view.selected = None;
            }
        }
        _ => {}
    }
    vec![]
}

/// Answer 1(a): `Enter` (or `[V]`) with the inset open opens the train view on the inset's
/// selected agent.
fn open_inset_train_view(view: &mut ViewState, snap: &Snapshot) {
    let Some(i) = &view.inset else {
        return;
    };
    let t = inset::selected_agent(snap, i.train, view.inset_agent).unwrap_or(i.train);
    crate::train_view::open_train_view(
        view,
        snap,
        pelhaim_core::conversation::ConvTarget::Train(t),
    );
}

fn find<'a>(snap: &'a Snapshot, id: &AlertId) -> Option<&'a Alert> {
    snap.alerts.iter().find(|a| &a.id == id)
}

/// Options an M1 popup can act on: an open, answerable Assign alert's targets, a launched
/// train's question, or the project picker. Observed questions are read-only, so digits do
/// nothing there.
fn option_count(snap: &Snapshot, ps: &PopupState) -> usize {
    if ps.picking_project {
        return pick_projects(snap).len();
    }
    match find(snap, &ps.alert) {
        Some(Alert {
            kind: AlertKind::AssignProject { options, .. },
            answerable: true,
            state: AlertState::Open | AlertState::Tray,
            ..
        }) => options.len(),
        Some(Alert {
            kind: AlertKind::Question { questions },
            answerable: true,
            state: AlertState::Open | AlertState::Tray,
            ..
        }) => questions.first().map_or(0, |q| q.options.len()),
        _ => 0,
    }
}

/// Whether option `i` of the shown popup can be answered: M1's options, or an enabled
/// numbered M2 button.
fn option_enabled(snap: &Snapshot, ps: &PopupState, i: usize) -> bool {
    if i < option_count(snap, ps) {
        return true;
    }
    !ps.picking_project
        && find(snap, &ps.alert).is_some_and(|a| {
            popup::buttons(snap, a)
                .iter()
                .any(|b| b.enabled && b.button == AlertButton::Option(i))
        })
}

/// The shown popup's enabled button for a letter key (`E`, `R`, `N`, `O`).
fn popup_letter(view: &ViewState, snap: &Snapshot, c: char) -> Option<(AlertId, AlertButton)> {
    let ps = view.popup.as_ref().filter(|p| !p.picking_project)?;
    let a = find(snap, &ps.alert)?;
    popup::buttons(snap, a)
        .into_iter()
        .find(|b| b.enabled && !b.key.is_ascii_digit() && b.key == c.to_ascii_uppercase())
        .map(|b| (a.id.clone(), b.button))
}

/// An alert popup opened over the train view: its letters, digits, `Enter` and page keys;
/// nothing reaches the board under the view.
pub(crate) fn popup_key(view: &mut ViewState, snap: &Snapshot, k: UiKey, m: Mods) -> Vec<UiAction> {
    if m.cmd {
        return vec![];
    }
    if let UiKey::Char(c) = k
        && let Some(b) = popup_letter(view, snap, c)
    {
        return press(view, snap, b);
    }
    let Some(ps) = view.popup.as_mut() else {
        return vec![];
    };
    match k {
        UiKey::Char(c @ '1'..='9') => {
            let i = c as usize - '1' as usize;
            if option_enabled(snap, ps, i) {
                ps.highlighted = Some(i);
            }
        }
        UiKey::Enter => return send_popup(view, snap),
        UiKey::PageDown | UiKey::PageUp => {
            let last = popup::paged_len(snap, ps).saturating_sub(1);
            ps.scroll = if k == UiKey::PageDown {
                (ps.scroll + POPUP_PAGE).min(last)
            } else {
                ps.scroll.saturating_sub(POPUP_PAGE)
            };
        }
        _ => {}
    }
    vec![]
}

fn press(view: &mut ViewState, snap: &Snapshot, (id, b): (AlertId, AlertButton)) -> Vec<UiAction> {
    alert_click(view, snap, id, b)
}

fn send_popup(view: &mut ViewState, snap: &Snapshot) -> Vec<UiAction> {
    let Some(ps) = view.popup.as_mut() else {
        return vec![];
    };
    if ps.picking_project {
        return match ps.highlighted {
            Some(i) => pick_project(ps, snap, i),
            None => vec![],
        };
    }
    let prefill = match find(snap, &ps.alert).map(|a| &a.kind) {
        Some(AlertKind::AssignProject { prefill, .. }) => *prefill,
        _ => None,
    };
    match ps.highlighted.or(prefill) {
        Some(i) if option_enabled(snap, ps, i) => vec![answer(&ps.alert, i)],
        _ => vec![],
    }
}

fn answer(id: &AlertId, i: usize) -> UiAction {
    UiAction::Answer(Answer {
        alert_id: id.clone(),
        choice: Choice::Options(vec![i]),
        origin: Origin::Local,
    })
}

fn pick_project(ps: &mut PopupState, snap: &Snapshot, i: usize) -> Vec<UiAction> {
    let Some((slug, _)) = pick_projects(snap).into_iter().nth(i) else {
        return vec![];
    };
    ps.picking_project = false;
    ps.highlighted = None;
    vec![UiAction::LogDecision {
        alert: ps.alert.clone(),
        project: Some(slug),
    }]
}

/// ✕ and Esc park an open alert in the tray; anything else just closes.
pub(crate) fn close_popup(view: &mut ViewState, snap: &Snapshot) -> Vec<UiAction> {
    let Some(ps) = view.popup.take() else {
        return vec![];
    };
    view.field = None;
    match find(snap, &ps.alert) {
        Some(a) if a.state == AlertState::Open => vec![UiAction::Dismiss(ps.alert)],
        _ => vec![],
    }
}

pub(crate) fn open_alert(view: &mut ViewState, snap: &Snapshot, id: &AlertId) -> Vec<UiAction> {
    view.popup = Some(PopupState::new(id.clone()));
    view.shown.insert(id.clone());
    match find(snap, id) {
        Some(a) if a.state == AlertState::Tray => vec![UiAction::Reopen(id.clone())],
        _ => vec![],
    }
}

/// Trains with an open alert, each once, ordered by their oldest open alert.
pub(crate) fn trains_with_open_alerts(snap: &Snapshot) -> Vec<(TrainId, AlertId)> {
    let mut out: Vec<(TrainId, AlertId)> = Vec::new();
    for a in snap.alerts.iter().filter(|a| a.is_open()) {
        if let Some(t) = a.train
            && snap.trains.contains_key(&t)
            && !out.iter().any(|(x, _)| *x == t)
        {
            out.push((t, a.id.clone()));
        }
    }
    out
}

fn cycle_alerts(view: &mut ViewState, snap: &Snapshot, back: bool) -> Vec<UiAction> {
    let list = trains_with_open_alerts(snap);
    let Some(i) = step(list.iter().map(|(t, _)| *t), view.selected, back) else {
        return vec![];
    };
    let (t, id) = list[i].clone();
    view.selected = Some(t);
    open_alert(view, snap, &id)
}

/// The index after (or before) `current` in `items`, wrapping; from nothing, the first
/// (or the last).
fn step(
    items: impl Iterator<Item = TrainId>,
    current: Option<TrainId>,
    back: bool,
) -> Option<usize> {
    let items: Vec<TrainId> = items.collect();
    let n = items.len();
    if n == 0 {
        return None;
    }
    Some(
        match current.and_then(|c| items.iter().position(|&t| t == c)) {
            Some(i) if back => (i + n - 1) % n,
            Some(i) => (i + 1) % n,
            None if back => n - 1,
            None => 0,
        },
    )
}

/// Drawn line trains in board order, by lead.
fn layout_order(layout: &Layout) -> Vec<TrainId> {
    layout
        .geoms
        .iter()
        .filter_map(|g| g.train.as_ref().map(|t| t.lead))
        .collect()
}

fn step_selection(view: &mut ViewState, layout: &Layout, dir: i32) {
    let order = layout_order(layout);
    let current = view
        .selected
        .and_then(|id| layout.geom_of(id))
        .and_then(|g| g.train.as_ref().map(|t| t.lead));
    if let Some(i) = step(order.iter().copied(), current, dir < 0) {
        view.selected = Some(order[i]);
    }
}

fn selection_rect(view: &ViewState, layout: &Layout) -> Option<R> {
    let g = layout.geom_of(view.selected?)?;
    let (top, bottom) = g
        .pts
        .iter()
        .fold((f32::MAX, f32::MIN), |(a, b), p| (a.min(p.1), b.max(p.1)));
    Some(R {
        x: g.x0(),
        y: top - TRACK_PITCH * 0.75,
        w: g.x1() - g.x0(),
        h: bottom - top + TRACK_PITCH,
    })
}

/// The alert a yellow tag opens: the one its shown session is waiting on, else the line
/// train's oldest open alert.
fn line_alert(snap: &Snapshot, t: TrainId) -> Option<AlertId> {
    let Some(lt) = line_train_of(snap, t) else {
        return train_alert(snap, t);
    };
    train_alert(snap, lt.shown).or_else(|| {
        snap.alerts
            .iter()
            .find(|a| a.train.is_some_and(|id| lt.has(id)) && a.is_open())
            .map(|a| a.id.clone())
    })
}

/// The alert a session's tag opens: the one it is waiting on, else its oldest open alert.
fn train_alert(snap: &Snapshot, t: TrainId) -> Option<AlertId> {
    let train = snap.trains.get(&t)?;
    if let TrainState::Waiting(id) = &train.state
        && find(snap, id).is_some_and(Alert::is_open)
    {
        return Some(id.clone());
    }
    snap.alerts
        .iter()
        .find(|a| a.train == Some(t) && a.is_open())
        .map(|a| a.id.clone())
}

fn click(
    view: &mut ViewState,
    snap: &Snapshot,
    layout: &Layout,
    h: Hit,
    double: bool,
) -> Vec<UiAction> {
    match h {
        Hit::Train(t) => {
            view.selected = Some(t);
            if double {
                // Answer 1(a): a double-click opens the train view; `Enter` the inset.
                crate::train_view::open_train_view(
                    view,
                    snap,
                    pelhaim_core::conversation::ConvTarget::Train(t),
                );
            } else if line_train_of(snap, t)
                .map(|lt| lt.state(snap).clone())
                .or_else(|| snap.trains.get(&t).map(|tr| tr.state.clone()))
                .is_some_and(|s| matches!(s, TrainState::Waiting(_) | TrainState::Stalled))
                && let Some(id) = line_alert(snap, t)
            {
                return open_alert(view, snap, &id);
            }
            vec![]
        }
        Hit::Alert { id, button } => alert_click(view, snap, id, button),
        Hit::TrayItem(id) => open_alert(view, snap, &id),
        Hit::Console => {
            view.console_focused = true;
            vec![]
        }
        Hit::RadioLog => vec![],
        Hit::PaletteRow(i) => palette_pick(view, snap, layout, i),
        Hit::Lamp => vec![UiAction::PauseKeepAwake],
        Hit::InsetAction(a) => {
            let train = view.inset.as_ref().and_then(|i| snap.trains.get(&i.train));
            match a {
                InsetAction::Close => {
                    view.inset = None;
                    vec![]
                }
                InsetAction::OpenCwd => train
                    .and_then(|t| t.cwd.as_ref())
                    .map(|c| UiAction::Reveal(PathBuf::from(c)))
                    .into_iter()
                    .collect(),
                InsetAction::CopySessionId => train
                    .map(|t| UiAction::CopyToClipboard(inset::session_id(t).into()))
                    .into_iter()
                    .collect(),
                InsetAction::Agent(id) => {
                    view.inset_agent = Some(id);
                    vec![]
                }
                InsetAction::Message | InsetAction::Redirect => {
                    if let Some(t) = compose_target(view, snap) {
                        start_compose(view, snap, t, a == InsetAction::Redirect);
                    }
                    vec![]
                }
                InsetAction::CancelQueued(train, id) => {
                    vec![UiAction::Command(Command::CancelQueued { train, id })]
                }
                InsetAction::TrainView => {
                    open_inset_train_view(view, snap);
                    vec![]
                }
                InsetAction::TakeOver
                | InsetAction::Stop
                | InsetAction::Retry
                | InsetAction::OpenWorktree => inset_act(view, snap, a, false),
            }
        }
        // M3b: a stop with something to review opens it; the others have no action yet.
        Hit::Station(st) => {
            open_stop_review(view, snap, st);
            vec![]
        }
        Hit::ReviewTab(tab) => {
            if let Some(rv) = view.review.as_mut() {
                rv.tab = tab;
                rv.scroll = 0;
            }
            vec![]
        }
        Hit::ReviewRow(i) => {
            if let Some(rv) = view.review.as_mut() {
                rv.file = i;
                rv.scroll = 0;
            }
            vec![]
        }
        Hit::ReviewClose => {
            close_review(view);
            vec![]
        }
        Hit::Arrival(st) => {
            view.arrivals.retain(|c| c.station != st);
            open_stop_review(view, snap, st);
            vec![]
        }
        Hit::Blocker | Hit::TrainViewRow(_) | Hit::TrainViewPanel(_) | Hit::TrainViewAct(_) => {
            vec![]
        }
    }
}

fn alert_click(
    view: &mut ViewState,
    snap: &Snapshot,
    id: AlertId,
    button: AlertButton,
) -> Vec<UiAction> {
    // The review modal shows its station's sign-off buttons without the popup open; they
    // act exactly as the popup's, so the popup becomes that alert's first.
    if view.review.is_some() && view.popup.as_ref().is_none_or(|p| p.alert != id) {
        view.popup = Some(PopupState::new(id.clone()));
        view.shown.insert(id.clone());
    }
    let Some(ps) = view.popup.as_mut().filter(|p| p.alert == id) else {
        return vec![];
    };
    match button {
        AlertButton::Option(i) if !ps.picking_project && option_enabled(snap, ps, i) => {
            ps.highlighted = Some(i);
            vec![answer(&id, i)]
        }
        AlertButton::Option(_) => vec![],
        AlertButton::ProjectPick(i) => pick_project(ps, snap, i),
        AlertButton::LogDecision => {
            let Some(a) = find(snap, &id) else {
                return vec![];
            };
            if matches!(
                decision_line(snap, a),
                LineKey::Dispatch | LineKey::Unsorted
            ) {
                ps.picking_project = true;
                ps.highlighted = None;
                vec![]
            } else {
                vec![UiAction::LogDecision {
                    alert: id,
                    project: None,
                }]
            }
        }
        AlertButton::Close | AlertButton::NotNow => close_popup(view, snap),
        AlertButton::OpenReview => {
            if let Some(AlertKind::Signoff { station, .. }) = find(snap, &id).map(|a| &a.kind) {
                open_stop_review(view, snap, *station);
            }
            vec![]
        }
        AlertButton::Edit
        | AlertButton::Field
        | AlertButton::RetryStation
        | AlertButton::RetryJob => {
            let Some(a) = find(snap, &id) else {
                return vec![];
            };
            if !popup::buttons(snap, a)
                .iter()
                .any(|b| b.enabled && b.button == button)
            {
                return vec![];
            }
            match (&a.kind, button) {
                (AlertKind::PlanReview { plan, .. }, AlertButton::Edit) => {
                    vec![UiAction::Command(Command::EditPlan {
                        plan: *plan,
                        at: snap.now,
                    })]
                }
                (_, AlertButton::Field) => {
                    view.field = Some(id);
                    view.console_focused = true;
                    vec![]
                }
                (_, AlertButton::RetryStation) => popup::failed_station(a)
                    .map(|station| {
                        UiAction::Command(Command::RetryStation {
                            station,
                            at: snap.now,
                        })
                    })
                    .into_iter()
                    .collect(),
                (_, AlertButton::RetryJob) => {
                    vec![UiAction::Command(Command::RetryJob { alert: id })]
                }
                _ => vec![],
            }
        }
        AlertButton::CopySessionId => find(snap, &id)
            .and_then(|a| a.train)
            .and_then(|t| snap.trains.get(&t))
            .map(|t| UiAction::CopyToClipboard(inset::session_id(t).into()))
            .into_iter()
            .collect(),
    }
}

/// F39: the engine files a decision under the train's current line; `alert.line` is only
/// the fallback, since an Assign alert's line is still Unsorted after the answer.
fn decision_line<'a>(snap: &'a Snapshot, a: &'a Alert) -> &'a LineKey {
    a.train
        .and_then(|t| snap.trains.get(&t))
        .and_then(|t| snap.tracks.get(&t.track))
        .map_or(&a.line, |tr| &tr.line)
}

fn select_agent(view: &mut ViewState, snap: &Snapshot, dir: i32) -> Vec<UiAction> {
    let Some(t) = view.inset.as_ref().map(|i| i.train) else {
        return vec![];
    };
    let rows = inset::agents(snap, t);
    let Some(cur) = inset::selected_agent(snap, t, view.inset_agent) else {
        return vec![];
    };
    let i = rows.iter().position(|&r| r == cur).unwrap_or(0);
    let j = if dir < 0 {
        i.saturating_sub(1)
    } else {
        (i + 1).min(rows.len() - 1)
    };
    view.inset_agent = Some(rows[j]);
    vec![]
}

/// An inset action on the selected agent, only if `inset::agent_actions` offers it.
fn inset_act(view: &ViewState, snap: &Snapshot, act: InsetAction, force: bool) -> Vec<UiAction> {
    let Some(t) = view.inset.as_ref().map(|i| i.train) else {
        return vec![];
    };
    let Some(agent) =
        inset::selected_agent(snap, t, view.inset_agent).and_then(|id| snap.trains.get(&id))
    else {
        return vec![];
    };
    if !inset::agent_actions(snap, agent)
        .iter()
        .any(|(a, _)| *a == act)
    {
        return vec![];
    }
    let (train, at) = (agent.id, snap.now);
    let c = match act {
        InsetAction::TakeOver => Command::TakeOver { train, force, at },
        InsetAction::Stop => Command::StopTrain { train, at },
        InsetAction::OpenWorktree => Command::OpenWorktree { train },
        InsetAction::Retry => match inset::agent_station(snap, agent) {
            Some(station) => Command::RetryStation { station, at },
            None => return vec![],
        },
        _ => return vec![],
    };
    vec![UiAction::Command(c)]
}

/// Wheel pixels per review row.
const REVIEW_SCROLL_PX: f32 = 18.0;
pub const REVIEW_PAGE: usize = 20;

/// A stop with something to review (spec §8.1): a planned one once it is checking, awaiting
/// sign-off or done; an observed one once it has a window (it closed, or a later stop began).
pub fn reviewable(snap: &Snapshot, station: StationId) -> bool {
    let Some(st) = snap.stations.get(&station) else {
        return false;
    };
    match st.plan {
        Some(_) => matches!(
            st.status,
            StationStatus::Checking | StationStatus::AwaitingSignoff | StationStatus::Done
        ),
        None => pelhaim_core::review::observed_window(snap, station).is_some(),
    }
}

/// The reviewable stops of `station`'s line (every track on it), oldest first.
pub fn line_reviewables(snap: &Snapshot, line: &LineKey) -> Vec<StationId> {
    let mut out: Vec<(pelhaim_core::Ts, StationId)> = snap
        .tracks
        .values()
        .filter(|t| &t.line == line)
        .flat_map(|t| t.stations.iter().copied())
        .filter(|id| reviewable(snap, *id))
        .filter_map(|id| snap.stations.get(&id).map(|s| (s.started, id)))
        .collect();
    out.sort();
    out.into_iter().map(|(_, id)| id).collect()
}

fn station_line(snap: &Snapshot, station: StationId) -> Option<&LineKey> {
    let st = snap.stations.get(&station)?;
    snap.tracks.get(&st.track).map(|t| &t.line)
}

/// Answer 1(a): `R` opens the selected train's line's newest reviewable stop.
fn newest_reviewable(snap: &Snapshot, train: TrainId) -> Option<StationId> {
    let t = snap.trains.get(&train)?;
    let line = &snap.tracks.get(&t.track)?.line;
    line_reviewables(snap, line).last().copied()
}

pub fn open_stop_review(view: &mut ViewState, snap: &Snapshot, station: StationId) {
    if !reviewable(snap, station) {
        return;
    }
    let restore = match &view.review {
        Some(rv) => rv.restore,
        None => view.selected,
    };
    view.review = Some(ReviewView {
        station,
        tab: ReviewTab::Summary,
        file: 0,
        scroll: 0,
        restore,
        missing: None,
    });
    view.cmd_palette = None;
    view.console_focused = false;
}

fn close_review(view: &mut ViewState) {
    if let Some(rv) = view.review.take() {
        view.selected = rv.restore;
    }
}

/// The sign-off alert for the modal's station, while its buttons would act.
pub fn review_signoff(snap: &Snapshot, station: StationId) -> Option<&Alert> {
    snap.alerts.iter().find(|a| {
        a.is_open()
            && matches!(a.kind, AlertKind::Signoff { station: s, .. } if s == station)
            && popup::buttons(snap, a)
                .iter()
                .any(|b| b.enabled && b.button == AlertButton::Option(0))
    })
}

pub(crate) fn review_key(
    view: &mut ViewState,
    snap: &Snapshot,
    k: UiKey,
    m: Mods,
) -> Vec<UiAction> {
    let Some(rv) = view.review.as_mut() else {
        return vec![];
    };
    match k {
        _ if m.cmd => {}
        UiKey::Esc => close_review(view),
        UiKey::Left => {
            rv.tab = rv.tab.step(true);
            rv.scroll = 0;
        }
        UiKey::Right => {
            rv.tab = rv.tab.step(false);
            rv.scroll = 0;
        }
        UiKey::Tab => {
            rv.tab = rv.tab.step(m.shift);
            rv.scroll = 0;
        }
        UiKey::Up if rv.tab == ReviewTab::Changes => {
            rv.file = rv.file.saturating_sub(1);
            rv.scroll = 0;
        }
        UiKey::Down if rv.tab == ReviewTab::Changes => {
            rv.file += 1;
            rv.scroll = 0;
        }
        UiKey::PageUp => rv.scroll = rv.scroll.saturating_sub(REVIEW_PAGE),
        UiKey::PageDown => rv.scroll += REVIEW_PAGE,
        UiKey::Char(c @ ('[' | ']')) => {
            let station = rv.station;
            if let Some(line) = station_line(snap, station) {
                let list = line_reviewables(snap, line);
                if let Some(i) = list.iter().position(|s| *s == station) {
                    let j = if c == '[' {
                        i.checked_sub(1)
                    } else {
                        Some(i + 1)
                    };
                    if let Some(&next) = j.and_then(|j| list.get(j)) {
                        open_stop_review(view, snap, next);
                    }
                }
            }
        }
        // Answer 2(a): the sign-off popup's own buttons; `R` here is Reject, never Retry.
        UiKey::Char(c @ ('1' | 'r' | 'R')) => {
            if let Some(a) = review_signoff(snap, rv.station) {
                let button = if c == '1' {
                    AlertButton::Option(0)
                } else {
                    AlertButton::Field
                };
                let id = a.id.clone();
                return alert_click(view, snap, id, button);
            }
        }
        _ => {}
    }
    vec![]
}

/// Keeps the modal's file and scroll inside the loaded review; called each frame before the
/// scene is built, since input has no review to measure against.
pub fn clamp_review(
    view: &mut ViewState,
    snap: &Snapshot,
    loaded: Option<&LoadedReview>,
    missing: Option<ReviewMissing>,
    viewport_w: f32,
) {
    let Some(rv) = view.review.as_mut() else {
        return;
    };
    if !reviewable(snap, rv.station) {
        close_review(view);
        return;
    }
    rv.missing = if loaded.is_some() { None } else { missing };
    let Some(l) = loaded else {
        return;
    };
    rv.file = rv.file.min(l.review.files.len().saturating_sub(1));
    let width = crate::scene::review::scroll_chars(viewport_w, rv.tab);
    let rows = crate::scene::review::content_rows(snap, rv, l, width).len();
    rv.scroll = rv.scroll.min(rows.saturating_sub(1));
}

/// Adds a card for each stop a train reached between the last two frames (answer 1(b):
/// shown 5 s) and drops expired ones. A stop must be in `prev`, so a restart shows none.
pub fn sync_arrivals(view: &mut ViewState, prev: &Snapshot, next: &Snapshot, now_s: f64) {
    view.arrivals.retain(|c| {
        crate::scene::arrival::live(c, now_s) && next.stations.contains_key(&c.station)
    });
    for st in next.stations.values() {
        if pelhaim_core::review::is_arrival(prev, next, st.id)
            && pelhaim_core::review::closed_recently(next, st.id)
        {
            view.arrivals.retain(|c| c.station != st.id);
            view.arrivals.push(ArrivalCard {
                station: st.id,
                at_s: now_s,
            });
        }
    }
}

/// When the next card expires, on the window clock, so the window can wake for it even
/// with nothing else animating.
pub fn next_arrival_expiry(view: &ViewState) -> Option<f64> {
    view.arrivals
        .iter()
        .map(|c| c.at_s + crate::scene::arrival::ARRIVAL_S)
        .reduce(f64::min)
}
