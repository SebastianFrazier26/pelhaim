//! The one place conversation text is written (spec §5): one thread, all appends, redaction,
//! dedupe by saved offsets, and the start-up repair. Logs counts, byte sizes and session keys
//! only, never text or paths.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use chrono::FixedOffset;
use pelhaim_adapters::conv::{ConvSink, Origin, RawLine};
use pelhaim_core::conversation::{
    CONSOLE_PROJECT, ConvFile, ConvKind, Record, Src, console_key, decode_name, envelope,
    is_console_key, key_file_name, key_from_file_name, path_hash, project_dir_name,
};
use pelhaim_core::redact::redact_text;
use pelhaim_core::{DISPATCH_SLUG, LineKey, OrchEvent, SessionKey, Snapshot, Tool, TrainId, Ts};
use pelhaim_store::{ConvIndexRow, SourceRow, SourceState, Store, StoreError};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};

use super::forget::{Selector, remove_file, tombstones};
use super::live::Live;
use super::perms::{self, PermError};

/// Proposal (plan Task 4): lines the feed may queue before observe waits for room.
pub const LINE_CAPACITY: usize = 4096;
const CMD_CAPACITY: usize = 64;
const FLUSH_EVERY: Duration = Duration::from_secs(1);
const FLUSH_LINES: usize = 256;
const RETAIN_EVERY: Duration = Duration::from_secs(3600);
/// Bounds a Codex train's lines held until its thread id names the key.
const HELD_MAX_BYTES: usize = 1 << 20;
/// Records the start-up repair reads back from each file's end.
const REPAIR_RECORDS: usize = 256;
/// Open append handles kept; the rest are reopened (and re-checked) when written again.
const OPEN_FILES_MAX: usize = 64;

/// The folder for sessions whose line is not known yet. Slugs never start with `_`, so it
/// cannot collide with a project folder, even on a case-insensitive disk.
pub const UNSORTED_PROJECT: &str = "_unsorted";

/// Proposal: the marker written where a source file was replaced and is saved again from 0.
pub const RESET_MARKER: &str = "(session file replaced; saved again from its start)";

pub enum ConvCmd {
    Retain,
    /// `[Forget]` in a running board: deletes the matching files and rows and tombstones
    /// their sessions, as `pelhaim forget` does.
    Forget(Selector),
    /// A launched train's (or the planner's) key: observe's copy of it is dropped.
    Launched(SessionKey),
    /// Taken over in a terminal: observe saves it from now on.
    TakenOver(SessionKey),
    Retry,
    /// A train's process ended: lines still held for it (a Codex train that never named
    /// its thread) can no longer be keyed, so they are dropped.
    TrainEnded(TrainId),
    /// Fsyncs and sends the index batch now; replies once done.
    Flush(Option<oneshot::Sender<()>>),
    Shutdown,
}

/// One change to the conversation index, applied by the store worker in order.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum ConvIndexOp {
    Upsert(ConvIndexRow),
    Remove(SessionKey),
    SourceSave(SourceRow),
    SourceExpire(String),
    Forget(SessionKey, Ts),
}

pub fn apply_ops(store: &mut Store, ops: &[ConvIndexOp]) -> Result<(), StoreError> {
    for op in ops {
        match op {
            ConvIndexOp::Upsert(r) => store.conversation_upsert(&r.conv, &r.file, r.records)?,
            ConvIndexOp::Remove(k) => store.conversation_remove(k)?,
            ConvIndexOp::SourceSave(s) => store.source_save(s)?,
            ConvIndexOp::SourceExpire(s) => store.source_expire(s)?,
            ConvIndexOp::Forget(k, at) => store.forget_key(k, *at)?,
        }
    }
    Ok(())
}

/// Where the writer's index batches go: the store worker in the app.
pub type IndexSink = Box<dyn FnMut(Vec<ConvIndexOp>) + Send>;

pub type Clock = Arc<dyn Fn() -> Ts + Send + Sync>;

pub struct WriterCfg {
    /// `<data_dir>/conversations`.
    pub root: PathBuf,
    /// The Claude and Codex homes, which the root must not resolve into.
    pub homes: Vec<PathBuf>,
    pub save: bool,
    pub redact: bool,
    pub keep_days: u32,
    pub max_total: u64,
    pub local_offset: FixedOffset,
    pub now: Clock,
}

/// What the store already knows, read before the writer starts.
#[derive(Default)]
pub struct ConvInit {
    pub index: Vec<ConvIndexRow>,
    pub sources: Vec<SourceRow>,
    pub forgotten: BTreeSet<SessionKey>,
    /// Launched sessions known before the writer starts (restored stations), so observe's
    /// start-up catch-up never saves their transcripts again.
    pub launched: BTreeSet<SessionKey>,
}

impl ConvInit {
    pub fn load(store: &Store) -> Result<ConvInit, StoreError> {
        Ok(ConvInit {
            index: store.conversation_index()?,
            sources: store.sources()?,
            forgotten: store.forgotten()?,
            launched: BTreeSet::new(),
        })
    }
}

pub fn command_channel() -> (mpsc::Sender<ConvCmd>, mpsc::Receiver<ConvCmd>) {
    mpsc::channel(CMD_CAPACITY)
}

/// The feed's channel, made before the writer when a feeder (the orchestrator) must hold a
/// sink before the writer can start.
pub fn line_channel() -> (ConvSink, mpsc::Receiver<RawLine>) {
    mpsc::channel(LINE_CAPACITY)
}

pub struct ConvHandle {
    sink: ConvSink,
    cmds: mpsc::Sender<ConvCmd>,
    live: Arc<Live>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ConvHandle {
    /// Runs the writer on its own thread. `events` carries `ConversationsFailed` /
    /// `ConversationsResumed` to the engine; `snap` names each session's project.
    /// `cmds` comes from `command_channel`, made first so the engine task can hold a sender.
    pub fn spawn(
        cfg: WriterCfg,
        init: ConvInit,
        index: IndexSink,
        events: mpsc::Sender<OrchEvent>,
        snap: Option<watch::Receiver<Arc<Snapshot>>>,
        cmds: (mpsc::Sender<ConvCmd>, mpsc::Receiver<ConvCmd>),
    ) -> ConvHandle {
        Self::spawn_with(cfg, init, index, events, snap, cmds, line_channel())
    }

    /// As `spawn`, on a feed channel from `line_channel`.
    pub fn spawn_with(
        cfg: WriterCfg,
        init: ConvInit,
        index: IndexSink,
        events: mpsc::Sender<OrchEvent>,
        snap: Option<watch::Receiver<Arc<Snapshot>>>,
        cmds: (mpsc::Sender<ConvCmd>, mpsc::Receiver<ConvCmd>),
        lines: (ConvSink, mpsc::Receiver<RawLine>),
    ) -> ConvHandle {
        let (sink, lines) = lines;
        let (cmds, cmd_rx) = cmds;
        let stop = Arc::new(AtomicBool::new(false));
        let writer = Writer::new(cfg, init, index, events, snap);
        let live = writer.live.clone();
        let flag = stop.clone();
        // The thread keeps the caller's log subscriber, so a test's scoped one sees it too.
        let dispatch = tracing::dispatcher::get_default(Clone::clone);
        let thread = std::thread::Builder::new()
            .name("pelhaim-conversations".into())
            .spawn(move || {
                let _guard = tracing::dispatcher::set_default(&dispatch);
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                    .expect("the conversation writer's runtime");
                rt.block_on(writer.run(lines, cmd_rx, flag));
            })
            .expect("spawn the conversation writer");
        ConvHandle {
            sink,
            cmds,
            live,
            stop,
            thread: Some(thread),
        }
    }

    pub fn sink(&self) -> ConvSink {
        self.sink.clone()
    }

    pub fn commands(&self) -> mpsc::Sender<ConvCmd> {
        self.cmds.clone()
    }

    /// The live ring the window reads appended records from.
    pub fn live(&self) -> Arc<Live> {
        self.live.clone()
    }

    /// For tests and shutdown: waits until everything sent so far is on disk and indexed.
    pub fn flush_blocking(&self) {
        let (tx, rx) = oneshot::channel();
        if self.cmds.blocking_send(ConvCmd::Flush(Some(tx))).is_ok() {
            let _ = rx.blocking_recv();
        }
    }
}

/// Saves what is queued, sends the last index batch, then joins the thread.
impl Drop for ConvHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cmds.try_send(ConvCmd::Shutdown);
        if let Some(t) = self.thread.take()
            && t.join().is_err()
        {
            tracing::error!("conversation writer panicked");
        }
    }
}

enum State {
    Running,
    Stopped { since: Ts },
}

pub(super) struct Writer {
    pub(super) cfg: WriterCfg,
    index_sink: IndexSink,
    events: mpsc::Sender<OrchEvent>,
    snap: Option<watch::Receiver<Arc<Snapshot>>>,
    state: State,
    forgotten: BTreeSet<SessionKey>,
    pub(super) launched: BTreeSet<SessionKey>,
    /// The project a launch named for its session, used while the board shows no train for it.
    hints: BTreeMap<SessionKey, String>,
    pub(super) sources: BTreeMap<String, SourceRow>,
    pub(super) index: BTreeMap<SessionKey, ConvIndexRow>,
    files: HashMap<SessionKey, File>,
    held: BTreeMap<TrainId, (usize, Vec<RawLine>)>,
    dirty_keys: BTreeSet<SessionKey>,
    dirty_sources: BTreeSet<String>,
    unsynced: BTreeSet<SessionKey>,
    pending_ops: Vec<ConvIndexOp>,
    pending_lines: usize,
    /// Keys whose launch, owner, planner or console lines were discarded while stopped.
    lost: BTreeSet<SessionKey>,
    /// Highest saved `end` per path hash found by the repair with no source row yet (a crash
    /// before the first index batch): a source first seen with that hash starts there.
    recovered: BTreeMap<String, u64>,
    dropped: u64,
    pub(super) live: Arc<Live>,
}

impl Writer {
    fn new(
        cfg: WriterCfg,
        init: ConvInit,
        index_sink: IndexSink,
        events: mpsc::Sender<OrchEvent>,
        snap: Option<watch::Receiver<Arc<Snapshot>>>,
    ) -> Writer {
        Writer {
            cfg,
            index_sink,
            events,
            snap,
            state: State::Running,
            forgotten: init.forgotten,
            // A planner's session (`claude -p --session-id`, persisted by Claude Code) is in no
            // restored station, so its index row is what keeps observe's start-up catch-up
            // from saving its transcript a second time. Launched rows are not used: a train
            // taken over is saved from observe into the same row.
            launched: init
                .launched
                .into_iter()
                .chain(
                    init.index
                        .iter()
                        .filter(|r| r.conv.kind == ConvKind::Planner)
                        .map(|r| r.conv.key.clone()),
                )
                .collect(),
            hints: BTreeMap::new(),
            sources: init
                .sources
                .into_iter()
                .map(|s| (s.source.clone(), s))
                .collect(),
            index: init
                .index
                .into_iter()
                .map(|r| (r.conv.key.clone(), r))
                .collect(),
            files: HashMap::new(),
            held: BTreeMap::new(),
            dirty_keys: BTreeSet::new(),
            dirty_sources: BTreeSet::new(),
            unsynced: BTreeSet::new(),
            pending_ops: Vec::new(),
            pending_lines: 0,
            lost: BTreeSet::new(),
            recovered: BTreeMap::new(),
            dropped: 0,
            live: Arc::new(Live::default()),
        }
    }

    async fn run(
        mut self,
        mut lines: mpsc::Receiver<RawLine>,
        mut cmds: mpsc::Receiver<ConvCmd>,
        stop: Arc<AtomicBool>,
    ) {
        self.start().await;
        let mut flush = tokio::time::interval(FLUSH_EVERY);
        let start = tokio::time::Instant::now() + RETAIN_EVERY;
        let mut retain = tokio::time::interval_at(start, RETAIN_EVERY);
        let (mut lines_open, mut cmds_open) = (true, true);
        while lines_open || cmds_open {
            tokio::select! {
                biased;
                c = cmds.recv(), if cmds_open => {
                    // A command applies after every line sent before it. The drain can take
                    // lines sent after it too, so the launched-set changes skip it: they apply
                    // at once, to whatever is still queued.
                    let at_once = matches!(c, Some(ConvCmd::Launched(_) | ConvCmd::TakenOver(_)));
                    while !at_once && let Ok(l) = lines.try_recv() {
                        self.line(l).await;
                    }
                    match c {
                        Some(ConvCmd::Shutdown) => break,
                        Some(c) => self.command(c).await,
                        None => cmds_open = false,
                    }
                }
                l = lines.recv(), if lines_open => match l {
                    Some(l) => self.line(l).await,
                    None => lines_open = false,
                },
                _ = flush.tick() => {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    self.flush();
                }
                _ = retain.tick() => self.retain(),
            }
        }
        while let Ok(l) = lines.try_recv() {
            self.line(l).await;
        }
        self.flush();
        if self.dropped > 0 {
            tracing::info!(lines = self.dropped, "conversation lines dropped");
        }
    }

    async fn start(&mut self) {
        if !self.cfg.save {
            return;
        }
        if let Err(e) = perms::ensure_private_tree(&self.cfg.root, &self.cfg.homes) {
            self.stop(e).await;
            return;
        }
        self.repair();
        self.retain();
        self.flush();
    }

    async fn command(&mut self, c: ConvCmd) {
        match c {
            ConvCmd::Retain => {
                self.retain();
                self.flush();
            }
            ConvCmd::Forget(sel) => {
                self.forget(&sel);
                self.flush();
            }
            ConvCmd::Launched(k) => {
                self.launched.insert(k);
            }
            ConvCmd::TakenOver(k) => {
                self.launched.remove(&k);
            }
            ConvCmd::Retry => self.retry().await,
            ConvCmd::TrainEnded(t) => {
                if let Some((_, held)) = self.held.remove(&t) {
                    self.dropped += held.len() as u64;
                }
            }
            ConvCmd::Flush(reply) => {
                self.flush();
                if let Some(r) = reply {
                    let _ = r.send(());
                }
            }
            ConvCmd::Shutdown => {}
        }
    }

    pub(super) fn now(&self) -> Ts {
        (self.cfg.now)()
    }

    pub(super) fn console_key_now(&self) -> SessionKey {
        console_key(
            self.now()
                .with_timezone(&self.cfg.local_offset)
                .date_naive(),
        )
    }

    async fn stop(&mut self, e: PermError) {
        if let State::Stopped { .. } = self.state {
            return;
        }
        tracing::warn!(kind = e.kind(), "saving conversations stopped");
        self.state = State::Stopped { since: self.now() };
        self.files.clear();
        let _ = self
            .events
            .send(OrchEvent::ConversationsFailed { reason: e.reason() })
            .await;
    }

    async fn retry(&mut self) {
        if !self.cfg.save {
            return;
        }
        let State::Stopped { since } = self.state else {
            return;
        };
        if let Err(e) = perms::ensure_private_tree(&self.cfg.root, &self.cfg.homes) {
            tracing::warn!(kind = e.kind(), "saving conversations still stopped");
            let _ = self
                .events
                .send(OrchEvent::ConversationsFailed { reason: e.reason() })
                .await;
            return;
        }
        self.state = State::Running;
        let _ = self.events.send(OrchEvent::ConversationsResumed).await;
        tracing::info!("saving conversations resumed");
        let until = self.now();
        let marker = format!(
            "(saving was stopped from {} to {})",
            self.local_time(since),
            self.local_time(until)
        );
        for key in std::mem::take(&mut self.lost) {
            if let Some(row) = self.index.get(&key) {
                let (kind, tool) = (row.conv.kind, row.conv.tool);
                self.marker(&key, kind, tool, &marker);
            }
        }
        self.catch_up().await;
        self.flush();
    }

    fn local_time(&self, t: Ts) -> String {
        t.with_timezone(&self.cfg.local_offset)
            .format("%Y-%m-%d %H:%M")
            .to_string()
    }

    /// The one read of an observed file the binary does itself: read-only, from `saved_to`.
    async fn catch_up(&mut self) {
        let sources: Vec<SourceRow> = self
            .sources
            .values()
            .filter(|s| s.state == SourceState::Saving)
            .cloned()
            .collect();
        let mut n = 0u64;
        for s in sources {
            if self.forgotten.contains(&s.session_key) || self.launched.contains(&s.session_key) {
                continue;
            }
            let tool = if s.session_key.0.starts_with("codex:") {
                Tool::Codex
            } else {
                Tool::Claude
            };
            let Ok(lines) = read_from(Path::new(&s.source), s.saved_to, s.identity) else {
                continue;
            };
            for (offset, end, line) in lines {
                n += 1;
                self.line(RawLine {
                    origin: Origin::Observe {
                        tool,
                        source: PathBuf::from(&s.source),
                        identity: s.identity,
                        offset,
                        end,
                    },
                    key: Some(s.session_key.clone()),
                    line,
                })
                .await;
            }
        }
        tracing::info!(lines = n, "conversation catch-up after retry");
    }

    async fn line(&mut self, l: RawLine) {
        if !self.cfg.save {
            return;
        }
        let key = match (&l.origin, &l.key) {
            (Origin::Console, _) => self.console_key_now(),
            (_, Some(k)) => k.clone(),
            (Origin::Launch { train: Some(t), .. } | Origin::Owner { train: Some(t) }, None) => {
                let (bytes, held) = self.held.entry(*t).or_default();
                if *bytes + l.line.len() <= HELD_MAX_BYTES {
                    *bytes += l.line.len();
                    held.push(l);
                } else {
                    self.dropped += 1;
                }
                return;
            }
            _ => {
                self.dropped += 1;
                return;
            }
        };
        if let Origin::Launch { train: Some(t), .. } | Origin::Owner { train: Some(t) } = &l.origin
            && let Some((_, held)) = self.held.remove(t)
        {
            for h in held {
                self.save(h, key.clone()).await;
            }
        }
        self.save(l, key).await;
    }

    async fn save(&mut self, l: RawLine, key: SessionKey) {
        if self.forgotten.contains(&key) {
            return;
        }
        if let Origin::Launch {
            project: Some(p), ..
        } = &l.origin
            && !self.hints.contains_key(&key)
        {
            self.hints.insert(key.clone(), p.clone());
        }
        let observe = match &l.origin {
            Origin::Observe {
                source,
                identity,
                offset,
                end,
                ..
            } => {
                if self.launched.contains(&key) {
                    return;
                }
                Some((
                    source.to_string_lossy().into_owned(),
                    *identity,
                    *offset,
                    *end,
                ))
            }
            _ => None,
        };
        if let State::Stopped { .. } = self.state {
            match &observe {
                Some((source, identity, ..)) => {
                    self.sources
                        .entry(source.clone())
                        .or_insert_with(|| SourceRow {
                            source: source.clone(),
                            path_hash: path_hash(source.as_bytes()),
                            identity: *identity,
                            session_key: key.clone(),
                            saved_to: 0,
                            state: SourceState::Saving,
                        });
                }
                None => {
                    self.ensure_row(&key, &l.origin);
                    self.lost.insert(key);
                }
            }
            return;
        }
        let (kind, tool) = kind_and_tool(&l.origin, &key);
        let at = self.now();
        let src = match &observe {
            Some((source, identity, offset, end)) => {
                let reset = l.line.is_empty() && *offset == 0;
                if !self.sources.contains_key(source)
                    && let Some(end) = self.recovered.remove(&path_hash(source.as_bytes()))
                {
                    self.set_source(source, *identity, &key, end);
                }
                let row = self.sources.get(source);
                let known = row.is_some();
                let replaced = row.is_some_and(|r| r.identity != *identity);
                if reset || replaced {
                    if known {
                        self.reset_marker(&key, kind, tool, &path_hash(source.as_bytes()));
                    }
                    self.set_source(source, *identity, &key, 0);
                    if reset {
                        return;
                    }
                } else if row.is_some_and(|r| *offset < r.saved_to) {
                    return;
                }
                Src::Observe {
                    path_hash: path_hash(source.as_bytes()),
                    off: *offset,
                    end: *end,
                }
            }
            None => match &l.origin {
                Origin::Launch {
                    kind: ConvKind::Planner,
                    ..
                } => Src::Planner,
                Origin::Launch { .. } => Src::Launch,
                Origin::Owner { .. } => Src::Owner,
                Origin::Console => Src::Console,
                Origin::Observe { .. } => unreachable!("handled above"),
            },
        };
        let rec = record_json(&l.line, self.cfg.redact);
        let line = envelope(at, &src, &rec);
        let saved = self.append(&key, kind, tool, line.as_bytes(), at).await;
        match observe {
            Some((source, identity, _, end)) if saved => {
                self.set_source(&source, identity, &key, end);
            }
            None if !saved && matches!(self.state, State::Stopped { .. }) => {
                self.lost.insert(key);
            }
            _ => {}
        }
    }

    fn set_source(
        &mut self,
        source: &str,
        identity: Option<(u64, u64)>,
        key: &SessionKey,
        saved_to: u64,
    ) {
        self.sources.insert(
            source.to_string(),
            SourceRow {
                source: source.to_string(),
                path_hash: path_hash(source.as_bytes()),
                identity,
                session_key: key.clone(),
                saved_to,
                state: SourceState::Saving,
            },
        );
        self.dirty_sources.insert(source.to_string());
    }

    /// Names the source's path hash, so the start-up repair ignores the ends saved from the
    /// replaced file before it.
    fn reset_marker(&mut self, key: &SessionKey, kind: ConvKind, tool: Option<Tool>, hash: &str) {
        let at = self.now();
        let rec = serde_json::json!({ "text": RESET_MARKER, "reset": hash }).to_string();
        let line = envelope(at, &Src::Pelhaim, &rec);
        let _ = self.append_sync(key, kind, tool, line.as_bytes(), at);
    }

    /// A `Pelhaim` marker line in `key`'s file.
    fn marker(&mut self, key: &SessionKey, kind: ConvKind, tool: Option<Tool>, text: &str) {
        let at = self.now();
        let rec = serde_json::json!({ "text": text }).to_string();
        let line = envelope(at, &Src::Pelhaim, &rec);
        // Markers are written from sync paths too; a failed one stops saving on the next line.
        let _ = self.append_sync(key, kind, tool, line.as_bytes(), at);
    }

    pub(super) fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.snap.as_ref().map(|s| s.borrow().clone())
    }

    /// The project folder a session's file belongs in: from the engine's latest snapshot,
    /// else the project its launch named (the planner has no train).
    fn project_of(&self, key: &SessionKey) -> Option<String> {
        if is_console_key(key) {
            return Some(CONSOLE_PROJECT.into());
        }
        let on_board = self.snapshot().and_then(|snap| {
            let train = snap.trains.values().find(|t| &t.session == key)?;
            let track = snap.tracks.get(&train.track)?;
            Some(match &track.line {
                LineKey::Project(slug) => slug.clone(),
                LineKey::Dispatch => DISPATCH_SLUG.into(),
                LineKey::Unsorted => UNSORTED_PROJECT.into(),
            })
        });
        on_board.or_else(|| self.hints.get(key).cloned())
    }

    /// The index row for `key`, created (with no file yet) when missing.
    fn ensure_row(&mut self, key: &SessionKey, origin: &Origin) -> Option<()> {
        if self.index.contains_key(key) {
            return Some(());
        }
        let (kind, tool) = kind_and_tool(origin, key);
        self.new_row(key, kind, tool)
    }

    fn new_row(&mut self, key: &SessionKey, kind: ConvKind, tool: Option<Tool>) -> Option<()> {
        let project = self
            .project_of(key)
            .unwrap_or_else(|| UNSORTED_PROJECT.into());
        let file = rel_file(&project, key)?;
        let now = self.now();
        self.index.insert(
            key.clone(),
            ConvIndexRow {
                conv: ConvFile {
                    key: key.clone(),
                    project,
                    kind,
                    tool,
                    bytes: 0,
                    first_at: now,
                    last_at: now,
                },
                file,
                records: 0,
            },
        );
        Some(())
    }

    async fn append(
        &mut self,
        key: &SessionKey,
        kind: ConvKind,
        tool: Option<Tool>,
        line: &[u8],
        at: Ts,
    ) -> bool {
        match self.append_sync(key, kind, tool, line, at) {
            Ok(written) => written,
            Err(e) => {
                self.stop(e).await;
                false
            }
        }
    }

    fn append_sync(
        &mut self,
        key: &SessionKey,
        kind: ConvKind,
        tool: Option<Tool>,
        line: &[u8],
        at: Ts,
    ) -> Result<bool, PermError> {
        if !matches!(self.state, State::Running) {
            return Ok(false);
        }
        if !self.index.contains_key(key) && self.new_row(key, kind, tool).is_none() {
            self.dropped += 1;
            return Ok(false);
        }
        self.follow_project(key);
        let rel = self.index[key].file.clone();
        let path = self.cfg.root.join(&rel);
        if !self.files.contains_key(key) {
            if let Some(dir) = path.parent() {
                perms::ensure_dir(dir)?;
            }
            let f = perms::open_append(&path)?;
            if self.files.len() >= OPEN_FILES_MAX {
                self.sync_all();
                self.files.clear();
            }
            self.files.insert(key.clone(), f);
        }
        let f = self.files.get_mut(key).expect("opened above");
        let mut buf = Vec::with_capacity(line.len() + 1);
        buf.extend_from_slice(line);
        buf.push(b'\n');
        f.write_all(&buf).map_err(|e| PermError::io(&path, &e))?;
        // The file's own end, not the index's byte count: the window dedupes the ring
        // against what it read from the file by these offsets.
        let offset = if self.live.watching(key) {
            f.stream_position()
                .ok()
                .and_then(|end| end.checked_sub(buf.len() as u64))
        } else {
            None
        };
        let row = self.index.get_mut(key).expect("indexed above");
        row.conv.bytes += buf.len() as u64;
        row.conv.last_at = at;
        if row.records == 0 {
            row.conv.first_at = at;
        }
        row.records += 1;
        if let Some(offset) = offset
            && let Ok(rec) = serde_json::from_slice::<Record>(line)
        {
            self.live.push(key, row, offset, rec);
        }
        self.dirty_keys.insert(key.clone());
        self.unsynced.insert(key.clone());
        self.pending_lines += 1;
        if self.pending_lines >= FLUSH_LINES {
            self.flush();
        }
        Ok(true)
    }

    /// Agent's call (plan, "A session moving lines"): the file follows its session to the
    /// new project folder, so the folder always matches `<project>/<key>`.
    fn follow_project(&mut self, key: &SessionKey) {
        let Some(project) = self.project_of(key) else {
            return;
        };
        let row = &self.index[key];
        if row.conv.project == project || row.conv.kind == ConvKind::Console {
            return;
        }
        let Some(file) = rel_file(&project, key) else {
            return;
        };
        let (from, to) = (self.cfg.root.join(&row.file), self.cfg.root.join(&file));
        if std::fs::symlink_metadata(&from).is_ok() {
            let ready = to.parent().map_or(Ok(()), perms::ensure_dir).is_ok()
                && std::fs::symlink_metadata(&to).is_err();
            if !ready || std::fs::rename(&from, &to).is_err() {
                tracing::warn!(
                    session = key.0.as_str(),
                    "moving a conversation file failed"
                );
                return;
            }
        }
        self.files.remove(key);
        let row = self.index.get_mut(key).expect("present");
        row.conv.project = project;
        row.file = file;
        self.dirty_keys.insert(key.clone());
    }

    fn sync_all(&mut self) {
        for k in std::mem::take(&mut self.unsynced) {
            if let Some(f) = self.files.get(&k)
                && let Err(e) = f.sync_data()
            {
                tracing::warn!(session = k.0.as_str(), kind = %e.kind(), "fsync failed");
            }
        }
    }

    /// Fsync first, then the index batch: an index row never claims what is not on disk.
    pub(super) fn flush(&mut self) {
        self.sync_all();
        self.pending_lines = 0;
        let mut ops = std::mem::take(&mut self.pending_ops);
        for k in std::mem::take(&mut self.dirty_keys) {
            if let Some(r) = self.index.get(&k) {
                ops.push(ConvIndexOp::Upsert(r.clone()));
            }
        }
        for s in std::mem::take(&mut self.dirty_sources) {
            if let Some(r) = self.sources.get(&s) {
                ops.push(ConvIndexOp::SourceSave(r.clone()));
            }
        }
        if !ops.is_empty() {
            (self.index_sink)(ops);
        }
    }

    pub(super) fn queue_op(&mut self, op: ConvIndexOp) {
        self.pending_ops.push(op);
    }

    /// Also a session not saved yet is tombstoned, so a forgotten running session stays
    /// unsaved whatever it writes next (Open question 2 (a)).
    fn forget(&mut self, sel: &Selector) {
        let now = self.now();
        let mut keys: Vec<SessionKey> = self
            .index
            .values()
            .filter(|r| sel.matches(&r.conv, self.cfg.local_offset))
            .map(|r| r.conv.key.clone())
            .collect();
        if let Selector::Session(k) = sel
            && !keys.contains(k)
        {
            keys.push(k.clone());
        }
        // Tombstones go to the store before any file is deleted: a crash in between must
        // leave a session unsaved, never deleted but saved again.
        for key in keys.iter().filter(|k| tombstones(k)) {
            self.forgotten.insert(key.clone());
            self.queue_op(ConvIndexOp::Forget(key.clone(), now));
        }
        self.flush();
        let mut removed = 0u64;
        for key in keys {
            self.close(&key);
            self.live.clear(&key);
            self.lost.remove(&key);
            if let Some(row) = self.index.get(&key) {
                if let Err(e) = remove_file(&self.cfg.root.join(&row.file)) {
                    tracing::warn!(session = key.0.as_str(), kind = %e.kind(), "forget could not delete a file");
                    continue;
                }
                self.index.remove(&key);
                self.queue_op(ConvIndexOp::Remove(key.clone()));
                removed += 1;
            }
            let sources: Vec<String> = self
                .sources
                .values()
                .filter(|s| s.session_key == key)
                .map(|s| s.source.clone())
                .collect();
            for s in sources {
                if let Some(row) = self.sources.get_mut(&s) {
                    row.state = SourceState::Expired;
                }
                self.dirty_sources.remove(&s);
                self.queue_op(ConvIndexOp::SourceExpire(s));
            }
        }
        tracing::info!(files = removed, "conversations forgotten");
    }

    pub(super) fn close(&mut self, key: &SessionKey) {
        self.files.remove(key);
        self.unsynced.remove(key);
        self.dirty_keys.remove(key);
    }

    /// Review Focus 3 and 7: files are the truth after a crash. A torn last line is cut,
    /// files with no row are indexed, rows with no file are dropped, and each source's
    /// `saved_to` is raised to the highest `end` its records name.
    fn repair(&mut self) {
        let mut found: BTreeMap<SessionKey, (String, String)> = BTreeMap::new();
        let mut skipped = 0u64;
        let projects = std::fs::read_dir(&self.cfg.root)
            .into_iter()
            .flatten()
            .flatten();
        for p in projects {
            let Some(project) = p.file_name().to_str().and_then(decode_name) else {
                skipped += 1;
                continue;
            };
            for f in std::fs::read_dir(p.path()).into_iter().flatten().flatten() {
                let name = f.file_name();
                let key = name.to_str().and_then(key_from_file_name);
                match key {
                    Some(k) => {
                        let rel = format!(
                            "{}/{}",
                            p.file_name().to_string_lossy(),
                            name.to_string_lossy()
                        );
                        found.insert(k, (project.clone(), rel));
                    }
                    None => skipped += 1,
                }
            }
        }
        let (mut indexed, mut dropped, mut raised) = (0u64, 0u64, 0u64);
        let gone: Vec<SessionKey> = self
            .index
            .keys()
            .filter(|k| !found.contains_key(*k))
            .cloned()
            .collect();
        for k in gone {
            self.index.remove(&k);
            self.queue_op(ConvIndexOp::Remove(k));
            dropped += 1;
        }
        let mut ends: BTreeMap<String, u64> = BTreeMap::new();
        for (key, (project, rel)) in found {
            let path = self.cfg.root.join(&rel);
            let Ok(scan) = scan_file(&path) else {
                skipped += 1;
                continue;
            };
            for (h, e) in scan.ends {
                let v = ends.entry(h).or_insert(0);
                *v = (*v).max(e);
            }
            let fresh = match self.index.get(&key) {
                Some(r) => r.file != rel || r.conv.bytes != scan.bytes,
                None => true,
            };
            if !fresh {
                continue;
            }
            if !self.index.contains_key(&key) {
                indexed += 1;
            }
            let (kind, tool) = guess_kind(&key, &project);
            let old = self.index.get(&key).map(|r| (r.conv.kind, r.conv.tool));
            let (kind, tool) = old.unwrap_or((kind, tool));
            let now = self.now();
            let row = ConvIndexRow {
                conv: ConvFile {
                    key: key.clone(),
                    project,
                    kind,
                    tool,
                    bytes: scan.bytes,
                    first_at: scan.first_at.unwrap_or(now),
                    last_at: scan.last_at.unwrap_or(now),
                },
                file: rel,
                records: scan.records,
            };
            self.index.insert(key.clone(), row);
            self.dirty_keys.insert(key);
        }
        let hashes: Vec<(String, String)> = self
            .sources
            .values()
            .map(|s| (s.source.clone(), s.path_hash.clone()))
            .collect();
        for (source, hash) in hashes {
            if let Some(end) = ends.remove(&hash) {
                let s = self.sources.get_mut(&source).expect("listed above");
                if end > s.saved_to {
                    s.saved_to = end;
                    self.dirty_sources.insert(source);
                    raised += 1;
                }
            }
        }
        self.recovered = ends;
        tracing::info!(
            indexed,
            dropped,
            raised,
            skipped,
            files = self.index.len(),
            "conversation store checked"
        );
    }
}

fn rel_file(project: &str, key: &SessionKey) -> Option<String> {
    Some(format!(
        "{}/{}",
        project_dir_name(project)?,
        key_file_name(key)?
    ))
}

fn tool_of_key(key: &SessionKey) -> Option<Tool> {
    if key.0.starts_with("claude:") {
        Some(Tool::Claude)
    } else if key.0.starts_with("codex:") {
        Some(Tool::Codex)
    } else {
        None
    }
}

fn kind_and_tool(origin: &Origin, key: &SessionKey) -> (ConvKind, Option<Tool>) {
    match origin {
        Origin::Observe { tool, .. } => (ConvKind::Observed, Some(*tool)),
        Origin::Launch { kind, .. } => (*kind, tool_of_key(key)),
        Origin::Owner { .. } => (ConvKind::Launched, tool_of_key(key)),
        Origin::Console => (ConvKind::Console, None),
    }
}

/// For a file found with no index row: the console folder, else by its key's tool.
fn guess_kind(key: &SessionKey, project: &str) -> (ConvKind, Option<Tool>) {
    if project == CONSOLE_PROJECT || is_console_key(key) {
        (ConvKind::Console, None)
    } else {
        (ConvKind::Observed, tool_of_key(key))
    }
}

/// The record's JSON: the line's own bytes when it is JSON and nothing is masked (Review
/// Focus 4: byte for byte as received), re-serialized only when masking changed a string,
/// and `{"text": …}` for a line that is not JSON.
pub fn record_json(line: &[u8], redact: bool) -> String {
    match serde_json::from_slice::<Value>(line) {
        Ok(mut v) => {
            if redact && mask_value(&mut v) > 0 {
                v.to_string()
            } else {
                // Valid JSON is valid UTF-8.
                String::from_utf8_lossy(line).into_owned()
            }
        }
        Err(_) => {
            let text = String::from_utf8_lossy(line);
            let text = if redact {
                redact_text(&text).text.into_owned()
            } else {
                text.into_owned()
            };
            serde_json::json!({ "text": text }).to_string()
        }
    }
}

fn mask_value(v: &mut Value) -> u32 {
    match v {
        Value::String(s) => {
            let r = redact_text(s);
            let n = r.total();
            if n > 0 {
                *s = r.text.into_owned();
            }
            n
        }
        Value::Array(a) => a.iter_mut().map(mask_value).sum(),
        Value::Object(o) => o.values_mut().map(mask_value).sum(),
        _ => 0,
    }
}

/// Complete lines from `offset`, as `(start, end, line)`, the same split as the tailer
/// (no `\n`, one trailing `\r` dropped). Nothing when the file is not the one the offset
/// belongs to.
fn read_from(
    path: &Path,
    offset: u64,
    identity: Option<(u64, u64)>,
) -> std::io::Result<Vec<(u64, u64, Vec<u8>)>> {
    let mut f = File::open(path)?;
    let meta = f.metadata()?;
    if identity_of(&meta) != identity || meta.len() < offset {
        return Ok(Vec::new());
    }
    f.seek(SeekFrom::Start(offset))?;
    let mut r = BufReader::new(f);
    let mut out = Vec::new();
    let mut at = offset;
    loop {
        let mut line = Vec::new();
        let n = r.read_until(b'\n', &mut line)? as u64;
        if line.pop() != Some(b'\n') {
            break;
        }
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        out.push((at, at + n, line));
        at += n;
    }
    Ok(out)
}

#[cfg(unix)]
fn identity_of(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn identity_of(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

struct Scan {
    bytes: u64,
    records: u64,
    first_at: Option<Ts>,
    last_at: Option<Ts>,
    /// `(path_hash, end)` of observe records near the end.
    ends: Vec<(String, u64)>,
}

/// Cuts a torn last line, then reads the first record and the last `REPAIR_RECORDS` ones
/// (reading back until that many complete records, or the start, are covered).
fn scan_file(path: &Path) -> Result<Scan, PermError> {
    let mut f = perms::open_rw(path)?;
    let io = |e: std::io::Error| PermError::io(path, &e);
    let len = f.metadata().map_err(io)?.len();
    let tail = read_tail(&mut f, len, REPAIR_RECORDS).map_err(io)?;
    let cut = if tail.ends_with(b"\n") || tail.is_empty() {
        len
    } else {
        let keep = tail.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        len - (tail.len() - keep) as u64
    };
    if cut < len {
        f.set_len(cut).map_err(io)?;
        f.sync_data().map_err(io)?;
        tracing::info!(bytes = len - cut, "cut a torn conversation line");
    }
    let tail = &tail[..tail.len() - (len - cut) as usize];
    let records: Vec<Record> = tail
        .split(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect();
    // In file order, a reset marker drops the ends saved before it from the replaced file:
    // they are offsets in a file that no longer exists, and would skip the new one's lines.
    let mut ends: Vec<(String, u64)> = Vec::new();
    for r in &records {
        match &r.src {
            Src::Observe { path_hash, end, .. } => ends.push((path_hash.clone(), *end)),
            Src::Pelhaim if r.rec.get("text").and_then(Value::as_str) == Some(RESET_MARKER) => {
                match r.rec.get("reset").and_then(Value::as_str) {
                    Some(h) => ends.retain(|(e, _)| e != h),
                    None => ends.clear(),
                }
            }
            _ => {}
        }
    }
    let mut first = Vec::new();
    f.seek(SeekFrom::Start(0)).map_err(io)?;
    BufReader::new(&mut f)
        .read_until(b'\n', &mut first)
        .map_err(io)?;
    let first_at = serde_json::from_slice::<Record>(first.trim_ascii_end())
        .ok()
        .map(|r| r.at);
    let records_total = count_lines(&mut f).map_err(io)?;
    Ok(Scan {
        bytes: cut,
        records: records_total,
        first_at,
        last_at: records.last().map(|r| r.at),
        ends,
    })
}

/// The file's last bytes, back to just after the `(n + 1)`th newline from the end, or all.
fn read_tail(f: &mut File, len: u64, n: usize) -> std::io::Result<Vec<u8>> {
    const CHUNK: u64 = 64 * 1024;
    let mut buf: Vec<u8> = Vec::new();
    let mut pos = len;
    while pos > 0 {
        let step = CHUNK.min(pos);
        pos -= step;
        let mut chunk = vec![0; step as usize];
        f.seek(SeekFrom::Start(pos))?;
        f.read_exact(&mut chunk)?;
        chunk.extend_from_slice(&buf);
        buf = chunk;
        let newlines = buf.iter().filter(|b| **b == b'\n').count();
        if newlines > n {
            let mut seen = 0;
            let cut = buf
                .iter()
                .rposition(|b| {
                    if *b == b'\n' {
                        seen += 1;
                    }
                    seen > n
                })
                .map_or(0, |i| i + 1);
            return Ok(buf.split_off(cut));
        }
    }
    Ok(buf)
}

fn count_lines(f: &mut File) -> std::io::Result<u64> {
    f.seek(SeekFrom::Start(0))?;
    let mut r = BufReader::new(f);
    let mut n = 0u64;
    loop {
        let buf = r.fill_buf()?;
        if buf.is_empty() {
            return Ok(n);
        }
        n += buf.iter().filter(|b| **b == b'\n').count() as u64;
        let len = buf.len();
        r.consume(len);
    }
}
