//! Spec §5 retention: at start-up and hourly, whole files only, oldest first.

use std::collections::BTreeSet;

use pelhaim_core::SessionKey;
use pelhaim_core::conversation::retention_plan;
use pelhaim_store::SourceState;

use super::writer::{ConvIndexOp, Writer};

impl Writer {
    /// Each chosen file is deleted, then its index row, then its sources are marked
    /// `expired`, so nothing before their `saved_to` is saved again.
    pub(super) fn retain(&mut self) {
        if !self.cfg.save {
            return;
        }
        let files: Vec<_> = self.index.values().map(|r| r.conv.clone()).collect();
        let live = self.live_keys();
        let doomed = retention_plan(
            &files,
            &live,
            self.now(),
            self.cfg.keep_days,
            self.cfg.max_total,
        );
        let (mut removed, mut bytes) = (0u64, 0u64);
        for key in doomed {
            let Some(row) = self.index.get(&key).cloned() else {
                continue;
            };
            self.close(&key);
            self.live.clear(&key);
            let path = self.cfg.root.join(&row.file);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    tracing::warn!(session = key.0.as_str(), kind = %e.kind(), "retention could not delete a file");
                    continue;
                }
            }
            self.index.remove(&key);
            self.queue_op(ConvIndexOp::Remove(key.clone()));
            let expired: Vec<String> = self
                .sources
                .values()
                .filter(|s| s.session_key == key)
                .map(|s| s.source.clone())
                .collect();
            for s in expired {
                if let Some(row) = self.sources.get_mut(&s) {
                    row.state = SourceState::Expired;
                }
                self.queue_op(ConvIndexOp::SourceExpire(s));
            }
            removed += 1;
            bytes += row.conv.bytes;
        }
        if removed > 0 {
            tracing::info!(files = removed, bytes, "conversation retention");
        }
    }

    /// Sessions the board still shows, the launched ones, and this month's console file.
    fn live_keys(&self) -> BTreeSet<SessionKey> {
        let mut live: BTreeSet<SessionKey> = self.launched.clone();
        live.insert(self.console_key_now());
        if let Some(snap) = self.snapshot() {
            live.extend(snap.trains.values().map(|t| t.session.clone()));
        }
        live
    }
}
