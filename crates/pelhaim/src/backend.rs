use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use pelhaim_board::UiAction;
use pelhaim_core::{Answer, Command, Input, Origin, Snapshot};
use pelhaim_gpu::UiBackend;
use pelhaim_remote::RemoteApi;

use crate::engine_task::EngineHandle;

const PAUSE_KEEP_AWAKE: chrono::TimeDelta = chrono::TimeDelta::hours(1);

/// The window's side of the engine. It runs on the UI thread, outside the runtime,
/// which `RemoteApi`'s blocking calls require.
pub struct Backend {
    handle: EngineHandle,
    rt: tokio::runtime::Handle,
    focused: Arc<AtomicBool>,
}

impl Backend {
    pub fn new(handle: EngineHandle, rt: tokio::runtime::Handle) -> Backend {
        Backend {
            handle,
            rt,
            focused: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Shared with the notifier, which posts only while this is false.
    pub fn focus_flag(&self) -> Arc<AtomicBool> {
        self.focused.clone()
    }

    fn command(&self, c: Command) {
        self.handle.send(Input::Command(c));
    }
}

impl UiBackend for Backend {
    fn snapshot(&self) -> Arc<Snapshot> {
        self.handle.snapshot()
    }

    fn perform(&self, a: UiAction) {
        let at = chrono::Utc::now();
        match a {
            UiAction::Command(c) => self.command(stamped(c, at)),
            UiAction::Answer(answer) => {
                let local = Answer {
                    origin: Origin::Local,
                    ..answer
                };
                match self.handle.answer(local) {
                    Ok(outcome) => tracing::debug!(?outcome, "local answer"),
                    Err(e) => tracing::warn!(error = %e, "local answer failed"),
                }
            }
            UiAction::Dismiss(alert) => {
                if let Err(e) = self.handle.dismiss(alert, Origin::Local) {
                    tracing::warn!(error = %e, "dismiss failed");
                }
            }
            UiAction::Reopen(alert) => self.command(Command::Reopen { alert, at }),
            UiAction::LogDecision { alert, project } => {
                self.command(Command::LogDecision { alert, project, at })
            }
            UiAction::ExportPending => self.command(Command::ExportPending),
            UiAction::PauseKeepAwake => self.command(Command::PauseKeepAwake {
                until: at + PAUSE_KEEP_AWAKE,
            }),
            UiAction::CopyToClipboard(text) => {
                if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
                    tracing::warn!(error = %e, "clipboard copy failed");
                }
            }
            UiAction::Reveal(p) => match p.to_str().and_then(reveal_target) {
                Some(dir) => reveal(&dir),
                None => tracing::debug!("reveal skipped: not an existing directory"),
            },
            UiAction::Redraw => {}
        }
    }

    fn set_focused(&self, focused: bool) {
        self.focused.store(focused, Ordering::Relaxed);
    }

    fn set_waker(&self, wake: Box<dyn Fn() + Send + Sync>) {
        let mut rx = self.handle.watch();
        self.rt.spawn(async move {
            while rx.changed().await.is_ok() {
                wake();
            }
        });
    }
}

/// The board stamps commands with its snapshot's `now`, which can lag; the engine and the
/// decision log get the time the owner acted.
fn stamped(c: Command, now: chrono::DateTime<chrono::Utc>) -> Command {
    match c {
        Command::Assign {
            session, target, ..
        } => Command::Assign {
            session,
            target,
            at: now,
        },
        Command::Dismiss { alert, .. } => Command::Dismiss { alert, at: now },
        Command::Reopen { alert, .. } => Command::Reopen { alert, at: now },
        Command::LogDecision { alert, project, .. } => Command::LogDecision {
            alert,
            project,
            at: now,
        },
        Command::PlanGoal { project, goal, .. } => Command::PlanGoal {
            project,
            goal,
            at: now,
        },
        Command::RevisePlan { plan, feedback, .. } => Command::RevisePlan {
            plan,
            feedback,
            at: now,
        },
        Command::EditPlan { plan, .. } => Command::EditPlan { plan, at: now },
        Command::LaunchOne {
            project,
            tool,
            prompt,
            estimate_secs,
            ..
        } => Command::LaunchOne {
            project,
            tool,
            prompt,
            estimate_secs,
            at: now,
        },
        Command::SendToTrain { train, text, .. } => Command::SendToTrain {
            train,
            text,
            at: now,
        },
        Command::Redirect { train, text, .. } => Command::Redirect {
            train,
            text,
            at: now,
        },
        Command::TakeOver { train, force, .. } => Command::TakeOver {
            train,
            force,
            at: now,
        },
        Command::StopTrain { train, .. } => Command::StopTrain { train, at: now },
        Command::RetryStation { station, .. } => Command::RetryStation { station, at: now },
        c @ (Command::ExportPending
        | Command::PauseKeepAwake { .. }
        | Command::OpenWorktree { .. }
        | Command::RetryJob { .. }
        | Command::CancelQueued { .. }) => c,
    }
}

/// Argv only, never a shell. macOS uses the absolute `open` for the same reason as caffeinate:
/// an earlier `open` on PATH must not stand in for the system one.
fn reveal(dir: &Path) {
    let mut cmd = if cfg!(target_os = "macos") {
        let mut c = std::process::Command::new("/usr/bin/open");
        c.arg("-R");
        c
    } else {
        std::process::Command::new("xdg-open")
    };
    match cmd.arg(dir).spawn() {
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
        Err(e) => tracing::warn!(error = %e, "reveal failed"),
    }
}

/// F38: the board emits `Reveal(cwd)` raw; only an existing directory is revealed, by its
/// canonical path, so a stale or crafted cwd never reaches `open -R` / `xdg-open`.
pub fn reveal_target(cwd: &str) -> Option<PathBuf> {
    let p = std::fs::canonicalize(cwd).ok()?;
    p.is_dir().then_some(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keep_awake::Holder;
    use crate::store_worker::StoreWorker;
    use pelhaim_core::Engine;
    use pelhaim_core::testkit::cfg;
    use pelhaim_store::Store;
    use std::time::{Duration, Instant};

    #[test]
    fn board_commands_are_restamped_with_the_real_time() {
        use pelhaim_core::testkit::ts;
        use pelhaim_core::{StationId, TrainId};
        let then = ts("2026-12-17T09:00:00Z");
        let now = ts("2026-12-17T09:00:07Z");
        assert_eq!(
            stamped(
                Command::PlanGoal {
                    project: "proj".into(),
                    goal: "Ship it".into(),
                    at: then,
                },
                now
            ),
            Command::PlanGoal {
                project: "proj".into(),
                goal: "Ship it".into(),
                at: now,
            }
        );
        assert_eq!(
            stamped(
                Command::TakeOver {
                    train: TrainId(3),
                    force: true,
                    at: then,
                },
                now
            ),
            Command::TakeOver {
                train: TrainId(3),
                force: true,
                at: now,
            }
        );
        assert_eq!(
            stamped(
                Command::RetryStation {
                    station: StationId(2),
                    at: then,
                },
                now
            ),
            Command::RetryStation {
                station: StationId(2),
                at: now,
            }
        );
        let open = Command::OpenWorktree { train: TrainId(3) };
        assert_eq!(stamped(open.clone(), now), open);
    }

    #[test]
    fn reveal_only_existing_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("f.txt");
        std::fs::write(&file, "x").unwrap();
        assert_eq!(reveal_target(file.to_str().unwrap()), None);
        assert_eq!(
            reveal_target(dir.path().join("missing").to_str().unwrap()),
            None
        );
        let got = reveal_target(dir.path().to_str().unwrap()).unwrap();
        assert_eq!(got, std::fs::canonicalize(dir.path()).unwrap());
        assert!(got.is_absolute());
    }

    #[test]
    fn pause_keep_awake_is_one_hour_and_waker_fires() {
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let store = Store::open(&dir.path().join("pelhaim.db")).unwrap();
        let (tx, rx) = crate::engine_task::input_channel();
        let worker = StoreWorker::spawn(store, dir.path().join("log.md"), Vec::new(), tx.clone());
        let engine = Engine::new(cfg(&["ethica"]), Default::default());
        let handle = EngineHandle::spawn(
            rt.handle(),
            engine,
            worker,
            Holder::new(None, std::process::id(), false),
            (tx, rx),
        );
        let b = Backend::new(handle, rt.handle().clone());
        let woken = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = woken.clone();
        b.set_waker(Box::new(move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst)
        }));

        let before = chrono::Utc::now();
        b.perform(UiAction::PauseKeepAwake);
        let deadline = Instant::now() + Duration::from_secs(5);
        let until = loop {
            if let Some(u) = b.snapshot().keep_awake.paused_until {
                break u;
            }
            assert!(Instant::now() < deadline, "pause never reached the engine");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!(until >= before + PAUSE_KEEP_AWAKE);
        assert!(until <= chrono::Utc::now() + PAUSE_KEEP_AWAKE);
        while !woken.load(std::sync::atomic::Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "waker never fired");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
