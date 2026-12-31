//! M3a command palette: quick actions with project, train, line and queued-message pickers,
//! so nothing is typed as a slug or a number.

use std::sync::Arc;

use pelhaim_core::conversation::SavedConversation;
use pelhaim_core::{
    LineKey, SessionKey, Snapshot, TrainId, format_train_number, sanitize_line, truncate_chars,
};

use crate::scene::inset;
use crate::scene::station_title;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrainAct {
    Message,
    Redirect,
    Stop,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Action {
    PlanGoal,
    Train(TrainAct),
    CancelQueued,
    GotoLine,
    /// M3c: a past session's conversation in the train view.
    SavedConversations,
    Decisions,
    ExportDecisions,
    Mode,
    Help,
}

/// "Saved conversations…" is a proposal (M3c build), as are its picker's title and empty
/// text below.
const ACTIONS: &[(Action, &str)] = &[
    (Action::PlanGoal, "Plan a goal…"),
    (Action::Train(TrainAct::Message), "Message a train…"),
    (Action::Train(TrainAct::Redirect), "Redirect a train…"),
    (Action::Train(TrainAct::Stop), "Stop a train…"),
    (Action::CancelQueued, "Cancel a queued message…"),
    (Action::GotoLine, "Go to a line…"),
    (Action::SavedConversations, "Saved conversations…"),
    (Action::Decisions, "Recent decisions"),
    (Action::ExportDecisions, "Export decisions"),
    (Action::Mode, "Mode"),
    (Action::Help, "Help"),
];

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Stage {
    Actions,
    Project,
    Train(TrainAct),
    Queued,
    Line,
    SavedProject,
    /// The saved sessions of one project folder.
    Saved(String),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PaletteState {
    pub stage: Stage,
    pub filter: String,
    pub highlighted: usize,
    /// The saved sessions, newest first, refreshed by the window while the palette is open.
    pub saved: Arc<Vec<SavedConversation>>,
}

impl Default for PaletteState {
    fn default() -> Self {
        PaletteState {
            stage: Stage::Actions,
            filter: String::new(),
            highlighted: 0,
            saved: Arc::default(),
        }
    }
}

/// What picking an entry means.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Pick {
    Action(Action),
    Project(String),
    Train(TrainAct, TrainId),
    Queued(TrainId, u64),
    Line(LineKey),
    SavedProject(String),
    Saved(SessionKey),
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub label: String,
    pub pick: Pick,
}

pub fn title(stage: &Stage) -> &'static str {
    match stage {
        Stage::Actions => "Palette",
        Stage::Project => "Pick a project",
        Stage::Train(TrainAct::Message) => "Message which train?",
        Stage::Train(TrainAct::Redirect) => "Redirect which train?",
        Stage::Train(TrainAct::Stop) => "Stop which train?",
        Stage::Queued => "Cancel which message?",
        Stage::Line => "Go to which line?",
        // Proposals (M3c build).
        Stage::SavedProject => "Saved conversations",
        Stage::Saved(_) => "Open which conversation?",
    }
}

fn train_label(snap: &Snapshot, id: TrainId) -> Option<String> {
    let t = snap.trains.get(&id)?;
    let line = snap
        .tracks
        .get(&t.track)
        .and_then(|tr| snap.lines.iter().find(|l| l.key == tr.line))
        .map_or("?", |l| l.name.as_str());
    let mut s = format!("{} {line}", format_train_number(t.number));
    if let Some(st) = station_title(snap, t) {
        s.push_str(" · ");
        s.push_str(&st);
    }
    Some(s)
}

/// Proposal (plan Task 10): `<date> <tool> <first 40 chars of the first owner or agent text>`.
pub fn saved_label(snap: &Snapshot, s: &SavedConversation) -> String {
    let date = chrono::FixedOffset::east_opt(snap.utc_offset_secs).map_or_else(
        || s.file.last_at.format("%Y-%m-%d").to_string(),
        |o| {
            s.file
                .last_at
                .with_timezone(&o)
                .format("%Y-%m-%d")
                .to_string()
        },
    );
    let tool = crate::scene::train_view::tool_name(s.file.tool);
    match &s.first {
        Some(t) => format!("{date} {tool} {}", truncate_chars(&sanitize_line(t), 40)),
        None => format!("{date} {tool}"),
    }
}

/// Every entry of the stage, before filtering.
fn all_entries(snap: &Snapshot, st: &PaletteState) -> Vec<Entry> {
    let stage = &st.stage;
    match stage {
        Stage::Actions => ACTIONS
            .iter()
            .filter(|(a, _)| snap.launch_enabled || !matches!(a, Action::PlanGoal))
            .map(|(a, l)| Entry {
                label: (*l).into(),
                pick: Pick::Action(*a),
            })
            .collect(),
        Stage::Project => snap
            .lines
            .iter()
            .filter_map(|l| match &l.key {
                LineKey::Project(slug) => Some(Entry {
                    label: l.name.clone(),
                    pick: Pick::Project(slug.clone()),
                }),
                _ => None,
            })
            .collect(),
        Stage::Train(act) => snap
            .trains
            .values()
            .filter(|t| inset::drives(t))
            .filter_map(|t| {
                Some(Entry {
                    label: train_label(snap, t.id)?,
                    pick: Pick::Train(*act, t.id),
                })
            })
            .collect(),
        Stage::Queued => snap
            .queued
            .iter()
            .filter_map(|q| {
                let n = format_train_number(snap.trains.get(&q.train)?.number);
                Some(Entry {
                    label: format!("{n}: {}", truncate_chars(&sanitize_line(&q.text), 48)),
                    pick: Pick::Queued(q.train, q.id),
                })
            })
            .collect(),
        Stage::Line => snap
            .lines
            .iter()
            .map(|l| Entry {
                label: l.name.clone(),
                pick: Pick::Line(l.key.clone()),
            })
            .collect(),
        Stage::SavedProject => {
            let mut out: Vec<Entry> = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for s in st.saved.iter() {
                let p = &s.file.project;
                if seen.insert(p.as_str()) {
                    out.push(Entry {
                        label: crate::scene::train_view::project_name(snap, p),
                        pick: Pick::SavedProject(p.clone()),
                    });
                }
            }
            out
        }
        Stage::Saved(project) => st
            .saved
            .iter()
            .filter(|s| &s.file.project == project)
            .map(|s| Entry {
                label: saved_label(snap, s),
                pick: Pick::Saved(s.file.key.clone()),
            })
            .collect(),
    }
}

/// The stage's entries whose label contains the filter, case-blind.
pub fn entries(snap: &Snapshot, st: &PaletteState) -> Vec<Entry> {
    let f = st.filter.to_lowercase();
    all_entries(snap, st)
        .into_iter()
        .filter(|e| e.label.to_lowercase().contains(&f))
        .collect()
}

/// What an empty picker says instead of rows.
pub fn empty_text(stage: &Stage) -> &'static str {
    match stage {
        Stage::Actions => "no action matches",
        Stage::Project => "no project lines",
        Stage::Train(_) => "no train pelhaim drives",
        Stage::Queued => "no queued messages",
        Stage::Line => "no line matches",
        // Proposal (M3c build).
        Stage::SavedProject | Stage::Saved(_) => "no saved conversations",
    }
}
