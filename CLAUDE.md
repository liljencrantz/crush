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
native command) to actually work after installing crush, also run
`scripts/install-native-command.sh --path native-procs --namespace host` (defaults
to installing into `$XDG_CONFIG_HOME/crush/modules/host`, or
`~/.config/crush/modules/host` if that's unset, matching crush's own `config_dir()`;
pass `--root /etc/crush` for a system-wide install). A system-wide install needs
`sudo`, which often can't run `cargo build` itself -- use the script's own `--binary`/
`--signature` flags to build as yourself first and only copy the result as root. See
the script's own `--help` for the full flag set.

`scripts/install.sh` is the one-command orchestrator for all of the above: it checks/
bootstraps a Rust toolchain against this project's own `rust-version` (root
`Cargo.toml`), builds+installs `crush` itself, then discovers every `[workspace]`
member whose own `Cargo.toml` has a `[package.metadata.native-command]` table
(`namespace`, and optionally `setuid`, e.g. `native-procs/Cargo.toml`) and installs
each one via `install-native-command.sh`. It never escalates its own privileges (the
only internal `sudo` use drops from root down to the invoking user, never the other
way). Run as a normal user, it installs every native command, including one with
`setuid = true`, right away — per-user, without the setuid bit — and additionally
prints an *optional* follow-up `sudo install-native-command.sh --binary ... --root
/etc/crush --setuid` command for upgrading that one command to a system-wide,
setuid-root install (`setuid = true` means "this command CAN be upgraded to setuid",
never "must be setuid or not installed at all" — skipping the plain install entirely
would leave `$host.procs` missing after the one-command path, a real regression from
the pre-orchestrator manual flow). Run again under `sudo`, it builds each discovered
crate as the invoking user (`$SUDO_USER` — never as root; `cargo` is frequently
missing from `sudo`'s own restricted `secure_path`, and a build run as root leaves
root-owned files under this checkout's own `target/`) and installs every one of them,
setuid or not, system-wide under `/etc/crush`, explicitly via `--root` (never relying
on an ambient `$XDG_CONFIG_HOME`/`$HOME`, which resolves to *root's own* home under a
`sudo` that resets `HOME` — the false-success setuid bug a real review round found
and fixed here: a setuid-root binary silently installed somewhere the real invoking
user's own `crush` would never discover, while the script still reported success).
Adding a new native-command crate to the workspace only requires adding that metadata
table — no change to `scripts/install.sh` itself.

Two more false-success bugs, found in later review rounds, are also fixed: (1) once a
per-user, non-setuid copy exists (from the non-root flow above), it permanently
*shadows* a later system-wide, setuid install at the same namespace/name — crush's own
module-merge rule has a per-user entry win over a system-wide one on a name collision
(see `crush-lang/src/modules.rs`) — so both the printed privileged follow-up command and
a full root-mode run now detect that pre-existing per-user copy and remove it once the
system-wide install has actually succeeded (never before — a failed privileged install
never costs the user their only working copy), rather than reporting "installed and
verified setuid-root" while the real invoking user's own crush still silently used the
stale per-user one. (2) In root mode, `run_as_invoker`'s `sudo -H -u` drop now explicitly
re-exports `CRUSH_SYSCONFDIR` into the invoking user's build environment — `sudo`'s
default `env_reset` otherwise stripped it, so `cargo build` baked in the compiled-in
default (`/etc`) even when this script itself, and `$system_module_root`, were using a
customized value for the *install* step, making the install invisible to the binary that
was just built.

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

Only fall back to a Rust assertion in `tests/system.rs` when that's genuinely
impossible — and even then, prefer testing a structural property (e.g. "stderr is
non-empty") over coupling to exact error-message wording.

When a bug is found while working on something else, write its `.crush`/`.crush.output`
repro pair immediately, even before it's fixed — a known-failing test documents the bug
precisely and won't get lost or need rediscovering later.

## Crush language notes for script authors

A few non-obvious behaviors worth knowing before writing `.crush` test scripts or
tooling (e.g. `generate_docs.crush`) — the full semantics belong in
`docs/language_reference.md`, this is just the pitfalls that have cost real time:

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
  (`$var`, a closing `)`/`]`/`}`, a quoted literal, a number, a regex literal).

## Workspace layout

Cargo workspace with the main `crush` crate plus these local crates:

- `crush-lang/` — Crush's core language runtime: lexing/parsing, the value/type system,
  the pipe/stream machinery, and the native-command wire-protocol serialization. This is
  everything that used to live directly inside `crush`'s own `src/lang` (and `src/util`)
  tree, physically split out into its own crate so a future, lean native-command binary
  can depend on just this crate — to construct real `Value`s and speak the wire protocol
  — without pulling in every heavy, optional dependency (`tonic`, `ssh2`,
  `trust-dns-client`, `reqwest`, `battery`, `dbus`, `systemd`, ...) that only `crush`'s
  own `builtins` need. `crush`'s `src/main.rs` (its only compiled target) brings this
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
- `test_finder/` — proc-macro crate providing `test_finder!()`, which discovers the
  `tests/*.crush` golden files described above.
- `grpc-service/`, `ssh-service/`, `dns-service/` — standalone test-fixture server
  binaries, each with its own `[[bin]]`, built on demand by `tests/system.rs` (not part
  of `default-members`) to exercise the gRPC/SSH/DNS client builtins against something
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
  to run closures in a child process).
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
Some modules are gated with `#[cfg(target_os = "linux")]` (`dbus`, `systemd`) since they
wrap Linux-only system APIs.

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
