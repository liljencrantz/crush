# Pull-based flow control for pup's nested streams — design

## Intent and why

Earlier this session, pup (crush's wire protocol, used by `$users.me.do`,
`$remote.exec`, `$pup.to`/`$pup.from`) was changed so that a stream nested
anywhere in a value — a struct field, a list/dict element, a table cell, a
command argument — is sent live, multiplexed over the connection, instead of
being eagerly drained into a concrete value first. That fixed the original
bug (`$struct.of x=$(seq) | $users.me.do {...}` hanging forever, because
`$(seq)` with no arguments never ends and the old code had to fully read a
nested stream before it could write anything).

That fix is a **push** model: the sender reads from its own local stream as
fast as it can and writes frames for it, and the reader buffers whatever
arrives. This immediately created a new problem: if one stream in a value is
read quickly while a sibling sits unread, the sender keeps pushing the
unread sibling's data regardless, and the reader has nowhere to put it
except an unbounded in-memory queue. Measured concretely during review: an
unread sibling stream grew a receiving process's memory by roughly 2 GB per
second.

Three fix rounds tried to contain this with a **cap**: queue up to some
limit (first counted in decoded rows, then corrected to counted in encoded
bytes once the row-count version was found to fail ordinary, non-adversarial
use — a plain two-field, 300k-row struct read in the normal field-by-field
order), and fail the offending stream once the limit is hit. Each round
fixed a real bug, but the approach itself has a structural flaw, identified
during design review of a proposed next step (reusing the response pipe to
also carry backpressure for the request): **a reactive signal (pause, or "you
exceeded the cap, you're cut off") has to travel through the same channel
that is already congested with the data it's supposed to be regulating.**
Under exactly the conditions where the signal matters most — the channel
already backed up — it is least likely to arrive in time, and by the time a
cap notices anything, the channel has already absorbed whatever congestion
was going to happen. In the worst case, if progress on one stream structurally
depends on a signal that can't get through because an unrelated stream has
already saturated the shared channel, the result is a genuine deadlock, not
just degraded throughput.

This document replaces the cap with a **pull** model: nothing is ever sent
unless it was explicitly asked for. The structural guarantee this buys is
that there can never be more data in flight than what the recipient itself
chose to request, so there is nothing for an unrequested backlog to build
up into, and no reactive signal that has to fight through a congested
channel to matter. The failure mode under recipient overload becomes
starvation (the recipient stops asking, the sender has nothing to send,
the stream stalls) rather than overload (data keeps arriving regardless).

## Goals

- Flow control that cannot deadlock, under adversarial or merely overloaded
  conditions, by construction rather than by tuning a threshold.
- Applies uniformly to every nested stream position in a `do`/`$remote.exec`
  exchange, in both directions: a response's nested streams (remote →
  local, the case that motivated this) and forwarded pipeline input
  (local → remote). Anything built on `crush-restricted-lang` is explicitly
  out of scope — see "Scope" below.
- A simpler invariant than the push+cap scheme: the recipient is always
  structurally in control of how much of any given stream is in flight.
- Early, unambiguous detection of a misbehaving peer — the instant it sends
  more than it was ever granted — rather than a threshold crossed after
  some amount of silent, unrequested accumulation.

## Non-goals

- Reconsidering the closure-capture stream ban (any stream reached through
  a closure's *captured scope*, as opposed to an explicit argument, is
  unconditionally refused when the closure is sent over pup). That rule is
  unrelated: it exists because the capture-filtering logic cannot reliably
  tell "the closure actually uses this" apart from "this is merely
  reachable," not because of any transport limitation. This design does not
  touch it.
- Backward wire compatibility with the push-based framing this replaces.
  `do` always spawns `current_exe()` (guaranteed same binary), so there is
  no version-skew concern there. `$remote.exec` is different — see
  "Scope: full crush-lang processes only" below.
- Tuning the sliding-window size, or building anything adaptive. Start with
  a fixed constant; revisit only if it turns out to matter in practice.
- Nested streams in `crush-restricted-lang` (the minimal wire library
  native-command binaries are built on) — see "Scope" below. None of this
  design's machinery needs to be implemented there at all.
- A pup wire-format version field. Real version skew between a local
  `crush` and whatever's installed on a remote host via `$remote.exec` is
  an eventual, legitimate concern, but there is no 1.0 release yet and
  nothing today depends on cross-version compatibility — accepted as
  unsupported for now. **Before any first proper release, pup needs an
  explicit version field** so this can be detected and handled properly;
  track that as separate, future work, not part of this change.

## Scope: full crush-lang processes only, and only nested streams

Two scope-narrowing decisions, both load-bearing:

**The top-level stream needs no credit layer of its own.** There is only
ever one top-level stream per exchange, so the sibling-contention problem
that motivates everything else in this document doesn't apply to it — it
can simply rely on the underlying pipe's own OS-level backpressure (a write
blocks once the pipe's kernel buffer is full; the reader drains it at
whatever pace it actually reads). Layering `RequestRows` on top of that
would be redundant. **Only *nested* streams get the new pull mechanism**:
an ordinary top-level table response still carries no credit of its own,
and is never itself subject to `RequestRows`/cancellation.

That said, "no credit of its own" turned out not to mean "wire-shaped the
same as before" inside `do`/`$remote.exec` specifically, once their write
side became long-lived and credited (Task 5/6): `begin_long_lived_write` serializes
*every* response through the same generic `StreamRef`-based nested-stream
framing, even a bare top-level stream, specifically so it can share one
`run_mux` loop with the control traffic this document introduces (job
control, response credit) — see that function's own doc comment. So a
top-level stream through `do`/`$remote.exec` is wire-shaped like a nested
stream under the hood (and, concretely, the response header is always
`StreamHeader::Value`, never the old dedicated `Table`/`Binary` shapes) even
though it is still never credited. Outside `do`/`$remote.exec` -- a plain
local pipeline, `$pup.to`/`$pup.from`, or a bare `binary_stream` pipe -- the
original statement still holds unchanged.

**`crush-restricted-lang` itself is entirely out of scope — not "native
commands" as a category.** `crush-restricted-lang` must not support nested
streams at all: a stream used as its input or output may only have
primitive-typed columns — no struct/list/dict/nested-stream columns, so no
nesting is ever possible. Enforce this as a type-level restriction wherever
a signature built on this library is declared.

Today this happens to mean *every* native command (native-procs,
native-threads, native-ping, and any future one), because every current
native command is a setuid binary, and setuid binaries are required to use
`crush-restricted-lang` for security reasons — a separate, already-existing
policy, not something this design imposes. But that's a consequence of
today's setuid-implies-restricted-lang rule, not a permanent property of
"native command" as a concept: a future native command built on full
crush-lang instead (e.g. a non-setuid one, if that ever exists) could
support nested streams and this whole mechanism just like `do`/`$remote.exec`
do. The exclusion is `crush-restricted-lang`, full stop — whatever happens
to be built on it today or later inherits the exclusion only because it's
built on that library, not because it's a "native command."

Because nesting is disallowed by construction in `crush-restricted-lang`,
every stream it deals with is already "top-level" in the sense above, and
needs none of this design's machinery — no `RequestRows`, no
`CancelStream`, no multiplexed framing. This keeps its minimal attack
surface exactly as minimal as it already is, and avoids breaking
already-installed native binaries built on it, which was a real concern
raised during review.

Everything else in this document — request and response, both directions,
symmetrically — applies only to pup exchanges between two full crush-lang
processes: `do` and `$remote.exec` today.

## The model

**Credit, not pause.** For every stream, in either direction, the sender
tracks remaining granted-but-undelivered credit and never sends past it.
The recipient grants credit by sending a `RequestRows{stream_id, count}`
message — "send up to `count` more rows (or chunks, for a binary stream) of
this stream." A stream starts with **zero** implicit credit: the sender
sends nothing, not even a first row, until the recipient has explicitly
asked. There is no separate pause/resume message; the sender is simply never
in a state where it has anything to send without being asked, so "pause" is
not a distinct event, it's just what already-zero credit looks like.

**Batched top-ups, not a continuously-maintained target.** On seeing a
stream declared (its `StreamRef` placeholder), the recipient immediately
requests **32**. It does not try to keep exactly some target buffered at
all times; instead, every time it has *read* 16 rows since the last
request, it issues one more `RequestRows{stream_id, 16}`. This batches what
would otherwise be frequent small requests into one-sixteenth as many
messages, and — just as importantly — lets the sender write a reasonably
sized chunk of frames each time it's granted credit, rather than being
granted one or two rows at a time and forced into tiny writes, which
matters a lot for small rows (`seq`-sized rows are a few tens of bytes each;
writing them one at a time per grant would be dominated by per-write
overhead). At steady state this keeps outstanding credit oscillating
between roughly 16 and 32 rows, never requiring a request after every
single row.

**32 outstanding is also the hard ceiling, and the credit-violation
boundary.** Under correct behavior the recipient never grants more than 32
rows outstanding at once (an initial 32, or 16 remaining plus a fresh grant
of 16). So a sender that ever has more than 32 of a stream's rows buffered
on the recipient's side has necessarily sent beyond what was ever granted —
an unambiguous protocol violation, handled exactly as described under
"Credit violation is terminal" below. 32 and 16 are deliberately simple,
concrete starting constants (not the result of measurement) — tune later if
needed, but implement with these exact numbers first.

**`end_of_stream`, a new terminal variant.** The existing per-stream frame
body (row / error) gains a third variant, `end_of_stream`: no more rows will
ever be sent for this stream id. This matters specifically *because* the
model is pull-based: in the old push model, "the sender just stopped
sending" was itself a usable, if slightly ambiguous, signal that a stream
had ended. In a pull model, a stream that is merely slow and a stream that
is permanently exhausted look identical from the outside unless there is an
explicit marker — the recipient needs to know definitively that it should
stop issuing requests for a given stream id. (`StreamFrame`/`TableStreamFrame`
already have a terminal `bool end = 5` field — reuse it rather than adding a
new one, unless implementation turns up a reason not to.)

**`CancelStream{stream_id}` — the recipient telling the sender to stop,
the mirror image of `RequestRows`.** The design was missing this until
review caught it: `RequestRows` and `end_of_stream` cover "send more" and
"sender says I'm done," but nothing covered "recipient says stop, I'm not
reading this anymore." Without it, two real cases break:
- Stopping early on a stream the recipient no longer wants (`| head 5` on
  something backed by an unbounded producer) has no way to signal that —
  the sender just keeps waiting for more `RequestRows` that will never come,
  and the stream (and whatever resources its own producer holds) never gets
  released.
- The existing exit-status backstop (`ResponseContext::finish_exchange`)
  works today by draining the rest of a response so the writer can finish
  and its process can exit. Under pure pull, "drain" would mean granting
  unlimited credit — which never finishes for a genuinely unbounded stream,
  so the child never exits and `do` never gets a status.

`CancelStream` fixes both: on receiving it, the sender abandons that
stream — stops producing it, releases whatever local resources it held,
and the exchange can finish without needing to actually transmit the rest
of that stream's data.

**Cancellation and end-of-stream both propagate through ordinary channel
closure, not through bespoke signaling.** Lean on the channel runtime's own
resource accounting rather than inventing a parallel notion of "is anyone
still interested":
- On the *receiving* side, the dispatcher writes each decoded row into a
  local channel feeding whatever is actually holding the stream value (the
  caller's own handle, or a nested consumer reading it). If that write ever
  fails, there is no longer anyone on the other end — the local handle was
  genuinely dropped, not merely "not read at this particular instant." That
  failure, and only that failure, is what triggers sending an outgoing
  `CancelStream`. This is deliberately not a timing judgment: a stream the
  caller hasn't gotten around to reading yet, but still holds a live handle
  for, is not cancelled just because some other, unrelated event happened
  to run first.
- On the *sending* side, receiving an incoming `CancelStream` simply closes
  the local channel between the pump and that stream's actual producer.
  Closing it is sufficient — the producer's own send calls fail the normal
  way a disconnected receiver already causes them to fail, with no separate
  "please stop" API needed.
- `end_of_stream` works the same way in the opposite direction: on receipt,
  close the corresponding local channel and let that thread end. A closed
  channel becomes the one, uniform signal for "this stream is over,"
  whether that's because it finished naturally or because it was abandoned.

This reworks what `finish_exchange` means, compared to earlier drafts of
this document: it is not a function that enumerates every open stream and
unilaterally decides which ones to cancel on ordinary completion — by the
time it would run (after the result has already been forwarded to the
caller), it no longer holds the authoritative handles to anything, so
there is nothing it could correctly drop without guessing at the caller's
future intent.

**`do`'s reported `$status` is decoupled from the spawned process's actual
exit — it comes from the closure's own outcome, not from forcing the
process to have already terminated.** The closure's own `ok`/`error`
outcome is already fully known as soon as the result arrives, independent
of any nested stream's lifetime (see the live-producer-tracking section
above). Define `$status` from that outcome directly. The existing
exit-status-backstop override (a nonzero/signal exit overriding an
apparently-`ok` result, e.g. `sudo` itself failing after already relaying
a valid response) becomes a **non-blocking, best-effort** check: poll
whether the process has *already* exited (e.g. `try_wait()`, never
`wait()`) and apply the override only if so; if it's still legitimately
running — most commonly because it's still serving a nested stream the
caller hasn't read yet — skip the override and trust the closure's own
outcome, rather than blocking until it eventually exits (which, for a
response holding a live, lazily-read stream, may be an arbitrarily long
time, or never). This is a deliberate, narrow loss of coverage: a `sudo`
(or equivalent) failure that happens *after* relaying an apparently-`ok`
result, while a caller is still deciding whether to read a returned
stream, won't be caught. Accepted as the right trade for not forcing a
live stream to be torn down, or `do`'s own completion to block
indefinitely, just to catch that one narrow case. This changes only the
`exit_check` closure `do`/`$remote.exec` pass into the existing, shared
`apply_exit_status_backstop` — that function itself, and its use by plain
external commands (out of scope here), are unaffected.

`finish_exchange`'s existing unconditional-cancel implementation is not
discarded — it's repurposed for a different, narrower trigger where
guessing the caller's intent is no longer the concern: **explicit job
termination.** When a `do`/`$remote.exec` job is actually killed (the
user runs `terminate`, Ctrl-C, etc. — see the job-control section above),
there is no "the caller might still want this" question to preserve,
since the whole job is being torn down regardless. That is where
unconditionally cancelling every still-open stream belongs — wired
alongside the job-control-as-wire-message work, not into the ordinary
completion path.

**`do`'s own worker threads must not be tagged with its containing job's
id once they outlive that job's own synchronous result.** This is a
separate, deeper layer from the two points above, found only once they
were fixed: crush's job-tracking already defers joining a stream's own
producer thread until the stream is actually drained or dropped (this is
precisely how `$foo := $(files)` already returns promptly today, even
though `files` itself never finishes) — but that deferral is keyed to the
*thread that produced the value itself*, not to the job id generally. An
ordinary streaming command has exactly one thread tagged with its job id,
and that thread is the one the deferral applies to. `do` is different only
by accident of its own implementation: it spawns four threads
("sudo:stdin"/"sudo:stdout"/"sudo:stderr"/"sudo:control") and tags all
four with its one containing job id. Two of them ("sudo:stdout",
which sends the result, and "sudo:stdin") finish quickly and have nothing
further to do, matching the ordinary case; the other two legitimately keep
running for as long as an unread nested stream is still being served
("sudo:stderr" blocks on the child's stdout — wait, stderr — until the
child actually exits; "sudo:control" depends on it). Tagging all four
under one job id means the job's own join waits on the slow ones too,
even though they have nothing to do with that job's own synchronous
result. The fix is to stop doing that: tag only the fast threads with
`do`'s containing job id, and tag the slow ones onto the *nested stream's
own* producer-job tracking instead (the same `with_producer_job`/
`set_producer_job` mechanism an ordinary command's own producer thread
already uses), so they're joined lazily, only when and if that nested
stream is actually drained or dropped — exactly mirroring how `$(files)`
already behaves, with no change needed to the job-completion machinery
itself.

**One-way transports (`$pup.to`/`$pup.from` writing to or reading from a
file, or a bare `binary_stream` pipe) materialize instead.** These have no
live peer on the other end to request credit from or grant it to — a pure
pull writer would wait for credit forever. Since there's no second party to
coordinate with, fall back to the simple, existing behavior: materialize a
nested stream before writing it to a file. This doesn't reintroduce the
original hang-on-unbounded-stream problem in a new way, because a file
target is already an inherently bounded use case — writing a genuinely
infinite stream to a file was never going to finish regardless of whether
it's materialized first or streamed incrementally, so materializing here
trades nothing away that streaming would have saved. Only live,
bidirectional exchanges between two processes (`do`, `$remote.exec`) get
the new pull-based treatment.

**Every direction, every position, symmetrically — within scope.** The same
mechanism (declare via `StreamRef`, grant credit via `RequestRows`, deliver
rows up to granted credit, terminate via `end_of_stream`/`CancelStream`)
applies to both directions of a `do`/`$remote.exec` exchange:
- A response's own nested streams (remote → local — the original,
  already-built case, now reworked from push to pull).
- Forwarded pipeline input (local → remote) — this means the request side
  of pup (currently serialized by `write_pup_command`/`serialize_writer_sync`
  with no streaming story at all) needs to go through the same
  `StreamRef`-plus-multiplexed-framing machinery the response side already
  has, not a separate, simpler path.

This does **not** extend to anything built on `crush-restricted-lang` — see
"Scope" above. That library keeps the simpler rule: no nested streams at
all, enforced at the type level rather than refused at runtime. Today that
means every native command; it's not a statement about native commands as
such.

**The underlying connection stays open until every live producer is done —
the "main job" is just one more entry in that same set, not a special
case needing its own signal.** An exchange's response is not only "a bag
of nested streams" — the response's own top-level outcome (`ok`/`error`,
sent exactly once before any of the value's own nested-stream data starts
flowing) is itself a producer, in exactly the same sense a nested stream
is: something the recipient is waiting on, that becomes "done" the moment
its one terminal frame is sent. Track every live producer — the main job's
own outcome slot, plus every nested stream currently declared — in one set,
and don't close the underlying connection/process until that set is empty,
even if some of its members (the top-level outcome, or a nested stream
that happens to finish quickly) are already done while others aren't.

This resolves a question an earlier draft of this document left open — an
explicit "main job ended" message is not needed as a new, separate
construct. Consider `$struct.of a=$(files)`, where `struct.of` returns at
once: the main-job slot is marked done almost immediately, since the
outcome frame carrying the struct goes out right away, while `a`'s own
stream slot stays live independently, tracking whatever `files`'s own
generator is actually doing underneath it (open directory handle, etc.)
until it ends, is cancelled, or is exhausted. The connection stays open
for exactly as long as that slot is live, regardless of the main job
having already finished — which is precisely the behavior wanted, and it
falls out for free once "main job" and "nested stream" are tracked as the
same kind of thing rather than as two concepts needing two different
signals.

**`do` and `$remote.exec` cannot rely on OS signals reaching the process
whose job they're controlling, and must multiplex job control through the
same stream instead — unlike plain external commands, which keep using
real signals.** Signal delivery requires a UID relationship between sender
and target that holds in only two cases: the invoking shell is root, or
`do` is executing as the same user that invoked it. Outside those two
cases — `users["someone-else"].do` from a non-root shell — there is no UID
match the kernel's signal-permission check can rely on, and an attempt to
signal the target process (or its process group) is met with a plain
permission denied. This is a genuine gap, not a theoretical one: it was
never actually exercised by this session's earlier process-group-
termination work, which only ever tested the same-user case (where
signaling trivially works regardless) and left the real cross-user case
explicitly unverified. `$remote.exec` never had a signal-based option at
all, since its target process runs on a different machine.

Plain external commands (`cmd`), including setuid ones, are unaffected and
keep using real OS signals exactly as already built: a command spawned
directly by the current crush process via fork/exec shares crush's own
*real* UID at spawn time, regardless of what its *effective* UID becomes
via a setuid bit, so the existing signal-permission check already succeeds
for it.

For `do` and `$remote.exec` specifically, job control (pause, resume,
terminate) must instead travel as real wire messages, multiplexed through
the same connection already carrying `StreamControl` and the exchange's
data — not relying on a signal having been, or being able to be,
delivered. The receiving side's long-lived read loop (already being built
to recognize `StreamControl`) also recognizes a job-control message and
invokes its own existing job-termination logic directly, triggered by the
wire message rather than by catching `SIGTERM`/`SIGHUP`. Catching a signal
can remain as an incidental, defense-in-depth path for the cases where
delivery happens to succeed (root, same-user), but it is no longer what
`do`'s job control is allowed to *depend on* for correctness in the
general case. The exact message shape (a new oneof alongside
`StreamControl`, or a sibling top-level control message) is left to the
builder.

**Credit violation is terminal, not recoverable.** If a peer sends more of
a stream than it was ever granted, that is an unambiguous protocol
violation — a bug, or an adversarial peer, no middle ground. The response is
**not** to fail that one stream and keep the rest of the exchange alive
(that is itself a reactive, after-the-fact mechanism with the same shape of
problem a cap has — and by the time a violation is noticed, whatever excess
data caused it has already gone through the shared channel regardless of
what happens next). The response is to tear down the **whole** exchange:
close the connection and terminate the process on the other end, reusing the
process-group-termination machinery already built and reviewed earlier this
session (`cmd`'s `killpg`, `do`'s `SIGTERM`-then-`SIGKILL`-with-group-fallback
and its job-control-cascade-on-shutdown). This doesn't carry the same
deadlock risk a cap does, because it requires no further cooperation from
the misbehaving peer — closing file descriptors and killing a process is
unilateral.

This is a deliberate **starting point**, not a belief that it's perfectly
tuned: if it turns out legitimate, well-behaved implementations have
difficulty avoiding a slight accidental oversend (e.g. a race between
"credit was about to run out" and "one more row was already in flight"),
the tolerance should be eased back then, with evidence of why. Don't
pre-loosen it speculatively now.

**What "tear down" means when the detector can't kill its peer.** The
process-group-termination machinery assumes the detecting side is a
trusted parent looking at an untrusted child — true for `do` watching its
spawned `sudo`/remote `crush --pup`, but not universally true: a
`crush --pup` child can detect that its own *parent* oversent forwarded
input, a setuid native binary could in principle detect the same thing
(though anything built on `crush-restricted-lang` is out of scope — see
"Scope" — so this shouldn't actually arise there today; it would if a
future native command were ever built on full crush-lang instead), and
`$pup.from` can run entirely in-process with no separate peer process at
all. Generalize "tear down" to two layers:
universally, the detecting side simply **stops participating and exits or
errors cleanly** — closes its own end, reports the violation, done. That
alone covers every case, including the in-process one. *Additionally*,
specifically when the detector is the trusted parent in the known
asymmetric-trust relationship (`do`/`$remote.exec` watching their own
spawned/remote process), it also proactively kills that process's whole
tree via the existing termination machinery, as defense in depth. The
universal behavior is what every case relies on; the extra kill is a bonus
only available in the one direction where it's safe and meaningful.

**Non-row frames don't count against credit.** `Log`, top-level `Error`,
and response-outcome frames are diagnostic or terminal, not bulk data —
counting them against a stream's credit would conflate flow control for
data volume with rate-limiting diagnostics, a different concern. They flow
free of the credit accounting described above.

## What's left to the builder

- The exact internal data structures for per-stream credit tracking on both
  the sender and recipient side (this almost certainly replaces, rather than
  extends, the existing push-based `Dispatcher`/queue/cap machinery in
  `crush-lang/src/serialization/stream_mux.rs` — that file's recent fix
  rounds, including the byte-cap and the placeholder-leak fix, were all in
  service of the push model this design replaces, so expect this to be a
  substantial rework of that file, not an incremental patch).
- Exact proto message shapes and field numbers for `RequestRows` and
  `CancelStream`, fitted into the existing `crush.proto` frame vocabulary
  (`StreamFrame`, `TableStreamFrame`, `BinaryStreamFrame`, etc.) — reusing
  the existing terminal `bool end = 5` field for end-of-stream rather than
  adding a new one, unless implementation turns up a reason not to.
- The threading/control-flow rework needed on **both ends of both
  pipes**, for `do` and `$remote.exec` only — this is the part that makes
  this a large piece of work, not a small one:
  - `do`'s "sudo:stdin" thread currently writes the request once and drops
    the handle; it needs to become long-lived for the life of the exchange,
    writing `RequestRows`/`CancelStream` for response-side streams and a new
    multiplexed request-side stream framing for forwarded-input streams,
    while also reading `RequestRows`/`CancelStream` arriving the other way
    (over the response pipe) for whatever it itself is sending.
  - `execute::pup_inner`'s read of `source` currently reads the command and
    optional forwarded input once and is done with that fd; it needs to
    become a long-lived, bidirectionally-aware loop for the same reason.
  - `remote.exec`'s SSH channel is already bidirectional in principle (a
    single `channel` supports both read and write), so this should port
    there in spirit, but its current architecture (`channel.send_eof()`
    right after the command, buffering the whole response, parsing only
    after the remote exits) is incompatible with pull as a no-op change —
    at minimum its response-side read loop has to change on day one, same
    as `do`'s. It doesn't forward pipeline input today at all, so the
    request-side half can be deferred until that feature exists.
  - `finish_exchange`'s rework to send `CancelStream` for abandoned streams
    instead of draining them (see "The model" above) — this is the piece
    that makes the existing exit-status backstop keep working under pull.
- Where exactly, in the reader's frame-dispatch loop, the credit-violation
  check belongs, so it happens at the earliest possible point (the instant
  an over-credit frame is read) rather than after any buffering.
- The type-level restriction preventing a `crush-restricted-lang`-based
  stream signature from declaring a non-primitive (nested) column — where this check
  belongs (signature validation at `declare()` time, ideally, rather than
  only discovered at serialization time).
- Test strategy: this needs real adversarial testing matching the rigor
  applied earlier this session to the push-based version — a peer that
  deliberately oversends, multiple concurrent streams in both directions at
  once, the sliding window actually shrinking/growing correctly under real
  consumption patterns, `CancelStream` actually releasing a stream's
  resources promptly, and confirmation that a credit violation tears down
  the process tree cleanly (reusing, not duplicating, the termination tests
  already written for `do`/`cmd`).
- The exact shape of the live-producer-tracking set (main job's outcome
  slot plus every declared nested stream) on both ends of an exchange, and
  where it lives relative to the existing `Dispatcher`/`Credit`/
  `ExchangeHandle` types — this is what `finish_exchange` now drops local
  handles into rather than unilaterally enumerating and cancelling.
- The exact wire shape for job-control messages (pause/resume/terminate)
  multiplexed alongside `StreamControl`, and how the receiving long-lived
  read loop dispatches between the two message kinds.
