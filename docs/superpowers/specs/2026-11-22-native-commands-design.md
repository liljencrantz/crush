# Native Commands (Phase 2) Design

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development
> (recommended) or superpowers:executing-plans to implement this plan task-by-task, once
> it has gone through superpowers:writing-plans. This document is the spec that plan is
> written from; it is not itself a plan and nothing should be built directly from it.

**Goal:** Let crush run commands implemented as separate executable binaries
("native commands"), fully interchangeable in the same namespace with builtin
commands and interpreted (closure) commands -- sharing as much implementation as
practical with interpreted commands -- specifically so that privileged operations
(reading other users' process tables, opening raw sockets) can live in small,
dedicated, auditable setuid helper binaries instead of requiring crush itself to
run setuid or as root.

**Architecture:** A native command is a pair of sibling files, `<name>.exec` (the
binary) and `<name>.signature` (a JSON description of its argument/output shape),
discovered by the same recursive module-directory walk phase 1 already built
(`src/lang/modules.rs`) -- nested directories become namespaces exactly the way
they do for interpreted commands, and a native command's name/location work
identically to an interpreted command's. Crush resolves and validates arguments
against the signature using the *same* data-driven binder interpreted commands
already use (`Closure`'s own `push_arguments_to_env`, which already works off a
plain `&[Parameter]` list, not macro-generated code), then serializes the bound
arguments and any pipeline input to the exec'd binary over a pup-based wire
protocol on its stdin, and reads back either its own pup-serialized result or
a catchable error over stdout. A setuid binary's own startup code
independently restricts what it will deserialize from its caller, regardless
of what crush's own calling code does.

**Tech Stack:** Rust (crush itself); the native binary side of the protocol is
deliberately language-agnostic -- anything that can read/write the documented
byte-level framing on stdin/stdout can be a native command, not just another
crush/Rust program.

**Spec:** This document. There is no separate upstream spec; it was built directly
from a brainstorming conversation with the project owner (see git history around
this file's own commit for the conversation this was extracted from).

## Terminology

Established and used consistently throughout this document and expected to be
used the same way in code comments/commit messages for this feature:

- **Builtin command**: compiled into the crush binary itself (existing, unchanged
  by this document -- `src/builtins/**`, declared via `#[signature(...)]`).
- **Native command**: an executable binary, run as a separate process, invoked
  over the wire protocol this document defines. New in this phase.
- **Interpreted command**: a closure written in crush syntax. As of phase 1, one
  per `*.crush` file under a module directory (`src/lang/modules.rs`).

## Intent and why

The project wants native, out-of-process commands for two reasons, in order of
how much they shaped this design:

1. **Setuid helpers.** Some operations crush wants to expose (`ping`'s raw ICMP
   socket, `procs`'s visibility into other users' process tables on some
   platforms) need privilege crush itself should never run with. Today the only
   way to get that privilege is to run crush itself setuid/as root, which is a
   much larger attack surface than one small, auditable helper binary needs to
   be. Native commands let that privilege live in a single-purpose binary
   instead.
2. **Shared implementation with interpreted commands**, as a design goal the
   project owner wants but didn't treat as a hard requirement ("not a
   dealbreaker if we can't do that") -- argument parsing/validation/help text
   generation should work the same way for a native command as it already does
   for an interpreted one, rather than building a second, parallel
   implementation of the same logic.

## Goals

- A native command (`<name>.exec` + `<name>.signature`) is discoverable the same
  way, and lives in the same namespace tree, as an interpreted command (phase 1):
  nested module directories map to namespaces; a file's own base name is the
  command name.
- A native command's argument list, defaults, allowed values, descriptions,
  short/long help, and output type are described in `<name>.signature` (JSON) and
  validated/rendered (`help`, tab completion) the same way an interpreted
  command's `|...|` signature line already is.
- Argument binding/validation for a native command reuses the same data-driven
  code path `Closure` already uses for `ClosureType::Command`, not a second
  implementation.
- A native command can be made setuid-safe: when its own process detects it's
  actually running setuid (`geteuid() != getuid()`), it independently restricts
  what it will deserialize from its caller to a fixed set of non-recursive
  scalar types, regardless of what crush's own calling code sends.
- Every native command invocation (setuid or not) is protected against a
  swapped-out-after-validation binary (TOCTOU) and doesn't leak unrelated open
  file descriptors into the child.
- A setuid native command's own real defense against a malicious or buggy
  caller is the independent, receiving-side restricted-deserialization check
  described above, not any caller-side (crush's own) environment/working-
  directory/rlimit hardening -- see the per-invocation hardening section
  below for why that caller-side hardening was designed out rather than
  implemented: it's trivially bypassable by invoking the setuid binary
  directly, so it would add no real security value.
- The wire protocol is documented precisely enough that a native command can be
  implemented in any language, not just Rust/crush.
- A native command's own failure is a real, catchable `CrushResult::Err` --
  `try { native_cmd } catch { |$e| ... }` must work the same way it already
  does for a builtin or closure, not merely print a warning somewhere.

## Non-goals (this phase)

- `<name>.default_output`, `<name>.host.custom_completion`, or any other future
  sibling-file mechanism the project owner mentioned as later work. Only `.exec`
  and `.signature` exist after this phase.
- `DynamicOutputFn`/`CommandCompletionFn`-equivalent behavior for native
  commands (a command whose real output type or completions depend on how it
  was called). These are Rust function pointers on `CrushCommand` today and
  can't be expressed in JSON; a native command's output type is always the
  static one declared in its own `.signature`, or `Unknown`.
- A convenience Rust library/crate for *writing* native commands. The wire
  protocol is specified precisely enough to implement by hand (or against
  crush's own `serialization` module's existing types, if the native command
  happens to be written in Rust and linked against crush's sources directly,
  since crush has no published `[lib]` target yet); packaging a reusable crate
  is future work.
- Streaming *input* through a setuid command. Setuid mode's own restricted
  deserialization never allows a stream as input (see Security model); a
  non-setuid native command may still accept a streamed input value, using the
  same incremental pup mechanism `$users.me.do` already uses.
- Migrating any existing builtin (`procs`, future `ping`) to a native command.
  This document defines the mechanism; moving `$host.procs` itself onto it is a
  separate, later change.

## Anti-goals

- Never let a setuid native command deserialize anything that could hand it
  code to run (a closure, a bound command, a scope) -- this is the entire point
  of the restricted mode and must never be loosened for convenience.
- Never trust a `stat()` result from before the `exec()` call. Every invocation
  re-verifies the exact file being executed, on the open descriptor, with no
  gap an attacker could swap the file in.
- Never let a native command's own declared signature be the *only* thing a
  setuid binary relies on for safety. The signature is a client-side
  convenience (good error messages without spawning a process) and a
  documentation source; the setuid binary's own restricted-deserialization
  check is what actually matters, and must not be skippable by a crafted or
  buggy caller.

## How it fits together

### 1. File layout and discovery

A native command is two sibling files sharing one base name, found by the same
recursive walk `src/lang/modules.rs` already performs over both module roots:

```
~/.config/crush/modules/
  greeter/
    hello.crush          # interpreted command -> $global.greeter.hello
  net/
    ping.exec            # native command -----> $global.net.ping
    ping.signature
```

`modules.rs`'s own `ModuleEntry` (currently `Command(PathBuf)` for a `.crush`
file, `Namespace(HashMap<...>)` for a directory) gains a third case for a
`.exec`/`.signature` pair discovered under the same stem. Discovery groups
files by stem within one directory listing exactly the way it already decides
"is this a command or a namespace" -- extended to also decide "is this a
`.crush` interpreted command or a `.exec`/`.signature` native one", using the
same `insert_entry` conflict machinery for every combination:

- Two `.crush` files, or two `.exec`/`.signature` pairs, with the same stem
  under the two module roots: later root wins (same precedent as phase 1).
- A `.crush` file and a `.exec`/`.signature` pair with the same stem, anywhere
  (same root or across roots), or a `.exec` with no matching `.signature` (or
  vice versa): ambiguous/incomplete, dropped with a warning, exactly like
  phase 1's file-vs-namespace collision.

A native command's own eager-vs-lazy loading follows the exact same rule phase
1 already established for interpreted commands: a `.exec`/`.signature` pair
sitting directly at a module root (no subdirectory) is resolved eagerly, at
startup; one nested under a directory is resolved the first time something in
that namespace is touched, along with every other sibling at that same level.
"Resolved" for a native command is cheap either way -- it means reading and
parsing the small `.signature` JSON file, not spawning the binary, which never
happens until the command is actually invoked.

### 2. The signature file

`<name>.signature` is JSON. It carries exactly the information a `#[signature(
...)]`-annotated builtin's own macro-generated metadata carries, and exactly
the information a closure's own `|...|` line can already express via its
`short_help="..."`/`long_help="..."`/per-parameter quoted-string syntax (see
`docs/language_reference.md`, "Documenting a closure") -- this is deliberately
not a new metadata model, just the existing one, written as data instead of as
Rust attributes or closure syntax.

**Command-level fields:**

| Field | Type | Meaning |
|---|---|---|
| `short_help` | string, required | One-line summary, shown in `help`'s own listing. |
| `long_help` | array of strings, optional | Paragraphs of the long description; each array entry is one paragraph (joins the same way repeated `long_help="..."` entries do for a closure). |
| `output` | output-type object, optional | See below. Omitted means `Unknown`. |
| `examples` | array of strings, optional | Each entry is one example line, rendered the same way `#[signature(..., example = "...")]` repeats render for a builtin. |
| `parameters` | array of parameter objects, required (may be empty) | See below. |

Deliberately no `can_block` field, unlike a builtin's own `#[signature(...,
can_block = ...)]`. `CrushCommand::might_block` exists to tell a single-command
job whether it needs its own worker thread at all (`Job::can_block`'s own doc
comment) -- for a builtin, that genuinely varies (`echo` never blocks; `sleep`
always does). A native command has no such variance: invoking one always means
spawning a real OS process, which can always block the calling thread
regardless of what that process actually does once it's running. `ClosureType::
Native`'s (or the fallback `NativeCommand`'s) own `might_block` should simply
return `true` unconditionally, hardcoded -- there is no legitimate case for a
native command declaring otherwise, so it isn't exposed as something a
`.signature` file can even set.

**Output-type object** -- mirrors `OutputType` (`src/lang/command/mod.rs`):

```json
{"kind": "known", "type": "string"}
{"kind": "known", "type": {"table_input_stream": [...]}}
{"kind": "unknown"}
{"kind": "passthrough"}
```

`"type"` for `"known"` is a *value-type expression* in a JSON encoding this
feature defines from scratch -- **not** a reuse of an existing parser.
Checked against the codebase directly: `ValueType` has a `Display` impl
(`src/lang/value/value_type.rs`) but no corresponding `FromStr`, and there is
no standalone, non-evaluating value-type grammar anywhere in crush at all --
a type annotation in ordinary script syntax (`$x: $(list string)`) only ever
resolves to a `ValueType` by actually running `list`/`dict`/
`table_input_stream`/etc. as real commands through the full interpreter.
Building a JSON codec for `.signature` files therefore has to be new, scoped
work, not a reuse. The encoding:

- Every scalar `ValueType` (`string`, `integer`, `float`, `bool`, `duration`,
  `time`, `file`, `glob`, `regex`, `binary`, `any`, `empty`, ...) is its own
  bare JSON string, spelled the same way `ValueType`'s own `Display` spells
  it.
- `{"list": <value-type>}` -- a list of the given element type.
- `{"dict": [<key-type>, <value-type>]}`.
- `{"table": [<column>...]}` / `{"table_input_stream": [<column>...]}` /
  `{"table_output_stream": [<column>...]}`, where each `<column>` is
  `{"name": string, "type": <value-type>, "description": string (optional)}`.
- `{"one_of": [<value-type>...]}`, mirroring `ValueType::OneOf`.

This list covers every type a native command's own parameters or output
plausibly need to express. A `ValueType` variant with no listed encoding
(e.g. `Type`, `Scope`, `Command` -- all of which would be strange things for
a native command to declare as its own parameter/output shape in the first
place) is simply unsupported until a real need for one comes up; the builder
should add it the same way, not invent a parallel mechanism.

**Parameter object** -- mirrors `Parameter` (`src/lang/command/mod.rs`):

| Field | Type | Meaning |
|---|---|---|
| `name` | string, required | Parameter name. |
| `type` | value-type expression, required | Same grammar as `output.type`. |
| `description` | string, optional | Shown in `help`'s per-parameter listing. |
| `default` | value literal, optional | A JSON representation of a crush value literal the default evaluates to -- plain JSON scalars (string/number/bool) map to the matching crush scalar type; omit for "no default". Unlike a closure's own `|$x = $(expr)|`, this is always a *literal*, never an expression to evaluate -- see "What's left to the builder" for why. |
| `allowed` | array of value literals, optional | Same literal grammar as `default`; restricts tab completion the same way `#[values(...)]` does for a builtin, without restricting what's actually accepted at runtime (matching `Parameter.allowed`'s own existing semantics). |
| `named` | bool, default `false` | This parameter is the `@@ $name` stray-named-arguments collector. At most one parameter may set this. |
| `unnamed` | bool, default `false` | This parameter is the `@ $name` stray-unnamed-arguments collector. At most one parameter may set this. |
| `dirs_only` | bool, default `false` | Tab completion for this parameter only offers directories (mirrors `#[directories_only]`). |

### 3. A full worked example

`ping.signature`, for a hypothetical setuid `net/ping.exec`:

```json
{
  "short_help": "Sends ICMP echo requests to a host.",
  "long_help": [
    "Sends a fixed number of ICMP echo request packets to the given host and",
    "reports round-trip timing. Requires a raw socket, which is why this",
    "command is installed setuid-root rather than requiring crush itself to",
    "run with elevated privilege."
  ],
  "output": {
    "kind": "known",
    "type": {
      "table_input_stream": [
        {"name": "seq", "type": "integer", "description": "the echo request's own sequence number"},
        {"name": "time", "type": "duration", "description": "round-trip time for this reply"}
      ]
    }
  },
  "examples": [
    "# Ping a host 10 times, 500ms apart",
    "$net.ping example.com count=10 interval=500ms"
  ],
  "parameters": [
    {
      "name": "host",
      "type": "string",
      "description": "the hostname or IP address to ping"
    },
    {
      "name": "count",
      "type": "integer",
      "description": "number of echo requests to send",
      "default": 4
    },
    {
      "name": "interval",
      "type": "duration",
      "description": "delay between echo requests",
      "default": "1s"
    }
  ]
}
```

`host` is unnamed-positional (no `named`/`unnamed` flag, same default as a
builtin's own plain field); `count`/`interval` take their defaults unless
overridden by name (`$net.ping example.com count=10`), exactly matching how a
closure or builtin's own equivalent parameter list would behave.

### 4. Shared argument binding

`Closure`'s `ClosureType` enum (`src/lang/command/closure.rs`) currently has
two variants, `Block` (a bare `{...}`, no signature, used for `if`/`while`
bodies) and `Command` (a closure with its own `signature_data: Vec<Parameter>`,
used for every named/interpreted command). `ClosureType::Command`'s own
`push_arguments_to_env` is already a general, data-driven binder: given the
call site's `Vec<Argument>` and the declared `&[Parameter]` list, it validates
types, applies defaults, collects stray named/unnamed arguments, and
`redeclare`s each resolved value into the target `Scope` -- none of this is
macro-generated or Rust-type-specific, unlike a builtin's own bespoke,
`#[signature(...)]`-generated parser.

Add a third variant, `ClosureType::Native`, carrying the same
`signature_data`/`signature_string`/`short_help`/`long_help` a `Command`
closure already carries, plus `exec_path: PathBuf` (the resolved `.exec`
file's own path). Its own `eval`-equivalent (`Closure::eval_inner`'s match on
`self.closure_type`) diverges from `Command`'s only *after* argument binding:

1. Create a scratch scope the same way `Command`'s own branch already does
   (`parent_env.create_child(...)`).
2. Call the *existing, unmodified* `push_arguments_to_env` against it -- this
   is the whole "shared implementation" goal: validation, defaults, and
   named/unnamed collection all happen exactly the way they do for an
   interpreted command, because it's literally the same function call.
3. Instead of iterating `jobs` (a native command has none), read each
   parameter's own bound value back out of the scratch scope by name
   (`scope.get(param.name)`) and assemble them into one `Value::Struct` --
   field names matching `signature_data`'s own parameter names.
4. Hand that struct, plus `context.input` (if `context.input.is_pipeline()`),
   to the invocation path described next.

If, during implementation, coupling this to `ClosureType`'s existing fields
(`jobs`/`parent_scope`/`return_type`, which don't cleanly apply to a native
command) proves awkward in practice, an acceptable fallback is extracting
`push_arguments_to_env`'s own binding logic into a standalone function that
*either* `Closure` or a new, separate `NativeCommand` struct (implementing
`CrushCommand` directly, alongside `Closure`/`SimpleCommand`/`BoundCommand` in
`src/lang/command/mod.rs`) calls -- what matters is that the same validation
code runs for both, not the exact Rust-level shape it runs through.

### 5. The wire protocol

**Every byte on this wire is part of a real, schema-described protobuf
message -- no raw marker bytes.** This matters enough to call out on its own:
an earlier draft of this document specified a bare marker byte (not wrapped in
any protobuf message) ahead of the optional input value, mirroring how
`$users.me.do`/`$remote.exec`'s own existing protocol does it today
(`src/lang/serialization/mod.rs`'s `write_pup_command`). That byte would have
been invisible to any tool decoding this stream from `crush.proto` alone --
exactly the debuggability `crush.proto` otherwise buys disappears the moment
one undocumented byte is sprinkled into an otherwise-pure protobuf stream.
This design instead adds two small new message types to `crush.proto`, so
"is there a second value" and "did this succeed" are themselves ordinary
protobuf fields a generic protobuf tool can see, not an out-of-band
convention only crush's own code understands. (The existing `do`/`$remote.
exec` protocol's own marker byte has the same gap; fixing it is not part of
this phase's own scope, but the same fix would apply there unchanged if it's
ever revisited.)

**New `crush.proto` messages:**

```protobuf
// Written once, as the very first frame crush sends to a native command's
// own stdin, before the arguments struct.
message NativeCommandRequest {
  bool has_input = 1; // true: a pipeline input value follows the arguments struct.
}

// Written once, as the very first frame a native command sends back on its
// own stdout.
message NativeCommandResponse {
  oneof outcome {
    bool ok = 1;      // The actual result value follows as its own frame(s). Always true when set -- the oneof's own tag is what "yes, this is the success case" means, the bool payload itself is incidental.
    string error = 2; // The whole response -- no result value follows at all.
  }
}
```

**Crush writes to the child's stdin, in order:**

1. One length-delimited `NativeCommandRequest` frame.
2. The bound-arguments `Value::Struct`, pup-framed via the existing
   `StreamHeader`/`SerializedValue` framing (`serialize_writer_sync` --
   never a stream itself, so always the synchronous, borrowed-writer form).
3. If `has_input` was true: the pipeline input value, pup-framed via the
   existing `serialize_writer` (may legitimately be a stream -- a
   `table`/`binary` `StreamHeader` followed by its own frame sequence,
   exactly the same incremental framing any other top-level streamed pup
   value already uses -- read incrementally on the other end).

**The child writes to its own stdout, in order:**

1. One length-delimited `NativeCommandResponse` frame. This is the piece the
   `$users.me.do`/`$remote.exec` precedent this protocol is modeled on
   *doesn't* have, and it matters: as built today, that precedent has no
   structured error channel at all -- a remote closure's real failure
   message only ever reaches the caller as a side-effect warning printed by
   a separate stderr-reading thread (`users.rs`'s own `"sudo:stderr"`
   thread), never reconstructed into the `CrushResult::Err` `do`'s own call
   site actually returns, so it isn't catchable with `try`/`catch` the way a
   builtin or closure's own error is. Native commands must not inherit that
   gap: a native command's error has to be a real, catchable `CrushResult::
   Err`, since "fully interchangeable… with builtin commands and interpreted
   … commands" is this whole feature's own stated goal.
2. If `outcome` was `ok`: one pup-framed value (`StreamHeader` + payload,
   via `serialize_writer`'s own framing if the implementation happens to be
   Rust/crush-sourced -- the protocol itself doesn't require that), which
   becomes this command's own result. May be a stream; crush's own
   receiving side uses the existing `deserialize_reader` unchanged, exactly
   as `do`'s own "read the remote closure's result" thread already does.
3. If `outcome` was `error`: nothing further -- the message is already
   inline in the `NativeCommandResponse` frame itself. Crush's own
   receiving side turns it directly into this command's own `CrushResult::
   Err`, propagating exactly like a builtin or closure's own error would --
   catchable, shown by `help`/the normal error renderer, etc.

If the child process exits (or the pipe closes) before writing even the
`NativeCommandResponse` frame -- a crash, a panic, `exec` itself failing --
crush treats that as a failure too, using whatever's been captured from the
child's own stderr (see below) as the error message if anything was written
there, or a generic "native command exited without a result" message
otherwise.

**Stderr** is a secondary, best-effort diagnostic channel only, exactly like
`do`'s own existing stderr-capture thread: anything the child writes there is
reported as a warning (`$crush.warn.list`), never folded into the structured
result above and never required for an ordinarily-behaving native command to
produce.

**On the receiving (native command) side**, right after startup and before
reading anything else from stdin: check whether this process is actually
running setuid (`geteuid() != getuid()`, platform-appropriate equivalent on
non-POSIX targets if crush ever supports one). If so, every value read for
steps 2 and 3 of the *request* (above) goes through the restricted
deserializer (see "Security model for setuid native commands" below) instead
of the ordinary one; the request's own `NativeCommandRequest` frame, and
everything in the *response* direction (unrestricted in both directions, per
the Security model section), is unaffected either way.

**Output type is advisory, not runtime-enforced.** The type declared in
`.signature`'s own `output` field is used for static validation, `help`
text, and tab completion -- the same role `OutputType`/`output_type()`
already plays for a builtin or closure today -- not as a runtime check
against what the child actually sends back. A native command that returns
something inconsistent with its own declared output type is a bug in that
command, and surfaces the same way any other value of an unexpected type
flowing through a pipeline already does (a downstream stage's own argument
validation rejecting it) -- crush does not add a special runtime check
here, matching existing precedent for every other kind of command.

### 6. Child process lifecycle

A native command's own child process is registered with crush's existing job
control exactly the way `cmd` (`src/builtins/control/cmd.rs`) already
registers the external process it spawns -- `spawn_child_wait`'s own
`Pause`/`Resume`/`Terminate` handling, driven by the same
`StreamControlMessage` channel every other interruptible command already
uses. Terminating the crush job that invoked a native command terminates its
own child process the same way terminating a job running `cmd some_program`
already does today; nothing new needs to be designed here, only reused. This
matters more than it would for an ordinary external command: a setuid native
command left running after its own crush job is gone is a privileged,
orphaned process nobody still watching the terminal can see or signal.

### 7. Security model for setuid native commands

This is the part of the design the input-type restriction exists for, and
where the project owner was explicit that defense-in-depth matters more than
convenience.

**Detection is dynamic, not declared.** A native command doesn't need to
*state* "I am setuid" anywhere (not in its own `.signature`, not as a crush
command-line flag) -- its own process checks its real vs. effective uid at
startup, and that observed fact, not anything the caller or the `.signature`
file claims, is what turns on the restricted mode. This means the same
binary, invoked without the setuid bit set (e.g. during testing, or if an
administrator removes it later), simply runs in the ordinary, unrestricted
mode -- there's no separate "setuid build" to maintain.

**Restricted deserialization** (arguments struct's own field values, and the
separate pipeline input value, if any -- never the command's own *output*,
which is unrestricted in both directions):

- Allowed value types: integer, float, bool, duration, time, string, file,
  glob, regex. Nothing else -- specifically never a closure, bound command,
  scope, struct, list, dict, table, or stream (table/binary input stream).
- No recursion-depth limit is needed: every allowed type is a scalar leaf;
  none of them can contain another value, so there is nothing to recurse
  into in the first place.
- A hard 1024-byte cap on the total serialized size of everything read for
  one of these restricted values (the arguments struct, and separately the
  input value if present). Exceeding it is a hard failure, not a truncation.
- Enforced by the native command's own deserialization code, independent of
  whatever the `.signature` file or crush's own calling code already
  validated -- a malicious or buggy caller must not be able to make a setuid
  process deserialize anything outside this allowlist by skipping or
  tampering with crush's own client-side checks.

**Per-invocation hardening**, applied by crush's own calling code when it
spawns `<name>.exec`:

*Always, for every native command invocation:*

- **TOCTOU-safe exec**: open the `.exec` file, verify its ownership/
  permissions (and the containing directory's, recursively -- see Directory
  trust model below) on the *open file descriptor* via `fstat`, then exec
  that exact descriptor (`fexecve`, or the `/proc/self/fd/<n>` path on
  platforms without `fexecve`) rather than re-resolving the path. There must
  be no window between the permission check and the exec where the
  underlying file could be swapped out.
- **Close every file descriptor except stdin/stdout/stderr** before the
  exec, so the child never inherits a socket, log file, or another job's
  pipe crush itself happened to have open.

**No additional caller-side hardening is applied even when the open-file-
descriptor check confirms the binary is setuid.** An earlier version of this
design additionally applied a fixed environment allowlist, a fixed working
directory (`chdir`), and conservative rlimits for exactly that case. That was
removed from the actual implementation: an attacker with direct execute
access to a setuid binary can simply invoke it directly, bypassing crush (and
any hardening crush applies on its own invocation path) entirely, so none of
that caller-side hardening provides real security value -- the real defense
has to live in the binary itself, independent of this process, which is
exactly what the restricted-deserialization check in the previous section
does. A setuid-eligible target is instead exec'd the ordinary way, with this
process's own inherited environment, working directory, and rlimits, same as
any other native command.

One exec-mechanism detail does still differ for a setuid-eligible target, on
a platform without a working fd-based exec primitive (macOS, as things
stand -- see the implementation's own `native_exec.rs` for the full
reasoning): such a target is exec'd by its original, already-verified *path*
directly, rather than through the copy-and-exec-by-path fallback used for an
ordinary target (a copy made by crush's own unprivileged process can never
carry real root/setuid privilege no matter what mode bits it's given, so
that fallback was always a dead end for a setuid-eligible target). This
knowingly re-accepts a narrow TOCTOU window between the ownership check above
and that `execve` call -- reasoned to be safe because exploiting it would
require write access to a directory already required to be root-owned and
non-group/world-writable for the target to be considered setuid-eligible at
all, i.e. already being root.

### 8. Directory/trust model

No new directory. The existing two module roots from phase 1 --
`sys_conf_dir().join("crush/modules")` (`/etc/crush/modules`, system-wide) and
`config_dir()?.join("modules")` (`~/.config/crush/modules`, per-user) -- are
reused unchanged. A native command found under *either* root is loadable the
normal way; whether it's additionally *eligible to run setuid* is a property
crush checks dynamically at every invocation (as part of the TOCTOU-safe-exec
step above), not something baked into which root it came from:

- The `.exec` file itself must be owned by root and not group/world-writable.
- Every directory on the path from the relevant module root down to the
  `.exec` file must also not be group/world-writable by anyone but root (the
  same kind of check `sudo`/`ssh` already apply to their own config files,
  applied recursively here since a writable intermediate directory would let
  an attacker replace the file by renaming around it).

In practice this means a setuid-eligible native command will only ever
actually be found under `/etc/crush/modules` (ordinarily root-owned,
world-readable, not world-writable) -- a user's own `~/.config/crush/modules`
will essentially never pass this check, since the user who owns that
directory is, by definition, not root. This is a consequence of the
permission check, not a separate rule to implement.

A `.exec` file that fails this check still *loads and runs fine* -- it's
simply never treated as setuid-eligible, and, if its own file mode somehow had
the setuid bit set despite failing the ownership/writability check, the exec
step itself refuses to honor that bit at all (treats it as a plain,
unprivileged binary) rather than silently running it setuid regardless.
Likewise, a target whose own final path component is itself a symlink is
never treated as setuid-eligible either, however its ownership/permissions
otherwise look: the ancestor-ownership walk above only ever inspects
directories *above* the target, so a symlinked final component could point at
a file sitting in some entirely different, not-necessarily-root-owned
directory this check never looks at at all -- narrowing the "exploiting the
TOCTOU race needs root already" reasoning the per-invocation hardening
section above relies on.

**The sibling `.signature` file needs the identical check**, not just
`.exec`. The signature itself is never trusted for the setuid binary's own
*safety* (that's the independent, dynamic restricted-deserialization check
in the previous section, and must stay that way regardless of this) -- but
it still drives what crush's own client-side binder sends as the arguments
struct, so a `.signature` an unprivileged user could tamper with could
still mislead a legitimate, still-protected setuid `.exec` into being called
with a different argument shape than its administrator intended (e.g. a
renamed or reordered parameter). When `.exec` itself passes the
ownership/writability check but its own `.signature` doesn't, crush should
refuse to load that command at all, rather than silently using the
untrusted signature anyway or silently falling back to no client-side
validation -- a setuid-eligible binary with an independently-writable
signature file is a misconfiguration worth failing loudly on, not working
around.

## What's left to the builder

- The exact value-literal JSON grammar for `default`/`allowed` in a parameter
  object. Plain JSON scalars for the obvious cases (string/number/bool);
  `file`/`glob`/`regex`/`duration`/`time` have no native JSON primitive, so
  the builder should represent each as a JSON string in whatever textual
  form crush's own *lexer* already parses that literal from (e.g. `"1s"` for
  a duration, matching the same token crush's grammar already recognizes
  for a literal duration in ordinary script syntax) -- this reuses real,
  existing string-to-value parsing for each of those types individually,
  which does exist, unlike the general, non-evaluating value-*type*
  expression grammar addressed in "The signature file" above, which
  doesn't.
- Exact Rust type/field names for `ClosureType::Native` (or the fallback
  `NativeCommand` struct) and the new serialization helpers
  (`write_native_request`-equivalent) this needs in `src/lang/serialization/
  mod.rs`, following that module's own existing naming (`write_pup_command`,
  `serialize_writer_sync`) for consistency.
- Exact JSON parsing strategy for `.signature` (which crate; crush doesn't
  currently depend on a JSON library in `Cargo.toml` outside the `io/json.rs`
  builtin's own runtime codec, so the builder should check whether that's
  reusable here or a separate `serde`/`serde_json` dependency is warranted).
- Error reporting when a `.signature` file is malformed, a `.exec`/
  `.signature` pair is incomplete, or `.exec` isn't actually executable --
  should follow the same "warn once, command simply unavailable" pattern
  phase 1 established for a failing interpreted command file
  (`src/lang/modules.rs`'s own `warn_load_failure`).
- Exactly how `default` being "always a literal, never an expression" (unlike
  a closure's own `|$x = $(expr)|`, which can run arbitrary code to compute a
  default) should be explained in user-facing docs -- this is a deliberate,
  real capability difference from interpreted commands, not an oversight, but
  the design conversation this document was extracted from didn't settle the
  exact wording.
- Whether `fexecve` is available on every platform crush targets (confirmed
  on Linux; the builder should check macOS's own equivalent -- likely the
  `/proc/self/fd` trick isn't available there either, since macOS has no
  `/proc`, so a different TOCTOU-safe mechanism, e.g. `fhopen`-style APIs or
  accepting a narrower guarantee on that platform, may be needed).
- ~~The precise rlimit values applied to a setuid native command, and the
  precise fixed environment (which variables, which values)~~ -- moot: the
  actual implementation applies no caller-side environment/rlimit hardening
  at all, setuid-eligible or not (see the Security model section above for
  why). Settled, not still open.
