use super::done::{ConflictAnswer, GitAnswer, SignoffAnswer};
use super::launched::ParkAnswer;
use super::plans::ReviewAnswer;
use super::{
    AlertEvent, Answer, AnswerOutcome, Choice, Command, Effect, Engine, LogError, OwnerEvent,
};
use crate::event::{Question, Ts};
use crate::ids::{AlertId, DecisionId, PlanId, SessionKey, StationId, TrainId};
use crate::model::{
    Alert, AlertKind, AlertState, AnsweredBy, AssignTarget, Decision, LineKey, Origin, Who,
};
use crate::orch::Job;
use crate::text::{sanitize_line, truncate_chars};

pub(super) const QUESTION_TITLE_CHARS: usize = 60;
const TYPED_ANSWER_CHARS: usize = 120;
/// §7.6: a bold one-line title.
pub(super) const DECISION_TITLE_CHARS: usize = 160;

enum AfterAnswer {
    Assign(SessionKey, AssignTarget),
    Review(PlanId, ReviewAnswer),
    /// A launched train's question: the answer goes to the train and is logged (§8.5 rule 2).
    Answered(TrainId, String),
    Send(TrainId, String),
    Permit {
        train: TrainId,
        request_id: String,
        allow: bool,
        always: Option<String>,
    },
    MarkComplete(TrainId),
    Park(Option<TrainId>, DecisionId, ParkAnswer),
    Signoff(StationId, SignoffAnswer),
    /// The one place a push/PR job is emitted (§10.1).
    ApprovePush,
    DeclinePush,
    ConfirmRetry(StationId),
    RetryMerge(StationId),
}

fn typed(text: &str) -> String {
    truncate_chars(&sanitize_line(text), TYPED_ANSWER_CHARS)
}

impl Engine {
    pub(super) fn on_command(&mut self, c: Command) -> bool {
        match c {
            Command::Assign {
                session,
                target,
                at,
            } => {
                self.effects.push(Effect::Persist(
                    OwnerEvent::Assigned {
                        session: session.clone(),
                        target: target.clone(),
                    },
                    at,
                ));
                self.answer_assign_alert(&session, &target, at);
                self.assign(session, target, at);
                true
            }
            Command::Dismiss { alert, at } => self.dismiss(alert, at),
            Command::Reopen { alert, at } => self.reopen(alert, at),
            Command::LogDecision { alert, project, at } => {
                if let Err(e) = self.log_decision(&alert, project, at) {
                    let source = self.alerts.iter().find(|a| a.id == alert);
                    let (train, line) =
                        source.map_or((None, LineKey::Unsorted), |a| (a.train, a.line.clone()));
                    self.raise_failure(
                        AlertId(format!("log-error:{}", alert.0)),
                        train,
                        line,
                        format!("Decision not logged: {e}"),
                        at,
                    );
                }
                true
            }
            Command::ExportPending => {
                // F19: `write = "off"` never writes, not even on request.
                if self.cfg.decision_log_write {
                    for d in self.decisions.iter().filter(|d| !d.written_to_md) {
                        self.effects.push(Effect::ExportDecision(d.clone()));
                    }
                }
                false
            }
            Command::PauseKeepAwake { until } => {
                self.pause_keep_awake(until);
                true
            }
            c => self.on_plan_command(c),
        }
    }

    /// Applies to the session's train and, for a project, to its untagged
    /// subagents that start at or after `at` (see `parent_assignment_for`).
    fn assign(&mut self, session: SessionKey, target: AssignTarget, at: Ts) {
        self.assignments.insert(session.clone(), (target, at));
        let Some(&id) = self.by_key.get(&session) else {
            return;
        };
        self.resolve(&session);
        let children: Vec<SessionKey> = self
            .trains
            .values()
            .filter(|t| t.parent == Some(id))
            .map(|t| t.session.clone())
            .collect();
        for c in children {
            self.resolve(&c);
        }
    }

    /// F40: `Command::Assign` also answers the session's open Assign alert.
    fn answer_assign_alert(&mut self, session: &SessionKey, target: &AssignTarget, at: Ts) {
        let aid = AlertId(format!("assign:{}", session.0));
        let fallback = self.target_name(target);
        let Some(a) = self.alerts.iter_mut().find(|a| a.id == aid && a.is_open()) else {
            return;
        };
        let answer = match &a.kind {
            AlertKind::AssignProject { options, .. } => options
                .iter()
                .find(|o| &o.target == target)
                .map_or(fallback, |o| o.label.clone()),
            _ => fallback,
        };
        a.state = AlertState::Answered {
            answer,
            by: AnsweredBy::Local,
            at,
        };
        let a = a.clone();
        self.effects.push(Effect::Alert(AlertEvent::Answered(a)));
    }

    fn target_name(&self, target: &AssignTarget) -> String {
        match target {
            AssignTarget::Dispatch => "DISPATCH".into(),
            AssignTarget::Project(slug) => self
                .cfg
                .projects
                .iter()
                .find(|p| &p.slug == slug)
                .map_or_else(|| slug.clone(), |p| p.name.clone()),
        }
    }

    fn dismiss(&mut self, id: AlertId, at: Ts) -> bool {
        let Some(a) = self
            .alerts
            .iter_mut()
            .find(|a| a.id == id && a.state == AlertState::Open)
        else {
            return false;
        };
        a.state = AlertState::Tray;
        self.tray.insert(id.clone());
        self.effects.push(Effect::Persist(
            OwnerEvent::Dismissed { alert: id.clone() },
            at,
        ));
        self.effects.push(Effect::Alert(AlertEvent::Dismissed(id)));
        true
    }

    fn reopen(&mut self, id: AlertId, at: Ts) -> bool {
        let Some(a) = self
            .alerts
            .iter_mut()
            .find(|a| a.id == id && a.state == AlertState::Tray)
        else {
            return false;
        };
        a.state = AlertState::Open;
        let a = a.clone();
        self.tray.remove(&id);
        self.effects
            .push(Effect::Persist(OwnerEvent::Reopened { alert: id }, at));
        self.effects.push(Effect::Alert(AlertEvent::Updated(a)));
        true
    }

    pub(super) fn answer_alert(&mut self, a: Answer, now: Ts) -> AnswerOutcome {
        let Some(idx) = self.alerts.iter().position(|x| x.id == a.alert_id) else {
            return AnswerOutcome::UnknownAlert;
        };
        let alert = &self.alerts[idx];
        if let AlertState::Answered { by, at, .. } = &alert.state {
            return AnswerOutcome::AlreadyAnswered {
                by: by.clone(),
                at: *at,
            };
        }
        if !alert.answerable {
            return AnswerOutcome::NotAnswerable;
        }
        if matches!(a.origin, Origin::Remote { .. }) && !alert.kind.remote_answerable() {
            return AnswerOutcome::ViewOnlyFromRemote;
        }
        let (answer, after) = match (&alert.kind, &a.choice) {
            (
                AlertKind::AssignProject {
                    session, options, ..
                },
                Choice::Options(picked),
            ) => match picked.as_slice() {
                [i] if *i < options.len() => (
                    options[*i].label.clone(),
                    AfterAnswer::Assign(session.clone(), options[*i].target.clone()),
                ),
                _ => return AnswerOutcome::InvalidChoice,
            },
            (AlertKind::AssignProject { .. }, Choice::Text(_)) => {
                return AnswerOutcome::InvalidChoice;
            }
            // Only a launched train's question is answerable here.
            (AlertKind::Question { questions }, choice) => {
                match (question_answer(questions, choice), alert.train) {
                    (Some(text), Some(train)) => (text.clone(), AfterAnswer::Answered(train, text)),
                    _ => return AnswerOutcome::InvalidChoice,
                }
            }
            (
                AlertKind::Permission {
                    tool, request_id, ..
                },
                Choice::Options(picked),
            ) => {
                let Some(train) = alert.train else {
                    return AnswerOutcome::InvalidChoice;
                };
                let (label, allow, always) = match picked.as_slice() {
                    [0] => ("Yes", true, None),
                    [1] => ("No", false, None),
                    [2] => ("Always for this train", true, Some(tool.clone())),
                    _ => return AnswerOutcome::InvalidChoice,
                };
                let after = AfterAnswer::Permit {
                    train,
                    request_id: request_id.clone(),
                    allow,
                    always,
                };
                (label.to_string(), after)
            }
            (AlertKind::Permission { .. }, Choice::Text(_)) => {
                return AnswerOutcome::InvalidChoice;
            }
            (AlertKind::Stopped { can_send, .. }, choice) => match (choice, alert.train) {
                (Choice::Options(o), Some(train))
                    if o.as_slice() == [0] && self.active_step(train).is_some() =>
                {
                    ("Mark complete".into(), AfterAnswer::MarkComplete(train))
                }
                (Choice::Text(t), Some(train))
                    if *can_send
                        && !t.trim().is_empty()
                        && self.drives(train)
                        && !self.station_failed(train) =>
                {
                    (typed(t), AfterAnswer::Send(train, t.clone()))
                }
                _ => return AnswerOutcome::InvalidChoice,
            },
            (AlertKind::ParkedDefault { decision, .. }, choice) => match choice {
                Choice::Options(o) if o.as_slice() == [0] => (
                    "Confirm default".into(),
                    AfterAnswer::Park(alert.train, *decision, ParkAnswer::Confirm),
                ),
                Choice::Text(t) if !t.trim().is_empty() => (
                    typed(t),
                    AfterAnswer::Park(alert.train, *decision, ParkAnswer::Override(t.clone())),
                ),
                _ => return AnswerOutcome::InvalidChoice,
            },
            (
                AlertKind::PlanReview {
                    plan,
                    revision,
                    errors,
                },
                choice,
            ) => match self.review_answer(*plan, *revision, errors, choice) {
                Some((label, act)) => (label, AfterAnswer::Review(*plan, act)),
                None => return AnswerOutcome::InvalidChoice,
            },
            (
                AlertKind::Signoff {
                    station, attempt, ..
                },
                choice,
            ) => match self.signoff_answer(*station, *attempt, choice) {
                Some((label, act)) => (label, AfterAnswer::Signoff(*station, act)),
                None => return AnswerOutcome::InvalidChoice,
            },
            (AlertKind::GitApproval { .. }, choice) => match self.git_answer(&a.alert_id, choice) {
                Some(GitAnswer::Approve) => ("Approve".into(), AfterAnswer::ApprovePush),
                Some(GitAnswer::Decline) => ("Decline".into(), AfterAnswer::DeclinePush),
                None => return AnswerOutcome::InvalidChoice,
            },
            (AlertKind::ConfirmRetry { station, .. }, Choice::Options(o))
                if o.as_slice() == [0] && self.retryable(*station).is_some() =>
            {
                ("Retry".into(), AfterAnswer::ConfirmRetry(*station))
            }
            (AlertKind::ConfirmRetry { .. }, _) => return AnswerOutcome::InvalidChoice,
            (AlertKind::MergeConflict { station, .. }, choice) => {
                let station = *station;
                match self.conflict_answer(station, choice) {
                    Some((label, ConflictAnswer::RetryMerge)) => {
                        (label, AfterAnswer::RetryMerge(station))
                    }
                    // Opening a terminal decides nothing: the conflict stays open.
                    Some((_, ConflictAnswer::OpenTerminal(cwd))) => {
                        self.effects.push(Effect::Job(Job::OpenTerminal { cwd }));
                        return AnswerOutcome::Accepted;
                    }
                    None => return AnswerOutcome::InvalidChoice,
                }
            }
            _ => return AnswerOutcome::NotAnswerable,
        };
        let alert_id = a.alert_id.clone();
        self.effects.push(Effect::Persist(
            OwnerEvent::Answered {
                alert: a.alert_id,
                choice: a.choice,
                origin: a.origin.clone(),
            },
            now,
        ));
        if let AfterAnswer::Assign(session, target) = &after {
            self.effects.push(Effect::Persist(
                OwnerEvent::Assigned {
                    session: session.clone(),
                    target: target.clone(),
                },
                now,
            ));
        }
        let alert = &mut self.alerts[idx];
        alert.state = AlertState::Answered {
            answer,
            by: a.origin.clone().into(),
            at: now,
        };
        let alert = alert.clone();
        self.effects
            .push(Effect::Alert(AlertEvent::Answered(alert)));
        match after {
            AfterAnswer::Assign(session, target) => self.assign(session, target, now),
            AfterAnswer::Review(plan, act) => {
                self.apply_review(plan, act, &alert_id, a.origin, now)
            }
            AfterAnswer::Answered(train, text) => {
                if self.drives(train) {
                    self.send(train, text);
                }
                // A launched train is always on its project's line, so a project is known.
                let _ = self.log_decision_as(&alert_id, None, now, a.origin);
            }
            AfterAnswer::Send(train, text) => {
                self.send(train, text);
            }
            AfterAnswer::Permit {
                train,
                request_id,
                allow,
                always,
            } => self.answer_permission(train, &alert_id, request_id, allow, always),
            AfterAnswer::MarkComplete(train) => {
                self.step_complete(train, "Marked complete by the owner".into(), None, true);
            }
            AfterAnswer::Park(train, decision, act) => {
                self.answer_park(train, decision, act, &alert_id, a.origin, now)
            }
            AfterAnswer::Signoff(station, act) => {
                self.apply_signoff(station, act, &alert_id, a.origin, now)
            }
            AfterAnswer::ApprovePush => self.apply_git_approval(&alert_id, a.origin, now),
            AfterAnswer::DeclinePush => self.apply_git_decline(&alert_id, a.origin, now),
            AfterAnswer::ConfirmRetry(station) => {
                self.confirm_retry(station, now);
            }
            AfterAnswer::RetryMerge(station) => {
                self.retry_station(station, now);
            }
        }
        AnswerOutcome::Accepted
    }

    fn log_decision(
        &mut self,
        alert_id: &AlertId,
        project: Option<String>,
        at: Ts,
    ) -> Result<(), LogError> {
        self.log_decision_as(alert_id, project, at, Origin::Local)
    }

    fn log_decision_as(
        &mut self,
        alert_id: &AlertId,
        project: Option<String>,
        at: Ts,
        origin: Origin,
    ) -> Result<(), LogError> {
        let idx = self
            .alerts
            .iter()
            .position(|a| &a.id == alert_id)
            .ok_or(LogError::UnknownAlert)?;
        let a = &self.alerts[idx];
        let AlertState::Answered { answer, .. } = &a.state else {
            return Err(LogError::NotAnswered);
        };
        // Logging the same answer twice would duplicate the entry in the owner's log.
        // Re-derived alerts lose `decision` across a restart, so restored decisions
        // are checked by source alert as well.
        if a.decision.is_some()
            || self
                .decisions
                .iter()
                .any(|d| d.source_alert.as_ref() == Some(alert_id))
        {
            return Ok(());
        }
        let project = match project {
            Some(p) => p,
            None => match self.alert_line(a) {
                LineKey::Project(slug) => slug.clone(),
                LineKey::Dispatch | LineKey::Unsorted => return Err(LogError::NeedsProject),
            },
        };
        let (title, why) = match &a.kind {
            AlertKind::Question { questions } => {
                let head = questions.first().map_or_else(String::new, |q| {
                    if q.header.is_empty() {
                        truncate_chars(&q.question, QUESTION_TITLE_CHARS)
                    } else {
                        q.header.clone()
                    }
                });
                let why = questions
                    .iter()
                    .map(|q| q.question.as_str())
                    .collect::<Vec<_>>()
                    .join("; ");
                (
                    truncate_chars(&format!("{head}: {answer}"), DECISION_TITLE_CHARS),
                    why,
                )
            }
            AlertKind::AssignProject { session, .. } => {
                let target = self
                    .assignments
                    .get(session)
                    .map_or_else(|| answer.clone(), |(t, _)| self.target_name(t));
                let short: String = session.session_id().chars().take(8).collect();
                (
                    format!("Session {short} assigned to {target}"),
                    "Untagged session placed by the owner".to_string(),
                )
            }
            _ => return Err(LogError::NotAnswered),
        };
        let id = self.record_decision(DecisionRow {
            project,
            title,
            why,
            who: Who::Owner,
            origin,
            source_alert: Some(alert_id.clone()),
            at,
            plan_step: None,
            train: None,
        });
        let alert = &mut self.alerts[idx];
        alert.decision = Some(id);
        let alert = alert.clone();
        self.effects.push(Effect::Alert(AlertEvent::Updated(alert)));
        Ok(())
    }

    /// Stores, persists and (when writing is on) exports one decision row.
    pub(super) fn record_decision(&mut self, row: DecisionRow) -> DecisionId {
        let project_name = (!self.configured(&row.project)).then(|| {
            self.auto_lines
                .get(&row.project)
                .cloned()
                .unwrap_or_else(|| row.project.clone())
        });
        let id = DecisionId(self.decisions.iter().map(|d| d.id.0).max().unwrap_or(0) + 1);
        let train = row.train.or_else(|| {
            let alert = row.source_alert.as_ref()?;
            self.alerts.iter().find(|a| &a.id == alert)?.train
        });
        let plan_step = row.plan_step.or_else(|| self.plan_step_of_train(train?));
        let session = train
            .and_then(|t| self.trains.get(&t))
            .map(|t| t.session.clone());
        let decision = Decision {
            id,
            project: row.project,
            date: row.at.with_timezone(&self.cfg.local_offset).date_naive(),
            title: row.title,
            why: row.why,
            who: row.who,
            origin: row.origin,
            source_alert: row.source_alert,
            written_to_md: false,
            project_name,
            plan_step,
            session,
        };
        self.decisions.push(decision.clone());
        self.effects.push(Effect::Persist(
            OwnerEvent::DecisionLogged(decision.clone()),
            row.at,
        ));
        if self.cfg.decision_log_write {
            self.effects.push(Effect::ExportDecision(decision));
        }
        id
    }

    pub(super) fn decision_exported(&mut self, id: DecisionId, at: Ts) -> bool {
        let Some(d) = self
            .decisions
            .iter_mut()
            .find(|d| d.id == id && !d.written_to_md)
        else {
            return false;
        };
        d.written_to_md = true;
        self.effects
            .push(Effect::Persist(OwnerEvent::DecisionExported { id }, at));
        true
    }

    pub(super) fn decision_export_failed(&mut self, id: DecisionId, reason: String) -> bool {
        let decision = self.decisions.iter().find(|d| d.id == id);
        let line = decision
            .filter(|d| self.configured(&d.project) || self.auto_lines.contains_key(&d.project))
            .map_or(LineKey::Unsorted, |d| LineKey::Project(d.project.clone()));
        let train = decision
            .and_then(|d| d.source_alert.as_ref())
            .and_then(|s| self.alerts.iter().find(|a| &a.id == s))
            .and_then(|a| a.train);
        self.raise_failure(
            AlertId(format!("decision-failure:{}", id.0)),
            train,
            line,
            format!("Decision log not written: {reason}"),
            self.now,
        );
        true
    }

    /// One alert while it stays open, so a locked database cannot flood the tray.
    pub(super) fn store_write_failed(&mut self, kind: &str, reason: &str) -> bool {
        let id = AlertId("store-failure".into());
        if self.alerts.iter().any(|a| a.id == id && a.is_open()) {
            return false;
        }
        self.raise_failure(
            id,
            None,
            LineKey::Unsorted,
            format!("Board change not saved ({kind}): {reason}"),
            self.now,
        );
        true
    }

    /// A repeat failure replaces the earlier alert and pops up again, even if
    /// the owner had dismissed it.
    pub(super) fn raise_failure(
        &mut self,
        id: AlertId,
        train: Option<TrainId>,
        line: LineKey,
        reason: String,
        at: Ts,
    ) {
        self.alerts.retain(|a| a.id != id);
        let alert = Alert {
            id,
            train,
            line,
            kind: AlertKind::Failure { reason },
            created: at,
            state: AlertState::Open,
            answerable: false,
            decision: None,
        };
        self.alerts.push(alert.clone());
        self.effects.push(Effect::Alert(AlertEvent::Raised(alert)));
    }
}

pub(super) struct DecisionRow {
    pub project: String,
    pub title: String,
    pub why: String,
    pub who: Who,
    pub origin: Origin,
    pub source_alert: Option<AlertId>,
    pub at: Ts,
    /// `None`: taken from the source alert's train when that train runs a plan step.
    pub plan_step: Option<(PlanId, String)>,
    /// The train the decision was made for; `None`: the source alert's train.
    pub train: Option<TrainId>,
}

fn question_answer(questions: &[Question], choice: &Choice) -> Option<String> {
    let q = questions.first()?;
    match choice {
        Choice::Options(picked)
            if !picked.is_empty()
                && (picked.len() == 1 || q.multi_select)
                && picked.iter().all(|&i| i < q.options.len()) =>
        {
            let labels: Vec<&str> = picked
                .iter()
                .map(|&i| q.options[i].label.as_str())
                .collect();
            Some(labels.join(", "))
        }
        Choice::Text(text) if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    }
}
