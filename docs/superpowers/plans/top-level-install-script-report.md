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
