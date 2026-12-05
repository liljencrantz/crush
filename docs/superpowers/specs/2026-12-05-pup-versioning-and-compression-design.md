# Pup wire-format versioning and compression — design

## Intent and why

Pup (crush's native binary serialization format — `crush-lang/src/serialization/`,
`crush.proto`, and the separate minimal reimplementation in
`crush-restricted-lang/src/crush_restricted.proto`) currently has no version marker
at all: every exchange starts directly with a length-prefixed `StreamHeader`
protobuf frame. Two problems follow from that:

1. **No way to fail cleanly on a format mismatch.** A future, incompatible change to
   pup's framing (this very change included) has no way to make a mismatched reader
   fail with a clear error instead of misinterpreting bytes or hitting a confusing
   low-level parse failure. This matters for more than one channel:
   `$remote.exec` can already mix crush versions across machines; a native command's
   child binary (`native-procs`, `native-threads`, `native-ping`) can independently
   drift from the `crush` binary invoking it, since `cargo install --path .`
   reinstalls `crush` but not those binaries (see this file's "Build / test / run"
   section) — a real, already-documented operational risk, not a hypothetical one.
2. **No compression.** Pup payloads are plain, uncompressed protobuf frames.
   Measured against real pup-serialized data during this project's own
   investigation: zstd gets roughly 3–4x on a realistic mixed table
   (pid/name/state/cpu shape), 10–40x+ on highly repetitive data, at negligible CPU
   cost (single-digit milliseconds per MB at low levels). There is currently no way
   to opt into this at all, for any caller.

This design adds a permanent, two-shape version-negotiation scheme to every pup
exchange, and whole-stream compression as the first feature that makes safe to
introduce.

## Goals

- Every pup exchange — `$pup.to`/`$pup.from` (file, `binary_stream`), `do`,
  `$remote.exec`, and every native command's request/response channel (which
  `crush-restricted-lang` implements independently on the child-binary side) —
  starts with version information. A participant that can't support the other
  side's version fails with a clear, specific error — never a generic parse
  failure, never silent misinterpretation.
- `$pup.to` compresses by default (whole-stream, zstd). No other caller compresses,
  and compression is not exposed as an option anywhere yet.
- The negotiation scheme's own encoding is permanent: once shipped, it is never
  changed again, by design, so every future pup version stays mutually detectable
  through it.

## Non-goals (for this design)

- Compression for `do`/`$remote.exec`/the native-command channel. Explicitly
  excluded, not even as an opt-in flag, for now — see "Why `$pup.to` compresses and
  nothing else does" below for the reasoning, not just the rule.
- Backward compatibility with pup streams/files written before this change. A
  deliberate, clean break (see "Compatibility policy").
- Per-frame or per-chunk compression. Only whole-stream granularity is implemented
  now. `FormatHeader.compression` names the algorithm only (`NONE`/`ZSTD`); a future
  per-frame mode is a separate, orthogonal field/switch alongside it, not a new
  value crammed into `compression` itself — not something this design needs to add
  now, just something its own field layout shouldn't foreclose.

## Anti-goals

- Nothing about this design should let restricted/setuid code
  (`crush-restricted-lang`) pick up a dependency on a decompression library. It
  needs to *detect and reject* a compressed stream cleanly, never to *decompress*
  one — nothing it ever legitimately receives is compressed, so seeing a non-`NONE`
  compression id can only mean a corrupt or hostile stream.

## The version-negotiation handshake (permanent, never changes again)

There are two shapes, depending on whether there's a live participant to negotiate
with.

### Files (`$pup.to`/`$pup.from`): magic cookie, no reply

A file (or any one-shot `binary_stream` destination) has no live reader present
while it's being written, so there's nothing to negotiate *with* — the writer
simply states its version, and the reader checks it later, entirely on its own.

The first 4 bytes of every such stream, in order:

1. The 3 ASCII bytes `p`, `u`, `p`.
2. One version byte:
   - `0`–`254`: the wire format version, directly. **Versioning starts at 0** — the
     first version this design ships is `0` (`'p' 'u' 'p' '\0'`); the next
     wire-incompatible change becomes version `1` (`'p' 'u' 'p' '\1'`), and so on.
   - `255`: escape. The real version follows as the next 4 bytes, a `u32` in
     big-endian (network) byte order — headroom for the day 254 versions isn't
     enough, at no cost while it isn't.

A reader checks these 4 (or 8) bytes before anything else:
- Fewer than 4 bytes available at all (including a completely empty stream): a
  clean "not a pup stream" error, not an EOF/truncation error — there was never a
  valid prefix to truncate.
- First 3 bytes aren't `pup`: a clean "not a pup stream" error.
- Version byte names a version this binary doesn't support: a clean "unsupported pup
  version" error naming both the stream's version and this binary's own.

Immediately after this 4-(or-8-)byte preamble, the version-specific `FormatHeader`
message (see below), then exactly the frame sequence pup already writes today —
the only thing genuinely new for a reader that already knows the version is *how*
the following bytes reach it (see "Compression" below).

### Live, bidirectional exchanges (`do`, `$remote.exec`, every native command): a real negotiation

Unlike a file, a live exchange has an actual participant to negotiate with, so it
does a real handshake instead of a one-sided declaration. No magic-byte prefix is
needed here: nothing that predates this change has ever been distributed beyond
this machine, so there is no existing "old, negotiation-unaware" binary this could
ever actually encounter — from the moment this design ships, every build on every
side of a live exchange understands this handshake, even if the two sides end up
supporting different pup version sets. The handshake message itself is therefore
the first thing on the wire, and its own clean failure modes (an unparseable
message, or a parseable one naming no shared version) are what "replaces" a magic
cookie for this case. (Compatibility, from here forward, is something this project
now maintains — see "Compatibility policy.")

The initiating side (always `crush` itself — the parent that spawns `do`'s child or
a native command's child process, or the local end of a `$remote.exec` connection)
sends, as the very first thing on the wire:

- `ProtocolSupported { versions: repeated { start_inclusive: u32, end_exclusive: u32 } }`

Each entry is a half-open range; a single supported version `v` is just
`{start_inclusive: v, end_exclusive: v + 1}` — no separate single-vs-range case in
the encoding. (Chosen half-open specifically so `end_exclusive - start_inclusive`
is always "how many versions this entry covers," per the field names.)

The responder reads that, computes the overlap with the version(s) *it* supports,
and replies with exactly one of:

- `ProtocolSelected { version: u32 }` — the version chosen from the overlap (highest
  mutually-supported, in the general case).
- A "no shared version" refusal (a distinct message/variant, not a version number) —
  the responder then does not proceed to produce anything else; the exchange ends in
  a clean, specific error on both sides.

From that point on, **the rest of the exchange, in both directions, is encoded
according to the agreed version's own rules** — `FormatHeader`, frame shapes,
everything.

`crush-restricted-lang`'s own responder side (behind `native-procs`/`native-threads`/
`native-ping`) only ever supports exactly one version at a time, by design, for
simplicity — its negotiation logic is the degenerate case of the general algorithm:
check whether its one version falls inside the requester's advertised ranges; if so,
reply `ProtocolSelected` with that version; if not, refuse. It never needs the
general "pick the best of several shared versions" logic, and — since `crush`
itself is always the one spawning and talking to a native command's child process —
it never needs to send a `ProtocolSupported` of its own either; it is always the
responder, never the initiator, for this channel.

### What's frozen, precisely

Frozen forever, as of this design shipping:
- The file preamble: the `pup` literal, the version byte, and the 255-escape shape.
- The live handshake: `ProtocolSupported`'s and `ProtocolSelected`'s (and the
  refusal's) own wire encoding.

Not frozen — free to evolve under a future version bump, same as any other
version-specific detail: `FormatHeader`'s own fields (including `compression`),
every existing frame shape (`StreamHeader`, `TableStreamFrame`, etc.). Once a
version is agreed (by either mechanism above), both sides already know which
version's rules govern everything that follows — that's precisely what makes the
rest of the format free to change across versions while the negotiation step
itself never can.

## `FormatHeader` and compression

Immediately after version is known (post-preamble for files; post-`ProtocolSelected`
for live exchanges), one length-delimited protobuf message, `FormatHeader`:

- `compression` (enum/int, not a bool, so a later algorithm is a new value under
  this field rather than a reason to bump the version on its own): `NONE = 0`,
  `ZSTD = 1`. This names the *algorithm* only — granularity (whole-stream vs.
  per-frame/per-chunk) is deliberately not part of this field. For now, any
  non-`NONE` value always means whole-stream (the only granularity this design
  implements); a future per-frame mode is a separate, orthogonal switch to be added
  later, not a new value crammed into this same enum.

After `FormatHeader`, exactly the frame sequence pup already writes today
(`StreamHeader` + `SerializedValue`, or `StreamHeader{table}` + `TableStreamFrame`s,
etc.) — unchanged in shape. The only new thing is *how those bytes reach the
reader*: when `compression == ZSTD`, every byte from here to the end of the stream
is one continuous zstd frame; the writer wraps its `Write` destination in a
streaming zstd encoder right after writing `FormatHeader`, the reader wraps its
`Read` source in a streaming zstd decoder right after reading it. `NONE` is the
literal identity case: nothing wraps anything.

## Why `$pup.to` compresses and nothing else does

`$pup.to`'s job is dumping a value to (and reading it back from) disk — correctness
and completeness once the command finishes is what it promises; it has never
promised, and does not need to promise, that a destination being read live by some
other, unrelated process sees data arrive promptly or in any particular order
across multiple nested streams (there is no documented ordering guarantee for that
today, independent of this change). Buffering more than before, as a side effect of
compression, doesn't break anything `$pup.to` actually guarantees.

`do`/`$remote.exec`/native commands are the opposite: `schedule`'s own documented
use case (a producer that deliberately paces its output over real time) depends on
`serialize_writer`'s existing frame-by-frame-as-produced delivery, and that's a real
property real scripts can depend on *today*, live, across a process boundary — not
just "the data is correct once things finish." That's exactly why compression
defaults off for these, with no option to turn it on yet.

Note this in `$pup.to`'s own documentation (`short`/`long` help text in
`src/builtins/io/pup.rs`): compressing implies more buffering than before; a
destination intended to be tailed live by a separate, concurrent reader should not
go through `$pup.to`'s default compressed path.

## Compatibility policy: a clean break

Pup streams/files written before this change stop being readable — accepted
deliberately, not an oversight. Backward compatibility is something this project
starts maintaining *from this point forward* (via the version markers/negotiation
this design adds); there was nothing to maintain compatibility with before today.

Document this policy in CLAUDE.md and in `crush-lang/src/serialization/mod.rs`'s own
module doc: **bump the pup wire-format version only for a real, wire-incompatible
change, as rarely as possible** — a dedicated constant (or constants — see "What's
left to the builder"), never tied to `CARGO_PKG_VERSION`, so two otherwise-compatible
builds never spuriously conflict just because an unrelated release happened in
between.

## Scope: every pup exchange

- **`$pup.to`/`$pup.from`** (file and `binary_stream` destinations): file-shape
  preamble; compression defaults to `ZSTD` (whole-stream), and only here.
- **`do`/`$remote.exec`**: full `ProtocolSupported`/`ProtocolSelected` handshake;
  `compression` always `NONE`, not exposed as an option.
- **Every native command's request/response channel**
  (`crush-lang/src/command/native.rs`'s `eval()`, used by every native command —
  not just `do`/`$remote.exec`): same handshake; `crush` is always the initiator,
  `crush-restricted-lang` (on the child binary's side) is always the responder,
  degenerate-single-version as described above; `compression` always `NONE`.
  `crush-restricted-lang` never needs a decompression dependency at all, since it
  never legitimately receives a compressed stream (see "Anti-goals").

## What's left to the builder

- Exact Rust-side placement of the preamble/handshake read/write helpers in
  `crush-lang/src/serialization/mod.rs` (alongside `read_length_delimited`/
  `write_length_delimited`, which they sit in front of), and the independent,
  parallel implementation in `crush-restricted-lang/src/lib.rs` (which has its own
  copies of those two functions already). These two implementations must
  independently agree on the wire bytes, the same way `tests/wire_compatibility.rs`
  already proves `StreamHeader`/`SerializedValue` framing agrees today; that test
  needs new cases covering the file preamble and the live handshake.
- How the live handshake interacts with the existing entry points that currently
  write/read without any such step today — `write_pup_command`,
  `begin_long_lived_write`/`write_long_lived` (which wrap everything in
  `PupFrame`-tagged frames for the connection's whole life via `stream_mux::run_mux`),
  `read_native_request`/`read_native_request_auto`/`read_native_response`/
  `read_pup_response*`, and `crush-restricted-lang`'s own `read_restricted_request_minimal`/
  `serialize_writer_minimal`/`write_restricted_response_minimal`. The handshake
  happens once, before any of the existing tagging/multiplexing begins, and the
  requester must flush its `ProtocolSupported` and block reading the reply before
  writing anything else — this is a real restructuring of each of these entry
  points' sequencing, not just a prefix to prepend, and is the single largest
  implementation task this design implies.
- Exact zstd crate (the `zstd` crate was the clear winner across ratio and speed in
  this project's own benchmarking against real pup payloads during this design's
  own research phase). Only `crush-lang` needs it as a real dependency;
  `crush-restricted-lang` never does.
- Exact wording and `CrushErrorType`/error-kind shape for: not-a-pup-stream,
  unsupported-version (naming both versions/version-sets), no-shared-version (live
  case), and (for `crush-restricted-lang` specifically) unsupported-compression-in-
  restricted-mode.
- Where the version-related constants (the current wire version for files; the
  supported version range/set for live negotiation) live, such that both
  `crush-lang` and `crush-restricted-lang` can each hold their own copy without one
  depending on the other (consistent with `crush-restricted-lang`'s existing "no
  real dependency on crush-lang" rule) — probably a short comment in each pointing
  at the other as the place to also update it, since there's no shared crate both
  already depend on to hold one actual constant.
- Test strategy: the same adversarial rigor the earlier push-based stream work went
  through (see CLAUDE.md's own test-philosophy section) — specifically: a stream
  with no valid preamble/handshake fails cleanly, not just "fails"; a
  version-mismatched stream names both versions/sets in its error; a corrupted
  compressed stream fails cleanly through pup's own error path rather than
  panicking; `crush-restricted-lang`'s responder cleanly refuses a (synthetically
  constructed, since it'll never legitimately receive one) compressed stream
  without linking any decompression code; the existing `wire_compatibility.rs`
  round trip still passes with the new framing on both ends; a `$pup.to` destination
  consumed live by a separate process (documented as out of scope for prompt
  delivery) still eventually delivers correct, complete data once the writing
  command finishes.
