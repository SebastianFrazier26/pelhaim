//! The window's side of saved conversations (plan Task 9): bounded tail reads off the UI
//! thread, a small cache, live appends from the writer's ring, and the saved list.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use pelhaim_core::conversation::{
    ConvKind, ConvRow, ConvStatus, ConvTarget, LoadedConversation, SavedConversation,
    rows_from_record,
};
use pelhaim_core::{Decision, DecisionId, PlanId, SessionKey, Snapshot};
use pelhaim_store::ConvIndexRow;
use tokio::sync::{mpsc, oneshot};

use super::forget::Selector;
use super::live::{LIVE_RECORDS, Live};
use super::read::{TAIL_BYTES, first_text, read_tail_to};
use super::writer::ConvCmd;
use crate::engine_task::EngineHandle;
use crate::store_worker::StoreJob;

/// Proposal (plan Task 9): conversations kept loaded.
pub const CONV_CACHE: usize = 4;
/// Proposal (plan Task 9): a loaded conversation no view has asked for this long is dropped.
pub const CONV_IDLE: Duration = Duration::from_secs(60);
/// The saved list is read again at most this often while the picker asks for it.
const SAVED_EVERY: Duration = Duration::from_secs(5);
/// The picker lists this many sessions, newest first.
pub const SAVED_MAX: usize = 500;

type Waker = Arc<dyn Fn() + Send + Sync>;

/// Numbers each read of a file, across sessions, for `LoadedConversation::load`.
static NEXT_LOAD: AtomicU64 = AtomicU64::new(1);

pub struct Conversations {
    root: PathBuf,
    live: Option<Arc<Live>>,
    cmds: Option<mpsc::Sender<ConvCmd>>,
    state: Mutex<State>,
    wake: Mutex<Option<Waker>>,
}

#[derive(Default)]
struct State {
    entries: VecDeque<Entry>,
    next_load: u64,
    saved: Arc<Vec<SavedConversation>>,
    saved_at: Option<Instant>,
    saved_loading: bool,
    /// The first text found per session, and the size it was looked for at.
    firsts: HashMap<SessionKey, (u64, Option<String>)>,
}

struct Entry {
    key: SessionKey,
    epoch: u64,
    /// The newest decision on the board when loaded: a newer one reloads the decisions.
    newest: Option<DecisionId>,
    wanted: Instant,
    /// The load whose result is awaited; results of other loads are dropped.
    load: Option<u64>,
    data: Data,
    /// Ring records at or past this offset are not in `data` yet.
    next_off: u64,
    /// Rows kept: those read from the file plus `LIVE_RECORDS` live ones; older go first.
    cap: usize,
    /// Rows per record of `data`, oldest first, so the cap drops whole records and counts
    /// them as records.
    record_rows: VecDeque<usize>,
}

enum Data {
    None,
    Missing,
    Ready(Arc<LoadedConversation>),
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The session a target shows.
pub fn key_of(snap: &Snapshot, who: &ConvTarget) -> Option<SessionKey> {
    match who {
        ConvTarget::Train(id) => snap.trains.get(id).map(|t| t.session.clone()),
        ConvTarget::Saved(k) => Some(k.clone()),
    }
}

/// The plan steps of the train that runs `key`, when it is on the board.
pub fn steps_of(snap: &Snapshot, key: &SessionKey) -> Vec<(PlanId, String)> {
    let Some(t) = snap.trains.values().find(|t| &t.session == key) else {
        return Vec::new();
    };
    snap.tracks
        .get(&t.track)
        .map(|tr| {
            tr.stations
                .iter()
                .filter_map(|s| snap.stations.get(s)?.plan.clone())
                .collect()
        })
        .unwrap_or_default()
}

struct Loaded {
    data: Data,
    next_off: u64,
    record_rows: VecDeque<usize>,
}

impl Conversations {
    pub fn new(
        root: PathBuf,
        live: Option<Arc<Live>>,
        cmds: Option<mpsc::Sender<ConvCmd>>,
    ) -> Arc<Conversations> {
        Arc::new(Conversations {
            root,
            live,
            cmds,
            state: Mutex::new(State::default()),
            wake: Mutex::new(None),
        })
    }

    pub fn set_waker(&self, w: Waker) {
        *lock(&self.wake) = Some(w);
    }

    fn wake(&self) {
        if let Some(w) = lock(&self.wake).clone() {
            w();
        }
    }

    pub fn request(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        handle: &EngineHandle,
        snap: &Snapshot,
        who: &ConvTarget,
    ) {
        let Some(key) = key_of(snap, who) else {
            return;
        };
        let now = Instant::now();
        let newest = snap.decisions_recent.first().map(|d| d.id);
        let ring = self.live.as_ref().and_then(|l| l.since(&key, u64::MAX));
        let mut decisions_for: Option<u64> = None;
        let load = {
            let mut st = lock(&self.state);
            let mut dropped = Vec::new();
            st.entries.retain(|e| {
                let keep = e.key == key || now.duration_since(e.wanted) < CONV_IDLE;
                if !keep {
                    dropped.push(e.key.clone());
                }
                keep
            });
            let id = st.next_load;
            let start = match st.entries.iter_mut().find(|e| e.key == key) {
                Some(e) => {
                    e.wanted = now;
                    // Only a forget, a retention delete or a first file re-reads it; a new
                    // decision anywhere on the board reloads the decisions alone, so the
                    // rows (and a view's selection in them) stay as they are.
                    let reread = ring.as_ref().is_some_and(|r| {
                        r.epoch != e.epoch || (matches!(e.data, Data::Missing) && r.row.is_some())
                    });
                    if !reread && e.newest != newest && e.load.is_none() {
                        e.newest = newest;
                        if let Data::Ready(l) = &e.data {
                            decisions_for = Some(l.load);
                        }
                    }
                    if !reread || e.load.is_some() {
                        None
                    } else {
                        if let Some(r) = &ring {
                            e.epoch = r.epoch;
                        }
                        e.newest = newest;
                        e.load = Some(id);
                        Some(id)
                    }
                }
                None => {
                    while st.entries.len() >= CONV_CACHE {
                        let oldest = st
                            .entries
                            .iter()
                            .enumerate()
                            .min_by_key(|(_, e)| e.wanted)
                            .map(|(i, _)| i);
                        if let Some(e) = oldest.and_then(|i| st.entries.remove(i)) {
                            dropped.push(e.key);
                        }
                    }
                    let epoch = self.live.as_ref().map_or(0, |l| l.watch(&key));
                    st.entries.push_back(Entry {
                        key: key.clone(),
                        epoch,
                        newest,
                        wanted: now,
                        load: Some(id),
                        data: Data::None,
                        next_off: 0,
                        cap: 0,
                        record_rows: VecDeque::new(),
                    });
                    Some(id)
                }
            };
            if start.is_some() {
                st.next_load += 1;
            }
            if let Some(l) = &self.live {
                for k in dropped.iter().filter(|k| **k != key) {
                    l.unwatch(k);
                }
            }
            start
        };
        if let Some(read) = decisions_for {
            let (me, handle, steps, key) = (
                self.clone(),
                handle.clone(),
                steps_of(snap, &key),
                key.clone(),
            );
            rt.spawn(async move {
                let mut found = decisions(&handle, Some(key.clone()), steps).await;
                found.reverse();
                me.finish_decisions(&key, read, found);
            });
        }
        let Some(id) = load else {
            return;
        };
        let (me, handle, steps) = (self.clone(), handle.clone(), steps_of(snap, &key));
        rt.spawn(async move {
            let loaded = me.load(&handle, &key, steps).await;
            me.finish(&key, id, loaded);
        });
    }

    async fn load(
        &self,
        handle: &EngineHandle,
        key: &SessionKey,
        steps: Vec<(PlanId, String)>,
    ) -> Loaded {
        let mut decisions = decisions(handle, Some(key.clone()), steps).await;
        decisions.reverse();
        let ring_row = self
            .live
            .as_ref()
            .and_then(|l| l.since(key, u64::MAX))
            .and_then(|s| s.row);
        let row = match ring_row {
            Some(r) => Some(r),
            None => index(handle).await.into_iter().find(|r| &r.conv.key == key),
        };
        let Some(row) = row else {
            return Loaded {
                data: Data::Missing,
                next_off: 0,
                record_rows: VecDeque::new(),
            };
        };
        let path = self.root.join(&row.file);
        let read = tokio::task::spawn_blocking(move || read_tail_to(&path, TAIL_BYTES)).await;
        match read {
            Ok(Ok(tail)) => {
                let per: Vec<Vec<Arc<ConvRow>>> = tail
                    .records
                    .iter()
                    .map(|r| rows_from_record(r).into_iter().map(Arc::new).collect())
                    .collect();
                let record_rows = per.iter().map(Vec::len).collect();
                Loaded {
                    data: Data::Ready(Arc::new(LoadedConversation {
                        file: row.conv,
                        rows: per.into_iter().flatten().collect(),
                        earlier: tail.earlier,
                        earlier_records: if tail.earlier {
                            row.records.saturating_sub(tail.records.len() as u64)
                        } else {
                            0
                        },
                        trimmed: 0,
                        load: NEXT_LOAD.fetch_add(1, Ordering::Relaxed),
                        decisions,
                    })),
                    next_off: tail.len,
                    record_rows,
                }
            }
            Ok(Err(e)) => {
                tracing::debug!(kind = e.kind(), "a saved conversation could not be read");
                Loaded {
                    data: Data::Missing,
                    next_off: 0,
                    record_rows: VecDeque::new(),
                }
            }
            Err(_) => Loaded {
                data: Data::Missing,
                next_off: 0,
                record_rows: VecDeque::new(),
            },
        }
    }

    fn finish(&self, key: &SessionKey, id: u64, loaded: Loaded) {
        {
            let mut st = lock(&self.state);
            let Some(e) = st
                .entries
                .iter_mut()
                .find(|e| &e.key == key && e.load == Some(id))
            else {
                return;
            };
            e.load = None;
            e.cap = match &loaded.data {
                Data::Ready(l) => l.rows.len() + LIVE_RECORDS,
                _ => 0,
            };
            e.data = loaded.data;
            e.next_off = loaded.next_off;
            e.record_rows = loaded.record_rows;
        }
        self.wake();
    }

    /// Swaps in fresh decisions, keeping the rows and their `load`, unless the conversation
    /// was read again meanwhile.
    fn finish_decisions(&self, key: &SessionKey, read: u64, found: Vec<Decision>) {
        {
            let mut st = lock(&self.state);
            let Some(e) = st.entries.iter_mut().find(|e| &e.key == key) else {
                return;
            };
            let Data::Ready(l) = &e.data else {
                return;
            };
            if l.load != read || l.decisions == found {
                return;
            }
            let mut next = (**l).clone();
            next.decisions = found;
            e.data = Data::Ready(Arc::new(next));
        }
        self.wake();
    }

    /// The cached conversation, with whatever the writer appended since it was read.
    pub fn status(&self, snap: &Snapshot, who: &ConvTarget) -> ConvStatus {
        let Some(key) = key_of(snap, who) else {
            return ConvStatus::Missing;
        };
        let mut st = lock(&self.state);
        let Some(e) = st.entries.iter_mut().find(|e| e.key == key) else {
            return ConvStatus::Loading;
        };
        let Data::Ready(l) = &e.data else {
            return match e.data {
                Data::Missing => ConvStatus::Missing,
                _ => ConvStatus::Loading,
            };
        };
        let fresh = self
            .live
            .as_ref()
            .and_then(|lv| lv.since(&key, e.next_off))
            .filter(|s| s.epoch == e.epoch && !s.records.is_empty());
        if let Some(s) = fresh {
            // Rows are `Arc`s: this copies pointers, not the text, once per batch of appends.
            let mut next = (**l).clone();
            for (_, r) in &s.records {
                let rows = rows_from_record(r);
                e.record_rows.push_back(rows.len());
                next.rows.extend(rows.into_iter().map(Arc::new));
            }
            // Whole records go, oldest first, so `earlier_records` stays a count of records.
            let (mut rows, mut records) = (0usize, 0u64);
            while next.rows.len() - rows > e.cap {
                let Some(n) = e.record_rows.pop_front() else {
                    break;
                };
                rows += n;
                records += 1;
            }
            if records > 0 {
                next.rows.drain(..rows.min(next.rows.len()));
                next.earlier = true;
                next.earlier_records += records;
                next.trimmed += rows as u64;
            }
            if let Some(row) = s.row {
                next.file = row.conv;
            }
            e.next_off = s.records.last().map_or(e.next_off, |(off, _)| off + 1);
            e.data = Data::Ready(Arc::new(next));
        }
        match &e.data {
            Data::Ready(l) => ConvStatus::Ready(l.clone()),
            _ => ConvStatus::Loading,
        }
    }

    /// `[Forget]`: the writer deletes the file and tombstones the session; the cached copy
    /// goes at once.
    pub fn forget(&self, snap: &Snapshot, who: &ConvTarget) {
        let Some(key) = key_of(snap, who) else {
            return;
        };
        match &self.cmds {
            Some(c)
                if c.try_send(ConvCmd::Forget(Selector::Session(key.clone())))
                    .is_ok() => {}
            _ => tracing::warn!("forget dropped: no conversation writer"),
        }
        let mut st = lock(&self.state);
        if let Some(e) = st.entries.iter_mut().find(|e| e.key == key) {
            e.data = Data::Missing;
            e.load = None;
            e.next_off = 0;
        }
        st.saved_at = None;
    }

    /// The saved sessions, newest first; read again in the background when stale.
    pub fn saved(
        self: &Arc<Self>,
        rt: &tokio::runtime::Handle,
        handle: &EngineHandle,
    ) -> Arc<Vec<SavedConversation>> {
        let mut st = lock(&self.state);
        let stale = st.saved_at.is_none_or(|t| t.elapsed() >= SAVED_EVERY);
        if stale && !st.saved_loading {
            st.saved_loading = true;
            let (me, handle) = (self.clone(), handle.clone());
            let firsts = st.firsts.clone();
            rt.spawn(async move {
                let rows = index(&handle).await;
                let root = me.root.clone();
                let list = tokio::task::spawn_blocking(move || saved_list(&root, rows, firsts))
                    .await
                    .unwrap_or_default();
                {
                    let mut st = lock(&me.state);
                    for s in &list {
                        st.firsts
                            .insert(s.file.key.clone(), (s.file.bytes, s.first.clone()));
                    }
                    st.saved = Arc::new(list);
                    st.saved_at = Some(Instant::now());
                    st.saved_loading = false;
                }
                me.wake();
            });
        }
        st.saved.clone()
    }
}

/// Never the console: its rows are the reply log's, restored there.
fn saved_list(
    root: &Path,
    mut rows: Vec<ConvIndexRow>,
    firsts: HashMap<SessionKey, (u64, Option<String>)>,
) -> Vec<SavedConversation> {
    rows.retain(|r| r.conv.kind != ConvKind::Console);
    rows.sort_by_key(|r| std::cmp::Reverse(r.conv.last_at));
    rows.truncate(SAVED_MAX);
    rows.into_iter()
        .map(|r| {
            let first = match firsts.get(&r.conv.key) {
                Some((_, Some(t))) => Some(t.clone()),
                Some((bytes, None)) if *bytes == r.conv.bytes => None,
                _ => first_text(&root.join(&r.file)),
            };
            SavedConversation {
                file: r.conv,
                first,
            }
        })
        .collect()
}

pub async fn decisions(
    handle: &EngineHandle,
    session: Option<SessionKey>,
    steps: Vec<(PlanId, String)>,
) -> Vec<Decision> {
    let (tx, rx) = oneshot::channel();
    handle.query_store(StoreJob::Decisions {
        session,
        steps,
        reply: tx,
    });
    rx.await.unwrap_or_default()
}

async fn index(handle: &EngineHandle) -> Vec<ConvIndexRow> {
    let (tx, rx) = oneshot::channel();
    handle.query_store(StoreJob::ConversationIndex(tx));
    rx.await.unwrap_or_default()
}
