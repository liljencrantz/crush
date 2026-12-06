# Pup Versioning and Compression Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give every pup exchange a permanent, never-changing version-negotiation
preamble, and let `$pup.to` compress by default.

**Architecture:** Two preamble shapes sit in front of every pup exchange, depending
on whether there's a live peer: a 4(-or-8)-byte magic cookie for one-shot
destinations (files, `binary_stream`), and a real `ProtocolSupported`/
`ProtocolSelected` handshake for live, bidirectional exchanges (`do`,
`$remote.exec`, every native command). Once a version is agreed, a
`FormatHeader` names the compression algorithm (`NONE`/`ZSTD`, whole-stream only
for now), and everything after that is exactly today's existing frame sequence,
optionally wrapped in a streaming zstd encoder/decoder.

**Tech Stack:** Rust, `prost` (existing), the `zstd` crate (new, `crush-lang` only).

**Spec:** `docs/superpowers/specs/2026-12-05-pup-versioning-and-compression-design.md`

## Global Constraints

- Versioning starts at `0`. The first version this plan ships is `0`.
- The file preamble (`pup` + version byte, `255`-escape to a 4-byte big-endian
  `u32`) and the live handshake (`ProtocolSupported`/`ProtocolSelected`-or-refusal
  encoding) are frozen forever once this plan ships — never revise their own wire
  shape in a later change, only add new values *after* a version is already known.
- `FormatHeader.compression` is an algorithm id only (`NONE = 0`, `ZSTD = 1`).
  Granularity (whole-stream vs. per-frame) is a separate, not-yet-added field; do
  not add a `ZSTD_WHOLE_STREAM`-style combined value.
- `$pup.to`/`$pup.from` default to `ZSTD` (whole-stream) compression. Every other
  caller (`do`, `$remote.exec`, every native command) always uses `NONE`, and
  compression is not exposed as an option on any of them.
- `crush-restricted-lang` never gains a real dependency on a decompression
  library. Its responder side only ever needs to recognize and refuse a non-`NONE`
  compression id, never decode one.
- This is a clean break: pup streams/files written before this plan ships are no
  longer readable. No backward-compatibility shim.
- Bump the pup wire version only for a genuine wire-incompatible change, as rarely
  as possible — never tied to `CARGO_PKG_VERSION`.

## Review Focus

- An empty or near-empty stream (fewer than 4 bytes for files; an unparseable
  first message for live exchanges) must fail with a specific "not a pup
  stream"/"bad handshake" error — not a panic, not a generic truncation error, not
  a hang. (Tasks 2, 3, 4, 5, 6.)
- A version with no overlap at all (file version this binary doesn't support; live
  `ProtocolSupported` naming no range this binary covers) must name both sides'
  versions/ranges in the error, and for live exchanges must end the exchange
  cleanly on *both* sides — the responder's refusal must not leave the initiator
  hanging, waiting for a reply or payload that will never come. Files and the
  general negotiation logic are tested end-to-end (Task 2) and via direct unit
  test (Task 3); every live *caller* (`do`, `$remote.exec`, native commands —
  Tasks 4, 5, 7) always talks to the exact same binary in this test environment,
  so a real mismatch can't be produced through them end-to-end — Task 3's unit
  tests are where this is actually proven for the general case, Task 6's for
  `crush-restricted-lang`'s own degenerate responder specifically.
- A corrupted compressed stream (truncated mid-zstd-frame, or bit-flipped) must
  surface through pup's own existing error path, not panic the process. (Task 2.)
- `crush-restricted-lang`'s responder, handed a (synthetically constructed —
  never legitimately produced) request whose declared compression isn't `NONE`,
  must refuse cleanly without the crate ever linking decompression code. (Task 6.)
- The 4 native-command binaries (`native-procs`, `native-threads`, `native-ping`,
  `native-fault`) must each pick up the new handshake identically, with no
  behavioral drift between them — they share one library function for exactly
  this reason. (Task 7.)

---

### Task 1: Pup negotiation primitives (crush-lang)

**Files:**
- Modify: `crush-lang/src/crush.proto` (new messages)
- Modify: `crush-lang/src/serialization/mod.rs` (new functions + constants; this
  file already holds `read_length_delimited`/`write_length_delimited`, which these
  sit in front of)
- Test: `crush-lang/src/serialization/mod.rs`'s own `#[cfg(test)] mod tests`
  (unit tests, in-memory `Cursor`/`Vec<u8>` — no real process/pipe needed for this
  task)

**Interfaces:**
- Produces (used by every later task):
  - `pub const PUP_FILE_FORMAT_VERSION: u32 = 0;` — the file-preamble version this
    binary writes/accepts.
  - `pub const PUP_SUPPORTED_LIVE_VERSIONS: &[(u32, u32)] = &[(0, 1)];` — the
    `(start_inclusive, end_exclusive)` ranges this binary supports for the live
    handshake. A list (not a single value) because a future version bump adds a
    second entry here, not a changed one.
  - `pub fn write_file_preamble(dest: &mut dyn Write, version: u32) -> CrushResult<()>`
    — writes `p`, `u`, `p`, then the version byte (direct `0`-`254`, or `255` +
    4-byte big-endian `u32` for anything higher).
  - `pub fn read_file_preamble(src: &mut dyn Read) -> CrushResult<u32>` — reads and
    validates the above; a clean "not a pup stream" error (fewer than 4 bytes
    total, or the first 3 bytes aren't `pup`) or "unsupported pup version" error
    (3 bytes match but the version isn't `PUP_FILE_FORMAT_VERSION`) as appropriate.
    Does **not** check the version is "supported" in a range sense (there's only
    ever one file version a given binary writes/reads) — exact-match against
    `PUP_FILE_FORMAT_VERSION`.
  - `pub fn write_protocol_supported(dest: &mut dyn Write, ranges: &[(u32, u32)]) -> CrushResult<()>`
    — writes a length-delimited `ProtocolSupported` message built from `ranges`.
  - `pub fn read_protocol_supported(src: &mut dyn Read) -> CrushResult<Vec<(u32, u32)>>`
    — reads one back; a clean "bad handshake" error if the frame is missing,
    malformed, or empty (`ranges` with zero entries).
  - `pub fn write_protocol_selected(dest: &mut dyn Write, outcome: ProtocolOutcome) -> CrushResult<()>`
    where `pub enum ProtocolOutcome { Selected(u32), Refused }` — writes a
    length-delimited `ProtocolNegotiationResult`.
  - `pub fn read_protocol_selected(src: &mut dyn Read) -> CrushResult<ProtocolOutcome>`
    — reads one back; a clean "bad handshake" error if the frame is missing or
    malformed.
  - `pub fn pick_shared_version(offered: &[(u32, u32)], supported: &[(u32, u32)]) -> Option<u32>`
    — the highest `v` covered by both `offered` and `supported`, or `None` if
    there's no overlap. Pure function, no I/O.
  - `pub fn write_format_header(dest: &mut dyn Write, compression: Compression) -> CrushResult<()>`
    / `pub fn read_format_header(src: &mut dyn Read) -> CrushResult<Compression>`
    where `Compression` is the new `model::format_header::Compression` enum
    (`None`, `Zstd`) generated from the proto below — writes/reads the
    length-delimited `FormatHeader` message.

- [ ] **Step 1: Add the new proto messages to `crush-lang/src/crush.proto`**

```protobuf
message ProtocolSupported {
  message VersionRange {
    uint32 start_inclusive = 1;
    uint32 end_exclusive = 2;
  }
  repeated VersionRange versions = 1;
}

message ProtocolNegotiationResult {
  message Refused {}
  oneof result {
    uint32 selected_version = 1;
    Refused refused = 2;
  }
}

message FormatHeader {
  enum Compression {
    NONE = 0;
    ZSTD = 1;
  }
  Compression compression = 1;
}
```

- [ ] **Step 2: Write failing unit tests for `write_file_preamble`/`read_file_preamble`**

```rust
#[test]
fn file_preamble_round_trips() {
    let mut buf = Vec::new();
    write_file_preamble(&mut buf, 0).unwrap();
    assert_eq!(read_file_preamble(&mut Cursor::new(buf)).unwrap(), 0);
}

#[test]
fn file_preamble_escapes_versions_past_254() {
    let mut buf = Vec::new();
    write_file_preamble(&mut buf, 1000).unwrap();
    assert_eq!(buf[3], 255);
    assert_eq!(read_file_preamble(&mut Cursor::new(buf)).unwrap(), 1000);
}

#[test]
fn empty_stream_is_not_a_pup_stream_error() {
    assert!(read_file_preamble(&mut Cursor::new(Vec::new())).is_err());
}

#[test]
fn wrong_magic_bytes_is_not_a_pup_stream_error() {
    assert!(read_file_preamble(&mut Cursor::new(b"nope".to_vec())).is_err());
}

#[test]
fn unsupported_version_is_a_clean_error_naming_both_versions() {
    let mut buf = Vec::new();
    write_file_preamble(&mut buf, 999).unwrap();
    let err = read_file_preamble(&mut Cursor::new(buf)).unwrap_err();
    assert!(err.to_string().contains("999"));
}
```

- [ ] **Step 3: Run tests to verify they fail** (functions don't exist yet)

Run: `cargo test -p crush-lang --lib file_preamble -- --nocapture`
Expected: FAIL to compile (`write_file_preamble`/`read_file_preamble` not found)

- [ ] **Step 4: Implement `write_file_preamble`/`read_file_preamble`**

- [ ] **Step 5: Run tests to verify they pass**

Run: `cargo test -p crush-lang --lib file_preamble`
Expected: PASS

- [ ] **Step 6: Write failing unit tests for the live handshake primitives**

```rust
#[test]
fn protocol_supported_round_trips_ranges() {
    let mut buf = Vec::new();
    write_protocol_supported(&mut buf, &[(3, 4), (5, 6), (8, 13)]).unwrap();
    let ranges = read_protocol_supported(&mut Cursor::new(buf)).unwrap();
    assert_eq!(ranges, vec![(3, 4), (5, 6), (8, 13)]);
}

#[test]
fn protocol_selected_round_trips_both_outcomes() {
    let mut buf = Vec::new();
    write_protocol_selected(&mut buf, ProtocolOutcome::Selected(7)).unwrap();
    assert_eq!(read_protocol_selected(&mut Cursor::new(buf)).unwrap(), ProtocolOutcome::Selected(7));

    let mut buf = Vec::new();
    write_protocol_selected(&mut buf, ProtocolOutcome::Refused).unwrap();
    assert_eq!(read_protocol_selected(&mut Cursor::new(buf)).unwrap(), ProtocolOutcome::Refused);
}

#[test]
fn pick_shared_version_returns_the_highest_overlap() {
    assert_eq!(pick_shared_version(&[(0, 1), (3, 10)], &[(2, 5)]), Some(4));
}

#[test]
fn pick_shared_version_returns_none_without_overlap() {
    assert_eq!(pick_shared_version(&[(0, 1)], &[(5, 6)]), None);
}
```

- [ ] **Step 7: Run tests to verify they fail**, **Step 8: Implement**, **Step 9: Run tests to verify they pass** (same shape as steps 3-5)

- [ ] **Step 10: Write and run failing-then-passing unit tests for `write_format_header`/`read_format_header`** (same round-trip shape as Step 2/6)

- [ ] **Step 11: Commit**

```bash
git add crush-lang/src/crush.proto crush-lang/src/serialization/mod.rs
git commit -m "feat: add pup version-negotiation and format-header primitives"
```

---

### Task 2: `$pup.to`/`$pup.from` versioning and default compression

**Files:**
- Modify: `crush-lang/Cargo.toml` (add `zstd` dependency)
- Modify: `crush-lang/src/serialization/mod.rs` (two new small wrapper
  functions only — see Interfaces/Step 3 below; **do not modify
  `serialize_writer`/`deserialize_reader`/`serialize_writer_sync` themselves,
  their bodies, or their call sites outside `src/builtins/io/pup.rs`** —
  `write_pup_command` (shared by `do` and `$remote.exec`, wired in Tasks 4/5)
  calls `serialize_writer_sync` internally, so any change to that function's own
  behavior would silently reach the live exchanges before Tasks 4/5 ever touch
  them)
- Modify: `src/builtins/io/pup.rs` (`to()`/`from()` themselves gain the
  preamble/header/compression wrapping; plus the doc-comment note on
  compression/buffering)
- Modify: `CLAUDE.md` (version-bump-policy note)
- Test: `tests/pup_file_round_trip_is_versioned_and_compressed.crush` (new)

**Interfaces:**
- Consumes: Task 1's `write_file_preamble`/`read_file_preamble`,
  `write_format_header`/`read_format_header`, `PUP_FILE_FORMAT_VERSION`.
- Produces (new, in `crush-lang/src/serialization/mod.rs`, additions alongside
  Task 1's functions — not modifications to any existing one):
  - `pub fn wrap_compressed_writer(dest: Box<dyn Write>, compression: Compression) -> Box<dyn Write>`
    — `NONE` returns `dest` unchanged; `Zstd` wraps it in a streaming
    `zstd::stream::Encoder`.
  - `pub fn wrap_compressed_reader(src: Box<dyn Read>, compression: Compression) -> CrushResult<Box<dyn Read>>`
    — the read-side counterpart (`Zstd` wraps in a streaming `zstd::stream::Decoder`,
    which can fail on a malformed/corrupt stream — hence the `CrushResult`,
    unlike the writer side).
  - `src/builtins/io/pup.rs`'s `to()`/`from()` own observable behavior changes
    (every later task's file-adjacent tests build on this working).

- [ ] **Step 1: Write the failing golden test**

```
# tests/pup_file_round_trip_is_versioned_and_compressed.crush
$s := $($struct.of a=5 b="hello")
$s | $pup.to /tmp/.test_pup_file_round_trip_is_versioned_and_compressed
$back := $($pup.from /tmp/.test_pup_file_round_trip_is_versioned_and_compressed)
assert ($back.a == 5)
assert ($back.b == "hello")

# A deliberately old-format (no preamble at all) file fails cleanly, not silently.
$old_format_errored := $false
try {
    $($pup.from tests/pup_string_table_reuses_identical_string_elements.crush)
} catch { |$e| $old_format_errored = $true }
assert $old_format_errored "a stream with no pup preamble should fail cleanly, not silently misparse"

# A file with a mismatched version byte fails cleanly, naming the version.
# (Built via $bin.to/$bin.from byte manipulation: write a real file, then flip its
#  4th byte to an unsupported version before reading it back.)
```

- [ ] **Step 2: Run to verify it fails** (compression doesn't exist; old file
  currently round-trips successfully as text rather than erroring)

- [ ] **Step 3: Wire the preamble, `FormatHeader`, and compression into
  `src/builtins/io/pup.rs`'s `to()`/`from()` themselves — not into
  `serialize_writer`/`deserialize_reader`**

One line on the approach: in `to()`, after `files::writer` resolves the real
destination (a file or a fresh `binary_stream` writer) and before calling
`serialize_writer`, write `write_file_preamble(dest, PUP_FILE_FORMAT_VERSION)`,
then `write_format_header(dest, Compression::Zstd)`, then rebind `dest` to
`wrap_compressed_writer(dest, Compression::Zstd)` — only *then* call the
existing, untouched `serialize_writer(value, dest)`. The zstd encoder's trailer
is flushed when the existing `CompletionHandle`'s background write completes
(check whether `wrap_compressed_writer`'s `Box<dyn Write>` needs an explicit
`finish()`/`flush()` call threaded through `CompletionHandle::join`, or whether
dropping it at the end of the write is sufficient — zstd's own `Encoder` writes
its trailer on `Drop` if `finish()` wasn't called explicitly, but relying on
`Drop` alone for correctness here is worth confirming against the `zstd` crate's
own docs rather than assuming). Symmetric in `from()`: read the preamble +
`FormatHeader` off the resolved source, rebind it through
`wrap_compressed_reader`, *then* call the existing, untouched
`deserialize_reader(source, &context.scope)`.

- [ ] **Step 4: Run to verify the round-trip and old-format-fails-cleanly
  assertions pass**

- [ ] **Step 5: Add `zstd` to `crush-lang/Cargo.toml`'s `[dependencies]`**

- [ ] **Step 6: Write a failing test proving compression actually reduces size**

```
# tests/pup_file_compression_reduces_size.crush
$big := $($list.of $(seq 100000 | $list.collect value))
$big | $pup.to /tmp/.test_pup_file_compression_reduces_size
assert (($($fs.stat /tmp/.test_pup_file_compression_reduces_size | select size | $list.collect size))[0] < 2000000) \
    "100000 sequential integers should compress to well under their uncompressed size"
```

- [ ] **Step 7: Run to verify it fails, then passes** once Step 3's wiring is correct

- [ ] **Step 8: Write a failing test for a corrupted compressed file failing cleanly**

```
# tests/pup_file_corrupted_compression_fails_cleanly.crush
$s := $($struct.of a=5)
$s | $pup.to /tmp/.test_pup_file_corrupted_compression_fails_cleanly
# Flip a byte well past the header, inside the compressed payload, then read back.
$bytes := $($bin.from /tmp/.test_pup_file_corrupted_compression_fails_cleanly | materialize)
# (exact corruption mechanism left to the implementer: flip one byte at a fixed
# offset past byte 10, rewrite the file, confirm $pup.from errors rather than panics)
$errored := $false
try { $($pup.from /tmp/.test_pup_file_corrupted_compression_fails_cleanly) } catch { |$e| $errored = $true }
assert $errored "a corrupted compressed pup file should fail cleanly, not panic"
```

- [ ] **Step 9: Run to verify it fails (likely panics or hangs today), then passes**

Confirm this specifically with `RUST_BACKTRACE=0 ./target/debug/crush ...` and a
process exit-status check (per CLAUDE.md's test philosophy) — a panic shows up as
a nonzero exit with a backtrace in stderr, not as a clean `CrushResult` error; make
sure zstd decode errors are wrapped via `.to_crush("ZstdError")` (or equivalent),
never left to panic.

- [ ] **Step 10: Add the documentation notes**

- `src/builtins/io/pup.rs`'s `To`/`from` structs' `long` attribute: a sentence
  noting compression implies more buffering than before, and that a destination
  meant to be tailed live by a separate process shouldn't rely on prompt delivery
  through `$pup.to`.
- `CLAUDE.md`: a short note near the existing `crush-lang`/serialization
  architecture section stating the version-bump policy (bump the pup wire version
  only for a real wire-incompatible change, as rarely as possible; never tied to
  `CARGO_PKG_VERSION`) and pointing at `PUP_FILE_FORMAT_VERSION`/
  `PUP_SUPPORTED_LIVE_VERSIONS` as where it lives.

- [ ] **Step 11: Run the full test suite**

Run: `cargo build && cargo test`
Expected: PASS, including every existing `pup_*.crush` test (round-trip semantics
for nested streams, string dedup, etc. are unaffected — only the preamble/
compression layer is new)

- [ ] **Step 12: Commit**

```bash
git add crush-lang/Cargo.toml crush-lang/src/serialization/mod.rs src/builtins/io/pup.rs CLAUDE.md tests/pup_file_round_trip_is_versioned_and_compressed.crush tests/pup_file_compression_reduces_size.crush tests/pup_file_corrupted_compression_fails_cleanly.crush
git commit -m "feat: version and compress \$pup.to/\$pup.from's file format"
```

---

### Task 3: Live handshake core helper

**Files:**
- Modify: `crush-lang/src/serialization/mod.rs`
- Test: same file's `#[cfg(test)] mod tests` (unit tests over an in-memory
  duplex — e.g. two `Vec<u8>`-backed cursors passed to each side in turn, or
  `std::io::pipe`/a small test-only duplex helper if one already exists in this
  codebase; check `stream_mux_tests.rs` for an existing pattern before writing a
  new one)

**Interfaces:**
- Consumes: Task 1's `write_protocol_supported`/`read_protocol_supported`,
  `write_protocol_selected`/`read_protocol_selected`, `pick_shared_version`,
  `PUP_SUPPORTED_LIVE_VERSIONS`.
- Produces (used by Tasks 4, 5, 7):
  - `pub fn negotiate_as_initiator(write: &mut dyn Write, read: &mut dyn Read) -> CrushResult<u32>`
    — writes `ProtocolSupported{PUP_SUPPORTED_LIVE_VERSIONS}`, flushes, blocks
    reading the reply; returns the agreed version, or a clean "no shared version"
    error (naming this side's own supported ranges) if refused.
  - `pub fn negotiate_as_responder(read: &mut dyn Read, write: &mut dyn Write, supported: &[(u32, u32)]) -> CrushResult<u32>`
    — blocks reading `ProtocolSupported`, computes
    `pick_shared_version(offered, supported)`, writes `ProtocolSelected`/refused
    accordingly, flushes; returns the agreed version, or the same clean error on
    this side, matching what the initiator sees.

- [ ] **Step 1: Write failing unit tests**

```rust
#[test]
fn negotiation_agrees_on_the_highest_shared_version() {
    // initiator offers [(0,1),(3,10)], responder supports [(2,5)] -> agree on 4
    let mut to_responder = Vec::new();
    let mut to_initiator = Vec::new();
    // ... call negotiate_as_initiator against a Cursor wrapping to_responder as
    // its write and to_initiator as its read, call negotiate_as_responder on the
    // other side of the same buffers, assert both return Ok(4).
}

#[test]
fn negotiation_fails_cleanly_on_both_sides_without_overlap() {
    // initiator offers [(0,1)], responder supports [(5,6)] -> both sides Err,
    // naming their own supported ranges.
}
```

- [ ] **Step 2: Run to verify they fail** (functions don't exist)

- [ ] **Step 3: Implement `negotiate_as_initiator`/`negotiate_as_responder`**

- [ ] **Step 4: Run to verify they pass**

- [ ] **Step 5: Commit**

```bash
git add crush-lang/src/serialization/mod.rs
git commit -m "feat: add negotiate_as_initiator/negotiate_as_responder for pup's live handshake"
```

---

### Task 4: Wire the handshake into `do`

**Files:**
- Modify: `src/builtins/users.rs`
- Test: `tests/users_do_version_mismatch_fails_cleanly.crush` (new); existing
  `tests/users_do_*.crush` must keep passing unmodified

**Interfaces:**
- Consumes: Task 3's `negotiate_as_initiator`.

- [ ] **Step 1: Write a failing test for the ordinary case still working**

(No new test strictly needed here — the entire existing `users_do_*.crush` suite
*is* this test, since `do` always negotiates with itself, same binary, same single
supported version, so the agreed version is always `0` and every existing
assertion about `do`'s behavior must hold unchanged.)

- [ ] **Step 2: Run the existing `users_do_*` suite to confirm current baseline**

Run: `cargo test --test system -- users_do`
Expected: current pass/fail counts, noted as the baseline to preserve

- [ ] **Step 3: Insert the handshake in `src/builtins/users.rs`'s `r#do` function,
  right after `let mut child = cmd.spawn()?;` (around line 195), before `stdin`/
  `stdout` are each taken and handed to the separate "sudo:stdin"/"sudo:stdout"
  threads (around lines 298/391)**

Take `child.stdin`/`child.stdout` here, synchronously, call
`negotiate_as_initiator(&mut stdin, &mut stdout)`, then proceed with the rest of
the function exactly as before using those same handles (the function's existing
logic re-borrows/re-takes them further down — confirm whether `Child::stdin`/
`Child::stdout` need to be re-`.take()`n or can be reused directly as `&mut`, and
adjust the existing `.take().ok_or(...)` call sites at lines 298/391 accordingly;
this is the one place in this task where the exact code shape depends on details
only visible once this change is attempted, not determined by this plan).
Propagate a negotiation failure as `do`'s own command error.

- [ ] **Step 4: Run the existing suite again to confirm nothing broke**

Run: `cargo test --test system -- users_do`
Expected: same pass/fail counts as Step 2's baseline

Note: no new golden test for a forced version mismatch belongs here. `do` always
spawns `current_exe()` — the exact same binary on both ends — so there is no way
to produce a real version mismatch between two live `do` processes in this test
environment at all; that path is already fully covered by Task 3's own unit tests
(`negotiate_as_initiator`/`negotiate_as_responder` against arbitrary supported
sets, no real process needed). Don't manufacture a test-only override hook here
just to exercise something Task 3 already proves.

- [ ] **Step 5: Commit**

```bash
git add src/builtins/users.rs
git commit -m "feat: negotiate pup protocol version in \$users.do"
```

---

### Task 5: Wire the handshake into `$remote.exec`/`$remote.pexec`

**Already done by Task 4, do not redo:** Task 4 discovered — the hard way,
via an empirical regression (confirmed hangs without it) — that this plan
never assigned anyone to wire the *responder* side (`negotiate_as_responder`)
for `do`/`$remote.exec`. Task 4 fixed this in `crush-lang/src/execute.rs`'s
`pup_inner`, the entry point every `crush --pup` child process runs
regardless of whether it was spawned by `do` or by `$remote.exec`'s
`run_remote` (confirmed: both reach the exact same code path). This means
`pup_inner` already speaks the responder side correctly for *this* task too
— Task 5 only needs the initiator-side call below, nothing in `execute.rs`.

**Files:**
- Modify: `src/builtins/remote.rs`
- Test: existing `tests/ssh_*.crush`/`tests/pty_remote_*.crush` must keep passing.
  No new golden test for the no-shared-version case (see Step 3's note below).

**Interfaces:**
- Consumes: Task 3's `negotiate_as_initiator`; Task 4's already-wired responder
  side in `crush-lang/src/execute.rs`'s `pup_inner` (nothing to add there).

- [ ] **Step 1: Run the existing ssh/remote suite to confirm current baseline**

Run: `cargo test --test system -- ssh_ remote_`

- [ ] **Step 2: Insert the handshake in `run_remote` (`src/builtins/remote.rs`),
  between `channel.exec("crush --pup").to_crush("SSH2Error")?;` and
  `channel.write_all(cmd)?;` (around lines 263 and 273)**

Call `negotiate_as_initiator(&mut channel, &mut channel)` (an `ssh2::Channel`
implements both `Read` and `Write`) right there, before `cmd`'s bytes (built
earlier by `write_pup_command` into the `in_buf` passed in as `cmd`) are written.
A negotiation failure becomes `run_remote`'s own error, same as any other SSH2
failure already handled in this function.

- [ ] **Step 3: Run the existing suite again to confirm nothing broke**

Run: `cargo test --test system -- ssh_ remote_`
Expected: same pass/fail counts as Step 1's baseline

Note: unlike `do`, `$remote.exec` genuinely *can* talk to a differently-versioned
peer in real use (that's the whole reason it's in scope at all) — but the
`ssh-service` test fixture is still the same `crush` binary on both ends in this
test environment, so a real end-to-end mismatch still isn't producible here
either. Coverage is the same as Task 4: Task 3's unit tests already prove the
negotiation logic handles a mismatch correctly against arbitrary supported sets;
no test-only override hook needed in `remote.rs` itself.

- [ ] **Step 4: Commit**

```bash
git add src/builtins/remote.rs
git commit -m "feat: negotiate pup protocol version in \$remote.exec/\$remote.pexec"
```

---

### Task 6: `crush-restricted-lang`'s own negotiation implementation

**Files:**
- Modify: `crush-restricted-lang/src/crush_restricted.proto` (same 3 new
  messages as Task 1, independently defined — this crate never depends on
  `crush-lang`'s proto)
- Modify: `crush-restricted-lang/src/lib.rs`
- Modify: `crush-restricted-lang/tests/wire_compatibility.rs`

**Interfaces:**
- Produces (used by Task 7):
  - `pub const RESTRICTED_PUP_VERSION: u32 = 0;` — the one version this crate's
    responder side ever supports (no range — see the design's "degenerate
    single-version responder" rule).
  - `pub fn negotiate_restricted_protocol_version(source: &mut dyn Read, destination: &mut dyn Write) -> RestrictedResult<u32>`
    — reads `ProtocolSupported`, checks whether `RESTRICTED_PUP_VERSION` falls in
    one of the offered ranges, writes `ProtocolSelected{RESTRICTED_PUP_VERSION}`
    or the refusal accordingly, returns the version or a clean "no shared
    version" `RestrictedError`.

- [ ] **Step 1: Add the same 3 proto messages to `crush_restricted.proto`, with
  identical field numbers and types to Task 1's `crush.proto` versions in all
  three** (`ProtocolSupported.versions = 1`, `VersionRange.start_inclusive = 1`/
  `end_exclusive = 2`, `ProtocolNegotiationResult`'s oneof
  `selected_version = 1`/`refused = 2`, `FormatHeader.compression = 1` with
  `NONE = 0`/`ZSTD = 1`) — protobuf wire compatibility is about field numbers and
  types, not message/field names, but it still requires the numbers to match
  exactly; reuse `FormatHeader` if this crate already has an equivalent
  `compression`-free header, otherwise add it fresh with these exact numbers

- [ ] **Step 2: Extend `wire_compatibility.rs` with a failing test proving
  `crush-lang`'s `write_protocol_supported`/`read_protocol_selected` and this
  crate's reader/writer agree on the wire bytes**, mirroring the existing
  struct-round-trip tests' own style in that file

- [ ] **Step 3: Run to verify it fails** (new functions don't exist on either side)

- [ ] **Step 4: Implement `negotiate_restricted_protocol_version`**

- [ ] **Step 5: Run to verify it passes**

- [ ] **Step 6: Write and verify two RED→GREEN unit tests against
  `negotiate_restricted_protocol_version` directly** (this function takes
  arbitrary `Read`/`Write`, so both are real unit tests, not golden scripts, and
  both cases Tasks 4/5/7 explicitly can't exercise end-to-end belong here):
  1. A hand-built `ProtocolSupported` whose ranges don't cover
     `RESTRICTED_PUP_VERSION` is refused cleanly (`RestrictedResult::Err`, not a
     panic).
  2. A hand-built request whose `FormatHeader.compression` is `ZSTD` is refused
     cleanly, with no decompression code ever invoked — confirmable structurally,
     since no new dependency appears in `crush-restricted-lang/Cargo.toml`, and
     the test itself constructs the bytes by hand rather than through any real
     compressor.

- [ ] **Step 7: Run `cargo build -p crush-restricted-lang` and confirm it still
  has no new non-dev dependency** (per this crate's own stated design goal)

- [ ] **Step 8: Commit**

```bash
git add crush-restricted-lang/src/crush_restricted.proto crush-restricted-lang/src/lib.rs crush-restricted-lang/tests/wire_compatibility.rs
git commit -m "feat: add pup protocol negotiation to crush-restricted-lang"
```

---

### Task 7: Wire the native-command channel end to end

**Files:**
- Modify: `crush-lang/src/command/native.rs` (`eval()`, the initiator side)
- Modify: `native-procs/src/main.rs`, `native-threads/src/main.rs`,
  `native-ping/src/main.rs`, `native-fault/src/main.rs` (one new line each, right
  before their existing `read_restricted_request_minimal(reader)` call)
- Test: existing `tests/test_native_command_*.crush`/`native_command_*` system
  tests must keep passing; one new test for the no-shared-version case

**Interfaces:**
- Consumes: Task 3's `negotiate_as_initiator` (crush-lang side), Task 6's
  `negotiate_restricted_protocol_version` (the 4 binaries' side).

- [ ] **Step 1: Run the existing native-command suite to confirm current baseline**

Run: `cargo test --test system -- native_command`

- [ ] **Step 2: Insert `negotiate_as_initiator` into `crush-lang/src/command/native.rs`'s
  `eval()`**, at the point it currently writes the request via
  `write_native_request`/`serialize_writer` — before that write, over the same
  child-process stdin/stdout handles `eval()` already has

- [ ] **Step 3: Insert one call to `negotiate_restricted_protocol_version(reader, destination)`
  at the top of each of the 4 binaries' request-handling code, immediately before
  their existing `read_restricted_request_minimal(reader)` call** — identical
  one-line change in all 4 files; if the 4 call sites' surrounding code isn't
  byte-identical, match each file's own existing error-handling style rather than
  introducing a new one

- [ ] **Step 4: Run the existing suite again to confirm nothing broke**

Run: `cargo test --test system -- native_command`
Expected: same pass/fail counts as Step 1's baseline

Note: same reasoning as Tasks 4/5 — every native command this repo ships is
invoked as the exact matching binary crush was built/installed with in this test
environment, so a real end-to-end mismatch isn't producible here. That path is
covered by Task 3 (the general negotiation logic) and Task 6 (the degenerate
single-version responder specifically) already.

- [ ] **Step 5: Commit**

```bash
git add crush-lang/src/command/native.rs native-procs/src/main.rs native-threads/src/main.rs native-ping/src/main.rs native-fault/src/main.rs
git commit -m "feat: negotiate pup protocol version for native commands"
```

---

### Final step: full suite

- [ ] Run `cargo build --workspace && cargo test --workspace --no-fail-fast` and
  confirm no regressions beyond this project's known, pre-existing
  environment-specific failures (sudo/NSS/pty — see CLAUDE.md). `--workspace`
  matters: a plain `cargo test` from the repo root only runs `default-members`
  (`crush`, `crush-lang`), which skips `crush-restricted-lang/tests/
  wire_compatibility.rs` (the cross-implementation proof that the two
  independent proto implementations agree on the wire) and the native binaries'
  own unit tests (`native-procs`, `native-threads`, `native-ping`,
  `native-fault`) — all of which this plan modifies.
- [ ] Regenerate `docs/builtins.html` per CLAUDE.md, since `$pup.to`'s own help
  text changed in Task 2.
