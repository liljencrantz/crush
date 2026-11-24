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
//! `RestrictedError` is just an owned message string, plus the one extra bit
//! `is_broken_pipe()` below needs (see that method's own doc comment).
//! Nothing that flows through the restricted wire protocol's own error
//! path (a malformed frame, a disallowed element kind, an I/O error
//! writing a response) needs more than that -- there's no `catch`-block
//! type discrimination to support here the way `crush_lang::errors::
//! CrushError` needs for real Crush scripts, since these errors never
//! reach one directly: a native command's own `Err` gets flattened to a
//! plain string before it ever crosses the wire
//! (`write_restricted_response_minimal`), and the calling side (`crush`
//! itself, via its own full implementation) reconstructs a real
//! `CrushError` from that string on its own end.

use std::fmt;

#[derive(Debug)]
pub struct RestrictedError {
    message: String,
    /// Set only by `From<std::io::Error>`, and only to answer
    /// `is_broken_pipe()` -- a plain message string can't tell a broken
    /// pipe apart from any other I/O failure after the fact (matching a
    /// specific English sentence would be fragile and locale-dependent),
    /// but `std::io::ErrorKind` is a plain enum with no dependency cost of
    /// its own, so the one bit of structure worth keeping is kept.
    io_kind: Option<std::io::ErrorKind>,
}

impl RestrictedError {
    pub fn message(&self) -> String {
        self.message.clone()
    }

    /// Mirrors `crush_lang::errors::CrushError::is_broken_pipe` exactly
    /// (same check, `ErrorKind::BrokenPipe`, just read from this type's
    /// own narrower representation) -- used by `native-procs`/
    /// `native-threads`'s own `run()` to treat "the downstream consumer
    /// stopped reading early" as benign rather than a real failure, the
    /// same way the full implementation's calling side already does for
    /// the equivalent case on its own end of the same pipe.
    pub fn is_broken_pipe(&self) -> bool {
        self.io_kind == Some(std::io::ErrorKind::BrokenPipe)
    }
}

impl fmt::Display for RestrictedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RestrictedError {}

impl From<&str> for RestrictedError {
    fn from(s: &str) -> Self {
        RestrictedError { message: s.to_string(), io_kind: None }
    }
}

impl From<String> for RestrictedError {
    fn from(s: String) -> Self {
        RestrictedError { message: s, io_kind: None }
    }
}

impl From<std::io::Error> for RestrictedError {
    fn from(e: std::io::Error) -> Self {
        RestrictedError { io_kind: Some(e.kind()), message: e.to_string() }
    }
}

impl From<std::num::ParseIntError> for RestrictedError {
    fn from(e: std::num::ParseIntError) -> Self {
        RestrictedError { message: e.to_string(), io_kind: None }
    }
}

pub type RestrictedResult<T> = Result<T, RestrictedError>;

/// Mirrors `crush_lang::errors::data_error`'s own call shape
/// (`data_error(msg)` used as an early-return `CrushResult<T>`) -- kept as
/// its own name, distinct from `error` below, purely so call sites ported
/// from the full implementation didn't need renaming, even though both
/// build the exact same `RestrictedError` here (this crate's error path has no
/// use for `crush_lang`'s own InvalidData-vs-GenericError distinction --
/// see this module's own top doc comment for why).
pub fn data_error<T>(message: impl Into<String>) -> RestrictedResult<T> {
    Err(RestrictedError { message: message.into(), io_kind: None })
}

pub fn error<T>(message: impl Into<String>) -> RestrictedResult<T> {
    Err(RestrictedError { message: message.into(), io_kind: None })
}
