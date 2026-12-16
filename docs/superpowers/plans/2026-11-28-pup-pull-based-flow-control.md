# Pup Pull-Based Flow Control Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Replace pup's push-based nested-stream multiplexing (which cannot
avoid either unbounded memory growth or a deadlock-prone reactive cap) with
a pull-based, credit-driven model, for `do` and `$remote.exec` only.

**Architecture:** Every nested stream is still declared via the existing
`StreamRef` placeholder mechanism, but its data is never sent until the
recipient explicitly grants credit via a new `RequestRows` message carried
on the *opposite*-direction pipe from the data it governs. A new
`CancelStream` message lets a recipient release a stream early. A peer that
sends beyond granted credit triggers immediate, unilateral termination of
the whole exchange, reusing already-built process-group-termination
machinery. The top-level stream and anything built on `crush-restricted-lang`
are explicitly untouched.

**Tech Stack:** Rust, protobuf (prost), crossbeam channels, existing
`crush-lang` serialization/job-control machinery.

**Spec:** `/Users/liljencrantz/src/crush/docs/superpowers/specs/2026-11-28-pup-pull-based-flow-control-design.md`

## Global Constraints

- Initial credit per stream: **32**. Batch top-up: every **16** rows/chunks
  actually read, request **16** more. More than **32** outstanding on the
  sender's side is an unconditional protocol violation. These are exact,
  not illustrative — implement with these numbers.
- Reuse the existing `bool end = 5` field (on `StreamFrame`/`TableStreamFrame`)
  for end-of-stream; do not add a new field for it.
- `RequestRows`/`CancelStream` travel on the *opposite* pipe from the data
  they govern (response-stream credit rides on stdin/the SSH channel's
  write side; forwarded-input-stream credit rides on stdout/the SSH
  channel's read side).
- Scope is `do` (`src/builtins/users.rs`) and `$remote.exec`
  (`src/builtins/remote.rs`) only. The top-level stream and everything
  built on `crush-restricted-lang` are untouched by this plan.
- `$pup.to`/`$pup.from` to a file or a bare `binary_stream` pipe keep
  materializing nested streams; no task in this plan touches that path.
- A credit violation's universal response is "the detecting side stops
  participating and exits/errors cleanly"; *additionally*, when the
  detector is the trusted parent (`do`/`$remote.exec` watching its own
  spawned/remote process), it also kills that process's whole tree via the
  existing `killpg`/`SIGTERM`-then-`SIGKILL` machinery.
- Cancellation and end-of-stream propagate through ordinary channel
  closure, not through unilateral sweeps: a local channel send failing (the
  real signal that a handle was genuinely dropped) is what triggers an
  outgoing `CancelStream`; an incoming `CancelStream` or `end_of_stream` is
  handled by closing the corresponding *local* channel and letting that
  thread end. See the design doc's revised "`CancelStream`" section — this
  supersedes any task text below that describes `finish_exchange` as
  unilaterally enumerating and cancelling every open stream.
- Track the response's own top-level outcome (`ok`/`error`) as one more
  entry in the same live-producer set as its nested streams — not a
  separately-signaled "main job ended" event. The underlying
  connection/process stays open until that whole set (outcome slot + every
  nested stream) is empty. No new wire message is needed for this.
- `do` and `$remote.exec` cannot rely on OS signals reaching the process
  whose job they control (no UID relationship holds outside the root or
  same-user case) — job control (pause/resume/terminate) for these two must
  travel as real wire messages multiplexed alongside `StreamControl`, not
  as a thing the receiving side merely catches via `SIGTERM`/`SIGHUP`.
  `cmd` (plain external commands, including setuid ones) is unaffected and
  keeps using real signals, since a directly fork/exec'd child shares
  crush's own real UID at spawn time regardless of its effective UID.
- `Log`, top-level `Error`, and response-outcome frames never count against
  stream credit.
- Do not regress: `do` must still return promptly without waiting for the
  whole remote process's lifetime (e.g. `$users.me.do {schedule 1s}`); the
  existing process-group-termination tests (`do`/`cmd`) must keep passing
  unmodified in meaning, even if their exact mechanics shift underneath.
- Register any new control channel the same way the existing
  `ChannelBasedController`/`StreamControlMessage` pattern does: register
  before spawning, then immediately check `termination_requested()` to
  close the registration race — don't invent a different pattern.
- This repo's test-writing convention has three parts, per CLAUDE.md:
  (1) inside a `.crush` golden test, check with `assert` and leave no
  `.crush.output` file — don't compare stdout byte-for-byte unless the test
  genuinely needs to verify specific printed content; (2) never add an
  ad-hoc Rust assertion inside `tests/system.rs` itself when a plain
  `.crush` script could check the same thing; (3) *between* a `.crush`
  script test and a Rust `#[test]` fn living in the relevant module, prefer
  the `.crush` script when both are comparably easy to write — it exercises
  the real binary end-to-end — but code highly localized to a single
  module (internal data structures, a private helper, anything that would
  need a contrived end-to-end setup just to reach from script level) is
  better tested as a Rust unit test right next to that code. Each task
  below says which it uses and, where it's not the default end-to-end
  choice, why. `cargo build` must be run (or be current) before
  `cargo test` picks up changes to the debug binary golden tests run
  against.

## Review Focus

- **A legitimate peer right at the credit boundary.** A race between "the
  sender's last granted row is in flight" and "the recipient's next
  `RequestRows` hasn't arrived yet" could look like a violation under tight
  timing even with no bug. The design doc accepts this as a possible future
  tuning need but asks it not be pre-loosened — so the test obligation here
  is narrower: confirm the violation response, if it fires, is clean and
  correct (terminates the exchange, doesn't corrupt anything), not that it
  never fires on a near-miss.
- **Multiple concurrent streams in both directions at once**, each with
  independent credit bookkeeping — a reasonable implementer could let one
  stream's credit/consumption state leak into another's.
- **`CancelStream` racing with the sender naturally finishing
  (`end_of_stream`).** A cancel arriving for a stream that already ended,
  or an `end_of_stream` crossing in flight with an outbound cancel, needs
  defined, non-crashing behavior — easy to leave as an unstated edge case.
- **`do` returning promptly stays true after the threading rework.** Every
  task in this plan touches the exact threads this property depends on;
  it's the kind of thing that silently regresses without a dedicated test
  per task that changes that threading.
- **The shared/identity-deduped stream fix from earlier this session must
  still hold.** The Dispatcher/Queue rework (Task 2) touches the exact area
  a prior round fixed a real data-corruption race in (a binary stream
  referenced twice). Re-verify it explicitly after the rework, not just
  trust that nothing nearby changed.

---

### Task 1: Wire protocol — `StreamControl`, and confirm `end` field reuse

**Files:**
- Modify: `crush-lang/src/crush.proto`
- Test: `crush-lang/src/serialization/stream_control_tests.rs` (new)

**Interfaces:**
- Produces: `model::StreamControl { stream_id: u64, oneof action { request_rows: u64, cancel: bool } }` (exact message name/shape — pick field numbers that don't collide with anything in the existing file; confirm via `protoc`/build that it compiles). This is a **new top-level message**, not a oneof variant added to `StreamFrame`/`TableStreamFrame` — it travels on the opposite pipe from those messages, read by a different piece of code (see Tasks 5-7).
- Consumes: nothing from earlier tasks (this is the foundation).

Rust unit tests, not a `.crush` golden test: this is pure wire-format
encode/decode, fully internal to one module, with no behavior a running
crush script could observe yet (nothing reads or writes this message
until later tasks) — a `.crush` script has no way to reach this at all.

- [ ] **Step 1: Write a failing round-trip test for `StreamControl`**

```rust
#[test]
fn stream_control_request_rows_round_trips() {
    let msg = model::StreamControl {
        stream_id: 7,
        action: Some(model::stream_control::Action::RequestRows(16)),
    };
    let mut buf = Vec::new();
    msg.encode_length_delimited(&mut buf).unwrap();
    let decoded = model::StreamControl::decode_length_delimited(&buf[..]).unwrap();
    assert_eq!(decoded, msg);
}

#[test]
fn stream_control_cancel_round_trips() {
    let msg = model::StreamControl {
        stream_id: 7,
        action: Some(model::stream_control::Action::Cancel(true)),
    };
    let mut buf = Vec::new();
    msg.encode_length_delimited(&mut buf).unwrap();
    let decoded = model::StreamControl::decode_length_delimited(&buf[..]).unwrap();
    assert_eq!(decoded, msg);
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-lang stream_control -- --nocapture`
Expected: FAIL to compile — `StreamControl` doesn't exist yet.

- [ ] **Step 3: Add `StreamControl` to `crush.proto`**

```protobuf
message StreamControl {
  uint64 stream_id = 1;
  oneof action {
    uint64 request_rows = 2;
    bool cancel = 3;
  }
}
```

Place it near `StreamRef`/`StreamFrame` for readability. Confirm the build
regenerates the prost-generated module (`cargo build -p crush-lang`) without
field-number collisions anywhere else in the file.

- [ ] **Step 4: Run test to verify it passes**

Run: `cargo test -p crush-lang stream_control -- --nocapture`
Expected: PASS, both tests.

- [ ] **Step 5: Confirm `end = 5` reuse needs no proto change**

Read `StreamFrame`/`TableStreamFrame` in `crush.proto` and confirm the
existing `bool end = 5` field is exactly what later tasks should set for
end-of-stream — no code change in this task, just confirm by reading, since
later tasks depend on this being settled now rather than rediscovered.

- [ ] **Step 6: Commit**

```bash
git add crush-lang/src/crush.proto crush-lang/src/serialization/stream_control_tests.rs
git commit -m "feat: add StreamControl message for pup's pull-based flow control"
```

---

### Task 2: `stream_mux.rs` — credit-based Dispatcher and credit-gated pump

**Files:**
- Modify: `crush-lang/src/serialization/stream_mux.rs`
- Modify (delete the push+cap-specific tests): `crush-lang/src/serialization/stream_mux_tests.rs`
- Test: additions to `stream_mux_tests.rs` plus the inline `dispatcher_tests`
  module in `stream_mux.rs`

**Interfaces:**
- Consumes: `model::StreamControl` (Task 1).
- Produces:
  - `Dispatcher::grant_credit(&self, stream_id: u64, rows: u64)` — call when
    an incoming `StreamControl{request_rows}` arrives for a stream this side
    is sending; increases that stream's outstanding-send allowance.
  - `Dispatcher::cancel(&self, stream_id: u64)` — call when an incoming
    `StreamControl{cancel}` arrives; the mirror of `grant_credit`, tells the
    corresponding pump to stop and release its resources (used by Task 4).
  - `Dispatcher::push(&mut self, stream_id: u64, item: SinkItem) -> PushResult`
    where `enum PushResult { Accepted, Violation }` — replaces today's
    byte-cap-based accept/overflow logic. `Violation` means more than 32
    rows are now outstanding for `stream_id`ith no corresponding credit —
    callers (Task 4) turn this into exchange termination, not a per-stream
    failure.
  - A per-stream credit-consumption callback/signal the *reading* side uses
    to know when to emit a new `StreamControl{request_rows: 16}` after 16
    rows have been handed to the local reader (needed by Tasks 5-7, which
    own actually writing that message onto the wire).
  - Pump-side: `pump`'s loop gates each `stream.recv()` on currently-available
    credit for its own `stream_id`, rather than reading and sending
    unconditionally.

- [ ] **Step 1: Write failing tests for the credit model, in
  `dispatcher_tests` (`stream_mux.rs`'s existing inline test module)**

```rust
#[test]
fn initial_grant_is_thirty_two_and_batches_land_in_sixteens() {
    // Construct a Dispatcher, grant_credit(stream_id, 32), push 32 items
    // (all Accepted), then confirm pushing a 33rd before any further grant
    // returns Violation.
}

#[test]
fn consuming_sixteen_rows_signals_a_sixteen_row_top_up() {
    // Deliver (not just push) 16 rows to a waiting local reader and confirm
    // whatever signal/callback Tasks 5-7 will consume to emit the next
    // RequestRows{16} actually fires exactly once, at exactly 16, not
    // before and not twice.
}

#[test]
fn cancel_releases_the_stream_and_further_pushes_are_rejected_or_ignored() {
    // grant_credit, push a couple of rows, cancel(stream_id), confirm the
    // stream's resources are released (define and assert whatever
    // "released" means concretely for this type — e.g. the sink is gone
    // from Dispatcher's internal map) and a late-arriving push for that
    // stream_id doesn't panic.
}

#[test]
fn shared_stream_dedup_still_prevents_the_prior_corruption_bug() {
    // Reconstruct the earlier-fixed adversarial case: the same underlying
    // stream referenced twice (shared StreamId via Exchange::register's
    // identity dedup), sent through the new credit-gated pump, and confirm
    // the result is still deterministic (one reference gets everything,
    // the other gets nothing) — not reintroduced by this rework.
}

#[test]
fn log_error_and_outcome_frames_never_consume_credit() {
    // Grant a small amount of credit (e.g. 1) for a stream, then feed the
    // dispatcher a Log frame and a top-level Error/outcome frame for it;
    // confirm outstanding credit is unchanged by either (still 1 available
    // for an actual row), i.e. these frame kinds bypass the accounting in
    // Dispatcher::push entirely rather than being accepted against credit.
}

#[test]
fn cancel_racing_with_a_sender_side_end_of_stream_does_not_panic_or_double_count() {
    // Construct the two orderings explicitly: (a) end_of_stream arrives
    // first, then a CancelStream for the same now-already-ended stream_id
    // arrives — confirm it's a harmless no-op, not a panic or an attempt
    // to cancel something already gone; (b) CancelStream is sent first,
    // then an end_of_stream for the same stream arrives shortly after (the
    // sender had already started writing it before the cancel reached it)
    // — confirm the dispatcher accepts this without error, since it's a
    // legitimate race, not a protocol violation.
}
```

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p crush-lang stream_mux -- --nocapture`
Expected: FAIL — `grant_credit`/`cancel`/the top-up signal don't exist yet,
`push`'s current signature doesn't return `PushResult`.

- [ ] **Step 3: Delete the push+cap-specific tests**

Remove `a_queue_hands_back_what_it_was_given_and_costs_it` and the
overflow/total-cap tests in the existing `dispatcher_tests` module (and
anything in `stream_mux_tests.rs` asserting byte-cap behavior) — they test
a model this task replaces, not a regression surface to preserve.

- [ ] **Step 4: Replace `Queue`'s byte-cost tracking with fixed-capacity
  credit accounting**

Remove `MAX_QUEUED_BYTES_PER_STREAM`, `MAX_QUEUED_BYTES`, `PREFETCH_BYTES`,
`ITEM_OVERHEAD`, and `Queue::cost`. Replace `Queue`'s role with simple
per-`stream_id` state: `granted: u64` (cumulative credit ever given),
`sent_or_delivered: u64` (cumulative rows pushed/delivered), outstanding
= `granted - sent_or_delivered`. `push` compares the incoming item against
outstanding credit before accepting; `grant_credit` increases `granted`.
Keep `SinkState`'s `Waiting`/`Live`/`Failed` shape as-is (it's orthogonal).

- [ ] **Step 5: Rework `pump`'s loop to gate on credit before `recv()`**

The loop in `pump`/`top_pump` (the `PendingStream::Table`/`Binary` match
arms) must block (on whatever synchronization primitive fits the existing
thread model — a condvar, a bounded channel, or a park/unpark pair keyed by
`stream_id`) until at least one row/chunk of credit is available for its
own stream, *before* calling `stream.recv()`. Simplify or remove
`next_frame`/`run_mux`'s byte-fair "fewest bytes sent goes next"
scheduling — with nothing pushed unsolicited, there's no congestion left
for that logic to arbitrate; multiple simultaneously-credited streams can
still interleave, so keep whatever minimal round-robin is needed among
*currently-sendable* pumps, just drop the fairness bookkeeping built
specifically for the push model's congestion.

- [ ] **Step 6: Implement `Dispatcher::cancel`**

On `cancel(stream_id)`: mark the sink `Failed` (reusing the existing
`fail`/`abandon` shape from the prior round), and — critically, this is the
new behavior `CancelStream` exists for — release whatever local resources
the corresponding pump holds (its own `TableInputStream`/`BinaryInputStream`
handle) so the stream's own producer can be dropped/disconnected rather
than waiting for credit that will never come.

- [ ] **Step 7: Run tests to verify they pass**

Run: `cargo test -p crush-lang stream_mux -- --nocapture`
Expected: PASS, all four new tests plus every pre-existing test not deleted
in Step 3.

- [ ] **Step 8: Run the full test suite to check for regressions**

Run: `cargo build && cargo test --no-fail-fast`
Expected: only the 2 known-flaky pty tests fail
(`test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated`,
`test_pty_terminate_and_signal_external_job`). Anything else failing here
is this task's own regression — fix before moving on, since every later
task builds on this one.

- [ ] **Step 9: Commit**

```bash
git add crush-lang/src/serialization/stream_mux.rs crush-lang/src/serialization/stream_mux_tests.rs
git commit -m "feat: rework stream_mux's Dispatcher and pump from push+cap to pull+credit"
```

---

### Task 3: Credit-violation detection point and termination response

**Files:**
- Modify: `crush-lang/src/serialization/stream_mux.rs` (the reader's
  frame-dispatch loop, `SourceReader`/`dispatch`)
- Modify: `crush-lang/src/serialization/mod.rs` (wherever the violation needs
  to surface to a caller that can trigger process termination)
- Modify: `crush-lang/src/execute.rs` (new test module, for the
  `pup_to`-level violation test — the test itself is added `#[ignore]`d in
  this task and un-ignored in Task 6, which supplies the forwarded-input
  framing it depends on)
- Test: two Rust unit tests, no golden test — see Step 1 for why a `.crush`
  script can't express a deliberately protocol-violating peer

**Interfaces:**
- Consumes: `Dispatcher::push`'s `PushResult::Violation` (Task 2).
- Produces: a clear, typed error/signal (e.g. a new
  `CrushErrorType::CreditViolation` or reuse an existing generic error path
  if one already fits this project's conventions — check
  `crush-lang/src/errors.rs` before adding a new variant) that propagates
  out of the reader loop the instant a `Violation` is returned, before any
  further frame is read or buffered.

- [ ] **Step 1: Write failing tests — a peer that deliberately oversends
  gets the exchange torn down, both at the `Dispatcher` level and
  end-to-end**

A genuinely malicious peer can't be constructed from a `.crush` script, so
this needs two levels, both Rust-level, both completable in this task
without waiting on Tasks 5-7:

```rust
// in stream_mux.rs's own test module
#[test]
fn a_frame_beyond_granted_credit_is_a_violation_detected_before_further_reads() {
    // Construct a dispatcher with 32 granted, feed 33 rows in one batch,
    // confirm the 33rd is detected as the violation and nothing past it
    // is processed.
}
```

```rust
// in crush-lang/src/execute.rs's own test module, using pup_inner/pup_to's
// existing generic destination: W parameter (already there specifically
// so tests can capture it — see pup_to's doc comment)
#[test]
fn pup_to_tears_down_the_exchange_when_the_request_side_oversends_a_forwarded_stream() {
    // Build a synthetic `source` that writes a valid initial command, then
    // (once Task 5/6's forwarded-input framing exists) a StreamRef
    // declaring a forwarded-input stream, then more rows of it than any
    // RequestRows this harness ever grants. Call pup_to with this source
    // and a Vec<u8>-backed destination; assert it returns the violation
    // error, and that destination contains no more than the frames
    // written before the violation (confirming nothing after the
    // offending frame was processed or echoed).
}
```

This second test depends on the forwarded-input framing Task 5/6 add —
write it now with the shape above, but mark it `#[ignore]` until Task 6
lands the request-side multiplexed framing it needs, then un-ignore it as
part of Task 6's own step list (added there explicitly, not left implicit).

- [ ] **Step 2: Run the unit test to verify it fails**

Run: `cargo test -p crush-lang credit_violation -- --nocapture`
Expected: FAIL — violation detection doesn't surface yet.

- [ ] **Step 3: Implement violation surfacing in the reader's frame loop**

In `SourceReader`'s frame-reading loop (wherever it calls `Dispatcher::push`
today), check the `PushResult` immediately and short-circuit to an error on
`Violation` — before reading or buffering anything further from the
underlying transport.

- [ ] **Step 4: Run the unit test to verify it passes**

Run: `cargo test -p crush-lang credit_violation -- --nocapture`
Expected: PASS.

- [ ] **Step 5: Wire the universal "stop participating" response**

Wherever this error surfaces to a caller (likely `ResponseContext` or the
equivalent request-side reader in Tasks 5-7), the response is: close this
side's own end of the exchange and return/propagate the error — no retry,
no attempt to salvage other streams in the same exchange. This step may be
partially completed here and partially in Tasks 5-7, since the "close my
own end" behavior is generic but *where* it's wired in (do's threads vs.
pup_inner vs. remote.exec) is specific to each. Leave a clear marker
(a `// TODO(credit-violation-integration)` comment or equivalent) at each
call site Tasks 5-7 need to complete, and list those call sites explicitly
in this task's commit message so they're not lost.

- [ ] **Step 6: Run the full test suite**

Run: `cargo build && cargo test --no-fail-fast`
Expected: only the 2 known-flaky pty tests fail.

- [ ] **Step 7: Commit**

```bash
git add crush-lang/src/serialization/stream_mux.rs crush-lang/src/serialization/mod.rs tests/pup_credit_violation_terminates_exchange.crush
git commit -m "feat: detect a pup credit violation at the earliest point and surface it as a hard error"
```

---

### Task 4: `finish_exchange` sends `CancelStream`; wire the missing `users.rs` call site

> **Amendment (post-implementation, pre-review) — resolved, fix round
> required before review:** Task 4 was implemented as originally written —
> `ExchangeHandle::finish` (`Dispatcher::cancel_open()`) unconditionally
> sweeps and cancels every currently-open stream the moment
> `finish_exchange` runs, and `users.rs`'s "sudo:stdout" thread calls it
> synchronously, right before `apply_exit_status_backstop`, in both the
> atomic and streamed branches. This is now known to be wrong on two
> counts, resolved as follows (see the design doc's revised "`CancelStream`"
> section for the full reasoning):
>
> 1. **Remove the synchronous `finish_exchange()` call from ordinary
>    completion.** Delete the call this task added in `users.rs`'s
>    non-stream branch, and delete the equivalent call inside
>    `finish_stream` (`crush-lang/src/serialization/mod.rs`) for the
>    streamed branch. By the time either runs, the result has already been
>    forwarded to the caller, so there is nothing left to correctly drop
>    without guessing at the caller's future intent — don't guess.
> 2. **Decouple `do`'s `$status` from the process having already exited.**
>    `do`'s (and `remote.exec`'s) own `exit_check` closure, passed into the
>    shared `apply_exit_status_backstop`, must become non-blocking: poll
>    whether the spawned process has *already* exited (`try_wait()`, never
>    `wait()`); apply the nonzero-exit override only if it has, and skip
>    the override (trust the closure's own `ok`/`error` outcome) if it
>    hasn't — most commonly because it's still legitimately serving a
>    nested stream the caller hasn't read yet. `apply_exit_status_backstop`
>    itself, and its use by plain external commands, are unchanged — only
>    the closure `do`/`remote.exec` pass in changes.
> 3. **Keep the unconditional-cancel sweep already built, but retarget its
>    trigger.** `Dispatcher::cancel_open()`/`ExchangeHandle::finish`'s
>    existing implementation is correct for a different case: explicit job
>    termination (the user runs `terminate`, Ctrl-C, etc. — see Task 5
>    Step 8b), where there's no "caller might still want this" question to
>    preserve. Rename/re-wire it to be called from the job-termination
>    path being added in Task 5 Step 8b/Task 6 Step 4b, not from ordinary
>    completion. Revert the 3 pre-existing tests
>    (`users_do_result_with_large_nested_stream_hangs_bug.crush`,
>    `users_do_stream_result_with_nested_streams.crush`,
>    `pup_round_trips_nested_streams.crush`'s `do`-exchange section) and
>    the renamed `finish_exchange_lets_the_writer_finish_and_cancels_the_
>    unread_stream` unit test back to their original drain-and-keep-
>    readable assertions — that behavior is correct again now that nothing
>    forces a sweep on ordinary completion. Add a new, focused test
>    confirming the sweep still fires correctly on *explicit termination*
>    specifically (can be deferred to land alongside Task 5 Step 8b's own
>    termination test, since that's where the trigger actually lives after
>    this retarget).
> 4. **Revert `todo.md`'s entry for this bug** back to describing the
>    behavior this task actually lands on (a returned stream the caller
>    hasn't read yet stays live and readable; `$status` no longer waits
>    for the process to exit; explicit termination still force-cancels
>    everything) — the implementer's prior edit described the now-reverted
>    sweep-on-completion behavior.

**Files:**
- Modify: `crush-lang/src/serialization/mod.rs` (`ResponseContext::finish_exchange`,
  `ExchangeHandle::finish` in `stream_mux.rs`)
- Modify: `src/builtins/users.rs` (the "sudo:stdout" thread's non-stream
  result branch — confirmed by research to be the one remaining gap; the
  streamed-result branch already calls `finish_exchange` via `finish_stream`)
- Test: `tests/users_do_atomic_result_with_unread_nested_stream_finishes.crush`
  (new)

**Interfaces:**
- Consumes: `Dispatcher::cancel` (Task 2).
- Produces: `ExchangeHandle::finish`'s new behavior — instead of
  `drop(self.drain)` triggering a drain-everything mode, it sends
  `StreamControl{cancel: true}` for every still-open stream registered on
  this exchange, then blocks on the reader thread actually finishing (the
  `done: Receiver<()>` side can stay as-is; only what happens before that
  wait changes).

- [ ] **Step 1: Write a failing test — an atomic (struct/list) `do` result
  holding a large, unread nested stream still finishes promptly**

```
# tests/users_do_atomic_result_with_unread_nested_stream_finishes.crush
$outcome := "finished"
try {
    timeout 5s {
        $r := $users.me.do {$struct.of x=$(seq 400000)}
        echo "got result"
    }
} catch {|$e|
    $outcome = $e.message
}
assert ($outcome == "finished") $("expected the atomic result's unread nested stream not to hang do; outcome: {}".format $outcome)
```

(400000 rows chosen to match the scale the earlier push-based regression
was found at — large enough that the old drain-based approach would have
taken a while or hung outright before `CancelStream` existed.)

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo build && ./target/debug/crush tests/users_do_atomic_result_with_unread_nested_stream_finishes.crush`
Expected: FAIL — hangs (caught by the test's own `timeout`), since the
atomic-result backstop path doesn't call `finish_exchange` yet.

- [ ] **Step 3: Rework `ExchangeHandle::finish` to cancel instead of drain**

Send `StreamControl{stream_id, cancel: true}` for every stream this
exchange still has open (not yet at `end_of_stream` or already failed),
then wait for the reader thread to finish — same blocking shape as before,
different content of what happens first.

- [ ] **Step 4: Add the missing `finish_exchange()` call in `users.rs`**

In the "sudo:stdout" thread's non-stream branch (confirmed location: right
before `apply_exit_status_backstop(Ok(()), ...)` for an atomic result),
call `response_context.finish_exchange()` first — mirroring exactly what
`finish_stream` already does for the streamed case.

- [ ] **Step 5: Run test to verify it passes**

Run: `cargo build && ./target/debug/crush tests/users_do_atomic_result_with_unread_nested_stream_finishes.crush`
Expected: PASS, completes well under the 5s timeout.

- [ ] **Step 6: Run the full test suite**

Run: `cargo build && cargo test --no-fail-fast`
Expected: only the 2 known-flaky pty tests fail.

- [ ] **Step 7: Commit**

```bash
git add crush-lang/src/serialization/mod.rs crush-lang/src/serialization/stream_mux.rs src/builtins/users.rs tests/users_do_atomic_result_with_unread_nested_stream_finishes.crush
git commit -m "fix: finish_exchange cancels open streams instead of draining them; wire it into do's atomic-result path"
```

---

### Task 5: `do`'s threading rework — long-lived, bidirectional stdin/stdout

**Files:**
- Modify: `src/builtins/users.rs` (`fn r#do`, the "sudo:stdin"/"sudo:stdout"/
  "sudo:control" threads)
- Test: `tests/users_do_response_stream_credit_round_trip.crush`,
  `tests/users_do_unbounded_result_stream_prefix_read_returns_promptly.crush`,
  `tests/users_do_forwarded_input_stream_credit_round_trip.crush` (new)

**Interfaces:**
- Consumes: as actually built in Task 2 (review-confirmed, this plan
  originally named the wrong type here): credit has two separate ledgers,
  not one. `Dispatcher::grant_credit`/`cancel` are *reading-side* methods —
  call them when *this* side is granting credit to a peer for a stream
  *this* side is reading, and they emit the outgoing `RequestRows`/`Cancel`
  wire message as a side effect. An *incoming* `StreamControl` (a peer
  granting or cancelling credit for a stream *this* side is sending) must
  instead go to that stream's writer-side `Credit` ledger
  (`Exchange::with_credit`'s `Credit::grant_credit`/`cancel`/`forget` —
  check `stream_mux.rs`'s current `Credit` API for exact method names, it
  may differ slightly from this description). Routing an incoming
  `StreamControl` to `Dispatcher` instead of `Credit` is wrong and was
  caught by Task 2's review — do not repeat that mistake. Also consumes the
  violation error (Task 3) and `ExchangeHandle::finish`'s new behavior
  (Task 4).
- Produces: the forwarded-input value is now serialized through the same
  `StreamRef`-plus-multiplexed-framing path the response already uses
  (replacing the current one-shot `serialize_writer(input.recv()?, stdin)`)
  — any later caller forwarding pipeline input to a `do` invocation gets
  this behavior automatically, no new public interface beyond what already
  exists.

- [ ] **Step 1: Write a failing test — a response's nested stream round-trips
  correctly under real credit exchange, not just "doesn't hang"**

```
# tests/users_do_response_stream_credit_round_trip.crush
$r := $users.me.do {$struct.of x=$(seq 50)}
assert (($r.x | count) == 50) "expected all 50 rows of the nested response stream to arrive"
```

- [ ] **Step 2: Write a failing test — reading only a prefix of an unbounded
  nested result stream returns promptly**

```
# tests/users_do_unbounded_result_stream_prefix_read_returns_promptly.crush
$outcome := "finished"
try {
    timeout 5s {
        $r := $users.me.do {$struct.of x=$(seq)}
        $first_five := $r.x | head 5 | $list.collect value
        assert ((count $first_five) == 5) "expected exactly 5 rows"
    }
} catch {|$e|
    $outcome = $e.message
}
assert ($outcome == "finished") $("expected a bounded prefix read of an unbounded nested stream to return promptly; outcome: {}".format $outcome)
```

- [ ] **Step 3: Write a failing test — forwarded pipeline input containing
  a nested stream round-trips correctly**

```
# tests/users_do_forwarded_input_stream_credit_round_trip.crush
$v := $struct.of x=$(seq 50)
$r := $v | $users.me.do {$input.x | count}
assert ($r == 50) "expected the forwarded input's nested stream to be readable remotely"
```

- [ ] **Step 3b: Write a failing test — multiple concurrent streams in
  both directions don't cross-contaminate credit**

```
# tests/users_do_multiple_concurrent_streams_both_directions.crush
$v := $struct.of a=$(seq 500) b=$(seq 700)
$r := $v | $users.me.do {$struct.of p=($input.a | count) q=($input.b | count) m=$(seq 300) n=$(seq 900)}
assert ($r.p == 500) "expected forwarded stream a's full count"
assert ($r.q == 700) "expected forwarded stream b's full count"
assert (($r.m | count) == 300) "expected response stream m's full count"
assert (($r.n | count) == 900) "expected response stream n's full count"
```

(Four streams, two per direction, with deliberately different row counts
so a bug that reads the wrong stream's credit or confuses one stream_id
with another is likely to produce a wrong count rather than silently
passing.)

- [ ] **Step 4: Run all four to verify they fail**

Run: `cargo build && ./target/debug/crush tests/users_do_response_stream_credit_round_trip.crush`
(repeat for the other two)
Expected: FAIL or hang (caught by `timeout` where present) — none of this
works until the threading rework lands.

- [ ] **Step 4c: Write a failing test — un-tag "sudo:stderr"/"sudo:control"
  from `do`'s containing job id, re-tag them onto the nested stream's own
  producer-job tracking**

This resolves the finding parked during Task 4's fix round: removing the
forced drain from ordinary completion didn't make
`$r := $users.me.do {$struct.of x=$(seq 400000)}` return promptly, because
`crush-lang/src/job.rs`'s `Job::eval`/`GlobalState::recv_job_result`
blocks a capturing `:=` on *every* thread tagged with the job's id
(`ThreadStore::join_job`) — and `do` tags all four of its own threads
("sudo:stdin"/"sudo:stdout"/"sudo:stderr"/"sudo:control") with its one
containing job id, including the two ("sudo:stderr"/"sudo:control") that
legitimately keep running for as long as an unread nested stream is still
being served. This is not a gap in `recv_job_result` — it already defers
joining a stream's own producer thread correctly (this is why
`$foo := $(files)` already returns promptly today); `do` is the one place
tagging threads onto the wrong job id. See the design doc's new section
on this for the full reasoning.

Resurrect `tests/users_do_atomic_result_with_unread_nested_stream_finishes.crush`
(Task 4's own original test, converted to a known-limitation repro during
its fix round) as a real regression test again — it is this task's
deliverable, not a new file.

- [ ] **Step 4d: Run it to verify it fails/hangs**

Run: `cargo build && ./target/debug/crush tests/users_do_atomic_result_with_unread_nested_stream_finishes.crush`
Expected: FAIL (times out), matching Task 4's fix-round finding.

- [ ] **Step 4e: Stop tagging "sudo:stderr"/"sudo:control" with `do`'s
  containing job id; tag them onto the nested stream's own producer-job
  tracking instead**

Only "sudo:stdin"/"sudo:stdout" (which finish quickly and have nothing
further to do once they've done their part, matching how an ordinary
command's own thread behaves once it's sent its result) should be spawned
via `context.next_command_handle()` tagged to `do`'s own containing job.
For "sudo:stderr"/"sudo:control", find where the result value's nested
stream(s) get constructed (deserializing the response) and call the same
`with_producer_job`/`set_producer_job` mechanism `TableInputStream`/
`BinaryInputStream` already expose for a plain command substitution's own
producer thread (see `crush-lang/src/pipe.rs`'s `with_producer_job`,
`crush-lang/src/data/binary.rs`'s `set_producer_job`), passing these two
threads' handles instead of spawning them tagged to `do`'s own job. If a
result has *multiple* nested streams, decide concretely which one (if
any) should own joining these two threads — likely whichever one, if any,
corresponds to the response's own top-level framing/outcome, since
"sudo:stderr"/"sudo:control" track the whole exchange's lifetime, not any
one nested stream's individually; document the choice made.

- [ ] **Step 4f: Run the resurrected test, plus Task 4's other two
  previously-converted tests, to verify they pass**

Run each individually as in Step 4d.
Expected: PASS. Also revert
`tests/users_do_result_with_large_nested_stream_hangs_bug.crush` and
`tests/users_do_stream_result_with_nested_streams.crush` (converted to
known-limitation repros during Task 4's fix round) back to asserting the
promptly-finishes/stream-stays-readable behavior, now that this fix makes
that true again.

- [ ] **Step 5: Make "sudo:stdin" long-lived and response-credit-aware**

Keep `stdin` open past the initial write (don't let it drop when the
closure that currently owns it returns). After writing the initial
command+input framing, loop: read `grant_credit`/`cancel` signals the local
reader side needs to emit for the *response's* nested streams (per Task 2's
top-up signal) and write the corresponding `StreamControl` messages into
`stdin`. Decide concretely where this loop lives — either extend
"sudo:stdin" itself into this long-lived loop, or hand the open `stdin`
handle to the existing, already-long-lived "sudo:control" thread and let
*it* own writing `StreamControl` alongside its existing
`StreamControlMessage` handling — your call, but pick one and keep the
responsibility for "who writes to this child's stdin, for the whole
lifetime of the exchange" unambiguous and singular (two threads racing to
write to the same fd is its own bug class).

- [ ] **Step 6: Serialize forwarded pipeline input through the pull-based
  mechanism instead of `serialize_writer`'s one-shot call**

Replace the current `serialize_writer(input.recv()?, stdin)?.join()` with
a call that goes through the same `StreamRef`/`Exchange`/pump machinery
Task 2 reworked — forwarded input becomes just another value serialized
onto `stdin`, where any nested stream it contains gets a `StreamRef`
placeholder and waits for credit exactly like a response stream does, just
flowing the opposite direction.

- [ ] **Step 7: Make "sudo:stdout" read `StreamControl` for request-side
  (forwarded-input) streams, not just the response**

The thread reading `stdout` already drives `read_pup_response`; it now
also needs to recognize incoming `StreamControl` frames (arriving from the
remote side, about streams *this side* is sending as part of the forwarded
input) and route them to **the writer-side `Credit` ledger** for those
streams (`Exchange::with_credit`, per Task 2's actual implementation — NOT
`Dispatcher`, which is reading-side only and has the opposite meaning;
Task 2's review caught this exact confusion in this plan's own earlier
wording).

- [ ] **Step 8: Wire Task 3's violation response for this side**

On detecting a credit violation (either direction), close `stdin`/stop the
long-lived loop, and additionally trigger the existing
process-group-termination path (`do`'s established `SIGTERM`-then-`SIGKILL`
machinery) against the spawned `sudo` child, per the design doc's
"trusted parent additionally kills the child" rule.

- [ ] **Step 8b: Multiplex job control (pause/resume/terminate) through the
  same long-lived loop instead of relying on signal delivery**

Per the design doc's revised "job control" section: `do`'s existing
`StreamControlMessage`-driven job control
(`6ec254d1`/`1f9f0f4c`/`753a6daf`) currently acts by sending real OS
signals to the spawned `sudo` process. That only works when the shell is
root or executing as the same user — the general case (a different,
non-root target user) hits a plain permission denied, since there is no
UID relationship signal delivery can rely on. Add a job-control variant to
the wire protocol (a new oneof alongside `StreamControl`, or a sibling
top-level control message — your call) and have the long-lived
stdin-writing loop (Step 5) emit it instead of/in addition to sending a
signal. On the receiving end, this is read by the same loop Step 7
extended to recognize `StreamControl` — route a job-control message to
the same job-termination logic the signal handler already calls (Task 6
wires the receiving side). Keep real signal delivery as an incidental,
defense-in-depth path for when it happens to work; `do`'s correctness must
not depend on it.

Write a test confirming terminate works when `sudo` is invoked for a
*different* user than the one running the shell (the case signal delivery
cannot reach) — `tests/users_do_terminate_cross_user_via_job_control_message.crush`
or similar; use whatever existing fixture this project's prior
termination tests used for a real multi-user scenario, or fall back to a
same-user invocation with signal delivery deliberately disabled/mocked out
if no real cross-user fixture exists, to prove the wire-message path alone
is sufficient without signal delivery's help.

- [ ] **Step 9: Run all four tests to verify they pass**

Run each `.crush` test individually as in Step 4.
Expected: PASS, all four, with the prefix-read test completing well under
its 5s bound.

- [ ] **Step 10: Confirm `do` still returns promptly without waiting for
  the whole remote process lifetime**

Re-run the existing `tests/users_do_unbounded_stream_returns_promptly.crush`
(from the earlier termination-fix work) and confirm it still passes
unmodified — this property must survive this rework.

- [ ] **Step 11: Run the full test suite**

Run: `cargo build && cargo test --no-fail-fast`
Expected: only the 2 known-flaky pty tests fail.

- [ ] **Step 12: Commit**

```bash
git add src/builtins/users.rs tests/users_do_response_stream_credit_round_trip.crush tests/users_do_unbounded_result_stream_prefix_read_returns_promptly.crush tests/users_do_forwarded_input_stream_credit_round_trip.crush tests/users_do_multiple_concurrent_streams_both_directions.crush
git commit -m "feat: make do's stdin/stdout long-lived and bidirectionally credit-aware"
```

---

### Task 6: `execute::pup_inner` — the remote-side mirror

**Files:**
- Modify: `crush-lang/src/execute.rs` (`pup_inner`)
- Test: covered end-to-end by Task 5's `.crush` tests (both sides of the
  same exchange); no additional golden tests needed here, but add a
  focused Rust-level test for the read-loop change itself.

**Interfaces:**
- Consumes: everything from Task 5 (this is the other half of the same
  exchange; `do`'s tests already exercise this side as a side effect).
- Produces: `pup_inner` no longer treats `source` as a one-shot read —
  later callers of `pup`/`pup_to` automatically get bidirectional,
  credit-aware behavior.

- [ ] **Step 1: Write a failing Rust-level test for the read loop staying
  alive past the initial command+input read**

```rust
#[test]
fn pup_inner_keeps_reading_source_after_the_initial_request_for_stream_control() {
    // Feed pup_inner a source that, after the initial marker+command+input
    // read, later writes a StreamControl frame; assert pup_inner's reader
    // actually consumes it (e.g. via a side channel/mock the test can
    // observe) rather than having already stopped reading source.
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p crush-lang pup_inner_keeps_reading -- --nocapture`
Expected: FAIL — confirmed by research, `source` is read exactly once
today and never touched again.

- [ ] **Step 3: Make `pup_inner`'s read of `source` long-lived**

After the initial marker+command+optional-forwarded-input read, don't
abandon `source` — keep reading it for the life of the exchange, routing
incoming `StreamControl` frames (about the response's own nested streams,
which this process is *sending*, so these are incoming grants/cancels for
streams it writes) to **the writer-side `Credit` ledger**
(`Exchange::with_credit`) for those streams — NOT `Dispatcher`, which is
reading-side only (see the correction in Task 5's Interfaces block above,
from Task 2's review) — and recognizing when `source` is itself carrying
the request-side's nested stream data (if the forwarded input contained
one) through the same multiplexed framing Task 5 established on the other
end.

- [ ] **Step 4: Emit request-side credit for the forwarded input's nested
  streams**

`pup_inner` is the *sender* of the response, so response-side
`RequestRows`/`CancelStream` are emitted by `do` and only *read* by
`pup_inner` (Step 3 covers that). The direction that's new here is the
mirror case: if the forwarded input contains a nested stream, `pup_inner`
is the *recipient* of that stream's data, so it's the one whose local
`Dispatcher` (per Task 2's top-up signal) needs to emit
`RequestRows`/`CancelStream` for it — written onto `destination` (stdout),
interleaved with the response frames already being written there, so they
travel back to `do`'s "sudo:stdout" reader (Task 5 Step 7 is what reads
them on that end).

- [ ] **Step 4b: Recognize an incoming job-control message and invoke the
  existing job-termination logic directly**

Per the design doc's revised "job control" section and Task 5 Step 8b:
`do` can no longer rely on signal delivery reaching this process in the
general (cross-user) case, so it now also sends job-control
(pause/resume/terminate) as a wire message on the same connection. The
long-lived read loop from Step 3 recognizes this message kind (alongside
`StreamControl`) and calls the same job-termination/pause/resume logic
this process's existing `SIGTERM`/`SIGHUP` signal handler already calls —
triggered by the message, not by the signal. Keep the signal handler
itself in place as an incidental fallback; just stop being the only path.

- [ ] **Step 5: Wire Task 3's violation response for this side**

On detecting a credit violation, stop participating and exit/error
cleanly (`pup_inner`'s existing error-propagation path, per the universal
"stop participating" rule) — no process-tree-kill available here, since
this side has no "child" of its own to kill in this relationship.

- [ ] **Step 6: Run test to verify it passes**

Run: `cargo test -p crush-lang pup_inner_keeps_reading -- --nocapture`
Expected: PASS.

- [ ] **Step 6b: Un-ignore and run Task 3's deferred violation test**

Remove the `#[ignore]` from
`pup_to_tears_down_the_exchange_when_the_request_side_oversends_a_forwarded_stream`
(added in Task 3 Step 1, deferred because it needed this task's
request-side framing). Run it now that the forwarded-input multiplexed
framing exists.

Run: `cargo test -p crush-lang pup_to_tears_down -- --nocapture`
Expected: PASS.

- [ ] **Step 7: Re-run all of Task 5's `.crush` tests**

These exercise both sides of the exchange together — confirm they still
pass now that `pup_inner`'s own half has real implementation behind it
rather than whatever stand-in Task 5 needed to get its own tests green in
isolation (if Task 5 was implemented against a not-yet-updated
`pup_inner`, this is where any mismatch surfaces).

- [ ] **Step 8: Run the full test suite**

Run: `cargo build && cargo test --no-fail-fast`
Expected: only the 2 known-flaky pty tests fail.

- [ ] **Step 9: Commit**

```bash
git add crush-lang/src/execute.rs
git commit -m "feat: make execute::pup_inner's read of source long-lived and credit-aware"
```

---

### Task 7: `$remote.exec`'s response-side rework

**Files:**
- Modify: `src/builtins/remote.rs` (`run_remote`)
- Test: `tests/pty_remote_exec_nested_stream_credit_round_trip.crush` (new,
  using this project's existing `ssh-service` test fixture)

**Interfaces:**
- Consumes: the same `StreamControl`/credit machinery from Tasks 2-4 — for
  the response streams this side reads, `Dispatcher::grant_credit`/`cancel`
  (emitting outgoing `StreamControl`); for anything this side is *sending*
  (none, for `remote.exec`'s response-only scope — see Step 6), incoming
  `StreamControl` would route to the writer-side `Credit` ledger instead
  (see the correction in Task 5's Interfaces block, from Task 2's review) —
  not relevant here since this task is response-side only, but don't
  default to `Dispatcher` for anything received if that scope ever
  expands.
- Produces: `run_remote`'s response reading no longer requires
  `channel.wait_close()` before any parsing begins.

- [ ] **Step 1: Write a failing test — a response's nested stream round-trips
  over the SSH fixture**

```
# tests/pty_remote_exec_nested_stream_credit_round_trip.crush
# (follow this project's existing pattern for tests using the ssh-service
# fixture — see other tests/pty_remote_*.crush for the exact setup)
$r := $remote.exec some_host {$struct.of x=$(seq 50)}
assert (($r.x | count) == 50) "expected all 50 rows of the remote nested response stream to arrive"
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo build && ./target/debug/crush tests/pty_remote_exec_nested_stream_credit_round_trip.crush`
Expected: FAIL — confirmed by research, the current full-buffer-then-parse
architecture can't support this at all.

- [ ] **Step 3: Remove the `channel.send_eof()`-then-buffer-then-parse
  structure**

Don't call `send_eof()` right after writing the command. Read the SSH
channel incrementally instead of into a `Vec<u8>` buffer, parsing frames as
they arrive — the SSH `channel` object already supports interleaved
read/write, so this becomes structurally the same shape as `do`'s
stdin/stdout pair, just both directions multiplexed over the one `channel`
object instead of two separate pipes.

- [ ] **Step 4: Wire response-side credit — emit `RequestRows`/`CancelStream`
  on the channel's write side, read response data on its read side**

Same responsibilities as `do`'s "sudo:stdin"/"sudo:control" (Task 5), just
both directions sharing one `channel` instead of two file descriptors.

- [ ] **Step 5: Wire Task 3's violation response**

On detecting a credit violation: close the channel and trigger
`channel.close()`'s existing remote-process-termination behavior (already
built — confirmed correct against the test fixture by earlier
termination-fix work), per the "trusted parent kills the child" rule.

- [ ] **Step 5b: Confirm (or fix) pause/resume job control's reliance on
  channel-level operations rather than signal delivery**

Per the design doc's revised "job control" section, `do`'s existing
signal-based job control has a real reliability gap in the general
(cross-user) case; `$remote.exec` was likely never exposed to that
specific gap, since its existing termination path already uses
`channel.close()` (an SSH-protocol-level action, not an OS signal) rather
than anything requiring a local UID match. Confirm this: check whether
`remote.exec`'s existing pause/resume mechanism (from earlier session
work) also operates purely at the channel/protocol level, or whether it
relies on something SSH-signal-based that a typical SSH server doesn't
reliably honor. If the latter, give it the same wire-multiplexed
job-control message treatment as Task 5 Step 8b/Task 6 Step 4b, carried
over this `channel` instead of a separate pipe. If the former, no change
is needed here beyond confirming it with a test.

- [ ] **Step 6: Explicitly do not implement forwarded-pipeline-input
  streaming for `$remote.exec`**

Confirmed by the design doc and research: `$remote.exec` doesn't forward
pipeline input today at all. Don't add it as part of this task — only the
response side changes.

- [ ] **Step 7: Run test to verify it passes**

Run: `cargo build && ./target/debug/crush tests/pty_remote_exec_nested_stream_credit_round_trip.crush`
Expected: PASS.

- [ ] **Step 8: Re-run the existing `remote.exec`/termination tests**

Confirm the job-control/termination behavior from earlier this session
(pause/resume, terminate-kills-remote-process) still passes unmodified in
meaning after this architectural change.

- [ ] **Step 9: Run the full test suite**

Run: `cargo build && cargo test --no-fail-fast`
Expected: only the 2 known-flaky pty tests fail.

- [ ] **Step 10: Commit**

```bash
git add src/builtins/remote.rs tests/pty_remote_exec_nested_stream_credit_round_trip.crush
git commit -m "feat: make remote.exec's response reading incremental and credit-aware"
```

---

### Task 8: `crush-restricted-lang` — reject nested stream columns at the type level

**Files:**
- Modify: `signature/src/restricted_signature.rs`
- Test: a compile-fail-style test following this crate's existing pattern
  (per CLAUDE.md: `signature/src/lib.rs`'s own tests call
  `signature_real()`/the restricted equivalent directly and check
  `Result::is_err()` rather than using `trybuild`, since macro expansion
  needs a real `crate::lang` alias to resolve — follow that same pattern
  here, calling `restricted_signature_real()` directly)

**Interfaces:**
- Consumes: nothing from earlier tasks — this is fully independent of
  Tasks 1-7 and could be done in parallel if using subagent-driven
  execution, since it touches a completely different crate.
- Produces: a macro-expansion-time error for any `#[restricted_signature(...)]`
  struct declaring a stream field whose column types aren't all primitive.

- [ ] **Step 1: Write a failing test — a nested (non-primitive) stream
  column is rejected at macro-expansion time**

```rust
#[test]
fn restricted_signature_rejects_a_struct_typed_stream_column() {
    // Construct the same kind of struct restricted_signature.rs's own
    // existing tests use (per the pattern at signature/src/lib.rs), but
    // with a stream-typed field whose declared column type is itself a
    // struct/list/dict/stream (non-primitive). Call
    // restricted_signature_real() directly and assert Result::is_err().
}

#[test]
fn restricted_signature_accepts_a_primitive_only_stream_column() {
    // The same shape, but with only primitive column types (string,
    // integer, float, bool, etc.) — assert Result::is_ok(), confirming
    // this isn't accidentally over-broad.
}
```

- [ ] **Step 2: Run tests to verify they fail/aren't meaningful yet**

Run: `cargo test -p signature restricted_signature_rejects -- --nocapture`
Expected: the rejection test FAILs (no such check exists yet); the
acceptance test may already pass (confirm it does, so Step 2 of this pair
isn't accidentally testing nothing).

- [ ] **Step 3: Add the column-type check to `restricted_signature_real`**

At macro-expansion time, for every field whose declared type is a stream
(table or binary), walk its column types and reject (return a macro
compile error) if any column type is itself non-primitive
(struct/list/dict/nested-stream).

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p signature restricted_signature_rejects -- --nocapture`
Expected: PASS, both tests.

- [ ] **Step 5: Run the full test suite**

Run: `cargo build && cargo test --no-fail-fast`
Expected: only the 2 known-flaky pty tests fail — and confirm this doesn't
break any *existing* native command's signature (native-procs,
native-threads, native-ping all already declare primitive-only stream
columns, per the design doc's premise, but verify directly rather than
assume).

- [ ] **Step 6: Commit**

```bash
git add signature/src/restricted_signature.rs
git commit -m "feat: reject non-primitive (nested) stream columns in crush-restricted-lang signatures at macro-expansion time"
```

---

## Notes for whoever executes this plan

- Tasks 1-4 are a strict sequence (each depends on the prior). Task 8 is
  fully independent and can run in parallel with any of them if using
  subagent-driven execution. Tasks 5-7 each depend on Tasks 1-4 but are
  otherwise independent of each other in principle — in practice, Task 6
  is the direct counterpart to Task 5 (same exchange, two processes), so
  expect to resume/revisit Task 5's implementer when writing Task 6, or
  have the same implementer do both back to back, rather than treating
  them as fully separable.
- Given how much adversarial review the push-based predecessor needed (4
  full rounds, catching a data-corruption race, unbounded memory growth, a
  regression breaking ordinary use, and a resource leak — none of which
  the original implementer's own testing caught), budget for the same
  pattern here: a fresh, adversarial review after Task 2 (the core credit
  model) and again after Tasks 5-7 land, not just a final pass at the very
  end. Don't assume this design is simpler just because it has a cleaner
  invariant on paper — the threading rework in Tasks 5-7 is exactly the
  kind of concurrent code that benefited most from adversarial review last
  time.
