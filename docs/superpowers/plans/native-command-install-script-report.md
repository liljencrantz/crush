# Deployment tooling for native commands: `scripts/install-native-command.sh`

A standalone report for the work that closes the gap between `cargo install --path .`
(crush's own documented install command) and `$host.procs` (or any future
native-command crate) actually being reachable afterward: `cargo install --path .`
builds/installs only the `crush` binary itself, with no built-in mechanism for also
placing a *different* workspace member's binary into a crush module directory.

## What was built

1. **`native-procs/procs.signature`** — the crate's own canonical, checked-in
   signature file. Previously, the only copy of this content lived as test-fixture
   data (`tests/fixtures/xdg_config_native/crush/modules/host/procs.signature`),
   which is a real gap for a crate meant to ship its own `.signature` as a
   first-class artifact. Content is byte-for-byte what the fixture already had
   (confirmed via `diff` before touching anything) — not redesigned.

2. **De-duplicated the two existing copies**, once the canonical one existed:
   - `tests/fixtures/xdg_config_native/crush/modules/host/procs.signature` is now a
     relative symlink to `../../../../../../native-procs/procs.signature`. That
     fixture tree is a static, checked-in directory (confirmed by `ls`/`git status`
     — nothing builds it dynamically), so a symlink is the simplest way to make it
     "trivially in sync" with zero code and zero chance of drift, while every test
     that points `$XDG_CONFIG_HOME` directly at that tree keeps working unchanged
     (symlinks resolve transparently through a normal file read).
   - `tests/system.rs`'s `host_procs_xdg_config_home()` — the *other* place with its
     own copy, used by `pty_test_helpers.crush`-sourcing tests — turned out to
     already have **drifted** from the fixture (a shorter `long_help`, a shorter
     `status` column description). This is genuinely "test setup code that builds a
     fixture directory" (per the task's own phrasing), so it now reads
     `native-procs/procs.signature` (located via `CARGO_MANIFEST_DIR`, which is the
     repo root for the `crush` package) and writes those exact bytes, instead of
     embedding a second hand-maintained literal. This incidentally fixes the
     pre-existing drift, though nothing exercised the differences before.

3. **`scripts/install-native-command.sh`** — general-purpose, not hardcoded to
   `native-procs`:
   ```
   scripts/install-native-command.sh --path <crate-dir> --namespace <namespace> [--root <dir>] [--name <name>]
   ```
   - Reads the crate's package name directly out of its `Cargo.toml`'s `[package]`
     section (a small `awk` state machine that only looks inside that section, so it
     can't be fooled by an unrelated `name = "..."` line in a `[dependencies.foo]`
     rename elsewhere in the file) — needed because Cargo's default binary name is
     the package name, not the (possibly shorter) `--name` this script computes.
   - Builds via `cargo build --release --manifest-path <crate-dir>/Cargo.toml`. No
     existing CI/scripts invoke cargo for a single workspace member (no `.github/`
     workflows exist at all in this repo), so this follows `tests/system.rs`'s own
     on-demand-build convention (`build_siblings_and_locate`) in spirit, but uses
     `--manifest-path` instead of `-p <name>` since the script only has a directory,
     not a confirmed-correct package name, until after it's parsed the manifest.
   - Locates the built binary at `<target-dir>/release/<package-name>` — respects
     `$CARGO_TARGET_DIR` if set, otherwise `<repo-root>/target`, with `<repo-root>`
     found portably from the script's own resolved location (works through a
     symlink), not from the caller's `$PWD` or `git rev-parse`.
   - Computes the default `--name` by stripping a leading `native-` prefix from the
     package name (`native-procs` → `procs`); an explicit `--name` always wins.
   - Requires `<crate-dir>/<name>.signature` to exist and fails with a clear error
     naming the exact expected path if it doesn't — never silently skips or
     fabricates one.
   - Creates `<root>/modules/<namespace>/`, copies the binary to `<name>.exec`
     (`chmod +x`), copies the signature to `<name>.signature`. Every filesystem
     operation's failure path is wrapped with a specific, actionable message
     (missing crate dir, missing manifest, build failure, missing signature file,
     `mkdir`/`cp` permission errors) — confirmed by deliberately triggering each one
     (see Verification below). Permission failures explicitly say the script never
     escalates privileges on its own, matching the spec.
   - Idempotent: re-running against the same `--root`/`--namespace`/`--name` just
     overwrites the previous install (confirmed directly, see below).

4. **A real end-to-end test**:
   `tests/native_command_install_script_installs_host_procs.crush` (+
   `tests/fixtures/native_command_install_script_installs_host_procs_inner.crush`) —
   a plain golden test, not a Rust-level assertion, following this project's own
   stated preference. It:
   - Runs the real script against a throwaway `/tmp/.install_native_command_test_<random>/crush`
     root (`--path native-procs --namespace host`).
   - Confirms `modules/host/procs.exec` exists and is owner-executable
     (`$fs.files ... | select permissions`, since `$fs.stat` — unlike `$fs.files` —
     doesn't carry a `permissions` column; confirmed by trying it first and getting
     "Unknown column permissions").
   - Confirms `modules/host/procs.signature` exists and is byte-for-byte identical to
     `native-procs/procs.signature` (via `.read` + `convert $string`, since every
     codec/file read produces a `binary_stream`).
   - Spawns a *nested* crush process (module discovery only runs once, at process
     startup) with `$XDG_CONFIG_HOME` pointed at the install root's parent directory,
     and confirms `$host.procs` resolves and returns real process-table data for this
     process's own pid — through the install script's real output, not a pre-built
     fixture, closing the loop the task asked for.
   - Cleans up its own temp directory on success.

5. **`CLAUDE.md`** — one concise paragraph added right after the existing
   `cargo install --path .` line in "Build / test / run", pointing at the script and
   its defaults/flags, without turning the section into a tutorial.

## Design decisions not fully specified by the task

- **`--root`'s exact semantics**: the spec says `--root` defaults to
  `$HOME/.config/crush` and should receive a `modules/<namespace>/` subdirectory.
  Crush's own discovery (`crush-lang/src/modules.rs`) computes the per-user module
  root as `config_dir()?.join("modules")`, where `config_dir()` is
  `$XDG_CONFIG_HOME/crush` (or `~/.config/crush` if unset) — i.e. `--root` must be
  the directory that itself already ends in `crush`, not its parent. This matches
  the default given in the spec exactly (`$HOME/.config/crush` already ends in
  `crush`) and the `/etc/crush` system-wide example also matches
  (`sys_conf_dir().join("crush").join("modules")` = `/etc/crush/modules`). Confirmed
  this understanding by actually pointing a nested crush process's `$XDG_CONFIG_HOME`
  at the *parent* of a real `--root` value and watching `$host.procs` resolve for
  real — not just by reading the discovery code.
- **Locating the workspace's shared `target/` directory**: resolved relative to the
  script's own real path (`scripts/..`) rather than via `git rev-parse` (installing
  shouldn't require `git`, e.g. from an extracted tarball) or the caller's `$PWD`
  (the script should work regardless of invocation directory).
- **Package-name extraction**: a small `awk` scan restricted to the `[package]`
  section specifically, rather than a bare `grep '^name'`, so a crate with a renamed
  dependency (`[dependencies.foo] package = "..."` — no `name = ` risk there, but a
  future `[[bin]] name = "..."` override would otherwise be misread) can't produce
  the wrong binary filename.
- **Temp-file handling for captured stderr** in the script's own error paths uses
  `mktemp` + a single `trap ... EXIT` cleanup, rather than ad hoc `/tmp/$$`-named
  files, to avoid leaving stale files behind on an unexpected early exit.

## Verification performed (not just reading the script)

- Manually ran the script against two different throwaway roots, confirmed the
  produced `.exec` (a real Mach-O binary, confirmed via `file`) and `.signature`
  (confirmed via `diff` against `native-procs/procs.signature`) files, and confirmed
  a nested `crush` process really resolves `$host.procs` through them and returns
  real rows including this process's own pid, positive rss/vms, and a name ending
  in `crush`.
- Confirmed idempotency: re-ran the script against the same root/namespace twice in
  a row with no error, and confirmed a mismatched `--name` (no matching
  `<crate-dir>/<name>.signature`) fails with the intended clear error instead of a
  stack trace or silent skip.
- Deliberately triggered and inspected every documented failure path: nonexistent
  `--path`, nonexistent `--name`'s signature file, and a read-only/nonexistent
  `--root` parent (permission-denied `mkdir`) — all produced the intended specific,
  actionable message and a nonzero exit status (confirmed exit status directly, not
  just by eyeballing output — an earlier check through a `| tail` pipe was
  misleading about this and was re-checked without the pipe).
- Added the new golden test, confirmed `test_finder!()` actually picked it up (this
  needed a real recompile of `tests/system.rs` — a bare `touch` with unchanged
  content wasn't enough to invalidate cargo's fingerprint cache and refresh the
  proc-macro's `fs::read_dir("tests")` snapshot; a real edit was already in flight by
  that point, so this surfaced only as a one-off "test count didn't move" sanity
  check, not a hidden mechanism this script now needs to work around in production
  use) and ran it directly via `cargo test --test system
  test_native_command_install_script_installs_host_procs`: passes, including the
  real nested `$host.procs` resolution.
- Full verification suite: `cargo build`, `cargo build --release`, `cargo test
  --no-fail-fast` (334 lib/unit tests pass; the `--test system` golden suite: 314
  passed, 2 failed — `test_pty_ctrl_z_nested_cmd_then_bg_signal_shows_terminated` and
  `test_pty_terminate_and_signal_external_job`, both pre-existing, documented pty
  timing flakes, unrelated to this change), and `cargo test -p crush-lang` standalone
  (333 + 1 passed, 0 failed).

## Known cost worth flagging

The new golden test runs a real `cargo build --release --manifest-path
native-procs/Cargo.toml` as part of the test body (via the script it's testing). The
workspace's `[profile.release]` uses `lto = true` + `codegen-units = 1`, so a cold
build of this one test took ~20s; subsequent runs are fast (cargo's own build cache,
separate from the debug profile other tests use) unless something in
`native-procs`'s own dependency graph actually changes. This is the intended cost of
testing the *real* release-mode install path end to end rather than a stand-in, and
concurrent `cargo build`/`cargo test` invocations serialize safely through cargo's own
target-directory lock rather than racing — confirmed no corruption or hangs across
several repeated runs, including inside the full `cargo test --no-fail-fast`
invocation above.
