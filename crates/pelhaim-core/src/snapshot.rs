use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::event::Ts;
use crate::ids::{PlanId, StationId, TrackId, TrainId};
use crate::model::{Alert, Decision, Fork, KeepAwakeStatus, LineKey, Station, Track, Train};
use crate::plan::{FlagReason, Plan, SignoffFlag};

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct Snapshot {
    pub version: u64,
    pub now: Ts,
    pub lines: Vec<LineView>,
    pub tracks: BTreeMap<TrackId, Track>,
    pub stations: BTreeMap<StationId, Station>,
    pub trains: BTreeMap<TrainId, Train>,
    pub forks: Vec<Fork>,
    pub alerts: Vec<Alert>,
    pub decisions_recent: Vec<Decision>,
    pub decisions_unexported: u32,
    pub keep_awake: KeepAwakeStatus,
    /// The local offset arrival clocks are shown in.
    pub utc_offset_secs: i32,
    /// `[board].max_stations`: the board folds a line's merged stations to this many.
    #[serde(default = "default_max_stations")]
    pub max_stations: u32,
    /// F29: what the plan review and the planned stations are drawn from.
    #[serde(default)]
    pub plans: BTreeMap<PlanId, PlanView>,
    /// `mode` includes launch: what the console's `/mode` reports.
    #[serde(default)]
    pub launch_enabled: bool,
    /// Owner messages pelhaim holds for trains that are mid-turn, oldest first per train.
    #[serde(default)]
    pub queued: Vec<QueuedMessage>,
    /// Planner requests still running, oldest first: project and goal only.
    #[serde(default)]
    pub planning: Vec<Planning>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct Planning {
    pub id: u32,
    pub project: String,
    pub goal: String,
    pub revising: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct QueuedMessage {
    pub id: u64,
    pub train: TrainId,
    pub text: String,
    pub at: Ts,
    /// Sent as soon as the interrupt it asked for lands, ahead of plain messages.
    pub redirect: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct PlanView {
    pub plan: Plan,
    pub factor: f64,
    /// Every non-skipped step's projected clock, by step id; none for a step without an estimate.
    pub etas: BTreeMap<String, Ts>,
    /// Flags pelhaim added to `signoff` itself, by step id (owner E).
    pub derived: BTreeMap<String, Vec<(SignoffFlag, FlagReason)>>,
    pub approved_at: Option<Ts>,
}

fn default_max_stations() -> u32 {
    5
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct LineView {
    pub key: LineKey,
    pub name: String,
    pub tracks: Vec<TrackId>,
    pub open_decisions: u32,
    pub format_untested: bool,
    pub has_open_alert: bool,
    pub active: bool,
    /// DISPATCH only: active trains descended from an orchestrator session.
    pub running: u32,
    /// `[[project]].color`, unparsed: the board owns the line palette.
    #[serde(default)]
    pub color: Option<String>,
    /// F35: the project's `[project_overrides]` loosen the default approval policy.
    #[serde(default)]
    pub policy_loosened: bool,
}
