# Native command & pup error/log propagation — design

## Intent and why

Today a native command (`native-procs`, `native-threads`, `native-ping`, and any
future one) and a pup-executed closure (`$users.me.do`, `$remote.exec`) have no
shared, reliable way to report *why* they failed, nor to emit non-fatal
diagnostics while running. Concretely, as of this writing:

- `TableStreamFrame`/`BinaryStreamFrame` already carry an `error` oneof arm, but
  it's a bare `string` — all `CrushErrorType` information is discarded on
  arrival; the reader always reconstructs a hardcoded variant (`data_error`),
  never the original one.
- `NativeCommandResponse` has the same bare-string error arm for top-level
  (pre-stream) failures. The pup protocol has **no equivalent at all** — a
  pup-executed closure's top-level failure (before producing any stream) is
  invisible at the wire level; `$users.me.do` never even inspects the child's
  exit status.
- There is no way to report a non-fatal diagnostic ("warning"/"log") at all,
  from either mechanism, at any point in a response.
- A child that dies mid-stream (crash, SIGSEGV, SIGKILL, an unanticipated
  panic) is, today, indistinguishable from a clean, successful end of stream —
  the reader's `Ok(None) => return Ok(())` doesn't check exit status at all.

This work gives both native commands and pup one shared mechanism for: a
structured error (an error-type code plus a message) at any point before,
during, or after a response's data — regardless of whether that response is
an atomic value, a table stream, or a binary stream — and a lightweight,
repeatable, non-fatal log message usable the same way. It explicitly reuses,
rather than redesigns, the pipeline's existing cancellation plumbing
(`Job::eval`'s `Err` propagation, `spawn_child_wait`'s
`StreamControlMessage::Terminate`) and the already-incremental, frame-based
nature of table/binary streams.

## Goals

- A command (native or pup) can fail at any time — before any output,
  mid-stream, or after all output has been sent — and have that failure
  propagate as a real `CrushError` with a specific `CrushErrorType`,
  cancelling the pipeline, for any output type (atomic value, table_stream,
  binary_stream).
- The same mechanism, and the same wire message shapes, are used by native
  commands and by pup (`$users.me.do`, `$remote.exec`) — no parallel,
  divergent implementations.
- A command can emit zero or more non-fatal log messages (message + level) at
  any point in its response, for any output type, surfaced through the
  existing `Warning`/log-printing machinery.
- Streaming stays genuinely incremental: nothing buffers a whole stream to
  detect a trailing error; an error or log frame is just another frame in the
  existing sequence.
- Exit status becomes a real signal the host actually uses: the backstop for
  any failure that never produced a structured error (an unanticipated crash,
  OOM-kill, SIGKILL, or any other scenario nobody wrote explicit handling
  for).

## Non-goals / anti-goals

- **Not** runtime-enforcing a native command's declared output type against
  what it actually sends (unchanged from the existing, explicit
  "advisory only" decision for native-command output types).
- **Not** attempting to catch or convert every conceivable crash mode
  (panics, signals, OS-level failures) into a graceful in-band error frame —
  the exit-status backstop exists specifically so this isn't necessary; trying
  to guarantee a graceful frame before every possible process death is a
  losing, unnecessary effort.
- **Not** changing how `verify_exec_file`/TOCTOU-safe-exec checks work —
  those run in the parent process before any child is spawned and are
  already ordinary, synchronous `CrushError` returns; out of scope.
- **Not** downgrading any hardening failure to a non-fatal log, for either
  `drop_to_real_identity` (privilege drop) or `harden_resource_limits`
  (rlimit hardening) — both stay unconditionally fatal, with no exceptions.
  An earlier draft of this design carved out "the rlimit change would only
  have been a widening/increase over an already-stricter current limit" as a
  non-fatal case, but that requires classifying *why* a `setrlimit` call
  failed — and that classification is itself racy: `harden_resource_limits`
  already clamps every target to never exceed the limit it read via
  `getrlimit` (`clamp_target`, `crush-restricted-lang/src/hardening.rs`), so
  by the time `setrlimit` actually runs, a failure can only mean something
  changed the effective limit in the window between the two calls, or some
  other OS-level rejection — not "it would have been an increase" in any
  reliable sense. Trying to tell a benign cause from an attacker-influenced
  one after the fact is exactly the kind of assumption this project doesn't
  make: treat every hardening failure as fatal, uniformly, rather than
  trusting a failure-reason classification that could itself be gamed.

## Constraints

- Reuse, don't replace: `TableStreamFrame`/`BinaryStreamFrame`'s existing
  oneof-per-frame design (already incremental, already shared between native
  commands and pup when a pup closure's return value is a stream);
  `Job::eval`'s existing `Err`-propagation/pipeline-cancellation semantics;
  `spawn_child_wait`'s existing `StreamControlMessage::Terminate`-based
  child-process teardown. None of these need redesigning, only a richer
  payload riding on top of what already exists.
- `CrushErrorType` already has a stable string label per variant via
  `type_name()` (already used for `Thrown`/`External`) — reuse that as the
  wire "code" rather than introducing a second, parallel numeric enum that has
  to be kept in sync by hand.
- `Warning` (`crush-lang/src/state/warning.rs`) already has exactly the shape
  needed on the host side: `message`, `command: Option<String>`,
  `source: Option<Source>`, `timestamp` — all host-filled except `message`.
  The wire payload for a log only needs `message` plus the new `log_level`;
  the host fills in everything else exactly as it does today.

## Decisions made (the "how", as decided)

**Error wire shape.** `TableStreamFrame.error`, `BinaryStreamFrame.error`, and
`NativeCommandResponse.error` all change from `string error` to a shared
`Error { string code; string message; }` message (new message type in both
`crush.proto` and the narrower `crush_restricted.proto`). `code` is
`CrushErrorType::type_name()`'s existing stable string. On the reading side, a
small code→constructor lookup reconstructs the right `CrushErrorType`
variant; an unrecognized code (e.g. a newer crush talking to an older one, or
vice versa) falls back to the existing `External(code, msg)` variant rather
than failing to deserialize at all.

**`RestrictedError` gains a small set of named variants, mirroring a subset
of `CrushErrorType`, instead of staying a bare message string.** The write
side for `native-procs`/`native-threads`/`native-ping` currently has nothing
to derive a wire `code` from — `RestrictedError` is just a `String`. At
minimum it gains an `InvalidData` variant (mirroring `crush-lang`'s own
`data_error`) and an `IoError` variant; further variants are added as real,
concrete needs arise, not sized to mirror `CrushErrorType` in full — this is
a deliberate, narrow widening of a crate whose whole design is a minimal
attack surface, not a reopening of that minimalism. Each variant maps
directly to the matching `CrushErrorType` code on the wire; a restricted
command error that doesn't fit any existing variant still needs a sensible
fallback (e.g. `InvalidData`) rather than blocking on a new variant being
added first.

**Pup gets a top-level error frame it doesn't have today.** A new top-level
`Error` frame (same shape as above) is added to the pup protocol, read by
`$users.me.do`/`$remote.exec`'s own response-reading code, so a
pup-executed closure's top-level failure (before producing any stream) is
reported with the same fidelity a native command's `NativeCommandResponse.error`
already has, instead of being invisible at the wire level.

**Every top-level, single-shot response frame gets the same "zero-or-more
Log, then one terminal frame" treatment — not just the atomic value case.**
This applies uniformly to three things that are all, today, exactly one
frame written once after everything is already decided: `NativeCommandResponse`'s
own `oneof{ok, error}`, `RestrictedCommandResponse`'s equivalent, and (for an
atomic int/string/struct/... output specifically) the final `SerializedValue`
itself. Each becomes: zero or more `Log` frames, then exactly one terminal
frame (the existing `ok`/ `Error` outcome, or, one layer further in for an
atomic value, the `Error` message above or the `SerializedValue` itself).
This is what satisfies the original goal of being able to log before,
during, or after *any* output type, including an atomic one — a command
that wants to emit a diagnostic before it has even decided whether it will
succeed can do so without `NativeCommandResponse`/`RestrictedCommandResponse`
itself needing a second, separate reporting path. There is deliberately no
"error after a
successfully-returned atomic value" case — once the single value is sent, the
response is complete; this isn't a gap, it's that there's no meaningful
equivalent of "after the last row" for something that was never a sequence of
anything.

**New repeatable Log frame.** A new `Log { string message; LogLevel level; }`
frame (`LogLevel`: `Debug` / `Info` / `Warning` — deliberately no
`Error`/`Critical` level, to avoid reading as the same concept as a
`CrushError`, which stays the sole channel for anything that actually aborts
a pipeline) can appear any number of times, anywhere in a response's frame
sequence (before/during/after table or binary stream data, or before the
terminal frame of an atomic response), for both native commands and pup. The
host converts each into a `Warning` (its own eventual rename to `Log` is a
separate, later step, not part of this work) by filling in
`command`/`source`/`timestamp` locally exactly as it does today; only
`message` and the new `log_level` field travel over the wire. `Warning`
itself gains a `log_level` field; every existing call site that doesn't
specify one defaults to `Warning` level, so existing behavior is unchanged.

**Exit-status backstop, host-side, unconditional.** After any native-command
or pup-child response finishes — whether that's a clean atomic/table/binary
response, a stream that ended early, or zero bytes ever written — the host
checks the child's exit status. Any nonzero/signal-killed exit synthesizes a
new `CrushErrorType::ExecutionError(String)` variant with a message like
`"Unexpected exit status for command \`procs\`"`, **unless** a structured
`Error` frame was already received for this response, in which case that
structured error is used instead — the specific error wins when one was
given; the exit code is the trigger for "something is wrong," not a
replacement for an explanation the command already gave. This uniformly
replaces today's two separate, weaker mechanisms: the "zero bytes read →
generic `data_error`" check for a child that never responds at all, and the
complete absence of any check for a child that dies partway through a stream
(today genuinely indistinguishable from a clean, successful EOF).

Ordering matters here and is itself a decision, not left to the builder:
today's existing readers (`NativeCommand::eval`, and `$users.me.do`'s own
stdout-reading thread) deliberately hand the stream back to the caller
*before* the child's `wait()` resolves, specifically to avoid deadlocking on
a stream larger than the pipe's own internal buffering — this is correct and
stays unchanged. The "did we see a structured `Error` frame" flag is
therefore written by whichever background thread is actually draining that
response (the table/binary-stream reader thread, or the atomic-response
reader), as the very last thing it does before returning. The backstop reads
that flag only after **both** that reader thread has been joined **and**
`wait()` has resolved — joining the reader thread first is what makes the
flag race-free, since nothing else ever writes it. Consulting it any earlier
(e.g. right after `wait()` alone, before the draining thread is known to be
done) would silently lose the race against the policy above for the
ordinary streaming case, not just an edge case.

**No hardening carve-out.** Both `harden_resource_limits` and
`drop_to_real_identity` stay exactly as fatal as they are today (see
Non-goals above for why) — this design adds no new way for either to become
non-fatal. They still benefit from the general infrastructure elsewhere in
this design (e.g. their existing fatal failure is reported through the
richer `Error{code,message}` instead of a bare string, same as any other
pre-output failure), just not from a special case that changes their
severity.

**In scope: `crush-restricted-lang`'s own producer/consumer channel
(`RestrictedTableInput`/`RestrictedTableOutput`) must grow the ability to
carry a `Log`/`Error` message, not just a row.** Today that channel can only
carry `Ok(row)` or a plain, disconnect-shaped failure — a real mid-stream
failure is only ever caught today via the producer thread's own panic plus
the caller's `JoinHandle::join()`. Giving `native-procs`/`native-threads`
(not just `native-ping`) the ability to *deliberately* emit a mid-stream
`Log` or `Error` — e.g. "row 47 failed to enumerate, here's a Warning, the
rest of the stream continues" — requires widening this channel's message
type accordingly. This is a real, in-scope part of the work (it's exactly
the "partial-failure-but-continue" case this whole design exists to cover),
not an incidental detail.

## What's left to the builder

- Exact proto message/field naming for `Error`/`Log`/`LogLevel` in both
  `crush.proto` and `crush_restricted.proto` (keeping field numbers
  compatible between them the same way the existing schemas already do).
- The exact code→`CrushErrorType`-constructor lookup table (mechanical, one
  entry per existing variant that has a stable, reconstructible shape;
  variants that wrap a third-party error type that can't be reconstructed
  from a bare string fall back to `External` like any unrecognized code
  would).
- The exact flag/field used to track "a structured `Error` frame was received
  for this response" (written by the draining reader thread as its last act
  before returning; see the ordering rule above for when it's safe to read).
- Threading a `GlobalState`/`Printer` reference (or a lighter log-sink
  callback) through the detached reader call chain
  (`deserialize_reader`/`read_native_response`/`read_table_stream`/
  `read_binary_stream`, and the pup-stream-reader thread they spawn) so a
  `Log` frame observed there can actually become a `Warning` — none of these
  currently have one, since they run detached from the `CommandContext` that
  originally issued the call. `command`/`source` for that `Warning` come from
  the call site that dispatched the native-command/pup invocation in the
  first place (where a `CommandContext` is still in hand), threaded down
  alongside whatever carries the `GlobalState` reference.
- Whether the `Log`/`Error` frame types need their own dedicated oneof arm
  added to `StreamHeader`/`TableStreamFrame`/`BinaryStreamFrame`'s existing
  oneofs, or a wrapping envelope message — a schema-level implementation
  choice that doesn't change any of the decisions above.
- Test strategy per CLAUDE.md's stated preference (plain
  `.crush`/`.crush.output` golden tests wherever the behavior is observable
  from a running script; Rust-level tests reserved for things only reachable
  there, e.g. the code→variant lookup table itself, or exercising the
  exit-status backstop by having a test fixture command deliberately exit
  nonzero without ever writing a response).
