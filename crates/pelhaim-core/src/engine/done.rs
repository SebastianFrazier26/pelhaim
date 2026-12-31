use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::owner::{DECISION_TITLE_CHARS, DecisionRow};
use super::{AlertEvent, Choice, Effect, Engine, OwnerEvent, PushedHead};
use crate::event::Ts;
use crate::ids::{AlertId, PlanId, StationId, TrainId};
use crate::milestone::estimate_secs_from_hours;
use crate::model::{
    Alert, AlertKind, AlertState, LineKey, Origin, StationStatus, StationTiming, TrainState, Who,
};
use crate::orch::{CheckResult, Job, PrSpec, RetryableJob};
use crate::plan::{Check, PlanStatus, SignoffFlag, layout, requires_signoff};
use crate::text::neutralize_mentions;
use crate::text::{sanitize_line, truncate_chars};

const PR_FOOTER: &str = "🤖 Opened by pelhaim after owner approval.";
const REQUEST_KEY: &str = "git:req:";
/// The agent's `step_complete` summary is posted publicly in the PR body, so it is capped.
pub const PR_SUMMARY_CHARS: usize = 2000;
pub const TRUNCATED: &str = " (truncated)";
const PUSH_REASON_CHARS: usize = 200;
const NOTE_ANSWER_CHARS: usize = 120;

/// One PR stack (a layout chain), from the moment its PRs are asked to be filled (F16).
pub(super) struct Approval {
    prs: Vec<PrSpec>,
    state: ApprovalState,
}

impl Approval {
    /// A stack opened before a restart: only its branches are kept.
    pub(super) fn opened(branches: Vec<String>) -> Approval {
        let prs = branches
            .into_iter()
            .map(|branch| PrSpec {
                branch,
                base: String::new(),
                title: String::new(),
                body: String::new(),
                commits: Vec::new(),
                diffstat: String::new(),
                head: String::new(),
                push_url: String::new(),
                open_pr: String::new(),
            })
            .collect();
        Approval {
            prs,
            state: ApprovalState::Opened,
        }
    }

    /// Fills a restored stack's branch with what was pushed for it, so `pushed` sees the
    /// commit and the PR again.
    pub(super) fn restore_pushed(&mut self, row: PushedHead) {
        let spec = match self.prs.iter_mut().find(|p| p.branch == row.branch) {
            Some(p) => p,
            None => {
                let mut opened = Approval::opened(vec![row.branch.clone()]);
                self.prs.append(&mut opened.prs);
                self.prs.last_mut().expect("just pushed")
            }
        };
        spec.head = row.head;
        spec.push_url = row.push_url;
        spec.open_pr = row.pr_url;
    }

    /// A stack the owner declined before a restart: never asked for again.
    pub(super) fn declined() -> Approval {
        Approval {
            prs: Vec::new(),
            state: ApprovalState::Declined,
        }
    }

    pub(super) fn opened_branches(&self) -> Option<Vec<String>> {
        (self.state == ApprovalState::Opened)
            .then(|| self.prs.iter().map(|p| p.branch.clone()).collect())
    }

    pub(super) fn is_declined(&self) -> bool {
        self.state == ApprovalState::Declined
    }
}

fn asked_open_prs(a: &Approval) -> Vec<String> {
    a.prs
        .iter()
        .map(|p| p.open_pr.clone())
        .filter(|u| !u.is_empty())
        .collect()
}

/// Per branch with an opened pull request: the commits pushed for it and the PR's URL
/// (restored from `pushed_heads` after a restart; empty for a stack opened before schema 4).
fn pushed(approvals: &BTreeMap<String, Approval>) -> BTreeMap<String, (BTreeSet<String>, String)> {
    let mut out: BTreeMap<String, (BTreeSet<String>, String)> = BTreeMap::new();
    for a in approvals
        .values()
        .filter(|a| a.state == ApprovalState::Opened)
    {
        for p in &a.prs {
            let e = out.entry(p.branch.clone()).or_default();
            if !p.head.is_empty() {
                e.0.insert(p.head.clone());
            }
            if !p.open_pr.is_empty() {
                e.1 = p.open_pr.clone();
            }
        }
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ApprovalState {
    Filling,
    FillFailed,
    Raised,
    Pushing,
    Opened,
    Declined,
}

pub(super) enum GitAnswer {
    Approve,
    Decline,
}

pub(super) enum SignoffAnswer {
    SignOff,
    Reject(String),
}

pub(super) enum ConflictAnswer {
    RetryMerge,
    OpenTerminal(PathBuf),
}

fn flag_word(f: SignoffFlag) -> &'static str {
    match f {
        SignoffFlag::Decision => "decision",
        SignoffFlag::Merge => "merge",
        SignoffFlag::Prod => "prod",
        SignoffFlag::Security => "security",
    }
}

fn failed_text(n: u32, max: u32, results: &[CheckResult]) -> String {
    let mut text = format!("Checks failed (attempt {n} of {max}):");
    for r in results.iter().filter(|r| !r.passed) {
        let how = match (r.timed_out, r.exit) {
            (true, _) => "timed out".to_string(),
            (false, Some(c)) => format!("exit {c}"),
            (false, None) => "killed".to_string(),
        };
        text.push_str(&format!("\n{}: {how}", r.argv.join(" ")));
        if !r.output_tail.is_empty() {
            text.push('\n');
            text.push_str(&r.output_tail);
        }
    }
    text
}

impl Engine {
    fn project_line(&self, plan: PlanId) -> LineKey {
        LineKey::Project(self.plans[&plan].plan.project.clone())
    }

    fn plan_alert(
        &self,
        plan: PlanId,
        id: AlertId,
        train: Option<TrainId>,
        kind: AlertKind,
        answerable: bool,
    ) -> Alert {
        Alert {
            id,
            train,
            line: self.project_line(plan),
            kind,
            created: self.now,
            state: AlertState::Open,
            answerable,
            decision: None,
        }
    }

    /// The station machine owns a driven train's state; a taken-over one stays Detached.
    fn set_agent_state(&mut self, train: Option<TrainId>, state: TrainState) {
        let detached = train
            .and_then(|t| self.trains.get(&t))
            .is_some_and(|t| t.state == TrainState::Detached);
        if !detached {
            self.set_train_state(train, state);
        }
    }

    /// §7.9: called once the station is Checking. Refs are verified and the
    /// checks run; with no command check a pass is synthesised at once.
    pub(super) fn begin_checks(&mut self, plan: PlanId, step: &str) {
        let slug = self.plans[&plan].plan.project.clone();
        let checks = self.checks_for(plan, step);
        let st = self.step_mut(plan, step);
        st.attempts += 1;
        st.asked = checks.clone();
        let attempt = st.attempts;
        let station = st.station.expect("a checked station is on its track");
        self.request_capture(plan, step);
        let st = self.step_mut(plan, step);
        let (refs, worktree) = (st.refs.clone(), st.worktree.clone());
        let base = st.req.as_ref().map(|r| r.base.clone()).unwrap_or_default();
        // Without the snapshot taken at WorktreeReady every ref would read as moved.
        if let Some(before) = refs {
            self.effects.push(Effect::Job(Job::VerifyRefs {
                station,
                project: slug.clone(),
                before,
            }));
        }
        match worktree {
            _ if checks.is_empty() => {
                self.checks_finished(station, attempt, Vec::new(), String::new());
            }
            Some(worktree) => self.effects.push(Effect::Job(Job::RunChecks {
                station,
                worktree,
                project: slug,
                base,
                checks,
                attempt,
            })),
            None => self.fail_step(plan, step, "no worktree to check".into(), self.now),
        }
    }

    /// The step's command checks, or the project's default check when it has none.
    pub(super) fn checks_for(&self, plan: PlanId, step: &str) -> Vec<Vec<String>> {
        let slug = &self.plans[&plan].plan.project;
        let default = self
            .launch_for(slug)
            .ok()
            .and_then(|p| p.default_check.clone());
        let mut checks: Vec<Vec<String>> = self
            .step_def(plan, step)
            .acceptance
            .iter()
            .filter_map(|c| match c {
                Check::Command { argv } => Some(argv.clone()),
                Check::Manual { .. } => None,
            })
            .collect();
        if checks.is_empty() {
            checks.extend(default);
        }
        checks
    }

    pub(super) fn checks_finished(
        &mut self,
        station: StationId,
        attempt: u32,
        results: Vec<CheckResult>,
        diffstat: String,
    ) -> bool {
        let Some((plan, step)) = self.step_of_station(station, StationStatus::Checking) else {
            return false;
        };
        let st = &self.plans[&plan].steps[&step];
        if st.attempts != attempt {
            return false;
        }
        // A check pelhaim asked for and got no result for has not passed (§7.9).
        let mut results = results;
        for argv in &st.asked {
            if !results.iter().any(|r| &r.argv == argv) {
                results.push(CheckResult {
                    argv: argv.clone(),
                    passed: false,
                    exit: None,
                    timed_out: false,
                    output_tail: "no result was reported".into(),
                });
            }
        }
        if !results.iter().all(|r| r.passed) {
            self.checks_failed(plan, &step, &results);
            return true;
        }
        self.step_mut(plan, &step).checks = results.clone();
        if requires_signoff(self.step_def(plan, &step)) {
            self.await_signoff(plan, &step, station, attempt, results, diffstat);
        } else {
            self.step_done(plan, &step, self.now);
        }
        true
    }

    fn checks_failed(&mut self, plan: PlanId, step: &str, results: &[CheckResult]) {
        let max = self
            .cfg
            .launch
            .as_ref()
            .map_or(3, |l| l.max_check_attempts)
            .max(1);
        let st = self.step_mut(plan, step);
        st.check_failures += 1;
        let (n, train) = (st.check_failures, st.train);
        if n >= max {
            let reason = format!("checks failed {n} times");
            return self.fail_step(plan, step, reason, self.now);
        }
        self.reactivate(plan, step, self.now);
        if let Some(t) = train.filter(|&t| self.drives(t)) {
            self.send(t, failed_text(n, max, results));
        }
    }

    /// Back to Active from Checking or sign-off: a new Active interval, but the
    /// same `started`, so the arrival clock keeps counting from the first start.
    fn reactivate(&mut self, plan: PlanId, step: &str, at: Ts) {
        self.set_status(plan, step, StationStatus::Active);
        let st = self.step_mut(plan, step);
        st.active.push((at, None));
        st.completion = None;
        let train = st.train;
        self.set_agent_state(train, TrainState::Working);
        if let Some(t) = train.and_then(|t| self.trains.get_mut(&t)) {
            t.position.berthed = false;
        }
    }

    pub(super) fn await_signoff(
        &mut self,
        plan: PlanId,
        step: &str,
        station: StationId,
        attempt: u32,
        checks: Vec<CheckResult>,
        diffstat: String,
    ) {
        let def = self.step_def(plan, step);
        let manual: Vec<String> = def
            .acceptance
            .iter()
            .filter_map(|c| match c {
                Check::Manual { text } => Some(text.clone()),
                Check::Command { .. } => None,
            })
            .collect();
        let flags = def.signoff.clone();
        let st = &self.plans[&plan].steps[step];
        let train = st.train;
        let summary = match &st.completion {
            Some(c) => match &c.notes {
                Some(n) => format!("{}\n\nNotes: {n}", c.summary),
                None => c.summary.clone(),
            },
            None => String::new(),
        };
        self.set_status(plan, step, StationStatus::AwaitingSignoff);
        self.stamp_closed(plan, step, self.now);
        self.request_capture(plan, step);
        let id = AlertId(format!("signoff:{}:{attempt}", station.0));
        let kind = AlertKind::Signoff {
            station,
            attempt,
            flags,
            summary,
            checks,
            diffstat,
            manual,
        };
        let alert = self.plan_alert(plan, id.clone(), train, kind, true);
        self.raise(alert);
        self.set_agent_state(train, TrainState::DoneAwaitingSignoff(id));
    }

    /// Done by §7.9: the timing is the Active time only, and only for an
    /// agent's own declaration (F31).
    fn step_done(&mut self, plan: PlanId, step: &str, at: Ts) {
        let slug = self.plans[&plan].plan.project.clone();
        let estimate = self.step_def(plan, step).estimate_hours;
        let st = self.step_mut(plan, step);
        st.close_active(at);
        st.finished = Some(at);
        let by_owner = st.completion.as_ref().is_none_or(|c| c.by_owner) || st.untimed;
        let actual: i64 = st
            .active
            .iter()
            .map(|(from, to)| (to.unwrap_or(at) - *from).num_seconds().max(0))
            .sum();
        let train = st.train;
        self.set_status(plan, step, StationStatus::Done);
        self.stamp_closed(plan, step, at);
        self.request_capture(plan, step);
        self.set_agent_state(train, TrainState::Done);
        self.end_process(train);
        if let (Some(h), false) = (estimate, by_owner) {
            let timing = StationTiming {
                key: format!("plan:{}/{step}", plan.0),
                project: Some(slug),
                estimate_secs: estimate_secs_from_hours(h),
                actual_secs: actual.clamp(0, i64::from(u32::MAX)) as u32,
            };
            self.record_timing(timing, at);
        }
    }

    /// Not while restoring: the close time is not stored, so it stays unknown.
    fn stamp_closed(&mut self, plan: PlanId, step: &str, at: Ts) {
        if self.restoring {
            return;
        }
        let sid = self.plans[&plan].steps[step].station;
        if let Some(s) = sid.and_then(|id| self.stations.get_mut(&id)) {
            s.closed = Some(at);
        }
    }

    /// `None` is `InvalidChoice`: the alert's station is no longer awaiting this attempt's sign-off.
    pub(super) fn signoff_answer(
        &self,
        station: StationId,
        attempt: u32,
        choice: &Choice,
    ) -> Option<(String, SignoffAnswer)> {
        let (plan, step) = self.step_of_station(station, StationStatus::AwaitingSignoff)?;
        if self.plans[&plan].steps[&step].attempts != attempt {
            return None;
        }
        match choice {
            Choice::Options(o) if o.as_slice() == [0] => {
                Some(("Sign off".into(), SignoffAnswer::SignOff))
            }
            Choice::Text(t) if !t.trim().is_empty() => Some((
                truncate_chars(&sanitize_line(t), NOTE_ANSWER_CHARS),
                SignoffAnswer::Reject(t.clone()),
            )),
            _ => None,
        }
    }

    pub(super) fn apply_signoff(
        &mut self,
        station: StationId,
        act: SignoffAnswer,
        alert: &AlertId,
        origin: Origin,
        at: Ts,
    ) {
        let Some((plan, step)) = self.step_of_station(station, StationStatus::AwaitingSignoff)
        else {
            return;
        };
        let title = self.step_def(plan, &step).title.clone();
        let (title, why) = match act {
            SignoffAnswer::SignOff => {
                let why = self.signoff_why(plan, &step);
                self.step_done(plan, &step, at);
                (format!("Signed off: {title}"), why)
            }
            SignoffAnswer::Reject(note) => {
                self.reactivate(plan, &step, at);
                let train = self.plans[&plan].steps[&step].train;
                if let Some(t) = train.filter(|&t| self.drives(t)) {
                    self.send(t, format!("Owner rejected the step: {note}"));
                }
                (format!("Rejected: {title}"), sanitize_line(&note))
            }
        };
        let row = DecisionRow {
            project: self.plans[&plan].plan.project.clone(),
            title: truncate_chars(&title, DECISION_TITLE_CHARS),
            why,
            who: Who::Owner,
            origin,
            source_alert: Some(alert.clone()),
            at,
            plan_step: Some((plan, step)),
            train: None,
        };
        self.decide(row, alert);
    }

    /// Plan text and flags only: the agent's summary never goes into the log.
    fn signoff_why(&self, plan: PlanId, step: &str) -> String {
        let def = self.step_def(plan, step);
        let st = &self.plans[&plan].steps[step];
        let mut parts = Vec::new();
        if !def.signoff.is_empty() {
            let flags: Vec<&str> = def.signoff.iter().map(|f| flag_word(*f)).collect();
            parts.push(format!("flags: {}", flags.join(", ")));
        }
        if !st.checks.is_empty() {
            let checks: Vec<String> = st.checks.iter().map(|c| c.argv.join(" ")).collect();
            parts.push(format!("checks passed: {}", checks.join(", ")));
        }
        for c in &def.acceptance {
            if let Check::Manual { text } = c {
                parts.push(format!("manual: {}", sanitize_line(text)));
            }
        }
        parts.push(format!("attempt {}", st.attempts));
        parts.join("; ")
    }

    fn decide(&mut self, row: DecisionRow, alert: &AlertId) {
        let decision = self.record_decision(row);
        if let Some(a) = self.alerts.iter_mut().find(|a| &a.id == alert) {
            a.decision = Some(decision);
            let a = a.clone();
            self.effects.push(Effect::Alert(AlertEvent::Updated(a)));
        }
    }

    /// The step a station (or its worktree request) belongs to: (plan, step state).
    fn checked_step(&self, station: StationId) -> Option<(PlanId, &super::plans::StepState)> {
        self.plans.iter().find_map(|(id, ps)| {
            ps.steps.values().find_map(|st| {
                let ours = st.station == Some(station)
                    || st.req.as_ref().is_some_and(|r| r.station == station);
                ours.then_some((*id, st))
            })
        })
    }

    /// A violation (§7.8 step 3): raised red, the station carries on.
    pub(super) fn refs_checked(&mut self, station: StationId, moved: Vec<String>) -> bool {
        if moved.is_empty() {
            return false;
        }
        let Some((plan, train, attempt)) = self
            .checked_step(station)
            .map(|(plan, st)| (plan, st.train, st.attempts))
        else {
            return false;
        };
        let id = AlertId(format!("refs-moved:{}:{attempt}", station.0));
        let alert = self.plan_alert(plan, id, train, AlertKind::RefsMoved { moved }, false);
        self.raise(alert);
        true
    }

    /// F16: a chain is asked for once every station on it is Done and every PR
    /// base is the base branch, a branch on the same chain, or one already opened.
    pub(super) fn git_step(&mut self) -> bool {
        let mut asks: Vec<(PlanId, String, Vec<PrSpec>)> = Vec::new();
        for (id, ps) in &self.plans {
            if !matches!(ps.plan.status, PlanStatus::Running | PlanStatus::Done) {
                continue;
            }
            let Ok(base_branch) = self.launch_for(&ps.plan.project).map(|p| &p.base_branch) else {
                continue;
            };
            let opened: BTreeSet<&str> = ps
                .approvals
                .values()
                .filter(|a| a.state == ApprovalState::Opened)
                .flat_map(|a| a.prs.iter().map(|p| p.branch.as_str()))
                .collect();
            for chain in layout(&ps.plan).chains {
                let Some(first) = chain.first() else { continue };
                let key = format!("git:{}:{first}", id.0);
                if ps.approvals.contains_key(&key) {
                    continue;
                }
                let reqs: Option<Vec<_>> = chain
                    .iter()
                    .map(|s| {
                        let st = ps.steps.get(s)?;
                        (st.status == StationStatus::Done)
                            .then_some(())
                            .and(st.req.as_ref().map(|r| (s, st, r)))
                    })
                    .collect();
                // Re-review 2026-12-21: a branch already pushed through `request_push` stays in
                // the stack, so commits made after that push are offered too; `prs_filled`
                // drops it again if nothing new is on it.
                let Some(reqs) = reqs else { continue };
                let ours: BTreeSet<&str> = reqs.iter().map(|(_, _, r)| r.branch.as_str()).collect();
                let based = reqs.iter().all(|(_, _, r)| {
                    &r.base == base_branch
                        || ours.contains(r.base.as_str())
                        || opened.contains(r.base.as_str())
                });
                if !based {
                    continue;
                }
                let pushed = pushed(&ps.approvals);
                let prs = reqs
                    .iter()
                    .map(|(s, st, r)| {
                        let def = ps.plan.steps.iter().find(|d| &d.id == *s).expect("step");
                        let open_pr = pushed
                            .get(&r.branch)
                            .map(|p| p.1.clone())
                            .unwrap_or_default();
                        PrSpec {
                            branch: r.branch.clone(),
                            base: r.base.clone(),
                            title: neutralize_mentions(&format!(
                                "{}: {}",
                                ps.plan.project, def.title
                            )),
                            body: pr_body(&def.detail, st, &def.acceptance),
                            commits: Vec::new(),
                            diffstat: String::new(),
                            head: String::new(),
                            push_url: String::new(),
                            open_pr,
                        }
                    })
                    .collect();
                asks.push((*id, key, prs));
            }
        }
        let changed = !asks.is_empty();
        for (plan, key, prs) in asks {
            let project = self.plans[&plan].plan.project.clone();
            self.plans.get_mut(&plan).expect("plan").approvals.insert(
                key.clone(),
                Approval {
                    prs: prs.clone(),
                    state: ApprovalState::Filling,
                },
            );
            self.effects.push(Effect::Job(Job::FillPrs {
                alert_key: key,
                project,
                prs,
            }));
        }
        changed
    }

    /// Owner ruling 2026-12-21: a train's `request_push` raises the same green-light approval
    /// as the end-of-plan flow, for its own branch. One request at a time per branch.
    pub(super) fn request_push(&mut self, plan: PlanId, step: &str, reason: String) -> bool {
        let ps = &self.plans[&plan];
        let Some(st) = ps.steps.get(step) else {
            return false;
        };
        let Some(req) = st.req.clone() else {
            return false;
        };
        let busy = ps.approvals.values().any(|a| {
            !matches!(a.state, ApprovalState::Opened | ApprovalState::Declined)
                && a.prs.iter().any(|p| p.branch == req.branch)
        });
        if busy {
            return false;
        }
        let def = ps.plan.steps.iter().find(|d| d.id == step).expect("step");
        let n = ps
            .approvals
            .keys()
            .filter(|k| k.starts_with(&format!("{REQUEST_KEY}{}:{step}:", plan.0)))
            .count();
        let key = format!("{REQUEST_KEY}{}:{step}:{}", plan.0, n + 1);
        let reason: String = reason.trim().chars().take(PR_SUMMARY_CHARS).collect();
        let mut body = neutralize_mentions(&format!(
            "{}\n\nRequested by the agent before the step finished: {reason}",
            def.detail.trim()
        ));
        body.push_str("\n\n");
        body.push_str(PR_FOOTER);
        let open_pr = pushed(&ps.approvals)
            .remove(&req.branch)
            .map(|p| p.1)
            .unwrap_or_default();
        let prs = vec![PrSpec {
            branch: req.branch.clone(),
            base: req.base.clone(),
            title: neutralize_mentions(&format!("{}: {}", ps.plan.project, def.title)),
            body,
            commits: Vec::new(),
            diffstat: String::new(),
            head: String::new(),
            push_url: String::new(),
            open_pr,
        }];
        let project = ps.plan.project.clone();
        self.plans.get_mut(&plan).expect("plan").approvals.insert(
            key.clone(),
            Approval {
                prs: prs.clone(),
                state: ApprovalState::Filling,
            },
        );
        self.effects.push(Effect::Job(Job::FillPrs {
            alert_key: key,
            project,
            prs,
        }));
        true
    }

    /// Tells a train that asked through `request_push` what the owner decided.
    fn tell_requester(&mut self, key: &str, text: String) {
        let Some(rest) = key.strip_prefix(REQUEST_KEY) else {
            return;
        };
        let mut parts = rest.splitn(3, ':');
        let (Some(plan), Some(step)) = (parts.next(), parts.next()) else {
            return;
        };
        let Some(train) = plan
            .parse()
            .ok()
            .and_then(|p| self.plans.get(&PlanId(p)))
            .and_then(|ps| ps.steps.get(step))
            .and_then(|st| st.train)
        else {
            return;
        };
        if self.drives(train) && self.active_step(train).is_some() {
            self.enqueue(train, text, false, self.now);
        }
    }

    fn approval(&self, key: &str, state: ApprovalState) -> Option<PlanId> {
        self.plans.iter().find_map(|(id, ps)| {
            ps.approvals
                .get(key)
                .is_some_and(|a| a.state == state)
                .then_some(*id)
        })
    }

    fn approval_mut(&mut self, plan: PlanId, key: &str) -> &mut Approval {
        self.plans
            .get_mut(&plan)
            .and_then(|p| p.approvals.get_mut(key))
            .expect("approval")
    }

    /// The orchestrator only adds commits and a diffstat: the branches and bases
    /// that get pushed are the ones the engine asked for.
    pub(super) fn prs_filled(&mut self, key: &str, filled: Vec<PrSpec>) -> bool {
        let Some(plan) = self.approval(key, ApprovalState::Filling) else {
            return false;
        };
        let asked = &self.plans[&plan].approvals[key].prs;
        let same = asked.len() == filled.len()
            && asked
                .iter()
                .zip(&filled)
                .all(|(a, f)| a.branch == f.branch && a.base == f.base);
        if !same {
            return false;
        }
        let prs: Vec<PrSpec> = asked
            .iter()
            .zip(filled)
            .map(|(a, f)| PrSpec {
                commits: f.commits,
                diffstat: f.diffstat,
                head: f.head,
                push_url: f.push_url,
                ..a.clone()
            })
            .collect();
        // A branch whose open PR already holds this very commit has nothing to push.
        let pushed = pushed(&self.plans[&plan].approvals);
        let prs: Vec<PrSpec> = prs
            .into_iter()
            .filter(|p| {
                !pushed
                    .get(&p.branch)
                    .is_some_and(|(heads, _)| heads.contains(&p.head))
            })
            .collect();
        if prs.is_empty() {
            let urls: Vec<String> = asked_open_prs(&self.plans[&plan].approvals[key]);
            self.approval_mut(plan, key).state = ApprovalState::Opened;
            let mut text =
                "pelhaim: nothing new to push; your branch is already pushed as it is.".to_string();
            // A stack opened before schema 4 came back without its PR's address.
            if !urls.is_empty() {
                text.push_str(&format!(" Its pull request: {}", urls.join(" ")));
            }
            self.tell_requester(key, text);
            return true;
        }
        let approval = self.approval_mut(plan, key);
        approval.prs = prs.clone();
        approval.state = ApprovalState::Raised;
        let alert = self.plan_alert(
            plan,
            AlertId(key.to_string()),
            None,
            AlertKind::GitApproval { prs },
            true,
        );
        self.raise(alert);
        true
    }

    /// The station carries on unverified until the owner retries the check.
    pub(super) fn refs_check_failed(&mut self, station: StationId, reason: &str) -> bool {
        let Some(plan) = self.checked_step(station).map(|(plan, _)| plan) else {
            return false;
        };
        self.raise_failure(
            RetryableJob::VerifyRefs { station }.alert_id(),
            None,
            self.project_line(plan),
            format!("verify refs failed: {reason}. Retry to try again."),
            self.now,
        );
        true
    }

    /// The approval waits, unraised, until the owner retries the fill.
    pub(super) fn prs_fill_failed(&mut self, key: &str, reason: &str) -> bool {
        let Some(plan) = self.approval(key, ApprovalState::Filling) else {
            return false;
        };
        self.approval_mut(plan, key).state = ApprovalState::FillFailed;
        self.raise_failure(
            RetryableJob::FillPrs {
                alert_key: key.to_string(),
            }
            .alert_id(),
            None,
            self.project_line(plan),
            format!("fill pull requests failed: {reason}. Retry to try again."),
            self.now,
        );
        true
    }

    /// `Command::RetryJob`: the Failure goes and its job runs again; a stale alert (its
    /// approval or snapshot gone) is left as it is.
    pub(super) fn retry_job(&mut self, alert: &AlertId) -> bool {
        let job = match RetryableJob::from_alert(alert) {
            Some(RetryableJob::FillPrs { alert_key }) => {
                let Some(plan) = self.approval(&alert_key, ApprovalState::FillFailed) else {
                    return false;
                };
                let approval = self.approval_mut(plan, &alert_key);
                approval.state = ApprovalState::Filling;
                let prs = approval.prs.clone();
                Job::FillPrs {
                    alert_key,
                    project: self.plans[&plan].plan.project.clone(),
                    prs,
                }
            }
            Some(RetryableJob::VerifyRefs { station }) => {
                let Some((plan, Some(before))) = self
                    .checked_step(station)
                    .map(|(plan, st)| (plan, st.refs.clone()))
                else {
                    return false;
                };
                Job::VerifyRefs {
                    station,
                    project: self.plans[&plan].plan.project.clone(),
                    before,
                }
            }
            Some(RetryableJob::Conversations) => {
                if !self.alerts.iter().any(|a| &a.id == alert && a.is_open()) {
                    return false;
                }
                Job::RetryConversations
            }
            None => return false,
        };
        self.expire_where(|a| &a.id == alert);
        self.effects.push(Effect::Job(job));
        true
    }

    /// Review Focus 4: only `[0]` (approve) or `[1]` (decline) on a raised approval, so a
    /// push job is emitted once per answer the engine accepts, and the first answer wins.
    pub(super) fn git_answer(&self, alert: &AlertId, choice: &Choice) -> Option<GitAnswer> {
        self.approval(&alert.0, ApprovalState::Raised)?;
        match choice {
            Choice::Options(o) if o.as_slice() == [0] => Some(GitAnswer::Approve),
            Choice::Options(o) if o.as_slice() == [1] => Some(GitAnswer::Decline),
            _ => None,
        }
    }

    /// Nothing is pushed and the branches stay local; the stack is never asked for again.
    pub(super) fn apply_git_decline(&mut self, alert: &AlertId, origin: Origin, at: Ts) {
        let Some(plan) = self.approval(&alert.0, ApprovalState::Raised) else {
            return;
        };
        let project = self.plans[&plan].plan.project.clone();
        self.tell_requester(
            &alert.0,
            "pelhaim: the owner declined your push request. Nothing was pushed; carry on without it.".into(),
        );
        let approval = self.approval_mut(plan, &alert.0);
        approval.state = ApprovalState::Declined;
        let branches: Vec<String> = approval.prs.iter().map(|p| p.branch.clone()).collect();
        let row = DecisionRow {
            project,
            title: truncate_chars(
                &format!("Declined PRs: {}", branches.join(", ")),
                DECISION_TITLE_CHARS,
            ),
            why: format!("nothing pushed; {} branch(es) kept local", branches.len()),
            who: Who::Owner,
            origin,
            source_alert: Some(alert.clone()),
            at,
            plan_step: None,
            train: None,
        };
        self.decide(row, alert);
    }

    pub(super) fn apply_git_approval(&mut self, alert: &AlertId, origin: Origin, at: Ts) {
        let Some(plan) = self.approval(&alert.0, ApprovalState::Raised) else {
            return;
        };
        let project = self.plans[&plan].plan.project.clone();
        let approval = self.approval_mut(plan, &alert.0);
        approval.state = ApprovalState::Pushing;
        let prs = approval.prs.clone();
        let branches: Vec<&str> = prs.iter().map(|p| p.branch.as_str()).collect();
        let bases: Vec<&str> = prs.iter().map(|p| p.base.as_str()).collect();
        let row = DecisionRow {
            project: project.clone(),
            title: truncate_chars(
                &format!("Approved PRs: {}", branches.join(", ")),
                DECISION_TITLE_CHARS,
            ),
            why: format!(
                "push and open {} pull request(s) onto {}",
                prs.len(),
                bases.join(", ")
            ),
            who: Who::Owner,
            origin,
            source_alert: Some(alert.clone()),
            at,
            plan_step: None,
            train: None,
        };
        self.effects.push(Effect::Job(Job::PushAndOpenPrs {
            alert: alert.clone(),
            project,
            prs,
        }));
        self.decide(row, alert);
    }

    pub(super) fn prs_opened(&mut self, alert: &AlertId, urls: Vec<String>) -> bool {
        let Some(plan) = self.approval(&alert.0, ApprovalState::Pushing) else {
            return false;
        };
        let approval = self.approval_mut(plan, &alert.0);
        approval.state = ApprovalState::Opened;
        for (p, url) in approval.prs.iter_mut().zip(&urls) {
            p.open_pr = url.clone();
        }
        let rows: Vec<PushedHead> = approval
            .prs
            .iter()
            .map(|p| PushedHead {
                plan,
                alert_key: alert.0.clone(),
                branch: p.branch.clone(),
                head: p.head.clone(),
                push_url: p.push_url.clone(),
                pr_url: p.open_pr.clone(),
            })
            .collect();
        let now = self.now;
        self.effects.extend(
            rows.into_iter()
                .map(|r| Effect::Persist(OwnerEvent::BranchPushed(r), now)),
        );
        self.tell_requester(
            &alert.0,
            format!(
                "pelhaim: the owner approved your push request. Pushed, and opened: {}",
                urls.join(" ")
            ),
        );
        let summary = format!("Pull requests opened:\n{}", urls.join("\n"));
        let result = self.plan_alert(
            plan,
            AlertId(format!("prs-opened:{}", alert.0)),
            None,
            AlertKind::Result { summary },
            false,
        );
        self.raise(result);
        true
    }

    /// Review Focus 5 and finding D (2026-12-21): the details are filled again from what the
    /// branches hold now, and the approval comes back to the tray with them, answerable;
    /// nothing is retried until the owner approves once more.
    pub(super) fn push_failed(&mut self, alert: &AlertId, reason: &str) -> bool {
        let Some(plan) = self.approval(&alert.0, ApprovalState::Pushing) else {
            return false;
        };
        let approval = self.approval_mut(plan, &alert.0);
        approval.state = ApprovalState::Filling;
        let prs = approval.prs.clone();
        self.expire_where(|a| &a.id == alert);
        self.tray.insert(alert.clone());
        self.effects.push(Effect::Job(Job::FillPrs {
            alert_key: alert.0.clone(),
            project: self.plans[&plan].plan.project.clone(),
            prs,
        }));
        let first = truncate_chars(
            &sanitize_line(reason.lines().next().unwrap_or_default()),
            PUSH_REASON_CHARS,
        );
        self.raise_failure(
            AlertId(format!("push-failed:{}", alert.0)),
            None,
            self.project_line(plan),
            format!(
                "Push or pull request failed: {first}. Approve the pull request again to retry."
            ),
            self.now,
        );
        true
    }

    /// `None` is `InvalidChoice`: the conflict was already retried or the station moved on.
    pub(super) fn conflict_answer(
        &self,
        station: StationId,
        choice: &Choice,
    ) -> Option<(String, ConflictAnswer)> {
        let (plan, step) = self.step_of_station(station, StationStatus::Failed)?;
        let path = self.plans[&plan].steps[&step].conflict.clone()?;
        match choice {
            Choice::Options(o) if o.as_slice() == [0] => {
                Some(("Retry merge".into(), ConflictAnswer::RetryMerge))
            }
            Choice::Options(o) if o.as_slice() == [1] => Some((
                "Open worktree in terminal".into(),
                ConflictAnswer::OpenTerminal(path),
            )),
            _ => None,
        }
    }
}

fn pr_body(detail: &str, st: &super::plans::StepState, acceptance: &[Check]) -> String {
    let mut body = detail.trim().to_string();
    if let Some(c) = &st.completion {
        let summary = c.summary.trim();
        body.push_str("\n\nSummary: ");
        if summary.chars().count() > PR_SUMMARY_CHARS {
            body.extend(summary.chars().take(PR_SUMMARY_CHARS));
            body.push_str(TRUNCATED);
        } else {
            body.push_str(summary);
        }
    }
    body.push_str("\n\nChecks:");
    let mut any = false;
    for r in &st.checks {
        body.push_str(&format!("\n- `{}`: passed", r.argv.join(" ")));
        any = true;
    }
    for c in acceptance {
        if let Check::Manual { text } = c {
            body.push_str(&format!("\n- manual: {text} (signed off by the owner)"));
            any = true;
        }
    }
    if !any {
        body.push_str("\n- none");
    }
    // Planner and agent text alike: nobody is notified by words the owner did not write.
    let mut body = neutralize_mentions(&body);
    body.push_str("\n\n");
    body.push_str(PR_FOOTER);
    body
}
