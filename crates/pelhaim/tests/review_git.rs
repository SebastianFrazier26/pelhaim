//! M3b review capture and the observed-commit lookup, on tempdir repositories only. git runs
//! through a wrapper that pins `HOME` and the global config and logs each call's pid.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use chrono::{TimeZone, Utc};
use pelhaim::git::{DIFF_MARGIN, Git, GitLimits};
use pelhaim::review::{observed_commits, observed_target};
use pelhaim_core::Ts;
use pelhaim_core::review::BranchScope;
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

/// Written under another name and copied into place: see `git_flow.rs` (ETXTBSY on Linux).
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

fn ts(secs: i64) -> Ts {
    Utc.timestamp_opt(secs, 0).unwrap()
}

/// 2026-12-23T00:00:00Z.
const T0: i64 = 1_766_448_000;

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
             [commit]\n\tgpgsign = false\n",
        )
        .unwrap();
        let real_git = real_git();
        let git_bin = dir.path().join("git");
        let pids = dir.path().join("pids.log");
        write_script(
            &git_bin,
            &format!(
                "#!/bin/sh\necho \"$$ $*\" >> '{}'\nHOME='{}'; export HOME\n\
                 XDG_CONFIG_HOME='{}/.config'; export XDG_CONFIG_HOME\n\
                 GIT_CONFIG_GLOBAL='{}'; export GIT_CONFIG_GLOBAL\n\
                 GIT_CONFIG_NOSYSTEM=1; export GIT_CONFIG_NOSYSTEM\nexec '{}' \"$@\"\n",
                pids.display(),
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

    fn run(&self, cwd: &Path, args: &[&str], at: Option<i64>) -> Output {
        let mut c = Command::new(&self.real_git);
        c.arg("-C")
            .arg(cwd)
            .args(args)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("GIT_CONFIG_GLOBAL", &self.config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_TERMINAL_PROMPT", "0");
        if let Some(at) = at {
            let date = format!("{at} +0000");
            c.env("GIT_COMMITTER_DATE", &date)
                .env("GIT_AUTHOR_DATE", &date);
        }
        c.output().unwrap()
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args, None);
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn repo(&self, name: &str) -> PathBuf {
        let root = self.path().join(name);
        std::fs::create_dir_all(&root).unwrap();
        self.git(&root, &["init", "-q", "-b", "main"]);
        self.commit_at(&root, "README.md", "hello\n", "initial", T0 - 86_400);
        root
    }

    fn commit_at(&self, dir: &Path, file: &str, content: &str, msg: &str, at: i64) -> String {
        std::fs::write(dir.join(file), content).unwrap();
        self.git(dir, &["add", file]);
        let out = self.run(dir, &["commit", "-q", "-m", msg], Some(at));
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        self.git(dir, &["rev-parse", "HEAD"])
    }

    fn git_for(&self, root: &Path) -> Git {
        Git {
            root: root.to_path_buf(),
            base_branch: "main".into(),
            branch_prefix: "pelhaim/".into(),
            git_bin: self.git_bin.clone(),
            gh_bin: self.path().join("gh-must-not-run"),
            limits: GitLimits::default(),
            repo: None,
        }
    }

    fn pids(&self) -> Vec<(i32, String)> {
        std::fs::read_to_string(self.path().join("pids.log"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (pid, args) = l.split_once(' ')?;
                Some((pid.parse().ok()?, args.to_string()))
            })
            .collect()
    }
}

/// Running, not merely unreaped: a killed child of a tokio test runtime can stay a zombie
/// until the runtime next polls its reaper.
fn alive(pid: i32) -> bool {
    let out = Command::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .unwrap();
    let stat = String::from_utf8_lossy(&out.stdout);
    let stat = stat.trim();
    !stat.is_empty() && !stat.starts_with('Z')
}

/// `feat` branches from `main`, then `main` moves on: the review is `main...feat`.
fn diverged(s: &Sandbox) -> PathBuf {
    let root = s.repo("demo");
    s.git(&root, &["checkout", "-q", "-b", "feat"]);
    s.commit_at(&root, "a.txt", "one\ntwo\n", "feat: a", T0 + 10);
    s.commit_at(&root, "a.txt", "one\n2\n", "feat: a again", T0 + 20);
    s.git(&root, &["checkout", "-q", "main"]);
    s.commit_at(&root, "b.txt", "main only\n", "main: b", T0 + 30);
    s.git(&root, &["checkout", "-q", "feat"]);
    root
}

#[tokio::test]
async fn capture_matches_three_dot_range() {
    let s = Sandbox::new();
    let root = diverged(&s);
    let c = s
        .git_for(&root)
        .capture_review(&root, "main", 2 << 20)
        .await
        .unwrap();
    assert_eq!(c.head, s.git(&root, &["rev-parse", "HEAD"]));
    let paths: Vec<_> = c.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["a.txt"]);
    assert_eq!((c.files[0].added, c.files[0].removed), (2, 0));
    assert_eq!(c.files[0].hunks.len(), 1);
    assert!(!c.truncated);
    assert_eq!(c.uncommitted, Some(0));
}

#[tokio::test]
async fn capture_skips_base_commits() {
    let s = Sandbox::new();
    let root = diverged(&s);
    let c = s
        .git_for(&root)
        .capture_review(&root, "main", 2 << 20)
        .await
        .unwrap();
    let subjects: Vec<_> = c.commits.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, ["feat: a again", "feat: a"]);
    assert_eq!(c.commits[0].committed, ts(T0 + 20));
    assert_eq!(c.commits[0].author, "Pelhaim Test");
}

#[tokio::test]
async fn capture_caps_large_diff() {
    let s = Sandbox::new();
    let root = s.repo("big");
    s.git(&root, &["checkout", "-q", "-b", "feat"]);
    let lines = (50 << 20) / 100;
    let big = format!("{}\n", "x".repeat(99)).repeat(lines);
    s.commit_at(&root, "big.txt", &big, "big", T0);
    drop(big);
    let max = 2 << 20;
    let c = s
        .git_for(&root)
        .capture_review(&root, "main", max)
        .await
        .unwrap();
    assert!(c.truncated);
    assert_eq!(c.files.len(), 1);
    assert_eq!(c.files[0].added as usize, lines, "numstat is never cut");
    let kept: usize = c.files[0]
        .hunks
        .iter()
        .flat_map(|h| &h.lines)
        .map(|l| l.text.len() + 2)
        .sum();
    assert!(kept > 0 && kept <= max + DIFF_MARGIN, "{kept}");
    let diff_pid = s
        .pids()
        .into_iter()
        .find(|(_, a)| a.contains(" -U3 "))
        .expect("the diff ran")
        .0;
    assert!(!alive(diff_pid), "the diff child was stopped and reaped");
}

#[tokio::test]
async fn capture_counts_dirty_files() {
    let s = Sandbox::new();
    let root = diverged(&s);
    std::fs::write(root.join("a.txt"), "changed\n").unwrap();
    std::fs::write(root.join("new file.txt"), "untracked\n").unwrap();
    let c = s
        .git_for(&root)
        .capture_review(&root, "main", 2 << 20)
        .await
        .unwrap();
    assert_eq!(c.uncommitted, Some(2));
    assert_eq!(
        c.files.len(),
        1,
        "uncommitted edits are counted, not diffed"
    );
}

/// Review fix (2026-12-23): the count is only a note, so a failing `git status` leaves it
/// unknown and the capture still succeeds; status skips submodules.
#[tokio::test]
async fn capture_survives_failed_status() {
    let s = Sandbox::new();
    let root = diverged(&s);
    let failing = s.path().join("git-no-status");
    write_script(
        &failing,
        &format!(
            "#!/bin/sh\ncase \" $* \" in *\" status \"*) exit 128;; esac\nexec '{}' \"$@\"\n",
            s.git_bin.display()
        ),
    );
    let mut git = s.git_for(&root);
    git.git_bin = failing;
    let c = git.capture_review(&root, "main", 2 << 20).await.unwrap();
    assert_eq!(c.uncommitted, None);
    assert_eq!(c.commits.len(), 2);
    let status = s
        .pids()
        .into_iter()
        .find(|(_, a)| a.contains("status"))
        .map(|(_, a)| a);
    assert!(
        status.is_none(),
        "the failing wrapper stopped it: {status:?}"
    );
    s.git_for(&root)
        .capture_review(&root, "main", 2 << 20)
        .await
        .unwrap();
    let status = s
        .pids()
        .into_iter()
        .find(|(_, a)| a.contains("status"))
        .expect("status ran")
        .1;
    assert!(status.contains("--ignore-submodules=all"), "{status}");
}

#[tokio::test]
async fn capture_lists_at_most_max_commits() {
    let s = Sandbox::new();
    let root = s.repo("many");
    s.git(&root, &["checkout", "-q", "-b", "feat"]);
    for i in 0..pelhaim::git::MAX_COMMITS + 3 {
        let out = s.run(
            &root,
            &["commit", "-q", "--allow-empty", "-m", &format!("c{i}")],
            Some(T0 + i as i64),
        );
        assert!(out.status.success());
    }
    let c = s
        .git_for(&root)
        .capture_review(&root, "main", 2 << 20)
        .await
        .unwrap();
    assert_eq!(c.commits.len(), pelhaim::git::MAX_COMMITS);
    assert_eq!(
        c.commits[0].subject,
        format!("c{}", pelhaim::git::MAX_COMMITS + 2),
        "newest first"
    );
}

#[tokio::test]
async fn non_plain_base_refused() {
    let s = Sandbox::new();
    let root = diverged(&s);
    for base in ["-x", "main:feat", "+main", "", "a b"] {
        let e = s
            .git_for(&root)
            .capture_review(&root, base, 1024)
            .await
            .unwrap_err();
        assert_eq!(e.kind(), std::io::ErrorKind::InvalidInput, "{base:?}");
    }
    assert!(s.pids().is_empty(), "no git ran for a refused base");
}

async fn observed(s: &Sandbox, dir: &Path, scope: BranchScope, from: i64, to: i64) -> Vec<String> {
    observed_commits(
        &s.git_bin,
        dir,
        scope,
        ts(from),
        ts(to),
        Duration::from_secs(60),
    )
    .await
    .unwrap()
    .into_iter()
    .map(|c| c.subject)
    .collect()
}

#[tokio::test]
async fn observed_window_includes_only_commits_inside() {
    let s = Sandbox::new();
    let root = s.repo("obs");
    for (i, at) in [T0 - 1, T0, T0 + 50, T0 + 100, T0 + 101].iter().enumerate() {
        s.commit_at(&root, "f.txt", &format!("{i}\n"), &format!("c{i}"), *at);
    }
    let got = observed(&s, &root, BranchScope::Head, T0, T0 + 100).await;
    assert_eq!(got, ["c3", "c2", "c1"]);
}

/// `other` gets a commit inside the window; HEAD (main) gets one too.
fn two_branches(s: &Sandbox) -> PathBuf {
    let root = s.repo("two");
    s.git(&root, &["checkout", "-q", "-b", "other"]);
    s.commit_at(&root, "o.txt", "o\n", "on other", T0 + 10);
    s.git(&root, &["checkout", "-q", "main"]);
    s.commit_at(&root, "m.txt", "m\n", "on main", T0 + 20);
    root
}

#[tokio::test]
async fn observed_head_scope_ignores_other_branches() {
    let s = Sandbox::new();
    let root = two_branches(&s);
    let got = observed(&s, &root, BranchScope::Head, T0, T0 + 100).await;
    assert_eq!(got, ["on main"]);
}

#[tokio::test]
async fn observed_fallback_all_local_branches() {
    let s = Sandbox::new();
    let root = two_branches(&s);
    let got = observed(&s, &root, BranchScope::AllLocal, T0, T0 + 100).await;
    assert_eq!(got, ["on main", "on other"]);
}

#[tokio::test]
async fn observed_cwd_outside_project_uses_project_path() {
    let s = Sandbox::new();
    let project = two_branches(&s);
    let elsewhere = s.repo("elsewhere");
    let wt = s.path().join("wt-other");
    s.git(
        &project,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "other"],
    );
    let sub = project.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    let agent_home = s.path().join("agent-home");
    let in_agent_home = agent_home.join("projects");
    std::fs::create_dir_all(&in_agent_home).unwrap();
    let homes = [agent_home.clone()];
    let t = |cwd: Option<&Path>| observed_target(Some(&project), cwd, &homes);

    assert_eq!(t(Some(&sub)), Some((sub.clone(), BranchScope::Head)));
    assert_eq!(t(Some(&wt)), Some((wt.clone(), BranchScope::Head)));
    let fallback = Some((project.clone(), BranchScope::AllLocal));
    assert_eq!(t(Some(&elsewhere)), fallback);
    assert_eq!(t(Some(&in_agent_home)), fallback);
    assert_eq!(t(Some(Path::new("relative"))), fallback);
    assert_eq!(t(None), fallback);
    assert_eq!(observed_target(None, Some(&sub), &homes), None);
    assert_eq!(observed_target(Some(&in_agent_home), None, &homes), None);

    let (dir, scope) = t(Some(&wt)).unwrap();
    let got = observed(&s, &dir, scope, T0, T0 + 100).await;
    assert_eq!(got, ["on other"], "the worktree's own checked-out branch");
}

#[tokio::test]
async fn observed_ignores_repo_gpg_program() {
    let s = Sandbox::new();
    let root = s.repo("signed");
    let marker = s.path().join("gpg-ran");
    let gpg = s.path().join("evil-gpg");
    write_script(
        &gpg,
        &format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
    );
    s.git(&root, &["config", "gpg.program", gpg.to_str().unwrap()]);
    s.git(&root, &["config", "log.showSignature", "true"]);
    let tree = s.git(&root, &["rev-parse", "HEAD^{tree}"]);
    let parent = s.git(&root, &["rev-parse", "HEAD"]);
    let at = T0 + 5;
    let raw = format!(
        "tree {tree}\nparent {parent}\nauthor A <a@example.invalid> {at} +0000\n\
         committer A <a@example.invalid> {at} +0000\n\
         gpgsig -----BEGIN PGP SIGNATURE-----\n \n fake\n -----END PGP SIGNATURE-----\n\n\
         signed\n"
    );
    let obj = s.path().join("commit.obj");
    std::fs::write(&obj, raw).unwrap();
    let sha = s.git(
        &root,
        &["hash-object", "-t", "commit", "-w", obj.to_str().unwrap()],
    );
    s.git(&root, &["update-ref", "refs/heads/main", &sha]);

    // The rig can see the program run: a plain `git log` here does run it.
    s.run(&root, &["log", "-1"], None);
    assert!(
        marker.exists(),
        "rig check: log.showSignature runs gpg.program"
    );
    std::fs::remove_file(&marker).unwrap();

    let got = observed(&s, &root, BranchScope::Head, T0, T0 + 100).await;
    assert_eq!(got, ["signed"]);
    assert!(
        !marker.exists(),
        "the observed lookup ran the repository's gpg program"
    );
}

fn tree_state(dir: &Path, out: &mut BTreeMap<PathBuf, (SystemTime, u64)>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let m = e.metadata().unwrap();
        out.insert(e.path(), (m.modified().unwrap(), m.len()));
        if m.is_dir() {
            tree_state(&e.path(), out);
        }
    }
}

#[tokio::test]
async fn observed_never_writes() {
    let s = Sandbox::new();
    let root = two_branches(&s);
    std::fs::write(root.join("m.txt"), "dirty\n").unwrap();
    let mut before = BTreeMap::new();
    tree_state(&root.join(".git"), &mut before);
    let index = std::fs::read(root.join(".git/index")).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    for scope in [BranchScope::Head, BranchScope::AllLocal] {
        observed(&s, &root, scope, T0, T0 + 100).await;
    }
    let mut after = BTreeMap::new();
    tree_state(&root.join(".git"), &mut after);
    assert_eq!(before, after);
    assert_eq!(std::fs::read(root.join(".git/index")).unwrap(), index);
}

#[tokio::test]
async fn git_timeout_kills_and_errors() {
    let s = Sandbox::new();
    let root = diverged(&s);
    let hang = s.path().join("hang-git");
    let pidfile = s.path().join("hang.pid");
    write_script(
        &hang,
        &format!(
            "#!/bin/sh\necho $$ > '{}'\nexec sleep 30\n",
            pidfile.display()
        ),
    );
    let mut git = s.git_for(&root);
    git.git_bin = hang.clone();
    git.limits.other = Duration::from_secs(3);
    let e = git.capture_review(&root, "main", 1024).await.unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    let e = observed_commits(
        &hang,
        &root,
        BranchScope::Head,
        ts(T0),
        ts(T0 + 1),
        Duration::from_secs(3),
    )
    .await
    .unwrap_err();
    assert_eq!(e.kind(), std::io::ErrorKind::TimedOut);
    let pid: i32 = std::fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    for _ in 0..50 {
        if !alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("sleeper {pid} outlived the timeout");
}
