//! Bounded reads of saved conversation files: never more than `TAIL_BYTES` of a file, never
//! through a symlink.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{Datelike, NaiveDate};
use pelhaim_core::conversation::{
    CONSOLE_PROJECT, Record, RowKind, Src, console_key, key_file_name, project_dir_name,
    rows_from_record,
};
use serde_json::Value;

use super::perms::{self, PermError};

/// Proposal (plan Task 9): the most of one file read for the window.
pub const TAIL_BYTES: u64 = 4 << 20;

/// The records in the last `max` bytes of `path`, from a line boundary; `true` when the
/// read started past the file's beginning.
pub fn read_tail(path: &Path, max: u64) -> Result<(Vec<Record>, bool), PermError> {
    read_tail_to(path, max).map(|t| (t.records, t.earlier))
}

/// A bounded read of a file's end.
#[derive(Clone, PartialEq, Debug)]
pub struct Tail {
    pub records: Vec<Record>,
    pub earlier: bool,
    /// The file's length when read: records appended later start at or past it.
    pub len: u64,
}

/// As `read_tail`, with the length read up to.
pub fn read_tail_to(path: &Path, max: u64) -> Result<Tail, PermError> {
    let io = |e: std::io::Error| PermError::io(path, &e);
    let mut f = perms::open_read(path)?;
    let len = f.metadata().map_err(io)?.len();
    let start = len.saturating_sub(max);
    // One byte before a cut, to tell whether the cut is already on a line boundary.
    let from = start.saturating_sub(1);
    f.seek(SeekFrom::Start(from)).map_err(io)?;
    let mut buf = Vec::with_capacity((len - from) as usize);
    f.take(len - from).read_to_end(&mut buf).map_err(io)?;
    let body = match (start > 0, buf.split_first()) {
        (true, Some((b'\n', rest))) => rest,
        (true, Some((_, rest))) => rest
            .iter()
            .position(|b| *b == b'\n')
            .map_or(&[][..], |i| &rest[i + 1..]),
        _ => &buf[..],
    };
    let records = body
        .split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .filter_map(|l| serde_json::from_slice(l).ok())
        .collect();
    Ok(Tail {
        records,
        earlier: start > 0,
        len,
    })
}

/// Bytes read from a file's start for the saved-conversations picker's label.
pub const HEAD_BYTES: u64 = 64 << 10;

/// The first owner or agent text in the first `HEAD_BYTES` of `path`.
pub fn first_text(path: &Path) -> Option<String> {
    let f = perms::open_read(path).ok()?;
    let mut buf = Vec::new();
    f.take(HEAD_BYTES).read_to_end(&mut buf).ok()?;
    buf.split(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice::<Record>(l).ok())
        .flat_map(|r| rows_from_record(&r))
        .find(|r| matches!(r.kind, RowKind::Owner | RowKind::Agent) && !r.text.trim().is_empty())
        .map(|r| r.text)
}

/// One saved reply-log row.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ConsoleRow {
    pub text: String,
    /// Typed by the owner (the log's `▸` rows), not a reply from pelhaim.
    pub owner: bool,
    pub mark: Option<String>,
}

/// The record a reply-log row is saved as.
pub fn console_record(row: &ConsoleRow) -> Value {
    let mut v = serde_json::json!({
        "text": row.text,
        "who": if row.owner { "owner" } else { "pelhaim" },
    });
    if let Some(m) = &row.mark {
        v["mark"] = Value::String(m.clone());
    }
    v
}

/// The newest `max` reply-log rows of this month's and last month's files, oldest first.
pub fn console_history(root: &Path, today: NaiveDate, max: usize) -> Vec<ConsoleRow> {
    let last_month = today
        .with_day(1)
        .and_then(|d| d.pred_opt())
        .unwrap_or(today);
    let Some(dir) = project_dir_name(CONSOLE_PROJECT) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for month in [last_month, today] {
        let Some(name) = key_file_name(&console_key(month)) else {
            continue;
        };
        let Ok((records, _)) = read_tail(&root.join(&dir).join(name), TAIL_BYTES) else {
            continue;
        };
        rows.extend(records.into_iter().filter_map(row_of));
    }
    let over = rows.len().saturating_sub(max);
    rows.drain(..over);
    rows
}

fn row_of(r: Record) -> Option<ConsoleRow> {
    if r.src != Src::Console {
        return None;
    }
    let text = r.rec.get("text")?.as_str()?.to_string();
    Some(ConsoleRow {
        text,
        owner: r.rec.get("who").and_then(Value::as_str) == Some("owner"),
        mark: r
            .rec
            .get("mark")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use pelhaim_core::conversation::envelope;

    fn line(i: usize) -> String {
        let at = pelhaim_core::testkit::ts("2026-12-28T10:00:00Z");
        envelope(at, &Src::Owner, &format!("{{\"text\":\"row {i:04}\"}}"))
    }

    /// The reads refuse a file others can read, as the writer makes them.
    fn write_private(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    #[test]
    fn cut_starts_on_line_boundary() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("c.jsonl");
        let body: String = (0..100).map(|i| line(i) + "\n").collect();
        write_private(&path, &body);
        let one = line(0).len() as u64 + 1;
        for max in [one * 10, one * 10 + 7, one * 10 - 1, 1] {
            let t = read_tail_to(&path, max).unwrap();
            assert!(t.earlier);
            assert_eq!(t.len, body.len() as u64);
            let texts: Vec<&str> = t
                .records
                .iter()
                .map(|r| r.rec["text"].as_str().unwrap())
                .collect();
            let whole = (max / one) as usize;
            let want: Vec<String> = (100 - whole..100).map(|i| format!("row {i:04}")).collect();
            assert_eq!(texts, want, "max {max}: whole lines only, never a cut one");
        }
        let all = read_tail_to(&path, 1 << 20).unwrap();
        assert!(!all.earlier);
        assert_eq!(all.records.len(), 100);
    }

    #[test]
    fn symlink_refused() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.jsonl");
        write_private(&real, &(line(1) + "\n"));
        let link = dir.path().join("link.jsonl");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(matches!(
            read_tail_to(&link, TAIL_BYTES),
            Err(PermError::Symlink { .. })
        ));
        assert_eq!(first_text(&link), None);
        assert_eq!(first_text(&real).as_deref(), Some("row 0001"));
    }
}
