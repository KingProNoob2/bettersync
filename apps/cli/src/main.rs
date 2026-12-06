//! `bsync`: the BetterSync command-line client.
//!
//! Every engine feature lands here first, before the desktop UI uses it.

use std::io::Write;
use std::process::ExitCode;

use anyhow::Context;
use clap::{ArgAction, Parser, Subcommand};
use platform::{AppDirs, LogOptions};

#[derive(Debug, Parser)]
#[command(
    name = "bsync",
    version,
    about = "BetterSync: a fast Nextcloud sync client"
)]
struct Cli {
    /// More output on stderr (-v: debug, -vv: trace). Log files are unaffected;
    /// use BETTERSYNC_LOG for those.
    #[arg(short, long, global = true, action = ArgAction::Count)]
    verbose: u8,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show where BetterSync keeps its config, data, logs and cache.
    Paths,
    /// Show version and build information.
    Version,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!("{err:#}");
            // Also print directly, in case logging could not be set up.
            let _ = writeln!(std::io::stderr(), "error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    let dirs = AppDirs::resolve().context("resolving application directories")?;

    let stderr_filter = match cli.verbose {
        0 => "warn",
        1 => "debug",
        _ => "trace",
    };
    let mut log_opts = LogOptions::new(&dirs.logs, "bsync");
    log_opts.stderr_filter = Some(stderr_filter.into());
    let _log_guard = platform::logging::init(&log_opts).context("setting up logging")?;
    tracing::debug!(?dirs, "starting bsync");

    let mut out = std::io::stdout().lock();
    match cli.command {
        Command::Paths => {
            writeln!(out, "config: {}", dirs.config_file().display())?;
            writeln!(out, "data:   {}", dirs.data.display())?;
            writeln!(out, "logs:   {}", dirs.logs.display())?;
            writeln!(out, "cache:  {}", dirs.cache.display())?;
        }
        Command::Version => {
            writeln!(out, "{}", nc_api::user_agent())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }
}
