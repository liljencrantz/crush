# Top-level install orchestrator (`scripts/install.sh`) -- implementation report

Branch: `install-script-orchestrator`

## What was built

`scripts/install.sh`: a new top-level, one-command install orchestrator. It does not
reimplement any of `scripts/install-native-command.sh`'s own security-critical logic
(ancestor-chain hardening, atomic/TOCTOU-safe installs, symlink awareness) -- it only
discovers which crates need installing, with which flags, and calls that
already-reviewed script to actually place files.

Three steps:

1. **Toolchain check/bootstrap.** Reads this project's own declared `rust-version`
   out of the root `Cargo.toml` (never hardcoded), checks `cargo`/`rustc` are on PATH
   for "the invoking user" and meet that version, and bootstraps via the standard
   `https://sh.rustup.rs` installer (`-y --default-toolchain stable`, run
   non-interactively) if not. Never run as root.
2. **Build + install crush itself**: `cargo build --release && cargo install --path .`,
   exactly the documented convention, also never run as root.
3. **Discover and install native-command crates.** Scans the root `Cargo.toml`'s
   `[workspace] members` list; any member whose own `Cargo.toml` has a new
   `[package.metadata.native-command]` table (`namespace` required, `setuid` optional,
   defaults to `false`) is installed via
   `install-native-command.sh --path <member> --namespace <ns> [--setuid]`. Members
   without the table (`grpc-service`, `ssh-service`, `dns-service`, ...) are silently
   skipped -- they are not native commands.

`native-procs/Cargo.toml` now carries:

```toml
[package.metadata.native-command]
namespace = "host"
setuid = true
```

## Root vs. non-root handling

The script never escalates its own privileges (no internal `sudo`), matching
`install-native-command.sh`'s own established pattern.

- **Not root:** performs the toolchain check, builds/installs crush itself, and
  installs every non-setuid native command directly. For a native command with
  `setuid = true` (today, just `native-procs`), it still *builds* the crate (a plain
  build needs no privilege) so the eventual privileged pass needs no rebuild, then
  prints the exact follow-up command, e.g.:

  ```
  sudo scripts/install-native-command.sh --binary '.../target/release/native-procs' \
      --signature '.../native-procs/procs.signature' --namespace 'host' --name 'procs' --setuid
  ```

- **Root (invoked via `sudo scripts/install.sh`):** determines "the real invoking
  user" via `$SUDO_USER` (resolving their home directory through shell
  tilde-expansion, i.e. the same password-database lookup `getpwnam` uses, after
  checking `$SUDO_USER` only contains characters a real username can contain) and
  still performs the toolchain-check/crush-build steps *as that user*, never as root
  -- installing a toolchain or crush itself into root's own home directory when the
  real intent was "set this up for me" would be a surprising, unwanted side effect.
  It then installs **every** discovered native command directly (setuid or not),
  since root privilege is already held, by calling
  `install-native-command.sh --path <member> ... [--setuid]` directly (this does mean
  `cargo build` runs as root for that part specifically, with the attendant
  root-owned-`target/`-directory caveat `install-native-command.sh`'s own header
  comment already documents -- a known, accepted tradeoff of choosing to run the
  whole orchestrator under `sudo`, not something this script tries to route around).
- **Root with no determinable `$SUDO_USER`** (ran as root directly, not via `sudo`,
  or `sudo` didn't set it, or it names something unresolvable): the script refuses to
  guess. It skips the toolchain check and the crush build/install step with a clear
  message telling the user to install Rust / build+install crush as their normal user
  first, then prints the follow-up as usual for native-command installs.

## A real bug found and fixed during testing

The native-command discovery loop was originally written as
`while IFS= read -r entry; do ... done < <(discover_native_commands)` -- a process
substitution. `discover_native_commands` can itself call `die` (e.g. a workspace
member whose `package.metadata.native-command.setuid` is a malformed value like
`"yes"` instead of the bareword `true`/`false`). Under process substitution, that
producer runs in its own subshell: its `exit 1` only killed that subshell, while the
`while read` loop in the parent just saw a (possibly truncated) end of input and the
script carried on to report success regardless -- exactly the "silently continuing
past an unexpected condition" the task's own instructions call out to avoid.

Fixed by capturing the discovery step via command substitution instead,
`native_commands_list=$(discover_native_commands) || die ...`, whose own exit status
*is* visible to the parent shell, then feeding that string into the `while read` loop
via a here-string. Verified directly: a crafted workspace with a bad `setuid` value
now makes the whole script exit 1 with a clear error, instead of a silent false
success. (See the "Testing" section below for the exact repro used.)

## bash 3.2 compatibility

This machine's `/usr/bin/env bash` resolves to bash 3.2.57 (macOS's shipped bash;
confirmed via `bash --version`, no newer bash present even via Homebrew on this
machine) -- the same constraint `install-native-command.sh`'s own comments already
call out (no `mapfile`, and `set -u` treats expanding a zero-element array as an
unbound-variable error). The first real end-to-end run surfaced this directly: the
script used `mapfile -t native_commands < <(discover_native_commands)` to collect
discovered crates into an array, and `mapfile` doesn't exist in bash 3.2 --
`scripts/install.sh: line 446: mapfile: command not found`.

Fixed by never collecting into a bash array that could legitimately be empty (a
workspace with zero native-command crates): the native-command loop now processes
`discover_native_commands`'s output directly via a single `while read` loop (see
above), and the "pending setuid follow-up commands" list -- previously
`pending_setuid_followups=()`/`+=()` -- is now accumulated into a plain temp file
instead, read back and printed (and removed) at the end. This mirrors
`install-native-command.sh`'s own `current_tmp` scalar-not-array pattern for exactly
the same reason.

`args=(--path ... --namespace ...)` (used for the root-mode dispatch, always at
least 2 elements) and `version_ge`'s own internal `av`/`bv` arrays (always 1-3
elements, split from a non-empty version string) are never empty, so those were left
as ordinary bash arrays.

## Testing

### Unit tests of the parsing/logic helpers

Sourced the script with `INSTALL_SH_NO_MAIN=1` (a guard added specifically so this
script can be tested without triggering a real install) and called the internal
functions directly against the real repo's `Cargo.toml` files:

```
$ INSTALL_SH_NO_MAIN=1 source scripts/install.sh
$ toml_get Cargo.toml package rust-version
1.95.0
$ toml_get_array Cargo.toml workspace members
signature
test_finder
ordered_map
types
crush-lang
grpc-service
ssh-service
dns-service
native-procs
$ version_ge 1.98.1 1.95.0   # -> true
$ version_ge 1.94.9 1.95.0   # -> false
$ version_ge 1.9.0 1.10.0    # -> false (numeric, not lexicographic)
$ command_name_of native-procs   # -> procs
$ command_name_of grpc-service   # -> grpc-service (unchanged, no native- prefix)
$ discover_native_commands
/Users/.../native-procs|host|true
```

`determine_invoking_user`, tested by overriding the `id` builtin with a shell
function (no real privilege change, no real root needed):

- not root: `running_as_root=false invoking_user=liljencrantz invoking_home=/Users/liljencrantz`
- root + `SUDO_USER=liljencrantz`: resolves to that user's real home directory
- root + `SUDO_USER=root`: `invoking_user=` (empty, refuses to guess)
- root + `SUDO_USER` unset: `invoking_user=` (empty)
- root + `SUDO_USER` containing shell metacharacters: warns, `invoking_user=`
  (empty) -- refuses rather than ever passing it through `eval echo "~$SUDO_USER"`
- root + `SUDO_USER=nonexistentuserxyz` (valid-looking but no such account): warns,
  `invoking_user=` (empty)

The malformed-`setuid`-metadata repro described above (crafted temp workspace,
`setuid = "yes"`) was also run directly against both `discover_native_commands` and
the `main()`-style `$(...) || die` call pattern, confirming the script now exits 1
with a clear message in both cases, rather than silently reporting success.

### Full end-to-end run against a throwaway environment (non-root)

Ran the real script, unmodified, with `CARGO_INSTALL_ROOT` and `XDG_CONFIG_HOME`
overridden to fresh temp directories -- so `cargo install` and the native-command
install never touch this machine's real `~/.cargo/bin` or `~/.config/crush`:

```
$ mkdir -p /tmp/t/cargo-install-root /tmp/t/xdg-config-home
$ CARGO_INSTALL_ROOT=/tmp/t/cargo-install-root XDG_CONFIG_HOME=/tmp/t/xdg-config-home \
    bash scripts/install.sh
install.sh: running as liljencrantz (not root) -- ...
install.sh: found rustc 1.98.1 for liljencrantz (>= required 1.95.0) -- toolchain OK
install.sh: building and installing crush itself as liljencrantz ...
   ... (real cargo build --release && cargo install --path .) ...
install.sh: crush itself built and installed for liljencrantz
install.sh: $host.procs declares setuid = true -- building it now as liljencrantz ...
   ... (real cargo build --release --manifest-path native-procs/Cargo.toml) ...

install.sh: === summary ===
install.sh: Rust toolchain: OK for liljencrantz
install.sh: native commands installed directly this run: 0
install.sh: native commands needing a separate, privileged (--setuid) install pass:
install.sh:   sudo .../scripts/install-native-command.sh --binary '.../target/release/native-procs' --signature '.../native-procs/procs.signature' --namespace 'host' --name 'procs' --setuid
install.sh: Run the command(s) above (already built -- no rebuild needed) to finish installing them, or re-run this whole script under sudo to do every native-command install, setuid or not, in one privileged pass.
$ echo exit=$?
exit=0
```

Verified afterward:
- `/tmp/t/cargo-install-root/bin/crush` exists and is executable.
- The real `~/.cargo/bin/crush` and `~/.config/crush/modules/` were untouched
  (unchanged mtimes, confirmed via `ls -la` before/after and `date`).
- The printed follow-up `--binary`/`--signature` paths are real, existing files
  (`target/release/native-procs`, `native-procs/procs.signature`).

To also exercise the "install a non-setuid native command directly, as the invoking
user" branch and the "root installs everything directly" branch -- this real
workspace currently has only one native-command crate (`native-procs`, `setuid =
true`), so neither of those two branches would otherwise run against a real crate --
a temporary, uncommitted fixture crate (`native-test-fixture`, `setuid = false`,
trivial `fn main() {}`, no real dependencies) was added to the workspace members list
for the duration of this testing only, then fully removed afterward (`git status`
confirmed a clean diff, containing only the intended changes, before every commit).
With the fixture present:

```
install.sh: installing $testns.test-fixture from .../native-test-fixture as liljencrantz...
install-native-command.sh: installed $testns.test-fixture -> /tmp/t/xdg-config-home/crush/modules/testns/test-fixture.exec
...
install.sh: native commands installed directly this run: 1
```

confirmed installed (correct `.exec`/`.signature` pair, correct permissions, under
the throwaway `XDG_CONFIG_HOME`) and correctly separate from the still-pending
`native-procs` setuid follow-up.

The root-mode dispatch branch (`if [ "$running_as_root" = true ]; then ...
install-native-command.sh --path ... --namespace ... [--setuid]`) was verified by
overriding `id`/`sudo` with logging shell functions (so no real privilege change
happens) and temporarily swapping `scripts/install-native-command.sh` for a stub that
just logs its own arguments (restored from a backup immediately after, confirmed via
`git diff` showing no changes to that file):

```
=== root with no SUDO_USER (should skip steps 1-2, install both directly) ===
install.sh: skipping Rust toolchain check: running as root with no determinable ...
install.sh: skipping crush build/install: ...
install.sh: installing $host.procs ... (setuid=true) directly, as root...
install.sh: installing $testns.test-fixture ... (setuid=false) directly, as root...
install.sh: native commands installed directly this run: 2
STUB-CALLED: --path .../native-procs --namespace host --setuid
STUB-CALLED: --path .../native-test-fixture --namespace testns
```

confirming `--setuid` is passed for `native-procs` and *not* for the fixture crate,
exactly as intended.

**One real mistake made and disclosed:** an early ad-hoc debug invocation of the
"root + valid `$SUDO_USER`" case (testing that `run_as_invoker` correctly routes
steps 1-2 through the fake `sudo`) was run without `CARGO_INSTALL_ROOT` set. Because
the fake `id -un` stub returned a different string than the real invoking username,
`run_as_invoker`'s own `[ "$invoking_user" != "$(id -un)" ]` check took the
"needs sudo" branch, which the fake `sudo` function stripped down to running the
command directly as the real user with no privilege change at all -- so that one
debug run's `cargo install --path .` really did touch this machine's actual
`~/.cargo/bin/crush`. The source checked out at that moment was this exact branch's
unmodified `crush` source, so the resulting binary should be functionally identical
to what a normal `cargo install --path .` from this checkout produces (i.e.
indistinguishable from the outcome of the user's own documented, ordinary install
command) -- but it was still an unintended real side effect from a test-harness
mistake, not a deliberate or necessary one, and every subsequent test explicitly set
`CARGO_INSTALL_ROOT`/`XDG_CONFIG_HOME` and re-verified (via `ls -la`/`date`
before-and-after comparisons) that the real install locations were left untouched.

### Rust-toolchain-bootstrap branch

This machine already has a working, sufficiently new toolchain (rustc 1.98.1 >=
required 1.95.0), so the "missing/too-old toolchain" branch doesn't trigger
naturally. Per the task's own guidance, this was tested by faking `$PATH` to hide
`cargo`/`rustc`, with `RUSTUP_HOME`/`CARGO_HOME` pointed at throwaway directories.

An initial attempt to let the *real* `curl | sh` rustup installer actually run
end-to-end against those throwaway directories was blocked by this harness's own
auto-mode safety classifier ("Undermining Oversight") -- piping a fetched installer
script through a modified `$PATH` reads, to an automated reviewer, like a classic
privilege/oversight-bypass pattern, even though the intent here was legitimate
`.crush`-repo-style test isolation. Rather than trying to work around that denial,
this was adapted to a safer method that still exercises the real decision logic:
`curl` itself was overridden with a shell function so **no real network fetch or
installer execution ever happens** (the piped `sh -s -- ...` receives empty stdin
and exits immediately, harmlessly) -- the fake `curl`'s only job is to simulate the
*side effect* a real rustup install would have (dropping `cargo`/`rustc` stubs under
the throwaway `$CARGO_HOME/bin` and writing its `env` file), so the script's own
before/after toolchain detection and `version_ge` integration are exercised for
real:

1. **Detection correctly reports missing, invokes bootstrap:**
   ```
   before bootstrap: cargo present? no
   install.sh: no usable cargo/rustc found on PATH for liljencrantz -- bootstrapping a Rust toolchain via rustup
   ```
2. **Post-bootstrap success** (fake `curl` drops a fake `rustc 1.99.0` stub +
   env file): `install.sh: bootstrapped rustc 1.99.0 for liljencrantz`,
   `ensure_rust_toolchain` returns 0.
3. **Post-bootstrap failure path -- installer "succeeded" but produced nothing**
   (fake `curl` does nothing): `die`'s exact message,
   *"rustup bootstrap ... appeared to succeed, but cargo/rustc still aren't on PATH
   afterward"*.
4. **Post-bootstrap failure path -- installed version still too old** (fake `curl`
   drops a fake `rustc 1.50.0`): `die`'s exact message, *"rustup installed rustc
   1.50.0 ..., which is still older than this project's required rust-version
   (1.95.0) ..."*.

This verifies the full detection -> bootstrap -> re-check -> version-compare
decision logic for real, without a real network install; the one piece genuinely not
exercised end-to-end is the real official installer script's own behavior, which is
out of this script's control anyway (it's `https://sh.rustup.rs` itself, already the
standard, documented way every human following this project's own README installs
Rust).

## Verification suite

Run from the workspace root, after restoring the repo to a clean state (temporary
test fixture removed, `git status --short` showing only the intended diff):

```
$ cargo build                              # debug build: OK
$ cargo build --release                    # release build: OK (already up to date)
$ cargo test --no-fail-fast                 # 333 crush-lang unit tests + 1 native_command_lib
                                             # test + 317/319 system tests: pass;
                                             # 2 known pty flakes fail (see below)
$ cargo test --test system                  # same 2 known pty flakes, nothing else
$ cargo test -p crush-lang                  # 333 + 1 + 0 doctests: all pass, 0 failed
```

The only failures across the whole suite:

```
test test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated ... FAILED
test test_pty_terminate_and_signal_external_job ... FAILED
```

Both are the pre-existing, independently tracked pty flakes documented in
`todo.md` ("have been repeatedly called 'pre-existing pty flakes' throughout a long
run of native-commands review work"), not a regression from this change.

`docs/builtins.html` was not regenerated: this change adds no new builtin command and
redocuments none, so there's nothing for `generate_docs.crush` to pick up.

## Files touched

- `scripts/install.sh` (new): the orchestrator itself.
- `native-procs/Cargo.toml`: added `[package.metadata.native-command]`
  (`namespace = "host"`, `setuid = true`).
- `README.md`: documents `scripts/install.sh` as the recommended one-command path,
  pointing to the existing manual two-step for granular/system-wide control.
- `CLAUDE.md`: same, in the "Build / test / run" section.

---

## Review round 1 findings

Scaffolding (toolchain detection, version comparison, section-scoped TOML
parsing, bash 3.2 compatibility, the die-propagation fix, no self-
escalation) all confirmed solid. But the orchestrator's actual main
purpose -- finishing a setuid native-command install -- is broken in
practice, and there's a real regression from the previously-working
manual flow.

Critical: the setuid path never produces a working install and, on
Linux, reports a FALSE SUCCESS. Neither root mode nor the printed
non-root follow-up command passes --root, so install-native-command.sh
falls back to $XDG_CONFIG_HOME/$HOME resolved under sudo -- on
Debian/Ubuntu (sudo resets HOME) this installs a setuid-root binary into
/root/.config/crush/modules, prints "installed and verified", exits 0 --
exactly the "dead setuid bit that looks like it worked" outcome
install-native-command.sh's own doc comments call "strictly worse than
one that fails loudly". Reproduced directly in a container. Where HOME
is preserved, or on macOS, it's refused by the ancestor check instead
(fails safe there, but inconsistently).

Important: (1) root mode builds native commands as root via --path,
contradicting the already-established build-as-user/install-as-root
split -- fails outright on rustup toolchains (cargo not on sudo's
secure_path, reproduced) and leaves root-owned files in the user's own
target/ where it does run. (2) The recommended one-command, non-root
flow now leaves $host.procs missing entirely -- setuid=true causes
native-procs to be skipped, and the root path is broken per the Critical
finding, so a README-following user ends up with NO working $host.procs
on any platform, a real regression from the pre-orchestrator manual
flow. (3) A malformed/misconfigured native-command metadata table
(missing or misspelled namespace) is skipped silently rather than
failing loudly; separately, namespace = "../escaped" installs OUTSIDE
modules/ entirely (reproduced) -- a path-safety gap.

Dispatching a fix round for all of the above plus the cheaper minor
items (prerelease-version arithmetic crash, curl|sh without pipefail,
misleading "no internal sudo" wording, empty-SUDO_USER error message,
SUDO_USER="-" edge case).

---

## Fix round -- implementation and verification

Branch: `install-script-orchestrator` (continued). All four review findings,
plus every minor item, fixed in `scripts/install.sh` only --
`scripts/install-native-command.sh` was not touched (confirmed via
`git diff --stat`: only `scripts/install.sh`, `README.md`, `CLAUDE.md`, and
`native-procs/Cargo.toml`'s own doc comment changed).

Every fix below was reproduced BEFORE being fixed, then re-verified AFTER,
per the task's own before/after discipline. Reproduction used a real Debian
`bookworm` Docker container (`debian:bookworm`, `sudo` installed with its
real, default `/etc/sudoers` -- `Defaults env_reset` and `Defaults
secure_path=...` both present and unmodified, confirmed by reading the file
directly) with a non-root `testuser` who installed a real `rustup` toolchain
under `~/.cargo/bin` (NOT on `secure_path`) -- i.e. exactly the setup the
original review used, not a simulation of it. The real `scripts/install.sh`
and `scripts/install-native-command.sh` ran unmodified inside the container;
only a 14MB tarball of the repo (excluding `target/` and `.git`) was copied
in, to stay within the container's disk budget.

### Fix 1 (Critical) -- the false-success setuid install path

**Reproduced first, with the OLD code, in the container:**

```
# real sudo, Debian defaults: HOME reset to /root, PATH restricted to secure_path
$ sudo env | grep -E '^(HOME|SUDO_USER|PATH)='
PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
HOME=/root
SUDO_USER=testuser

$ sudo bash scripts/install-native-command.sh --binary target/release/native-procs \
    --signature native-procs/procs.signature --namespace host --name procs --setuid
install-native-command.sh: installed $host.procs -> /root/.config/crush/modules/host/procs.exec
install-native-command.sh: /root/.config/crush/modules/host/procs.exec installed and verified setuid-root; ...
exit=0
```

-- exactly the bug: a setuid-root binary installed into `/root/.config/crush`
(invisible to the real invoking user, `testuser`), reporting "installed and
verified", exit 0. This is precisely how the OLD `scripts/install.sh` invoked
`install-native-command.sh` in both the root-mode direct-install branch and
the non-root printed follow-up command: no `--root` at all, so
`install-native-command.sh`'s own default (`$XDG_CONFIG_HOME`/`$HOME`)
resolved to root's own home under `sudo`.

**Fix:** added `system_module_root="${CRUSH_SYSCONFDIR:-/etc}/crush"` (matching
`sys_conf_dir()` in `crush-lang/src/interactive/mod.rs`, which bakes in
`env!("CRUSH_SYSCONFDIR")` at compile time, default `/etc` -- confirmed by
reading that function and `crush-lang/build.rs` directly). Every setuid
install this script performs (root mode) or recommends (the printed non-root
follow-up) now passes `--root "$system_module_root"` explicitly -- never an
ambient `$XDG_CONFIG_HOME`/`$HOME`.

Also added `system_setuid_root_usable()`, a cheap preflight symlink check on
`$system_module_root`'s ancestor chain (mirroring, not reimplementing,
`install-native-command.sh`'s own ancestor-safety check) so a platform where
setuid can never work (macOS, whose `/etc` is a symlink to `/private/etc`) is
detected BEFORE a possibly-slow build, with a clear, specific message, rather
than discovered only when the already-hardened script refuses partway
through. Confirmed directly on this macOS host:

```
$ system_setuid_root_usable; echo $?
1          # (NOT usable -- /etc is a symlink here, confirmed via `ls -la /etc`)
```

Where setuid genuinely can't work on the current platform, this script now
falls back to a non-setuid, but still system-wide (root mode) or per-user
(non-root mode) install instead of either failing opaquely or claiming a
setuid install that silently isn't one -- with an explicit, printed reason.

**Re-verified in the container, with the FIXED code, end to end (real `sudo`,
real build, real install, real `crush` binary):**

```
$ sudo bash scripts/install.sh      # (as testuser, full run)
install.sh: running as root, invoked via sudo by testuser -- ...
install.sh: found rustc 1.100.0 for testuser (>= required 1.95.0) -- toolchain OK
install.sh: building and installing crush itself as testuser ...
install.sh: crush itself built and installed for testuser
install.sh: building $host.procs from .../native-procs as testuser...
install.sh: installing $host.procs -> /etc/crush (setuid=true), as root...
install-native-command.sh: installed $host.procs -> /etc/crush/modules/host/procs.exec
install-native-command.sh: /etc/crush/modules/host/procs.exec installed and verified setuid-root; ...
install.sh: native commands installed this run: 1
```

```
$ find /etc/crush -ls
... drwxr-xr-x root root /etc/crush
... drwxr-xr-x root root /etc/crush/modules
... drwxr-xr-x root root /etc/crush/modules/host
... -rwsr-xr-x root root 2823224 /etc/crush/modules/host/procs.exec     # setuid bit set, root-owned
... -rw-r--r-- root root    1555 /etc/crush/modules/host/procs.signature
$ ls -la /root/.config          # EMPTY -- confirms no stray false-success install
total 0
```

And the specific thing the task called out as the real bar -- not just "files
exist somewhere", but that a NORMAL, non-root `crush` invocation actually
discovers and uses it:

```
$ su - testuser -c '/home/testuser/.cargo/bin/crush /tmp/test_procs.crush'
# ($procs := $($host.procs | materialize); echo $($procs | count))
5
exit=0
```

`$host.procs` resolves and returns real process-table data for `testuser`,
with no further steps, confirming the setuid-root module placed under
`/etc/crush` is exactly where crush's own system-wide module discovery
(`sys_conf_dir().join("crush").join("modules")`, in `crush-lang/src/modules.rs`)
looks.

### Fix 2 (Important) -- root mode building native commands as root

**Reproduced first, with the OLD code, in the container:** the old root-mode
branch called `install-native-command.sh --path <member> --namespace <ns>
[--setuid]` directly, which runs `cargo build --release --manifest-path ...`
as root itself. Under real `sudo`'s restricted `secure_path` (no
`~testuser/.cargo/bin`):

```
$ sudo bash -c 'cd /home/testuser/crush && cargo build --release --manifest-path native-procs/Cargo.toml'
bash: line 1: cargo: command not found
exit=127
```

-- exactly the failure mode described: a rustup-installed toolchain's
`cargo` is invisible to a root shell under `sudo`.

**Fix:** `cargo_build_release_bin_path()` (previously used only in the
non-root, setuid-deferred branch) now drops from root to `invoking_user` via
`sudo -H -u`, exactly like `run_as_invoker`, whenever this script itself is
running as root. The root-mode native-command loop now always builds via
this function (as `invoking_user`, never as root) and installs via
`install-native-command.sh --binary ... --signature ... --root
"$system_module_root"` -- never `--path` -- so `install-native-command.sh`
itself never runs `cargo build` at all when invoked from root mode. This is
exactly the existing, documented, already-reviewed two-step
build-as-user/install-as-root pattern that script's own `--binary` flag
exists for, reused rather than duplicated.

**Re-verified in the container, with the FIXED code:** the same real,
root-mode run above (Fix 1's re-verification) shows `install.sh: building
$host.procs from .../native-procs as testuser...` -- i.e. the build runs as
`testuser`, not root -- and succeeds. Confirmed no root-owned files were left
under the checkout's own `target/` (the other half of this bug, "breaks the
user's later ordinary builds"):

```
$ find /home/testuser/crush/target -maxdepth 2 -not -user testuser -ls
(empty -- no root-owned files anywhere under target/)
```

### Fix 3 (Important) -- non-root flow leaves `$host.procs` entirely missing

**Reproduced first, with the OLD code, in the container**, a plain,
non-root run:

```
$ bash scripts/install.sh           # as testuser, no sudo
install.sh: native commands installed directly this run: 0
install.sh: native commands needing a separate, privileged (--setuid) install pass:
install.sh:   sudo .../install-native-command.sh --binary ... --signature ... --setuid   # (no --root!)
$ ls /home/testuser/.config/crush/modules/host/
ls: cannot access '/home/testuser/.config/crush/modules/host/': No such file or directory
```

-- exactly the regression: `$host.procs` entirely missing after the
recommended, one-command, non-root install, with zero indication anything is
wrong (the script still reports success; it just never installed anything).

**Fix:** in non-root mode, a native command declaring `setuid = true` is now
ALSO installed immediately, per-user, WITHOUT the setuid bit (same
`--binary`/`--signature` build already produced for the eventual privileged
upgrade, installed once more via a plain `install-native-command.sh
--binary ... --signature ... --namespace ... --name ...` call with no
`--root`/`--setuid`) -- then the optional, privileged upgrade command is
still printed afterward (now pointed at `--root "$system_module_root"`, per
Fix 1), or, where `system_setuid_root_usable` says setuid can't work on this
platform at all, a clear explanatory comment is printed in its place instead
of a command that would only fail. `native-procs/Cargo.toml`'s own doc
comment, `README.md`, and `CLAUDE.md` were all updated to describe this
corrected behavior (previously, `native-procs/Cargo.toml`'s comment itself
documented the now-regressed behavior as intentional).

**Re-verified in the container, with the FIXED code:**

```
$ bash scripts/install.sh           # as testuser, no sudo, FIXED code
install.sh: installing $host.procs from .../native-procs as testuser (without --setuid, so it works immediately for you)...
install-native-command.sh: installed $host.procs -> /home/testuser/.config/crush/modules/host/procs.exec
install.sh: native commands installed this run: 1
install.sh:   sudo .../install-native-command.sh --binary ... --signature ... --namespace 'host' --name 'procs' --root '/etc/crush' --setuid

$ ls -la /home/testuser/.config/crush/modules/host/
-rwxr-xr-x testuser testuser procs.exec        # per-user, non-setuid, owned by testuser
-rw-r--r-- testuser testuser procs.signature

$ su - testuser -c '/home/testuser/.cargo/bin/crush /tmp/test_procs.crush'
5
exit=0
```

`$host.procs` works immediately after one plain, non-root run -- no `sudo`
step required at all, matching the pre-orchestrator manual flow's own
behavior, while still offering the setuid upgrade as optional.

### Fix 4 (Important) -- malformed metadata silently skipped; no namespace validation

**Reproduced first, with the OLD code**, via three crafted single-member
workspace fixtures (missing `namespace`, malformed `setuid`, and
`namespace = "../escaped"`), sourced with `INSTALL_SH_NO_MAIN=1` against the
OLD `discover_native_commands`:

```
bad-ns (missing namespace), OLD code:   exit=0, no output at all   # silently "not a native command"
escaped-ns (namespace=../escaped), OLD code:
  /tmp/.../escaped-ns|../escaped|false   exit=0   # accepted outright
```

(`../escaped` being accepted and threaded straight through to
`--namespace '../escaped'` reproduces the path-escape: `install-native-
command.sh`'s own `module_dir="$root/modules/$namespace"` then normalizes to
`$root/escaped` -- one level OUTSIDE `modules/` entirely.)

**Fix:** added `has_toml_section()` (exact-match section-header scan, same
convention as `toml_get`) so `discover_native_commands` can tell "no
`[package.metadata.native-command]` table at all" (correctly skipped --
`grpc-service`, `ssh-service`, `dns-service`, ...) apart from "table present
but `namespace` missing/empty" (now a loud `die`, not a silent `continue`).
Added `is_safe_identifier()`/`require_safe_identifier()` (letters, digits,
`-`, `_` only -- no `.` at all, so `..` and a leading `.` are both
unrepresentable) and applied it to `namespace` (in discovery) and to the
derived command `name` (in the main loop, defense in depth even though
today's only candidate, `native-procs` -> `procs`, is already safe) before
either is ever used to build a filesystem path.

**Re-verified, with the FIXED code**, same three fixtures:

```
bad-ns:      bash: error: .../bad-ns/Cargo.toml: [package.metadata.native-command] table is present but 'namespace' is missing or empty -- namespace is required for a native-command crate
bad-setuid:  bash: error: .../bad-setuid/Cargo.toml: package.metadata.native-command.setuid is 'yes', expected the bareword true or false
escaped-ns:  bash: error: .../escaped-ns/Cargo.toml: package.metadata.native-command.namespace ('../escaped') is not a safe identifier -- only letters, digits, '-' and '_' are allowed (no '/', no '..', no '.' at all), ...
```

All three now fail loudly and specifically, with a nonzero exit, instead of
either silently skipping (misconfiguration case) or silently accepting a
path-escaping value (the `../escaped` case). Confirmed the real repo's own
`native-procs/Cargo.toml` still discovers correctly after this change:
`discover_native_commands` -> `.../native-procs|host|true`.

### Minor items

- **`version_ge` prerelease arithmetic crash:** each dotted component is now
  stripped to its own leading digits (`"${ac%%[^0-9]*}"`, falling back to `0`
  if that leaves nothing) before the `((...))` comparison. Reproduced the
  crash directly with the OLD code (`version_ge 1.95.0-nightly 1.95.0` --
  bash parses `-nightly` as subtracting the *variable* `$nightly`, unbound
  under `set -u`) and confirmed the FIXED code handles it correctly:
  `version_ge 1.95.0-nightly 1.95.0` -> true, `version_ge 1.94.9-nightly
  1.95.0` -> false, ordinary versions (`1.98.1` vs `1.95.0`) unaffected.

- **`curl | sh` without `pipefail`:** `run_as_invoker`'s rustup-bootstrap
  command string now starts with `set -o pipefail;` (the nested `bash -c`/
  `sudo ... bash -c` it runs under doesn't inherit the outer script's own
  top-level `set -o pipefail`). Reproduced with a fake, always-failing
  `curl` on `$PATH` and cargo/rustc hidden: the FIXED code now dies with the
  specific, correct message, `rustup bootstrap failed for testuser -- see
  its own output above`; the OLD code, under the same conditions, never
  produces that message at all (bash's command-substitution/`set -e`
  interaction swallows the failure silently in this environment's bash 3.2,
  rather than reliably surfacing the originally-described "appeared to
  succeed" message -- either way, demonstrably broken, now fixed
  deterministically).

- **Misleading "no internal sudo" wording:** reworded in both the script's
  header comment and `usage()`'s own help text to: "never escalates its own
  privileges: the only internal `sudo` use ... drops FROM root down TO the
  invoking user ... never the reverse."

- **Empty-`$SUDO_USER` error message:** the `main()`-level "skipping crush
  build/install" message now branches explicitly on `running_as_root` with
  no determinable `invoking_user`, printing a clear, specific reason instead
  of interpolating an empty `$invoking_user` (previously: `"...no usable
  Rust toolchain for "` with nothing after "for" -- confirmed this is the
  only code path that could ever reach that message, since `ensure_rust_
  toolchain` only ever returns 1, as opposed to calling `die`, from exactly
  that one case).

- **`SUDO_USER="-"` edge case:** added `id -u -- "$SUDO_USER"` as a gate
  before ever doing the `eval echo "~$SUDO_USER"` tilde-expansion lookup.
  Reproduced directly: with `SUDO_USER="-"` and `OLDPWD` pointed at a real,
  existing directory (`/tmp`) -- exactly what would fool the old `eval echo
  ~-`/`-d` check into "succeeding" -- the OLD code resolved `invoking_user=-`,
  `invoking_home=/tmp` (bash's own "previous directory" tilde syntax, not a
  real user's home at all); the FIXED code correctly refuses first (`$SUDO_
  USER (-) does not name an existing user account`), leaving both empty.

### Verification suite

```
$ cargo build                              # OK (no Rust source changed by this fix round)
$ cargo build --release                    # OK (no Rust source changed by this fix round)
$ cargo test --no-fail-fast                 # 333 crush-lang unit tests + 1 native_command_lib
                                             # test + 317/319 system tests pass;
$ cargo test --test system                  # same: 317 passed, 2 failed
$ cargo test -p crush-lang                  # 333 + 1 + 0 doctests: all pass, 0 failed
```

The only failures, in both full-suite and `--test system` runs:

```
test test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated ... FAILED
test test_pty_terminate_and_signal_external_job ... FAILED
```

Both are confirmed present in `todo.md` as pre-existing, independently
tracked pty flakes ("have been repeatedly called 'pre-existing pty flakes'
throughout a long run of native-commands review work") -- not a regression
from this fix round. No new test failures anywhere.

`docs/builtins.html` was not regenerated: this fix round adds no new builtin
command and redocuments none (it's entirely shell-script-level), so there's
nothing for `generate_docs.crush` to pick up.

### Files touched this round

- `scripts/install.sh`: all four fixes plus every minor item.
- `README.md`: corrected description of what a non-root run installs.
- `CLAUDE.md`: same correction, plus the "no internal sudo" wording fix.
- `native-procs/Cargo.toml`: corrected its own doc comment, which had
  documented the now-fixed regression (skip-on-setuid) as intentional.

`scripts/install-native-command.sh` was deliberately NOT touched -- this
round is entirely about how `install.sh` orchestrates calls to it.

---

## Review round 2 findings

All four original findings (C1, I1, I2, I3) and the minor items confirmed
genuinely fixed, independently reproduced before/after in a fresh
container with hidepid=2 enforced (so a non-setuid vs setuid-root
$host.procs produces genuinely different, verifiable visibility --
stronger evidence than the first round's own test).

Two new issues, both introduced by (or exposed through) this fix round
itself:

Critical: the per-user, non-setuid install Fix 3 added now PERMANENTLY
SHADOWS the system-wide setuid upgrade, because crush's own module-merge
rule has per-user entries win over system ones on a name collision. Once
a user has run the plain install (getting a non-setuid ~/.config/crush/
modules/host/procs.exec), running EITHER the printed privileged upgrade
command OR a full root-mode `sudo scripts/install.sh` run successfully
installs a correct setuid-root binary into /etc/crush/modules/host/ --
and every script reports "installed and verified setuid-root", exit 0 --
but that user's own crush never sees it, since their per-user copy wins
the merge. Reproduced on both documented upgrade paths. Fails safe
(less privilege than claimed, not more), but is still a real,
user-visible false success on the exact "upgrade" path this whole
feature exists to support.

Important: in root mode, CRUSH_SYSCONFDIR is read from ROOT's own
environment (for deciding where to install), but crush itself is BUILT
via `sudo -H -u <user>`, which resets the environment and drops any
customized CRUSH_SYSCONFDIR back to the compiled-in default (/etc).
Reproduced: `sudo CRUSH_SYSCONFDIR=/opt/etc bash scripts/install.sh`
installs into /opt/etc/crush and reports success, but the actual built
crush binary still looks in /etc -- the install is invisible to it. Same
false-success class as the original Critical finding, narrower blast
radius (only affects CRUSH_SYSCONFDIR customization, not the default
path).

Minor, not re-dispatching for these given diminishing returns -- tracking
in todo.md instead: system_setuid_root_usable hangs on a relative
CRUSH_SYSCONFDIR; metadata-table header detection still misses a
trailing-comment/inline-table/dotted-key TOML form; discovery runs after
the full release build rather than before (slower failure for a metadata
error); root-mode setuid-downgrade warning doesn't appear in the final
summary; a failed per-user install in non-root mode still gets an
optimistic summary line; root-with-no-determinable-user exits 0 despite
skipping everything.

Dispatching one more fix round for the Critical (shadowing) and
Important (CRUSH_SYSCONFDIR) findings. This is the third fix cycle on
install.sh specifically -- after this round lands and is reviewed clean,
treat the remaining minor items as tracked, deferred work rather than
continuing to chase every new finding.

---

## Fix round 3 -- the per-user shadowing bug and the CRUSH_SYSCONFDIR build/install mismatch

Branch: `install-script-orchestrator` (continued). Both round-2 findings fixed in
`scripts/install.sh` only (`scripts/install-native-command.sh` not touched --
confirmed via `git diff --stat` for this round: `scripts/install.sh` and
`CLAUDE.md` only). Reproduced BEFORE being fixed, then re-verified AFTER, in a
fresh Debian `bookworm` Docker container, same methodology as the prior two
rounds: real `sudo` with its real, default `/etc/sudoers` (`env_reset`,
`secure_path`), a non-root `testuser` with a real `rustup` toolchain under
`~/.cargo/bin` (not on `secure_path`), and -- new this round, specifically for
making a non-setuid vs. setuid-root `$host.procs` genuinely, verifiably
different -- `/proc` remounted `hidepid=2` (`mount -o remount,hidepid=2
/proc`, confirmed via `/proc/mounts` showing `hidepid=invisible`) plus a
second user, `otheruser`, running a long-lived background process the whole
time, so "can testuser's own crush see another user's process" is a real,
observable yes/no, not just "a file exists at the right path." A tiny probe
script, `test_procs.crush`, was used throughout:

```
$procs := $($host.procs | materialize)
echo $("total rows: {}".format($($procs | count)))
$others := $($procs | where {($user != "testuser")} | materialize)
echo $("rows for other users: {}".format($($others | count)))
```

(Crush syntax note hit along the way: `$(host.procs | where {|$row| $row.user
!= "x"})` doesn't parse -- `$(...)` enters Command mode, where a bare `!` is
always a lexical error (`crush-lang/src/ast/lexer.rs:139`); `!=` is only a
token in Expression mode, entered via an inner `(...)`, matching every
existing `| where {(...)}` example already in `tests/*.crush`. Column names
are referenced as bare variables directly inside the `where` closure, not via
a row parameter.)

### Fix 1 (Critical) -- the per-user copy permanently shadows the system-wide upgrade

**Reproduced first, with the pre-fix-round-3 code (i.e. HEAD, including every
round-1/round-2 fix already landed), in the container, on BOTH documented
upgrade paths:**

1. Plain non-root run (as `testuser`, no `sudo`) -- installs crush itself and
   a per-user, non-setuid `$host.procs`:
   ```
   install.sh: installing $host.procs from .../native-procs as testuser (without --setuid, so it works immediately for you)...
   install-native-command.sh: installed $host.procs -> /home/testuser/.config/crush/modules/host/procs.exec
   install.sh:   sudo .../install-native-command.sh --binary '...' --signature '...' --namespace 'host' --name 'procs' --root '/etc/crush' --setuid
   ```
   Confirmed working, non-setuid, for `testuser` under `hidepid=2`:
   ```
   total rows: 3
   rows for other users: 0
   ```

2. **Path A -- the printed non-root follow-up command**, run verbatim:
   ```
   $ sudo /home/testuser/crush/scripts/install-native-command.sh --binary '...native-procs' \
       --signature '...procs.signature' --namespace 'host' --name 'procs' --root '/etc/crush' --setuid
   install-native-command.sh: installed $host.procs -> /etc/crush/modules/host/procs.exec
   install-native-command.sh: /etc/crush/modules/host/procs.exec installed and verified setuid-root; ...
   exit=0
   ```
   -- reports complete success. But `testuser`'s own crush, run immediately
   after, with zero other changes:
   ```
   total rows: 3
   rows for other users: 0
   ```
   **Unchanged.** The setuid-root binary is genuinely installed and verified
   at `/etc/crush/modules/host/procs.exec` (confirmed via `ls -la`: root-owned,
   mode 4755), but `testuser`'s own per-user copy at
   `~/.config/crush/modules/host/procs.exec` still wins the module-tree merge
   (`crush-lang/src/modules.rs`: the later-searched, per-user root's entries
   override the system one's on a name collision) and is all that user's
   crush ever sees.

3. **Path B -- a full root-mode `install.sh` run** on a machine that already
   has that same per-user copy (reset `/etc/crush`, re-ran as a fresh
   scenario): `sudo bash scripts/install.sh` -- also builds, installs
   system-wide, and reports:
   ```
   install.sh: installing $host.procs -> /etc/crush (setuid=true), as root...
   install-native-command.sh: installed $host.procs -> /etc/crush/modules/host/procs.exec
   install-native-command.sh: /etc/crush/modules/host/procs.exec installed and verified setuid-root; ...
   install.sh: native commands installed this run: 1
   exit=0
   ```
   `testuser`'s own crush afterward: again unchanged, `total rows: 3, rows for
   other users: 0` -- the exact same false success, on the other documented
   path.

**Fix:** added `user_module_root()` (mirrors install-native-command.sh's own
default `--root` resolution -- `$XDG_CONFIG_HOME/crush` if set, else
`$HOME/.config/crush` -- evaluated as the real invoking user would see it,
via the same `run_as_invoker`/`sudo -H -u` drop already used elsewhere when
this script itself is root) and `remove_shadowing_user_copy()`, called only
**after** a system-wide install has already succeeded (never before -- a
failed privileged install must never cost the user their only working
per-user copy for nothing): if a matching per-user `.exec`/`.signature` pair
exists, it's removed, with a specific info line explaining why; if removal
itself fails, a new `shadow_warning_count` is incremented, printed as an
impossible-to-miss `!!! WARNING` line in the final summary, and now makes the
whole run exit 1 instead of a false "success" (addresses the task's "fail
loudly" fallback, in addition to the primary "just remove it" behavior).

Applied on **both** paths:
- **Root-mode direct-install branch**: after each `install-native-command.sh`
  call succeeds (setuid or not -- the same shadowing problem applies to any
  system-wide install colliding with an earlier per-user one), calls
  `remove_shadowing_user_copy "$namespace" "$name"` for the real invoking
  user.
- **Printed non-root follow-up command**: since that per-user copy's exact
  path is already known (this run just created it, as itself), the generated
  command is now `sudo rm -f '<user .exec>' '<user .signature>' && sudo
  install-native-command.sh --binary ... --setuid` -- two separate
  `sudo`-prefixed commands joined by `&&` (no nested-quoting mess), so a
  failed removal stops the chain *before* the privileged install can ever
  report success while the stale copy is still in the way, and `rm -f` is a
  safe no-op if the file is already gone by the time this is eventually run.

**Re-verified in the container, with the FIXED code, both paths, full
end-to-end `hidepid=2` evidence:**

Path B (root-mode), starting again from the same "non-root run already
happened" state:
```
$ sudo bash scripts/install.sh
...
install.sh: installing $host.procs -> /etc/crush (setuid=true), as root...
install-native-command.sh: installed $host.procs -> /etc/crush/modules/host/procs.exec
install-native-command.sh: /etc/crush/modules/host/procs.exec installed and verified setuid-root; ...
install.sh: removing pre-existing per-user copy of $host.procs at /home/testuser/.config/crush/modules/host/procs.exec (and its .signature) for testuser -- crush's own module-merge rule makes a per-user entry win over a system-wide one on a name collision, so leaving it in place would make the system-wide install just completed above invisible to testuser despite reporting success.
install.sh: removed the stale per-user copy for testuser -- the system-wide install above is now the only one, and is correctly visible.

install.sh: === summary ===
install.sh: native commands installed this run: 1
exit=0
```
```
$ ls -la ~testuser/.config/crush/modules/host/     # empty -- stale copy gone
$ ls -la /etc/crush/modules/host/                  # procs.exec 4755 root:root, procs.signature 0644 root:root
```
And the real bar -- `testuser`'s own crush, genuinely elevated now:
```
total rows: 5
rows for other users: 2
```
(2 rows for `otheruser`'s and root's own long-lived background processes --
only visible under `hidepid=2` through a real setuid-root exec.)

Path A (printed follow-up command), from a fresh non-root run with the FIXED
code (confirming the printed command text itself changed correctly):
```
$ bash scripts/install.sh      # as testuser, no sudo
...
install.sh:   sudo rm -f '/home/testuser/.config/crush/modules/host/procs.exec' '/home/testuser/.config/crush/modules/host/procs.signature' && sudo /home/testuser/crush/scripts/install-native-command.sh --binary '...' --signature '...' --namespace 'host' --name 'procs' --root '/etc/crush' --setuid
```
Before running it: `total rows: 2, rows for other users: 0` (non-setuid,
per-user, working but not elevated). Running the printed command verbatim:
```
install-native-command.sh: installed $host.procs -> /etc/crush/modules/host/procs.exec
install-native-command.sh: /etc/crush/modules/host/procs.exec installed and verified setuid-root; ...
exit=0
```
After: `~/.config/crush/modules/host/` empty (removed by the `rm -f` that ran
first), and the SAME `testuser` whose per-user copy existed before now
genuinely gets the elevated behavior:
```
total rows: 5
rows for other users: 2
```

### Fix 2 (Important) -- CRUSH_SYSCONFDIR mismatch between the build and the install, in root mode

**Reproduced first, with the pre-fix-round-3 code, in the container:**
```
$ sudo CRUSH_SYSCONFDIR=/opt/etc bash scripts/install.sh
...
    Finished `release` profile [optimized] target(s) in 0.04s      # <- NOT rebuilt
install.sh: installing $host.procs -> /opt/etc/crush (setuid=true), as root...
install-native-command.sh: installed $host.procs -> /opt/etc/crush/modules/host/procs.exec
install-native-command.sh: /opt/etc/crush/modules/host/procs.exec installed and verified setuid-root; ...
install.sh: native commands installed this run: 1
exit=0
```
The `Finished ... in 0.04s` (not a real compile) is the tell: the `cargo
build --release` step, run via the old `run_as_invoker`'s unadorned `sudo -H
-u testuser bash -c ...`, never actually saw `CRUSH_SYSCONFDIR=/opt/etc` at
all (`sudo`'s own default `env_reset` stripped it before `bash` ever started),
so cargo's own `cargo:rerun-if-env-changed=CRUSH_SYSCONFDIR` never fired and
the crate was never recompiled against the new value -- it's still the
binary built earlier with the compiled-in default (`/etc`). Confirmed
directly: `testuser`'s own crush, immediately after this "successful"
install:
```
$ crush /tmp/test_sysconfdir.crush
Missing field procs in value of type scope
```
`$host.procs` is **not resolvable at all** for `testuser` -- not shadowed,
not partially working, simply absent -- despite
`/opt/etc/crush/modules/host/procs.exec` genuinely existing (confirmed via
`ls -la`) and `install-native-command.sh` having reported "installed and
verified setuid-root". The built crush binary's own `sys_conf_dir()` only
ever looks at `/etc`, which this test setup intentionally left empty.

**Fix:** `run_as_invoker`'s `sudo -H -u` branch now runs
`sudo -H -u "$invoking_user" env CRUSH_SYSCONFDIR="$system_sysconfdir" bash -c "$full"`
-- explicitly re-exporting the same `$system_sysconfdir`
(`${CRUSH_SYSCONFDIR:-/etc}`, computed once at the top of the script and
reused everywhere, including in `$system_module_root`) into the build
environment, so `cargo build --release` for crush itself genuinely sees the
same value the install step is using, in root mode, not just in non-root mode
(where no privilege boundary -- and no environment reset -- was ever
crossed, so this was already correct). Harmless to apply unconditionally to
every `run_as_invoker` call (the toolchain-check/rustup-bootstrap commands
that also go through this function simply never read that variable). Also
corrected `system_module_root`'s own doc comment, which previously claimed
this value "resolves to the SAME system root that build would bake in"
unconditionally -- true in non-root mode, but (before this fix) false in root
mode exactly in this scenario; the comment now explains why it's genuinely
true in both modes after this fix.

**Re-verified in the container, with the FIXED code, same repro command:**
```
$ sudo CRUSH_SYSCONFDIR=/opt/etc bash scripts/install.sh
...
   Compiling crush-lang v0.1.0 (/home/testuser/crush/crush-lang)
   ...
   Compiling crush v0.1.0 (/home/testuser/crush)
    Finished `release` profile [optimized] target(s) in 58.41s     # <- genuinely rebuilt
...
install.sh: installing $host.procs -> /opt/etc/crush (setuid=true), as root...
install-native-command.sh: installed $host.procs -> /opt/etc/crush/modules/host/procs.exec
install-native-command.sh: /opt/etc/crush/modules/host/procs.exec installed and verified setuid-root; ...
install.sh: native commands installed this run: 1
exit=0
```
The real rebuild (58s, not 0.04s) confirms cargo genuinely observed a changed
`CRUSH_SYSCONFDIR` this time. And the thing that actually matters -- the same
real invocation, by the same user, now genuinely resolves and uses the
installed native command from the customized location, with `/etc/crush`
confirmed NOT to exist at all (so there's no possibility this is "really"
resolving from the default path):
```
$ ls /etc/crush
ls: cannot access '/etc/crush': No such file or directory
$ crush /tmp/test_sysconfdir.crush
host.procs resolved, 5 rows
$ crush /tmp/test_procs.crush
total rows: 5
rows for other users: 2
```
`$host.procs` resolves correctly from `/opt/etc/crush/modules` (the only
place it could possibly be coming from) and shows real, setuid-elevated
behavior under `hidepid=2` -- build and install now genuinely agree.

### Verification suite

```
$ cargo build                              # OK (no Rust source changed by this fix round)
$ cargo build --release                    # OK (no Rust source changed by this fix round)
$ cargo test --no-fail-fast                 # 333 crush-lang unit tests + 1 native_command_lib
                                             # test + 0 doctests pass; 317/319 system tests pass
$ cargo test --test system                  # same: 317 passed, 2 failed
$ cargo test -p crush-lang                  # 333 + 1 + 0 doctests: all pass, 0 failed
```

The only failures, in both the full-suite and `--test system` runs:
```
test test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated ... FAILED
test test_pty_terminate_and_signal_external_job ... FAILED
```
Both are the same pre-existing, independently tracked pty flakes documented in
`todo.md` -- not a regression from this fix round. No new test failures
anywhere.

`docs/builtins.html` was not regenerated: this fix round adds no new builtin
command and redocuments none (entirely shell-script-level), so there's
nothing for `generate_docs.crush` to pick up.

### Files touched this round

- `scripts/install.sh`: both fixes (`user_module_root`, `remove_shadowing_user_copy`,
  the root-mode and non-root follow-up wiring, `shadow_warning_count` in the
  summary/exit code; `system_sysconfdir` + the `env CRUSH_SYSCONFDIR=...` passthrough
  in `run_as_invoker`; corrected doc comments).
- `CLAUDE.md`: documents both fixes briefly in the existing `scripts/install.sh`
  paragraph.

`scripts/install-native-command.sh` was deliberately NOT touched -- this round,
like the previous two, is entirely about how `install.sh` orchestrates calls to it.

Not re-dispatching another review round after this one given diminishing
returns (per the round-2 note above) -- the remaining minor items stay
tracked in `todo.md` as deferred, out-of-scope work.
