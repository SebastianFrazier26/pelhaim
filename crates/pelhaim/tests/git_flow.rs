//! Every repository here lives in a tempdir, `origin` (when there is one) is a bare repo in
//! the same tempdir, and git runs through a wrapper that pins `HOME` and the global config,
//! so neither the owner's config, hooks and credentials nor any network remote are reachable.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use pelhaim::git::{Git, GitLimits, WorktreeOutcome};
use pelhaim_core::{PrSpec, RefSnapshot, StationId, WorktreeReq};
use tempfile::TempDir;

struct Sandbox {
    dir: TempDir,
    home: PathBuf,
    config: PathBuf,
    real_git: PathBuf,
    git_bin: PathBuf,
}

fn real_git() -> PathBuf {
    let path = std::env::var_os("PATH").expect("PATH");
    std::env::split_paths(&path)
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH")
}

/// Linux refuses to exec a file some process holds open for writing (ETXTBSY), and a
/// sibling test thread that forks while the script is open carries that descriptor along,
/// so the script is written under another name and copied into place.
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
             [init]\n\tdefaultBranch = main\n\
             [commit]\n\tgpgsign = false\n\
             [protocol]\n\tallow = never\n\
             [protocol \"file\"]\n\tallow = always\n",
        )
        .unwrap();
        let real_git = real_git();
        let git_bin = dir.path().join("git");
        write_script(
            &git_bin,
            &format!(
                "#!/bin/sh\nHOME='{}'; export HOME\nXDG_CONFIG_HOME='{}/.config'; export XDG_CONFIG_HOME\n\
                 GIT_CONFIG_GLOBAL='{}'; export GIT_CONFIG_GLOBAL\n\
                 GIT_CONFIG_NOSYSTEM=1; export GIT_CONFIG_NOSYSTEM\nexec '{}' \"$@\"\n",
                home.display(),
                home.display(),
                config.display(),
                real_git.display()
            ),
        );
        Sandbox {
            dir,
            home,
            config,
            real_git,
            git_bin,
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(&self.real_git)
            .arg("-C")
            .arg(cwd)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("GIT_CONFIG_GLOBAL", &self.config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0")
            .output()
            .unwrap()
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args);
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn repo(&self, name: &str, branch: &str) -> PathBuf {
        let root = self.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        self.git(&root, &["init", "-q", "-b", branch]);
        self.commit(&root, "README.md", "hello\n", "initial");
        root
    }

    fn commit(&self, dir: &Path, file: &str, content: &str, msg: &str) -> String {
        std::fs::write(dir.join(file), content).unwrap();
        self.git(dir, &["add", file]);
        self.git(dir, &["commit", "-q", "-m", msg]);
        self.git(dir, &["rev-parse", "HEAD"])
    }

    fn rev(&self, dir: &Path, rev: &str) -> String {
        self.git(dir, &["rev-parse", rev])
    }

    fn has_branch(&self, root: &Path, branch: &str) -> bool {
        self.run(
            root,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )
        .status
        .success()
    }

    fn git_for(&self, root: &Path, base: &str) -> Git {
        Git {
            root: root.to_path_buf(),
            base_branch: base.to_string(),
            branch_prefix: "pelhaim/".to_string(),
            git_bin: self.git_bin.clone(),
            gh_bin: self.path().join("gh-must-not-run"),
            limits: GitLimits::default(),
            repo: None,
        }
    }

    fn wt_root(&self) -> PathBuf {
        self.path().join("worktrees")
    }
}

fn req(leaf: &str, base: &str, merge: &[&str]) -> WorktreeReq {
    WorktreeReq {
        station: StationId(1),
        project: "demo".to_string(),
        branch: format!("pelhaim/demo/{leaf}"),
        path_leaf: leaf.to_string(),
        base: base.to_string(),
        merge: merge.iter().map(|s| s.to_string()).collect(),
    }
}

fn ready(o: WorktreeOutcome) -> (PathBuf, RefSnapshot) {
    match o {
        WorktreeOutcome::Ready { path, refs } => (path, refs),
        other => panic!("expected Ready, got {other:?}"),
    }
}

fn failed(o: WorktreeOutcome) -> String {
    match o {
        WorktreeOutcome::Failed(why) => why,
        other => panic!("expected Failed, got {other:?}"),
    }
}

#[tokio::test]
async fn worktree_on_new_branch_from_base() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let main_sha = s.rev(&root, "main");
    let git = s.git_for(&root, "main");

    let (path, refs) = ready(git.prepare(&req("s1-1", "main", &[]), &s.wt_root()).await);

    assert_eq!(path, s.wt_root().join("demo").join("s1-1"));
    assert_eq!(
        s.git(&path, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "pelhaim/demo/s1-1"
    );
    assert_eq!(s.rev(&path, "HEAD"), main_sha);
    assert_eq!(refs.refs.get("refs/heads/main"), Some(&main_sha));
    assert!(!refs.root_status.is_empty());
    assert_eq!(s.git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]), "main");
    assert_eq!(s.rev(&root, "main"), main_sha);
}

#[tokio::test]
async fn dependant_branches_off_predecessor_branch() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let main_sha = s.rev(&root, "main");
    let git = s.git_for(&root, "main");
    let (p1, _) = ready(git.prepare(&req("s1-1", "main", &[]), &s.wt_root()).await);
    let s1_tip = s.commit(&p1, "one.txt", "one\n", "step one");

    let (p2, _) = ready(
        git.prepare(&req("s2-2", "pelhaim/demo/s1-1", &[]), &s.wt_root())
            .await,
    );

    assert_eq!(s.rev(&p2, "HEAD"), s1_tip);
    assert!(p2.join("one.txt").is_file());
    assert_eq!(s.rev(&root, "main"), main_sha);
}

#[tokio::test]
async fn second_predecessor_merged_cleanly() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let main_sha = s.rev(&root, "main");
    let git = s.git_for(&root, "main");
    let (p1, _) = ready(git.prepare(&req("a-1", "main", &[]), &s.wt_root()).await);
    let a_tip = s.commit(&p1, "a.txt", "a\n", "a");
    let (p2, _) = ready(git.prepare(&req("b-2", "main", &[]), &s.wt_root()).await);
    let b_tip = s.commit(&p2, "b.txt", "b\n", "b");

    let (p3, _) = ready(
        git.prepare(
            &req("c-3", "pelhaim/demo/a-1", &["pelhaim/demo/b-2"]),
            &s.wt_root(),
        )
        .await,
    );

    assert!(p3.join("a.txt").is_file() && p3.join("b.txt").is_file());
    let parents = s.git(&p3, &["rev-list", "--parents", "-n", "1", "HEAD"]);
    let parents: Vec<&str> = parents.split_whitespace().skip(1).collect();
    assert_eq!(parents, [a_tip.as_str(), b_tip.as_str()], "a --no-ff merge");
    assert_eq!(s.rev(&root, "main"), main_sha);
    assert_eq!(s.rev(&root, "pelhaim/demo/a-1"), a_tip);
    assert_eq!(s.rev(&root, "pelhaim/demo/b-2"), b_tip);
}

#[tokio::test]
async fn conflicting_predecessors_report_files_and_abort() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let git = s.git_for(&root, "main");
    let (p1, _) = ready(git.prepare(&req("a-1", "main", &[]), &s.wt_root()).await);
    let a_tip = s.commit(&p1, "README.md", "from a\n", "a");
    let (p2, _) = ready(git.prepare(&req("b-2", "main", &[]), &s.wt_root()).await);
    s.commit(&p2, "README.md", "from b\n", "b");

    let out = git
        .prepare(
            &req("c-3", "pelhaim/demo/a-1", &["pelhaim/demo/b-2"]),
            &s.wt_root(),
        )
        .await;

    let WorktreeOutcome::Conflict { path, other, files } = out else {
        panic!("expected Conflict, got {out:?}");
    };
    assert_eq!(path, s.wt_root().join("demo").join("c-3"));
    assert_eq!(other, "pelhaim/demo/b-2");
    assert_eq!(files, ["README.md"]);
    assert!(
        !s.run(&path, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
            .status
            .success(),
        "the merge was aborted"
    );
    assert_eq!(s.git(&path, &["status", "--porcelain"]), "");
    assert_eq!(s.rev(&path, "HEAD"), a_tip);
}

#[tokio::test]
async fn retry_merge_after_conflict_resolved_upstream() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let git = s.git_for(&root, "main");
    let (p1, _) = ready(git.prepare(&req("a-1", "main", &[]), &s.wt_root()).await);
    s.commit(&p1, "README.md", "from a\n", "a");
    let (p2, _) = ready(git.prepare(&req("b-2", "main", &[]), &s.wt_root()).await);
    s.commit(&p2, "README.md", "from b\n", "b");
    let r = req("c-3", "pelhaim/demo/a-1", &["pelhaim/demo/b-2"]);
    let WorktreeOutcome::Conflict { path, .. } = git.prepare(&r, &s.wt_root()).await else {
        panic!("expected Conflict");
    };

    // Still conflicting: the retry reports the conflict again and leaves no merge behind.
    let again = git.retry_merge(&r, &path).await;
    assert!(
        matches!(again, WorktreeOutcome::Conflict { .. }),
        "{again:?}"
    );

    s.commit(&p2, "README.md", "from a\n", "b agrees with a");
    let (p3, _) = ready(git.retry_merge(&r, &path).await);
    assert_eq!(p3, path);
    assert_eq!(
        s.git(&path, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "pelhaim/demo/c-3"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("README.md")).unwrap(),
        "from a\n"
    );
}

#[tokio::test]
async fn retry_merge_refuses_an_unfinished_merge_and_a_foreign_path() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let git = s.git_for(&root, "main");
    let (p1, _) = ready(git.prepare(&req("a-1", "main", &[]), &s.wt_root()).await);
    s.commit(&p1, "README.md", "from a\n", "a");
    let (p2, _) = ready(git.prepare(&req("b-2", "main", &[]), &s.wt_root()).await);
    s.commit(&p2, "README.md", "from b\n", "b");
    let r = req("c-3", "pelhaim/demo/a-1", &["pelhaim/demo/b-2"]);
    let WorktreeOutcome::Conflict { path, .. } = git.prepare(&r, &s.wt_root()).await else {
        panic!("expected Conflict");
    };

    // The owner started resolving by hand: pelhaim must not abort that work.
    assert!(
        !s.run(&path, &["merge", "--no-edit", "pelhaim/demo/b-2"])
            .status
            .success()
    );
    std::fs::write(path.join("README.md"), "owner's resolution\n").unwrap();
    failed(git.retry_merge(&r, &path).await);
    assert!(
        s.run(&path, &["rev-parse", "-q", "--verify", "MERGE_HEAD"])
            .status
            .success(),
        "the owner's merge is still in progress"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("README.md")).unwrap(),
        "owner's resolution\n"
    );

    let other = s.repo("elsewhere", "main");
    failed(git.retry_merge(&r, &other).await);
    failed(git.retry_merge(&req("a-1", "main", &[]), &p2).await);
}

#[tokio::test]
async fn existing_branch_is_refused_not_forced() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let git = s.git_for(&root, "main");

    let old = s.commit(&root, "x.txt", "x\n", "x");
    s.git(&root, &["branch", "pelhaim/demo/s1-1", "HEAD~1"]);
    let before = s.rev(&root, "pelhaim/demo/s1-1");
    let why = failed(git.prepare(&req("s1-1", "main", &[]), &s.wt_root()).await);
    assert!(why.contains("pelhaim/demo/s1-1"), "{why}");
    assert_eq!(s.rev(&root, "pelhaim/demo/s1-1"), before);
    assert_ne!(before, old);
    assert!(!s.wt_root().join("demo").join("s1-1").exists());

    // An existing path, even an empty directory git itself would accept, is refused.
    let taken = s.wt_root().join("demo").join("s2-2");
    std::fs::create_dir_all(&taken).unwrap();
    let why = failed(git.prepare(&req("s2-2", "main", &[]), &s.wt_root()).await);
    assert!(why.contains("s2-2"), "{why}");
    assert!(!s.has_branch(&root, "pelhaim/demo/s2-2"));
    assert_eq!(std::fs::read_dir(&taken).unwrap().count(), 0);

    // A re-run of the same request leaves the first worktree and its work alone.
    let (p3, _) = ready(git.prepare(&req("s3-3", "main", &[]), &s.wt_root()).await);
    std::fs::write(p3.join("wip.txt"), "unsaved work\n").unwrap();
    failed(git.prepare(&req("s3-3", "main", &[]), &s.wt_root()).await);
    assert_eq!(
        std::fs::read_to_string(p3.join("wip.txt")).unwrap(),
        "unsaved work\n"
    );
}

#[tokio::test]
async fn root_not_a_repo_fails_cleanly() {
    let s = Sandbox::new();
    let plain = s.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    let git = s.git_for(&plain, "main");
    let why = failed(git.prepare(&req("s1-1", "main", &[]), &s.wt_root()).await);
    assert!(!why.is_empty());
    assert!(!s.wt_root().join("demo").join("s1-1").exists());

    let missing = s.git_for(&s.path().join("missing"), "main");
    failed(
        missing
            .prepare(&req("s1-1", "main", &[]), &s.wt_root())
            .await,
    );

    let bare = s.path().join("bare.git");
    s.git(s.path(), &["init", "-q", "--bare", bare.to_str().unwrap()]);
    let bare_git = s.git_for(&bare, "main");
    failed(
        bare_git
            .prepare(&req("s1-1", "main", &[]), &s.wt_root())
            .await,
    );
    assert!(!s.wt_root().join("demo").join("s1-1").exists());
}

#[tokio::test]
async fn base_branch_master_supported() {
    let s = Sandbox::new();
    let root = s.repo("proj", "master");
    let master_sha = s.rev(&root, "master");
    let git = s.git_for(&root, "master");

    let (path, refs) = ready(git.prepare(&req("s1-1", "master", &[]), &s.wt_root()).await);
    assert_eq!(s.rev(&path, "HEAD"), master_sha);
    assert_eq!(refs.refs.get("refs/heads/master"), Some(&master_sha));
    assert!(!refs.refs.contains_key("refs/heads/main"));

    let mut onto_base = req("s2-2", "master", &[]);
    onto_base.branch = "master".to_string();
    failed(git.prepare(&onto_base, &s.wt_root()).await);
    assert_eq!(s.rev(&root, "master"), master_sha);
}

#[tokio::test]
async fn refuses_base_or_unprefixed_branch() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let main_sha = s.rev(&root, "main");
    let git = s.git_for(&root, "main");

    let mut base = req("s1-1", "main", &[]);
    base.branch = "main".to_string();
    let why = failed(git.prepare(&base, &s.wt_root()).await);
    assert!(why.contains("main"), "{why}");

    let mut unprefixed = req("s2-2", "main", &[]);
    unprefixed.branch = "feature/s2-2".to_string();
    let why = failed(git.prepare(&unprefixed, &s.wt_root()).await);
    assert!(why.contains("pelhaim/"), "{why}");
    assert!(!s.has_branch(&root, "feature/s2-2"));

    for leaf in ["../escape", "a/b", "..", ""] {
        let mut bad = req("s3-3", "main", &[]);
        bad.path_leaf = leaf.to_string();
        failed(git.prepare(&bad, &s.wt_root()).await);
    }
    let mut option_like = req("s4-4", "-main", &[]);
    option_like.merge = vec!["--abort".to_string()];
    failed(git.prepare(&option_like, &s.wt_root()).await);
    assert!(!s.has_branch(&root, "pelhaim/demo/s4-4"));

    assert_eq!(s.rev(&root, "main"), main_sha);
    assert!(
        !s.wt_root().join("demo").exists() || {
            std::fs::read_dir(s.wt_root().join("demo")).unwrap().count() == 0
        }
    );
}

#[tokio::test]
async fn moved_detects_commit_on_base_and_dirty_root() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let git = s.git_for(&root, "main");
    let (wt, before) = ready(git.prepare(&req("s1-1", "main", &[]), &s.wt_root()).await);

    // The train's own work never counts as a move.
    s.commit(&wt, "train.txt", "t\n", "train work");
    assert_eq!(git.moved(&before).await.unwrap(), Vec::<String>::new());

    s.commit(&root, "base.txt", "b\n", "someone committed on main");
    assert_eq!(git.moved(&before).await.unwrap(), ["refs/heads/main"]);

    let before = git.snapshot().await.unwrap();
    std::fs::write(root.join("stray.txt"), "dirty\n").unwrap();
    assert_eq!(git.moved(&before).await.unwrap(), ["working tree"]);
}

/// Owner, 2026-12-21: an approved push while another station runs moves remote-tracking
/// refs only, and must not raise a "refs moved" violation.
#[tokio::test]
async fn remote_tracking_refs_never_count_as_moved() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let origin = s.path().join("origin.git");
    s.git(
        s.path(),
        &["init", "-q", "--bare", origin.to_str().unwrap()],
    );
    s.git(
        &root,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    s.git(&root, &["push", "-q", "origin", "main"]);
    let git = s.git_for(&root, "main");
    let (_, before) = ready(git.prepare(&req("s1-1", "main", &[]), &s.wt_root()).await);
    assert_eq!(before.refs.keys().collect::<Vec<_>>(), ["refs/heads/main"]);

    let (other, _) = ready(git.prepare(&req("s2-2", "main", &[]), &s.wt_root()).await);
    s.commit(&other, "b.txt", "b\n", "the other station's work");
    s.git(&root, &["push", "-q", "-u", "origin", "pelhaim/demo/s2-2"]);
    let head = s.rev(&root, "HEAD");
    s.git(&root, &["update-ref", "refs/remotes/origin/main", &head]);
    let tracking = [
        "show-ref",
        "--verify",
        "--quiet",
        "refs/remotes/origin/pelhaim/demo/s2-2",
    ];
    assert!(s.run(&root, &tracking).status.success());
    assert_eq!(git.moved(&before).await.unwrap(), Vec::<String>::new());

    // A snapshot stored before remote-tracking refs were left out.
    let mut stored = before.clone();
    stored
        .refs
        .insert("refs/remotes/origin/main".into(), "0".repeat(40));
    stored
        .refs
        .insert("refs/remotes/origin/gone".into(), "0".repeat(40));
    assert_eq!(git.moved(&stored).await.unwrap(), Vec::<String>::new());

    s.commit(&root, "base.txt", "b\n", "someone committed on main");
    assert_eq!(git.moved(&stored).await.unwrap(), ["refs/heads/main"]);
}

#[tokio::test]
async fn fill_pr_lists_commits_and_diffstat() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let git = s.git_for(&root, "main");
    let (wt, _) = ready(git.prepare(&req("s1-1", "main", &[]), &s.wt_root()).await);
    let first = s.commit(&wt, "one.txt", "one\n", "first step");
    let second = s.commit(&wt, "two.txt", "two\nlines\n", "second step");

    let mut pr = PrSpec {
        branch: "pelhaim/demo/s1-1".to_string(),
        base: "main".to_string(),
        title: "t".to_string(),
        body: "b".to_string(),
        commits: Vec::new(),
        diffstat: String::new(),
        head: String::new(),
        push_url: String::new(),
        open_pr: String::new(),
    };
    git.fill_pr(&mut pr).await.unwrap();

    assert_eq!(pr.commits.len(), 2);
    assert!(pr.commits[0].ends_with(" second step"), "{:?}", pr.commits);
    assert!(second.starts_with(pr.commits[0].split(' ').next().unwrap()));
    assert!(pr.commits[1].ends_with(" first step"), "{:?}", pr.commits);
    assert!(first.starts_with(pr.commits[1].split(' ').next().unwrap()));
    assert_eq!(pr.diffstat, "2 files changed, 3 insertions(+)");

    assert_eq!(
        git.diffstat(&wt, "main").await.unwrap(),
        "2 files changed, 3 insertions(+)"
    );
    let (clean, _) = ready(git.prepare(&req("s2-2", "main", &[]), &s.wt_root()).await);
    assert_eq!(git.diffstat(&clean, "main").await.unwrap(), "");
}

#[tokio::test]
async fn worktree_resolves_to_main_repo() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let git = s.git_for(&root, "main");
    let (wt, _) = ready(git.prepare(&req("s1-1", "main", &[]), &s.wt_root()).await);

    let found = pelhaim_adapters::observe::find_repo(&wt).expect("worktree resolves");
    assert_eq!(found.root, std::fs::canonicalize(&root).unwrap());
    assert_eq!(found.name, "proj");
}

#[tokio::test]
async fn remove_worktree_never_forces() {
    let s = Sandbox::new();
    let root = s.repo("proj", "main");
    let git = s.git_for(&root, "main");
    let (wt, _) = ready(git.prepare(&req("s1-1", "main", &[]), &s.wt_root()).await);

    std::fs::write(wt.join("wip.txt"), "unsaved\n").unwrap();
    assert!(git.remove_worktree(&wt).await.is_err());
    assert!(wt.join("wip.txt").is_file());

    std::fs::remove_file(wt.join("wip.txt")).unwrap();
    git.remove_worktree(&wt).await.unwrap();
    assert!(!wt.exists());
    assert!(
        s.has_branch(&root, "pelhaim/demo/s1-1"),
        "the branch outlives its worktree"
    );
}
