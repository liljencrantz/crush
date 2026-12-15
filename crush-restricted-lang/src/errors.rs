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
/// own top doc comment -- plus `External`, for a wrapped library's own named
/// error type. `code()` returns the exact same string
/// `crush_lang::errors::CrushErrorType`'s own type name would produce for
/// the matching variant (`"InvalidData"`/`"IOError"`), so a caller that
/// forwards this error's code onward (e.g. into a `model::Error{code,
/// message}` wire frame) round-trips to the same type crush-lang's own full
/// implementation would use.
#[derive(Debug)]
pub enum RestrictedError {
    InvalidData(String),
    /// `broken_pipe` is computed once, structurally, at the sole
    /// construction site that ever has a real `std::io::Error` to read it
    /// from (`From<std::io::Error>` below) -- see `is_broken_pipe()`'s own
    /// doc comment for why this can't instead be re-derived later from
    /// `message` alone.
    IoError { message: String, broken_pipe: bool },
    /// A failure reported by some other library the command wraps, under that
    /// library's own stable error type name (e.g. `"BatteryError"`) -- the same label
    /// the equivalent builtin reported as `$e.type` before moving out of crush, which
    /// crush's own side keeps as-is (`crush_error_type_from_code`'s catch-all arm).
    External { code: &'static str, message: String },
}

impl RestrictedError {
    pub fn message(&self) -> String {
        match self {
            RestrictedError::InvalidData(s) => s.clone(),
            RestrictedError::IoError { message, .. } => message.clone(),
            RestrictedError::External { message, .. } => message.clone(),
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
            RestrictedError::IoError { .. } => "IOError",
            RestrictedError::External { code, .. } => code,
        }
    }

    /// Mirrors `crush_lang::errors::CrushError::is_broken_pipe` exactly
    /// (same check, `ErrorKind::BrokenPipe`, just read from this type's own
    /// narrower representation) -- used by `native-procs`/`native-threads`/
    /// `native-ping`'s own `run()` to treat "the downstream consumer stopped
    /// reading early" as benign rather than a real failure, the same way the
    /// full implementation's calling side already does for the equivalent
    /// case on its own end of the same pipe.
    ///
    /// Deliberately reads a `bool` computed once, up front, from the real
    /// `std::io::Error::kind()` at construction time (see
    /// `From<std::io::Error>` below) rather than pattern-matching the
    /// message text: `std::io::Error`'s rendered text for a real OS error
    /// goes through `strerror`/`strerror_r`, which is locale-sensitive
    /// (`LC_MESSAGES`) -- under a non-English locale a genuine `EPIPE`
    /// wouldn't render anything resembling "broken pipe" at all, which would
    /// make a text-matching check silently stop recognizing a real, benign
    /// disconnect. `kind()` has no such problem: it's a plain `ErrorKind`
    /// enum value with no locale dependence, the same reasoning the old
    /// `{message, io_kind}` struct's own doc comment already gave for why it
    /// kept `io_kind` as a separate field rather than relying on `message`.
    pub fn is_broken_pipe(&self) -> bool {
        matches!(self, RestrictedError::IoError { broken_pipe, .. } if *broken_pipe)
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
        let broken_pipe = e.kind() == std::io::ErrorKind::BrokenPipe;
        RestrictedError::IoError { message: e.to_string(), broken_pipe }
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
/// value itself to convert via `From`/`.into()`. Always `broken_pipe: false`
/// -- every existing call site of this function (`hardening.rs`'s
/// `setgroups`/`setegid`/`seteuid`/re-elevate/rlimit-lowering failures) is a
/// privilege-dropping syscall, never a pipe write, so there's no real
/// `std::io::Error::kind()` to read here the way `From<std::io::Error>`
/// above has. A call site that *does* have a real `std::io::Error` should
/// use `.into()` instead, so `is_broken_pipe()` reads the genuine `kind()`.
pub fn io_error<T>(message: impl Into<String>) -> RestrictedResult<T> {
    Err(RestrictedError::IoError { message: message.into(), broken_pipe: false })
}

/// Converts a wrapped library's own `Result` into a `RestrictedResult`, labelled with
/// that library's stable error type name -- this crate's counterpart to crush's own
/// `.to_crush(type_name)` (`src/builtins/external_error.rs`).
pub trait ToRestrictedError<T> {
    fn to_restricted(self, code: &'static str) -> RestrictedResult<T>;
}

impl<T, E: fmt::Display> ToRestrictedError<T> for Result<T, E> {
    fn to_restricted(self, code: &'static str) -> RestrictedResult<T> {
        self.map_err(|e| RestrictedError::External { code, message: e.to_string() })
    }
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
        assert_eq!(RestrictedError::IoError { message: "x".into(), broken_pipe: false }.code(), "IOError");
    }

    #[test]
    fn external_error_keeps_its_own_code_and_message() {
        let e = Err::<(), _>("no battery").to_restricted("BatteryError").unwrap_err();
        assert_eq!(e.code(), "BatteryError");
        assert_eq!(e.message(), "no battery");
        assert!(!e.is_broken_pipe());
    }

    #[test]
    fn message_returns_the_wrapped_string_for_both_variants() {
        assert_eq!(RestrictedError::InvalidData("boom".into()).message(), "boom");
        assert_eq!(
            RestrictedError::IoError { message: "boom".into(), broken_pipe: false }.message(),
            "boom"
        );
    }

    #[test]
    fn is_broken_pipe_true_only_for_io_error_with_broken_pipe_kind() {
        // The real construction path: `From<std::io::Error>` reads
        // `e.kind()` structurally, not the (locale-sensitive) message text.
        let broken: RestrictedError = std::io::Error::from(std::io::ErrorKind::BrokenPipe).into();
        assert!(broken.is_broken_pipe());

        let other_io: RestrictedError = std::io::Error::from(std::io::ErrorKind::PermissionDenied).into();
        assert!(!other_io.is_broken_pipe());

        assert!(!RestrictedError::InvalidData("Broken pipe".into()).is_broken_pipe());
    }

    /// Guards against the exact regression this check exists to prevent:
    /// a message that merely *looks like* a broken pipe (in whatever
    /// language) must not flip `is_broken_pipe()` to `true` unless the
    /// `broken_pipe` bit was actually set from a real `ErrorKind::
    /// BrokenPipe`. Stands in for an actual non-English locale, which isn't
    /// reliably controllable from a plain `#[test]`.
    #[test]
    fn is_broken_pipe_ignores_message_text_entirely() {
        let fake = RestrictedError::IoError { message: "rupture de pipe (os error 32)".into(), broken_pipe: false };
        assert!(!fake.is_broken_pipe());

        let real_but_relabeled = RestrictedError::IoError { message: "some unrelated text".into(), broken_pipe: true };
        assert!(real_but_relabeled.is_broken_pipe());
    }
}
