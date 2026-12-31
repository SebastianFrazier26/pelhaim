use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use pelhaim_adapters::conv::{ConvSink, Origin as ConvOrigin, RawLine};
use pelhaim_board::input::LOG_KEEP;
use pelhaim_board::{CardRow, Mark, UiAction};
use pelhaim_core::conversation::{ConvStatus, ConvTarget, SavedConversation};
use pelhaim_core::redact::redact_review;
use pelhaim_core::review::{
    LoadedReview, ReviewKey, ReviewMissing, ReviewStatus, StationReview, observed_window,
};
use pelhaim_core::{Answer, Command, Input, LineKey, Origin, PlanId, Snapshot, StationId, Ts};
use pelhaim_gpu::UiBackend;
use pelhaim_remote::RemoteApi;
use tokio::sync::oneshot;

use crate::config::Config;
use crate::conversations::ConvCmd;
use crate::conversations::live::Live;
use crate::conversations::read::{ConsoleRow, console_history, console_record};
use crate::conversations::window::{self, Conversations};
use crate::engine_task::EngineHandle;
use crate::env::{Env, expand_tilde};
use crate::git::GitLimits;
use crate::review::{git_bin, observed_commits, observed_target};

const PAUSE_KEEP_AWAKE: chrono::TimeDelta = chrono::TimeDelta::hours(1);
/// Reviews kept in the window's cache (proposal).
pub const REVIEW_CACHE: usize = 8;

type Waker = Arc<dyn Fn() + Send + Sync>;

/// The window's side of the engine. It runs on the UI thread, outside the runtime,
/// which `RemoteApi`'s blocking calls require.
pub struct Backend {
    handle: EngineHandle,
    rt: tokio::runtime::Handle,
    attention: Arc<crate::notify::Attention>,
    reviews: Arc<Reviews>,
    console: Option<Console>,
    conversations: Option<Arc<Conversations>>,
}

/// The reply log's side of the conversation store (M3c).
struct Console {
    sink: ConvSink,
    root: PathBuf,
    today: chrono::NaiveDate,
}

/// Proposal (plan Task 6): the row above the reply log's rows restored from earlier sessions.
pub const EARLIER_SESSION: &str = "— earlier session —";

/// What an observed lookup needs from the config, resolved once.
pub struct ReviewSource {
    projects: BTreeMap<String, PathBuf>,
    agent_homes: Vec<PathBuf>,
    git_bin: PathBuf,
    limit: Duration,
    retry_after: Duration,
    /// `[conversations] redact`: an observed review is masked before it is cached, as a
    /// saved one is before it is saved.
    redact: bool,
}

/// Review fix 2026-12-23: a lookup that failed for a reason that may pass (the engine's
/// request queue was full, or `git log` failed or timed out) is tried again after this,
/// at most `REVIEW_RETRIES` times for the same stamp; a missing row or a non-repository
/// path is final until the stamp changes.
pub const REVIEW_RETRY_AFTER: Duration = Duration::from_secs(5);
pub const REVIEW_RETRIES: u32 = 3;

impl ReviewSource {
    pub fn new(cfg: &Config, env: &dyn Env) -> ReviewSource {
        ReviewSource {
            projects: cfg
                .project
                .iter()
                .filter_map(|p| Some((p.slug.clone(), expand_tilde(p.path.as_deref()?, env))))
                .collect(),
            agent_homes: vec![cfg.claude_home(env), cfg.codex_home(env)],
            git_bin: git_bin(env),
            limit: GitLimits::default().other,
            retry_after: REVIEW_RETRY_AFTER,
            redact: cfg.conversations.redact,
        }
    }
}

/// What a cached review was loaded for: a planned step at one `capture_seq`, or an observed
/// stop's window in one directory. A different stamp for the station means the copy is stale.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ReviewStamp {
    Planned {
        plan: PlanId,
        step: String,
        seq: u64,
    },
    Observed {
        project: PathBuf,
        cwd: Option<PathBuf>,
        from: Ts,
        to: Ts,
    },
}

/// `None` when the stop has nothing to look up: an observed stop with no window yet, or on a
/// line with no configured `[[project]]` path.
pub fn review_stamp(
    snap: &Snapshot,
    station: StationId,
    src: &ReviewSource,
) -> Option<ReviewStamp> {
    let st = snap.stations.get(&station)?;
    if let Some((plan, step)) = &st.plan {
        return Some(ReviewStamp::Planned {
            plan: *plan,
            step: step.clone(),
            seq: st.review_seq,
        });
    }
    let (from, to) = observed_window(snap, station)?;
    let LineKey::Project(slug) = &snap.tracks.get(&st.track)?.line else {
        return None;
    };
    let project = src.projects.get(slug)?.clone();
    let cwd = snap
        .trains
        .values()
        .find(|t| t.track == st.track)
        .and_then(|t| t.cwd.as_ref())
        .map(PathBuf::from);
    Some(ReviewStamp::Observed {
        project,
        cwd,
        from,
        to,
    })
}

enum Outcome {
    Ready(Box<LoadedReview>),
    Missing,
    Transient,
}

/// A missing or failed lookup is kept too, so the window's per-frame requests never
/// repeat it (a transient one only after its back-off).
enum Entry {
    Ready(Arc<LoadedReview>),
    Missing,
    Transient {
        failures: u32,
        retry_at: std::time::Instant,
    },
}

#[derive(Default)]
struct Cache {
    /// Oldest first.
    entries: VecDeque<(StationId, ReviewStamp, Entry)>,
    pending: HashMap<StationId, ReviewStamp>,
}

struct Reviews {
    src: ReviewSource,
    cache: Mutex<Cache>,
    wake: Mutex<Option<Waker>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Reviews {
    fn wake(&self) {
        if let Some(w) = lock(&self.wake).clone() {
            w();
        }
    }

    /// Runs on the runtime: a transient failure schedules the wake its retry needs.
    fn finish(self: &Arc<Self>, station: StationId, stamp: ReviewStamp, outcome: Outcome) {
        let mut retry = false;
        {
            let mut c = lock(&self.cache);
            if c.pending.get(&station) != Some(&stamp) {
                return;
            }
            c.pending.remove(&station);
            let before = c
                .entries
                .iter()
                .find_map(|(s, st, e)| match e {
                    Entry::Transient { failures, .. } if *s == station && *st == stamp => {
                        Some(*failures)
                    }
                    _ => None,
                })
                .unwrap_or(0);
            let entry = match outcome {
                Outcome::Ready(l) => Entry::Ready(Arc::new(*l)),
                Outcome::Missing => Entry::Missing,
                Outcome::Transient => {
                    retry = before < REVIEW_RETRIES;
                    Entry::Transient {
                        failures: before + 1,
                        retry_at: std::time::Instant::now() + self.src.retry_after,
                    }
                }
            };
            c.entries.retain(|(s, _, _)| *s != station);
            c.entries.push_back((station, stamp, entry));
            while c.entries.len() > REVIEW_CACHE {
                c.entries.pop_front();
            }
        }
        self.wake();
        if retry {
            let (me, after) = (self.clone(), self.src.retry_after);
            tokio::spawn(async move {
                tokio::time::sleep(after).await;
                me.wake();
            });
        }
    }
}

impl Backend {
    pub fn new(handle: EngineHandle, rt: tokio::runtime::Handle, src: ReviewSource) -> Backend {
        Backend {
            handle,
            rt,
            attention: crate::notify::Attention::new(),
            reviews: Arc::new(Reviews {
                src,
                cache: Mutex::new(Cache::default()),
                wake: Mutex::new(None),
            }),
            console: None,
            conversations: None,
        }
    }

    /// The train view's conversations: files under `root`, live appends from `live`, and
    /// `[Forget]` through `cmds`.
    pub fn with_conversations(
        mut self,
        root: PathBuf,
        live: Option<Arc<Live>>,
        cmds: Option<tokio::sync::mpsc::Sender<ConvCmd>>,
    ) -> Self {
        self.conversations = Some(Conversations::new(root, live, cmds));
        self
    }

    /// Saves reply-log rows into the conversation store, and restores the newest
    /// `LOG_KEEP` of the last two months' rows when the window opens. `today` is local.
    pub fn with_console(mut self, sink: ConvSink, root: PathBuf, today: chrono::NaiveDate) -> Self {
        self.console = Some(Console { sink, root, today });
        self
    }

    /// Shared with the notifier, which posts unless the window is focused and visible.
    pub fn attention(&self) -> Arc<crate::notify::Attention> {
        self.attention.clone()
    }

    fn command(&self, c: Command) {
        self.handle.send(Input::Command(c));
    }
}

/// Review Focus 4: commits only, from one guarded `git log`, in a directory under the line's
/// project; never a diff.
async fn observed_review(
    snap: Arc<Snapshot>,
    station: StationId,
    stamp: ReviewStamp,
    src: Arc<Reviews>,
    handle: EngineHandle,
) -> Outcome {
    let ReviewStamp::Observed {
        project,
        cwd,
        from,
        to,
    } = stamp
    else {
        return Outcome::Missing;
    };
    let Some(st) = snap.stations.get(&station) else {
        return Outcome::Missing;
    };
    let homes = src.src.agent_homes.clone();
    let target = tokio::task::spawn_blocking(move || {
        observed_target(Some(&project), cwd.as_deref(), &homes)
    })
    .await;
    let (dir, scope) = match target {
        Ok(Some(t)) => t,
        Ok(None) => return Outcome::Missing,
        Err(_) => return Outcome::Transient,
    };
    let commits = match observed_commits(&src.src.git_bin, &dir, scope, from, to, src.src.limit)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!(station = station.0, kind = ?e.kind(), "observed review lookup failed");
            return Outcome::Transient;
        }
    };
    let mut review = StationReview {
        key: ReviewKey::Observed {
            repo_dir: dir,
            from,
            to,
            branch_scope: scope,
        },
        head: String::new(),
        base: String::new(),
        summary: String::new(),
        notes: None,
        started: st.started,
        closed: st.closed,
        estimate_secs: st.estimate_secs,
        files: Vec::new(),
        commits,
        checks: Vec::new(),
        truncated: false,
        approximate: true,
        uncommitted: None,
        capture_seq: 0,
        max_diff: None,
    };
    if src.src.redact {
        redact_review(&mut review);
    }
    // Spec §3: the Decisions tab of an observed stop lists the decisions made on its
    // session's alerts.
    let session = snap
        .trains
        .values()
        .find(|t| t.track == st.track)
        .map(|t| t.session.clone());
    let decisions = match session {
        Some(k) => window::decisions(&handle, Some(k), Vec::new()).await,
        None => Vec::new(),
    };
    Outcome::Ready(Box::new(LoadedReview { review, decisions }))
}

impl UiBackend for Backend {
    fn snapshot(&self) -> Arc<Snapshot> {
        self.handle.snapshot()
    }
    fn console_history(&self) -> Vec<CardRow> {
        let Some(c) = &self.console else {
            return Vec::new();
        };
        let rows = console_history(&c.root, c.today, LOG_KEEP);
        if rows.is_empty() {
            return Vec::new();
        }
        std::iter::once(CardRow {
            mark: Mark::Plain,
            text: EARLIER_SESSION.into(),
        })
        .chain(rows.iter().map(card_of))
        .collect()
    }
    /// `try_send`: the UI thread never waits on the writer; a row that finds the queue full
    /// is not saved.
    fn save_console(&self, rows: &[CardRow]) {
        let Some(c) = &self.console else {
            return;
        };
        for r in rows {
            let line = console_record(&console_row(r)).to_string().into_bytes();
            let raw = RawLine {
                origin: ConvOrigin::Console,
                key: None,
                line,
            };
            if c.sink.try_send(raw).is_err() {
                tracing::warn!("reply-log row not saved: the conversation queue is full");
            }
        }
    }
    fn perform(&self, a: UiAction) {
        let at = chrono::Utc::now();
        match a {
            UiAction::Command(c) => self.command(stamped(c, at)),
            UiAction::Answer(answer) => {
                let local = Answer {
                    origin: Origin::Local,
                    ..answer
                };
                match self.handle.answer(local) {
                    Ok(outcome) => tracing::debug!(?outcome, "local answer"),
                    Err(e) => tracing::warn!(error = %e, "local answer failed"),
                }
            }
            UiAction::Dismiss(alert) => {
                if let Err(e) = self.handle.dismiss(alert, Origin::Local) {
                    tracing::warn!(error = %e, "dismiss failed");
                }
            }
            UiAction::Reopen(alert) => self.command(Command::Reopen { alert, at }),
            UiAction::LogDecision { alert, project } => {
                self.command(Command::LogDecision { alert, project, at })
            }
            UiAction::ExportPending => self.command(Command::ExportPending),
            UiAction::PauseKeepAwake => self.command(Command::PauseKeepAwake {
                until: at + PAUSE_KEEP_AWAKE,
            }),
            UiAction::CopyToClipboard(text) => {
                if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
                    tracing::warn!(error = %e, "clipboard copy failed");
                }
            }
            UiAction::Reveal(p) => match p.to_str().and_then(reveal_target) {
                Some(dir) => reveal(&dir),
                None => tracing::debug!("reveal skipped: not an existing directory"),
            },
            UiAction::Forget(who) => UiBackend::forget(self, who),
            UiAction::Redraw => {}
        }
    }

    fn set_focused(&self, focused: bool) {
        self.attention.set_focused(focused);
    }

    fn set_occluded(&self, occluded: bool) {
        self.attention.set_occluded(occluded);
    }

    fn set_waker(&self, wake: Box<dyn Fn() + Send + Sync>) {
        let wake: Waker = Arc::from(wake);
        *lock(&self.reviews.wake) = Some(wake.clone());
        if let Some(c) = &self.conversations {
            c.set_waker(wake.clone());
        }
        let mut rx = self.handle.watch();
        self.rt.spawn(async move {
            while rx.changed().await.is_ok() {
                wake();
            }
        });
    }

    fn request_review(&self, station: StationId) {
        let snap = self.handle.snapshot();
        let Some(stamp) = review_stamp(&snap, station, &self.reviews.src) else {
            return;
        };
        {
            let mut c = lock(&self.reviews.cache);
            if let Some(i) = c
                .entries
                .iter()
                .position(|(s, st, _)| *s == station && *st == stamp)
            {
                let hit = c.entries.remove(i).expect("entry");
                let retry = matches!(
                    hit.2,
                    Entry::Transient { failures, retry_at }
                        if failures <= REVIEW_RETRIES && std::time::Instant::now() >= retry_at
                );
                c.entries.push_back(hit);
                if !retry {
                    return;
                }
            }
            if c.pending.get(&station) == Some(&stamp) {
                return;
            }
            c.pending.insert(station, stamp.clone());
        }
        let reviews = self.reviews.clone();
        match &stamp {
            ReviewStamp::Planned { plan, step, .. } => {
                let (tx, rx) = oneshot::channel();
                self.handle.load_review(
                    ReviewKey::Planned {
                        plan: *plan,
                        step: step.clone(),
                    },
                    tx,
                );
                self.rt.spawn(async move {
                    // A dropped reply means the request never reached the store (a full
                    // queue): worth another try, unlike a row that is not there.
                    let outcome = match rx.await {
                        Ok(Some(l)) => Outcome::Ready(Box::new(l)),
                        Ok(None) => Outcome::Missing,
                        Err(_) => Outcome::Transient,
                    };
                    reviews.finish(station, stamp, outcome);
                });
            }
            ReviewStamp::Observed { .. } => {
                let handle = self.handle.clone();
                self.rt.spawn(async move {
                    let outcome =
                        observed_review(snap, station, stamp.clone(), reviews.clone(), handle)
                            .await;
                    reviews.finish(station, stamp, outcome);
                });
            }
        }
    }

    fn request_conversation(&self, who: ConvTarget) {
        if let Some(c) = &self.conversations {
            c.request(&self.rt, &self.handle, &self.handle.snapshot(), &who);
        }
    }

    fn conversation(&self, who: ConvTarget) -> ConvStatus {
        match &self.conversations {
            Some(c) => c.status(&self.handle.snapshot(), &who),
            None => ConvStatus::Missing,
        }
    }

    fn forget(&self, who: ConvTarget) {
        if let Some(c) = &self.conversations {
            c.forget(&self.handle.snapshot(), &who);
        }
    }

    fn saved_conversations(&self) -> Arc<Vec<SavedConversation>> {
        match &self.conversations {
            Some(c) => c.saved(&self.rt, &self.handle),
            None => Arc::default(),
        }
    }

    fn review(&self, station: StationId) -> ReviewStatus {
        let snap = self.handle.snapshot();
        let Some(stamp) = review_stamp(&snap, station, &self.reviews.src) else {
            // Only an observed stop has no stamp: no window yet, or no project path to read.
            return if observed_window(&snap, station).is_some() {
                ReviewStatus::Missing(ReviewMissing::Unreadable)
            } else {
                ReviewStatus::Loading
            };
        };
        let c = lock(&self.reviews.cache);
        let Some((_, _, r)) = c
            .entries
            .iter()
            .find(|(s, st, _)| *s == station && *st == stamp)
        else {
            return ReviewStatus::Loading;
        };
        match (r, &stamp) {
            (Entry::Ready(r), _) => ReviewStatus::Ready(r.clone()),
            (_, ReviewStamp::Planned { .. }) => ReviewStatus::Missing(ReviewMissing::NotSaved),
            (_, ReviewStamp::Observed { .. }) => ReviewStatus::Missing(ReviewMissing::Unreadable),
        }
    }
}

/// The board stamps commands with its snapshot's `now`, which can lag; the engine and the
/// decision log get the time the owner acted.
fn stamped(c: Command, now: chrono::DateTime<chrono::Utc>) -> Command {
    match c {
        Command::Assign {
            session, target, ..
        } => Command::Assign {
            session,
            target,
            at: now,
        },
        Command::Dismiss { alert, .. } => Command::Dismiss { alert, at: now },
        Command::Reopen { alert, .. } => Command::Reopen { alert, at: now },
        Command::LogDecision { alert, project, .. } => Command::LogDecision {
            alert,
            project,
            at: now,
        },
        Command::PlanGoal { project, goal, .. } => Command::PlanGoal {
            project,
            goal,
            at: now,
        },
        Command::RevisePlan { plan, feedback, .. } => Command::RevisePlan {
            plan,
            feedback,
            at: now,
        },
        Command::EditPlan { plan, .. } => Command::EditPlan { plan, at: now },
        Command::LaunchOne {
            project,
            tool,
            prompt,
            estimate_secs,
            ..
        } => Command::LaunchOne {
            project,
            tool,
            prompt,
            estimate_secs,
            at: now,
        },
        Command::SendToTrain { train, text, .. } => Command::SendToTrain {
            train,
            text,
            at: now,
        },
        Command::Redirect { train, text, .. } => Command::Redirect {
            train,
            text,
            at: now,
        },
        Command::TakeOver { train, force, .. } => Command::TakeOver {
            train,
            force,
            at: now,
        },
        Command::StopTrain { train, .. } => Command::StopTrain { train, at: now },
        Command::RetryStation { station, .. } => Command::RetryStation { station, at: now },
        c @ (Command::ExportPending
        | Command::PauseKeepAwake { .. }
        | Command::OpenWorktree { .. }
        | Command::RetryJob { .. }
        | Command::CancelQueued { .. }) => c,
    }
}

/// Argv only, never a shell. macOS uses the absolute `open` for the same reason as caffeinate:
/// an earlier `open` on PATH must not stand in for the system one.
fn reveal(dir: &Path) {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("/usr/bin/open");
        c.arg("-R");
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    match cmd.arg(dir).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => tracing::warn!(error = %e, "reveal failed"),
    }
}

/// F38: the board emits `Reveal(cwd)` raw; only an existing directory is revealed, by its
/// canonical path, so a stale or crafted cwd never reaches `open -R` / `xdg-open`.
pub fn reveal_target(cwd: &str) -> Option<PathBuf> {
    let p = std::fs::canonicalize(cwd).ok()?;
    p.is_dir().then_some(p)
}

/// Owner rows are the ones the console echoes as `▸ …` (a message, a redirect, a plan goal,
/// a stop).
fn console_row(r: &CardRow) -> ConsoleRow {
    ConsoleRow {
        text: r.text.clone(),
        owner: r.mark == Mark::Plain && r.text.starts_with("▸ "),
        mark: Some(mark_name(r.mark).into()),
    }
}

fn card_of(r: &ConsoleRow) -> CardRow {
    let mark = match r.mark.as_deref() {
        Some("done") => Mark::Done,
        Some("pending") => Mark::Pending,
        Some("needs") => Mark::Needs,
        Some("failed") => Mark::Failed,
        _ => Mark::Plain,
    };
    CardRow {
        mark,
        text: r.text.clone(),
    }
}

fn mark_name(m: Mark) -> &'static str {
    match m {
        Mark::Done => "done",
        Mark::Pending => "pending",
        Mark::Needs => "needs",
        Mark::Failed => "failed",
        Mark::Plain => "plain",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keep_awake::Holder;
    use crate::store_worker::StoreWorker;
    use pelhaim_core::Engine;
    use pelhaim_core::testkit::cfg;
    use pelhaim_store::Store;
    use std::time::{Duration, Instant};

    fn no_source() -> ReviewSource {
        ReviewSource {
            projects: BTreeMap::new(),
            agent_homes: Vec::new(),
            git_bin: PathBuf::from("/nonexistent/git"),
            limit: Duration::from_secs(10),
            retry_after: REVIEW_RETRY_AFTER,
            redact: false,
        }
    }

    fn t(hm: &str) -> Ts {
        pelhaim_core::testkit::ts(&format!("2026-12-23T{hm}Z"))
    }

    /// An observed session on `proj` in `cwd`, with stops at 10:01 and 10:20 (the first one
    /// closed by the second).
    fn observed_engine(cwd: Option<&Path>) -> (Engine, Vec<StationId>) {
        use pelhaim_core::testkit::{milestone, prompt, tag};
        use pelhaim_core::{Event, SessionKey, Tool};
        let mut e = Engine::new(cfg(&["proj"]), Default::default());
        let k = SessionKey::claude("S1");
        e.apply(Input::Event(Event::SessionDiscovered {
            key: k.clone(),
            tool: Tool::Claude,
            parent: None,
            path: PathBuf::from("/fixtures/S1.jsonl"),
            cwd: cwd.map(|c| c.to_string_lossy().into_owned()),
            repo: None,
            version: None,
            started: t("10:00:00"),
        }));
        tag(&mut e, &k, "pelhaim-project: proj\nGo");
        prompt(&mut e, &k, "Go", t("10:00:01"));
        milestone(&mut e, &k, "pelhaim-milestone: parser", t("10:01:00"));
        milestone(&mut e, &k, "pelhaim-milestone: tests", t("10:20:00"));
        let s = e.snapshot();
        let track = s.trains.values().find(|x| x.session == k).unwrap().track;
        let ids = s.tracks[&track].stations.clone();
        (e, ids)
    }

    #[test]
    fn observed_key_from_train_cwd_and_window() {
        let (e, ids) = observed_engine(Some(Path::new("/work/proj-wt")));
        let snap = e.snapshot();
        let mut src = no_source();
        assert_eq!(
            review_stamp(&snap, ids[0], &src),
            None,
            "no [[project]] path: nothing to look up"
        );
        src.projects
            .insert("proj".into(), PathBuf::from("/work/proj"));
        assert_eq!(
            review_stamp(&snap, ids[0], &src),
            Some(ReviewStamp::Observed {
                project: PathBuf::from("/work/proj"),
                cwd: Some(PathBuf::from("/work/proj-wt")),
                from: t("10:01:00"),
                to: t("10:20:00"),
            })
        );
        assert_eq!(
            review_stamp(&snap, ids[1], &src),
            None,
            "the open stop has no window"
        );
        assert_eq!(review_stamp(&snap, StationId(999), &src), None);

        let mut planned = snap.clone();
        let st = planned.stations.get_mut(&ids[0]).unwrap();
        st.plan = Some((PlanId(3), "b".into()));
        st.review_seq = 2;
        assert_eq!(
            review_stamp(&planned, ids[0], &src),
            Some(ReviewStamp::Planned {
                plan: PlanId(3),
                step: "b".into(),
                seq: 2,
            }),
            "a planned stop is keyed by its step and capture"
        );
    }

    fn real_git() -> PathBuf {
        let path = std::env::var_os("PATH").expect("PATH");
        std::env::split_paths(&path)
            .map(|d| d.join("git"))
            .find(|p| p.is_file())
            .expect("git on PATH")
    }

    #[cfg(unix)]
    #[test]
    fn observed_review_in_observe_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (home, repo) = (root.join("home"), root.join("proj"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let gitconfig = root.join("gitconfig");
        std::fs::write(
            &gitconfig,
            "[user]\n\tname = Pelhaim Test\n\temail = pelhaim-test@example.invalid\n\
             [commit]\n\tgpgsign = false\n",
        )
        .unwrap();
        let calls = root.join("calls.log");
        let wrapper = root.join("git");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\necho \"$*\" >> '{}'\nHOME='{}'; export HOME\n\
                 GIT_CONFIG_GLOBAL='{}'; export GIT_CONFIG_GLOBAL\n\
                 GIT_CONFIG_NOSYSTEM=1; export GIT_CONFIG_NOSYSTEM\nexec '{}' \"$@\"\n",
                calls.display(),
                home.display(),
                gitconfig.display(),
                real_git().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let git = |args: &[&str], at: Option<&str>| {
            let mut c = std::process::Command::new(&wrapper);
            c.arg("-C").arg(&repo).args(args);
            if let Some(at) = at {
                let date = t(at).to_rfc3339();
                c.env("GIT_COMMITTER_DATE", &date)
                    .env("GIT_AUTHOR_DATE", &date);
            }
            let out = c.output().unwrap();
            assert!(
                out.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q", "-b", "main"], None);
        // Made up; matches the AWS key shape only. The cached copy must be masked.
        let inside = "inside AKIAFAKEFAKEFAKEFAKE";
        for (msg, at) in [("before", "09:50:00"), (inside, "10:10:00")] {
            git(&["commit", "-q", "--allow-empty", "-m", msg], Some(at));
        }
        git(&["checkout", "-q", "-b", "other"], None);
        git(
            &["commit", "-q", "--allow-empty", "-m", "other branch"],
            Some("10:12:00"),
        );
        git(&["checkout", "-q", "main"], None);
        git(
            &["commit", "-q", "--allow-empty", "-m", "after"],
            Some("10:30:00"),
        );
        std::fs::remove_file(&calls).unwrap();

        let (engine, ids) = observed_engine(Some(&repo));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let store = Store::open(&root.join("data/pelhaim.db")).unwrap();
        let (tx, rx) = crate::engine_task::input_channel();
        let worker = StoreWorker::spawn(store, root.join("log.md"), Vec::new(), tx.clone());
        let handle = EngineHandle::spawn(
            rt.handle(),
            engine,
            worker,
            Holder::new(None, std::process::id(), false),
            (tx, rx),
        );
        let src = ReviewSource {
            projects: BTreeMap::from([("proj".to_string(), repo.clone())]),
            agent_homes: vec![root.join("claude-home"), root.join("codex-home")],
            git_bin: wrapper.clone(),
            limit: Duration::from_secs(30),
            retry_after: REVIEW_RETRY_AFTER,
            redact: true,
        };
        let b = Backend::new(handle, rt.handle().clone(), src);
        assert_eq!(b.review(ids[0]), ReviewStatus::Loading);
        let deadline = Instant::now() + Duration::from_secs(20);
        let got = loop {
            b.request_review(ids[0]);
            if let ReviewStatus::Ready(r) = b.review(ids[0]) {
                break r;
            }
            assert!(Instant::now() < deadline, "observed review never arrived");
            std::thread::sleep(Duration::from_millis(10));
        };
        let subjects: Vec<&str> = got
            .review
            .commits
            .iter()
            .map(|c| c.subject.as_str())
            .collect();
        assert_eq!(
            subjects,
            ["inside [redacted:aws]"],
            "the checked-out branch, inside the window, masked before it is cached"
        );
        assert!(got.review.approximate);
        assert!(got.review.files.is_empty() && got.decisions.is_empty());
        assert_eq!(
            got.review.key,
            ReviewKey::Observed {
                repo_dir: repo.clone(),
                from: t("10:01:00"),
                to: t("10:20:00"),
                branch_scope: pelhaim_core::review::BranchScope::Head,
            }
        );
        let logs = |calls: &Path| {
            std::fs::read_to_string(calls)
                .unwrap_or_default()
                .lines()
                .filter(|l| l.contains(" log "))
                .count()
        };
        assert_eq!(logs(&calls), 1);
        for _ in 0..5 {
            b.request_review(ids[0]);
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(logs(&calls), 1, "a cached review runs no second git log");
    }

    #[test]
    fn board_commands_are_restamped_with_the_real_time() {
        use pelhaim_core::testkit::ts;
        use pelhaim_core::{StationId, TrainId};
        let then = ts("2026-12-17T09:00:00Z");
        let now = ts("2026-12-17T09:00:07Z");
        assert_eq!(
            stamped(
                Command::PlanGoal {
                    project: "proj".into(),
                    goal: "Ship it".into(),
                    at: then,
                },
                now
            ),
            Command::PlanGoal {
                project: "proj".into(),
                goal: "Ship it".into(),
                at: now,
            }
        );
        assert_eq!(
            stamped(
                Command::TakeOver {
                    train: TrainId(3),
                    force: true,
                    at: then,
                },
                now
            ),
            Command::TakeOver {
                train: TrainId(3),
                force: true,
                at: now,
            }
        );
        assert_eq!(
            stamped(
                Command::RetryStation {
                    station: StationId(2),
                    at: then,
                },
                now
            ),
            Command::RetryStation {
                station: StationId(2),
                at: now,
            }
        );
        let open = Command::OpenWorktree { train: TrainId(3) };
        assert_eq!(stamped(open.clone(), now), open);
    }

    #[test]
    fn reveal_only_existing_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(reveal_target(file.to_str().unwrap()), None);
        assert_eq!(
            reveal_target(dir.path().join("missing").to_str().unwrap()),
            None
        );
        let got = reveal_target(dir.path().to_str().unwrap()).unwrap();
        assert_eq!(got, std::fs::canonicalize(dir.path()).unwrap());
        assert!(got.is_absolute());
    }

    #[test]
    fn pause_keep_awake_is_one_hour_and_waker_fires() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let store = Store::open(&dir.path().join("pelhaim.db")).unwrap();
        let (tx, rx) = crate::engine_task::input_channel();
        let worker = StoreWorker::spawn(store, dir.path().join("log.md"), Vec::new(), tx.clone());
        let engine = Engine::new(cfg(&["ethica"]), Default::default());
        let handle = EngineHandle::spawn(
            rt.handle(),
            engine,
            worker,
            Holder::new(None, std::process::id(), false),
            (tx, rx),
        );
        let b = Backend::new(handle, rt.handle().clone(), no_source());
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = woken.clone();
        b.set_waker(Box::new(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst)
        }));

        let before = chrono::Utc::now();
        b.perform(UiAction::PauseKeepAwake);
        let deadline = Instant::now() + Duration::from_secs(5);
        let until = loop {
            if let Some(u) = b.snapshot().keep_awake.paused_until {
                break u;
            }
            assert!(Instant::now() < deadline, "pause never reached the engine");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(until >= before + PAUSE_KEEP_AWAKE);
        assert!(until <= chrono::Utc::now() + PAUSE_KEEP_AWAKE);
        while !woken.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "waker never fired");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn spawned(
        engine: Engine,
        root: &Path,
        src: ReviewSource,
    ) -> (tokio::runtime::Runtime, Backend) {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let store = Store::open(&root.join("data/pelhaim.db")).unwrap();
        let (tx, rx) = crate::engine_task::input_channel();
        let worker = StoreWorker::spawn(store, root.join("log.md"), Vec::new(), tx.clone());
        let handle = EngineHandle::spawn(
            rt.handle(),
            engine,
            worker,
            Holder::new(None, std::process::id(), false),
            (tx, rx),
        );
        let b = Backend::new(handle, rt.handle().clone(), src);
        (rt, b)
    }

    fn settle(b: &Backend, station: StationId) -> ReviewStatus {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            b.request_review(station);
            match b.review(station) {
                ReviewStatus::Loading => {}
                s => return s,
            }
            assert!(Instant::now() < deadline, "the review never settled");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Follow-up 2026-12-23: "loading…" must end: a missing review says why.
    #[test]
    fn missing_reviews_say_why() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();

        let (engine, ids) = observed_engine(Some(&root));
        let (_rt, b) = spawned(engine, &root, no_source());
        assert_eq!(
            settle(&b, ids[0]),
            ReviewStatus::Missing(ReviewMissing::Unreadable),
            "no [[project]] path to read"
        );
        assert_eq!(
            b.review(ids[1]),
            ReviewStatus::Loading,
            "no window yet: nothing to say"
        );

        let (engine, ids) = observed_engine(Some(&root));
        let mut src = no_source();
        src.projects.insert("proj".into(), root.join("not-a-repo"));
        let (_rt2, b) = spawned(engine, &root, src);
        assert_eq!(
            settle(&b, ids[0]),
            ReviewStatus::Missing(ReviewMissing::Unreadable),
            "the project path is no repository"
        );

        let (e, _, c, _) = pelhaim_core::testkit::review_board();
        let (_rt3, b) = spawned(e, &root.join("planned"), no_source());
        assert_eq!(
            settle(&b, c),
            ReviewStatus::Missing(ReviewMissing::NotSaved),
            "a planned stop with no saved review"
        );
    }

    /// A repo in `root/proj` with one commit at 10:10 (inside `observed_engine`'s first
    /// stop), and a git wrapper whose first `fails` `git log` calls exit 1. Returns the
    /// wrapper, the repo and the file counting `git log` calls.
    #[cfg(unix)]
    fn flaky_git(root: &Path, fails: u32) -> (PathBuf, PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let (home, repo) = (root.join("home"), root.join("proj"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        let gitconfig = root.join("gitconfig");
        std::fs::write(
            &gitconfig,
            "[user]\n\tname = Pelhaim Test\n\temail = pelhaim-test@example.invalid\n",
        )
        .unwrap();
        let logs = root.join("logs.count");
        let wrapper = root.join("git");
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nHOME='{h}'; export HOME\nGIT_CONFIG_GLOBAL='{c}'; export GIT_CONFIG_GLOBAL\n\
                 GIT_CONFIG_NOSYSTEM=1; export GIT_CONFIG_NOSYSTEM\n\
                 case \" $* \" in *\" log \"*)\n  echo x >> '{l}'\n  \
                 if [ \"$(wc -l < '{l}')\" -le {fails} ]; then exit 1; fi;;\nesac\n\
                 exec '{g}' \"$@\"\n",
                h = home.display(),
                c = gitconfig.display(),
                l = logs.display(),
                g = real_git().display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let git = |args: &[&str]| {
            let date = t("10:10:00").to_rfc3339();
            let out = std::process::Command::new(real_git())
                .arg("-C")
                .arg(&repo)
                .args(args)
                .env("HOME", &home)
                .env("GIT_CONFIG_GLOBAL", &gitconfig)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_COMMITTER_DATE", &date)
                .env("GIT_AUTHOR_DATE", &date)
                .output()
                .unwrap();
            assert!(out.status.success(), "{args:?}");
        };
        git(&["init", "-q", "-b", "main"]);
        git(&["commit", "-q", "--allow-empty", "-m", "inside"]);
        (wrapper, repo, logs)
    }

    fn log_calls(logs: &Path) -> usize {
        std::fs::read_to_string(logs)
            .unwrap_or_default()
            .lines()
            .count()
    }

    /// Review fix 2026-12-23: a failed `git log` is retried after a back-off, not cached
    /// for good.
    #[cfg(unix)]
    #[test]
    fn transient_lookup_failure_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (wrapper, repo, logs) = flaky_git(&root, 2);
        let (engine, ids) = observed_engine(Some(&repo));
        let src = ReviewSource {
            projects: BTreeMap::from([("proj".to_string(), repo.clone())]),
            agent_homes: Vec::new(),
            git_bin: wrapper,
            limit: Duration::from_secs(30),
            retry_after: Duration::from_millis(50),
            redact: false,
        };
        let (_rt, b) = spawned(engine, &root, src);
        assert_eq!(
            settle(&b, ids[0]),
            ReviewStatus::Missing(ReviewMissing::Unreadable)
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        let got = loop {
            b.request_review(ids[0]);
            if let ReviewStatus::Ready(r) = b.review(ids[0]) {
                break r;
            }
            assert!(Instant::now() < deadline, "never retried to success");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(got.review.commits.len(), 1);
        assert_eq!(
            log_calls(&logs),
            3,
            "two failures, then the one that worked"
        );
    }

    /// ... and the retries are bounded.
    #[cfg(unix)]
    #[test]
    fn transient_retries_are_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (wrapper, repo, logs) = flaky_git(&root, u32::MAX);
        let (engine, ids) = observed_engine(Some(&repo));
        let src = ReviewSource {
            projects: BTreeMap::from([("proj".to_string(), repo.clone())]),
            agent_homes: Vec::new(),
            git_bin: wrapper,
            limit: Duration::from_secs(30),
            retry_after: Duration::from_millis(20),
            redact: false,
        };
        let (_rt, b) = spawned(engine, &root, src);
        let want = 1 + REVIEW_RETRIES as usize;
        let deadline = Instant::now() + Duration::from_secs(20);
        while log_calls(&logs) < want {
            b.request_review(ids[0]);
            assert!(Instant::now() < deadline, "only {} tries", log_calls(&logs));
            std::thread::sleep(Duration::from_millis(5));
        }
        for _ in 0..40 {
            b.request_review(ids[0]);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(log_calls(&logs), want, "no try after the last retry");
        assert_eq!(
            b.review(ids[0]),
            ReviewStatus::Missing(ReviewMissing::Unreadable)
        );
    }

    // M3c Task 9: conversations for the window.

    #[cfg(unix)]
    mod conv {
        use super::*;
        use crate::conversations::live::Live;
        use pelhaim_core::conversation::{ConvFile, ConvKind, Record, Src, envelope};
        use pelhaim_core::{Decision, DecisionId, OwnerEvent, SessionKey, Tool, Who};
        use pelhaim_store::ConvIndexRow;
        use std::os::unix::fs::PermissionsExt;

        pub struct Rig {
            pub dir: tempfile::TempDir,
            pub root: PathBuf,
            pub live: Arc<Live>,
            pub rt: tokio::runtime::Runtime,
            pub b: Backend,
            pub cmds: tokio::sync::mpsc::Receiver<ConvCmd>,
        }

        pub fn at() -> Ts {
            pelhaim_core::testkit::ts("2026-12-28T10:00:00Z")
        }

        pub fn line(text: &str) -> String {
            envelope(
                at(),
                &Src::Owner,
                &serde_json::json!({ "text": text }).to_string(),
            )
        }

        pub fn conv_file(key: &SessionKey, bytes: u64) -> ConvFile {
            ConvFile {
                key: key.clone(),
                project: "proj".into(),
                kind: ConvKind::Observed,
                tool: Some(Tool::Claude),
                bytes,
                first_at: at(),
                last_at: at(),
            }
        }

        /// Saved files as the writer leaves them (0700 folders, 0600 files), indexed in the
        /// store, plus `decisions`, before the backend starts.
        pub fn rig(engine: Engine, files: &[(&SessionKey, &str)], decisions: &[Decision]) -> Rig {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().canonicalize().unwrap();
            let root = base.join("data/conversations");
            let proj = root.join("proj");
            std::fs::create_dir_all(&proj).unwrap();
            for d in [&root, &proj] {
                std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
            }
            let mut store = Store::open(&base.join("data/pelhaim.db")).unwrap();
            for (key, body) in files {
                let name = pelhaim_core::conversation::key_file_name(key).unwrap();
                let path = proj.join(&name);
                std::fs::write(&path, body).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
                store
                    .conversation_upsert(
                        &conv_file(key, body.len() as u64),
                        &format!("proj/{name}"),
                        body.lines().count() as u64,
                    )
                    .unwrap();
            }
            for d in decisions {
                store
                    .append(&OwnerEvent::DecisionLogged(d.clone()), at())
                    .unwrap();
            }
            drop(store);
            let (rt, b) = spawned(engine, &base, no_source());
            let live = Arc::new(Live::default());
            let (tx, cmds) = tokio::sync::mpsc::channel(8);
            let b = b.with_conversations(root.clone(), Some(live.clone()), Some(tx));
            Rig {
                dir,
                root,
                live,
                rt,
                b,
                cmds,
            }
        }

        pub fn settle(b: &Backend, who: &ConvTarget) -> ConvStatus {
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                b.request_conversation(who.clone());
                match b.conversation(who.clone()) {
                    ConvStatus::Loading => {}
                    s => return s,
                }
                assert!(Instant::now() < deadline, "never loaded");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        pub fn ready(s: ConvStatus) -> Arc<LoadedConversationT> {
            match s {
                ConvStatus::Ready(l) => l,
                other => panic!("not loaded: {other:?}"),
            }
        }

        pub type LoadedConversationT = pelhaim_core::conversation::LoadedConversation;

        pub fn texts(l: &LoadedConversationT) -> Vec<String> {
            l.rows.iter().map(|r| r.text.clone()).collect()
        }

        pub fn decision(id: i64) -> Decision {
            Decision {
                id: DecisionId(id),
                project: "proj".into(),
                date: chrono::NaiveDate::from_ymd_opt(2026, 12, 28).unwrap(),
                title: format!("decision {id}"),
                why: "why".into(),
                who: Who::Owner,
                origin: Origin::Local,
                source_alert: Some(pelhaim_core::AlertId(format!("q:{id}"))),
                written_to_md: false,
                project_name: None,
                plan_step: None,
                session: None,
            }
        }

        fn empty_engine() -> Engine {
            Engine::new(cfg(&["proj"]), Default::default())
        }

        #[test]
        fn conversation_loads_tail_only() {
            let k = SessionKey::claude("BIG");
            let pad = "x".repeat(1000);
            let mut body = String::with_capacity(51 << 20);
            let mut n = 0usize;
            while body.len() < 50 << 20 {
                body.push_str(&line(&format!("{n:08} {pad}")));
                body.push('\n');
                n += 1;
            }
            let r = rig(empty_engine(), &[(&k, &body)], &[]);
            let l = ready(settle(&r.b, &ConvTarget::Saved(k)));
            assert!(l.earlier, "a cut read says so");
            let read: usize = l.rows.len() * (line("").len() + pad.len() + 10);
            assert!(
                read <= crate::conversations::read::TAIL_BYTES as usize,
                "{read} bytes"
            );
            assert!(l.rows.len() > 1000);
            assert!(
                l.rows
                    .last()
                    .unwrap()
                    .text
                    .starts_with(&format!("{:08}", n - 1)),
                "the newest row is last"
            );
        }

        #[test]
        fn live_rows_appended() {
            let k = SessionKey::claude("S1");
            let body = format!("{}\n{}\n", line("one"), line("two"));
            let r = rig(empty_engine(), &[(&k, &body)], &[]);
            let who = ConvTarget::Saved(k.clone());
            let first = ready(settle(&r.b, &who));
            assert_eq!(texts(&first), ["one", "two"]);
            assert!(r.live.watching(&k), "an open view watches its session");
            let row = ConvIndexRow {
                conv: conv_file(&k, body.len() as u64),
                file: "proj/x".into(),
                records: 2,
            };
            let rec = |t: &str| Record::new(at(), Src::Owner, serde_json::json!({ "text": t }));
            // What the read already covered is not added twice.
            r.live.push(&k, &row, 0, rec("one"));
            r.live.push(&k, &row, body.len() as u64, rec("three"));
            r.live.push(&k, &row, body.len() as u64 + 40, rec("four"));
            let got = ready(r.b.conversation(who.clone()));
            assert_eq!(texts(&got), ["one", "two", "three", "four"]);
            assert_eq!(
                got.load, first.load,
                "live appends keep the read's numbering"
            );
            assert_eq!(
                texts(&ready(r.b.conversation(who))),
                ["one", "two", "three", "four"]
            );
        }

        #[test]
        fn live_rows_capped() {
            use crate::conversations::live::LIVE_RECORDS;
            let k = SessionKey::claude("S1");
            let body = format!("{}\n{}\n", line("one"), line("two"));
            let r = rig(empty_engine(), &[(&k, &body)], &[]);
            let who = ConvTarget::Saved(k.clone());
            ready(settle(&r.b, &who));
            let row = ConvIndexRow {
                conv: conv_file(&k, body.len() as u64),
                file: "proj/x".into(),
                records: 2,
            };
            let extra = LIVE_RECORDS + 5;
            for i in 0..extra {
                let rec = Record::new(
                    at(),
                    Src::Owner,
                    serde_json::json!({ "text": format!("live {i}") }),
                );
                r.live
                    .push(&k, &row, body.len() as u64 + i as u64 * 10, rec);
                if i % 500 == 0 {
                    r.b.conversation(who.clone());
                }
            }
            let l = ready(r.b.conversation(who));
            assert_eq!(
                l.rows.len(),
                2 + LIVE_RECORDS,
                "read rows plus the live cap"
            );
            assert!(l.earlier);
            assert_eq!(
                (l.earlier_records, l.trimmed),
                (5, 5),
                "whole records, counted as such"
            );
            assert_eq!(l.rows.last().unwrap().text, format!("live {}", extra - 1));
        }

        #[test]
        fn saved_session_loads_without_train() {
            let k = SessionKey::claude("GONE");
            let r = rig(empty_engine(), &[(&k, &(line("hello") + "\n"))], &[]);
            assert!(r.b.snapshot().trains.is_empty());
            let l = ready(settle(&r.b, &ConvTarget::Saved(k.clone())));
            assert_eq!(texts(&l), ["hello"]);
            assert_eq!(l.file.key, k);
            assert!(!l.earlier);
            let saved = {
                let deadline = Instant::now() + Duration::from_secs(20);
                loop {
                    let s = r.b.saved_conversations();
                    if !s.is_empty() {
                        break s;
                    }
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
            };
            assert_eq!(saved[0].file.key, k);
            assert_eq!(saved[0].first.as_deref(), Some("hello"));
        }

        /// A decision landing anywhere on the board reloads the decisions only: the rows,
        /// their read (`load`) and so a view's selection stay.
        #[test]
        fn new_decision_reloads_decisions_only() {
            let k = SessionKey::claude("S1");
            let mut first = decision(1);
            first.session = Some(k.clone());
            let r = rig(empty_engine(), &[(&k, &(line("hi") + "\n"))], &[first]);
            let who = ConvTarget::Saved(k.clone());
            let before = ready(settle(&r.b, &who));
            assert_eq!(before.decisions.len(), 1);
            let mut second = decision(2);
            second.session = Some(k.clone());
            Store::open(&r.dir.path().canonicalize().unwrap().join("data/pelhaim.db"))
                .unwrap()
                .append(&OwnerEvent::DecisionLogged(second.clone()), at())
                .unwrap();
            let mut snap = (*r.b.snapshot()).clone();
            snap.decisions_recent = vec![second];
            let convs = r.b.conversations.clone().unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let after = loop {
                convs.request(r.rt.handle(), &r.b.handle, &snap, &who);
                let l = ready(convs.status(&snap, &who));
                if l.decisions.len() == 2 {
                    break l;
                }
                assert!(Instant::now() < deadline, "decisions never reloaded");
                std::thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(after.load, before.load, "no fresh read of the file");
            assert!(
                Arc::ptr_eq(&after.rows[0], &before.rows[0]),
                "the rows are the same"
            );
            assert_eq!(after.decisions[0].id.0, 2, "newest first");
        }

        #[test]
        fn decisions_by_plan_step_and_session() {
            let k = SessionKey::claude("S1");
            let mut on_session = decision(1);
            on_session.session = Some(k.clone());
            let mut on_step = decision(2);
            on_step.plan_step = Some((PlanId(7), "a".into()));
            let mut newer = decision(3);
            newer.session = Some(k.clone());
            let unrelated = decision(4);
            let r = rig(
                empty_engine(),
                &[(&k, &(line("hi") + "\n"))],
                &[on_session, on_step, newer, unrelated],
            );
            let l = ready(settle(&r.b, &ConvTarget::Saved(k.clone())));
            let ids: Vec<i64> = l.decisions.iter().map(|d| d.id.0).collect();
            assert_eq!(ids, [3, 1], "the session's decisions, newest first");
            let handle = r.b.handle.clone();
            let found = r.rt.block_on(window::decisions(
                &handle,
                Some(k),
                vec![(PlanId(7), "a".into())],
            ));
            let ids: Vec<i64> = found.iter().map(|d| d.id.0).collect();
            assert_eq!(ids, [1, 2, 3], "a launched train's steps too, oldest first");
        }

        #[test]
        fn forget_sends_command_and_drops_cache() {
            let k = SessionKey::claude("S1");
            let mut r = rig(empty_engine(), &[(&k, &(line("secret plan") + "\n"))], &[]);
            let who = ConvTarget::Saved(k.clone());
            ready(settle(&r.b, &who));
            r.b.forget(who.clone());
            match r.cmds.try_recv() {
                Ok(ConvCmd::Forget(crate::conversations::forget::Selector::Session(s))) => {
                    assert_eq!(s, k)
                }
                _ => panic!("no forget command"),
            }
            assert_eq!(r.b.conversation(who.clone()), ConvStatus::Missing);
            r.b.request_conversation(who.clone());
            assert_eq!(r.b.conversation(who), ConvStatus::Missing);
        }

        #[test]
        fn missing_file_is_missing() {
            let (k, gone) = (SessionKey::claude("NONE"), SessionKey::claude("GONE"));
            let r = rig(empty_engine(), &[(&gone, &(line("x") + "\n"))], &[]);
            assert_eq!(settle(&r.b, &ConvTarget::Saved(k)), ConvStatus::Missing);
            let name = pelhaim_core::conversation::key_file_name(&gone).unwrap();
            std::fs::remove_file(r.root.join("proj").join(name)).unwrap();
            assert_eq!(settle(&r.b, &ConvTarget::Saved(gone)), ConvStatus::Missing);
            assert!(r.dir.path().exists());
        }
    }
}
