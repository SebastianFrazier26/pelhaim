//! `pelhaim forget` (spec §5, Open question 2 (a)): deletes saved conversations and their
//! index rows, and tombstones each session so it is never saved again. Reviews, decisions
//! and database backups are kept.

use std::fmt::Write as _;
use std::path::Path;

use chrono::{FixedOffset, NaiveDate};
use pelhaim_core::conversation::{ConvFile, is_console_key};
use pelhaim_core::{SessionKey, Ts};
use pelhaim_store::{ConvIndexRow, LockError, Store, StoreError};

use crate::config::Config;
use crate::env::Env;

/// Which saved conversations a forget removes.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Selector {
    Session(SessionKey),
    Project(String),
    /// Files last written before local midnight of this date.
    Before(NaiveDate),
    /// Everything, the console's monthly files included.
    All,
}

impl Selector {
    pub fn matches(&self, c: &ConvFile, offset: FixedOffset) -> bool {
        match self {
            Selector::Session(k) => &c.key == k,
            Selector::Project(p) => &c.project == p,
            Selector::Before(d) => {
                let midnight = d
                    .and_hms_opt(0, 0, 0)
                    .and_then(|m| m.and_local_timezone(offset).single());
                midnight.is_some_and(|m| c.last_at < m)
            }
            Selector::All => true,
        }
    }
}

/// Console keys are deleted but never tombstoned: the console is pelhaim's own chat, and a
/// tombstone would stop this month's file saving until the next month.
pub fn tombstones(key: &SessionKey) -> bool {
    !is_console_key(key)
}

pub enum CliError {
    /// The board holds the data folder.
    Running,
    Lock(LockError),
    Store(StoreError),
    Io(std::io::Error),
}

impl std::fmt::Display for CliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CliError::Running => f.write_str(RUNNING),
            CliError::Lock(e) => write!(f, "{e}"),
            CliError::Store(e) => write!(f, "{e}"),
            CliError::Io(e) => write!(f, "{e}"),
        }
    }
}

/// Proposals (plan Task 8).
pub const RUNNING: &str =
    "pelhaim is running: use [Forget] in the train view, or quit pelhaim first";
pub const NOTHING_SAVED: &str = "nothing saved yet";
pub const NOTHING_MATCHED: &str = "nothing matched";
pub const NOTHING_SAVED_NOT_FROM_NOW: &str = "nothing saved; it will not be saved from now on";
pub const KEPT: &str = "saved reviews and decisions are kept";
pub const DRY_RUN: &str = "dry run: nothing was deleted";

/// The CLI. Refuses while the board holds the data folder (no IPC); on a database M3c has
/// never opened (schema 5 or older, or none), there is nothing to forget and nothing is
/// upgraded. With no board to ask, a matched session written within `[observe]
/// active_window` counts as still running.
pub fn run(
    cfg: &Config,
    env: &dyn Env,
    sel: &Selector,
    dry_run: bool,
    offset: FixedOffset,
    now: Ts,
) -> Result<String, CliError> {
    let data = Config::data_dir(env);
    let _lock = match pelhaim_store::lock_data_dir(&data) {
        Ok(l) => l,
        Err(LockError::Held { .. }) => return Err(CliError::Running),
        Err(e) => return Err(CliError::Lock(e)),
    };
    let db = crate::run::db_path(env);
    if !db.exists() {
        return Ok(format!("{NOTHING_SAVED}\n"));
    }
    match Store::open_read_only(&db) {
        Ok(_) => {}
        Err(StoreError::NeedsUpgrade(_)) => return Ok(format!("{NOTHING_SAVED}\n")),
        Err(e) => return Err(CliError::Store(e)),
    }
    let mut store = Store::open(&db).map_err(CliError::Store)?;
    let root = super::root(&data);
    let rows: Vec<ConvIndexRow> = store
        .conversation_index()
        .map_err(CliError::Store)?
        .into_iter()
        .filter(|r| sel.matches(&r.conv, offset))
        .collect();
    // Open question 2 (a): an explicit session is never saved again, saved or not yet.
    let unsaved = match sel {
        Selector::Session(k) if rows.is_empty() && tombstones(k) => Some(k),
        _ => None,
    };
    if let Some(k) = unsaved {
        if !dry_run {
            store.forget_key(k, now).map_err(CliError::Store)?;
        }
        let mut out = format!("{}: {NOTHING_SAVED_NOT_FROM_NOW}\n", k.0);
        if dry_run {
            let _ = writeln!(out, "{DRY_RUN}");
        }
        return Ok(out);
    }
    if rows.is_empty() {
        return Ok(format!("{NOTHING_MATCHED}\n"));
    }
    let live_after =
        now - chrono::Duration::from_std(cfg.observe.active_window.0).unwrap_or_default();
    let mut out = String::new();
    let (mut bytes, mut live) = (0u64, 0usize);
    for r in &rows {
        if !dry_run {
            forget_rows(&mut store, &root.join(&r.file), &r.conv.key, now)?;
        }
        let _ = writeln!(out, "{}", removed_line(r, offset));
        bytes += r.conv.bytes;
        if tombstones(&r.conv.key) && r.conv.last_at >= live_after {
            live += 1;
        }
    }
    let files = if rows.len() == 1 { "file" } else { "files" };
    let _ = writeln!(out, "{} {files}, {} in all", rows.len(), size(bytes));
    if live > 0 {
        let _ = writeln!(
            out,
            "{live} of these sessions are still running and will not be saved again"
        );
    }
    let _ = writeln!(out, "{KEPT}");
    if dry_run {
        let _ = writeln!(out, "{DRY_RUN}");
    }
    Ok(out)
}

/// The tombstone first (except for the console), then the file, then its index row and
/// sources: a crash or a failed delete leaves the session unsaved, never deleted and saved
/// again.
pub fn forget_rows(
    store: &mut Store,
    file: &Path,
    key: &SessionKey,
    at: Ts,
) -> Result<(), CliError> {
    if tombstones(key) {
        store.forget_key(key, at).map_err(CliError::Store)?;
    }
    remove_file(file).map_err(CliError::Io)?;
    store.conversation_remove(key).map_err(CliError::Store)?;
    for s in store.sources().map_err(CliError::Store)? {
        if &s.session_key == key {
            store.source_expire(&s.source).map_err(CliError::Store)?;
        }
    }
    Ok(())
}

/// A file already gone counts as removed: a crash may have come between it and its row.
pub fn remove_file(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Proposal: `removed <project>/<key> (<size>, <first>–<last>)`.
pub fn removed_line(r: &ConvIndexRow, offset: FixedOffset) -> String {
    let day = |t: Ts| t.with_timezone(&offset).format("%Y-%m-%d").to_string();
    format!(
        "removed {}/{} ({}, {}–{})",
        r.conv.project,
        r.conv.key.0,
        size(r.conv.bytes),
        day(r.conv.first_at),
        day(r.conv.last_at)
    )
}

pub fn size(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut v = bytes as f64 / 1024.0;
    let mut unit = UNITS[0];
    for u in &UNITS[1..] {
        if v < 1024.0 {
            break;
        }
        v /= 1024.0;
        unit = u;
    }
    format!("{v:.1} {unit}")
}
