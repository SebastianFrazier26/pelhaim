use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::event::{Event, Question, Tool};
use crate::ids::{AlertId, PlanId, SessionKey, StationId, TrainId};
use crate::plan::{Plan, PlanStep};
use crate::review::Captured;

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
        /// The owner's redirect rather than a plain message; only the saved conversation
        /// records the difference.
        redirect: bool,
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
    /// M3b: read the step's branch since `base` in its worktree, read-only. Every job of a
    /// step carries a higher `capture_seq`, so a late reply never replaces a newer one.
    CaptureReview {
        station: StationId,
        plan: PlanId,
        step: String,
        project: String,
        worktree: PathBuf,
        base: String,
        attempt: u32,
        capture_seq: u64,
    },
    /// `[R] Retry` on the conversation writer's Failure: run by the engine task, which owns
    /// the writer's command channel, never by the orchestrator.
    RetryConversations,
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
    RefsCheckFailed {
        station: StationId,
        reason: String,
    },
    PrsFilled {
        alert_key: String,
        prs: Vec<PrSpec>,
    },
    PrsFillFailed {
        alert_key: String,
        reason: String,
    },
    PrsOpened {
        alert: AlertId,
        urls: Vec<String>,
    },
    PushFailed {
        alert: AlertId,
        reason: String,
    },
    /// A train's own push or `gh` attempt hit the 2026-12-21 block (its tool output carried
    /// `PUSH_BLOCKED_MARK`).
    PushBlocked {
        train: TrainId,
    },
    TakenOver {
        train: TrainId,
    },
    Stopped {
        train: TrainId,
        session_alive: bool,
    },
    /// A Stop for a train pelhaim runs no process for (never launched, restored, ended).
    /// Owner ruling 2026-12-22: nothing to stop is not a failure, so no alert.
    NothingToStop {
        train: TrainId,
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
    ReviewCaptured {
        station: StationId,
        attempt: u32,
        capture_seq: u64,
        captured: Box<Captured>,
    },
    /// No alert (as for F39's diffstat): the station simply has no review.
    ReviewCaptureFailed {
        station: StationId,
        attempt: u32,
        capture_seq: u64,
        error: String,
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
    /// The conversation writer stopped saving; it keeps draining and discarding.
    ConversationsFailed {
        reason: String,
    },
    ConversationsResumed,
}

/// A job whose failure `Command::RetryJob` can run again, named by its Failure alert's id
/// (owner, 2026-12-21).
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum RetryableJob {
    FillPrs { alert_key: String },
    VerifyRefs { station: StationId },
    Conversations,
}

impl RetryableJob {
    const FILL: &'static str = "fill-failed:";
    const VERIFY: &'static str = "verify-failed:";

    pub fn alert_id(&self) -> AlertId {
        AlertId(match self {
            RetryableJob::FillPrs { alert_key } => format!("{}{alert_key}", Self::FILL),
            RetryableJob::VerifyRefs { station } => format!("{}{}", Self::VERIFY, station.0),
            RetryableJob::Conversations => CONVERSATIONS_ALERT.to_string(),
        })
    }

    pub fn from_alert(id: &AlertId) -> Option<RetryableJob> {
        if id.0 == CONVERSATIONS_ALERT {
            return Some(RetryableJob::Conversations);
        }
        if let Some(key) = id.0.strip_prefix(Self::FILL) {
            return Some(RetryableJob::FillPrs {
                alert_key: key.to_string(),
            });
        }
        let n = id.0.strip_prefix(Self::VERIFY)?.parse().ok()?;
        Some(RetryableJob::VerifyRefs {
            station: StationId(n),
        })
    }
}

/// The id of the conversation writer's one Failure alert.
pub const CONVERSATIONS_ALERT: &str = "conversations-failed";

/// In every refusal the train push block produces (`pelhaim::train_env`).
pub const PUSH_BLOCKED_MARK: &str = "pelhaim-push-blocked";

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
    /// Owner ruling 2026-12-21: the only way a train gets its branch pushed or a pull request
    /// opened outside the end-of-plan flow. It raises the same Approve / Decline popup.
    RequestPush {
        reason: String,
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
    /// The branch's commit when the details were filled: what the owner reviews, and the
    /// only thing an approved push sends (review finding D, 2026-12-21).
    #[serde(default)]
    pub head: String,
    /// Where `origin` pushes, as git resolves it at fill time (credentials masked): the
    /// owner sees it, and a push is refused if it changed since (re-review 2026-12-21).
    #[serde(default)]
    pub push_url: String,
    /// The branch's pull request, when one is already open: approving only pushes.
    #[serde(default)]
    pub open_pr: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retryable_job_round_trips_through_its_alert_id() {
        for job in [
            RetryableJob::FillPrs {
                alert_key: "git:3:a".into(),
            },
            RetryableJob::VerifyRefs {
                station: StationId(7),
            },
            RetryableJob::Conversations,
        ] {
            assert_eq!(RetryableJob::from_alert(&job.alert_id()), Some(job));
        }
        for other in [
            "station-failed:7",
            "verify-failed:x",
            "job-failed:send:1",
            "",
        ] {
            assert_eq!(RetryableJob::from_alert(&AlertId(other.into())), None);
        }
    }
}
