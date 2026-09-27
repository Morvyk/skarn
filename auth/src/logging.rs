//! Logging: to stderr, which Skarn gave skarn-auth as its own log (a panic lands there too).
//!
//! The filter comes from `SKARN_AUTH_LOG` (`RUST_LOG` syntax; `RUST_LOG` itself is not kept in the
//! environment, and one meant for Skarn would be wrong here anyway), `info` by default. No level
//! ever carries a secret: the link logs message kinds only, and nothing here formats a `Secret`
//! but through its redacted `Debug`.

use std::io::IsTerminal;

use tracing_subscriber::EnvFilter;

/// The variable holding the filter.
pub const FILTER_ENV: &str = "SKARN_AUTH_LOG";

/// The filter when [`FILTER_ENV`] is unset or does not parse.
pub const DEFAULT_FILTER: &str = "info";

/// Installs the subscriber. Starts no thread.
pub fn init() {
    let value = std::env::var(FILTER_ENV).ok().filter(|value| !value.trim().is_empty());
    let (filter, bad) = match value.as_deref().map(EnvFilter::try_new) {
        Some(Ok(filter)) => (filter, None),
        Some(Err(err)) => (EnvFilter::new(DEFAULT_FILTER), Some(err)),
        None => (EnvFilter::new(DEFAULT_FILTER), None),
    };
    let installed = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(std::io::stderr().is_terminal())
        .with_writer(std::io::stderr)
        .try_init()
        .is_ok();
    if let Some(err) = bad.filter(|_| installed) {
        tracing::warn!("{FILTER_ENV} is not a valid filter ({err}); using {DEFAULT_FILTER:?}");
    }
}
