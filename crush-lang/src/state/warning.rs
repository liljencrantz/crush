use crate::lang::ast::source::Source;
use crate::lang::errors::CrushError;
use chrono::{DateTime, Local};

/// Severity of a Warning. Plain Rust enum, independent of the prost-generated
/// `model::LogLevel`; mapped to/from that at the serialization boundary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogLevel {
    Debug,
    Info,
    Warning,
}

/// A non-fatal problem reported by a command that experienced a partial failure --
/// e.g. one row out of a stream failed to process, but the command as a whole
/// continued and succeeded. Distinct from a CrushError, which always aborts the
/// command that produced it; a Warning is something a command chooses to report
/// and move past.
#[derive(Clone, Debug)]
pub struct Warning {
    message: String,
    command: Option<String>,
    source: Option<Source>,
    log_level: LogLevel,
    timestamp: DateTime<Local>,
}

impl Warning {
    pub fn new(
        message: impl Into<String>,
        command: Option<String>,
        source: Option<Source>,
    ) -> Warning {
        Warning::new_with_level(message, command, source, LogLevel::Warning)
    }

    /// Build a Warning with an explicit severity, e.g. one received from a
    /// native command over the wire.
    pub fn new_with_level(
        message: impl Into<String>,
        command: Option<String>,
        source: Option<Source>,
        log_level: LogLevel,
    ) -> Warning {
        Warning {
            message: message.into(),
            command,
            source,
            log_level,
            timestamp: Local::now(),
        }
    }

    /// Build a Warning from a CrushError that was going to be swallowed anyway --
    /// reuses whatever message/command/source it already carries instead of making
    /// the caller reconstruct them by hand.
    pub fn from_error(err: &CrushError) -> Warning {
        Warning {
            message: err.message(),
            command: err.command().clone(),
            source: err.source().clone(),
            log_level: LogLevel::Warning,
            timestamp: Local::now(),
        }
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn command(&self) -> &Option<String> {
        &self.command
    }

    pub fn source(&self) -> &Option<Source> {
        &self.source
    }

    pub fn log_level(&self) -> LogLevel {
        self.log_level
    }

    pub fn timestamp(&self) -> DateTime<Local> {
        self.timestamp
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_defaults_to_warning_level() {
        assert_eq!(Warning::new("x", None, None).log_level(), LogLevel::Warning);
    }

    #[test]
    fn new_with_level_uses_the_given_level() {
        assert_eq!(
            Warning::new_with_level("x", None, None, LogLevel::Debug).log_level(),
            LogLevel::Debug
        );
    }
}
