use pelhaim_core::{
    Alert, AlertId, AlertKind, AlertState, Check, LineKey, PlanStatus, PlanView, RetryableJob,
    SignoffFlag, Snapshot, StationId, StationStatus, Train, Ts, estimate_secs_from_hours,
    format_train_number, sanitize_line, title_from_prompt, truncate_chars,
};

use super::{
    AlertButton, Hit, Layout, Ov, Scene, SceneInput, console, line_name, pad, station_title,
    tag_rect, wrap,
};
use crate::cards::{Mark, parse_cards};
use crate::color::Rgba;
use crate::display::{P, Prim, R};
use crate::font::{Cut, text_width};
use crate::input::PopupState;
use crate::palette::Palette;

pub const POPUP_W: f32 = 320.0;
/// §9.4: plan review is the larger popup.
pub const PLAN_W: f32 = 480.0;
pub const DERIVED_LEGEND: &str = "* added by pelhaim from the step's fields or keywords";
pub const BAND: f32 = 8.0;
pub const DASH: f32 = 10.0;
pub const GAP: f32 = 6.0;
pub const DASH_T: f32 = 2.5;
pub const HEIGHT_CAP: f32 = 0.6;
pub const MORE: &str = "… (more in terminal)";
const ROW_H: f32 = 11.0;
const PAD: f32 = 6.0;
const TOP: f32 = 16.0;
const MARGIN: f32 = 10.0;
const TAG_GAP: f32 = 14.0;
const HIGHLIGHT_ALPHA: f32 = 0.35;

#[derive(Clone, PartialEq, Debug)]
pub struct Span {
    pub text: String,
    pub color: Rgba,
    pub hit: Option<AlertButton>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Flow {
    /// Always shown.
    Fixed,
    /// Wrapped question text: cut first at the height cap.
    Text,
    /// Option or card rows: cut only when the text alone cannot make room.
    List,
    /// Text the owner must be able to read in full before answering (a PR's public title and
    /// body, a command to permit): never cut, paged with `PgUp` / `PgDn` instead.
    Paged,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Row {
    pub spans: Vec<Span>,
    /// The whole row is clickable.
    pub hit: Option<AlertButton>,
    pub highlight: bool,
    pub flow: Flow,
}

impl Row {
    pub fn text(&self) -> String {
        self.spans.iter().map(|s| s.text.as_str()).collect()
    }

    fn plain(text: impl Into<String>, color: Rgba, flow: Flow) -> Row {
        Row {
            spans: vec![Span {
                text: text.into(),
                color,
                hit: None,
            }],
            hit: None,
            highlight: false,
            flow,
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct PopupPlan {
    pub alert: AlertId,
    pub tab: &'static str,
    /// The navy band's outer rect, in overlay units.
    pub rect: R,
    pub rows: Vec<Row>,
    /// Connector end: the tag centre clamped to the viewport, in overlay units.
    pub tag: Option<P>,
}

pub fn body_chars() -> usize {
    chars_for(POPUP_W)
}

/// The text width of the wide popups: plan review, pull request, permission.
pub fn wide_chars() -> usize {
    chars_for(PLAN_W)
}

fn chars_for(w: f32) -> usize {
    ((w - 2.0 * BAND - 2.0 * PAD) / crate::font::advance(Cut::C5x7, 1.0)) as usize
}

pub fn popup_w(a: &Alert) -> f32 {
    match a.kind {
        AlertKind::PlanReview { .. }
        | AlertKind::GitApproval { .. }
        | AlertKind::Permission { .. } => PLAN_W,
        _ => POPUP_W,
    }
}

/// One of an M2 popup's buttons. Numbered ones answer with `Options([n - 1])`; the
/// board offers only what the engine would accept, and draws the rest disabled.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PopupButton {
    pub key: char,
    pub label: &'static str,
    pub button: AlertButton,
    pub enabled: bool,
}

/// The line an alert is shown under. A plan review is raised on DISPATCH (owner A) but is
/// about its project, so it names the project's line.
pub fn alert_line(snap: &Snapshot, a: &Alert) -> String {
    match &a.kind {
        AlertKind::PlanReview { plan, .. } => snap.plans.get(plan).map_or_else(
            || line_name(snap, &a.line),
            |v| line_name(snap, &LineKey::Project(v.plan.project.clone())),
        ),
        _ => line_name(snap, &a.line),
    }
}

/// The station a `Failure` is about: `fail_step` names it in the alert id.
pub fn failed_station(a: &Alert) -> Option<StationId> {
    let n = a.id.0.strip_prefix("station-failed:")?.parse().ok()?;
    Some(StationId(n))
}

fn station_is(snap: &Snapshot, id: StationId, want: StationStatus) -> bool {
    snap.stations.get(&id).is_some_and(|s| s.status == want)
}

/// The draft a review alert is for, while that revision is still the one under review.
fn reviewed_plan<'a>(snap: &'a Snapshot, a: &Alert) -> Option<&'a PlanView> {
    let AlertKind::PlanReview { plan, revision, .. } = &a.kind else {
        return None;
    };
    snap.plans
        .get(plan)
        .filter(|v| v.plan.status == PlanStatus::Draft && v.plan.revision == *revision)
}

/// The M2 popups' buttons in display order; empty for M1 kinds and once answered.
pub fn buttons(snap: &Snapshot, a: &Alert) -> Vec<PopupButton> {
    if !a.is_open() {
        return vec![];
    }
    let b = |key, label, button, enabled| PopupButton {
        key,
        label,
        button,
        enabled,
    };
    let ans = a.answerable;
    match &a.kind {
        AlertKind::PlanReview { errors, .. } => {
            let live = ans && reviewed_plan(snap, a).is_some();
            vec![
                b(
                    '1',
                    "Approve & depart",
                    AlertButton::Option(0),
                    live && errors.is_empty(),
                ),
                b('E', "Edit", AlertButton::Edit, live),
                b('2', "Discard", AlertButton::Option(1), live),
            ]
        }
        AlertKind::Signoff { station, .. } => {
            let live = ans && station_is(snap, *station, StationStatus::AwaitingSignoff);
            vec![
                b('1', "Sign off", AlertButton::Option(0), live),
                b('R', "Reject with note", AlertButton::Field, live),
                b('V', "View review", AlertButton::OpenReview, true),
            ]
        }
        AlertKind::GitApproval { .. } => vec![
            b('1', "Approve", AlertButton::Option(0), ans),
            b('2', "Decline", AlertButton::Option(1), ans),
            b('N', "Not now", AlertButton::NotNow, true),
        ],
        AlertKind::Permission { .. } => vec![
            b('1', "Yes", AlertButton::Option(0), ans),
            b('2', "No", AlertButton::Option(1), ans),
            b('3', "Always for this train", AlertButton::Option(2), ans),
        ],
        AlertKind::MergeConflict { station, .. } => {
            let live = ans && station_is(snap, *station, StationStatus::Failed);
            vec![
                b('1', "Retry merge", AlertButton::Option(0), live),
                b(
                    '2',
                    "Open worktree in terminal",
                    AlertButton::Option(1),
                    live,
                ),
            ]
        }
        AlertKind::Stopped { can_send, .. } => {
            let mut out = vec![b('1', "Mark complete", AlertButton::Option(0), ans)];
            if *can_send {
                out.push(b('N', "Nudge…", AlertButton::Field, ans));
            }
            out
        }
        AlertKind::ParkedDefault { .. } => vec![
            b('1', "Confirm", AlertButton::Option(0), ans),
            b('O', "Override…", AlertButton::Field, ans),
        ],
        AlertKind::ConfirmRetry { station, .. } => {
            let live = ans
                && (station_is(snap, *station, StationStatus::Failed)
                    || station_is(snap, *station, StationStatus::Active));
            vec![
                b('1', "Retry", AlertButton::Option(0), live),
                b('N', "Not now", AlertButton::NotNow, true),
            ]
        }
        AlertKind::Failure { .. } if RetryableJob::from_alert(&a.id).is_some() => {
            vec![b('R', "Retry", AlertButton::RetryJob, true)]
        }
        AlertKind::Failure { .. } => failed_station(a)
            .filter(|&st| station_is(snap, st, StationStatus::Failed))
            .map(|_| b('R', "Retry station", AlertButton::RetryStation, true))
            .into_iter()
            .collect(),
        AlertKind::Question { .. }
        | AlertKind::AssignProject { .. }
        | AlertKind::Result { .. }
        | AlertKind::Stalled
        | AlertKind::RefsMoved { .. } => vec![],
    }
}

fn hhmm(snap: &Snapshot, at: Ts) -> String {
    chrono::FixedOffset::east_opt(snap.utc_offset_secs).map_or_else(
        || at.format("%H:%M").to_string(),
        |o| at.with_timezone(&o).format("%H:%M").to_string(),
    )
}

/// `2h`, `1h30m`, `30m`: the marker's `~` units.
fn estimate(hours: f64) -> String {
    let secs = estimate_secs_from_hours(hours);
    let mut out = String::new();
    for (n, unit) in [(secs / 3600, 'h'), (secs / 60 % 60, 'm')] {
        if n > 0 {
            out.push_str(&format!("{n}{unit}"));
        }
    }
    out
}

fn flag_word(f: SignoffFlag) -> &'static str {
    match f {
        SignoffFlag::Decision => "decision",
        SignoffFlag::Merge => "merge",
        SignoffFlag::Prod => "prod",
        SignoffFlag::Security => "security",
    }
}

/// F37: one read-only row per step, `☑ <id> <title>  ~<est>  ETA <HH:MM>  [flags] [checks]`.
pub fn step_rows(snap: &Snapshot, pv: &PlanView) -> Vec<String> {
    pv.plan
        .steps
        .iter()
        .map(|s| {
            let head = sanitize_line(&format!("{} {}", s.id, s.title));
            if s.skip {
                return format!("☐ {head}  skip");
            }
            let mut out = format!("☑ {head}");
            if let Some(h) = s.estimate_hours {
                out.push_str(&format!("  ~{}", estimate(h)));
            }
            if let Some(eta) = pv.etas.get(&s.id) {
                out.push_str(&format!("  ETA {}", hhmm(snap, *eta)));
            }
            if !s.signoff.is_empty() {
                let derived = pv.derived.get(&s.id);
                let flags: Vec<String> = s
                    .signoff
                    .iter()
                    .map(|f| {
                        let star = derived.is_some_and(|d| d.iter().any(|(x, _)| x == f));
                        format!("{}{}", flag_word(*f), if star { "*" } else { "" })
                    })
                    .collect();
                out.push_str(&format!("  [{}]", flags.join(", ")));
            }
            if !s.acceptance.is_empty() {
                let checks: Vec<String> = s
                    .acceptance
                    .iter()
                    .map(|c| match c {
                        Check::Command { argv } => sanitize_line(&argv.join(" ")),
                        Check::Manual { text } => format!("manual: {}", sanitize_line(text)),
                    })
                    .collect();
                out.push_str(&format!("  [{}]", checks.join("; ")));
            }
            out
        })
        .collect()
}

/// The `[N] label` text of a button, with the console's text when its field is being typed.
fn button_text(b: &PopupButton, typing: Option<&str>) -> String {
    match typing {
        Some(t) => format!("[{}] {}: {t}", b.key, b.label.trim_end_matches('…')),
        None => format!("[{}] {}", b.key, b.label),
    }
}

/// The configured projects in board order; `AlertButton::ProjectPick(i)` indexes this.
pub fn pick_projects(snap: &Snapshot) -> Vec<(String, String)> {
    snap.lines
        .iter()
        .filter_map(|l| match &l.key {
            LineKey::Project(slug) => Some((slug.clone(), l.name.clone())),
            _ => None,
        })
        .collect()
}

fn option_row(
    n: usize,
    label: &str,
    desc: &str,
    clickable: Option<AlertButton>,
    highlight: bool,
    p: &Palette,
) -> Row {
    let mut text = format!("[{}] ☐ {label}", n + 1);
    if !desc.is_empty() {
        text.push_str(" — ");
        text.push_str(desc);
    }
    let color = if clickable.is_some() { p.label } else { p.done };
    Row {
        hit: clickable,
        highlight,
        ..Row::plain(truncate_chars(&text, body_chars()), color, Flow::List)
    }
}

fn button(text: &str, color: Rgba, b: AlertButton) -> Span {
    Span {
        text: text.into(),
        color,
        hit: Some(b),
    }
}

/// How many rows of the shown popup are paged, so scrolling stops at the end.
pub fn paged_len(snap: &Snapshot, ps: &PopupState) -> usize {
    let Some(a) = snap.alerts.iter().find(|a| a.id == ps.alert) else {
        return 0;
    };
    let train = a.train.and_then(|id| snap.trains.get(&id));
    let p = crate::palette::palette(crate::palette::PaletteKind::Matte);
    content(snap, a, train, ps, None, chars_for(popup_w(a)), &p)
        .iter()
        .filter(|r| r.flow == Flow::Paged)
        .count()
}

fn content(
    snap: &Snapshot,
    a: &Alert,
    train: Option<&Train>,
    ps: &PopupState,
    typing: Option<&str>,
    wc: usize,
    p: &Palette,
) -> Vec<Row> {
    let line = alert_line(snap, a);
    let review = reviewed_plan(snap, a).or_else(|| match &a.kind {
        AlertKind::PlanReview { plan, .. } => snap.plans.get(plan),
        _ => None,
    });
    let title = match (train, review) {
        (Some(t), _) => match station_title(snap, t) {
            Some(st) => format!("{} · {line} / {st}", format_train_number(t.number)),
            None => format!("{} · {line}", format_train_number(t.number)),
        },
        (None, Some(v)) => format!("{line} / {}", title_from_prompt(&v.plan.goal)),
        (None, None) => line,
    };
    let mut rows = vec![Row::plain(truncate_chars(&title, wc), p.label, Flow::Fixed)];
    let answered = match &a.state {
        AlertState::Answered { answer, .. } => Some(answer.as_str()),
        _ => None,
    };
    let status = |s: &str, c| Row::plain(s, c, Flow::Fixed);
    match (&a.kind, answered) {
        (_, Some(_)) => rows.push(status("STATUS: ANSWERED", p.work)),
        (_, None) if a.state == AlertState::Expired => rows.push(status("STATUS: EXPIRED", p.done)),
        (
            AlertKind::Question { .. }
            | AlertKind::AssignProject { .. }
            | AlertKind::PlanReview { .. }
            | AlertKind::Permission { .. }
            | AlertKind::Signoff { .. }
            | AlertKind::GitApproval { .. }
            | AlertKind::Stopped { .. }
            | AlertKind::ParkedDefault { .. }
            | AlertKind::ConfirmRetry { .. },
            None,
        ) => {
            rows.push(status("STATUS: WAITING ON YOU", p.wait));
        }
        (AlertKind::MergeConflict { .. } | AlertKind::RefsMoved { .. }, None) => {
            rows.push(status("STATUS: FAILED", p.fail));
        }
        (AlertKind::Stalled, None) => {
            rows.push(status("STATUS: UNKNOWN", p.wait));
            rows.push(status("COMMUNICATION: NONE", p.wait));
            let n = train.map_or_else(|| "----".into(), |t| format_train_number(t.number));
            rows.push(status(&format!("Trying to contact train {n}…"), p.label));
        }
        (AlertKind::Result { .. }, None) => rows.push(status("STATUS: DONE", p.work)),
        (AlertKind::Failure { .. }, None) => rows.push(status("STATUS: FAILED", p.fail)),
    }

    let open = answered.is_none() && a.is_open();
    let clickable = |b: AlertButton| (open && a.answerable).then_some(b);
    if ps.picking_project {
        rows.push(Row::plain(
            "Log the decision under which project?",
            p.label,
            Flow::Text,
        ));
        for (i, (_, name)) in pick_projects(snap).iter().enumerate() {
            rows.push(option_row(
                i,
                name,
                "",
                Some(AlertButton::ProjectPick(i)),
                ps.highlighted == Some(i),
                p,
            ));
        }
        return rows;
    }
    match &a.kind {
        AlertKind::Question { questions } => {
            for q in questions {
                for l in wrap(&q.question, wc) {
                    rows.push(Row::plain(l, p.label, Flow::Text));
                }
                for (i, o) in q.options.iter().enumerate() {
                    rows.push(option_row(
                        i,
                        &o.label,
                        &o.description,
                        clickable(AlertButton::Option(i)),
                        open && ps.highlighted == Some(i),
                        p,
                    ));
                }
            }
        }
        AlertKind::AssignProject {
            options, prefill, ..
        } => {
            rows.push(Row::plain(
                "Which project is this train for?",
                p.label,
                Flow::Text,
            ));
            let highlighted = ps.highlighted.or(*prefill);
            for (i, o) in options.iter().enumerate() {
                rows.push(option_row(
                    i,
                    &o.label,
                    "",
                    clickable(AlertButton::Option(i)),
                    open && highlighted == Some(i),
                    p,
                ));
            }
        }
        AlertKind::Result { summary } => {
            for c in parse_cards(summary) {
                let mark = match c.mark.glyph() {
                    Some(g) => format!("{g} "),
                    None => "  ".into(),
                };
                rows.push(Row {
                    spans: vec![
                        Span {
                            text: mark,
                            color: c.mark.color(p),
                            hit: None,
                        },
                        Span {
                            text: truncate_chars(&c.text, wc - 2),
                            color: if c.mark == Mark::Plain {
                                p.label
                            } else {
                                c.mark.color(p)
                            },
                            hit: None,
                        },
                    ],
                    ..Row::plain("", p.label, Flow::List)
                });
            }
        }
        AlertKind::Failure { reason } => {
            for l in wrap(reason, wc) {
                rows.push(Row::plain(l, p.label, Flow::Text));
            }
        }
        AlertKind::Stalled => {}
        AlertKind::PlanReview { errors, .. } => {
            if let Some(v) = review {
                for r in step_rows(snap, v) {
                    let c = if r.starts_with('☐') {
                        p.done
                    } else {
                        p.label
                    };
                    rows.push(Row::plain(truncate_chars(&r, wc), c, Flow::List));
                }
                if v.derived.values().any(|d| !d.is_empty()) {
                    rows.push(Row::plain(DERIVED_LEGEND, p.glyph, Flow::List));
                }
                if let Some(end) = v.etas.values().max() {
                    let footer =
                        format!("plan ETA {} (×{:.1} learned)", hhmm(snap, *end), v.factor);
                    rows.push(Row::plain(
                        truncate_chars(&footer, wc),
                        p.glyph,
                        Flow::Fixed,
                    ));
                }
            }
            for e in errors {
                for l in wrap(e, wc) {
                    rows.push(Row::plain(l, p.fail, Flow::List));
                }
            }
        }
        AlertKind::Signoff {
            summary,
            checks,
            diffstat,
            manual,
            ..
        } => {
            text_rows(&mut rows, summary, wc, p.label);
            for c in checks {
                let (mark, color) = if c.passed {
                    (Mark::Done, Mark::Done.color(p))
                } else {
                    (Mark::Failed, Mark::Failed.color(p))
                };
                let mut t = format!(
                    "{} {}",
                    mark.glyph().unwrap_or(' '),
                    sanitize_line(&c.argv.join(" "))
                );
                if c.timed_out {
                    t.push_str(" (timed out)");
                }
                rows.push(Row::plain(truncate_chars(&t, wc), color, Flow::List));
            }
            text_rows(&mut rows, diffstat, wc, p.label);
            for m in manual {
                let t = format!("☐ {}", sanitize_line(m));
                rows.push(Row::plain(
                    truncate_chars(&t, wc),
                    Mark::Pending.color(p),
                    Flow::List,
                ));
            }
        }
        AlertKind::GitApproval { prs } => {
            for pr in prs {
                let head = sanitize_line(&format!("{} -> {}", pr.branch, pr.base));
                paged_rows(&mut rows, &head, wc, p.label);
                // Re-review 2026-12-21: where the push goes, as git resolves it now; a train can
                // re-point origin, and the push is refused if this changes before it runs.
                let dest = if pr.push_url.is_empty() {
                    "(origin not found)"
                } else {
                    &pr.push_url
                };
                paged_rows(
                    &mut rows,
                    &sanitize_line(&format!("Pushes to: {dest}")),
                    wc,
                    p.wait,
                );
                if !pr.open_pr.is_empty() {
                    let note = format!("PR already open: {} (approving only pushes)", pr.open_pr);
                    paged_rows(&mut rows, &sanitize_line(&note), wc, p.wait);
                }
                paged_rows(&mut rows, &format!("Title: {}", pr.title), wc, p.label);
                rows.push(Row::plain("Body:", p.glyph, Flow::Paged));
                for line in pr.body.lines() {
                    paged_rows(&mut rows, line, wc, p.label);
                }
                rows.push(Row::plain("Commits:", p.glyph, Flow::Paged));
                for c in &pr.commits {
                    paged_rows(&mut rows, c, wc, p.label);
                }
                for line in pr.diffstat.lines() {
                    paged_rows(&mut rows, line, wc, p.glyph);
                }
            }
        }
        AlertKind::Permission {
            tool,
            input_summary,
            ..
        } => {
            for line in format!("{tool}: {input_summary}").lines() {
                paged_rows(&mut rows, line, wc, p.label);
            }
        }
        AlertKind::MergeConflict { files, .. } => {
            for f in files {
                let f = truncate_chars(&sanitize_line(f), wc);
                rows.push(Row::plain(f, p.label, Flow::List));
            }
        }
        AlertKind::Stopped { summary, .. } | AlertKind::ConfirmRetry { summary, .. } => {
            text_rows(&mut rows, summary, wc, p.label);
        }
        AlertKind::ParkedDefault {
            question, default, ..
        } => {
            text_rows(&mut rows, question, wc, p.label);
            let d = truncate_chars(&format!("Default: {}", sanitize_line(default)), wc);
            rows.push(Row::plain(d, p.label, Flow::Fixed));
        }
        AlertKind::RefsMoved { moved } => {
            for m in moved {
                let m = truncate_chars(&sanitize_line(m), wc);
                rows.push(Row::plain(m, p.label, Flow::List));
            }
        }
    }

    if answered.is_none() {
        for b in buttons(snap, a) {
            let typing = (b.button == AlertButton::Field).then_some(typing).flatten();
            let text = truncate_chars(&button_text(&b, typing), wc);
            let highlight = b.enabled
                && match b.button {
                    AlertButton::Option(i) => ps.highlighted == Some(i),
                    AlertButton::Field => typing.is_some(),
                    _ => false,
                };
            rows.push(Row {
                hit: b.enabled.then(|| b.button.clone()),
                highlight,
                ..Row::plain(text, if b.enabled { p.label } else { p.done }, Flow::Fixed)
            });
        }
    }

    // F36: Result alerts get no [Log decision] in M1.
    let is_result = matches!(a.kind, AlertKind::Result { .. });
    if let Some(ans) = answered {
        rows.push(Row::plain(
            truncate_chars(&format!("Answer: {ans}"), wc),
            p.done,
            Flow::Fixed,
        ));
        if !is_result && a.decision.is_none() {
            rows.push(Row {
                spans: vec![button("[Log decision]", p.idle, AlertButton::LogDecision)],
                ..Row::plain("", p.label, Flow::Fixed)
            });
        }
    } else if open && !a.answerable && matches!(a.kind, AlertKind::Question { .. }) {
        let mut spans = vec![Span {
            text: "Answer in terminal  ".into(),
            color: p.wait,
            hit: None,
        }];
        if train.is_some() {
            spans.push(button(
                "[Copy session id]",
                p.idle,
                AlertButton::CopySessionId,
            ));
        }
        rows.push(Row {
            spans,
            ..Row::plain("", p.label, Flow::Fixed)
        });
    }
    rows
}

/// Wrapped, never truncated: an empty line stays as a blank row.
fn paged_rows(rows: &mut Vec<Row>, text: &str, wc: usize, color: Rgba) {
    let lines = wrap(text, wc);
    if lines.is_empty() {
        rows.push(Row::plain("", color, Flow::Paged));
    }
    for l in lines {
        rows.push(Row::plain(l, color, Flow::Paged));
    }
}

/// Shows a window of the paged rows that fits `cap`, from `scroll`, with a line saying
/// where it is; other rows stay. `None` when nothing is paged or everything fits.
pub fn page_rows(rows: &mut Vec<Row>, cap: usize, scroll: usize, color: Rgba) -> Option<usize> {
    let paged: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i].flow == Flow::Paged)
        .collect();
    if paged.is_empty() || rows.len() <= cap {
        return None;
    }
    let room = cap.saturating_sub(rows.len() - paged.len() + 1).max(3);
    let n = paged.len();
    let start = scroll.min(n.saturating_sub(room));
    let end = (start + room).min(n);
    let mut kept: Vec<Row> = Vec::with_capacity(rows.len());
    for (i, r) in std::mem::take(rows).into_iter().enumerate() {
        match paged.iter().position(|&p| p == i) {
            Some(k) if (start..end).contains(&k) => kept.push(r),
            Some(_) => {}
            None => kept.push(r),
        }
    }
    let at = kept
        .iter()
        .position(|r| r.flow == Flow::Paged)
        .unwrap_or(kept.len());
    let more = if end < n {
        "  PgDn for more"
    } else {
        "  (end)"
    };
    kept.insert(
        at,
        Row::plain(
            format!("lines {}-{end} of {n}, PgUp/PgDn{more}", start + 1),
            color,
            Flow::Fixed,
        ),
    );
    *rows = kept;
    Some(start)
}

/// Untrusted multi-line text (an agent's summary, a diffstat): sanitised, wrapped, and cut
/// by the height cap like a question.
fn text_rows(rows: &mut Vec<Row>, text: &str, wc: usize, color: Rgba) {
    for l in wrap(text, wc) {
        rows.push(Row::plain(l, color, Flow::Text));
    }
}

fn ends_more(row: &mut Row, wc: usize) {
    let keep = wc.saturating_sub(MORE.chars().count() + 1);
    let text: String = row.text().chars().take(keep).collect();
    let color = row.spans.first().map_or(Rgba::hex(0), |s| s.color);
    *row = Row::plain(format!("{} {MORE}", text.trim_end()), color, row.flow);
}

/// Cuts rows to `cap`: question text first (from its end, keeping one line), then list rows.
/// The last line that remains before the cut ends with `MORE`.
fn cap_rows(rows: &mut Vec<Row>, cap: usize, wc: usize) {
    if rows.len() <= cap {
        return;
    }
    let mut over = rows.len() - cap;
    let mut cut_text = false;
    while over > 0 && rows.iter().filter(|r| r.flow == Flow::Text).count() > 1 {
        let i = rows.iter().rposition(|r| r.flow == Flow::Text).unwrap_or(0);
        rows.remove(i);
        over -= 1;
        cut_text = true;
    }
    let mut cut_list = false;
    while over > 0 {
        let Some(i) = rows.iter().rposition(|r| r.flow == Flow::List) else {
            break;
        };
        rows.remove(i);
        over -= 1;
        cut_list = true;
    }
    let flow = if cut_list { Flow::List } else { Flow::Text };
    if (cut_text || cut_list)
        && let Some(i) = rows
            .iter()
            .rposition(|r| r.flow == flow)
            .or_else(|| rows.iter().rposition(|r| r.flow == Flow::Text))
    {
        ends_more(&mut rows[i], wc);
    }
    rows.truncate(cap.max(1));
}

fn chrome_h() -> f32 {
    2.0 * BAND + TOP + PAD
}

pub fn plan(inp: &SceneInput, layout: &Layout) -> Option<PopupPlan> {
    let ps = inp.view.popup.as_ref()?;
    let snap = inp.snap;
    let a = snap.alerts.iter().find(|a| a.id == ps.alert)?;
    let train = a.train.and_then(|id| snap.trains.get(&id));
    let ov = Ov::new(inp);
    let w = popup_w(a);
    let wc = chars_for(w);
    let typing =
        (inp.view.field.as_ref() == Some(&a.id)).then(|| sanitize_line(inp.view.console.text()));
    let mut rows = content(snap, a, train, ps, typing.as_deref(), wc, &ov.p);
    let cap = ((ov.h * HEIGHT_CAP - chrome_h()) / ROW_H).floor().max(1.0) as usize;
    if page_rows(&mut rows, cap, ps.scroll, ov.p.glyph).is_none() {
        cap_rows(&mut rows, cap, wc);
    }
    let h = chrome_h() + rows.len() as f32 * ROW_H;

    let (left, top) = (MARGIN, MARGIN);
    let right = ov.w - MARGIN;
    let bottom = console::geom(inp).strip.y - MARGIN;
    let tag = train.filter(|t| layout.geom_of(t.id).is_some()).map(|t| {
        let s = inp.view.view().rect(tag_rect(layout, t));
        let k = ov.v.k;
        R {
            x: s.x / k,
            y: s.y / k,
            w: s.w / k,
            h: s.h / k,
        }
    });
    let (x, y) = match tag {
        Some(tr) => {
            let below = tr.y + tr.h + TAG_GAP;
            let y = if below + h <= bottom {
                below
            } else {
                tr.y - TAG_GAP - h
            };
            (tr.x - 24.0, y)
        }
        None => ((ov.w - w) / 2.0, (bottom - h) / 2.0),
    };
    let rect = R {
        x: x.min(right - w).max(left),
        y: y.min(bottom - h).max(top),
        w,
        h,
    };
    Some(PopupPlan {
        alert: a.id.clone(),
        tab: a.kind.tab(),
        rect,
        rows,
        tag: tag.map(|tr| P {
            x: (tr.x + tr.w / 2.0).clamp(0.0, ov.w),
            y: (tr.y + tr.h / 2.0).clamp(0.0, ov.h),
        }),
    })
}

/// The popup's frame stack, shared with the inset: offset white and yellow lines, a navy
/// band with a dashed cyan border, and the body. Returns the body rect.
pub(crate) fn frame(out: &mut Scene, ov: &Ov, r: R) -> R {
    let p = &ov.p;
    let shift = |dx: f32, dy: f32| R {
        x: r.x + dx,
        y: r.y + dy,
        ..r
    };
    ov.outline(&mut out.list, shift(-7.0, -5.0), 1.0, p.frame_white);
    ov.outline(&mut out.list, shift(-3.0, -9.0), 1.0, p.frame_yellow);
    ov.rect(&mut out.list, r, p.frame_navy);
    ov.dashed(&mut out.list, pad(r, -1.5), DASH, GAP, DASH_T, p.frame_dash);
    let body = pad(r, -BAND);
    ov.rect(&mut out.list, body, p.body);
    body
}

/// The frame's whole extent, offset lines and tab included, for the blocking hit.
pub(crate) fn frame_extent(r: R) -> R {
    R {
        x: r.x - 7.0,
        y: r.y - 9.0,
        w: r.w + 7.0,
        h: r.h + 9.0,
    }
}

pub(crate) fn tab(out: &mut Scene, ov: &Ov, r: R, text: &str) {
    let t = R {
        x: r.x + 10.0,
        y: r.y - 4.0,
        w: text_width(text, Cut::C7x9, 1.0) + 8.0,
        h: 13.0,
    };
    ov.rect(&mut out.list, t, ov.p.idle);
    ov.text(
        &mut out.list,
        text,
        t.x + 4.0,
        t.y + 2.0,
        Cut::C7x9,
        ov.p.bg,
    );
}

/// The ✕ in the body's top-right corner; returns its hit rect.
pub(crate) fn close(out: &mut Scene, ov: &Ov, body: R) -> R {
    let x = body.x + body.w - PAD - 7.0;
    ov.button(&mut out.list, "✕", x, body.y + 3.0, Cut::C7x9, ov.p.label)
}

pub fn draw(out: &mut Scene, inp: &SceneInput, layout: &Layout) {
    let Some(plan) = plan(inp, layout) else {
        return;
    };
    let ov = Ov::new(inp);
    let p = ov.p;
    let r = plan.rect;
    if let Some(t) = plan.tag {
        let ex = t.x.clamp(r.x + 8.0, r.x + r.w - 8.0);
        let ey = if t.y < r.y { r.y } else { r.y + r.h };
        out.list.prims.push(Prim::Seg {
            a: P {
                x: ov.v.x(ex),
                y: ov.v.y(ey),
            },
            b: P {
                x: ov.v.x(t.x),
                y: ov.v.y(t.y),
            },
            width: ov.v.k,
            color: p.glyph,
        });
    }
    let body = frame(out, &ov, r);
    tab(out, &ov, r, plan.tab);
    // Pushed before the buttons: hits resolve last-pushed-first, so they stay on top of it.
    ov.hit(out, frame_extent(r), Hit::Blocker);
    let id = plan.alert.clone();
    let hit = |out: &mut Scene, rr: R, button: AlertButton| {
        ov.hit(
            out,
            rr,
            Hit::Alert {
                id: id.clone(),
                button,
            },
        );
    };
    let c = close(out, &ov, body);
    hit(out, c, AlertButton::Close);
    for (i, row) in plan.rows.iter().enumerate() {
        let y = body.y + TOP + i as f32 * ROW_H;
        let rr = R {
            x: body.x + 2.0,
            y,
            w: body.w - 4.0,
            h: ROW_H,
        };
        if row.highlight {
            ov.rect(&mut out.list, rr, p.frame_dash.alpha(HIGHLIGHT_ALPHA));
        }
        let mut x = body.x + PAD;
        for s in &row.spans {
            let b = ov.button(&mut out.list, &s.text, x, y + 2.0, Cut::C5x7, s.color);
            if let Some(btn) = &s.hit {
                hit(out, b, btn.clone());
            }
            x += text_width(&s.text, Cut::C5x7, 1.0);
        }
        if let Some(btn) = &row.hit {
            hit(out, rr, btn.clone());
        }
    }
}
