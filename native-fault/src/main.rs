//! `$test.fault`: a deliberately test-only, never-installed native command
//! (see `Cargo.toml`'s own `description` for why it can never be installed)
//! whose only job is to fail in a precisely chosen way, so golden tests can
//! exercise every path of the native-command error-propagation system end to
//! end against a real compiled binary rather than the in-process
//! `--native-test-fixture` stand-in.
//!
//! Every run does the same three things, in order:
//!
//! 1. sends `warnings` `Log` frames (as `Warning`s) onto its table stream;
//! 2. sends three ordinary rows (`seq` 0, 1, 2) -- enough to prove this is a
//!    real, pipeline-usable streaming command, not a contentless stub;
//! 3. fails according to `mode`:
//!    * `error`: a structured `Error` frame as the stream's last frame, then an
//!      exit with `exit_code` (default 1) anyway -- so the structured error and a
//!      nonzero exit status genuinely conflict, which is exactly what the
//!      backstop's "a structured error always wins" policy has to resolve (an
//!      exit status of 0 here would leave that policy nothing to override);
//!    * `exit`: `std::process::exit(exit_code)`;
//!    * `signal`/`segfault`: raises `signal_number`/`SIGSEGV` against itself.
//!
//! For every mode, the exit or raise happens only on the main
//! thread *after* the whole stream (warnings and rows) has been written and
//! stdout flushed: the stream itself ends cleanly on the wire, so the host's
//! exit-status backstop is the only thing that can report the failure -- the
//! exact situation it exists for. Doing it from the producer thread instead,
//! mid-stream, would race the writer thread and make how many rows/warnings
//! actually reach the host nondeterministic. A literal memory-corrupting
//! segfault would be just as nondeterministic (and non-portable); raising
//! `SIGSEGV` directly produces the same observable "killed by signal 11"
//! outcome deterministically.
//!
//! Every argument problem (an unknown `mode`, an out-of-range `exit_code`, a
//! signal that wouldn't terminate the process, an unknown `error_kind`) is
//! caught before any output, by `validate_args`, and reported through the
//! same structured-error-response path `native-ping`'s `run_with_request`
//! uses for a pre-output failure.
//!
//! Never runs with elevated privilege, so unlike `native-procs`/
//! `native-threads`/`native-ping` this does no `harden_resource_limits`/
//! `drop_to_real_identity`/`harden_process_environment` at all -- none of
//! them protect anything here, and the hardening itself is tested elsewhere.

use crush_restricted_lang::errors::{RestrictedError, RestrictedResult, data_error, error};
use crush_restricted_lang::value::{
    RestrictedColumnType, RestrictedLogLevel, RestrictedTableInput, RestrictedTableOutput, RestrictedValue,
    RestrictedValueType, restricted_table_stream,
};
use crush_restricted_lang::{RestrictedOutcome, negotiate_restricted_protocol_version, read_restricted_request_minimal, serialize_writer_minimal, write_restricted_response_minimal};
use nix::sys::signal::Signal;
use std::io::Write;

/// Mirrors `fault.signature`'s own `output` block exactly.
fn fault_column_types() -> Vec<RestrictedColumnType> {
    vec![RestrictedColumnType::new("seq", RestrictedValueType::Integer)]
}

/// How many rows every run sends before failing.
const ROW_COUNT: i128 = 3;

include!("args.rs");

/// What the main thread does once the response has been fully written --
/// see this file's own top doc comment for why this happens there, after
/// the stream, rather than on the producer thread.
#[derive(Debug, PartialEq)]
enum Fault {
    /// Nothing more: `exit_code=0` with `mode=exit` or `mode=error`.
    None,
    Exit(i32),
    Signal(Signal),
}

/// The structured error `mode=error` sends as its stream's last frame.
fn synthetic_error(kind: &str, message: &str) -> RestrictedResult<RestrictedError> {
    match kind {
        "invalid_data" => Ok(RestrictedError::InvalidData(message.to_string())),
        "io_error" => Ok(RestrictedError::IoError { message: message.to_string(), broken_pipe: false }),
        other => data_error(format!(
            "fault: unknown `error_kind` `{other}`, expected \"invalid_data\" or \"io_error\""
        )),
    }
}

/// Signals whose default action does *not* terminate the process -- raising
/// one of these would either do nothing (`SIGCHLD`, `SIGWINCH`, ...) or stop
/// the process and hang the test (`SIGSTOP`, `SIGTSTP`, ...), so they're
/// rejected up front rather than silently not producing the requested
/// outcome.
fn signal_terminates_by_default(signal: Signal) -> bool {
    // Discarded by default on macOS/FreeBSD (unlike Linux, where `SIGIO` is
    // `SIGPOLL` and terminates).
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    if matches!(signal, Signal::SIGINFO | Signal::SIGIO) {
        return false;
    }
    !matches!(
        signal,
        Signal::SIGCHLD
            | Signal::SIGCONT
            | Signal::SIGSTOP
            | Signal::SIGTSTP
            | Signal::SIGTTIN
            | Signal::SIGTTOU
            | Signal::SIGURG
            | Signal::SIGWINCH
    )
}

/// Every check `FaultArgs::parse` itself can't express (it only knows
/// types, not which strings/numbers are meaningful), turned into the plan
/// `run_with_request` carries out. Also validates `mode=error`'s own
/// `error_kind` here, before any output, rather than only once the producer
/// thread gets to it.
fn validate_args(args: &FaultArgs) -> RestrictedResult<Fault> {
    let exit_with_code = || {
        if !(0..=255).contains(&args.exit_code) {
            return data_error(format!("fault: `exit_code` must be between 0 and 255, got {}", args.exit_code));
        }
        Ok(if args.exit_code == 0 { Fault::None } else { Fault::Exit(args.exit_code as i32) })
    };
    match args.mode.as_str() {
        "exit" => exit_with_code(),
        "signal" => {
            let signal = i32::try_from(args.signal_number)
                .ok()
                .and_then(|n| Signal::try_from(n).ok())
                .ok_or_else(|| RestrictedError::InvalidData(format!("fault: `{}` is not a valid signal number", args.signal_number)))?;
            if !signal_terminates_by_default(signal) {
                return data_error(format!(
                    "fault: signal {} ({signal}) does not terminate a process by default",
                    args.signal_number
                ));
            }
            Ok(Fault::Signal(signal))
        }
        "segfault" => Ok(Fault::Signal(Signal::SIGSEGV)),
        "error" => {
            synthetic_error(&args.error_kind, &args.error_message)?;
            exit_with_code()
        }
        other => data_error(format!(
            "fault: unknown `mode` `{other}`, expected \"exit\", \"signal\", \"segfault\" or \"error\""
        )),
    }
}

/// The producer thread's whole job: warnings, then rows, then (for
/// `mode=error` only) the structured error frame. A failed `send*` means
/// the reader stopped listening (a downstream early stop) -- ordinary, see
/// `RestrictedTableOutput::send`'s own doc comment -- so it just stops.
fn produce(output: RestrictedTableOutput, args: FaultArgs) {
    for i in 0..args.warnings {
        if output.send_log(format!("fault: synthetic warning {i}"), RestrictedLogLevel::Warning).is_err() {
            return;
        }
    }
    for seq in 0..ROW_COUNT {
        if output.send(vec![RestrictedValue::from(seq)]).is_err() {
            return;
        }
    }
    if args.mode == "error" {
        // Already validated by `validate_args`, so this can't fail here.
        if let Ok(e) = synthetic_error(&args.error_kind, &args.error_message) {
            let _ = output.send_error(e);
        }
    }
}

fn build_result(args: FaultArgs) -> RestrictedResult<(RestrictedTableInput, std::thread::JoinHandle<()>)> {
    let (output, input) = restricted_table_stream(fault_column_types());
    let producer_handle = std::thread::Builder::new()
        .name("native-fault-producer".to_string())
        .spawn(move || produce(output, args))?;
    Ok((input, producer_handle))
}

/// `run()`'s own real body, generic over `reader`/`destination` so it's
/// unit-testable without this process's real stdin/stdout -- the same split,
/// and the same already-fixed pre-output-failure handling, as
/// `native-ping::run_with_request`: request-reading, argument parsing and
/// validation are all folded into one `and_then` chain, so any of them
/// failing goes through the structured-error-response arm below instead of
/// bailing out before any response frame is written. Returns the `Fault`
/// still to be carried out by `main` once everything has been written.
fn run_with_request<R: std::io::Read>(mut reader: R, destination: &mut dyn std::io::Write) -> RestrictedResult<Fault> {
    // Runs this crate's own responder side of the live pup version handshake
    // before reading the real request -- see native-procs::run_with_request's
    // own identical comment for why this must come first.
    negotiate_restricted_protocol_version(&mut reader, destination)?;

    let result = read_restricted_request_minimal(reader).and_then(|(arguments, _input)| {
        let args = FaultArgs::parse(&arguments)?;
        let fault = validate_args(&args)?;
        build_result(args).map(|built| (built, fault))
    });

    match result {
        Ok(((input, producer_handle), fault)) => {
            write_restricted_response_minimal(&[], Ok(()), destination)?;
            let write_result = match serialize_writer_minimal(RestrictedOutcome::Table(input), std::io::stdout())?.join() {
                Ok(()) => Ok(()),
                // See native-procs::run's own doc comment: a downstream early
                // stop is ordinary, not a failure of this command.
                Err(err) if err.is_broken_pipe() => Ok(()),
                Err(err) => Err(err),
            };
            match (producer_handle.join(), write_result) {
                (Ok(()), Ok(())) => Ok(fault),
                (Ok(()), Err(e)) | (Err(_), Err(e)) => Err(e),
                (Err(_), Ok(())) => error("native-fault's own row-producing thread panicked"),
            }
        }
        Err(e) => {
            // See native-procs::run's own identical doc comment: `message()`
            // only borrows `e`, so it's read before `e` itself (preserving its
            // real variant) is moved into `write_restricted_response_minimal`.
            let message = e.message();
            write_restricted_response_minimal(&[], Err(e), destination)?;
            error(message)
        }
    }
}

fn run() -> RestrictedResult<Fault> {
    run_with_request(std::io::stdin(), &mut std::io::stdout())
}

/// Carries out `fault`, after making sure every byte of the response already
/// written has actually left this process (`raise` runs no destructors or
/// exit-time flushing at all).
fn trigger(fault: Fault) {
    let _ = std::io::stdout().flush();
    match fault {
        Fault::None => {}
        Fault::Exit(code) => std::process::exit(code),
        Fault::Signal(signal) => {
            unsafe {
                // No core file: `SIGSEGV`'s (and `SIGQUIT`'s, `SIGABRT`'s, ...)
                // default action dumps core, and a test run shouldn't litter
                // one into the working directory.
                let no_core = nix::libc::rlimit { rlim_cur: 0, rlim_max: 0 };
                nix::libc::setrlimit(nix::libc::RLIMIT_CORE, &no_core);
                // The Rust runtime itself ignores `SIGPIPE` at startup, and any
                // other signal may have been inherited as ignored -- restore
                // the default (terminating) action so `raise` really kills us.
                nix::libc::signal(signal as i32, nix::libc::SIG_DFL);
                nix::libc::raise(signal as i32);
            }
            // Only reachable if the signal somehow didn't terminate us; exit
            // nonzero rather than pretending everything went fine.
            eprintln!("fault: raising {signal} did not terminate the process");
            std::process::exit(1);
        }
    }
}

fn main() {
    match run() {
        Ok(fault) => trigger(fault),
        Err(e) => {
            eprintln!("fault: {}", e.message());
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod run_with_request_tests {
    use super::*;
    use crush_restricted_lang::model;
    use prost::Message;

    /// See native-procs's own identical helper for the full doc comment.
    fn handshake_bytes() -> Vec<u8> {
        // The `ProtocolSupported` frame, then -- since it is accepted -- the
        // `FormatHeader{NONE}` the real initiator always writes right after.
        let mut bytes = model::ProtocolSupported {
            versions: vec![model::protocol_supported::VersionRange {
                start_inclusive: 0,
                end_exclusive: crush_restricted_lang::RESTRICTED_PUP_VERSION + 1,
            }],
        }
        .encode_length_delimited_to_vec();
        bytes.extend(
            model::FormatHeader { compression: model::format_header::Compression::None as i32 }
                .encode_length_delimited_to_vec(),
        );
        bytes
    }

    /// See native-procs's own identical helper for the full doc comment.
    fn with_handshake(rest: Vec<u8>) -> Vec<u8> {
        let mut bytes = handshake_bytes();
        bytes.extend(rest);
        bytes
    }

    /// See native-procs's own identical helper for the full doc comment.
    fn skip_handshake_reply(buf: &[u8]) -> &[u8] {
        let mut i = 0usize;
        let mut len: u64 = 0;
        let mut shift = 0u32;
        loop {
            let byte = buf[i];
            i += 1;
            len |= ((byte & 0x7f) as u64) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        &buf[i + len as usize..]
    }

    /// See native-ping's own identical helper for the full doc comment.
    fn encode_request(entries: Vec<(&str, model::element::Element)>) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend(model::RestrictedCommandRequest { has_input: false }.encode_length_delimited_to_vec());
        buf.extend(
            model::StreamHeader { kind: Some(model::stream_header::Kind::Value(true)) }
                .encode_length_delimited_to_vec(),
        );

        let mut elements = Vec::new();
        let mut member_indices = Vec::new();
        for (name, value) in entries {
            let name_idx = elements.len() as u64;
            elements.push(model::Element { element: Some(model::element::Element::String(name.to_string())) });
            let value_idx = elements.len() as u64;
            elements.push(model::Element { element: Some(value) });
            let member_idx = elements.len() as u64;
            elements.push(model::Element {
                element: Some(model::element::Element::Member(model::Member { name: name_idx, value: value_idx })),
            });
            member_indices.push(member_idx);
        }
        let struct_idx = elements.len() as u64;
        elements.push(model::Element {
            element: Some(model::element::Element::Struct(model::Struct { class: None, members: member_indices, kind: None })),
        });

        buf.extend(model::SerializedValue { root: struct_idx, elements }.encode_length_delimited_to_vec());
        buf
    }

    /// Every field explicit -- see native-ping's own `default_ping_args` for
    /// why `FaultArgs::parse` itself applies no defaults.
    fn fault_args(overrides: Vec<(&'static str, model::element::Element)>) -> Vec<(&'static str, model::element::Element)> {
        let mut args: Vec<(&'static str, model::element::Element)> = vec![
            ("mode", model::element::Element::String("exit".to_string())),
            ("warnings", model::element::Element::SmallInteger(0)),
            ("exit_code", model::element::Element::SmallInteger(1)),
            ("signal_number", model::element::Element::SmallInteger(15)),
            ("error_kind", model::element::Element::String("invalid_data".to_string())),
            ("error_message", model::element::Element::String("synthetic test error".to_string())),
        ];
        for (name, value) in overrides {
            match args.iter_mut().find(|(n, _)| *n == name) {
                Some(entry) => entry.1 = value,
                None => args.push((name, value)),
            }
        }
        args
    }

    fn decode_error(buf: &[u8]) -> model::Error {
        let response = model::RestrictedCommandResponse::decode_length_delimited(skip_handshake_reply(buf)).unwrap();
        match response.outcome {
            Some(model::restricted_command_response::Outcome::Error(e)) => e,
            other => panic!("expected an Error outcome, got {other:?}"),
        }
    }

    fn run_rejected(overrides: Vec<(&'static str, model::element::Element)>) -> model::Error {
        let mut buf = Vec::new();
        let result = run_with_request(std::io::Cursor::new(with_handshake(encode_request(fault_args(overrides)))), &mut buf);
        assert!(result.is_err(), "expected the request to be rejected, got {result:?}");
        decode_error(&buf)
    }

    #[test]
    fn unknown_mode_is_a_structured_invalid_data_error() {
        let e = run_rejected(vec![("mode", model::element::Element::String("explode".to_string()))]);
        assert_eq!(e.code, "InvalidData");
        assert!(e.message.contains("explode"), "message was: {}", e.message);
    }

    #[test]
    fn unknown_error_kind_is_rejected_before_any_output() {
        let e = run_rejected(vec![
            ("mode", model::element::Element::String("error".to_string())),
            ("error_kind", model::element::Element::String("nope".to_string())),
        ]);
        assert_eq!(e.code, "InvalidData");
        assert!(e.message.contains("nope"), "message was: {}", e.message);
    }

    #[test]
    fn out_of_range_exit_code_is_rejected() {
        let e = run_rejected(vec![("exit_code", model::element::Element::SmallInteger(256))]);
        assert_eq!(e.code, "InvalidData");
    }

    #[test]
    fn a_non_terminating_signal_is_rejected() {
        let e = run_rejected(vec![
            ("mode", model::element::Element::String("signal".to_string())),
            ("signal_number", model::element::Element::SmallInteger(Signal::SIGSTOP as i64)),
        ]);
        assert_eq!(e.code, "InvalidData");
        let e = run_rejected(vec![
            ("mode", model::element::Element::String("signal".to_string())),
            ("signal_number", model::element::Element::SmallInteger(9999)),
        ]);
        assert_eq!(e.code, "InvalidData");
    }

    #[test]
    fn malformed_request_still_produces_a_structured_error_response() {
        let mut buf = Vec::new();
        let _ = run_with_request(std::io::Cursor::new(with_handshake(Vec::new())), &mut buf);
        let e = decode_error(&buf);
        assert_eq!(e.code, "InvalidData");
    }

    #[test]
    fn valid_modes_plan_the_right_fault() {
        let plan = |mode: &str, exit_code: i64, signal_number: i64| {
            validate_args(&FaultArgs {
                mode: mode.to_string(),
                warnings: 0,
                exit_code,
                signal_number,
                error_kind: "io_error".to_string(),
                error_message: "m".to_string(),
            })
            .unwrap()
        };
        assert_eq!(plan("exit", 7, 15), Fault::Exit(7));
        assert_eq!(plan("exit", 0, 15), Fault::None);
        assert_eq!(plan("signal", 1, 9), Fault::Signal(Signal::SIGKILL));
        assert_eq!(plan("segfault", 1, 15), Fault::Signal(Signal::SIGSEGV));
        assert_eq!(plan("error", 1, 15), Fault::Exit(1));
        assert_eq!(plan("error", 0, 15), Fault::None);
    }
}
