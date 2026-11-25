//! A minimal, self-contained error type for this crate -- deliberately not
//! `crush_lang::errors::CrushError`. That type is one enum with ~35
//! variants, wrapping error types from `crossbeam`, `regex`, `num_format`,
//! `chrono`, `nix`, `serde_json`, `markdown`, `prost`, and more -- the
//! exact same "one big enum covering every kind, so merely *naming* the
//! type pulls in glue for all of them" shape this crate's own `RestrictedValue`
//! (see `value.rs`) was designed to avoid for crush-lang's `Value`. Using
//! `CrushError` at all, even just its `.message()` method, would reintroduce
//! that problem one level up, and would also be the one thing left tying
//! this crate to `crush-lang` as a real (non-test) dependency at all.
//!
//! `RestrictedError` is a small enum with just the two kinds this crate's
//! own error path actually needs to tell apart: `InvalidData` (a malformed
//! frame, a disallowed element kind, ...) and `IoError` (an actual
//! `std::io::Error`, whether from the wire itself or from a syscall made
//! while dropping privileges). There's no need for crush_lang::errors::
//! CrushErrorType's full ~35-variant discrimination here -- these errors
//! never reach a real Crush `catch` block directly: a native command's own
//! `Err` gets flattened to a plain string before it ever crosses the wire
//! (`write_restricted_response_minimal`), and the calling side (`crush`
//! itself, via its own full implementation) reconstructs a real
//! `CrushError` from that string on its own end.

use std::fmt;

/// Mirrors the two `crush_lang::errors::CrushErrorType` variants this
/// crate's own error path actually needs to tell apart -- see this module's
/// own top doc comment. `code()` returns the exact same string
/// `crush_lang::errors::CrushErrorType`'s own type name would produce for
/// the matching variant (`"InvalidData"`/`"IOError"`), so a caller that
/// forwards this error's code onward (e.g. into a `model::Error{code,
/// message}` wire frame) round-trips to the same type crush-lang's own full
/// implementation would use.
#[derive(Debug)]
pub enum RestrictedError {
    InvalidData(String),
    IoError(String),
}

impl RestrictedError {
    pub fn message(&self) -> String {
        match self {
            RestrictedError::InvalidData(s) => s.clone(),
            RestrictedError::IoError(s) => s.clone(),
        }
    }

    /// The error "kind" this variant maps to, exactly matching
    /// `crush_lang::errors::CrushErrorType`'s own variant name for the
    /// equivalent case (`"InvalidData"` for `InvalidData`, `"IOError"` --
    /// note the all-caps `IO`, matching crush-lang's own real
    /// capitalization -- for `IoError`).
    pub fn code(&self) -> &'static str {
        match self {
            RestrictedError::InvalidData(_) => "InvalidData",
            RestrictedError::IoError(_) => "IOError",
        }
    }

    /// Mirrors `crush_lang::errors::CrushError::is_broken_pipe` exactly
    /// (same check, `ErrorKind::BrokenPipe`, just read from this type's
    /// own narrower representation) -- used by `native-procs`/
    /// `native-threads`'s own `run()` to treat "the downstream consumer
    /// stopped reading early" as benign rather than a real failure, the
    /// same way the full implementation's calling side already does for
    /// the equivalent case on its own end of the same pipe.
    ///
    /// Matched against the message text (rather than a stored
    /// `std::io::ErrorKind`, which the old `{message, io_kind}` struct kept
    /// separately) since the enum shape above only carries a `String`.
    /// `std::io::Error`'s own `Display` renders a broken-pipe failure as
    /// either `"broken pipe"` (lowercase, `From<ErrorKind>`'s own "simple"
    /// error, as constructed directly from a `std::io::ErrorKind`) or
    /// `"Broken pipe (os error 32)"` (capitalized, a real OS error via
    /// `std::io::Error::last_os_error()`/`from_raw_os_error` -- the form an
    /// actual failed syscall produces) -- confirmed directly on this
    /// platform. Matched case-insensitively to cover both, rather than
    /// coupling to one exact rendering.
    pub fn is_broken_pipe(&self) -> bool {
        matches!(self, RestrictedError::IoError(s) if s.to_lowercase().contains("broken pipe"))
    }
}

impl fmt::Display for RestrictedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message())
    }
}

impl std::error::Error for RestrictedError {}

impl From<&str> for RestrictedError {
    fn from(s: &str) -> Self {
        RestrictedError::InvalidData(s.to_string())
    }
}

impl From<String> for RestrictedError {
    fn from(s: String) -> Self {
        RestrictedError::InvalidData(s)
    }
}

impl From<std::io::Error> for RestrictedError {
    fn from(e: std::io::Error) -> Self {
        RestrictedError::IoError(e.to_string())
    }
}

impl From<std::num::ParseIntError> for RestrictedError {
    fn from(e: std::num::ParseIntError) -> Self {
        RestrictedError::InvalidData(e.to_string())
    }
}

pub type RestrictedResult<T> = Result<T, RestrictedError>;

/// Mirrors `crush_lang::errors::data_error`'s own call shape
/// (`data_error(msg)` used as an early-return `CrushResult<T>`) -- kept as
/// its own name, distinct from `error` below, purely so call sites ported
/// from the full implementation didn't need renaming. Builds
/// `RestrictedError::InvalidData`, matching `crush_lang::errors::
/// CrushErrorType::InvalidData` exactly.
pub fn data_error<T>(message: impl Into<String>) -> RestrictedResult<T> {
    Err(RestrictedError::InvalidData(message.into()))
}

/// A generic, non-I/O failure -- also builds `RestrictedError::InvalidData`,
/// same as `data_error` (this crate's error path has no use for
/// crush_lang's own InvalidData-vs-GenericError distinction -- see this
/// module's own top doc comment for why). For a failure that actually wraps
/// a `std::io::Error`, use `io_error` below instead, or `?`/`.into()` on the
/// `std::io::Error` itself (see `From<std::io::Error>` above).
pub fn error<T>(message: impl Into<String>) -> RestrictedResult<T> {
    Err(RestrictedError::InvalidData(message.into()))
}

/// Builds `RestrictedError::IoError` directly from a message, for a call
/// site that already has its own formatted message describing an I/O
/// failure (e.g. one that embeds `std::io::Error::last_os_error()`'s own
/// `Display` output alongside other context) rather than an `std::io::Error`
/// value itself to convert via `From`/`.into()`.
pub fn io_error<T>(message: impl Into<String>) -> RestrictedResult<T> {
    Err(RestrictedError::IoError(message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_data_code_matches_crush_lang_type_name() {
        assert_eq!(RestrictedError::InvalidData("x".into()).code(), "InvalidData");
    }

    #[test]
    fn io_error_code_matches_crush_langs_real_iocase() {
        assert_eq!(RestrictedError::IoError("x".into()).code(), "IOError");
    }

    #[test]
    fn message_returns_the_wrapped_string_for_both_variants() {
        assert_eq!(RestrictedError::InvalidData("boom".into()).message(), "boom");
        assert_eq!(RestrictedError::IoError("boom".into()).message(), "boom");
    }

    #[test]
    fn is_broken_pipe_true_only_for_io_error_with_broken_pipe_text() {
        let broken: RestrictedError = std::io::Error::from(std::io::ErrorKind::BrokenPipe).into();
        assert!(broken.is_broken_pipe());

        let other_io: RestrictedError = std::io::Error::from(std::io::ErrorKind::PermissionDenied).into();
        assert!(!other_io.is_broken_pipe());

        assert!(!RestrictedError::InvalidData("Broken pipe".into()).is_broken_pipe());
    }
}
