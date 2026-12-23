//! M3b: review data read from git. Launched stations go through `Git::capture_review`; this
//! module holds the observed-session lookup (spec §8.1), which runs on request only.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pelhaim_adapters::observe::find_repo;
use pelhaim_core::Ts;
use pelhaim_core::review::{BranchScope, ReviewCommit};

use crate::env::Env;
use crate::git::observed_log;
use crate::orchestrator::resolve_bin;

/// Commits shown for one observed stop at most (proposal).
pub const OBSERVED_MAX: usize = crate::git::MAX_COMMITS;

/// The `git` an observed lookup runs: from the `PATH` of `env` only, never pelhaim's own.
pub fn git_bin(env: &dyn Env) -> PathBuf {
    resolve_bin("git", env)
}

/// Where an observed lookup runs, and on which branches. The session's `cwd` is used (its
/// checked-out branch, answer 8b) only when it lies in the line's project repository or one
/// of its worktrees; otherwise every local branch of the project path (the fallback). `None`
/// when the project has no usable path, or either directory is inside an agent's home
/// (`~/.claude`, `~/.codex`), which pelhaim never runs git in.
pub fn observed_target(
    project_path: Option<&Path>,
    cwd: Option<&Path>,
    agent_homes: &[PathBuf],
) -> Option<(PathBuf, BranchScope)> {
    let in_agent_home = |p: &Path| {
        let p = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
        agent_homes.iter().any(|h| {
            let h = h.canonicalize().unwrap_or_else(|_| h.clone());
            p.starts_with(h)
        })
    };
    let project = project_path.filter(|p| p.is_absolute() && !in_agent_home(p))?;
    let project_root = find_repo(project)?.root;
    if let Some(cwd) = cwd
        && !in_agent_home(cwd)
        && find_repo(cwd).is_some_and(|r| r.root == project_root)
    {
        return Some((cwd.to_path_buf(), BranchScope::Head));
    }
    Some((project.to_path_buf(), BranchScope::AllLocal))
}

/// Commits made during an observed stop, newest first: approximate, never attributed a diff.
pub async fn observed_commits(
    git_bin: &Path,
    dir: &Path,
    scope: BranchScope,
    from: Ts,
    to: Ts,
    limit: Duration,
) -> io::Result<Vec<ReviewCommit>> {
    observed_log(git_bin, dir, scope, from, to, OBSERVED_MAX, limit).await
}
