use std::collections::BTreeSet;
use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use pelhaim_core::conversation::{ConvFile, ConvKind};
use pelhaim_core::review::{ReviewBrief, ReviewKey, StationReview};
use pelhaim_core::{
    AlertId, AssignTarget, Decision, OwnerEvent, PlanId, PushedHead, RestoredPlan, RestoredState,
    RestoredStation, SavedPlan, SessionKey, StationTiming, Tool, Ts, Who,
};
use rusqlite::{Connection, OpenFlags, Transaction, params};

const SCHEMA_VERSION: i64 = 6;

// The unique index keeps decision logging idempotent across restarts: the
// engine forgets which alerts it logged, and may log one again under a new id.
const SCHEMA_V1: &str = "
CREATE TABLE events(id INTEGER PRIMARY KEY, ts TEXT NOT NULL, source TEXT NOT NULL, kind TEXT NOT NULL, payload_json TEXT NOT NULL);
CREATE TABLE assignments(session_key TEXT PRIMARY KEY, target_json TEXT NOT NULL, at TEXT NOT NULL);
CREATE TABLE tray(alert_id TEXT PRIMARY KEY);
CREATE TABLE decisions(id INTEGER PRIMARY KEY, json TEXT NOT NULL, written_to_md INTEGER NOT NULL);
CREATE UNIQUE INDEX decisions_source_alert ON decisions(json_extract(json, '$.source_alert'));
PRAGMA user_version = 1;
";

// Numbers only: the sample key is a session key and an ordinal, never a station name.
const SCHEMA_V2: &str = "
CREATE TABLE station_timings(sample_key TEXT PRIMARY KEY, project TEXT, estimate_secs INTEGER NOT NULL, actual_secs INTEGER NOT NULL, at TEXT NOT NULL);
PRAGMA user_version = 2;
";

// F5. Each row is the latest save, as JSON; the events table keeps the history.
const SCHEMA_V3: &str = "
CREATE TABLE plans(id INTEGER PRIMARY KEY, project TEXT NOT NULL, json TEXT NOT NULL);
CREATE TABLE stations(plan_id INTEGER NOT NULL, step TEXT NOT NULL, json TEXT NOT NULL, PRIMARY KEY(plan_id, step));
PRAGMA user_version = 3;
";

// Owner ruling 2026-12-22: pushed heads survive a restart. A table of its own, not a field in
// the plan JSON, so the version bump makes an older pelhaim refuse the file (after the
// backup) instead of re-saving plans without it.
const SCHEMA_V4: &str = "
CREATE TABLE pushed_heads(plan_id INTEGER NOT NULL, alert_key TEXT NOT NULL, branch TEXT NOT NULL, head TEXT NOT NULL, push_url TEXT NOT NULL, pr_url TEXT NOT NULL, PRIMARY KEY(plan_id, alert_key, branch));
PRAGMA user_version = 4;
";

// M3b review records. A table, not an `OwnerEvent`, so the `events` history never holds
// multi-MiB diffs; not a projection, so `rebuild_projections` leaves it alone. A row is
// replaced only by a capture with a higher `capture_seq` (replies can arrive out of order).
const SCHEMA_V5: &str = "
CREATE TABLE station_reviews(plan_id INTEGER NOT NULL, step TEXT NOT NULL, capture_seq INTEGER NOT NULL, head TEXT NOT NULL, brief_json TEXT NOT NULL, body_json TEXT NOT NULL, at TEXT NOT NULL, PRIMARY KEY(plan_id, step));
PRAGMA user_version = 5;
";

// M3c saved conversations. None is an `OwnerEvent` or a projection, so `rebuild_projections`
// leaves them alone. `conversations.file` is relative to `<data_dir>/conversations`;
// `conversation_sources` keeps how far each observed file is saved (by dev/inode), and
// `conversation_forgotten` is `forget`'s key-level tombstone. `station_reviews.masked` is the
// redaction `RULES_VERSION` a review was last masked with (0 = never).
const SCHEMA_V6: &str = "
CREATE TABLE conversations(session_key TEXT PRIMARY KEY, project TEXT NOT NULL, kind TEXT NOT NULL, tool TEXT NOT NULL, file TEXT NOT NULL UNIQUE, first_at TEXT NOT NULL, last_at TEXT NOT NULL, bytes INTEGER NOT NULL, records INTEGER NOT NULL);
CREATE TABLE conversation_sources(source TEXT PRIMARY KEY, path_hash TEXT NOT NULL, dev INTEGER, ino INTEGER, session_key TEXT NOT NULL, saved_to INTEGER NOT NULL, state TEXT NOT NULL);
CREATE TABLE conversation_forgotten(session_key TEXT PRIMARY KEY, at TEXT NOT NULL);
ALTER TABLE station_reviews ADD COLUMN masked INTEGER NOT NULL DEFAULT 0;
PRAGMA user_version = 6;
";

#[derive(Debug)]
pub enum StoreError {
    Io(std::io::Error),
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    Timestamp(chrono::ParseError),
    NewerSchema(i64),
    /// A read-only open found an older schema; only a board run upgrades it.
    NeedsUpgrade(i64),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StoreError::Io(e) => write!(f, "store directory: {e}"),
            StoreError::Sqlite(e) => write!(f, "store database: {e}"),
            StoreError::Json(e) => write!(f, "store record: {e}"),
            StoreError::Timestamp(e) => write!(f, "store timestamp: {e}"),
            StoreError::NewerSchema(v) => write!(
                f,
                "the store has schema version {v}, newer than this pelhaim ({SCHEMA_VERSION})"
            ),
            StoreError::NeedsUpgrade(v) => write!(
                f,
                "the store has schema version {v} and needs an upgrade to {SCHEMA_VERSION}; \
                 this command only reads it. Start the board once to upgrade (a backup of the \
                 old file is kept beside it)"
            ),
        }
    }
}

impl std::error::Error for StoreError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            StoreError::Io(e) => Some(e),
            StoreError::Sqlite(e) => Some(e),
            StoreError::Json(e) => Some(e),
            StoreError::Timestamp(e) => Some(e),
            StoreError::NewerSchema(_) | StoreError::NeedsUpgrade(_) => None,
        }
    }
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e)
    }
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e)
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        StoreError::Json(e)
    }
}

impl From<chrono::ParseError> for StoreError {
    fn from(e: chrono::ParseError) -> Self {
        StoreError::Timestamp(e)
    }
}

const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Review finding G (2026-12-21): the data folder holds decisions, alert text and plans, so
/// folders pelhaim creates are the owner's only (0700). An existing folder is left as it is.
pub fn private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(dir)
}

/// Creates `path` 0600 if missing, and narrows it to 0600 if it exists.
pub fn private_file(path: &Path) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    o.open(path)?;
    restrict(path)
}

fn restrict(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    if path.exists() {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Owner events plus their projections. Observe-derived state is never
/// stored; it is rebuilt from the session files on disk.
pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        if let Some(parent) = path.parent() {
            private_dir(parent)?;
        }
        private_file(path)?;
        let mut conn = Connection::open(path)?;
        // WAL lets `pelhaim decisions` or `--headless` read while the board writes;
        // the timeout is set explicitly because rusqlite's 5 s default may change.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        backup_before_upgrade(&conn, path)?;
        migrate(&mut conn)?;
        for suffix in ["-wal", "-shm"] {
            let mut p = path.as_os_str().to_owned();
            p.push(suffix);
            restrict(Path::new(&p))?;
        }
        Ok(Store { conn })
    }

    /// Review finding C (2026-12-21): for commands that only read (`pelhaim decisions`,
    /// `--headless`). Never creates, writes or upgrades the file; an older schema is
    /// `NeedsUpgrade`.
    pub fn open_read_only(path: &Path) -> Result<Store, StoreError> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StoreError::NewerSchema(version));
        }
        if version < SCHEMA_VERSION {
            return Err(StoreError::NeedsUpgrade(version));
        }
        Ok(Store { conn })
    }

    pub fn append(&mut self, ev: &OwnerEvent, at: Ts) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "INSERT INTO events(ts, source, kind, payload_json) VALUES (?1, 'owner', ?2, ?3)",
            params![ts_text(at), kind(ev), serde_json::to_string(ev)?],
        )?;
        project(&tx, ev, at)?;
        tx.commit()?;
        Ok(())
    }

    pub fn load(&self) -> Result<RestoredState, StoreError> {
        let mut assignments = Vec::new();
        let mut stmt = self
            .conn
            .prepare("SELECT session_key, target_json, at FROM assignments ORDER BY session_key")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let target: AssignTarget = serde_json::from_str(&r.get::<_, String>(1)?)?;
            assignments.push((
                SessionKey(r.get(0)?),
                target,
                parse_ts(&r.get::<_, String>(2)?)?,
            ));
        }

        let mut stmt = self.conn.prepare("SELECT alert_id FROM tray")?;
        let tray = stmt
            .query_map([], |r| r.get(0).map(AlertId))?
            .collect::<Result<_, _>>()?;

        let decisions = self.query_decisions(
            "SELECT json, written_to_md FROM decisions ORDER BY id LIMIT ?1",
            -1,
        )?;
        let mut stmt = self.conn.prepare(
            "SELECT sample_key, project, estimate_secs, actual_secs FROM station_timings ORDER BY rowid",
        )?;
        let timings = stmt
            .query_map([], |r| {
                Ok(StationTiming {
                    key: r.get(0)?,
                    project: r.get(1)?,
                    estimate_secs: r.get(2)?,
                    actual_secs: r.get(3)?,
                })
            })?
            .collect::<Result<_, _>>()?;
        Ok(RestoredState {
            assignments,
            tray,
            decisions,
            timings,
            plans: self.load_plans()?,
            review_briefs: self.review_briefs()?,
        })
    }

    fn load_plans(&self) -> Result<Vec<RestoredPlan>, StoreError> {
        let mut stmt = self.conn.prepare("SELECT json FROM plans ORDER BY id")?;
        let saved: Vec<String> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        let mut stmt = self
            .conn
            .prepare("SELECT json FROM stations WHERE plan_id = ?1 ORDER BY rowid")?;
        let mut heads = self.conn.prepare(
            "SELECT alert_key, branch, head, push_url, pr_url FROM pushed_heads
             WHERE plan_id = ?1 ORDER BY alert_key, branch",
        )?;
        let mut plans = Vec::new();
        for json in saved {
            let SavedPlan {
                plan,
                approved_at,
                prs_opened,
                prs_declined,
            } = serde_json::from_str(&json)?;
            let stations = stmt
                .query_map(params![plan.id.0], |r| r.get::<_, String>(0))?
                .map(|j| Ok(serde_json::from_str::<RestoredStation>(&j?)?))
                .collect::<Result<_, StoreError>>()?;
            let id = plan.id;
            let pushed = heads
                .query_map(params![id.0], |r| {
                    Ok(PushedHead {
                        plan: id,
                        alert_key: r.get(0)?,
                        branch: r.get(1)?,
                        head: r.get(2)?,
                        push_url: r.get(3)?,
                        pr_url: r.get(4)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            plans.push(RestoredPlan {
                plan,
                approved_at,
                stations,
                prs_opened,
                prs_declined,
                pushed,
            });
        }
        Ok(plans)
    }

    /// Newest first.
    pub fn decisions(&self, limit: usize) -> Result<Vec<Decision>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.query_decisions(
            "SELECT json, written_to_md FROM decisions ORDER BY id DESC LIMIT ?1",
            limit,
        )
    }

    /// A planned station's review; an observed one is computed on request and never saved.
    /// `masked` is the redaction rules version the review was masked with (0 = not masked).
    pub fn save_review(
        &mut self,
        r: &StationReview,
        at: Ts,
        masked: u32,
    ) -> Result<(), StoreError> {
        let ReviewKey::Planned { plan, step } = &r.key else {
            return Ok(());
        };
        self.conn.execute(
            "INSERT INTO station_reviews(plan_id, step, capture_seq, head, brief_json, body_json, at, masked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(plan_id, step) DO UPDATE SET capture_seq = excluded.capture_seq,
               head = excluded.head, brief_json = excluded.brief_json,
               body_json = excluded.body_json, at = excluded.at, masked = excluded.masked
             WHERE excluded.capture_seq > station_reviews.capture_seq",
            params![
                plan.0,
                step,
                seq_value(r.capture_seq),
                r.head,
                serde_json::to_string(&r.brief())?,
                serde_json::to_string(r)?,
                ts_text(at),
                masked
            ],
        )?;
        Ok(())
    }

    /// Saved reviews last masked with an older rules version (or never), oldest key first.
    pub fn reviews_masked_below(&self, version: u32) -> Result<Vec<(PlanId, String)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT plan_id, step FROM station_reviews WHERE masked < ?1 ORDER BY plan_id, step",
        )?;
        let rows = stmt.query_map(params![version], |r| Ok((PlanId(r.get(0)?), r.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Runs `f` over every review masked below `version` and saves it back with
    /// `masked = version`, one transaction per row. Returns how many rows it rewrote.
    /// `secure_delete` is on for the pass, so freed pages and cell space are zeroed and the
    /// old text leaves the file too (once `truncate_wal` has run).
    pub fn mask_reviews(
        &mut self,
        version: u32,
        f: impl Fn(&mut StationReview),
    ) -> Result<usize, StoreError> {
        self.conn.pragma_update(None, "secure_delete", "ON")?;
        let n = self.mask_reviews_inner(version, f);
        self.conn.pragma_update(None, "secure_delete", "OFF")?;
        n
    }

    /// Review fix (2026-12-28): pages freed before masking began (M3b replaced reviews in
    /// place, with `secure_delete` off) can still hold old unmasked bodies, which no row
    /// rewrite reaches. `VACUUM` rebuilds the file without them. It runs when a pass
    /// rewrote rows, and once per rules version otherwise (recorded in `store_meta`, so it
    /// does not repeat every start). Returns whether it ran.
    pub fn vacuum_after_masking(
        &mut self,
        version: u32,
        rewritten: usize,
    ) -> Result<bool, StoreError> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS store_meta(key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        )?;
        let done: Option<u32> = self
            .conn
            .query_row(
                "SELECT value FROM store_meta WHERE key = 'vacuumed_for_rules'",
                [],
                |r| r.get::<_, String>(0),
            )
            .map(|v| v.parse().ok())
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                e => Err(e),
            })?;
        if rewritten == 0 && done.is_some_and(|d| d >= version) {
            return Ok(false);
        }
        self.conn.execute_batch("VACUUM")?;
        self.conn.execute(
            "INSERT INTO store_meta(key, value) VALUES ('vacuumed_for_rules', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![version.to_string()],
        )?;
        Ok(true)
    }

    /// `PRAGMA wal_checkpoint(TRUNCATE)`, so the WAL no longer holds old pages. While a
    /// reader holds the WAL the checkpoint reports busy; it is retried every `every` until
    /// `within` has passed. `false` when it never got through.
    pub fn truncate_wal(
        &self,
        every: std::time::Duration,
        within: std::time::Duration,
    ) -> Result<bool, StoreError> {
        let until = std::time::Instant::now() + within;
        loop {
            let busy: i64 = self
                .conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0))?;
            if busy == 0 {
                return Ok(true);
            }
            if std::time::Instant::now() >= until {
                return Ok(false);
            }
            std::thread::sleep(every);
        }
    }

    fn mask_reviews_inner(
        &mut self,
        version: u32,
        f: impl Fn(&mut StationReview),
    ) -> Result<usize, StoreError> {
        let mut n = 0;
        for (plan, step) in self.reviews_masked_below(version)? {
            let tx = self.conn.transaction()?;
            let body: Option<String> = tx
                .query_row(
                    "SELECT body_json FROM station_reviews WHERE plan_id = ?1 AND step = ?2 AND masked < ?3",
                    params![plan.0, step, version],
                    |r| r.get(0),
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    e => Err(e),
                })?;
            let Some(body) = body else {
                continue;
            };
            let mut r: StationReview = serde_json::from_str(&body)?;
            f(&mut r);
            tx.execute(
                "UPDATE station_reviews SET body_json = ?1, brief_json = ?2, masked = ?3
                 WHERE plan_id = ?4 AND step = ?5",
                params![
                    serde_json::to_string(&r)?,
                    serde_json::to_string(&r.brief())?,
                    version,
                    plan.0,
                    step
                ],
            )?;
            tx.commit()?;
            n += 1;
        }
        Ok(n)
    }

    /// Inserts or replaces a conversation's index row.
    pub fn conversation_upsert(
        &mut self,
        c: &ConvFile,
        file: &str,
        records: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO conversations(session_key, project, kind, tool, file, first_at, last_at, bytes, records)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(session_key) DO UPDATE SET project = excluded.project,
               kind = excluded.kind, tool = excluded.tool, file = excluded.file,
               first_at = excluded.first_at, last_at = excluded.last_at,
               bytes = excluded.bytes, records = excluded.records",
            params![
                c.key.0,
                c.project,
                c.kind.as_str(),
                tool_text(c.tool),
                file,
                ts_text(c.first_at),
                ts_text(c.last_at),
                seq_value(c.bytes),
                seq_value(records)
            ],
        )?;
        Ok(())
    }

    /// Oldest `last_at` first.
    pub fn conversations(&self) -> Result<Vec<ConvFile>, StoreError> {
        Ok(self
            .conversation_index()?
            .into_iter()
            .map(|r| r.conv)
            .collect())
    }

    /// The index with each row's file (relative to `conversations`) and record count.
    pub fn conversation_index(&self) -> Result<Vec<ConvIndexRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT session_key, project, kind, tool, file, first_at, last_at, bytes, records
             FROM conversations ORDER BY last_at, session_key",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let kind: String = r.get(2)?;
            let tool: String = r.get(3)?;
            out.push(ConvIndexRow {
                conv: ConvFile {
                    key: SessionKey(r.get(0)?),
                    project: r.get(1)?,
                    kind: ConvKind::parse(&kind).ok_or_else(|| bad_value("kind", &kind))?,
                    tool: parse_tool(&tool)?,
                    bytes: count_value(r.get(7)?),
                    first_at: parse_ts(&r.get::<_, String>(5)?)?,
                    last_at: parse_ts(&r.get::<_, String>(6)?)?,
                },
                file: r.get(4)?,
                records: count_value(r.get(8)?),
            });
        }
        Ok(out)
    }

    pub fn conversation_remove(&mut self, key: &SessionKey) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM conversations WHERE session_key = ?1",
            params![key.0],
        )?;
        Ok(())
    }

    pub fn sources(&self) -> Result<Vec<SourceRow>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT source, path_hash, dev, ino, session_key, saved_to, state
             FROM conversation_sources ORDER BY source",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let state: String = r.get(6)?;
            out.push(SourceRow {
                source: r.get(0)?,
                path_hash: r.get(1)?,
                identity: identity_of(r.get(2)?, r.get(3)?),
                session_key: SessionKey(r.get(4)?),
                saved_to: count_value(r.get(5)?),
                state: SourceState::parse(&state).ok_or_else(|| bad_value("state", &state))?,
            });
        }
        Ok(out)
    }

    /// For the same file identity `saved_to` only moves forward; a new identity (the file was
    /// replaced) takes the row over at its own offset.
    pub fn source_save(&mut self, s: &SourceRow) -> Result<(), StoreError> {
        let (dev, ino) = match s.identity {
            Some((d, i)) => (Some(seq_value(d)), Some(seq_value(i))),
            None => (None, None),
        };
        self.conn.execute(
            "INSERT INTO conversation_sources(source, path_hash, dev, ino, session_key, saved_to, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(source) DO UPDATE SET path_hash = excluded.path_hash,
               session_key = excluded.session_key, state = excluded.state,
               saved_to = CASE
                 WHEN conversation_sources.dev IS excluded.dev AND conversation_sources.ino IS excluded.ino
                 THEN max(conversation_sources.saved_to, excluded.saved_to)
                 ELSE excluded.saved_to END,
               dev = excluded.dev, ino = excluded.ino",
            params![
                s.source,
                s.path_hash,
                dev,
                ino,
                s.session_key.0,
                seq_value(s.saved_to),
                s.state.as_str()
            ],
        )?;
        Ok(())
    }

    pub fn source_expire(&mut self, source: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE conversation_sources SET state = 'expired' WHERE source = ?1",
            params![source],
        )?;
        Ok(())
    }

    /// The key is never saved again, whatever its source.
    pub fn forget_key(&mut self, key: &SessionKey, at: Ts) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO conversation_forgotten(session_key, at) VALUES (?1, ?2)
             ON CONFLICT(session_key) DO NOTHING",
            params![key.0, ts_text(at)],
        )?;
        Ok(())
    }

    pub fn forgotten(&self) -> Result<BTreeSet<SessionKey>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT session_key FROM conversation_forgotten")?;
        let rows = stmt.query_map([], |r| Ok(SessionKey(r.get(0)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn review(&self, plan: PlanId, step: &str) -> Result<Option<StationReview>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT body_json FROM station_reviews WHERE plan_id = ?1 AND step = ?2")?;
        let mut rows = stmt.query(params![plan.0, step])?;
        match rows.next()? {
            Some(r) => Ok(Some(serde_json::from_str(&r.get::<_, String>(0)?)?)),
            None => Ok(None),
        }
    }

    /// Counts and `capture_seq` only: bodies stay on disk until a review is opened.
    pub fn review_briefs(&self) -> Result<Vec<(PlanId, String, ReviewBrief, u64)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT plan_id, step, brief_json, capture_seq FROM station_reviews ORDER BY plan_id, step",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push((
                PlanId(r.get(0)?),
                r.get(1)?,
                serde_json::from_str(&r.get::<_, String>(2)?)?,
                u64::try_from(r.get::<_, i64>(3)?).unwrap_or(0),
            ));
        }
        Ok(out)
    }

    /// Oldest first. `plan_step` serializes as `[plan, step]`.
    pub fn decisions_for(&self, plan: PlanId, step: &str) -> Result<Vec<Decision>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT json, written_to_md FROM decisions
             WHERE json_extract(json, '$.plan_step[0]') = ?1
               AND json_extract(json, '$.plan_step[1]') = ?2
             ORDER BY id",
        )?;
        let mut rows = stmt.query(params![plan.0, step])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let mut d: Decision = serde_json::from_str(&r.get::<_, String>(0)?)?;
            d.written_to_md = r.get::<_, i64>(1)? != 0;
            out.push(d);
        }
        Ok(out)
    }

    /// Oldest first: decisions made on alerts of `session`'s train.
    pub fn decisions_for_session(&self, session: &SessionKey) -> Result<Vec<Decision>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT json, written_to_md FROM decisions
             WHERE json_extract(json, '$.session') = ?1
             ORDER BY id",
        )?;
        let mut rows = stmt.query(params![session.0])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let mut d: Decision = serde_json::from_str(&r.get::<_, String>(0)?)?;
            d.written_to_md = r.get::<_, i64>(1)? != 0;
            out.push(d);
        }
        Ok(out)
    }

    pub fn rebuild_projections(&mut self) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute_batch(
            "DELETE FROM assignments; DELETE FROM tray; DELETE FROM decisions; DELETE FROM station_timings;
             DELETE FROM plans; DELETE FROM stations; DELETE FROM pushed_heads;",
        )?;
        let events = {
            let mut stmt = tx.prepare("SELECT ts, payload_json FROM events ORDER BY id")?;
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?
        };
        for (ts, payload) in events {
            let ev: OwnerEvent = serde_json::from_str(&payload)?;
            project(&tx, &ev, parse_ts(&ts)?)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn query_decisions(&self, sql: &str, limit: i64) -> Result<Vec<Decision>, StoreError> {
        let mut stmt = self.conn.prepare(sql)?;
        let mut rows = stmt.query(params![limit])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let mut d: Decision = serde_json::from_str(&r.get::<_, String>(0)?)?;
            d.written_to_md = r.get::<_, i64>(1)? != 0;
            out.push(d);
        }
        Ok(out)
    }
}

/// Every `<db>.schema5*.bak` beside `db`: the upgrade backups that still hold M3b's reviews.
pub fn schema5_backups(db: &Path) -> Vec<std::path::PathBuf> {
    let (Some(dir), Some(name)) = (db.parent(), db.file_name().and_then(|n| n.to_str())) else {
        return Vec::new();
    };
    let prefix = format!("{name}.schema5");
    let mut out: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with(&prefix) && n.ends_with(".bak"))
        })
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// Open question 3 (a): masks the reviews in a schema 5 upgrade backup. A plain connection,
/// never `Store::open`, which would migrate the backup and write another one. Each row `f`
/// changes is rewritten with `secure_delete` on, then the file is always vacuumed (freed
/// pages from before can hold old bodies); it stays at `user_version = 5` and 0600, with no
/// journal left beside it. Returns the rows changed.
pub fn mask_backup(
    path: &Path,
    f: impl Fn(&mut StationReview) -> u32,
) -> Result<usize, StoreError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "secure_delete", "ON")?;
    let has_reviews: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'station_reviews')",
        [],
        |r| r.get(0),
    )?;
    if !has_reviews {
        return Ok(0);
    }
    let rows: Vec<(i64, String, String)> = conn
        .prepare("SELECT plan_id, step, body_json FROM station_reviews")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<_, _>>()?;
    let mut n = 0;
    for (plan, step, body) in rows {
        let mut r: StationReview = serde_json::from_str(&body)?;
        if f(&mut r) == 0 {
            continue;
        }
        conn.execute(
            "UPDATE station_reviews SET body_json = ?1, brief_json = ?2 WHERE plan_id = ?3 AND step = ?4",
            params![
                serde_json::to_string(&r)?,
                serde_json::to_string(&r.brief())?,
                plan,
                step
            ],
        )?;
        n += 1;
    }
    // Always: pages M3b freed before this pass can still hold unmasked bodies.
    conn.execute_batch("VACUUM")?;
    drop(conn);
    restrict(path)?;
    Ok(n)
}

/// `<db>.schema<N>.bak`, the file as it was before an upgrade from schema N.
pub fn backup_path(db: &Path, version: i64) -> std::path::PathBuf {
    let mut p = db.as_os_str().to_owned();
    p.push(format!(".schema{version}.bak"));
    p.into()
}

/// `pelhaim.db.schema<N>.bak`, or with an existing one `pelhaim.db.schema<N>.2.bak` and so on:
/// the first free name.
pub fn new_backup_path(db: &Path, version: i64) -> std::path::PathBuf {
    let first = backup_path(db, version);
    if !first.exists() {
        return first;
    }
    (2..)
        .map(|n| {
            let mut p = db.as_os_str().to_owned();
            p.push(format!(".schema{version}.{n}.bak"));
            std::path::PathBuf::from(p)
        })
        .find(|p| !p.exists())
        .expect("a free backup name")
}

/// Review finding C (2026-12-21): an older pelhaim refuses a database this one upgraded, so
/// the old file is copied first (`VACUUM INTO` includes what is still in the WAL). An
/// existing backup is never overwritten, and never stands in for a new one: after a
/// rollback it would be stale (re-review 2026-12-21).
fn backup_before_upgrade(conn: &Connection, db: &Path) -> Result<(), StoreError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if !(1..SCHEMA_VERSION).contains(&version) {
        return Ok(());
    }
    let bak = new_backup_path(db, version);
    let target = bak
        .to_str()
        .ok_or_else(|| std::io::Error::other("backup path is not UTF-8"))?;
    conn.execute("VACUUM INTO ?1", [target])?;
    restrict(&bak)?;
    Ok(())
}

fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(StoreError::NewerSchema(version));
    }
    if version < 1 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V1)?;
        tx.commit()?;
    }
    if version < 2 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V2)?;
        tx.commit()?;
    }
    if version < 3 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V3)?;
        tx.commit()?;
    }
    if version < 4 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V4)?;
        tx.commit()?;
    }
    if version < 5 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V5)?;
        tx.commit()?;
    }
    if version < 6 {
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V6)?;
        tx.commit()?;
    }
    Ok(())
}

fn project(tx: &Transaction<'_>, ev: &OwnerEvent, at: Ts) -> Result<(), StoreError> {
    match ev {
        OwnerEvent::Assigned { session, target } => {
            tx.execute(
                "INSERT INTO assignments(session_key, target_json, at) VALUES (?1, ?2, ?3)
                 ON CONFLICT(session_key) DO UPDATE SET target_json = excluded.target_json, at = excluded.at",
                params![session.0, serde_json::to_string(target)?, ts_text(at)],
            )?;
        }
        OwnerEvent::Dismissed { alert } => {
            tx.execute(
                "INSERT OR IGNORE INTO tray(alert_id) VALUES (?1)",
                params![alert.0],
            )?;
        }
        OwnerEvent::Reopened { alert } => {
            tx.execute("DELETE FROM tray WHERE alert_id = ?1", params![alert.0])?;
        }
        // Answers have no projection: alerts are observe-derived, and an
        // answer that assigns a session arrives as its own `Assigned` event.
        OwnerEvent::Answered { .. } => {}
        OwnerEvent::DecisionLogged(d) => {
            tx.execute(
                "INSERT OR IGNORE INTO decisions(id, json, written_to_md) VALUES (?1, ?2, ?3)",
                params![d.id.0, serde_json::to_string(d)?, d.written_to_md],
            )?;
        }
        OwnerEvent::DecisionExported { id } => {
            tx.execute(
                "UPDATE decisions SET written_to_md = 1 WHERE id = ?1",
                params![id.0],
            )?;
        }
        // Only `who`: the title feeds the log entry's marker hash, so a changed title would
        // make a replayed export write the entry a second time.
        OwnerEvent::DefaultAnswered {
            original,
            confirmed: true,
        } => {
            tx.execute(
                "UPDATE decisions SET json = json_set(json, '$.who', ?2) WHERE id = ?1",
                params![
                    original.0,
                    serde_json::to_value(Who::AgentDefaultOwnerConfirmed)?
                        .as_str()
                        .unwrap_or_default()
                ],
            )?;
        }
        OwnerEvent::DefaultAnswered {
            confirmed: false, ..
        } => {}
        OwnerEvent::PlanSaved(p) => {
            tx.execute(
                "INSERT INTO plans(id, project, json) VALUES (?1, ?2, ?3)
                 ON CONFLICT(id) DO UPDATE SET project = excluded.project, json = excluded.json",
                params![p.plan.id.0, p.plan.project, serde_json::to_string(p)?],
            )?;
        }
        OwnerEvent::StationChanged {
            plan,
            step,
            status,
            branch,
            base,
            session,
            worktree,
            attempts,
            train_number,
            refs,
            conflict,
            taken_over,
        } => {
            let row = RestoredStation {
                step: step.clone(),
                status: *status,
                branch: branch.clone(),
                base: base.clone(),
                session: session.clone(),
                worktree: worktree.clone(),
                attempts: *attempts,
                train_number: *train_number,
                refs: refs.clone(),
                conflict: *conflict,
                taken_over: *taken_over,
            };
            tx.execute(
                "INSERT INTO stations(plan_id, step, json) VALUES (?1, ?2, ?3)
                 ON CONFLICT(plan_id, step) DO UPDATE SET json = excluded.json",
                params![plan.0, step, serde_json::to_string(&row)?],
            )?;
        }
        OwnerEvent::BranchPushed(h) => {
            tx.execute(
                "INSERT INTO pushed_heads(plan_id, alert_key, branch, head, push_url, pr_url)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(plan_id, alert_key, branch) DO UPDATE SET head = excluded.head,
                   push_url = excluded.push_url, pr_url = excluded.pr_url",
                params![
                    h.plan.0,
                    h.alert_key,
                    h.branch,
                    h.head,
                    h.push_url,
                    h.pr_url
                ],
            )?;
        }
        OwnerEvent::StationTimed(t) => {
            tx.execute(
                "INSERT OR IGNORE INTO station_timings(sample_key, project, estimate_secs, actual_secs, at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![t.key, t.project, t.estimate_secs, t.actual_secs, ts_text(at)],
            )?;
        }
    }
    Ok(())
}

fn kind(ev: &OwnerEvent) -> &'static str {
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

/// One row of the conversation index.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ConvIndexRow {
    pub conv: ConvFile,
    /// Relative to `<data_dir>/conversations`.
    pub file: String,
    pub records: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SourceState {
    Saving,
    /// Retention deleted its file: nothing before `saved_to` is saved again.
    Expired,
}

impl SourceState {
    fn as_str(self) -> &'static str {
        match self {
            SourceState::Saving => "saving",
            SourceState::Expired => "expired",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "saving" => Some(SourceState::Saving),
            "expired" => Some(SourceState::Expired),
            _ => None,
        }
    }
}

/// How far one observed file is saved.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SourceRow {
    /// The observed file's path (design §6.5 allows the path and byte offset).
    pub source: String,
    pub path_hash: String,
    /// `(dev, ino)` of the file the offset belongs to.
    pub identity: Option<(u64, u64)>,
    pub session_key: SessionKey,
    /// Always a line end: the `end` of the last saved line.
    pub saved_to: u64,
    pub state: SourceState,
}

fn identity_of(dev: Option<i64>, ino: Option<i64>) -> Option<(u64, u64)> {
    Some((count_value(dev?), count_value(ino?)))
}

fn count_value(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

fn tool_text(t: Option<Tool>) -> &'static str {
    match t {
        Some(Tool::Claude) => "claude",
        Some(Tool::Codex) => "codex",
        None => "pelhaim",
    }
}

fn parse_tool(s: &str) -> Result<Option<Tool>, StoreError> {
    match s {
        "claude" => Ok(Some(Tool::Claude)),
        "codex" => Ok(Some(Tool::Codex)),
        "pelhaim" => Ok(None),
        other => Err(bad_value("tool", other)),
    }
}

fn bad_value(column: &str, v: &str) -> StoreError {
    StoreError::Sqlite(rusqlite::Error::InvalidColumnType(
        0,
        format!("{column} = {v}"),
        rusqlite::types::Type::Text,
    ))
}

fn seq_value(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

fn ts_text(at: Ts) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_ts(s: &str) -> Result<Ts, StoreError> {
    Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc))
}
