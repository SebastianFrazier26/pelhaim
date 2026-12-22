use crate::config::{ApprovalCfg, Config, Rule};

/// Hard denies on every launched Claude, whatever the policy says: push, PRs and
/// merges go only through pelhaim's own owner-approved flow (§7.8). A second layer since
/// 2026-12-21: the train's environment (`train_env`) is what actually stops a push, since a
/// pattern misses forms such as `sh -c 'git push'`. Every `gh` command is denied: inside a
/// train it has no credentials anyway.
pub const CLAUDE_DISALLOWED: &[&str] = &[
    "Bash(git push *)",
    "Bash(git -C * push *)",
    "Bash(env git push *)",
    // `send-pack` ignores `pushInsteadOf`, and a `gh` called by path skips the stand-in.
    "Bash(git send-pack *)",
    "Bash(git -C * send-pack *)",
    "Bash(git-send-pack *)",
    "Bash(gh *)",
    "Bash(*/gh *)",
    "Bash(git merge *)",
];

/// The classes Claude's auto mode and Codex's `--approve-for-me` let through on
/// their own. An `ask` on any of them needs a CLI mode that actually asks.
const AUTO_CLASSES: [&str; 4] = [
    "read_only",
    "worktree_write",
    "worktree_exec",
    "git_train_branch",
];

/// Loosening these draws the red badge on the line label (§10.1).
const BADGE_CLASSES: [&str; 3] = ["outside_worktree", "secrets", "destructive"];

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Policy {
    pub rules: ApprovalCfg,
    pub loosened: Vec<&'static str>,
}

impl Policy {
    /// The first in-worktree class set to `deny`: a train could do no work, so
    /// the launch is refused instead of started.
    pub fn launch_refusal(&self) -> Option<String> {
        self.auto_classes()
            .find(|(_, r)| *r == Rule::Deny)
            .map(|(name, _)| {
                format!("approval.{name} = \"deny\" leaves a train no way to work; set it to allow or ask")
            })
    }

    fn auto_classes(&self) -> impl Iterator<Item = (&'static str, Rule)> {
        self.rules
            .classes()
            .into_iter()
            .filter(|(name, _)| AUTO_CLASSES.contains(name))
    }

    fn asks_in_worktree(&self) -> bool {
        self.auto_classes().any(|(_, r)| r == Rule::Ask)
    }
}

/// `loosened` compares against the §10.1 defaults rather than `[approval]`, so a
/// global loosening badges every line, not only lines with an override.
pub fn resolve(cfg: &Config, slug: &str) -> Policy {
    let rules = match cfg.project_overrides.get(slug) {
        Some(o) => cfg.approval.with_override(&o.approval),
        None => cfg.approval,
    };
    let defaults = ApprovalCfg::default().classes();
    let loosened = rules
        .classes()
        .into_iter()
        .zip(defaults)
        .filter(|((name, rule), (_, default))| {
            BADGE_CLASSES.contains(name) && rule.looser_than(*default)
        })
        .map(|((name, _), _)| name)
        .collect();
    Policy { rules, loosened }
}

/// S2: only `--permission-prompt-tool stdio` (hidden from `--help`) reaches the
/// host; `--permission-prompts host` alone auto-denies like `none`. S4: auto mode
/// does not enforce the outside-worktree classes; the owner accepted that.
pub fn claude_permission_args(p: &Policy) -> Vec<String> {
    let mut args: Vec<String> = if p.asks_in_worktree() {
        [
            "--permission-mode",
            "manual",
            "--permission-prompt-tool",
            "stdio",
        ]
    } else {
        ["--permission-mode", "auto", "--permission-prompts", "none"]
    }
    .map(String::from)
    .to_vec();
    args.push("--disallowedTools".into());
    args.extend(CLAUDE_DISALLOWED.iter().map(|t| t.to_string()));
    if p.asks_in_worktree() {
        args.push("AskUserQuestion".into());
    }
    args
}

/// S13: `codex exec` rejects `-s` together with `--approve-for-me`, which
/// already implies the workspace-write sandbox with network off.
pub fn codex_permission_args(p: &Policy) -> Vec<String> {
    let mut args: Vec<String> = if p.asks_in_worktree() {
        vec!["-s".into(), "workspace-write".into()]
    } else {
        vec!["--approve-for-me".into()]
    };
    if p.rules.network == Rule::Allow {
        args.extend(["-c", "sandbox_workspace_write.network_access=true"].map(String::from));
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ApprovalOverride, ProjectEntry, ProjectOverride};

    #[test]
    fn send_pack_and_gh_by_path_are_denied() {
        for t in [
            "Bash(git send-pack *)",
            "Bash(git -C * send-pack *)",
            "Bash(*/gh *)",
        ] {
            assert!(CLAUDE_DISALLOWED.contains(&t), "{t}");
        }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    fn policy(rules: ApprovalCfg) -> Policy {
        Policy {
            rules,
            loosened: Vec::new(),
        }
    }

    fn with_project(slug: &str) -> Config {
        let mut c = Config::default();
        c.project.push(ProjectEntry {
            slug: slug.into(),
            name: slug.into(),
            path: Some("/r".into()),
            repo: None,
            order: 0,
            log_section: None,
            color: None,
            base_branch: "main".into(),
            check: None,
            check_env: Vec::new(),
            park_when_blocked: false,
        });
        c
    }

    #[test]
    fn override_tightens_and_loosening_is_reported() {
        let mut c = with_project("sa");
        c.project_overrides.insert(
            "sa".into(),
            ProjectOverride {
                approval: ApprovalOverride {
                    network: Some(Rule::Deny),
                    worktree_exec: Some(Rule::Ask),
                    destructive: Some(Rule::Allow),
                    secrets: Some(Rule::Allow),
                    ..ApprovalOverride::default()
                },
            },
        );
        let p = resolve(&c, "sa");
        assert_eq!(p.rules.network, Rule::Deny);
        assert_eq!(p.rules.worktree_exec, Rule::Ask);
        assert_eq!(p.rules.destructive, Rule::Allow);
        assert_eq!(p.rules.outside_worktree, Rule::Ask);
        assert_eq!(p.loosened, ["secrets", "destructive"]);

        let other = resolve(&c, "elsewhere");
        assert_eq!(other.rules, ApprovalCfg::default());
        assert!(other.loosened.is_empty());

        // Network is not a badge class, and tightening never badges.
        c.approval.network = Rule::Allow;
        c.approval.outside_worktree = Rule::Deny;
        assert!(resolve(&c, "elsewhere").loosened.is_empty());
        // A global loosening of a badge class badges every line.
        c.approval.outside_worktree = Rule::Allow;
        assert_eq!(resolve(&c, "elsewhere").loosened, ["outside_worktree"]);
    }

    #[test]
    fn claude_auto_default_args() {
        let mut want = s(&[
            "--permission-mode",
            "auto",
            "--permission-prompts",
            "none",
            "--disallowedTools",
        ]);
        want.extend(s(CLAUDE_DISALLOWED));
        assert_eq!(
            claude_permission_args(&policy(ApprovalCfg::default())),
            want
        );

        // S4: outside-worktree classes do not change Claude's auto argv.
        let r = ApprovalCfg {
            network: Rule::Deny,
            outside_worktree: Rule::Allow,
            ..ApprovalCfg::default()
        };
        assert_eq!(claude_permission_args(&policy(r)), want);
    }

    #[test]
    fn claude_ask_on_worktree_write_uses_manual() {
        let mut want = s(&[
            "--permission-mode",
            "manual",
            "--permission-prompt-tool",
            "stdio",
            "--disallowedTools",
        ]);
        want.extend(s(CLAUDE_DISALLOWED));
        want.push("AskUserQuestion".into());
        let r = ApprovalCfg {
            worktree_write: Rule::Ask,
            ..ApprovalCfg::default()
        };
        let args = claude_permission_args(&policy(r));
        assert_eq!(args, want);
        assert!(!args.iter().any(|a| a == "--permission-prompts"));
    }

    #[test]
    fn codex_default_args() {
        assert_eq!(
            codex_permission_args(&policy(ApprovalCfg::default())),
            ["--approve-for-me"]
        );
        let mut r = ApprovalCfg {
            network: Rule::Allow,
            ..ApprovalCfg::default()
        };
        assert_eq!(
            codex_permission_args(&policy(r)),
            [
                "--approve-for-me",
                "-c",
                "sandbox_workspace_write.network_access=true"
            ]
        );
        r.worktree_exec = Rule::Ask;
        assert_eq!(
            codex_permission_args(&policy(r)),
            [
                "-s",
                "workspace-write",
                "-c",
                "sandbox_workspace_write.network_access=true"
            ]
        );
    }

    #[test]
    fn deny_on_a_worktree_class_refuses_launch() {
        assert_eq!(policy(ApprovalCfg::default()).launch_refusal(), None);
        let mut r = ApprovalCfg {
            network: Rule::Deny,
            ..ApprovalCfg::default()
        };
        assert_eq!(policy(r).launch_refusal(), None);
        r.worktree_write = Rule::Deny;
        let msg = policy(r).launch_refusal().unwrap();
        assert!(msg.contains("worktree_write"), "{msg}");
    }

    #[test]
    fn no_dangerous_flag_ever() {
        const DANGEROUS: [&str; 4] = [
            "--dangerously-skip-permissions",
            "bypassPermissions",
            "--dangerously-bypass-approvals-and-sandbox",
            "danger-full-access",
        ];
        let mut combos = 0;
        for i in 0..3usize.pow(8) {
            let pick = |k: u32| Rule::ALL[i / 3usize.pow(k) % 3];
            let r = ApprovalCfg {
                read_only: pick(0),
                worktree_write: pick(1),
                worktree_exec: pick(2),
                git_train_branch: pick(3),
                outside_worktree: pick(4),
                network: pick(5),
                secrets: pick(6),
                destructive: pick(7),
            };
            let p = policy(r);
            let claude = claude_permission_args(&p);
            let codex = codex_permission_args(&p);
            for a in claude.iter().chain(&codex) {
                assert!(!DANGEROUS.iter().any(|d| a.contains(d)), "{r:?}: {a}");
            }
            for deny in CLAUDE_DISALLOWED {
                assert!(claude.iter().any(|a| a == deny), "{r:?}");
            }
            let has = |f: &str| codex.iter().any(|a| a == f);
            assert!(has("--approve-for-me") != has("-s"), "{r:?}: {codex:?}");
            combos += 1;
        }
        assert_eq!(combos, 6561);
    }
}
