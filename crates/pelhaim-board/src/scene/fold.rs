//! Owner, 2026-11-24: one train per line. The engine keeps a train per session (alerts,
//! ETAs and remote stay per session); the board folds a line's sessions into one train
//! each frame, so nothing about the fold is stored.

use pelhaim_core::{
    LEG_BLOCKS, LineKey, LineView, RuntimeRef, Snapshot, StationId, StationStatus, TrackId, Train,
    TrainId, TrainState,
};

#[derive(Clone, PartialEq, Debug)]
pub struct LineTrain {
    pub line: LineKey,
    /// The earliest-started session that is not done (else the earliest): its number is
    /// the tag's, and its id is the tag's hit.
    pub lead: TrainId,
    pub number: u16,
    /// Lead first, then by start time.
    pub members: Vec<TrainId>,
    /// The member whose state the train shows, by `state_rank`.
    pub shown: TrainId,
    /// Every member's stations and the line's planned ones, the oldest folded past
    /// `max_stations`.
    pub stations: Vec<StationId>,
    /// Stations folded here plus those the engine already folded per track.
    pub folded: u32,
    /// The station the train runs to: the oldest still active one.
    pub next: Option<usize>,
    /// The head in legs: station `i` sits at `i + 1`, the line ends at `stations.len() + 1`.
    pub at: f32,
    pub berthed: bool,
    /// Launched agents in flight. Observed sessions are not counted, so an observe-only
    /// tag stays M1's.
    pub running: u32,
    /// Some member is Checking: the tag carries a `✓`.
    pub checking: bool,
}

/// A line's stations as drawn, with or without a train: an approved plan shows its
/// stations before any agent runs, and a draft never has one (owner A).
#[derive(Clone, PartialEq, Debug)]
pub struct LineStops {
    pub stations: Vec<StationId>,
    pub folded: u32,
    pub next: Option<usize>,
    pub at: f32,
    pub berthed: bool,
}

impl LineTrain {
    pub fn has(&self, id: TrainId) -> bool {
        self.members.contains(&id)
    }

    pub fn state<'a>(&self, snap: &'a Snapshot) -> &'a TrainState {
        &snap.trains[&self.shown].state
    }

    pub fn lead<'a>(&self, snap: &'a Snapshot) -> &'a Train {
        &snap.trains[&self.lead]
    }
}

/// Owner order, 2026-11-24: waiting on you > failed > working > stalled > idle > done.
/// M2: a sign-off waits on you, Checking is working, and a taken-over agent ranks just
/// above done, since pelhaim no longer drives it.
pub fn state_rank(s: &TrainState) -> u8 {
    match s {
        TrainState::Waiting(_)
        | TrainState::ProbablyWaiting
        | TrainState::DoneAwaitingSignoff(_) => 0,
        TrainState::Failed(_) => 1,
        TrainState::Working | TrainState::Checking => 2,
        TrainState::Stalled => 3,
        TrainState::Idle => 4,
        TrainState::Detached => 5,
        TrainState::Done => 6,
    }
}

/// One train per line with any session on it, in line order. DISPATCH draws none (§5.3).
pub fn line_trains(snap: &Snapshot) -> Vec<LineTrain> {
    snap.lines
        .iter()
        .filter(|l| l.key != LineKey::Dispatch)
        .filter_map(|l| fold_line(snap, &l.key, &l.tracks))
        .collect()
}

pub fn line_train_of(snap: &Snapshot, id: TrainId) -> Option<LineTrain> {
    line_trains(snap).into_iter().find(|lt| lt.has(id))
}

/// The line's stations, or `None` when it has neither a session nor a planned station.
pub fn line_stops(snap: &Snapshot, line: &LineView) -> Option<LineStops> {
    if line.key == LineKey::Dispatch {
        return None;
    }
    let members = members(snap, &line.tracks);
    let planned = plan_tracks(snap, &line.tracks);
    let stops = fold_stops(snap, &members, &planned);
    (!members.is_empty() || !stops.stations.is_empty()).then_some(stops)
}

fn members<'a>(snap: &'a Snapshot, tracks: &[TrackId]) -> Vec<&'a Train> {
    let mut members: Vec<&Train> = snap
        .trains
        .values()
        .filter(|t| tracks.contains(&t.track))
        .collect();
    members.sort_by_key(|t| (t.counters.started, t.id));
    members
}

/// The line's tracks no session runs on: the engine's plan tracks (owner A).
fn plan_tracks(snap: &Snapshot, tracks: &[TrackId]) -> Vec<TrackId> {
    tracks
        .iter()
        .copied()
        .filter(|tr| !snap.trains.values().any(|t| t.track == *tr))
        .collect()
}

fn lead_of(members: &[&Train]) -> TrainId {
    members
        .iter()
        .find(|t| t.state != TrainState::Done)
        .unwrap_or(&members[0])
        .id
}

fn launched(t: &Train) -> bool {
    matches!(
        t.runtime,
        RuntimeRef::LaunchedClaude { .. } | RuntimeRef::LaunchedCodex { .. }
    )
}

fn in_flight(s: &TrainState) -> bool {
    !matches!(
        s,
        TrainState::Idle | TrainState::Done | TrainState::Failed(_) | TrainState::Detached
    )
}

/// A planned station that has not started yet: it waits at the far end of the line.
fn unstarted(snap: &Snapshot, s: StationId) -> bool {
    let st = &snap.stations[&s];
    st.plan.is_some()
        && matches!(
            st.status,
            StationStatus::Pending | StationStatus::Ready | StationStatus::Skipped
        )
}

fn fold_stops(snap: &Snapshot, members: &[&Train], planned: &[TrackId]) -> LineStops {
    let mut observed: Vec<StationId> = members
        .iter()
        .filter_map(|t| snap.tracks.get(&t.track))
        .flat_map(|tr| tr.stations.iter().copied())
        .filter(|s| snap.stations.contains_key(s))
        .collect();
    observed.sort_by_key(|s| (snap.stations[s].started, *s));
    // Each plan track is already in the engine's order (by ETA); merging, rather than
    // sorting, keeps that order while a started step slots in among the observed
    // stations by its start time.
    let plan: Vec<StationId> = planned
        .iter()
        .filter_map(|tr| snap.tracks.get(tr))
        .flat_map(|tr| tr.stations.iter().copied())
        .filter(|s| snap.stations.contains_key(s))
        .collect();
    let key = |s: StationId| (unstarted(snap, s), snap.stations[&s].started, s);
    let mut stations = Vec::with_capacity(observed.len() + plan.len());
    let (mut o, mut p) = (observed.into_iter().peekable(), plan.into_iter().peekable());
    loop {
        let take_plan = match (o.peek(), p.peek()) {
            (Some(&a), Some(&b)) => key(b) < key(a),
            (None, Some(_)) => true,
            (Some(_), None) => false,
            (None, None) => break,
        };
        stations.extend(if take_plan { p.next() } else { o.next() });
    }

    // F7: a planned station that still has work left never folds into "+N earlier".
    let cap = snap.max_stations.max(1) as usize;
    let mut over = stations.len().saturating_sub(cap);
    let mut dropped = 0u32;
    stations.retain(|s| {
        let st = &snap.stations[s];
        let keep = over == 0 || (st.plan.is_some() && st.status != StationStatus::Done);
        if !keep {
            over -= 1;
            dropped += 1;
        }
        keep
    });
    let folded = dropped
        + members
            .iter()
            .filter_map(|t| snap.tracks.get(&t.track))
            .chain(planned.iter().filter_map(|tr| snap.tracks.get(tr)))
            .map(|tr| tr.folded)
            .sum::<u32>();

    let next = stations
        .iter()
        .position(|s| snap.stations[s].status == StationStatus::Active);
    let last_block = f32::from(LEG_BLOCKS - 1);
    let (at, berthed) = match next {
        Some(j) => {
            let st = &snap.stations[&stations[j]];
            // The leg's progress belongs to the session that owns the station.
            let owner = members.iter().find(|t| t.track == st.track);
            let own_leg = snap
                .tracks
                .get(&st.track)
                .and_then(|tr| tr.stations.iter().position(|s| *s == st.id));
            match owner {
                Some(t) if Some(usize::from(t.position.leg)) == own_leg => {
                    let f = (f32::from(t.position.block) / last_block).min(1.0);
                    (j as f32 + f, t.position.berthed && f >= 1.0)
                }
                _ => (j as f32, false),
            }
        }
        // Nothing running: the train waits short of the first planned station left to do.
        None => match stations.iter().position(|s| {
            !matches!(
                snap.stations[s].status,
                StationStatus::Done | StationStatus::Skipped
            )
        }) {
            Some(j) => (j as f32, false),
            None if !stations.is_empty() => (stations.len() as f32, true),
            None if members.is_empty() => (0.0, false),
            None => {
                let lead = lead_of(members);
                let t = members.iter().find(|t| t.id == lead).expect("lead");
                ((f32::from(t.position.block) / last_block).min(1.0), false)
            }
        },
    };
    LineStops {
        stations,
        folded,
        next,
        at,
        berthed,
    }
}

fn fold_line(snap: &Snapshot, key: &LineKey, tracks: &[TrackId]) -> Option<LineTrain> {
    let members = members(snap, tracks);
    if members.is_empty() {
        return None;
    }
    let lead = lead_of(&members);
    let shown = members
        .iter()
        .min_by_key(|t| (state_rank(&t.state), t.counters.started, t.id))
        .expect("non-empty")
        .id;
    let stops = fold_stops(snap, &members, &plan_tracks(snap, tracks));
    let running = members
        .iter()
        .filter(|t| launched(t) && in_flight(&t.state))
        .count() as u32;
    let checking = members.iter().any(|t| t.state == TrainState::Checking);

    let number = snap.trains[&lead].number;
    let mut ordered: Vec<TrainId> = vec![lead];
    ordered.extend(members.iter().map(|t| t.id).filter(|&id| id != lead));
    Some(LineTrain {
        line: key.clone(),
        lead,
        number,
        members: ordered,
        shown,
        stations: stops.stations,
        folded: stops.folded,
        next: stops.next,
        at: stops.at,
        berthed: stops.berthed,
        running,
        checking,
    })
}
