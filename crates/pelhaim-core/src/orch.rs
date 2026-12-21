use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::event::{Event, Question, Tool};
use crate::ids::{AlertId, PlanId, SessionKey, StationId, TrainId};
use crate::plan::{Plan, PlanStep};

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct PlanRequest {
    pub id: u32,
    pub project: String,
    pub goal: String,
    /// The draft being revised and the owner's feedback on it; the whole draft, so the
    /// planner job needs no orchestrator state.
    pub revise: Option<(Plan, String)>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct WorktreeReq {
    pub station: StationId,
    pub project: String,
    pub branch: String,
    /// `<step-id>-<train#>`, under `<worktree_root>/<project>/`.
    pub path_leaf: String,
    pub base: String,
    pub merge: Vec<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct LaunchSpec {
    pub train: TrainId,
    pub station: StationId,
    pub tool: Tool,
    pub project: String,
    pub step: PlanStep,
    pub goal: String,
    pub base_branch: String,
    pub worktree: PathBuf,
    pub train_number: u16,
    pub resume: Option<SessionKey>,
    pub park_allowed: bool,
    pub feedback: Option<String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum Job {
    Plan(PlanRequest),
    EditPlan(Plan),
    PrepareWorktree(WorktreeReq),
    RetryMerge {
        req: WorktreeReq,
        path: PathBuf,
    },
    Launch(LaunchSpec),
    Send {
        train: TrainId,
        text: String,
    },
    ReplyPermission {
        train: TrainId,
        request_id: String,
        allow: bool,
    },
    RunChecks {
        station: StationId,
        worktree: PathBuf,
        project: String,
        /// F39: the diffstat's base, so the job needs no orchestrator state.
        base: String,
        checks: Vec<Vec<String>>,
        attempt: u32,
    },
    VerifyRefs {
        station: StationId,
        project: String,
        before: RefSnapshot,
    },
    FillPrs {
        alert_key: String,
        project: String,
        prs: Vec<PrSpec>,
    },
    PushAndOpenPrs {
        alert: AlertId,
        project: String,
        prs: Vec<PrSpec>,
    },
    TakeOver {
        train: TrainId,
        force: bool,
    },
    Stop {
        train: TrainId,
    },
    /// `[git].remove_worktrees`: `git worktree remove` (never forced); the branch stays.
    RemoveWorktree {
        plan: PlanId,
        step: String,
        project: String,
        path: PathBuf,
    },
    /// The train's station is Done: its process is shut down (stdin closed, then signals).
    EndProcess {
        train: TrainId,
    },
    OpenTerminal {
        cwd: PathBuf,
    },
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum OrchEvent {
    /// F23: the planner's own session, claimed so observe adds no train for it.
    PlannerStarted {
        req: u32,
        key: SessionKey,
    },
    PlanDrafted {
        req: u32,
        steps: Vec<PlanStep>,
    },
    PlannerFailed {
        req: u32,
        reason: String,
    },
    PlanEdited {
        plan: PlanId,
        revision: u32,
        steps: Vec<PlanStep>,
    },
    /// Errors with the plan file's line number where one is known.
    PlanEditInvalid {
        plan: PlanId,
        errors: Vec<(Option<usize>, String)>,
    },
    WorktreeReady {
        station: StationId,
        path: PathBuf,
        refs: RefSnapshot,
    },
    WorktreeFailed {
        station: StationId,
        reason: String,
    },
    MergeConflict {
        station: StationId,
        path: PathBuf,
        other: String,
        files: Vec<String>,
    },
    Launched {
        train: TrainId,
        key: Option<SessionKey>,
    },
    ThreadKnown {
        train: TrainId,
        key: SessionKey,
    },
    Train {
        train: TrainId,
        event: Event,
    },
    Signal {
        train: TrainId,
        signal: Signal,
    },
    PermissionRequested {
        train: TrainId,
        request_id: String,
        tool: String,
        input_summary: String,
    },
    TurnEnded {
        train: TrainId,
        final_text: Option<String>,
    },
    Exited {
        train: TrainId,
        code: Option<i32>,
    },
    ChecksFinished {
        station: StationId,
        attempt: u32,
        results: Vec<CheckResult>,
        diffstat: String,
    },
    RefsChecked {
        station: StationId,
        moved: Vec<String>,
    },
    PrsFilled {
        alert_key: String,
        prs: Vec<PrSpec>,
    },
    PrsOpened {
        alert: AlertId,
        urls: Vec<String>,
    },
    PushFailed {
        alert: AlertId,
        reason: String,
    },
    TakenOver {
        train: TrainId,
    },
    Stopped {
        train: TrainId,
        session_alive: bool,
    },
    WorktreeRemoved {
        plan: PlanId,
        step: String,
    },
    WorktreeRemoveFailed {
        plan: PlanId,
        step: String,
        reason: String,
    },
    /// After `EndProcess`: pelhaim runs no process for the train any more.
    ProcessEnded {
        train: TrainId,
    },
    /// A job the orchestrator could not carry out. `train` is set only when the failure
    /// leaves that train unable to run its turn, so its Active station fails.
    JobFailed {
        what: String,
        #[serde(default)]
        train: Option<TrainId>,
        reason: String,
    },
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub enum Signal {
    StepComplete {
        station: String,
        summary: String,
        notes: Option<String>,
    },
    Ask {
        questions: Vec<Question>,
    },
    Park {
        question: String,
        default: String,
        why: String,
    },
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct CheckResult {
    pub argv: Vec<String>,
    pub passed: bool,
    pub exit: Option<i32>,
    pub timed_out: bool,
    pub output_tail: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug, Default)]
pub struct RefSnapshot {
    pub refs: BTreeMap<String, String>,
    pub root_status: String,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct PrSpec {
    pub branch: String,
    pub base: String,
    pub title: String,
    pub body: String,
    pub commits: Vec<String>,
    pub diffstat: String,
}
