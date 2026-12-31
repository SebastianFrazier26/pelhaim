//! M3c: the full-screen train view (spec §8.2), in normal lettering (`Prim::Text`): progress,
//! conversation, decisions and talk.

use pelhaim_core::conversation::{ChecklistState, ConvStatus, ConvTarget, RowKind};
use pelhaim_core::{
    AlertId, AlertKind, Snapshot, StationId, StationStatus, Tool, Ts, format_train_number,
    truncate_chars,
};

use super::review::{LOADING, clean};
use super::{Hit, InsetAction, OVERLAY_K, Scene, SceneInput, current_station, line_name, wrap};
use crate::color::Rgba;
use crate::display::{Prim, R, TextStyle};
use crate::input::ViewState;
use crate::palette::{Palette, PaletteKind};
use crate::train_view::{Panel, TrainView, TvAct, members, other_waiting};

pub const SIZE: f32 = 14.0;
const MARGIN: f32 = 16.0;
const GAP: f32 = 16.0;
const PROGRESS_FRAC: f32 = 0.28;
const DECISIONS_FRAC: f32 = 0.24;
const TALK_ROWS: f32 = 4.0;
const HIGHLIGHT_ALPHA: f32 = 0.35;

/// Spec wording, exact.
pub const PANELS: [&str; 4] = ["progress", "conversation", "decisions", "talk"];
pub const OBSERVED: &str = "answer in its own terminal";
pub const FORGET: &str = "[Forget]";
/// Proposals (plan Task 10).
pub const SAVED_READ_ONLY: &str = "saved conversation, read-only";
pub const FORGET_ASK: &str = "Forget this train's saved conversation?";
/// Proposals (M3c build): wording the plan did not give.
pub const FORGET_ASK_SAVED: &str = "Forget this saved conversation?";
pub const SAVED_TITLE: &str = "SAVED CONVERSATION";
pub const NOW: &str = "now: ";
pub const FORGET_YES: &str = "[1] Forget";
pub const FORGET_NO: &str = "[N] Not now";
/// Proposals (M3c build): wording the plan did not give.
pub const NOTHING_SAVED: &str = "no saved conversation";
pub const NO_DECISIONS: &str = "no decisions yet";
pub const TALK_HINT: [(&str, TvAct); 3] = [
    ("[M] message", TvAct::Message),
    ("[D] redirect", TvAct::Redirect),
    ("[S] stop", TvAct::Stop),
];

pub fn earlier_text(n: u64) -> String {
    format!("+{n} earlier (not loaded)")
}

/// Proposal (plan Task 10) for a train's alert; an alert with no train (a Failure) names its
/// line and kind instead (proposal, M3c build).
pub fn waiting_strip(
    snap: &Snapshot,
    train: Option<pelhaim_core::TrainId>,
    alert: &AlertId,
) -> Option<String> {
    if let Some(t) = train.and_then(|t| snap.trains.get(&t)) {
        return Some(format!(
            "{} {} waiting on you · Tab",
            format_train_number(t.number),
            super::train_line(snap, t).to_uppercase()
        ));
    }
    let a = snap.alerts.iter().find(|a| &a.id == alert)?;
    Some(format!(
        "{} {} waiting on you · Tab",
        super::popup::alert_line(snap, a).to_uppercase(),
        a.kind.tab()
    ))
}

fn style(color: Rgba) -> TextStyle {
    TextStyle {
        size: SIZE,
        color,
        mono: true,
    }
}

fn advance() -> f32 {
    style(Rgba([0; 4])).advance()
}

pub fn line_h() -> f32 {
    style(Rgba([0; 4])).line_height()
}

fn chars(w: f32) -> usize {
    (w / advance()).floor().max(1.0) as usize
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Label,
    Dim,
    Work,
    Wait,
    Fail,
    Done,
}

impl Tone {
    fn rgba(self, p: &Palette) -> Rgba {
        match self {
            Tone::Label => p.label,
            Tone::Dim => p.glyph,
            Tone::Work => p.work,
            Tone::Wait => p.wait,
            Tone::Fail => p.fail,
            Tone::Done => p.done,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct TvLine {
    /// The conversation row a line belongs to.
    pub row: Option<usize>,
    pub text: String,
    pub tone: Tone,
    pub hit: Option<Hit>,
    pub highlight: bool,
}

impl TvLine {
    fn new(text: impl Into<String>, tone: Tone) -> TvLine {
        TvLine {
            row: None,
            text: text.into(),
            tone,
            hit: None,
            highlight: false,
        }
    }
}

/// Screen-space panel rects (each with its header row) and the conversation's size in
/// lines and chars, which input measures with too.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Geom {
    pub frame: R,
    pub title_y: f32,
    pub strip_y: f32,
    pub progress: R,
    pub conv: R,
    pub decisions: R,
    pub talk: R,
    pub conv_rows: usize,
    pub conv_chars: usize,
}

/// The content of a panel: below its header row.
pub fn content(r: R) -> R {
    let h = line_h() + 6.0;
    R {
        y: r.y + h,
        h: (r.h - h).max(0.0),
        ..r
    }
}

pub fn geom(inp: &SceneInput) -> Geom {
    let bottom = super::console::geom(inp).strip.y * OVERLAY_K;
    let (w, lh) = (inp.viewport.0, line_h());
    let frame = R {
        x: 0.0,
        y: 0.0,
        w,
        h: bottom,
    };
    let title_y = MARGIN;
    let strip_y = title_y + lh;
    let top = strip_y + lh + 10.0;
    let talk_h = (TALK_ROWS + 1.0) * lh + 6.0;
    let talk_y = (bottom - MARGIN - talk_h).max(top);
    let panels_h = (talk_y - GAP - top).max(0.0);
    let inner = (w - 2.0 * MARGIN).max(0.0);
    let pw = (inner * PROGRESS_FRAC).floor();
    let dw = (inner * DECISIONS_FRAC).floor();
    let progress = R {
        x: MARGIN,
        y: top,
        w: pw,
        h: panels_h,
    };
    let decisions = R {
        x: w - MARGIN - dw,
        y: top,
        w: dw,
        h: panels_h,
    };
    let cx = progress.x + pw + GAP;
    let conv = R {
        x: cx,
        y: top,
        w: (decisions.x - GAP - cx).max(advance()),
        h: panels_h,
    };
    let talk = R {
        x: MARGIN,
        y: talk_y,
        w: inner,
        h: talk_h,
    };
    let c = content(conv);
    Geom {
        frame,
        title_y,
        strip_y,
        progress,
        conv,
        decisions,
        talk,
        conv_rows: (c.h / lh).floor().max(0.0) as usize,
        conv_chars: chars(c.w),
    }
}

/// As `geom`, from what input has.
pub fn geom_for(snap: &Snapshot, view: &ViewState, viewport: (f32, f32)) -> Geom {
    geom(&SceneInput {
        snap,
        view,
        viewport,
        now_s: 0.0,
        palette: PaletteKind::Matte,
        reduced_motion: false,
        review: None,
    })
}

fn wrapped(out: &mut Vec<TvLine>, text: &str, first: &str, rest: &str, width: usize, tone: Tone) {
    let inner = width.saturating_sub(first.chars().count()).max(1);
    let mut lines = Vec::new();
    for para in text.lines() {
        lines.extend(wrap(&clean(para), inner));
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    for (i, l) in lines.into_iter().enumerate() {
        let lead = if i == 0 { first } else { rest };
        out.push(TvLine::new(format!("{lead}{l}"), tone));
    }
}

/// The conversation as display lines, oldest first; each line knows its row.
pub fn conv_lines(tv: &TrainView, width: usize) -> Vec<TvLine> {
    let mut out = Vec::new();
    let l = match &tv.status {
        ConvStatus::Ready(l) => l,
        ConvStatus::Loading => return vec![TvLine::new(LOADING, Tone::Dim)],
        ConvStatus::Missing => return vec![TvLine::new(NOTHING_SAVED, Tone::Dim)],
    };
    if l.rows.is_empty() && !l.earlier {
        return vec![TvLine::new(NOTHING_SAVED, Tone::Dim)];
    }
    if l.earlier {
        out.push(TvLine::new(earlier_text(l.earlier_records), Tone::Dim));
    }
    for (i, r) in l.rows.iter().enumerate() {
        let start = out.len();
        let open = tv.is_open(i);
        match r.kind {
            RowKind::Owner => wrapped(&mut out, &r.text, "▸ ", "  ", width, Tone::Work),
            RowKind::Agent => wrapped(&mut out, &r.text, "", "", width, Tone::Label),
            RowKind::ToolCall | RowKind::System => {
                let text = truncate_chars(&clean(&r.text), width.saturating_sub(2).max(1));
                out.push(TvLine::new(format!("· {text}"), Tone::Dim));
            }
            RowKind::ToolResult => {
                let mark = match (&r.fold, open) {
                    (None, _) => "",
                    (Some(_), false) => " ▸",
                    (Some(_), true) => " ▾",
                };
                let text = truncate_chars(&clean(&r.text), width.saturating_sub(4).max(1));
                out.push(TvLine::new(format!("  {text}{mark}"), Tone::Dim));
                if let (Some(body), true) = (&r.fold, open) {
                    for para in body.lines() {
                        let w = wrap(&clean(para), width.saturating_sub(4).max(1));
                        if w.is_empty() {
                            out.push(TvLine::new("", Tone::Dim));
                        }
                        out.extend(
                            w.into_iter()
                                .map(|t| TvLine::new(format!("    {t}"), Tone::Dim)),
                        );
                    }
                }
            }
            RowKind::Marker => {
                let text = truncate_chars(&clean(&r.text), width.saturating_sub(2).max(1));
                out.push(TvLine::new(format!("— {text}"), Tone::Wait));
            }
        }
        for line in &mut out[start..] {
            line.row = Some(i);
            line.hit = Some(Hit::TrainViewRow(i));
            line.highlight = tv.row == Some(i) && tv.focus == Panel::Conversation;
        }
    }
    out
}

fn local(snap: &Snapshot, at: Ts, fmt: &str) -> String {
    chrono::FixedOffset::east_opt(snap.utc_offset_secs).map_or_else(
        || at.format(fmt).to_string(),
        |o| at.with_timezone(&o).format(fmt).to_string(),
    )
}

/// The stops the progress panel lists, in line order.
pub fn progress_stops(snap: &Snapshot, tv: &TrainView) -> Vec<StationId> {
    tv.train()
        .and_then(|t| snap.trains.get(&t))
        .and_then(|t| snap.tracks.get(&t.track))
        .map(|tr| tr.stations.clone())
        .unwrap_or_default()
}

pub fn tool_name(t: Option<Tool>) -> &'static str {
    match t {
        Some(Tool::Claude) => "claude",
        Some(Tool::Codex) => "codex",
        None => "pelhaim",
    }
}

fn progress_lines(snap: &Snapshot, tv: &TrainView, width: usize) -> Vec<TvLine> {
    let mut out = Vec::new();
    let train = tv.train().and_then(|t| snap.trains.get(&t));
    let Some(t) = train else {
        if let ConvStatus::Ready(l) = &tv.status {
            let f = &l.file;
            out.push(TvLine::new(
                format!("{} · {}", tool_name(f.tool), f.kind.as_str()),
                Tone::Label,
            ));
            out.push(TvLine::new(
                format!(
                    "{} – {}",
                    local(snap, f.first_at, "%Y-%m-%d %H:%M"),
                    local(snap, f.last_at, "%Y-%m-%d %H:%M")
                ),
                Tone::Dim,
            ));
        }
        return out;
    };
    let here = current_station(snap, t);
    for (i, id) in progress_stops(snap, tv).into_iter().enumerate() {
        let Some(st) = snap.stations.get(&id) else {
            continue;
        };
        let (glyph, tone) = match st.status {
            StationStatus::Done => ("✓", Tone::Done),
            StationStatus::Active => ("▸", Tone::Work),
            StationStatus::Checking | StationStatus::AwaitingSignoff => ("▸", Tone::Wait),
            StationStatus::Failed => ("×", Tone::Fail),
            StationStatus::Skipped => ("–", Tone::Dim),
            StationStatus::Pending | StationStatus::Ready => ("□", Tone::Dim),
        };
        let start = out.len();
        let title = truncate_chars(&clean(&st.title), width.saturating_sub(2).max(1));
        out.push(TvLine::new(format!("{glyph} {title}"), tone));
        let mut when = format!("  {}–", local(snap, st.started, "%H:%M"));
        if let Some(c) = st.closed {
            when.push_str(&local(snap, c, "%H:%M"));
        }
        if let Some(clock) = super::lines::station_clock(snap, st, here == Some(id)) {
            when.push_str("  ");
            when.push_str(&clock);
        }
        out.push(TvLine::new(truncate_chars(&when, width), Tone::Dim));
        let reviewable = crate::input::reviewable(snap, id);
        for line in &mut out[start..] {
            line.highlight = tv.focus == Panel::Progress && tv.progress_sel == i;
            if reviewable {
                line.hit = Some(Hit::Station(id));
            }
        }
    }
    if let Some(cl) = t.checklist.as_ref().filter(|c| !c.items.is_empty()) {
        out.push(TvLine::new("", Tone::Dim));
        for item in &cl.items {
            let (glyph, tone) = match item.state {
                ChecklistState::Pending => ("□ ", Tone::Label),
                ChecklistState::Active => ("▸ ", Tone::Work),
                ChecklistState::Done => ("✓ ", Tone::Done),
            };
            wrapped(&mut out, &item.text, glyph, "  ", width, tone);
        }
    }
    if let Some(tool) = &t.current_tool {
        out.push(TvLine::new("", Tone::Dim));
        wrapped(&mut out, tool, NOW, "     ", width, Tone::Work);
    }
    out
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DecisionItem {
    Alert(AlertId),
    /// An index into the loaded conversation's decisions.
    Decision(usize),
}

/// Open alerts first (they wait on the owner), then decisions, newest first.
pub fn decision_items(snap: &Snapshot, tv: &TrainView) -> Vec<DecisionItem> {
    let m = members(snap, tv);
    let mut out: Vec<DecisionItem> = snap
        .alerts
        .iter()
        .filter(|a| a.is_open() && a.train.is_some_and(|t| m.contains(&t)))
        .map(|a| DecisionItem::Alert(a.id.clone()))
        .collect();
    if let ConvStatus::Ready(l) = &tv.status {
        out.extend((0..l.decisions.len()).map(DecisionItem::Decision));
    }
    out
}

fn decision_lines(snap: &Snapshot, tv: &TrainView, width: usize) -> Vec<TvLine> {
    let mut out = Vec::new();
    let items = decision_items(snap, tv);
    if items.is_empty() {
        out.push(TvLine::new(NO_DECISIONS, Tone::Dim));
    }
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(TvLine::new("", Tone::Dim));
        }
        let first = out.len();
        let mut hit = None;
        match item {
            DecisionItem::Alert(id) => {
                let Some(a) = snap.alerts.iter().find(|a| &a.id == id) else {
                    continue;
                };
                let text = match &a.kind {
                    AlertKind::Question { questions } => questions.first().map_or_else(
                        || a.kind.tab().to_string(),
                        |q| format!("{}: {}", a.kind.tab(), q.question),
                    ),
                    k => k.tab().to_string(),
                };
                wrapped(&mut out, &text, "▲ ", "  ", width, Tone::Wait);
                hit = Some(Hit::TrayItem(id.clone()));
            }
            DecisionItem::Decision(j) => {
                let ConvStatus::Ready(l) = &tv.status else {
                    continue;
                };
                let Some(d) = l.decisions.get(*j) else {
                    continue;
                };
                wrapped(
                    &mut out,
                    &format!("{} {}", d.date, d.title),
                    "",
                    "  ",
                    width,
                    Tone::Label,
                );
                wrapped(&mut out, &d.why, "  ", "  ", width, Tone::Dim);
            }
        }
        let selected = tv.focus == Panel::Decisions && tv.decisions_sel == i;
        for line in &mut out[first..] {
            line.highlight = selected;
            line.hit = hit.clone();
        }
    }
    out
}

/// What the talk panel shows under its header.
fn talk_lines(snap: &Snapshot, tv: &TrainView) -> (Vec<TvLine>, bool) {
    let train = tv.train().and_then(|t| snap.trains.get(&t));
    let Some(t) = train else {
        return (vec![TvLine::new(SAVED_READ_ONLY, Tone::Dim)], false);
    };
    if !super::inset::drives(t) {
        return (vec![TvLine::new(OBSERVED, Tone::Dim)], false);
    }
    let mut out = Vec::new();
    let queued: Vec<_> = snap.queued.iter().filter(|q| q.train == t.id).collect();
    let cap = (TALK_ROWS as usize).saturating_sub(1);
    for q in queued.iter().take(cap) {
        out.push(TvLine {
            hit: Some(Hit::InsetAction(InsetAction::CancelQueued(q.train, q.id))),
            ..TvLine::new(super::inset::queued_row(q), Tone::Label)
        });
    }
    (out, true)
}

pub fn title(snap: &Snapshot, tv: &TrainView) -> String {
    if let Some(t) = tv.train().and_then(|t| snap.trains.get(&t)) {
        let mut s = format!(
            "TRAIN {} {}",
            format_train_number(t.number),
            super::train_line(snap, t).to_uppercase()
        );
        if let Some(st) = super::station_title(snap, t) {
            s.push_str(" · ");
            s.push_str(&clean(&st));
        }
        return s;
    }
    let project = match (&tv.status, &tv.target) {
        (ConvStatus::Ready(l), _) => project_name(snap, &l.file.project),
        (_, ConvTarget::Saved(k)) => k.0.clone(),
        _ => String::new(),
    };
    format!("{SAVED_TITLE} · {}", project.to_uppercase())
}

/// A saved project folder's display name: the line's name when it has one.
pub fn project_name(snap: &Snapshot, folder: &str) -> String {
    match folder {
        "_unsorted" => line_name(snap, &pelhaim_core::LineKey::Unsorted),
        pelhaim_core::DISPATCH_SLUG => line_name(snap, &pelhaim_core::LineKey::Dispatch),
        slug => line_name(snap, &pelhaim_core::LineKey::Project(slug.into())),
    }
}

fn text(out: &mut Scene, x: f32, y: f32, w: f32, s: &str, color: Rgba) {
    out.list.prims.push(Prim::Text {
        r: R {
            x,
            y,
            w: w.max(0.0),
            h: line_h(),
        },
        text: s.to_string(),
        style: style(color),
    });
}

fn rect(out: &mut Scene, r: R, color: Rgba) {
    out.list.prims.push(Prim::Rect {
        r,
        color,
        aa: false,
    });
}

fn draw_lines(out: &mut Scene, p: &Palette, area: R, lines: &[TvLine], first: usize) {
    let lh = line_h();
    let shown = (area.h / lh).floor().max(0.0) as usize;
    out.list.prims.push(Prim::Clip(area));
    for (i, l) in lines.iter().skip(first).take(shown).enumerate() {
        let r = R {
            x: area.x,
            y: area.y + i as f32 * lh,
            w: area.w,
            h: lh,
        };
        if l.highlight {
            rect(out, r, p.frame_dash.alpha(HIGHLIGHT_ALPHA));
        }
        if !l.text.is_empty() {
            text(out, r.x, r.y, r.w, &l.text, l.tone.rgba(p));
        }
        if let Some(h) = &l.hit {
            out.hits.push((r, h.clone()));
        }
    }
    out.list.prims.push(Prim::Unclip);
}

/// The first line to draw so the highlighted lines are in view.
fn first_for_highlight(lines: &[TvLine], shown: usize) -> usize {
    match lines.iter().rposition(|l| l.highlight) {
        Some(last) => (last + 1).saturating_sub(shown.max(1)),
        None => 0,
    }
}

fn header(out: &mut Scene, p: &Palette, r: R, name: &str, focused: bool, hit: Hit) {
    let w = name.chars().count() as f32 * advance();
    text(
        out,
        r.x,
        r.y,
        w,
        name,
        if focused { p.label } else { p.glyph },
    );
    if focused {
        rect(
            out,
            R {
                x: r.x,
                y: r.y + line_h(),
                w,
                h: 2.0,
            },
            p.work,
        );
    }
    out.hits.push((
        R {
            x: r.x,
            y: r.y,
            w: r.w,
            h: line_h(),
        },
        hit,
    ));
}

/// Drawn after the board's overlays and before the popups, the review modal and the
/// palette, which all draw above it. The console strip stays below it as the talk field.
pub fn build_train_view(out: &mut Scene, inp: &SceneInput, tv: &TrainView) {
    let p = crate::palette::palette(inp.palette);
    let snap = inp.snap;
    let g = geom(inp);
    rect(out, g.frame, p.bg);
    out.hits.push((g.frame, Hit::Blocker));
    let lh = line_h();

    let close_w = advance() * 2.0;
    let forget_w = FORGET.chars().count() as f32 * advance();
    let right = g.frame.w - MARGIN;
    let title_w = (right - close_w - forget_w - GAP - MARGIN).max(0.0);
    text(
        out,
        MARGIN,
        g.title_y,
        title_w,
        &truncate_chars(&title(snap, tv), chars(title_w)),
        p.label,
    );
    let forget_x = right - close_w - GAP - forget_w;
    text(out, forget_x, g.title_y, forget_w, FORGET, p.idle);
    out.hits.push((
        super::pad(
            R {
                x: forget_x,
                y: g.title_y,
                w: forget_w,
                h: lh,
            },
            4.0,
        ),
        Hit::TrainViewAct(TvAct::Forget),
    ));
    let close = R {
        x: right - close_w,
        y: g.title_y,
        w: close_w,
        h: lh,
    };
    text(
        out,
        close.x + advance() * 0.5,
        close.y,
        advance(),
        "×",
        p.label,
    );
    out.hits
        .push((super::pad(close, 4.0), Hit::TrainViewAct(TvAct::Close)));

    if tv.confirm_forget {
        let mut x = MARGIN;
        let ask = if tv.train().is_some() {
            FORGET_ASK
        } else {
            FORGET_ASK_SAVED
        };
        for (s, color, hit) in [
            (ask, p.wait, None),
            (FORGET_YES, p.label, Some(TvAct::ForgetYes)),
            (FORGET_NO, p.label, Some(TvAct::ForgetNo)),
        ] {
            let w = s.chars().count() as f32 * advance();
            text(out, x, g.strip_y, w, s, color);
            if let Some(a) = hit {
                out.hits.push((
                    super::pad(
                        R {
                            x,
                            y: g.strip_y,
                            w,
                            h: lh,
                        },
                        3.0,
                    ),
                    Hit::TrainViewAct(a),
                ));
            }
            x += w + advance();
        }
    } else if let Some(s) =
        other_waiting(inp.view, snap).and_then(|(t, id)| waiting_strip(snap, t, &id))
    {
        let w = s.chars().count() as f32 * advance();
        text(out, MARGIN, g.strip_y, w, &s, p.wait);
        out.hits.push((
            R {
                x: MARGIN,
                y: g.strip_y,
                w,
                h: lh,
            },
            Hit::TrainViewAct(TvAct::OtherTrain),
        ));
    }

    let talk_focused = inp.view.console_focused;
    for (r, name, panel) in [
        (g.progress, PANELS[0], Panel::Progress),
        (g.conv, PANELS[1], Panel::Conversation),
        (g.decisions, PANELS[2], Panel::Decisions),
    ] {
        header(
            out,
            &p,
            r,
            name,
            tv.focus == panel && !talk_focused,
            Hit::TrainViewPanel(panel),
        );
    }
    header(
        out,
        &p,
        g.talk,
        PANELS[3],
        talk_focused,
        Hit::TrainViewAct(TvAct::Talk),
    );

    let pc = content(g.progress);
    let lines = progress_lines(snap, tv, chars(pc.w));
    let shown = (pc.h / lh).floor() as usize;
    draw_lines(out, &p, pc, &lines, first_for_highlight(&lines, shown));

    let cc = content(g.conv);
    let lines = crate::train_view::cached_lines(tv, g.conv_chars);
    let first = lines.len().saturating_sub(g.conv_rows + tv.back);
    draw_lines(out, &p, cc, &lines, first);

    let dc = content(g.decisions);
    let lines = decision_lines(snap, tv, chars(dc.w));
    let shown = (dc.h / lh).floor() as usize;
    draw_lines(out, &p, dc, &lines, first_for_highlight(&lines, shown));

    let tc = content(g.talk);
    let (lines, driven) = talk_lines(snap, tv);
    draw_lines(out, &p, tc, &lines, 0);
    if driven {
        let y = tc.y + tc.h - lh;
        let mut x = tc.x;
        for (s, a) in TALK_HINT {
            let w = s.chars().count() as f32 * advance();
            text(out, x, y, w, s, p.idle);
            out.hits
                .push((super::pad(R { x, y, w, h: lh }, 3.0), Hit::TrainViewAct(a)));
            x += w + 2.0 * advance();
        }
    }
}
