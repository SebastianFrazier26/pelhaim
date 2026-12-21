//! M3a command palette: quick actions with project, train, line and queued-message pickers,
//! so nothing is typed as a slug or a number.

use pelhaim_core::{
    LineKey, Snapshot, TrainId, format_train_number, sanitize_line, truncate_chars,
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
    Decisions,
    ExportDecisions,
    Mode,
    Help,
}

const ACTIONS: &[(Action, &str)] = &[
    (Action::PlanGoal, "Plan a goal…"),
    (Action::Train(TrainAct::Message), "Message a train…"),
    (Action::Train(TrainAct::Redirect), "Redirect a train…"),
    (Action::Train(TrainAct::Stop), "Stop a train…"),
    (Action::CancelQueued, "Cancel a queued message…"),
    (Action::GotoLine, "Go to a line…"),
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
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct PaletteState {
    pub stage: Stage,
    pub filter: String,
    pub highlighted: usize,
}

impl Default for PaletteState {
    fn default() -> Self {
        PaletteState {
            stage: Stage::Actions,
            filter: String::new(),
            highlighted: 0,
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

/// Every entry of the stage, before filtering.
fn all_entries(snap: &Snapshot, stage: &Stage) -> Vec<Entry> {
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
    }
}

/// The stage's entries whose label contains the filter, case-blind.
pub fn entries(snap: &Snapshot, st: &PaletteState) -> Vec<Entry> {
    let f = st.filter.to_lowercase();
    all_entries(snap, &st.stage)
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
    }
}
