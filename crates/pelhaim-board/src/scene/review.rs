//! M3b: the review modal (spec §8.1), in normal lettering (`Prim::Text`).

use pelhaim_core::review::{LineKind, LoadedReview, ReviewBrief, StationReview};
use pelhaim_core::{AlertId, Snapshot, StationId, Ts, format_train_number, truncate_chars};

use super::{AlertButton, Hit, OVERLAY_K, Ov, Scene, SceneInput, line_name, pad, popup, wrap};
use crate::color::Rgba;
use crate::display::{Prim, R, TextStyle};
use crate::input::{ReviewTab, ReviewView, review_signoff};
use crate::palette::Palette;

pub const SIZE: f32 = 14.0;
/// Overlay units around the modal's frame.
const MARGIN: f32 = 16.0;
/// Screen units inside the body.
const INSET: f32 = 12.0;
const TITLE_H: f32 = 26.0;
const TABS_H: f32 = 28.0;
const TAB_GAP: f32 = 20.0;
const HIGHLIGHT_ALPHA: f32 = 0.35;
const BACKDROP_ALPHA: f32 = 0.9;
/// The Changes tab's file list takes this share of the width; the diff the rest.
const LIST_FRAC: f32 = 0.34;

/// Spec §8.1 wording, exact.
pub const APPROXIMATE: &str =
    "approximate: commits made during this stop, not proven to be this agent's";
pub const LOADING: &str = "loading…";
pub const NOT_SAVED: &str = "No review saved for this stop.";
pub const UNREADABLE: &str = "Couldn't read this stop's commits.";

/// The row shown while there is no review: loading, or why there is none.
pub fn waiting_text(rv: &ReviewView) -> &'static str {
    match rv.missing {
        None => LOADING,
        Some(pelhaim_core::review::ReviewMissing::NotSaved) => NOT_SAVED,
        Some(pelhaim_core::review::ReviewMissing::Unreadable) => UNREADABLE,
    }
}
/// For a review saved before its limit was recorded.
pub const CUT_NOTE_UNKNOWN: &str = "diff cut at the size limit: open the worktree for the rest";
pub const NO_COMMITS: &str = "no commits in this stop";
pub const NO_CHANGES: &str = "no changes recorded";
pub const NO_SUMMARY: &str = "no summary recorded";
pub const NO_CHECKS: &str = "no checks recorded";
pub const NO_DECISIONS: &str = "no decisions linked to this stop";
pub const OLD_DECISIONS: &str = "decisions before this version are not linked";
pub const BINARY: &str = "binary file: no diff shown";

#[derive(Clone, PartialEq, Debug)]
pub struct Row {
    pub text: String,
    pub color: Rgba,
    pub hit: Option<Hit>,
    pub highlight: bool,
}

impl Row {
    fn new(text: impl Into<String>, color: Rgba) -> Row {
        Row {
            text: text.into(),
            color,
            hit: None,
            highlight: false,
        }
    }

    fn blank(p: &Palette) -> Row {
        Row::new("", p.label)
    }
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

/// The frame's outer rect in overlay units, above the console strip (`bottom`, screen).
fn frame_rect(viewport: (f32, f32), bottom: f32) -> R {
    let w = viewport.0 / OVERLAY_K;
    let b = bottom / OVERLAY_K;
    R {
        x: MARGIN,
        y: MARGIN,
        w: (w - 2.0 * MARGIN).max(40.0),
        h: (b - 2.0 * MARGIN).max(40.0),
    }
}

/// The body's content width in screen units, from the viewport width alone, so input can
/// measure wrapped rows without the scene.
fn content_w(viewport_w: f32) -> f32 {
    let frame_w = (viewport_w / OVERLAY_K - 2.0 * MARGIN).max(40.0);
    ((frame_w - 2.0 * popup::BAND) * OVERLAY_K - 2.0 * INSET).max(advance())
}

fn columns(viewport_w: f32) -> (f32, f32) {
    let w = content_w(viewport_w);
    let list = (w * LIST_FRAC).floor();
    (list, w - list - INSET)
}

fn chars(w: f32) -> usize {
    (w / advance()).floor().max(1.0) as usize
}

/// The rows a tab scrolls through; Changes scrolls its diff, not its file list.
pub fn scroll_chars(viewport_w: f32, tab: ReviewTab) -> usize {
    match tab {
        ReviewTab::Changes => chars(columns(viewport_w).1),
        _ => chars(content_w(viewport_w)),
    }
}

/// Tabs become spaces and other control characters go, so the fixed advance holds. Review
/// fix 2026-12-23: a format character (a bidi override, a zero-width space) is shown as
/// `<U+XXXX>`, never applied: this screen exists to check what an agent wrote.
pub fn clean(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\t' => out.push_str("    "),
            '\r' | '\n' => {}
            c if c.is_control() => out.push(' '),
            c if pelhaim_core::is_format_char(c) => out.push_str(&pelhaim_core::format_marker(c)),
            c => out.push(c),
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

fn estimate(secs: u32) -> String {
    let (h, m) = (secs / 3600, secs / 60 % 60);
    match (h, m) {
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h{m}m"),
    }
}

/// Spec §8.1 wording: `+12 −3 in 4 files`.
pub fn brief_text(b: &ReviewBrief) -> String {
    let files = if b.files == 1 { "file" } else { "files" };
    format!("+{} −{} in {} {files}", b.added, b.removed, b.files)
}

/// `2 MiB`, `512 KiB`, or bytes when the limit is not a whole unit.
pub fn size_text(bytes: u64) -> String {
    for (unit, name) in [(1u64 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
        if bytes >= unit && bytes.is_multiple_of(unit) {
            return format!("{} {name}", bytes / unit);
        }
    }
    format!("{bytes} B")
}

/// Plan wording (proposal), with the limit the review was captured under.
pub fn cut_note(max_diff: Option<u64>) -> String {
    match max_diff {
        Some(b) => format!(
            "diff cut at {}: open the worktree for the rest",
            size_text(b)
        ),
        None => CUT_NOTE_UNKNOWN.into(),
    }
}

pub fn dirty_text(n: u32) -> String {
    let files = if n == 1 { "file" } else { "files" };
    format!("{n} {files} changed but not committed")
}

fn wrapped(rows: &mut Vec<Row>, text: &str, width: usize, color: Rgba) {
    for l in text.lines() {
        let w = wrap(&clean(l), width);
        if w.is_empty() {
            rows.push(Row::new("", color));
        }
        rows.extend(w.into_iter().map(|t| Row::new(t, color)));
    }
}

/// The scrolled rows of a tab: everything but the Changes file list.
pub fn content_rows(snap: &Snapshot, rv: &ReviewView, l: &LoadedReview, width: usize) -> Vec<Row> {
    let p = crate::palette::palette(crate::palette::PaletteKind::Matte);
    content_rows_in(&p, snap, rv, l, width)
}

fn content_rows_in(
    p: &Palette,
    snap: &Snapshot,
    rv: &ReviewView,
    l: &LoadedReview,
    width: usize,
) -> Vec<Row> {
    let r = &l.review;
    let mut rows = Vec::new();
    match rv.tab {
        ReviewTab::Summary => {
            if r.summary.trim().is_empty() {
                rows.push(Row::new(NO_SUMMARY, p.glyph));
            } else {
                wrapped(&mut rows, &r.summary, width, p.label);
            }
            if let Some(n) = r.notes.as_deref().filter(|n| !n.trim().is_empty()) {
                rows.push(Row::blank(p));
                rows.push(Row::new("Notes", p.glyph));
                wrapped(&mut rows, n, width, p.label);
            }
            rows.push(Row::blank(p));
            let mut when = format!("started {}", local(snap, r.started, "%H:%M"));
            if let Some(c) = r.closed {
                when.push_str(&format!(" · closed {}", local(snap, c, "%H:%M")));
            }
            if let Some(e) = r.estimate_secs {
                when.push_str(&format!(" · estimate {}", estimate(e)));
            }
            rows.push(Row::new(when, p.glyph));
        }
        ReviewTab::Changes => {
            if let Some(f) = r.files.get(rv.file) {
                let name = match &f.old_path {
                    Some(old) => format!("{} → {}", clean(old), clean(&f.path)),
                    None => clean(&f.path),
                };
                rows.push(Row::new(name, p.label));
                if f.binary {
                    rows.push(Row::new(BINARY, p.glyph));
                }
                for h in &f.hunks {
                    rows.push(Row::new(clean(&h.header), p.glyph));
                    for d in &h.lines {
                        let (mark, color) = match d.kind {
                            LineKind::Add => ("+", p.work),
                            LineKind::Del => ("-", p.fail),
                            LineKind::Ctx => (" ", p.label),
                            LineKind::Meta => ("", p.glyph),
                        };
                        rows.push(Row::new(format!("{mark}{}", clean(&d.text)), color));
                    }
                }
            }
        }
        ReviewTab::History => {
            if r.approximate {
                wrapped(&mut rows, APPROXIMATE, width, p.wait);
                rows.push(Row::blank(p));
            }
            if r.commits.is_empty() {
                rows.push(Row::new(NO_COMMITS, p.glyph));
            }
            for c in &r.commits {
                rows.push(Row::new(
                    format!(
                        "{}  {}  {}  {}",
                        clean(&c.short),
                        local(snap, c.committed, "%Y-%m-%d %H:%M"),
                        clean(&c.author),
                        clean(&c.subject)
                    ),
                    p.label,
                ));
            }
        }
        ReviewTab::Checks => {
            if r.checks.is_empty() {
                rows.push(Row::new(NO_CHECKS, p.glyph));
            }
            for (i, c) in r.checks.iter().enumerate() {
                if i > 0 {
                    rows.push(Row::blank(p));
                }
                let (word, color) = if c.timed_out {
                    ("TIMED OUT", p.fail)
                } else if c.passed {
                    ("PASS", p.work)
                } else {
                    ("FAIL", p.fail)
                };
                let exit = c.exit.map_or_else(String::new, |e| format!(" (exit {e})"));
                rows.push(Row::new(
                    format!("{word}  {}{exit}", clean(&c.argv.join(" "))),
                    color,
                ));
                for t in c.output_tail.lines() {
                    rows.push(Row::new(format!("    {}", clean(t)), p.glyph));
                }
            }
        }
        ReviewTab::Decisions => {
            if l.decisions.is_empty() {
                rows.push(Row::new(NO_DECISIONS, p.glyph));
                rows.push(Row::new(OLD_DECISIONS, p.glyph));
            }
            for (i, d) in l.decisions.iter().enumerate() {
                if i > 0 {
                    rows.push(Row::blank(p));
                }
                rows.push(Row::new(
                    format!("{}  {}", d.date, clean(&d.title)),
                    p.label,
                ));
                wrapped(&mut rows, &d.why, width.saturating_sub(4).max(1), p.glyph);
            }
        }
    }
    rows
}

/// The Changes tab's fixed column: counts, notes, and one row per file.
fn file_rows(p: &Palette, r: &StationReview, selected: usize, width: usize) -> Vec<Row> {
    let mut rows = Vec::new();
    if r.files.is_empty() {
        rows.push(Row::new(NO_CHANGES, p.glyph));
    } else {
        rows.push(Row::new(brief_text(&r.brief()), p.label));
    }
    if r.truncated {
        wrapped(&mut rows, &cut_note(r.max_diff), width, p.wait);
    }
    if let Some(n) = r.uncommitted.filter(|n| *n > 0) {
        wrapped(&mut rows, &dirty_text(n), width, p.wait);
    }
    if !r.files.is_empty() {
        rows.push(Row::blank(p));
    }
    for (i, f) in r.files.iter().enumerate() {
        let counts = if f.binary {
            "bin".to_string()
        } else {
            format!("+{} −{}", f.added, f.removed)
        };
        let text = truncate_chars(&format!("{counts:<9} {}", clean(&f.path)), width);
        rows.push(Row {
            hit: Some(Hit::ReviewRow(i)),
            highlight: i == selected,
            ..Row::new(text, p.label)
        });
    }
    rows
}

pub fn title(snap: &Snapshot, station: StationId) -> String {
    let Some(st) = snap.stations.get(&station) else {
        return "REVIEW".into();
    };
    let train = snap
        .trains
        .values()
        .find(|t| super::inset::agent_station(snap, t) == Some(station))
        .or_else(|| snap.trains.values().find(|t| t.track == st.track))
        .map(|t| format_train_number(t.number));
    let line = snap
        .tracks
        .get(&st.track)
        .map(|t| line_name(snap, &t.line))
        .unwrap_or_default();
    match train {
        Some(n) => format!("REVIEW {n} {line} · {}", clean(&st.title)),
        None => format!("REVIEW {line} · {}", clean(&st.title)),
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

/// Draws `rows` from `first` down into `area`; returns nothing past its bottom.
fn draw_rows(out: &mut Scene, p: &Palette, area: R, rows: &[Row], first: usize) {
    let lh = line_h();
    let shown = (area.h / lh).floor().max(0.0) as usize;
    out.list.prims.push(Prim::Clip(area));
    for (i, row) in rows.iter().skip(first).take(shown).enumerate() {
        let y = area.y + i as f32 * lh;
        let r = R {
            x: area.x,
            y,
            w: area.w,
            h: lh,
        };
        if row.highlight {
            rect(out, r, p.frame_dash.alpha(HIGHLIGHT_ALPHA));
        }
        if !row.text.is_empty() {
            text(out, area.x, y, area.w, &row.text, row.color);
        }
        if let Some(h) = &row.hit {
            out.hits.push((r, h.clone()));
        }
    }
    out.list.prims.push(Prim::Unclip);
}

/// Drawn after the popups and before the palette (spec §8.1): a full-height modal above the
/// console, which stays visible for a reject note.
pub fn build_review(
    out: &mut Scene,
    inp: &SceneInput,
    rv: &ReviewView,
    loaded: Option<&LoadedReview>,
) {
    let ov = Ov::new(inp);
    let p = ov.p;
    let snap = inp.snap;
    let bottom = super::console::geom(inp).strip.y * OVERLAY_K;
    rect(
        out,
        R {
            x: 0.0,
            y: 0.0,
            w: inp.viewport.0,
            h: bottom,
        },
        p.bg.alpha(BACKDROP_ALPHA),
    );
    out.hits.push((
        R {
            x: 0.0,
            y: 0.0,
            w: inp.viewport.0,
            h: bottom,
        },
        Hit::Blocker,
    ));
    let fr = frame_rect(inp.viewport, bottom);
    let body = ov.v.rect(popup::frame(out, &ov, fr));
    let x = body.x + INSET;
    let w = content_w(inp.viewport.0);
    let mut y = body.y + INSET;

    let close_w = advance() * 2.0;
    text(
        out,
        x,
        y,
        w - close_w,
        &truncate_chars(&title(snap, rv.station), chars(w - close_w)),
        p.label,
    );
    let close = R {
        x: x + w - close_w,
        y,
        w: close_w,
        h: line_h(),
    };
    text(out, close.x + advance() * 0.5, y, advance(), "×", p.label);
    out.hits.push((pad(close, 4.0), Hit::ReviewClose));
    y += TITLE_H;

    let mut tx = x;
    for tab in ReviewTab::ALL {
        let name = tab.name();
        let tw = name.chars().count() as f32 * advance();
        let on = tab == rv.tab;
        text(out, tx, y, tw, name, if on { p.label } else { p.glyph });
        if on {
            rect(
                out,
                R {
                    x: tx,
                    y: y + line_h(),
                    w: tw,
                    h: 2.0,
                },
                p.work,
            );
        }
        out.hits.push((
            pad(
                R {
                    x: tx,
                    y,
                    w: tw,
                    h: line_h(),
                },
                4.0,
            ),
            Hit::ReviewTab(tab),
        ));
        tx += tw + TAB_GAP;
    }
    if let Some(a) = review_signoff(snap, rv.station) {
        signoff_buttons(out, &p, a.id.clone(), x + w, y, snap, a);
    }
    y += TABS_H;
    rect(
        out,
        R {
            x,
            y: y - 6.0,
            w,
            h: 1.0,
        },
        p.frame_dash.alpha(HIGHLIGHT_ALPHA),
    );

    let area = R {
        x,
        y,
        w,
        h: (body.y + body.h - INSET - y).max(0.0),
    };
    let Some(l) = loaded else {
        draw_rows(out, &p, area, &[Row::new(waiting_text(rv), p.glyph)], 0);
        return;
    };
    if rv.tab == ReviewTab::Changes {
        let (lw, dw) = columns(inp.viewport.0);
        let files = file_rows(&p, &l.review, rv.file, chars(lw));
        let shown = (area.h / line_h()).floor().max(1.0) as usize;
        let sel_row = files
            .iter()
            .position(|r| r.hit == Some(Hit::ReviewRow(rv.file)))
            .unwrap_or(0);
        let first = (sel_row + 1).saturating_sub(shown);
        draw_rows(out, &p, R { w: lw, ..area }, &files, first);
        let diff = content_rows_in(&p, snap, rv, l, chars(dw));
        draw_rows(
            out,
            &p,
            R {
                x: x + lw + INSET,
                w: dw,
                ..area
            },
            &diff,
            rv.scroll.min(diff.len().saturating_sub(1)),
        );
        return;
    }
    let rows = content_rows_in(&p, snap, rv, l, chars(w));
    draw_rows(
        out,
        &p,
        area,
        &rows,
        rv.scroll.min(rows.len().saturating_sub(1)),
    );
}

/// Answer 2(a): the sign-off popup's `[1] Sign off` and `[R] Reject with note`, right-aligned
/// on the tab row, acting on the alert exactly as the popup's do.
fn signoff_buttons(
    out: &mut Scene,
    p: &Palette,
    id: AlertId,
    right: f32,
    y: f32,
    snap: &Snapshot,
    a: &pelhaim_core::Alert,
) {
    let labels: Vec<(String, AlertButton)> = popup::buttons(snap, a)
        .into_iter()
        .filter(|b| b.enabled && matches!(b.button, AlertButton::Option(0) | AlertButton::Field))
        .map(|b| (format!("[{}] {}", b.key, b.label), b.button))
        .collect();
    let mut x = right;
    for (label, button) in labels.into_iter().rev() {
        let bw = label.chars().count() as f32 * advance();
        x -= bw;
        text(out, x, y, bw, &label, p.wait);
        out.hits.push((
            pad(
                R {
                    x,
                    y,
                    w: bw,
                    h: line_h(),
                },
                4.0,
            ),
            Hit::Alert {
                id: id.clone(),
                button,
            },
        ));
        x -= TAB_GAP;
    }
}
