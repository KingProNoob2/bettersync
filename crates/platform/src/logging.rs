//! Logging setup shared by the CLI and the desktop app.
//!
//! Logs go to daily-rotated files (`<prefix>.YYYY-MM-DD.log`, the last
//! [`LogOptions::max_files`] kept) and optionally to stderr. The level filter
//! comes from `BETTERSYNC_LOG` (same syntax as `RUST_LOG`, for example
//! `info,nc_api=debug`), falling back to [`LogOptions::default_filter`].

use std::path::PathBuf;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, fmt};

/// Environment variable holding the log filter.
pub const FILTER_ENV: &str = "BETTERSYNC_LOG";

/// Lines the background log writer can queue before it drops new ones.
const BUFFERED_LINES: usize = 8192;

/// How to set up logging.
#[derive(Debug, Clone)]
pub struct LogOptions {
    /// Directory for log files. Created if missing.
    pub dir: PathBuf,
    /// File name prefix, for example `"bettersync"` or `"bsync"`.
    pub file_prefix: String,
    /// Filter used when `BETTERSYNC_LOG` is not set.
    pub default_filter: String,
    /// Also log to stderr, with this filter (independent of the file filter).
    pub stderr_filter: Option<String>,
    /// Number of daily log files to keep.
    pub max_files: usize,
}

impl LogOptions {
    /// File logging at `info` into `dir`, keeping 14 days, no stderr.
    pub fn new(dir: impl Into<PathBuf>, file_prefix: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            file_prefix: file_prefix.into(),
            default_filter: "info".into(),
            stderr_filter: None,
            max_files: 14,
        }
    }
}

/// Keeps the background log writer alive. Hold it until the process exits;
/// dropping it flushes and stops file logging.
#[must_use = "dropping the guard stops file logging"]
#[derive(Debug)]
pub struct LogGuard {
    _file: WorkerGuard,
}

/// Errors from [`init`].
#[derive(Debug, thiserror::Error)]
pub enum LoggingError {
    /// The log directory could not be created.
    #[error("could not create log directory {path}")]
    CreateDir {
        /// The directory.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },
    /// The rolling file appender could not be set up.
    #[error("could not open log file: {0}")]
    Appender(#[from] tracing_appender::rolling::InitError),
    /// A filter string was invalid.
    #[error("invalid log filter {filter:?}")]
    Filter {
        /// The offending filter.
        filter: String,
        /// The parse error.
        source: tracing_subscriber::filter::ParseError,
    },
    /// A global subscriber was already installed.
    #[error("logging was already initialised: {0}")]
    AlreadyInitialised(#[from] tracing_subscriber::util::TryInitError),
}

/// The system certificate verifier logs every certificate it refuses as an
/// error, also one trusted by its fingerprint, on every connection. nc-api
/// logs the refusals that count. A filter that names it decides itself.
const QUIET_VERIFIER: &str = "rustls_platform_verifier=off";

fn parse_filter(filter: &str) -> Result<EnvFilter, LoggingError> {
    let full = if filter.contains("rustls_platform_verifier") {
        filter.to_owned()
    } else if filter.trim().is_empty() {
        QUIET_VERIFIER.to_owned()
    } else {
        format!("{filter},{QUIET_VERIFIER}")
    };
    EnvFilter::try_new(full).map_err(|source| LoggingError::Filter {
        filter: filter.to_owned(),
        source,
    })
}

/// Install the global `tracing` subscriber. Call once, early in `main`.
pub fn init(opts: &LogOptions) -> Result<LogGuard, LoggingError> {
    std::fs::create_dir_all(&opts.dir).map_err(|source| LoggingError::CreateDir {
        path: opts.dir.clone(),
        source,
    })?;

    let appender = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(&opts.file_prefix)
        .filename_suffix("log")
        .max_log_files(opts.max_files)
        .build(&opts.dir)?;
    // The writer's queue is allocated and touched in full up front, 32 bytes
    // a line: tracing-appender's default of 128k lines kept 4 MB of the
    // tray app's memory. A few thousand lines cover any burst; past that,
    // lines are dropped rather than blocking the caller (the UI thread).
    let (writer, guard) = tracing_appender::non_blocking::NonBlockingBuilder::default()
        .buffered_lines_limit(BUFFERED_LINES)
        .finish(appender);

    let file_filter = match std::env::var(FILTER_ENV) {
        Ok(f) if !f.trim().is_empty() => f,
        _ => opts.default_filter.clone(),
    };
    let file_layer = fmt::layer()
        .with_writer(writer)
        .with_ansi(false)
        .with_target(true)
        .with_filter(parse_filter(&file_filter)?);

    let stderr_layer = match &opts.stderr_filter {
        Some(f) => Some(
            fmt::layer()
                .with_writer(std::io::stderr)
                .with_target(false)
                .without_time()
                .with_filter(parse_filter(f)?),
        ),
        None => None,
    };

    tracing_subscriber::registry()
        .with(file_layer)
        .with(stderr_layer)
        .try_init()?;

    Ok(LogGuard { _file: guard })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_certificate_verifier_is_quiet_unless_asked_for() {
        let quiet = |f: &str| parse_filter(f).unwrap().to_string();
        assert!(quiet("info").contains(QUIET_VERIFIER));
        assert!(quiet("").contains(QUIET_VERIFIER));
        let asked = quiet("info,rustls_platform_verifier=debug");
        assert!(!asked.contains(QUIET_VERIFIER), "{asked}");
    }
}
