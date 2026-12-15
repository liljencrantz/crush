# Native Command Helpers Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let native commands declare a never-setuid helper binary that answers
dynamic-output and completion requests over pup, then move `$dns.query` and
`$dns.query_reverse` into a `native-dns` crate that uses it, dropping
`trust-dns-client` from crush.

**Architecture:** A new `crush-lang/src/helper/` module holds the wire codec, a
helper-side `serve` loop, an ID-multiplexed `HelperClient`, and a `HelperPool` (one per
validation pass, plus one process-wide session pool in the interactive shell).
`CrushCommand` gains two default methods that `NativeCommand` overrides to ask its
helper; validation, highlighting and completion call those instead of the raw
function pointers.

**Tech Stack:** Rust (edition 2024), crush-lang's pup serialization
(`crush-lang/src/serialization/mod.rs`), reedline, POSIX sh (`scripts/install.sh`).

**Spec:** `docs/superpowers/specs/2026-12-15-native-command-helpers-design.md`

## Global Constraints

- A helper is never run setuid/setgid; crush refuses one with either bit, or one that is group/world writable.
- If the command's `.exec` is setuid, its helper must be root-owned and not group/world writable.
- No new proto messages: requests are pup values; replies are `id` value, `NativeCommandResponse` outcome frame, then (after `ok`) one value via `serialize_writer_sync`.
- `Log` frames in a reply are a protocol error.
- Timeouts: output request from validation 2 s; complete request 0.5 s. Kill after 3 consecutive timeouts; a helper killed twice is not restarted for the rest of that pool's life.
- Only plain data is sent as `known: "value"`: scalars, and lists/dicts/structs/tables of plain data, and `type` values. Everything else is sent as `known: "type"`.
- Helper trouble never fails a script check or blocks typing; it falls back to the signature's static `output` / normal completion.
- Outside a validation pass and outside highlighting/completion, crush never starts a helper.
- The ~25 builtin `DynamicOutputFn`s keep their current signature and code.
- Handover is a commit to local master; never push.

## Review Focus

1. A helper that hangs while the user types: highlighting must return immediately, every keystroke. (Test in Task 9, on the pool.)
2. A script with many invocations of a command whose helper always hangs: total added delay is bounded (3 timeouts, kill, restart, 3 more, kill, then disabled). (Test in Task 6.)
3. A helper that writes garbage, writes before the handshake, or exits mid-reply: the client marks it dead and every pending request falls back. (Test in Task 5.)
4. A signature naming a helper file that's missing, not executable, or unsafe: the command still loads, without its helper, with one warning. (Test in Task 2.)
5. Two commands naming the same helper file run one process, not two. (Test in Task 6.)

---

### Task 1: Signature keys

**Files:**
- Modify: `crush-lang/src/command/native_signature.rs` (`NativeSignature`, `parse_signature`, module doc comment)

**Interfaces:**
- Produces: `NativeSignature { ..., pub helper: Option<String>, pub dynamic_output: bool, pub custom_completion: bool }`

- [ ] **Step 1: Write failing unit tests** in the module's `tests`:
  - `helper_keys_are_parsed`: `{"short_help":"x","parameters":[],"helper":"dns.helper","dynamic_output":true,"custom_completion":true}` parses to `helper == Some("dns.helper")`, both flags true.
  - `helper_keys_default_off`: a signature without them gives `None`/`false`/`false`.
  - `a_flag_without_a_helper_is_rejected`: `"dynamic_output": true` with no `helper` is `Err`; same for `custom_completion`.
  - `a_helper_without_a_flag_is_rejected`: `helper` with neither flag is `Err`.
  - `a_helper_with_a_path_separator_is_rejected`: `"helper": "../x"` and `"a/b"` are `Err`; so are `""`, `"."`, `".."`.
- [ ] **Step 2: Run** `cargo test -p crush-lang native_signature` — new tests fail to compile.
- [ ] **Step 3: Implement** the three fields and checks in `parse_signature`; non-bool flag values and a non-string `helper` are `data_error`s. Document the keys in the module doc comment.
- [ ] **Step 4: Run** `cargo test -p crush-lang native_signature` — all pass.
- [ ] **Step 5: Commit** `feat: native signatures can declare a helper`.

### Task 2: Discovering and checking a helper

**Files:**
- Create: `crush-lang/src/helper/mod.rs` (module root; `pub mod` declarations as later tasks add files)
- Modify: `crush-lang/src/lib.rs` (`pub mod helper;`)
- Modify: `crush-lang/src/modules.rs` (`load_native_command_file`)
- Modify: `crush-lang/src/command/native.rs` (`NativeCommand` field), `crush-lang/src/command/mod.rs` (`<dyn CrushCommand>::native_command` gains the parameter)

**Interfaces:**
- Produces, in `crush-lang/src/helper/mod.rs`:
  `#[derive(Clone, Debug)] pub struct HelperSpec { pub path: PathBuf, pub dynamic_output: bool, pub custom_completion: bool }` (`path` canonicalized).
- Produces: `NativeCommand::native_command(name, signature, exec_path, path, helper: Option<HelperSpec>)` and `pub fn helper(&self) -> Option<&HelperSpec>` on `NativeCommand`.
- Produces, in `crush-lang/src/helper/mod.rs`: `pub fn check_helper_file(helper: &Path, exec_is_setuid: bool) -> CrushResult<PathBuf>` returning the canonical path.

- [ ] **Step 1: Write failing unit tests** in `modules.rs`'s tests (reuse `scratch_dir`/`set_mode`):
  - `a_native_command_with_a_helper_records_it`: `.exec`, `.signature` naming `x.helper`, and an executable `x.helper` → the loaded command's `helper()` is `Some` with the canonical path and both flags as declared.
  - `a_missing_helper_loads_the_command_without_it`: same but no helper file → command loads, `helper()` is `None`, one warning (assert via the global state printer's captured output, as other warning tests in this file do).
  - `a_setuid_helper_is_refused` (`chmod 4755`) and `a_world_writable_helper_is_refused` (`chmod 777`) → command loads without helper, warning.
  - `check_helper_file` unit test: setuid exec + helper not owned by root → `Err` (run only when not root, like the existing setuid tests).
- [ ] **Step 2: Run** `cargo test -p crush-lang modules` — fail.
- [ ] **Step 3: Implement** `check_helper_file` (uses `has_setuid_bit`/`is_root_owned_and_not_group_world_writable` from `native_exec.rs`; also refuses setgid, group/world-writable, non-executable, non-regular file), and wire it into `load_native_command_file`: helper path is `signature.parent().join(name)`; on `Err`, warn (same style as `warn_load_failure`) and load without helper.
- [ ] **Step 4: Run** `cargo test -p crush-lang modules` — pass.
- [ ] **Step 5: Commit** `feat: discover and check native command helpers`.

### Task 3: Wire codec

**Files:**
- Create: `crush-lang/src/helper/protocol.rs`

**Interfaces:**
- Produces:
  ```rust
  pub enum Knowledge { Value(Value), Type(ValueType), Unknown }
  pub struct HelperArgument { pub name: Option<String>, pub knowledge: Knowledge }
  pub enum PipeInput { None, Unknown, Type(ValueType) }
  pub enum HelperRequestKind {
      Output { input: PipeInput, receiver: Option<HelperArgument> },
      Complete { parameter: Option<String>, prefix: String },
  }
  pub struct HelperRequest { pub id: u64, pub command: String, pub arguments: Vec<HelperArgument>, pub kind: HelperRequestKind }
  impl HelperRequest {
      pub fn to_value(&self) -> Value;                    // the struct the spec defines
      pub fn from_value(v: Value) -> CrushResult<HelperRequest>;
      pub fn key(&self) -> Vec<u8>;                       // pup bytes of to_value() with id = 0
  }
  pub fn is_plain_data(v: &Value) -> bool;
  pub fn helper_argument(arg: &ValidationArgument) -> HelperArgument;   // applies is_plain_data
  pub fn pipe_input(p: &PipeInputType) -> PipeInput;
  pub fn write_reply(dest: &mut dyn Write, id: u64, reply: CrushResult<Value>) -> CrushResult<()>;
  pub fn read_reply(src: &mut dyn Read, env: &Scope) -> CrushResult<(u64, CrushResult<Value>)>;
  pub enum OutputAnswer { Type(ValueType), Fallback }
  pub fn output_answer(v: Value) -> CrushResult<OutputAnswer>;          // Type -> Type, Empty -> Fallback, else Err
  pub struct Candidate { pub value: Value, pub description: Option<String> }
  pub fn complete_answer(v: Value) -> CrushResult<Option<Vec<Candidate>>>; // Empty -> None, list of {value, description} -> Some
  ```
  Field names and string values on the wire are exactly the spec's: `id`, `kind` (`"output"`/`"complete"`), `command`, `arguments`, `input` (`{known, type}`, `known` in `"none"`/`"unknown"`/`"type"`), `receiver`, `parameter`, `prefix`; argument struct `{name, known, value, type}` with `known` in `"value"`/`"type"`/`"unknown"`, unused fields `$empty`.

- [ ] **Step 1: Write failing unit tests**:
  - `requests_round_trip`: an `Output` and a `Complete` request survive `to_value` → `from_value` (compare field by field).
  - `request_struct_uses_the_spec_field_names`: `to_value()` of an output request is a struct whose `kind` is `"output"` and whose first argument struct has `known == "value"`.
  - `closures_and_scopes_are_sent_as_types`: `helper_argument` of a `ValidationArgument` holding `Value::Scope`/a closure gives `Knowledge::Type(_)`; a `Value::List` of integers gives `Knowledge::Value(_)`; a list containing a scope gives `Knowledge::Type(_)`.
  - `replies_round_trip`: `write_reply` of `(7, Ok(Value::Type(ValueType::Integer)))` and `(8, Err(command_error("bad")))` into one buffer, then two `read_reply` calls give `(7, Ok(Type(Integer)))` and `(8, Err(e))` with `e.message() == "bad"`.
  - `a_log_frame_in_a_reply_is_a_protocol_error`: id value then a `write_response_log` frame → `read_reply` is outer `Err`.
  - `garbage_is_a_protocol_error`: random bytes → outer `Err`, no panic.
  - `answers_are_interpreted`: `output_answer(Value::Empty)` is `Fallback`; `output_answer(Value::from("x"))` is `Err`; `complete_answer` of a list of two `{value, description}` structs gives two candidates.
- [ ] **Step 2: Run** `cargo test -p crush-lang helper::protocol` — fail.
- [ ] **Step 3: Implement.** `read_reply` reads the id with `deserialize_reader_sync`, then the outcome frame strictly (a new private reader beside `read_response_outcome` that rejects `Log`), then the value with `deserialize_reader_sync` only after `ok`.
- [ ] **Step 4: Run** `cargo test -p crush-lang helper::protocol` — pass.
- [ ] **Step 5: Commit** `feat: helper wire codec`.

### Task 4: Helper-side serve loop

**Files:**
- Create: `crush-lang/src/helper/serve.rs`

**Interfaces:**
- Produces:
  ```rust
  pub struct Responder { .. }                     // Send; owns the request id and a shared, locked writer
  impl Responder { pub fn reply(self, reply: CrushResult<Value>); }
  pub fn serve_on(read: impl Read + Send + 'static, write: impl Write + Send + 'static,
                  handler: impl Fn(HelperRequest, Responder) + Send + Sync + 'static) -> CrushResult<()>;
  pub fn serve(handler: impl Fn(HelperRequest) -> CrushResult<Value> + Send + Sync + 'static) -> CrushResult<()>;
  ```
  `serve_on` runs `negotiate_as_responder`, then loops `deserialize_reader_sync` + `HelperRequest::from_value` until end of input, returning `Ok(())` at EOF. `serve` is `serve_on(stdin, stdout, …)` replying synchronously.

- [ ] **Step 1: Write failing unit test** `serve_answers_requests_out_of_order` over a `UnixStream::pair()`: the test side runs `negotiate_as_initiator`, writes requests 1 and 2; a handler that holds request 1's `Responder` until request 2 has been replied; `read_reply` gives id 2 first, then 1. Also `serve_returns_at_end_of_input`.
- [ ] **Step 2: Run** `cargo test -p crush-lang helper::serve` — fail.
- [ ] **Step 3: Implement.** Each `Responder::reply` takes the writer lock and calls `write_reply` + flush, so a reply's frames are never interleaved.
- [ ] **Step 4: Run** — pass.
- [ ] **Step 5: Commit** `feat: helper-side serve loop`.

### Task 5: Client

**Files:**
- Create: `crush-lang/src/helper/client.rs`
- Modify: `crush-lang/src/command/native_exec.rs` (extract the process-spawning half of `spawn_native_command` into `pub fn spawn_verified(verified: VerifiedExec, stderr: Stdio) -> CrushResult<std::process::Child>`; `spawn_native_command` calls it)

**Interfaces:**
- Consumes: Task 3 codec, Task 4 `serve_on` (tests only).
- Produces:
  ```rust
  pub const OUTPUT_TIMEOUT: Duration;          // 2 s
  pub const COMPLETE_TIMEOUT: Duration;        // 500 ms
  pub const MAX_CONSECUTIVE_TIMEOUTS: usize;   // 3
  pub enum HelperOutcome { Reply(CrushResult<Value>), TimedOut, Failed }
  pub struct PendingReply { .. }
  impl PendingReply { pub fn wait(&self, timeout: Duration) -> HelperOutcome; pub fn try_get(&self) -> Option<HelperOutcome>; }
  pub struct HelperClient { .. }
  impl HelperClient {
      pub fn start(path: &Path) -> CrushResult<Arc<HelperClient>>;      // verify_exec_file + spawn_verified + handshake + reader thread
      pub fn from_streams(write: Box<dyn Write + Send>, read: Box<dyn Read + Send>, child: Option<Child>) -> CrushResult<Arc<HelperClient>>;
      pub fn send(&self, command: &str, arguments: Vec<HelperArgument>, kind: HelperRequestKind) -> PendingReply;
      pub fn send_with_hook(&self, command: &str, arguments: Vec<HelperArgument>, kind: HelperRequestKind, on_reply: Box<dyn FnOnce() + Send>) -> PendingReply;
      pub fn is_dead(&self) -> bool;
      pub fn shutdown(&self);                  // close stdin, wait up to 500 ms, then kill
  }
  ```
  A `wait` that times out counts towards `MAX_CONSECUTIVE_TIMEOUTS`; any reply resets the count; reaching it kills the helper. Death (EOF, read error, malformed reply, write error, kill) fails every pending request with `Failed` and makes later `send`s return an already-`Failed` `PendingReply`. Replies for unknown ids are dropped. Helper stderr is passed through (`Stdio::inherit()`).

- [ ] **Step 1: Write failing unit tests** using `from_streams` against `serve_on` on a background thread over `UnixStream::pair()`:
  - `replies_reach_their_own_requests_out_of_order`.
  - `a_slow_reply_times_out_and_is_dropped_later`: handler sleeps 300 ms; `wait(50 ms)` is `TimedOut`; a later request still gets its own reply.
  - `three_timeouts_in_a_row_kill_the_helper`: then `is_dead()` and a new `send` is `Failed`.
  - `garbage_kills_the_helper`: the fake helper writes random bytes after the handshake → pending request `Failed`, `is_dead()`.
  - `eof_fails_pending_requests`.
  - `send_with_hook_calls_the_hook_on_reply`.
- [ ] **Step 2: Run** `cargo test -p crush-lang helper::client` — fail.
- [ ] **Step 3: Implement**, plus the `spawn_verified` extraction (no behaviour change for native commands; existing native tests must still pass).
- [ ] **Step 4: Run** `cargo test -p crush-lang helper::client` and `cargo build && cargo test --test system -- host procs threads journal fault` — pass.
- [ ] **Step 5: Commit** `feat: ID-multiplexed helper client`.

### Task 6: Pools

**Files:**
- Create: `crush-lang/src/helper/pool.rs`

**Interfaces:**
- Consumes: Task 5.
- Produces:
  ```rust
  pub const MAX_KILLS: usize; // 2
  pub struct HelperPool { .. }
  impl HelperPool {
      pub fn new() -> HelperPool;
      pub fn with_starter(starter: Box<dyn Fn(&Path) -> CrushResult<Arc<HelperClient>> + Send + Sync>) -> HelperPool; // tests
      pub fn running(&self, path: &Path) -> Option<Arc<HelperClient>>;      // never starts one
      pub fn get_or_start(&self, path: &Path) -> Option<Arc<HelperClient>>; // None if disabled or start failed (warns once)
      pub fn start_in_background(&self, path: &Path);
      pub fn shutdown_all(&self);
  }
  impl Drop for HelperPool { /* shutdown_all */ }
  pub fn enable_session_helpers();
  pub fn session_pool() -> Option<&'static HelperPool>;   // Some only after enable_session_helpers()
  pub fn set_redraw_hook(hook: Box<dyn Fn() + Send + Sync>);
  pub fn request_redraw();
  pub enum HelperAccess<'a> { Validation(&'a HelperPool), RunningOnly, Highlight }
  impl HelperAccess<'_> { pub fn client(&self, path: &Path) -> Option<Arc<HelperClient>>; }
  ```
  `HelperAccess::client`: `Validation(pass)` → `session_pool().running(path)` else `pass.get_or_start(path)`; `RunningOnly` → `session_pool().running(path)`; `Highlight` → `session_pool().running(path)`, and if none, `session_pool().start_in_background(path)` and `None`. A dead client found in the pool is replaced on the next `get_or_start` and counts as a kill; after `MAX_KILLS` kills that path is disabled for the pool's life, with one warning.

  The session pool also holds the highlight cache: `pub fn highlight_lookup(&self, path: &Path, request: &HelperRequest) -> Option<CrushResult<Value>>` returns the latest reply received for a request with the same `HelperRequest::key()`, and otherwise sends it (once per key) with `send_with_hook(.., request_redraw)`. Only the most recent key per (path, command) is kept; older keys' replies are dropped.

- [ ] **Step 1: Write failing unit tests** (starter returns `from_streams` clients wired to in-thread `serve_on` fakes):
  - `one_process_per_path`: two `get_or_start` calls with the same path start once.
  - `running_never_starts`.
  - `a_helper_killed_twice_is_disabled`: a fake that always hangs; 3 timed-out waits kill it, `get_or_start` restarts, 3 more kill it, then `get_or_start` is `None` without calling the starter.
  - `dropping_the_pool_shuts_helpers_down`: the fake's `serve_on` returns (EOF) after the pool is dropped.
  - `highlight_lookup_returns_the_latest_reply_for_the_same_key` and `a_reply_for_an_older_key_is_dropped`.
- [ ] **Step 2: Run** `cargo test -p crush-lang helper::pool` — fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — pass.
- [ ] **Step 5: Commit** `feat: helper pools for validation passes and the interactive session`.

### Task 7: Test fixture command with a helper

**Files:**
- Create: `native-helper-fixture/Cargo.toml` (no `[package.metadata.native-command]`, like `native-fault`; depends on `crush-lang`), `native-helper-fixture/shape.signature`, `native-helper-fixture/src/main.rs` (the command), `native-helper-fixture/src/bin/native-helper-fixture-helper.rs` (the helper)
- Modify: root `Cargo.toml` (workspace member), `tests/system.rs` (build `-p native-helper-fixture`; write `test/shape.exec` → `$NATIVE_HELPER_FIXTURE_BIN`, `test/shape.signature`, and `test/shape.helper` → `$NATIVE_HELPER_FIXTURE_HELPER_BIN` in the private XDG dir; add `"$test.shape"` to the needs-XDG check)

**Interfaces:**
- Produces: `$test.shape mode=<string>` with static output a one-column table stream `value: string`, `"helper": "shape.helper"`, `dynamic_output` and `custom_completion` true. The command itself emits one row `value="ok"`. The helper, for `output` requests, switches on the known value of `mode`: `"integer"` → `Type(Integer)`; `"reject"` → `Err("mode reject was rejected")`; `"empty"` or anything else → `$empty`; `"crash"` → `std::process::exit(1)`; `"hang"` → never reply; `"garbage"` → write `b"garbage"` to stdout. For `complete` requests on `mode` it replies the seven mode names as candidates.

- [ ] **Step 1:** Write the crate (the helper uses `serve_on`/`Responder` so `"hang"` can simply drop nothing and never reply).
- [ ] **Step 2: Run** `cargo build -p native-helper-fixture` — builds.
- [ ] **Step 3: Write** `tests/native_helper_fixture_runs.crush`: `$test.shape mode="empty" | materialize` has one row whose `value == "ok"`.
- [ ] **Step 4: Run** `touch tests/system.rs && cargo test --test system native_helper_fixture` — pass.
- [ ] **Step 5: Commit** `test: native command fixture with a helper`.

### Task 8: Dynamic output through helpers in validation

**Files:**
- Modify: `crush-lang/src/command/mod.rs` (trait method + forwarding in every wrapper that forwards `dynamic_output()`, e.g. around line 885)
- Modify: `crush-lang/src/command/native.rs` (override)
- Modify: `crush-lang/src/validate/mod.rs` (`ValidationContext` gains `helpers: HelperPool`, created in `validate()`, dropped at its end), `crush-lang/src/validate/checks.rs` (`compute_pipe_inputs` and `job_output_type` take `access: &HelperAccess`)
- Modify: `crush-lang/src/command/closure.rs` callers of `job_output_type_in_scope` (pass `HelperAccess::RunningOnly`)
- Test: `tests/native_helper_dynamic_output_checked.crush` (+ `.crush.status` = `2`), `tests/native_helper_rejects_at_check_time.crush` (+ `.crush.status`), `tests/native_helper_failures_fall_back.crush`

**Interfaces:**
- Produces on `CrushCommand`:
  ```rust
  fn dynamic_output_with(&self, access: &HelperAccess, receiver: Option<ArgumentValue>,
                         pipe_input: PipeInputType, arguments: &[ValidationArgument]) -> Option<CrushResult<OutputType>> {
      self.dynamic_output().map(|f| f(receiver, pipe_input, arguments))
  }
  ```
  `NativeCommand`: `None` unless its helper declares `dynamic_output`. Otherwise get a client via `access.client(..)`; no client → `Some(Ok(static output))`. For `HelperAccess::Highlight` use `session_pool().highlight_lookup(..)` instead of waiting (Task 9 relies on this branch; implement it here returning the static output when there's no cached reply). Otherwise `send` + `wait(OUTPUT_TIMEOUT)`: `Reply(Ok(v))` → `output_answer` (`Type(t)` → `Known(t)`, `Fallback` or malformed → static); `Reply(Err(e))` → `Some(Err(e))`; `TimedOut`/`Failed` → static.

- [ ] **Step 1: Write failing golden tests**:
  - `native_helper_dynamic_output_checked.crush`: `echo "before"` then `$test.shape mode="integer" | sort`; no `.crush.output`; `.crush.status` `2` (copy the shape of `tests/validate_closure_literal_return_type_checked.crush`).
  - `native_helper_rejects_at_check_time.crush`: `echo "before"` then `$test.shape mode="reject"`; status `2`.
  - `native_helper_failures_fall_back.crush`: for each of `"crash"`, `"hang"`, `"garbage"`, `"empty"`: `$test.shape mode=<m> | sort` runs and has one row (status 0). Each in its own statement so one validation pass sees all four.
- [ ] **Step 2: Run** `touch tests/system.rs && cargo build && cargo test --test system native_helper` — the first two fail (status 0).
- [ ] **Step 3: Implement** the trait method, forwarding, override, and thread `HelperAccess::Validation(&ctx.helpers)` to every `compute_pipe_inputs`/`job_output_type` call made during a pass; `job_output_type_in_scope` uses `RunningOnly`. `highlight.rs` keeps calling `dynamic_output()` until Task 9.
- [ ] **Step 4: Write a unit test** `running_only_never_starts_a_helper` in `native.rs`: a `NativeCommand` whose helper path points at a script that creates a marker file; `dynamic_output_with(&HelperAccess::RunningOnly, ..)` returns the static output and the marker file doesn't exist.
- [ ] **Step 5: Run** `cargo test -p crush-lang && cargo build && cargo test` — new tests pass; only the 3 known failures remain (`test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated`, `test_pty_users_do_job_control`, `test_users_do_pause_resume`).
- [ ] **Step 6: Commit** `feat: validation asks native command helpers for output types`.

### Task 9: Highlighting

**Files:**
- Modify: `crush-lang/src/util/highlight.rs` (`finalize_command` calls `dynamic_output_with(&HelperAccess::Highlight, ..)`)
- Modify: `crush-interactive/src/lib.rs` (`run`: call `enable_session_helpers()`; `set_redraw_hook` with something that makes reedline repaint — e.g. through the existing `external_printer` sender; if no clean repaint exists, register no hook)

**Interfaces:**
- Consumes: Task 6 `highlight_lookup`, `set_redraw_hook`; Task 8 `dynamic_output_with`.

- [ ] **Step 1: Write failing unit test** in `pool.rs` (on a local `HelperPool::with_starter`, never the process-wide session pool, which unit tests share): `highlight_lookup_never_waits_for_a_helper` — with a fake that never replies, 20 `highlight_lookup` calls with changing requests each return `None` in under 10 ms (assert with `Instant`). No test may call `enable_session_helpers()`.
- [ ] **Step 2: Run** `cargo test -p crush-lang helper::pool` — fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** — pass. Then check by hand: install `native-helper-fixture` into a scratch XDG dir, run `cargo run`, type `$test.shape mode="reject"` and confirm it turns red without another keystroke (or on the next one, if no hook was registered). Report which.
- [ ] **Step 5: Commit** `feat: highlighting asks session helpers without blocking`.

### Task 10: Completion

**Files:**
- Modify: `crush-lang/src/command/mod.rs` (trait method + forwarding), `crush-lang/src/command/native.rs` (override)
- Modify: `crush-lang/src/completion/mod.rs` (`complete_partial_argument`; generalise `complete_argument_values` into `complete_candidate_values(candidates: &[Candidate], parse_result, cursor, res)` used for both `allowed` values and helper candidates, covering unquoted and quoted string prefixes and carrying descriptions)

**Interfaces:**
- Produces on `CrushCommand`:
  `fn custom_completions(&self, parameter: Option<&str>, prefix: &str, arguments: &[ValidationArgument]) -> Option<Vec<Candidate>> { None }`
- `NativeCommand`: `None` unless its helper declares `custom_completion`; client from `session_pool()?.get_or_start(..)`; `send` + `wait(COMPLETE_TIMEOUT)`; `Reply(Ok(v))` → `complete_answer(v)` (malformed → `None`); anything else → `None`.
- In `complete_partial_argument`: when the command is `CompletionCommand::Known` and `custom_completions` returns `Some(c)`, render `c` with `complete_candidate_values` and skip `allowed`-value and file candidates for this word; named-argument-name candidates are still added. Build `arguments` from `parse_result.previous_arguments` (a literal value → `ArgumentValue::Value`, anything else → `Unknown`).

- [ ] **Step 1: Write failing unit tests** in `completion/mod.rs`: `candidate_values_complete_a_quoted_prefix` (`"M` + candidates `MX`, `NS` → one completion `X" `), `candidate_values_complete_an_unquoted_prefix`, `candidate_descriptions_are_kept`.
- [ ] **Step 2: Run** `cargo test -p crush-lang completion` — fail.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p crush-lang` — pass. Check by hand in `cargo run` that `$test.shape mode="<Tab>` offers the fixture's seven modes.
- [ ] **Step 5: Commit** `feat: completion asks native command helpers`.

### Task 11: `native-dns`

**Files:**
- Create: `native-dns/Cargo.toml` (`[package.metadata.native-command] namespace = "dns"`, `commands = ["query", "query_reverse"]`; `[[bin]]`s `native-dns-query`, `native-dns-query_reverse`, `native-dns-helper`; deps `crush-lang`, `trust-dns-client = "0.23.2"`, `resolv-conf = "0.7"`, `chrono`), `native-dns/query.signature`, `native-dns/query_reverse.signature`, `native-dns/src/lib.rs` (shared resolver code), `native-dns/src/bin/*.rs`
- Modify: `src/builtins/dns.rs` (remove `query`, `query_reverse`, their structs, column statics, `query_dynamic_output`, CNAME logic), root `Cargo.toml` (member; drop `trust-dns-client`), `tests/system.rs` (build `-p native-dns`; register `dns/query.{exec,signature}`, `dns/query_reverse.{exec,signature}`, `dns/dns.helper`; add `"$dns.query"` to the needs-XDG check), `docs/superpowers/specs/2026-12-15-native-command-helpers-design.md` (bin naming: `<package>-<command>` and `<package>-helper`, to keep binary names unique in the shared target dir), `CLAUDE.md` (workspace layout: `native-dns`; native commands can have helpers), `docs/builtins.html` (regenerate)
- Test: `tests/dns_query.crush` (unchanged, must pass), `tests/dns_query_unknown_record_type_rejected_at_check_time.crush` (+ `.crush.status` `2`)

**Interfaces:**
- `query.signature`: same parameters, defaults, `allowed` record types, short/long help and examples as today's `Query`/`#[signature]`; static `output` the `A` columns (`target: string`, `ttl: duration`); `"helper": "dns.helper"`, `"dynamic_output": true`.
- `query_reverse.signature`: same as today's `QueryReverse`, output `string`, no helper keys.
- `native-dns-helper`: `serve(..)` answering `output` for `query` with today's `query_dynamic_output` logic (named `record_type`, else second positional; `Unknown`/`Type` → `$empty`; absent → `A` columns; unknown name → `Err` with today's message "Unknown DNS record type {}. Expected one of A, AAAA, CNAME, MX, NS, PTR, SOA, SRV, TXT."), and `$empty` for everything else.
- Error codes stay `DnsClientError`/`ResolveConfParseError` (they cross the wire as strings).

- [ ] **Step 1: Write the failing golden test** `dns_query_unknown_record_type_rejected_at_check_time.crush`: `echo "before"` then `$dns.query "a.test" BOGUS nameserver="127.0.0.1" port=$port`; status `2`.
- [ ] **Step 2:** Create the crate, move the code, delete it from `src/builtins/dns.rs`, wire the harness.
- [ ] **Step 3: Run** `cargo build && touch tests/system.rs && cargo test --test system dns` — `test_dns_query` and the new test pass. `cargo tree -p crush | grep trust-dns` prints nothing.
- [ ] **Step 4: Run** the full `cargo test` — only the 3 known failures.
- [ ] **Step 5:** Update the spec's bin naming and `CLAUDE.md`; regenerate `docs/builtins.html` from a clean checkout of the committed code (the working tree may hold the user's uncommitted edits), with the native commands installed so they appear.
- [ ] **Step 6: Commit** `refactor: move $dns.query and $dns.query_reverse into native-dns`.

### Task 12: `install.sh`

**Files:**
- Modify: `scripts/install.sh` (`build_native_command` returns one binary per listed command plus the helper, found in cargo's JSON output by `target.name`; `install_user`/`install_setuid` install each `<command>.exec`/`<command>.signature` and, if the crate has a `<package>-helper` bin, the helper under the file name its signatures' `helper` key names; `install_setuid_copy` installs the helper root-owned, mode `755`, never setuid; the discovery loop iterates `commands`, defaulting to today's single crate-named command)
- Modify: `tests/system.rs` (new `test_native_command_install_script_installs_dns`, modelled on `test_native_command_install_script_installs_host_procs`)

- [ ] **Step 1: Write the failing test**: run `scripts/install.sh --install native-dns --namespace dns --root <tmp>`; assert `<tmp>/modules/dns/{query.exec,query.signature,query_reverse.exec,query_reverse.signature,dns.helper}` exist and `dns.helper` has no setuid bit.
- [ ] **Step 2: Run** `cargo test --test system install_script_installs_dns` — fail.
- [ ] **Step 3: Implement.** Single-command crates must install exactly as before.
- [ ] **Step 4: Run** `cargo test --test system install_script` — all pass on macOS (they fail as root in Docker, as before).
- [ ] **Step 5: Commit** `feat: install.sh installs multi-command crates and helpers`.

### Task 13: Linux check

- [ ] **Step 1: Run** the Docker recipe from `CLAUDE.md` (cached `crush-sudo-test:latest`, `CARGO_TARGET_DIR=/target`): `cargo build && cargo test -p crush-lang && cargo test --test system -- dns native_helper`.
- [ ] **Step 2:** Fix anything Linux-specific (e.g. the `fexecve` path in `spawn_verified`), commit `fix: ...` if needed.
