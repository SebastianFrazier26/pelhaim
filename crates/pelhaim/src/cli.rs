use std::path::PathBuf;

use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use pelhaim_core::{Tool, parse_estimate};

/// Spec §6.7.
#[derive(Debug, Parser)]
#[command(name = "pelhaim", version, about)]
pub struct Cli {
    /// Config file (default: $PELHAIM_CONFIG, then ~/.config/pelhaim/config.toml).
    #[arg(long, value_name = "PATH")]
    pub config: Option<PathBuf>,
    /// Run without a window; needs --dump-scene.
    #[arg(long, requires = "dump_scene")]
    pub headless: bool,
    /// Catch up once, write the board's display list as JSON to PATH and exit.
    #[arg(long, value_name = "PATH", requires = "headless")]
    pub dump_scene: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Option<Cmd>,
}

#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum Cmd {
    /// Open the board in observe mode only, even if the config enables launch.
    Observe,
    /// Open the board and have a read-only Claude planner draft a plan for GOAL.
    Plan {
        #[arg(long)]
        project: String,
        goal: String,
    },
    /// Open the board and run one train on PROMPT, with no plan.
    Launch {
        #[arg(long)]
        project: String,
        #[arg(long, value_enum, default_value = "claude")]
        tool: ToolArg,
        /// Agent time, in marker syntax (e.g. 2h30m); no estimate means no clock.
        #[arg(long, value_parser = parse_estimate_arg)]
        estimate: Option<u32>,
        prompt: String,
    },
    /// Check CLI versions, config, data dir, decision log, keep-awake and GPU.
    Doctor,
    /// Print logged decisions, newest first.
    Decisions {
        /// Print the open decisions from DECISION-LOG.md instead.
        #[arg(long)]
        open: bool,
    },
    /// Delete saved conversations and never save those sessions again (refused while the board runs).
    #[command(group(ArgGroup::new("what").required(true).multiple(false)))]
    Forget {
        /// One session, by its key (e.g. claude:<session id>).
        #[arg(long, group = "what", value_name = "KEY")]
        session: Option<String>,
        /// Every session saved under this project.
        #[arg(long, group = "what", value_name = "SLUG")]
        project: Option<String>,
        /// Every file last written before this date (local midnight).
        #[arg(long, group = "what", value_name = "YYYY-MM-DD", value_parser = parse_date_arg)]
        before: Option<chrono::NaiveDate>,
        /// Everything, the console's files included.
        #[arg(long, group = "what")]
        all: bool,
        /// Print what would be removed and delete nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Serve the `step_complete` MCP tool over stdio for one launched train (spawned by pelhaim).
    #[command(hide = true)]
    McpStep {
        #[arg(long)]
        station: String,
        #[arg(long)]
        park: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ToolArg {
    Claude,
    Codex,
}

impl From<ToolArg> for Tool {
    fn from(t: ToolArg) -> Tool {
        match t {
            ToolArg::Claude => Tool::Claude,
            ToolArg::Codex => Tool::Codex,
        }
    }
}

/// F28: the same syntax as a milestone marker's estimate.
pub fn parse_estimate_arg(s: &str) -> Result<u32, String> {
    parse_estimate(s).ok_or_else(|| format!("{s:?} is not an estimate like 45m, 2h or 2h30m"))
}

pub fn parse_date_arg(s: &str) -> Result<chrono::NaiveDate, String> {
    chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| format!("{s:?} is not a date like 2026-12-01"))
}

impl Cmd {
    /// `forget`'s one selector; `None` for every other command.
    pub fn forget_selector(&self) -> Option<crate::conversations::forget::Selector> {
        use crate::conversations::forget::Selector;
        let Cmd::Forget {
            session,
            project,
            before,
            all,
            ..
        } = self
        else {
            return None;
        };
        match (session, project, before, all) {
            (Some(k), ..) => Some(Selector::Session(pelhaim_core::SessionKey(k.clone()))),
            (_, Some(p), ..) => Some(Selector::Project(p.clone())),
            (_, _, Some(d), _) => Some(Selector::Before(*d)),
            (.., true) => Some(Selector::All),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_m1_surface() {
        let c = Cli::try_parse_from(["pelhaim"]).unwrap();
        assert_eq!(c.command, None);
        let c = Cli::try_parse_from(["pelhaim", "decisions", "--open"]).unwrap();
        assert_eq!(c.command, Some(Cmd::Decisions { open: true }));
        let c = Cli::try_parse_from(["pelhaim", "--headless", "--dump-scene", "o.json", "observe"])
            .unwrap();
        assert!(c.headless);
        assert_eq!(c.dump_scene, Some(PathBuf::from("o.json")));
        assert!(Cli::try_parse_from(["pelhaim", "--dump-scene", "o.json"]).is_err());
        assert!(Cli::try_parse_from(["pelhaim", "--headless"]).is_err());
        assert!(Cli::try_parse_from(["pelhaim", "launch"]).is_err());
        assert!(Cli::try_parse_from(["pelhaim", "launch", "--project", "p"]).is_err());
        let c = Cli::try_parse_from(["pelhaim", "mcp-step", "--station", "s1", "--park"]).unwrap();
        assert_eq!(
            c.command,
            Some(Cmd::McpStep {
                station: "s1".into(),
                park: true
            })
        );
        assert!(Cli::try_parse_from(["pelhaim", "mcp-step"]).is_err());
    }

    #[test]
    fn forget_needs_exactly_one_selector() {
        use crate::conversations::forget::Selector;
        let sel = |args: &[&str]| {
            Cli::try_parse_from(args)
                .ok()
                .and_then(|c| c.command)
                .and_then(|c| c.forget_selector())
        };
        assert_eq!(
            sel(&["pelhaim", "forget", "--session", "claude:S1"]),
            Some(Selector::Session(pelhaim_core::SessionKey::claude("S1")))
        );
        assert_eq!(
            sel(&["pelhaim", "forget", "--before", "2026-12-01", "--dry-run"]),
            Some(Selector::Before(
                chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap()
            ))
        );
        assert_eq!(sel(&["pelhaim", "forget", "--all"]), Some(Selector::All));
        assert!(Cli::try_parse_from(["pelhaim", "forget"]).is_err());
        assert!(Cli::try_parse_from(["pelhaim", "forget", "--all", "--project", "x"]).is_err());
        assert!(Cli::try_parse_from(["pelhaim", "forget", "--before", "12/01/2026"]).is_err());
        assert!(Cli::try_parse_from(["pelhaim", "forget", "--dry-run"]).is_err());
    }
}
