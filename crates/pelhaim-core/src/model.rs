use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::event::{Question, Ts};
use crate::ids::{AlertId, DecisionId, ForkId, PlanId, SessionKey, StationId, TrackId, TrainId};
use crate::orch::{CheckResult, PrSpec};
use crate::plan::SignoffFlag;
use crate::review::ReviewBrief;

pub const LEG_BLOCKS: u16 = 10;

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Debug)]
pub enum LineKey {
    Dispatch,
    Project(String),
    Unsorted,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Debug)]
pub enum AssignTarget {
    Project(String),
    Dispatch,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Debug)]
pub enum TagResolution {
    Tagged(String),
    Untagged,
    MisTagged(String),
    Assigned(AssignTarget),
    /// Untagged, placed by the repository its cwd lies in (§7.7, 2026-11-24).
    Repo(String),
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum TrainState {
    Idle,
    Working,
    Waiting(AlertId),
    ProbablyWaiting,
    Failed(String),
    Done,
    Stalled,
    Checking,
    DoneAwaitingSignoff(AlertId),
    /// Taken over in a terminal: observe follows it, pelhaim no longer drives it.
    Detached,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum StationStatus {
    Active,
    Done,
    Pending,
    Ready,
    Checking,
    AwaitingSignoff,
    Failed,
    Skipped,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
pub struct Position {
    pub leg: u16,
    pub block: u16,
    pub berthed: bool,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum RuntimeRef {
    ObservedClaude {
        path: PathBuf,
        session_id: String,
        agent_id: Option<String>,
    },
    ObservedCodex {
        path: PathBuf,
        session_id: String,
    },
    /// Empty until the orchestrator reports the id it launched with.
    LaunchedClaude {
        session_id: String,
    },
    LaunchedCodex {
        thread_id: Option<String>,
    },
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct Counters {
    pub tool_calls: u32,
    pub turns: u32,
    pub started: Ts,
    pub last_seen: Ts,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct Track {
    pub id: TrackId,
    pub line: LineKey,
    pub session: SessionKey,
    pub stations: Vec<StationId>,
    pub origin: Option<ForkId>,
    pub last_activity: Ts,
    /// Stations dropped off the front past `max_stations`, drawn as "+N earlier".
    pub folded: u32,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct Station {
    pub id: StationId,
    pub track: TrackId,
    pub title: String,
    pub status: StationStatus,
    /// When its marker was read: the station's task starts there.
    pub started: Ts,
    pub estimate_secs: Option<u32>,
    /// `started` + estimate × the learned correction factor at that moment.
    pub eta: Option<Ts>,
    /// A planned station: a view of the engine's step state, never its source.
    #[serde(default)]
    pub plan: Option<(PlanId, String)>,
    /// Done, and no dependant still waits to branch from or runs on its branch:
    /// the orchestrator may remove its worktree.
    #[serde(default)]
    pub releasable: bool,
    /// When the stop closed (Done or awaiting sign-off): the end of its review window.
    #[serde(default)]
    pub closed: Option<Ts>,
    /// A planned station's captured review, counts only; the body stays in the store.
    #[serde(default)]
    pub review: Option<ReviewBrief>,
    /// The `capture_seq` behind `review`: a recapture with the same counts still changes it,
    /// so the window's review cache knows its copy is stale.
    #[serde(default)]
    pub review_seq: u64,
}

impl Station {
    pub fn overdue(&self, now: Ts) -> bool {
        self.status == StationStatus::Active && self.eta.is_some_and(|eta| now > eta)
    }
}

/// One completed station with an estimate: numbers only, never its name.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct StationTiming {
    /// `<session key>#<station ordinal>`, so a catch-up replay records nothing twice.
    pub key: String,
    pub project: Option<String>,
    pub estimate_secs: u32,
    pub actual_secs: u32,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct Train {
    pub id: TrainId,
    pub number: u16,
    pub track: TrackId,
    pub session: SessionKey,
    pub position: Position,
    pub state: TrainState,
    pub tag: TagResolution,
    pub runtime: RuntimeRef,
    pub parent: Option<TrainId>,
    pub label: String,
    pub counters: Counters,
    pub cwd: Option<String>,
    pub version_untested: bool,
    #[serde(skip)]
    pub tail: Vec<String>,
    /// Memory only, like `tail`: never in a serialized snapshot or the remote.
    #[serde(skip)]
    pub checklist: Option<crate::conversation::Checklist>,
    /// The newest tool call's one-line summary, cleared at turn end. Memory only.
    #[serde(skip)]
    pub current_tool: Option<String>,
    #[serde(default)]
    pub worktree: Option<Worktree>,
    /// The projected clock of the last station on its plan's final column.
    #[serde(default)]
    pub projected_arrival: Option<Ts>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: String,
    pub base: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct Fork {
    pub id: ForkId,
    pub parent_track: TrackId,
    pub at: Position,
    pub child_track: TrackId,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum Origin {
    Local,
    Remote { device_id: String },
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum AnsweredBy {
    Local,
    Remote { device_id: String },
    Terminal,
}

impl From<Origin> for AnsweredBy {
    fn from(o: Origin) -> Self {
        match o {
            Origin::Local => AnsweredBy::Local,
            Origin::Remote { device_id } => AnsweredBy::Remote { device_id },
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct AssignOption {
    pub label: String,
    pub target: AssignTarget,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum AlertKind {
    Question {
        questions: Vec<Question>,
    },
    Result {
        summary: String,
    },
    Stalled,
    AssignProject {
        session: SessionKey,
        options: Vec<AssignOption>,
        prefill: Option<usize>,
    },
    Failure {
        reason: String,
    },
    PlanReview {
        plan: PlanId,
        revision: u32,
        errors: Vec<String>,
    },
    Permission {
        tool: String,
        input_summary: String,
        request_id: String,
    },
    Signoff {
        station: StationId,
        attempt: u32,
        flags: Vec<SignoffFlag>,
        summary: String,
        checks: Vec<CheckResult>,
        diffstat: String,
        manual: Vec<String>,
    },
    GitApproval {
        prs: Vec<PrSpec>,
    },
    MergeConflict {
        station: StationId,
        branch: String,
        other: String,
        files: Vec<String>,
    },
    Stopped {
        summary: String,
        can_send: bool,
    },
    ParkedDefault {
        question: String,
        default: String,
        decision: DecisionId,
    },
    RefsMoved {
        moved: Vec<String>,
    },
    /// Retry on a station taken over in a terminal: the owner may still have that session
    /// open, and Retry would resume it here too.
    ConfirmRetry {
        station: StationId,
        summary: String,
    },
}

impl AlertKind {
    pub fn tab(&self) -> &'static str {
        match self {
            AlertKind::Question { .. } => "Question",
            AlertKind::Result { .. } => "Result",
            AlertKind::Stalled => "Stalled",
            AlertKind::AssignProject { .. } => "Assign",
            AlertKind::Failure { .. } => "Failure",
            AlertKind::PlanReview { .. } => "Plan",
            AlertKind::Permission { .. } => "Permission",
            AlertKind::Signoff { .. } => "Sign-off",
            AlertKind::GitApproval { .. } => "Pull request",
            AlertKind::MergeConflict { .. } => "Conflict",
            AlertKind::Stopped { .. } => "Result",
            AlertKind::ParkedDefault { .. } => "Default",
            AlertKind::RefsMoved { .. } => "Violation",
            AlertKind::ConfirmRetry { .. } => "Retry",
        }
    }

    /// A security sign-off is answered at the Mac only.
    pub fn remote_answerable(&self) -> bool {
        match self {
            AlertKind::Question { .. }
            | AlertKind::AssignProject { .. }
            | AlertKind::Permission { .. }
            | AlertKind::Stopped { .. }
            | AlertKind::ParkedDefault { .. } => true,
            AlertKind::Signoff { flags, .. } => !flags.contains(&SignoffFlag::Security),
            AlertKind::Result { .. }
            | AlertKind::Stalled
            | AlertKind::Failure { .. }
            | AlertKind::PlanReview { .. }
            | AlertKind::GitApproval { .. }
            | AlertKind::MergeConflict { .. }
            | AlertKind::RefsMoved { .. }
            | AlertKind::ConfirmRetry { .. } => false,
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum AlertState {
    Open,
    Tray,
    Answered {
        answer: String,
        by: AnsweredBy,
        at: Ts,
    },
    Expired,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct Alert {
    pub id: AlertId,
    pub train: Option<TrainId>,
    pub line: LineKey,
    pub kind: AlertKind,
    pub created: Ts,
    pub state: AlertState,
    pub answerable: bool,
    pub decision: Option<DecisionId>,
}

impl Alert {
    /// Still waiting on the owner: shown as a popup or parked in the tray.
    pub fn is_open(&self) -> bool {
        matches!(self.state, AlertState::Open | AlertState::Tray)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum Who {
    Owner,
    AgentDefaultOwnerConfirmed,
    AgentDefaultUnconfirmed,
}

impl Who {
    pub fn as_log_str(&self) -> &'static str {
        match self {
            Who::Owner => "owner",
            Who::AgentDefaultOwnerConfirmed => "agent default, owner-confirmed",
            Who::AgentDefaultUnconfirmed => "agent default, not yet confirmed",
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct Decision {
    pub id: DecisionId,
    pub project: String,
    pub date: chrono::NaiveDate,
    pub title: String,
    pub why: String,
    pub who: Who,
    pub origin: Origin,
    pub source_alert: Option<AlertId>,
    pub written_to_md: bool,
    /// The line's display name when `project` is an auto-created line (§7.7),
    /// so the log writer has a section key without a `[[project]]` entry.
    #[serde(default)]
    pub project_name: Option<String>,
    /// The plan step whose train the decision was made for (M3b review's Decisions tab).
    #[serde(default)]
    pub plan_step: Option<(PlanId, String)>,
    /// The session of the train whose alert the decision was made on, so observed trains
    /// (and their reviews) have decisions too.
    #[serde(default)]
    pub session: Option<SessionKey>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug, Default)]
pub struct KeepAwakeStatus {
    pub enabled: bool,
    pub held: bool,
    pub count: u32,
    pub paused_until: Option<Ts>,
    pub mechanism: Option<String>,
    pub on_battery: Option<bool>,
}
