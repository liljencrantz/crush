use prost::DecodeError;
use prost_reflect::DescriptorError;
/// Crush error handling type.
///
/// Because Crush has a very large number of builtins, many of which use a third party library
/// that implements its own Error handling, the `CrushErrorType` is insanely large.
/// It doesn't do anything that is weird or unusual, it's just big.
use crate::lang::ast::location::Location;
use crate::lang::ast::source::Source;
use crate::lang::ast::token;
use crate::lang::state::scope::Scope;
use CrushErrorType::*;
use reqwest::header::ToStrError;
use tonic::Status;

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
    ResolveConfParseError(resolv_conf::ParseError),
    DnsProtoError(trust_dns_client::proto::error::ProtoError),
    DnsClientError(trust_dns_client::error::ClientError),
    MountpointsError(mountpoints::Error),
    BatteryError(battery::Error),
    NixError(nix::errno::Errno),
    ReqwestError(reqwest::Error),
    Utf8Error(std::str::Utf8Error),
    SerdeJsonError(serde_json::Error),
    SerdeTomlError(toml::de::Error),
    SerdeTomlSerError(toml::ser::Error),
    SerdeYamlError(serde_yaml_ng::Error),
    SSH2Error(ssh2::Error),
    ChronoParseError(chrono::ParseError),
    LoginsError(String),
    CharTryFromError(std::char::CharTryFromError),
    SerializationError(String),
    InvalidJump(String),
    #[cfg(target_os = "linux")]
    DbusError(dbus::Error),
    #[cfg(target_os = "linux")]
    Roxmltree(roxmltree::Error),
    AddrParseError(std::net::AddrParseError),
    ToStrError(ToStrError),
    Message(markdown::message::Message),
    FromHexError(hex::FromHexError),
    GrpcError(Status),
    TonicTransportError(tonic::transport::Error),
    ProstDecodeError(DecodeError),
    ProstDescriptorError(prost_reflect::DescriptorError),
    InvalidUri(http::uri::InvalidUri),
    Netstat2Error(netstat2::error::Error),
    NotifyError(notify::Error),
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
        format!("{:?}", self)
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect()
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

    pub fn error_type(&self) -> &CrushErrorType {
        &self.error_type
    }

    pub fn message(&self) -> String {
        match &self.error_type {
            InvalidArgument(s) | InvalidData(s) | GenericError(s) | AssertionError(s) | ValidationError(s) | ExternalCommandError(s) => s.clone(),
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
            ResolveConfParseError(e) => e.to_string(),
            DnsProtoError(e) => e.to_string(),
            DnsClientError(e) => e.to_string(),
            MountpointsError(e) => e.to_string(),
            BatteryError(e) => e.to_string(),
            NixError(e) => e.to_string(),
            ReqwestError(e) => e.to_string(),
            Utf8Error(e) => e.to_string(),
            SerdeJsonError(e) => e.to_string(),
            SerdeTomlError(e) => e.to_string(),
            SerdeTomlSerError(e) => e.to_string(),
            SerdeYamlError(e) => e.to_string(),
            SSH2Error(e) => e.to_string(),
            ChronoParseError(e) => e.to_string(),
            LoginsError(e) => e.to_string(),
            CharTryFromError(e) => e.to_string(),
            SerializationError(e) => e.to_string(),
            InvalidJump(e) => e.to_string(),
            AddrParseError(e) => e.to_string(),
            ToStrError(e) => e.to_string(),
            Message(m) => m.to_string(),
            FromHexError(e) => e.to_string(),
            GrpcError(e) => e.to_string(),
            #[cfg(target_os = "linux")]
            DbusError(e) => e.message().unwrap_or("").to_string(),
            #[cfg(target_os = "linux")]
            Roxmltree(e) => e.to_string(),
            TonicTransportError(e) => e.to_string(),
            ProstDecodeError(e) => e.to_string(),
            ProstDescriptorError(e) => e.to_string(),
            InvalidUri(e) => e.to_string(),
            Netstat2Error(e) => e.to_string(),
            NotifyError(e) => e.to_string(),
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

impl From<hex::FromHexError> for CrushError {
    fn from(e: hex::FromHexError) -> Self {
        FromHexError(e).into()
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

impl From<ToStrError> for CrushError {
    fn from(e: ToStrError) -> Self {
        ToStrError(e).into()
    }
}

#[cfg(target_os = "linux")]
impl From<dbus::Error> for CrushError {
    fn from(e: dbus::Error) -> Self {
        DbusError(e).into()
    }
}

#[cfg(target_os = "linux")]
impl From<roxmltree::Error> for CrushError {
    fn from(e: roxmltree::Error) -> Self {
        Roxmltree(e).into()
    }
}

impl From<crate::lang::ast::lexer::LexicalError> for CrushError {
    fn from(e: crate::lang::ast::lexer::LexicalError) -> Self {
        LexicalError(e).into()
    }
}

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
        CrushError {
            error_type: ParseError(e.to_string(), location),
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

impl From<resolv_conf::ParseError> for CrushError {
    fn from(e: resolv_conf::ParseError) -> Self {
        ResolveConfParseError(e).into()
    }
}

impl From<trust_dns_client::proto::error::ProtoError> for CrushError {
    fn from(e: trust_dns_client::proto::error::ProtoError) -> Self {
        DnsProtoError(e).into()
    }
}

impl From<trust_dns_client::error::ClientError> for CrushError {
    fn from(e: trust_dns_client::error::ClientError) -> Self {
        DnsClientError(e).into()
    }
}

impl From<mountpoints::Error> for CrushError {
    fn from(e: mountpoints::Error) -> Self {
        MountpointsError(e).into()
    }
}

impl From<battery::Error> for CrushError {
    fn from(e: battery::Error) -> Self {
        BatteryError(e).into()
    }
}

impl From<nix::errno::Errno> for CrushError {
    fn from(e: nix::errno::Errno) -> Self {
        NixError(e).into()
    }
}

impl From<reqwest::Error> for CrushError {
    fn from(e: reqwest::Error) -> Self {
        ReqwestError(e).into()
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

impl From<toml::de::Error> for CrushError {
    fn from(e: toml::de::Error) -> Self {
        SerdeTomlError(e).into()
    }
}

impl From<toml::ser::Error> for CrushError {
    fn from(e: toml::ser::Error) -> Self {
        SerdeTomlSerError(e).into()
    }
}

impl From<serde_yaml_ng::Error> for CrushError {
    fn from(e: serde_yaml_ng::Error) -> Self {
        SerdeYamlError(e).into()
    }
}

impl From<ssh2::Error> for CrushError {
    fn from(e: ssh2::Error) -> Self {
        SSH2Error(e).into()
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

impl From<Status> for CrushError {
    fn from(s: Status) -> Self {
        GrpcError(s).into()
    }
}

impl From<tonic::transport::Error> for CrushError {
    fn from(s: tonic::transport::Error) -> Self {
        TonicTransportError(s).into()
    }
}

impl From<DecodeError> for CrushError {
    fn from(s: DecodeError) -> Self {
        ProstDecodeError(s).into()
    }
}

impl From<DescriptorError> for CrushError {
    fn from(s: DescriptorError) -> Self {
        ProstDescriptorError(s).into()
    }
}

impl From<http::uri::InvalidUri> for CrushError {
    fn from(s: http::uri::InvalidUri) -> Self {
        InvalidUri(s).into()
    }
}

impl From<netstat2::error::Error> for CrushError {
    fn from(s: netstat2::error::Error) -> Self {
        Netstat2Error(s).into()
    }
}

impl From<notify::Error> for CrushError {
    fn from(s: notify::Error) -> Self {
        NotifyError(s).into()
    }
}

pub type CrushResult<T> = Result<T, CrushError>;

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
            Err(err) => Err(CrushError {
                error_type: err.error_type,
                source: err.source,
                command: Some(cmd.into()),
                trace: err.trace,
            }),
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
            Err(err) => Err(CrushError {
                error_type: err.error_type,
                source: err.source,
                command: err.command,
                trace: scope.stack_trace().ok(),
            }),
        }
    }
}
