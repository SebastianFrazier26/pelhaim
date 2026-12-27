use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use pelhaim_core::review::{ReviewBrief, ReviewKey, StationReview};
use pelhaim_core::{
    AlertId, AssignTarget, Decision, OwnerEvent, PlanId, PushedHead, RestoredPlan, RestoredState,
    RestoredStation, SavedPlan, SessionKey, StationTiming, Ts, Who,
};
use rusqlite::{Connection, OpenFlags, Transaction, params};

const SCHEMA_VERSION: i64 = 5;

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
    pub fn save_review(&mut self, r: &StationReview, at: Ts) -> Result<(), StoreError> {
        let ReviewKey::Planned { plan, step } = &r.key else {
            return Ok(());
        };
        self.conn.execute(
            "INSERT INTO station_reviews(plan_id, step, capture_seq, head, brief_json, body_json, at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(plan_id, step) DO UPDATE SET capture_seq = excluded.capture_seq,
               head = excluded.head, brief_json = excluded.brief_json,
               body_json = excluded.body_json, at = excluded.at
             WHERE excluded.capture_seq > station_reviews.capture_seq",
            params![
                plan.0,
                step,
                seq_value(r.capture_seq),
                r.head,
                serde_json::to_string(&r.brief())?,
                serde_json::to_string(r)?,
                ts_text(at)
            ],
        )?;
        Ok(())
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

fn seq_value(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

fn ts_text(at: Ts) -> String {
    at.to_rfc3339_opts(SecondsFormat::Nanos, true)
}

fn parse_ts(s: &str) -> Result<Ts, StoreError> {
    Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc))
}
