//! M3a: macOS notifications when a train waits on the owner or arrives while pelhaim's
//! window is not focused or is hidden from view. Text carries train, line and kind only:
//! notifications show on the lock screen, so question and transcript text stay out (spec
//! 2026-12-21-pelhaim-m3 §7.6).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use pelhaim_core::{
    AlertKind, Snapshot, Train, TrainId, TrainState, format_train_number, truncate_chars,
};
use tokio::sync::watch;

pub const TITLE: &str = "pelhaim";
/// At most one notification this often; what arrives meanwhile is batched into the next.
pub const MIN_GAP: Duration = Duration::from_secs(5);
const STATION_CHARS: usize = 40;
/// `osascript` reads the text as arguments, so it is never spliced into AppleScript source.
const SCRIPT: [&str; 3] = [
    "on run argv",
    "display notification (item 2 of argv) with title (item 1 of argv)",
    "end run",
];
const OSASCRIPT: &str = "/usr/bin/osascript";
const SPAWN_LIMIT: Duration = Duration::from_secs(10);

fn line_name<'a>(snap: &'a Snapshot, t: &Train) -> &'a str {
    snap.tracks
        .get(&t.track)
        .and_then(|tr| snap.lines.iter().find(|l| l.key == tr.line))
        .map_or("?", |l| l.name.as_str())
}

fn waits(s: &TrainState) -> bool {
    matches!(
        s,
        TrainState::Waiting(_) | TrainState::DoneAwaitingSignoff(_)
    )
}

/// Declared least urgent first: a batch keeps a train's most urgent notice.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Kind {
    Arrived,
    PlanReview,
    Waiting,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Notice {
    pub train: Option<TrainId>,
    pub kind: Kind,
    pub text: String,
}

/// What changed from `prev` to `next` that the owner should hear about, in board order.
/// Only changes between two snapshots count, so the first snapshot after start-up (a
/// restart's catch-up) notifies nothing.
pub fn notices(prev: &Snapshot, next: &Snapshot) -> Vec<Notice> {
    let mut out = Vec::new();
    for t in next.trains.values() {
        let was = prev.trains.get(&t.id).is_some_and(|p| waits(&p.state));
        if waits(&t.state) && !was && prev.trains.contains_key(&t.id) {
            let kind = match &t.state {
                TrainState::Waiting(id) => next
                    .alerts
                    .iter()
                    .find(|a| &a.id == id)
                    .map_or("Question", |a| a.kind.tab()),
                _ => "Sign-off",
            };
            out.push(Notice {
                train: Some(t.id),
                kind: Kind::Waiting,
                text: format!(
                    "{} {}: waiting on you ({kind})",
                    format_train_number(t.number),
                    line_name(next, t)
                ),
            });
        }
    }
    let reviews_before: BTreeSet<_> = prev
        .alerts
        .iter()
        .filter(|a| matches!(a.kind, AlertKind::PlanReview { .. }))
        .map(|a| &a.id)
        .collect();
    for a in next.alerts.iter().filter(|a| a.is_open()) {
        if matches!(a.kind, AlertKind::PlanReview { .. }) && !reviews_before.contains(&a.id) {
            out.push(Notice {
                train: None,
                kind: Kind::PlanReview,
                text: "a plan is ready for your review".into(),
            });
        }
    }
    for st in next.stations.values() {
        // Shared with the board's arrival card, so both agree on what an arrival is.
        if !pelhaim_core::review::is_arrival(prev, next, st.id)
            || !pelhaim_core::review::closed_recently(next, st.id)
        {
            continue;
        }
        let Some(t) = next.trains.values().find(|t| t.track == st.track) else {
            continue;
        };
        out.push(Notice {
            train: Some(t.id),
            kind: Kind::Arrived,
            text: format!(
                "{} {} arrived: {}",
                format_train_number(t.number),
                line_name(next, t),
                truncate_chars(&pelhaim_core::sanitize_line(&st.title), STATION_CHARS)
            ),
        });
    }
    out
}

/// One notification body for a batch: the first notice, and a count of the rest. A train
/// gets one line, its most urgent notice (the latest among equals, so a train that went
/// from a question to sign-off reads as sign-off), kept in its own place; owner
/// 2026-12-28: "waiting on you" and "arrived" for one stop read as one.
pub fn body(batch: &[Notice]) -> Option<String> {
    let kept: Vec<&Notice> = batch
        .iter()
        .enumerate()
        .filter(|&(i, n)| {
            let Some(train) = n.train else {
                return true;
            };
            !batch.iter().enumerate().any(|(j, o)| {
                j != i && o.train == Some(train) && (o.kind > n.kind || (o.kind == n.kind && j > i))
            })
        })
        .map(|(_, n)| n)
        .collect();
    let first = &kept.first()?.text;
    Some(match kept.len() {
        1 => first.clone(),
        n => format!("{first} (and {} more)", n - 1),
    })
}

pub fn argv(title: &str, body: &str) -> Vec<String> {
    let mut v = Vec::new();
    for line in SCRIPT {
        v.push("-e".into());
        v.push(line.into());
    }
    v.push("--".into());
    v.push(title.into());
    v.push(body.into());
    v
}

/// Whether the owner can be looking at the board: its window is the key window and not
/// occluded (screen locked, display asleep, fully covered). Owner 2026-12-27: notify
/// whenever they are not.
#[derive(Debug)]
pub struct Attention {
    focused: AtomicBool,
    occluded: AtomicBool,
}

impl Attention {
    /// Starts unfocused, so a board with no window yet (or one that never becomes key)
    /// notifies. It starts not occluded: winit sends `Occluded` only on a change, so a
    /// window that opens visible may never report it, and focus alone carries the start.
    pub fn new() -> Arc<Attention> {
        Arc::new(Attention {
            focused: AtomicBool::new(false),
            occluded: AtomicBool::new(false),
        })
    }

    pub fn set_focused(&self, f: bool) {
        self.focused.store(f, Ordering::Relaxed);
    }

    pub fn set_occluded(&self, o: bool) {
        self.occluded.store(o, Ordering::Relaxed);
    }

    pub fn looking(&self) -> bool {
        self.focused.load(Ordering::Relaxed) && !self.occluded.load(Ordering::Relaxed)
    }
}

/// Why a notification was not posted. Kinds only: the helper's output and the body (about
/// the owner's trains) are never logged.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PostError {
    Spawn(std::io::ErrorKind),
    Wait(std::io::ErrorKind),
    Exit(Option<i32>),
    TimedOut,
}

/// Where notifications go: `osascript` on macOS, nowhere elsewhere; tests point it at a
/// recorder.
#[derive(Clone, Debug)]
pub struct Poster {
    pub program: Option<PathBuf>,
}

impl Poster {
    pub fn system() -> Poster {
        Poster {
            program: cfg!(target_os = "macos").then(|| PathBuf::from(OSASCRIPT)),
        }
    }

    pub async fn post(&self, body: &str) -> Result<(), PostError> {
        let Some(program) = &self.program else {
            return Ok(());
        };
        let mut child = tokio::process::Command::new(program)
            .args(argv(TITLE, body))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| PostError::Spawn(e.kind()))?;
        match tokio::time::timeout(SPAWN_LIMIT, child.wait()).await {
            Err(_) => Err(PostError::TimedOut),
            Ok(Err(e)) => Err(PostError::Wait(e.kind())),
            Ok(Ok(st)) if !st.success() => Err(PostError::Exit(st.code())),
            Ok(Ok(_)) => Ok(()),
        }
    }
}

/// Logs the first failed post only, so a helper that always fails (`osascript` missing)
/// does not fill the log every 5 seconds.
#[derive(Default, Debug)]
pub struct FailureLog {
    logged: bool,
}

impl FailureLog {
    /// Whether this failure was logged.
    pub fn note(&mut self, e: PostError) -> bool {
        if self.logged {
            return false;
        }
        self.logged = true;
        tracing::warn!(kind = ?e, "posting a notification failed; later failures are not logged");
        true
    }
}

/// Watches snapshots and posts while the owner is not `looking`, batching to one per `gap`.
pub async fn run(
    mut rx: watch::Receiver<Arc<Snapshot>>,
    attention: Arc<Attention>,
    poster: Poster,
    gap: Duration,
) {
    let mut prev = rx.borrow_and_update().clone();
    let mut pending: Vec<Notice> = Vec::new();
    let mut last: Option<tokio::time::Instant> = None;
    let mut failures = FailureLog::default();
    loop {
        let wait = match (pending.is_empty(), last) {
            (false, Some(l)) => Some(l + gap),
            _ => None,
        };
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    return;
                }
                let next = rx.borrow_and_update().clone();
                if !attention.looking() {
                    pending.extend(notices(&prev, &next));
                }
                prev = next;
            }
            () = sleep_until(wait) => {}
        }
        if attention.looking() {
            pending.clear();
            continue;
        }
        let now = tokio::time::Instant::now();
        if last.is_some_and(|l| now < l + gap) {
            continue;
        }
        if let Some(b) = body(&pending) {
            if let Err(e) = poster.post(&b).await {
                failures.note(e);
            }
            pending.clear();
            last = Some(tokio::time::Instant::now());
        }
    }
}

async fn sleep_until(at: Option<tokio::time::Instant>) {
    match at {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pelhaim_core::testkit::sample_board;
    use pelhaim_core::{AlertId, StationStatus, TrainId};

    const T: TrainId = TrainId(7);

    fn texts(n: &[Notice]) -> Vec<&str> {
        n.iter().map(|n| n.text.as_str()).collect()
    }

    fn notice(train: u32, kind: Kind, text: &str) -> Notice {
        Notice {
            train: Some(TrainId(train)),
            kind,
            text: text.into(),
        }
    }

    fn waiting(mut s: Snapshot) -> Snapshot {
        let id = AlertId("q:claude:S1:toolu_q".into());
        s.trains.get_mut(&T).unwrap().state = TrainState::Waiting(id);
        s
    }

    #[test]
    fn a_train_that_starts_waiting_is_announced_once() {
        let mut prev = sample_board();
        prev.trains.get_mut(&T).unwrap().state = TrainState::Working;
        let next = waiting(prev.clone());
        let n = notices(&prev, &next);
        assert_eq!(texts(&n), ["1423 SAFEASCENT: waiting on you (Question)"]);
        assert!(notices(&next, &next).is_empty());
    }

    #[test]
    fn a_station_turning_done_is_an_arrival_and_nothing_carries_question_text() {
        let prev = sample_board();
        let mut next = prev.clone();
        let t = &next.trains[&T];
        let st = next
            .stations
            .values_mut()
            .find(|s| s.track == t.track && s.status != StationStatus::Done)
            .expect("an open station on train 7's track");
        st.status = StationStatus::Done;
        let title = st.title.clone();
        let n = notices(&prev, &next);
        assert_eq!(texts(&n), [format!("1423 SAFEASCENT arrived: {title}")]);
        let question = prev.alerts.iter().find_map(|a| match &a.kind {
            AlertKind::Question { questions } => questions.first().map(|q| q.question.clone()),
            _ => None,
        });
        let q = question.expect("the sample board has a question");
        let w = notices(&prev, &waiting(prev.clone()));
        assert!(w.iter().all(|s| !s.text.contains(&q)), "{w:?}");
    }

    /// M3c: what a train's conversation holds (its tail, checklist and current tool, the
    /// view's rows) never becomes notice text, whether or not a train view is open.
    #[test]
    fn notices_never_carry_conversation_text() {
        const SENTINEL: &str = "conversation-sentinel-7f3a";
        let mut prev = sample_board();
        for t in prev.trains.values_mut() {
            t.tail = vec![format!("{SENTINEL} tail")];
            t.checklist = Some(pelhaim_core::conversation::Checklist {
                items: vec![pelhaim_core::conversation::ChecklistItem {
                    text: format!("{SENTINEL} item"),
                    state: pelhaim_core::conversation::ChecklistState::Active,
                }],
            });
            t.current_tool = Some(format!("{SENTINEL} tool"));
        }
        prev.trains.get_mut(&T).unwrap().state = TrainState::Working;
        let mut next = waiting(prev.clone());
        let track = next.trains[&T].track;
        if let Some(st) = next
            .stations
            .values_mut()
            .find(|s| s.track == track && s.status == StationStatus::Active)
        {
            st.status = StationStatus::Done;
        }
        let n = notices(&prev, &next);
        assert!(!n.is_empty());
        for s in n.iter().map(|n| n.text.as_str()).chain(body(&n).as_deref()) {
            assert!(!s.contains(SENTINEL), "{s}");
        }
    }

    /// M3b: the notice and the board's arrival card share `review::is_arrival`.
    #[test]
    fn notify_uses_shared_predicate() {
        let prev = sample_board();
        let t = prev.trains[&T].track;
        let id = prev
            .stations
            .values()
            .find(|s| s.track == t && s.status == StationStatus::Active)
            .expect("train 7's open stop")
            .id;
        let arrived = |from: StationStatus, to: StationStatus, keep: bool| {
            let mut p = prev.clone();
            p.stations.get_mut(&id).unwrap().status = from;
            let mut n = p.clone();
            n.stations.get_mut(&id).unwrap().status = to;
            if !keep {
                p.stations.remove(&id);
            }
            let announced = notices(&p, &n)
                .iter()
                .any(|s| s.text.contains(" arrived: "));
            assert_eq!(
                announced,
                pelhaim_core::review::is_arrival(&p, &n, id),
                "{from:?} -> {to:?} (in prev: {keep})"
            );
            announced
        };
        assert!(arrived(StationStatus::Active, StationStatus::Done, true));
        assert!(arrived(
            StationStatus::Checking,
            StationStatus::AwaitingSignoff,
            true
        ));
        assert!(!arrived(
            StationStatus::AwaitingSignoff,
            StationStatus::Done,
            true
        ));
        assert!(
            !arrived(StationStatus::Active, StationStatus::Done, false),
            "catch-up"
        );
    }

    /// Owner ruling B (2026-12-27): a stop that closed over `CATCHUP_GRACE` before the
    /// snapshot clock is a catch-up replay, as for the arrival card.
    #[test]
    fn replayed_arrivals_are_not_announced_and_fresh_ones_are() {
        use pelhaim_core::review::CATCHUP_GRACE;
        let prev = sample_board();
        let t = prev.trains[&T].track;
        let id = prev
            .stations
            .values()
            .find(|s| s.track == t && s.status == StationStatus::Active)
            .expect("train 7's open stop")
            .id;
        let announced = |age: chrono::TimeDelta| {
            let mut next = prev.clone();
            let now = next.now;
            let st = next.stations.get_mut(&id).unwrap();
            st.status = StationStatus::AwaitingSignoff;
            st.closed = Some(now - age);
            notices(&prev, &next)
                .iter()
                .any(|s| s.text.contains(" arrived: "))
        };
        assert!(announced(chrono::TimeDelta::zero()), "fresh");
        assert!(announced(CATCHUP_GRACE), "at the boundary");
        assert!(
            !announced(CATCHUP_GRACE + chrono::TimeDelta::seconds(1)),
            "just past it"
        );
        assert!(!announced(chrono::TimeDelta::hours(3)), "replayed");
    }

    #[test]
    fn trains_new_in_this_snapshot_are_not_announced() {
        let mut prev = sample_board();
        prev.trains.remove(&T);
        assert!(notices(&prev, &waiting(sample_board())).is_empty());
    }

    #[test]
    fn batches_name_the_first_and_count_the_rest() {
        assert_eq!(body(&[]), None);
        let a = notice(1, Kind::Arrived, "a");
        assert_eq!(body(std::slice::from_ref(&a)).as_deref(), Some("a"));
        let review = Notice {
            train: None,
            kind: Kind::PlanReview,
            text: "r".into(),
        };
        assert_eq!(
            body(&[a, review.clone(), review, notice(2, Kind::Waiting, "c")]).as_deref(),
            Some("a (and 3 more)"),
            "different trains and plan reviews still fold"
        );
    }

    /// Owner ruling 2026-12-28: a stop that starts awaiting sign-off is one line, the
    /// waiting one, not "waiting on you" plus "arrived" folded as "(and 1 more)".
    #[test]
    fn a_train_waiting_and_arriving_in_one_batch_is_one_waiting_line() {
        let mut prev = sample_board();
        prev.trains.get_mut(&T).unwrap().state = TrainState::Working;
        let mut next = prev.clone();
        let track = next.trains[&T].track;
        let st = next
            .stations
            .values_mut()
            .find(|s| s.track == track && s.status == StationStatus::Active)
            .expect("train 7's open stop");
        st.status = StationStatus::AwaitingSignoff;
        next.trains.get_mut(&T).unwrap().state =
            TrainState::DoneAwaitingSignoff(AlertId("signoff:7".into()));
        let n = notices(&prev, &next);
        assert_eq!(n.len(), 2, "{n:?}");
        let want = "1423 SAFEASCENT: waiting on you (Sign-off)";
        assert_eq!(body(&n).as_deref(), Some(want));
        let mut reversed = n.clone();
        reversed.reverse();
        assert_eq!(body(&reversed).as_deref(), Some(want), "arrival held first");
    }

    /// Owner ruling 2026-12-28: a startup catch-up drops the replayed arrival but still
    /// announces "waiting on you", since that needs the owner.
    #[test]
    fn a_catch_up_still_announces_waiting() {
        let mut prev = sample_board();
        prev.trains.get_mut(&T).unwrap().state = TrainState::Working;
        let mut next = prev.clone();
        let now = next.now;
        let track = next.trains[&T].track;
        let st = next
            .stations
            .values_mut()
            .find(|s| s.track == track && s.status == StationStatus::Active)
            .expect("train 7's open stop");
        st.status = StationStatus::AwaitingSignoff;
        st.closed = Some(now - chrono::TimeDelta::hours(3));
        next.trains.get_mut(&T).unwrap().state =
            TrainState::DoneAwaitingSignoff(AlertId("signoff:7".into()));
        assert_eq!(
            texts(&notices(&prev, &next)),
            ["1423 SAFEASCENT: waiting on you (Sign-off)"]
        );
    }

    #[test]
    fn a_train_arriving_twice_in_one_batch_is_one_line() {
        let batch = [
            notice(7, Kind::Arrived, "1423 SAFEASCENT arrived: one"),
            notice(7, Kind::Arrived, "1423 SAFEASCENT arrived: two"),
        ];
        assert_eq!(
            body(&batch).as_deref(),
            Some("1423 SAFEASCENT arrived: two"),
            "the latest, so the line is not out of date"
        );
        let mixed = [
            notice(3, Kind::Arrived, "x"),
            notice(7, Kind::Arrived, "a1"),
            notice(7, Kind::Waiting, "w"),
            notice(3, Kind::Arrived, "y"),
        ];
        assert_eq!(body(&mixed).as_deref(), Some("w (and 1 more)"));
    }

    #[test]
    fn a_train_waiting_twice_in_one_batch_shows_the_latest_wait() {
        let batch = [
            notice(
                7,
                Kind::Waiting,
                "1423 SAFEASCENT: waiting on you (Question)",
            ),
            notice(7, Kind::Arrived, "1423 SAFEASCENT arrived: rehearse"),
            notice(
                7,
                Kind::Waiting,
                "1423 SAFEASCENT: waiting on you (Sign-off)",
            ),
        ];
        assert_eq!(
            body(&batch).as_deref(),
            Some("1423 SAFEASCENT: waiting on you (Sign-off)")
        );
    }

    #[test]
    fn text_travels_as_arguments_not_script() {
        let v = argv(TITLE, "1423 \"quoted\" end tell");
        assert_eq!(v[v.len() - 3..], ["--", TITLE, "1423 \"quoted\" end tell"]);
        assert!(v[..v.len() - 3].iter().all(|a| !a.contains("1423")));
    }

    fn recorder(dir: &std::path::Path) -> (PathBuf, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join("osascript");
        let log = dir.join("calls.log");
        std::fs::write(
            &bin,
            format!(
                "#!/bin/sh\nl=\nfor a in \"$@\"; do l=\"$l$a|\"; done\nprintf '%s\\n' \"$l\" >> '{}'\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        (bin, log)
    }

    /// One call is one line, written by one `printf`; a line still being written (no
    /// newline yet) is not a call (re-review 2026-12-21: it made a test flaky under load).
    fn calls(log: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .split_inclusive('\n')
            .filter_map(|l| l.strip_suffix('\n'))
            .map(|l| l.rsplit('|').nth(1).unwrap_or_default().to_string())
            .collect()
    }

    /// A first exec of a new file can be slow on macOS (a security scan), so this waits.
    async fn calls_reach(log: &std::path::Path, n: usize) -> Vec<String> {
        for _ in 0..100 {
            let c = calls(log);
            if c.len() >= n {
                return c;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        calls(log)
    }

    fn script(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let bin = dir.join(name);
        std::fs::write(&bin, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        bin
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_failing_helper_is_an_error_kind_and_logged_once() {
        let dir = tempfile::tempdir().unwrap();
        let fail = Poster {
            program: Some(script(dir.path(), "osascript", "exit 3")),
        };
        assert_eq!(fail.post("x").await, Err(PostError::Exit(Some(3))));
        let missing = Poster {
            program: Some(dir.path().join("absent")),
        };
        assert_eq!(
            missing.post("x").await,
            Err(PostError::Spawn(std::io::ErrorKind::NotFound))
        );
        let ok = Poster {
            program: Some(script(dir.path(), "ok", "exit 0")),
        };
        assert_eq!(ok.post("x").await, Ok(()));
        assert_eq!(Poster { program: None }.post("x").await, Ok(()));
        let mut log = FailureLog::default();
        assert!(log.note(PostError::Exit(Some(3))));
        assert!(!log.note(PostError::Exit(Some(3))));
        assert!(!log.note(PostError::TimedOut));
    }

    #[test]
    fn looking_needs_focus_and_an_unoccluded_window() {
        let a = Attention::new();
        assert!(!a.looking(), "starts not looking");
        a.set_focused(true);
        assert!(a.looking());
        a.set_occluded(true);
        assert!(!a.looking(), "focused but locked, asleep or covered");
        a.set_focused(false);
        a.set_occluded(false);
        assert!(!a.looking());
    }

    /// A focused window that turns occluded (screen locked, display asleep) posts; turning
    /// visible again with focus drops what was held back.
    #[tokio::test(flavor = "current_thread")]
    async fn a_focused_but_occluded_window_posts() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, log) = recorder(dir.path());
        let _ = std::process::Command::new(&bin).status();
        std::fs::remove_file(&log).unwrap();
        let mut base = sample_board();
        base.trains.get_mut(&T).unwrap().state = TrainState::Working;
        let (tx, rx) = watch::channel(Arc::new(base.clone()));
        let attention = Attention::new();
        attention.set_focused(true);
        let gap = Duration::from_secs(2);
        let task = tokio::spawn(run(
            rx,
            attention.clone(),
            Poster { program: Some(bin) },
            gap,
        ));
        let settle = || tokio::time::sleep(Duration::from_millis(100));
        settle().await;

        tx.send(Arc::new(waiting(base.clone()))).unwrap();
        settle().await;
        tx.send(Arc::new(base.clone())).unwrap();
        settle().await;
        assert!(
            calls(&log).is_empty(),
            "focused and visible: nothing posted"
        );

        attention.set_occluded(true);
        tx.send(Arc::new(waiting(base.clone()))).unwrap();
        assert_eq!(calls_reach(&log, 1).await.len(), 1, "occluded: posted");
        tx.send(Arc::new(base.clone())).unwrap();
        settle().await;
        tx.send(Arc::new(waiting(base.clone()))).unwrap();
        settle().await;
        attention.set_occluded(false);
        tokio::time::sleep(gap * 2).await;
        assert_eq!(calls(&log).len(), 1, "visible again before the gap passed");
        drop(tx);
        task.await.unwrap();
    }

    /// The attention the backend hands the notifier starts unfocused: before the window exists,
    /// or if it never becomes key, the board still notifies.
    #[tokio::test(flavor = "current_thread")]
    async fn a_board_whose_window_never_reported_focus_notifies() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, log) = recorder(dir.path());
        let mut base = sample_board();
        base.trains.get_mut(&T).unwrap().state = TrainState::Working;
        let (tx, rx) = watch::channel(Arc::new(base.clone()));
        let attention = Attention::new();
        assert!(!attention.looking());
        let task = tokio::spawn(run(rx, attention, Poster { program: Some(bin) }, MIN_GAP));
        // Let `run` take its first snapshot before the change it should see.
        tokio::task::yield_now().await;
        tx.send(Arc::new(waiting(base))).unwrap();
        assert_eq!(
            calls_reach(&log, 1).await,
            ["1423 SAFEASCENT: waiting on you (Question)"]
        );
        drop(tx);
        task.await.unwrap();
    }

    /// Losing focus (another app frontmost, minimised, hidden, another Space: winit sends
    /// `Focused(false)` for each) turns posting on; regaining it drops what was held back.
    #[tokio::test(flavor = "current_thread")]
    async fn focus_lost_posts_and_focus_regained_drops_the_held_batch() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, log) = recorder(dir.path());
        let _ = std::process::Command::new(&bin).status();
        std::fs::remove_file(&log).unwrap();
        let mut base = sample_board();
        base.trains.get_mut(&T).unwrap().state = TrainState::Working;
        let (tx, rx) = watch::channel(Arc::new(base.clone()));
        let focused = Attention::new();
        focused.set_focused(true);
        let gap = Duration::from_secs(2);
        let task = tokio::spawn(run(rx, focused.clone(), Poster { program: Some(bin) }, gap));
        let settle = || tokio::time::sleep(Duration::from_millis(100));
        settle().await;

        focused.set_focused(false);
        tx.send(Arc::new(waiting(base.clone()))).unwrap();
        assert_eq!(calls_reach(&log, 1).await.len(), 1, "unfocused: posted");
        tx.send(Arc::new(base.clone())).unwrap();
        settle().await;
        tx.send(Arc::new(waiting(base.clone()))).unwrap();
        settle().await;
        focused.set_focused(true);
        tokio::time::sleep(gap * 2).await;
        assert_eq!(
            calls(&log).len(),
            1,
            "the owner looked before the gap passed"
        );
        drop(tx);
        task.await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn posts_only_in_the_background_and_batches_within_the_gap() {
        let dir = tempfile::tempdir().unwrap();
        let (bin, log) = recorder(dir.path());
        // Warm the recorder so the timings below are not a first exec's.
        let _ = std::process::Command::new(&bin).status();
        std::fs::remove_file(&log).unwrap();
        let mut base = sample_board();
        base.trains.get_mut(&T).unwrap().state = TrainState::Working;
        let (tx, rx) = watch::channel(Arc::new(base.clone()));
        let focused = Attention::new();
        focused.set_focused(true);
        let poster = Poster { program: Some(bin) };
        let gap = Duration::from_secs(2);
        let task = tokio::spawn(run(rx, focused.clone(), poster, gap));
        let settle = || tokio::time::sleep(Duration::from_millis(100));
        let want = "1423 SAFEASCENT: waiting on you (Question)".to_string();

        tx.send(Arc::new(waiting(base.clone()))).unwrap();
        settle().await;
        tx.send(Arc::new(base.clone())).unwrap();
        settle().await;
        assert!(calls(&log).is_empty(), "focused: nothing posted");

        focused.set_focused(false);
        tx.send(Arc::new(waiting(base.clone()))).unwrap();
        assert_eq!(calls_reach(&log, 1).await, std::slice::from_ref(&want));

        // Train 7 twice and another train once within the gap come as one notification
        // once it has passed: one line each, folded.
        let other = *base
            .trains
            .keys()
            .find(|&&k| k != T)
            .expect("a second train");
        let mut both = waiting(base.clone());
        both.trains.get_mut(&other).unwrap().state = TrainState::Waiting(AlertId("q:other".into()));
        tx.send(Arc::new(base.clone())).unwrap();
        settle().await;
        tx.send(Arc::new(waiting(base.clone()))).unwrap();
        settle().await;
        tx.send(Arc::new(base.clone())).unwrap();
        settle().await;
        tx.send(Arc::new(both)).unwrap();
        settle().await;
        assert_eq!(calls(&log).len(), 1, "held back inside the gap");
        assert_eq!(
            calls_reach(&log, 2).await,
            [
                want,
                "1330 DISPATCH: waiting on you (Question) (and 1 more)".into()
            ],
            "board order: the other train comes first"
        );
        drop(tx);
        task.await.unwrap();
    }
}
