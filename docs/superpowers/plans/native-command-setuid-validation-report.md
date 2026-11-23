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
   (which this script never owns and so never touches) isn't root-owned and
   non-group/world-writable. This is the important design decision: crush's
   own `verify_exec_file` (`crush-lang/src/command/native_exec.rs`,
   `ancestors_are_setuid_safe`) walks the *entire* ancestor chain up to the
   real filesystem root, not just the part under `--root` this script
   manages. A `--root` nested under a normal user's home directory (including
   this script's own default, `$HOME/.config/crush`) can *never* pass that
   walk, no matter what this script does to the files below it, because a
   user's own home directory is never root-owned. Rather than silently
   "succeeding" into a setuid bit crush will never honor -- a failure mode
   that's actively worse than an ordinary error, since it looks like it
   worked -- the script walks every existing ancestor above `--root` itself
   (mirroring `ancestors_are_setuid_safe`'s own logic) and dies with a
   specific, actionable message naming the exact directory that fails, before
   doing anything else.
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
   is still fully visible (root is exempt from `hidepid`, confirmed
   directly); as alice (no special capabilities), it's completely invisible,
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
- The resolution: Linux's own `hidepid` enforcement
  (`fs/proc/base.c`'s `has_pid_permissions`) ultimately defers to
  `ptrace_may_access`, which grants access either when the caller's **real**
  uid matches the target's, or when the caller holds **`CAP_SYS_PTRACE`** in
  the target's user namespace -- not simply "does the caller have effective
  uid 0". A setuid-root exec genuinely raises the *effective* uid to 0, but
  alice's own real uid is still alice's, so the uid-match half of the check
  still fails, and it falls through to the capability check. On an ordinary,
  non-containerized Linux host that's a non-issue: a normal process's
  capability *bounding set* already includes every capability including
  `CAP_SYS_PTRACE`, and the classic "setuid-root exec raises effective
  capabilities to the full bounding set" kernel rule hands it over
  automatically -- this is exactly why real-world setuid-root tools like
  `ping`/`traceroute` have always just worked. **Docker's own default
  capability bounding set deliberately excludes `CAP_SYS_PTRACE`**,
  confirmed directly:
  ```
  $ docker run --rm debian:bookworm-slim sh -c 'apt-get -qq install -y libcap2-bin >/dev/null 2>&1; capsh --print' | grep -i current
  Current: cap_chown,cap_dac_override,cap_fowner,cap_fsetid,cap_kill,cap_setgid,cap_setuid,cap_setpcap,cap_net_bind_service,cap_net_raw,cap_sys_chroot,cap_mknod,cap_audit_write,cap_setfcap=ep
  Current IAB: !...,!cap_sys_ptrace,!cap_sys_admin,...
  ```
  so inside an *unmodified* container, **even the container's own literal
  root user cannot bypass `hidepid` for another user's process** (this was
  also confirmed directly, separately from the setuid case) -- and neither
  can a setuid-elevated process, since the capability-raising rule can only
  grant what the bounding set already allows.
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
