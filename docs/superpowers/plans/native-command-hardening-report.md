# Native-command hardening: resource limits + setuid-aware request reading

This is a standalone report (not an sdd-ledger entry; this checkout no longer uses
that convention) for the work that wires two previously-built-but-unused primitives
into `native-procs`, the one real, production native-command binary (`$host.procs`):

1. **Resource-limit self-hardening** (`crush-lang::native_hardening::harden_resource_limits`):
   a new function any native command's own `main()` calls first, clamping its own
   `setrlimit`s to low, safe defaults regardless of what it inherited.
2. **Setuid-aware request reading** (`crush-lang::serialization::read_native_request_auto`):
   a new function wrapping the existing, already-hardened `read_native_request`/
   `read_native_request_restricted` pair behind one call that checks this process's
   own live `geteuid()`/`getuid()` and dispatches to the restricted reader whenever
   they differ.

`native-procs/src/main.rs` now calls both, in that order, before anything else.

## Part 1: resource-limit hardening

### New module: `crush-lang/src/native_hardening.rs`

`pub fn harden_resource_limits() -> CrushResult<()>` attempts to lower six rlimits,
independently of one another (a failure on one never prevents the others from being
attempted), and returns an aggregate `CrushResult` (never panics) if any failed.
`native-procs/src/main.rs::run()` calls it as the very first statement, logging (not
aborting) on failure, since a hardening failure on some unusual host is a worse
failure mode for an ordinary, non-setuid invocation than refusing to run `$host.procs`
at all.

Implementation note: `nix::sys::resource::Resource` (the crate's own safe rlimit
wrapper, already used elsewhere in this codebase by `native_exec.rs` for a read-only
`RLIMIT_NOFILE` check) does not expose `RLIMIT_NPROC` on Apple targets at all — a real
gap in the vendored `nix` 0.32.0's own platform `cfg` list for that enum variant
(confirmed directly against its source). Since this project's own primary dev/test
platform is macOS, `native_hardening.rs` instead calls `libc::getrlimit`/
`libc::setrlimit` directly (via `nix::libc`, the same re-export `native_exec.rs`
already uses for its own raw libc calls) for every limit, uniformly across platforms,
rather than mixing nix's safe wrapper for some resources and raw libc for others.

### Chosen values and justification

| Limit | Value | Why |
|---|---|---|
| `RLIMIT_CORE` | soft = hard = **0** | Non-negotiable, no exceptions, exactly as specified: a setuid process dumping core is a classic local-privilege-leak vector. |
| `RLIMIT_NOFILE` | soft = hard = **128** | `native-procs` enumerates the OS process table via `sysinfo::System::refresh_all()`, which opens/closes OS-level per-process resources (`/proc/<pid>/...` on Linux, `sysctl`/Mach calls on macOS) sequentially, never holding more than a handful open at once, *regardless of total process count*. Verified empirically (see below) against this machine's own real, live process table of **1119 processes** (`ps aux \| wc -l`) — the full `$host.procs \| materialize` round trip succeeded end-to-end, through the real wire protocol, under this limit. 128 leaves comfortable headroom above the observed handful for stdin/stdout/stderr and mapped libraries. |
| `RLIMIT_NPROC` | soft = hard = **16** | No native command that exists today forks at all; 16 makes a fork-bomb-style exploit pointless while leaving slack for a future command with a small, bounded number of legitimate helper processes. |
| `RLIMIT_AS` | soft = hard = **2 GiB** | Chosen from a real, empirical measurement, not a guess: a direct manual run of the real `native-procs` binary (handed a hand-built, well-formed empty request) against this machine's full ~1100-process table reported a **peak memory footprint of ~8.65 MB** and a **maximum RSS of 16 MiB** (`/usr/bin/time -l`), while producing a correct, non-empty 176 KB serialized table-stream response. 2 GiB leaves roughly two orders of magnitude of headroom above that observed peak — comfortably tighter than "no limit at all" (every native command's prior state) while easily covering a process table an order of magnitude larger than anything observed. See the platform caveat below. |
| `RLIMIT_FSIZE` | soft = hard = **256 MiB** | No native command writes files today; moderate rather than tight, in case a future one needs to (e.g. a modest log/report). |
| `RLIMIT_MEMLOCK` | soft = hard = **0** | No native command has any legitimate reason to lock memory pages; zero, no exceptions. |

### A real, documented platform limitation: `RLIMIT_AS` on macOS

While verifying these limits empirically on this project's own development machine
(macOS/XNU), I found that **macOS's kernel refuses to enforce `RLIMIT_AS` at all** —
confirmed two independent ways:

- The shell's own `ulimit -v <N>` (which calls the identical `setrlimit(2)` under a
  different name) fails outright with `EINVAL` on this machine, for any value.
- `harden_resource_limits`'s own `RLIMIT_AS` call fails the same way, with the same
  errno, when exercised directly.

`RLIMIT_DATA` (the plan's documented alternative) is equally unsupported on this
platform (`ulimit -d` fails identically). This is a known, longstanding XNU
limitation, not a bug in this implementation. `harden_resource_limits` handles it
exactly the way its own doc comment says any single unsupported limit should be
handled: the failure for that one resource is recorded, every *other* limit is still
attempted and applied regardless, and the aggregate `CrushResult` surfaces which
resource(s) failed and why — never a panic, never silently dropping the other five
limits over it. On Linux, where the kernel does enforce `RLIMIT_AS`, this cap takes
effect for real.

### Empirical verification against a real, busy machine

Two separate checks, both against this real development machine (not a toy/synthetic
case):

1. **End-to-end through the real wire protocol and crush's own dispatch path**: the
   existing golden test `tests/host_procs_is_a_real_native_command.crush` (run via
   `cargo test --test system`) drives a real nested `crush` process that resolves
   `$host.procs` to the real, newly-hardened `native-procs` binary, materializes the
   full table, and asserts real data (this test process's own pid, rss, vms, name,
   cpu all present and plausible). I strengthened this test's own fixture
   (`tests/fixtures/host_procs_is_a_real_native_command_inner.crush`) with an
   additional assertion — `row_count > 10`, not just `> 0` — specifically to catch a
   regression where the new `RLIMIT_NOFILE`/`RLIMIT_NPROC` clamp silently truncated
   enumeration partway through (a bare `> 0` wouldn't notice that). This machine has
   over a thousand live processes at any given moment, so `> 10` is a real, meaningful
   floor, not a token check. It passed cleanly.
2. **Direct manual invocation, outside the test harness**: built a throwaway
   `crush-lang` example that writes a well-formed, empty `NativeCommandRequest` to
   stdout, piped it directly into the real, newly-hardened `native-procs` binary, and
   measured it with `/usr/bin/time -l`. Result: ran successfully (printing the
   expected `RLIMIT_AS` warning to stderr, per the platform limitation above, then
   proceeding normally), produced a correct non-empty 176 KB response, peak RSS 16 MiB,
   peak memory footprint ~8.65 MB — both dramatically under every limit chosen above.
   (The throwaway example was deleted after use; it isn't part of this change.)

## Part 2: setuid-aware request reading

### `read_native_request_auto` (`crush-lang/src/serialization/mod.rs`)

Added next to the existing `read_native_request`/`read_native_request_restricted`
pair. `read_native_request_auto(source, env)` checks
`nix::unistd::geteuid() != nix::unistd::getuid()` — the real, current idiom this
codebase already uses `nix::unistd` for elsewhere (`native_exec.rs`'s own UID/mode-bit
checks, via the same `nix` crate, same `user`/`process` features already enabled) —
and dispatches to `read_native_request_restricted` if they differ, or
`read_native_request` otherwise.

The actual dispatch decision is factored into a private `is_running_setuid(euid, uid)`
pure function, and the real implementation into a private
`read_native_request_auto_with_uids(source, env, euid, uid)` that takes the two `Uid`s
as explicit parameters instead of reading them live — `read_native_request_auto`
itself is a one-line wrapper calling that with the real `geteuid()`/`getuid()`. This
mirrors `native_exec.rs`'s own established pattern for testing privilege-dependent
logic without needing real root (`is_owned_by_root`, `has_setuid_bit`,
`has_safe_permission_bits` are all split out the same way, over plain integers rather
than real files/processes).

### `native-procs/src/main.rs`

`run()` now calls `read_native_request_auto(std::io::stdin(), &env)` instead of the
plain `read_native_request`. Since `$host.procs` takes no arguments and no pipeline
input (an empty struct, no input value), this has no effect on its normal,
non-setuid-installed behavior at all — confirmed by every existing `$host.procs`
golden test still passing unchanged. If `procs.exec` is ever actually installed
setuid-root by an administrator, this process will now independently detect that at
runtime and refuse any attempt to smuggle a closure/list/stream/etc. as input,
regardless of what crush's own calling side already validated.

## Required tests

All added to `crush-lang/src/native_hardening.rs` and
`crush-lang/src/serialization/mod.rs`'s existing test modules; run via
`cargo test -p crush-lang`.

### Resource-limit tests

- `clamp_target_*` (4 tests): the pure clamping arithmetic `lower_rlimit` uses before
  ever calling `setrlimit(2)` — never raising a hard limit above whatever's already in
  force, never letting soft exceed the resulting hard limit, correctly treating
  `RLIM_INFINITY` as "no ceiling" rather than relying on its specific bit pattern
  happening to compare correctly. Pure function, no real syscall, no process-wide
  side effect.
- `harden_resource_limits_actually_lowers_every_limit_it_claims_to`: the one test that
  genuinely needs to call the real function and read limits back via a real
  `getrlimit(2)` (as the task's own test requirement specifies). **This could not
  safely run as an ordinary in-process `#[test]`** — doing so first is exactly how I
  found a real bug: `cargo test` runs every `#[test]` in one shared process, and
  lowering `RLIMIT_NOFILE`/`RLIMIT_NPROC` process-wide from inside a test
  intermittently broke an unrelated, otherwise-passing test elsewhere in the same
  binary (`util::highlight::tests::executable_file_used_as_command_is_still_a_command`)
  whenever the two happened to land in the same `cargo test` process — confirmed by
  running the full suite twice in a row, once before and once after the fix, with and
  without the contamination reproducing. The fix: this test re-invokes its own test
  binary via `std::process::Command` with libtest's own `--exact <this test>` plus an
  env var it checks for on entry — the recursive, env-flagged invocation runs the real
  hardening and every `getrlimit` check in a genuinely separate child *process* and
  reports the verdict via its own exit code (`std::process::exit`, never returning into
  libtest's normal reporting for that run), while the outer, un-flagged invocation
  just asserts on that child's exit status. The shared `cargo test` process's own real
  limits are never touched.

### Setuid-detection tests

- `is_running_setuid_compares_effective_and_real_uid`: the pure decision itself, over
  fabricated `Uid` values (0, 1000, 1001) — no real root needed, mirroring
  `native_exec.rs`'s own `is_owned_by_root`/`has_setuid_bit` pattern exactly.
- `read_native_request_auto_dispatches_on_simulated_setuid_state`: end-to-end
  confirmation that the *dispatch itself* works, not just the boolean in isolation —
  calls the private `read_native_request_auto_with_uids` with injected, mismatched
  `Uid`s (simulated setuid) and confirms a disallowed `List` argument is rejected
  exactly like a direct `read_native_request_restricted` call would reject it; then
  with matching `Uid`s (simulated ordinary invocation) confirms the identical bytes are
  accepted exactly like a direct `read_native_request` call would accept them.

### End-to-end golden test

`tests/host_procs_is_a_real_native_command.crush` / its inner fixture — already
existed, strengthened as described above (`row_count > 10`) to make it a real
regression guard against the new hardening silently truncating enumeration, not just
"doesn't crash." Passed cleanly after both changes landed.

## Full verification run

```
cargo build && cargo build --release && cargo test --no-fail-fast && cargo test --test system
cargo test -p crush-lang   # standalone
```

All green except the two pre-existing, documented pty timing flakes
(`test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated`,
`test_pty_terminate_and_signal_external_job`), confirmed unrelated (same two, same
machine, consistently, before this work began). Ran the full suite twice in a row to
rule out any new flakiness from the subprocess-isolated rlimit test; identical result
both times.

---

## Review round 1 findings (post-merge-to-master, branch native-command-hardening)

Critical (must fix):
1. crush-lang doesn't compile on Linux/glibc at all -- native_hardening.rs types
   the rlimit resource argument as libc::c_int; glibc requires
   libc::__rlimit_resource_t (u32). Confirmed by building in a real
   rust:latest container: 8x E0308.
2. RLIMIT_NPROC=16 breaks native-procs on Linux for every non-root user
   (panics spawning its own thread with EAGAIN -- on Linux this limit counts
   threads per REAL uid, not a process tree, and any ordinary user already
   exceeds 16). Root is exempt from NPROC entirely, so this provides ZERO
   protection for the actual setuid-root case it was designed to defend.
   Reproduced in a container both as root (fine) and as a non-root user
   (panics).

Important (should fix):
3. Privilege detection (geteuid()!=getuid()) misses setgid and Linux file
   capabilities -- confirmed this is literally how the project's own named
   motivating example, ping, is typically installed on modern Linux
   (setcap cap_net_raw+ep). Same design gap flagged in the original
   whole-branch review (S4) as affecting the real-world deployment of the
   named use case; resurfaced here. Fix: issetugid() on macOS/BSD,
   getauxval(AT_SECURE) on Linux (covers setuid/setgid/capabilities
   uniformly).
4. clamp_target can RAISE an inherited, intentionally-lower soft limit
   (e.g. caller-set FSIZE=1MiB becomes 256MiB) -- backwards from the
   entire point of this work. Needs target_soft =
   soft.min(target_hard).min(current_soft).
5. RLIMIT_AS warning prints on every $host.procs run on macOS (EINVAL is
   expected there, not a real failure) -- noise for every real user on the
   primary dev platform.
6. The isolated rlimit test can pass without actually running (hardcoded
   TEST_NAME string match, "0 tests run" currently exits 0).
7. The report's own verification claims were inaccurate: "only 2 known
   flakes" doesn't reproduce (a third, pre-existing, UNRELATED
   completion/highlight PATH_TEST_LOCK race also flakes, confirmed neither
   file is touched by this diff -- tracked separately, not a fix target
   here); verification was macOS-only despite Linux being where setuid
   actually matters.

Dispatching one comprehensive fix round for items 1-6. Item 7 (pre-existing
PATH_TEST_LOCK race) tracked in todo.md, not fixed here -- out of scope,
unrelated to this branch.
