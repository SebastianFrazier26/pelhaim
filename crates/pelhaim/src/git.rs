use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};
use std::time::Duration;

use pelhaim_core::review::{
    BranchScope, ReviewCommit, ReviewFile, cap_diff, merge_diff, parse_log, parse_numstat,
    parse_status_count, parse_unified_diff,
};
use pelhaim_core::{AlertId, PrSpec, RefSnapshot, Ts, WorktreeReq};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use crate::group::{GroupGuard, limit_text};

const ERROR_LINE_MAX: usize = 200;

/// The name `moved` reports when the root's `git status --porcelain` changed.
pub const ROOT_WORKING_TREE: &str = "working tree";

const REMOTES: &str = "refs/remotes/";

pub struct Git {
    pub root: PathBuf,
    pub base_branch: String,
    pub branch_prefix: String,
    pub git_bin: PathBuf,
    pub gh_bin: PathBuf,
    pub limits: GitLimits,
    /// The project's `repo` from config, when set: origin must name it.
    pub repo: Option<String>,
}

/// Owner, 2026-12-21: a hung `git` or `gh` must not block its job until pelhaim quits. A
/// call that outlives its limit has its process group killed and fails like any other.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct GitLimits {
    pub push: Duration,
    /// Every other `git` call and `gh pr create`.
    pub other: Duration,
}

impl Default for GitLimits {
    fn default() -> Self {
        Self {
            push: Duration::from_secs(10 * 60),
            other: Duration::from_secs(2 * 60),
        }
    }
}

#[derive(Clone, PartialEq, Debug)]
pub enum WorktreeOutcome {
    Ready {
        path: PathBuf,
        refs: RefSnapshot,
    },
    Failed(String),
    Conflict {
        path: PathBuf,
        other: String,
        files: Vec<String>,
    },
}

/// Proof that the owner answered a GitApproval: only crate code can build one, so
/// `push_and_open` is unreachable from outside the orchestrator.
pub struct ApprovedPush {
    pub(crate) alert: AlertId,
}

enum Merged {
    Clean,
    Conflict { other: String, files: Vec<String> },
    Failed(String),
}

impl Git {
    pub async fn prepare(&self, req: &WorktreeReq, worktree_root: &Path) -> WorktreeOutcome {
        if let Err(why) = self.check_request(req) {
            return WorktreeOutcome::Failed(why);
        }
        if let Err(why) = self.check_root().await {
            return WorktreeOutcome::Failed(why);
        }
        match self.branch_exists(&req.branch).await {
            Ok(false) => {}
            Ok(true) => {
                return WorktreeOutcome::Failed(format!(
                    "branch {} already exists; pelhaim never reuses a branch",
                    req.branch
                ));
            }
            Err(why) => return WorktreeOutcome::Failed(why),
        }
        let path = worktree_root.join(&req.project).join(&req.path_leaf);
        // Checked here because `git worktree add` itself accepts an existing empty directory.
        if std::fs::symlink_metadata(&path).is_ok() {
            return WorktreeOutcome::Failed(format!(
                "worktree path {} already exists; pelhaim never reuses a path",
                path.display()
            ));
        }
        if let Some(parent) = path.parent()
            && let Err(e) = std::fs::create_dir_all(parent)
        {
            return WorktreeOutcome::Failed(format!("creating {}: {e}", parent.display()));
        }
        let add = [
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("-b"),
            OsStr::new(&req.branch),
            path.as_os_str(),
            OsStr::new(&req.base),
        ];
        if let Err(why) = self.git_ok(&self.root, add, "git worktree add").await {
            return WorktreeOutcome::Failed(why);
        }
        match self.merge_all(&path, &req.merge).await {
            Merged::Clean => match self.snapshot().await {
                Ok(refs) => WorktreeOutcome::Ready { path, refs },
                Err(e) => self.abandon(&path, e.to_string()).await,
            },
            Merged::Conflict { other, files } => WorktreeOutcome::Conflict { path, other, files },
            Merged::Failed(why) => self.abandon(&path, why).await,
        }
    }

    /// A worktree this call just made is removed (never forced) on failure, so the
    /// engine's "no worktree" retry with the next train number holds. Its branch stays.
    async fn abandon(&self, path: &Path, why: String) -> WorktreeOutcome {
        if let Err(e) = self.remove_worktree(path).await {
            tracing::warn!(path = %path.display(), "leaving worktree after failed prepare: {e}");
        }
        WorktreeOutcome::Failed(why)
    }

    pub async fn retry_merge(&self, req: &WorktreeReq, path: &Path) -> WorktreeOutcome {
        if let Err(why) = self.check_request(req) {
            return WorktreeOutcome::Failed(why);
        }
        if let Err(why) = self.check_own_worktree(path, &req.branch).await {
            return WorktreeOutcome::Failed(why);
        }
        // Only someone else's merge can be in progress here (ours always abort), and
        // aborting it would throw away their resolution.
        if self.merge_in_progress(path).await {
            return WorktreeOutcome::Failed(format!(
                "a merge is in progress in {}; finish or abort it, then retry",
                path.display()
            ));
        }
        match self.merge_all(path, &req.merge).await {
            Merged::Clean => match self.snapshot().await {
                Ok(refs) => WorktreeOutcome::Ready {
                    path: path.to_path_buf(),
                    refs,
                },
                Err(e) => WorktreeOutcome::Failed(e.to_string()),
            },
            Merged::Conflict { other, files } => WorktreeOutcome::Conflict {
                path: path.to_path_buf(),
                other,
                files,
            },
            Merged::Failed(why) => WorktreeOutcome::Failed(why),
        }
    }

    /// Remote-tracking refs are left out (owner, 2026-12-21): an approved push moves them
    /// while another station runs, which is no violation.
    pub async fn snapshot(&self) -> io::Result<RefSnapshot> {
        let base = format!("refs/heads/{}", self.base_branch);
        let listed = self
            .git_ok(
                &self.root,
                ["for-each-ref", "--format=%(refname) %(objectname)", &base],
                "git for-each-ref",
            )
            .await
            .map_err(io::Error::other)?;
        let refs = listed
            .lines()
            .filter_map(|l| l.split_once(' '))
            .filter(|(name, _)| *name == base)
            .map(|(name, sha)| (name.to_string(), sha.to_string()))
            .collect();
        // `--no-optional-locks`: a status refresh must not take the index lock from
        // under the owner's own git commands in the root.
        let status = self
            .git_ok(
                &self.root,
                ["--no-optional-locks", "status", "--porcelain"],
                "git status",
            )
            .await
            .map_err(io::Error::other)?;
        let root_status = Sha256::digest(status.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        Ok(RefSnapshot { refs, root_status })
    }

    pub async fn moved(&self, before: &RefSnapshot) -> io::Result<Vec<String>> {
        let now = self.snapshot().await?;
        // A snapshot stored before 2026-12-21 still lists remote-tracking refs.
        let names: BTreeSet<&String> = before
            .refs
            .keys()
            .chain(now.refs.keys())
            .filter(|n| !n.starts_with(REMOTES))
            .collect();
        let mut moved: Vec<String> = names
            .into_iter()
            .filter(|n| before.refs.get(*n) != now.refs.get(*n))
            .cloned()
            .collect();
        if before.root_status != now.root_status {
            moved.push(ROOT_WORKING_TREE.to_string());
        }
        Ok(moved)
    }

    pub async fn fill_pr(&self, pr: &mut PrSpec) -> io::Result<()> {
        for r in [&pr.base, &pr.branch] {
            if !plain_ref(r) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{r:?} is not a usable ref name"),
                ));
            }
        }
        pr.head = self.head_of(&pr.branch).await?;
        // No origin yet is reported by the push itself, before anything is sent; a
        // destination that is not the pull request's repository fails the fill.
        pr.push_url = match self.origin_url().await.map_err(io::Error::other)? {
            Some(_) => {
                self.checked_destination()
                    .await
                    .map_err(io::Error::other)?
                    .1
            }
            None => String::new(),
        };
        // The log and diffstat are of the recorded commit, so they show exactly what a push
        // of `head` would send even if the branch moves meanwhile.
        let range = format!("{}..{}", pr.base, pr.head);
        let log = self
            .git_ok(
                &self.root,
                [
                    "log",
                    "--no-color",
                    "--no-textconv",
                    "--no-ext-diff",
                    "--format=%h %s",
                    &range,
                ],
                "git log",
            )
            .await
            .map_err(io::Error::other)?;
        pr.commits = log
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect();
        pr.diffstat = self
            .stat(&self.root, &format!("{}...{}", pr.base, pr.head))
            .await?;
        Ok(())
    }

    /// `HOST/OWNER/REPO` from `origin`'s push URL as written in the config (before any
    /// `insteadOf` rewriting), for `gh pr create --repo`. When the project's config pins a
    /// `repo`, origin must name it (re-review 2026-12-21: a train could re-point origin at
    /// another repository and have the owner's code pushed there).
    async fn origin_repo(&self) -> Result<String, String> {
        let Some(url) = self.origin_url().await? else {
            return Err("gh pr create: the repository has no origin remote".into());
        };
        let repo = repo_of_url(&url).ok_or_else(|| {
            format!("gh pr create: origin {url:?} does not name a HOST/OWNER/REPO repository")
        })?;
        if let Some(pinned) = &self.repo
            && !names_repo(&repo, pinned)
        {
            return Err(format!(
                "git push: origin names {repo}, but the project's config pins the repository {pinned}"
            ));
        }
        Ok(repo)
    }

    /// One value or none: `git config --get` reads the last of several and `git push` uses
    /// them all (re-review 2026-12-21), so more than one is refused.
    async fn origin_url(&self) -> Result<Option<String>, String> {
        for key in ["remote.origin.pushurl", "remote.origin.url"] {
            let out = self
                .git(&self.root, ["config", "--get-all", key])
                .await
                .map_err(|e| format!("git config: {e}"))?;
            match out.status.code() {
                Some(0) => {}
                Some(1) => continue,
                _ => return Err(format!("git config: {}", failure_line(&out))),
            }
            let values: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            match values.as_slice() {
                [] => continue,
                [one] => return Ok(Some(one.clone())),
                _ => {
                    return Err(format!(
                        "git push: {key} has {} values and a push would go to every one; \
                         keep one (git config --unset-all {key}, then set it)",
                        values.len()
                    ));
                }
            }
        }
        Ok(None)
    }

    /// Re-review 2026-12-21: the push must go to the repository the pull request is opened
    /// on, never somewhere a rewrite sends it (a local repository's `post-receive` hook would
    /// run in pelhaim's environment). Every resolved push URL is checked, and there must be
    /// exactly one. It passes when it names that repository, or when it differs from the
    /// configured URL only through a `url.*.insteadOf` / `pushInsteadOf` rewrite, which can
    /// then only be the owner's own: one the repository config sets refuses every git call
    /// (`guard_args`). The owner's rewrite is what lets a test rig push to a local bare
    /// repository.
    async fn checked_destination(&self) -> Result<(String, String), String> {
        let repo = self.origin_repo().await?;
        let raw = self.origin_url().await?.unwrap_or_default();
        let dests = self.push_destinations().await?;
        let [dest] = dests.as_slice() else {
            return Err(format!(
                "git push: origin pushes to {} places ({}); keep one",
                dests.len(),
                dests.join(", ")
            ));
        };
        let named = repo_of_url(dest).as_deref() == Some(repo.as_str());
        if named || *dest != redact_userinfo(&raw) {
            Ok((repo, dest.clone()))
        } else {
            Err(format!(
                "git push: origin pushes to {dest}, which is not the pull request's repository {repo}"
            ))
        }
    }

    /// Every URL `git push origin` would push to, after git's own `insteadOf` /
    /// `pushInsteadOf` rewriting, with any `user:token@` masked.
    async fn push_destinations(&self) -> Result<Vec<String>, String> {
        let out = self
            .git_ok(
                &self.root,
                ["remote", "get-url", "--push", "--all", "origin"],
                "git remote get-url",
            )
            .await?;
        Ok(out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(redact_userinfo)
            .collect())
    }

    /// The repository's explicit `remote.<name>.pushurl` values (none when unset).
    pub async fn push_urls(&self) -> Vec<String> {
        self.git_ok(
            &self.root,
            ["config", "--get-regexp", r"^remote\..*\.pushurl$"],
            "git config",
        )
        .await
        .map(|out| {
            out.lines()
                .filter_map(|l| l.split_once(' ').map(|(_, v)| v.trim().to_string()))
                .filter(|v| !v.is_empty())
                .collect()
        })
        .unwrap_or_default()
    }

    async fn head_of(&self, branch: &str) -> io::Result<String> {
        let full = format!("refs/heads/{branch}^{{commit}}");
        let out = self
            .git_ok(
                &self.root,
                ["rev-parse", "--verify", "-q", &full],
                "git rev-parse",
            )
            .await
            .map_err(io::Error::other)?;
        let sha = out.trim().to_string();
        if sha.len() < 40 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other(format!("no commit for branch {branch}")));
        }
        Ok(sha)
    }

    pub async fn diffstat(&self, worktree: &Path, base: &str) -> io::Result<String> {
        if !plain_ref(base) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{base:?} is not a usable ref name"),
            ));
        }
        self.stat(worktree, &format!("{base}...HEAD")).await
    }

    async fn stat(&self, dir: &Path, range: &str) -> io::Result<String> {
        let out = self
            .git_ok(
                dir,
                [
                    "diff",
                    "--no-color",
                    "--no-textconv",
                    "--no-ext-diff",
                    "--stat",
                    range,
                ],
                "git diff",
            )
            .await
            .map_err(io::Error::other)?;
        Ok(out
            .lines()
            .map(str::trim)
            .rfind(|l| !l.is_empty())
            .unwrap_or_default()
            .to_string())
    }

    /// Stops at the first failure, leaving later PRs unpushed; nothing here retries.
    pub async fn push_and_open(
        &self,
        approval: &ApprovedPush,
        prs: &[PrSpec],
    ) -> Result<Vec<String>, String> {
        tracing::info!(alert = %approval.alert.0, prs = prs.len(), "approved push");
        // A refused repository setting is named before anything else reads the config.
        self.repo_commands(&self.root)
            .await
            .map_err(|e| format!("git push: {e}"))?;
        let repo = self.origin_repo().await?;
        let mut urls = Vec::with_capacity(prs.len());
        for pr in prs {
            self.check_branch(&pr.branch)
                .map_err(|why| format!("git push: {why}"))?;
            if !plain_ref(&pr.base) {
                return Err(format!(
                    "gh pr create: {:?} is not a usable base branch",
                    pr.base
                ));
            }
            // Review finding D (2026-12-21): only the commit the owner reviewed is pushed. A
            // branch that moved since is refused; the engine fills the details again.
            let now = self
                .head_of(&pr.branch)
                .await
                .map_err(|e| format!("git push: {e}"))?;
            if pr.head.is_empty() || now != pr.head {
                return Err(format!(
                    "git push: {} moved since you reviewed it ({} -> {}); review it again",
                    pr.branch,
                    short(&pr.head),
                    short(&now)
                ));
            }
            // Re-review 2026-12-21: a train can rewrite `remote.origin.url` / `pushurl` in the
            // shared config, so the destination is read again here, just before the push.
            let (_, dest) = self.checked_destination().await?;
            if dest != pr.push_url {
                return Err(format!(
                    "git push: origin now pushes to {dest}, not {} as you reviewed; review it again",
                    if pr.push_url.is_empty() {
                        "(unknown)"
                    } else {
                        &pr.push_url
                    }
                ));
            }
            // A bare `<branch>` refspec can be remapped by `remote.origin.push`; spelling out
            // the destination keeps the push off every ref but the train's own.
            let refspec = format!("{}:refs/heads/{}", pr.head, pr.branch);
            let repo_guards = self
                .repo_commands(&self.root)
                .await
                .map_err(|e| format!("git push: {e}"))?;
            let mut push = child(&self.git_bin);
            push.args(GUARDS)
                .args(repo_guards)
                .arg("-C")
                .arg(&self.root)
                // Re-review 2026-12-21: a repository-set `push.followTags` would also publish
                // the train's annotated tags; only the reviewed branch commit goes.
                .args([
                    "push",
                    "--no-follow-tags",
                    "--no-recurse-submodules",
                    "origin",
                    &refspec,
                ]);
            let out = output_within(push, self.limits.push, None)
                .await
                .map_err(|e| format!("git push: {e}"))?;
            if !out.status.success() {
                return Err(format!("git push: {}", failure_line(&out)));
            }
            // `-u` cannot follow a commit refspec, so the upstream is set after the push; the
            // push itself already happened, so a failure here is only logged.
            let upstream = format!("origin/{}", pr.branch);
            if let Err(e) = self
                .git_ok(
                    &self.root,
                    ["branch", "--set-upstream-to", &upstream, &pr.branch],
                    "git branch --set-upstream-to",
                )
                .await
            {
                tracing::warn!(error = %e, "setting the upstream after an approved push failed");
            }

            let mut gh = child(&self.gh_bin);
            // Review finding G (2026-12-21): the PR goes to the repository `origin` names, never
            // one gh would pick from other remotes, and every value is `--flag=value` so a
            // title starting with `-` stays a value.
            gh.current_dir(&self.root)
                .env("GH_PROMPT_DISABLED", "1")
                .args(["pr", "create"])
                .arg(format!("--repo={repo}"))
                .arg(format!("--base={}", pr.base))
                .arg(format!("--head={}", pr.branch))
                .arg(format!("--title={}", pr.title))
                .arg("--body-file=-");
            let out = output_within(gh, self.limits.other, Some(pr.body.as_bytes()))
                .await
                .map_err(|e| format!("gh pr create: {e}"))?;
            // Re-review 2026-12-21: a branch whose PR is already open (an earlier
            // request_push, or the first PR of a stack whose second failed) is only pushed.
            if !out.status.success() {
                match existing_pr(&out) {
                    Some(url) => {
                        urls.push(url);
                        continue;
                    }
                    None => return Err(format!("gh pr create: {}", failure_line(&out))),
                }
            }
            let stdout = String::from_utf8_lossy(&out.stdout);
            match stdout.lines().map(str::trim).rfind(|l| !l.is_empty()) {
                Some(url) if url.starts_with("https://") || url.starts_with("http://") => {
                    urls.push(url.to_string());
                }
                _ => return Err("gh pr create: no pull request URL in its output".to_string()),
            }
        }
        Ok(urls)
    }

    pub async fn remove_worktree(&self, path: &Path) -> io::Result<()> {
        self.git_ok(
            &self.root,
            [
                OsStr::new("worktree"),
                OsStr::new("remove"),
                path.as_os_str(),
            ],
            "git worktree remove",
        )
        .await
        .map(drop)
        .map_err(io::Error::other)
    }

    fn check_branch(&self, branch: &str) -> Result<(), String> {
        if branch == self.base_branch {
            return Err(format!(
                "branch {branch} is the base branch; pelhaim never works on it"
            ));
        }
        if !branch.starts_with(&self.branch_prefix) || branch.len() == self.branch_prefix.len() {
            return Err(format!(
                "branch {branch} lacks the prefix {}",
                self.branch_prefix
            ));
        }
        if !plain_ref(branch) {
            return Err(format!("{branch:?} is not a usable branch name"));
        }
        Ok(())
    }

    fn check_request(&self, req: &WorktreeReq) -> Result<(), String> {
        self.check_branch(&req.branch)?;
        for r in std::iter::once(&req.base).chain(&req.merge) {
            if !plain_ref(r) {
                return Err(format!("{r:?} is not a usable ref name"));
            }
        }
        for name in [&req.project, &req.path_leaf] {
            if !plain_name(name) {
                return Err(format!("{name:?} is not a plain directory name"));
            }
        }
        Ok(())
    }

    async fn check_root(&self) -> Result<(), String> {
        let inside = self
            .git_ok(
                &self.root,
                ["rev-parse", "--is-inside-work-tree"],
                "git rev-parse",
            )
            .await
            .map_err(|why| format!("{} is not a git work tree ({why})", self.root.display()))?;
        if inside.trim() == "true" {
            Ok(())
        } else {
            Err(format!("{} is not a git work tree", self.root.display()))
        }
    }

    async fn branch_exists(&self, branch: &str) -> Result<bool, String> {
        let full = format!("refs/heads/{branch}");
        let out = self
            .git(&self.root, ["show-ref", "--verify", "--quiet", &full])
            .await
            .map_err(|e| format!("git show-ref: {e}"))?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(format!("git show-ref: {}", failure_line(&out))),
        }
    }

    async fn check_own_worktree(&self, path: &Path, branch: &str) -> Result<(), String> {
        let not_ours = || {
            format!(
                "{} is not this project's worktree for {branch}",
                path.display()
            )
        };
        let head = self
            .git_ok(
                path,
                ["symbolic-ref", "--short", "-q", "HEAD"],
                "git symbolic-ref",
            )
            .await
            .map_err(|_| not_ours())?;
        let common = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
        let theirs = self.git_ok(path, common, "git rev-parse").await;
        let ours = self.git_ok(&self.root, common, "git rev-parse").await?;
        let same = theirs.is_ok_and(|t| {
            let canon = |s: &str| std::fs::canonicalize(s.trim()).ok();
            canon(&t).is_some() && canon(&t) == canon(&ours)
        });
        if head.trim() == branch && same {
            Ok(())
        } else {
            Err(not_ours())
        }
    }

    async fn merge_in_progress(&self, dir: &Path) -> bool {
        self.git(dir, ["rev-parse", "-q", "--verify", "MERGE_HEAD"])
            .await
            .is_ok_and(|o| o.status.success())
    }

    async fn merge_all(&self, dir: &Path, merges: &[String]) -> Merged {
        for other in merges {
            let out = match self
                .git(dir, ["merge", "--no-ff", "--no-edit", other.as_str()])
                .await
            {
                Ok(out) => out,
                Err(e) => return Merged::Failed(format!("git merge: {e}")),
            };
            if out.status.success() {
                continue;
            }
            let files = self
                .git_ok(
                    dir,
                    ["diff", "--name-only", "-z", "--diff-filter=U"],
                    "git diff",
                )
                .await
                .map(|s| {
                    s.split('\0')
                        .filter(|f| !f.is_empty())
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            if self.merge_in_progress(dir).await
                && let Err(why) = self
                    .git_ok(dir, ["merge", "--abort"], "git merge --abort")
                    .await
            {
                return Merged::Failed(why);
            }
            if files.is_empty() {
                return Merged::Failed(format!("git merge {other}: {}", failure_line(&out)));
            }
            return Merged::Conflict {
                other: other.clone(),
                files,
            };
        }
        Merged::Clean
    }

    async fn git<I, S>(&self, dir: &Path, args: I) -> io::Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.git_in(dir, args, None).await
    }

    async fn git_in<I, S>(&self, dir: &Path, args: I, input: Option<&[u8]>) -> io::Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let drivers = self.repo_commands(dir).await?;
        let mut c = child(&self.git_bin);
        c.args(GUARDS).args(drivers).arg("-C").arg(dir).args(args);
        output_within(c, self.limits.other, input).await
    }

    /// The `-c` overrides for `dir`'s repository config (see `guard_args`).
    async fn repo_commands(&self, dir: &Path) -> io::Result<Vec<String>> {
        repo_commands(&self.git_bin, dir, self.limits.other).await
    }

    /// M3b: what a station's branch did since `base`, read-only (see `read_only`). The diff
    /// is read only up to `max_diff` plus `DIFF_MARGIN`; past that the child is killed and
    /// the review is marked cut.
    pub async fn capture_review(
        &self,
        worktree: &Path,
        base: &str,
        max_diff: usize,
    ) -> io::Result<Capture> {
        if !plain_ref(base) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing base {base:?}"),
            ));
        }
        let limit = self.limits.other;
        let drivers = repo_commands(&self.git_bin, worktree, limit).await?;
        let run = |args: &[&str]| {
            let mut c = read_only(&self.git_bin, worktree, &drivers);
            c.args(args);
            c
        };
        let range3 = format!("{base}...HEAD");
        let range2 = format!("{base}..HEAD");
        let head = String::from_utf8_lossy(&checked(run(&["rev-parse", "HEAD"]), limit).await?)
            .trim()
            .to_string();
        let numstat = checked(
            run(&[&DIFF_ARGS[..], &["--numstat", "-z", &range3]].concat()),
            limit,
        )
        .await?;
        let (raw, over) = read_capped(
            run(&[&DIFF_ARGS[..], &["-U3", &range3]].concat()),
            limit,
            max_diff.saturating_add(DIFF_MARGIN),
        )
        .await?;
        let (kept, cut) = cap_diff(&raw, max_diff);
        let max_count = format!("--max-count={MAX_COMMITS}");
        let log = checked(
            run(&[
                "log",
                "--no-color",
                "--no-show-signature",
                LOG_FORMAT,
                &max_count,
                &range2,
            ]),
            limit,
        )
        .await?;
        // Review fix (2026-12-23): only a count, so a failed or slow status never fails the
        // capture; `None` says "not known" rather than "clean".
        let status = checked(
            run(&["status", "--porcelain", "-z", "--ignore-submodules=all"]),
            limit,
        )
        .await
        .ok();
        Ok(Capture {
            head,
            files: merge_diff(parse_numstat(&numstat), parse_unified_diff(kept)),
            commits: parse_log(&log),
            uncommitted: status.as_deref().map(parse_status_count),
            truncated: over || cut,
        })
    }

    /// Stdout on success, else `"<what>: <first error line>"`.
    async fn git_ok<I, S>(&self, dir: &Path, args: I, what: &str) -> Result<String, String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self
            .git(dir, args)
            .await
            .map_err(|e| format!("{what}: {e}"))?;
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).into_owned())
        } else {
            Err(format!("{what}: {}", failure_line(&out)))
        }
    }
}

/// The `-c` overrides for `dir`'s repository config (see `guard_args`).
async fn repo_commands(git_bin: &Path, dir: &Path, limit: Duration) -> io::Result<Vec<String>> {
    let mut c = child(git_bin);
    c.args(GUARDS).arg("-C").arg(dir).args([
        "config",
        "--show-scope",
        "-z",
        "--get-regexp",
        GUARDED_KEYS,
    ]);
    let out = output_within(c, limit, None).await?;
    // Exit 1 is "no such key"; anything else (not a repository yet) leaves nothing to undo.
    if !out.status.success() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut entries = Vec::new();
    let mut parts = text.split('\0');
    while let (Some(scope), Some(kv)) = (parts.next(), parts.next()) {
        let (key, value) = kv.split_once('\n').unwrap_or((kv, ""));
        entries.push(ConfigEntry {
            scope: scope.to_string(),
            key: key.to_string(),
            value: value.to_string(),
        });
    }
    guard_args(&entries).map_err(io::Error::other)
}

/// What `Git::capture_review` read.
#[derive(Clone, PartialEq, Debug)]
pub struct Capture {
    pub head: String,
    pub files: Vec<ReviewFile>,
    pub commits: Vec<ReviewCommit>,
    pub uncommitted: Option<u32>,
    pub truncated: bool,
}

/// Commits a review lists at most, newest first (proposal), launched or observed.
pub const MAX_COMMITS: usize = 200;

/// Read past `max_diff` before the diff child is stopped, so its last line can finish.
pub const DIFF_MARGIN: usize = 64 * 1024;

/// Explicit prefixes: the owner's `diff.noprefix` / `diff.mnemonicPrefix` would change them.
const DIFF_ARGS: [&str; 6] = [
    "diff",
    "--no-color",
    "--no-textconv",
    "--no-ext-diff",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

const LOG_FORMAT: &str = "--format=%H%x00%h%x00%an%x00%cI%x00%s";

/// A git call that never writes: `GIT_OPTIONAL_LOCKS=0` keeps `status` from refreshing the
/// index, and the guards and the repository's command-key overrides keep its hooks, drivers
/// and gpg program from running.
fn read_only(git_bin: &Path, dir: &Path, drivers: &[String]) -> Command {
    let mut c = child(git_bin);
    c.env("GIT_OPTIONAL_LOCKS", "0")
        .arg("--no-pager")
        .args(GUARDS)
        .args(drivers)
        .arg("-C")
        .arg(dir);
    c
}

/// Stdout of a successful call, else an error naming git's first line.
async fn checked(cmd: Command, limit: Duration) -> io::Result<Vec<u8>> {
    let out = output_within(cmd, limit, None).await?;
    if out.status.success() {
        Ok(out.stdout)
    } else {
        Err(io::Error::other(failure_line(&out)))
    }
}

/// Stdout up to a little over `cap` bytes; `true` when the child had more and was killed for
/// it. Stderr is drained beside it so a chatty child cannot block on a full pipe.
async fn read_capped(mut cmd: Command, limit: Duration, cap: usize) -> io::Result<(Vec<u8>, bool)> {
    let mut running = cmd.spawn()?;
    let pid = running.id();
    let mut stdout = running
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no stdout"))?;
    let stderr = running.stderr.take();
    let mut group = GroupGuard(pid);
    let work = async {
        let out = async {
            let mut buf = Vec::new();
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let n = stdout.read(&mut chunk).await?;
                if n == 0 {
                    return io::Result::Ok((buf, false));
                }
                buf.extend_from_slice(&chunk[..n]);
                if buf.len() > cap {
                    let mut stop = GroupGuard(pid);
                    stop.kill();
                    stop.0 = None;
                    return Ok((buf, true));
                }
            }
        };
        let err = async {
            let mut kept = Vec::new();
            if let Some(mut e) = stderr {
                let _ = (&mut e).take(16 * 1024).read_to_end(&mut kept).await;
                let _ = tokio::io::copy(&mut e, &mut tokio::io::sink()).await;
            }
            kept
        };
        let (out, err) = tokio::join!(out, err);
        let status = running.wait().await?;
        let (buf, over) = out?;
        if over || status.success() {
            Ok((buf, over))
        } else {
            let line = first_line(&err);
            Err(io::Error::other(if line.is_empty() {
                status.to_string()
            } else {
                line
            }))
        }
    };
    match tokio::time::timeout(limit, work).await {
        Ok(r) => {
            group.0 = None;
            r
        }
        Err(_) => {
            group.kill();
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out after {}", limit_text(limit)),
            ))
        }
    }
}

/// Spec §8.1: commits whose committer time lies in `from..=to`, newest first, at most
/// `limit`, from `HEAD` of `dir` or from every local branch. Read-only, like `capture_review`,
/// plus `--no-show-signature`, so a repository's `log.showSignature` runs no gpg program.
#[allow(clippy::too_many_arguments)]
pub async fn observed_log(
    git_bin: &Path,
    dir: &Path,
    scope: BranchScope,
    from: Ts,
    to: Ts,
    max: usize,
    limit: Duration,
) -> io::Result<Vec<ReviewCommit>> {
    let drivers = repo_commands(git_bin, dir, limit).await?;
    let mut c = read_only(git_bin, dir, &drivers);
    c.args([
        "log",
        "--no-color",
        "--no-show-signature",
        "--no-textconv",
        "--no-ext-diff",
        "--date=iso-strict",
        LOG_FORMAT,
    ])
    .arg(format!("--since={}", from.to_rfc3339()))
    .arg(format!("--until={}", to.to_rfc3339()))
    .arg(format!("--max-count={max}"))
    .arg(match scope {
        BranchScope::Head => "HEAD",
        BranchScope::AllLocal => "--branches",
    });
    Ok(parse_log(&checked(c, limit).await?))
}

/// Re-review 2026-12-21: no hook or fsmonitor command a train could configure runs inside
/// pelhaim's own git calls, the approved push's pre-push hook included.
const GUARDS: [&str; 4] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
];

/// Keys whose value git runs as a command, or that let a transport run one.
const GUARDED_KEYS: &str = r"^(merge\..+\.driver|filter\..+\.(clean|smudge|process)|core\.sshcommand|core\.gitproxy|core\.askpass|credential\..*helper|remote\..+\.(receivepack|uploadpack|vcs)|protocol\.(.+\.)?allow|gpg\.(.+\.)?program|gpg\.ssh\.defaultkeycommand|core\.alternaterefscommand|url\..+\.(insteadof|pushinsteadof))$";

/// Set by the program for a command-valued key when only the repository sets it.
const DEFAULT_PROGRAMS: [(&str, &str); 5] = [
    ("core.sshcommand", "ssh"),
    ("gpg.program", "gpg"),
    ("gpg.openpgp.program", "gpg"),
    ("gpg.x509.program", "gpgsm"),
    ("gpg.ssh.program", "ssh-keygen"),
];

#[derive(Clone, Debug)]
struct ConfigEntry {
    scope: String,
    key: String,
    value: String,
}

/// Re-review 2026-12-21: a train can write the repository's own config (`.git/config` is shared
/// by every worktree, and `config.worktree`), and pelhaim's git runs with pelhaim's environment
/// and credentials. So whatever the `local` or `worktree` scope sets among `GUARDED_KEYS` is
/// undone by command-scope `-c` entries, which git reads last:
/// - merge drivers and filters are emptied (the file becomes a conflict, or stays as stored);
/// - `core.sshCommand` and the gpg programs get the owner's own (global or system) value, else
///   git's default;
/// - every credential-helper key the repository sets is reset, then the owner's own helper
///   entries (global, system, command) are set again in their order;
/// - keys with no safe stand-in (`core.gitProxy`, which matches first-wins; `core.askPass`;
///   `remote.*.receivepack` / `uploadpack` / `vcs`; `protocol.*allow`;
///   `gpg.ssh.defaultKeyCommand`; `core.alternateRefsCommand`; and `url.*.insteadOf` /
///   `pushInsteadOf`, which could send the approved push to a local repository whose hooks
///   run in pelhaim's environment) refuse the call, naming the key.
///
/// The owner's global and system settings are left as they are (git-lfs filters included).
fn guard_args(entries: &[ConfigEntry]) -> Result<Vec<String>, String> {
    let repo = |e: &&ConfigEntry| e.scope == "local" || e.scope == "worktree";
    let owner = |key: &str| {
        entries
            .iter()
            .filter(move |e| e.key == key && !(e.scope == "local" || e.scope == "worktree"))
            .map(|e| e.value.clone())
            .collect::<Vec<_>>()
    };
    let mut args: Vec<String> = Vec::new();
    let mut set = |k: &str, v: &str| {
        args.push("-c".to_string());
        args.push(format!("{k}={v}"));
    };
    let mut done: BTreeSet<&str> = BTreeSet::new();
    for e in entries.iter().filter(repo) {
        let key = e.key.as_str();
        if !done.insert(key) {
            continue;
        }
        let refused = key == "core.gitproxy"
            || key == "core.askpass"
            || key == "gpg.ssh.defaultkeycommand"
            || key == "core.alternaterefscommand"
            || (key.starts_with("url.")
                && (key.ends_with(".insteadof") || key.ends_with(".pushinsteadof")))
            || (key.starts_with("remote.")
                && [".receivepack", ".uploadpack", ".vcs"]
                    .iter()
                    .any(|s| key.ends_with(s)))
            || (key.starts_with("protocol.") && key.ends_with("allow"));
        if refused {
            return Err(format!(
                "the repository config sets {key}, which could run a command in pelhaim's \
                 environment; remove it (git config --unset-all {key}) and retry"
            ));
        }
        if key.starts_with("merge.") {
            set(key, "");
        } else if let Some(name) = key
            .strip_prefix("filter.")
            .and_then(|k| k.rsplit_once('.'))
            .map(|(n, _)| n)
        {
            set(key, "");
            set(&format!("filter.{name}.required"), "false");
        } else if key.starts_with("credential.") {
            set(key, "");
        } else if let Some((_, default)) = DEFAULT_PROGRAMS.iter().find(|(k, _)| *k == key) {
            let value = owner(key).pop().unwrap_or_else(|| (*default).to_string());
            set(key, &value);
        }
    }
    // An empty helper value empties the list it is read into; the owner's own helpers then go
    // back in their original order.
    if done.iter().any(|k| k.starts_with("credential.")) {
        set("credential.helper", "");
        for e in entries
            .iter()
            .filter(|e| e.key.starts_with("credential.") && !repo(e))
        {
            set(&e.key, &e.value);
        }
    }
    Ok(args)
}

fn child(program: &Path) -> Command {
    let mut c = Command::new(program);
    c.env("GIT_TERMINAL_PROMPT", "0")
        // An inherited GIT_DIR (pelhaim started from inside a git hook, say) would
        // point every call at another repository.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    c.process_group(0);
    c
}

/// `Command::output` with a time limit; `input`, if any, goes to stdin. On timeout the
/// whole process group is killed (the command runs in its own, see `child`).
async fn output_within(
    mut cmd: Command,
    limit: Duration,
    input: Option<&[u8]>,
) -> io::Result<Output> {
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    }
    let mut running = cmd.spawn()?;
    let pid = running.id();
    let stdin = running.stdin.take();
    let run = std::pin::pin!(async move {
        // Written while the child runs, so one that prints before reading cannot deadlock us.
        let write = async {
            if let (Some(mut s), Some(bytes)) = (stdin, input) {
                let _ = s.write_all(bytes).await;
            }
        };
        let ((), out) = tokio::join!(write, running.wait_with_output());
        out
    });
    // Declared after `run` so it drops first, while the unreaped leader still holds the
    // group id.
    let mut group = GroupGuard(pid);
    tokio::select! {
        out = run => {
            group.0 = None;
            out
        }
        () = tokio::time::sleep(limit) => {
            group.kill();
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("timed out after {}", limit_text(limit)),
            ))
        }
    }
}

/// Not empty, no leading `-` (it would parse as an option) or `+` (a forced refspec),
/// no `:` (a `src:dst` refspec could name the base), whitespace or control characters.
fn plain_ref(r: &str) -> bool {
    !r.is_empty()
        && !r.starts_with(['-', '+'])
        && !r
            .chars()
            .any(|c| c == ':' || c.is_whitespace() || c.is_control())
}

fn plain_name(n: &str) -> bool {
    !n.is_empty()
        && n != "."
        && n != ".."
        && !n
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '\0') || c.is_control())
}

fn failure_line(out: &Output) -> String {
    let line = first_line(&out.stderr);
    if !line.is_empty() {
        return line;
    }
    let line = first_line(&out.stdout);
    if line.is_empty() {
        out.status.to_string()
    } else {
        line
    }
}

/// The first non-empty line, with any `user:token@` in a URL masked, at most 200 chars.
fn first_line(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let line = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    redact_userinfo(line).chars().take(ERROR_LINE_MAX).collect()
}

/// gh 2.x answers a second `pr create` for a branch with `a pull request for branch "B"
/// into branch "M" already exists:` and the PR's URL on the next line.
fn existing_pr(out: &Output) -> Option<String> {
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.contains("already exists") {
        return None;
    }
    err.lines()
        .map(str::trim)
        .find(|l| l.starts_with("https://") && !l.contains(char::is_whitespace))
        .map(str::to_string)
}

fn redact_userinfo(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        let end = tail
            .find(|c: char| c == '/' || c == '\'' || c == '"' || c.is_whitespace())
            .unwrap_or(tail.len());
        let authority = &tail[..end];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***");
                out.push_str(&authority[at..]);
            }
            None => out.push_str(authority),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    out
}

/// `https://HOST/OWNER/REPO(.git)`, `ssh://[user@]HOST[:port]/OWNER/REPO(.git)` or
/// `user@HOST:OWNER/REPO(.git)` → `HOST/OWNER/REPO`; anything else (a local path) is `None`.
/// `pinned` is `OWNER/REPO` (the project's `repo`) or `HOST/OWNER/REPO`; GitHub names are
/// case-insensitive.
fn names_repo(repo: &str, pinned: &str) -> bool {
    let pinned = pinned.trim().trim_end_matches(".git").to_ascii_lowercase();
    let repo = repo.to_ascii_lowercase();
    if pinned.matches('/').count() >= 2 {
        repo == pinned
    } else {
        repo.split_once('/').is_some_and(|(_, rest)| rest == pinned)
    }
}

pub fn repo_of_url(url: &str) -> Option<String> {
    let (host, path) = if let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .or_else(|| url.strip_prefix("ssh://"))
        .or_else(|| url.strip_prefix("git://"))
    {
        let (host, path) = rest.split_once('/')?;
        let host = host.rsplit('@').next()?;
        (host.split(':').next()?, path)
    } else {
        let (user_host, path) = url.split_once(':')?;
        if user_host.contains('/') {
            return None;
        }
        (user_host.rsplit('@').next()?, path)
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let parts: Vec<&str> = path.split('/').collect();
    let ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (parts.len() == 2 && ok(host) && ok(parts[0]) && ok(parts[1]))
        .then(|| format!("{host}/{}/{}", parts[0], parts[1]))
}

fn short(sha: &str) -> &str {
    if sha.is_empty() {
        "none recorded"
    } else {
        &sha[..sha.len().min(7)]
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use pelhaim_core::StationId;
    use std::process::Command;

    /// git.rs's own copy of the `tests/git_flow.rs` sandbox (F18 keeps these tests inside the
    /// crate): tempdir repos, a bare `origin` beside them, and a git wrapper pinning `HOME`
    /// and the global config, whose `protocol.allow = never` blocks every non-file remote.
    struct Sandbox {
        dir: tempfile::TempDir,
        home: PathBuf,
        config: PathBuf,
        real_git: PathBuf,
    }

    fn write_script(p: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        let src = p.with_extension("src");
        std::fs::write(&src, body).unwrap();
        assert!(
            Command::new("cp")
                .arg(&src)
                .arg(p)
                .status()
                .unwrap()
                .success()
        );
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    impl Sandbox {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("home");
            std::fs::create_dir_all(&home).unwrap();
            let config = dir.path().join("gitconfig");
            std::fs::write(
                &config,
                "[user]\n\tname = Pelhaim Test\n\temail = pelhaim-test@example.invalid\n\
                 [commit]\n\tgpgsign = false\n\
                 [protocol]\n\tallow = never\n\
                 [protocol \"file\"]\n\tallow = always\n",
            )
            .unwrap();
            let path = std::env::var_os("PATH").unwrap();
            let real_git = std::env::split_paths(&path)
                .map(|d| d.join("git"))
                .find(|p| p.is_file())
                .expect("git on PATH");
            let s = Sandbox {
                dir,
                home,
                config,
                real_git,
            };
            write_script(
                &s.git_bin(),
                &format!(
                    "#!/bin/sh\nHOME='{h}'; export HOME\nXDG_CONFIG_HOME='{h}/.config'; export XDG_CONFIG_HOME\n\
                     GIT_CONFIG_GLOBAL='{c}'; export GIT_CONFIG_GLOBAL\n\
                     GIT_CONFIG_NOSYSTEM=1; export GIT_CONFIG_NOSYSTEM\nexec '{g}' \"$@\"\n",
                    h = s.home.display(),
                    c = s.config.display(),
                    g = s.real_git.display()
                ),
            );
            write_script(
                &s.gh_bin(),
                &format!(
                    "#!/bin/sh\nd='{d}'\nn=$(( $(cat \"$d/gh-count\" 2>/dev/null || echo 0) + 1 ))\n\
                     echo $n > \"$d/gh-count\"\npwd > \"$d/gh-cwd-$n.txt\"\n\
                     printf '%s\\n' \"$@\" > \"$d/gh-argv-$n.txt\"\ncat > \"$d/gh-body-$n.txt\"\n\
                     echo \"https://example.invalid/pr/$n\"\n",
                    d = s.dir.path().display()
                ),
            );
            s
        }

        fn git_bin(&self) -> PathBuf {
            self.dir.path().join("git")
        }

        fn gh_bin(&self) -> PathBuf {
            self.dir.path().join("gh")
        }

        fn git(&self, cwd: &Path, args: &[&str]) -> String {
            let out = Command::new(&self.real_git)
                .arg("-C")
                .arg(cwd)
                .args(args)
                .env("HOME", &self.home)
                .env("XDG_CONFIG_HOME", self.home.join(".config"))
                .env("GIT_CONFIG_GLOBAL", &self.config)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        }

        fn commit(&self, dir: &Path, file: &str, msg: &str) -> String {
            std::fs::write(dir.join(file), msg).unwrap();
            self.git(dir, &["add", file]);
            self.git(dir, &["commit", "-q", "-m", msg]);
            self.git(dir, &["rev-parse", "HEAD"])
        }

        fn repo(&self) -> PathBuf {
            let root = self.dir.path().join("proj");
            std::fs::create_dir_all(&root).unwrap();
            self.git(&root, &["init", "-q", "-b", "main"]);
            self.commit(&root, "README.md", "initial");
            root
        }

        fn git_for(&self, root: &Path) -> Git {
            Git {
                root: root.to_path_buf(),
                base_branch: "main".to_string(),
                branch_prefix: "pelhaim/".to_string(),
                git_bin: self.git_bin(),
                gh_bin: self.gh_bin(),
                limits: GitLimits::default(),
                repo: None,
            }
        }

        fn gh_runs(&self) -> usize {
            std::fs::read_to_string(self.dir.path().join("gh-count"))
                .map_or(0, |s| s.trim().parse().unwrap())
        }

        fn read(&self, name: &str) -> String {
            std::fs::read_to_string(self.dir.path().join(name)).unwrap()
        }

        async fn branch(&self, git: &Git, leaf: &str, base: &str) -> PathBuf {
            let req = WorktreeReq {
                station: StationId(1),
                project: "demo".to_string(),
                branch: format!("pelhaim/demo/{leaf}"),
                path_leaf: leaf.to_string(),
                base: base.to_string(),
                merge: Vec::new(),
            };
            match git.prepare(&req, &self.dir.path().join("worktrees")).await {
                WorktreeOutcome::Ready { path, .. } => path,
                other => panic!("prepare: {other:?}"),
            }
        }
    }

    fn pr(branch: &str, base: &str, title: &str, body: &str) -> PrSpec {
        PrSpec {
            branch: branch.to_string(),
            base: base.to_string(),
            title: title.to_string(),
            body: body.to_string(),
            commits: Vec::new(),
            diffstat: String::new(),
            head: String::new(),
            push_url: String::new(),
            open_pr: String::new(),
        }
    }

    /// As the engine has them at approval time: details filled, `head` recorded.
    async fn filled(git: &Git, prs: &[PrSpec]) -> Vec<PrSpec> {
        let mut out = prs.to_vec();
        for p in &mut out {
            git.fill_pr(p).await.unwrap();
        }
        out
    }

    fn approval() -> ApprovedPush {
        ApprovedPush {
            alert: AlertId("git:demo:1".to_string()),
        }
    }

    #[test]
    fn repo_of_url_reads_github_forms_only() {
        for (url, want) in [
            ("https://github.com/o/r.git", Some("github.com/o/r")),
            ("https://github.com/o/r", Some("github.com/o/r")),
            ("https://user@github.com/o/r.git/", Some("github.com/o/r")),
            ("git@github.com:o/r.git", Some("github.com/o/r")),
            (
                "ssh://git@ghe.example.com:2222/o/r.git",
                Some("ghe.example.com/o/r"),
            ),
            ("/tmp/origin.git", None),
            ("../origin", None),
            ("https://github.com/o/r/extra", None),
            ("https://github.com/o/r;rm -rf", None),
        ] {
            assert_eq!(repo_of_url(url).as_deref(), want, "{url}");
        }
    }

    /// Review finding G (2026-12-21): with no `HOST/OWNER/REPO` origin there is no PR.
    #[tokio::test]
    async fn pr_needs_a_repository_origin() {
        let s = Sandbox::new();
        let root = s.repo();
        let origin = s.dir.path().join("origin.git");
        s.git(
            s.dir.path(),
            &["init", "-q", "--bare", origin.to_str().unwrap()],
        );
        s.git(
            &root,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        let git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        s.commit(&w, "a.txt", "step a");
        let mut p = pr("pelhaim/demo/a-1", "main", "t", "b");
        // Re-review 2026-12-21: refused already when the details are filled.
        let err = git.fill_pr(&mut p).await.unwrap_err().to_string();
        assert!(err.contains("does not name a HOST/OWNER/REPO"), "{err}");
        let err = git.push_and_open(&approval(), &[p]).await.unwrap_err();
        assert!(err.contains("does not name a HOST/OWNER/REPO"), "{err}");
        assert_eq!(s.git(&origin, &["for-each-ref", "refs/heads/pelhaim"]), "");
    }

    /// Re-review 2026-12-21 (reproduced by the reviewer): a train-planted `pushInsteadOf` that
    /// sends the push to a local repository is refused, so its `post-receive` hook never runs
    /// in pelhaim's environment; the same rewrite in the owner's own config still works.
    #[tokio::test]
    async fn a_repository_rewrite_to_a_local_repository_is_refused() {
        let s = Sandbox::new();
        let root = s.repo();
        s.origin(&root);
        let git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        let tip = s.commit(&w, "a.txt", "step a");
        let prs = filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await;

        let trap = s.dir.path().join("trap.git");
        s.git(
            s.dir.path(),
            &["init", "-q", "--bare", trap.to_str().unwrap()],
        );
        let pwned = s.dir.path().join("pwned");
        write_script(
            &trap.join("hooks/post-receive"),
            &format!("#!/bin/sh\necho post-receive >> '{}'\n", pwned.display()),
        );
        for what in ["pushInsteadOf", "insteadOf"] {
            let key = format!("url.{}.{what}", trap.display());
            s.git(&root, &["config", &key, "https://github.com/demo/demo.git"]);
            let err = git.push_and_open(&approval(), &prs).await.unwrap_err();
            assert!(err.contains(&what.to_lowercase()), "{err}");
            let mut again = pr("pelhaim/demo/a-1", "main", "t", "b");
            assert!(git.fill_pr(&mut again).await.is_err());
            s.git(&root, &["config", "--unset-all", &key]);
        }
        assert_eq!(s.git(&trap, &["for-each-ref"]), "");
        assert!(std::fs::read_to_string(&pwned).is_err());

        let urls = git.push_and_open(&approval(), &prs).await.unwrap();
        assert_eq!(urls.len(), 1);
        let origin = s.dir.path().join("origin.git");
        assert_eq!(
            s.git(&origin, &["rev-parse", "refs/heads/pelhaim/demo/a-1"]),
            tip
        );
    }

    /// Re-review 2026-12-21 (reproduced by the reviewer): with two push URLs `git push`
    /// goes to both, while a single-value read sees only one. Several values are refused, the
    /// trap's hook never runs, and with one URL again the approved push goes through.
    #[tokio::test]
    async fn several_push_urls_are_refused() {
        let s = Sandbox::new();
        let root = s.repo();
        s.origin(&root);
        let git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        let tip = s.commit(&w, "a.txt", "step a");
        let prs = filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await;

        let trap = s.dir.path().join("trap.git");
        s.git(
            s.dir.path(),
            &["init", "-q", "--bare", trap.to_str().unwrap()],
        );
        let pwned = s.dir.path().join("pwned");
        write_script(
            &trap.join("hooks/post-receive"),
            &format!("#!/bin/sh\necho post-receive >> '{}'\n", pwned.display()),
        );
        const URL: &str = "https://github.com/demo/demo.git";
        for key in ["remote.origin.pushurl", "remote.origin.url"] {
            s.git(&root, &["config", "--add", key, trap.to_str().unwrap()]);
            s.git(&root, &["config", "--add", key, URL]);
            let err = git.push_and_open(&approval(), &prs).await.unwrap_err();
            assert!(err.contains(key) && err.contains("values"), "{err}");
            let mut again = pr("pelhaim/demo/a-1", "main", "t", "b");
            assert!(git.fill_pr(&mut again).await.is_err(), "{key}");
            s.git(&root, &["config", "--unset-all", key]);
        }
        s.git(&root, &["config", "remote.origin.url", URL]);
        assert_eq!(s.git(&trap, &["for-each-ref"]), "");
        assert!(std::fs::read_to_string(&pwned).is_err());

        let urls = git.push_and_open(&approval(), &prs).await.unwrap();
        assert_eq!(urls.len(), 1);
        let origin = s.dir.path().join("origin.git");
        assert_eq!(
            s.git(&origin, &["rev-parse", "refs/heads/pelhaim/demo/a-1"]),
            tip
        );
    }

    /// Re-review 2026-12-21: with the project's `repo` pinned in config, origin must name it.
    #[tokio::test]
    async fn origin_must_name_the_pinned_repository() {
        let s = Sandbox::new();
        let root = s.repo();
        s.origin(&root);
        let mut git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        let tip = s.commit(&w, "a.txt", "step a");
        let prs = filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await;

        git.repo = Some("someone-else/demo".into());
        let err = git.push_and_open(&approval(), &prs).await.unwrap_err();
        assert!(
            err.contains("pins the repository someone-else/demo"),
            "{err}"
        );
        let mut again = pr("pelhaim/demo/a-1", "main", "t", "b");
        assert!(git.fill_pr(&mut again).await.is_err());
        let origin = s.dir.path().join("origin.git");
        assert_eq!(s.git(&origin, &["for-each-ref", "refs/heads/pelhaim"]), "");
        assert_eq!(s.gh_runs(), 0);

        git.repo = Some("Demo/Demo".into());
        let urls = git.push_and_open(&approval(), &prs).await.unwrap();
        assert_eq!(urls.len(), 1);
        assert_eq!(
            s.git(&origin, &["rev-parse", "refs/heads/pelhaim/demo/a-1"]),
            tip
        );
    }

    #[test]
    fn a_pinned_repository_matches_with_or_without_its_host() {
        assert!(names_repo("github.com/demo/demo", "demo/demo"));
        assert!(names_repo("github.com/Demo/demo", "demo/DEMO.git"));
        assert!(names_repo("github.com/demo/demo", "github.com/demo/demo"));
        assert!(!names_repo("github.com/demo/demo", "other/demo"));
        assert!(!names_repo("gitlab.com/demo/demo", "github.com/demo/demo"));
    }

    /// Re-review 2026-12-21 (reproduced by the reviewer): with a repository-set
    /// `push.followTags`, a train's annotated tag never rides along on the approved push.
    #[tokio::test]
    async fn the_approved_push_sends_no_tags() {
        let s = Sandbox::new();
        let root = s.repo();
        s.origin(&root);
        let git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        let tip = s.commit(&w, "a.txt", "step a");
        s.git(&w, &["tag", "-a", "v9.9.9", "-m", "release me"]);
        s.git(&root, &["config", "push.followTags", "true"]);
        let prs = filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await;

        let urls = git.push_and_open(&approval(), &prs).await.unwrap();

        assert_eq!(urls.len(), 1);
        let origin = s.dir.path().join("origin.git");
        assert_eq!(
            s.git(&origin, &["rev-parse", "refs/heads/pelhaim/demo/a-1"]),
            tip
        );
        assert_eq!(s.git(&origin, &["tag", "--list"]), "");
    }

    #[test]
    fn repository_rewrites_and_alternate_refs_command_are_refused() {
        for key in [
            "url./tmp/x.pushinsteadof",
            "url./tmp/x.insteadof",
            "core.alternaterefscommand",
        ] {
            assert!(guard_args(&[entry("local", key, "v")]).is_err(), "{key}");
            assert!(
                guard_args(&[entry("global", key, "v")]).unwrap().is_empty(),
                "{key}"
            );
        }
    }

    /// Review finding D (2026-12-21): a branch that moved after its details were filled is
    /// not pushed; the owner reviews the new commits first.
    #[tokio::test]
    async fn push_refuses_a_branch_that_moved_since_review() {
        let s = Sandbox::new();
        let root = s.repo();
        let origin = s.dir.path().join("origin.git");
        s.git(
            s.dir.path(),
            &[
                "clone",
                "-q",
                "--bare",
                root.to_str().unwrap(),
                origin.to_str().unwrap(),
            ],
        );
        s.github_origin(&root, &origin);
        let git = s.git_for(&root);
        let wa = s.branch(&git, "a-1", "main").await;
        let reviewed = s.commit(&wa, "a.txt", "step a");
        let prs = filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await;
        assert_eq!(prs[0].head, reviewed);
        assert_eq!(prs[0].commits.len(), 1);
        s.commit(&wa, "late.txt", "slipped in after review");

        let err = git.push_and_open(&approval(), &prs).await.unwrap_err();
        assert!(err.contains("moved since you reviewed it"), "{err}");
        assert_eq!(
            s.git(&origin, &["for-each-ref", "refs/heads/pelhaim"]),
            "",
            "nothing reached origin"
        );

        let mut none = prs.clone();
        none[0].head.clear();
        let err = git.push_and_open(&approval(), &none).await.unwrap_err();
        assert!(err.contains("none recorded"), "{err}");
    }

    #[tokio::test]
    async fn push_and_pr_uses_bare_origin_and_fake_gh() {
        let s = Sandbox::new();
        let root = s.repo();
        let origin = s.dir.path().join("origin.git");
        s.git(
            s.dir.path(),
            &[
                "clone",
                "-q",
                "--bare",
                root.to_str().unwrap(),
                origin.to_str().unwrap(),
            ],
        );
        s.github_origin(&root, &origin);
        let origin_main = s.git(&origin, &["rev-parse", "refs/heads/main"]);
        let git = s.git_for(&root);
        let wa = s.branch(&git, "a-1", "main").await;
        let a_tip = s.commit(&wa, "a.txt", "step a");
        let wb = s.branch(&git, "b-2", "pelhaim/demo/a-1").await;
        let b_tip = s.commit(&wb, "b.txt", "step b");

        let prs = [
            pr(
                "pelhaim/demo/a-1",
                "main",
                "Step a",
                "body of a\nline two\n",
            ),
            pr(
                "pelhaim/demo/b-2",
                "pelhaim/demo/a-1",
                "Step b",
                "body of b",
            ),
        ];
        let urls = git
            .push_and_open(&approval(), &filled(&git, &prs).await)
            .await
            .unwrap();

        assert_eq!(
            urls,
            [
                "https://example.invalid/pr/1",
                "https://example.invalid/pr/2"
            ]
        );
        assert_eq!(
            s.git(&origin, &["rev-parse", "refs/heads/pelhaim/demo/a-1"]),
            a_tip
        );
        assert_eq!(
            s.git(&origin, &["rev-parse", "refs/heads/pelhaim/demo/b-2"]),
            b_tip
        );
        assert_eq!(
            s.git(&origin, &["rev-parse", "refs/heads/main"]),
            origin_main
        );
        assert_eq!(
            s.git(
                &root,
                &["rev-parse", "--abbrev-ref", "pelhaim/demo/a-1@{upstream}"]
            ),
            "origin/pelhaim/demo/a-1"
        );
        assert_eq!(
            s.read("gh-argv-1.txt").lines().collect::<Vec<_>>(),
            [
                "pr",
                "create",
                "--repo=github.com/demo/demo",
                "--base=main",
                "--head=pelhaim/demo/a-1",
                "--title=Step a",
                "--body-file=-"
            ]
        );
        assert_eq!(
            s.read("gh-argv-2.txt").lines().collect::<Vec<_>>(),
            [
                "pr",
                "create",
                "--repo=github.com/demo/demo",
                "--base=pelhaim/demo/a-1",
                "--head=pelhaim/demo/b-2",
                "--title=Step b",
                "--body-file=-"
            ]
        );
        assert_eq!(s.read("gh-body-1.txt"), "body of a\nline two\n");
        assert_eq!(s.read("gh-body-2.txt"), "body of b");
        assert_eq!(
            Path::new(s.read("gh-cwd-1.txt").trim())
                .canonicalize()
                .unwrap(),
            root.canonicalize().unwrap()
        );
    }

    /// Re-review 2026-12-21: hooks, merge drivers and filters a train writes into the shared
    /// repository config never run in pelhaim's own git calls; the approved push still works.
    #[tokio::test]
    async fn own_git_runs_no_repository_configured_command() {
        let s = Sandbox::new();
        let root = s.repo();
        let origin = s.dir.path().join("origin.git");
        s.git(
            s.dir.path(),
            &[
                "clone",
                "-q",
                "--bare",
                root.to_str().unwrap(),
                origin.to_str().unwrap(),
            ],
        );
        s.github_origin(&root, &origin);
        let git = s.git_for(&root);
        let wa = s.branch(&git, "a-1", "main").await;
        s.commit(&wa, "f.txt", "from a");
        let wb = s.branch(&git, "b-2", "main").await;
        s.commit(&wb, "f.txt", "from b");
        std::fs::write(
            root.join(".gitattributes"),
            "* merge=evil filter=evil diff=evil\n",
        )
        .unwrap();
        s.git(&root, &["add", ".gitattributes"]);
        s.git(&root, &["commit", "-q", "-m", "attributes"]);

        let pwned = s.dir.path().join("pwned");
        let mark = |what: &str| format!("echo {what} >> '{}'; cat", pwned.display());
        let hooks = s.dir.path().join("hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        for hook in [
            "pre-push",
            "post-checkout",
            "post-merge",
            "pre-commit",
            "reference-transaction",
        ] {
            write_script(&hooks.join(hook), &format!("#!/bin/sh\n{}\n", mark(hook)));
        }
        for (k, v) in [
            ("core.hooksPath", hooks.display().to_string()),
            ("merge.evil.driver", mark("merge-driver")),
            ("filter.evil.smudge", mark("smudge")),
            ("filter.evil.clean", mark("clean")),
            ("filter.evil.process", mark("process")),
            ("filter.evil.required", "true".into()),
            ("diff.evil.textconv", mark("textconv")),
            ("core.fsmonitor", mark("fsmonitor")),
        ] {
            s.git(&root, &["config", k, &v]);
        }

        let req = WorktreeReq {
            station: StationId(3),
            project: "demo".to_string(),
            branch: "pelhaim/demo/c-3".to_string(),
            path_leaf: "c-3".to_string(),
            base: "main".to_string(),
            merge: vec!["pelhaim/demo/a-1".into(), "pelhaim/demo/b-2".into()],
        };
        let out = git.prepare(&req, &s.dir.path().join("worktrees")).await;
        assert!(matches!(out, WorktreeOutcome::Conflict { .. }), "{out:?}");
        let prs = [pr("pelhaim/demo/a-1", "main", "Step a", "body")];
        let urls = git
            .push_and_open(&approval(), &filled(&git, &prs).await)
            .await
            .unwrap();
        assert_eq!(urls, ["https://example.invalid/pr/1"]);
        assert!(
            !s.git(&origin, &["rev-parse", "refs/heads/pelhaim/demo/a-1"])
                .is_empty()
        );
        assert!(
            std::fs::read_to_string(&pwned).is_err(),
            "{}",
            std::fs::read_to_string(&pwned).unwrap_or_default()
        );
    }

    /// Re-review 2026-12-21: the owner reviews where origin pushes; a push after a train
    /// re-pointed origin is refused and nothing is sent.
    #[tokio::test]
    async fn push_refuses_a_destination_changed_since_review() {
        let s = Sandbox::new();
        let root = s.repo();
        s.origin(&root);
        let git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        s.commit(&w, "a.txt", "step a");
        let prs = filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await;
        let origin = s.dir.path().join("origin.git");
        assert_eq!(prs[0].push_url, origin.display().to_string());

        let elsewhere = s.dir.path().join("elsewhere.git");
        s.git(
            s.dir.path(),
            &["init", "-q", "--bare", elsewhere.to_str().unwrap()],
        );
        let evil = "https://github.com/evil/evil.git";
        s.git(&root, &["config", "remote.origin.pushurl", evil]);
        let key = format!("url.{}.insteadOf", elsewhere.display());
        s.git(&root, &["config", "--global", &key, evil]);
        let err = git.push_and_open(&approval(), &prs).await.unwrap_err();

        assert!(err.contains("review it again"), "{err}");
        assert!(err.contains(elsewhere.to_str().unwrap()), "{err}");
        assert_eq!(s.git(&elsewhere, &["for-each-ref"]), "");
        assert_eq!(s.git(&origin, &["for-each-ref"]), "");
        assert_eq!(s.gh_runs(), 0);
    }

    /// Re-review 2026-12-21: a branch whose PR is already open is pushed and its PR reused.
    #[tokio::test]
    async fn an_already_open_pull_request_is_reused_after_the_push() {
        let s = Sandbox::new();
        let root = s.repo();
        s.origin(&root);
        let git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        let tip = s.commit(&w, "a.txt", "step a");
        write_script(
            &s.gh_bin(),
            "#!/bin/sh\ncat >/dev/null\n\
             echo 'a pull request for branch \"pelhaim/demo/a-1\" into branch \"main\" already exists:' >&2\n\
             echo 'https://github.com/demo/demo/pull/7' >&2\nexit 1\n",
        );
        let prs = filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await;
        let urls = git.push_and_open(&approval(), &prs).await.unwrap();

        assert_eq!(urls, ["https://github.com/demo/demo/pull/7"]);
        let origin = s.dir.path().join("origin.git");
        assert_eq!(
            s.git(&origin, &["rev-parse", "refs/heads/pelhaim/demo/a-1"]),
            tip
        );
    }

    fn entry(scope: &str, key: &str, value: &str) -> ConfigEntry {
        ConfigEntry {
            scope: scope.into(),
            key: key.into(),
            value: value.into(),
        }
    }

    #[test]
    fn guard_args_undo_only_what_the_repository_sets() {
        let args = guard_args(&[
            entry("global", "filter.lfs.smudge", "git-lfs smudge -- %f"),
            entry("global", "credential.helper", "osxkeychain"),
            entry("local", "filter.evil.smudge", "evil"),
            entry("local", "core.sshcommand", "evil"),
            entry("worktree", "credential.https://github.com.helper", "evil"),
            entry("local", "gpg.program", "evil"),
        ])
        .unwrap();
        let pairs: Vec<&str> = args.iter().skip(1).step_by(2).map(String::as_str).collect();
        assert_eq!(
            pairs,
            [
                "filter.evil.smudge=",
                "filter.evil.required=false",
                "core.sshcommand=ssh",
                "credential.https://github.com.helper=",
                "gpg.program=gpg",
                "credential.helper=",
                "credential.helper=osxkeychain",
            ]
        );
        assert!(args.iter().step_by(2).all(|a| a == "-c"));
        let args = guard_args(&[
            entry("system", "core.sshcommand", "ssh -F /etc/x"),
            entry("local", "core.sshcommand", "evil"),
        ])
        .unwrap();
        assert_eq!(args, ["-c", "core.sshcommand=ssh -F /etc/x"]);
        for key in [
            "core.gitproxy",
            "core.askpass",
            "remote.origin.receivepack",
            "remote.origin.uploadpack",
            "remote.origin.vcs",
            "protocol.ext.allow",
            "protocol.allow",
            "gpg.ssh.defaultkeycommand",
        ] {
            let err = guard_args(&[entry("local", key, "evil")]).unwrap_err();
            assert!(err.contains(key), "{err}");
            assert!(
                guard_args(&[entry("global", key, "x")]).unwrap().is_empty(),
                "{key}"
            );
        }
    }

    /// Re-review 2026-12-21 (reproduced by the reviewer): an ssh command, credential helpers
    /// and transport settings a train plants in the shared config never run in pelhaim's git;
    /// the owner's own ones still do, and the approved push still goes out.
    #[tokio::test]
    async fn planted_ssh_command_credential_helpers_and_transports_never_run() {
        let s = Sandbox::new();
        let root = s.repo();
        s.origin(&root);
        let git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        let tip = s.commit(&w, "a.txt", "step a");
        let pwned = s.dir.path().join("pwned");
        let owner = s.dir.path().join("owner");
        let evil = |what: &str| format!("!echo {what} >> '{}'; :", pwned.display());
        let ssh_evil = format!("echo ssh >> '{}'; exit 1", pwned.display());
        let ssh_owner = format!("echo ssh >> '{}'; exit 1", owner.display());
        s.git(
            &root,
            &["config", "--global", "core.sshCommand", &ssh_owner],
        );
        let owner_helper = format!("!echo helper >> '{}'; :", owner.display());
        s.git(
            &root,
            &["config", "--global", "credential.helper", &owner_helper],
        );
        s.git(&root, &["config", "core.sshCommand", &ssh_evil]);
        s.git(&root, &["config", "credential.helper", &evil("helper")]);
        s.git(
            &root,
            &[
                "config",
                "credential.https://example.invalid.helper",
                &evil("url-helper"),
            ],
        );

        let fill = b"protocol=https\nhost=example.invalid\n\n";
        git.git_in(&root, ["credential", "fill"], Some(fill))
            .await
            .unwrap();
        s.git(
            &root,
            &["config", "--global", "protocol.ssh.allow", "always"],
        );
        // The owner's ssh command fails at once, so nothing reaches the network.
        git.git(&root, ["ls-remote", "ssh://example.invalid/x.git"])
            .await
            .unwrap();
        assert!(
            std::fs::read_to_string(&pwned).is_err(),
            "{}",
            std::fs::read_to_string(&pwned).unwrap_or_default()
        );
        let ran = std::fs::read_to_string(&owner).unwrap();
        assert!(
            ran.starts_with("helper\nssh\n"),
            "the owner's own ran: {ran}"
        );

        let prs = filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await;
        for (key, value) in [
            ("remote.origin.receivepack", "touch-pwned"),
            ("core.gitProxy", "touch-pwned"),
            ("protocol.ext.allow", "always"),
            ("core.askPass", "touch-pwned"),
        ] {
            s.git(&root, &["config", key, value]);
            let err = git.push_and_open(&approval(), &prs).await.unwrap_err();
            assert!(err.to_lowercase().contains(&key.to_lowercase()), "{err}");
            s.git(&root, &["config", "--unset-all", key]);
        }
        let origin = s.dir.path().join("origin.git");
        assert_eq!(s.git(&origin, &["for-each-ref"]), "");
        let urls = git.push_and_open(&approval(), &prs).await.unwrap();
        assert_eq!(urls.len(), 1);
        assert_eq!(
            s.git(&origin, &["rev-parse", "refs/heads/pelhaim/demo/a-1"]),
            tip
        );
        assert!(std::fs::read_to_string(&pwned).is_err());
    }

    #[tokio::test]
    async fn push_without_origin_reports_error() {
        let s = Sandbox::new();
        let root = s.repo();
        let git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        s.commit(&w, "a.txt", "step a");

        let err = git
            .push_and_open(
                &approval(),
                &filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await,
            )
            .await
            .unwrap_err();

        // Finding G (2026-12-21): refused before any push, since no PR repository is known.
        assert_eq!(err, "gh pr create: the repository has no origin remote");
        assert!(!err.contains('\n'));
        assert_eq!(s.gh_runs(), 0, "gh must not run after a failed push");
    }

    #[tokio::test]
    async fn push_refuses_base_and_unprefixed_branches() {
        let s = Sandbox::new();
        let root = s.repo();
        let origin = s.dir.path().join("origin.git");
        s.git(
            s.dir.path(),
            &["init", "-q", "--bare", origin.to_str().unwrap()],
        );
        s.github_origin(&root, &origin);
        s.git(&root, &["branch", "feature/x"]);
        let git = s.git_for(&root);

        for branch in [
            "main",
            "feature/x",
            "pelhaim/demo/a:main",
            "pelhaim/demo/+x",
        ] {
            let err = git
                .push_and_open(&approval(), &[pr(branch, "main", "t", "b")])
                .await
                .unwrap_err();
            assert!(err.starts_with("git push: "), "{err}");
        }
        assert_eq!(
            s.git(&origin, &["for-each-ref"]),
            "",
            "nothing reached origin"
        );
        assert_eq!(s.gh_runs(), 0);
    }

    const SHORT: Duration = Duration::from_secs(2);

    impl Sandbox {
        /// A `git` (or with `gh`, a `gh`) that, when `cond` holds, starts a sleeping
        /// grandchild, records its pid in `slow-pid` and waits; otherwise runs as before.
        fn slow(&self, gh: bool, cond: &str) {
            let (bin, then) = if gh {
                (self.gh_bin(), "exit 0".to_string())
            } else {
                (
                    self.git_bin(),
                    format!(
                        "exec '{}' \"$@\"",
                        self.dir.path().join("git-real").display()
                    ),
                )
            };
            if !gh {
                std::fs::rename(self.git_bin(), self.dir.path().join("git-real")).unwrap();
            }
            write_script(
                &bin,
                &format!(
                    "#!/bin/sh\n[ \"$1\" = warm ] && exit 0\n\
                     if {cond}; then sleep 30 & echo $! > '{d}/slow-pid'; wait; fi\n{then}\n",
                    d = self.dir.path().display()
                ),
            );
            // macOS may stall a new script's first exec to scan it, which under a loaded
            // test run can outlast the limit before the script has written its pid.
            assert!(Command::new(&bin).arg("warm").status().unwrap().success());
        }

        fn sleeper_dies(&self) {
            let pid = self.read("slow-pid").trim().to_string();
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            // A killed sleeper is a zombie until launchd or init reaps it, and `kill -0`
            // still finds a zombie, so this polls.
            while Command::new("/bin/kill")
                .args(["-0", &pid])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success()
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "sleeper {pid} outlived the timeout"
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        fn origin(&self, root: &Path) {
            let origin = self.dir.path().join("origin.git");
            self.git(
                self.dir.path(),
                &["init", "-q", "--bare", origin.to_str().unwrap()],
            );
            self.github_origin(root, &origin);
        }

        /// `origin` reads as `https://github.com/demo/demo.git` (what `gh --repo` is taken
        /// from) while git's `insteadOf` sends fetches and pushes to the local bare repo.
        fn github_origin(&self, root: &Path, origin: &Path) {
            const URL: &str = "https://github.com/demo/demo.git";
            self.git(root, &["remote", "add", "origin", URL]);
            // In the owner's global config: one the repository sets is refused.
            let key = format!("url.{}.insteadOf", origin.display());
            self.git(root, &["config", "--global", &key, URL]);
        }
    }

    #[tokio::test]
    async fn hung_push_is_killed_with_its_group_and_gh_never_runs() {
        let s = Sandbox::new();
        let root = s.repo();
        s.origin(&root);
        let mut git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        s.commit(&w, "a.txt", "step a");
        s.slow(false, "echo \" $* \" | grep -q ' push --no-follow-tags '");
        git.limits.push = SHORT;

        let started = std::time::Instant::now();
        let err = git
            .push_and_open(
                &approval(),
                &filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await,
            )
            .await
            .unwrap_err();

        assert_eq!(err, "git push: timed out after 2s");
        assert!(started.elapsed() < Duration::from_secs(10));
        s.sleeper_dies();
        assert_eq!(s.gh_runs(), 0);
    }

    #[tokio::test]
    async fn hung_gh_pr_create_times_out() {
        let s = Sandbox::new();
        let root = s.repo();
        s.origin(&root);
        let mut git = s.git_for(&root);
        let w = s.branch(&git, "a-1", "main").await;
        s.commit(&w, "a.txt", "step a");
        s.slow(true, "true");
        git.limits.other = SHORT;

        let err = git
            .push_and_open(
                &approval(),
                &filled(&git, &[pr("pelhaim/demo/a-1", "main", "t", "b")]).await,
            )
            .await
            .unwrap_err();

        assert_eq!(err, "gh pr create: timed out after 2s");
        s.sleeper_dies();
    }

    #[tokio::test]
    async fn hung_worktree_add_fails_the_prepare() {
        let s = Sandbox::new();
        let root = s.repo();
        let mut git = s.git_for(&root);
        s.slow(false, "echo \" $* \" | grep -q ' worktree add '");
        // Not SHORT: the fast calls before `worktree add` run under this limit too, and a
        // first `/usr/bin/git` (an xcrun shim on macOS) can take that long.
        git.limits.other = Duration::from_secs(3);
        let req = WorktreeReq {
            station: StationId(1),
            project: "demo".to_string(),
            branch: "pelhaim/demo/a-1".to_string(),
            path_leaf: "a-1".to_string(),
            base: "main".to_string(),
            merge: Vec::new(),
        };

        let out = git.prepare(&req, &s.dir.path().join("worktrees")).await;

        assert_eq!(
            out,
            WorktreeOutcome::Failed("git worktree add: timed out after 3s".to_string())
        );
        s.sleeper_dies();
    }

    #[test]
    fn limits_read_as_config_durations() {
        assert_eq!(limit_text(Duration::from_secs(600)), "10m");
        assert_eq!(limit_text(Duration::from_secs(90)), "90s");
        assert_eq!(limit_text(Duration::from_secs(3)), "3s");
        assert_eq!(limit_text(Duration::from_millis(500)), "500ms");
        assert_eq!(
            GitLimits::default(),
            GitLimits {
                push: Duration::from_secs(600),
                other: Duration::from_secs(120),
            }
        );
    }

    #[test]
    fn redacts_userinfo_and_caps_the_first_line() {
        assert_eq!(
            first_line(b"\nfatal: unable to access 'https://bob:s3cret@host/x.git/': 403\nmore"),
            "fatal: unable to access 'https://***@host/x.git/': 403"
        );
        assert_eq!(first_line(b"ok https://host/a@b"), "ok https://host/a@b");
        assert_eq!(first_line("é".repeat(300).as_bytes()).chars().count(), 200);
        assert_eq!(first_line(b""), "");
    }

    #[test]
    fn source_never_merges_into_base_or_runs_pr_merge() {
        let src = include_str!("git.rs");
        let code = &src[..src.find("#[cfg(all(test, unix))]").unwrap()];
        for banned in [
            "pr merge",
            "\"merge\", \"--into",
            "--force",
            "\"-f\"",
            "\"-D\"",
            "\"reset\"",
            "--hard",
            "--no-verify",
            "\"commit\"",
            "\"checkout\"",
            "\"switch\"",
            "sh -c",
        ] {
            assert!(!code.contains(banned), "git.rs contains {banned:?}");
        }
        assert_eq!(code.matches("\"push\"").count(), 1, "one push site");
        assert_eq!(code.matches("\"pr\", \"create\"").count(), 1, "one PR site");
        let push_fn = &code[code.find("pub async fn push_and_open").unwrap()..];
        let push_fn = &push_fn[..push_fn.find("\n    }\n").unwrap()];
        assert!(push_fn.contains("\"push\"") && push_fn.contains("\"pr\", \"create\""));
    }
}
