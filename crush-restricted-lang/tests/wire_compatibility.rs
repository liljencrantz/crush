//! Proves `crush-restricted-lang`'s own minimal wire-protocol implementation
//! is byte-compatible with `crush-lang`'s own full implementation, in both
//! directions -- see `crush_restricted_lang`'s own top-of-file doc comment,
//! "Wire compatibility", for why that's a real, checked claim rather than
//! just an assertion. An ordinary integration test (`tests/*.rs`), not a
//! `#[cfg(test)] mod tests` inside `src/lib.rs`: this is the *only* place
//! in this whole crate that constructs a real `crush_lang::value::Value`
//! or calls into `crush_lang::serialization`, and keeping it as a
//! standalone integration test (rather than a unit test module compiled
//! as part of the library itself) is what lets `crush-lang` be a
//! dev-dependency only -- never a real dependency of the library
//! `native-procs`/`native-threads` actually link. `cargo build -p
//! crush-restricted-lang` (what those two binaries' own builds exercise)
//! never compiles this file or anything it depends on at all; only `cargo
//! test -p crush-restricted-lang` does.

use crush_restricted_lang::errors::RestrictedError;
use crush_restricted_lang::value::{RestrictedColumnType, RestrictedValue, RestrictedValueType, restricted_table_stream};
use crush_restricted_lang::{
    RESTRICTED_PUP_VERSION, RestrictedOutcome, negotiate_restricted_protocol_version, read_restricted_request_minimal,
    serialize_writer_minimal, write_restricted_response_minimal,
};
use crush_lang::data::r#struct::Struct;
use crush_lang::serialization::ProtocolOutcome;
use crush_lang::value::{Value, ValueType};
use std::io::{Cursor, Write};
use std::thread;

/// Writes a request with `write_native_request` (crush-lang's own full
/// implementation -- standing in for the real caller, `crush` itself,
/// which always uses that one) and reads it back with
/// `read_restricted_request_minimal`, proving the two are wire-compatible for
/// a struct of allowed scalars plus a scalar input value.
#[test]
fn a_request_written_by_the_full_implementation_round_trips_through_the_minimal_reader() {
    let args = Value::Struct(Struct::new(
        vec![
            ("n", Value::from(5i128)),
            ("s", Value::from("ok")),
            ("f", Value::Float(1.5)),
            ("b", Value::Bool(true)),
            ("d", Value::from(chrono::Duration::seconds(3))),
        ],
        None,
    ));
    let input = Value::from("piped in");
    let shared = SharedBuf::new();
    crush_lang::serialization::write_native_request(args, true, &mut shared.clone()).unwrap();
    crush_lang::serialization::serialize_writer(input, shared.clone())
        .unwrap()
        .join()
        .unwrap();

    let (read_args, read_input) = read_restricted_request_minimal(Cursor::new(shared.take())).unwrap();
    let mut read_args = read_args;
    read_args.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        read_args,
        vec![
            ("b".to_string(), RestrictedValue::Bool(true)),
            ("d".to_string(), RestrictedValue::Duration(chrono::Duration::seconds(3))),
            ("f".to_string(), RestrictedValue::Float(1.5)),
            ("n".to_string(), RestrictedValue::Integer(5)),
            ("s".to_string(), RestrictedValue::String("ok".to_string())),
        ]
    );
    assert_eq!(read_input, Some(RestrictedValue::String("piped in".to_string())));
}

/// A struct with a `List` field passes crush-lang's own client-side
/// binding trivially (it's a real, valid `Value`) but must still be
/// rejected here -- the whole point of an independent, structural
/// allowlist on the receiving side.
#[test]
fn a_list_argument_is_rejected() {
    let args = Value::Struct(Struct::new(
        vec![(
            "l",
            crush_lang::data::list::List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
        )],
        None,
    ));
    let mut buf = Vec::new();
    crush_lang::serialization::write_native_request(args, false, &mut buf).unwrap();
    assert!(read_restricted_request_minimal(Cursor::new(buf)).is_err());
}

/// A class with the given members and the one instance field `n`.
fn class(members: Vec<(&'static str, Value)>) -> Struct {
    Struct::new_class(
        members,
        vec![crush_lang::data::table::ColumnType::new("n", crush_lang::value::ValueType::Any, "")],
    )
    .unwrap()
}

/// Same wire-constructible class-link bypass crush-lang's own
/// `check_restricted_arguments` guards against -- confirms this crate's
/// own reader rejects it too, structurally (no match arm succeeds a
/// struct with a class at all).
#[test]
fn a_struct_with_a_class_is_rejected() {
    let class = class(vec![("hidden", Value::from(1i128))]);
    let args = Value::Struct(Struct::new(vec![("n", Value::from(5i128))], Some(class)));
    let mut buf = Vec::new();
    crush_lang::serialization::write_native_request(args, false, &mut buf).unwrap();
    assert!(read_restricted_request_minimal(Cursor::new(buf)).is_err());
}

/// The arguments struct must be plain data: a class whose members are all
/// allowed scalars is still rejected.
#[test]
fn an_arguments_struct_that_is_a_class_is_rejected() {
    let args = Value::Struct(class(vec![("m", Value::from(5i128))]));
    let mut buf = Vec::new();
    crush_lang::serialization::write_native_request(args, false, &mut buf).unwrap();
    assert!(read_restricted_request_minimal(Cursor::new(buf)).is_err());
}

#[test]
fn a_payload_over_the_byte_cap_is_rejected() {
    let args = Value::Struct(Struct::new(vec![("s", Value::from("x".repeat(2000)))], None));
    let mut buf = Vec::new();
    crush_lang::serialization::write_native_request(args, false, &mut buf).unwrap();
    assert!(read_restricted_request_minimal(Cursor::new(buf)).is_err());
}

/// Writes a response with `write_restricted_response_minimal` +
/// `serialize_writer_minimal` (this crate's own implementation, using its
/// own `RestrictedValue`/`RestrictedTableInput`) and reads it back with
/// `read_native_response` (crush-lang's own full implementation --
/// standing in for the real reader, `crush` itself), proving the two are
/// wire-compatible for a table-stream response -- the shape
/// `native-procs`/`native-threads` actually return.
#[test]
fn a_table_stream_response_round_trips_through_the_full_reader() {
    let column_types = vec![
        RestrictedColumnType::new("n", RestrictedValueType::Integer),
        RestrictedColumnType::new(
            "maybe",
            RestrictedValueType::OneOf(vec![RestrictedValueType::Integer, RestrictedValueType::Empty]),
        ),
        RestrictedColumnType::new("s", RestrictedValueType::String),
    ];
    let (output, input) = restricted_table_stream(column_types);
    thread::spawn(move || {
        output
            .send(vec![
                RestrictedValue::Integer(1),
                RestrictedValue::Integer(2),
                RestrictedValue::from("a"),
            ])
            .unwrap();
        output
            .send(vec![RestrictedValue::Integer(3), RestrictedValue::Empty, RestrictedValue::from("b")])
            .unwrap();
    });

    let shared = SharedBuf::new();
    write_restricted_response_minimal(&[], Ok(()), &mut shared.clone()).unwrap();
    serialize_writer_minimal(RestrictedOutcome::Table(input), shared.clone())
        .unwrap()
        .join()
        .unwrap();

    let env = crush_lang::state::scope::Scope::create_root();
    let result =
        crush_lang::serialization::read_native_response(Cursor::new(shared.take()), &env, &response_context(), None)
            .unwrap();
    let Value::TableInputStream(stream) = result else {
        panic!("expected a table_input_stream");
    };
    let row1 = stream.recv().unwrap();
    assert!(row1.cells()[0] == Value::from(1i128));
    assert!(row1.cells()[2] == Value::from("a"));
    let row2 = stream.recv().unwrap();
    assert!(row2.cells()[1] == Value::Empty);
    assert!(stream.recv().is_err());
}

/// `write_restricted_response_minimal` now takes this crate's own
/// `crush_restricted_lang::errors::RestrictedResult<()>` (not
/// `crush_lang::errors::CrushResult<Value>` the
/// way an earlier version did), so the error constructed here is this
/// crate's own `RestrictedError` (`Err("boom".into())`), not
/// `crush_lang::errors::command_error("boom")` -- the two are no longer
/// the same type at all. The *reading* side, `read_native_response`,
/// still is crush-lang's own full implementation, standing in for the
/// real reader (`crush` itself), which only ever sees the flattened error
/// message on the wire either way.
#[test]
fn an_error_response_round_trips() {
    let mut buf = Vec::new();
    write_restricted_response_minimal(&[], Err("boom".into()), &mut buf).unwrap();
    let env = crush_lang::state::scope::Scope::create_root();
    let err = match crush_lang::serialization::read_native_response(Cursor::new(buf), &env, &response_context(), None) {
        Err(e) => e,
        Ok(_) => panic!("expected an error"),
    };
    assert_eq!(err.message(), "boom");
}

/// Writes a `ProtocolSupported` frame with `write_protocol_supported`
/// (crush-lang's own full implementation -- standing in for the real
/// initiator, `crush` itself, which always uses that one) naming a range
/// that covers `RESTRICTED_PUP_VERSION`, and reads/replies to it with this
/// crate's own `negotiate_restricted_protocol_version`, then reads that
/// reply back with crush-lang's own `read_protocol_selected` -- proving the
/// two schemas' `ProtocolSupported`/`ProtocolNegotiationResult` messages
/// agree on the wire in both directions, not just that each side can read
/// its own writes.
#[test]
fn a_protocol_supported_frame_written_by_the_full_implementation_is_accepted_by_the_restricted_responder() {
    let mut request = Vec::new();
    crush_lang::serialization::write_protocol_supported(&mut request, &[(0, RESTRICTED_PUP_VERSION + 1)]).unwrap();
    crush_lang::serialization::write_format_header(
        &mut request,
        crush_lang::serialization::model::format_header::Compression::None,
    )
    .unwrap();

    let mut reply = Vec::new();
    let version =
        negotiate_restricted_protocol_version(&mut Cursor::new(request), &mut reply).unwrap();
    assert_eq!(version, RESTRICTED_PUP_VERSION);

    let outcome = crush_lang::serialization::read_protocol_selected(&mut Cursor::new(reply)).unwrap();
    assert_eq!(outcome, ProtocolOutcome::Selected(RESTRICTED_PUP_VERSION));
}

/// The real thing end to end, over two real pipes: crush-lang's own full
/// initiator (`negotiate_as_initiator`, `ProtocolSupported` then -- once
/// accepted -- `FormatHeader{NONE}`) against this crate's own responder,
/// which must accept both and leave nothing unread on its side.
#[test]
fn the_full_initiator_and_the_restricted_responder_complete_a_live_handshake() {
    let (mut to_responder_read, mut to_responder_write) = std::io::pipe().unwrap();
    let (mut to_initiator_read, mut to_initiator_write) = std::io::pipe().unwrap();

    let initiator = std::thread::spawn(move || {
        let result =
            crush_lang::serialization::negotiate_as_initiator(&mut to_responder_write, &mut to_initiator_read, None);
        drop(to_responder_write);
        result.map_err(|e| e.message())
    });

    let version = negotiate_restricted_protocol_version(&mut to_responder_read, &mut to_initiator_write).unwrap();
    assert_eq!(version, RESTRICTED_PUP_VERSION);
    assert_eq!(initiator.join().unwrap().unwrap(), RESTRICTED_PUP_VERSION);

    let mut rest = Vec::new();
    std::io::Read::read_to_end(&mut to_responder_read, &mut rest).unwrap();
    assert!(rest.is_empty(), "the responder should have consumed the whole handshake");
}

/// A native command that fails before it can negotiate (`report_hardening_failure`
/// in `native-procs`/`native-threads`/`native-ping`) writes this crate's own
/// structured error response where the handshake reply belongs. crush-lang's
/// reader must surface that error itself -- not misread it as a refusal (the
/// `error` and `refused` fields share field number and wire type).
#[test]
fn an_error_response_written_before_negotiating_is_read_as_that_error_not_a_refusal() {
    let mut reply = Vec::new();
    write_restricted_response_minimal(
        &[],
        Err(RestrictedError::IoError { message: "resource limits: denied".into(), broken_pipe: false }),
        &mut reply,
    )
    .unwrap();

    let err = crush_lang::serialization::read_protocol_selected(&mut Cursor::new(reply)).unwrap_err();
    assert_eq!(err.message(), "resource limits: denied");
}

/// Same exchange, but crush-lang only offers versions that don't cover
/// `RESTRICTED_PUP_VERSION` at all -- the restricted responder must refuse,
/// and crush-lang's own `read_protocol_selected` must read that refusal
/// back as `ProtocolOutcome::Refused`, not hang or misparse it, proving the
/// refusal encoding is just as wire-compatible as the success case.
#[test]
fn a_protocol_supported_frame_with_no_overlap_is_refused_and_the_refusal_round_trips_through_the_full_reader() {
    let mut request = Vec::new();
    crush_lang::serialization::write_protocol_supported(
        &mut request,
        &[(RESTRICTED_PUP_VERSION + 1, RESTRICTED_PUP_VERSION + 5)],
    )
    .unwrap();

    let mut reply = Vec::new();
    let result = negotiate_restricted_protocol_version(&mut Cursor::new(request), &mut reply);
    assert!(result.is_err());

    let outcome = crush_lang::serialization::read_protocol_selected(&mut Cursor::new(reply)).unwrap();
    assert_eq!(outcome, ProtocolOutcome::Refused);
}

/// A `ResponseContext` for `read_native_response` with nowhere in particular to
/// attribute a `Log` frame to -- none of these tests send one.
fn response_context() -> crush_lang::serialization::ResponseContext {
    let (printer, _print_handle) = crush_lang::printer::noop();
    let global_state = crush_lang::state::global_state::GlobalState::new(
        printer,
        crush_lang::state::global_state::RunMode::NonInteractive,
        crush_lang::state::scope::Scope::create_root(),
    )
    .unwrap();
    crush_lang::serialization::ResponseContext::new(global_state, None, None)
}

/// Both `serialize_writer` (the full implementation) and this crate's own
/// `serialize_writer_minimal` need an owned `impl Write + Send + 'static`
/// destination -- this is a `Write` destination that's both cloneable and
/// shares the same underlying buffer across clones (via `Arc<Mutex<..>>`),
/// the same pattern crush-lang's own equivalent test helper uses, so a
/// single in-memory buffer can be handed to more than one owned-destination
/// call in sequence and still land in one byte stream.
#[derive(Clone)]
struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl SharedBuf {
    fn new() -> Self {
        SharedBuf(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())))
    }

    fn take(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// An `Error` frame (and a `Log` frame) written by this crate's own
/// restricted schema decodes as crush-lang's own full schema's equivalent
/// message, and vice versa, with identical code/message/level values --
/// proving the two `.proto` copies agree on every field number and type
/// they share, not just on the ones the existing tests happen to touch.
#[test]
fn an_error_and_log_frame_written_by_either_schema_decodes_as_the_other() {
    use prost::Message;
    use crush_restricted_lang::model as restricted;
    use crush_lang::serialization::model as full;

    // restricted -> full, for a stream frame carrying an Error.
    let restricted_frame = restricted::TableStreamFrame {
        body: Some(restricted::table_stream_frame::Body::Error(restricted::Error {
            code: "InvalidData".into(),
            message: "boom".into(),
        })),
    };
    let mut buf = Vec::new();
    restricted_frame.encode(&mut buf).unwrap();
    let full_frame = full::TableStreamFrame::decode(buf.as_slice()).unwrap();
    assert_eq!(
        full_frame.body,
        Some(full::table_stream_frame::Body::Error(full::Error {
            code: "InvalidData".into(),
            message: "boom".into(),
        }))
    );

    // full -> restricted, for a response carrying a Log.
    let full_resp = full::NativeCommandResponse {
        outcome: Some(full::native_command_response::Outcome::Log(full::Log {
            message: "careful".into(),
            level: full::LogLevel::Warning as i32,
        })),
    };
    let mut buf = Vec::new();
    full_resp.encode(&mut buf).unwrap();
    let restricted_resp = restricted::RestrictedCommandResponse::decode(buf.as_slice()).unwrap();
    assert_eq!(
        restricted_resp.outcome,
        Some(restricted::restricted_command_response::Outcome::Log(restricted::Log {
            message: "careful".into(),
            level: restricted::LogLevel::Warning as i32,
        }))
    );
}

/// `serialize_writer_minimal`'s `Scalar` branch writes an atomic response value as
/// `StreamHeader{value}` then a `TableStreamFrame{row}` (the design's "an atomic
/// value is a one-row response", so `Log`/`Error` frames can precede it) --
/// confirms `read_native_response` reads exactly that shape back. A regression test:
/// the two sides once disagreed here, the full reader still expecting a bare
/// `SerializedValue`, invisible only because no real native command returns a
/// scalar.
#[test]
fn a_scalar_response_round_trips_through_the_full_reader() {
    let shared = SharedBuf::new();
    write_restricted_response_minimal(&[], Ok(()), &mut shared.clone()).unwrap();
    serialize_writer_minimal(RestrictedOutcome::Scalar(RestrictedValue::Integer(7)), shared.clone())
        .unwrap()
        .join()
        .unwrap();
    let env = crush_lang::state::scope::Scope::create_root();
    let result =
        crush_lang::serialization::read_native_response(Cursor::new(shared.take()), &env, &response_context(), None);
    match result {
        Ok(value) => assert!(value == Value::from(7i128)),
        Err(e) => panic!("expected the scalar back, got error: {}", e.message()),
    }
}

/// Strings holding raw bytes (reserved characters, see the `pua-escape` crate) and file
/// names that aren't valid UTF-8 cross the wire unchanged in both directions: a raw
/// byte is an ordinary character to protobuf, and a file name travels as bytes. The
/// restricted side turns both back into the same OS bytes with the shared encoding.
#[test]
fn raw_bytes_round_trip_between_the_full_and_the_restricted_implementation() {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let raw_string = "a\u{10FFFF}b\u{10FF80}";
    let raw_path = std::path::PathBuf::from(std::ffi::OsString::from_vec(vec![b'x', 0xff, 0xc3]));
    let args = Value::Struct(Struct::new(
        vec![("s", Value::from(raw_string)), ("f", Value::from(raw_path.clone()))],
        None,
    ));
    let shared = SharedBuf::new();
    crush_lang::serialization::write_native_request(args, false, &mut shared.clone()).unwrap();
    let (mut read_args, _) = read_restricted_request_minimal(Cursor::new(shared.take())).unwrap();
    read_args.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        read_args,
        vec![
            // A path is a string: its invalid bytes travel as raw bytes.
            ("f".to_string(), RestrictedValue::String("x\u{10FFFF}\u{10FFC3}".to_string())),
            ("s".to_string(), RestrictedValue::String(raw_string.to_string())),
        ]
    );
    // Handed to the OS, the string is the bytes it stands for.
    assert_eq!(
        crush_restricted_lang::pua_escape::to_os_string(raw_string).as_bytes(),
        b"a\xffb\x80"
    );

    // And back: the restricted side's string reaches crush unchanged.
    let shared = SharedBuf::new();
    write_restricted_response_minimal(&[], Ok(()), &mut shared.clone()).unwrap();
    serialize_writer_minimal(
        RestrictedOutcome::Scalar(RestrictedValue::String(raw_string.to_string())),
        shared.clone(),
    )
    .unwrap()
    .join()
    .unwrap();
    let env = crush_lang::state::scope::Scope::create_root();
    let value =
        crush_lang::serialization::read_native_response(Cursor::new(shared.take()), &env, &response_context(), None)
            .unwrap_or_else(|e| panic!("expected the string back, got error: {}", e.message()));
    assert!(value == Value::from(raw_string));
}
