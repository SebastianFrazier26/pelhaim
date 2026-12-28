//! Bounded reads of saved conversation files: never more than `TAIL_BYTES` of a file, never
//! through a symlink.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{Datelike, NaiveDate};
use pelhaim_core::conversation::{
    CONSOLE_PROJECT, Record, Src, console_key, key_file_name, project_dir_name,
};
use serde_json::Value;

use super::perms::{self, PermError};

/// Proposal (plan Task 9): the most of one file read for the window.
pub const TAIL_BYTES: u64 = 4 << 20;

/// The records in the last `max` bytes of `path`, from a line boundary; `true` when the
/// read started past the file's beginning.
pub fn read_tail(path: &Path, max: u64) -> Result<(Vec<Record>, bool), PermError> {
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
    Ok((records, start > 0))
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
