/// SIGKILLs the process group it guards while the leader is unreaped; `kill_on_drop` alone
/// reaches only the leader. Clear `.0` once the leader is reaped, so a reused pid is never
/// signalled.
pub(crate) struct GroupGuard(pub(crate) Option<u32>);

impl GroupGuard {
    pub(crate) fn kill(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.0
            && let Ok(raw) = i32::try_from(pid)
            && let Some(pgid) = rustix::process::Pid::from_raw(raw)
        {
            let _ = rustix::process::kill_process_group(pgid, rustix::process::Signal::KILL);
        }
    }
}

impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.kill();
    }
}
