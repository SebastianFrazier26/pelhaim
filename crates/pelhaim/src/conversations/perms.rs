//! Review Focus 2: permissions are checked, not assumed. The tree is the owner's only (0700
//! folders, 0600 files); anything group- or world-accessible, or a symlink anywhere in it,
//! stops all saving.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PermError {
    TooOpen { path: PathBuf, mode: u32 },
    Symlink { path: PathBuf },
    InsideAgentHome { path: PathBuf },
    Io { path: PathBuf, kind: io::ErrorKind },
}

impl PermError {
    /// The Failure alert's text. It names a path under the data dir, so it is never logged.
    pub fn reason(&self) -> String {
        match self {
            PermError::TooOpen { path, .. } => {
                let p = path.display();
                format!(
                    "saving conversations stopped: {p} is readable by others \
                     (run chmod 700 {p} for folders, chmod 600 for files)"
                )
            }
            PermError::Symlink { path } => {
                format!(
                    "saving conversations stopped: {} is a symlink",
                    path.display()
                )
            }
            PermError::InsideAgentHome { path } => format!(
                "saving conversations stopped: {} is inside an agent home",
                path.display()
            ),
            PermError::Io { kind, .. } => format!("saving conversations stopped: {kind}"),
        }
    }

    /// For the log: no path.
    pub fn kind(&self) -> &'static str {
        match self {
            PermError::TooOpen { .. } => "too open",
            PermError::Symlink { .. } => "symlink",
            PermError::InsideAgentHome { .. } => "inside agent home",
            PermError::Io { .. } => "io",
        }
    }

    pub fn io(path: &Path, e: &io::Error) -> PermError {
        PermError::Io {
            path: path.to_path_buf(),
            kind: e.kind(),
        }
    }
}

#[cfg(unix)]
fn mode_of(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode_of(_meta: &std::fs::Metadata) -> u32 {
    0
}

/// `None` when `path` does not exist.
fn check(path: &Path) -> Result<Option<std::fs::Metadata>, PermError> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(PermError::io(path, &e)),
    };
    if meta.file_type().is_symlink() {
        return Err(PermError::Symlink {
            path: path.to_path_buf(),
        });
    }
    let mode = mode_of(&meta);
    if mode & 0o077 != 0 {
        return Err(PermError::TooOpen {
            path: path.to_path_buf(),
            mode,
        });
    }
    Ok(Some(meta))
}

/// Creates `<data_dir>/conversations` (0700) if missing, then checks it and everything in
/// it. The canonical root must not lie inside a Claude or Codex home, so a symlinked data
/// dir cannot point saving into one.
pub fn ensure_private_tree(root: &Path, homes: &[PathBuf]) -> Result<(), PermError> {
    // Checked before anything is created too: `is_inside` resolves the deepest existing
    // ancestor, so a symlinked data dir never gets a folder made inside an agent home.
    if homes.iter().any(|h| crate::config::is_inside(root, h)) {
        return Err(PermError::InsideAgentHome {
            path: root.to_path_buf(),
        });
    }
    if check(root)?.is_none() {
        pelhaim_store::private_dir(root).map_err(|e| PermError::io(root, &e))?;
    }
    if check(root)?.is_none_or(|m| !m.is_dir()) {
        return Err(PermError::Io {
            path: root.to_path_buf(),
            kind: io::ErrorKind::NotADirectory,
        });
    }
    let canonical = root.canonicalize().map_err(|e| PermError::io(root, &e))?;
    if homes
        .iter()
        .any(|h| crate::config::is_inside(&canonical, h))
    {
        return Err(PermError::InsideAgentHome { path: canonical });
    }
    for project in read_dir(root)? {
        let meta = check(&project)?;
        if meta.is_some_and(|m| m.is_dir()) {
            for file in read_dir(&project)? {
                check(&file)?;
            }
        }
    }
    Ok(())
}

fn read_dir(dir: &Path) -> Result<Vec<PathBuf>, PermError> {
    let entries = std::fs::read_dir(dir).map_err(|e| PermError::io(dir, &e))?;
    entries
        .map(|e| e.map(|e| e.path()).map_err(|e| PermError::io(dir, &e)))
        .collect()
}

/// A project folder: created 0700 when missing, checked either way.
pub fn ensure_dir(dir: &Path) -> Result<(), PermError> {
    if check(dir)?.is_none() {
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        match b.create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(PermError::io(dir, &e)),
        }
    }
    match check(dir)? {
        Some(m) if m.is_dir() => Ok(()),
        _ => Err(PermError::Io {
            path: dir.to_path_buf(),
            kind: io::ErrorKind::NotADirectory,
        }),
    }
}

#[cfg(unix)]
fn no_follow(o: &mut OpenOptions) {
    use std::os::unix::fs::OpenOptionsExt;
    o.custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32);
}

#[cfg(not(unix))]
fn no_follow(_o: &mut OpenOptions) {}

/// Opens a conversation file for appending: a new file is created 0600 with `create_new`, an
/// existing one is checked first; both never follow a symlink.
pub fn open_append(path: &Path) -> Result<File, PermError> {
    for _ in 0..2 {
        if check(path)?.is_some() {
            let mut o = OpenOptions::new();
            o.append(true);
            no_follow(&mut o);
            return o.open(path).map_err(|e| nofollow_error(path, &e));
        }
        let mut o = OpenOptions::new();
        o.append(true).create_new(true);
        no_follow(&mut o);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        match o.open(path) {
            Ok(f) => return Ok(f),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(nofollow_error(path, &e)),
        }
    }
    Err(PermError::Io {
        path: path.to_path_buf(),
        kind: io::ErrorKind::AlreadyExists,
    })
}

/// A checked file opened for reading and writing (the start-up repair truncates a torn line).
pub fn open_rw(path: &Path) -> Result<File, PermError> {
    check(path)?;
    let mut o = OpenOptions::new();
    o.read(true).write(true);
    no_follow(&mut o);
    o.open(path).map_err(|e| nofollow_error(path, &e))
}

/// A checked file opened read-only, never through a symlink (the train view and the reply
/// log's restore).
pub fn open_read(path: &Path) -> Result<File, PermError> {
    check(path)?;
    let mut o = OpenOptions::new();
    o.read(true);
    no_follow(&mut o);
    o.open(path).map_err(|e| nofollow_error(path, &e))
}

/// `O_NOFOLLOW` on a symlink fails with `ELOOP`: a symlink swapped in after the check.
fn nofollow_error(path: &Path, e: &io::Error) -> PermError {
    #[cfg(unix)]
    if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
        return PermError::Symlink {
            path: path.to_path_buf(),
        };
    }
    PermError::io(path, e)
}
