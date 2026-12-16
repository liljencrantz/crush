# Native Command & Pup Error/Log Propagation Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give native commands and pup-executed closures (`$users.me.do`,
`$remote.exec`) one shared mechanism to report a structured error
(`CrushErrorType` code + message) or a repeatable, non-fatal log message
(message + level) at any point before, during, or after a response —
regardless of whether that response is an atomic value, a table stream, or
a binary stream — plus a host-side exit-status backstop for any failure
that never produced a structured error.

**Architecture:** Widen the existing frame-based wire protocol
(`TableStreamFrame`/`BinaryStreamFrame`/`NativeCommandResponse`/
`RestrictedCommandResponse`, all already `oneof`-shaped) with a shared
`Error{code,message}` message and a new, repeatable `Log{message,level}`
frame. Reuse `TableStreamFrame` itself (via the existing `StreamHeader{value:
true}` marker) for an atomic value's own response, so "zero or more Log
frames, then one terminal frame" is the same mechanism everywhere instead of
a bespoke wrapper per output shape. Thread a `GlobalState` reference through
the previously-detached reader call chain so a `Log` frame becomes a real
`Warning`, and add a host-side exit-status check, ordered to avoid racing
the deliberate stream/exit decoupling that already exists to prevent
deadlock.

**Tech Stack:** Rust, `prost` (protobuf codegen used by both `crush.proto`
and `crush_restricted.proto`).

**Spec:** `docs/superpowers/specs/2026-11-24-native-command-error-log-propagation-design.md`

## Global Constraints

- Field numbers for anything shared between `crush.proto` and
  `crush_restricted.proto` (`Error`, `Log`, `LogLevel`, and the `log`/`error`
  oneof arms added to messages that exist in both) must be identical between
  the two files — this is what makes the two schemas wire-compatible, and
  the existing convention in both files already does this by hand.
- `CrushErrorType::type_name()`'s existing stable string is the wire
  `code` — no new numeric enum.
- `RestrictedError` grows to an enum with (at minimum) `InvalidData` and
  `IoError` variants; its `.code()` string must exactly match the
  corresponding `CrushErrorType` variant's own `type_name()` output
  (`"InvalidData"`, `"IOError"` — note the real `crush-lang` variant is
  spelled `IOError`, not `IoError`) so the host's lookup table reconstructs
  the right variant instead of falling back to `External`.
- `drop_to_real_identity` and `harden_resource_limits` stay unconditionally
  fatal — no new carve-out that changes their severity. They still report
  through the new `Error{code,message}` shape instead of a bare string.
- Today's readers (`NativeCommand::eval`, `$users.me.do`'s stdout thread)
  deliberately hand a stream back to its consumer *before* the child's
  `wait()` resolves, to avoid deadlocking on a stream bigger than the pipe's
  own buffering — this must not change. Any exit-status check added by this
  plan happens only after both the child's `wait()` has resolved **and**
  the thread actually draining that response has been joined.
- Per CLAUDE.md: prefer plain `.crush`/`.crush.output` golden tests under
  `tests/` wherever a behavior is observable from a running script. Reserve
  Rust-level tests for things only reachable there (the proto round-trips,
  the code→variant lookup table, the channel widening, the exit-status
  backstop via a fixture command that never responds). `cargo build` must
  be rebuilt before a golden test picks up a code change.

## Review Focus

- A restricted command that sends a mid-stream `Log`/`Error` and then the
  process itself exits nonzero — does the backstop correctly defer to the
  already-received structured error instead of double-reporting or racing
  it? (Task 12/14's ordering rule.)
- An unrecognized error `code` (e.g. a native command built against an
  older/newer proto schema) — does the fallback to `External(code, msg)`
  actually survive a real end-to-end wire round trip, not just the unit
  test for the lookup function in isolation? (Task 4, exercised again in
  Task 15.)
- A `Log` frame emitted by a setuid command (`native-ping`) *before*
  `drop_to_real_identity` runs — does the resulting `Warning`'s
  `command`/`source` still attribute to the original caller's own call site
  (e.g. `$io.ping ...`), now that `GlobalState`/`command`/`source` are
  threaded through a deeper call chain than before? (Task 10/12.)
- Multiple `Log` frames from a single command in quick succession (the
  design explicitly asks for *multiple* warnings, not just one) — do they
  all surface as separate `Warning` entries, in the order they were sent
  relative to any rows/chunks interleaved with them? (Task 11/15.)
- A pup-executed closure (`$remote.exec`) whose underlying transport drops
  mid-stream (not a local process crash) — does this look the same as an
  abnormal local exit for backstop purposes, and does adding the new
  top-level pup frame break any existing `$remote.exec`/`$users.me.do`
  golden test that assumed the old, frame-less pup behavior? (Task 13/14.)

---

### Task 1: `crush.proto` — `Error`/`Log`/`LogLevel` and the widened oneofs

**Files:**
- Modify: `crush-lang/src/crush.proto`
- Test: `crush-lang/src/serialization/proto_roundtrip_tests.rs` (new file, or an existing test module if one already covers raw message round trips — check first)

**Interfaces:**
- Produces: `model::Error{code: String, message: String}`, `model::Log{message: String, level: model::LogLevel}`, `model::LogLevel::{Debug, Info, Warning}` (generated Rust names from `DEBUG=0`/`INFO=1`/`WARNING=2`) — every later Rust-side task reads/writes these exact generated types.

- [ ] **Step 1: Add the new messages to `crush-lang/src/crush.proto`**

```proto
message Error {
  string code = 1;
  string message = 2;
}

enum LogLevel {
  DEBUG = 0;
  INFO = 1;
  WARNING = 2;
}

message Log {
  string message = 1;
  LogLevel level = 2;
}
```

- [ ] **Step 2: Widen the existing oneofs in the same file**

In `TableStreamFrame` and `BinaryStreamFrame`: change `string error = 2;` to
`Error error = 2;`, and add `Log log = 3;` to the same `oneof body`. In
`NativeCommandResponse`: change `string error = 2;` to `Error error = 2;`,
and add `Log log = 3;` to the same `oneof outcome`.

- [ ] **Step 3: Build and confirm prost codegen succeeds**

Run: `cargo build -p crush-lang`
Expected: builds cleanly (every existing call site that matched on
`TableStreamFrame`/`BinaryStreamFrame`/`NativeCommandResponse`'s old
`error: String` arm will now fail to compile with a type mismatch — that's
expected and fixed in later tasks, not this one; confirm the *schema*
compiles by checking the build error is only about those specific call
sites, not a proto syntax error).

- [ ] **Step 4: Write a failing round-trip test**

```rust
#[test]
fn error_and_log_messages_round_trip() {
    let err = model::Error { code: "InvalidData".into(), message: "boom".into() };
    let mut buf = Vec::new();
    err.encode(&mut buf).unwrap();
    assert_eq!(model::Error::decode(buf.as_slice()).unwrap(), err);

    let log = model::Log { message: "careful".into(), level: model::LogLevel::Warning as i32 };
    let mut buf = Vec::new();
    log.encode(&mut buf).unwrap();
    assert_eq!(model::Log::decode(buf.as_slice()).unwrap(), log);
}
```

- [ ] **Step 5: Run test to verify it passes** (this test can't fail-first
  meaningfully since the types don't exist until Step 1 — treat Steps 1-2 as
  the "red" state, since `cargo build` fails until they're done, and this as
  the first green run)

Run: `cargo test -p crush-lang error_and_log_messages_round_trip`
Expected: PASS

- [ ] **Step 6: Commit**

---

### Task 2: `crush_restricted.proto` — mirror `Error`/`Log`/`LogLevel`

**Files:**
- Modify: `crush-restricted-lang/src/crush_restricted.proto`
- Test: `crush-restricted-lang/tests/wire_compatibility.rs` (existing file — extend it)

**Interfaces:**
- Consumes: the exact field numbers chosen in Task 1 (`Error.code=1`,
  `Error.message=2`, `LogLevel` `DEBUG=0/INFO=1/WARNING=2`, `Log.message=1`,
  `Log.level=2`, and the `log=3` oneof-arm field number).
- Produces: the restricted-schema equivalents of the same generated types,
  used by Tasks 5-9.

- [ ] **Step 1: Add the identical `Error`/`LogLevel`/`Log` messages to `crush-restricted-lang/src/crush_restricted.proto`**, with field numbers exactly matching Task 1. Update the file's own top-of-file comment (it already explains the "copied exactly" convention — add these three to the list of messages that now exist on both sides).

- [ ] **Step 2: Widen `TableStreamFrame` and `RestrictedCommandResponse` in the same file**: `string error = 2;` → `Error error = 2;` in both; add `Log log = 3;` to both oneofs. **Do not** add a `BinaryStreamFrame` message — this file has none today and no restricted command emits binary streams, confirmed out of scope by the design doc.

- [ ] **Step 3: Build**

Run: `cargo build -p crush-restricted-lang`
Expected: builds cleanly for the schema itself (existing call sites that
break are fixed in Task 5+).

- [ ] **Step 4: Write a failing cross-schema round-trip test** in `crush-restricted-lang/tests/wire_compatibility.rs`, following that file's existing pattern (it already has tests like `a_request_written_by_the_full_implementation_round_trips_through_the_minimal_reader`):

```rust
#[test]
fn an_error_frame_written_by_either_schema_decodes_as_the_other() {
    // Build a crush_restricted_lang::model::TableStreamFrame{error: Error{...}},
    // encode it, then decode those same bytes as a crush_lang::model::TableStreamFrame
    // (or vice versa) and assert the code/message round-trip identically.
}
```

- [ ] **Step 5: Run test to verify it passes**

Run: `cargo test -p crush-restricted-lang --test wire_compatibility`
Expected: PASS

- [ ] **Step 6: Commit**

---

### Task 3: `LogLevel` (Rust) and `Warning.log_level`

**Files:**
- Modify: `crush-lang/src/state/warning.rs`
- Test: same file, `#[cfg(test)] mod tests` (add one if none exists yet)

**Interfaces:**
- Produces: `pub enum LogLevel { Debug, Info, Warning }` (plain Rust enum,
  independent of `model::LogLevel` — mapped to/from it at the serialization
  boundary in Task 11, the same way this codebase keeps its own `ValueType`
  independent of its prost-generated counterpart); `Warning::log_level(&self)
  -> LogLevel`; `Warning::new_with_level(message, command, source, level) ->
  Warning`.
- Consumes: nothing new.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn new_defaults_to_warning_level() {
    assert_eq!(Warning::new("x", None, None).log_level(), LogLevel::Warning);
}

#[test]
fn new_with_level_uses_the_given_level() {
    assert_eq!(
        Warning::new_with_level("x", None, None, LogLevel::Debug).log_level(),
        LogLevel::Debug
    );
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-lang -- warning::tests`
Expected: FAIL — `log_level`/`new_with_level`/`LogLevel` not found.

- [ ] **Step 3: Implement**

Add `#[derive(Clone, Copy, Debug, PartialEq, Eq)] pub enum LogLevel { Debug,
Info, Warning }` to `warning.rs`. Add a `log_level: LogLevel` field to
`Warning`. `Warning::new` and `Warning::from_error` keep their existing
signatures unchanged and hardcode `log_level: LogLevel::Warning` — this is
what makes every existing call site backward-compatible with no changes.
Add `Warning::new_with_level(message: impl Into<String>, command:
Option<String>, source: Option<Source>, log_level: LogLevel) -> Warning`
for the new wire-driven path. Add the `log_level(&self) -> LogLevel`
accessor alongside the existing `message()`/`command()`/`source()`/
`timestamp()`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p crush-lang -- warning::tests`
Expected: PASS

- [ ] **Step 5: Commit**

---

### Task 4: `CrushErrorType` wire-code lookup + `ExecutionError`

**Files:**
- Modify: `crush-lang/src/errors.rs`
- Test: same file, `#[cfg(test)] mod tests`

**Interfaces:**
- Produces: `pub fn crush_error_type_from_code(code: &str, message: String)
  -> CrushErrorType`; new variant `CrushErrorType::ExecutionError(String)`.
- Consumes: the existing `CrushErrorType::type_name()` (unchanged — already
  the inverse of this lookup for every variant it covers) and the existing
  `External(&'static str, String)` variant (reused as the fallback — note
  `External`'s first field is `&'static str`; the lookup's fallback arm
  needs a way to produce that from an owned `code: &str` parameter, since
  the code arrived over the wire as an owned `String` — leak it or use
  Rust's `Box::leak`/a small static-interning helper; either is acceptable,
  pick one and note the choice in the commit).

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn known_code_round_trips_through_type_name() {
    let original = CrushErrorType::InvalidData("x".into());
    let code = original.type_name();
    let rebuilt = crush_error_type_from_code(&code, "x".into());
    assert_eq!(rebuilt, CrushErrorType::InvalidData("x".into()));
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
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-lang -- errors::tests`
Expected: FAIL — `crush_error_type_from_code`/`ExecutionError` not found.

- [ ] **Step 3: Implement**

Add `ExecutionError(String)` to the `CrushErrorType` enum — no special case
needed in `type_name()` since the existing `format!("{:?}", self)`-based
fallback already produces `"ExecutionError"` for it, same as every other
plain-`String`-payload variant. Add `crush_error_type_from_code`: one match
arm per existing variant whose shape is exactly `SomeVariant(String)` (reuse
that variant's existing constructor pattern — e.g. `"InvalidData" =>
CrushErrorType::InvalidData(message)`), skipping variants that wrap a
third-party type with no sensible String-only reconstruction (e.g.
`RegexError(regex::Error)`, `NixError`) — those simply aren't listed, so an
incoming code naming one of them falls through to the same `_ =>` fallback
as a genuinely unrecognized code. Fallback arm builds `External(code,
message)` (see the leak/intern note above for the `&'static str`).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p crush-lang -- errors::tests`
Expected: PASS

- [ ] **Step 5: Commit**

---

### Task 5: `RestrictedError` becomes an enum with named variants

**Files:**
- Modify: `crush-restricted-lang/src/errors.rs`
- Modify: every direct construction site of the old `RestrictedError{message,
  io_kind}` struct literal outside `data_error`/`error` (grep for
  `RestrictedError {` and `RestrictedError{` across `crush-restricted-lang/`
  and `native-procs/`/`native-threads/`/`native-ping/` to find them all)
- Test: `crush-restricted-lang/src/errors.rs`, `#[cfg(test)] mod tests`

**Interfaces:**
- Produces: `pub enum RestrictedError { InvalidData(String), IoError(String)
  }` (replacing the old struct); `RestrictedError::code(&self) -> &'static
  str` returning `"InvalidData"`/`"IOError"` exactly; `data_error`/`error`
  keep their existing `RestrictedResult<T>`-returning signatures, now
  building `InvalidData`.
- Consumes: nothing new.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn invalid_data_code_matches_crush_lang_type_name() {
    assert_eq!(RestrictedError::InvalidData("x".into()).code(), "InvalidData");
}

#[test]
fn io_error_code_matches_crush_langs_real_iocase() {
    assert_eq!(RestrictedError::IoError("x".into()).code(), "IOError");
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-restricted-lang -- errors::tests`
Expected: FAIL — `RestrictedError::code`/the enum variants don't exist yet.

- [ ] **Step 3: Implement**

Convert `RestrictedError` from its current `{message, io_kind}` struct into
the enum above. Update `data_error<T>(message: impl Into<String>) ->
RestrictedResult<T>` to build `Err(RestrictedError::InvalidData(...))`
(same signature, same call sites, no changes needed at any existing
`data_error(...)` call). Update `error<T>` the same way, or decide per
existing call sites whether any should become `IoError` instead — check
each existing call site of `error(...)` for whether it wraps an
`std::io::Error` (the old `io_kind: Option<std::io::ErrorKind>` field
suggests some did) and route those through a new `io_error<T>(message: impl
Into<String>) -> RestrictedResult<T>` constructor instead, building
`IoError`. Fix every other direct `RestrictedError{...}` construction site
found by the grep above to use one of these constructors or the enum
variants directly.

- [ ] **Step 4: Run test to verify it passes**, then run the whole crate's
  existing suite to confirm the refactor didn't break anything it already
  covered.

Run: `cargo test -p crush-restricted-lang`
Expected: all PASS (including the two new tests).

- [ ] **Step 5: Commit**

---

### Task 6: `RestrictedTableOutput`/`RestrictedTableInput` channel widens

**Files:**
- Modify: `crush-restricted-lang/src/value.rs`
- Test: same file, `#[cfg(test)] mod tests` (add if none exists)

**Interfaces:**
- Consumes: `RestrictedError` (Task 5), a new small `pub enum
  RestrictedLogLevel { Debug, Info, Warning }` defined in this same file
  (this crate stays independent of `crush-lang`, per its own design
  principle — it does not reuse `crush-lang`'s `LogLevel`).
- Produces: `pub enum RestrictedStreamMessage { Row(RestrictedRow),
  Log{message: String, level: RestrictedLogLevel}, Error(RestrictedError) }`;
  `RestrictedTableOutput::send(&self, row: RestrictedRow) -> Result<(), ()>`
  (unchanged signature, now wraps `Row`); new `send_log(&self, message:
  impl Into<String>, level: RestrictedLogLevel) -> Result<(), ()>` and
  `send_error(&self, error: RestrictedError) -> Result<(), ()>`;
  `RestrictedTableInput::recv(&self) -> Result<RestrictedStreamMessage, ()>`
  (return type changed from `Result<RestrictedRow, ()>` — every existing
  caller of `.recv()` needs updating, see Task 7).

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn send_log_then_send_row_then_drop_recvs_in_order() {
    let (output, input) = restricted_table_stream(vec![]);
    output.send_log("careful", RestrictedLogLevel::Warning).unwrap();
    output.send(vec![]).unwrap();
    drop(output);
    assert!(matches!(input.recv(), Ok(RestrictedStreamMessage::Log { .. })));
    assert!(matches!(input.recv(), Ok(RestrictedStreamMessage::Row(_))));
    assert_eq!(input.recv(), Err(()));
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-restricted-lang -- value::tests`
Expected: FAIL — `send_log`/`RestrictedStreamMessage` don't exist.

- [ ] **Step 3: Implement**

Change the channel's own payload type from `RestrictedRow` to
`RestrictedStreamMessage`. `send` wraps its argument in `Row(...)` before
sending; add `send_log`/`send_error` wrapping theirs in `Log{...}`/
`Error(...)`. `recv`'s `Ok` arm now returns the raw `RestrictedStreamMessage`
the sender sent, unwrapped from the channel — no other change to its
disconnect (`Err(())`) semantics.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p crush-restricted-lang -- value::tests`
Expected: PASS (this will also surface compile errors in `lib.rs`'s
`write_table_stream`, which still expects a bare `RestrictedRow` from
`recv()` — that's expected; Task 7 fixes it next, so a full-crate `cargo
build` failing here is fine as long as this task's own test file builds
and passes standalone. If the workspace doesn't allow that, do Task 6 and
Task 7 as one combined commit instead of two.)

- [ ] **Step 5: Commit**

---

### Task 7: `write_table_stream` handles `Row`/`Log`/`Error`

**Files:**
- Modify: `crush-restricted-lang/src/lib.rs:591-620` (`write_table_stream`)
- Test: `crush-restricted-lang/src/lib.rs`, `#[cfg(test)] mod tests` (new
  test exercising this function directly against a `Vec<u8>` buffer)

**Interfaces:**
- Consumes: `RestrictedStreamMessage` (Task 6), `model::TableStreamFrame`'s
  widened oneof (Task 2), `RestrictedError::code()` (Task 5).
- Produces: `write_table_stream`'s existing signature
  (`fn write_table_stream(stream: RestrictedTableInput, destination: Box<dyn
  Write + Send>) -> RestrictedResult<()>`) is unchanged — only its body
  changes.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn write_table_stream_writes_row_then_log_then_error_frames() {
    let (output, input) = restricted_table_stream(vec![]);
    output.send(vec![]).unwrap();
    output.send_log("careful", RestrictedLogLevel::Info).unwrap();
    output.send_error(RestrictedError::InvalidData("boom".into())).unwrap();
    let mut buf = Vec::new();
    write_table_stream(input, Box::new(&mut buf)).unwrap();
    // decode buf as: StreamHeader, then three TableStreamFrames, and assert
    // their oneof arms are Row, Log{message:"careful", level: Info}, and
    // Error{code: "InvalidData", message: "boom"} in that order.
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-restricted-lang -- lib::tests`
Expected: FAIL (the function still matches only on the old bare-row shape;
won't compile against Task 6's new `recv()` return type until this step is
done).

- [ ] **Step 3: Implement**

Change the `match stream.recv() { Ok(row) => row, Err(()) => return Ok(())
}` to match on `RestrictedStreamMessage`: `Row(row)` → existing
`TableStreamFrame{row: ...}` write, loop continues. `Log{message, level}` →
write `TableStreamFrame{log: model::Log{message, level: <map
RestrictedLogLevel to model::LogLevel>}}`, loop continues. `Error(e)` →
write `TableStreamFrame{error: model::Error{code: e.code().to_string(),
message: e.message()}}` (add a `message(&self) -> String` accessor to
`RestrictedError` if one doesn't already exist from Task 5), then `return
Ok(())` — the stream ends here, same as today's "the loop exits" shape, just
now via an explicit error frame rather than only ever via disconnect.
`Err(())` (disconnect) still returns `Ok(())` exactly as today.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p crush-restricted-lang -- lib::tests`
Expected: PASS

- [ ] **Step 5: Commit**

---

### Task 8: Top-level response framing gains Log support; atomic case reuses `TableStreamFrame`

**Files:**
- Modify: `crush-restricted-lang/src/lib.rs:494-509`
  (`write_restricted_response_minimal`)
- Modify: `crush-restricted-lang/src/lib.rs:556-579`
  (`serialize_writer_minimal`)
- Test: `crush-restricted-lang/src/lib.rs`, `#[cfg(test)] mod tests`

**Interfaces:**
- Consumes: `model::Log`, `model::RestrictedCommandResponse`'s widened
  oneof (Task 2).
- Produces: `write_restricted_response_minimal(logs: &[model::Log], result:
  RestrictedResult<()>, destination: &mut dyn Write) -> RestrictedResult<()>`
  (signature grows a `logs` parameter — every existing call site, in
  `native-procs`/`native-threads`/`native-ping`'s own `run()` functions,
  needs updating to pass `&[]` if it has no pending logs yet, or a real
  queued list once Task 9 gives it one). `serialize_writer_minimal`'s own
  signature is unchanged (`result: RestrictedOutcome, destination: impl
  Write + Send + 'static) -> RestrictedResult<CompletionHandle>`) — only
  its `RestrictedOutcome::Scalar` branch's body changes.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn write_restricted_response_minimal_flushes_logs_before_the_outcome() {
    let logs = vec![model::Log { message: "careful".into(), level: model::LogLevel::Info as i32 }];
    let mut buf = Vec::new();
    write_restricted_response_minimal(&logs, Ok(()), &mut buf).unwrap();
    // decode buf as a sequence of RestrictedCommandResponse frames: assert
    // the first has `log` set to the given Log, and the second has `outcome:
    // Ok(true)`.
}

#[test]
fn scalar_outcome_is_written_as_a_table_stream_frame_sequence() {
    let mut buf = Vec::new();
    serialize_writer_minimal(RestrictedOutcome::Scalar(RestrictedValue::Integer(1)), &mut buf)
        .unwrap().join().unwrap();
    // decode buf as: StreamHeader{value: true}, then exactly one
    // TableStreamFrame whose `row` arm holds the serialized Integer(1).
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-restricted-lang -- lib::tests`
Expected: FAIL — `write_restricted_response_minimal`'s current signature
has no `logs` parameter; the scalar branch still writes a bare
`SerializedValue`, not a `TableStreamFrame`.

- [ ] **Step 3: Implement**

`write_restricted_response_minimal(logs, result, destination)`: for each
entry in `logs`, write a `RestrictedCommandResponse{log: entry.clone()}`
frame first, in order; then write the existing terminal
`Ok`/`Error`-outcome frame exactly as today, except building its `error`
arm as `model::Error{code: e.code().to_string(), message: e.message()}`
instead of the old bare string.

`serialize_writer_minimal`'s `RestrictedOutcome::Scalar(value)` branch:
keep writing `StreamHeader{value: true}` unchanged, then — instead of a
bare `SerializedValue` — write it wrapped as
`model::TableStreamFrame{body: Some(Row(SerializedValue{...}))}` (reusing
the exact same message type `write_table_stream` already uses for real
table rows, per the design's schema decision to treat an atomic value as "a
one-row response" rather than inventing a new wrapper message).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p crush-restricted-lang -- lib::tests`
Expected: PASS

- [ ] **Step 5: Fix every existing call site** of
  `write_restricted_response_minimal` (in `native-procs`/`native-threads`/
  `native-ping`'s own `run()` functions) to pass `&[]` for `logs` for now
  (Task 9 gives at least the hardening-failure path a real list).

- [ ] **Step 6: Run the whole crate's suite**

Run: `cargo test -p crush-restricted-lang`
Expected: all PASS.

- [ ] **Step 7: Commit**

---

### Task 9: `main()`'s hardening/identity-drop failures report through the new `Error` shape

**Files:**
- Modify: `native-procs/src/main.rs` (representative; mirror the identical
  change into `native-threads/src/main.rs` and `native-ping/src/main.rs` in
  the same task, since all three share the structure verbatim)
- Test: Rust unit test per binary, or one shared test if the three crates
  already share a test-support module — check first; otherwise add the
  same test to each binary's own test module.

**Interfaces:**
- Consumes: `write_restricted_response_minimal(&[], Err(error), stdout)`
  (Task 8).
- Produces: a small, directly-testable helper — extract the "build a
  `RestrictedError` for a hardening/identity-drop failure and write it"
  logic out of `main()`'s body into `fn report_hardening_failure(context:
  &str, error: RestrictedError, destination: &mut dyn Write) ->
  RestrictedResult<()>` (or similar — exact name is this task's own call;
  it exists so the behavior is unit-testable without invoking
  `process::exit`).

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn hardening_failure_is_written_as_a_structured_error_response() {
    let mut buf = Vec::new();
    report_hardening_failure("resource limits", RestrictedError::IoError("denied".into()), &mut buf).unwrap();
    // decode buf as a RestrictedCommandResponse whose `error` arm has
    // code: "IOError", message containing "denied".
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --manifest-path native-procs/Cargo.toml`
Expected: FAIL — `report_hardening_failure` doesn't exist; today's `main()`
only `eprintln!`s and exits, writing nothing to the wire at all.

- [ ] **Step 3: Implement**

In each of the three `main()`s: where `harden_resource_limits()`/
`drop_to_real_identity()` currently do `eprintln!("...: FATAL: ...") +
exit(1)` on `Err`, call the new helper to write a structured
`RestrictedCommandResponse{error: ...}` to stdout first, *then* keep the
existing `eprintln!`+`exit(1)` (stderr output stays for a human watching the
terminal directly; the wire response is new). No change to the fact that
these two paths remain unconditionally fatal — only to what gets written to
stdout before the process exits.

- [ ] **Step 4: Run test to verify it passes**, once per crate.

Run: `cargo test --manifest-path native-procs/Cargo.toml && cargo test
--manifest-path native-threads/Cargo.toml && cargo test --manifest-path
native-ping/Cargo.toml`
Expected: all PASS.

- [ ] **Step 5: Commit**

---

### Task 10: Shared `read_response_outcome` helper (Log→Warning, Error→lookup) for the top-level frame

**Files:**
- Modify: `crush-lang/src/serialization/mod.rs` (add new function; update
  `read_native_response`, L903-913, to use it)
- Test: same file, existing test module (check its current location/name
  first — serialization likely already has one)

**Interfaces:**
- Consumes: `model::NativeCommandResponse`'s widened oneof (Task 1),
  `Warning::new_with_level`/`LogLevel` (Task 3), `crush_error_type_from_code`
  (Task 4).
- Produces: `fn read_response_outcome(source: &mut dyn Read, global_state:
  &GlobalState, command: Option<String>, source_loc: Option<Source>) ->
  CrushResult<()>` — loops reading `NativeCommandResponse` frames; a `log`
  arm becomes a `global_state.printer().warning(Warning::new_with_level(...))`
  call (mapping `model::LogLevel` to the Task 3 `LogLevel`) and the loop
  continues; an `ok` arm returns `Ok(())`; an `error` arm returns
  `Err(crush_error_type_from_code(&e.code, e.message).into())` (wrap in
  `CrushError` the same way other constructors here already do — check
  `CrushError::from(CrushErrorType)`/whatever conversion already exists).
  `read_native_response`'s own signature grows the same `global_state`/
  `command`/`source_loc` parameters, calls `read_response_outcome` first,
  then (only on `Ok(())`) proceeds to `deserialize_reader` exactly as today.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn read_response_outcome_surfaces_logs_as_warnings_before_the_terminal_frame() {
    // Build a byte buffer: NativeCommandResponse{log: Log{"careful", Info}},
    // then NativeCommandResponse{ok: true}. Call read_response_outcome with
    // a GlobalState whose printer captures warnings. Assert exactly one
    // Warning was emitted with message "careful" and log_level Info, and
    // the function returned Ok(()).
}

#[test]
fn read_response_outcome_reconstructs_the_specific_error_code() {
    // Build: NativeCommandResponse{error: Error{code: "InvalidData", message: "bad"}}.
    // Assert read_response_outcome returns an Err whose CrushErrorType is
    // InvalidData("bad"), not a generic fallback.
}

#[test]
fn read_response_outcome_falls_back_to_external_for_an_unrecognized_code_over_real_bytes() {
    // Build and encode: NativeCommandResponse{error: Error{code: "SomeFutureVariant", message: "bad"}}
    // -- an actual proto-encoded frame, not a direct call to
    // crush_error_type_from_code -- and feed those bytes through
    // read_response_outcome. Assert it returns Err(External("SomeFutureVariant", "bad")),
    // confirming the fallback survives a real decode, not just the unit-level
    // lookup function tested in Task 4.
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-lang -- serialization`
Expected: FAIL — `read_response_outcome` doesn't exist yet.

- [ ] **Step 3: Implement** as described in Interfaces above. Update
  `read_native_response`'s own call sites (in `crush-lang/src/command/native.rs`,
  handled fully in Task 12) to pass the new parameters — note this task
  only changes the function signature and its direct unit tests; wiring
  real `GlobalState`/`command`/`source` from the actual call site is
  Task 12's job, so for now it's fine if `native.rs` doesn't compile until
  Task 12 lands (same combined-commit note as Task 6/7 if the workspace
  requires it to build at every commit).

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p crush-lang -- serialization`
Expected: PASS

- [ ] **Step 5: Commit**

---

### Task 11: `read_table_stream`/`read_binary_stream` decode `Log`/`Error`, set the error-seen flag

**Files:**
- Modify: `crush-lang/src/serialization/mod.rs:915-959` (`read_table_stream`)
- Modify: `crush-lang/src/serialization/mod.rs:961-989` (`read_binary_stream`)
- Test: same file, existing test module

**Interfaces:**
- Consumes: same as Task 10 (`Warning`/`LogLevel`/`crush_error_type_from_code`),
  plus `model::TableStreamFrame`/`BinaryStreamFrame`'s widened oneofs
  (Task 1).
- Produces: both functions' signatures grow the same `global_state`/
  `command`/`source_loc` parameters as `read_native_response` (Task 10).
  Each also takes (or returns, via an out-parameter/shared handle) an
  `Arc<AtomicBool>` — call it `saw_structured_error` — that the function's
  own background thread sets to `true` as the **very last thing it does**
  before returning, if and only if it decoded an `Error` frame (not on a
  clean EOF, not on a `log`-only ending). This flag is what Task 12/14's
  exit-status backstop reads, and it must be written after every other
  side effect that thread performs, per the design's ordering rule.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn read_table_stream_surfaces_mid_stream_log_as_warning_and_continues() {
    // Build: StreamHeader{table:...}, TableStreamFrame{row: ...},
    // TableStreamFrame{log: Log{"row 2 skipped", Warning}}, TableStreamFrame{row: ...}.
    // Assert the resulting TableInputStream yields both rows, and exactly
    // one Warning ("row 2 skipped") was emitted via the captured printer.
}

#[test]
fn read_table_stream_sets_the_error_seen_flag_only_on_an_error_frame() {
    // Build: StreamHeader{table:...}, TableStreamFrame{row:...}, then a clean EOF
    // (no error frame). Drain the stream fully, then assert the flag is still false.
    // Separately: same but ending in TableStreamFrame{error: Error{"InvalidData","bad"}} —
    // assert the flag becomes true, and the reconstructed error is InvalidData("bad").
}

#[test]
fn read_table_stream_surfaces_multiple_logs_in_order() {
    // Build: StreamHeader{table:...}, TableStreamFrame{log: Log{"first", Info}},
    // TableStreamFrame{row: ...}, TableStreamFrame{log: Log{"second", Warning}},
    // TableStreamFrame{log: Log{"third", Debug}}. Drain the stream, then assert
    // the captured printer received exactly three Warnings, with messages
    // "first", "second", "third" IN THAT ORDER and log levels Info/Warning/Debug
    // respectively -- the design explicitly calls for *multiple* logs, not just one,
    // and this is the test that actually exercises more than a single log frame.
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-lang -- serialization`
Expected: FAIL — new parameters/flag don't exist yet.

- [ ] **Step 3: Implement**

In both functions' background-thread bodies: a `log` frame → emit a
`Warning` via `global_state.printer().warning(...)` exactly as Task 10's
helper does, loop continues (no change to what gets sent into the
`TableInputStream`/`BinaryReader` itself — a log frame carries no row/chunk
data). An `error` frame → reconstruct via `crush_error_type_from_code`, set
`saw_structured_error.store(true, Ordering::SeqCst)` as the last statement
before the thread's closure returns `Err(...)`, replacing today's
unconditional `data_error(msg)`. A clean `Ok(None)` (EOF) → unchanged,
flag stays `false`.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p crush-lang -- serialization`
Expected: PASS

- [ ] **Step 5: Commit**

---

### Task 12: `NativeCommand::eval` — wire the new parameters through, add the exit-status backstop

**Files:**
- Modify: `crush-lang/src/command/native.rs` (around L305-451)
- Test: `tests/native_command_lib.rs` (the existing on-demand native-command
  integration test harness mentioned in CLAUDE.md) and/or a new `.crush`
  golden test under `tests/` if a fixture native command can be made to
  exercise this without needing a brand-new fixture crate — check what
  fixture infrastructure already exists before adding a new one.

**Interfaces:**
- Consumes: `read_native_response`'s new signature (Task 10),
  `read_table_stream`/`read_binary_stream`'s new signature and
  `saw_structured_error` flag (Task 11), `CrushErrorType::ExecutionError`
  (Task 4).
- Produces: no new public interface — this task wires existing pieces
  together inside `eval`'s own body.

- [ ] **Step 1: Write the failing test**

Using whatever fixture-command mechanism `tests/native_command_lib.rs`
already provides (check its existing tests for the pattern), add:

```rust
#[test]
fn a_native_command_that_exits_nonzero_without_responding_becomes_execution_error() {
    // Spawn a trivial fixture binary that does nothing but exit(7) immediately,
    // writing zero bytes to stdout. Assert the resulting CrushError is
    // ExecutionError("Unexpected exit status for command `<name>`"), not the
    // old generic "Native command exited without writing a response".
}

#[test]
fn a_native_command_whose_stream_ends_with_a_structured_error_keeps_that_error_even_on_nonzero_exit() {
    // Spawn a fixture that writes one row, then a TableStreamFrame{error:
    // Error{"InvalidData","boom"}}, then exits nonzero. Assert the resulting
    // CrushError is InvalidData("boom"), NOT ExecutionError — the specific
    // error wins over the exit code.
}

#[test]
fn a_log_from_a_real_invocation_attributes_to_the_calling_command_and_source() {
    // Invoke a real native command (e.g. $io.ping, or the fixture used above
    // extended to send_log one message) from a known call site in a test
    // script/fixture job, with a captured printer. Assert the resulting
    // Warning's command()/source() match the ORIGINAL invocation's own
    // command name and source location -- not None/empty -- confirming the
    // GlobalState/command/source values eval() threads into
    // read_native_response/read_table_stream (Task 10/11) actually come from
    // the real call site, not placeholders.
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test --test native_command_lib` (building whatever fixture
binaries these tests need, per CLAUDE.md's existing on-demand-build
pattern)
Expected: FAIL — no exit-status check exists yet; both cases currently
produce the old, generic `data_error` text (or, for the second case,
whatever today's race happens to produce).

- [ ] **Step 3: Implement**

Pass `context.global_state`, the command's own name (`Some("native-command-name".into())` — find how `eval` already knows its own command name for error-reporting elsewhere in this file, reuse that), and the invocation's own `Source` (same — reuse whatever `context` already carries) into `read_native_response`/`deserialize_reader` at the point `eval` currently calls them (around L380-389).

After `context.output.send(value)?` (L411) and `wait_for_native_child(...)?`
(L418): this is the atomic-response synchronous case. Determine, from
whether `read_native_response` already returned `Err` (it would have via
`?` before reaching this point — meaning if execution reaches this line
at all, no structured error was received *for an atomic response*), and the
child's exit status (available from whatever `wait_for_native_child`
already returns/exposes — check its real return type): if the exit status
is nonzero/signal-killed, return
`Err(CrushErrorType::ExecutionError(format!("Unexpected exit status for command `{name}`")).into())` — **even though a value was already sent downstream** via `context.output.send` a few lines earlier. This override is intentional per the design: a later nonzero exit means something went wrong even if a value was already delivered.

For the **streaming** case: the response value is a `TableInputStream`/
`BinaryReader`, and the real draining (and the `saw_structured_error` flag
from Task 11) happens on a background thread whose completion is only
observed via `input.with_producer(...)`'s own registered closure — find
that registration (inside `read_table_stream`/`read_binary_stream`) and
fold the *same* exit-status check into that closure, run after it joins the
reader thread: if `saw_structured_error` is `true`, keep whatever error
that thread already produced unchanged; otherwise, check exit status the
same way as the atomic case and override with `ExecutionError` if nonzero.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test --test native_command_lib`
Expected: PASS

- [ ] **Step 5: Commit**

---

### Task 13: `pup()` gains a top-level outcome frame

**Files:**
- Modify: `crush-lang/src/execute.rs` (the `pup()` function, ~L44-108)
- Test: `crush-lang/src/execute.rs`, existing test module (the one
  referenced in earlier design-doc research as already testing "the real
  pup protocol" via a `SharedBuf`-based fixture)

**Interfaces:**
- Consumes: `model::NativeCommandResponse`'s widened oneof (Task 1) — pup
  reuses this exact message type for its own new top-level frame, since pup
  runs inside the full `crush-lang` runtime (not the restricted crate) and
  the message already exists.
- Produces: `pup()`'s own observable wire output changes: on success, it
  now writes zero-or-more `NativeCommandResponse{log:...}` frames then
  `NativeCommandResponse{ok:true}` *before* writing the real result value
  (via the existing `serialize_writer` call); on failure, it writes the
  queued logs then `NativeCommandResponse{error: Error{code, message}}`
  instead of today's "write nothing, just return `Err`" behavior.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn pup_writes_a_top_level_error_frame_on_job_failure_before_producing_any_stream() {
    // Run pup() with a closure that fails immediately (e.g. `throw "boom"`),
    // capturing its stdout into a SharedBuf. Decode the first frame as
    // NativeCommandResponse and assert it's `error` with the right code/message
    // -- today this test would find literally nothing written.
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-lang -- execute`
Expected: FAIL — today `pup()` writes nothing on failure; decoding the
first frame as `NativeCommandResponse` fails outright (empty stream).

- [ ] **Step 3: Implement**

Wrap `pup()`'s existing job-running logic: on success, write
`NativeCommandResponse{ok:true}` to the destination before the existing
code that calls `serialize_writer(value, destination)`; on failure, build
`Error{code: e.type_name(), message: e.message()}` and write
`NativeCommandResponse{error: ...}` instead of the current bare `Err`
return (the function still returns `Err` afterward for the local process's
own exit-code purposes — writing the frame and returning `Err` are not
mutually exclusive). Logs: if `pup()`'s own job execution can itself emit
`Warning`s today (check whether the closure's own `GlobalState`/printer
already captures any), queue and flush them as `log` frames the same way
Task 8/9 do for the restricted protocol — if no such emission path exists
yet inside `pup()`, note that as a gap for a later task rather than
inventing new closure-side plumbing here; this task's scope is the
top-level outcome frame, not closure-internal logging.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p crush-lang -- execute`
Expected: PASS

- [ ] **Step 5: Commit**

---

### Task 14: `$users.me.do` and `$remote.exec` consume the new pup frame + backstop

**Files:**
- Modify: `src/builtins/users.rs` (`do`, ~L130-206)
- Modify: whichever file implements `$remote.exec` (locate via `grep -rn
  "remote.exec\|fn exec" src/builtins/` — not yet identified in this plan's
  own research; the implementer finds and confirms the exact path as the
  first step of this task)
- Test: existing `.crush` golden tests covering `$users.me.do`/`$remote.exec`
  (check `tests/` for existing ones to extend) plus any new ones needed

**Interfaces:**
- Consumes: `read_response_outcome` (Task 10), the exit-status-backstop
  pattern from Task 12 (same override rule: specific error wins; otherwise
  nonzero exit synthesizes `ExecutionError`), `pup()`'s new wire shape
  (Task 13).
- Produces: no new public interface — wires existing pieces into these two
  call sites.

- [ ] **Step 1: Write the failing test**

```crush
# tests/users_do_reports_structured_error.crush
try {
    $users.me.do { throw "boom" }
} catch { |$e|
    assert ($e.type_name == "Thrown")
}
```
(adjust to whatever `$users.me.do`'s real invocation syntax is — check an
existing `.crush` test for it — and to whatever the thrown error's actual
reconstructed type should be per Task 4's lookup table)

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo build && ./target/debug/crush tests/users_do_reports_structured_error.crush`
Expected: FAIL (today `$users.me.do` never inspects a structured error at
all — the failure surfaces, if at all, as whatever generic error today's
code happens to produce from a broken pipe/empty read).

- [ ] **Step 3: Implement**

In `users.rs`'s `"sudo:stdout"` thread body: call `read_response_outcome`
(Task 10) first — using `my_context`'s own `global_state`/command name/
source, already in scope in that closure per the earlier research — before
the existing `deserialize_reader` call, short-circuiting with its `Err` if
one comes back. Add the same exit-status-backstop check used in Task 12,
adapted to this file's own thread structure: the flag this needs is set by
whichever of `read_response_outcome`/`deserialize_reader`'s own downstream
reads (table/binary stream cases reuse Task 11's flag) observed a
structured error; the check itself runs after **both** the `"sudo:stdout"`
thread's own work is done **and** `child.wait()` (currently on the
`"sudo:stderr"` thread, L197) has resolved — these two threads need to
rendezvous (e.g. both `join()`ed by the thread that spawned them) before
the backstop decision is made, mirroring Task 12's own join-then-check
ordering rule exactly. Apply the identical change to `$remote.exec`'s own
implementation, reusing `read_response_outcome` rather than duplicating its
loop.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo build && ./target/debug/crush tests/users_do_reports_structured_error.crush`
Expected: PASS (exit code 0, no output needed per CLAUDE.md's own golden
test convention — no `.crush.output` file, since this only checks that the
`assert` didn't fail).

- [ ] **Step 5: Commit**

---

### Task 15: End-to-end regression sweep

**Files:**
- Create: `tests/native_command_mid_stream_warning.crush` (+ no `.crush.output`
  needed unless it checks specific printed content)
- Create: `tests/native_command_unresponsive_exit.crush` (or a Rust-level
  equivalent in `tests/native_command_lib.rs` if a clean process-exit
  scenario is awkward to express as a `.crush` script — follow whichever
  Task 12 already established)
- Modify: none (this task is test-only)

**Interfaces:**
- Consumes: everything from Tasks 1-14.

- [ ] **Step 1: Write a golden test exercising a real mid-stream `Log` from
  `native-procs`/`native-threads`/`native-ping`** (whichever is easiest to
  make deliberately skip one row — check if any already has a "best
  effort, skip and continue" branch from the earlier audit that could be
  pointed at a `send_log` call for this test, or add a minimal, clearly
  test-only one if not) and assert, via the existing `.crush` capability to
  observe printed warnings (check how other tests already assert on
  warning output, if any do), that the warning actually surfaced.

- [ ] **Step 2: Run it, confirm it currently fails** for the right reason
  (no such command-level support exists to point this test at, if Step 1's
  "check for an existing skip-and-continue branch" came up empty — in that
  case, treat this as validating Task 11's unit tests are sufficient and
  skip the golden test, noting why in the commit message, rather than
  inventing a fake skip branch purely for test purposes).

- [ ] **Step 3: Run the full test suite once** (not in parallel, per
  established project convention), on both macOS and the Linux
  `crush-setuid-validation` container used throughout this project's native-
  command work, confirming only the already-known pre-existing failures
  remain (the 2 macOS pty flakes; the container's own root-context/missing-
  locale environment gaps).

Run: `cargo build && cargo test`
Expected: all PASS except the known pre-existing failures.

- [ ] **Step 4: Regenerate `docs/builtins.html`** if any command's help text
  changed as a visible side effect of this work (check — likely none did,
  since this plan touches wire plumbing and internal error types, not
  signatures).

- [ ] **Step 5: Commit**
