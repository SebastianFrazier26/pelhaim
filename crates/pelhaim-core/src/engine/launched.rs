use std::collections::{BTreeSet, VecDeque};
use std::path::PathBuf;

use super::owner::{DECISION_TITLE_CHARS, DecisionRow, QUESTION_TITLE_CHARS};
use super::plans::Completion;
use super::{AlertEvent, Effect, Engine, OwnerEvent};
use crate::event::{Event, QOption, Question, Ts};
use crate::ids::{AlertId, DecisionId, PlanId, SessionKey, TrainId};
use crate::model::{AlertKind, LineKey, Origin, RuntimeRef, StationStatus, TrainState, Who};
use crate::number::format_train_number;
use crate::orch::{Job, Signal};
use crate::snapshot::QueuedMessage;
use crate::text::truncate_chars;

const PAUSED_LABEL: &str = "stopped by owner";

/// What pelhaim keeps per launched agent beyond its `Train`.
#[derive(Default)]
pub(super) struct Agent {
    /// F11: the transcript observe found, for the take-over runtime switch.
    path: Option<PathBuf>,
    /// A signal was accepted in the current turn (F43).
    signalled: bool,
    /// A turn is running: launched or sent to, and not yet ended.
    in_turn: bool,
    /// The step title, while the label reads "stopped by owner".
    paused: Option<String>,
    /// Tools the owner allowed for the rest of this train's life.
    always: BTreeSet<String>,
    asks: u32,
    /// Restored after a restart: no process exists until pelhaim launches one.
    dormant: bool,
    /// Taken over: observe saw the owner's session start a turn and not yet end it.
    owner_turn: bool,
    /// Its station is Done and the orchestrator reported its process gone.
    ended: bool,
    /// A redirect's interrupt is in flight. Its `Stopped` can land after the turn ended on
    /// its own; until it does nothing is sent, or that late `Stopped` would mark the
    /// redirect's own turn as stopped and idle.
    interrupting: bool,
    /// Owner messages held until the turn ends (or, for a redirect, until the interrupt
    /// lands): once written to the CLI they could no longer be cancelled.
    outbox: VecDeque<QueuedMessage>,
}

/// The owner's answer to a parked default.
pub(super) enum ParkAnswer {
    Confirm,
    Override(String),
}

fn observed_path(r: &RuntimeRef) -> Option<PathBuf> {
    match r {
        RuntimeRef::ObservedClaude { path, .. } | RuntimeRef::ObservedCodex { path, .. } => {
            Some(path.clone())
        }
        RuntimeRef::LaunchedClaude { .. } | RuntimeRef::LaunchedCodex { .. } => None,
    }
}

/// Points a stream event at the train's current key. Subagent and lifecycle
/// events are refused: observe is the only source of subagents (F14), and a
/// launched process ends through `Exited`.
fn set_session(e: &mut Event, to: SessionKey) -> bool {
    use Event::*;
    let slot = match e {
        FormatUntested { key, .. }
        | TitleChanged { key, .. }
        | SessionTag { key, .. }
        | PromptStarted { key, .. }
        | Milestone { key, .. }
        | ToolOpened { key, .. }
        | ToolClosed { key, .. }
        | QuestionAsked { key, .. }
        | QuestionAnswered { key, .. }
        | TurnEnded { key, .. }
        | WorkStarted { key, .. }
        | Failed { key, .. }
        | Activity { key, .. }
        | TranscriptTail { key, .. }
        | Checklist { key, .. } => key,
        SpawnRequested { parent, .. } => parent,
        _ => return false,
    };
    *slot = to;
    true
}

impl Engine {
    /// Observe events dropped because launch owns their session (§8.4).
    pub fn deduped_events(&self) -> u64 {
        self.deduped
    }

    fn agent(&mut self, train: TrainId) -> &mut Agent {
        self.agents.entry(train).or_default()
    }

    /// The train's plan step, while its station is Active.
    pub(super) fn active_step(&self, train: TrainId) -> Option<(PlanId, String)> {
        let (plan, step) = self.step_of_train(train)?;
        (self.step_status(plan, &step)? == StationStatus::Active).then_some((plan, step))
    }

    /// The state an observed or streamed event must not change: a taken-over
    /// train stays Detached, and while its station is not Active the station
    /// machine (§7.9) owns the train's state.
    pub(super) fn pinned_state(&self, id: TrainId) -> Option<TrainState> {
        let (plan, step) = self.step_of_train(id)?;
        let t = self.trains.get(&id)?;
        let active = self.step_status(plan, &step) == Some(StationStatus::Active);
        (t.state == TrainState::Detached || !active).then(|| t.state.clone())
    }

    /// Observe input for a launched session: only the discovery's path is kept.
    pub(super) fn launched_observe(&mut self, train: TrainId, e: Event) -> bool {
        if let Event::SessionDiscovered { path, .. } = e {
            self.agent(train).path = Some(path);
        } else {
            self.deduped += 1;
        }
        false
    }

    /// `Launched` / `ThreadKnown`: the train takes its real key (F11), and an
    /// observed train already made for that key is folded away.
    pub(super) fn claim_launched(&mut self, train: TrainId, key: SessionKey) -> bool {
        if !self.drives(train) || self.step_of_train(train).is_none() {
            return false;
        }
        if let Some(&dup) = self.by_key.get(&key)
            && dup != train
        {
            // Two agents reporting one session is an orchestrator bug; neither is dropped.
            if self.step_of_train(dup).is_some() {
                return false;
            }
            if let Some(path) = observed_path(&self.trains[&dup].runtime) {
                self.agent(train).path = Some(path);
            }
            let kids: Vec<TrainId> = self
                .trains
                .values()
                .filter(|t| t.parent == Some(dup))
                .map(|t| t.id)
                .collect();
            self.remove(dup, &key);
            for k in kids {
                self.train_mut(k).parent = Some(train);
            }
        }
        let old = self.trains[&train].session.clone();
        if old != key {
            self.rekey(train, &old, &key);
        }
        let id = key.session_id().to_string();
        let t = self.train_mut(train);
        t.runtime = match t.runtime {
            RuntimeRef::LaunchedCodex { .. } => RuntimeRef::LaunchedCodex {
                thread_id: Some(id),
            },
            _ => RuntimeRef::LaunchedClaude { session_id: id },
        };
        self.launched.retain(|_, t| *t != train);
        self.launched.insert(key.clone(), train);
        self.record_session(train, key);
        true
    }

    pub(super) fn agent_restored(&mut self, train: TrainId) {
        self.agent(train).dormant = true;
    }

    /// Owner 2026-12-21: a Done station's agent is stopped rather than left running until
    /// pelhaim quits. A restored train never had a process here, and a taken-over one's
    /// was shut down at take-over.
    pub(super) fn end_process(&mut self, train: Option<TrainId>) {
        let Some(t) = train.filter(|&t| self.drives(t)) else {
            return;
        };
        if self.agents.get(&t).is_some_and(|a| a.dormant || a.ended) {
            return;
        }
        self.effects.push(Effect::Job(Job::EndProcess { train: t }));
    }

    /// pelhaim runs no process for the train: never launched, restored, or ended.
    pub(super) fn process_gone(&self, train: TrainId) -> bool {
        self.agents.get(&train).is_none_or(|a| a.dormant || a.ended)
    }

    pub(super) fn process_ended(&mut self, train: TrainId) -> bool {
        if !self.trains.contains_key(&train) {
            return false;
        }
        let a = self.agent(train);
        a.ended = true;
        a.interrupting = false;
        true
    }

    pub(super) fn agent_reclaimed(&mut self, train: TrainId) {
        self.agent(train).owner_turn = false;
    }

    /// Owner 2026-12-21: a taken-over train shows Detached whatever its session does, so
    /// keep-awake follows the session through this instead of the train's state.
    pub(super) fn note_owner_turn(&mut self, train: TrainId, unpinned: &TrainState) {
        let working = match unpinned {
            TrainState::Working | TrainState::ProbablyWaiting => true,
            TrainState::Detached => return,
            _ => false,
        };
        self.agent(train).owner_turn = working;
    }

    pub(super) fn owner_working(&self, train: TrainId) -> bool {
        self.agents.get(&train).is_some_and(|a| a.owner_turn)
    }

    /// A launch (first or retried) starts a fresh turn.
    pub(super) fn agent_relaunched(&mut self, train: TrainId) {
        let a = self.agent(train);
        a.in_turn = true;
        a.signalled = false;
        a.dormant = false;
        a.ended = false;
        a.interrupting = false;
        if let Some(label) = a.paused.take() {
            self.train_mut(train).label = label;
        }
    }

    pub(super) fn train_event(&mut self, train: TrainId, mut e: Event) -> bool {
        if !self.drives(train) {
            return false;
        }
        // §8.2.3: an error event fails the station like a non-zero exit.
        if let Event::Failed { reason, .. } = &e {
            return match self.active_step(train) {
                Some((plan, step)) => {
                    self.fail_step(plan, &step, reason.clone(), self.now);
                    true
                }
                None => false,
            };
        }
        let key = self.trains[&train].session.clone();
        set_session(&mut e, key) && self.fold_event(e)
    }

    /// A redirect goes ahead of plain messages and interrupts a running turn; anything
    /// else waits its turn. An idle train is sent the front message at once.
    pub(super) fn enqueue(&mut self, train: TrainId, text: String, redirect: bool, at: Ts) {
        self.next_msg += 1;
        let msg = QueuedMessage {
            id: self.next_msg,
            train,
            text,
            at,
            redirect,
        };
        let a = self.agent(train);
        if redirect {
            let pos = a.outbox.iter().take_while(|m| m.redirect).count();
            a.outbox.insert(pos, msg);
        } else {
            a.outbox.push_back(msg);
        }
        if a.in_turn && !a.dormant {
            if redirect && !a.interrupting {
                a.interrupting = true;
                self.effects.push(Effect::Job(Job::Stop { train }));
            }
        } else {
            self.flush_outbox(train);
        }
    }

    pub(super) fn cancel_queued(&mut self, train: TrainId, id: u64) -> bool {
        let Some(a) = self.agents.get_mut(&train) else {
            return false;
        };
        let before = a.outbox.len();
        a.outbox.retain(|m| m.id != id);
        a.outbox.len() != before
    }

    /// Sends the front queued message, if the train can take it now.
    fn flush_outbox(&mut self, train: TrainId) -> bool {
        if !self.drives(train) || self.station_failed(train) {
            return false;
        }
        let Some((text, redirect)) = self
            .agents
            .get(&train)
            .filter(|a| !a.interrupting)
            .and_then(|a| a.outbox.front())
            .map(|m| (m.text.clone(), m.redirect))
        else {
            return false;
        };
        // Popped only once sent: a message the train cannot take stays queued, visible
        // and cancellable, instead of vanishing.
        let sent = self.send_as(train, text, redirect);
        if sent {
            self.agent(train).outbox.pop_front();
            // Its turn's "stopped without declaring the step complete" is answered by this.
            self.expire_where(|a| {
                a.train == Some(train) && a.is_open() && matches!(a.kind, AlertKind::Stopped { .. })
            });
        }
        sent
    }

    /// The owner's Stop. Like a redirect's interrupt, one sent during a turn is waited for:
    /// if the turn ends on its own first, nothing queued goes out until its `Stopped`.
    pub(super) fn stop_train(&mut self, train: TrainId) {
        let a = self.agent(train);
        if a.in_turn && !a.dormant {
            a.interrupting = true;
        }
        self.effects.push(Effect::Job(Job::Stop { train }));
    }

    pub(super) fn queued_messages(&self) -> Vec<QueuedMessage> {
        self.agents
            .values()
            .flat_map(|a| a.outbox.iter().cloned())
            .collect()
    }

    /// Sends to a train pelhaim drives; the train runs again.
    pub(super) fn send(&mut self, train: TrainId, text: String) -> bool {
        self.send_as(train, text, false)
    }

    fn send_as(&mut self, train: TrainId, text: String, redirect: bool) -> bool {
        if self.agents.get(&train).is_some_and(|a| a.dormant) {
            return self.wake(train, text);
        }
        self.effects.push(Effect::Job(Job::Send {
            train,
            text,
            redirect,
        }));
        let a = self.agent(train);
        a.in_turn = true;
        let label = a.paused.take();
        let t = self.train_mut(train);
        if let Some(label) = label {
            t.label = label;
        }
        if matches!(
            t.state,
            TrainState::Idle | TrainState::Waiting(_) | TrainState::ProbablyWaiting
        ) {
            t.state = TrainState::Working;
            t.position.berthed = false;
        }
        true
    }

    /// A restored train has no process to send to: a station that is Active
    /// again (a rejected sign-off) resumes its session with the text; anything
    /// else waits for the owner's Retry.
    fn wake(&mut self, train: TrainId, text: String) -> bool {
        let Some((plan, step)) = self.active_step(train) else {
            return false;
        };
        let st = &self.plans[&plan].steps[&step];
        if st.worktree.is_none() {
            return false;
        }
        let resume = st.session.clone();
        self.launch(plan, &step, resume, Some(text));
        true
    }

    pub(super) fn on_signal(&mut self, train: TrainId, signal: Signal) -> bool {
        if !self.drives(train) {
            return false;
        }
        // F43: every signal needs an Active station, so a second completion in a turn is a no-op.
        let Some((plan, step)) = self.active_step(train) else {
            return false;
        };
        match signal {
            Signal::StepComplete {
                station,
                summary,
                notes,
            } => station == step && self.step_complete(train, summary, notes, false),
            Signal::Ask { questions } if questions.is_empty() => false,
            Signal::Ask { questions } => {
                self.signal_ask(train, questions);
                true
            }
            Signal::Park {
                question,
                default,
                why,
            } => {
                let slug = self.plans[&plan].plan.project.clone();
                if self.launch_for(&slug).is_ok_and(|p| p.park_when_blocked) {
                    self.park(train, slug, question, default, why);
                } else {
                    let q = Question {
                        header: String::new(),
                        question,
                        multi_select: false,
                        options: vec![QOption {
                            label: default,
                            description: why,
                        }],
                    };
                    self.signal_ask(train, vec![q]);
                }
                true
            }
            Signal::RequestPush { reason } => self.request_push(plan, &step, reason),
        }
    }

    fn signal_ask(&mut self, train: TrainId, questions: Vec<Question>) {
        let a = self.agent(train);
        a.asks += 1;
        a.signalled = true;
        let call = format!("signal-{}", a.asks);
        let key = self.trains[&train].session.clone();
        self.question_asked(train, &key, &call, questions, self.now);
    }

    /// §8.5 rule 1's exception: logged and raised, but the train keeps going.
    fn park(
        &mut self,
        train: TrainId,
        slug: String,
        question: String,
        default: String,
        why: String,
    ) {
        let a = self.agent(train);
        a.asks += 1;
        a.signalled = true;
        let aid = AlertId(format!(
            "park:{}:{}",
            self.trains[&train].session.0, self.agents[&train].asks
        ));
        let head = truncate_chars(&question, QUESTION_TITLE_CHARS);
        let decision = self.record_decision(DecisionRow {
            project: slug,
            title: truncate_chars(&format!("{head}: {default}"), DECISION_TITLE_CHARS),
            why,
            who: Who::AgentDefaultUnconfirmed,
            origin: Origin::Local,
            source_alert: Some(aid.clone()),
            at: self.now,
            plan_step: self.plan_step_of_train(train),
            train: Some(train),
        });
        let kind = AlertKind::ParkedDefault {
            question,
            default,
            decision,
        };
        let mut alert = self.new_alert(aid, train, kind, self.now, true);
        alert.decision = Some(decision);
        self.raise(alert);
    }

    /// Owner decision 2026-12-20: the answer is a new dated row, never a rewrite of the
    /// parked default's entry. An overridden default keeps its "not yet confirmed" row: no
    /// Who form says "overridden", and the new row names the default it replaces.
    pub(super) fn answer_park(
        &mut self,
        train: Option<TrainId>,
        decision: DecisionId,
        a: ParkAnswer,
        alert: &AlertId,
        origin: Origin,
        at: Ts,
    ) {
        let Some(d) = self.decisions.iter_mut().find(|d| d.id == decision) else {
            return;
        };
        let confirmed = matches!(a, ParkAnswer::Confirm);
        if confirmed {
            d.who = Who::AgentDefaultOwnerConfirmed;
        }
        let (project, original, logged) = (d.project.clone(), d.title.clone(), d.date);
        let (title, why) = match &a {
            ParkAnswer::Confirm => (
                format!("Confirmed: {original}"),
                format!("Owner confirmed the agent default logged {logged}"),
            ),
            ParkAnswer::Override(text) => (
                format!("{original} → owner: {text}"),
                format!("Owner overrode the agent default logged {logged}"),
            ),
        };
        self.effects.push(Effect::Persist(
            OwnerEvent::DefaultAnswered {
                original: decision,
                confirmed,
            },
            at,
        ));
        self.record_decision(DecisionRow {
            project,
            title: truncate_chars(&title, DECISION_TITLE_CHARS),
            why,
            who: Who::Owner,
            origin,
            source_alert: Some(AlertId(format!("{}:answer", alert.0))),
            at,
            plan_step: train.and_then(|t| self.plan_step_of_train(t)),
            train,
        });
        if let ParkAnswer::Override(text) = a {
            match train.filter(|&t| self.drives(t)) {
                Some(t) if self.station_failed(t) => self.refuse_send(t, self.now),
                Some(t) => {
                    self.send(t, format!("Owner overrides the parked default: {text}"));
                }
                None => {}
            }
        }
    }

    /// Checking begins here (§7.9). False unless the train's station is Active.
    pub(super) fn step_complete(
        &mut self,
        train: TrainId,
        summary: String,
        notes: Option<String>,
        by_owner: bool,
    ) -> bool {
        let Some((plan, step)) = self.active_step(train) else {
            return false;
        };
        let now = self.now;
        let st = self.step_mut(plan, &step);
        st.close_active(now);
        st.completion = Some(Completion {
            summary,
            notes,
            by_owner,
        });
        self.set_status(plan, &step, StationStatus::Checking);
        if self.trains[&train].state != TrainState::Detached {
            self.set_train_state(Some(train), TrainState::Checking);
        }
        self.agent(train).signalled = true;
        self.expire_where(|a| {
            a.train == Some(train) && a.is_open() && matches!(a.kind, AlertKind::Stopped { .. })
        });
        self.begin_checks(plan, &step);
        true
    }

    pub(super) fn permission_requested(
        &mut self,
        train: TrainId,
        request_id: String,
        tool: String,
        input_summary: String,
    ) -> bool {
        if !self.drives(train) {
            return false;
        }
        if self
            .agents
            .get(&train)
            .is_some_and(|a| a.always.contains(&tool))
        {
            self.effects.push(Effect::Job(Job::ReplyPermission {
                train,
                request_id,
                allow: true,
            }));
            return false;
        }
        let aid = AlertId(format!(
            "perm:{}:{request_id}",
            self.trains[&train].session.0
        ));
        let kind = AlertKind::Permission {
            tool,
            input_summary,
            request_id,
        };
        let alert = self.new_alert(aid.clone(), train, kind, self.now, true);
        self.raise(alert);
        self.train_mut(train).state = TrainState::Waiting(aid);
        true
    }

    pub(super) fn answer_permission(
        &mut self,
        train: TrainId,
        alert: &AlertId,
        request_id: String,
        allow: bool,
        always: Option<String>,
    ) {
        self.effects.push(Effect::Job(Job::ReplyPermission {
            train,
            request_id,
            allow,
        }));
        if let Some(tool) = always {
            self.agent(train).always.insert(tool);
        }
        if let Some(t) = self.trains.get_mut(&train)
            && t.state == TrainState::Waiting(alert.clone())
        {
            t.state = TrainState::Working;
        }
    }

    /// The process finished a turn. No accepted signal and nothing pending:
    /// the owner hears it stopped short (§7.9 "silence is not completion").
    pub(super) fn turn_ended(&mut self, train: TrainId, final_text: Option<String>) -> bool {
        if !self.drives(train) {
            return false;
        }
        let now = self.now;
        let key = self.trains[&train].session.clone();
        self.touch(train, now);
        self.recover(train);
        let t = self.train_mut(train);
        t.counters.turns += 1;
        t.current_tool = None;
        t.position.berthed = true;
        let waiting = matches!(t.state, TrainState::Waiting(_));
        if matches!(t.state, TrainState::Working | TrainState::ProbablyWaiting) {
            t.state = TrainState::Idle;
        }
        self.settle_after_turn(train);
        if let Some(text) = final_text {
            self.raise_result(train, &key, &text, now);
        }
        let a = self.agent(train);
        a.in_turn = false;
        if !std::mem::take(&mut a.signalled) && !waiting {
            self.raise_stopped(train, true);
        }
        self.flush_outbox(train);
        true
    }

    /// Owner ruling 2026-12-21: a train's own push or `gh` attempt failed against the block.
    /// Shown on the train, once per turn, so it is never silent.
    pub(super) fn push_blocked(&mut self, train: TrainId) -> bool {
        let Some(t) = self.trains.get(&train) else {
            return false;
        };
        let id = AlertId(format!("push-blocked:{}:{}", t.session.0, t.counters.turns));
        if self.alerts.iter().any(|a| a.id == id) {
            return false;
        }
        let line = self.tracks[&t.track].line.clone();
        let reason = format!(
            "Train {} tried to push or publish by itself; blocked. Pushes and pull requests go \
             through your approval (the train can ask with request_push).",
            format_train_number(t.number)
        );
        self.raise_failure(id, Some(train), line, reason, self.now);
        true
    }

    pub(super) fn raise_stopped(&mut self, train: TrainId, can_send: bool) {
        if self.active_step(train).is_none() {
            return;
        }
        let t = &self.trains[&train];
        let aid = AlertId(format!("stopped:{}:{}", t.session.0, t.counters.turns));
        let summary = format!(
            "Train {} stopped without declaring the step complete",
            format_train_number(t.number)
        );
        let kind = AlertKind::Stopped { summary, can_send };
        let alert = self.new_alert(aid, train, kind, self.now, true);
        self.raise(alert);
    }

    /// F12: a taken-over train's exit is the owner's own act and is ignored.
    pub(super) fn exited(&mut self, train: TrainId, code: Option<i32>) -> bool {
        if !self.drives(train) {
            return false;
        }
        // An exit, not a `Stopped`: no interrupt is left to wait for.
        self.agent(train).interrupting = false;
        let Some((plan, step)) = self.active_step(train) else {
            return false;
        };
        match code {
            // A clean exit inside a turn ends that turn; after one, the turn-end rule already ran.
            Some(0) => {
                self.agents.get(&train).is_some_and(|a| a.in_turn) && self.turn_ended(train, None)
            }
            Some(c) => {
                self.fail_step(plan, &step, format!("exit {c}"), self.now);
                true
            }
            None => {
                self.fail_step(plan, &step, "killed".into(), self.now);
                true
            }
        }
    }

    /// §8.2.4: observe follows the session from here; pelhaim no longer answers.
    pub(super) fn taken_over(&mut self, train: TrainId) -> bool {
        if !self.drives(train) {
            return false;
        }
        self.launched.retain(|_, t| *t != train);
        let a = self.agent(train);
        let (path, label) = (a.path.clone(), a.paused.take());
        a.in_turn = false;
        a.interrupting = false;
        let t = self.train_mut(train);
        if let Some(label) = label {
            t.label = label;
        }
        let session_id = t.session.session_id().to_string();
        if let Some(path) = path {
            t.runtime = match t.runtime {
                RuntimeRef::LaunchedCodex { .. } => RuntimeRef::ObservedCodex { path, session_id },
                _ => RuntimeRef::ObservedClaude {
                    path,
                    session_id,
                    agent_id: None,
                },
            };
        }
        t.state = TrainState::Detached;
        if let Some((plan, step)) = self.step_of_train(train) {
            self.step_mut(plan, &step).taken_over = true;
        }
        let mut updated = Vec::new();
        for a in self
            .alerts
            .iter_mut()
            // A sign-off is about the station, not the session: it must stay answerable.
            .filter(|a| {
                a.train == Some(train)
                    && a.is_open()
                    && a.answerable
                    && !matches!(a.kind, AlertKind::Signoff { .. })
            })
        {
            a.answerable = false;
            updated.push(a.clone());
        }
        self.effects.extend(
            updated
                .into_iter()
                .map(|a| Effect::Alert(AlertEvent::Updated(a))),
        );
        true
    }

    /// S9 (2026-11-25): alive means the interrupt only ended the turn.
    /// A job the orchestrator could not carry out is never silent. With `train`, that train
    /// cannot run its turn (no process, spawn failure), so its Active station fails and offers
    /// Retry; otherwise, or once the station is no longer Active, a Failure is raised.
    pub(super) fn job_failed(&mut self, what: &str, train: Option<TrainId>, reason: &str) -> bool {
        let text = format!("{what} failed: {reason}");
        // No interrupt is coming: stop waiting for it; the train keeps its station.
        if what == "stop"
            && let Some(t) = train.filter(|&t| self.drives(t))
        {
            // Queued messages keep waiting, as after any plain Stop; the turn's end (if one
            // is running) sends a waiting redirect.
            self.agent(t).interrupting = false;
            let line = self.tracks[&self.trains[&t].track].line.clone();
            let id = AlertId(format!("job-failed:{what}:{}", t.0));
            self.raise_failure(id, Some(t), line, text, self.now);
            return true;
        }
        if let Some(t) = train
            && self.drives(t)
            && let Some((plan, step)) = self.active_step(t)
        {
            self.fail_step(plan, &step, text, self.now);
            return true;
        }
        let line = train
            .and_then(|t| self.trains.get(&t))
            .map_or(LineKey::Dispatch, |t| self.tracks[&t.track].line.clone());
        let id = AlertId(format!("job-failed:{what}:{}", train.map_or(0, |t| t.0)));
        self.raise_failure(id, train, line, text, self.now);
        true
    }

    /// No interrupt is coming: stop waiting for it. Queued messages keep waiting, as after any
    /// plain Stop.
    pub(super) fn nothing_to_stop(&mut self, train: TrainId) -> bool {
        if !self.drives(train) {
            return false;
        }
        let a = self.agent(train);
        let was = a.interrupting;
        a.interrupting = false;
        was
    }

    pub(super) fn owner_stopped(&mut self, train: TrainId, session_alive: bool) -> bool {
        if !self.drives(train) {
            return false;
        }
        let Some((plan, step)) = self.active_step(train) else {
            return false;
        };
        let a = self.agent(train);
        a.in_turn = false;
        a.signalled = false;
        a.interrupting = false;
        if !session_alive {
            self.fail_step(plan, &step, PAUSED_LABEL.into(), self.now);
            return true;
        }
        let paused = a.paused.is_some();
        let t = self.train_mut(train);
        t.state = TrainState::Idle;
        t.position.berthed = true;
        if !paused {
            let label = std::mem::replace(&mut t.label, PAUSED_LABEL.into());
            self.agent(train).paused = Some(label);
        }
        // A plain Stop leaves queued messages waiting; a redirect asked for this interrupt.
        if self.agents[&train]
            .outbox
            .front()
            .is_some_and(|m| m.redirect)
        {
            self.flush_outbox(train);
        }
        true
    }

    /// F13: the owner's terminal turn ended; only the owner can mark the step complete.
    pub(super) fn detached_turn_end(&mut self, id: TrainId) {
        if self
            .trains
            .get(&id)
            .is_some_and(|t| t.state == TrainState::Detached)
        {
            // Only the latest turn's: a restart's catch-up replays every turn of the session.
            self.expire_where(|a| {
                a.train == Some(id) && a.is_open() && matches!(a.kind, AlertKind::Stopped { .. })
            });
            self.raise_stopped(id, false);
        }
    }
}
