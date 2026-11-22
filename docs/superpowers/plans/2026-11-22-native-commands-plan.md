# Native Commands (Phase 2) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let crush run commands implemented as separate executable binaries
("native commands"), resolvable and invocable in the same namespace as builtin
and interpreted commands, with a setuid-safe invocation path for privileged
helpers like a future `ping`/`procs`.

**Architecture:** A native command is a `<name>.exec` + `<name>.signature`
pair discovered by phase 1's module-directory walker. Crush parses
`.signature` into the same `Parameter` metadata an interpreted command's own
`|...|` line produces, binds a call's arguments against it by reusing
`Closure`'s existing argument binder (extracted into a free function), then
spawns `.exec` and exchanges a request/response pair over a small,
protobuf-schema'd wire protocol on its stdin/stdout. A dedicated hidden crush
CLI mode acts as a native command for testing, since the real target binaries
(`ping`, `procs`) don't exist yet and the protocol must be language-agnostic.

**Tech Stack:** Rust; `prost` (already used for pup) for the two new wire
messages; `serde_json` (already a dependency, used by `io/json.rs`) for
`.signature` parsing; `nix` (already a dependency) for `fexecve`/uid/fd
handling.

**Spec:** `docs/superpowers/specs/2026-11-22-native-commands-design.md` --
read both documents; this plan resolves every place that spec explicitly
left to the builder, plus a few places it understated (noted per-task below).

## Global Constraints

- Setuid restricted-deserialization allowlist: integer, float, bool,
  duration, time, string, file, glob, regex. Nothing else, ever, in that
  mode -- no containers, no closures, no streams.
- Setuid restricted-deserialization size cap: 1024 bytes, hard failure (not
  truncation) if exceeded.
- No recursion-depth limit anywhere in the restricted mode -- every allowed
  type is a scalar leaf, by construction.
- `can_block`/`might_block` for a native command is always `true`,
  unconditionally, never configurable via `.signature`.
- Output type is advisory only -- never runtime-validated against what a
  native command actually returns.
- `.signature`'s own ownership/writability must pass the identical check
  `.exec` does before a setuid-eligible command is trusted at all; if
  `.exec` passes and `.signature` doesn't, refuse to load the command.
- No new module directory -- reuse the existing two roots
  (`sys_conf_dir().join("crush/modules")`, `config_dir()?.join("modules")`)
  unchanged.
- No migration of `procs`/`ping` onto this mechanism in this phase -- that's
  explicitly out of scope.

## Review Focus

- A malformed or unsupported `.signature` (bad JSON, a value-type expression
  the codec doesn't recognize, a missing required field) must load-fail the
  same way phase 1's `warn_load_failure` already handles a broken `.crush`
  file -- warned once, command simply absent, never a panic. (Task 4, Task 11)
- A native command process that exits (crashes, `exec` fails, killed) without
  ever writing a `NativeCommandResponse` frame must surface as one ordinary,
  catchable `CrushResult::Err`, not a hang and not a raw I/O error leaking
  through. (Task 5)
- A setuid-detected native command must independently reject a disallowed
  argument type and an oversized (>1024 byte) payload, even when crush's own
  client-side binding already validated the call -- the check has to be real
  on the receiving side, not just advisory. (Task 6)
- Terminating the crush job that's running a native command must actually
  kill its child process -- no orphaned, possibly-privileged process left
  running after the job that spawned it is gone. (Task 11)
- A setuid-eligible `.exec` whose sibling `.signature` independently fails
  the ownership/writability check must refuse to load that command outright,
  never silently trust the signature or silently skip client-side
  validation. (Task 10)

---

### Task 1: Wire protocol messages in `crush.proto`

**Files:**
- Modify: `src/crush.proto`

**Interfaces:**
- Produces: `model::NativeCommandRequest { has_input: bool }`,
  `model::NativeCommandResponse { outcome: Option<model::native_command_response::Outcome> }`
  with `Outcome::Ok(bool)` / `Outcome::Error(String)` (prost's own generated
  names for a `oneof` field named `outcome` inside `NativeCommandResponse`,
  with variants `ok`/`error`) -- every later task that touches the wire
  protocol imports these from `crate::lang::serialization::model`.

- [ ] **Step 1: Add the two messages to `src/crush.proto`**

Append, verbatim from the spec (section 5):

```protobuf
message NativeCommandRequest {
  bool has_input = 1;
}

message NativeCommandResponse {
  oneof outcome {
    bool ok = 1;
    string error = 2;
  }
}
```

- [ ] **Step 2: Build and confirm the generated types exist**

Run: `cargo build`
Expected: builds clean; `src/lang/serialization/model.rs` (the generated
output `build.rs` writes, confirm its exact path by checking `build.rs`'s
own `OUT_DIR` usage if `model.rs` isn't where expected) now defines
`NativeCommandRequest`/`NativeCommandResponse`. Confirm with:
`grep -rn "struct NativeCommandRequest" target/debug/build/crush-*/out/ 2>/dev/null`
(path may vary; locate via `build.rs`'s own `prost_build` output directory).

- [ ] **Step 3: Commit**

```bash
git add src/crush.proto
git commit -m "feat: add NativeCommandRequest/NativeCommandResponse wire messages"
```

---

### Task 2: Extract `bind_arguments` as a shared, reusable binder

**Files:**
- Modify: `src/lang/command/closure.rs`
- Test: existing closure/argument-binding golden tests under `tests/` (no
  new file -- this task must not change behavior, only where the code lives)

**Interfaces:**
- Produces: `pub(crate) fn bind_arguments(signature_data: &[Parameter], closure_name: &AnyStr, source: &Source, arguments: Vec<Argument>, context: &mut EvalContext) -> CrushResult<()>` in `closure.rs` -- the exact body currently inside `ClosureType::Command`'s match arm of `push_arguments_to_env`, with `self`'s two field accesses (`signature_data`, and `self.name()` for `closure_name`) turned into plain parameters. Task 8 calls this directly for a `NativeCommand`.
- Consumes: nothing new -- this is a pure extraction of existing code.

- [ ] **Step 1: Run the existing suite to record a baseline**

Run: `cargo test`
Expected: whatever currently passes (497 unit tests, 291 system tests minus
the 2 known pre-existing failures, per the repo's own current state) --
record the exact pass count to compare against after the refactor.

- [ ] **Step 2: Extract the function**

In `push_arguments_to_env`'s `ClosureType::Command { signature_data, .. }`
arm, move the entire body into a new top-level `pub(crate) fn
bind_arguments(signature_data: &[Parameter], closure_name: &AnyStr, source:
&Source, mut arguments: Vec<Argument>, context: &mut EvalContext) ->
CrushResult<()>` (same file). Replace every `self.name()` reference inside
the moved body with the new `closure_name` parameter. The `Command` arm
becomes: `bind_arguments(signature_data, &self.name(), source, arguments,
context)`. The `Block` arm is untouched.

- [ ] **Step 3: Re-run the suite, confirm identical results**

Run: `cargo test`
Expected: the exact same pass/fail counts as Step 1 -- this is a refactor,
not a behavior change. Any difference means the extraction changed
something; fix before continuing.

- [ ] **Step 4: Commit**

```bash
git add src/lang/command/closure.rs
git commit -m "refactor: extract Closure's argument binder into a free function"
```

---

### Task 3: Value-type JSON codec

**Files:**
- Create: `src/lang/command/native_signature.rs`
- Modify: `src/lang/command/mod.rs` (add `mod native_signature; pub use native_signature::...;` as needed by later tasks)
- Test: unit tests in the same file (`#[cfg(test)] mod tests`)

**Interfaces:**
- Produces: `pub fn value_type_to_json(t: &ValueType) -> serde_json::Value` and `pub fn value_type_from_json(v: &serde_json::Value) -> CrushResult<ValueType>`, covering exactly the grammar the spec's "The signature file" section lists: bare JSON string for every scalar `ValueType` (spelled the same as that type's own `Display` output -- `string`/`integer`/`float`/`bool`/`duration`/`time`/`file`/`glob`/`regex`/`binary`/`any`/`empty`), `{"list": <value-type>}`, `{"dict": [<key-type>, <value-type>]}`, `{"table"|"table_input_stream"|"table_output_stream": [<column>...]}` where `<column>` is `{"name": string, "type": <value-type>, "description": string?}`, `{"one_of": [<value-type>...]}`.
- Consumes: `ValueType`, `ColumnType` (`src/lang/value/value_type.rs`, `src/lang/data/table.rs`) -- read both to get the exact variant names/constructors before writing the `from_json` match.

- [ ] **Step 1: Write the failing round-trip tests**

```rust
#[test]
fn scalar_types_round_trip() {
    for t in [ValueType::String, ValueType::Integer, ValueType::Float, ValueType::Bool,
              ValueType::Duration, ValueType::Time, ValueType::File, ValueType::Glob,
              ValueType::Regex, ValueType::Binary, ValueType::Any, ValueType::Empty] {
        let json = value_type_to_json(&t);
        assert_eq!(value_type_from_json(&json).unwrap(), t);
    }
}

#[test]
fn list_type_round_trips() {
    let t = ValueType::List(Box::new(ValueType::String));
    assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
}

#[test]
fn dict_type_round_trips() {
    let t = ValueType::Dict(Box::new(ValueType::String), Box::new(ValueType::Integer));
    assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
}

#[test]
fn table_input_stream_type_round_trips() {
    let t = ValueType::TableInputStream(vec![
        ColumnType::new("seq", ValueType::Integer, "sequence number"),
    ]);
    assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
}

#[test]
fn unsupported_type_is_a_crush_result_err_not_a_panic() {
    let bad = serde_json::json!({"unknown_shape": "x"});
    assert!(value_type_from_json(&bad).is_err());
}
```

(Check `ValueType`'s own derive -- confirm `PartialEq`/`Clone` are already
derived for the `assert_eq!` calls above to compile; if not, that's this
task's own problem to solve, not a later one's.)

- [ ] **Step 2: Run the tests, confirm they fail**

Run: `cargo test native_signature`
Expected: FAIL -- `value_type_to_json`/`value_type_from_json` not defined.

- [ ] **Step 3: Implement `value_type_to_json`/`value_type_from_json`**

Match on every `ValueType` variant the Global Constraints/spec list covers;
everything else (`Type`, `Scope`, `Command`, `Struct`, ...) returns a
`CrushResult::Err` from `value_type_from_json` (there's nothing to encode
*to* for those from this codec's own callers, so `value_type_to_json` need
only handle the listed variants -- `unreachable!()` or a debug assert for
anything else is fine, since nothing in this feature ever constructs one).

- [ ] **Step 4: Run the tests, confirm they pass**

Run: `cargo test native_signature`
Expected: PASS, all 5.

- [ ] **Step 5: Commit**

```bash
git add src/lang/command/native_signature.rs src/lang/command/mod.rs
git commit -m "feat: add a JSON codec for ValueType, for native command signatures"
```

---

### Task 4: Full `.signature` JSON parsing

**Files:**
- Modify: `src/lang/command/native_signature.rs`
- Test: unit tests in the same file

**Interfaces:**
- Produces: `pub struct NativeSignature { pub short_help: String, pub long_help: Vec<String>, pub output: OutputType, pub examples: Vec<String>, pub parameters: Vec<Parameter> }` and `pub fn parse_signature(json_text: &str) -> CrushResult<NativeSignature>`. Task 8/11 construct a `NativeCommand`'s own metadata directly from this.
- Consumes: Task 3's `value_type_to_json`/`value_type_from_json`; `Parameter`/`OutputType` (`src/lang/command/mod.rs`).

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn the_spec_s_own_ping_example_parses() {
    // Paste the exact JSON from the design doc's "A full worked example" section.
    let sig = parse_signature(PING_SIGNATURE_JSON).unwrap();
    assert_eq!(sig.short_help, "Sends ICMP echo requests to a host.");
    assert_eq!(sig.parameters.len(), 3);
    assert_eq!(sig.parameters[0].name.as_ref(), "host");
    assert!(!sig.parameters[0].named && !sig.parameters[0].unnamed);
    assert_eq!(sig.parameters[1].name.as_ref(), "count");
    assert_eq!(sig.parameters[1].default, Some(Value::from(4i128)));
    assert_eq!(sig.parameters[2].name.as_ref(), "interval");
    // "1s" parsed via crush's own duration-literal lexing, per the spec's
    // "What's left to the builder" note -- not a JSON number.
    assert_eq!(sig.parameters[2].default, Some(Value::from(Duration::seconds(1))));
}

#[test]
fn missing_short_help_is_rejected() {
    assert!(parse_signature(r#"{"parameters": []}"#).is_err());
}

#[test]
fn malformed_json_is_rejected_not_a_panic() {
    assert!(parse_signature("{not valid json").is_err());
}

#[test]
fn an_unparseable_default_literal_is_rejected() {
    let json = r#"{"short_help": "x", "parameters": [
        {"name": "d", "type": "duration", "default": "not-a-duration"}
    ]}"#;
    assert!(parse_signature(json).is_err());
}
```

- [ ] **Step 2: Run the tests, confirm they fail**

Run: `cargo test native_signature`
Expected: FAIL -- `NativeSignature`/`parse_signature` not defined.

- [ ] **Step 3: Implement `parse_signature`**

Parse with `serde_json::from_str::<serde_json::Value>` (already a
dependency), then walk the object by hand into `NativeSignature` (don't
`#[derive(Deserialize)]` directly onto `Parameter`/`OutputType` -- they're
crush's own internal types with fields like `Value`/`ValueType` that have no
existing `Deserialize` impl, and forcing one onto them for this one caller
is more coupling than it's worth; walking the parsed `serde_json::Value`
tree by hand, calling Task 3's codec for every `type` field, is simpler and
keeps the JSON shape entirely owned by this module). For a `default`/
`allowed` value: JSON string/number/bool map directly to the matching
`Value::String`/`Value::Integer`/`Value::Float`/`Value::Bool`; for a
parameter whose own declared `type` is `file`/`glob`/`regex`/`duration`/
`time`, a JSON string value instead goes through that *one type's own*
existing literal-parsing (grep for how the lexer/parser already turns a
`1s`/`*.txt`-shaped token into a real `Value` -- `src/lang/ast/lexer.rs` is
the place to look -- and call that directly, rather than writing a second,
parallel parser). `can_block` is never read even if present in the JSON --
there is no field for it, per the Global Constraints.

- [ ] **Step 4: Run the tests, confirm they pass**

Run: `cargo test native_signature`
Expected: PASS, all 4.

- [ ] **Step 5: Commit**

```bash
git add src/lang/command/native_signature.rs
git commit -m "feat: parse native command .signature files into NativeSignature"
```

---

### Task 5: Wire protocol serialization helpers

**Files:**
- Modify: `src/lang/serialization/mod.rs`
- Test: unit tests in the same file, writing to/reading from an in-memory `Vec<u8>`/`Cursor`

**Interfaces:**
- Produces:
  - `pub fn write_native_request(arguments: Value, input: Option<Value>, destination: &mut dyn Write) -> CrushResult<()>` -- writes a length-delimited `NativeCommandRequest { has_input: input.is_some() }`, then `arguments` via `serialize_writer_sync` (it's always a `Value::Struct`, never a stream), then, if `input` is `Some`, that value via `serialize_writer` (may be a stream).
  - `pub fn read_native_request(source: impl Read + Send + 'static, env: &Scope) -> CrushResult<(Value, Option<Value>)>` -- the receiving-side counterpart (used by Task 7's test fixture, and documented as what a real native command implementation does): reads the `NativeCommandRequest` frame, then the arguments struct via `deserialize_reader_sync`, then, if `has_input`, the input value via `deserialize_reader`.
  - `pub fn write_native_response(result: CrushResult<Value>, destination: &mut dyn Write) -> CrushResult<()>` -- on `Ok(v)`, writes `NativeCommandResponse { outcome: Some(Ok(true)) }` then `v` via `serialize_writer`; on `Err(e)`, writes `NativeCommandResponse { outcome: Some(Error(e.message())) }` and nothing further.
  - `pub fn read_native_response(mut source: impl Read + Send + 'static, env: &Scope) -> CrushResult<Value>` -- reads the `NativeCommandResponse` frame; on `error`, returns `command_error(message)` directly; on `ok`, reads the result value via `deserialize_reader` and returns it; on a clean EOF before even the response frame (child exited without writing anything), returns a `CrushResult::Err` with a message naming that (not a bare I/O error).
- Consumes: Task 1's `model::NativeCommandRequest`/`model::NativeCommandResponse`; existing `write_length_delimited`/`read_length_delimited`/`serialize_writer`/`serialize_writer_sync`/`deserialize_reader`/`deserialize_reader_sync`/`build_serialized_value` in this same file.

- [ ] **Step 1: Write the failing round-trip tests**

```rust
#[test]
fn a_request_with_no_input_round_trips() {
    let env = Scope::create_root();
    let args = Value::Struct(Struct::new(vec![("host", Value::from("example.com"))], None));
    let mut buf = Vec::new();
    write_native_request(args.clone(), None, &mut buf).unwrap();
    let (read_args, read_input) = read_native_request(Cursor::new(buf), &env).unwrap();
    assert_eq!(read_args, args);
    assert!(read_input.is_none());
}

#[test]
fn a_request_with_input_round_trips() {
    let env = Scope::create_root();
    let args = Value::Struct(Struct::new(vec![], None));
    let input = Value::from("piped in");
    let mut buf = Vec::new();
    write_native_request(args.clone(), Some(input.clone()), &mut buf).unwrap();
    let (_, read_input) = read_native_request(Cursor::new(buf), &env).unwrap();
    assert_eq!(read_input, Some(input));
}

#[test]
fn a_successful_response_round_trips() {
    let env = Scope::create_root();
    let mut buf = Vec::new();
    write_native_response(Ok(Value::from(42i128)), &mut buf).unwrap();
    assert_eq!(read_native_response(Cursor::new(buf), &env).unwrap(), Value::from(42i128));
}

#[test]
fn a_failure_response_becomes_a_crush_result_err() {
    let env = Scope::create_root();
    let mut buf = Vec::new();
    write_native_response(command_error("boom"), &mut buf).unwrap();
    let err = read_native_response(Cursor::new(buf), &env).unwrap_err();
    assert_eq!(err.message(), "boom");
}

#[test]
fn a_completely_empty_response_is_a_crush_result_err_not_a_panic() {
    let env = Scope::create_root();
    let err = read_native_response(Cursor::new(Vec::new()), &env).unwrap_err();
    assert!(err.message().len() > 0); // exact wording is this task's own call
}
```

- [ ] **Step 2: Run the tests, confirm they fail**

Run: `cargo test write_native_request` (and the sibling test names)
Expected: FAIL -- functions not defined.

- [ ] **Step 3: Implement the four functions**

Follow `write_pup_command`/`execute::pup`'s own existing shape in this same
file as the template for how a leading small message plus a following
value frame are written/read -- the only real difference is the message
*type* (`NativeCommandRequest`/`NativeCommandResponse` instead of a bare
marker byte) and, for the response, turning an `error` outcome directly
into `command_error(...)` instead of ever constructing a result `Value` for
that case.

- [ ] **Step 4: Run the tests, confirm they pass**

Run: `cargo test` (filtered to this module)
Expected: PASS, all 5.

- [ ] **Step 5: Commit**

```bash
git add src/lang/serialization/mod.rs
git commit -m "feat: add native-command wire protocol read/write helpers"
```

---

### Task 6: Restricted deserialization mode (setuid safety)

**Files:**
- Modify: `src/lang/serialization/mod.rs`
- Test: unit tests in the same file

**Interfaces:**
- Produces: `pub fn read_native_request_restricted(source: impl Read + Send + 'static, env: &Scope) -> CrushResult<(Value, Option<Value>)>` -- same contract as Task 5's `read_native_request`, but every value read (the arguments struct's own field values, and the input value if present) is checked against the Global Constraints' allowlist and the combined 1024-byte cap *as it's read*, failing immediately on the first violation rather than fully deserializing and checking after.
- Consumes: Task 5's frame-level helpers (`read_length_delimited`, etc.) -- this task likely needs a lower-level entry point into deserialization than `deserialize_reader_sync`/`deserialize_reader` expose today (those don't know about a type allowlist or a byte budget), so expect to add a size-tracking wrapper `Read` and a value-level type check alongside the existing deserialization walk, not just call the existing functions unchanged.

- [ ] **Step 1: Write the failing tests**

Note: Task 5's own functions ended up with corrected signatures, different
from what this plan originally specified (see the ledger's own Task 5
ruling) -- `write_native_request(arguments: Value, has_input: bool,
destination: &mut dyn Write)` no longer takes the input value itself; a
caller that wants to send one writes it *separately*, via a direct
`serialize_writer(input_value, owned_destination)` call afterward, exactly
like `src/builtins/users.rs`'s own `do` implementation does for
`write_pup_command`. The test code below is already written against that
corrected shape.

```rust
#[test]
fn allowed_scalar_types_pass_through() {
    let env = Scope::create_root();
    let args = Value::Struct(Struct::new(vec![
        ("n", Value::from(5i128)), ("s", Value::from("ok")),
    ], None));
    let mut buf = Vec::new();
    write_native_request(args.clone(), false, &mut buf).unwrap();
    let (read_args, _) = read_native_request_restricted(Cursor::new(buf), &env).unwrap();
    assert_eq!(read_args, args);
}

#[test]
fn a_list_argument_is_rejected() {
    let env = Scope::create_root();
    let args = Value::Struct(Struct::new(vec![
        ("l", List::new(ValueType::Integer, vec![Value::from(1i128)]).into()),
    ], None));
    let mut buf = Vec::new();
    write_native_request(args, false, &mut buf).unwrap();
    assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
}

#[test]
fn a_closure_argument_is_rejected() {
    // Construct any Value::Command (e.g. a trivial builtin lookup) and confirm
    // it's rejected the same way a list is.
}

#[test]
fn a_stream_input_is_rejected() {
    // A table_input_stream as the *input* value (not an argument field) must
    // also be rejected in restricted mode. Since write_native_request no
    // longer carries the input value itself, build this request the same
    // two-step way a real caller would: write_native_request(args, true,
    // &mut buf), then separately serialize_writer(the_stream_value, ...)
    // into the same buffer (see Task 5's own SharedBuf-style test helper for
    // writing two things into one in-memory buffer across an owned/borrowed
    // split), then confirm read_native_request_restricted rejects it once it
    // reaches the input value.
}

#[test]
fn a_payload_over_1024_bytes_is_rejected() {
    let env = Scope::create_root();
    let args = Value::Struct(Struct::new(vec![
        ("s", Value::from("x".repeat(2000))),
    ], None));
    let mut buf = Vec::new();
    write_native_request(args, false, &mut buf).unwrap();
    assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
}
```

- [ ] **Step 2: Run the tests, confirm they fail**

Run: `cargo test restricted`
Expected: FAIL -- function not defined (or the allow/reject tests fail
because nothing is restricted yet, once a naive pass-through stub exists --
either way, confirm an honest failure before implementing).

- [ ] **Step 3: Implement `read_native_request_restricted`**

A byte-counting `Read` wrapper around `source` that errors once more than
1024 bytes have been pulled through it; a value-level check, run on the
already-deserialized arguments struct and (if present) input value, that
walks only one level deep (every field of the struct, and the input value
itself) confirming each is one of the Global Constraints' allowed
`ValueType`s -- reject (don't just log) on the first one that isn't. No
recursion is needed into the check itself (nothing allowed can nest), but
the byte-counting wrapper still has to wrap the *entire* read (header
frames included), since the cap is on total bytes read for the restricted
values, not just the payload.

- [ ] **Step 4: Run the tests, confirm they pass**

Run: `cargo test restricted`
Expected: PASS, all 5.

- [ ] **Step 5: Commit**

```bash
git add src/lang/serialization/mod.rs
git commit -m "feat: add setuid-safe restricted deserialization for native command input"
```

---

### Task 7: Hidden CLI test-fixture mode

**Files:**
- Modify: `src/main.rs`, `src/lang/execute.rs`
- Test: covered by this task's own manual verification step; exercised for
  real by Task 12's golden tests

**Interfaces:**
- Produces: a new `Mode::NativeFixture(String)` (the string is the scenario
  name) parsed from a new `--native-test-fixture <scenario>` CLI flag
  (`src/main.rs`'s existing `parse_args`), dispatching to a new `pub fn
  native_fixture(scenario: &str, global_state: &GlobalState) -> CrushResult<()>`
  in `src/lang/execute.rs` that reads a request from stdin via Task 5's
  `read_native_request` (or Task 6's restricted variant, if `scenario` says
  so -- see below) and writes a response to stdout, picking behavior by
  `scenario`. Note Task 5's own `write_native_response(result, destination)`
  only ever writes the `NativeCommandResponse` header frame itself now (see
  the ledger's Task 5 ruling) -- for a scenario that responds `Ok` with a
  real value, call it with a `destination: &mut dyn Write` for the header,
  then separately call `serialize_writer(value, stdout_owned)?.join()?` for
  the actual result value, exactly like `write_native_request`'s own two-step
  shape on the request side.
  - `"echo"`: respond `Ok` with the arguments struct it was given, unchanged
    (or the input value, if one was sent, so both paths are exercisable).
  - `"fail"`: respond `Err(command_error("fixture failure"))`.
  - `"crash"`: exit the process immediately (`std::process::exit(1)`)
    *without* writing anything -- exercises Task 5's "empty response" path.
  - `"restricted-echo"`: same as `"echo"`, but reads the request via Task
    6's `read_native_request_restricted` instead of the plain one --
    exercises the setuid allowlist/size-cap end-to-end from a real spawned
    process, not just the in-memory unit tests Task 6 already has.

This exists *only* because the real target native commands (`ping`, `procs`)
don't exist yet and the protocol has to be exercised by something actually
spawned as a separate process for Task 9/12's own tests to be real
integration tests rather than in-memory-only unit tests. Not mentioned in
the design doc, which doesn't need to know crush's own test infrastructure;
this is this plan's own addition, following the same precedent
`grpc-service/` (a standalone test-only binary for `test_grpc`) already sets
for "a separate process a test needs to talk to", except implemented as a
hidden mode of the same `crush` binary instead of a new workspace crate,
since this needs to call back into `crush`'s own non-published internals
directly rather than linking against it as a library.

- [ ] **Step 1: Add the CLI flag and dispatch**

Mirror `--pup`'s own existing handling in `parse_args`/the mode `match` in
`main.rs` exactly, swapping in `--native-test-fixture <scenario>` /
`Mode::NativeFixture(scenario)` / a call to
`execute::native_fixture(&scenario, &global_state)`.

- [ ] **Step 2: Implement `execute::native_fixture`**

As described in Interfaces above.

- [ ] **Step 3: Manually verify each scenario**

Run: `cargo build && echo -n "" | ./target/debug/crush --native-test-fixture fail`
Expected: exits nonzero; stdout contains one length-delimited
`NativeCommandResponse` frame with `error: "fixture failure"` (eyeball with
`xxd`/`protoc --decode` if available, or just confirm the exit code and
move on -- Task 12's own golden tests are the real verification of this
wire format end-to-end).

- [ ] **Step 4: Commit**

```bash
git add src/main.rs src/lang/execute.rs
git commit -m "feat: add a hidden native-command test-fixture CLI mode"
```

---

### Task 8: `NativeCommand` struct and `CrushCommand` metadata

**Files:**
- Create: `src/lang/command/native.rs`
- Modify: `src/lang/command/mod.rs` (add `mod native;`, re-export as needed, add a `<dyn CrushCommand>::native_command(...)` constructor alongside the existing `closure_command`/`closure_block`)
- Test: unit tests in `native.rs`

**Interfaces:**
- Produces:
  - `pub fn bind_native_arguments(signature_data: &[Parameter], name: &AnyStr, source: &Source, arguments: Vec<Argument>, parent_scope: &Scope, global_state: &GlobalState) -> CrushResult<Value>` -- the binding logic, independently testable with no `CommandContext`/`JobHandle` needed at all: builds an `EvalContext::new(parent_scope.create_child(parent_scope, ScopeType::Block), global_state.clone(), None)` (a plain child scope is enough here -- no `ScopeType::Command` bookkeeping is needed since nothing reads it back for a native command the way `Closure::eval_inner` does for stack traces), calls Task 2's `bind_arguments(signature_data, name, source, arguments, &mut eval_context)` against it, then reads every one of `signature_data`'s own parameter names back out of `eval_context.env` via `Scope::get` and assembles them into one `Value::Struct(Struct::new(..., None))`.
  - `pub struct NativeCommand { name: AnyStr, signature_data: Vec<Parameter>, signature_string: String, short_help: String, long_help: String, output: OutputType, exec_path: PathBuf }` implementing `CrushCommand` (`name`, `might_block` -- always `true`, `completion_data`, `output_type` -- returns `self.output`'s declared type directly, `definition` -- `None` (no crush-syntax definition to show, unlike a closure), `kind` -- a new `"native"` string, distinct from `"builtin"`/the existing closure default, `serialize` -- not supported in this phase; return a `CrushResult::Err` rather than panicking, since nothing yet needs to ship a `NativeCommand` value across a pup boundary) and a constructor `pub fn native_command(name: AnyStr, signature: NativeSignature, exec_path: PathBuf) -> NativeCommand`. `eval(&self, context: CommandContext)` calls `bind_native_arguments(&self.signature_data, &self.name, &context.source, context.arguments, &context.scope, &context.global_state)` to produce the bound struct, but stops there in this task -- return a fixed `CrushResult::Err("native command execution not yet implemented")` after binding succeeds, rather than spawning anything (Task 11 replaces that one line; it already has a real `CommandContext` to work with by then, from real dispatch, so it never needs to hand-build one).
- Consumes: Task 2's `bind_arguments`; Task 4's `NativeSignature`; `Argument::unnamed`/`Argument::new` (`src/lang/argument.rs`) to build test call sites; `EvalContext::new` (`src/lang/state/contexts.rs`) directly, not `Closure`'s own `EvalContext::from(&CommandContext)` convenience, since this function intentionally has no `CommandContext` to build one from.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn binding_produces_a_struct_with_the_bound_fields() {
    let root = Scope::create_root();
    let global_state = test_global_state();
    let sig = parse_signature(r#"{"short_help": "t", "parameters": [
        {"name": "x", "type": "integer"},
        {"name": "y", "type": "string", "default": "hi"}
    ]}"#).unwrap();
    let source = Source::new(SourceType::Input, Arc::from(""));
    let args = vec![Argument::unnamed(Value::from(5i128), &source)];
    let result = bind_native_arguments(
        &sig.parameters, &AnyStr::from("t"), &source, args, &root, &global_state,
    ).unwrap();
    match result {
        Value::Struct(s) => {
            assert_eq!(s.get("x"), Some(Value::from(5i128)));
            assert_eq!(s.get("y"), Some(Value::from("hi")));
        }
        other => panic!("expected a struct, got {:?}", other.value_type()),
    }
}

#[test]
fn a_missing_required_argument_is_rejected() {
    let root = Scope::create_root();
    let global_state = test_global_state();
    let sig = parse_signature(r#"{"short_help": "t", "parameters": [
        {"name": "x", "type": "integer"}
    ]}"#).unwrap();
    let source = Source::new(SourceType::Input, Arc::from(""));
    assert!(bind_native_arguments(&sig.parameters, &AnyStr::from("t"), &source, vec![], &root, &global_state).is_err());
}
```

- [ ] **Step 2: Run the tests, confirm they fail**

Run: `cargo test bind_native_arguments`
Expected: FAIL -- function not defined.

- [ ] **Step 3: Implement `bind_native_arguments`, then `NativeCommand`/`native_command`**

As described in Interfaces.

- [ ] **Step 4: Run the tests, confirm they pass**

Run: `cargo test bind_native_arguments`
Expected: PASS, both.

- [ ] **Step 5: Commit**

```bash
git add src/lang/command/native.rs src/lang/command/mod.rs
git commit -m "feat: add NativeCommand with shared argument binding (eval stubbed)"
```

---

### Task 9: Process invocation -- TOCTOU-safe exec, FD hygiene, setuid hardening

**Files:**
- Create: `src/lang/command/native_exec.rs`
- Modify: `src/lang/command/mod.rs` (add `mod native_exec;`)
- Test: unit tests in `native_exec.rs`, run only on the current platform
  (`#[cfg(unix)]` or narrower as needed); golden tests deferred to Task 12
  since they need Task 10's full wiring

**Interfaces:**
- Produces:
  - `pub struct VerifiedExec { file: std::fs::File, is_setuid_eligible: bool }` and `pub fn verify_exec_file(path: &Path) -> CrushResult<VerifiedExec>` -- opens `path`, `fstat`s the open descriptor, walks up the directory tree checking root-ownership/non-group-world-writability at every level (Global Constraints), and reports whether this specific file is setuid-eligible (owned by root, not group/world-writable, *and* its own file mode has the setuid bit set) without yet spawning anything.
  - `pub fn spawn_native_command(verified: VerifiedExec, context: &CommandContext) -> CrushResult<(std::process::ChildStdin, std::process::ChildStdout, Receiver<CrushResult<()>>)>` -- performs the actual TOCTOU-safe exec (via the verified file descriptor, platform-appropriate mechanism below) with every file descriptor except stdin/stdout/stderr closed first; if `verified.is_setuid_eligible`, additionally execs with the fixed environment allowlist, a fixed working directory, and rlimits applied. Returns the child's own stdin/stdout pipes plus a receiver that reports the child's eventual exit (Task 10 wires this into job control).
- Consumes: `nix::unistd::fexecve` (Linux/the other `cfg`-gated targets `nix` 0.32 already lists) and, for macOS specifically, plain `execve` against a `/dev/fd/<fd>` path (verify this is actually TOCTOU-safe and available on the macOS versions this project targets as part of this task, not assumed -- `nix`'s own `fexecve` doesn't cover macOS, confirmed directly against the vendored `nix-0.32.0` source's own `cfg` attributes).

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn a_root_owned_non_writable_file_with_setuid_bit_is_eligible() {
    // Build a temp file owned by the current test process (not actually root --
    // use judgment on how to exercise the "would be eligible if root-owned" branch
    // without requiring the test suite to run as root; e.g. test the permission-bit
    // logic and the ownership logic as two separately callable, separately testable
    // pieces, only combining them in verify_exec_file itself).
}

#[test]
fn a_world_writable_directory_in_the_path_disqualifies_setuid_eligibility() {
    // tempdir with 0o777 permissions somewhere on the path -> is_setuid_eligible == false
    // even if the file itself looks otherwise eligible.
}

#[test]
fn verify_exec_file_on_a_missing_path_is_a_crush_result_err() {
    assert!(verify_exec_file(Path::new("/does/not/exist")).is_err());
}
```

- [ ] **Step 2: Run the tests, confirm they fail**

Run: `cargo test native_exec`
Expected: FAIL -- functions not defined.

- [ ] **Step 3: Implement `verify_exec_file`**

Use `nix::sys::stat::fstat`/`nix::unistd::Uid::effective()` (or the plain
`libc`/`std::fs::Metadata` equivalents already reachable through existing
dependencies) on the open file, then walk `path.ancestors()` up to (and
including) the relevant module root, `stat`-ing each directory the same
way. Keep the ownership/permission check itself as a small, separately
testable, `pub(crate)` function (`pub(crate) fn
is_root_owned_and_not_group_world_writable(meta: &Metadata) -> bool`) so
Step 1's tests can exercise the logic without needing an actual root-owned
fixture file, and so Task 10 can reuse the exact same check for its own,
cheaper discovery-time pre-check on `.signature` (see that task).

- [ ] **Step 4: Implement `spawn_native_command`**

Close all FDs except 0/1/2 (`nix::unistd::close_range` if available in the
vendored `nix` version, otherwise iterate `/proc/self/fd` on Linux and
`F_MAXFD`-style enumeration or a fixed reasonable upper bound on macOS --
confirm which is actually available before picking). Build `argv`/`envp`
(the fixed allowlist on the setuid path, the caller's own inherited
environment otherwise -- Global Constraints). Exec via `fexecve` on the
targets that have it; on macOS, `execve("/dev/fd/<fd>", ...)` after
confirming (this task's own research step) that this is genuinely
TOCTUO-safe there. If setuid-eligible, `chdir` to a fixed directory and
apply rlimits (`nix::sys::resource::setrlimit`) before the exec call, not
after.

- [ ] **Step 5: Run the tests, confirm they pass**

Run: `cargo test native_exec`
Expected: PASS, all 3 (plus whatever the ownership-check sub-function's own
tests from Step 3 add).

- [ ] **Step 6: Commit**

```bash
git add src/lang/command/native_exec.rs src/lang/command/mod.rs
git commit -m "feat: add TOCTOU-safe native command exec with setuid hardening"
```

---

### Task 10: Module discovery for `.exec`/`.signature` pairs

Ordered before wiring up real process invocation (next task) specifically
so that task gets a real, script-invokable command to test against, rather
than needing to fabricate one by hand -- `$some.command` resolving and
reaching `NativeCommand::eval` (Task 8's still-stubbed version) is this
task's own, fully testable deliverable; the stub's `"not yet implemented"`
error is expected and correct here, not a sign of a bug.

**Files:**
- Modify: `src/lang/modules.rs`
- Create: `tests/fixtures/xdg_config_native/crush/modules/net/ping.exec`
  (any executable file -- content doesn't matter yet, since nothing spawns
  it in this task; a one-line `#!/bin/sh` script is fine), `tests/fixtures/xdg_config_native/crush/modules/net/ping.signature`
  (the spec's own worked example, verbatim, from "A full worked example")
- Create: `tests/native_command_is_discovered.crush` + `tests/fixtures/native_command_is_discovered_inner.crush`

**Interfaces:**
- Produces: a third `ModuleEntry` case, e.g. `ModuleEntry::Native { exec: PathBuf, signature: PathBuf }`, discovered by `discover()` alongside the existing `.crush` handling -- group a `.exec` and its same-stem `.signature` found in one `fs::read_dir` pass; an unpaired `.exec` or `.signature` (the other half missing) is treated as a load failure for that stem via the existing `warn_load_failure` path, not inserted into the tree at all. Every existing `insert_entry` collision rule (same-kind -> later wins; mixed-kind, now including `Native` vs `Command` vs `Namespace` in any combination -> ambiguous, dropped, warned) extends to cover this third case.
- Consumes: Task 4's `parse_signature`, Task 8's `native_command` constructor (still using its stubbed `eval`), Task 9's `is_root_owned_and_not_group_world_writable` (for the `.signature` trust pre-check in Step 4 below -- the *only* piece of Task 9 this task needs; everything else about Task 9 -- the TOCTOU-safe open-fd exec itself -- stays deferred to invocation time, in Task 11).

This task's `.signature` trust check runs at discovery/parse time (cheap,
done once, like the signature's own content is already cached once parsed
-- phase 1's existing lazy-loading precedent), *not* re-verified on every
later invocation the way `.exec`'s own TOCTOU-safe check must be (Task 9,
re-run fresh every call specifically because re-checking matters there and
doesn't here): the Global Constraint this enforces is about `.signature`
misleading crush's own *client-side binding*, a lower-severity risk the
spec itself says is *not* about the setuid binary's own safety (that's
independently guaranteed by its own restricted-deserialization check,
Task 6, regardless of this). Re-deriving it fresh per call would be
needless TOCTOU-grade paranoia applied to a risk that was never that kind
of risk in the first place.

- [ ] **Step 1: Write the failing unit tests**

Extend the existing `#[cfg(test)] mod tests` in `modules.rs` with the
`Native` variant's own collision cases, mirroring the existing `Command`
tests exactly (same names, swapped-in `ModuleEntry::Native` fixtures):
`merging_two_native_commands_of_the_same_name_takes_the_later_one`,
`a_native_command_colliding_with_a_namespace_is_dropped_with_a_warning`,
`a_native_command_colliding_with_a_crush_command_is_dropped_with_a_warning`.
Plus one for the `.signature` trust pre-check: build a temp `.exec` file
with the setuid bit set (`std::fs::set_permissions`, no real root needed
just to set the *bit* on a file you own) and a sibling `.signature` that's
group-writable; confirm `load_native_command_file` on that pair returns an
`Err` (the command refuses to load), not a `NativeCommand` that silently
trusts the tampered signature.

- [ ] **Step 2: Write the failing golden test**

`tests/fixtures/native_command_is_discovered_inner.crush`: `help
$net.ping` (confirm its output contains the signature's own `short_help`
text, "Sends ICMP echo requests to a host."); then `try { $net.ping
"x" } catch { |$e| echo $e.message }` (confirm the caught message is
exactly `"native command execution not yet implemented"`, proving
dispatch *reached* `NativeCommand::eval` rather than failing to resolve
the name at all). `tests/native_command_is_discovered.crush` wraps it the
same way `tests/module_autoload.crush` wraps its own inner script (nested
process, `$XDG_CONFIG_HOME` pointed at `tests/fixtures/xdg_config_native`).

- [ ] **Step 3: Run both, confirm they fail**

Run: `cargo test modules::` and `cargo test --test system -- test_native_command_is_discovered`
Expected: FAIL -- `ModuleEntry::Native` doesn't exist yet.

- [ ] **Step 4: Extend `ModuleEntry`/`insert_entry`/`discover`/`load_command_file`-sibling**

Add the `Native` variant; extend `insert_entry`'s match to handle every
`(existing, new)` pairing now possible (9 combinations across 3 variants --
same-kind rules as already documented, any cross-kind pairing is the
ambiguous case); in `discover`, group `.exec`/`.signature` by stem within
one directory listing (a `HashMap<String, (Option<PathBuf>, Option<PathBuf>)>`
scratch structure while scanning, resolved into `ModuleEntry::Native` or a
load-failure warning once both halves are known or the listing ends);
write a new `load_native_command_file`-equivalent (parallel to the existing
`load_command_file`) that reads+parses `.signature` (Task 4), checks
whether `.exec`'s own file mode has the setuid bit set (a plain
`std::fs::metadata` call -- not yet the TOCTOU-safe open-fd dance, which
stays deferred to Task 11/Task 9's own invocation-time `verify_exec_file`),
and *if so*, requires `.signature` to pass
`is_root_owned_and_not_group_world_writable` too (Task 9's helper),
refusing to load the whole command (a load failure, via the same
`warn_load_failure` path) if it doesn't. Otherwise builds the
`NativeCommand` (Task 8) with `.exec`'s own path as its `exec_path`.

- [ ] **Step 5: Run both, confirm they pass**

Run: `cargo test modules::` (including every pre-existing phase 1 test,
unregressed) and `cargo test --test system -- test_native_command_is_discovered`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
git add src/lang/modules.rs tests/native_command_is_discovered.crush tests/fixtures/native_command_is_discovered_inner.crush tests/fixtures/xdg_config_native/
git commit -m "feat: discover .exec/.signature native command pairs in module directories"
```

---

### Task 11: Wire `NativeCommand::eval` end-to-end, with job control

**Files:**
- Modify: `src/lang/command/native.rs`
- Modify: `tests/fixtures/xdg_config_native/crush/modules/net/ping.exec`
  (replace the placeholder from Task 10 with a real `#!/bin/sh` wrapper
  invoking `$CRUSH_BIN --native-test-fixture echo`, where `$CRUSH_BIN` is
  substituted for the real path at test-fixture-creation time the same way
  other fixtures reference it)
- Create: `tests/native_command_echo_round_trip.crush` + `.crush.output`,
  `tests/native_command_terminate_kills_child.crush`

**Interfaces:**
- Consumes: Task 5's `write_native_request`/`read_native_response`, Task 9's
  `verify_exec_file`/`spawn_native_command`, Task 8's `bind_native_arguments`.
- Produces: `NativeCommand::eval`'s real implementation, replacing Task 8's
  stub. Also a small, local wait/control thread (*not* a reuse of `cmd.rs`'s
  own `wait_for_child_inner` -- that function's own terminal-handoff/
  SIGSTOP-SIGCONT-pause machinery exists because `cmd` may hand the real
  controlling terminal to its child; a native command never touches the
  real terminal at all, it only talks the wire protocol over pipes, so none
  of that applies here). The piece that *is* reused is the pattern, not the
  code: a dedicated thread owns the child and reports exit via a channel
  (mirroring `spawn_child_wait`'s own shape), raced via `crossbeam::select!`
  against a `StreamControlMessage` receiver registered through
  `context.next_command_handle().register(Arc::from(ChannelBasedController::
  new(...)))` -- the same registration call `job.rs`'s own `wait_for_stream`
  already uses (see `src/lang/job.rs`). On `Terminate`, send `SIGKILL` to
  the child's pid and return `terminate()`; `Pause`/`Resume` map to
  `SIGSTOP`/`SIGCONT` the same way `cmd.rs` does for its own child, minus
  the terminal bookkeeping.

- [ ] **Step 1: Write the failing golden test**

`tests/native_command_echo_round_trip.crush`, via the now-real `$net.ping`
(nested process, same `$XDG_CONFIG_HOME` fixture Task 10 set up, now with
a real `.exec`): `echo $($net.ping "example.com")` and confirm the output
is the bound arguments struct the `echo` fixture scenario sends back
(exact shape depends on `ping.signature`'s own declared parameters -- the
`.crush.output` file records whatever that actually renders as, confirmed
by running it, not predicted up front).

- [ ] **Step 2: Run it, confirm it fails**

Run: `cargo test --test system -- test_native_command_echo_round_trip`
Expected: FAIL -- still hits Task 8's `"not yet implemented"` stub.

- [ ] **Step 3: Implement the real `NativeCommand::eval`**

Bind arguments (`bind_native_arguments`) -> `verify_exec_file` +
`spawn_native_command` (Task 9) -> on the child's stdin: `write_native_request(
arguments, context.input.is_pipeline(), &mut stdin)` (Task 5's own corrected,
header-only signature -- see the ledger's Task 5 ruling), then, if
`context.input.is_pipeline()`, separately `serialize_writer(context.input.recv()?,
stdin)?.join()?` for the actual input value (the two-step split Task 5 ended
up with, mirroring `users.rs`'s own `do` implementation exactly) -> close
stdin to signal EOF -> spawn the wait/control thread described above -> read
the response via `read_native_response` (crush's
own calling side always uses the ordinary, unrestricted reader here --
Task 6's restricted variant is for the *native command's own* receiving
side, never crush's, since output is never restricted per the Global
Constraints) -> forward the result to `context.output`.

- [ ] **Step 4: Run the test, confirm it passes**

Run: `cargo test --test system -- test_native_command_echo_round_trip`
Expected: PASS.

- [ ] **Step 5: Write and run the termination golden test**

`tests/native_command_terminate_kills_child.crush`, modeled directly on
the existing `tests/cmd_respects_job_control.crush`'s own structure
(background a job invoking the fixture's own `"sleep"` scenario -- add
that scenario to Task 7's fixture now, since it's only needed starting
here; it should block indefinitely, e.g. reading from its own stdin
without ever getting EOF, until killed -- then `terminate` the job and
confirm via `$host.procs` that the spawned child's own pid is actually
gone, not just that the crush job's own status says `Terminated`). This
is the Review Focus item this task owns.

- [ ] **Step 6: Run it, confirm it passes**

Run: `cargo test --test system -- test_native_command_terminate_kills_child`
Expected: PASS.

- [ ] **Step 7: Commit**

```bash
git add src/lang/command/native.rs tests/fixtures/xdg_config_native/crush/modules/net/ping.exec tests/native_command_echo_round_trip.crush tests/native_command_echo_round_trip.crush.output tests/native_command_terminate_kills_child.crush
git commit -m "feat: wire NativeCommand::eval to spawn and talk to a real process"
```

---

### Task 12: End-to-end golden tests for the remaining spec scenarios

**Files:**
- Create: `tests/native_command_full_signature_round_trip.crush` + `.crush.output`
- Create: `tests/native_command_failure_is_catchable.crush`
- Create: `tests/native_command_setuid_restriction_rejects_disallowed_input.crush`
  (this one specifically doesn't go through a real setuid `.exec` on disk --
  there's no portable, CI-safe way to `chmod +4000` a test fixture without
  real root, and Task 9's own ownership-check tests already established the
  pattern of testing that logic without one -- instead, this test invokes
  Task 7's `restricted-echo` fixture scenario directly, piping it a request
  built with a disallowed argument type by hand (not through `NativeCommand`
  dispatch, which never even reaches the setuid-restricted path for a
  non-setuid fixture binary), confirming the *scenario process itself*
  rejects it -- proving Task 6's restricted reader is correctly wired into a
  real spawned process, which Task 6's own in-memory unit tests alone don't)

**Interfaces:**
- Consumes: everything from Tasks 1-11; reuses `tests/fixtures/xdg_config_native/`
  from Task 10/11, adding the `fail` fixture scenario to `ping.exec`'s own
  wrapper script where a test needs it (a one-line addition to the existing
  `#!/bin/sh` wrapper, dispatching on an argument the way Task 7's fixture
  mode already dispatches on `scenario`).

- [ ] **Step 1: Write the failing tests**

- `native_command_full_signature_round_trip.crush`: confirm `help
  $net.ping`'s full output (not just the one line Task 10's own discovery
  test already checked) matches the declared long help and parameter list
  from the spec's own worked example.
- `native_command_failure_is_catchable.crush`: invoke `$net.ping` pointed
  at the `fail` fixture scenario inside `try { ... } catch { |$e| echo
  $e.message }`, confirm the message is exactly `"fixture failure"` and
  that the script doesn't abort.
- `native_command_setuid_restriction_rejects_disallowed_input.crush`: as
  described above.

- [ ] **Step 2: Run them, confirm they fail**

Run: `cargo test --test system -- native_command`
Expected: FAIL (whatever's missing/wrong at this point).

- [ ] **Step 3: Fix whatever the failures reveal**

Any gap found here is a bug in Tasks 1-11's own implementation, not new
scope -- fix at the source (systematic-debugging, not a patch bolted onto
the test).

- [ ] **Step 4: Run them, confirm they pass**

Run: `cargo test --test system -- native_command`
Expected: PASS, every native-command test from this task and every prior
one.

- [ ] **Step 5: Commit**

```bash
git add tests/
git commit -m "test: add end-to-end golden coverage for native commands"
```

---

### Task 13: Final verification and documentation

**Files:**
- Modify: `docs/builtins.html` (regenerate if anything user-visible changed
  -- likely not, since no *builtin* signatures changed, but confirm rather
  than assume)
- Modify: `docs/language_reference.md` (add a short section on native
  commands, pointing at the design doc's own worked example, if the project
  owner wants user-facing docs before this ships -- confirm with them first
  given the design doc's own "What's left to the builder" note that the
  exact wording for `default`-is-always-a-literal wasn't settled)

- [ ] **Step 1: Run the full suite**

Run: `cargo build && cargo test`
Expected: every unit test and system test passes except the 2 known
pre-existing, unrelated failures already present before this phase began.

- [ ] **Step 2: Regenerate `docs/builtins.html`, diff it**

Run: `./target/debug/crush generate_docs.crush > /tmp/builtins_check.html && diff docs/builtins.html /tmp/builtins_check.html`
Expected: likely empty (no builtin signatures changed) -- confirm, don't
assume; if non-empty for an unexpected reason, investigate before
committing either way.

- [ ] **Step 3: Commit**

```bash
git add docs/builtins.html docs/language_reference.md
git commit -m "docs: regenerate builtins.html; document native commands"
```

## Self-Review Notes

- **Spec coverage:** every numbered section of the design doc (1 file
  layout/discovery, 2 signature file, 3 worked example, 4 shared argument
  binding, 5 wire protocol, 6 child process lifecycle, 7 security model, 8
  directory/trust model) maps to a task above (10, 3-4, 4's own test
  fixture, 2/8, 1/5/6, 11, 6/9, 9/10). Every Global Constraint and every
  Review Focus item traces to the task noted next to it.
- **Deviation from the spec worth flagging explicitly:** the design doc
  says child-process lifecycle is "reuse, don't redesign" `cmd.rs`'s own
  job-control wiring. Task 11 reuses the *pattern* (a dedicated wait thread
  racing a control channel) but not the *code* -- `cmd.rs`'s own
  `wait_for_child_inner` is built around real-terminal handoff
  (`tcsetpgrp`/`SIGSTOP`/`SIGCONT` tied to foreground/background and `fg`),
  which doesn't apply to a native command that never touches the real
  terminal. Reusing that function unchanged would be wrong, not simpler;
  Task 11 says so and builds the smaller, applicable subset instead.
- **Test fixture infrastructure** (Task 7) isn't in the design doc at all
  -- it's this plan's own addition, necessary because the design doc
  describes a protocol for binaries that don't exist yet (`ping`, `procs`
  are explicitly out of scope for this phase), and golden-testing the
  protocol and `NativeCommand` dispatch end-to-end needs *something* real
  to spawn.
