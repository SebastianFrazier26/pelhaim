use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use pelhaim_core::redact::{RULES_VERSION, redact_review, redact_text};
use pelhaim_core::review::{LoadedReview, ReviewKey, StationReview};
use pelhaim_core::{Choice, Decision, Event, Input, OwnerEvent, PlanId, SessionKey, Ts};
use pelhaim_store::decision_log::{LogProject, open_decisions, write_decision};
use pelhaim_store::{ConvIndexRow, Store, mask_backup, schema5_backups};
use tokio::sync::{mpsc, oneshot};

use crate::conversations::{ConvIndexOp, apply_ops};

pub enum StoreJob {
    Persist(OwnerEvent, Ts),
    Export(Decision),
    RefreshOpenCounts,
    SaveReview(Box<StationReview>, Ts),
    /// A planned station's saved review and its step's decisions; `None` for an observed key
    /// (computed by the backend, never saved) or a step with no saved review.
    LoadReview(ReviewKey, oneshot::Sender<Option<LoadedReview>>),
    /// An index batch from the conversation writer, applied in order.
    Conversations(Vec<ConvIndexOp>),
    /// M3c: the decisions of a train (its plan steps, and its session's alerts), and of an
    /// observed stop's session for the review's Decisions tab. Each once, oldest first.
    Decisions {
        session: Option<SessionKey>,
        steps: Vec<(PlanId, String)>,
        reply: oneshot::Sender<Vec<Decision>>,
    },
    /// M3c: the conversation index, for the window's loads and the saved-conversations list.
    ConversationIndex(oneshot::Sender<Vec<ConvIndexRow>>),
}

/// SQLite and the decision log are blocking IO, so they run on their own
/// thread rather than in the engine task. Jobs run in the order sent.
/// `None` is sent by `Drop`: the thread stops there even while another sender (the
/// conversation writer's) is still alive, so shutdown never waits on it.
type Msg = Option<StoreJob>;

/// Open questions 3 (a) and 5 (b), M3b answer 4 (a): what the worker masks.
#[derive(Clone, Default, Debug)]
pub struct Masking {
    /// `[conversations] redact`: reviews, decisions, answers (and the alert text in them) are
    /// masked before they are saved or written to `DECISION-LOG.md`.
    pub redact: bool,
    /// The database file, in board modes: before its first job the worker masks the saved
    /// reviews below `RULES_VERSION` and the schema 5 upgrade backups beside it.
    pub startup: Option<PathBuf>,
}

/// While a reader holds the WAL, the truncating checkpoint is retried this often, this long.
const WAL_RETRY_EVERY: Duration = Duration::from_millis(100);
const WAL_RETRY_FOR: Duration = Duration::from_secs(10);

pub struct StoreWorker {
    jobs: Option<std_mpsc::Sender<Msg>>,
    thread: Option<JoinHandle<()>>,
}

/// A second way into the store worker's queue (the conversation writer's).
#[derive(Clone)]
pub struct StoreSender(std_mpsc::Sender<Msg>);

impl StoreSender {
    /// After the worker has stopped, the job is dropped.
    pub fn send(&self, job: StoreJob) -> bool {
        self.0.send(Some(job)).is_ok()
    }
}

impl StoreWorker {
    /// F43: `back` is a Sender of the engine's input channel, which the caller
    /// creates before spawning either side.
    pub fn spawn(
        store: Store,
        log_path: PathBuf,
        projects: Vec<LogProject>,
        back: mpsc::Sender<Input>,
    ) -> StoreWorker {
        Self::spawn_masked(store, log_path, projects, back, Masking::default())
    }

    pub fn spawn_masked(
        store: Store,
        log_path: PathBuf,
        projects: Vec<LogProject>,
        back: mpsc::Sender<Input>,
        masking: Masking,
    ) -> StoreWorker {
        let (tx, rx) = std_mpsc::channel();
        let mut w = Worker {
            store,
            log_path,
            projects,
            back,
            redact: masking.redact,
        };
        let thread = std::thread::Builder::new()
            .name("pelhaim-store".into())
            .spawn(move || {
                if let Some(db) = masking.startup.filter(|_| masking.redact) {
                    w.mask_saved(&db);
                }
                for job in rx.iter().map_while(|m| m) {
                    w.run(job);
                }
            })
            .expect("spawn the store thread");
        StoreWorker {
            jobs: Some(tx),
            thread: Some(thread),
        }
    }

    pub fn send(&self, job: StoreJob) {
        if let Some(tx) = &self.jobs
            && tx.send(Some(job)).is_err()
        {
            tracing::error!("store worker has stopped; job dropped");
        }
    }

    pub fn sender(&self) -> Option<StoreSender> {
        self.jobs.clone().map(StoreSender)
    }
}

/// Finishes every queued job before returning, so owner events sent before
/// shutdown reach the database.
impl Drop for StoreWorker {
    fn drop(&mut self) {
        if let Some(tx) = self.jobs.take() {
            let _ = tx.send(None);
        }
        if let Some(t) = self.thread.take()
            && t.join().is_err()
        {
            tracing::error!("store worker panicked");
        }
    }
}

struct Worker {
    store: Store,
    log_path: PathBuf,
    projects: Vec<LogProject>,
    back: mpsc::Sender<Input>,
    redact: bool,
}

impl Worker {
    /// Counts only in the log. The checkpoint runs at every start, so one that found the
    /// WAL held is retried next time even when no row is left to mask.
    fn mask_saved(&mut self, db: &Path) {
        let rewritten = match self.store.mask_reviews(RULES_VERSION, |r| {
            redact_review(r);
        }) {
            Ok(n) => {
                if n > 0 {
                    tracing::info!(reviews = n, "saved reviews masked");
                }
                Some(n)
            }
            Err(e) => {
                tracing::error!(error = %e, "masking saved reviews failed");
                None
            }
        };
        if let Some(n) = rewritten
            && let Err(e) = self.store.vacuum_after_masking(RULES_VERSION, n)
        {
            tracing::error!(error = %e, "vacuuming the database after masking failed");
        }
        match self.store.truncate_wal(WAL_RETRY_EVERY, WAL_RETRY_FOR) {
            Ok(true) => {}
            Ok(false) => tracing::warn!(
                "the database WAL could not be truncated; trying again at the next start"
            ),
            Err(e) => tracing::warn!(error = %e, "truncating the database WAL failed"),
        }
        for bak in schema5_backups(db) {
            match mask_backup(&bak, redact_review) {
                Ok(n) if n > 0 => tracing::info!(reviews = n, "upgrade backup masked"),
                Ok(_) => {}
                Err(e) => tracing::error!(error = %e, "masking the upgrade backup failed"),
            }
        }
    }

    fn run(&mut self, job: StoreJob) {
        match job {
            StoreJob::Persist(mut ev, at) => {
                if self.redact {
                    mask_event(&mut ev);
                }
                if let Err(e) = self.store.append(&ev, at) {
                    tracing::error!(kind = owner_kind(&ev), error = %e, "persisting owner event failed");
                    self.reply(Event::StoreWriteFailed {
                        kind: owner_kind(&ev).to_string(),
                        reason: e.to_string(),
                    });
                }
            }
            StoreJob::Export(mut d) => {
                if self.redact {
                    mask_decision(&mut d);
                }
                let event = self.export(&d);
                self.reply(event);
            }
            StoreJob::RefreshOpenCounts => {
                if let Some(counts) = self.open_counts() {
                    self.reply(Event::OpenDecisionCounts { counts });
                }
            }
            // No transcript text in the log: ids only.
            StoreJob::SaveReview(mut r, at) => {
                let masked = if self.redact {
                    redact_review(&mut r);
                    RULES_VERSION
                } else {
                    0
                };
                if let Err(e) = self.store.save_review(&r, at, masked) {
                    tracing::error!(seq = r.capture_seq, error = %e, "saving a review failed");
                }
            }
            StoreJob::LoadReview(key, reply) => {
                let _ = reply.send(self.load_review(&key));
            }
            StoreJob::Decisions {
                session,
                steps,
                reply,
            } => {
                let _ = reply.send(self.decisions(session.as_ref(), &steps));
            }
            StoreJob::ConversationIndex(reply) => {
                let rows = self.store.conversation_index().unwrap_or_else(|e| {
                    tracing::warn!(error = %e, "reading the conversation index failed");
                    Vec::new()
                });
                let _ = reply.send(rows);
            }
            // Counts only: rows name session keys and file names, never text.
            StoreJob::Conversations(ops) => {
                if let Err(e) = apply_ops(&mut self.store, &ops) {
                    tracing::error!(ops = ops.len(), error = %e, "saving the conversation index failed");
                }
            }
        }
    }

    fn decisions(&self, session: Option<&SessionKey>, steps: &[(PlanId, String)]) -> Vec<Decision> {
        let mut out: Vec<Decision> = Vec::new();
        let mut add = |found: Result<Vec<Decision>, pelhaim_store::StoreError>| match found {
            Ok(ds) => {
                for d in ds {
                    if !out.iter().any(|o| o.id == d.id) {
                        out.push(d);
                    }
                }
            }
            Err(e) => tracing::warn!(error = %e, "loading decisions failed"),
        };
        for (plan, step) in steps {
            add(self.store.decisions_for(*plan, step));
        }
        if let Some(k) = session {
            add(self.store.decisions_for_session(k));
        }
        out.sort_by_key(|d| d.id);
        out
    }

    fn load_review(&self, key: &ReviewKey) -> Option<LoadedReview> {
        let ReviewKey::Planned { plan, step } = key else {
            return None;
        };
        let loaded = self.store.review(*plan, step).and_then(|r| {
            r.map(|review| {
                self.store
                    .decisions_for(*plan, step)
                    .map(|decisions| LoadedReview { review, decisions })
            })
            .transpose()
        });
        loaded.unwrap_or_else(|e| {
            tracing::warn!(plan = plan.0, error = %e, "loading a review failed");
            None
        })
    }

    /// Writes the file before the engine records `DecisionExported`. A crash in
    /// between leaves the row unexported; the replayed export finds the entry's
    /// marker and writes nothing, so the log never gets a duplicate.
    fn export(&self, d: &Decision) -> Event {
        // An auto-created line (§7.7) has no `[[project]]`: its display name is
        // the section key, matched and created by the same rules as `name`.
        let fallback;
        let p = match self.projects.iter().find(|p| p.slug == d.project) {
            Some(p) => p,
            None => match &d.project_name {
                Some(name) => {
                    fallback = LogProject::new(&d.project, name, None);
                    &fallback
                }
                None => {
                    return Event::DecisionExportFailed {
                        id: d.id,
                        reason: format!("no configured project {}", d.project),
                    };
                }
            },
        };
        match write_decision(&self.log_path, p, d) {
            Ok(()) => Event::DecisionExported {
                id: d.id,
                at: chrono::Utc::now(),
            },
            Err(e) => {
                tracing::warn!(decision = d.id.0, error = %e, "decision export failed");
                Event::DecisionExportFailed {
                    id: d.id,
                    reason: e.to_string(),
                }
            }
        }
    }

    /// `None` keeps the engine's last counts: only a missing file means "no open decisions".
    fn open_counts(&self) -> Option<BTreeMap<String, u32>> {
        match std::fs::read_to_string(&self.log_path) {
            Ok(doc) => Some(
                open_decisions(&doc, &self.projects)
                    .into_iter()
                    .map(|(slug, items)| (slug, items.len() as u32))
                    .collect(),
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(BTreeMap::new()),
            Err(e) => {
                tracing::warn!(error = %e, "reading the decision log failed");
                None
            }
        }
    }

    fn reply(&self, ev: Event) {
        if self.back.blocking_send(Input::Event(ev)).is_err() {
            tracing::debug!("engine stopped; store reply dropped");
        }
    }
}

/// Open question 5 (b): only new text is masked; what is already saved is not rewritten.
fn mask_event(ev: &mut OwnerEvent) {
    match ev {
        OwnerEvent::Answered {
            choice: Choice::Text(t),
            ..
        } => mask(t),
        OwnerEvent::DecisionLogged(d) => mask_decision(d),
        _ => {}
    }
}

fn mask_decision(d: &mut Decision) {
    mask(&mut d.title);
    mask(&mut d.why);
}

fn mask(s: &mut String) {
    let r = redact_text(s);
    if r.total() > 0 {
        *s = r.text.into_owned();
    }
}

fn owner_kind(ev: &OwnerEvent) -> &'static str {
    match ev {
        OwnerEvent::Assigned { .. } => "Assigned",
        OwnerEvent::Dismissed { .. } => "Dismissed",
        OwnerEvent::Reopened { .. } => "Reopened",
        OwnerEvent::Answered { .. } => "Answered",
        OwnerEvent::DecisionLogged(_) => "DecisionLogged",
        OwnerEvent::DecisionExported { .. } => "DecisionExported",
        OwnerEvent::DefaultAnswered { .. } => "DefaultAnswered",
        OwnerEvent::StationTimed(_) => "StationTimed",
        OwnerEvent::PlanSaved(_) => "PlanSaved",
        OwnerEvent::StationChanged { .. } => "StationChanged",
        OwnerEvent::BranchPushed(_) => "BranchPushed",
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use pelhaim_core::{AlertId, DecisionId, Origin, Who};

    use super::*;

    const LOG: &str = "# Decision log\n\n## ETHICA\n\n### Open decisions (need you)\n\n- Pick a corpus\n- Pick a judge\n\n### Decided\n\n---\n\n## Standing rules\n";

    struct Fixture {
        _dir: tempfile::TempDir,
        db: PathBuf,
        log: PathBuf,
    }

    fn fixture(log: Option<&str>) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("DECISION-LOG.md");
        if let Some(doc) = log {
            std::fs::write(&log_path, doc).unwrap();
        }
        Fixture {
            db: dir.path().join("data/pelhaim.db"),
            log: log_path,
            _dir: dir,
        }
    }

    fn worker(f: &Fixture) -> (StoreWorker, mpsc::Receiver<Input>) {
        let (tx, rx) = mpsc::channel(16);
        let w = StoreWorker::spawn(
            Store::open(&f.db).unwrap(),
            f.log.clone(),
            vec![LogProject::new("ethica", "ETHICA", None)],
            tx,
        );
        (w, rx)
    }

    fn recv(rx: &mut mpsc::Receiver<Input>) -> Event {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(Input::Event(e)) => return e,
                Ok(other) => panic!("unexpected {other:?}"),
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("no reply: {e:?}"),
            }
        }
    }

    fn decision(project: &str) -> Decision {
        Decision {
            id: DecisionId(1),
            project: project.into(),
            date: chrono::NaiveDate::from_ymd_opt(2026, 11, 23).unwrap(),
            title: "Corpus: synthetic".into(),
            why: "Which corpus?".into(),
            who: Who::Owner,
            origin: Origin::Local,
            source_alert: Some(AlertId("q:claude:S1:toolu_q".into())),
            written_to_md: false,
            project_name: None,
            plan_step: None,
            session: None,
        }
    }

    #[test]
    fn export_crash_replay_writes_the_entry_once() {
        let f = fixture(Some(LOG));
        let d = decision("ethica");
        {
            let (w, mut rx) = worker(&f);
            w.send(StoreJob::Persist(
                OwnerEvent::DecisionLogged(d.clone()),
                chrono::Utc::now(),
            ));
            w.send(StoreJob::Export(d.clone()));
            assert!(matches!(recv(&mut rx), Event::DecisionExported { id, .. } if id == d.id));
            // The crash: `DecisionExported` never comes back as a Persist job.
        }
        let restored = Store::open(&f.db).unwrap().load().unwrap();
        assert_eq!(restored.decisions.len(), 1);
        assert!(!restored.decisions[0].written_to_md);

        let (w, mut rx) = worker(&f);
        w.send(StoreJob::Export(restored.decisions[0].clone()));
        assert!(matches!(recv(&mut rx), Event::DecisionExported { id, .. } if id == d.id));
        let doc = std::fs::read_to_string(&f.log).unwrap();
        assert_eq!(doc.matches("Corpus: synthetic").count(), 1, "{doc}");
        assert_eq!(doc.matches("pelhaim:decision:1:").count(), 1);
    }

    #[test]
    fn persist_failure_raises_an_event_and_a_later_relog_is_not_duplicated() {
        let f = fixture(Some(LOG));
        let d = decision("ethica");
        {
            let (w, mut rx) = worker(&f);
            rusqlite::Connection::open(&f.db)
                .unwrap()
                .execute_batch("DROP TABLE events")
                .unwrap();
            w.send(StoreJob::Persist(
                OwnerEvent::DecisionLogged(d.clone()),
                chrono::Utc::now(),
            ));
            assert!(matches!(
                recv(&mut rx),
                Event::StoreWriteFailed { kind, .. } if kind == "DecisionLogged"
            ));
            w.send(StoreJob::Export(d.clone()));
            assert!(matches!(recv(&mut rx), Event::DecisionExported { .. }));
        }
        // After a restart nothing records the logged alert, so the owner logs it
        // again on a later day and the id restarts at 1.
        let again = Decision {
            date: chrono::NaiveDate::from_ymd_opt(2026, 11, 26).unwrap(),
            ..d
        };
        let (w, mut rx) = worker(&Fixture {
            db: f.db.with_file_name("fresh.db"),
            log: f.log.clone(),
            _dir: tempfile::tempdir().unwrap(),
        });
        w.send(StoreJob::Export(again));
        assert!(matches!(recv(&mut rx), Event::DecisionExported { .. }));
        let doc = std::fs::read_to_string(&f.log).unwrap();
        assert_eq!(doc.matches("Corpus: synthetic").count(), 1, "{doc}");
    }

    #[test]
    fn export_failures_come_back_as_events() {
        let f = fixture(None);
        let (w, mut rx) = worker(&f);
        w.send(StoreJob::Export(decision("ethica")));
        assert!(
            matches!(recv(&mut rx), Event::DecisionExportFailed { reason, .. } if reason.contains("not found"))
        );
        w.send(StoreJob::Export(decision("nowhere")));
        assert!(
            matches!(recv(&mut rx), Event::DecisionExportFailed { reason, .. } if reason.contains("nowhere"))
        );
    }

    const AUTO_LOG: &str = "# Decision log\n\n## How to use this log\n\nRead me.\n\n## SafeAscent\n\n### Open decisions (need you)\n\n### Decided\n\n- older\n\n---\n\n## cabn and the portfolio\n\n### Decided\n\n---\n\n## Standing rules\n\n- rule\n";

    fn auto(project: &str, name: &str) -> Decision {
        Decision {
            project_name: Some(name.into()),
            plan_step: None,
            ..decision(project)
        }
    }

    /// The entry sits under `heading`'s `### Decided` and every other byte is kept.
    fn assert_inserted_under(before: &str, after: &str, d: &Decision, heading: &str) {
        let entry = pelhaim_store::decision_log::render_entry(d, "\n");
        let at = after
            .find(&entry)
            .unwrap_or_else(|| panic!("{after}\n---\n{entry}"));
        assert_eq!(after.matches(&entry).count(), 1);
        assert_eq!(after.replacen(&entry, "", 1), before);
        let section = after[..at].rfind("\n## ").unwrap();
        assert!(after[section + 1..].starts_with(heading), "{after}");
    }

    #[test]
    fn auto_line_decisions_go_under_the_line_name() {
        let f = fixture(Some(AUTO_LOG));
        let (w, mut rx) = worker(&f);
        let sa = auto("safeascent", "SafeAscent");
        w.send(StoreJob::Export(sa.clone()));
        assert!(matches!(recv(&mut rx), Event::DecisionExported { .. }));
        let after_sa = std::fs::read_to_string(&f.log).unwrap();
        assert_inserted_under(AUTO_LOG, &after_sa, &sa, "## SafeAscent\n");

        // The space-suffix rule: "cabn" matches "## cabn and the portfolio".
        let cabn = Decision {
            id: DecisionId(2),
            title: "Tiles: pixel".into(),
            ..auto("cabn", "cabn")
        };
        w.send(StoreJob::Export(cabn.clone()));
        assert!(matches!(recv(&mut rx), Event::DecisionExported { .. }));
        let after = std::fs::read_to_string(&f.log).unwrap();
        assert_inserted_under(&after_sa, &after, &cabn, "## cabn and the portfolio\n");

        // Idempotent: the replayed export finds its marker and writes nothing.
        w.send(StoreJob::Export(cabn));
        assert!(matches!(recv(&mut rx), Event::DecisionExported { .. }));
        assert_eq!(std::fs::read_to_string(&f.log).unwrap(), after);
    }

    #[test]
    fn auto_line_names_never_match_the_log_scaffolding() {
        for name in ["How", "Standing"] {
            let f = fixture(Some(AUTO_LOG));
            let (w, mut rx) = worker(&f);
            let d = auto(&name.to_lowercase(), name);
            w.send(StoreJob::Export(d.clone()));
            assert!(matches!(recv(&mut rx), Event::DecisionExported { .. }));
            let after = std::fs::read_to_string(&f.log).unwrap();
            let new = format!("## {name}\n\n### Open decisions (need you)\n\n### Decided\n\n");
            let at = after.find(&new).unwrap_or_else(|| panic!("{after}"));
            assert!(at < after.find("## Standing rules").unwrap());
            assert!(after.contains("## How to use this log\n\nRead me.\n"));
            assert!(after.contains("## Standing rules\n\n- rule\n"));
        }
    }

    #[test]
    fn auto_line_export_never_creates_the_log() {
        let f = fixture(None);
        let (w, mut rx) = worker(&f);
        w.send(StoreJob::Export(auto("safeascent", "SafeAscent")));
        assert!(
            matches!(recv(&mut rx), Event::DecisionExportFailed { reason, .. } if reason.contains("not found"))
        );
        assert!(!f.log.exists());
    }

    #[test]
    fn open_counts_read_the_log_and_a_missing_file_is_empty() {
        let f = fixture(Some(LOG));
        let (w, mut rx) = worker(&f);
        w.send(StoreJob::RefreshOpenCounts);
        let Event::OpenDecisionCounts { counts } = recv(&mut rx) else {
            panic!("expected counts")
        };
        assert_eq!(counts, BTreeMap::from([("ethica".to_string(), 2)]));

        std::fs::remove_file(&f.log).unwrap();
        w.send(StoreJob::RefreshOpenCounts);
        let Event::OpenDecisionCounts { counts } = recv(&mut rx) else {
            panic!("expected counts")
        };
        assert!(counts.is_empty());
    }

    #[test]
    fn drop_flushes_queued_persists() {
        let f = fixture(None);
        let (w, _rx) = worker(&f);
        for i in 0..50 {
            w.send(StoreJob::Persist(
                OwnerEvent::Dismissed {
                    alert: AlertId(format!("a{i}")),
                },
                chrono::Utc::now(),
            ));
        }
        drop(w);
        assert_eq!(Store::open(&f.db).unwrap().load().unwrap().tray.len(), 50);
    }

    #[test]
    fn load_review_replies() {
        let f = fixture(Some(LOG));
        let (plan, step) = (pelhaim_core::PlanId(4), "b");
        let mut linked = decision("ethica");
        linked.plan_step = Some((plan, step.into()));
        let mut other = decision("ethica");
        other.id = DecisionId(2);
        other.plan_step = Some((plan, "c".into()));
        let (w, _rx) = worker(&f);
        for d in [&linked, &other] {
            w.send(StoreJob::Persist(
                OwnerEvent::DecisionLogged(d.clone()),
                chrono::Utc::now(),
            ));
        }
        let review = pelhaim_core::testkit::sample_review(plan, step, 3);
        w.send(StoreJob::SaveReview(
            Box::new(review.clone()),
            chrono::Utc::now(),
        ));
        let ask = |key: ReviewKey| {
            let (tx, rx) = oneshot::channel();
            w.send(StoreJob::LoadReview(key, tx));
            rx.blocking_recv().unwrap()
        };
        let got = ask(review.key.clone()).expect("a saved review");
        assert_eq!(got.review, review);
        assert_eq!(got.decisions, vec![linked]);
        let missing = ReviewKey::Planned {
            plan,
            step: "z".into(),
        };
        assert_eq!(ask(missing), None);
        let observed = ReviewKey::Observed {
            repo_dir: PathBuf::from("/nonexistent"),
            from: chrono::Utc::now(),
            to: chrono::Utc::now(),
            branch_scope: pelhaim_core::review::BranchScope::Head,
        };
        assert_eq!(ask(observed), None);
    }

    /// Spec §3: an observed stop's Decisions tab lists the decisions made on its session's
    /// alerts; a train's view adds its plan steps' decisions, each once.
    #[test]
    fn observed_review_lists_session_decisions() {
        let f = fixture(Some(LOG));
        let (plan, step) = (pelhaim_core::PlanId(4), "b");
        let k = pelhaim_core::SessionKey::claude("S1");
        let mut on_session = decision("ethica");
        on_session.session = Some(k.clone());
        let mut on_step = decision("ethica");
        on_step.id = DecisionId(2);
        on_step.plan_step = Some((plan, step.into()));
        let mut both = decision("ethica");
        both.id = DecisionId(3);
        both.plan_step = Some((plan, step.into()));
        both.session = Some(k.clone());
        let mut other = decision("ethica");
        other.id = DecisionId(4);
        other.session = Some(pelhaim_core::SessionKey::claude("S2"));
        let (w, _rx) = worker(&f);
        for d in [&on_session, &on_step, &both, &other] {
            let mut d = d.clone();
            d.source_alert = Some(AlertId(format!("q:{}", d.id.0)));
            w.send(StoreJob::Persist(
                OwnerEvent::DecisionLogged(d),
                chrono::Utc::now(),
            ));
        }
        let ask = |session: Option<pelhaim_core::SessionKey>, steps: Vec<(PlanId, String)>| {
            let (tx, rx) = oneshot::channel();
            w.send(StoreJob::Decisions {
                session,
                steps,
                reply: tx,
            });
            rx.blocking_recv()
                .unwrap()
                .into_iter()
                .map(|d| d.id.0)
                .collect::<Vec<_>>()
        };
        assert_eq!(ask(Some(k.clone()), Vec::new()), [1, 3], "an observed stop");
        assert_eq!(
            ask(Some(k), vec![(plan, step.into())]),
            [1, 2, 3],
            "a launched train: its steps and its session, each once"
        );
        assert_eq!(ask(None, Vec::new()), Vec::<i64>::new());
    }

    // M3c Task 7: masking in the store worker.

    /// Made up; matches the AWS key shape only.
    const FAKE_AWS: &str = "AKIAFAKEFAKEFAKEFAKE";

    fn masked_worker(
        f: &Fixture,
        redact: bool,
        startup: bool,
    ) -> (StoreWorker, mpsc::Receiver<Input>) {
        let (tx, rx) = mpsc::channel(16);
        let w = StoreWorker::spawn_masked(
            Store::open(&f.db).unwrap(),
            f.log.clone(),
            vec![LogProject::new("ethica", "ETHICA", None)],
            tx,
            Masking {
                redact,
                startup: startup.then(|| f.db.clone()),
            },
        );
        (w, rx)
    }

    fn secret_review(step: &str) -> StationReview {
        let mut r = pelhaim_core::testkit::sample_review(pelhaim_core::PlanId(4), step, 1);
        r.files[0].hunks[0].lines[0].text = format!("let key = \"{FAKE_AWS}\";");
        r
    }

    fn db_text(f: &Fixture, sql: &str) -> String {
        let conn = rusqlite::Connection::open(&f.db).unwrap();
        let mut stmt = conn.prepare(sql).unwrap();
        let rows: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        rows.join("\n")
    }

    fn secret_decision() -> Decision {
        Decision {
            title: format!("Use {FAKE_AWS} for the bucket"),
            why: format!("Which key? {FAKE_AWS}"),
            ..decision("ethica")
        }
    }

    #[test]
    fn new_review_saved_masked() {
        let f = fixture(Some(LOG));
        {
            let (w, _rx) = masked_worker(&f, true, false);
            w.send(StoreJob::SaveReview(
                Box::new(secret_review("a")),
                chrono::Utc::now(),
            ));
        }
        let s = Store::open(&f.db).unwrap();
        let r = s.review(pelhaim_core::PlanId(4), "a").unwrap().unwrap();
        let line = &r.files[0].hunks[0].lines[0].text;
        assert!(line.contains("[redacted:aws]"), "{line}");
        assert!(s.reviews_masked_below(RULES_VERSION).unwrap().is_empty());
        assert!(!db_text(&f, "SELECT body_json FROM station_reviews").contains(FAKE_AWS));
    }

    #[test]
    fn redact_off_leaves_reviews() {
        let f = fixture(Some(LOG));
        {
            let mut s = Store::open(&f.db).unwrap();
            s.save_review(&secret_review("a"), chrono::Utc::now(), 0)
                .unwrap();
        }
        {
            let (w, _rx) = masked_worker(&f, false, true);
            w.send(StoreJob::SaveReview(
                Box::new(secret_review("b")),
                chrono::Utc::now(),
            ));
        }
        let s = Store::open(&f.db).unwrap();
        assert_eq!(s.reviews_masked_below(1).unwrap().len(), 2);
        assert_eq!(
            db_text(&f, "SELECT body_json FROM station_reviews")
                .matches(FAKE_AWS)
                .count(),
            2
        );
    }

    #[test]
    fn startup_masks_old_reviews_once() {
        let f = fixture(Some(LOG));
        {
            let mut s = Store::open(&f.db).unwrap();
            s.save_review(&secret_review("a"), chrono::Utc::now(), 0)
                .unwrap();
        }
        drop(masked_worker(&f, true, true));
        let body = db_text(&f, "SELECT body_json FROM station_reviews");
        assert!(!body.contains(FAKE_AWS) && body.contains("[redacted:aws]"));
        assert!(
            Store::open(&f.db)
                .unwrap()
                .reviews_masked_below(RULES_VERSION)
                .unwrap()
                .is_empty()
        );
        drop(masked_worker(&f, true, true));
        assert_eq!(db_text(&f, "SELECT body_json FROM station_reviews"), body);
    }

    /// A backup written before a crash that stopped the first pass is masked at the next
    /// start, as is one masked already left alone.
    #[test]
    fn schema5_backup_masked_after_crash_before_pass() {
        let f = fixture(Some(LOG));
        drop(Store::open(&f.db).unwrap());
        let bak = pelhaim_store::backup_path(&f.db, 5);
        {
            let conn = rusqlite::Connection::open(&bak).unwrap();
            conn.execute_batch(
                "CREATE TABLE station_reviews(plan_id INTEGER NOT NULL, step TEXT NOT NULL, capture_seq INTEGER NOT NULL, head TEXT NOT NULL, brief_json TEXT NOT NULL, body_json TEXT NOT NULL, at TEXT NOT NULL, PRIMARY KEY(plan_id, step));
                 PRAGMA user_version = 5;",
            )
            .unwrap();
            let r = secret_review("a");
            conn.execute(
                "INSERT INTO station_reviews VALUES (4, 'a', 1, 'abc', ?1, ?2, '2026-12-23T10:00:00Z')",
                rusqlite::params![
                    serde_json::to_string(&r.brief()).unwrap(),
                    serde_json::to_string(&r).unwrap()
                ],
            )
            .unwrap();
        }
        drop(masked_worker(&f, true, true));
        let raw = std::fs::read(&bak).unwrap();
        assert!(
            !raw.windows(FAKE_AWS.len())
                .any(|w| w == FAKE_AWS.as_bytes())
        );
        let v: i64 = rusqlite::Connection::open(&bak)
            .unwrap()
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(v, 5);
    }

    #[test]
    fn answered_text_masked_in_events_row() {
        let f = fixture(Some(LOG));
        {
            let (w, _rx) = masked_worker(&f, true, false);
            w.send(StoreJob::Persist(
                OwnerEvent::Answered {
                    alert: AlertId("q:claude:S1:toolu_q".into()),
                    choice: Choice::Text(format!("use {FAKE_AWS}")),
                    origin: Origin::Local,
                },
                chrono::Utc::now(),
            ));
        }
        let events = db_text(&f, "SELECT payload_json FROM events");
        assert!(events.contains("[redacted:aws]"), "{events}");
        assert!(!events.contains(FAKE_AWS));
    }

    #[test]
    fn decision_logged_masked_in_db() {
        let f = fixture(Some(LOG));
        {
            let (w, _rx) = masked_worker(&f, true, false);
            w.send(StoreJob::Persist(
                OwnerEvent::DecisionLogged(secret_decision()),
                chrono::Utc::now(),
            ));
        }
        let d = &Store::open(&f.db).unwrap().decisions(10).unwrap()[0];
        assert_eq!(d.title, "Use [redacted:aws] for the bucket");
        assert_eq!(d.why, "Which key? [redacted:aws]");
        let raw = db_text(&f, "SELECT payload_json FROM events");
        assert!(!raw.contains(FAKE_AWS));
    }

    #[test]
    fn export_writes_masked_entry() {
        let f = fixture(Some(LOG));
        let (w, mut rx) = masked_worker(&f, true, false);
        w.send(StoreJob::Export(secret_decision()));
        assert!(matches!(recv(&mut rx), Event::DecisionExported { .. }));
        let doc = std::fs::read_to_string(&f.log).unwrap();
        assert!(doc.contains("Use [redacted:aws] for the bucket"), "{doc}");
        assert!(!doc.contains(FAKE_AWS));
    }

    #[test]
    fn redact_off_leaves_decisions() {
        let f = fixture(Some(LOG));
        let (w, mut rx) = masked_worker(&f, false, false);
        w.send(StoreJob::Persist(
            OwnerEvent::DecisionLogged(secret_decision()),
            chrono::Utc::now(),
        ));
        w.send(StoreJob::Export(secret_decision()));
        assert!(matches!(recv(&mut rx), Event::DecisionExported { .. }));
        drop(w);
        assert!(std::fs::read_to_string(&f.log).unwrap().contains(FAKE_AWS));
        assert!(db_text(&f, "SELECT payload_json FROM events").contains(FAKE_AWS));
    }

    /// Review fix: M3b replaced reviews in place with `secure_delete` off, so a freed page can
    /// hold an old body no row rewrite reaches. The start-up pass vacuums it away.
    #[test]
    fn startup_pass_scrubs_bodies_freed_before_masking() {
        let f = fixture(Some(LOG));
        let bytes_hold = |path: &Path| {
            std::fs::read(path)
                .map(|b| b.windows(FAKE_AWS.len()).any(|w| w == FAKE_AWS.as_bytes()))
                .unwrap_or(false)
        };
        let wal = {
            let mut p = f.db.as_os_str().to_owned();
            p.push("-wal");
            PathBuf::from(p)
        };
        {
            let mut s = Store::open(&f.db).unwrap();
            let mut old = secret_review("a");
            old.notes = Some(format!("{FAKE_AWS} {}", "x".repeat(20_000)));
            s.save_review(&old, chrono::Utc::now(), 0).unwrap();
            let mut new = pelhaim_core::testkit::sample_review(pelhaim_core::PlanId(4), "a", 2);
            new.notes = None;
            s.save_review(&new, chrono::Utc::now(), 0).unwrap();
            s.truncate_wal(Duration::from_millis(10), Duration::from_secs(1))
                .unwrap();
        }
        assert!(
            bytes_hold(&f.db),
            "the replaced body is still in a freed page"
        );
        assert!(
            !db_text(&f, "SELECT body_json FROM station_reviews").contains(FAKE_AWS),
            "no row holds it, so no row rewrite can reach it"
        );
        drop(masked_worker(&f, true, true));
        assert!(!bytes_hold(&f.db), "pelhaim.db still holds the old body");
        assert!(!bytes_hold(&wal), "the WAL still holds the old body");
    }

    #[test]
    fn vacuum_after_masking_runs_once_per_rules_version() {
        let f = fixture(Some(LOG));
        let mut s = Store::open(&f.db).unwrap();
        assert!(s.vacuum_after_masking(1, 0).unwrap(), "the first M3c start");
        assert!(!s.vacuum_after_masking(1, 0).unwrap(), "not every start");
        assert!(s.vacuum_after_masking(1, 3).unwrap(), "rows were rewritten");
        assert!(s.vacuum_after_masking(2, 0).unwrap(), "a new rules version");
    }
}
