//! Secret masking (spec §5): hand-written matchers for the common key formats, run over text
//! before pelhaim saves it. Deterministic and pure; masking is one-way.

use std::borrow::Cow;
use std::collections::BTreeMap;

use crate::review::StationReview;

/// Raised whenever a rule is added or changed, so saved reviews are masked again.
pub const RULES_VERSION: u32 = 2;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Kind {
    Anthropic,
    OpenAi,
    GitHub,
    Aws,
    Slack,
    PrivateKey,
    EnvSecret,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Anthropic => "anthropic",
            Kind::OpenAi => "openai",
            Kind::GitHub => "github",
            Kind::Aws => "aws",
            Kind::Slack => "slack",
            Kind::PrivateKey => "private-key",
            Kind::EnvSecret => "env",
        }
    }

    /// `[redacted:<kind>]`, the spec's form.
    pub fn marker(self) -> String {
        format!("[redacted:{}]", self.name())
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Redacted<'a> {
    /// Borrowed, and equal to the input, exactly when `hits` is empty.
    pub text: Cow<'a, str>,
    pub hits: BTreeMap<Kind, u32>,
}

impl Redacted<'_> {
    pub fn total(&self) -> u32 {
        self.hits.values().sum()
    }
}

pub fn redact_text(input: &str) -> Redacted<'_> {
    let mut hits = BTreeMap::new();
    let mut text: Cow<'_, str> = Cow::Borrowed(input);
    if let Some(s) = mask_private_keys(&text, &mut hits) {
        text = Cow::Owned(s);
    }
    if let Some(s) = mask_tokens(&text, &mut hits) {
        text = Cow::Owned(s);
    }
    if let Some(s) = mask_env_lines(&text, &mut hits) {
        text = Cow::Owned(s);
    }
    Redacted { text, hits }
}

/// Masks a review in place: summary, notes, commit subjects and authors, check tails, and the
/// diff. Returns the number of hits.
pub fn redact_review(review: &mut StationReview) -> u32 {
    let mut n = 0;
    n += mask_string(&mut review.summary);
    if let Some(notes) = review.notes.as_mut() {
        n += mask_string(notes);
    }
    for c in &mut review.commits {
        n += mask_string(&mut c.subject);
        n += mask_string(&mut c.author);
    }
    for c in &mut review.checks {
        n += mask_string(&mut c.output_tail);
    }
    for f in &mut review.files {
        for h in &mut f.hunks {
            n += mask_string(&mut h.header);
            n += mask_hunk_lines(&mut h.lines);
        }
    }
    n
}

fn mask_string(s: &mut String) -> u32 {
    let r = redact_text(s);
    let n = r.total();
    if let Cow::Owned(t) = r.text {
        *s = t;
    }
    n
}

/// A private key block spans many diff lines, so the block search runs over the joined hunk;
/// a cut block leaves its marker on its first line and empty lines after it, so line counts
/// (and `ReviewBrief`) do not change. The single-line rules then run line by line.
fn mask_hunk_lines(lines: &mut [crate::review::DiffLine]) -> u32 {
    let mut n = 0;
    let joined = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    let blocks = private_key_blocks(&joined);
    if !blocks.is_empty() {
        let mut starts = Vec::with_capacity(lines.len());
        let mut pos = 0;
        for l in lines.iter() {
            starts.push(pos);
            pos += l.text.len() + 1;
        }
        let line_of = |byte: usize| starts.partition_point(|&s| s <= byte) - 1;
        let marker = Kind::PrivateKey.marker();
        for &(b, e) in blocks.iter().rev() {
            let (la, lb) = (line_of(b), line_of(e.saturating_sub(1).max(b)));
            let prefix = joined[starts[la]..b].to_owned();
            let line_end = |i: usize| starts[i] + lines[i].text.len();
            let suffix = if e <= line_end(lb) {
                joined[e..line_end(lb)].to_owned()
            } else {
                String::new()
            };
            if la == lb {
                lines[la].text = format!("{prefix}{marker}{suffix}");
            } else {
                lines[la].text = format!("{prefix}{marker}");
                for l in &mut lines[la + 1..lb] {
                    l.text.clear();
                }
                lines[lb].text = suffix;
            }
            n += 1;
        }
    }
    for l in lines.iter_mut() {
        n += mask_string(&mut l.text);
    }
    n
}

fn bump(hits: &mut BTreeMap<Kind, u32>, k: Kind) {
    *hits.entry(k).or_insert(0) += 1;
}

const BEGIN: &str = "-----BEGIN ";
const END: &str = "-----END ";
const PEM_TAIL: &str = "PRIVATE KEY-----";

/// At `at`, a `<lead>[A-Z ]*PRIVATE KEY-----` marker; returns the byte just past it.
fn pem_marker(s: &str, at: usize, lead: &str) -> Option<usize> {
    let rest = s[at..].strip_prefix(lead)?;
    let label = rest
        .bytes()
        .take_while(|b| b.is_ascii_uppercase() || *b == b' ')
        .count();
    let (words, after) = rest.split_at(label);
    if !words.ends_with("PRIVATE KEY") || !after.starts_with("-----") {
        return None;
    }
    let tail_start = at + lead.len() + label - "PRIVATE KEY".len();
    Some(tail_start + PEM_TAIL.len())
}

/// Byte ranges of private key blocks, BEGIN through the matching END (or the end of text).
fn private_key_blocks(s: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = s[from..].find(BEGIN) {
        let at = from + i;
        let Some(after_begin) = pem_marker(s, at, BEGIN) else {
            from = at + BEGIN.len();
            continue;
        };
        let mut end = s.len();
        let mut search = after_begin;
        while let Some(j) = s[search..].find(END) {
            let e = search + j;
            if let Some(after_end) = pem_marker(s, e, END) {
                end = after_end;
                break;
            }
            search = e + END.len();
        }
        out.push((at, end));
        from = end;
    }
    out
}

fn mask_private_keys(s: &str, hits: &mut BTreeMap<Kind, u32>) -> Option<String> {
    let blocks = private_key_blocks(s);
    if blocks.is_empty() {
        return None;
    }
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for (b, e) in blocks {
        out.push_str(&s[last..b]);
        out.push_str(&Kind::PrivateKey.marker());
        bump(hits, Kind::PrivateKey);
        last = e;
    }
    out.push_str(&s[last..]);
    Some(out)
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A token starts at the start of text or after a byte that cannot continue an identifier or a
/// kebab name, so `task-sk-…` is not cut.
fn at_boundary(bytes: &[u8], i: usize) -> bool {
    i == 0 || !(is_word(bytes[i - 1]) || bytes[i - 1] == b'-')
}

fn run_len(bytes: &[u8], from: usize, ok: impl Fn(u8) -> bool) -> usize {
    bytes[from..].iter().take_while(|b| ok(**b)).count()
}

/// Length of the token at `i` and its kind, if one of the single-token rules matches there.
fn token_at(s: &str, i: usize) -> Option<(usize, Kind)> {
    let b = s.as_bytes();
    let rest = &s[i..];
    let key_char = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'-';
    if rest.starts_with("sk-ant-") {
        let n = run_len(b, i + 7, key_char);
        if n >= 20 {
            return Some((7 + n, Kind::Anthropic));
        }
    }
    if rest.starts_with("sk-") {
        let n = run_len(b, i + 3, key_char);
        if n >= 20 && b[i + 3..i + 3 + n].iter().any(u8::is_ascii_digit) {
            return Some((3 + n, Kind::OpenAi));
        }
    }
    for p in ["ghp_", "gho_", "ghu_", "ghs_", "ghr_"] {
        if rest.starts_with(p) {
            let n = run_len(b, i + 4, |c| c.is_ascii_alphanumeric());
            if n >= 30 {
                return Some((4 + n, Kind::GitHub));
            }
        }
    }
    if rest.starts_with("github_pat_") {
        let n = run_len(b, i + 11, is_word);
        if n >= 40 {
            return Some((11 + n, Kind::GitHub));
        }
    }
    if rest.starts_with("AKIA") || rest.starts_with("ASIA") {
        let n = run_len(b, i + 4, |c| c.is_ascii_uppercase() || c.is_ascii_digit());
        let next = b.get(i + 4 + n).copied();
        if n == 16 && !next.is_some_and(is_word) {
            return Some((20, Kind::Aws));
        }
    }
    if rest.len() > 5
        && rest.starts_with("xox")
        && matches!(b[i + 3], b'a' | b'b' | b'p' | b'r')
        && b[i + 4] == b'-'
    {
        let n = run_len(b, i + 5, |c| c.is_ascii_alphanumeric() || c == b'-');
        if n >= 10 {
            return Some((5 + n, Kind::Slack));
        }
    }
    None
}

fn mask_tokens(s: &str, hits: &mut BTreeMap<Kind, u32>) -> Option<String> {
    let b = s.as_bytes();
    let mut out: Option<String> = None;
    let mut last = 0;
    let mut i = 0;
    while i < b.len() {
        if matches!(b[i], b's' | b'g' | b'A' | b'x')
            && at_boundary(b, i)
            && let Some((len, kind)) = token_at(s, i)
        {
            let o = out.get_or_insert_with(|| String::with_capacity(s.len()));
            o.push_str(&s[last..i]);
            o.push_str(&kind.marker());
            bump(hits, kind);
            i += len;
            last = i;
            continue;
        }
        i += 1;
    }
    out.map(|mut o| {
        o.push_str(&s[last..]);
        o
    })
}

fn secret_key_name(key: &str) -> bool {
    let k = key.to_ascii_uppercase();
    k.ends_with("_KEY") || k.ends_with("_TOKEN") || k.ends_with("_SECRET") || k.contains("PASSWORD")
}

fn is_marker(v: &str) -> bool {
    v.starts_with("[redacted:") && v.ends_with(']') && !v[1..].contains('[')
}

/// Where an assignment may start inside a line (review fix 2026-12-28): after whitespace, a
/// shell separator (`;`, `&&`, `||`, `|`), an opening quote, brace, bracket or comma. That
/// covers `cd x && export DB_PASSWORD=…`, a command inside a JSON-encoded tool call, and a
/// one-line `{"OPENAI_API_KEY": "…"}`.
fn mid_boundary(c: u8) -> bool {
    matches!(
        c,
        b' ' | b'\t' | b';' | b'&' | b'|' | b'"' | b'\'' | b'{' | b'[' | b',' | b'('
    )
}

/// Byte ranges of the secret values in one line: an assignment at its start (after `cat -n`
/// numbering), then any later ones.
fn env_values(line: &str) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    // `cat -n` / Read tool numbering: optional spaces, digits, a tab.
    let ws = run_len(b, 0, |c| c == b' ' || c == b'\t');
    let digits = run_len(b, ws, |c| c.is_ascii_digit());
    if digits > 0 && b.get(ws + digits) == Some(&b'\t') {
        i = ws + digits + 1;
    }
    i += run_len(b, i, |c| c == b' ' || c == b'\t');
    let mut from = i + 1;
    if let Some(v) = assign_at(line, i, false) {
        out.push(v);
        from = v.1;
    }
    let mut p = from.max(1);
    while p < b.len() {
        if mid_boundary(b[p - 1])
            && let Some(v) = assign_at(line, p, true)
        {
            out.push(v);
            p = v.1.max(p + 1);
            continue;
        }
        p += 1;
    }
    out
}

/// The value range of a secret-named assignment starting at `i`. At a line's start an
/// unquoted value runs to the line's end (`KEY: value with spaces`). Mid-line, an unquoted
/// key must be upper case unless after `export` (so code such as `let api_key = f()` is left),
/// a quoted key needs a quoted value (a JSON pair), and an unquoted value ends at whitespace
/// or a separator.
fn assign_at(line: &str, mut i: usize, mid: bool) -> Option<(usize, usize)> {
    let b = line.as_bytes();
    let export = line[i..].starts_with("export ");
    if export {
        i += 7;
        i += run_len(b, i, |c| c == b' ');
    }
    let quote = b.get(i).copied().filter(|c| *c == b'"' || *c == b'\'');
    if quote.is_some() {
        i += 1;
    }
    let klen = run_len(b, i, is_word);
    if klen == 0 {
        return None;
    }
    let key = &line[i..i + klen];
    i += klen;
    if let Some(q) = quote {
        if b.get(i) != Some(&q) {
            return None;
        }
        i += 1;
    }
    i += run_len(b, i, |c| c == b' ');
    match b.get(i) {
        Some(b'=' | b':') => i += 1,
        _ => return None,
    }
    // `==`, `::` and `:=` are code, not an assignment of a value.
    if matches!(b.get(i), Some(b'=' | b':')) {
        return None;
    }
    i += run_len(b, i, |c| c == b' ' || c == b'\t');
    if !secret_key_name(key) {
        return None;
    }
    if mid && quote.is_none() && !export && key.bytes().any(|c| c.is_ascii_lowercase()) {
        return None;
    }
    let (vs, ve) = match b.get(i) {
        Some(&q @ (b'"' | b'\'')) => {
            let close = line[i + 1..].find(q as char)? + i + 1;
            (i + 1, close)
        }
        _ if mid && quote.is_some() => return None,
        _ if mid => {
            let n = run_len(b, i, |c| {
                !(c.is_ascii_whitespace() || matches!(c, b';' | b'&' | b'|' | b',' | b'}' | b')'))
            });
            (i, i + n)
        }
        _ => {
            let mut e = line.len();
            while e > i && matches!(b[e - 1], b'\r' | b' ' | b'\t') {
                e -= 1;
            }
            (i, e)
        }
    };
    let v = &line[vs..ve];
    if v.is_empty() || v.starts_with("${") || is_marker(v) {
        return None;
    }
    Some((vs, ve))
}

fn mask_env_lines(s: &str, hits: &mut BTreeMap<Kind, u32>) -> Option<String> {
    let mut out: Option<String> = None;
    let mut done = 0;
    let mut start = 0;
    for line in s.split('\n') {
        for (vs, ve) in env_values(line) {
            let o = out.get_or_insert_with(|| String::with_capacity(s.len()));
            o.push_str(&s[done..start + vs]);
            o.push_str(&Kind::EnvSecret.marker());
            bump(hits, Kind::EnvSecret);
            done = start + ve;
        }
        start += line.len() + 1;
    }
    out.map(|mut o| {
        o.push_str(&s[done..]);
        o
    })
}
