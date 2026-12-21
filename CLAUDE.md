# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

Crush is a command line shell that is also a modern programming language — closures,
lexical scoping, a type system, and a structured data pipeline (like a shell where
pipes carry typed tables/rows instead of bytes), written in Rust.

## Build / test / run

```
cargo build --release && cargo install --path .   # build + install to ~/.cargo/bin
cargo build                                        # debug build (produces ./target/debug/crush, used by tests)
cargo run                                          # run interactively
cargo test                                         # run all tests (see below)
```

`cargo install --path .` only builds/installs the `crush` binary itself — it has no
way to also place a native-command crate's binary (e.g. `native-procs`) into a
module directory crush's own discovery looks at. For `$host.procs` (or any other
native command) to actually work, run `scripts/install.sh` instead (it does the
`cargo install` too), or, for just one crate, `sudo env "PATH=$PATH"
scripts/install.sh --system native-procs --namespace host` (installs into
`/etc/crush/modules/host`; `--root` overrides `/etc/crush`). crush's own native
commands always belong in that shared, system-wide directory, never in a home
directory: a per-user entry wins over a system-wide one of the same name
(`crush-lang/src/modules.rs`), so a stray per-user copy shadows — and, for a setuid
command, silently de-privileges — the system install. `scripts/install.sh --install
<crate> --namespace <ns>` is the per-user tier (into `$XDG_CONFIG_HOME/crush/modules/<ns>`,
or `~/.config/crush/modules/<ns>` if that's unset, matching crush's own
`config_dir()`), only for a user's own extra extensions or for development. See the
script's own `--help` for the full flag set.

`scripts/install.sh`, run with no arguments, is the one-command orchestrator: run as
yourself (never as root), it checks/bootstraps a Rust toolchain against this
project's own `rust-version`, builds+installs `crush` itself, then discovers every
`[workspace]` member whose own `Cargo.toml` has a `[package.metadata.native-command]`
table (`namespace`, and optionally `setuid` and `os` -- the latter, e.g. `"linux"`,
skips the command on any other platform) and, for each one, shells out to `sudo`
itself (prompting for a password if needed) to run `--system` on it: a system-wide,
root-owned install into `/etc/crush/modules/<namespace>`, setuid-root if the crate
declares `setuid = true`, a plain root-owned `755` `.exec` otherwise. Nothing goes
into the home directory; if a `sudo` step fails or is declined, the script fails with
an error (there is no per-user fallback). After each crate's system install succeeds,
it removes any per-user copies of exactly that crate's files (`<cmd>.exec`,
`<cmd>.signature`, its helper) from the per-user module directory, logging each, plus
that namespace directory if it's left empty — nothing else there is touched.
`--install`/`--system` are both just this same script, dispatching on their first
argument to one of two functions, `install_user`/`install_system`, that share a
`build_native_command` build step and differ only in which of
`install_user_copy`/`install_root_copy` places the result (`mode_of` gives each
tier's modes: `user`, `system`, `setuid`); there is no separate script. Adding a new
native-command crate to the workspace only requires adding that metadata table — no
change to `scripts/install.sh` itself.

A crate installs one command named after itself (`native-procs` -> `procs`), unless its
table lists `commands` (e.g. `native-dns`'s `["query", "query_reverse"]`): then each
command is its own `<package>-<command>` bin with its own `<command>.signature`. A
crate may also have a helper, a `<package>-helper` bin, installed under the file name
its signatures' `"helper"` key gives (all must agree; `dns.helper` for `native-dns`).
A helper is never setuid in any tier — in both root-owned tiers it's root-owned, mode 755.

This script is deliberately simple (a few hundred lines, in one file): a one-time
admin tool installing a shell onto a machine does not need the same defense-in-depth
as the shell's own runtime (which does — see `crush-lang/src/command/native_exec.rs`'s
TOCTOU-safe exec and `crush-lang/src/native_hardening.rs`'s resource-limit clamping).
It does still hold one hard invariant throughout, though: **`cargo build` is never
run as root, for any installation tier.** Building a Rust project isn't inert —
it executes `build.rs` scripts, proc-macros, and anything a project-local
`.cargo/config.toml` names (`rustc-wrapper`, a custom linker) as whoever runs the
build — so `build_native_command` (the only place in the script that ever invokes
`cargo build`) refuses outright to run as root, and `install_system` (what
`--system` dispatches to) — despite requiring root itself, for the final
placement — re-derives an unprivileged user to actually build as (preferring
`$SUDO_USER`, set by a real `sudo` invocation; falling back to the target crate
directory's own owner for a literal root login with no `$SUDO_USER`, e.g. a
container's default root user) and runs the build de-escalated via
`sudo -u <that user> ... --build-only <crate-dir>` (an internal, undocumented
sub-command) before touching anything as root. The ONLY thing that ever runs as
root is `install_root_copy`: given one already-built file at a time (an `.exec`,
`.signature` or helper), it copies it into a temp file in the destination's own
directory, `chown root` + `chmod`s that temp file (`.exec` `4755` in the setuid tier,
`755` in the plain system tier; `.signature` `644`, helper `755` in both), then atomically
renames it into place — never
`chmod`/`chown`s the destination path in place, which could hand a torn or
momentarily world-writable/setuid binary to a concurrent reader. None of this
hardens `--root`'s ancestor directories or guards against a concurrent attacker
racing the install itself — point it at a real system directory you control, not a
user's home directory. The default `--root` (`/etc/crush`) works correctly on
macOS despite `/etc` being a symlink to `/private/etc` there: crush's own exec-time
check (`ancestors_are_setuid_safe`/`verify_exec_file` in
`crush-lang/src/command/native_exec.rs`) resolves the target's full path once, up
front (`canonicalize`), and consistently uses that resolved path for both the
eligibility check and the later exec — never refusing merely because an ancestor
happens to be a symlink, only because the *resolved* location's own ancestors aren't
root-owned/non-writable.

OS deps must be installed before building (protobuf, openssl/libssl-dev, and on Linux
libdbus-1-dev + libsystemd-dev) — see README.md for the exact per-OS package lists.

### Tests

`cargo test` covers several very different things:

- Normal Rust unit tests scattered across the crates as usual (`#[test]` fns) — both
  `crush`'s own (`unittests src/main.rs`) and `crush-lang`'s own (`unittests src/lib.rs`,
  ~300 of them). The workspace root `Cargo.toml` has a `[package]` of its own (it's
  `crush` itself, not a virtual manifest), so a bare `cargo build`/`cargo test` run from
  the root would otherwise only target that one root package by default — `crush-lang`
  is listed in `[workspace] default-members` (alongside `"."`, the root package itself)
  specifically to keep its tests running automatically, the same way they did before
  `crush-lang` was split out of `crush`'s own `src/lang` tree. Run `cargo test -p
  crush-lang` to test just that crate standalone. `signature`/`test_finder`/
  `ordered_map`/`types` are separate, pre-existing workspace members *not* covered by
  `default-members` — test them explicitly with `-p <crate>` if touched.
- **System/golden tests** under `tests/`: each `tests/<name>.crush` script is run against
  the *debug* binary (`./target/debug/crush`) and its stdout is compared line-by-line
  against `tests/<name>.crush.output`. These are auto-discovered by the `test_finder!()`
  macro (from the `test_finder` proc-macro crate) in `tests/system.rs` — dropping a new
  `foo.crush` + `foo.crush.output` pair into `tests/` is enough to add a new case, no
  Rust code needed. **Because these tests exec the debug binary, `cargo build` must be
  run (or be up to date) before `cargo test` picks up code changes** — `cargo test` alone
  does not rebuild the binary the system tests invoke.
- Several system tests build and spawn the `grpc-service`/`ssh-service`/`dns-service`
  sub-crate binaries (on demand, via an explicit `cargo build -p ...` from within
  `tests/system.rs` itself — they're not part of `default-members`) to exercise the
  gRPC/SSH/DNS client builtins against real local fixture servers.

To add/update a golden test: write the `.crush` script and check it with `assert`
(or `pty_assert_job_status`/etc. for pty tests) for anything it needs to verify — then
leave it with **no `.crush.output` file at all**. `run_system_test` always checks the
process's exit status (against `.crush.status` if present, otherwise an implicit
expected `0`) whether or not a `.crush.output` file exists — and any uncaught error
(an `assert` failure, a `wait_for` timeout, any ordinary builtin error) already exits
nonzero on its own, with no extra marker statement needed to surface it. A trailing
`echo "ok"` plus a matching `.crush.output` of `ok` checks nothing a bare exit-status
comparison wasn't already checking for free — don't add one. Add a `.crush.output` file
only when the test needs to verify specific *content* actually printed to stdout (real
values, not just "did this crash").

Prefer this plain golden-test style over ad-hoc Rust assertions in `tests/system.rs`
(stderr/exit-code checks, etc.) — even for a bug whose only visible symptom seems to
need something other than a stdout diff (e.g. an async background thread's error). If
the error *message* itself matters: `try { <fragile op> } catch { |$e| $msg = $e }`
captures the error as a plain string, which ordinary `assert`/`.like` calls can then
check against the exit-status-only approach above.

`tests/system.rs` reads stdout as UTF-8, so a golden test checking raw bytes on stdout runs
a nested crush (`$crush.env["CRUSH_BIN"]`) and pipes its output through `$hex.to`.

Only fall back to a Rust assertion in `tests/system.rs` when that's genuinely
impossible — and even then, prefer testing a structural property (e.g. "stderr is
non-empty") over coupling to exact error-message wording.

This is a different question from *where* a new test should live at all. When a
`.crush` golden test and a Rust `#[test]` fn would be comparably easy to write for the
same behavior, prefer the `.crush` golden test — it exercises the real binary
end-to-end rather than one crate's internals, and needs no Rust code to add (see
above). But code that's highly localized to a single module — internal data
structures, a private helper's edge cases, anything that would otherwise need a
public/`pub(crate)` escape hatch or a contrived end-to-end setup just so a `.crush`
script can reach it — is better tested as a plain Rust unit test right next to that
code, the same way the ~300 existing `crush-lang` unit tests already are. Don't strain
to reach a module's internals from a `.crush` script just to stay consistent with the
golden-test preference above; that preference is about *end-to-end, user-visible*
behavior, not a blanket rule against Rust tests anywhere.

When a bug is found while working on something else, write its `.crush`/`.crush.output`
repro pair immediately, even before it's fixed — a known-failing test documents the bug
precisely and won't get lost or need rediscovering later.

### Testing Linux-only code from a non-Linux dev machine

Several modules only exist on Linux (`dbus`, `sockets.unix`, each gated with
`#[cfg(target_os = "linux")]`, and the `native-journal` native command behind
`$systemd.journal`, which refuses to build elsewhere) and can't be built or exercised
at all on a macOS/BSD dev machine — a build there simply compiles them out, and golden tests for them use the
`if ($($host.os.name) != "linux") { exit }` guard (see `tests/dbus.crush`) to skip
cleanly rather than fail. That's enough to keep the suite green elsewhere, but it means
this code's *actual behavior* goes unverified until it runs on real Linux.

If Docker (or OrbStack, or any other Docker-API-compatible engine) is running locally,
use it to get a real Linux kernel and build/test there directly — no CI run needed:

The image is `docker/linux-test.Dockerfile`: `rust:latest` plus crush's Linux build
dependencies, plus a non-root user (`builder`, with a real `/etc/passwd` entry, your
own uid/gid, and passwordless sudo) that every build and test runs as. Don't run the
suite as root on a bare `rust:latest`: ~48 system tests fail there for reasons unrelated
to crush (no `sudo` for `do`; `scripts/install.sh` refuses to run `cargo build` as root;
`native_hardening`'s unprivileged-path test assumes it isn't root). As `builder`, the
system tests that still fail are `help_rendering` (no D-Bus session bus in the
container), `chmod_follow_symlinks` (Linux can't chmod a symlink itself: `EOPNOTSUPP`),
`ssh_exec_pause_resume_pauses_remote_process` (CPU-usage timing),
`users_do_mid_stream_warnings_are_lost_bug` (the bug it pins doesn't reproduce here),
and the two pty job-control tests that also fail on macOS. The image holds no source,
so build it once and reuse it:

```bash
# Build the image (from the repo root; rebuild only if the Dockerfile changes):
docker build -t crush-linux-test -f docker/linux-test.Dockerfile \
    --build-arg UID=$(id -u) --build-arg GID=$(id -g) docker

# One-shot build + test against the bind-mounted checkout. The image sets
# CARGO_TARGET_DIR=/target, outside the bind-mounted repo -- see the note below on
# why sharing target/ with the host is actively dangerous.
docker run --rm -v "$(pwd)":/work crush-linux-test bash -c '
  cargo build 2>&1 | tail -5
  cargo test 2>&1 | tail -30
'
```

To poke at a single thing interactively (a specific golden test, a one-off script to
check real output), write the script to a file and bind-mount just that file in too —
the container has no shell history or editor, so prepare the script on the host first:

```bash
docker run --rm -v "$(pwd)":/work -v /path/to/scratch.crush:/scratch.crush crush-linux-test bash -c '
  cargo build 2>&1 | tail -1
  /target/debug/crush /scratch.crush
'
```

Notes:
- **Never let the container build into the host's own `target/`.** Bind-mounting the
  repo (`-v "$(pwd)":/work`) and then letting `cargo build` write to `/work/target` as
  usual puts a Linux ELF binary at the same path macOS's own `./target/debug/crush`
  lives at. Worse, a plain `cargo build` run back on the host afterwards can report
  `Finished ... in 0.6s` and do nothing — its fingerprint cache doesn't key on target
  platform, so it considers the (wrong-platform) binary already up to date, leaving a
  broken `exec format error` binary in place until something (`rm target/debug/crush`
  first, or touching a source file) forces a real rebuild. The image's
  `CARGO_TARGET_DIR=/target` (a path that only exists inside the container) avoids this
  entirely by keeping every build artifact off the bind-mounted path.
- **Build and run in the *same* `docker run` invocation.** Each `docker run --rm` is a
  fresh container whose `/target` starts empty, so a binary built in one container is
  gone by the next.
- **`docker pull` may fail** with `error getting credentials - err: exit status 1, out:
  One or more parameters passed to the function were not valid. (-50)` when invoked from
  a sandboxed process without proper macOS Keychain access — this is Docker's credential
  helper failing to even check for anonymous-pull credentials, not a real auth or network
  problem. It blocks *any* pull, including public images. Check `docker images` for an
  already-cached image first (`rust:latest`, `debian:bookworm`, etc. are common ones to
  already have around from prior work) and use one of those directly — running a
  *cached* image needs no registry contact at all, so the credential-helper lookup never
  happens. If nothing suitable is cached, the pull needs to happen from the user's own
  terminal (outside the sandboxed process), not from here. Building
  `crush-linux-test` needs `rust:latest` cached the same way.

### Testing `do`/`$users.me`/sudo-dependent code

This project's own interactive dev sandbox has no resolvable passwd/NSS entry for the
shell's own uid at all (confirmed: `whoami` prints the bare numeric uid, and `dscl`
fails with `eServerError`) — so anything built on "who is the current user" (`sudo`,
and crush's own `do`/`$users.me`) cannot work there no matter what crush's code does.
This is a property of that sandbox, not of Linux or of crush.

`docker/sudo-test.Dockerfile` is a reusable image with a real, resolvable non-root user
("tester") set up with passwordless sudo, built specifically to run this class of test.
Unlike `docs/superpowers/plans/setuid-validation/Dockerfile` (a narrow, one-off plan
artifact with a fixed entrypoint for a single alice/bob setuid-visibility check), this
image has no fixed command — it builds crush as `tester` and runs whatever command
line you give it, also as `tester`, so it's meant to be rebuilt and reused across
sessions, not tied to one plan.

```bash
# Build (from the repo root; the build context must be the whole repo):
docker build -t crush-sudo-test -f docker/sudo-test.Dockerfile .

# Run the full test suite:
docker run --rm crush-sudo-test cargo test

# Run one golden test directly against the already-built debug binary:
docker run --rm crush-sudo-test ./target/debug/crush tests/users_do_pause_resume.crush

# Interactive shell as tester instead, e.g. to debug a single failure:
docker run --rm -it --entrypoint su crush-sudo-test - tester
```

This fully eliminates every "Unknown uid"-class failure (confirmed: zero occurrences
after switching to this image, versus dozens on the interactive dev sandbox). It does
not eliminate every `do`-dependent failure — a few `users_do_*`/pty job-control tests
still fail inside a container, apparently for unrelated reasons (timing/signal
differences under Docker, not missing user/sudo setup) — so don't assume a `do`-related
failure under this image is this same uid/NSS issue; check its actual error first.

## Crush language notes for script authors

A few non-obvious behaviors worth knowing before writing `.crush` test scripts or
tooling (e.g. `generate_docs.crush`) — the full semantics belong in
`docs/language_reference.md`, this is just the pitfalls that have cost real time:

- A crush string may hold raw bytes: `\yHH` (80..ff) in a string, regex or glob literal is a
  raw byte; `\x` takes only 00..7f, and `\u`/`\U` can't name the reserved range. Rust code
  handing a crush string to the OS (a path, argument, env var, user name) must convert with
  `pua_escape::to_os_string`/`to_path_buf`/`encode`, never `&str`/`PathBuf::from`, and decode
  bytes coming back with `pua_escape::decode`/`from_path`/`from_os_str`.
- There is no file type: a path is a plain string (`./x`, `/etc`, `~/x`, `a.txt` written
  bare are path literals that give strings), and the `$path` namespace (`join`, `name`,
  `parent`, `exists`, `read`, `write`) works on one. A decoder given a string
  (`$json.from "..."`) parses that string itself -- read a named file with
  `$path.read ./x.json | $json.from`. A path literal runs (or cds into) the file only
  when written at the head of a job, not via a variable holding the string.
- Single-quoted literals (`'...'`) are a parse error, reserved for future binary
  literals: always use double quotes for strings.
- `.like`/`.not_like` do exact string match by design, not substring or wildcard
  matching — wildcarding is a property of a `glob` *value* passed as the pattern, not
  something the method name implies.
- Every codec's `.to` command (`$json.to`, `$yaml.to`, `$pup.to`, ...) intentionally
  produces a `binary_stream`, not a plain string — this is deliberate ("bytes ready to
  write to disk or pipe onward"), not a quirk of any one codec. Use
  `convert $string $(...)` when a plain string is actually needed.
- String concatenation is not `+` (that's numeric/duration addition) — use `.format`.
- A regex literal's outer `^(...)` is Crush's own delimiter syntax, not itself capture
  group 1 — `^((.*)-(.*))` numbers its groups 1 and 2, not 2 and 3.
- `.` is the only member-access operator (`:` was removed; it survives only as the
  unrelated closure parameter type-annotation syntax, `|x: integer|`). A *bareword*
  (no `$`) namespaced command, like `struct.of` or `fs.watch`, does **not** resolve —
  it must be written `$struct.of`/`$fs.watch`. This is deliberate, not a gap: the `$`
  sigil is otherwise optional for a bare command name, but extending that to dotted
  bare words would make a real external command with a dot in its name — `backup.sh`,
  found via `PATH` with no leading `./` — ambiguous with "the `sh` command in a
  `backup` namespace". A bareword `.` is always a bareword/file/glob literal, never a
  chain, unless it immediately follows something a member can already be accessed on
  (`$var`, a closing `)`/`]`/`}`, a quoted literal, a regex literal). A number literal
  is deliberately not on that list: `5.__add__`, `1.5.is_nan`, `3s.seconds` and
  `-5.__neg__` are a lex error in both modes (a human can't tell `(-5).__neg__` from
  `-(5.__neg__)`) -- write `(5).__add__`, `(-5).__neg__`.

## Workspace layout

Cargo workspace with the main `crush` crate plus these local crates:

- `crush-lang/` — Crush's core language runtime: lexing/parsing, the value/type system,
  the pipe/stream machinery, and the native-command wire-protocol serialization. This is
  everything that used to live directly inside `crush`'s own `src/lang` (and `src/util`)
  tree, physically split out into its own crate so a future, lean native-command binary
  can depend on just this crate — to construct real `Value`s and speak the wire protocol
  — without pulling in every heavy, optional dependency (`tonic`, `ssh2`,
  `trust-dns-client`, `reqwest`, `dbus`, ...) that only `crush`'s
  own `builtins` need. `native-journal` (`$systemd.journal`) and `native-dns` (below)
  are native commands built this way; the restricted, setuid-capable ones (`native-procs`, ...) use
  `crush-restricted-lang` instead. `crush`'s `src/main.rs` (its only compiled target) brings this
  crate's content back into scope under its traditional module name via `use crush_lang
  as lang;`, so every existing `crate::lang::...` reference throughout `src/builtins/`
  keeps resolving unchanged. Method dispatch (`ValueType::fields()`, `$value.method()`)
  is empty by default inside this crate alone — see its own `lib.rs` doc comment for how
  `crush` installs the real resolver, and what a native-command binary built on just this
  crate needs to know instead. See "Build / test / run" above for why `crush-lang` is
  listed in the root `Cargo.toml`'s `[workspace] default-members`.
- `types/` — the self-contained core of Crush's type system (`ValueType`, `ColumnType`,
  and the `AnyStr`/`AnySequence` helpers they're built from), split out so the
  `#[signature(...)]` proc macro can depend on it and construct/`Display` real
  `ValueType` values *during its own macro expansion* (assembling a command's help text
  once, at compile time). `crush-lang` re-exports `ValueType` under its traditional path
  and adds the heavier, `crush`-only-machinery methods (`ValueTypeExt`) back on top as an
  extension trait, since only the crate that defines a type may add inherent impls to it.
- `signature/` — proc-macro crate providing `#[signature(...)]`, the attribute used to
  declare every builtin command's argument struct (see below). This is the main piece
  of "framework" code in the project. Its generated code references `crate::lang::*`
  paths that only resolve inside a crate that has its own `use crush_lang as lang;`
  alias at its crate root (`crush` has one; so does `crush-lang` itself, aliasing its own
  root) — a real macro expansion can only be compiled as part of such a crate, so a
  `trybuild`-style compile-fail test in `signature/` can't isolate "rejected for the
  intended reason" from "failed because `crate::lang` doesn't exist here" without
  exact-stderr matching. `signature/src/lib.rs`'s own tests instead call
  `signature_real()` (the plain function the `#[proc_macro_attribute]` wrapper delegates
  to) directly and check `Result::is_err()`/`is_ok()` — see that file for the pattern if
  adding more macro-validation tests.
- `ordered_map/` — small insertion-ordered map type used by `OrderedStringMap` and struct values.
- `pua-escape/` — zero-dependency, lossless bytes ↔ string conversion: a byte 80..ff that
  isn't part of valid UTF-8 becomes the reserved character U+10FF00+byte (U+10FF80..U+10FFFF)
  and back, like Python's surrogateescape. In `default-members`; `crush-restricted-lang`
  re-exports it as `crush_restricted_lang::pua_escape`.
- `test_finder/` — proc-macro crate providing `test_finder!()`, which discovers the
  `tests/*.crush` golden files described above.
- `native-dns/` — `$dns.query` and `$dns.query_reverse` as native commands (one crate,
  `commands = ["query", "query_reverse"]`, binaries `native-dns-query`/
  `native-dns-query_reverse`), merged into the builtin `$dns` namespace, which keeps
  `nameserver`/`search_paths`/`domain`; crush itself no longer links
  `trust-dns-client`. A native command can have a *helper*: a separate, never-setuid
  binary (here `native-dns-helper`, installed as `dns.helper`, named by the signature's
  `"helper"` key) that crush asks over pup for an invocation's output type and
  completions — here, `$dns.query`'s columns from its record type. See
  `docs/superpowers/specs/2026-12-15-native-command-helpers-design.md`.
- `grpc-service/`, `ssh-service/`, `dns-service/` — standalone test-fixture server
  binaries, each with its own `[[bin]]`, built on demand by `tests/system.rs` (not part
  of `default-members`) to exercise the gRPC/SSH/DNS clients against something
  real.

## Architecture

### `crush-lang` — the language runtime

Physically a separate crate now (see "Workspace layout" above); still referred to as
`crate::lang::...` from everywhere in `src/builtins/` via `crush`'s own `use crush_lang
as lang;` alias, exactly as if it were still the `src/lang` submodule it used to be.

- `ast/` — lexer (`lexer.rs`) and AST node types (`node.rs`); `lalrparser.lalrpop` is the
  LALRPOP grammar, compiled by `build.rs` at build time into the actual parser.
- `parser.rs` / `execute.rs` — turn source text into jobs and run them.
- `job.rs`, `job_control.rs` — a *job* is a pipeline of commands; job control handles
  backgrounding/foregrounding, similar in spirit to a POSIX shell's job control.
- `command/` — `CrushCommand`/closure representation: what gets invoked.
- `command_invocation.rs` — resolves a parsed invocation to either a builtin command or
  an external process (`resolve_external_command`).
- `state/` — runtime state: `scope.rs` (lexical scopes/namespaces, `Scope::create_root()`
  is the global namespace all builtins are declared into), `contexts.rs` (`CommandContext`,
  the struct every command function receives: input/output streams, arguments, scope,
  global state), `global_state.rs`, `handles.rs`/`id.rs` (job/thread handles).
- `value/` — the dynamic value system: `Value` and `ValueType` (Crush's runtime type tags).
- `data/` — concrete value representations: `table.rs` (the core row/column data type
  pipes carry), `struct.rs`, `dict.rs`, `list.rs`, `binary.rs`.
- `pipe.rs` — the typed pipe/stream primitives connecting commands (streams of `Row`s,
  not bytes).
- `signature/` — argument *types* usable in `#[signature]` structs beyond plain Rust
  primitives (`Files`, `Patterns`, `BinaryInput`, `Number`, `Text`, ...).
- `serialization/` — the "pup" binary serialization format used to pass values between
  Crush processes (see `--pup` mode in `main.rs`, used e.g. by `sudo` and `$remote.exec`
  to run closures in a child process). Every pup file/one-shot stream starts with a
  permanent version preamble (`write_file_preamble`/`read_file_preamble`) and a
  `FormatHeader` naming its compression (`write_format_header`/`read_format_header`);
  every live exchange (`do`, `$remote.exec`, native commands) instead starts with a
  version handshake (`negotiate_as_initiator`/`negotiate_as_responder`, and
  `crush-restricted-lang`'s `negotiate_restricted_protocol_version`) followed by a
  `FormatHeader` that always names `NONE`; `$pup.to`/
  `$pup.from` (`src/builtins/io/pup.rs`) wire these plus zstd compression
  (`wrap_compressed_writer`/`wrap_compressed_reader`) around the otherwise-unchanged
  `serialize_writer`/`deserialize_reader`. Bump `PUP_FILE_FORMAT_VERSION` only for a
  real wire-incompatible change to this format, as rarely as possible, and never tie
  it to `CARGO_PKG_VERSION` — a live handshake's own, separately-versioned range is
  `PUP_SUPPORTED_LIVE_VERSIONS`, both in `crush-lang/src/serialization/mod.rs`.
- `completion/` — tab completion.
- `interactive/` — the rustyline-based REPL (`rustyline_helper.rs` wires completion/
  highlighting into rustyline).
- `errors.rs` — `CrushResult<T>` / `CrushError` are used everywhere instead of a generic
  error type; helper constructors like `command_error()`, `data_error()`,
  `argument_error()`, `compile_error()` build errors with the right `CrushErrorType`.

### `src/builtins` — builtin commands

Each module groups related commands and exposes a `declare(root: &Scope) -> CrushResult<()>`
function that registers its commands into the namespace; `src/builtins/mod.rs::declare()`
calls every module's `declare()` in turn to populate the root scope at startup. Submodules
mirror this pattern recursively (e.g. `builtins/fs/mod.rs`, `builtins/stream/mod.rs`,
`builtins/types/mod.rs`).

`types/` holds the builtin methods on Crush's own value types (`string`, `integer`, `list`,
`dict`, `time`, `table`, `table_input_stream`/`table_output_stream`, `re`, `glob`, ...).
`stream/` holds the SQL-like pipeline commands (`where`, `sort`, `group`, `join`, `zip`,
`aggregation`, `uniq`, ...) that operate on table streams. `control/` holds language
control-flow builtins (`if`, `for`, `while`, `loop`, `cmd`, `help`, `schedule`, `timeit`).
Some modules are gated with `#[cfg(target_os = "linux")]` (`dbus`) since they wrap
Linux-only system APIs.

### Writing a new builtin command

This is the standard, recurring pattern (see any file under `src/builtins/` for real
examples, e.g. `src/builtins/fs/files.rs`):

```rust
#[signature(
    module.command_name,
    can_block = true,                  // whether it may block / should run on a worker thread
    short = "One-line description",
    output = Known(ValueType::...),    // or Unknown
)]
struct CommandName {
    #[unnamed()]
    #[description("...")]
    positional_arg: SomeType,
    #[description("...")]
    #[default(true)]
    named_flag: bool,
}

fn command_name(context: CommandContext) -> CrushResult<()> {
    let cfg: CommandName = CommandName::parse(context.arguments, &context.global_state.printer())?;
    // ... use cfg, read from context.input, write to context.output ...
    context.output.send(...)
}
```

The `#[signature(...)]` macro (from the `signature` crate) generates the parser, help
text, and tab-completion metadata from the struct's fields/attributes. The command is
wired up by calling `CommandName::declare(env)?` from the enclosing module's `declare()`.

## Working with multiple agents against this repo

Never dispatch more than one write-capable `Agent` call against this repo's
working tree in parallel (i.e. in the same message/batch) — regardless of
whether their intended file scopes overlap. This was learned the hard way: a
batch of 7 parallel implementer agents, each scoped to a different, genuinely
non-overlapping set of files, still produced real collisions, because a git
operation one of them ran (`stash`, `reset`, a broad `commit`) affects the
*entire* shared working tree and index, not just the files that agent itself
intended to touch. "Our file scopes don't overlap" is not a safe reason to
run them in parallel — it only addresses *content* conflicts, not the shared
git state every one of them is also reading and mutating.

Either dispatch agents that write to this repo strictly serially (one
finishes and commits before the next starts), or give each one its own `git
worktree` so their shared-state operations are actually isolated. Read-only
agents (pure investigation/review, no edits) are fine to run in parallel —
the risk is specific to agents that write files and/or run git commands.

## Documentation

`docs/` contains user-facing docs: `overview.md` (a short narrative tour),
`language_reference.md` (syntax and core language features — expression mode, pattern
matching, error handling, background jobs, warnings, etc. — in depth), and `config.md`
(configuration) are hand-written.

`docs/builtins.html` is different: a self-contained, searchable HTML reference page
covering every builtin command and namespace (grouped by namespace, each with its own
description and index, plus a search box with autocomplete), auto-generated by
introspecting the running binary's own root scope. It does not update itself —
regenerate it after any change that adds, removes, or redocuments a builtin:
`cargo build && ./target/debug/crush generate_docs.crush > docs/builtins.html`.

GitHub shows `docs/builtins.html` as raw source rather than rendering it, so it's also
published via GitHub Pages (Settings → Pages → deploy from `master`/`docs`) at
https://liljencrantz.github.io/crush/builtins.html — that's the link to give a human;
regenerating and committing the file is enough to update it, no separate deploy step.
