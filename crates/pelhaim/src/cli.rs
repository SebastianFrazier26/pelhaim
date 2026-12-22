use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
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
}
