//! The live ring (plan Task 9): records the writer appends for sessions the window has open,
//! so an open train view grows without reading the file again.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, MutexGuard, PoisonError};

use pelhaim_core::SessionKey;
use pelhaim_core::conversation::Record;
use pelhaim_store::ConvIndexRow;

/// Proposal (plan Task 9): records kept per open session.
pub const LIVE_RECORDS: usize = 2000;

#[derive(Default)]
pub struct Live {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// Bumped on every clear, so a reader can tell its copy predates a forget.
    next_epoch: u64,
    rings: HashMap<SessionKey, Ring>,
}

struct Ring {
    epoch: u64,
    row: Option<ConvIndexRow>,
    /// `(byte offset in the file, record)`, oldest first.
    records: VecDeque<(u64, Record)>,
}

/// What the ring holds for one session since an offset.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Since {
    pub epoch: u64,
    /// The writer's index row as of its last append, which can be newer than the store's.
    pub row: Option<ConvIndexRow>,
    pub records: Vec<(u64, Record)>,
}

impl Live {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts keeping `key`'s appends; returns its epoch.
    pub fn watch(&self, key: &SessionKey) -> u64 {
        let mut g = self.lock();
        let epoch = g.next_epoch;
        g.rings
            .entry(key.clone())
            .or_insert_with(|| Ring {
                epoch,
                row: None,
                records: VecDeque::new(),
            })
            .epoch
    }

    pub fn unwatch(&self, key: &SessionKey) {
        self.lock().rings.remove(key);
    }

    pub fn watching(&self, key: &SessionKey) -> bool {
        self.lock().rings.contains_key(key)
    }

    /// `None` when `key` is not watched.
    pub fn since(&self, key: &SessionKey, from: u64) -> Option<Since> {
        let g = self.lock();
        let r = g.rings.get(key)?;
        Some(Since {
            epoch: r.epoch,
            row: r.row.clone(),
            records: r
                .records
                .iter()
                .filter(|(off, _)| *off >= from)
                .cloned()
                .collect(),
        })
    }

    pub fn push(&self, key: &SessionKey, row: &ConvIndexRow, offset: u64, rec: Record) {
        let mut g = self.lock();
        let Some(r) = g.rings.get_mut(key) else {
            return;
        };
        r.row = Some(row.clone());
        r.records.push_back((offset, rec));
        while r.records.len() > LIVE_RECORDS {
            r.records.pop_front();
        }
    }

    /// After a forget or a retention delete: the ring and its row go, and the epoch moves on.
    pub fn clear(&self, key: &SessionKey) {
        let mut g = self.lock();
        g.next_epoch += 1;
        let epoch = g.next_epoch;
        if let Some(r) = g.rings.get_mut(key) {
            r.epoch = epoch;
            r.row = None;
            r.records.clear();
        }
    }
}
