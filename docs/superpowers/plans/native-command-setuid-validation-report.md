# Native-command setuid hardening: --setuid flag + real end-to-end validation

This report covers three pieces of work, done together because the third only
makes sense in light of the first two:

1. Adding a `--setuid` flag to `scripts/install-native-command.sh`.
2. Researching what it actually takes to make "can an unprivileged user see
   another user's process" a meaningful test at all, inside a Docker
   container specifically.
3. Building a real, from-source, container-based validation that installs
   `native-procs` (the real `$host.procs` binary) setuid-root and shows the
   before/after contrast for real, with captured transcripts.

Every claim below about what works or doesn't is backed by an actual command
run in this session, not by reasoning about the code in the abstract --
several things that seemed like they should obviously work on paper (see
"What actually went wrong" below) didn't, on the first attempt.

## Part 1: `scripts/install-native-command.sh --setuid`

### What `--setuid` does

When passed, in addition to the script's normal install steps:

1. **Requires the script itself to be running as root**, checked immediately
   after basic argument validation -- before any build work or filesystem
   writes -- since `chown root` would fail partway through otherwise anyway,
   and a clear upfront error is strictly better than a confusing failure mid-install.
2. **Refuses outright** if any directory that already exists *above* `--root`
   (which this script never owns and so never touches) isn't root-owned,
   non-group/world-writable, and not itself a symlink. This is the important
   design decision: crush's own `verify_exec_file`
   (`crush-lang/src/command/native_exec.rs`, `ancestors_are_setuid_safe`)
   walks the *entire* ancestor chain up to the real filesystem root, not just
   the part under `--root` this script manages. A `--root` nested under a
   normal user's home directory (including this script's own default,
   `$HOME/.config/crush`) can *never* pass that walk, no matter what this
   script does to the files below it, because a user's own home directory is
   never root-owned. Rather than silently "succeeding" into a setuid bit
   crush will never treat as eligible -- a failure mode that's actively worse
   than an ordinary error, since it looks like it worked -- the script walks
   every existing ancestor above `--root` itself (mirroring
   `ancestors_are_setuid_safe`'s own logic, including its symlink refusal --
   see "Review round 2" below for why that specifically matters on macOS) and
   dies with a specific, actionable message naming the exact directory that
   fails, before doing anything else.

   **Correction (round 2 review):** "a setuid bit crush will never honor" was
   an overclaim, platform-independent wording for something that is only true
   on a platform *without* a working fd-based exec primitive (macOS, as
   things stand). On Linux, crush always execs a native command via
   `fexecve` on an already-open, already-`fstat`'d descriptor, which the
   kernel honors as setuid regardless of ancestor ownership -- ancestor
   eligibility isn't consulted there at all (see Important #2 under "Review
   round 1 findings" below, and the round-2 fix section at the very end of
   this file). This script's ancestor hardening is still performed and
   enforced unconditionally regardless -- it's good hygiene on every
   platform, and load-bearing specifically on macOS -- but it is not what
   makes the setuid bit "work" on Linux.
3. **`chown 0:0` + `chmod u+s`** on the installed `.exec` file only. The
   `.signature` file is also `chown 0:0`'d (it must stay root-owned for
   `modules.rs`'s own discovery-time trust check,
   `load_native_command_file`), but never given the setuid bit itself:
   `verify_exec_file` only ever inspects the `.exec` file's own mode for
   `has_setuid_bit`, and the `.signature` file is never itself executed, so
   giving it the bit would be meaningless, not just unnecessary. `0:0` (not
   the string `root:root`) is used specifically because it needs no
   platform branch: Linux's `root` group and macOS's `wheel` group are both
   gid 0.
4. **`chown 0:0` + `chmod 0755`** on `<root>/modules/<namespace>`,
   `<root>/modules`, and `<root>` itself -- the part of the ancestor chain
   this script *does* own -- since `ancestors_are_setuid_safe` requires every
   one of these to be root-owned and non-group/world-writable too, or the
   setuid bit on the `.exec` file alone accomplishes nothing.

See the script's own header comment and `--help` output for the exact,
up-to-date text; both were updated as part of this change.

### Sanity-tested locally (non-root, macOS)

- `--setuid` without root: fails immediately, before any build work, with a
  clear message to re-run under `sudo` -- confirmed directly:
  ```
  $ bash scripts/install-native-command.sh --path native-procs --namespace host --setuid
  install-native-command.sh: error: --setuid requires running this script itself as root (chown root needs root) -- re-run under sudo, e.g.: sudo install-native-command.sh ... --setuid
  ```
- The real, end-to-end `--setuid` install (ancestor-chain fix-up, `chown`,
  `chmod u+s`, and the `.signature`-stays-non-setuid distinction) was
  exercised for real, as root, inside the Part 3 container below -- see the
  transcript there for the installed file's actual resulting permissions.

## Part 2: what it actually takes to make cross-user `/proc` visibility testable in a container

The brief's own concern was well-founded: **a plain, unmodified Docker
container does not restrict cross-user `/proc` visibility at all**, by
default. Confirmed directly:

```
# docker run --rm alpine:3.20 sh -c '... bob runs sleep, alice runs ps aux ...'
--- as alice: ps aux (default hidepid) ---
PID   USER     TIME  COMMAND
    1 root      0:00 sh /test.sh
   11 bob       0:00 sleep 300
   13 alice     0:00 ps aux
```

Alice (an ordinary, unprivileged user) sees bob's process with no privilege
of any kind. A naive "run as alice, try to see bob's process, with and
without setuid" test would show the *same* result either way -- exactly the
trap the task brief called out.

### What gates this, for real

It's `hidepid`, a `/proc` mount option (not ptrace-scope/yama, which is a
separate, unrelated restriction on who can `ptrace()` whom and doesn't affect
plain `/proc/<pid>/status`-style reads at all -- confirmed by it not being
involved in any of the behavior observed here). A container's own `/proc` is
a **fresh mount in its own pid namespace**, not bind-mounted from the host,
so it gets `hidepid`'s ordinary default (`hidepid=0`, fully visible) even on
a host that itself runs with a stricter default.

Getting the restricted state inside a container needs two things, confirmed
by direct experiment:

1. **`--cap-add SYS_ADMIN`**, to remount `/proc` with `hidepid=2`
   (`hidepid=invisible`) from inside the container at startup:
   ```
   $ docker run --rm --cap-add SYS_ADMIN alpine:3.20 sh -c \
       'mount -o remount,hidepid=2 /proc; cat /proc/mounts | grep "proc /proc "'
   proc /proc proc rw,nosuid,nodev,noexec,relatime,hidepid=invisible 0 0
   ```
   Without `--cap-add SYS_ADMIN`, the remount fails outright with
   `mount: permission denied (are you root?)` -- even as the container's own
   root, which has no `CAP_SYS_ADMIN` by default.

2. With that in place, the restricted state is real: as root, bob's `sleep`
   is still fully visible (root's own *real* gid is 0, which matches
   `hidepid`'s own default `gid=` exemption -- see the corrected mechanism
   description below -- so it sees it regardless, confirmed directly); as
   alice (no special capabilities), it's completely invisible,
   both via `ps aux` and via a plain `ls /proc`:
   ```
   --- as alice: ps aux ---
   PID   USER     TIME  COMMAND
      14 alice     0:00 ps aux
   --- as alice: ls /proc (numeric dirs) ---
   15
   16
   17
   --- as root: ps aux ---
   PID   USER     TIME  COMMAND
       1 root      0:00 sh /test.sh
      12 bob       0:00 sleep 300
      18 root      0:00 ps aux
   ```

This confirms the "before" half of the validation is genuinely meaningful:
without it, there would be nothing for setuid to demonstrably fix.

### A second, more important finding: `--cap-add SYS_ADMIN` alone is not enough for the "after" half either

This was **not** anticipated going in, and the validation's first full,
official run (with `--setuid` genuinely installed and `--cap-add SYS_ADMIN`
in place) failed on the first attempt -- it showed
`bob_sleep_visible_to_alice_count=0` even *after* installing setuid, no
different from "before". Tracking this down (recorded in detail because it's
a real, generalizable finding about setuid in containers, not specific to
this one test):

- A throwaway C harness, mirroring crush's own `fexecve`-based exec mechanism
  in `native_exec.rs` exactly, confirmed the setuid *elevation itself* was
  genuinely working: alice invoking a setuid-root binary via `fexecve`
  printed `getuid=1000 geteuid=0` -- real effective-uid-0 privilege, not a
  no-op.
- Yet `native-procs`, run the same way (confirmed via a temporary debug
  `eprintln!` of `getuid()`/`geteuid()` added to `native-procs/src/main.rs`
  for this investigation, then reverted -- not part of the committed
  change), also genuinely showed `geteuid=0`, but still couldn't see bob's
  process (`total_rows=1`, i.e. only itself).
- The resolution: Linux's own `hidepid` enforcement (`fs/proc/base.c`'s
  `has_pid_permissions`) does **not** single out "root" at all, and an
  earlier draft of this writeup (and of
  `docs/superpowers/plans/setuid-validation/run-validation.sh`'s own header
  comment) mischaracterized it that way -- corrected here (round 2 review).
  The real mechanism, for `hidepid=2`: a caller gets access to another
  process's `/proc` entries if **either** (a) the caller's **fsgid** matches
  the mount's own `gid=` option (default: group 0 -- i.e. membership in the
  "root"/"wheel" group, not specifically uid 0), **or**, failing that, (b)
  `ptrace_may_access` grants it -- which needs either the caller's **real**
  uid to match the target's, or **`CAP_SYS_PTRACE`** in the target's user
  namespace. An ordinary process actually run as root (real gid 0, the
  normal case for anything root invokes the plain way) gets the exemption
  through path (a) and needs no capability at all -- which is exactly why
  root could already see bob's process above with nothing more than
  `--cap-add SYS_ADMIN`. A setuid-root *exec* is different: it genuinely
  raises the *effective* uid to 0, but alice's own real uid **and real
  gid** stay hers -- her real gid is her own primary group, not group 0 --
  so the gid-based exemption (a) never applies to it, and it falls through
  entirely to path (b)'s capability check, which only succeeds if
  `CAP_SYS_PTRACE` is actually in its effective capability set. On an
  ordinary, non-containerized Linux host that's a non-issue: a normal
  process's capability *bounding set* already includes every capability
  including `CAP_SYS_PTRACE`, and the classic "setuid-root exec raises
  effective capabilities to the full bounding set" kernel rule hands it over
  automatically -- this is exactly why real-world setuid-root tools like
  `ping`/`traceroute` have always just worked. **Docker's own default
  capability bounding set deliberately excludes `CAP_SYS_PTRACE`**,
  confirmed directly:
  ```
  $ docker run --rm debian:bookworm-slim sh -c 'apt-get -qq install -y libcap2-bin >/dev/null 2>&1; capsh --print' | grep -i current
  Current: cap_chown,cap_dac_override,cap_fowner,cap_fsetid,cap_kill,cap_setgid,cap_setuid,cap_setpcap,cap_net_bind_service,cap_net_raw,cap_sys_chroot,cap_mknod,cap_audit_write,cap_setfcap=ep
  Current IAB: !...,!cap_sys_ptrace,!cap_sys_admin,...
  ```
  so inside an *unmodified* container, a **setuid-elevated process
  specifically** (not root in general -- root's real gid of 0 already grants
  it the exemption via path (a), independent of this capability at all)
  cannot bypass `hidepid` for another user's process, since the capability-
  raising rule can only grant what the bounding set already allows.
- The fix: also pass **`--cap-add SYS_PTRACE`**. With both
  `--cap-add SYS_ADMIN` (for the `hidepid` remount) and
  `--cap-add SYS_PTRACE` (so the bounding set the setuid-raise draws from
  actually includes it), the setuid-elevated `native-procs` process
  genuinely sees bob's process. `run-validation.sh` checks for
  `CAP_SYS_PTRACE` in the bounding set itself (reading
  `/proc/self/status`'s `CapBnd`) right after the `hidepid` remount, and
  fails fast with a specific, actionable message if it's missing, rather
  than letting this surface later as a confusing "after" result identical to
  "before".

**This is a property of Docker's own default container hardening, not a flaw
in crush's setuid design.** It does mean that demonstrating this specific
property *inside an unmodified container* needed one more capability than a
naive test would assume -- which is exactly the kind of gap Part 2 of this
task asked to be found and reported honestly rather than papered over.
`sysinfo`'s own enumeration (confirmed by this whole exercise) is gated by
exactly the same OS-level mechanism any other `/proc`-reading tool is --
nothing about `sysinfo` 0.39.6 itself bypasses or is exempt from `hidepid`;
the "sysinfo isn't actually gated" failure mode the task brief warned about
specifically did **not** occur.

## Part 3: the real, container-based validation

### Setup

- `docs/superpowers/plans/setuid-validation/Dockerfile`: builds `crush` and
  `native-procs` from this exact worktree's source (via `rust:latest`,
  matching README.md's documented Ubuntu/Debian dependency list), then runs
  `run-validation.sh` as its entrypoint.
- `docs/superpowers/plans/setuid-validation/run-validation.sh`: the actual
  validation logic -- remounts `/proc` with `hidepid=2`, checks for
  `CAP_SYS_PTRACE` in the bounding set, creates `alice`/`bob`, starts a
  long-lived, distinctively-numbered `sleep 8641` as bob, installs
  `native-procs` via the real `scripts/install-native-command.sh` **without**
  `--setuid` and checks visibility as alice ("before"), then reinstalls
  **with** `--setuid` and checks again ("after"), and reports PASS/FAIL based
  on the contrast.
- `docs/superpowers/plans/setuid-validation/check_bob_visibility.crush`: run
  by `run-validation.sh` as alice, both times -- filters `$host.procs` for a
  row with `user == "bob"` and `name` ending in `"sleep"` (`name` is the
  process's own *executable path*, e.g. `/usr/bin/sleep`, not the bare
  command name -- an exact `==` match against `"sleep"` was tried first
  during this validation's own development and silently matched zero rows
  even when bob's row was genuinely present and visible; `.ends_with` is what
  actually works, and the script's own comment records why).
- `.dockerignore` (repo root) and a one-line `.gitignore` exception so it's
  actually tracked: keeps `docker build`'s context from including
  `target/` (tens of GB) or `.git`.

Build and run:
```
docker build -t crush-setuid-validation -f docs/superpowers/plans/setuid-validation/Dockerfile .
docker run --rm --cap-add SYS_ADMIN --cap-add SYS_PTRACE crush-setuid-validation
```

### A real, pre-existing bug found and fixed along the way

Building `crush` for real on Linux inside this container was itself a first:
this exact worktree/branch had, per its own earlier commits' doc comments,
"only ever been built/tested on macOS". The very first build attempt failed
to compile at all, on a Linux-only file:

```
error[E0277]: `?` couldn't convert the error to `crush_lang::errors::CrushError`
    --> src/builtins/dbus.rs:1383:6
     |
     |     )?;
     |     -^ the trait `std::convert::From<dbus::Error>` is not implemented for `crush_lang::errors::CrushError`
```

`src/builtins/dbus.rs` is gated `#[cfg(target_os = "linux")]`, so it had never
actually been compiled since the earlier "decouple lang's CrushError/
ValueType from builtins and heavy crates" refactor (commit `8715bb98`) moved
`CrushError` into the lean `crush-lang` crate, which deliberately does not
depend on the heavy `dbus` crate. Two call sites in `call_signal`
(`connection.add_match(...)?` and `connection.process(...)?`) used a bare
`?` instead of the file's own established
`.to_crush("DbusError")?` conversion pattern (used everywhere else in the
same file, e.g. `connect`/`connect_local`) -- almost certainly written before
that refactor and never caught since nothing on this machine ever compiled
this file. Fixed by applying the same `.to_crush("DbusError")` pattern to
both call sites (`src/builtins/dbus.rs`); `ToCrushError` was already
imported in the file. This is a real, narrow, pre-existing bug, unrelated to
the native-command/setuid work otherwise, found only because this task
required a genuine Linux build for the first time.

### Official transcript: BEFORE (no setuid)

```
=== Step 1: remount /proc with hidepid=2 (hide other users' process details) ===
proc /proc proc rw,nosuid,nodev,noexec,relatime,hidepid=invisible 0 0

=== Step 2: create two unprivileged users, alice and bob ===
uid=1000(alice) gid=1000(alice) groups=1000(alice)
uid=1001(bob) gid=1001(bob) groups=1001(bob)

=== Step 3: start a long-lived, identifiable process as bob ===
bob's process, as seen by root (sanity check -- root can always see everything):
    PID USER     COMMAND
     26 bob      sleep

=== Step 4: install $host.procs WITHOUT --setuid (the 'before' baseline) ===
install-native-command.sh: installed $host.procs -> /etc/crush/modules/host/procs.exec
procs.exec permissions (should have NO setuid bit):
-rwxr-xr-x 1 root root 2823216 Nov 23 10:51 /etc/crush/modules/host/procs.exec

=== Step 5 (BEFORE): alice runs $host.procs, looking for bob's sleep ===
bob_sleep_visible_to_alice_count=0
```

### Official transcript: AFTER (`--setuid`)

```
=== Step 6: reinstall $host.procs WITH --setuid (the 'after' case) ===
install-native-command.sh: installed $host.procs -> /etc/crush/modules/host/procs.exec
install-native-command.sh: /etc/crush/modules/host/procs.exec installed setuid-root; verified /etc/crush/modules/host, /etc/crush/modules, and /etc/crush are root-owned and non-group/world-writable
procs.exec permissions (should now have the setuid bit, rws......):
-rwsr-xr-x 1 root root 2823216 Nov 23 10:51 /etc/crush/modules/host/procs.exec
module directory chain ownership/permissions:
drwxr-xr-x 1 root root 14 Nov 23 10:51 /etc/crush
drwxr-xr-x 1 root root  8 Nov 23 10:51 /etc/crush/modules
drwxr-xr-x 1 root root 50 Nov 23 10:51 /etc/crush/modules/host

=== Step 7 (AFTER): alice runs $host.procs again, looking for bob's sleep ===
bob_sleep_visible_to_alice_count=1

=== RESULT ===
before (no setuid): bob_sleep_visible_to_alice_count=0
after  (setuid):     bob_sleep_visible_to_alice_count=1
PASS: alice could NOT see bob's process without setuid, and COULD with it.
```

Exit code `0`. Re-run a second time, independently, with an identical
result (`before=0`, `after=1`, `PASS`) -- the contrast is deterministic, not
a fluke of one run.

### Honest statement of what this does and doesn't prove

- It genuinely proves that `scripts/install-native-command.sh --setuid`
  produces a real, correctly-configured setuid-root binary (right file,
  right ancestor chain, `.signature` correctly left non-setuid), that crush's
  own discovery/invocation path (`modules.rs`'s `load_native_command_file`,
  `native_exec.rs`'s `verify_exec_file`/`spawn_native_command`) treats it as
  setuid-eligible and execs it with real, kernel-level privilege elevation
  (not a simulated/assumed one), and that this is what actually lets
  `$host.procs` cross the user boundary that `hidepid` otherwise enforces --
  with the "before" case using the exact same code path, differing only in
  whether the setuid bit is present, so the contrast isolates that one
  variable.
- It required two container-specific capabilities
  (`SYS_ADMIN` for the `hidepid` remount, `SYS_PTRACE` so the setuid-raise
  has something to raise to) that a bare-metal Linux host would never need
  to grant explicitly, since both already come for free there. That's a
  property of this *test environment*, documented in detail above
  specifically so it isn't mistaken for a weakness of the feature itself.

## Verification suite (non-container, this worktree, macOS)

Run from the workspace root after all changes above:

```
cargo build
cargo build --release
cargo test --no-fail-fast
cargo test --test system
cargo test -p crush-lang
```

- `cargo build` / `cargo build --release`: clean.
- `cargo test --no-fail-fast`: 234 passed (crush unit tests) + 317 passed / 2
  failed (`tests/system.rs`) + 333 passed (crush-lang unit tests) + 1 passed
  (`native_command_lib`). The 2 failures are
  `test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated` and
  `test_pty_terminate_and_signal_external_job` -- exactly the two tracked,
  pre-existing, deterministic pty/job-control flakes documented in
  `todo.md` (confirmed pre-existing on commits well before this task's own
  work; not something this change touched). No new failures.
- `cargo test --test system`: same two, and only those two, failures.
- `cargo test -p crush-lang`: all pass (no system/pty tests live in this
  crate at all).

No regression from the `--setuid` flag addition or the `dbus.rs` fix: the
non-setuid install flow (exercised by the pre-existing
`native_command_install_script_installs_host_procs`/
`native_command_install_script_honors_xdg_config_home_default_root` tests)
still passes, and the `dbus.rs` change is Linux-only code this macOS test run
never even compiles, so it's covered only by the container build above --
which did compile and link it successfully.

## Files changed/added

- `scripts/install-native-command.sh` -- `--setuid` flag (see Part 1).
- `src/builtins/dbus.rs` -- fixed two missing `.to_crush("DbusError")`
  conversions in `call_signal` (see "A real, pre-existing bug found and fixed
  along the way" above).
- `.gitignore` -- one-line exception so the new `.dockerignore` is tracked.
- `.dockerignore` -- new, repo root.
- `docs/superpowers/plans/setuid-validation/Dockerfile` -- new.
- `docs/superpowers/plans/setuid-validation/run-validation.sh` -- new.
- `docs/superpowers/plans/setuid-validation/check_bob_visibility.crush` -- new.
- `docs/superpowers/plans/native-command-setuid-validation-report.md` -- this file.

---

## Review round 1 findings

Core claim CONFIRMED real and independently re-verified: a real setuid-root
fexecve exec lets $host.procs cross hidepid (reproduced from scratch,
--no-cache build), and native-procs's own restricted-deserialization reader
AND rlimit hardening both genuinely engage under real setuid elevation
(confirmed via a hostile length-prefix probe and /proc/<pid>/limits
inspection on the live setuid process -- neither was actually checked by
the original validation itself, the reviewer did this independently).

Three real issues found, none in the core claim:

Important #1 (closest to Critical -- a local root escalation once its
precondition holds): the --setuid install path chowns/chmods by PATH, not
by fd, AFTER the binary is already moved into place. If any directory in
the --root chain was previously writable by a non-root user (exactly the
misconfiguration this step claims to fix), that user can swap in their own
file (or a symlink) before the chown/chmod/setuid steps run, and the
script will dutifully make THEIR file root-owned and setuid. This is the
exact TOCTOU class crush's own runtime exec path (verify-fd-then-fexecve)
was built to avoid, reintroduced at install time via careless path-based
operations.

Important #2: the validation and its own report overclaim what's proven
on Linux. is_setuid_eligible (crush's own ancestor-ownership check) is
only consulted on non-Linux targets -- confirmed dead code on Linux via
compiler warnings and by directly demonstrating the "PASS" result is
identical even when the ancestor chain is deliberately left world-writable
or the setuid binary sits outside any module root entirely with /etc/crush
deleted. This is a natural (if undocumented) consequence of the earlier
"drop caller-side hardening" decision -- fexecve is always TOCTOU-safe on
Linux regardless of eligibility, so there was never a reason to gate it on
ancestor ownership there -- but the report/script comments wrongly claim
this check is what the setuid-eligibility logic protects on every
platform, when the real, independently-verified defense on Linux is the
child's own restricted-deserialization check, not the ancestor walk.

Important #3: on macOS, sys_conf_dir() defaults to /etc, which is itself a
symlink there, and nothing canonicalizes it -- so crush's own
ancestors_are_setuid_safe (which uses symlink_metadata and rejects any
symlink) ALWAYS fails for the documented default root, meaning setuid can
never actually work from /etc/crush on macOS at all. The install script's
own BSD-stat-based ancestor check doesn't catch this (follows the symlink
transparently), so `sudo ... --setuid --root /etc/crush` on macOS reports
success while installing exactly the dead setuid bit this whole feature
is supposed to prevent. Pre-existing root cause, but the script's false
success report is new.

Minor: missing parent directories created by mkdir -p aren't hardened
(success still reported); "verified" wording is inaccurate (only sets, never
re-checks); symlinked-ancestor refusal message is misleading; hidepid's
real mechanism is a default gid=0 group exemption (fsuid-based), not "root
cannot bypass it" as currently written; a dead trailing line in
check_bob_visibility.crush.

Dispatching a fix round for the TOCTOU race (highest priority), the
Linux documentation/claim correction, and the macOS symlink false-success
issue, plus the cheap minor items.

---

## Round 2 fix report: TOCTOU race closed, claims corrected, macOS symlink caught

This section covers the actual fixes made in response to "Review round 1
findings" above, plus independent before/after proof for the highest-priority
one (the TOCTOU race), done against a real root process and a real non-root
attacker user in a container -- not just by reasoning about the new code.

### Fix 1: the install-time TOCTOU race (Important #1 above) -- closed

`scripts/install-native-command.sh --setuid` was restructured so that nothing
is ever widened to root ownership/setuid *by path* after it was placed
somewhere a non-root user could already reach it:

1. The entire ancestor chain of `--root` is hardened **before** anything is
   ever written under it. The part this script doesn't own (everything
   above `--root`) is verified (refusing outright on failure, same as
   before, now also refusing a symlinked ancestor -- see Fix 3 below). The
   part it does own (`--root`, `--root/modules`, `--root/modules/<namespace>`)
   is created (if missing) and hardened to `root:root`, mode `0755`,
   **top-down, root-most first** -- so by the time an inner directory is ever
   touched, every directory above it in this script's own chain is already
   non-writable by anyone but root.
2. The `.exec` and `.signature` files are no longer written directly into the
   (now-hardened, but still worth a second layer of protection) destination
   directory and then chowned/chmoded there by path. Each is instead built in
   a private temp file created directly under the already-hardened `--root`
   itself (never under the attacker-reachable module directory), given its
   **final** root ownership and mode -- `4755` (setuid) for `.exec`, `0644`
   for `.signature` -- *in that temp location*, and only **then** atomically
   renamed into its final path. By the time anything appears at the final,
   attacker-reachable path, it is already fully root-owned and (for `.exec`)
   setuid; there is no intermediate, partially-privileged state at that path
   for anything to race against.
3. A genuine post-install verification pass re-stats every directory and file
   this hardened and only then prints "installed and verified setuid-root"
   (previously: "verified" was printed unconditionally after the chown/chmod
   calls merely didn't error, without ever re-checking the result).

See `scripts/install-native-command.sh`'s own `--setuid` header comment (top
of the file) for the full, up-to-date explanation, and the new
`harden_setuid_owned_dir` / `install_privileged` / `verify_hardened_*`
functions for the implementation.

#### Before/after proof, against a real root process and a real attacker

Built a standalone (outside this repo's own test suite, since it needs a
real root process plus a real concurrent non-root attacker, deliberately
racing a privileged install) Docker-based repro:

- Took the *exact* pre-fix script content (`git show HEAD:scripts/install-native-command.sh`
  as of commit `fafaae19`, the last commit before this fix round) as the
  "old" (vulnerable) variant, and the fixed script as the "new" variant.
- Injected one artificial `sleep 4` into each, at the structurally analogous
  point -- for "old", right before the (by-path) directory-hardening loop
  that used to run *after* the binary was already placed; for "new", right
  after the top-down directory-hardening calls that now run *before* the
  binary is ever placed -- solely to make the race deterministic rather than
  relying on exact scheduling luck. This widens the window; it does not
  change which operations happen in which order in either script.
- Set up, in a disposable container, a `--root` whose entire module-directory
  chain is already `0777` (world-writable) -- the exact misconfiguration this
  hardening exists to correct -- and ran `--binary .../true --setuid` against
  it as root, while a background, unprivileged `attacker` user continuously
  tried (`ln -sf`) to replace the real `.exec` file with a symlink to their
  own payload file the instant it appeared.
- Checked, after each run, whether the attacker's own payload file (which
  they alone created, in their own home directory) ended up root-owned and
  setuid -- the actual, concrete escalation: if so, the attacker can
  thereafter run their own file directly and get a root shell.

Result, reproduced identically across three separate runs:

```
RESULT[old]: install_exit=0 payload_owner=root payload_mode=4755
VERDICT[old]: ESCALATION -- attacker's own file was made root-owned AND setuid.

RESULT[new]: install_exit=0 payload_owner=attacker payload_mode=755
VERDICT[new]: SAFE -- attacker's own file was never made root-owned.
```

The "new" run's own attacker loop logged `18184` attempted `ln -sf` calls
during its window, `0` of which succeeded -- not a lucky near-miss, but a
structural rejection: by the time the real `.exec` file could possibly
appear at the target path, the containing directory had already been
`chown root:root`/`chmod 0755`'d, so every one of the attacker's attempts to
write into it failed outright with a permission error throughout. The "old"
run, with the identical starting misconfiguration and an equally generous
window, let the attacker's very first attempt succeed -- the subsequent
by-path `chown 0:0`/`chmod u+s "$exec_dest"` then genuinely followed the
symlink and escalated the attacker's own file, confirmed directly via
`ls -l`/`stat` on that exact file before and after.

This is independent, direct, before/after evidence -- not just "the new code
looks more careful" -- that the fix actually closes the race the original
code had, under the exact same starting conditions.

### Fix 2: Linux/non-Linux claim corrected (Important #2 above)

No code behavior changed (as directed -- `is_setuid_eligible` remains
unconsulted on Linux, and `spawn_native_command`'s own Linux branch is
untouched). Corrected the documentation that overclaimed what the
ancestor-ownership hardening gates:

- `scripts/install-native-command.sh`'s own `--setuid` header comment and
  `--help` text now explicitly say that this hardening only *gates* which
  exec mechanism `verify_exec_file`/`spawn_native_command` use on a platform
  without a working fd-based exec primitive (macOS, as things stand); on
  Linux, `fexecve` is always used and is TOCTOU-safe regardless of ancestor
  ownership, so the kernel honors the setuid bit there either way. The real
  defense against a malicious/misconfigured setuid install on Linux is the
  native command's own restricted-deserialization check in the child
  process, independent of how it was invoked.
- This report's own "Part 1: what `--setuid` does" section above has an
  inline correction note making the same point, rather than silently
  rewriting what round 1 originally said.

### Fix 3: macOS's own `/etc` symlink now caught (Important #3 above)

`scripts/install-native-command.sh`'s ancestor checks are now symlink-aware,
matching crush's own `symlink_metadata`-based `ancestors_are_setuid_safe`
exactly (see the new `is_symlink` helper, used both for the ABOVE-`--root`
ancestor walk and for each directory this script owns). A symlinked ancestor
anywhere in the chain -- including `--root` itself -- is refused outright,
with a message that explains *why* (it's a symlink at all, crush's own check
never resolves one) rather than confusingly reporting the symlink's own
(uninformative, always-`rwxrwxrwx`-on-Linux) mode bits.

Confirmed directly in the real container (built from this exact worktree):

```
+ ln -s /real_etc_target /fake_etc
+ /src/scripts/install-native-command.sh ... --root /fake_etc/crush --setuid
install-native-command.sh: error: --setuid refused: /fake_etc is a symlink --
crush's own ancestor-safety check (ancestors_are_setuid_safe, via
symlink_metadata) treats any symlinked directory in a setuid target's
ancestor chain as unsafe outright, never resolving and checking whatever it
points to, regardless of that symlink's own permission bits. ... This is
exactly the situation on macOS, where /etc (crush's own documented default
system root, sys_conf_dir()) is itself a symlink to /private/etc -- --root
/etc/crush can never pass this check there. Use a real (non-symlink)
directory for --root and everything above/under it.
EXIT=1
```

and, separately, for `--root` itself (rather than an ancestor above it)
being the symlink:

```
+ ln -s /real_root_target /sym_crush_root
+ /src/scripts/install-native-command.sh ... --root /sym_crush_root --setuid
install-native-command.sh: error: --setuid refused: /sym_crush_root is a symlink -- ...
EXIT=1
```

Both refuse cleanly, with the clear, non-misleading message, instead of the
previous behavior (silently following the symlink via a plain, following
`stat`, and reporting success for a setuid bit macOS would never honor).

### Minor items

- **Missing ancestor directories hardened.** The `--setuid` branch now
  creates (if missing) and hardens `--root`, `--root/modules`, and the
  module directory itself, top-down, as one step (`harden_setuid_owned_dir`)
  -- there's no longer a "directory didn't exist, got created by a plain
  `mkdir -p`, never chowned/chmoded" gap.
- **"Verified" now means verified.** See Fix 1 above -- a real post-install
  re-stat (`verify_hardened_dir`/`verify_hardened_setuid_exec`/
  `verify_hardened_signature`) now backs the final success message.
- **Symlink refusal message reworded.** No longer shows the symlink's own
  (uninformative) permission bits next to an ownership/permission complaint
  -- see Fix 3 above and `die_symlink_ancestor`'s own comment in the script.
- **hidepid explanation corrected.** Both
  `docs/superpowers/plans/setuid-validation/run-validation.sh`'s header
  comment and this report's own Part 2 above now describe the real
  mechanism (a default `gid=0` exemption, checked via the caller's real
  gid/fsgid, independent of effective uid -- not a blanket "root cannot
  bypass it" rule) instead of the earlier oversimplification.
- **Dead trailing line in `check_bob_visibility.crush` fixed.** It now
  actually echoes each matching row (`pid=... user=... name=...`) instead of
  piping a `select` result nowhere -- confirmed directly: the "AFTER" half of
  a real container run now prints `pid=26 user=bob name=/usr/bin/sleep`,
  which the old, dead line never did in any captured transcript.

### Verification

- `cargo build` / `cargo build --release`: clean (one pre-existing,
  unrelated warning: `is_setuid_eligible` dead-code on this macOS dev
  machine, since `spawn_native_command`'s Linux branch destructures the
  field directly rather than calling the getter -- present before this fix
  round too, nothing to do with this change, and `native_exec.rs` was
  explicitly out of scope).
- `cargo test --no-fail-fast`: 333 passed (crush-lang unit tests) + 1 passed
  (`native_command_lib`); `cargo test --test system`: 317 passed, 2 failed --
  `test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated` and
  `test_pty_terminate_and_signal_external_job`, the same two tracked,
  pre-existing, deterministic pty/job-control flakes as round 1 (see
  `todo.md`), nothing new. `cargo test -p crush-lang` standalone: all pass.
  In particular, the three existing install-script golden tests
  (`native_command_install_script_installs_host_procs`,
  `..._honors_xdg_config_home_default_root`, `..._rejects_modules_root`) all
  still pass unchanged against the restructured (non-setuid) install path.
- The real, container-based `docs/superpowers/plans/setuid-validation/`
  end-to-end validation (`docker build ... && docker run --rm --cap-add
  SYS_ADMIN --cap-add SYS_PTRACE ...`) was rebuilt from this exact worktree
  and re-run twice after all of the above changes: still PASS
  (`before=0`, `after=1`), with the new script's own "installed and verified
  setuid-root" message now appearing in place of the old "installed
  setuid-root; verified ..." wording, and the fixed
  `check_bob_visibility.crush` now actually printing bob's matching row.
- The standalone TOCTOU race repro above (old vs. new script, real root
  process, real non-root attacker, identical starting misconfiguration) was
  run three times; the contrast (`old` escalates, `new` doesn't) was
  identical every time.

### Files changed in this round

- `scripts/install-native-command.sh` -- restructured `--setuid` flow (Fixes
  1-3 and the minor items above); header comment and `--help` text updated
  to match (Fix 2, Fix 3).
- `docs/superpowers/plans/setuid-validation/run-validation.sh` -- corrected
  hidepid mechanism explanation in the header comment (minor item).
- `docs/superpowers/plans/setuid-validation/check_bob_visibility.crush` --
  fixed the dead trailing line to actually print matching rows (minor item).
- `docs/superpowers/plans/native-command-setuid-validation-report.md` --
  this section, plus inline corrections to Part 1 and Part 2 above (Fix 2
  and the hidepid minor item).

---

## Review round 2: approved, TOCTOU fix independently confirmed closed

Built an independent race harness (not reusing the implementer's own),
tried every substitution strategy conceivable (symlink-swap, temp-file
attack, dir-to-symlink swap, re-chmod race), against both the exact
pre-fix script and the fixed script, with artificially widened race
windows pushing into millions of attacker attempts per run.

- Old script: ESCALATION every single run (10 base + 3 widened) --
  attacker's own file ends up root:root mode 4755, confirmed exploitable
  for a root shell.
- New script: SAFE every single run (20 base + 3 widened, 1.1M+ attacker
  iterations per widened run) -- zero escalations, procs.exec always the
  real root-owned binary, never a symlink, no stray root-owned setuid
  file anywhere.
- Confirmed structurally why: ancestor-above-root walk anchors trust,
  harden_setuid_owned_dir locks root->modules->module_dir top-down before
  anything is placed inside, and the actual .exec/.signature are built
  privileged in a temp file under the already-hardened root, then
  rename(2)'d into place -- nothing attacker-reachable is ever widened
  by path. No other window found.

Also confirmed: symlink-awareness genuinely matches crush's own
ancestors_are_setuid_safe (symlink_metadata-based) semantics; the
Linux/macOS documentation correction matches spawn_native_command's real
branching exactly; the hidepid mechanism correction matches the real
fs/proc/base.c logic; all minor fixes hold; full test suite shows only
the two known pre-existing pty failures; native_exec.rs/fexecve/
restricted-deserialization/rlimits genuinely untouched.

This closes the native-command-hardening branch's work. Approved.
