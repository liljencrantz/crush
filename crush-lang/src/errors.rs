use prost::DecodeError;
/// Crush error handling type.
///
/// Because Crush has a very large number of builtins, many of which use a third party library
/// that implements its own Error handling, the `CrushErrorType` is insanely large.
/// It doesn't do anything that is weird or unusual, it's just big.
///
/// Not every third-party error type gets its own dedicated variant, though: this type lives
/// in the `crush-lang` crate, which is deliberately kept free of the heavy, optional
/// dependencies (`tonic`, `ssh2`, `trust-dns-client`, `reqwest`, `dbus`, ...) that only `crush`'s own `builtins` actually need -- see that crate's own
/// docs. A third-party error type whose crate isn't otherwise needed here uses the generic
/// `External` variant instead of a dedicated one -- see `external_error`/`to_crush_error`.
use crate::lang::ast::location::Location;
use crate::lang::ast::source::Source;
use crate::lang::ast::token;
use crate::lang::state::scope::Scope;
use CrushErrorType::*;

#[derive(Debug)]
pub enum CrushErrorType {
    InvalidArgument(String),
    InvalidData(String),
    GenericError(String),
    /// Raised by the `assert` builtin when its condition is false. A dedicated variant
    /// (rather than reusing `InvalidArgument`/`GenericError`) so a `catch` block can
    /// discriminate a failed assertion from any other kind of error by `$e.type ==
    /// "AssertionError"`, without depending on message wording.
    AssertionError(String),
    /// Raised by the static validation pass (`crate::lang::validate`) when it rejects a
    /// unit of code before any of it runs. A dedicated variant so that being rejected up
    /// front can be told apart from failing while running: a `catch` block can test
    /// `$e.type == "ValidationError"`, and `crush file.crush` exits with status 2
    /// instead of 1 when this is what reached the top.
    ValidationError(String),
    /// Raised by the `cmd` builtin when the external process it spawned exits with a
    /// nonzero status. A dedicated variant (rather than reusing `InvalidArgument`/
    /// `GenericError`) so a `catch` block can discriminate a failed external command's
    /// exit code from any other kind of error by `$e.type == "ExternalCommandError"`,
    /// without depending on message wording. Deliberately NOT raised for a child killed
    /// by a signal (`WaitStatus::Signaled`) -- see the `Signaled` arm in
    /// `builtins::control::cmd::spawn_child_wait` for why that case is handled
    /// separately and must stay non-fatal (e.g. a pipeline stage dying of `SIGPIPE`
    /// when a downstream consumer like `head` stops reading early is normal, not a
    /// command failure).
    ExternalCommandError(String),
    /// Synthesized host-side -- never raised directly by a builtin -- when a child
    /// process's exit status turns out to be a failure that is neither a known exit
    /// code nor a known signal, or whose detail the caller didn't pass along (in
    /// practice: `$remote.exec`, whose `remote.rs` reads the SSH channel's real exit
    /// code and exit signal but currently collapses them into a bare success flag
    /// before the backstop sees them -- it could report the specific variants below,
    /// but doesn't yet; a local child gets `ProcessExitedWithStatus`/
    /// `ProcessKilledBySignal` below instead) and no structured `Error` frame was already received for
    /// that response (see the "Exit-status backstop" design note: the specific error a
    /// command already reported wins over this generic one). A dedicated variant so a
    /// `catch` block can discriminate this failure mode by `$e.type ==
    /// "ExecutionError"`, without depending on message wording.
    ExecutionError(String),
    /// The exit-status backstop's specific error for a locally spawned child that
    /// exited cleanly but with a nonzero status, without first sending a structured
    /// `Error` frame (see `serialization::check_exit_status`). Built host-side from
    /// the child's real, observed `ExitStatus` -- never reconstructed from a wire
    /// code, which is why `crush_error_type_from_code` has no arm for it.
    ProcessExitedWithStatus(String),
    /// The same as `ProcessExitedWithStatus`, for a child killed by a signal instead
    /// (including a crash such as `SIGSEGV`). `ExecutionError` stays the fallback for
    /// an exit status that is neither, and for a caller that discards the detail --
    /// currently `remote.rs`, which reduces the SSH channel's real exit code/signal to
    /// a bare success flag before the backstop sees them.
    ProcessKilledBySignal(String),
    /// A user-raised error from the `throw` builtin: `(error_type, message)`. Unlike
    /// every other variant, its `type_name()` is the caller's own string rather than
    /// the Rust variant name -- see `type_name()`'s special case below -- so a script
    /// can `catch` and discriminate on a custom error type of its own choosing.
    Thrown(String, String),
    SendError(String),
    RecvError(crossbeam::channel::RecvError),
    RecvTimeoutError(crossbeam::channel::RecvTimeoutError),
    SelectTimeoutError(crossbeam::channel::SelectTimeoutError),
    EOFError,
    Terminate,
    IOError(std::io::Error),
    RegexError(regex::Error),
    ParseIntError(std::num::ParseIntError),
    ParseFloatError(std::num::ParseFloatError),
    ParseBoolError(std::str::ParseBoolError),
    LexicalError(crate::lang::ast::lexer::LexicalError),
    ParseError(String, Option<Location>),
    NumFormatError(num_format::Error),
    PoisonError(String),
    TryFromIntError(std::num::TryFromIntError),
    FromUtf8Error(std::string::FromUtf8Error),
    OutOfRangeError(chrono::OutOfRangeError),
    VarError(std::env::VarError),
    ByteUnitError(String),
    NixError(nix::errno::Errno),
    Utf8Error(std::str::Utf8Error),
    SerdeJsonError(serde_json::Error),
    ChronoParseError(chrono::ParseError),
    LoginsError(String),
    CharTryFromError(std::char::CharTryFromError),
    SerializationError(String),
    InvalidJump(String),
    AddrParseError(std::net::AddrParseError),
    Message(markdown::message::Message),
    ProstDecodeError(DecodeError),
    /// A third-party error type that isn't worth `CrushErrorType` giving a dedicated
    /// variant for -- most of them: `tonic`, `ssh2`, `trust-dns-client`, `reqwest`,
    /// `battery`, `dbus`, `systemd`, `notify`, `mountpoints`, `netstat2`, `http`,
    /// `prost-reflect`, `toml`, `serde_yaml_ng`, `roxmltree`, `hex`, ... -- giving each of
    /// those its own variant (as this type once did) would mean this crate needing every
    /// one of those crates as a real dependency just to spell out the variant's field
    /// type, which defeats the entire point of splitting `crush-lang` out as its own
    /// lean crate (see the module doc comment above). Carries the same stable type-name
    /// label `type_name()`/`$e.type` used to expose for that type's own former dedicated
    /// variant (e.g. `"NotifyError"`), and that error's own `Display` text -- exactly
    /// what `message()` rendered for every other variant below (always `e.to_string()`)
    /// -- so this is a representation change only, not a behavior change: a script
    /// catching on `$e.type`/reading `$e.message` sees the exact same values either way.
    /// Built via `external_error`/`to_crush_error`; a builtin in a crate that still
    /// depends on one of these third-party crates constructs one explicitly instead of
    /// relying on `?`'s automatic `From` conversion, since `CrushError` can no longer
    /// implement `From` for a type from a crate `crush-lang` itself doesn't depend on.
    External(&'static str, String),
}

impl CrushErrorType {
    /// A short, stable name for this variant, e.g. `"IOError"` or `"InvalidArgument"`.
    /// Derived from the variant's own `Debug` output (which starts with the bare variant
    /// name whether or not it carries fields) rather than a hand-maintained match, so it
    /// can't drift out of sync as variants are added, removed or renamed.
    pub fn type_name(&self) -> String {
        if let Thrown(error_type, _) = self {
            return error_type.clone();
        }
        if let External(type_name, _) = self {
            return type_name.to_string();
        }
        format!("{:?}", self)
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect()
    }
}

/// Rebuilds a `CrushErrorType` from the stable wire code produced by `type_name()` --
/// the inverse of that function for every variant listed below. Used when decoding an
/// `Error`/`Log` frame received over the wire from a native command or pup child: the
/// code travels as a plain string (see `type_name()`), and this turns it back into a
/// real `CrushErrorType` locally.
///
/// One match arm per existing variant whose shape is exactly `SomeVariant(String)` --
/// reusing that variant's own constructor and its own name, which is exactly what
/// `type_name()` already produces for it. Every other variant (wrapping a third-party
/// type with no sensible String-only reconstruction, carrying extra fields, or
/// carrying no payload at all -- e.g. `RegexError(regex::Error)`, `NixError`,
/// `Thrown(String, String)`, `ParseError(String, Option<Location>)`, `EOFError`) isn't
/// listed here at all, so a code naming one of those falls through to the same `_ =>`
/// fallback as a genuinely unrecognized/future code: `External`, built from this
/// call's own `code`/`message`.
///
/// `External`'s first field is `&'static str`, but `code` arrives here as a borrowed
/// `&str` slice of an owned `String` read off the wire -- there's no `'static` string
/// to reference. This leaks a one-off `Box<str>` per call via `Box::leak` rather than
/// threading a lifetime through `CrushErrorType` or standing up a global interning
/// cache: this function runs once per *received* error frame, not in a hot per-row
/// loop, so the leaked bytes are bounded by the number of distinct unrecognized/foreign
/// error codes a process ever receives over its entire lifetime -- negligible in
/// practice, and simpler than a `Mutex<HashSet<...>>` interner for the same result.
pub fn crush_error_type_from_code(code: &str, message: String) -> CrushErrorType {
    match code {
        "InvalidArgument" => InvalidArgument(message),
        "InvalidData" => InvalidData(message),
        "GenericError" => GenericError(message),
        "AssertionError" => AssertionError(message),
        "ValidationError" => ValidationError(message),
        "ExternalCommandError" => ExternalCommandError(message),
        "ExecutionError" => ExecutionError(message),
        "SendError" => SendError(message),
        "PoisonError" => PoisonError(message),
        "ByteUnitError" => ByteUnitError(message),
        "LoginsError" => LoginsError(message),
        "SerializationError" => SerializationError(message),
        "InvalidJump" => InvalidJump(message),
        _ => External(Box::leak(code.to_string().into_boxed_str()), message),
    }
}

#[derive(Debug)]
pub struct CrushError {
    error_type: CrushErrorType,
    source: Option<Source>,
    command: Option<String>,
    trace: Option<String>,
}

impl CrushError {
    pub fn is_disconnected(&self) -> bool {
        match &self.error_type {
            RecvTimeoutError(e) => e.is_disconnected(),
            RecvError(_) => true,
            EOFError => true,
            _ => false,
        }
    }

    /// True if this error is a `SendError` -- i.e. sending on a channel failed because
    /// every receiver on the other end has been dropped. Crossbeam's `SendError` has no
    /// other failure mode: it always specifically means "nobody is listening anymore",
    /// a normal, expected condition (e.g. a downstream `head`/`take` stopping early),
    /// not a genuine command failure.
    ///
    /// Deliberately a separate check from `is_disconnected()` above, not folded into
    /// it: that one treats a `RecvError` as benign too, for a different reason (an
    /// upstream read hitting end-of-stream via a raw `.recv()`/`.read()` rather than
    /// `TableStreamReader::next_row()`). Reusing it here would also silently swallow
    /// exactly the class of bug `next_row()` exists to eliminate -- a command that
    /// should treat its own input's exhaustion as `Ok(None)` but instead propagates
    /// the raw `RecvError` as a real failure.
    pub fn is_send_disconnected(&self) -> bool {
        matches!(&self.error_type, SendError(_))
    }

    /// True exactly for a `std::io::ErrorKind::BrokenPipe` wrapped as a plain
    /// `CrushErrorType::IOError` -- the shape a write takes once the other end of a
    /// pipe has gone away (e.g. a downstream pipeline stage that stopped reading
    /// early, or a native-command child process that already exited after its own
    /// stdout write hit `EPIPE`). Deliberately narrow: any *other* I/O error kind
    /// (permission denied, disk full, ...) must still propagate as a real failure,
    /// so this is checked with a `matches!` against the specific variant/kind rather
    /// than just "is this any `IOError` at all". Shared by every call site that needs
    /// to treat a broken-pipe write as benign rather than a hard error -- see
    /// `crate::command::native`'s own callers for the reasoning in each specific
    /// case.
    pub fn is_broken_pipe(&self) -> bool {
        matches!(
            &self.error_type,
            IOError(e) if e.kind() == std::io::ErrorKind::BrokenPipe
        )
    }

    pub fn error_type(&self) -> &CrushErrorType {
        &self.error_type
    }

    pub fn message(&self) -> String {
        match &self.error_type {
            InvalidArgument(s) | InvalidData(s) | GenericError(s) | AssertionError(s) | ValidationError(s) | ExternalCommandError(s) | ExecutionError(s)
            | ProcessExitedWithStatus(s) | ProcessKilledBySignal(s) => s.clone(),
            Thrown(_, message) => message.clone(),
            SendError(e) => e.to_string(),
            EOFError => "EOF error".to_string(),
            Terminate => "Job termination requested".to_string(),
            IOError(e) => e.to_string(),
            RegexError(e) => e.to_string(),
            ParseIntError(e) => e.to_string(),
            ParseFloatError(e) => e.to_string(),
            LexicalError(e) => e.to_string(),
            ParseError(e, _) => e.to_string(),
            RecvError(e) => e.to_string(),
            RecvTimeoutError(e) => e.to_string(),
            SelectTimeoutError(e) => e.to_string(),
            NumFormatError(e) => e.to_string(),
            PoisonError(e) => e.to_string(),
            ParseBoolError(e) => e.to_string(),
            TryFromIntError(e) => e.to_string(),
            FromUtf8Error(e) => e.to_string(),
            OutOfRangeError(e) => e.to_string(),
            VarError(e) => e.to_string(),
            ByteUnitError(e) => e.to_string(),
            NixError(e) => e.to_string(),
            Utf8Error(e) => e.to_string(),
            SerdeJsonError(e) => e.to_string(),
            ChronoParseError(e) => e.to_string(),
            LoginsError(e) => e.to_string(),
            CharTryFromError(e) => e.to_string(),
            SerializationError(e) => e.to_string(),
            InvalidJump(e) => e.to_string(),
            AddrParseError(e) => e.to_string(),
            Message(m) => m.to_string(),
            ProstDecodeError(e) => e.to_string(),
            External(_, message) => message.clone(),
        }
    }

    pub fn location(&self) -> Option<Location> {
        self.source.as_ref().map(|s| s.location())
    }

    pub fn command(&self) -> &Option<String> {
        &self.command
    }

    pub fn source(&self) -> &Option<Source> {
        &self.source
    }

    pub fn trace(&self) -> &Option<String> {
        &self.trace
    }

    /// Returns an identical error but with the specified source location
    pub fn with_source(self, source: &Source) -> CrushError {
        CrushError {
            error_type: self.error_type,
            source: Some(source.clone()),
            command: self.command,
            trace: self.trace,
        }
    }

    /// Fills in the source with the specified value if no other value already exists.
    /// If a value already exists, use that instead.
    ///
    /// Parse errors include the offest into the source code, but do not include
    /// the full text. For parse errors, calling this method on the output of
    /// the AST build phase is necessary in order to get readable error messages.
    pub fn with_source_fallback(self, source: &Source) -> CrushError {
        match (&self.error_type, &self.source) {
            (ParseError(_, Some(l)), None) => CrushError {
                source: Some(source.clone().substring(*l)),
                error_type: self.error_type,
                command: self.command,
                trace: self.trace,
            },
            (_, None) => CrushError {
                error_type: self.error_type,
                source: Some(source.clone()),
                command: self.command,
                trace: self.trace,
            },
            _ => self,
        }
    }

    pub fn is_eof(&self) -> bool {
        matches!(self.error_type(), EOFError)
    }

    /// Returns an identical error but with the specified command name filled in.
    pub fn with_command(self, cmd: impl Into<String>) -> CrushError {
        CrushError {
            error_type: self.error_type,
            source: self.source,
            command: Some(cmd.into()),
            trace: self.trace,
        }
    }

    /// Returns the same error, of the same type, with `prefix` put in front of its
    /// message -- to say what failed (`"`repr`: "`, say) without losing what kind of
    /// failure it was. An error that wraps a third-party error value rather than a
    /// message of its own (an `IOError`, a `RegexError`, ...) has no message to put a
    /// prefix in front of, and is returned unchanged.
    pub fn with_message_prefix(self, prefix: &str) -> CrushError {
        let prefixed = |message: String| format!("{}{}", prefix, message);
        let error_type = match self.error_type {
            InvalidArgument(m) => InvalidArgument(prefixed(m)),
            InvalidData(m) => InvalidData(prefixed(m)),
            GenericError(m) => GenericError(prefixed(m)),
            AssertionError(m) => AssertionError(prefixed(m)),
            ValidationError(m) => ValidationError(prefixed(m)),
            ExternalCommandError(m) => ExternalCommandError(prefixed(m)),
            ExecutionError(m) => ExecutionError(prefixed(m)),
            ProcessExitedWithStatus(m) => ProcessExitedWithStatus(prefixed(m)),
            ProcessKilledBySignal(m) => ProcessKilledBySignal(prefixed(m)),
            Thrown(t, m) => Thrown(t, prefixed(m)),
            SendError(m) => SendError(prefixed(m)),
            ParseError(m, location) => ParseError(prefixed(m), location),
            PoisonError(m) => PoisonError(prefixed(m)),
            ByteUnitError(m) => ByteUnitError(prefixed(m)),
            LoginsError(m) => LoginsError(prefixed(m)),
            SerializationError(m) => SerializationError(prefixed(m)),
            InvalidJump(m) => InvalidJump(prefixed(m)),
            External(t, m) => External(t, prefixed(m)),
            other => other,
        };
        CrushError { error_type, ..self }
    }

    /// Returns the same error with `suffix` added after its message, e.g. a hint on what
    /// to do about it. Unlike `with_message_prefix`, an error wrapping a third-party error
    /// value (a `SerdeJsonError`, an `IOError`, ...) gets the suffix too: it becomes an
    /// `External` error with the same type name (what `$e.type` gives) and its message
    /// plus the suffix.
    pub fn with_message_suffix(self, suffix: &str) -> CrushError {
        let suffixed = |message: String| format!("{}{}", message, suffix);
        let whole_message = self.message();
        let type_name = self.error_type.type_name();
        let error_type = match self.error_type {
            InvalidArgument(m) => InvalidArgument(suffixed(m)),
            InvalidData(m) => InvalidData(suffixed(m)),
            GenericError(m) => GenericError(suffixed(m)),
            AssertionError(m) => AssertionError(suffixed(m)),
            ValidationError(m) => ValidationError(suffixed(m)),
            ExternalCommandError(m) => ExternalCommandError(suffixed(m)),
            ExecutionError(m) => ExecutionError(suffixed(m)),
            ProcessExitedWithStatus(m) => ProcessExitedWithStatus(suffixed(m)),
            ProcessKilledBySignal(m) => ProcessKilledBySignal(suffixed(m)),
            Thrown(t, m) => Thrown(t, suffixed(m)),
            SendError(m) => SendError(suffixed(m)),
            ParseError(m, location) => ParseError(suffixed(m), location),
            PoisonError(m) => PoisonError(suffixed(m)),
            ByteUnitError(m) => ByteUnitError(suffixed(m)),
            LoginsError(m) => LoginsError(suffixed(m)),
            SerializationError(m) => SerializationError(suffixed(m)),
            InvalidJump(m) => InvalidJump(suffixed(m)),
            External(t, m) => External(t, suffixed(m)),
            EOFError => EOFError,
            Terminate => Terminate,
            _ => External(Box::leak(type_name.into_boxed_str()), suffixed(whole_message)),
        };
        CrushError { error_type, ..self }
    }

    /// Returns an identical error but with its stack trace populated based on the
    /// supplied scope.
    pub fn with_trace(self, scope: &Scope) -> CrushError {
        CrushError {
            error_type: self.error_type,
            source: self.source,
            command: self.command,
            trace: scope.stack_trace().ok(),
        }
    }
}

impl From<CrushErrorType> for CrushError {
    fn from(e: CrushErrorType) -> Self {
        CrushError {
            error_type: e,
            source: None,
            command: None,
            trace: None,
        }
    }
}

impl std::fmt::Display for CrushError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

/// Lets a `CrushError` be smuggled through an `io::Error` via `io::Error::other` --
/// see `ChannelReader::read` in `crate::lang::data::binary` and this file's own
/// `From<std::io::Error>` impl, which unwraps it back out again.
impl std::error::Error for CrushError {}

impl From<std::io::Error> for CrushError {
    fn from(e: std::io::Error) -> Self {
        // A read from a BinaryReader backed by a still-running producer job (see
        // BinaryReader::set_producer_job) smuggles a real CrushError through here rather
        // than reporting a genuine I/O failure -- unwrap it back out instead of
        // reporting the generic IOError it would otherwise become, exactly like
        // TableInputStream::recv already does for its own equivalent case.
        if e.get_ref().map(|inner| inner.is::<CrushError>()).unwrap_or(false) {
            if let Some(boxed) = e.into_inner() {
                if let Ok(real) = boxed.downcast::<CrushError>() {
                    return *real;
                }
            }
            return GenericError("lost a smuggled CrushError while unwrapping an io::Error".to_string()).into();
        }
        IOError(e).into()
    }
}

impl From<regex::Error> for CrushError {
    fn from(e: regex::Error) -> Self {
        RegexError(e).into()
    }
}

impl From<std::num::ParseIntError> for CrushError {
    fn from(e: std::num::ParseIntError) -> Self {
        ParseIntError(e).into()
    }
}

impl From<std::num::ParseFloatError> for CrushError {
    fn from(e: std::num::ParseFloatError) -> Self {
        ParseFloatError(e).into()
    }
}

impl From<std::net::AddrParseError> for CrushError {
    fn from(e: std::net::AddrParseError) -> Self {
        AddrParseError(e).into()
    }
}

impl From<crate::lang::ast::lexer::LexicalError> for CrushError {
    fn from(e: crate::lang::ast::lexer::LexicalError) -> Self {
        LexicalError(e).into()
    }
}

/// The error for a single-quoted literal (`'...'`), which is reserved for future binary
/// literals.
pub const SINGLE_QUOTE_RESERVED: &str =
    "Single-quoted literals ('...') are reserved for future binary literals. Use double quotes (\"...\") for a string";

impl From<lalrpop_util::ParseError<usize, token::Token, crate::lang::ast::lexer::LexicalError>>
    for CrushError
{
    fn from(
        e: lalrpop_util::ParseError<usize, token::Token, crate::lang::ast::lexer::LexicalError>,
    ) -> Self {
        let location = match e {
            lalrpop_util::ParseError::InvalidToken { location } => {
                Some(Location::new(location, location))
            }
            lalrpop_util::ParseError::UnrecognizedEof { location, .. } => {
                Some(Location::new(location, location))
            }
            lalrpop_util::ParseError::UnrecognizedToken { ref token, .. } => {
                Some(Location::new(token.0, token.2))
            }
            lalrpop_util::ParseError::ExtraToken { ref token } => {
                Some(Location::new(token.0, token.2))
            }
            lalrpop_util::ParseError::User { .. } => None,
        };
        let message = match &e {
            lalrpop_util::ParseError::UnrecognizedToken {
                token: (_, token::Token::SingleQuoted(..), _),
                ..
            } => SINGLE_QUOTE_RESERVED.to_string(),
            _ => e.to_string(),
        };
        CrushError {
            error_type: ParseError(message, location),
            command: None,
            // Fixme: Losing location information here
            source: None,
            trace: None,
        }
    }
}

impl<T> From<crossbeam::channel::SendError<T>> for CrushError {
    fn from(e: crossbeam::channel::SendError<T>) -> Self {
        SendError(e.to_string()).into()
    }
}

impl From<crossbeam::channel::RecvError> for CrushError {
    fn from(e: crossbeam::channel::RecvError) -> Self {
        RecvError(e).into()
    }
}

impl From<crossbeam::channel::RecvTimeoutError> for CrushError {
    fn from(e: crossbeam::channel::RecvTimeoutError) -> Self {
        RecvTimeoutError(e).into()
    }
}

impl From<crossbeam::channel::SelectTimeoutError> for CrushError {
    fn from(e: crossbeam::channel::SelectTimeoutError) -> Self {
        SelectTimeoutError(e).into()
    }
}

impl From<num_format::Error> for CrushError {
    fn from(e: num_format::Error) -> Self {
        NumFormatError(e).into()
    }
}

impl From<std::num::TryFromIntError> for CrushError {
    fn from(e: std::num::TryFromIntError) -> Self {
        TryFromIntError(e).into()
    }
}

impl From<std::str::ParseBoolError> for CrushError {
    fn from(e: std::str::ParseBoolError) -> Self {
        ParseBoolError(e).into()
    }
}

impl From<std::string::FromUtf8Error> for CrushError {
    fn from(e: std::string::FromUtf8Error) -> Self {
        FromUtf8Error(e).into()
    }
}

impl From<chrono::OutOfRangeError> for CrushError {
    fn from(e: chrono::OutOfRangeError) -> Self {
        OutOfRangeError(e).into()
    }
}

impl From<std::env::VarError> for CrushError {
    fn from(e: std::env::VarError) -> Self {
        VarError(e).into()
    }
}

impl From<nix::errno::Errno> for CrushError {
    fn from(e: nix::errno::Errno) -> Self {
        NixError(e).into()
    }
}

impl From<std::str::Utf8Error> for CrushError {
    fn from(e: std::str::Utf8Error) -> Self {
        Utf8Error(e).into()
    }
}

impl From<serde_json::Error> for CrushError {
    fn from(e: serde_json::Error) -> Self {
        SerdeJsonError(e).into()
    }
}

impl From<chrono::ParseError> for CrushError {
    fn from(e: chrono::ParseError) -> Self {
        ChronoParseError(e).into()
    }
}

impl From<std::char::CharTryFromError> for CrushError {
    fn from(e: std::char::CharTryFromError) -> Self {
        CharTryFromError(e).into()
    }
}

impl From<&str> for CrushError {
    fn from(e: &str) -> Self {
        InvalidData(e.to_string()).into()
    }
}

impl From<String> for CrushError {
    fn from(e: String) -> Self {
        InvalidData(e).into()
    }
}

impl From<&String> for CrushError {
    fn from(e: &String) -> Self {
        InvalidData(e.to_string()).into()
    }
}

impl From<markdown::message::Message> for CrushError {
    fn from(m: markdown::message::Message) -> Self {
        Message(m).into()
    }
}

impl From<DecodeError> for CrushError {
    fn from(s: DecodeError) -> Self {
        ProstDecodeError(s).into()
    }
}

pub type CrushResult<T> = Result<T, CrushError>;

/// Builds a `CrushError` from a third-party error type whose crate `crush-lang` doesn't
/// depend on (see `CrushErrorType::External`'s own doc comment) -- e.g.
/// `foo().map_err(|e| to_crush_error("NotifyError", e))?` in a builtin that still depends
/// on `notify` itself. `type_name` should match that type's own former dedicated variant
/// name (if it had one before this existed) so a script's `$e.type` check keeps working
/// unchanged; `message` is typically just the error's own `Display`/`ToString` text.
pub fn to_crush_error(type_name: &'static str, message: impl Into<String>) -> CrushError {
    CrushError::from(External(type_name, message.into()))
}

/// Emit this error when a stream is unexpectedly closed.
pub fn eof_error<T>() -> CrushResult<T> {
    Err(EOFError.into())
}

/// Emit this error when a command is notified to terminate
pub fn terminate<T>() -> CrushResult<T> {
    Err(Terminate.into())
}

/// Emit this error when the combination of arguments to a command were invalid without one specific
/// argument being the problem.
pub fn command_error<T>(message: impl Into<String>) -> CrushResult<T> {
    Err(InvalidArgument(message.into()).into())
}

/// Emit this error when serialization to/from pup format fails.
pub fn serialization_error<T>(message: impl Into<String>) -> CrushResult<T> {
    Err(SerializationError(message.into()).into())
}

/// Emit this error when one specific argument to a command is invalid.
pub fn argument_error<T>(message: impl Into<String>, source: &Source) -> CrushResult<T> {
    Err(CrushError::from(InvalidArgument(message.into())).with_source(source))
}

/// Emit this error when a command reads unexpected/invalid data from input
pub fn data_error<T>(message: impl Into<String>) -> CrushResult<T> {
    Err(InvalidData(message.into()).into())
}

/// Backs the `assert` builtin: raised when its condition is false. Catchable and
/// discriminable by `$e.type == "AssertionError"` (see `CrushErrorType::AssertionError`).
pub fn assertion_error<T>(message: impl Into<String>) -> CrushResult<T> {
    Err(AssertionError(message.into()).into())
}

/// Backs the `cmd` builtin: raised when the external process it spawned exits with a
/// nonzero status. Catchable and discriminable by `$e.type == "ExternalCommandError"`
/// (see `CrushErrorType::ExternalCommandError`).
pub fn external_command_error<T>(message: impl Into<String>) -> CrushResult<T> {
    Err(ExternalCommandError(message.into()).into())
}

/// Emit this error when attempting to jump in an invalid way, e.g. calling continue outside of a
/// loop.
pub fn invalid_jump<T>(message: impl Into<String>) -> CrushResult<T> {
    Err(InvalidJump(message.into()).into())
}

pub fn login_error<T>(message: impl Into<String>) -> CrushResult<T> {
    Err(LoginsError(message.into()).into())
}

pub fn byte_unit_error<T>(s: &str) -> CrushResult<T> {
    Err(ByteUnitError(format!("Unknown byte unit {}", s)).into())
}

pub fn error<T>(message: impl Into<String>) -> CrushResult<T> {
    Err(GenericError(message.into()).into())
}

/// Backs the `throw` builtin: a user-chosen error type name paired with a message,
/// catchable and discriminable on that same type name (see `CrushErrorType::Thrown`).
pub fn throw_error<T>(error_type: impl Into<String>, message: impl Into<String>) -> CrushResult<T> {
    Err(Thrown(error_type.into(), message.into()).into())
}

pub fn compile_error<T>(message: impl Into<String>, source: &Source) -> CrushResult<T> {
    Err(CrushError::from(GenericError(message.into())).with_source(source))
}

/// Utility methods for dealing with Crush results
pub trait CrushResultExtra {
    /// If this result is an error, fill in the command name into the error data.
    fn with_command(self, cmd: impl Into<String>) -> Self;

    fn with_source_fallback(self, source: &Source) -> Self;

    /// If this result is an error, populate its stack trace based ob the supplied scope.
    fn with_trace(self, scope: &Scope) -> Self;
}

pub fn with_source<Value, Error>(res: Result<Value, Error>, source: &Source) -> CrushResult<Value>
where
    CrushError: From<Error>,
{
    match res {
        Ok(v) => Ok(v),
        Err(e) => Err(CrushError::from(e).with_source(source)),
    }
}

impl<V> CrushResultExtra for CrushResult<V> {
    fn with_command(self, cmd: impl Into<String>) -> CrushResult<V> {
        match self {
            Ok(_) => self,
            Err(err) => Err(err.with_command(cmd)),
        }
    }

    fn with_source_fallback(self, source: &Source) -> Self {
        match self {
            Ok(_) => self,
            Err(err) => Err(err.with_source_fallback(source)),
        }
    }

    fn with_trace(self, scope: &Scope) -> Self {
        match self {
            Ok(_) => self,
            Err(err) => Err(err.with_trace(scope)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_code_round_trips_through_type_name() {
        let original = CrushErrorType::InvalidData("x".into());
        let code = original.type_name();
        let rebuilt = crush_error_type_from_code(&code, "x".into());
        assert!(matches!(rebuilt, CrushErrorType::InvalidData(m) if m == "x"));
    }

    /// A prefixed error keeps its type (and, for a thrown error, its custom type).
    #[test]
    fn message_prefix_keeps_the_error_type() {
        for e in [
            CrushError::from(InvalidArgument("x".into())),
            CrushError::from(SerializationError("x".into())),
            CrushError::from(Thrown("Custom".into(), "x".into())),
            CrushError::from(External("SomeError", "x".into())),
        ] {
            let type_name = e.error_type().type_name();
            let prefixed = e.with_message_prefix("p: ");
            assert_eq!(prefixed.error_type().type_name(), type_name);
            assert_eq!(prefixed.message(), "p: x");
        }
        // No message of its own to prefix: unchanged.
        let io = CrushError::from(IOError(std::io::Error::other("x"))).with_message_prefix("p: ");
        assert!(matches!(io.error_type(), IOError(_)));
        assert_eq!(io.message(), "x");
    }

    #[test]
    fn unrecognized_code_falls_back_to_external() {
        let rebuilt = crush_error_type_from_code("SomeFutureVariant", "x".into());
        assert!(matches!(rebuilt, CrushErrorType::External(_, msg) if msg == "x"));
    }

    #[test]
    fn execution_error_type_name_is_stable() {
        assert_eq!(CrushErrorType::ExecutionError("x".into()).type_name(), "ExecutionError");
    }

    /// Both are built host-side from a real `ExitStatus`, never from a wire code, so
    /// `type_name()`'s ordinary `Debug`-derived fallback is all that names them.
    #[test]
    fn process_exit_variants_have_stable_type_names_and_messages() {
        let exited: CrushError = CrushErrorType::ProcessExitedWithStatus("exited 7".into()).into();
        assert_eq!(exited.error_type().type_name(), "ProcessExitedWithStatus");
        assert_eq!(exited.message(), "exited 7");
        let killed: CrushError = CrushErrorType::ProcessKilledBySignal("signal 11".into()).into();
        assert_eq!(killed.error_type().type_name(), "ProcessKilledBySignal");
        assert_eq!(killed.message(), "signal 11");
    }
}
