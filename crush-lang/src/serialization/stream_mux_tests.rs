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
/// what the transport holds: none starves another.
#[test]
fn several_infinite_streams_are_multiplexed() {
    let list = List::new(
        ValueType::TableInputStream(columns().into()),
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

/// A value nobody reads holds up its writer: the writer of its infinite streams is
/// soon held up by the transport, rather than the reader buffering them.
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
            element: Some(model::element::Element::Member(model::Member { name: name as u64, value: (name - 1) as u64, declared_type: None })),
        });
        members.push((elements.len() - 1) as u64);
    }
    elements.push(Element {
        element: Some(model::element::Element::Struct(model::Struct {
            class: Some(model::r#struct::Class::HasClass(false)),
            members,
            kind: None,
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
    let global_state = GlobalState::new(printer, crate::lang::state::global_state::RunMode::NonInteractive, crate::lang::state::scope::Scope::create_root()).unwrap();
    ResponseContext::new(global_state, None, None)
}

/// `finish_exchange` itself -- called directly here, standing in for the explicit
/// job-termination path that will call it in production (Task 5 Step 8b / Task 6
/// Step 4b; nothing does yet) -- makes a response whose nested stream nobody has
/// read yet be taken off the transport to its end -- so the writer (in real use,
/// a child process that can't exit before) finishes -- by cancelling that stream,
/// not by draining it to keep it readable: a reader that tries it afterward finds
/// it cancelled, not the data it never asked for. This is deliberately *not* how
/// ordinary completion behaves any more (see `ResponseContext::finish_exchange`'s
/// doc comment) -- nothing on that path calls this.
#[test]
fn finish_exchange_lets_the_writer_finish_and_cancels_the_unread_stream() {
    let (reader, mut writer) = std::io::pipe().unwrap();
    let value = Value::Struct(Struct::new(vec![("x", finite(100000))], None));
    let writer_thread = thread::spawn(move || {
        write_native_response(Ok(Value::Empty), &mut writer).unwrap();
        serialize_writer(value, writer).unwrap().join()
    });
    let context = test_context();
    let back = read_pup_response(reader, &Scope::create_root(), &context, None).unwrap();
    // Far more than the transport holds: without finishing the exchange, the
    // writer can't be done yet.
    thread::sleep(Duration::from_millis(200));
    assert!(!writer_thread.is_finished());
    context.finish_exchange();
    let start = Instant::now();
    while !writer_thread.is_finished() {
        assert!(start.elapsed() < Duration::from_secs(10), "the writer should finish once cancelled");
        thread::sleep(Duration::from_millis(10));
    }
    assert!(writer_thread.join().unwrap().is_ok());
    let x = table_stream(&field(&back, "x"));
    let e = match x.recv() {
        Err(e) => e,
        Ok(_) => panic!("expected the cancelled stream to error, not deliver a row"),
    };
    assert!(e.message().contains("cancel"), "{}", e.message());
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

// Credited exchanges: the writer only sends what the reader asked for.

/// Writes `value` into a real OS pipe and reads it back from the other end, both
/// concurrently, like `send` -- but credited: the reader's `StreamControl` messages
/// are handed straight to the writer's credit (in real use they'd travel on the
/// pipe going the other way). Returns the value read and a count of the bytes
/// written so far.
fn send_credited(value: Value) -> (Value, Arc<std::sync::atomic::AtomicUsize>) {
    let (reader, writer) = std::io::pipe().unwrap();
    let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let credit = stream_mux::Credit::new();
    let exchange = stream_mux::Exchange::with_credit(credit.clone());
    let (sv, declared) = build_serialized_value_with_streams(value, Some(exchange.clone())).unwrap();
    let mut destination: Box<dyn Write + Send> = Box::new(Counting(writer, written.clone()));
    write_value_frames(destination.as_mut(), &sv).unwrap();
    thread::spawn(move || {
        stream_mux::run_mux(destination, exchange, stream_mux::Mode::Value, stream_mux::Top::None, declared, false, None)
    });
    let (control, requests) = crossbeam::channel::unbounded::<model::StreamControl>();
    thread::spawn(move || {
        for c in requests {
            match c.action {
                Some(model::stream_control::Action::RequestRows(n)) => credit.grant_credit(c.stream_id, n),
                Some(model::stream_control::Action::Cancel(_)) => credit.cancel(c.stream_id),
                None => {}
            }
        }
    });
    let mut source: Box<dyn Read + Send> = Box::new(reader);
    let header = read_length_delimited::<model::StreamHeader>(source.as_mut(), None).unwrap().unwrap();
    assert!(matches!(header.kind, Some(model::stream_header::Kind::Value(_))));
    let sv = read_length_delimited::<SerializedValue>(source.as_mut(), None).unwrap().unwrap();
    let env = Scope::create_root();
    let (value, collector) = on_pup_stack(|| {
        let mut state = new_deserialization_state(&env, sv.elements.len());
        state.streams = Some(stream_mux::new_sink_collector());
        let value = Value::deserialize(sv.root as usize, &sv.elements, &mut state)?;
        Ok((value, state.streams.take().unwrap()))
    })
    .unwrap();
    stream_mux::spawn_reader(source, &env, None, collector, stream_mux::ReadMode::Value, None, Some(control), None).unwrap();
    (value, written)
}

/// Waits for `written` to stop growing, returning where it stopped.
fn settled(written: &std::sync::atomic::AtomicUsize) -> usize {
    let start = Instant::now();
    let mut last = written.load(Ordering::SeqCst);
    loop {
        thread::sleep(Duration::from_millis(300));
        let now = written.load(Ordering::SeqCst);
        if now == last {
            return now;
        }
        last = now;
        assert!(start.elapsed() < Duration::from_secs(20), "the writer should come to a stop, {} bytes so far", now);
    }
}

#[test]
fn a_credited_stream_round_trips_through_many_top_ups() {
    let value = Value::Struct(Struct::new(vec![("x", finite(1000)), ("n", Value::from(7i128))], None));
    let (back, _) = send_credited(value);
    assert!(field(&back, "n") == Value::from(7i128));
    let x = table_stream(&field(&back, "x"));
    assert_eq!(take(&x, 1000), (0..1000).collect::<Vec<_>>());
    assert!(matches!(x.recv(), Err(e) if e.is_disconnected()));
}

/// Several credited infinite streams, read in reverse order: each one's credit is
/// its own, and none starves another.
#[test]
fn several_credited_infinite_streams_are_multiplexed() {
    let list = List::new(ValueType::TableInputStream(columns().into()), [infinite(), infinite(), infinite()]);
    let (back, _) = send_credited(Value::List(Arc::new(list)));
    let Value::List(l) = back else { panic!("expected a list") };
    for i in (0..3).rev() {
        let s = table_stream(&l.get(i).unwrap());
        assert_eq!(take(&s, 5000).last(), Some(&4999));
    }
    assert_eq!(take(&table_stream(&l.get(2).unwrap()), 1), vec![5000]);
}

/// What credit is for: an unread infinite sibling of a stream that is read to its
/// end is never sent past what was asked for -- 32 chunks -- however long the
/// read one takes. (Uncredited, it's queued without bound.)
#[test]
fn an_unread_fast_credited_sibling_of_a_read_stream_stays_bounded() {
    let (output, input) = streams(columns()).unwrap();
    thread::spawn(move || {
        for i in 0..4 {
            thread::sleep(Duration::from_millis(200));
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
    let (back, written) = send_credited(value);
    assert_eq!(take(&table_stream(&field(&back, "a")), 4), vec![0, 1, 2, 3]);
    let total = settled(&written);
    assert!(total < 3 << 20, "{} bytes written: more than 32 chunks of the unread stream", total);
    // And the unread one is still all there, and keeps coming once read.
    let Value::BinaryInputStream(mut y) = field(&back, "y") else { panic!("expected a binary stream") };
    let mut got = vec![0u8; 8 << 20];
    y.read_exact(&mut got).unwrap();
    assert!(got.iter().all(|b| *b == b'y'));
}

/// A credited stream its reader drops is cancelled at the writer, whose pump
/// releases the stream: its producer finds nobody reading any more.
#[test]
fn dropping_a_credited_stream_releases_its_producer() {
    let (output, input) = streams(columns()).unwrap();
    let (stopped_tx, stopped) = crossbeam::channel::bounded::<()>(1);
    thread::spawn(move || {
        let mut i = 0i128;
        while output.send(Row::new(vec![Value::from(i)])).is_ok() {
            i += 1;
        }
        let _ = stopped_tx.send(());
    });
    let value = Value::Struct(Struct::new(vec![("x", Value::TableInputStream(Arc::new(input)))], None));
    let (back, _) = send_credited(value);
    let x = table_stream(&field(&back, "x"));
    assert_eq!(take(&x, 5), vec![0, 1, 2, 3, 4]);
    drop(x);
    drop(back);
    assert!(
        stopped.recv_timeout(Duration::from_secs(10)).is_ok(),
        "the producer should be released once its stream is cancelled"
    );
}

/// The prior corruption bug: a binary stream referred to twice in one value used
/// to be sent as two streams whose pumps raced on one shared-cursor reader, tearing
/// its bytes. Sent through the credit-gated pump it is still one stream: whichever
/// reference is read gets every byte, in order, and the other then nothing.
#[test]
fn shared_stream_dedup_still_prevents_the_prior_corruption_bug() {
    let bytes: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    let (writer, reader) = crate::lang::data::binary::binary_channel();
    {
        let bytes = bytes.clone();
        thread::spawn(move || {
            let mut w = writer;
            for c in bytes.chunks(10_000) {
                w.write_all(c).unwrap();
            }
        });
    }
    let shared = Value::BinaryInputStream(reader);
    let value = Value::Struct(Struct::new(vec![("a", shared.clone()), ("b", shared)], None));
    let (back, _) = send_credited(value);
    let a = read_binary_field(&back, "a").unwrap();
    assert!(a == bytes, "the first reference read gets every byte, in order");
    assert!(read_binary_field(&back, "b").unwrap().is_empty(), "and the other nothing");
}

/// `Log` frames (and the top-level stream's own rows and `error`) aren't counted
/// against a nested stream's credit: exactly the 32 chunks granted, interleaved with
/// them, all arrive -- were any of those counted, the last chunks would be a
/// violation, and the stream failed.
#[test]
fn log_and_top_level_frames_never_consume_nested_credit() {
    let exchange = stream_mux::Exchange::new();
    let cell = Value::BinaryInputStream(<dyn BinaryReader>::vec(b"unused"));
    let (sv, _declared) = stream_mux::serialize_row(&Row::new(vec![cell]), &exchange).unwrap();
    let frame = |body| model::TableStreamFrame { body: Some(body) };
    let log = || frame(model::table_stream_frame::Body::Log(model::Log { message: "hi".to_string(), level: 0 }));
    let nested = |body| frame(model::table_stream_frame::Body::Nested(model::StreamFrame { stream_id: 1, body: Some(body) }));
    let mut buf = Vec::new();
    write_length_delimited(&mut buf, &frame(model::table_stream_frame::Body::Row(sv))).unwrap();
    for i in 0..stream_mux::INITIAL_CREDIT {
        write_length_delimited(&mut buf, &log()).unwrap();
        write_length_delimited(&mut buf, &nested(model::stream_frame::Body::Chunk(vec![i as u8]))).unwrap();
    }
    let top_error = model::table_stream_frame::Body::Error(wire_error(&error::<()>("top broke").unwrap_err()));
    write_length_delimited(&mut buf, &frame(top_error)).unwrap();
    write_length_delimited(&mut buf, &log()).unwrap();
    write_length_delimited(&mut buf, &nested(model::stream_frame::Body::End(true))).unwrap();

    let (output, input) = streams(vec![ColumnType::new("b", ValueType::Any, "")]).unwrap();
    let (result, result_receiver) = crossbeam::channel::bounded(1);
    let top = stream_mux::TopTableReader { output: Some(output), result, context: None };
    let (control, requests) = crossbeam::channel::unbounded();
    stream_mux::spawn_reader(
        Box::new(Cursor::new(buf)),
        &Scope::create_root(),
        None,
        stream_mux::new_sink_collector(),
        stream_mux::ReadMode::TopTable(top),
        None,
        Some(control),
        None,
    )
    .unwrap();
    let row = input.recv().unwrap();
    let Value::BinaryInputStream(mut b) = row.cells()[0].clone() else { panic!("expected a binary stream") };
    let mut got = Vec::new();
    b.read_to_end(&mut got).unwrap();
    assert_eq!(got, (0..stream_mux::INITIAL_CREDIT as u8).collect::<Vec<_>>());
    assert!(result_receiver.recv().unwrap().is_err(), "the top-level stream's own error still arrives");
    let first = requests.recv().unwrap();
    assert_eq!(first.stream_id, 1);
    assert_eq!(first.action, Some(model::stream_control::Action::RequestRows(32)));
}

/// A credited writer whose reader goes away doesn't leave a pump waiting forever
/// for credit that will never come: once the multiplexer stops, every pump is
/// cancelled and releases its stream.
#[test]
fn a_credited_writer_whose_reader_is_gone_releases_every_stream() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let (output, input) = streams(columns()).unwrap();
    let (stopped_tx, stopped) = crossbeam::channel::bounded::<()>(1);
    thread::spawn(move || {
        while output.send(Row::new(vec![Value::from(1i128)])).is_ok() {}
        let _ = stopped_tx.send(());
    });
    let value = Value::Struct(Struct::new(
        vec![("granted", infinite()), ("starved", Value::TableInputStream(Arc::new(input)))],
        None,
    ));
    let credit = stream_mux::Credit::new();
    let exchange = stream_mux::Exchange::with_credit(credit.clone());
    let (_sv, declared) = build_serialized_value_with_streams(value, Some(exchange.clone())).unwrap();
    // Only the first stream gets credit: writing it is what finds the reader gone.
    credit.grant_credit(declared[0].0, 1000);
    let mux = thread::spawn(move || {
        stream_mux::run_mux(Box::new(writer), exchange, stream_mux::Mode::Value, stream_mux::Top::None, declared, false, None)
    });
    assert!(mux.join().unwrap().is_ok(), "a reader going away isn't an error");
    assert!(
        stopped.recv_timeout(Duration::from_secs(10)).is_ok(),
        "the starved stream's pump should have been released"
    );
}

/// Task 5's own `write_long_lived`/`spawn_detagging_pump`/`CreditSink` plumbing,
/// round-tripped over a real pipe end to end: a struct holding a nested stream,
/// written tagged and credited, with the reading side's own emitted
/// `StreamControl` grants relayed back (simulating the "opposite pipe" a real
/// `do`/`pup_inner` exchange carries them on) into the writer's `CreditSink` --
/// every row must still arrive, and the write loop must still finish once its
/// own `extra` channel is dropped and the stream ends.
#[test]
fn write_long_lived_and_spawn_detagging_pump_round_trip_a_credited_nested_stream() {
    let value = Value::Struct(Struct::new(vec![("x", finite(50))], None));
    let (reader, writer) = std::io::pipe().unwrap();

    let write_credit = CreditSink::new();
    let relay_credit = write_credit.clone();
    let (control_tx, control_rx) = crossbeam::channel::unbounded::<model::StreamControl>();
    // Relays the reading side's own emitted grants straight back into the
    // writer's ledger -- standing in for the real "opposite pipe" a `do`/
    // `pup_inner` exchange would carry them over.
    let relay = thread::spawn(move || {
        for sc in control_rx.iter() {
            relay_credit.apply(&sc);
        }
    });

    let (extra_tx, extra_rx) = crossbeam::channel::unbounded::<Vec<u8>>();
    // Nothing of our own to interleave in this test -- dropped immediately so
    // the write loop ends once the stream itself does, not before (the loop
    // keeps running as long as `extra` is still connected, even with no
    // pumps left -- see `run_mux`'s own doc comment).
    drop(extra_tx);
    let write_handle = thread::spawn(move || write_long_lived(Some(value), writer, &write_credit, extra_rx));

    let env = Scope::create_root();
    let piped = spawn_detagging_pump(reader, None, |_sc| {}, |_jc| {}, Box::new(|| {})).unwrap();
    let decoded = deserialize_reader_with_control(piped, &env, None, control_tx, None).unwrap();
    let Value::Struct(s) = decoded else { panic!("expected a struct") };
    let stream = table_stream(&s.get("x").unwrap());
    let mut count = 0;
    while stream.recv().is_ok() {
        count += 1;
    }
    assert_eq!(count, 50, "every row of the credited nested stream should have arrived");

    write_handle.join().unwrap().unwrap();
    relay.join().unwrap();
}

/// A genuine failure reading/decoding the tagged source (here: a truncated
/// frame length, the same error `read_length_delimited` itself already
/// reports for that case) must not look like an ordinary, successful end of
/// stream to whoever reads `spawn_detagging_pump`'s own returned `Read` --
/// see `DetaggedReader`'s own doc comment for why collapsing the two would
/// otherwise be an easy mistake (both end the pump's loop the same way).
#[test]
fn spawn_detagging_pump_reports_a_real_error_distinctly_from_a_clean_eof() {
    // A single byte whose continuation bit is set (0xff) promises more
    // varint bytes to come, then nothing does -- a truncated frame length,
    // not a clean "no bytes at all where the next frame was about to start".
    let source = Cursor::new(vec![0xffu8]);
    let mut piped = spawn_detagging_pump(source, None, |_sc: model::StreamControl| {}, |_jc: model::JobControl| {}, Box::new(|| {})).unwrap();
    let mut buf = [0u8; 16];
    let err = piped
        .read(&mut buf)
        .expect_err("a genuine decode failure must not look like a clean, successful EOF");
    assert!(
        err.get_ref().is_some_and(|inner| inner.is::<CrushError>()),
        "expected the smuggled CrushError (see CrushError's own From<io::Error> impl), got: {}",
        err
    );
}

/// The companion case: a source that ends *cleanly* (no bytes at all where
/// the next frame's length prefix was about to start) must still look like
/// an ordinary, successful EOF -- confirms the fix for the case above didn't
/// overcorrect into treating every end of stream as an error.
#[test]
fn spawn_detagging_pump_reports_a_clean_eof_as_a_plain_eof() {
    let source = Cursor::new(Vec::new());
    let mut piped = spawn_detagging_pump(source, None, |_sc: model::StreamControl| {}, |_jc: model::JobControl| {}, Box::new(|| {})).unwrap();
    let mut buf = [0u8; 16];
    assert_eq!(piped.read(&mut buf).unwrap(), 0, "expected a clean, ordinary EOF");
}
