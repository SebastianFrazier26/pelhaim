use std::ffi::OsString;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use pelhaim_core::CheckResult;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use crate::group::GroupGuard;

pub const OUTPUT_TAIL_MAX: usize = 64 * 1024;

/// Always passed through, with every `LC_*`; `env_allow` adds the project's `check_env`.
pub const BASE_ENV_ALLOW: [&str; 10] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TERM",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
];

/// After the leader is reaped, how long a descendant outside its group may hold the
/// output pipes open before the output is cut off.
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// `train_env` is laid over the scrubbed environment last: checks run code the train wrote,
/// so they get the same push block as the train (re-review 2026-12-21), whatever
/// `check_env` lets through.
pub async fn run_checks(
    worktree: &Path,
    checks: &[Vec<String>],
    timeout: Duration,
    env_allow: &[String],
    train_env: &[(String, Option<OsString>)],
) -> Vec<CheckResult> {
    let env = overlay(scrubbed_env(std::env::vars_os(), env_allow), train_env);
    let mut results = Vec::with_capacity(checks.len());
    for argv in checks {
        results.push(run_one(worktree, argv, timeout, &env).await);
    }
    results
}

fn scrubbed_env(
    vars: impl Iterator<Item = (OsString, OsString)>,
    env_allow: &[String],
) -> Vec<(OsString, OsString)> {
    vars.filter(|(k, _)| {
        k.to_str().is_some_and(|k| {
            BASE_ENV_ALLOW.contains(&k) || k.starts_with("LC_") || env_allow.iter().any(|a| a == k)
        })
    })
    .collect()
}

fn overlay(
    mut env: Vec<(OsString, OsString)>,
    train_env: &[(String, Option<OsString>)],
) -> Vec<(OsString, OsString)> {
    for (k, v) in train_env {
        env.retain(|(have, _)| have.to_str() != Some(k.as_str()));
        if let Some(v) = v {
            env.push((k.into(), v.clone()));
        }
    }
    env
}

fn failed(argv: &[String], why: String) -> CheckResult {
    CheckResult {
        argv: argv.to_vec(),
        passed: false,
        exit: None,
        timed_out: false,
        output_tail: why,
    }
}

async fn run_one(
    worktree: &Path,
    argv: &[String],
    timeout: Duration,
    env: &[(OsString, OsString)],
) -> CheckResult {
    let Some((program, args)) = argv.split_first() else {
        return failed(argv, "empty check command".to_string());
    };
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(worktree)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return failed(argv, format!("{program}: {e}")),
    };
    // Declared after `child` so it drops first, while the unreaped leader still holds the
    // group id: dropping this future mid-check kills the whole group, not just the leader.
    let mut group = GroupGuard(child.id());

    let mut out = child.stdout.take();
    let mut err = child.stderr.take();
    let mut tail = Tail::default();
    let (mut obuf, mut ebuf) = (vec![0u8; 8192], vec![0u8; 8192]);
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    let mut status = None;
    let mut timed_out = false;
    let mut drain: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        if status.is_some() && out.is_none() && err.is_none() {
            break;
        }
        tokio::select! {
            n = read_some(&mut out, &mut obuf) => tail.take(&mut out, &obuf, n),
            n = read_some(&mut err, &mut ebuf) => tail.take(&mut err, &ebuf, n),
            s = child.wait(), if status.is_none() => {
                status = Some(s);
                group.0 = None;
                if drain.is_none() {
                    drain = Some(Box::pin(tokio::time::sleep(DRAIN_GRACE)));
                }
            }
            () = &mut deadline, if !timed_out => {
                timed_out = true;
                group.kill();
                if status.is_some() {
                    break;
                }
            }
            () = async { drain.as_mut().expect("guarded").await }, if drain.is_some() => break,
        }
    }

    let status = match status {
        Some(Ok(s)) => s,
        Some(Err(e)) => return failed(argv, format!("{program}: {e}")),
        None => unreachable!("the loop exits only after the leader is reaped"),
    };
    CheckResult {
        argv: argv.to_vec(),
        passed: status.success() && !timed_out,
        exit: if timed_out { None } else { status.code() },
        timed_out,
        output_tail: tail_str(&tail.0, OUTPUT_TAIL_MAX),
    }
}

async fn read_some<R: AsyncRead + Unpin>(
    pipe: &mut Option<R>,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match pipe {
        Some(p) => p.read(buf).await,
        None => std::future::pending().await,
    }
}

#[derive(Default)]
struct Tail(Vec<u8>);

impl Tail {
    fn take<R>(&mut self, pipe: &mut Option<R>, buf: &[u8], n: std::io::Result<usize>) {
        match n {
            Ok(n) if n > 0 => {
                self.0.extend_from_slice(&buf[..n]);
                // Trimmed in batches, keeping the cap plus 3 bytes so `tail_str` can
                // still find the start of a char cut by the cap.
                if self.0.len() > 2 * OUTPUT_TAIL_MAX {
                    let cut = self.0.len() - (OUTPUT_TAIL_MAX + 3);
                    self.0.drain(..cut);
                }
            }
            _ => *pipe = None,
        }
    }
}

/// The last `cap` bytes, starting at a char boundary; invalid UTF-8 becomes U+FFFD and
/// the result is cut again if that grew it.
fn tail_str(bytes: &[u8], cap: usize) -> String {
    let mut start = bytes.len().saturating_sub(cap);
    while start < bytes.len() && start > 0 && (bytes[start] & 0xC0) == 0x80 {
        start += 1;
    }
    let s = String::from_utf8_lossy(&bytes[start..]);
    if s.len() <= cap {
        return s.into_owned();
    }
    let mut cut = s.len() - cap;
    while !s.is_char_boundary(cut) {
        cut += 1;
    }
    s[cut..].to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::Instant;

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    const LONG: Duration = Duration::from_secs(60);

    #[tokio::test]
    async fn pass_and_fail_exit_codes() {
        let dir = tempfile::tempdir().unwrap();
        let checks = [
            argv(&["sh", "-c", "echo fine; pwd"]),
            argv(&["sh", "-c", "echo broken >&2; exit 3"]),
            argv(&["sh", "-c", "echo still ran"]),
        ];

        let r = run_checks(dir.path(), &checks, LONG, &[], &[]).await;

        assert_eq!(r.len(), 3, "every check runs, in order");
        assert_eq!(r[0].argv, checks[0]);
        assert!(r[0].passed && !r[0].timed_out);
        assert_eq!(r[0].exit, Some(0));
        assert!(r[0].output_tail.starts_with("fine\n"), "{:?}", r[0]);
        let cwd = r[0].output_tail.lines().nth(1).unwrap();
        assert_eq!(
            Path::new(cwd).canonicalize().unwrap(),
            dir.path().canonicalize().unwrap()
        );
        assert!(!r[1].passed && !r[1].timed_out);
        assert_eq!(r[1].exit, Some(3));
        assert_eq!(r[1].output_tail, "broken\n");
        assert!(r[2].passed);
        assert_eq!(r[2].output_tail, "still ran\n");
    }

    #[tokio::test]
    async fn timeout_kills_group() {
        let dir = tempfile::tempdir().unwrap();
        let checks = [
            argv(&[
                "sh",
                "-c",
                "sleep 600 & echo $! > bg.pid; echo started; wait",
            ]),
            argv(&["sh", "-c", "echo after"]),
        ];

        let t0 = Instant::now();
        let r = run_checks(dir.path(), &checks, Duration::from_secs(2), &[], &[]).await;

        assert!(t0.elapsed() < Duration::from_secs(30), "{:?}", t0.elapsed());
        assert!(r[0].timed_out && !r[0].passed, "{:?}", r[0]);
        assert_eq!(r[0].exit, None);
        assert_eq!(r[0].output_tail, "started\n");
        assert!(r[1].passed && !r[1].timed_out);

        let pid = std::fs::read_to_string(dir.path().join("bg.pid")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive(pid.trim()) {
            assert!(
                Instant::now() < deadline,
                "grandchild {pid} outlived the timeout"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    const PROBE: &str = "PELHAIM_CHECKS_ENV_PROBE";

    /// The parent half re-runs this test binary filtered to this test, with the variables
    /// set on that child's `Command`; the child half (`PROBE` set) runs `env` as a check
    /// and writes what the check saw to the file `PROBE` names.
    #[tokio::test]
    async fn env_is_scrubbed() {
        if let Some(out) = std::env::var_os(PROBE) {
            let dir = tempfile::tempdir().unwrap();
            let r = run_checks(
                dir.path(),
                &[argv(&["env"])],
                LONG,
                &["PELHAIM_TEST_PROJECT_VAR".to_string()],
                &[],
            )
            .await;
            assert!(r[0].passed, "{:?}", r[0]);
            std::fs::write(out, &r[0].output_tail).unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let seen = dir.path().join("env.txt");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "checks::tests::env_is_scrubbed",
                "--exact",
                "--test-threads=1",
            ])
            .env(PROBE, &seen)
            .env("PELHAIM_TEST_CANARY", "leaked")
            .env("PELHAIM_TEST_PROJECT_VAR", "project-value")
            .env("LC_PELHAIM_TEST", "locale-value")
            .env("HOME", dir.path())
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());

        let env = std::fs::read_to_string(&seen).unwrap();
        let names: Vec<&str> = env
            .lines()
            .filter_map(|l| l.split_once('='))
            .map(|(k, _)| k)
            .collect();
        assert!(
            env.lines()
                .any(|l| l == "PELHAIM_TEST_PROJECT_VAR=project-value"),
            "{env}"
        );
        assert!(
            env.lines().any(|l| l == "LC_PELHAIM_TEST=locale-value"),
            "{env}"
        );
        assert!(
            env.lines()
                .any(|l| l == format!("HOME={}", dir.path().display())),
            "{env}"
        );
        assert!(names.contains(&"PATH"), "{env}");
        for gone in [
            "PELHAIM_TEST_CANARY",
            PROBE,
            "CARGO_MANIFEST_DIR",
            "CARGO_PKG_NAME",
        ] {
            assert!(!names.contains(&gone), "{gone} reached the check: {env}");
        }
        let allowed = [
            "PATH",
            "HOME",
            "USER",
            "LOGNAME",
            "SHELL",
            "LANG",
            "TERM",
            "TMPDIR",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "PELHAIM_TEST_PROJECT_VAR",
        ];
        for name in names {
            // `env` run by some shells adds `_`; nothing else outside the allowlist may appear.
            assert!(
                allowed.contains(&name) || name.starts_with("LC_") || name == "_",
                "{name} reached the check"
            );
        }
    }

    #[tokio::test]
    async fn output_tail_is_capped_on_char_boundary() {
        let dir = tempfile::tempdir().unwrap();
        // 3-byte chars put the 64 KiB cut two bytes into a char.
        let body = format!("{}END", "€".repeat(30_000));
        std::fs::write(dir.path().join("big.txt"), &body).unwrap();

        let r = run_checks(dir.path(), &[argv(&["cat", "big.txt"])], LONG, &[], &[]).await;

        let tail = &r[0].output_tail;
        assert!(r[0].passed);
        assert!(tail.len() <= OUTPUT_TAIL_MAX);
        assert_eq!(tail.len(), OUTPUT_TAIL_MAX - 1);
        assert!(tail.ends_with("END"));
        assert!(tail.trim_end_matches("END").chars().all(|c| c == '€'));
    }

    #[test]
    fn tail_str_cuts_whole_chars_only() {
        assert_eq!(tail_str(b"abc", 8), "abc");
        assert_eq!(tail_str(b"abcdef", 3), "def");
        assert_eq!(tail_str("a€b".as_bytes(), 3), "b");
        assert_eq!(tail_str("a€b".as_bytes(), 4), "€b");
        assert_eq!(tail_str(b"ok \xff end", 64), "ok \u{fffd} end");
        assert!(tail_str(&[0xff; 10], 9).len() <= 9);
    }

    #[tokio::test]
    async fn missing_program_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let checks = [
            argv(&["pelhaim-no-such-program-anywhere"]),
            Vec::new(),
            argv(&["sh", "-c", "exit 0"]),
        ];

        let r = run_checks(dir.path(), &checks, LONG, &[], &[]).await;

        for failed in &r[..2] {
            assert!(!failed.passed && !failed.timed_out, "{failed:?}");
            assert_eq!(failed.exit, None);
            assert!(!failed.output_tail.is_empty());
        }
        assert!(
            r[0].output_tail
                .contains("pelhaim-no-such-program-anywhere")
        );
        assert!(r[2].passed);
    }

    #[test]
    fn the_train_environment_overrides_what_check_env_lets_through() {
        let scrubbed = vec![
            ("PATH".into(), "/usr/bin".into()),
            ("GH_TOKEN".into(), "real".into()),
            ("SSH_AUTH_SOCK".into(), "/tmp/agent".into()),
        ];
        let train: Vec<(String, Option<OsString>)> = vec![
            ("PATH".into(), Some("/shim:/usr/bin".into())),
            ("GH_TOKEN".into(), Some("blocked".into())),
            ("SSH_AUTH_SOCK".into(), None),
            ("GIT_CONFIG_COUNT".into(), Some("1".into())),
        ];
        let mut got = overlay(scrubbed, &train);
        got.sort();
        let want: Vec<(OsString, OsString)> = vec![
            ("GH_TOKEN".into(), "blocked".into()),
            ("GIT_CONFIG_COUNT".into(), "1".into()),
            ("PATH".into(), "/shim:/usr/bin".into()),
        ];
        assert_eq!(got, want);
    }
}
