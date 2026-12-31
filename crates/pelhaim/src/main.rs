use std::process::ExitCode;

use clap::{CommandFactory, Parser};
use pelhaim::cli::{Cli, Cmd};
use pelhaim::env::ProcessEnv;
use pelhaim::{config, doctor, mcp_step, run};

fn main() -> ExitCode {
    let cli = Cli::parse();
    let env = ProcessEnv;
    if cli.headless && !matches!(cli.command, None | Some(Cmd::Observe)) {
        Cli::command()
            .error(
                clap::error::ErrorKind::ArgumentConflict,
                "--headless applies to observe only",
            )
            .exit();
    }
    // Before config and tracing: stdout carries only JSON-RPC, and a bad config must not
    // take a running train's MCP server down with it.
    if let Some(Cmd::McpStep { station, park }) = &cli.command {
        return match mcp_step::serve(
            station,
            *park,
            std::io::stdin().lock(),
            std::io::stdout().lock(),
        ) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("pelhaim: mcp-step: {e}");
                ExitCode::FAILURE
            }
        };
    }
    let loaded = config::load(cli.config.as_deref(), &env);
    if cli.command == Some(Cmd::Doctor) {
        return match &loaded {
            Ok(l) => {
                print!("{}", doctor::doctor(l, &env));
                ExitCode::SUCCESS
            }
            Err(e) => {
                print!("{}", doctor::doctor_config_error(e, &env));
                ExitCode::FAILURE
            }
        };
    }
    let loaded = match loaded {
        Ok(l) => l,
        Err(e) => {
            eprintln!("pelhaim: config: {e}");
            return ExitCode::from(2);
        }
    };
    if let Some(Cmd::Plan { project, .. } | Cmd::Launch { project, .. }) = &cli.command
        && let Err(e) = run::preflight(&loaded.config, project)
    {
        eprintln!("pelhaim: {e}");
        return ExitCode::from(2);
    }
    let result = match cli.command {
        Some(Cmd::Decisions { open }) => run::decisions(&loaded, &env, open).map(|s| print!("{s}")),
        Some(ref c @ Cmd::Forget { dry_run, .. }) => {
            let sel = c.forget_selector().expect("clap requires one selector");
            run::forget(&loaded, &env, &sel, dry_run).map(|s| print!("{s}"))
        }
        Some(Cmd::Doctor | Cmd::McpStep { .. }) => unreachable!("handled above"),
        command => run::init_tracing(&env).and_then(|()| match &cli.dump_scene {
            Some(out) => run::dump_scene(&loaded, &env, out),
            None => run::board(&loaded, &env, &run::BoardMode::from_cli(command)),
        }),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("pelhaim: {e:#}");
            ExitCode::FAILURE
        }
    }
}
