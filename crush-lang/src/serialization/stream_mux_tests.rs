//! Tests for streams nested in values sent with pup -- see `stream_mux`.

use super::*;
use crate::lang::data::table::Table;
use crate::lang::pipe::TableInputStream;
use std::io::Cursor;
use std::time::{Duration, Instant};

fn columns() -> Vec<ColumnType> {
    vec![ColumnType::new("value", ValueType::Integer, "")]
}

/// A table stream counting up from 0, forever -- until its reader goes away.
fn infinite() -> Value {
    let (output, input) = streams(columns()).unwrap();
    thread::spawn(move || {
        let mut i = 0i128;
        while output.send(Row::new(vec![Value::from(i)])).is_ok() {
            i += 1;
        }
    });
    Value::TableInputStream(Arc::new(input))
}

fn finite(n: i128) -> Value {
    let (output, input) = streams(columns()).unwrap();
    thread::spawn(move || {
        for i in 0..n {
            let _ = output.send(Row::new(vec![Value::from(i)]));
        }
    });
    Value::TableInputStream(Arc::new(input))
}

fn table_stream(v: &Value) -> Arc<TableInputStream> {
    match v {
        Value::TableInputStream(s) => s.clone(),
        _ => panic!("expected a table stream, got {}", v.value_type()),
    }
}

fn take(stream: &TableInputStream, n: usize) -> Vec<i128> {
    (0..n)
        .map(|_| match stream.recv().unwrap().cells()[0] {
            Value::Integer(i) => i,
            _ => panic!("expected an integer"),
        })
        .collect()
}

/// Writes `value` into a real OS pipe and reads it back from the other end, both
/// concurrently, as `$users.me.do` does -- returning the value read and how long
/// that took (the writer keeps going in the background).
fn send(value: Value) -> (Value, Duration) {
    let (reader, writer) = std::io::pipe().unwrap();
    let start = Instant::now();
    let _handle = serialize_writer(value, writer).unwrap();
    let back = deserialize_reader(reader, &Scope::create_root()).unwrap();
    (back, start.elapsed())
}

fn field(s: &Value, name: &str) -> Value {
    match s {
        Value::Struct(s) => s.get(name).unwrap(),
        _ => panic!("expected a struct"),
    }
}

#[test]
fn an_infinite_stream_in_a_struct_arrives_live_at_once() {
    let value = Value::Struct(Struct::new(vec![("x", infinite()), ("n", Value::from(7i128))], None));
    let (back, elapsed) = send(value);
    assert!(elapsed < Duration::from_secs(5));
    assert!(field(&back, "n") == Value::from(7i128));
    assert_eq!(take(&table_stream(&field(&back, "x")), 5), vec![0, 1, 2, 3, 4]);
}

/// A materialized `table` whose cell holds a stream -- a shape a script can't build.
#[test]
fn an_infinite_stream_in_a_table_cell_arrives_live() {
    let table = Table::from((
        vec![ColumnType::new("s", ValueType::Any, ""), ColumnType::new("n", ValueType::Integer, "")],
        vec![
            Row::new(vec![infinite(), Value::from(1i128)]),
            Row::new(vec![infinite(), Value::from(2i128)]),
        ],
    ));
    let (back, _) = send(Value::Table(Arc::new(table)));
    let Value::Table(t) = back else { panic!("expected a table") };
    assert_eq!(t.len(), 2);
    for i in 0..2 {
        let row = t.row(i).unwrap();
        assert_eq!(take(&table_stream(&row.cells()[0]), 3), vec![0, 1, 2]);
    }
}

/// Several infinite streams in one value, read in reverse order, each far beyond
/// the reading side's prefetch: none starves another.
#[test]
fn several_infinite_streams_are_multiplexed() {
    let list = List::new(
        ValueType::TableInputStream(columns()),
        [infinite(), infinite(), infinite()],
    );
    let (back, _) = send(Value::List(Arc::new(list)));
    let Value::List(l) = back else { panic!("expected a list") };
    for i in (0..3).rev() {
        let s = table_stream(&l.get(i).unwrap());
        assert_eq!(take(&s, 20000).last(), Some(&19999));
    }
    // And back to the first one read, which continues where it left off.
    assert_eq!(take(&table_stream(&l.get(2).unwrap()), 1), vec![20000]);
}

/// A `Write` that counts what goes through it.
struct Counting(std::io::PipeWriter, Arc<std::sync::atomic::AtomicUsize>);

impl Write for Counting {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.0.write(buf)?;
        self.1.fetch_add(n, Ordering::SeqCst);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

/// A value nobody reads costs a bounded prefetch: the writer of its infinite
/// streams is soon held up by the transport, rather than the reader buffering them.
#[test]
fn an_unread_infinite_stream_is_not_buffered_without_bound() {
    let (reader, writer) = std::io::pipe().unwrap();
    let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let value = Value::Struct(Struct::new(vec![("a", infinite()), ("b", infinite())], None));
    let _handle = serialize_writer(value, Counting(writer, written.clone())).unwrap();
    let back = deserialize_reader(reader, &Scope::create_root()).unwrap();
    // Wait for the writer to settle (it may take a while on a loaded machine).
    let start = Instant::now();
    let mut second = written.load(Ordering::SeqCst);
    loop {
        thread::sleep(Duration::from_millis(500));
        let now = written.load(Ordering::SeqCst);
        if now == second {
            break;
        }
        second = now;
        assert!(start.elapsed() < Duration::from_secs(20), "the writer should come to a stop, {} bytes so far", now);
    }
    assert!(second < 8 << 20, "{} bytes written for a value nobody reads", second);
    // Still perfectly readable.
    assert_eq!(take(&table_stream(&field(&back, "b")), 3), vec![0, 1, 2]);
}

/// The same stream twice in one value is one stream on the other side.
#[test]
fn a_stream_referred_to_twice_is_sent_once() {
    let s = finite(10);
    let value = Value::Struct(Struct::new(vec![("a", s.clone()), ("b", s)], None));
    let shared = SharedBuf::new();
    serialize_writer(value, shared.clone()).unwrap().join().unwrap();
    let back = deserialize_reader(Cursor::new(shared.take()), &Scope::create_root()).unwrap();
    let a = table_stream(&field(&back, "a"));
    let b = table_stream(&field(&back, "b"));
    assert_eq!(a.id(), b.id());
    assert_eq!(take(&a, 10), (0..10).collect::<Vec<_>>());
}

/// A nested stream's producer failing reaches its reader as that error, not as a
/// clean end -- and the other streams in the value are unaffected.
#[test]
fn a_nested_stream_error_reaches_its_reader() {
    let (output, input) = streams(columns()).unwrap();
    let failing = Value::TableInputStream(Arc::new(input.clone()));
    input.with_producer(|| crate::lang::errors::command_error("the producer broke"));
    output.send(Row::new(vec![Value::from(1i128)])).unwrap();
    drop(output);
    let value = Value::Struct(Struct::new(vec![("bad", failing), ("good", finite(3))], None));
    let shared = SharedBuf::new();
    assert!(serialize_writer(value, shared.clone()).unwrap().join().is_err());
    let back = deserialize_reader(Cursor::new(shared.take()), &Scope::create_root()).unwrap();
    let bad = table_stream(&field(&back, "bad"));
    assert_eq!(take(&bad, 1), vec![1]);
    let Err(e) = bad.recv() else { panic!("expected the producer's error") };
    assert!(e.message().contains("the producer broke"), "{}", e.message());
    assert_eq!(take(&table_stream(&field(&back, "good")), 3), vec![0, 1, 2]);
}

/// A binary stream nested in a value arrives byte for byte.
#[test]
fn a_nested_binary_stream_round_trips() {
    let bytes: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    let value = Value::Struct(Struct::new(vec![("b", Value::BinaryInputStream(<dyn BinaryReader>::vec(&bytes)))], None));
    let shared = SharedBuf::new();
    serialize_writer(value, shared.clone()).unwrap().join().unwrap();
    let back = deserialize_reader(Cursor::new(shared.take()), &Scope::create_root()).unwrap();
    let Value::BinaryInputStream(mut r) = field(&back, "b") else { panic!("expected a binary stream") };
    let mut got = Vec::new();
    r.read_to_end(&mut got).unwrap();
    assert!(got == bytes);
}

/// Where nothing can follow the value, a stream in it is refused -- not drained.
#[test]
fn a_synchronous_write_refuses_a_nested_stream() {
    let (output, input) = streams(columns()).unwrap();
    output.send(Row::new(vec![Value::from(1i128)])).unwrap();
    let value = Value::Struct(Struct::new(vec![("x", Value::TableInputStream(Arc::new(input.clone())))], None));
    let mut buf = Vec::new();
    assert!(serialize_writer_sync(value, &mut buf).is_err());
    assert!(buf.is_empty());
    assert!(input.recv_timeout(chrono::Duration::milliseconds(100)).is_ok(), "the stream should be unread");
}

// Hostile input.

fn stream_ref_value(ids: &[u64]) -> SerializedValue {
    let mut elements = Vec::new();
    let mut members = Vec::new();
    for (i, id) in ids.iter().enumerate() {
        elements.push(Element {
            element: Some(model::element::Element::StreamRef(model::StreamRef {
                stream_id: *id,
                kind: Some(model::stream_ref::Kind::Binary(true)),
            })),
        });
        let name = elements.len();
        elements.push(Element { element: Some(model::element::Element::String(format!("f{}", i))) });
        elements.push(Element {
            element: Some(model::element::Element::Member(model::Member { name: name as u64, value: (name - 1) as u64 })),
        });
        members.push((elements.len() - 1) as u64);
    }
    elements.push(Element {
        element: Some(model::element::Element::Struct(model::Struct {
            parent: Some(model::r#struct::Parent::HasParent(false)),
            members,
        })),
    });
    SerializedValue { root: (elements.len() - 1) as u64, elements }
}

fn value_bytes(sv: &SerializedValue, frames: &[model::StreamFrame]) -> Vec<u8> {
    let mut buf = Vec::new();
    write_value_frames(&mut buf, sv).unwrap();
    for f in frames {
        write_length_delimited(&mut buf, f).unwrap();
    }
    buf
}

fn chunk(id: u64, b: &[u8]) -> model::StreamFrame {
    model::StreamFrame { stream_id: id, body: Some(model::stream_frame::Body::Chunk(b.to_vec())) }
}

fn end(id: u64) -> model::StreamFrame {
    model::StreamFrame { stream_id: id, body: Some(model::stream_frame::Body::End(true)) }
}

fn read_binary_field(v: &Value, name: &str) -> std::io::Result<Vec<u8>> {
    let Value::BinaryInputStream(mut r) = field(v, name) else { panic!("expected a binary stream") };
    let mut got = Vec::new();
    r.read_to_end(&mut got).map(|_| got)
}

#[test]
fn hand_built_stream_frames_are_demultiplexed() {
    let bytes = value_bytes(&stream_ref_value(&[1, 2]), &[chunk(2, b"b1"), chunk(1, b"a1"), chunk(2, b"b2"), end(2), chunk(1, b"a2"), end(1)]);
    let back = deserialize_reader(Cursor::new(bytes), &Scope::create_root()).unwrap();
    assert_eq!(read_binary_field(&back, "f0").unwrap(), b"a1a2");
    assert_eq!(read_binary_field(&back, "f1").unwrap(), b"b1b2");
}

#[test]
fn a_stream_reference_is_refused_where_no_stream_can_follow() {
    let bytes = value_bytes(&stream_ref_value(&[1]), &[]);
    assert!(deserialize_reader_sync(&mut Cursor::new(bytes), &Scope::create_root()).is_err());
}

#[test]
fn a_stream_id_declared_twice_or_zero_is_refused() {
    let bytes = value_bytes(&stream_ref_value(&[3, 3]), &[]);
    assert!(deserialize_reader(Cursor::new(bytes), &Scope::create_root()).is_err());
    let bytes = value_bytes(&stream_ref_value(&[0]), &[]);
    assert!(deserialize_reader(Cursor::new(bytes), &Scope::create_root()).is_err());
}

#[test]
fn a_truncated_or_corrupt_frame_sequence_fails_every_open_stream() {
    // Truncated: stream 1 never ends.
    let bytes = value_bytes(&stream_ref_value(&[1]), &[chunk(1, b"a")]);
    let back = deserialize_reader(Cursor::new(bytes), &Scope::create_root()).unwrap();
    assert!(read_binary_field(&back, "f0").is_err());
    // A frame for a stream that was never declared.
    let bytes = value_bytes(&stream_ref_value(&[1, 2]), &[chunk(9, b"?"), end(1), end(2)]);
    let back = deserialize_reader(Cursor::new(bytes), &Scope::create_root()).unwrap();
    assert!(read_binary_field(&back, "f0").is_err());
    assert!(read_binary_field(&back, "f1").is_err());
    // A row frame for a binary stream.
    let row = model::StreamFrame { stream_id: 1, body: Some(model::stream_frame::Body::Row(SerializedValue::default())) };
    let bytes = value_bytes(&stream_ref_value(&[1]), &[row]);
    let back = deserialize_reader(Cursor::new(bytes), &Scope::create_root()).unwrap();
    assert!(read_binary_field(&back, "f0").is_err());
}

#[test]
fn too_many_streams_are_refused() {
    let ids: Vec<u64> = (1..=(stream_mux::MAX_OPEN_STREAMS as u64 + 1)).collect();
    let bytes = value_bytes(&stream_ref_value(&ids), &[]);
    assert!(deserialize_reader(Cursor::new(bytes), &Scope::create_root()).is_err());
}

/// A top-level table stream whose rows hold streams: the old framing, plus the
/// nested streams' frames among its rows and an explicit `end`.
#[test]
fn a_top_level_stream_with_nested_streams_round_trips() {
    let (output, input) = streams(vec![ColumnType::new("s", ValueType::Any, "")]).unwrap();
    thread::spawn(move || {
        for _ in 0..3 {
            let _ = output.send(Row::new(vec![infinite()]));
        }
    });
    let (back, _) = send(Value::TableInputStream(Arc::new(input)));
    let top = table_stream(&back);
    let rows: Vec<Row> = (0..3).map(|_| top.recv().unwrap()).collect();
    match top.recv() {
        Err(e) => assert!(e.is_disconnected(), "{}", e.message()),
        Ok(_) => panic!("the top-level stream should end after its 3 rows"),
    }
    for row in rows.iter().rev() {
        assert_eq!(take(&table_stream(&row.cells()[0]), 4), vec![0, 1, 2, 3]);
    }
}

/// Without nested streams, a top-level table stream is written exactly as before
/// they existed: a header, one frame per row, and nothing else (no `end` frame),
/// so a reader that predates them reads it unchanged.
#[test]
fn a_plain_top_level_stream_uses_the_old_framing() {
    let shared = SharedBuf::new();
    serialize_writer(finite(2), shared.clone()).unwrap().join().unwrap();
    let bytes = shared.take();
    let mut src = Cursor::new(bytes);
    let header = read_length_delimited::<model::StreamHeader>(&mut src, None).unwrap().unwrap();
    assert!(matches!(header.kind, Some(model::stream_header::Kind::Table(_))));
    for _ in 0..2 {
        let frame = read_length_delimited::<model::TableStreamFrame>(&mut src, None).unwrap().unwrap();
        assert!(matches!(frame.body, Some(model::table_stream_frame::Body::Row(_))));
    }
    assert!(read_length_delimited::<model::TableStreamFrame>(&mut src, None).unwrap().is_none());
}

fn test_context() -> ResponseContext {
    let (printer, _handle) = crate::lang::printer::noop();
    let global_state = GlobalState::new(printer, crate::lang::state::global_state::RunMode::NonInteractive).unwrap();
    ResponseContext::new(global_state, None, None)
}

/// `finish_exchange` makes a response whose nested stream nobody has read yet be
/// taken off the transport to its end -- so the writer (in real use, a child
/// process that can't exit before) finishes -- and the stream stays readable.
#[test]
fn finish_exchange_lets_the_writer_finish_and_keeps_the_stream() {
    let (reader, mut writer) = std::io::pipe().unwrap();
    let value = Value::Struct(Struct::new(vec![("x", finite(100000))], None));
    let writer_thread = thread::spawn(move || {
        write_native_response(Ok(Value::Empty), &mut writer).unwrap();
        serialize_writer(value, writer).unwrap().join()
    });
    let context = test_context();
    let back = read_pup_response(reader, &Scope::create_root(), &context, None).unwrap();
    // Far more than the transport and prefetch hold: without draining, the writer
    // can't be done yet.
    thread::sleep(Duration::from_millis(200));
    assert!(!writer_thread.is_finished());
    context.finish_exchange();
    let start = Instant::now();
    while !writer_thread.is_finished() {
        assert!(start.elapsed() < Duration::from_secs(10), "the writer should finish once drained");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(writer_thread.join().unwrap().is_ok());
    let x = table_stream(&field(&back, "x"));
    assert_eq!(take(&x, 100000).last(), Some(&99999));
}

/// Without any `finish_exchange`, a response with no nested stream returns at
/// once from it.
#[test]
fn finish_exchange_without_streams_returns_at_once() {
    let mut buf = Vec::new();
    write_native_response(Ok(Value::Empty), &mut buf).unwrap();
    serialize_writer_sync(Value::from(3i128), &mut buf).unwrap();
    let context = test_context();
    assert!(read_pup_response(Cursor::new(buf), &Scope::create_root(), &context, None).unwrap() == Value::from(3i128));
    context.finish_exchange();
}

/// A binary stream nobody reads, next to a slow table stream that is read, would
/// otherwise be queued without bound (the writer sends it whenever the slow one
/// has nothing): past the cap it's failed and discarded instead.
#[test]
fn an_unread_fast_sibling_of_a_read_stream_is_capped() {
    let (output, input) = streams(columns()).unwrap();
    thread::spawn(move || {
        for i in 0..4 {
            thread::sleep(Duration::from_millis(300));
            let _ = output.send(Row::new(vec![Value::from(i as i128)]));
        }
    });
    let (bytes_writer, bytes_reader) = crate::lang::data::binary::binary_channel();
    thread::spawn(move || {
        let mut w = bytes_writer;
        let chunk = vec![b'y'; 64 * 1024];
        while w.write_all(&chunk).is_ok() {}
    });
    let value = Value::Struct(Struct::new(
        vec![("a", Value::TableInputStream(Arc::new(input))), ("y", Value::BinaryInputStream(bytes_reader))],
        None,
    ));
    let (back, _) = send(value);
    assert_eq!(take(&table_stream(&field(&back, "a")), 4), vec![0, 1, 2, 3]);
    let Value::BinaryInputStream(mut y) = field(&back, "y") else { panic!("expected a binary stream") };
    let mut sink = Vec::new();
    let Err(e) = y.read_to_end(&mut sink) else { panic!("the unread stream should have been failed") };
    assert!(e.to_string().contains("dropped a nested stream"), "{}", e);
}
