use pelhaim_core::{
    Alert, AlertKind, AlertState, Snapshot, Station, StationStatus, TagResolution, Train,
    TrainState, format_train_number, sanitize_line, title_from_prompt, truncate_chars,
};

use crate::input::{ReviewTab, ReviewView, ViewState, review_signoff};
use crate::scene::inset;
use crate::scene::lines::{StationKind, station_clock, station_kind};
use crate::scene::popup::{self, pick_projects};
use crate::scene::{AlertButton, InsetAction};
use crate::scene::{
    LineTrain, agents_words, line_stops, line_trains, state_text, state_words, train_line,
};
use pelhaim_core::review::LoadedReview;

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct A11yNode {
    pub id: String,
    pub role: A11yRole,
    pub name: String,
    pub children: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum A11yRole {
    Window,
    Group,
    Train,
    /// A planned station on a line.
    Station,
    Dialog,
    Checkbox,
    Button,
    TextInput,
    /// Read-only text: a review's rows.
    Text,
}

pub const WINDOW_ID: &str = "window";
pub const CONSOLE_ID: &str = "console";

pub fn train_name(snap: &Snapshot, t: &Train) -> String {
    let mut s = format!(
        "Train {}, {}, {}",
        format_train_number(t.number),
        train_line(snap, t),
        state_words(t, snap)
    );
    // F31: a mis-tag is otherwise only a red outline.
    if let TagResolution::MisTagged(slug) = &t.tag {
        s.push_str(&format!(", tag: {slug} (unknown project)"));
    }
    s
}

/// A line train: its lead's number, the shown state, and the agents inside.
pub fn line_train_name(snap: &Snapshot, lt: &LineTrain) -> String {
    let lead = lt.lead(snap);
    let mut s = format!(
        "Train {}, {}, {}",
        format_train_number(lt.number),
        train_line(snap, lead),
        state_text(lt.state(snap), snap)
    );
    let members: Vec<&Train> = lt
        .members
        .iter()
        .filter_map(|id| snap.trains.get(id))
        .collect();
    if members.len() > 1 {
        let inside: Vec<String> = members
            .iter()
            .map(|m| {
                format!(
                    "{} {} ({})",
                    format_train_number(m.number),
                    m.label,
                    state_words(m, snap)
                )
            })
            .collect();
        s.push_str(&format!(
            ", {}: {}",
            agents_words(members.len()),
            inside.join("; ")
        ));
    }
    for m in &members {
        // F31: a mis-tag is otherwise only a red outline.
        if let TagResolution::MisTagged(slug) = &m.tag {
            s.push_str(&format!(", tag: {slug} (unknown project)"));
        }
    }
    // The tag's `✓`, when the shown state does not already say so.
    if lt.checking && lt.state(snap) != &TrainState::Checking {
        s.push_str(", checking");
    }
    s
}

/// A planned station: its title, its status in words, its clock, and an open conflict.
pub fn station_name(snap: &Snapshot, st: &Station, is_next: bool) -> String {
    let status = match (station_kind(snap, st), st.status) {
        (StationKind::Draft, _) => "draft",
        (_, StationStatus::Pending) => "pending",
        (_, StationStatus::Ready) => "ready",
        (_, StationStatus::Active) if st.overdue(snap.now) => "active, overdue",
        (_, StationStatus::Active) => "active",
        (_, StationStatus::Checking) => "checking",
        (_, StationStatus::AwaitingSignoff) => "waiting for your sign-off",
        (_, StationStatus::Done) => "done",
        (_, StationStatus::Failed) => "failed",
        (_, StationStatus::Skipped) => "skipped",
    };
    let mut s = format!("Station {}, {status}", st.title);
    if let Some(clock) = station_clock(snap, st, is_next) {
        s.push_str(&format!(", {clock}"));
    }
    let conflict = snap.alerts.iter().any(|a| {
        a.is_open()
            && matches!(a.kind, AlertKind::MergeConflict { station, .. } if station == st.id)
    });
    if conflict {
        s.push_str(", merge conflict");
    }
    s
}

/// The window node first; every other node is reachable from it through `children`.
pub fn a11y_tree(snap: &Snapshot, view: &ViewState) -> Vec<A11yNode> {
    a11y_tree_with(snap, view, None)
}

/// As `a11y_tree`, with the open review modal's loaded review (its files and rows).
pub fn a11y_tree_with(
    snap: &Snapshot,
    view: &ViewState,
    review: Option<&LoadedReview>,
) -> Vec<A11yNode> {
    let node = |id: String, role, name: String, children| A11yNode {
        id,
        role,
        name,
        children,
    };
    let mut out = vec![node(
        WINDOW_ID.into(),
        A11yRole::Window,
        "pelhaim".into(),
        vec![],
    )];
    let mut top = Vec::new();
    let trains = line_trains(snap);
    for (li, line) in snap.lines.iter().enumerate() {
        let id = format!("line:{li}");
        let mut kids = Vec::new();
        for lt in trains.iter().filter(|lt| lt.line == line.key) {
            let tid = format!("train:{}", lt.lead.0);
            kids.push(tid.clone());
            out.push(node(
                tid,
                A11yRole::Train,
                line_train_name(snap, lt),
                vec![],
            ));
        }
        // Observed stations stay out, so an observe-only tree is M1's.
        if line.active
            && let Some(stops) = line_stops(snap, line)
        {
            for (i, sid) in stops.stations.iter().enumerate() {
                let Some(st) = snap.stations.get(sid).filter(|s| s.plan.is_some()) else {
                    continue;
                };
                let nid = format!("station:{}", sid.0);
                kids.push(nid.clone());
                out.push(node(
                    nid,
                    A11yRole::Station,
                    station_name(snap, st, stops.next == Some(i)),
                    vec![],
                ));
            }
        }
        top.push(id.clone());
        out.push(node(id, A11yRole::Group, line.name.clone(), kids));
    }

    if let Some(st) = &view.cmd_palette {
        let id = "palette".to_string();
        let mut kids = Vec::new();
        for (i, e) in crate::cmdpal::entries(snap, st).iter().enumerate() {
            let cid = format!("palette:{i}");
            let mark = if i == st.highlighted {
                ", selected"
            } else {
                ""
            };
            kids.push(cid.clone());
            out.push(node(
                cid,
                A11yRole::Button,
                format!("{}{mark}", e.label),
                vec![],
            ));
        }
        top.push(id.clone());
        out.push(node(
            id,
            A11yRole::Dialog,
            format!(
                "Command palette: {}, filter {}",
                crate::cmdpal::title(&st.stage),
                st.filter
            ),
            kids,
        ));
    }

    if let Some(ps) = &view.popup
        && let Some(a) = snap.alerts.iter().find(|a| a.id == ps.alert)
    {
        let id = format!("dialog:{}", a.id.0);
        let train = a.train.and_then(|t| snap.trains.get(&t));
        let mut name = match train {
            Some(t) => format!(
                "{} alert, Train {}, {}",
                a.kind.tab(),
                format_train_number(t.number),
                train_line(snap, t)
            ),
            None => format!("{} alert, {}", a.kind.tab(), popup::alert_line(snap, a)),
        };
        let labels: Vec<String> = if ps.picking_project {
            name.push_str(": log the decision under which project?");
            pick_projects(snap).into_iter().map(|(_, n)| n).collect()
        } else {
            match &a.kind {
                AlertKind::Question { questions } => {
                    if let Some(q) = questions.first() {
                        name.push_str(&format!(": {}", q.question));
                    }
                    questions
                        .iter()
                        .flat_map(|q| q.options.iter().map(|o| o.label.clone()))
                        .collect()
                }
                AlertKind::AssignProject { options, .. } => {
                    name.push_str(": which project is this train for?");
                    options.iter().map(|o| o.label.clone()).collect()
                }
                AlertKind::Failure { reason } => {
                    name.push_str(&format!(": {reason}"));
                    vec![]
                }
                AlertKind::Result { .. } | AlertKind::Stalled => vec![],
                _ => {
                    name.push_str(&m2_name(snap, a));
                    vec![]
                }
            }
        };
        let mut kids = Vec::new();
        for (i, label) in labels.iter().enumerate() {
            let cid = format!("{id}:option:{i}");
            let mark = if ps.highlighted == Some(i) {
                ", selected"
            } else {
                ""
            };
            kids.push(cid.clone());
            out.push(node(
                cid,
                A11yRole::Checkbox,
                format!("{} {label}{mark}", i + 1),
                vec![],
            ));
        }
        if !ps.picking_project {
            if let AlertKind::PlanReview { plan, .. } = &a.kind
                && let Some(v) = snap.plans.get(plan)
            {
                for (i, row) in popup::step_rows(snap, v).into_iter().enumerate() {
                    let sid = format!("{id}:step:{i}");
                    kids.push(sid.clone());
                    out.push(node(
                        sid,
                        A11yRole::Checkbox,
                        format!("{row}, read-only"),
                        vec![],
                    ));
                }
            }
            for b in popup::buttons(snap, a) {
                let (bid, role, mut label) = match b.button {
                    AlertButton::Option(i) => (
                        format!("{id}:option:{i}"),
                        A11yRole::Checkbox,
                        format!("{} {}", b.key, b.label),
                    ),
                    _ => (
                        format!("{id}:{}", b.key.to_ascii_lowercase()),
                        A11yRole::Button,
                        b.label.trim_end_matches('…').to_string(),
                    ),
                };
                if !b.enabled {
                    label.push_str(", unavailable");
                } else if matches!(b.button, AlertButton::Option(i) if ps.highlighted == Some(i)) {
                    label.push_str(", selected");
                }
                kids.push(bid.clone());
                out.push(node(bid, role, label, vec![]));
            }
        }
        let mut button = |suffix: &str, label: &str| {
            let bid = format!("{id}:{suffix}");
            kids.push(bid.clone());
            out.push(node(bid, A11yRole::Button, label.into(), vec![]));
        };
        let answered = matches!(a.state, AlertState::Answered { .. });
        if answered && a.decision.is_none() && !matches!(a.kind, AlertKind::Result { .. }) {
            button("log", "Log decision");
        }
        if !a.answerable && train.is_some() && matches!(a.kind, AlertKind::Question { .. }) {
            button("copy", "Copy session id");
        }
        button("close", "Close to tray");
        top.push(id.clone());
        out.push(node(id, A11yRole::Dialog, name, kids));
    }

    if let Some(st) = &view.inset {
        inset_nodes(snap, st.train, view, &mut top, &mut out);
    }

    if let Some(rv) = &view.review {
        review_nodes(snap, rv, review, &mut top, &mut out);
    }

    top.push(CONSOLE_ID.into());
    out.push(node(
        CONSOLE_ID.into(),
        A11yRole::TextInput,
        "DISPATCH console".into(),
        vec![],
    ));
    out[0].children = top;
    out
}

const NAME_CHARS: usize = 200;

fn bounded(s: &str) -> String {
    truncate_chars(&sanitize_line(s), NAME_CHARS)
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

/// The dialog name's tail for an M2 alert: what it asks, in words.
fn m2_name(snap: &Snapshot, a: &Alert) -> String {
    match &a.kind {
        AlertKind::PlanReview { plan, errors, .. } => {
            let goal = snap
                .plans
                .get(plan)
                .map_or_else(String::new, |v| title_from_prompt(&v.plan.goal));
            let mut s = format!(": {}", bounded(&goal));
            if let Some(first) = errors.first() {
                s.push_str(&format!(
                    ", {}: {}",
                    plural(errors.len(), "error"),
                    bounded(first)
                ));
            }
            s
        }
        AlertKind::Signoff { station, .. } => {
            let title = snap
                .stations
                .get(station)
                .map_or_else(String::new, |s| s.title.clone());
            format!(": sign off {}", bounded(&title))
        }
        AlertKind::GitApproval { prs } => format!(": {}", plural(prs.len(), "pull request")),
        AlertKind::Permission {
            tool,
            input_summary,
            ..
        } => format!(": {}", bounded(&format!("{tool}: {input_summary}"))),
        AlertKind::MergeConflict { files, .. } => {
            format!(": merge conflict in {}", plural(files.len(), "file"))
        }
        AlertKind::Stopped { summary, .. } | AlertKind::ConfirmRetry { summary, .. } => {
            format!(": {}", bounded(summary))
        }
        AlertKind::ParkedDefault {
            question, default, ..
        } => format!(": {}", bounded(&format!("{question}, default: {default}"))),
        AlertKind::RefsMoved { moved } => {
            format!(
                ": {}",
                bounded(&format!("refs moved: {}", moved.join(", ")))
            )
        }
        AlertKind::Question { .. }
        | AlertKind::AssignProject { .. }
        | AlertKind::Result { .. }
        | AlertKind::Stalled
        | AlertKind::Failure { .. } => String::new(),
    }
}

/// Owner F: the inset's agent rows and the selected agent's actions, for a line with
/// launched agents only, so the observe-only tree stays M1's.
fn inset_nodes(
    snap: &Snapshot,
    t: pelhaim_core::TrainId,
    view: &ViewState,
    top: &mut Vec<String>,
    out: &mut Vec<A11yNode>,
) {
    let rows = inset::agents(snap, t);
    let Some(train) = snap.trains.get(&t).filter(|_| !rows.is_empty()) else {
        return;
    };
    let selected = inset::selected_agent(snap, t, view.inset_agent);
    let mut kids = Vec::new();
    for id in &rows {
        let Some(m) = snap.trains.get(id) else {
            continue;
        };
        let mut name = inset::agent_row(m);
        if selected == Some(*id) {
            name.push_str(", selected");
        }
        let nid = format!("inset:agent:{}", id.0);
        kids.push(nid.clone());
        out.push(A11yNode {
            id: nid,
            role: A11yRole::Checkbox,
            name,
            children: vec![],
        });
    }
    let actions = selected
        .and_then(|id| snap.trains.get(&id))
        .map(|a| inset::agent_actions(snap, a))
        .unwrap_or_default();
    for (act, _) in actions {
        let word = match act {
            InsetAction::TakeOver => "Take over",
            InsetAction::Stop => "Stop",
            InsetAction::Retry => "Retry",
            InsetAction::OpenWorktree => "Open worktree",
            InsetAction::Message => "Message",
            InsetAction::Redirect => "Redirect",
            _ => continue,
        };
        let nid = format!("inset:{}", word.to_ascii_lowercase().replace(' ', "-"));
        kids.push(nid.clone());
        out.push(A11yNode {
            id: nid,
            role: A11yRole::Button,
            name: word.into(),
            children: vec![],
        });
    }
    top.push("inset".into());
    out.push(A11yNode {
        id: "inset".into(),
        role: A11yRole::Dialog,
        name: format!(
            "Train {} agents, {}",
            format_train_number(train.number),
            train_line(snap, train)
        ),
        children: kids,
    });
}

/// The review modal as a dialog: its tabs, its sign-off buttons, then the shown tab's
/// content (the Changes files, or the tab's rows).
fn review_nodes(
    snap: &Snapshot,
    rv: &ReviewView,
    review: Option<&LoadedReview>,
    top: &mut Vec<String>,
    out: &mut Vec<A11yNode>,
) {
    use crate::scene::review::{brief_text, content_rows, title, waiting_text};
    let id = format!("review:{}", rv.station.0);
    let mut kids = Vec::new();
    let mut push = |kids: &mut Vec<String>, cid: String, role, name: String| {
        kids.push(cid.clone());
        out.push(A11yNode {
            id: cid,
            role,
            name,
            children: vec![],
        });
    };
    for tab in ReviewTab::ALL {
        let mark = if tab == rv.tab { ", selected" } else { "" };
        push(
            &mut kids,
            format!("{id}:tab:{}", tab.name().to_ascii_lowercase()),
            A11yRole::Button,
            format!("{} tab{mark}", tab.name()),
        );
    }
    if let Some(a) = review_signoff(snap, rv.station) {
        for b in popup::buttons(snap, a).into_iter().filter(|b| {
            b.enabled && matches!(b.button, AlertButton::Option(0) | AlertButton::Field)
        }) {
            push(
                &mut kids,
                format!("{id}:{}", b.key.to_ascii_lowercase()),
                A11yRole::Button,
                b.label.to_string(),
            );
        }
    }
    match review {
        None => push(
            &mut kids,
            format!("{id}:loading"),
            A11yRole::Text,
            waiting_text(rv).into(),
        ),
        Some(l) => {
            if rv.tab == ReviewTab::Changes {
                if !l.review.files.is_empty() {
                    push(
                        &mut kids,
                        format!("{id}:brief"),
                        A11yRole::Text,
                        brief_text(&l.review.brief()),
                    );
                }
                for (i, f) in l.review.files.iter().enumerate() {
                    let counts = if f.binary {
                        "binary".to_string()
                    } else {
                        format!("{} added, {} removed", f.added, f.removed)
                    };
                    let mark = if i == rv.file { ", selected" } else { "" };
                    push(
                        &mut kids,
                        format!("{id}:file:{i}"),
                        A11yRole::Checkbox,
                        format!("{}, {counts}{mark}", sanitize_line(&f.path)),
                    );
                }
            } else {
                for (i, r) in content_rows(snap, rv, l, 120)
                    .into_iter()
                    .filter(|r| !r.text.is_empty())
                    .enumerate()
                {
                    push(&mut kids, format!("{id}:row:{i}"), A11yRole::Text, r.text);
                }
            }
        }
    }
    top.push(id.clone());
    out.push(A11yNode {
        id,
        role: A11yRole::Dialog,
        name: title(snap, rv.station),
        children: kids,
    });
}
