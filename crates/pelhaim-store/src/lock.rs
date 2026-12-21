//! Review finding C (2026-12-21): one pelhaim per data folder. Two boards on one database
//! would each replay and write owner events, and one may upgrade the schema under the other.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

pub const LOCK_FILE: &str = "pelhaim.lock";

/// Held for as long as this value lives. The OS drops the lock when the process ends, so a
/// lock file left behind by a crash is stale and is taken over without asking.
#[derive(Debug)]
pub struct DataLock {
    _file: File,
    path: PathBuf,
}

impl DataLock {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[derive(Debug)]
pub enum LockError {
    Held { path: PathBuf, holder: String },
    Io(std::io::Error),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LockError::Held { path, holder } => write!(
                f,
                "another pelhaim ({holder}) is using this data folder ({}). Quit it first, or set \
                 PELHAIM_DATA_DIR to another folder",
                path.parent().unwrap_or(path).display()
            ),
            LockError::Io(e) => write!(f, "data folder lock: {e}"),
        }
    }
}

impl std::error::Error for LockError {}

pub fn lock_data_dir(dir: &Path) -> Result<DataLock, LockError> {
    crate::private_dir(dir).map_err(LockError::Io)?;
    let path = dir.join(LOCK_FILE);
    let mut o = OpenOptions::new();
    o.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
    let mut file = o.open(&path).map_err(LockError::Io)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let mut held = String::new();
            let _ = file.read_to_string(&mut held);
            let holder = match held.trim() {
                "" => "pid unknown".to_string(),
                pid => format!("pid {pid}"),
            };
            return Err(LockError::Held { path, holder });
        }
        Err(TryLockError::Error(e)) => return Err(LockError::Io(e)),
    }
    file.set_len(0).map_err(LockError::Io)?;
    file.seek(SeekFrom::Start(0)).map_err(LockError::Io)?;
    write!(file, "{}", std::process::id()).map_err(LockError::Io)?;
    file.flush().map_err(LockError::Io)?;
    Ok(DataLock { _file: file, path })
}
