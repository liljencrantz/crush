//! Proves that `crush-lang`'s public API is actually sufficient and ergonomic
//! enough for a real, external native-command binary to use -- not just that
//! `cargo build` compiles it.
//!
//! This is an ordinary Cargo integration test: everything below goes through
//! `crush_lang::...` (the crate's public API, exactly as an external workspace
//! member -- a future standalone `procs` native-command binary -- would use it),
//! never `crate::...`. Originally written against `crush::lang::...` (`crush`'s
//! own `[lib]` target, back when that was the lean dependency such a binary was
//! meant to use); moved here, with its import paths updated accordingly, once
//! `crush-lang` became that lean crate in its own right and `crush`'s `[lib]`
//! target was removed as redundant (see the root `Cargo.toml`'s own comment).
//! It builds a small table shaped like `$host.procs`'s own output type
//! (`PROCS_OUTPUT_TYPE` in `crush`'s `src/builtins/host.rs`: integer/string/
//! duration columns), as a real streamed `Value::TableInputStream` (the output
//! type a native `procs` replacement would actually produce, not just a
//! `Value::Table`), and round-trips it through
//! `write_native_response`/`read_native_response` -- the wire-protocol pair a
//! native command's own process uses to hand its result back to crush.
//!
//! Known project gotcha (see CLAUDE.md): `Value` has no `Debug` impl, so this
//! never calls `assert_eq!`/`{:?}` directly on one -- only `assert!(a == b)` or a
//! manual `match`.

use std::io::Write;
use std::sync::{Arc, Mutex};

use chrono::Duration;

use crush_lang::data::table::{ColumnType, Row};
use crush_lang::pipe::streams;
use crush_lang::serialization::{
    ResponseContext, read_native_response, serialize_native_response_value, write_native_response,
};
use crush_lang::state::global_state::{GlobalState, RunMode};
use crush_lang::state::scope::Scope;
use crush_lang::value::{Value, ValueType};

/// A `Write + Clone + Send + 'static` sink backed by a shared, growable buffer.
///
/// `write_native_response` only ever takes a borrowed `&mut dyn Write` (see its own
/// doc comment: the success value itself, which may be a real stream, has to be
/// written separately, afterward, via `serialize_native_response_value`, which needs an *owned*
/// `impl Write + Send + 'static` destination so it can hand a real stream off to a
/// background thread). Both writes need to land in the same byte stream, so this
/// type exists to be cheaply cloned -- one clone lent to `write_native_response`,
/// another, owned, handed to `serialize_native_response_value` -- while both clones still share
/// the same underlying bytes. This mirrors `SharedBuf`, the `#[cfg(test)]`-only
/// helper `crush-lang/src/serialization/mod.rs`'s own internal tests use for exactly the
/// same reason; that one is private to the crate (`src/serialization/mod.rs`
/// here), so an external user of the library -- this test included -- needs its
/// own copy of the same small shim.
#[derive(Clone)]
struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl SharedBuf {
    fn new() -> Self {
        SharedBuf(Arc::new(Mutex::new(Vec::new())))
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

/// Builds the same shape of table `$host.procs` streams back today (see
/// `PROCS_OUTPUT_TYPE` in `src/builtins/host.rs`): an integer pid, a string
/// username, a duration of CPU time, and a string process name -- four columns,
/// mixing exactly the scalar types a native command plausibly needs to report.
fn procs_like_column_types() -> Vec<ColumnType> {
    vec![
        ColumnType::new("pid", ValueType::Integer, "the process id."),
        ColumnType::new("user", ValueType::String, "the name of the user running the process."),
        ColumnType::new("cpu", ValueType::Duration, "the total CPU time the process has used."),
        ColumnType::new("name", ValueType::String, "the process's name."),
    ]
}

fn procs_like_rows() -> Vec<Row> {
    vec![
        Row::new(vec![
            Value::from(1i128),
            Value::from("root"),
            Value::Duration(Duration::seconds(3)),
            Value::from("init"),
        ]),
        Row::new(vec![
            Value::from(42i128),
            Value::from("alice"),
            Value::Duration(Duration::milliseconds(1500)),
            Value::from("crush"),
        ]),
        Row::new(vec![
            Value::from(1234i128),
            Value::from("bob"),
            Value::Duration(Duration::minutes(2)),
            Value::from("sshd"),
        ]),
    ]
}

/// Round-trips a small, `$host.procs`-shaped `Value::TableInputStream` through
/// `write_native_response`/`read_native_response` using only `crush`'s public API,
/// confirming the result comes back with the same column types and row contents
/// it was built with.
#[test]
fn table_input_stream_round_trips_through_native_response_wire_protocol() {
    let env = Scope::create_root();
    let column_types = procs_like_column_types();
    let rows = procs_like_rows();

    // Build the real streaming output type a native `procs` replacement would
    // actually produce -- not a plain, already-materialized `Value::Table`.
    let (output, input) = streams(column_types.clone()).unwrap();
    for row in rows.clone() {
        output.send(row).unwrap();
    }
    // Dropping the sender half is what lets the reading side's `recv()` loop
    // observe a clean end of stream (a disconnection) once every row sent above
    // has been drained, rather than blocking forever waiting for more.
    drop(output);
    let value = Value::TableInputStream(Arc::new(input));

    // Write the response: first the small `NativeCommandResponse{Ok}` header
    // (borrowed destination), then, separately, the actual streamed value itself
    // (owned destination) -- exactly the two-step pattern a real native command's
    // own process uses, and the one `write_native_response`'s own doc comment
    // documents.
    let mut shared = SharedBuf::new();
    write_native_response(Ok(value.clone()), &mut shared).unwrap();
    serialize_native_response_value(value, shared.clone()).unwrap().join().unwrap();

    // Read it back using only the receiving-side counterpart.
    let (printer, _print_handle) = crush_lang::printer::noop();
    let global_state = GlobalState::new(printer, RunMode::NonInteractive, env.clone()).unwrap();
    let response_context = ResponseContext::new(global_state, None, None);
    let result =
        read_native_response(std::io::Cursor::new(shared.take()), &env, &response_context, None).unwrap();

    let Value::TableInputStream(result_stream) = result else {
        panic!("expected a Value::TableInputStream back from read_native_response");
    };

    assert!(result_stream.types() == column_types.as_slice());

    let mut received_rows = Vec::new();
    loop {
        match result_stream.recv() {
            Ok(row) => received_rows.push(row),
            Err(_) => break, // clean end of stream
        }
    }

    assert_eq!(received_rows.len(), rows.len());
    for (expected, actual) in rows.iter().zip(received_rows.iter()) {
        assert_eq!(expected.cells().len(), actual.cells().len());
        for (expected_cell, actual_cell) in expected.cells().iter().zip(actual.cells().iter()) {
            assert!(expected_cell == actual_cell);
        }
    }
}
