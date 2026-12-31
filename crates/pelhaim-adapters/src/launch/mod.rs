mod claude;
mod codex;
mod signal;

use std::path::PathBuf;
use std::time::Duration;

use pelhaim_core::SessionKey;

pub use claude::{ClaudeStreamParser, claude_argv, spawn_claude, write_mcp_config};
pub use codex::{CodexStreamParser, codex_argv, codex_resume_argv, spawn_codex};
pub use signal::{SIGNAL_SCHEMA, parse_signal};

pub struct CodexLaunch {
    pub bin: PathBuf,
    /// Where `spawn_codex` writes `SIGNAL_SCHEMA` for `--output-schema`.
    pub schema_dir: PathBuf,
    /// From `policy::codex_permission_args`, never assembled anywhere else.
    pub permission_args: Vec<String>,
    /// Set (`Some`) or removed (`None`) on top of pelhaim's environment: the owner's
    /// 2026-12-21 push block (`pelhaim::train_env`).
    pub env: TrainEnv,
}

pub type TrainEnv = Vec<(String, Option<std::ffi::OsString>)>;

pub(crate) fn apply_env(cmd: &mut tokio::process::Command, env: &TrainEnv) {
    for (k, v) in env {
        match v {
            Some(v) => cmd.env(k, v),
            None => cmd.env_remove(k),
        };
    }
}

pub struct ClaudeLaunch {
    pub bin: PathBuf,
    /// pelhaim's own executable, run by Claude as the `mcp-step` server.
    pub exe: PathBuf,
    pub mcp_dir: PathBuf,
    /// From `policy::claude_permission_args`, never assembled anywhere else.
    pub permission_args: Vec<String>,
    pub max_budget_usd: Option<f64>,
    pub env: TrainEnv,
}

pub const CLOSE_GRACE: Duration = Duration::from_secs(10);
pub const SIGINT_GRACE: Duration = Duration::from_secs(5);
pub const INTERRUPT_ACK_TIMEOUT: Duration = Duration::from_secs(5);
pub const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// How long each stop and shutdown rung waits (rulings 2026-11-25). Only tests change it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grace {
    /// After stdin is closed, before SIGINT.
    pub close: Duration,
    /// After SIGINT, before SIGKILL to the process group.
    pub sigint: Duration,
    /// For the interrupt's ack and the aborted turn's `result`, before the SIGINT fallback.
    pub interrupt_ack: Duration,
    /// After the process exits, for stdout lines still in the pipe; a grandchild that
    /// inherited stdout could otherwise hold the exit report back forever.
    pub drain: Duration,
}

impl Default for Grace {
    fn default() -> Self {
        Self {
            close: CLOSE_GRACE,
            sigint: SIGINT_GRACE,
            interrupt_ack: INTERRUPT_ACK_TIMEOUT,
            drain: DRAIN_GRACE,
        }
    }
}

/// A launched agent process. Dropping it kills the process group.
pub struct TrainHandle {
    inner: Inner,
}

// F34: one public API over a long-lived Claude process and Codex's process per turn.
enum Inner {
    Claude(claude::ClaudeHandle),
    Codex(codex::CodexHandle),
}

impl TrainHandle {
    /// Codex: runs `exec resume` with `text`, queued behind a running exec or resume.
    pub async fn send(&self, text: &str) -> std::io::Result<()> {
        match &self.inner {
            Inner::Claude(h) => h.send(text).await,
            Inner::Codex(h) => h.send(text).await,
        }
    }

    /// Codex: a no-op, `codex exec --json` emits no approval requests (S13); the caller logs it.
    pub async fn reply_permission(&self, request_id: &str, allow: bool) -> std::io::Result<()> {
        match &self.inner {
            Inner::Claude(h) => h.reply_permission(request_id, allow).await,
            Inner::Codex(_) => Ok(()),
        }
    }

    /// Closes stdin; Claude then exits 0 once its turn is over. Codex: drops queued sends
    /// and refuses new ones; a running process finishes its turn.
    pub async fn close(&self) {
        match &self.inner {
            Inner::Claude(h) => h.close().await,
            Inner::Codex(h) => h.close().await,
        }
    }

    /// S9: reports exactly one `OrchEvent::Stopped` for the aborted turn, never `TurnEnded`.
    /// A second call while one is pending is a no-op. Codex has no in-band interrupt: a
    /// running process gets SIGINT and queued sends are dropped.
    pub async fn interrupt(&self) {
        match &self.inner {
            Inner::Claude(h) => h.interrupt().await,
            Inner::Codex(h) => h.interrupt().await,
        }
    }

    /// Closes stdin (unless `force`), then SIGINT, then SIGKILL to the process group, each
    /// rung after its [`Grace`]; returns only once the process has been reaped.
    pub async fn shutdown(&self, force: bool) -> std::io::Result<Option<i32>> {
        match &self.inner {
            Inner::Claude(h) => h.shutdown(force).await,
            Inner::Codex(h) => h.shutdown(force).await,
        }
    }

    /// The exit is then reported by the orchestrator as `TakenOver`, not `Exited` (F12).
    pub fn mark_closing_for_takeover(&self) {
        match &self.inner {
            Inner::Claude(h) => h.set_takeover(true),
            Inner::Codex(h) => h.set_takeover(true),
        }
    }

    pub fn clear_closing_for_takeover(&self) {
        match &self.inner {
            Inner::Claude(h) => h.set_takeover(false),
            Inner::Codex(h) => h.set_takeover(false),
        }
    }

    pub fn session(&self) -> Option<SessionKey> {
        match &self.inner {
            Inner::Claude(h) => Some(h.session()),
            Inner::Codex(h) => h.session(),
        }
    }

    pub fn set_grace(&self, grace: Grace) {
        match &self.inner {
            Inner::Claude(h) => h.set_grace(grace),
            Inner::Codex(h) => h.set_grace(grace),
        }
    }

    /// Test hook (rulings 2026-11-25): the next `shutdown` fails without touching the
    /// process, so the orchestrator's clear-the-mark path can be exercised.
    #[doc(hidden)]
    pub fn fail_next_shutdown(&self) {
        match &self.inner {
            Inner::Claude(h) => h.fail_next_shutdown(),
            Inner::Codex(h) => h.fail_next_shutdown(),
        }
    }
}

#[derive(Clone, Copy)]
enum Sig {
    Int,
    Kill,
}

/// Signals `pid`, or with `group` the process group it leads. Callers hold the child
/// unreaped, so the pid (and the group id it gave its group) cannot have been reused.
fn send_signal(pid: u32, sig: Sig, group: bool) {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process, kill_process_group};
        let Some(pid) = i32::try_from(pid).ok().and_then(Pid::from_raw) else {
            return;
        };
        let sig = match sig {
            Sig::Int => Signal::INT,
            Sig::Kill => Signal::KILL,
        };
        let _ = if group {
            kill_process_group(pid, sig)
        } else {
            kill_process(pid, sig)
        };
    }
    #[cfg(not(unix))]
    let _ = (pid, sig, group);
}

#[cfg(all(test, unix))]
mod tests {
    use super::{Sig, send_signal};
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Child, Command, Stdio};

    /// A `sleep` in group `pgid` (0: its own) that dies of SIGINT even when the test
    /// runner inherited SIGINT ignored, as a background job does: that made the leader
    /// sleep out its 30 s (2026-12-31). `sh` may not reset a signal ignored on entry
    /// and `pre_exec` is unsafe, so perl resets it and says so before `exec`ing.
    fn sleep_in_group(pgid: i32) -> Child {
        let mut child = Command::new("perl")
            .args([
                "-e",
                r#"$SIG{INT} = "DEFAULT"; $| = 1; print "ready\n"; exec "sleep", "30""#,
            ])
            .stdout(Stdio::piped())
            .process_group(pgid)
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n");
        child
    }

    /// A leader and a second process in its group, both killable by SIGINT, so a
    /// SIGINT that wrongly reached the group would show.
    fn group() -> (Child, Child) {
        let leader = sleep_in_group(0);
        let other = sleep_in_group(i32::try_from(leader.id()).unwrap());
        (leader, other)
    }

    #[test]
    fn group_kill_reaches_the_whole_group() {
        let (mut leader, mut other) = group();
        send_signal(leader.id(), Sig::Kill, true);
        assert_eq!(leader.wait().unwrap().signal(), Some(9));
        assert_eq!(other.wait().unwrap().signal(), Some(9));
    }

    #[test]
    fn interrupt_reaches_the_leader_only() {
        let (mut leader, mut other) = group();
        send_signal(leader.id(), Sig::Int, false);
        assert_eq!(leader.wait().unwrap().signal(), Some(2));
        assert!(
            other.try_wait().unwrap().is_none(),
            "a leader-only signal left the group alone"
        );
        other.kill().unwrap();
        assert_eq!(other.wait().unwrap().signal(), Some(9));
    }
}
