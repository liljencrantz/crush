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

use crush_restricted_lang::value::{RestrictedColumnType, RestrictedValue, RestrictedValueType, restricted_table_stream};
use crush_restricted_lang::{RestrictedOutcome, read_restricted_request_minimal, serialize_writer_minimal, write_restricted_response_minimal};
use crush_lang::data::r#struct::Struct;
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

/// Same wire-constructible parent-chain bypass crush-lang's own
/// `check_restricted_arguments` guards against -- confirms this crate's
/// own reader rejects it too, structurally (no match arm succeeds a
/// struct with a parent at all).
#[test]
fn a_struct_with_a_parent_is_rejected() {
    let parent = Struct::new(vec![("hidden", Value::from(1i128))], None);
    let args = Value::Struct(Struct::new(vec![("n", Value::from(5i128))], Some(parent)));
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
    write_restricted_response_minimal(Ok(()), &mut shared.clone()).unwrap();
    serialize_writer_minimal(RestrictedOutcome::Table(input), shared.clone())
        .unwrap()
        .join()
        .unwrap();

    let env = crush_lang::state::scope::Scope::create_root();
    let result = crush_lang::serialization::read_native_response(Cursor::new(shared.take()), &env).unwrap();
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
    write_restricted_response_minimal(Err("boom".into()), &mut buf).unwrap();
    let env = crush_lang::state::scope::Scope::create_root();
    let err = match crush_lang::serialization::read_native_response(Cursor::new(buf), &env) {
        Err(e) => e,
        Ok(_) => panic!("expected an error"),
    };
    assert_eq!(err.message(), "boom");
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
