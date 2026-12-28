use pelhaim_core::{
    AlertKind, RuntimeRef, Snapshot, StationId, StationStatus, TagResolution, Train, TrainId,
    TrainState, format_train_number, truncate_chars,
};

use super::{
    Hit, InsetAction, Layout, Ov, Scene, SceneInput, agents_words, block_state, build_board,
    line_train_of, popup, state_text, state_words, tag_rect, train_line,
};
use crate::color::Rgba;
use crate::display::{Prim, R};
use crate::font::Cut;
use crate::palette::{Palette, block_color};
use crate::view::View;

pub const W_FRAC: f32 = 0.55;
pub const H_FRAC: f32 = 0.5;
pub const BOARD_FRAC: f32 = 0.62;
pub const ZOOM: f32 = 2.4;
pub const TWEEN_S: f64 = 0.15;
pub const TAIL_LINES: usize = 8;
const LINE_H: f32 = 10.0;
const GUTTER: f32 = 8.0;
const HIGHLIGHT_ALPHA: f32 = 0.35;

pub fn session_id(t: &Train) -> &str {
    match &t.runtime {
        RuntimeRef::ObservedClaude { session_id, .. }
        | RuntimeRef::ObservedCodex { session_id, .. }
        | RuntimeRef::LaunchedClaude { session_id } => session_id,
        RuntimeRef::LaunchedCodex { thread_id } => thread_id.as_deref().unwrap_or(""),
    }
}

pub fn is_launched(t: &Train) -> bool {
    matches!(
        t.runtime,
        RuntimeRef::LaunchedClaude { .. } | RuntimeRef::LaunchedCodex { .. }
    )
}

/// A launched agent pelhaim still drives: the engine's own `drives` rule.
pub fn drives(t: &Train) -> bool {
    is_launched(t) && t.state != TrainState::Detached
}

fn members<'a>(snap: &'a Snapshot, t: &'a Train) -> Vec<&'a Train> {
    line_train_of(snap, t.id)
        .map(|lt| {
            lt.members
                .iter()
                .filter_map(|id| snap.trains.get(id))
                .collect()
        })
        .unwrap_or_else(|| vec![t])
}

/// Owner F: the line's agents, one inset row each, when any of them is launched. An
/// observe-only line keeps M1's inset, so it has none.
pub fn agents(snap: &Snapshot, t: TrainId) -> Vec<TrainId> {
    let Some(t) = snap.trains.get(&t) else {
        return vec![];
    };
    let m = members(snap, t);
    if m.iter().any(|m| is_launched(m)) {
        m.iter().map(|m| m.id).collect()
    } else {
        vec![]
    }
}

/// The selected agent row: `chosen` while it is still a row, else the first.
pub fn selected_agent(snap: &Snapshot, t: TrainId, chosen: Option<TrainId>) -> Option<TrainId> {
    let rows = agents(snap, t);
    chosen
        .filter(|c| rows.contains(c))
        .or_else(|| rows.first().copied())
}

/// The planned station an agent runs: its branch `<prefix><slug>/<step>-<number>` names it.
/// A station that failed before its worktree existed is found through its alerts.
pub fn agent_station(snap: &Snapshot, t: &Train) -> Option<StationId> {
    let by_branch = t.worktree.as_ref().and_then(|w| {
        snap.stations.values().find_map(|st| {
            let (plan, step) = st.plan.as_ref()?;
            let slug = &snap.plans.get(plan)?.plan.project;
            w.branch
                .ends_with(&format!("{slug}/{step}-{}", t.number))
                .then_some(st.id)
        })
    });
    by_branch.or_else(|| {
        snap.alerts
            .iter()
            .filter(|a| a.train == Some(t.id))
            .find_map(|a| match &a.kind {
                AlertKind::MergeConflict { station, .. } | AlertKind::Signoff { station, .. } => {
                    Some(*station)
                }
                _ => super::popup::failed_station(a),
            })
    })
}

/// What the inset offers for an agent; empty for an observed one (M1's actions stay).
pub fn agent_actions(snap: &Snapshot, a: &Train) -> Vec<(InsetAction, &'static str)> {
    if !is_launched(a) {
        return vec![];
    }
    let mut out = Vec::new();
    if drives(a) {
        out.push((InsetAction::Message, "[M] Message"));
        out.push((InsetAction::Redirect, "[D] Redirect"));
        out.push((InsetAction::TakeOver, "[T] Take over"));
        out.push((InsetAction::Stop, "[S] Stop"));
    }
    let station = agent_station(snap, a).and_then(|s| snap.stations.get(&s));
    // A taken-over agent's Retry asks the owner to confirm first (the engine's ConfirmRetry).
    let retryable = station.is_some_and(|s| {
        s.status == StationStatus::Failed
            || (a.state == TrainState::Detached && s.status == StationStatus::Active)
    });
    if retryable {
        out.push((InsetAction::Retry, "[R] Retry"));
    }
    if a.worktree.is_some() {
        out.push((InsetAction::OpenWorktree, "[O] Open worktree"));
    }
    out
}

/// The inset's 1-glyph state mark, so a row's state is never colour-only.
fn state_glyph(s: &TrainState) -> char {
    match s {
        TrainState::Working | TrainState::Checking => '▸',
        TrainState::Waiting(_)
        | TrainState::ProbablyWaiting
        | TrainState::Stalled
        | TrainState::DoneAwaitingSignoff(_) => '?',
        TrainState::Failed(_) => '✕',
        TrainState::Done => '☑',
        TrainState::Idle => '☐',
        TrainState::Detached => '◀',
    }
}

fn tool_word(t: &Train) -> &'static str {
    match t.runtime {
        RuntimeRef::ObservedClaude { .. } | RuntimeRef::LaunchedClaude { .. } => "claude",
        RuntimeRef::ObservedCodex { .. } | RuntimeRef::LaunchedCodex { .. } => "codex",
    }
}

/// An agent row: train number, tool, step, state glyph.
pub fn agent_row(t: &Train) -> String {
    format!(
        "{} {} {} {}",
        format_train_number(t.number),
        tool_word(t),
        pelhaim_core::sanitize_line(&t.label),
        state_glyph(&t.state)
    )
}

/// The right-hand text, top to bottom, each line with its colour: the line train, the
/// agents folded into it, then `t`'s own session details and the line's stations.
pub fn info_lines(snap: &Snapshot, t: &Train, p: &Palette) -> Vec<(String, Rgba)> {
    info_rows(snap, t, p)
        .into_iter()
        .map(|(s, c, _)| (s, c))
        .collect()
}

pub const QUEUED_CHARS: usize = 40;

/// A queued message's inset row; clicking it cancels the message.
pub fn queued_row(m: &pelhaim_core::QueuedMessage) -> String {
    let kind = if m.redirect { "redirect" } else { "queued" };
    format!(
        "… {kind}: {}  [x]",
        truncate_chars(&pelhaim_core::sanitize_line(&m.text), QUEUED_CHARS)
    )
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum RowHit {
    Agent(TrainId),
    Queued(TrainId, u64),
}

/// `info_lines`, each with what clicking it does.
fn info_rows(snap: &Snapshot, t: &Train, p: &Palette) -> Vec<(String, Rgba, Option<RowHit>)> {
    let lt = line_train_of(snap, t.id);
    let (number, state) = lt
        .as_ref()
        .map_or((t.number, &t.state), |lt| (lt.number, lt.state(snap)));
    let mut out = vec![
        (
            format!("{} · {}", format_train_number(number), train_line(snap, t)),
            p.label,
            None,
        ),
        (t.label.clone(), p.label, None),
        (
            state_text(state, snap),
            block_color(p, block_state(state)),
            None,
        ),
    ];
    if let Some(at) = arrival(snap, t, lt.as_ref()) {
        out.push((format!("arrives {at}"), p.glyph, None));
    }
    let members: Vec<&Train> = lt
        .as_ref()
        .map(|lt| {
            lt.members
                .iter()
                .filter_map(|id| snap.trains.get(id))
                .collect()
        })
        .unwrap_or_else(|| vec![t]);
    if members.iter().any(|m| is_launched(m)) {
        out.push((
            format!("{} inside:", agents_words(members.len())),
            p.glyph,
            None,
        ));
        for m in &members {
            out.push((
                agent_row(m),
                block_color(p, block_state(&m.state)),
                Some(RowHit::Agent(m.id)),
            ));
            for q in snap.queued.iter().filter(|q| q.train == m.id) {
                out.push((queued_row(q), p.wait, Some(RowHit::Queued(m.id, q.id))));
            }
        }
    } else if members.len() > 1 {
        out.push((
            format!("{} inside:", agents_words(members.len())),
            p.glyph,
            None,
        ));
        for m in &members {
            out.push((
                format!(
                    "{} {} · {}",
                    format_train_number(m.number),
                    m.label,
                    state_words(m, snap)
                ),
                block_color(p, block_state(&m.state)),
                None,
            ));
        }
    }
    // F31: a mis-tagged session shows the slug it asked for.
    for m in &members {
        if let TagResolution::MisTagged(slug) = &m.tag {
            out.push((format!("tag: {slug} (unknown project)"), p.fail, None));
        }
    }
    out.push((
        format!("cwd {}", t.cwd.as_deref().unwrap_or("unknown")),
        p.glyph,
        None,
    ));
    out.push((format!("session {}", session_id(t)), p.glyph, None));
    let (stations, folded, next) = match &lt {
        Some(lt) => (lt.stations.clone(), lt.folded, lt.next),
        None => match snap.tracks.get(&t.track) {
            Some(tr) => (tr.stations.clone(), tr.folded, None),
            None => (vec![], 0, None),
        },
    };
    if folded > 0 {
        out.push((format!("+{folded} earlier"), p.done, None));
    }
    for (i, st) in stations
        .iter()
        .filter_map(|id| snap.stations.get(id))
        .enumerate()
    {
        let (mark, c) = match st.status {
            StationStatus::Done => ('☑', p.done),
            StationStatus::Active if st.overdue(snap.now) => ('▸', p.wait),
            StationStatus::Active | StationStatus::Checking => ('▸', p.work),
            StationStatus::Pending | StationStatus::Ready => ('☐', p.idle),
            StationStatus::AwaitingSignoff => ('?', p.wait),
            StationStatus::Failed => ('✕', p.fail),
            StationStatus::Skipped => ('–', p.done),
        };
        let arr = super::lines::station_clock(snap, st, lt.is_none() || next == Some(i));
        let text = match arr {
            Some(arr) => format!("{mark} {} {arr}", st.title),
            None => format!("{mark} {}", st.title),
        };
        out.push((text, c, None));
    }
    for l in &t.tail[t.tail.len().saturating_sub(TAIL_LINES)..] {
        out.push((l.clone(), p.done, None));
    }
    out
}

/// The latest `projected_arrival` among the line's agents, in local time.
fn arrival(snap: &Snapshot, t: &Train, lt: Option<&super::LineTrain>) -> Option<String> {
    let at = match lt {
        Some(lt) => lt
            .members
            .iter()
            .filter_map(|id| snap.trains.get(id)?.projected_arrival)
            .max(),
        None => t.projected_arrival,
    }?;
    let offset = chrono::FixedOffset::east_opt(snap.utc_offset_secs)?;
    Some(at.with_timezone(&offset).format("%H:%M").to_string())
}

/// Full motion tweens the zoom from the board's k to k × `ZOOM` over `TWEEN_S`.
pub fn inset_k(main_k: f32, opened_s: f64, now_s: f64, reduced_motion: bool) -> f32 {
    let f = if reduced_motion {
        1.0
    } else {
        ((now_s - opened_s) / TWEEN_S).clamp(0.0, 1.0) as f32
    };
    main_k + (main_k * ZOOM - main_k) * f
}

pub fn frame_rect(viewport: (f32, f32)) -> R {
    let (w, h) = super::overlay_size(viewport);
    R {
        x: w * (1.0 - W_FRAC) / 2.0,
        y: h * (1.0 - H_FRAC) / 2.0,
        w: w * W_FRAC,
        h: h * H_FRAC,
    }
}

fn intersect(a: R, b: R) -> Option<R> {
    let x0 = a.x.max(b.x);
    let y0 = a.y.max(b.y);
    let x1 = (a.x + a.w).min(b.x + b.w);
    let y1 = (a.y + a.h).min(b.y + b.h);
    (x1 > x0 && y1 > y0).then_some(R {
        x: x0,
        y: y0,
        w: x1 - x0,
        h: y1 - y0,
    })
}

pub fn draw(out: &mut Scene, inp: &SceneInput, layout: &Layout) {
    let Some(st) = &inp.view.inset else {
        return;
    };
    let Some(t) = inp.snap.trains.get(&st.train) else {
        return;
    };
    let ov = Ov::new(inp);
    let p = ov.p;
    let r = frame_rect(inp.viewport);
    let body = popup::frame(out, &ov, r);
    popup::tab(out, &ov, r, "Train");
    ov.hit(out, popup::frame_extent(r), Hit::Blocker);

    let left = R {
        w: body.w * BOARD_FRAC,
        ..body
    };
    let clip = ov.v.rect(left);
    let k = inset_k(inp.view.k, st.opened_s, inp.now_s, inp.reduced_motion);
    let tag = tag_rect(layout, t);
    let (cx, cy) = (tag.x + tag.w / 2.0, tag.y + tag.h / 2.0);
    let v = View {
        k,
        ox: clip.x + clip.w / 2.0 - cx * k,
        oy: clip.y + clip.h / 2.0 - cy * k,
    };
    out.list.prims.push(Prim::Clip(clip));
    ov.rect(&mut out.list, left, p.bg);
    let mut board = Scene::default();
    build_board(&mut board, inp, layout, &v);
    out.list.prims.extend(board.list.prims);
    out.list.prims.push(Prim::Unclip);
    // Hits are clipped too, so a tag zoomed past the inset's edge cannot be clicked there.
    out.hits.extend(
        board
            .hits
            .into_iter()
            .filter_map(|(hr, h)| intersect(hr, clip).map(|c| (c, h))),
    );

    let x = left.x + left.w + GUTTER;
    let w = body.x + body.w - x - 6.0;
    let wc = ov.chars_in(w, Cut::C5x7);
    let close = popup::close(out, &ov, body);
    ov.hit(out, close, Hit::InsetAction(InsetAction::Close));
    let buttons_y = body.y + body.h - LINE_H - 2.0;
    let selected = selected_agent(inp.snap, t.id, inp.view.inset_agent);
    let actions = selected
        .and_then(|id| inp.snap.trains.get(&id))
        .map(|a| agent_actions(inp.snap, a))
        .unwrap_or_default();
    let action_rows = flow_buttons(&actions, wc);
    let text_end = buttons_y - action_rows.len() as f32 * LINE_H;
    let mut y = body.y + 16.0;
    for (s, c, row_hit) in info_rows(inp.snap, t, &p) {
        if y + LINE_H > text_end {
            break;
        }
        if let Some(rh) = row_hit {
            let rr = R {
                x: x - 2.0,
                y: y - 1.5,
                w: w + 4.0,
                h: LINE_H,
            };
            let act = match rh {
                RowHit::Agent(id) => {
                    if selected == Some(id) {
                        ov.rect(&mut out.list, rr, p.frame_dash.alpha(HIGHLIGHT_ALPHA));
                    }
                    InsetAction::Agent(id)
                }
                RowHit::Queued(train, id) => InsetAction::CancelQueued(train, id),
            };
            ov.hit(out, rr, Hit::InsetAction(act));
        }
        ov.text(&mut out.list, &truncate_chars(&s, wc), x, y, Cut::C5x7, c);
        y += LINE_H;
    }
    for (i, row) in action_rows.iter().enumerate() {
        let mut bx = x;
        let by = text_end + i as f32 * LINE_H;
        for (act, label) in row {
            let b = ov.button(&mut out.list, label, bx, by, Cut::C5x7, p.idle);
            ov.hit(out, b, Hit::InsetAction(*act));
            bx = b.x + b.w + 6.0;
        }
    }
    let b = ov.button(&mut out.list, "[Open cwd]", x, buttons_y, Cut::C5x7, p.idle);
    ov.hit(out, b, Hit::InsetAction(InsetAction::OpenCwd));
    let b2 = ov.button(
        &mut out.list,
        "[Copy session id]",
        b.x + b.w + 6.0,
        buttons_y,
        Cut::C5x7,
        p.idle,
    );
    ov.hit(out, b2, Hit::InsetAction(InsetAction::CopySessionId));
    let b3 = ov.button(
        &mut out.list,
        TRAIN_VIEW,
        b2.x + b2.w + 6.0,
        buttons_y,
        Cut::C5x7,
        p.idle,
    );
    ov.hit(out, b3, Hit::InsetAction(InsetAction::TrainView));
}

/// Proposal (plan Task 10).
pub const TRAIN_VIEW: &str = "[V] Train view";

/// Buttons laid left to right, wrapping to a new row past `wc` chars.
fn flow_buttons(
    actions: &[(InsetAction, &'static str)],
    wc: usize,
) -> Vec<Vec<(InsetAction, &'static str)>> {
    let mut rows: Vec<Vec<(InsetAction, &'static str)>> = Vec::new();
    let mut used = 0;
    for &(a, label) in actions {
        let n = label.chars().count() + 2;
        match rows.last_mut() {
            Some(r) if used + n <= wc => {
                r.push((a, label));
                used += n;
            }
            _ => {
                rows.push(vec![(a, label)]);
                used = n;
            }
        }
    }
    rows
}
