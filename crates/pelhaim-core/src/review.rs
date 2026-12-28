//! M3b review at the stop: what a closed station did, and the parsers that read it from git's
//! output. Pure: the git calls live in `pelhaim::review`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::event::Ts;
use crate::ids::{PlanId, StationId};
use crate::model::{Decision, StationStatus};
use crate::orch::CheckResult;
use crate::snapshot::Snapshot;

/// Spec Q8 (answer 8b): the branch checked out in the session's directory, falling back to
/// every local branch when that directory is unknown.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Debug)]
pub enum BranchScope {
    Head,
    AllLocal,
}

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Debug)]
pub enum ReviewKey {
    Planned {
        plan: PlanId,
        step: String,
    },
    /// A stop of a session pelhaim did not start: commits inside `from..to`, approximate.
    Observed {
        repo_dir: PathBuf,
        from: Ts,
        to: Ts,
        branch_scope: BranchScope,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub enum LineKind {
    Add,
    Del,
    Ctx,
    /// `\ No newline at end of file`.
    Meta,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct DiffLine {
    pub kind: LineKind,
    /// Without the leading `+`/`-`/` `; a CR before the newline is kept.
    pub text: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct Hunk {
    /// The whole `@@ … @@ …` line.
    pub header: String,
    pub old_start: u32,
    pub new_start: u32,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct ReviewFile {
    pub path: String,
    pub old_path: Option<String>,
    pub added: u32,
    pub removed: u32,
    pub binary: bool,
    pub hunks: Vec<Hunk>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct ReviewCommit {
    pub sha: String,
    pub short: String,
    pub author: String,
    pub committed: Ts,
    pub subject: String,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Debug, Default)]
pub struct ReviewBrief {
    pub files: u32,
    pub added: u32,
    pub removed: u32,
}

#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct StationReview {
    pub key: ReviewKey,
    /// The commit reviewed; empty for an observed review.
    pub head: String,
    pub base: String,
    pub summary: String,
    pub notes: Option<String>,
    pub started: Ts,
    pub closed: Option<Ts>,
    pub estimate_secs: Option<u32>,
    pub files: Vec<ReviewFile>,
    pub commits: Vec<ReviewCommit>,
    pub checks: Vec<CheckResult>,
    /// The diff was cut at `[review].max_diff`: some files have fewer hunks than counts.
    pub truncated: bool,
    pub approximate: bool,
    /// Answer 3a: paths changed in the worktree but not committed (a count only); `None`
    /// when `git status` failed, which never fails the capture.
    #[serde(default)]
    pub uncommitted: Option<u32>,
    /// Per step, raised for every capture job, so a late reply never replaces a newer one;
    /// 0 for an observed review.
    #[serde(default)]
    pub capture_seq: u64,
    /// `[review].max_diff` when it was captured, so a cut note names the real limit; `None`
    /// for an observed review (no diff) and for rows saved before it was recorded.
    #[serde(default)]
    pub max_diff: Option<u64>,
}

/// What `CaptureReview` read from git; the engine adds the summary, checks and times.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub struct Captured {
    pub head: String,
    pub files: Vec<ReviewFile>,
    pub commits: Vec<ReviewCommit>,
    pub uncommitted: Option<u32>,
    pub truncated: bool,
    #[serde(default)]
    pub max_diff: u64,
}

/// An observed stop's review window (spec §8.1): from the previous station's close (else
/// this one's start) to this one's close (else the next station's start). `None` until one
/// of those ends exists.
pub fn observed_window(snap: &Snapshot, station: StationId) -> Option<(Ts, Ts)> {
    let st = snap.stations.get(&station)?;
    let list = &snap.tracks.get(&st.track)?.stations;
    let i = list.iter().position(|s| *s == station)?;
    let at = |j: Option<usize>| {
        j.and_then(|j| list.get(j))
            .and_then(|s| snap.stations.get(s))
    };
    let from = at(i.checked_sub(1))
        .and_then(|p| p.closed)
        .unwrap_or(st.started);
    let to = st.closed.or_else(|| at(Some(i + 1)).map(|n| n.started))?;
    Some((from, to.max(from)))
}

/// What the backend hands the board: the review and the decisions logged for its step.
#[derive(Clone, PartialEq, Serialize, Deserialize, Debug)]
pub struct LoadedReview {
    pub review: StationReview,
    pub decisions: Vec<Decision>,
}

/// Why a stop's review cannot be shown.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReviewMissing {
    /// A planned stop with no saved review (its capture failed, or has not replied yet).
    NotSaved,
    /// An observed stop whose commits could not be read (no project path, or git failed).
    Unreadable,
}

/// What the window has for a stop's review.
#[derive(Clone, PartialEq, Debug)]
pub enum ReviewStatus {
    Loading,
    Missing(ReviewMissing),
    Ready(std::sync::Arc<LoadedReview>),
}

/// A train arrived at `station` between two snapshots. `prev` must hold the station, so a
/// catch-up replay or a restart (stations that appear already closed) never counts.
pub fn is_arrival(prev: &Snapshot, next: &Snapshot, station: StationId) -> bool {
    let closed =
        |s: StationStatus| matches!(s, StationStatus::Done | StationStatus::AwaitingSignoff);
    let Some(before) = prev.stations.get(&station) else {
        return false;
    };
    !closed(before.status)
        && next
            .stations
            .get(&station)
            .is_some_and(|s| closed(s.status))
}

/// A stop that closed longer ago than this, on the snapshot clock, is a startup catch-up
/// replay (an observed stop closes at its marker's transcript time): it gets no arrival card
/// and no notification (owner ruling B, 2026-12-27).
pub const CATCHUP_GRACE: chrono::TimeDelta = chrono::TimeDelta::seconds(60);

/// `station` in `next` closed within `CATCHUP_GRACE` of `next.now`, or has no close time.
pub fn closed_recently(next: &Snapshot, station: StationId) -> bool {
    next.stations
        .get(&station)
        .is_some_and(|s| s.closed.is_none_or(|c| next.now - c <= CATCHUP_GRACE))
}

impl StationReview {
    pub fn brief(&self) -> ReviewBrief {
        brief_of(&self.files)
    }
}

pub fn brief_of(files: &[ReviewFile]) -> ReviewBrief {
    files
        .iter()
        .fold(ReviewBrief::default(), |b, f| ReviewBrief {
            files: b.files + 1,
            added: b.added.saturating_add(f.added),
            removed: b.removed.saturating_add(f.removed),
        })
}

/// `git diff --numstat -z`: `A\tD\tpath\0`, or `A\tD\t\0old\0new\0` for a rename or copy;
/// `-\t-` marks a binary file. Malformed records are skipped.
pub fn parse_numstat(raw: &[u8]) -> Vec<ReviewFile> {
    let mut fields = raw.split(|b| *b == 0);
    let mut out = Vec::new();
    while let Some(rec) = fields.next() {
        if rec.is_empty() {
            continue;
        }
        let mut parts = rec.splitn(3, |b| *b == b'\t');
        let (Some(a), Some(d), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let binary = a == b"-" && d == b"-";
        let count = |s: &[u8]| {
            std::str::from_utf8(s)
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
        };
        let (added, removed) = if binary {
            (0, 0)
        } else {
            match (count(a), count(d)) {
                (Some(a), Some(d)) => (a, d),
                _ => continue,
            }
        };
        let (path, old_path) = if path.is_empty() {
            let (Some(old), Some(new)) = (fields.next(), fields.next()) else {
                break;
            };
            (lossy(new), Some(lossy(old)))
        } else {
            (lossy(path), None)
        };
        out.push(ReviewFile {
            path,
            old_path,
            added,
            removed,
            binary,
            hunks: Vec::new(),
        });
    }
    out
}

/// The number of paths `git status --porcelain -z` lists; a rename's or copy's second
/// (original) path is not counted again.
pub fn parse_status_count(raw: &[u8]) -> u32 {
    let mut fields = raw.split(|b| *b == 0).filter(|f| !f.is_empty());
    let mut n = 0u32;
    while let Some(entry) = fields.next() {
        if entry.len() < 4 {
            continue;
        }
        n = n.saturating_add(1);
        if entry[..2].iter().any(|c| matches!(c, b'R' | b'C')) {
            fields.next();
        }
    }
    n
}

/// `raw` cut to at most `max_bytes`, on a line boundary; `true` when anything was cut.
pub fn cap_diff(raw: &[u8], max_bytes: usize) -> (&[u8], bool) {
    if raw.len() <= max_bytes {
        return (raw, false);
    }
    let end = raw[..max_bytes]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |i| i + 1);
    (&raw[..end], true)
}

/// `git diff -U<n>` output, one entry per `diff --git` section, counts taken from its lines.
/// Invalid UTF-8 is replaced, never an error; a CR before a newline stays in the line's text.
/// A cut diff ends in a short hunk, which is kept as far as it goes.
pub fn parse_unified_diff(raw: &[u8]) -> Vec<ReviewFile> {
    let mut out: Vec<ReviewFile> = Vec::new();
    let mut cur: Option<Section> = None;
    let mut left = (0u32, 0u32);
    for line in raw.split(|b| *b == b'\n') {
        let in_hunk = left != (0, 0);
        if !in_hunk && line.starts_with(b"diff --git ") {
            if let Some(s) = cur.take() {
                out.push(s.finish());
            }
            cur = Some(Section::new(&line[b"diff --git ".len()..]));
            continue;
        }
        let Some(s) = cur.as_mut() else { continue };
        if in_hunk || (line.starts_with(b"\\") && !s.file.hunks.is_empty()) {
            let Some(hunk) = s.file.hunks.last_mut() else {
                continue;
            };
            let (kind, text) = match line.first() {
                Some(b'+') => (LineKind::Add, &line[1..]),
                Some(b'-') => (LineKind::Del, &line[1..]),
                Some(b'\\') => (LineKind::Meta, line),
                Some(b' ') => (LineKind::Ctx, &line[1..]),
                // Some tools strip the space of an empty context line.
                None => (LineKind::Ctx, line),
                Some(_) => {
                    left = (0, 0);
                    continue;
                }
            };
            match kind {
                LineKind::Add => {
                    left.1 = left.1.saturating_sub(1);
                    s.file.added += 1;
                }
                LineKind::Del => {
                    left.0 = left.0.saturating_sub(1);
                    s.file.removed += 1;
                }
                LineKind::Ctx => {
                    left.0 = left.0.saturating_sub(1);
                    left.1 = left.1.saturating_sub(1);
                }
                LineKind::Meta => {}
            }
            hunk.lines.push(DiffLine {
                kind,
                text: lossy(text),
            });
            continue;
        }
        if line.starts_with(b"@@ ") {
            if let Some((old_start, old_len, new_start, new_len)) = hunk_range(line) {
                left = (old_len, new_len);
                s.file.hunks.push(Hunk {
                    header: lossy(line),
                    old_start,
                    new_start,
                    lines: Vec::new(),
                });
            }
        } else if let Some(p) = line.strip_prefix(b"--- ") {
            s.minus = header_path(p);
        } else if let Some(p) = line.strip_prefix(b"+++ ") {
            s.plus = header_path(p);
        } else if let Some(p) = line
            .strip_prefix(b"rename from ")
            .or_else(|| line.strip_prefix(b"copy from "))
        {
            s.file.old_path = Some(unquote(p));
        } else if let Some(p) = line
            .strip_prefix(b"rename to ")
            .or_else(|| line.strip_prefix(b"copy to "))
        {
            s.renamed_to = Some(unquote(p));
        } else if line.starts_with(b"Binary files ") || line == b"GIT binary patch" {
            s.file.binary = true;
        }
    }
    if let Some(s) = cur {
        out.push(s.finish());
    }
    out
}

/// Numstat's files (the true list and counts, never cut) with the hunks the possibly cut
/// unified diff has for each, matched by path.
pub fn merge_diff(mut files: Vec<ReviewFile>, diff: Vec<ReviewFile>) -> Vec<ReviewFile> {
    let mut diff = diff;
    for f in &mut files {
        if let Some(i) = diff.iter().position(|d| d.path == f.path) {
            let d = diff.swap_remove(i);
            f.hunks = d.hunks;
            f.binary |= d.binary;
        }
    }
    files
}

/// `git log --format=%H%x00%h%x00%an%x00%cI%x00%s`: one commit per line, five NUL-split
/// fields. Malformed lines are skipped.
pub fn parse_log(raw: &[u8]) -> Vec<ReviewCommit> {
    raw.split(|b| *b == b'\n')
        .filter_map(|line| {
            let mut f = line.splitn(5, |b| *b == 0);
            let (sha, short, author, at, subject) =
                (f.next()?, f.next()?, f.next()?, f.next()?, f.next()?);
            let committed = chrono::DateTime::parse_from_rfc3339(std::str::from_utf8(at).ok()?)
                .ok()?
                .with_timezone(&chrono::Utc);
            Some(ReviewCommit {
                sha: lossy(sha),
                short: lossy(short),
                author: lossy(author),
                committed,
                subject: lossy(subject.strip_suffix(b"\r").unwrap_or(subject)),
            })
        })
        .collect()
}

struct Section {
    file: ReviewFile,
    header: Option<String>,
    minus: Option<String>,
    plus: Option<String>,
    renamed_to: Option<String>,
}

impl Section {
    fn new(header: &[u8]) -> Self {
        Self {
            file: ReviewFile {
                path: String::new(),
                old_path: None,
                added: 0,
                removed: 0,
                binary: false,
                hunks: Vec::new(),
            },
            header: git_header_path(header),
            minus: None,
            plus: None,
            renamed_to: None,
        }
    }

    fn finish(mut self) -> ReviewFile {
        self.file.path = self
            .renamed_to
            .or(self.plus)
            .or(self.minus)
            .or(self.header)
            .unwrap_or_default();
        self.file
    }
}

/// The path of a `---`/`+++` line, without its `a/`/`b/` prefix; `None` for `/dev/null`.
fn header_path(p: &[u8]) -> Option<String> {
    let p = p.strip_suffix(b"\r").unwrap_or(p);
    // git appends a tab to a name with a space in it (diff.c, for patch(1)).
    let p = p.strip_suffix(b"\t").unwrap_or(p);
    if p == b"/dev/null" {
        return None;
    }
    let s = unquote(p);
    Some(strip_prefix(&s).to_string())
}

/// The new path of `diff --git a/X b/Y`. Unquoted names may hold spaces, so when both sides
/// are unquoted the line is split where the two halves name the same file; a rename has its
/// own `rename to` line, which wins over this.
fn git_header_path(h: &[u8]) -> Option<String> {
    let h = lossy(h);
    if h.starts_with('"') {
        let (_, rest) = split_quoted(&h)?;
        let rest = rest.trim_start();
        let b = if rest.starts_with('"') {
            split_quoted(rest)?.0
        } else {
            rest.to_string()
        };
        return Some(strip_prefix(&b).to_string());
    }
    if h.ends_with('"') {
        let start = h.rfind(" \"")?;
        let (b, _) = split_quoted(&h[start + 1..])?;
        return Some(strip_prefix(&b).to_string());
    }
    let n = h.len() / 2;
    if h.len() % 2 == 1 && h.is_char_boundary(n) && h.as_bytes()[n] == b' ' {
        let (a, b) = (&h[..n], &h[n + 1..]);
        if strip_prefix(a) == strip_prefix(b) {
            return Some(strip_prefix(b).to_string());
        }
    }
    h.find(" b/").map(|i| h[i + 3..].to_string())
}

fn strip_prefix(p: &str) -> &str {
    p.strip_prefix("a/")
        .or_else(|| p.strip_prefix("b/"))
        .unwrap_or(p)
}

fn split_quoted(s: &str) -> Option<(String, &str)> {
    let body = s.strip_prefix('"')?;
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => i += 2,
            b'"' => return Some((unquote_c(&bytes[..i]), &body[i + 1..])),
            _ => i += 1,
        }
    }
    None
}

/// git's C-style quoting (`"a\"b\303\251"`) undone; an unquoted name is returned as is.
fn unquote(p: &[u8]) -> String {
    let p = p.strip_suffix(b"\r").unwrap_or(p);
    match p {
        [b'"', inner @ .., b'"'] => unquote_c(inner),
        _ => lossy(p),
    }
}

fn unquote_c(s: &[u8]) -> String {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] != b'\\' || i + 1 == s.len() {
            out.push(s[i]);
            i += 1;
            continue;
        }
        let c = s[i + 1];
        i += 2;
        match c {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(7),
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'v' => out.push(11),
            b'0'..=b'3' if i + 1 < s.len() => {
                let oct = [c, s[i], s[i + 1]];
                if oct.iter().all(|d| (b'0'..=b'7').contains(d)) {
                    out.push((oct[0] - b'0') * 64 + (oct[1] - b'0') * 8 + (oct[2] - b'0'));
                    i += 2;
                } else {
                    out.push(c);
                }
            }
            other => out.push(other),
        }
    }
    lossy(&out)
}

fn hunk_range(line: &[u8]) -> Option<(u32, u32, u32, u32)> {
    let s = std::str::from_utf8(line).ok()?;
    let mut parts = s.split(' ');
    parts.next()?;
    let old = parts.next()?.strip_prefix('-')?;
    let new = parts.next()?.strip_prefix('+')?;
    let range = |r: &str| -> Option<(u32, u32)> {
        match r.split_once(',') {
            Some((a, b)) => Some((a.parse().ok()?, b.parse().ok()?)),
            None => Some((r.parse().ok()?, 1)),
        }
    };
    let (os, ol) = range(old)?;
    let (ns, nl) = range(new)?;
    Some((os, ol, ns, nl))
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numstat_counts_and_binary() {
        let files = parse_numstat(b"3\t1\tsrc/a.rs\0-\t-\tlogo.png\0");
        assert_eq!(files.len(), 2);
        assert_eq!((files[0].added, files[0].removed), (3, 1));
        assert!(!files[0].binary);
        assert_eq!(files[1].path, "logo.png");
        assert!(files[1].binary);
        assert_eq!((files[1].added, files[1].removed), (0, 0));
    }

    #[test]
    fn rename_keeps_old_path() {
        let files = parse_numstat(b"0\t0\t\0old name.rs\0new name.rs\x002\t0\tb.rs\0");
        assert_eq!(files[0].path, "new name.rs");
        assert_eq!(files[0].old_path.as_deref(), Some("old name.rs"));
        assert_eq!(files[1].path, "b.rs");

        let diff = b"diff --git a/old name.rs b/new name.rs\n\
similarity index 100%\n\
rename from old name.rs\n\
rename to new name.rs\n";
        let d = parse_unified_diff(diff);
        assert_eq!(d[0].path, "new name.rs");
        assert_eq!(d[0].old_path.as_deref(), Some("old name.rs"));
        assert!(d[0].hunks.is_empty());
    }

    const DIFF: &[u8] = b"diff --git a/src/a.rs b/src/a.rs\n\
index 111..222 100644\n\
--- a/src/a.rs\n\
+++ b/src/a.rs\n\
@@ -1,3 +1,4 @@ fn main()\n\
\x20keep\n\
-gone\n\
+new\n\
+--- looks like a header\n\
\x20tail\n\
@@ -10 +11 @@\n\
-x\n\
+y\n\
\\ No newline at end of file\n\
diff --git a/img.png b/img.png\n\
new file mode 100644\n\
index 000..333\n\
Binary files /dev/null and b/img.png differ\n\
diff --git a/gone.txt b/gone.txt\n\
deleted file mode 100644\n\
--- a/gone.txt\n\
+++ /dev/null\n\
@@ -1 +0,0 @@\n\
-bye\n";

    #[test]
    fn unified_diff_hunks_and_kinds() {
        let files = parse_unified_diff(DIFF);
        assert_eq!(files.len(), 3);
        let a = &files[0];
        assert_eq!(a.path, "src/a.rs");
        assert_eq!((a.added, a.removed), (3, 2));
        assert_eq!(a.hunks.len(), 2);
        assert_eq!(a.hunks[0].header, "@@ -1,3 +1,4 @@ fn main()");
        assert_eq!((a.hunks[0].old_start, a.hunks[0].new_start), (1, 1));
        let kinds: Vec<_> = a.hunks[0].lines.iter().map(|l| l.kind).collect();
        use LineKind::*;
        assert_eq!(kinds, [Ctx, Del, Add, Add, Ctx]);
        assert_eq!(a.hunks[0].lines[3].text, "--- looks like a header");
        assert_eq!(a.hunks[1].old_start, 10);
        assert_eq!(a.hunks[1].lines[2].kind, Meta);
        assert!(files[1].binary);
        assert_eq!(files[1].path, "img.png");
        assert_eq!(files[2].path, "gone.txt");
        assert_eq!(files[2].removed, 1);
    }

    #[test]
    fn paths_with_spaces_and_quotes() {
        let diff = b"diff --git a/my file.txt b/my file.txt\n\
--- a/my file.txt\t\n\
+++ b/my file.txt\t\n\
@@ -1 +1 @@\n\
-a\n\
+b\n\
diff --git \"a/say \\\"hi\\\".txt\" \"b/say \\\"hi\\\".txt\"\n\
--- \"a/say \\\"hi\\\".txt\"\n\
+++ \"b/say \\\"hi\\\".txt\"\n\
@@ -1 +1 @@\n\
-a\n\
+b\n\
diff --git \"a/caf\\303\\251\" \"b/caf\\303\\251\"\n\
Binary files \"a/caf\\303\\251\" and \"b/caf\\303\\251\" differ\n\
diff --git a/x b/y b/x b/y\n\
old mode 100644\n\
new mode 100755\n";
        let files = parse_unified_diff(diff);
        let paths: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["my file.txt", "say \"hi\".txt", "café", "x b/y"]);
        let n = parse_numstat(b"1\t1\tmy file.txt\x001\t1\tsay \"hi\".txt\0");
        let merged = merge_diff(n, files);
        assert_eq!(merged[0].hunks.len(), 1);
        assert_eq!(merged[1].hunks.len(), 1);
    }

    #[test]
    fn non_utf8_is_lossy_not_panic() {
        let diff = b"diff --git a/\xff.txt b/\xff.txt\n\
--- a/\xff.txt\n\
+++ b/\xff.txt\n\
@@ -1 +1 @@\n\
-caf\xe9\r\n\
+ok\r\n";
        let files = parse_unified_diff(diff);
        assert_eq!(files[0].path, "\u{FFFD}.txt");
        assert_eq!(files[0].hunks[0].lines[0].text, "caf\u{FFFD}\r");
        assert_eq!(files[0].hunks[0].lines[1].text, "ok\r");
        assert!(parse_numstat(b"1\t0\t\xfe\0").len() == 1);
        assert!(parse_log(b"\xff\0\xff\0\xff\0bad-date\0s\n").is_empty());
    }

    #[test]
    fn cap_cuts_on_line_boundary_and_flags() {
        let raw = b"line one\nline two\nline three\n";
        assert_eq!(cap_diff(raw, 100), (&raw[..], false));
        assert_eq!(cap_diff(raw, raw.len()), (&raw[..], false));
        let (cut, t) = cap_diff(raw, 12);
        assert!(t);
        assert_eq!(cut, b"line one\n");
        let (cut, t) = cap_diff(raw, 3);
        assert!(t);
        assert!(cut.is_empty());
        let files = parse_unified_diff(cap_diff(DIFF, 140).0);
        assert_eq!(files.len(), 1);
        assert!(files[0].hunks[0].lines.len() < 5);
    }

    #[test]
    fn brief_sums_files() {
        let files = parse_numstat(b"3\t1\ta\x002\t2\tb\0-\t-\tc\0");
        assert_eq!(
            brief_of(&files),
            ReviewBrief {
                files: 3,
                added: 5,
                removed: 3
            }
        );
    }

    #[test]
    fn log_parses_nul_fields() {
        let raw = b"abc123def\0abc123d\0Ada L\x002026-12-23T10:00:00+01:00\0fix: a\0b\n\
bad line\n\
fff\0fff\0B\x002026-12-23T09:00:00Z\0second\n";
        let c = parse_log(raw);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].sha, "abc123def");
        assert_eq!(c[0].short, "abc123d");
        assert_eq!(c[0].author, "Ada L");
        assert_eq!(c[0].subject, "fix: a\0b");
        assert_eq!(c[0].committed.to_rfc3339(), "2026-12-23T09:00:00+00:00");
        assert_eq!(c[1].subject, "second");
    }

    #[test]
    fn empty_inputs_give_empty_review() {
        assert!(parse_numstat(b"").is_empty());
        assert!(parse_unified_diff(b"").is_empty());
        assert!(parse_log(b"").is_empty());
        assert!(merge_diff(vec![], vec![]).is_empty());
        assert_eq!(brief_of(&[]), ReviewBrief::default());
        assert_eq!(cap_diff(b"", 0), (&b""[..], false));
    }

    #[test]
    fn status_count_handles_renames_and_nul() {
        assert_eq!(parse_status_count(b""), 0);
        assert_eq!(
            parse_status_count(b" M a b.rs\0?? new\nline.txt\0R  to.rs\0from.rs\0D  gone\0"),
            4
        );
        assert_eq!(parse_status_count(b"RM x\0y\0C  c2\0c1\0"), 2);
    }

    #[test]
    fn arrival_only_on_a_transition_seen_in_both() {
        let prev = crate::testkit::sample_board();
        let (&id, _) = prev
            .stations
            .iter()
            .find(|(_, s)| s.status == StationStatus::Active)
            .expect("an active station");
        let mut next = prev.clone();
        next.stations.get_mut(&id).unwrap().status = StationStatus::Done;
        assert!(is_arrival(&prev, &next, id));
        assert!(!is_arrival(&next, &next, id));
        let mut caught_up = prev.clone();
        caught_up.stations.remove(&id);
        assert!(!is_arrival(&caught_up, &next, id));
        next.stations.get_mut(&id).unwrap().status = StationStatus::AwaitingSignoff;
        assert!(is_arrival(&prev, &next, id));
        next.stations.get_mut(&id).unwrap().status = StationStatus::Failed;
        assert!(!is_arrival(&prev, &next, id));
    }

    #[test]
    fn closed_recently_holds_up_to_the_grace_and_not_past_it() {
        let mut snap = crate::testkit::sample_board();
        let id = *snap.stations.keys().next().expect("a station");
        let now = snap.now;
        let at = |snap: &mut Snapshot, closed: Option<Ts>| {
            snap.stations.get_mut(&id).unwrap().closed = closed;
            closed_recently(snap, id)
        };
        assert!(at(&mut snap, None));
        assert!(at(&mut snap, Some(now)));
        assert!(at(&mut snap, Some(now - CATCHUP_GRACE)));
        assert!(!at(
            &mut snap,
            Some(now - CATCHUP_GRACE - chrono::TimeDelta::seconds(1))
        ));
        assert!(!closed_recently(&snap, StationId(u32::MAX)));
    }

    #[test]
    fn review_key_serde_round_trip() {
        let k = ReviewKey::Planned {
            plan: PlanId(3),
            step: "a".into(),
        };
        let j = serde_json::to_string(&k).unwrap();
        assert_eq!(serde_json::from_str::<ReviewKey>(&j).unwrap(), k);
    }
}
