//! Test-only stand-ins for `claude`, `codex` and `gh`, so no test ever runs a real CLI.
//!
//! [`install`] writes one wrapper per name into a directory. Each wrapper pins `HOME`,
//! `CLAUDE_CONFIG_DIR` and `CODEX_HOME` inside that directory and then `exec`s the
//! `pelhaim-fake-cli` binary, keeping its pid. The fake reads its scripts from
//! `<dir>/scripts/` and writes its logs (`argv-<name>.log`, `stdin-<name>.log`,
//! `events-<name>.log`) into `<dir>`. See `src/main.rs` for the script steps.

use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

pub const BIN_NAME: &str = "pelhaim-fake-cli";

/// Builds `pelhaim-fake-cli` once per test process through `$CARGO`. A dev-dependency's
/// binaries are not built for the dependent's tests, and `CARGO_BIN_EXE_*` exists only
/// inside the crate that owns the binary.
pub fn bin_path() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(build).clone()
}

fn build() -> PathBuf {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
    let out = Command::new(cargo)
        .args([
            "build",
            "--quiet",
            "-p",
            "pelhaim-fakes",
            "--bin",
            BIN_NAME,
            "--message-format=json",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .expect("run cargo to build the fake CLI");
    assert!(out.status.success(), "building {BIN_NAME} failed");
    BufReader::new(out.stdout.as_slice())
        .lines()
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(&l).ok())
        .filter(|m| m["reason"] == "compiler-artifact" && m["target"]["name"] == BIN_NAME)
        .find_map(|m| m["executable"].as_str().map(PathBuf::from))
        .expect("cargo reported no executable for the fake CLI")
}

/// Writes a wrapper for each of `names` (`claude`, `codex`, `gh`) into `dir` and returns
/// `dir`, which doubles as the fake's script and log directory.
pub fn install(dir: &Path, names: &[&str]) -> PathBuf {
    let bin = bin_path();
    fs::create_dir_all(dir.join("scripts")).expect("create the fake's dir");
    let dir = dir.canonicalize().expect("canonical fake dir");
    let home = dir.join("home");
    fs::create_dir_all(home.join(".claude")).expect("create the fake HOME");
    fs::create_dir_all(home.join(".codex")).expect("create the fake HOME");
    for name in names {
        let script = format!(
            "#!/bin/sh\n\
             HOME={home}\n\
             CLAUDE_CONFIG_DIR={claude}\n\
             CODEX_HOME={codex}\n\
             PELHAIM_FAKE_NAME={name}\n\
             PELHAIM_FAKE_DIR={dir}\n\
             export HOME CLAUDE_CONFIG_DIR CODEX_HOME PELHAIM_FAKE_NAME PELHAIM_FAKE_DIR\n\
             exec {bin} \"$@\"\n",
            home = quote(&home),
            claude = quote(&home.join(".claude")),
            codex = quote(&home.join(".codex")),
            name = quote(Path::new(name)),
            dir = quote(&dir),
            bin = quote(&bin),
        );
        let path = dir.join(name);
        fs::write(&path, script).expect("write the fake wrapper");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod the wrapper");
    }
    dir
}

fn quote(p: &Path) -> String {
    format!("'{}'", p.to_string_lossy().replace('\'', r"'\''"))
}
