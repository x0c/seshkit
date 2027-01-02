//! Standalone Rust CLI for SeshKit (`seshkit`).

use std::process::ExitCode;

use clap::error::ErrorKind;
use clap::Parser;
use seshkit_core::{ok, ApiError, EXIT_OK, EXIT_USAGE};

mod args;
mod commands;
mod helpers;
mod schema_format;

use args::{Cli, Commands, OutputFormat};
use commands::session::{
    cmd_export, cmd_export_atif, cmd_list, cmd_read_history, cmd_search, cmd_share, cmd_share_atif,
    cmd_show,
};
use commands::system::{
    cmd_describe, cmd_performance, cmd_stats, cmd_stream, cmd_upgrade, cmd_usage, cmd_verify,
    cmd_version,
};
use commands::telemetry::{cmd_eval, cmd_mcp, cmd_skills, cmd_tools};
use helpers::{compact_requested, emit_err, emit_ok, emit_snapshot};

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let compact_fallback = compact_requested(&argv);

    let cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(e) => match e.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                let _ = e.print();
                return ExitCode::from(EXIT_OK as u8);
            }
            _ => {
                let message = e
                    .to_string()
                    .lines()
                    .next()
                    .unwrap_or("invalid arguments")
                    .trim_start_matches("error: ")
                    .to_string();
                let api_err = ApiError::new("usage_error", message, EXIT_USAGE)
                    .with_hint("run seshkit describe or seshkit describe <command>")
                    .with_next_commands(["seshkit describe"]);
                return emit_err(&api_err, compact_fallback);
            }
        },
    };

    if let Commands::Verify(args) = &cli.command {
        return match cmd_verify(args) {
            Ok((data, compact, code)) => emit_snapshot(&ok(data), compact, code),
            Err(e) => emit_err(&e, compact_fallback),
        };
    }

    if let Commands::Stream(args) = &cli.command {
        return cmd_stream(args);
    }

    if let Commands::Share(args) = &cli.command {
        if args.format == OutputFormat::AtifV2 {
            return cmd_share_atif(args);
        }
    }

    if let Commands::Export(args) = &cli.command {
        if args.format == OutputFormat::AtifV2 {
            return cmd_export_atif(args);
        }
    }

    let result = match &cli.command {
        Commands::List(args) => cmd_list(args),
        Commands::Search(args) => cmd_search(args),
        Commands::Show(args) => cmd_show(args),
        Commands::ReadHistory(args) => cmd_read_history(args),
        Commands::Version(args) => cmd_version(args),
        Commands::Describe(args) => cmd_describe(args),
        Commands::Stats(args) => cmd_stats(args),
        Commands::Export(args) => cmd_export(args),
        Commands::Share(args) => cmd_share(args),
        Commands::Skills(args) => cmd_skills(args),
        Commands::Tools(args) => cmd_tools(args),
        Commands::Mcp(args) => cmd_mcp(args),
        Commands::Eval(args) => cmd_eval(args),
        Commands::Usage(args) => cmd_usage(args),
        Commands::Performance(args) => cmd_performance(args),
        Commands::Upgrade(args) => cmd_upgrade(args),
        Commands::Verify(_) | Commands::Stream(_) => unreachable!(),
    };

    match result {
        Ok((data, compact)) => emit_ok(data, compact),
        Err(e) => emit_err(&e, compact_fallback),
    }
}
