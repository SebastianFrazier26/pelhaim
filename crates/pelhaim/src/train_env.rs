//! Owner ruling 2026-12-21 (review finding A): nothing is pushed and no pull request is opened
//! unless the owner presses Approve in pelhaim. Underneath the permission patterns, every
//! launched train runs in an environment where git cannot push and gh holds no credentials.
//!
//! This is a strong hurdle, not a sandbox: an agent with a shell can still read credentials
//! the owner keeps on disk, call a binary by its absolute path, or undo these settings. What it
//! does stop, and what it does not, is listed in the design doc §7.8 (2026-12-21).
//! pelhaim's own approved push and `gh pr create` run in pelhaim's process environment, which
//! none of this touches.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

/// Appears in every refusal this produces, so pelhaim can spot a blocked attempt in a train's
/// tool output and show it on the board.
pub const BLOCKED_MARK: &str = pelhaim_core::PUSH_BLOCKED_MARK;
/// Every push URL is rewritten to start with this path, which can never be a repository.
pub const DEAD_URL: &str = "/dev/null/pelhaim-push-blocked/";
pub const BLOCKED_TOKEN: &str = "pelhaim-push-blocked-no-credentials";
/// `gh help environment` (gh 2.x, read 2026-12-21): tokens in precedence order; a set one
/// "takes precedence over previously stored credentials".
pub const GH_TOKEN_VARS: [&str; 4] = [
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
];
const REMOVED: [&str; 3] = ["SSH_AUTH_SOCK", "SSH_ASKPASS", "GH_REPO"];

pub const GH_SHIM: &str = "#!/bin/sh\n\
echo \"pelhaim-push-blocked: gh is not available inside a pelhaim train. Pushes and pull \
requests happen only after the owner approves them in pelhaim: call the request_push tool \
(Codex: end your turn with the request_push object) and carry on.\" >&2\n\
exit 1\n";

/// What the train's process gets on top of pelhaim's own environment: `Some` sets, `None`
/// removes.
pub type TrainEnv = Vec<(String, Option<OsString>)>;

/// Read from pelhaim's `Env` when the orchestrator starts.
#[derive(Clone, Debug, Default)]
pub struct Base {
    pub path: Option<String>,
    pub home: PathBuf,
    pub xdg_config_home: Option<String>,
    pub git_config_global: Option<String>,
    pub git_config_count: usize,
}

/// Writes `dir/bin/gh`, `dir/gh-config/` and `dir/gitconfig`, and returns the environment.
/// `push_urls` are the repository's explicit `remote.*.pushurl` values, which git's
/// `pushInsteadOf` does not rewrite.
pub fn prepare(dir: &Path, base: &Base, push_urls: &[String]) -> io::Result<TrainEnv> {
    let bin = dir.join("bin");
    let gh_config = dir.join("gh-config");
    pelhaim_store::private_dir(&bin)?;
    pelhaim_store::private_dir(&gh_config)?;
    write_exec(&bin.join("gh"), GH_SHIM)?;
    let gitconfig = dir.join("gitconfig");
    std::fs::write(&gitconfig, global_config(base, push_urls))?;

    let mut env: TrainEnv = Vec::new();
    let mut set = |k: &str, v: OsString| env.push((k.to_string(), Some(v)));
    let path = match &base.path {
        Some(p) => format!("{}:{p}", bin.display()),
        None => bin.display().to_string(),
    };
    set("PATH", path.into());
    set("GIT_CONFIG_GLOBAL", gitconfig.into_os_string());
    // Command-scope settings outrank the repository's own config, which is read after the
    // global file; they duplicate the global file's blocks on purpose.
    let entries = config_entries(push_urls);
    let first = base.git_config_count;
    for (i, (k, v)) in entries.iter().enumerate() {
        set(&format!("GIT_CONFIG_KEY_{}", first + i), k.into());
        set(&format!("GIT_CONFIG_VALUE_{}", first + i), v.into());
    }
    set(
        "GIT_CONFIG_COUNT",
        (first + entries.len()).to_string().into(),
    );
    set("GIT_TERMINAL_PROMPT", "0".into());
    set("GIT_ASKPASS", "false".into());
    for k in GH_TOKEN_VARS {
        set(k, BLOCKED_TOKEN.into());
    }
    set("GH_CONFIG_DIR", gh_config.into_os_string());
    set("GH_PROMPT_DISABLED", "1".into());
    for k in REMOVED {
        env.push((k.to_string(), None));
    }
    Ok(env)
}

/// `(key, value)` pairs: every push URL is rewritten to `DEAD_URL` (an empty prefix matches
/// any URL, a remote added later included), an explicit push URL too, and every credential
/// helper is dropped (an empty `credential.helper` resets the list).
pub fn config_entries(push_urls: &[String]) -> Vec<(String, String)> {
    let key = |what: &str| format!("url.{DEAD_URL}.{what}");
    let mut out = vec![(key("pushInsteadOf"), String::new())];
    for u in push_urls {
        out.push((key("insteadOf"), u.clone()));
    }
    out.push(("credential.helper".into(), String::new()));
    out
}

fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The owner's own global config stays in force (included first), and the blocks come after
/// it so they win.
fn global_config(base: &Base, push_urls: &[String]) -> String {
    let mut includes: Vec<String> = Vec::new();
    match base.git_config_global.as_deref() {
        Some(g) if g != "/dev/null" => includes.push(g.to_string()),
        Some(_) => {}
        None => {
            let xdg = base
                .xdg_config_home
                .clone()
                .unwrap_or_else(|| base.home.join(".config").display().to_string());
            includes.push(format!("{xdg}/git/config"));
            includes.push(base.home.join(".gitconfig").display().to_string());
        }
    }
    let mut s = String::from("# Written by pelhaim for one train; see train_env.rs.\n");
    for i in includes {
        s.push_str(&format!("[include]\n\tpath = {}\n", quoted(&i)));
    }
    s.push_str(&format!("[url {}]\n\tpushInsteadOf =\n", quoted(DEAD_URL)));
    for u in push_urls {
        s.push_str(&format!("\tinsteadOf = {}\n", quoted(u)));
    }
    s.push_str("[credential]\n\thelper =\n");
    s
}

fn write_exec(path: &Path, body: &str) -> io::Result<()> {
    std::fs::write(path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_blocks_push_and_credentials_and_appends_to_existing_config_entries() {
        let dir = tempfile::tempdir().unwrap();
        let base = Base {
            path: Some("/rig/bin:/usr/bin".into()),
            home: "/home/u".into(),
            git_config_count: 2,
            ..Base::default()
        };
        let env = prepare(dir.path(), &base, &["git@example.com:o/r.git".into()]).unwrap();
        let get = |k: &str| {
            env.iter()
                .find(|(n, _)| n == k)
                .map(|(_, v)| v.clone().map(|v| v.into_string().unwrap()))
        };
        assert_eq!(
            get("PATH"),
            Some(Some(format!(
                "{}:/rig/bin:/usr/bin",
                dir.path().join("bin").display()
            )))
        );
        assert_eq!(get("GIT_CONFIG_COUNT"), Some(Some("5".into())));
        assert_eq!(
            get("GIT_CONFIG_KEY_2"),
            Some(Some(format!("url.{DEAD_URL}.pushInsteadOf")))
        );
        assert_eq!(
            get("GIT_CONFIG_VALUE_3"),
            Some(Some("git@example.com:o/r.git".into()))
        );
        assert_eq!(
            get("GIT_CONFIG_KEY_4"),
            Some(Some("credential.helper".into()))
        );
        for k in GH_TOKEN_VARS {
            assert_eq!(get(k), Some(Some(BLOCKED_TOKEN.into())), "{k}");
        }
        assert_eq!(get("SSH_AUTH_SOCK"), Some(None));
        let gc = std::fs::read_to_string(dir.path().join("gitconfig")).unwrap();
        assert!(gc.contains("path = \"/home/u/.config/git/config\""), "{gc}");
        assert!(gc.contains("path = \"/home/u/.gitconfig\""), "{gc}");
        assert!(gc.find("[include]").unwrap() < gc.find("[url").unwrap());
        assert!(gc.contains("\tinsteadOf = \"git@example.com:o/r.git\""));
        assert!(gc.ends_with("[credential]\n\thelper =\n"));
        let shim = std::fs::read_to_string(dir.path().join("bin/gh")).unwrap();
        assert!(shim.contains(BLOCKED_MARK) && shim.contains("request_push"));
    }
}
