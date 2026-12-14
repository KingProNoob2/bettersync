//! `bsync`: the BetterSync command-line client.
//!
//! Every engine feature lands here first, before the desktop UI uses it.

mod adopt;
mod commands;
mod conflicts;
mod daemon;
mod format;
mod scan;
mod selective;
mod sync;

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Context;
use clap::{ArgAction, Parser, Subcommand};
use platform::{AppDirs, LogOptions, Secrets};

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

    /// Account to use (its id, see `bsync accounts`). Needed only when
    /// more than one account is configured.
    #[arg(long, global = true, value_name = "ID")]
    account: Option<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Log in to a Nextcloud server and save the account.
    ///
    /// Opens the server's login page in your browser (Login Flow v2), so
    /// two-factor and single sign-on work and BetterSync never sees your
    /// password. With --user, asks for the password instead (or reads it
    /// from stdin) and exchanges it for an app password.
    Login {
        /// Server address, for example cloud.example.com.
        server: String,
        /// Log in with this user name and a password instead of the browser.
        #[arg(long)]
        user: Option<String>,
        /// Print the login address instead of opening a browser.
        #[arg(long)]
        no_browser: bool,
        /// Trust the server's certificate with this SHA-256 fingerprint,
        /// although this computer doesn't (a self-signed certificate, for
        /// example). Without it, an untrusted certificate is shown and you
        /// are asked whether to trust it.
        #[arg(long, value_name = "SHA256")]
        trust_certificate: Option<nc_api::Fingerprint>,
    },
    /// Log out: revoke the app password on the server and forget the account.
    Logout,
    /// List configured accounts.
    Accounts,
    /// Show the server, user, quota and capabilities.
    Info,
    /// List a remote directory.
    Ls {
        /// Remote path (default: the root).
        #[arg(default_value = "")]
        path: String,
        /// Show type, size, modification time and permissions.
        #[arg(short, long)]
        long: bool,
    },
    /// Show all properties of a remote file or directory.
    Stat {
        /// Remote path.
        path: String,
    },
    /// Download a remote file.
    Get {
        /// Remote file.
        remote: String,
        /// Local destination (default: the file name, in the current directory).
        local: Option<PathBuf>,
    },
    /// Upload local files: `put FILE... REMOTE`.
    ///
    /// REMOTE is a directory when it ends in `/`, already is a directory on
    /// the server, or more than one file is given. Small files are sent
    /// together with bulk upload, large ones in chunks.
    Put {
        /// Local files followed by the remote destination.
        #[arg(required = true, num_args = 2.., value_name = "FILE... REMOTE")]
        args: Vec<String>,
        /// Chunk size for large files, in MiB.
        #[arg(long, default_value_t = 10, value_name = "MIB")]
        chunk_size: u64,
    },
    /// Create a remote directory.
    Mkdir {
        /// Remote path.
        path: String,
    },
    /// Delete a remote file or directory (it goes to the server's trash bin).
    Rm {
        /// Remote path.
        path: String,
    },
    /// Move or rename a remote file or directory.
    Mv {
        /// Remote source.
        from: String,
        /// Remote destination (must not exist).
        to: String,
    },
    /// Print notify_push events as they arrive (Ctrl-C to stop).
    Watch,
    /// Sync a local folder with a server folder once.
    ///
    /// Changes on either side are carried over; conflicts are left as they
    /// are on both sides and listed. Deletions go to the trash here and to
    /// the server's trash bin there. Interrupting (Ctrl-C) is safe: the next
    /// run continues where this one stopped.
    Sync {
        /// The local folder (created if it doesn't exist yet).
        local: PathBuf,
        /// The server folder (`/` for all files).
        remote: String,
        /// Extra ignore patterns, one per line (sync-exclude.lst format).
        #[arg(long, value_name = "FILE")]
        exclude: Option<PathBuf>,
        /// Don't ask when a safety check trips (many deletions, an emptied
        /// folder).
        #[arg(long)]
        yes: bool,
        /// Show what would happen and change nothing.
        #[arg(long)]
        dry_run: bool,
        /// Retry items that failed recently instead of waiting.
        #[arg(long)]
        retry_now: bool,
        /// New server folders larger than this (MB) aren't downloaded until
        /// you include them (0: no limit). Not on the folder's first sync,
        /// which downloads everything you didn't exclude.
        #[arg(long, value_name = "MB", default_value_t = 500)]
        new_folder_limit: u64,
    },
    /// Keep a local folder in sync with a server folder until Ctrl-C or
    /// SIGTERM.
    ///
    /// Watches the local folder and listens for server changes (notify_push,
    /// or a check every 30 s without it). Starts with a full sync, then syncs
    /// what changed, a second or so after it changed. Prints a line for each
    /// run that changed something; -v shows more.
    Daemon {
        /// The local folder (created if it doesn't exist yet).
        local: PathBuf,
        /// The server folder (`/` for all files).
        remote: String,
        /// Extra ignore patterns, one per line (sync-exclude.lst format).
        #[arg(long, value_name = "FILE")]
        exclude: Option<PathBuf>,
        /// Don't stop when a safety check trips (many deletions, an emptied
        /// folder), for as long as the daemon runs: a drive that is
        /// unmounted then empties the server folder. Better: when one trips,
        /// stop the daemon and confirm that once with `bsync sync`.
        #[arg(long)]
        yes: bool,
        /// New server folders larger than this (MB) aren't downloaded until
        /// you include them (0: no limit). Not on the folder's first sync,
        /// which downloads everything you didn't exclude.
        #[arg(long, value_name = "MB", default_value_t = 500)]
        new_folder_limit: u64,
    },
    /// List the server folders inside PATH with their sizes, and whether
    /// they are synced (selective sync).
    Folders {
        /// The local folder.
        local: PathBuf,
        /// The server folder it syncs with.
        remote: String,
        /// A folder inside it (default: the top).
        #[arg(default_value = "")]
        path: String,
    },
    /// Stop syncing a folder inside a sync folder (selective sync).
    ///
    /// The local copy goes to the trash when everything in it is synced
    /// (the server keeps the folder). If it has files that aren't synced,
    /// they are listed and nothing happens, unless --keep-local or
    /// --trash-local says what to do.
    Exclude {
        /// The local folder.
        local: PathBuf,
        /// The server folder it syncs with.
        remote: String,
        /// The folder to leave out, relative to the sync folder.
        path: String,
        /// Leave the local copy where it is (it is no longer synced).
        #[arg(long, conflicts_with = "trash_local")]
        keep_local: bool,
        /// Move the local copy to the trash even with unsynced files.
        #[arg(long)]
        trash_local: bool,
    },
    /// Sync a folder again that was left out, or a new large folder that
    /// waits. The next sync downloads it.
    Include {
        /// The local folder.
        local: PathBuf,
        /// The server folder it syncs with.
        remote: String,
        /// The folder, relative to the sync folder.
        path: String,
    },
    /// List the conflicts the last sync run left: items changed on both
    /// sides, kept as they are until you choose. No network needed.
    Conflicts {
        /// The local folder.
        local: PathBuf,
        /// The server folder it syncs with.
        remote: String,
    },
    /// Settle a conflict, then sync to carry it out.
    ///
    /// `--keep local` keeps this computer's version (the server's goes to
    /// its trash bin or is overwritten as a new version), `--keep server`
    /// keeps the server's (yours goes to the trash), `--keep both` renames
    /// yours to a conflict copy next to it and keeps both.
    Resolve {
        /// The local folder.
        local: PathBuf,
        /// The server folder it syncs with.
        remote: String,
        /// The item in conflict, as `bsync conflicts` lists it (or where it
        /// is now on either side).
        path: String,
        /// Whose version to keep.
        #[arg(long, value_enum)]
        keep: Keep,
        /// Extra ignore patterns, one per line (sync-exclude.lst format):
        /// the same as for `bsync sync`.
        #[arg(long, value_name = "FILE")]
        exclude: Option<PathBuf>,
    },
    /// Take over a folder that already has the files, without downloading
    /// them again: one synced by the official Nextcloud client (its journal
    /// is read), or a copy.
    ///
    /// Quit the official client first. Afterwards, remove the folder from
    /// it, or the two clients will fight over it. If it is interrupted, run
    /// it again to go on.
    Adopt {
        /// The local folder.
        local: PathBuf,
        /// The server folder it syncs with. It must be there already.
        remote: String,
        /// The official client's journal (default: the `.sync_*.db` in the
        /// folder).
        #[arg(long, value_name = "FILE", conflicts_with = "no_journal")]
        journal: Option<PathBuf>,
        /// Don't read the official client's journal: match files by
        /// checksum, or by size and modification time.
        #[arg(long)]
        no_journal: bool,
        /// Extra ignore patterns, one per line (sync-exclude.lst format).
        #[arg(long, value_name = "FILE")]
        exclude: Option<PathBuf>,
        /// Don't ask when a safety check trips.
        #[arg(long)]
        yes: bool,
        /// Show what the first sync would do and change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show the official Nextcloud client's accounts and folders, and how
    /// to take them over.
    Official {
        /// Its config file (default: where the client keeps it).
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
    },
    /// Scan a local folder like the sync engine does: count files, show
    /// what the ignore rules skip and what can't be synced, and time it.
    Scan {
        /// The folder.
        dir: PathBuf,
        /// Extra ignore patterns, one per line (sync-exclude.lst format).
        #[arg(long, value_name = "FILE")]
        exclude: Option<PathBuf>,
        /// List every file and folder.
        #[arg(short, long)]
        list: bool,
        /// Also compute every file's SHA-1 checksum.
        #[arg(long)]
        hash: bool,
        /// Scanner threads (default: the number of cores, 2 to 16).
        #[arg(long)]
        threads: Option<usize>,
    },
    /// Show where BetterSync keeps its config, data, logs and cache.
    Paths,
    /// Show version and build information.
    Version,
    /// Print BetterSync's license and those of the software built into it.
    Licenses,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "error: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// Log target for the final error, which is printed to stderr separately.
const REPORT_TARGET: &str = "bsync::report";

/// What every command needs: directories, the secret store, the chosen account.
/// `bsync resolve --keep`.
#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum Keep {
    /// This computer's version.
    Local,
    /// The server's version.
    Server,
    /// Both: yours becomes a conflict copy.
    Both,
}

impl From<Keep> for engine::conflicts::Resolution {
    fn from(k: Keep) -> Self {
        match k {
            Keep::Local => Self::KeepLocal,
            Keep::Server => Self::KeepServer,
            Keep::Both => Self::KeepBoth,
        }
    }
}

pub(crate) struct Ctx {
    pub(crate) dirs: AppDirs,
    pub(crate) secrets: Secrets,
    pub(crate) account: Option<String>,
}

fn run(cli: Cli) -> anyhow::Result<()> {
    let dirs = AppDirs::resolve().context("resolving application directories")?;

    let stderr_filter = match cli.verbose {
        0 => "warn",
        1 => "debug",
        _ => "trace",
    };
    let mut log_opts = LogOptions::new(&dirs.logs, "bsync");
    log_opts.stderr_filter = Some(format!("{stderr_filter},{REPORT_TARGET}=off"));
    let _log_guard = platform::logging::init(&log_opts).context("setting up logging")?;
    tracing::debug!(?dirs, "starting bsync");

    let ctx = Ctx {
        secrets: Secrets::for_dirs(&dirs),
        dirs,
        account: cli.account,
    };
    let result = run_command(&ctx, cli.command);
    if let Err(err) = &result {
        // Into the log file while the log guard is still alive. The stderr
        // layer filters this target out; main prints a plain line instead.
        tracing::error!(target: REPORT_TARGET, "{err:#}");
    }
    result
}

fn run_command(ctx: &Ctx, command: Command) -> anyhow::Result<()> {
    let mut out = std::io::stdout().lock();
    match command {
        Command::Paths => {
            writeln!(out, "config:  {}", ctx.dirs.config_file().display())?;
            writeln!(out, "data:    {}", ctx.dirs.data.display())?;
            writeln!(out, "logs:    {}", ctx.dirs.logs.display())?;
            writeln!(out, "cache:   {}", ctx.dirs.cache.display())?;
            writeln!(out, "secrets: {}", ctx.secrets.describe())?;
            Ok(())
        }
        Command::Version => {
            writeln!(out, "{}", nc_api::user_agent())?;
            writeln!(out, "{}", platform::licenses::COPYRIGHT)?;
            writeln!(
                out,
                "Free software under the GPL, version 3 or later: `bsync licenses` for the details."
            )?;
            Ok(())
        }
        Command::Licenses => {
            out.write_all(platform::licenses::TEXT.as_bytes())?;
            Ok(())
        }
        Command::Accounts => commands::accounts(ctx, &mut out),
        Command::Official { config } => adopt::official(config.as_deref(), &mut out),
        Command::Scan {
            dir,
            exclude,
            list,
            hash,
            threads,
        } => scan::run(
            &scan::ScanArgs {
                dir: &dir,
                exclude: exclude.as_deref(),
                list,
                hash,
                threads,
            },
            &mut out,
        ),
        command => {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .context("starting the async runtime")?;
            rt.block_on(commands::run(ctx, command, &mut out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn put_needs_a_destination() {
        assert!(Cli::try_parse_from(["bsync", "put", "a"]).is_err());
        let cli = Cli::try_parse_from(["bsync", "put", "a", "b", "dir/"]).unwrap();
        assert!(matches!(cli.command, Command::Put { args, .. } if args.len() == 3));
    }
}
