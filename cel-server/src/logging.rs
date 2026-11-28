use std::env::{self, VarError};

use crate::error::Error;
use tracing::level_filters::LevelFilter;
use tracing_subscriber::EnvFilter;

/// Environment variable holding the log filter, in `tracing_subscriber::EnvFilter` syntax.
pub const LOG_ENV: &str = "RUST_LOG";

/// Starts logging to stderr, filtered by `RUST_LOG` (default: info). Call once per process; a
/// second call, or any other global subscriber already installed, fails with `AlreadyInitialised`.
pub fn init_tracing() -> Result<(), Error> {
    let directives = match env::var(LOG_ENV) {
        Ok(directives) => directives,
        Err(VarError::NotPresent) => String::new(),
        Err(VarError::NotUnicode(_)) => return Err(Error::LogEnvNotUnicode),
    };
    install(parse_filter(&directives)?)
}

fn parse_filter(directives: &str) -> Result<EnvFilter, Error> {
    EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .parse(directives)
        .map_err(Error::InvalidLogFilter)
}

fn install(filter: EnvFilter) -> Result<(), Error> {
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init()
        .map_err(Error::LoggingAlreadyInitialised)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_filter_cases() {
        let cases = [
            ("empty means the default", "", true),
            ("a level", "debug", true),
            ("per-target directives", "cel_server=trace,warn", true),
            ("unknown level", "cel_server=loud", false),
            ("malformed directive", "cel_server=info=extra", false),
        ];
        for (name, directives, valid) in cases {
            let parsed = parse_filter(directives);
            assert_eq!(parsed.is_ok(), valid, "{name}: {parsed:?}");
            if !valid {
                assert!(matches!(parsed, Err(Error::InvalidLogFilter(_))), "{name}");
            }
        }
    }

    #[test]
    fn test_install_twice_is_an_error_not_a_panic() {
        let filter = || parse_filter("").expect("default filter");
        let first = install(filter());
        assert!(first.is_ok() || matches!(first, Err(Error::LoggingAlreadyInitialised(_))));
        assert!(matches!(install(filter()), Err(Error::LoggingAlreadyInitialised(_))));
    }
}
