use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::done::Approval;
use super::eta::correction_factor;
use super::owner::{DECISION_TITLE_CHARS, DecisionRow};
use super::sessions::{SessionMeta, parent_of};
use super::{
    AlertEvent, Choice, Command, Effect, Engine, OwnerEvent, ProjectLaunch, RestoredPlan,
    RestoredStation, SavedPlan,
};
use crate::event::{Tool, Ts};
use crate::ids::{AlertId, PlanId, SessionKey, StationId, TrackId, TrainId};
use crate::milestone::{MILESTONE_NAME_MAX, estimate_secs_from_hours};
use crate::model::{
    Alert, AlertKind, AlertState, Counters, LineKey, Origin, Position, RuntimeRef, Station,
    StationStatus, TagResolution, Track, Train, TrainState, Who, Worktree,
};
use crate::number::{format_train_number, train_number};
use crate::orch::{CheckResult, Job, LaunchSpec, OrchEvent, PlanRequest, RefSnapshot, WorktreeReq};
use crate::plan::{
    Check, FlagReason, Plan, PlanStatus, PlanStep, SignoffFlag, apply_derived_flags, derive_flags,
    effective_deps, layout, projected_finish, validate,
};
use crate::snapshot::PlanView;
use crate::text::{sanitize_line, title_from_prompt, truncate_chars};

const FEEDBACK_ANSWER_CHARS: usize = 120;

pub(super) struct PlannerReq {
    project: String,
    goal: String,
    revise: Option<PlanId>,
}

pub(super) struct PlanState {
    pub(super) plan: Plan,
    approved_at: Option<Ts>,
    derived: BTreeMap<String, Vec<(SignoffFlag, FlagReason)>>,
    errors: Vec<String>,
    /// The plan's stations, on the project line, with no train (owner A).
    track: TrackId,
    pub(super) steps: BTreeMap<String, StepState>,
    factor: f64,
    etas: BTreeMap<String, Ts>,
    /// F16: one entry per PR stack asked for, by its alert key.
    pub(super) approvals: BTreeMap<String, Approval>,
}

pub(super) struct StepState {
    pub(super) status: StationStatus,
    /// `None` for a skipped step, and once the station has folded off the track.
    pub(super) station: Option<StationId>,
    pub(super) train: Option<TrainId>,
    /// Every number an attempt used, so a retry never reuses a branch name (Review Focus 2).
    numbers: BTreeSet<u16>,
    pub(super) req: Option<WorktreeReq>,
    pub(super) worktree: Option<PathBuf>,
    /// VerifyRefs compares against it.
    pub(super) refs: Option<RefSnapshot>,
    pub(super) conflict: Option<PathBuf>,
    pub(super) session: Option<SessionKey>,
    /// F31: actual time is the sum of these; Checking and sign-off time are not in it.
    pub(super) active: Vec<(Ts, Option<Ts>)>,
    pub(super) finished: Option<Ts>,
    /// The declaration Checking began from, read for sign-off, the PR body and timing.
    pub(super) completion: Option<Completion>,
    /// Check runs started; a result for any other attempt is stale.
    pub(super) attempts: u32,
    /// Failed check runs since the last launch, against `max_check_attempts`.
    pub(super) check_failures: u32,
    /// The command checks the current attempt runs.
    pub(super) asked: Vec<Vec<String>>,
    /// The passing results the station was accepted on.
    pub(super) checks: Vec<CheckResult>,
    /// Restored mid-flight: its Active time before the restart is unknown, so it records no timing.
    pub(super) untimed: bool,
    /// Taken over in a terminal and not retried since.
    pub(super) taken_over: bool,
    /// `[git].remove_worktrees` asked for this worktree's removal; never asked twice a run.
    removal: bool,
    pub(super) capture: super::review::CaptureState,
}

#[derive(Clone, PartialEq, Debug)]
pub(super) struct Completion {
    pub(super) summary: String,
    pub(super) notes: Option<String>,
    /// F31: an owner-marked completion records no timing.
    pub(super) by_owner: bool,
}

impl StepState {
    fn new(status: StationStatus, station: Option<StationId>) -> Self {
        StepState {
            status,
            station,
            train: None,
            numbers: BTreeSet::new(),
            req: None,
            worktree: None,
            refs: None,
            conflict: None,
            session: None,
            active: Vec::new(),
            finished: None,
            completion: None,
            attempts: 0,
            check_failures: 0,
            asked: Vec::new(),
            checks: Vec::new(),
            untimed: false,
            taken_over: false,
            removal: false,
            capture: Default::default(),
        }
    }

    pub(super) fn close_active(&mut self, at: Ts) {
        if let Some((_, end @ None)) = self.active.last_mut() {
            *end = Some(at);
        }
    }
}

pub(super) enum ReviewAnswer {
    Approve,
    Discard,
    Revise(String),
}

fn holds_slot(s: StationStatus) -> bool {
    matches!(
        s,
        StationStatus::Ready | StationStatus::Active | StationStatus::Checking
    )
}

fn plus_secs(t: Ts, secs: i64) -> Option<Ts> {
    chrono::TimeDelta::try_seconds(secs).and_then(|d| t.checked_add_signed(d))
}

impl Engine {
    pub(super) fn on_plan_command(&mut self, c: Command) -> bool {
        match c {
            Command::PlanGoal { project, goal, at } => match self.launch_for(&project) {
                Ok(_) => {
                    self.plan_request(project, goal, None);
                    true
                }
                Err(reason) => {
                    self.refuse(&project, reason, at);
                    true
                }
            },
            Command::RevisePlan { plan, feedback, .. } => self.revise(plan, feedback),
            Command::EditPlan { plan, .. } => {
                if let Some(ps) = self.plans.get(&plan)
                    && ps.plan.status == PlanStatus::Draft
                {
                    let job = Job::EditPlan(ps.plan.clone());
                    self.effects.push(Effect::Job(job));
                }
                false
            }
            Command::LaunchOne {
                project,
                tool,
                prompt,
                estimate_secs,
                at,
            } => {
                self.launch_one(project, tool, prompt, estimate_secs, at);
                true
            }
            Command::SendToTrain { train, text, at } => {
                if !self.drives(train) {
                    return false;
                }
                if self.station_failed(train) {
                    self.refuse_send(train, at);
                    return true;
                }
                self.enqueue(train, text, false, at);
                true
            }
            Command::Redirect { train, text, at } => {
                if !self.drives(train) {
                    return false;
                }
                if self.station_failed(train) {
                    self.refuse_send(train, at);
                    return true;
                }
                self.enqueue(train, text, true, at);
                true
            }
            Command::CancelQueued { train, id } => self.cancel_queued(train, id),
            Command::TakeOver { train, force, .. } => {
                if self.drives(train) {
                    self.effects
                        .push(Effect::Job(Job::TakeOver { train, force }));
                }
                false
            }
            Command::StopTrain { train, .. } => {
                if self.drives(train) {
                    self.stop_train(train);
                }
                false
            }
            Command::RetryStation { station, at } => self.retry_station(station, at),
            Command::RetryJob { alert } => self.retry_job(&alert),
            Command::OpenWorktree { train } => {
                let removed = self
                    .step_of_train(train)
                    .is_some_and(|(plan, step)| self.plans[&plan].steps[&step].worktree.is_none());
                if let Some(w) = self
                    .trains
                    .get(&train)
                    .and_then(|t| t.worktree.as_ref())
                    .filter(|_| !removed)
                {
                    let cwd = w.path.clone();
                    self.effects.push(Effect::Job(Job::OpenTerminal { cwd }));
                }
                false
            }
            Command::Assign { .. }
            | Command::Dismiss { .. }
            | Command::Reopen { .. }
            | Command::LogDecision { .. }
            | Command::ExportPending
            | Command::PauseKeepAwake { .. } => false,
        }
    }

    /// A launched train pelhaim still drives: not observed, not taken over.
    pub(super) fn drives(&self, train: TrainId) -> bool {
        self.trains.get(&train).is_some_and(|t| {
            matches!(
                t.runtime,
                RuntimeRef::LaunchedClaude { .. } | RuntimeRef::LaunchedCodex { .. }
            ) && t.state != TrainState::Detached
        })
    }

    /// Owner 2026-12-21: a failed train takes nothing until its station is retried.
    pub(super) fn station_failed(&self, train: TrainId) -> bool {
        self.step_of_train(train).is_some_and(|(plan, step)| {
            self.step_status(plan, &step) == Some(StationStatus::Failed)
        })
    }

    pub(super) fn refuse_send(&mut self, train: TrainId, at: Ts) {
        let t = &self.trains[&train];
        let line = self.tracks[&t.track].line.clone();
        let reason = format!(
            "Not sent: train {}'s station has failed. Retry the station first.",
            format_train_number(t.number)
        );
        self.raise_failure(send_refused_id(train), Some(train), line, reason, at);
    }

    /// Owner D: only a configured project with a `path` can plan or launch.
    pub(super) fn launch_for(&self, slug: &str) -> Result<&ProjectLaunch, String> {
        let Some(launch) = &self.cfg.launch else {
            return Err("launch mode is off: add launch to mode in the config".into());
        };
        match launch.projects.get(slug) {
            Some(p) => Ok(p),
            None if !self.configured(slug) => Err(format!(
                "project {slug} has no [[project]] entry: auto-created lines can't launch; \
                 add one with path"
            )),
            None => Err(format!(
                "project {slug} has no path: launch needs the repository; add its path"
            )),
        }
    }

    fn refuse(&mut self, project: &str, reason: String, at: Ts) {
        self.raise_failure(
            AlertId(format!("launch-refused:{project}")),
            None,
            LineKey::Dispatch,
            reason,
            at,
        );
    }

    pub(super) fn planning(&self) -> Vec<crate::snapshot::Planning> {
        self.planners
            .iter()
            .map(|(id, r)| crate::snapshot::Planning {
                id: *id,
                project: r.project.clone(),
                goal: r.goal.clone(),
                revising: r.revise.is_some(),
            })
            .collect()
    }

    fn plan_request(&mut self, project: String, goal: String, revise: Option<(Plan, String)>) {
        self.next_req += 1;
        let id = self.next_req;
        self.planners.insert(
            id,
            PlannerReq {
                project: project.clone(),
                goal: goal.clone(),
                revise: revise.as_ref().map(|(p, _)| p.id),
            },
        );
        self.effects.push(Effect::Job(Job::Plan(PlanRequest {
            id,
            project,
            goal,
            revise,
        })));
    }

    fn revise(&mut self, plan: PlanId, feedback: String) -> bool {
        let Some(ps) = self.plans.get(&plan) else {
            return false;
        };
        if ps.plan.status != PlanStatus::Draft || feedback.trim().is_empty() {
            return false;
        }
        let (project, goal, draft) = (
            ps.plan.project.clone(),
            ps.plan.goal.clone(),
            ps.plan.clone(),
        );
        self.plan_request(project, goal, Some((draft, feedback)));
        true
    }

    pub(super) fn is_claimed(&self, key: &SessionKey) -> bool {
        self.claimed.contains(key)
            || parent_of(key).is_some_and(|p| self.claimed.contains(&SessionKey(p.to_string())))
    }

    /// F23. The claim outlives the request: a late observe read of the planner's
    /// file must not bring its session back as a DISPATCH train.
    fn claim(&mut self, key: SessionKey) -> bool {
        self.claimed.insert(key);
        let doomed: Vec<(TrainId, SessionKey)> = self
            .by_key
            .iter()
            .filter(|(k, _)| self.is_claimed(k))
            .map(|(k, &id)| (id, k.clone()))
            .collect();
        let changed = !doomed.is_empty();
        for (id, k) in doomed {
            self.remove(id, &k);
        }
        changed
    }

    pub(super) fn on_orch(&mut self, o: OrchEvent) -> bool {
        let now = self.now;
        match o {
            OrchEvent::PlannerStarted { req, key } => {
                self.planners.contains_key(&req) && self.claim(key)
            }
            OrchEvent::PlanDrafted { req, steps } => {
                let Some(r) = self.planners.remove(&req) else {
                    return false;
                };
                match r.revise {
                    Some(plan) if self.is_draft(plan) => self.new_revision(plan, steps),
                    // The draft was approved or discarded while its revision was out.
                    Some(_) => {}
                    None => {
                        let id = self.new_plan(r.project, r.goal, steps);
                        self.raise_review(id);
                    }
                }
                true
            }
            OrchEvent::PlannerFailed { req, reason } => {
                if self.planners.remove(&req).is_none() {
                    return false;
                }
                self.raise_failure(
                    AlertId(format!("planner-failed:{req}")),
                    None,
                    LineKey::Dispatch,
                    format!("The planner failed: {reason}"),
                    now,
                );
                true
            }
            OrchEvent::PlanEdited {
                plan,
                revision,
                steps,
            } => {
                let current = self.plans.get(&plan).map(|p| p.plan.revision);
                if !self.is_draft(plan) || current != Some(revision) {
                    return false;
                }
                self.new_revision(plan, steps);
                true
            }
            OrchEvent::PlanEditInvalid { plan, errors } => {
                let lines: Vec<String> = errors
                    .into_iter()
                    .map(|(line, msg)| match line {
                        Some(n) => format!("line {n}: {msg}"),
                        None => msg,
                    })
                    .collect();
                self.raise_failure(
                    edit_failure_id(plan),
                    None,
                    LineKey::Dispatch,
                    format!("Plan edit not applied:\n{}", lines.join("\n")),
                    now,
                );
                true
            }
            OrchEvent::WorktreeReady {
                station,
                path,
                refs,
            } => self.worktree_ready(station, path, refs),
            OrchEvent::WorktreeFailed { station, reason } => {
                let Some((plan, step)) = self.step_of_station(station, StationStatus::Ready) else {
                    return false;
                };
                self.fail_step(plan, &step, reason, now);
                true
            }
            OrchEvent::MergeConflict {
                station,
                path,
                other,
                files,
            } => self.merge_conflict(station, path, other, files),
            OrchEvent::Launched { train, key } => match key {
                Some(key) => self.claim_launched(train, key),
                None => false,
            },
            OrchEvent::ThreadKnown { train, key } => self.claim_launched(train, key),
            OrchEvent::Train { train, event } => self.train_event(train, event),
            OrchEvent::Signal { train, signal } => self.on_signal(train, signal),
            OrchEvent::PermissionRequested {
                train,
                request_id,
                tool,
                input_summary,
            } => self.permission_requested(train, request_id, tool, input_summary),
            OrchEvent::TurnEnded { train, final_text } => self.turn_ended(train, final_text),
            OrchEvent::Exited { train, code } => self.exited(train, code),
            OrchEvent::TakenOver { train } => self.taken_over(train),
            OrchEvent::Stopped {
                train,
                session_alive,
            } => self.owner_stopped(train, session_alive),
            OrchEvent::NothingToStop { train } => self.nothing_to_stop(train),
            OrchEvent::ProcessEnded { train } => self.process_ended(train),
            OrchEvent::WorktreeRemoved { plan, step } => self.worktree_removed(plan, &step),
            OrchEvent::ReviewCaptured {
                station,
                attempt,
                capture_seq,
                captured,
            } => self.review_captured(station, attempt, capture_seq, *captured),
            OrchEvent::ReviewCaptureFailed {
                station,
                capture_seq,
                ..
            } => self.review_capture_failed(station, capture_seq),
            OrchEvent::WorktreeRemoveFailed { plan, step, reason } => {
                self.worktree_remove_failed(plan, &step, &reason)
            }
            OrchEvent::ChecksFinished {
                station,
                attempt,
                results,
                diffstat,
            } => self.checks_finished(station, attempt, results, diffstat),
            OrchEvent::RefsChecked { station, moved } => self.refs_checked(station, moved),
            OrchEvent::RefsCheckFailed { station, reason } => {
                self.refs_check_failed(station, &reason)
            }
            OrchEvent::PrsFilled { alert_key, prs } => self.prs_filled(&alert_key, prs),
            OrchEvent::PrsFillFailed { alert_key, reason } => {
                self.prs_fill_failed(&alert_key, &reason)
            }
            OrchEvent::PrsOpened { alert, urls } => self.prs_opened(&alert, urls),
            OrchEvent::PushFailed { alert, reason } => self.push_failed(&alert, &reason),
            OrchEvent::PushBlocked { train } => self.push_blocked(train),
            OrchEvent::JobFailed {
                what,
                train,
                reason,
            } => self.job_failed(&what, train, &reason),
            OrchEvent::ConversationsFailed { reason } => self.conversations_failed(reason),
            OrchEvent::ConversationsResumed => {
                let id = conversations_failure_id();
                let open = self.alerts.iter().any(|a| a.id == id && a.is_open());
                self.expire_where(|a| a.id == id);
                open
            }
        }
    }

    /// One Failure while it stays open: the writer reports once per stop, but a repeat must
    /// not flood the tray either.
    fn conversations_failed(&mut self, reason: String) -> bool {
        let id = conversations_failure_id();
        if self.alerts.iter().any(|a| a.id == id && a.is_open()) {
            return false;
        }
        self.raise_failure(id, None, LineKey::Unsorted, reason, self.now);
        true
    }

    fn is_draft(&self, plan: PlanId) -> bool {
        self.plans
            .get(&plan)
            .is_some_and(|p| p.plan.status == PlanStatus::Draft)
    }

    /// A Draft plan with its derived flags, validation errors and planned stations.
    fn new_plan(&mut self, project: String, goal: String, steps: Vec<PlanStep>) -> PlanId {
        self.last_plan += 1;
        let id = PlanId(self.last_plan);
        let mut plan = Plan {
            id,
            project,
            goal,
            steps,
            status: PlanStatus::Draft,
            revision: 1,
        };
        let derived = apply_derived_flags(&mut plan);
        self.insert_plan(plan, derived, None);
        id
    }

    /// The plan's track and Pending stations, as for a fresh draft.
    fn insert_plan(
        &mut self,
        plan: Plan,
        derived: BTreeMap<String, Vec<(SignoffFlag, FlagReason)>>,
        approved_at: Option<Ts>,
    ) {
        let (id, project) = (plan.id, plan.project.clone());
        let errors = plan_errors(&plan);
        let track = self.ids.track();
        self.tracks.insert(
            track,
            Track {
                id: track,
                line: LineKey::Project(project),
                session: SessionKey(format!("pelhaim-plan:{}", id.0)),
                stations: Vec::new(),
                origin: None,
                last_activity: self.now,
                folded: 0,
            },
        );
        self.plans.insert(
            id,
            PlanState {
                plan,
                approved_at,
                derived,
                errors,
                track,
                steps: BTreeMap::new(),
                factor: 1.0,
                etas: BTreeMap::new(),
                approvals: BTreeMap::new(),
            },
        );
        self.rebuild_stations(id);
    }

    /// A Draft's steps changed: revision + 1, flags re-derived, stations rebuilt,
    /// and a fresh review replaces the open one.
    fn new_revision(&mut self, id: PlanId, steps: Vec<PlanStep>) {
        let ps = self.plans.get_mut(&id).expect("plan");
        let old = std::mem::take(&mut ps.derived);
        ps.plan.steps = steps;
        ps.plan.revision += 1;
        let mut derived = apply_derived_flags(&mut ps.plan);
        // A flag added on an earlier revision is written back by the editor as a plain
        // flag; it still came from the rules, so it keeps its derived mark.
        for s in &ps.plan.steps {
            for (flag, reason) in old.get(&s.id).into_iter().flatten() {
                let entry = derived.entry(s.id.clone()).or_default();
                if s.signoff.contains(flag) && entry.iter().all(|(f, _)| f != flag) {
                    entry.push((*flag, reason.clone()));
                }
            }
        }
        ps.derived = derived;
        ps.errors = plan_errors(&ps.plan);
        self.rebuild_stations(id);
        let failure = edit_failure_id(id);
        self.expire_where(|a| {
            a.is_open()
                && (a.id == failure
                    || matches!(a.kind, AlertKind::PlanReview { plan, .. } if plan == id))
        });
        self.raise_review(id);
    }

    /// Drafts only: no step has a train yet.
    fn rebuild_stations(&mut self, id: PlanId) {
        let now = self.now;
        let ps = self.plans.get(&id).expect("plan");
        let track = ps.track;
        let mut steps = BTreeMap::new();
        let mut new_stations = Vec::new();
        for s in &ps.plan.steps {
            if steps.contains_key(&s.id) {
                continue;
            }
            if s.skip {
                steps.insert(s.id.clone(), StepState::new(StationStatus::Skipped, None));
                continue;
            }
            let sid = self.ids.station();
            new_stations.push(Station {
                id: sid,
                track,
                title: s.title.clone(),
                status: StationStatus::Pending,
                started: now,
                estimate_secs: s.estimate_hours.map(estimate_secs_from_hours),
                eta: None,
                plan: Some((id, s.id.clone())),
                releasable: false,
                closed: None,
                review: None,
                review_seq: 0,
            });
            steps.insert(
                s.id.clone(),
                StepState::new(StationStatus::Pending, Some(sid)),
            );
        }
        let tr = self.tracks.get_mut(&track).expect("plan track");
        for old in std::mem::take(&mut tr.stations) {
            self.stations.remove(&old);
        }
        tr.folded = 0;
        tr.stations = new_stations.iter().map(|s| s.id).collect();
        for s in new_stations {
            self.stations.insert(s.id, s);
        }
        self.plans.get_mut(&id).expect("plan").steps = steps;
    }

    /// Owner A: a planner alert has no train and sits on DISPATCH.
    fn raise_review(&mut self, id: PlanId) {
        let ps = &self.plans[&id];
        let alert = Alert {
            id: AlertId(format!("plan:{}:r{}", id.0, ps.plan.revision)),
            train: None,
            line: LineKey::Dispatch,
            kind: AlertKind::PlanReview {
                plan: id,
                revision: ps.plan.revision,
                errors: ps.errors.clone(),
            },
            created: self.now,
            state: AlertState::Open,
            answerable: true,
            decision: None,
        };
        self.raise(alert);
    }

    /// `None` is `InvalidChoice`: a stale revision, a plan past Draft, approving
    /// with errors, or an empty note.
    pub(super) fn review_answer(
        &self,
        plan: PlanId,
        revision: u32,
        errors: &[String],
        choice: &Choice,
    ) -> Option<(String, ReviewAnswer)> {
        let ps = self.plans.get(&plan)?;
        if ps.plan.status != PlanStatus::Draft || ps.plan.revision != revision {
            return None;
        }
        match choice {
            Choice::Options(o) if o.as_slice() == [0] && errors.is_empty() => {
                Some(("Approve & depart".into(), ReviewAnswer::Approve))
            }
            Choice::Options(o) if o.as_slice() == [1] => {
                Some(("Discard".into(), ReviewAnswer::Discard))
            }
            Choice::Text(t) if !t.trim().is_empty() => Some((
                truncate_chars(&sanitize_line(t), FEEDBACK_ANSWER_CHARS),
                ReviewAnswer::Revise(t.clone()),
            )),
            _ => None,
        }
    }

    pub(super) fn apply_review(
        &mut self,
        id: PlanId,
        act: ReviewAnswer,
        alert: &AlertId,
        origin: Origin,
        at: Ts,
    ) {
        if matches!(act, ReviewAnswer::Approve | ReviewAnswer::Discard) {
            let failure = edit_failure_id(id);
            self.expire_where(|a| a.id == failure && a.is_open());
        }
        match act {
            ReviewAnswer::Approve => {
                let ps = self.plans.get_mut(&id).expect("plan");
                ps.plan.status = PlanStatus::Approved;
                ps.approved_at = Some(at);
                let steps = ps.plan.steps.iter().filter(|s| !s.skip).count();
                let row = DecisionRow {
                    project: ps.plan.project.clone(),
                    title: truncate_chars(
                        &format!("Plan approved: {}", title_from_prompt(&ps.plan.goal)),
                        DECISION_TITLE_CHARS,
                    ),
                    why: format!("{steps} steps, revision {}", ps.plan.revision),
                    who: Who::Owner,
                    origin,
                    source_alert: Some(alert.clone()),
                    at,
                    plan_step: None,
                    train: None,
                };
                let decision = self.record_decision(row);
                if let Some(a) = self.alerts.iter_mut().find(|a| &a.id == alert) {
                    a.decision = Some(decision);
                    let a = a.clone();
                    self.effects.push(Effect::Alert(AlertEvent::Updated(a)));
                }
            }
            ReviewAnswer::Discard => {
                let ps = self.plans.get_mut(&id).expect("plan");
                ps.plan.status = PlanStatus::Abandoned;
                let track = ps.track;
                for st in ps.steps.values_mut() {
                    st.station = None;
                }
                if let Some(tr) = self.tracks.remove(&track) {
                    for s in tr.stations {
                        self.stations.remove(&s);
                    }
                }
            }
            ReviewAnswer::Revise(feedback) => {
                self.revise(id, feedback);
            }
        }
    }

    /// F28: approved at once; flags are added, never rejected.
    fn launch_one(
        &mut self,
        project: String,
        tool: Tool,
        prompt: String,
        estimate_secs: Option<u32>,
        at: Ts,
    ) {
        let default_check = match self.launch_for(&project) {
            Ok(p) => p.default_check.clone(),
            Err(reason) => return self.refuse(&project, reason, at),
        };
        let title = truncate_chars(&title_from_prompt(&prompt), MILESTONE_NAME_MAX);
        let step = PlanStep {
            id: "task".into(),
            title: title.clone(),
            detail: prompt.clone(),
            depends_on: Vec::new(),
            tool,
            model: None,
            estimate_hours: estimate_secs.map(|s| f64::from(s) / 3600.0),
            design: false,
            security: false,
            signoff: Vec::new(),
            acceptance: default_check
                .map(|argv| vec![Check::Command { argv }])
                .unwrap_or_default(),
            keyword_override: false,
            skip: false,
        };
        let mut probe = Plan {
            id: PlanId(0),
            project: project.clone(),
            goal: prompt.clone(),
            steps: vec![step.clone()],
            status: PlanStatus::Draft,
            revision: 1,
        };
        apply_derived_flags(&mut probe);
        if let Err(errors) = validate(&probe) {
            let list: Vec<String> = errors.iter().map(ToString::to_string).collect();
            return self.refuse(
                &project,
                format!("Launch not started: {}", list.join("; ")),
                at,
            );
        }
        let id = self.new_plan(project.clone(), prompt, vec![step]);
        let ps = self.plans.get_mut(&id).expect("plan");
        ps.plan.status = PlanStatus::Approved;
        ps.approved_at = Some(at);
        self.record_decision(DecisionRow {
            project,
            title: format!("Launched one train: {title}"),
            why: "pelhaim launch".into(),
            who: Who::Owner,
            origin: Origin::Local,
            source_alert: None,
            at,
            plan_step: None,
            train: None,
        });
    }

    pub(super) fn step_of_station(
        &self,
        station: StationId,
        want: StationStatus,
    ) -> Option<(PlanId, String)> {
        self.plans.iter().find_map(|(id, ps)| {
            ps.steps
                .iter()
                .find(|(_, st)| st.station == Some(station) && st.status == want)
                .map(|(step, _)| (*id, step.clone()))
        })
    }

    pub(super) fn step_of_train(&self, train: TrainId) -> Option<(PlanId, String)> {
        self.plans.iter().find_map(|(id, ps)| {
            ps.steps
                .iter()
                .find(|(_, st)| st.train == Some(train))
                .map(|(step, _)| (*id, step.clone()))
        })
    }

    pub(super) fn step_status(&self, plan: PlanId, step: &str) -> Option<StationStatus> {
        Some(self.plans.get(&plan)?.steps.get(step)?.status)
    }

    pub(super) fn step_mut(&mut self, plan: PlanId, step: &str) -> &mut StepState {
        self.plans
            .get_mut(&plan)
            .and_then(|p| p.steps.get_mut(step))
            .expect("plan step")
    }

    pub(super) fn step_def(&self, plan: PlanId, step: &str) -> &PlanStep {
        self.plans[&plan]
            .plan
            .steps
            .iter()
            .find(|s| s.id == step)
            .expect("plan step")
    }

    /// The step's status and its station's view of it.
    pub(super) fn set_status(&mut self, plan: PlanId, step: &str, status: StationStatus) {
        let st = self.step_mut(plan, step);
        st.status = status;
        if let Some(sid) = st.station
            && let Some(s) = self.stations.get_mut(&sid)
        {
            s.status = status;
        }
    }

    pub(super) fn set_train_state(&mut self, train: Option<TrainId>, state: TrainState) {
        if let Some(t) = train.and_then(|id| self.trains.get_mut(&id)) {
            t.state = state;
        }
    }

    fn activate(&mut self, plan: PlanId, step: &str, at: Ts) {
        self.set_status(plan, step, StationStatus::Active);
        let st = self.step_mut(plan, step);
        st.active.push((at, None));
        let (sid, train) = (st.station, st.train);
        if let Some(s) = sid.and_then(|id| self.stations.get_mut(&id)) {
            s.started = at;
        }
        self.set_train_state(train, TrainState::Working);
    }

    pub(super) fn fail_step(&mut self, plan: PlanId, step: &str, reason: String, at: Ts) {
        self.set_status(plan, step, StationStatus::Failed);
        let st = self.step_mut(plan, step);
        st.close_active(at);
        let (sid, train) = (st.station, st.train);
        self.set_train_state(train, TrainState::Failed(reason.clone()));
        let title = self.step_def(plan, step).title.clone();
        let line = LineKey::Project(self.plans[&plan].plan.project.clone());
        self.raise_failure(
            failure_id(sid),
            train,
            line,
            format!("{title}: {reason}. Retry the station to try again."),
            at,
        );
    }

    fn worktree_ready(&mut self, station: StationId, path: PathBuf, refs: RefSnapshot) -> bool {
        let Some((plan, step)) = self.step_of_station(station, StationStatus::Ready) else {
            return false;
        };
        let st = self.step_mut(plan, &step);
        st.worktree = Some(path.clone());
        st.refs = Some(refs);
        let (req, train) = (st.req.clone().expect("worktree request"), st.train);
        if let Some(t) = train.and_then(|id| self.trains.get_mut(&id)) {
            t.worktree = Some(Worktree {
                path,
                branch: req.branch,
                base: req.base,
            });
        }
        self.activate(plan, &step, self.now);
        self.launch(plan, &step, None, None);
        true
    }

    pub(super) fn launch(
        &mut self,
        plan: PlanId,
        step: &str,
        resume: Option<SessionKey>,
        feedback: Option<String>,
    ) {
        let ps = &self.plans[&plan];
        let slug = ps.plan.project.clone();
        let Ok(pl) = self.launch_for(&slug) else {
            return;
        };
        let (base_branch, park_allowed) = (pl.base_branch.clone(), pl.park_when_blocked);
        let st = &ps.steps[step];
        let (Some(train), Some(worktree), Some(station)) =
            (st.train, st.worktree.clone(), st.station)
        else {
            return;
        };
        let spec = LaunchSpec {
            train,
            station,
            tool: self.step_def(plan, step).tool,
            project: slug,
            step: self.step_def(plan, step).clone(),
            goal: ps.plan.goal.clone(),
            base_branch,
            worktree,
            train_number: self.trains[&train].number,
            resume,
            park_allowed,
            feedback,
        };
        self.effects.push(Effect::Job(Job::Launch(spec)));
        self.agent_relaunched(train);
    }

    fn merge_conflict(
        &mut self,
        station: StationId,
        path: PathBuf,
        other: String,
        files: Vec<String>,
    ) -> bool {
        let Some((plan, step)) = self.step_of_station(station, StationStatus::Ready) else {
            return false;
        };
        self.set_status(plan, &step, StationStatus::Failed);
        let st = self.step_mut(plan, &step);
        st.conflict = Some(path.clone());
        st.worktree = Some(path);
        let (train, branch) = (st.train, st.req.as_ref().map(|r| r.branch.clone()));
        self.set_train_state(
            train,
            TrainState::Failed(format!("merge conflict with {other}")),
        );
        let line = LineKey::Project(self.plans[&plan].plan.project.clone());
        self.raise(Alert {
            id: AlertId(format!("conflict:{}", station.0)),
            train,
            line,
            kind: AlertKind::MergeConflict {
                station,
                branch: branch.unwrap_or_default(),
                other,
                files,
            },
            created: self.now,
            state: AlertState::Open,
            answerable: true,
            decision: None,
        });
        true
    }

    pub(super) fn record_session(&mut self, train: TrainId, key: SessionKey) {
        if let Some((plan, step)) = self.step_of_train(train) {
            self.step_mut(plan, &step).session = Some(key);
        }
    }

    /// F32: the single retry table. A Failed station is retried at once; one taken over in a
    /// terminal (Failed, or Active and still the owner's) only once the owner confirms.
    pub(super) fn retry_station(&mut self, station: StationId, at: Ts) -> bool {
        let Some((plan, step)) = self.retryable(station) else {
            return false;
        };
        if self.plans[&plan].steps[&step].taken_over {
            self.ask_retry(plan, &step, station, at);
            return true;
        }
        self.retry_step(plan, &step, station, at)
    }

    pub(super) fn retryable(&self, station: StationId) -> Option<(PlanId, String)> {
        self.step_of_station(station, StationStatus::Failed)
            .or_else(|| {
                self.step_of_station(station, StationStatus::Active)
                    .filter(|(p, s)| self.plans[p].steps[s].taken_over)
            })
    }

    fn ask_retry(&mut self, plan: PlanId, step: &str, station: StationId, at: Ts) {
        let train = self.plans[&plan].steps[step].train;
        let number = train
            .and_then(|t| self.trains.get(&t))
            .map_or_else(String::new, |t| format_train_number(t.number));
        let id = AlertId(format!("confirm-retry:{}", station.0));
        self.expire_where(|a| a.id == id);
        let summary = format!(
            "Train {number} was taken over in a terminal. Retry resumes its session here: \
             close that terminal session first, or two processes will drive it."
        );
        self.raise(Alert {
            id,
            train,
            line: LineKey::Project(self.plans[&plan].plan.project.clone()),
            kind: AlertKind::ConfirmRetry { station, summary },
            created: at,
            state: AlertState::Open,
            answerable: true,
            decision: None,
        });
    }

    /// The owner confirmed: pelhaim drives the train again, resuming its session.
    pub(super) fn confirm_retry(&mut self, station: StationId, at: Ts) -> bool {
        let Some((plan, step)) = self.retryable(station) else {
            return false;
        };
        self.reclaim(plan, &step);
        self.retry_step(plan, &step, station, at)
    }

    fn reclaim(&mut self, plan: PlanId, step: &str) {
        let st = self.step_mut(plan, step);
        st.taken_over = false;
        let (train, session) = (st.train, st.session.clone());
        let Some(train) = train else { return };
        self.expire_where(|a| {
            a.train == Some(train) && a.is_open() && matches!(a.kind, AlertKind::Stopped { .. })
        });
        self.agent_reclaimed(train);
        let Some(key) = session else { return };
        let id = key.session_id().to_string();
        let t = self.train_mut(train);
        t.runtime = match t.runtime {
            RuntimeRef::ObservedCodex { .. } | RuntimeRef::LaunchedCodex { .. } => {
                RuntimeRef::LaunchedCodex {
                    thread_id: Some(id),
                }
            }
            _ => RuntimeRef::LaunchedClaude { session_id: id },
        };
        if t.state == TrainState::Detached {
            t.state = TrainState::Idle;
        }
        self.launched.retain(|_, t| *t != train);
        self.launched.insert(key, train);
    }

    fn retry_step(&mut self, plan: PlanId, step: &str, station: StationId, at: Ts) -> bool {
        let step = step.to_string();
        let train = self.plans[&plan].steps[&step].train;
        self.expire_where(|a| {
            a.id == failure_id(Some(station)) || train.is_some_and(|t| a.id == send_refused_id(t))
        });
        let st = self.step_mut(plan, &step);
        // A taken-over station retried while Active still has its interval open.
        st.close_active(at);
        st.check_failures = 0;
        st.completion = None;
        let (conflict, worktree, session, train) = (
            st.conflict.take(),
            st.worktree.clone(),
            st.session.clone(),
            st.train,
        );
        if let Some(path) = conflict {
            let req = st.req.clone().expect("worktree request");
            // An answered `[Retry merge]` stays answered, so a second answer is refused.
            self.expire_where(|a| {
                a.id == AlertId(format!("conflict:{}", station.0)) && a.is_open()
            });
            self.set_status(plan, &step, StationStatus::Ready);
            self.set_train_state(train, TrainState::Idle);
            self.effects
                .push(Effect::Job(Job::RetryMerge { req, path }));
        } else if worktree.is_some() && train.is_some() {
            self.activate(plan, &step, at);
            self.launch(plan, &step, session, None);
        } else {
            st.untimed = false;
            st.req = None;
            st.worktree = None;
            st.session = None;
            st.train = None;
            if let Some(id) = train
                && let Some(key) = self.trains.get(&id).map(|t| t.session.clone())
            {
                self.remove(id, &key);
            }
            self.set_status(plan, &step, StationStatus::Pending);
        }
        true
    }

    pub(super) fn plan_tracks_on(&self, line: &LineKey) -> Vec<TrackId> {
        self.plans
            .values()
            .filter(|p| p.plan.status != PlanStatus::Abandoned)
            .map(|p| p.track)
            .filter(|t| self.tracks.get(t).is_some_and(|tr| &tr.line == line))
            .collect()
    }

    pub(super) fn plan_views(&self) -> BTreeMap<PlanId, PlanView> {
        self.plans
            .iter()
            .map(|(id, ps)| {
                (
                    *id,
                    PlanView {
                        plan: ps.plan.clone(),
                        factor: ps.factor,
                        etas: ps.etas.clone(),
                        derived: ps.derived.clone(),
                        approved_at: ps.approved_at,
                    },
                )
            })
            .collect()
    }

    /// Runs after every input: dispatch what is ready, finish plans, refresh clocks.
    pub(super) fn plans_step(&mut self) -> bool {
        if self.plans.is_empty() {
            return false;
        }
        let mut changed = self.schedule();
        changed |= self.git_step();
        changed |= self.worktree_step();
        let ids: Vec<PlanId> = self.plans.keys().copied().collect();
        for id in ids {
            changed |= self.refresh_plan(id);
        }
        self.persist_plans();
        changed
    }

    /// F15: a slot is held from Ready until the station leaves Active/Checking.
    fn schedule(&mut self) -> bool {
        let Some(max) = self.cfg.launch.as_ref().map(|l| l.max_concurrent as usize) else {
            return false;
        };
        let mut changed = false;
        loop {
            let busy = self
                .plans
                .values()
                .flat_map(|p| p.steps.values())
                .filter(|s| holds_slot(s.status))
                .count();
            if busy >= max {
                break;
            }
            let Some((plan, step)) = self.next_ready() else {
                break;
            };
            self.dispatch(plan, &step);
            changed = true;
        }
        for ps in self.plans.values_mut() {
            let all_done = ps
                .steps
                .values()
                .all(|s| matches!(s.status, StationStatus::Done | StationStatus::Skipped));
            if ps.plan.status == PlanStatus::Running && all_done {
                ps.plan.status = PlanStatus::Done;
                changed = true;
            }
        }
        changed
    }

    /// §7.5: the first Pending step in plan order whose effective dependencies are
    /// all Done; AwaitingSignoff is not Done.
    fn next_ready(&self) -> Option<(PlanId, String)> {
        self.plans.iter().find_map(|(id, ps)| {
            if !matches!(ps.plan.status, PlanStatus::Approved | PlanStatus::Running) {
                return None;
            }
            ps.plan
                .steps
                .iter()
                .filter(|s| ps.steps.get(&s.id).map(|st| st.status) == Some(StationStatus::Pending))
                .find(|s| {
                    effective_deps(&ps.plan, &s.id)
                        .iter()
                        .all(|d| ps.steps.get(d).map(|st| st.status) == Some(StationStatus::Done))
                })
                .map(|s| (*id, s.id.clone()))
        })
    }

    /// Ready: a new internal agent train on the project line, and a worktree job.
    fn dispatch(&mut self, plan: PlanId, step: &str) {
        let now = self.now;
        let ps = &self.plans[&plan];
        let slug = ps.plan.project.clone();
        let base_branch = match self.launch_for(&slug) {
            Ok(p) => p.base_branch.clone(),
            Err(reason) => {
                let reason = format!("cannot start: {reason}");
                return self.fail_step(plan, step, reason, now);
            }
        };
        let prefix = self
            .cfg
            .launch
            .as_ref()
            .map(|l| l.branch_prefix.clone())
            .unwrap_or_default();
        let pstep = self.step_def(plan, step).clone();
        let deps = effective_deps(&ps.plan, step);
        let branch_of = |d: &String| {
            ps.steps
                .get(d)
                .and_then(|s| s.req.as_ref())
                .map(|r| r.branch.clone())
        };
        let mut dep_branches = deps.iter().filter_map(branch_of);
        let base = dep_branches.next().unwrap_or(base_branch);
        let merge: Vec<String> = dep_branches.collect();

        let mut taken: BTreeSet<u16> = self.trains.values().map(|t| t.number).collect();
        for other in self.plans.values().filter(|p| p.plan.project == slug) {
            if let Some(s) = other.steps.get(step) {
                taken.extend(&s.numbers);
            }
        }
        let local = now.with_timezone(&self.cfg.local_offset).naive_local();
        let number = train_number(local, &taken);
        let station = ps.steps[step].station.expect("planned station");
        let req = WorktreeReq {
            station,
            project: slug.clone(),
            branch: format!("{prefix}{slug}/{step}-{number}"),
            path_leaf: format!("{step}-{number}"),
            base,
            merge,
        };

        let key = SessionKey(format!("pelhaim-plan:{}/{step}-{number}", plan.0));
        let id = self.new_agent(&slug, &pstep, number, key, false);
        let st = self.step_mut(plan, step);
        st.train = Some(id);
        st.numbers.insert(number);
        st.req = Some(req.clone());
        self.set_status(plan, step, StationStatus::Ready);
        let ps = self.plans.get_mut(&plan).expect("plan");
        if ps.plan.status == PlanStatus::Approved {
            ps.plan.status = PlanStatus::Running;
        }
        self.effects.push(Effect::Job(Job::PrepareWorktree(req)));
    }

    /// `[git].remove_worktrees`: a Done station's worktree goes once pelhaim runs no process
    /// in it, it was never handed to a terminal, and no dependant still waits for its own
    /// worktree (which is built from this station's branch, so the base is still in play).
    fn worktree_step(&mut self) -> bool {
        if !self.cfg.launch.as_ref().is_some_and(|l| l.remove_worktrees) {
            return false;
        }
        let mut doomed: Vec<(PlanId, String, String, PathBuf)> = Vec::new();
        for (id, ps) in &self.plans {
            for (step, st) in &ps.steps {
                let Some(path) = &st.worktree else { continue };
                let eligible = st.status == StationStatus::Done
                    && !st.removal
                    && st.capture.gate_open()
                    && !st.taken_over
                    && st.train.is_none_or(|t| self.process_gone(t));
                if !eligible {
                    continue;
                }
                let needed = ps.steps.iter().any(|(other, o)| {
                    o.worktree.is_none()
                        && !matches!(o.status, StationStatus::Done | StationStatus::Skipped)
                        && effective_deps(&ps.plan, other).contains(step)
                });
                if !needed {
                    doomed.push((*id, step.clone(), ps.plan.project.clone(), path.clone()));
                }
            }
        }
        let changed = !doomed.is_empty();
        for (plan, step, project, path) in doomed {
            self.step_mut(plan, &step).removal = true;
            self.effects.push(Effect::Job(Job::RemoveWorktree {
                plan,
                step,
                project,
                path,
            }));
        }
        changed
    }

    fn worktree_removed(&mut self, plan: PlanId, step: &str) -> bool {
        let Some(st) = self
            .plans
            .get_mut(&plan)
            .and_then(|p| p.steps.get_mut(step))
        else {
            return false;
        };
        st.worktree = None;
        true
    }

    /// Non-blocking, and not retried: a dirty tree is the owner's to look at.
    fn worktree_remove_failed(&mut self, plan: PlanId, step: &str, reason: &str) -> bool {
        let Some(ps) = self.plans.get(&plan) else {
            return false;
        };
        let title = ps
            .plan
            .steps
            .iter()
            .find(|s| s.id == step)
            .map_or_else(|| step.to_string(), |s| s.title.clone());
        let line = LineKey::Project(ps.plan.project.clone());
        let first = sanitize_line(reason.lines().next().unwrap_or_default());
        self.raise_failure(
            AlertId(format!("worktree-remove:{}:{step}", plan.0)),
            None,
            line,
            format!(
                "{title}: worktree not removed ({first}). The branch is kept; nothing retries."
            ),
            self.now,
        );
        true
    }

    /// F30, owner C: Active stations run to `started + estimate × factor`; every
    /// other clock is projected from `max(now, approval)` (from now for a draft).
    fn refresh_plan(&mut self, id: PlanId) -> bool {
        let now = self.now;
        let ps = &self.plans[&id];
        // Abandoned plans have no track.
        if ps.plan.status == PlanStatus::Abandoned || !self.tracks.contains_key(&ps.track) {
            return false;
        }
        let factor = correction_factor(&self.timings, Some(&ps.plan.project));
        let anchor = match ps.plan.status {
            PlanStatus::Draft => now,
            _ => ps.approved_at.map_or(now, |a| a.max(now)),
        };
        let mut changed = false;
        let mut station_etas: BTreeMap<StationId, Option<Ts>> = BTreeMap::new();
        let mut fixed: BTreeMap<String, i64> = BTreeMap::new();
        for s in &ps.plan.steps {
            let Some(st) = ps.steps.get(&s.id) else {
                continue;
            };
            let station = st.station.and_then(|sid| self.stations.get(&sid));
            match st.status {
                StationStatus::Done => {
                    if let Some(f) = st.finished {
                        fixed.insert(s.id.clone(), (f - anchor).num_seconds());
                    }
                }
                StationStatus::Active
                | StationStatus::Checking
                | StationStatus::AwaitingSignoff => {
                    let eta = match (st.status, station) {
                        (StationStatus::Active, Some(station)) => {
                            let eta = s.estimate_hours.and_then(|h| {
                                let secs = f64::from(estimate_secs_from_hours(h)) * factor;
                                plus_secs(station.started, secs.round() as i64)
                            });
                            station_etas.insert(station.id, eta);
                            eta
                        }
                        (_, station) => station.and_then(|s| s.eta),
                    };
                    let end = eta.map_or(now, |e| e.max(now));
                    fixed.insert(s.id.clone(), (end - anchor).num_seconds());
                }
                _ => {}
            }
        }
        let offsets = projected_finish(&ps.plan, factor, &fixed);
        let mut etas: BTreeMap<String, Ts> = BTreeMap::new();
        for s in &ps.plan.steps {
            let Some(&off) = offsets.get(&s.id) else {
                continue;
            };
            let done = ps.steps.get(&s.id).map(|st| st.status) == Some(StationStatus::Done);
            // An in-progress step with no estimate is pinned at now only to anchor its
            // dependants; it has no clock of its own.
            if s.estimate_hours.is_none() && !done {
                continue;
            }
            if let Some(t) = plus_secs(anchor, off) {
                etas.insert(s.id.clone(), t);
            }
        }
        for (step, st) in &ps.steps {
            let Some(sid) = st.station else { continue };
            match st.status {
                StationStatus::Pending | StationStatus::Ready => {
                    station_etas.insert(sid, etas.get(step).copied());
                }
                StationStatus::Failed | StationStatus::Skipped => {
                    station_etas.insert(sid, None);
                }
                _ => {}
            }
        }
        let lay = layout(&ps.plan);
        let last_col = lay.columns.values().copied().max();
        let arrival = lay
            .columns
            .iter()
            .filter(|(_, c)| Some(**c) == last_col)
            .filter_map(|(s, _)| etas.get(s).copied())
            .max();
        let agents: Vec<TrainId> = ps.steps.values().filter_map(|s| s.train).collect();
        let pos: BTreeMap<&str, usize> = ps
            .plan
            .steps
            .iter()
            .enumerate()
            .rev()
            .map(|(i, s)| (s.id.as_str(), i))
            .collect();
        let order_key = |sid: &StationId| {
            let step = self.stations[sid].plan.as_ref().map(|(_, s)| s.as_str());
            let step = step.unwrap_or_default();
            (
                offsets.get(step).copied().unwrap_or(i64::MAX),
                lay.columns.get(step).copied().unwrap_or(u16::MAX),
                pos.get(step).copied().unwrap_or(usize::MAX),
            )
        };
        let track = ps.track;
        let mut order = self.tracks[&track].stations.clone();
        order.sort_by_key(order_key);
        let releasable: Vec<(StationId, bool)> = ps
            .steps
            .iter()
            .filter_map(|(step, st)| {
                let needed = ps.steps.iter().any(|(other, o)| {
                    matches!(
                        o.status,
                        StationStatus::Pending | StationStatus::Ready | StationStatus::Active
                    ) && effective_deps(&ps.plan, other).contains(step)
                });
                Some((st.station?, st.status == StationStatus::Done && !needed))
            })
            .collect();

        for (sid, eta) in station_etas {
            if let Some(s) = self.stations.get_mut(&sid)
                && s.eta != eta
            {
                s.eta = eta;
                changed = true;
            }
        }
        for (sid, free) in releasable {
            if let Some(s) = self.stations.get_mut(&sid)
                && s.releasable != free
            {
                s.releasable = free;
                changed = true;
            }
        }
        for t in agents {
            if let Some(t) = self.trains.get_mut(&t)
                && t.projected_arrival != arrival
            {
                t.projected_arrival = arrival;
                changed = true;
            }
        }
        changed |= self.fold_plan_track(track, order);
        let ps = self.plans.get_mut(&id).expect("plan");
        if ps.etas != etas || ps.factor != factor {
            ps.etas = etas;
            ps.factor = factor;
            changed = true;
        }
        changed
    }

    /// F7: only leading Done stations fold; a station the scheduler still needs
    /// to show is never dropped, whatever `max_stations` says.
    fn fold_plan_track(&mut self, track: TrackId, mut order: Vec<StationId>) -> bool {
        let cap = self.cfg.max_stations.max(1);
        let mut gone = Vec::new();
        while order.len() > cap
            && self
                .stations
                .get(&order[0])
                .is_some_and(|s| s.status == StationStatus::Done)
        {
            gone.push(order.remove(0));
        }
        let tr = self.tracks.get_mut(&track).expect("plan track");
        let changed = tr.stations != order;
        tr.stations = order;
        tr.folded += gone.len() as u32;
        for sid in gone {
            self.stations.remove(&sid);
            for st in self.plans.values_mut().flat_map(|p| p.steps.values_mut()) {
                if st.station == Some(sid) {
                    st.station = None;
                }
            }
        }
        changed
    }
}

/// Stands in for the agent's summary in a restored sign-off: summaries are never stored.
const RESTORED_SUMMARY: &str =
    "Declared complete before pelhaim restarted; the agent's summary is not kept across restarts.";
const RESTORED_CHECK: &str = "from before restart";
const INTERRUPTED: &str = "interrupted by restart";

/// Flags the rules would add to the step on their own, for the review's "derived" mark.
fn restored_derived(plan: &Plan) -> BTreeMap<String, Vec<(SignoffFlag, FlagReason)>> {
    plan.steps
        .iter()
        .filter_map(|s| {
            let bare = PlanStep {
                signoff: Vec::new(),
                ..s.clone()
            };
            let flags: Vec<_> = derive_flags(&bare)
                .into_iter()
                .filter(|(f, _)| s.signoff.contains(f))
                .collect();
            (!flags.is_empty()).then(|| (s.id.clone(), flags))
        })
        .collect()
}

impl StepState {
    fn row_matches(&self, saved: &RestoredStation, number: Option<u16>) -> bool {
        saved.status == self.status
            && saved.branch.as_deref() == self.req.as_ref().map(|r| r.branch.as_str())
            && saved.base.as_deref() == self.req.as_ref().map(|r| r.base.as_str())
            && saved.session == self.session
            && saved.worktree == self.worktree
            && saved.attempts == self.attempts
            && saved.train_number == number
            && saved.refs == self.refs
            && saved.conflict == self.conflict.is_some()
            && saved.taken_over == self.taken_over
    }

    fn row(&self, step: &str, number: Option<u16>) -> RestoredStation {
        RestoredStation {
            step: step.to_string(),
            status: self.status,
            branch: self.req.as_ref().map(|r| r.branch.clone()),
            base: self.req.as_ref().map(|r| r.base.clone()),
            session: self.session.clone(),
            worktree: self.worktree.clone(),
            attempts: self.attempts,
            train_number: number,
            refs: self.refs.clone(),
            conflict: self.conflict.is_some(),
            taken_over: self.taken_over,
        }
    }
}

impl Engine {
    /// A plan agent's own train and track on the project line. `real` when `key`
    /// is the CLI's session rather than pelhaim's placeholder.
    pub(super) fn new_agent(
        &mut self,
        slug: &str,
        pstep: &PlanStep,
        number: u16,
        key: SessionKey,
        real: bool,
    ) -> TrainId {
        let now = self.now;
        let id = self.ids.train();
        let track = self.ids.track();
        self.tracks.insert(
            track,
            Track {
                id: track,
                line: LineKey::Project(slug.to_string()),
                session: key.clone(),
                stations: Vec::new(),
                origin: None,
                last_activity: now,
                folded: 0,
            },
        );
        let sid = real.then(|| key.session_id().to_string());
        let runtime = match pstep.tool {
            Tool::Claude => RuntimeRef::LaunchedClaude {
                session_id: sid.unwrap_or_default(),
            },
            Tool::Codex => RuntimeRef::LaunchedCodex { thread_id: sid },
        };
        self.trains.insert(
            id,
            Train {
                id,
                number,
                track,
                session: key.clone(),
                position: Position::default(),
                state: TrainState::Idle,
                tag: TagResolution::Tagged(slug.to_string()),
                runtime,
                parent: None,
                label: pstep.title.clone(),
                counters: Counters {
                    tool_calls: 0,
                    turns: 0,
                    started: now,
                    last_seen: now,
                },
                cwd: None,
                version_untested: false,
                tail: Vec::new(),
                checklist: None,
                current_tool: None,
                worktree: None,
                projected_arrival: None,
            },
        );
        self.by_key.insert(key.clone(), id);
        self.meta
            .insert(key, SessionMeta::launched(pstep.tool, slug, &pstep.title));
        id
    }

    /// F5: a `PlanSaved` or `StationChanged` for whatever differs from the last save.
    fn persist_plans(&mut self) {
        let mut plans = Vec::new();
        let mut rows = Vec::new();
        for (id, ps) in &self.plans {
            // Owner 2026-12-21: drafts persist, so an open review survives a restart. A draft
            // discarded before it was ever saved leaves nothing behind; one saved earlier is
            // saved as Abandoned so it does not come back.
            if ps.plan.status == PlanStatus::Abandoned && !self.saved_plans.contains_key(id) {
                continue;
            }
            let opened = ps
                .approvals
                .iter()
                .filter_map(|(k, a)| a.opened_branches().map(|b| (k.clone(), b)))
                .collect();
            let declined: Vec<String> = ps
                .approvals
                .iter()
                .filter(|(_, a)| a.is_declined())
                .map(|(k, _)| k.clone())
                .collect();
            let same = self.saved_plans.get(id).is_some_and(|s| {
                s.plan == ps.plan
                    && s.approved_at == ps.approved_at
                    && s.prs_opened == opened
                    && s.prs_declined == declined
            });
            if !same {
                plans.push(SavedPlan {
                    plan: ps.plan.clone(),
                    approved_at: ps.approved_at,
                    prs_opened: opened,
                    prs_declined: declined,
                });
            }
            if ps.plan.status == PlanStatus::Draft {
                continue;
            }
            for (step, st) in &ps.steps {
                let number = st
                    .train
                    .and_then(|t| self.trains.get(&t))
                    .map(|t| t.number)
                    .or_else(|| st.numbers.last().copied());
                let key = (*id, step.clone());
                if !self
                    .saved_steps
                    .get(&key)
                    .is_some_and(|saved| st.row_matches(saved, number))
                {
                    rows.push((*id, st.row(step, number)));
                }
            }
        }
        let now = self.now;
        for p in plans {
            self.saved_plans.insert(p.plan.id, p.clone());
            self.effects
                .push(Effect::Persist(OwnerEvent::PlanSaved(p), now));
        }
        for (plan, row) in rows {
            self.saved_steps
                .insert((plan, row.step.clone()), row.clone());
            let ev = OwnerEvent::StationChanged {
                plan,
                step: row.step,
                status: row.status,
                branch: row.branch,
                base: row.base,
                session: row.session,
                worktree: row.worktree,
                attempts: row.attempts,
                train_number: row.train_number,
                refs: row.refs,
                conflict: row.conflict,
                taken_over: row.taken_over,
            };
            self.effects.push(Effect::Persist(ev, now));
        }
    }

    /// Task 8. Nothing restored departs or runs by itself: stations that were in
    /// flight come back Failed with Retry (F32), and sign-offs are asked again.
    pub(super) fn restore_plans(&mut self, restored: Vec<RestoredPlan>) {
        for rp in restored {
            self.saved_plans.insert(
                rp.plan.id,
                SavedPlan {
                    plan: rp.plan.clone(),
                    approved_at: rp.approved_at,
                    prs_opened: rp.prs_opened.clone(),
                    prs_declined: rp.prs_declined.clone(),
                },
            );
            for row in &rp.stations {
                self.saved_steps
                    .insert((rp.plan.id, row.step.clone()), row.clone());
            }
            self.restore_plan(rp);
        }
    }

    fn restore_plan(&mut self, rp: RestoredPlan) {
        let RestoredPlan {
            plan,
            approved_at,
            stations,
            prs_opened,
            prs_declined,
            pushed,
        } = rp;
        let id = plan.id;
        let derived = restored_derived(&plan);
        match plan.status {
            PlanStatus::Draft => {
                self.insert_plan(plan, derived, approved_at);
                self.raise_review(id);
                return;
            }
            // Owner 2026-12-21: a finished plan's stations come back on its line, Done; only
            // an Abandoned plan keeps no track.
            PlanStatus::Approved | PlanStatus::Running | PlanStatus::Done => {
                self.insert_plan(plan, derived, approved_at);
            }
            PlanStatus::Abandoned => {
                let steps = plan
                    .steps
                    .iter()
                    .map(|s| {
                        let status = if s.skip {
                            StationStatus::Skipped
                        } else {
                            StationStatus::Pending
                        };
                        (s.id.clone(), StepState::new(status, None))
                    })
                    .collect();
                let track = self.ids.track();
                self.plans.insert(
                    id,
                    PlanState {
                        errors: plan_errors(&plan),
                        plan,
                        approved_at,
                        derived,
                        track,
                        steps,
                        factor: 1.0,
                        etas: BTreeMap::new(),
                        approvals: BTreeMap::new(),
                    },
                );
            }
        }
        let ps = self.plans.get_mut(&id).expect("plan");
        for (key, branches) in prs_opened {
            ps.approvals.insert(key, Approval::opened(branches));
        }
        for key in prs_declined {
            ps.approvals.insert(key, Approval::declined());
        }
        for row in pushed.into_iter().filter(|r| r.plan == id) {
            ps.approvals
                .entry(row.alert_key.clone())
                .or_insert_with(|| Approval::opened(Vec::new()))
                .restore_pushed(row);
        }
        let on_line = matches!(
            ps.plan.status,
            PlanStatus::Approved | PlanStatus::Running | PlanStatus::Done
        );
        let finished = !matches!(ps.plan.status, PlanStatus::Approved | PlanStatus::Running);
        let rows: Vec<RestoredStation> = stations
            .into_iter()
            .filter(|r| ps.plan.steps.iter().any(|s| s.id == r.step && !s.skip))
            .collect();
        for row in &rows {
            self.restore_step_state(id, row);
        }
        self.restore_merges(id);
        for row in rows {
            if finished && let Some(key) = &row.session {
                // F24: a finished plan's sessions stay pelhaim's; observe adds nothing.
                self.claimed.insert(key.clone());
            }
            if on_line {
                self.restore_station(id, row);
            } else {
                self.step_mut(id, &row.step).status = row.status;
            }
        }
    }

    fn restore_step_state(&mut self, plan: PlanId, row: &RestoredStation) {
        let slug = self.plans[&plan].plan.project.clone();
        let fresh = self.ids.station();
        let st = self.step_mut(plan, &row.step);
        st.numbers.extend(row.train_number);
        st.attempts = row.attempts;
        st.refs = row.refs.clone();
        st.worktree = row.worktree.clone();
        st.session = row.session.clone();
        st.untimed = row.status != StationStatus::Pending;
        st.taken_over = row.taken_over;
        if row.conflict {
            st.conflict = row.worktree.clone();
        }
        if let (Some(branch), Some(base), Some(n)) = (&row.branch, &row.base, row.train_number) {
            st.req = Some(WorktreeReq {
                // An Abandoned plan has no stations; its request needs an id no station has.
                station: st.station.unwrap_or(fresh),
                project: slug,
                branch: branch.clone(),
                path_leaf: format!("{}-{n}", row.step),
                base: base.clone(),
                merge: Vec::new(),
            });
        }
    }

    /// `merge` is not stored: it is every dependency branch but the base, as `dispatch` made it.
    fn restore_merges(&mut self, plan: PlanId) {
        let ps = &self.plans[&plan];
        let merges: Vec<(String, Vec<String>)> = ps
            .steps
            .iter()
            .filter_map(|(step, st)| {
                let base = &st.req.as_ref()?.base;
                let merge = effective_deps(&ps.plan, step)
                    .iter()
                    .filter_map(|d| ps.steps.get(d)?.req.as_ref().map(|r| r.branch.clone()))
                    .filter(|b| b != base)
                    .collect();
                Some((step.clone(), merge))
            })
            .collect();
        for (step, merge) in merges {
            if let Some(req) = self.step_mut(plan, &step).req.as_mut() {
                req.merge = merge;
            }
        }
    }

    fn restore_station(&mut self, plan: PlanId, row: RestoredStation) {
        let step = row.step.as_str();
        if row.status == StationStatus::Pending {
            return;
        }
        let slug = self.plans[&plan].plan.project.clone();
        let pstep = self.step_def(plan, step).clone();
        if let Some(number) = row.train_number {
            let (key, real) = match &row.session {
                Some(k) => (k.clone(), true),
                None => (
                    SessionKey(format!("pelhaim-plan:{}/{step}-{number}", plan.0)),
                    false,
                ),
            };
            let train = self.new_agent(&slug, &pstep, number, key.clone(), real);
            if real && !row.taken_over {
                // F24: observe finding this session again only feeds the train its path.
                self.launched.insert(key, train);
            }
            if let (Some(path), Some(branch), Some(base)) = (&row.worktree, &row.branch, &row.base)
            {
                self.train_mut(train).worktree = Some(Worktree {
                    path: path.clone(),
                    branch: branch.clone(),
                    base: base.clone(),
                });
            }
            self.agent_restored(train);
            self.step_mut(plan, step).train = Some(train);
        }
        let now = self.now;
        let in_flight = matches!(
            row.status,
            StationStatus::Ready
                | StationStatus::Active
                | StationStatus::Checking
                | StationStatus::AwaitingSignoff
        );
        if row.taken_over && in_flight {
            // Owner 2026-12-21: the owner's terminal session may still be running; observe
            // follows it, and the station stays the owner's until Mark complete or Retry.
            let train = self.plans[&plan].steps[step].train;
            self.set_train_state(train, TrainState::Detached);
            if row.status != StationStatus::AwaitingSignoff {
                self.set_status(plan, step, StationStatus::Active);
                return;
            }
        }
        match row.status {
            StationStatus::Pending | StationStatus::Skipped => {}
            StationStatus::Done => {
                self.set_status(plan, step, StationStatus::Done);
                let train = self.plans[&plan].steps[step].train;
                self.set_train_state(train, TrainState::Done);
            }
            StationStatus::AwaitingSignoff => self.restore_signoff(plan, step),
            StationStatus::Failed if row.conflict => {
                self.fail_step(plan, step, format!("merge conflict, {INTERRUPTED}"), now);
            }
            StationStatus::Failed => {
                self.fail_step(plan, step, "failed before restart".into(), now);
            }
            StationStatus::Ready | StationStatus::Active | StationStatus::Checking => {
                self.fail_step(plan, step, INTERRUPTED.into(), now);
            }
        }
    }

    /// The checks passed before the restart; their output is not kept, so each is marked.
    fn restore_signoff(&mut self, plan: PlanId, step: &str) {
        let asked = self.checks_for(plan, step);
        let checks: Vec<CheckResult> = asked
            .iter()
            .map(|argv| CheckResult {
                argv: argv.clone(),
                passed: true,
                exit: Some(0),
                timed_out: false,
                output_tail: RESTORED_CHECK.into(),
            })
            .collect();
        let st = self.step_mut(plan, step);
        st.asked = asked;
        st.checks = checks.clone();
        st.completion = Some(Completion {
            summary: RESTORED_SUMMARY.into(),
            notes: None,
            by_owner: false,
        });
        let (station, attempt) = (st.station.expect("planned station"), st.attempts);
        self.await_signoff(plan, step, station, attempt, checks, String::new());
    }
}

fn plan_errors(plan: &Plan) -> Vec<String> {
    validate(plan)
        .err()
        .unwrap_or_default()
        .iter()
        .map(ToString::to_string)
        .collect()
}

fn edit_failure_id(plan: PlanId) -> AlertId {
    AlertId(format!("plan-edit:{}", plan.0))
}

fn send_refused_id(train: TrainId) -> AlertId {
    AlertId(format!("send-refused:{}", train.0))
}

fn failure_id(station: Option<StationId>) -> AlertId {
    AlertId(format!(
        "station-failed:{}",
        station.map_or_else(String::new, |s| s.0.to_string())
    ))
}

fn conversations_failure_id() -> AlertId {
    AlertId(crate::orch::CONVERSATIONS_ALERT.into())
}
