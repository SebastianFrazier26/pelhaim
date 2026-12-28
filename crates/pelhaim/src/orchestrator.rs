use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use pelhaim_adapters::conv::{ConvSink, Origin, RawLine};
use pelhaim_adapters::launch::{
    ClaudeLaunch, CodexLaunch, Grace, TrainHandle, spawn_claude, spawn_codex,
};
use pelhaim_core::conversation::ConvKind;
use pelhaim_core::review::Captured;
use pelhaim_core::{
    AlertId, Input, Job, LaunchSpec, OrchEvent, Plan, PlanId, PlanRequest, PrSpec, SessionKey,
    Signal, Tool, TrainId, WorktreeReq, format_train_number,
};
use pelhaim_store::decision_log::open_decisions;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::checks::run_checks;
use crate::config::Config;
use crate::conversations::ConvCmd;
use crate::engine_task::JobRunner;
use crate::env::{Env, expand_tilde};
use crate::git::{ApprovedPush, Git, GitLimits, WorktreeOutcome};
use crate::group::{GroupGuard, limit_text};
use crate::plan_file;
use crate::policy;
use crate::prompts::{PLAN_SCHEMA, planner_prompt, steps_from_planner, train_prompt};
use crate::run::log_projects;
use crate::terminal::{editor_argv, open_argv, write_script};

const EVENTS: usize = 1024;
const EDIT_POLL: Duration = Duration::from_millis(500);
const EDIT_WATCH: Duration = Duration::from_secs(3600);
/// What a resumed session is told when the engine sends no feedback (as Codex's resume).
const CONTINUE: &str = "Continue the step.";
const NO_PROCESS: &str = "pelhaim runs no process for this train (it may have restarted since)";

/// Runs the engine's jobs (plan Task 14): planners, git, checks, launched trains, the
/// take-over terminal and the plan editor. `run` never blocks: each job is a task on `rt`,
/// and a train's jobs run in order on that train's own lane. Dropping the orchestrator
/// kills every child it spawned, except a take-over terminal (spawned detached on purpose).
pub struct Orchestrator {
    rt: tokio::runtime::Handle,
    shared: Arc<Shared>,
    events: mpsc::Sender<OrchEvent>,
    lanes: HashMap<TrainId, mpsc::UnboundedSender<Job>>,
    tasks: Vec<JoinHandle<()>>,
    edits: HashMap<PlanId, JoinHandle<()>>,
    forwarder: JoinHandle<()>,
}

struct Shared {
    cfg: Config,
    data_dir: PathBuf,
    worktree_root: PathBuf,
    decision_log: PathBuf,
    exe: PathBuf,
    claude_bin: PathBuf,
    codex_bin: PathBuf,
    git_bin: PathBuf,
    gh_bin: PathBuf,
    roots: BTreeMap<String, PathBuf>,
    visual: Option<String>,
    editor: Option<String>,
    shell: String,
    grace: Mutex<Option<Grace>>,
    edit_poll: Mutex<Duration>,
    git_limits: Mutex<GitLimits>,
    live: Mutex<HashMap<TrainId, Live>>,
    train_base: crate::train_env::Base,
    conv: Mutex<Option<ConvFeed>>,
}

/// The conversation writer's feed and commands (M3c): trains', the planner's and the
/// owner's lines go to `sink`; launched keys and take-overs go to `cmds`.
#[derive(Clone)]
pub struct ConvFeed {
    pub sink: ConvSink,
    pub cmds: mpsc::Sender<ConvCmd>,
}

struct Live {
    handle: Arc<TrainHandle>,
    tool: Tool,
    worktree: PathBuf,
    number: u16,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Where a bare name that is not on the `PATH` of `env` resolves to. It has a separator,
/// so the OS never searches the process's own `PATH` for it and the spawn fails.
const NOT_ON_PATH: &str = "/pelhaim-not-on-PATH";

/// A bare name is looked up on the `PATH` of `env` only. Leaving a miss bare would let the
/// OS find it on the process's real `PATH`: a test rig without a fake `gh` ran the real one
/// that way (2026-12-17).
pub(crate) fn resolve_bin(name: &str, env: &dyn Env) -> PathBuf {
    if name.contains('/') {
        return expand_tilde(name, env);
    }
    env.var("PATH")
        .into_iter()
        .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
        .map(|d| d.join(name))
        .find(|p| p.is_file())
        .unwrap_or_else(|| Path::new(NOT_ON_PATH).join(name))
}

impl Orchestrator {
    pub fn new(
        cfg: &Config,
        env: &dyn Env,
        exe: PathBuf,
        back: mpsc::Sender<Input>,
        rt: tokio::runtime::Handle,
    ) -> Orchestrator {
        let roots = cfg
            .project
            .iter()
            .filter_map(|p| Some((p.slug.clone(), expand_tilde(p.path.as_deref()?, env))))
            .collect();
        let shared = Arc::new(Shared {
            cfg: cfg.clone(),
            data_dir: Config::data_dir(env),
            worktree_root: cfg.worktree_root(env),
            decision_log: cfg.decision_log_path(env),
            exe,
            claude_bin: resolve_bin(&cfg.launch.claude_bin, env),
            codex_bin: resolve_bin(&cfg.launch.codex_bin, env),
            git_bin: resolve_bin("git", env),
            gh_bin: resolve_bin("gh", env),
            roots,
            visual: env.var("VISUAL"),
            editor: env.var("EDITOR"),
            shell: env.var("SHELL").unwrap_or_else(|| "/bin/sh".to_string()),
            grace: Mutex::new(None),
            edit_poll: Mutex::new(EDIT_POLL),
            git_limits: Mutex::new(GitLimits::default()),
            live: Mutex::new(HashMap::new()),
            train_base: crate::train_env::Base {
                path: env.var("PATH"),
                home: env.home(),
                xdg_config_home: env.var("XDG_CONFIG_HOME"),
                git_config_global: env.var("GIT_CONFIG_GLOBAL"),
                git_config_count: env
                    .var("GIT_CONFIG_COUNT")
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0),
            },
            conv: Mutex::new(None),
        });
        let (events, mut rx) = mpsc::channel::<OrchEvent>(EVENTS);
        let sh = shared.clone();
        let forwarder = rt.spawn(async move {
            while let Some(e) = rx.recv().await {
                log_event(&e);
                sh.note_launched_key(&e).await;
                if back.send(Input::Orch(e)).await.is_err() {
                    break;
                }
            }
        });
        Orchestrator {
            rt,
            shared,
            events,
            lanes: HashMap::new(),
            tasks: Vec::new(),
            edits: HashMap::new(),
            forwarder,
        }
    }

    pub fn run(&mut self, job: Job) {
        self.tasks.retain(|t| !t.is_finished());
        if let Some(train) = train_of(&job) {
            let lane = self.lane(train);
            if let Err(mpsc::error::SendError(job)) = lane.send(job) {
                self.lanes.remove(&train);
                let _ = self.lane(train).send(job);
            }
            return;
        }
        let (sh, ev) = (self.shared.clone(), self.events.clone());
        if let Job::EditPlan(plan) = job {
            let id = plan.id;
            if let Some(old) = self.edits.remove(&id) {
                old.abort();
            }
            self.edits
                .insert(id, self.rt.spawn(edit_plan(sh, ev, plan)));
            return;
        }
        self.tasks.push(self.rt.spawn(other_job(sh, ev, job)));
    }

    fn lane(&mut self, train: TrainId) -> mpsc::UnboundedSender<Job> {
        if let Some(tx) = self.lanes.get(&train) {
            return tx.clone();
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<Job>();
        let (sh, ev) = (self.shared.clone(), self.events.clone());
        self.tasks.push(self.rt.spawn(async move {
            while let Some(job) = rx.recv().await {
                train_job(&sh, &ev, job).await;
            }
        }));
        self.lanes.insert(train, tx.clone());
        tx
    }

    /// Feeds the conversation writer from now on: trains', the planner's and the owner's
    /// lines, and the keys whose observe copy it drops.
    pub fn set_conversations(&mut self, feed: ConvFeed) {
        *lock(&self.shared.conv) = Some(feed);
    }

    /// Test hook: the stop and shutdown waits for every train launched from now on.
    #[doc(hidden)]
    pub fn set_grace(&mut self, grace: Grace) {
        *lock(&self.shared.grace) = Some(grace);
    }

    /// Test hook: how often the plan editor's file is polled (500 ms by default).
    #[doc(hidden)]
    pub fn set_edit_poll(&mut self, every: Duration) {
        *lock(&self.shared.edit_poll) = every;
    }

    /// Test hook: the time limits on `git` and `gh` calls (10 and 2 minutes by default).
    #[doc(hidden)]
    pub fn set_git_limits(&mut self, limits: GitLimits) {
        *lock(&self.shared.git_limits) = limits;
    }

    /// Test hook (rulings 2026-11-25): reaches a train's handle, e.g. for `fail_next_shutdown`.
    #[doc(hidden)]
    pub fn handle(&self, train: TrainId) -> Option<Arc<TrainHandle>> {
        lock(&self.shared.live)
            .get(&train)
            .map(|l| l.handle.clone())
    }
}

impl JobRunner for Orchestrator {
    fn run(&mut self, job: Job) {
        Orchestrator::run(self, job);
    }
}

impl Drop for Orchestrator {
    /// Aborting a task drops what it holds: a train's lane its handle clone, a check or a
    /// planner its child, whose guards SIGKILL the process group; clearing `live` drops the
    /// last handles, whose supervisors then kill and reap their trains.
    fn drop(&mut self) {
        self.lanes.clear();
        for t in self.tasks.drain(..) {
            t.abort();
        }
        for (_, t) in self.edits.drain() {
            t.abort();
        }
        lock(&self.shared.live).clear();
        self.forwarder.abort();
    }
}

fn train_of(job: &Job) -> Option<TrainId> {
    match job {
        Job::Launch(spec) => Some(spec.train),
        Job::Send { train, .. }
        | Job::ReplyPermission { train, .. }
        | Job::TakeOver { train, .. }
        | Job::Stop { train }
        | Job::EndProcess { train } => Some(*train),
        Job::Plan(_)
        | Job::EditPlan(_)
        | Job::PrepareWorktree(_)
        | Job::RetryMerge { .. }
        | Job::RunChecks { .. }
        | Job::VerifyRefs { .. }
        | Job::FillPrs { .. }
        | Job::PushAndOpenPrs { .. }
        | Job::RemoveWorktree { .. }
        | Job::CaptureReview { .. }
        | Job::OpenTerminal { .. }
        | Job::RetryConversations => None,
    }
}

/// Ids, kinds and station names only: signal summaries, questions and failure reasons can
/// carry agent text, which never goes to the log.
fn log_event(e: &OrchEvent) {
    match e {
        OrchEvent::Signal { train, signal } => {
            let (kind, station) = match signal {
                Signal::StepComplete { station, .. } => ("step_complete", station.as_str()),
                Signal::Ask { .. } => ("ask", ""),
                Signal::Park { .. } => ("park", ""),
                Signal::RequestPush { .. } => ("request_push", ""),
            };
            // The engine ignores a signal for another station or a second one in a turn;
            // core does no IO, so every signal is logged here.
            tracing::info!(train = train.0, kind, station, "train signal");
        }
        OrchEvent::JobFailed { what, train, .. } => {
            tracing::warn!(
                what = what.as_str(),
                train = train.map(|t| t.0),
                "job failed"
            );
        }
        OrchEvent::PrsFillFailed { .. } => {
            tracing::warn!(what = "fill pull requests", "job failed");
        }
        OrchEvent::RefsCheckFailed { station, .. } => {
            tracing::warn!(what = "verify refs", station = station.0, "job failed");
        }
        OrchEvent::ReviewCaptureFailed { station, .. } => {
            tracing::warn!(what = "capture review", station = station.0, "job failed");
        }
        // The reason can name a path, so only the kind is logged.
        OrchEvent::ConversationsFailed { .. } => {
            tracing::warn!("saving conversations stopped");
        }
        OrchEvent::ConversationsResumed => tracing::info!("saving conversations resumed"),
        _ => {}
    }
}

async fn send(ev: &mpsc::Sender<OrchEvent>, e: OrchEvent) {
    let _ = ev.send(e).await;
}

async fn job_failed(
    ev: &mpsc::Sender<OrchEvent>,
    what: &str,
    train: Option<TrainId>,
    reason: impl Into<String>,
) {
    send(
        ev,
        OrchEvent::JobFailed {
            what: what.to_string(),
            train,
            reason: reason.into(),
        },
    )
    .await;
}

impl Shared {
    fn conv(&self) -> Option<ConvFeed> {
        lock(&self.conv).clone()
    }

    /// A launched train's, a Codex thread's or the planner's key: the writer drops observe's
    /// copy of that session (the launch stream is saved instead).
    async fn note_launched_key(&self, e: &OrchEvent) {
        if let OrchEvent::Exited { train, .. } | OrchEvent::ProcessEnded { train } = e {
            if let Some(c) = self.conv() {
                let _ = c.cmds.send(ConvCmd::TrainEnded(*train)).await;
            }
            return;
        }
        let key = match e {
            OrchEvent::Launched { key: Some(k), .. }
            | OrchEvent::ThreadKnown { key: k, .. }
            | OrchEvent::PlannerStarted { key: k, .. } => k,
            _ => return,
        };
        if let Some(c) = self.conv() {
            let _ = c.cmds.send(ConvCmd::Launched(key.clone())).await;
        }
    }

    /// What pelhaim writes to a train, saved before it is sent, so the owner's side is kept
    /// even where the CLI stream does not echo it. A Codex train's key may not be known yet:
    /// the writer holds the line under the train.
    async fn save_owner(
        &self,
        train: TrainId,
        key: Option<SessionKey>,
        number: u16,
        text: &str,
        how: &str,
    ) {
        let Some(c) = self.conv() else {
            return;
        };
        let rec = serde_json::json!({
            "text": text,
            "to": format_train_number(number),
            "how": how,
        });
        let line = RawLine {
            origin: Origin::Owner { train: Some(train) },
            key,
            line: rec.to_string().into_bytes(),
        };
        let _ = c.sink.send(line).await;
    }

    /// The planner's conversation, under its project: the prompt pelhaim wrote to its stdin
    /// (in the stream's user-message shape, so it reads as the asking side), then its output.
    async fn save_planner(&self, key: &SessionKey, project: &str, line: Vec<u8>) {
        let Some(c) = self.conv() else {
            return;
        };
        let raw = RawLine {
            origin: Origin::Launch {
                kind: ConvKind::Planner,
                train: None,
                project: Some(project.to_string()),
            },
            key: Some(key.clone()),
            line,
        };
        let _ = c.sink.send(raw).await;
    }

    fn git(&self, slug: &str) -> Result<Git, String> {
        let p = self.cfg.launch_project(slug).map_err(|e| e.to_string())?;
        let root = self
            .roots
            .get(slug)
            .cloned()
            .ok_or_else(|| format!("project {slug} has no path"))?;
        Ok(Git {
            root,
            base_branch: p.base_branch.clone(),
            branch_prefix: self.cfg.git.branch_prefix.clone(),
            git_bin: self.git_bin.clone(),
            gh_bin: self.gh_bin.clone(),
            limits: *lock(&self.git_limits),
            repo: p.repo.clone(),
        })
    }

    fn live(&self, train: TrainId) -> Option<(Arc<TrainHandle>, Tool, PathBuf, u16)> {
        lock(&self.live)
            .get(&train)
            .map(|l| (l.handle.clone(), l.tool, l.worktree.clone(), l.number))
    }

    fn scripts_dir(&self) -> PathBuf {
        self.data_dir.join("terminal")
    }

    /// Per launched step: a plan step id is a file name inside, and two plans can share one.
    fn launch_dir(&self, spec: &LaunchSpec) -> PathBuf {
        let leaf = spec.worktree.file_name().map_or_else(
            || format!("train-{}", spec.train.0),
            |n| n.to_string_lossy().into_owned(),
        );
        self.data_dir.join("launch").join(&spec.project).join(leaf)
    }
}

async fn train_job(sh: &Arc<Shared>, ev: &mpsc::Sender<OrchEvent>, job: Job) {
    match job {
        Job::Launch(spec) => launch(sh, ev, spec).await,
        Job::Send {
            train,
            text,
            redirect,
        } => match sh.live(train) {
            None => job_failed(ev, "send", Some(train), NO_PROCESS).await,
            Some((h, _, _, number)) => {
                let how = if redirect { "redirect" } else { "message" };
                sh.save_owner(train, h.session(), number, &text, how).await;
                if let Err(e) = h.send(&text).await {
                    job_failed(ev, "send", Some(train), e.to_string()).await;
                }
            }
        },
        Job::ReplyPermission {
            train,
            request_id,
            allow,
        } => match sh.live(train) {
            None => job_failed(ev, "permission reply", None, NO_PROCESS).await,
            Some((h, tool, ..)) => {
                if tool == Tool::Codex {
                    // `codex exec --json` has no approval channel (S13): the reply goes nowhere.
                    tracing::warn!(train = train.0, "permission reply to a Codex train dropped");
                }
                if let Err(e) = h.reply_permission(&request_id, allow).await {
                    job_failed(ev, "permission reply", None, e.to_string()).await;
                }
            }
        },
        Job::Stop { train } => match sh.live(train) {
            None => send(ev, OrchEvent::NothingToStop { train }).await,
            Some((h, ..)) => h.interrupt().await,
        },
        Job::TakeOver { train, force } => take_over(sh, ev, train, force).await,
        Job::EndProcess { train } => end_process(sh, ev, train).await,
        other => other_job(sh.clone(), ev.clone(), other).await,
    }
}

async fn launch(sh: &Arc<Shared>, ev: &mpsc::Sender<OrchEvent>, spec: LaunchSpec) {
    let train = spec.train;
    let policy = policy::resolve(&sh.cfg, &spec.project);
    if let Some(why) = policy.launch_refusal() {
        return job_failed(ev, "launch", Some(train), why).await;
    }
    // A retry of a station whose process is still up (an error event, failed checks): only
    // one process may drive a session, and the old one's exit must not fail the new launch.
    if let Some((old, ..)) = sh.live(train) {
        old.mark_closing_for_takeover();
        if let Err(e) = old.shutdown(false).await {
            old.clear_closing_for_takeover();
            let why = format!("the train's previous process did not stop: {e}");
            return job_failed(ev, "launch", Some(train), why).await;
        }
        lock(&sh.live).remove(&train);
    }
    let dir = sh.launch_dir(&spec);
    let push_urls = match sh.git(&spec.project) {
        Ok(git) => git.push_urls().await,
        Err(_) => Vec::new(),
    };
    // Owner 2026-12-21: no train starts without the push block in its environment.
    let env = match crate::train_env::prepare(&dir.join("env"), &sh.train_base, &push_urls) {
        Ok(env) => env,
        Err(e) => {
            return job_failed(ev, "launch", Some(train), format!("train environment: {e}")).await;
        }
    };
    let spawned = match spec.tool {
        Tool::Claude => {
            let session_id = uuid::Uuid::new_v4().to_string();
            let key = spec
                .resume
                .clone()
                .unwrap_or_else(|| SessionKey::claude(&session_id));
            // Before the spawn, so the engine owns the key before observe can see its file.
            send(
                ev,
                OrchEvent::Launched {
                    train,
                    key: Some(key.clone()),
                },
            )
            .await;
            // A resumed session already holds the step's prompt; it gets the feedback, as
            // Codex's `exec resume` does.
            let prompt = match &spec.resume {
                Some(_) => spec
                    .feedback
                    .clone()
                    .unwrap_or_else(|| CONTINUE.to_string()),
                None => train_prompt(&spec),
            };
            sh.save_owner(train, Some(key), spec.train_number, &prompt, "first_prompt")
                .await;
            let l = ClaudeLaunch {
                bin: sh.claude_bin.clone(),
                exe: sh.exe.clone(),
                mcp_dir: dir,
                permission_args: policy::claude_permission_args(&policy),
                max_budget_usd: sh.cfg.launch.max_budget_usd,
                env,
            };
            let sink = sh.conv().map(|c| c.sink);
            spawn_claude(&l, &spec, &session_id, &prompt, ev.clone(), sink).await
        }
        Tool::Codex => {
            send(ev, OrchEvent::Launched { train, key: None }).await;
            let prompt = match &spec.resume {
                Some(_) => spec
                    .feedback
                    .clone()
                    .unwrap_or_else(|| CONTINUE.to_string()),
                None => train_prompt(&spec),
            };
            let key = spec.resume.clone();
            sh.save_owner(train, key, spec.train_number, &prompt, "first_prompt")
                .await;
            let l = CodexLaunch {
                bin: sh.codex_bin.clone(),
                schema_dir: dir,
                permission_args: policy::codex_permission_args(&policy),
                env,
            };
            let sink = sh.conv().map(|c| c.sink);
            spawn_codex(&l, &spec, &train_prompt(&spec), ev.clone(), sink).await
        }
    };
    match spawned {
        Ok(handle) => {
            if let Some(g) = *lock(&sh.grace) {
                handle.set_grace(g);
            }
            lock(&sh.live).insert(
                train,
                Live {
                    handle: Arc::new(handle),
                    tool: spec.tool,
                    worktree: spec.worktree.clone(),
                    number: spec.train_number,
                },
            );
        }
        Err(e) => job_failed(ev, "launch", Some(train), e.to_string()).await,
    }
}

/// The staged shutdown: stdin closed (Claude exits after its turn, Codex runs no more
/// resumes), then SIGINT, then SIGKILL to the group. Its exit is reported as usual; the
/// engine ignores it for a Done station.
async fn end_process(sh: &Arc<Shared>, ev: &mpsc::Sender<OrchEvent>, train: TrainId) {
    if let Some((handle, ..)) = sh.live(train) {
        if let Err(e) = handle.shutdown(false).await {
            return job_failed(ev, "stop the finished agent", None, e.to_string()).await;
        }
        lock(&sh.live).remove(&train);
    }
    send(ev, OrchEvent::ProcessEnded { train }).await;
}

/// Rulings 2026-11-25: the terminal opens only once the process is reaped, so two
/// processes never own one session; a failed shutdown clears the mark and opens nothing.
async fn take_over(sh: &Arc<Shared>, ev: &mpsc::Sender<OrchEvent>, train: TrainId, force: bool) {
    let Some((handle, tool, worktree, number)) = sh.live(train) else {
        return job_failed(ev, "take-over", None, NO_PROCESS).await;
    };
    let Some(session) = handle.session() else {
        return job_failed(
            ev,
            "take-over",
            None,
            "the Codex thread is not known yet; try again once the train has started",
        )
        .await;
    };
    handle.mark_closing_for_takeover();
    if let Err(e) = handle.shutdown(force).await {
        handle.clear_closing_for_takeover();
        return job_failed(ev, "take-over", None, e.to_string()).await;
    }
    lock(&sh.live).remove(&train);
    drop(handle);
    // Observe follows the session in the owner's terminal, so it saves it from here on.
    if let Some(c) = sh.conv() {
        let _ = c.cmds.send(ConvCmd::TakenOver(session.clone())).await;
    }
    let argv = match tool {
        Tool::Claude => vec![
            sh.cfg.launch.claude_bin.clone(),
            "--resume".to_string(),
            session.session_id().to_string(),
        ],
        Tool::Codex => vec![
            sh.cfg.launch.codex_bin.clone(),
            "resume".to_string(),
            session.session_id().to_string(),
        ],
    };
    let name = format!("takeover-{}-{}", format_train_number(number), train.0);
    let opened = write_script(&sh.scripts_dir(), &name, &worktree, &argv)
        .map_err(|e| e.to_string())
        .and_then(|script| open_detached(&open_argv(&sh.cfg.launch.takeover_terminal, &script)));
    // pelhaim has let the session go either way; observe follows it from here.
    send(ev, OrchEvent::TakenOver { train }).await;
    if let Err(e) = opened {
        job_failed(ev, "open the take-over terminal", None, e).await;
    }
}

/// The one deliberate exception to kill-on-drop: the owner's terminal must outlive pelhaim.
/// Its own process group keeps a group kill of ours off it; tokio reaps it if it exits.
fn open_detached(argv: &[String]) -> Result<(), String> {
    let (program, args) = argv.split_first().ok_or("empty terminal command")?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(false);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.spawn().map(drop).map_err(|e| format!("{program}: {e}"))
}

/// A terminal opener (`open -a Terminal x.command` returns at once) for an editor or a shell:
/// unlike the take-over terminal it is ours, killed with pelhaim.
fn opener(argv: &[String]) -> Result<tokio::process::Child, String> {
    let (program, args) = argv.split_first().ok_or("empty terminal command")?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd.spawn().map_err(|e| format!("{program}: {e}"))
}

async fn other_job(sh: Arc<Shared>, ev: mpsc::Sender<OrchEvent>, job: Job) {
    match job {
        Job::CaptureReview {
            station,
            project,
            worktree,
            base,
            attempt,
            capture_seq,
            ..
        } => {
            let captured = match sh.git(&project) {
                Ok(git) => git
                    .capture_review(&worktree, &base, sh.cfg.review.max_diff.0)
                    .await
                    .map_err(|e| e.to_string()),
                Err(why) => Err(why),
            };
            let e = match captured {
                Ok(c) => OrchEvent::ReviewCaptured {
                    station,
                    attempt,
                    capture_seq,
                    captured: Box::new(Captured {
                        head: c.head,
                        files: c.files,
                        commits: c.commits,
                        uncommitted: c.uncommitted,
                        truncated: c.truncated,
                        max_diff: sh.cfg.review.max_diff.0 as u64,
                    }),
                },
                Err(error) => OrchEvent::ReviewCaptureFailed {
                    station,
                    attempt,
                    capture_seq,
                    error,
                },
            };
            send(&ev, e).await;
        }
        Job::Plan(req) => plan(&sh, &ev, req).await,
        Job::PrepareWorktree(req) => {
            let outcome = match sh.git(&req.project) {
                Ok(git) => git.prepare(&req, &sh.worktree_root).await,
                Err(why) => WorktreeOutcome::Failed(why),
            };
            send(&ev, worktree_event(&req, outcome)).await;
        }
        Job::RetryMerge { req, path } => {
            let outcome = match sh.git(&req.project) {
                Ok(git) => git.retry_merge(&req, &path).await,
                Err(why) => WorktreeOutcome::Failed(why),
            };
            send(&ev, worktree_event(&req, outcome)).await;
        }
        Job::RunChecks {
            station,
            worktree,
            project,
            base,
            checks,
            attempt,
        } => {
            let (git, check_env) = match (sh.git(&project), sh.cfg.launch_project(&project)) {
                (Ok(git), Ok(p)) => (git, p.check_env.clone()),
                (Err(why), _) => return job_failed(&ev, "run checks", None, why).await,
                (_, Err(e)) => return job_failed(&ev, "run checks", None, e.to_string()).await,
            };
            let push_urls = git.push_urls().await;
            let dir = sh
                .data_dir
                .join("checks")
                .join(&project)
                .join(format!("station-{}", station.0))
                .join("env");
            // Re-review 2026-12-21: checks run code the train wrote, so they run under the
            // same push block; without it no check runs.
            let train_env = match crate::train_env::prepare(&dir, &sh.train_base, &push_urls) {
                Ok(env) => env,
                Err(e) => {
                    let why = format!("check environment: {e}");
                    return job_failed(&ev, "run checks", None, why).await;
                }
            };
            let timeout = sh.cfg.launch.check_timeout.0;
            let results = run_checks(&worktree, &checks, timeout, &check_env, &train_env).await;
            // F39: a missing diffstat only leaves the sign-off popup without one.
            let diffstat = git.diffstat(&worktree, &base).await.unwrap_or_else(|e| {
                tracing::warn!(station = station.0, "no diffstat: {e}");
                String::new()
            });
            send(
                &ev,
                OrchEvent::ChecksFinished {
                    station,
                    attempt,
                    results,
                    diffstat,
                },
            )
            .await;
        }
        Job::VerifyRefs {
            station,
            project,
            before,
        } => {
            let moved = match sh.git(&project) {
                Ok(git) => git.moved(&before).await.map_err(|e| e.to_string()),
                Err(why) => Err(why),
            };
            let e = match moved {
                Ok(moved) => OrchEvent::RefsChecked { station, moved },
                Err(reason) => OrchEvent::RefsCheckFailed { station, reason },
            };
            send(&ev, e).await;
        }
        Job::FillPrs {
            alert_key,
            project,
            prs,
        } => {
            let e = match fill_prs(&sh, &project, prs).await {
                Ok(prs) => OrchEvent::PrsFilled { alert_key, prs },
                Err(reason) => OrchEvent::PrsFillFailed { alert_key, reason },
            };
            send(&ev, e).await;
        }
        Job::PushAndOpenPrs {
            alert,
            project,
            prs,
        } => push_and_open(&sh, &ev, alert, &project, &prs).await,
        Job::RemoveWorktree {
            plan,
            step,
            project,
            path,
        } => {
            let removed = match sh.git(&project) {
                Ok(git) => git.remove_worktree(&path).await.map_err(|e| e.to_string()),
                Err(why) => Err(why),
            };
            let e = match removed {
                Ok(()) => OrchEvent::WorktreeRemoved { plan, step },
                Err(reason) => OrchEvent::WorktreeRemoveFailed { plan, step, reason },
            };
            send(&ev, e).await;
        }
        Job::OpenTerminal { cwd } => {
            let name = format!("shell-{}", uuid::Uuid::new_v4().simple());
            let argv = vec![sh.shell.clone()];
            let opened = write_script(&sh.scripts_dir(), &name, &cwd, &argv)
                .map_err(|e| e.to_string())
                .and_then(|s| opener(&open_argv(&sh.cfg.launch.takeover_terminal, &s)));
            match opened {
                Ok(mut child) => {
                    let _ = child.wait().await;
                }
                Err(why) => job_failed(&ev, "open a terminal", None, why).await,
            }
        }
        Job::EditPlan(plan) => edit_plan(sh, ev, plan).await,
        Job::RetryConversations => {}
        Job::Launch(_)
        | Job::Send { .. }
        | Job::ReplyPermission { .. }
        | Job::TakeOver { .. }
        | Job::Stop { .. }
        | Job::EndProcess { .. } => unreachable!("train jobs run on the train's lane"),
    }
}

fn worktree_event(req: &WorktreeReq, outcome: WorktreeOutcome) -> OrchEvent {
    let station = req.station;
    match outcome {
        WorktreeOutcome::Ready { path, refs } => OrchEvent::WorktreeReady {
            station,
            path,
            refs,
        },
        WorktreeOutcome::Failed(reason) => OrchEvent::WorktreeFailed { station, reason },
        WorktreeOutcome::Conflict { path, other, files } => OrchEvent::MergeConflict {
            station,
            path,
            other,
            files,
        },
    }
}

async fn fill_prs(sh: &Shared, project: &str, mut prs: Vec<PrSpec>) -> Result<Vec<PrSpec>, String> {
    let git = sh.git(project)?;
    for pr in &mut prs {
        git.fill_pr(pr).await.map_err(|e| e.to_string())?;
    }
    Ok(prs)
}

/// The only place an `ApprovedPush` is built: the engine emits `PushAndOpenPrs` only from
/// an answered `GitApproval` (§7.8, Review Focus 4).
async fn push_and_open(
    sh: &Shared,
    ev: &mpsc::Sender<OrchEvent>,
    alert: AlertId,
    project: &str,
    prs: &[PrSpec],
) {
    let result = match sh.git(project) {
        Ok(git) => {
            let approval = ApprovedPush {
                alert: alert.clone(),
            };
            git.push_and_open(&approval, prs).await
        }
        Err(why) => Err(why),
    };
    let e = match result {
        Ok(urls) => OrchEvent::PrsOpened { alert, urls },
        Err(reason) => OrchEvent::PushFailed { alert, reason },
    };
    send(ev, e).await;
}

async fn plan(sh: &Shared, ev: &mpsc::Sender<OrchEvent>, req: PlanRequest) {
    let failed = |reason: String| OrchEvent::PlannerFailed {
        req: req.id,
        reason,
    };
    let Some(root) = sh.roots.get(&req.project).cloned() else {
        return send(ev, failed(format!("project {} has no path", req.project))).await;
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    let key = SessionKey::claude(&session_id);
    // F23: first, so the engine claims the planner's session before observe sees it.
    send(
        ev,
        OrchEvent::PlannerStarted {
            req: req.id,
            key: key.clone(),
        },
    )
    .await;
    let claude_md = std::fs::read_to_string(root.join("CLAUDE.md")).ok();
    let decisions = std::fs::read_to_string(&sh.decision_log)
        .map(|doc| {
            open_decisions(&doc, &log_projects(&sh.cfg))
                .remove(&req.project)
                .unwrap_or_default()
        })
        .unwrap_or_default();
    let prompt = planner_prompt(
        &req.project,
        &req.goal,
        claude_md.as_deref(),
        &decisions,
        req.revise.as_ref().map(|(p, f)| (p, f.as_str())),
    );
    let asked = serde_json::json!({
        "type": "user",
        "message": {"role": "user", "content": prompt},
    });
    sh.save_planner(&key, &req.project, asked.to_string().into_bytes())
        .await;
    let (out, steps) = run_planner(sh, &root, &session_id, &prompt).await;
    for line in out.split(|b| *b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if !line.trim_ascii().is_empty() {
            sh.save_planner(&key, &req.project, line.to_vec()).await;
        }
    }
    let e = match steps {
        Ok(steps) => OrchEvent::PlanDrafted { req: req.id, steps },
        Err(reason) => failed(reason),
    };
    send(ev, e).await;
}

/// S8: plan mode, `--output-format json`; the plan is the result's `structured_output`.
/// Also returns what the planner printed, for the saved conversation.
async fn run_planner(
    sh: &Shared,
    root: &Path,
    session_id: &str,
    prompt: &str,
) -> (Vec<u8>, Result<Vec<pelhaim_core::PlanStep>, String>) {
    let mut out = Vec::new();
    let steps = planner_steps(sh, root, session_id, prompt, &mut out).await;
    (out, steps)
}

async fn planner_steps(
    sh: &Shared,
    root: &Path,
    session_id: &str,
    prompt: &str,
    saved: &mut Vec<u8>,
) -> Result<Vec<pelhaim_core::PlanStep>, String> {
    let mut cmd = tokio::process::Command::new(&sh.claude_bin);
    cmd.args([
        "-p",
        "--output-format",
        "json",
        "--json-schema",
        PLAN_SCHEMA,
        "--permission-mode",
        "plan",
        "--session-id",
        session_id,
    ])
    .current_dir(root)
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null())
    .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("starting {}: {e}", sh.claude_bin.display()))?;
    let mut group = GroupGuard(child.id());
    let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
    let write = async move {
        if let Some(mut s) = stdin {
            let _ = s.write_all(prompt.as_bytes()).await;
        }
    };
    let read = async move {
        let mut out = Vec::new();
        if let Some(mut s) = stdout {
            let _ = s.read_to_end(&mut out).await;
        }
        out
    };
    let limit = sh.cfg.launch.planner_timeout.0;
    let run = async {
        let ((), out) = tokio::join!(write, read);
        (out, child.wait().await)
    };
    // On timeout `group` drops on return, before `child`, so the whole group is killed.
    let Ok((out, status)) = tokio::time::timeout(limit, run).await else {
        return Err(format!("timed out after {}", limit_text(limit)));
    };
    saved.clone_from(&out);
    let status = status.map_err(|e| e.to_string())?;
    group.0 = None;
    let text = String::from_utf8_lossy(&out);
    let result = text
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l.trim()).ok())
        .find(|v| v["type"] == "result")
        .or_else(|| serde_json::from_str(text.trim()).ok());
    let Some(result) = result else {
        return Err(match status.code() {
            Some(c) => format!("claude exited {c} without a result"),
            None => "claude was killed before it gave a result".to_string(),
        });
    };
    if result["is_error"] == true {
        let subtype = result["subtype"].as_str().unwrap_or("error");
        return Err(format!("the planner reported an error ({subtype})"));
    }
    match result.get("structured_output") {
        Some(plan) if !plan.is_null() => steps_from_planner(plan),
        _ => Err("the planner returned no structured plan".to_string()),
    }
}

/// F22: one fixed file per plan; every save that differs from the last is applied, each
/// against the revision the previous valid save produced.
async fn edit_plan(sh: Arc<Shared>, ev: mpsc::Sender<OrchEvent>, plan: Plan) {
    let id = plan.id;
    let invalid = |msg: String| OrchEvent::PlanEditInvalid {
        plan: id,
        errors: vec![(None, msg)],
    };
    let prepared = plan_file::plan_path(&sh.data_dir, &plan)
        .map_err(|e| e.to_string())
        .and_then(|path| {
            let text = plan_file::render(&plan).map_err(|e| e.to_string())?;
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
            }
            std::fs::write(&path, &text).map_err(|e| e.to_string())?;
            Ok((path, text))
        });
    let (path, mut last) = match prepared {
        Ok(p) => p,
        Err(why) => return send(&ev, invalid(why)).await,
    };
    let argv = editor_argv(sh.visual.as_deref(), sh.editor.as_deref(), &path);
    let cwd = path.parent().unwrap_or(&sh.data_dir).to_path_buf();
    let name = format!("edit-plan-{}", id.0);
    let opened = write_script(&sh.scripts_dir(), &name, &cwd, &argv)
        .map_err(|e| e.to_string())
        .and_then(|s| opener(&open_argv(&sh.cfg.launch.takeover_terminal, &s)));
    let mut child = match opened {
        Ok(c) => Some(c),
        Err(why) => return job_failed(&ev, "open the plan editor", None, why).await,
    };
    let every = *lock(&sh.edit_poll);
    let until = tokio::time::Instant::now() + EDIT_WATCH;
    let mut expected = plan.revision;
    while tokio::time::Instant::now() < until {
        tokio::select! {
            _ = async { child.as_mut().expect("guarded").wait().await }, if child.is_some() => {
                child = None;
            }
            () = tokio::time::sleep(every) => {
                let Ok(text) = std::fs::read_to_string(&path) else {
                    continue;
                };
                if text == last {
                    continue;
                }
                last = text;
                let e = match plan_file::parse(&last, &plan) {
                    Ok(steps) => {
                        let e = OrchEvent::PlanEdited { plan: id, revision: expected, steps };
                        expected += 1;
                        e
                    }
                    Err(errs) => OrchEvent::PlanEditInvalid {
                        plan: id,
                        errors: errs.into_iter().map(|e| (e.line, e.message)).collect(),
                    },
                };
                send(&ev, e).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn bare_name_missing_from_env_path_never_falls_back_to_the_real_path() {
        use super::{NOT_ON_PATH, resolve_bin};
        use crate::env::MapEnv;
        use std::path::Path;

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("gh"), "").unwrap();
        let env = MapEnv::new("/tmp/h").with("PATH", dir.path().to_str().unwrap());
        assert_eq!(resolve_bin("gh", &env), dir.path().join("gh"));
        // `sh` is on every real PATH, so a bare fallback would find it.
        let missing = resolve_bin("sh", &env);
        assert_eq!(missing, Path::new(NOT_ON_PATH).join("sh"));
        assert!(missing.is_absolute() && !missing.exists());
        assert_eq!(
            resolve_bin("sh", &MapEnv::new("/tmp/h")),
            Path::new(NOT_ON_PATH).join("sh")
        );
        assert_eq!(resolve_bin("/opt/x/gh", &env), Path::new("/opt/x/gh"));
    }

    /// §7.8: `push_and_open` is reachable only through an `ApprovedPush`, built in exactly
    /// one place (the `PushAndOpenPrs` job); no source here can merge a PR or lift a CLI's
    /// permission checks, and permission argv comes only from `policy`.
    #[test]
    fn approved_push_built_once_and_no_bypass() {
        let sources = [
            ("orchestrator.rs", include_str!("orchestrator.rs")),
            ("git.rs", include_str!("git.rs")),
            ("run.rs", include_str!("run.rs")),
            ("engine_task.rs", include_str!("engine_task.rs")),
            ("backend.rs", include_str!("backend.rs")),
            ("prompts.rs", include_str!("prompts.rs")),
            ("checks.rs", include_str!("checks.rs")),
            ("terminal.rs", include_str!("terminal.rs")),
            ("plan_file.rs", include_str!("plan_file.rs")),
            ("mcp_step.rs", include_str!("mcp_step.rs")),
            ("main.rs", include_str!("main.rs")),
        ];
        let code = |src: &'static str| src.split("#[cfg(test)]").next().unwrap_or(src);
        let code = |src: &'static str| code(src.split("#[cfg(all(test, unix))]").next().unwrap());
        for (name, src) in sources {
            let n = code(src).matches("ApprovedPush {").count();
            let want = match name {
                "orchestrator.rs" => 1,
                "git.rs" => 1, // the struct itself
                _ => 0,
            };
            assert_eq!(n, want, "ApprovedPush {{ in {name}");
            for banned in ["\"pr\", \"merge\"", "dangerously", "bypassPermissions"] {
                assert!(!code(src).contains(banned), "{name} contains {banned}");
            }
        }
        let orch = code(include_str!("orchestrator.rs"));
        let push = &orch[orch.find("let approval = ApprovedPush").unwrap()..];
        assert!(push.find("git.push_and_open(&approval").unwrap() < 200);
        assert_eq!(orch.matches(".push_and_open(").count(), 1);
        assert_eq!(orch.matches("permission_args:").count(), 2);
        assert!(orch.contains("permission_args: policy::claude_permission_args(&policy)"));
        assert!(orch.contains("permission_args: policy::codex_permission_args(&policy)"));
        assert!(orch.contains("policy.launch_refusal()"));
    }
}
