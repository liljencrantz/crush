# Native command helpers: dynamic output and custom completion

## Intent

Builtin commands can compute their output type from how they were called
(`dynamic_output`, a `DynamicOutputFn`) and can offer their own tab completions
(`CommandCompletionFn`, `Parameter.complete`). Native commands can't: both are Rust
function pointers on `CrushCommand`, and a `.signature` file can't express code. The
native commands design (`2026-11-22-native-commands-design.md`) listed both as
non-goals for its first phase. This design adds them.

The point is to keep shrinking crush's own dependency list by moving commands that
wrap an otherwise unused library out into native commands, the same way
`$systemd.journal` and `$host.battery` were moved. The first target is `$dns.query`:
it uses dynamic output (its columns depend on `record_type`), and together with
`$dns.query_reverse` it is the only user of `trust-dns-client`.

The logic behind both features lives in a **helper**: a separate, never-setuid
binary next to the native command. Crush talks to it over the pup protocol and keeps
it running, so many requests cost one process start.

## Goals

- A native command can declare a helper that answers two kinds of request: "what is
  the output type of this invocation?" and "what are the completions here?".
- The helper protocol reuses pup: the live version handshake, pup values, and the
  native `ok`/`error` response envelope. No new proto messages.
- Requests carry IDs and replies may come back in any order, so crush can have many
  requests outstanding against one helper.
- A helper process is started lazily and reused across requests.
- `$dns.query` and `$dns.query_reverse` become native commands in a `native-dns`
  crate, and crush drops `trust-dns-client`, with `$dns.query`'s dynamic output
  (including its check-time error on an unknown record type) working as before.

## Non-goals

- Validating concurrently. The validator stays sequential for now; the helper client
  and protocol are built so that a later concurrent validator needs no protocol
  change (see "Validation").
- Declarative output rules in the `.signature` (see "Approaches"). They could be
  added later as a shortcut for simple cases.
- Moving `$dns.nameserver`, `$dns.search_paths` or `$dns.domain`. They only read
  `resolv.conf` (the `resolv-conf` crate) and don't use the DNS library.

## Anti-goals

- A setuid binary must never run just to check a script, highlight a line or
  complete a word. That's why the logic lives in a separate helper rather than in
  the command's own `.exec`.
- A slow, hung or broken helper must never make typing lag, make Tab hang, or fail a
  script check. Helper trouble degrades to today's static behaviour.

## Approaches

1. **A helper binary (chosen).** One optional, never-setuid helper per crate,
   serving all of the crate's commands, kept running by crush. Covers any logic,
   including completions that need to look things up, in any language. Costs a
   protocol, process management and timeouts.
2. **Declarative rules in the `.signature`**, e.g. "the output depends on
   `record_type`: `MX` -> these columns". No process at all, and covers
   `$dns.query` exactly, but can only map argument values to fixed answers and can't
   do dynamic completion.

The project owner picked the helper, and decided that it is a separate binary (so it
never needs to be setuid), that it speaks pup, and that requests carry IDs with
replies allowed out of order.

## Design

### Declaring a helper

Three new, optional, command-level keys in a `.signature`:

```json
"helper": "dns.helper",
"dynamic_output": true,
"custom_completion": true
```

- `helper` names a file in the same directory as the `.signature`. A plain file
  name, no path separators.
- `dynamic_output: true` asks the helper for this command's output type. The
  signature's static `output` stays in place: it's what `help` and the docs show,
  and what crush falls back to whenever the helper can't answer.
- `custom_completion: true` asks the helper for completions of this command's
  arguments.
- Either flag without `helper`, or `helper` with neither flag, is a signature error,
  reported the same way any other malformed signature is.

Several commands can name the same helper file. Crush keys helper processes by the
helper file's canonical path, so commands sharing a file share one process.

### Protocol

The helper is started with no arguments; stdin/stdout carry the protocol and stderr
is passed through to crush's own stderr, like a native command's.

1. **Handshake.** Crush runs `negotiate_as_initiator`, the helper
   `negotiate_as_responder`, exactly as for a native command (including the
   `FormatHeader` naming `NONE`).
2. **Requests.** Crush writes requests to the helper's stdin, each one pup value
   written with `serialize_writer_sync`. It doesn't wait for a reply before sending
   the next one.
3. **Replies.** The helper writes each reply to stdout as consecutive frames, in this
   order:
   - the request's `id`, as a pup integer value (`serialize_writer_sync`);
   - a `NativeCommandResponse` outcome frame (`write_native_response`): `ok`, or
     `error` with a code and message;
   - only after `ok`: the reply value, written with `serialize_writer_sync`
     (`StreamHeader{value}` then one `SerializedValue`). Not the one-row
     `TableStreamFrame` shape `serialize_native_response_value` uses for a native
     command's response.

   `Log` frames are not part of a reply; one where a reply is expected is a protocol
   error (see "Failure"). A helper that needs to report something does it with an
   `error` reply. Replies may come in any order. A helper that answers from several
   threads must write each reply's frames without interleaving another reply's
   inside them. (Crush's existing readers take ownership of their source, so the
   client needs a reader that reads repeated replies from one borrowed source.)
   *(Builder check: the exact frame sequence and "no `Log` frames" are the
   designer's call.)*
4. **Shutdown.** Crush closes the helper's stdin. The helper exits when it reads end
   of file. Crush waits briefly for it, then kills it.

No reply value is ever a stream.

#### Requests

Every request is a struct with:

- `id`: integer, chosen by crush, unique within one helper process's lifetime.
- `kind`: `"output"` or `"complete"`.
- `command`: the command's name, e.g. `"query"`, so one helper can serve several.
- `arguments`: a list of argument structs, as typed in the invocation (see below).

An `output` request also has:

- `input`: the pipe input, a struct `{known, type}` where `known` is `"none"`
  (nothing is piped in; first stage of a job), `"unknown"`, or `"type"` (and `type`
  holds the `type` value).
- `receiver`: an argument struct for a method call's receiver, or `$empty` when the
  invocation isn't a method call.

A `complete` request also has:

- `parameter`: the name of the parameter whose value is being completed, or `$empty`
  when crush can't tell (e.g. a positional argument it can't map).
- `prefix`: the partial word being completed, as a string.

An **argument struct** is `{name, known, value, type}`, mirroring
`ValidationArgument`/`ArgumentValue`:

- `name`: the argument's name for a named argument, `$empty` for a positional one.
- `known`: `"value"` (the value is known: `value` holds it), `"type"` (only the type
  is known: `type` holds it), or `"unknown"`.
- Fields not covered by `known` are `$empty`.

Only plain data is ever sent as a known value: scalars, and lists, dicts, structs
and tables made only of plain data, plus `type` values. Anything else that crush
knows, such as a closure, command, scope or stream, is sent as `known: "type"`, so a
helper never receives code or a piece of the user's environment, and requests stay
small. *(Designer's call.)*

#### Replies

- **`output`:** `ok` with a `type` value means "the output is this type". `ok` with
  `$empty` means "can't tell; use the static output". `error` means the invocation is
  wrong, and becomes a validation error at that invocation, exactly like a builtin's
  `dynamic_output` returning `Err` (this is how `$dns.query` rejects
  `record_type=BOGUS` when a script is checked).
- **`complete`:** `ok` with a list of `{value, description}` structs means "these
  are the candidate values for this parameter". `value` is the candidate as a crush
  value (e.g. the string `"MX"`), not as text to insert; `description` is a string or
  `$empty`. Crush filters them by `prefix` and turns them into completions itself,
  the same way it already does for a parameter's `allowed` values
  (`complete_argument_values` in `crush-lang/src/completion/mod.rs`, extended as
  needed): crush does the quoting, escaping and trailing space, so a helper never
  deals with crush syntax. Helper candidates replace the `allowed`-value and file
  name candidates for that word; named-argument names (`record_type=`) are still
  offered alongside them. `ok` with `$empty` means "no opinion; complete normally".
  An `error` reply is treated like `$empty`. *(Designer's call.)*

### Security

- Crush refuses to run a helper with the setuid or setgid bit set, and refuses a
  helper whose file is group- or world-writable.
- If the command's `.exec` is setuid, the helper file must also be root-owned and not
  group/world writable, the same rule the `.signature` already follows (see
  `load_native_command_file` in `crush-lang/src/modules.rs`).
- The helper runs as the user, with no resource-limit hardening of its own. It is
  exec'd with the same TOCTOU-safe exec path native commands use
  (`crush-lang/src/command/native_exec.rs`).
- Because a helper is never setuid, it may be built on the full `crush-lang`, even
  for a command whose `.exec` uses `crush-restricted-lang`.

### The helper client in crush

A `HelperClient` per running helper process, shared behind an `Arc`:

- `send(request) -> PendingReply`: assigns the ID, writes the request, and returns a
  handle without waiting.
- `PendingReply::wait(timeout)`: blocks until that ID's reply arrives or the timeout
  passes. `PendingReply::try_get()`: returns the reply if it has already arrived,
  without blocking (used by highlighting).
- A reader thread owns the helper's stdout, decodes id+envelope pairs, and hands each
  reply to the matching pending handle. A reply whose ID nobody is waiting for any
  more is dropped.
- **Timeouts:** about 2 seconds for an `output` request made by validation, about
  0.5 seconds for a `complete` request. A timed-out request is abandoned, not fatal:
  the caller falls back, and a late reply is dropped by ID.
- **Failure:** if the helper exits, writes something malformed, or 3 requests in a row
  time out, crush kills it, fails every pending request (callers fall back), and
  warns once. The next request needing that helper starts a fresh one, but a helper
  that has been killed twice is not started again for the rest of that validation
  pass, or of that interactive session for session helpers: its commands just use
  static behaviour, so a helper that always hangs can't keep adding delay.
  *(Designer's call.)*

### Who starts helpers, and how long they live

There are four callers.

**Validation.** Every `validate()` call (`crush-lang/src/validate/mod.rs`) already
builds a per-pass `ValidationContext`; the pass's helper clients live there. A helper
needed during the pass is taken from the interactive session's running helpers (see
"Highlighting") if there is one, and otherwise started on first need and kept until
that `validate()` returns, then shut down. A non-interactive script run therefore
starts each helper at most once per validation pass. The dynamic output call happens
in `checks::compute_pipe_inputs`, which today has no access to the
`ValidationContext`; threading it (or just the helper clients) down to there is part
of this work. Within one pipeline, each stage's output request has to finish before
the next stage's input is known, so these calls stay sequential: the validator sends
and immediately waits. Independent jobs, closures and arguments could be checked
concurrently later; the ID-based client is what makes that possible without changing
the protocol.

**A closure's return type.** `job_output_type_in_scope` (called from
`crush-lang/src/command/closure.rs`'s `return_type_of`) also reaches dynamic output
calls, and not only during validation: it runs every time a closure or block value is
built, including every block evaluated at runtime and closures rebuilt from pup data
(which also happens inside the `do`/sudo `--pup` child, running as another user).
Inside a validation pass it uses that pass's helpers. Outside one it uses the
interactive session's helper if one is already running, and otherwise uses the static
output; it never starts a helper. Starting one there would cost a process per loop
iteration, and could start a helper as root inside `do`. *(Designer's call, changed
after the builder check from "start a helper for that one request".)*

**Highlighting** (`crush-lang/src/util/highlight.rs`). In the interactive shell,
helpers belong to the session:

- As soon as the line being typed names a native command whose signature declares a
  helper, crush starts that helper in the background, without waiting for it.
- On every keystroke, highlighting sends an `output` request for each such invocation
  in the current text, and returns immediately. It colours using the latest reply
  received for exactly that invocation's current text, if there is one, and the static
  output otherwise. An `error` reply colours the invocation as an error, the same as a
  builtin's `dynamic_output` returning `Err` does today.
- A reply for text that has since changed is dropped.
- When a reply arrives, crush asks the line editor (reedline) to redraw, so the
  colouring updates without another keystroke. If that turns out not to be cleanly
  possible, the reply takes effect at the next keystroke instead.
- Session helpers are kept until the shell exits.

**Completion** (`crush-lang/src/completion/mod.rs`). Uses the session's helper for
the command, starting it if needed, and waits up to the completion timeout for the
reply. Static completion (`allowed` values, `dirs_only`, file names, named-argument
names) works as before when the command has no helper, the helper says `$empty`, or
anything goes wrong.

### Wiring into the command types

`DynamicOutputFn` and `CommandCompletionFn` are bare function pointers, which can't
carry a helper path or a client. The command trait gains a way for a command to
compute its dynamic output and its completions given a context (the pass's or the
session's helper clients), with a default that calls the existing function pointers,
so the ~25 builtin `dynamic_output` functions don't change. `NativeCommand`
(`crush-lang/src/command/native.rs`) implements it by sending a request to its
helper. Exactly how to shape this is left to the builder.

### Writing a helper

`crush-lang` gains a small helper-side API for Rust helpers: run the handshake, then
loop reading requests and writing replies, with typed accessors for the request
fields and a way to reply from any thread. The protocol section above is the full
contract, so helpers in other languages are possible.

### Several commands in one crate

Today a native crate holds exactly one command, named after the crate
(`scripts/install.sh`'s `command_name_of`), with `<name>.signature` in the crate
root. `[package.metadata.native-command]` gains an optional `commands` array listing
the command names the crate provides. Each named command has its own
`<name>.signature` in the crate root and its own binary, produced by the crate as a
`[[bin]]` target named `<package>-<command>` (e.g. `native-dns-query`). The crate's
helper, if it has one, is a `[[bin]]` target named `<package>-helper` (e.g.
`native-dns-helper`). The package prefix keeps binary names unique in the workspace's
shared target directory, where a bare `query` or `helper` from two crates would
collide. Every signature in the crate that declares a helper must name the same file,
and `install.sh` installs the helper binary under that name.
`install.sh` installs every listed command plus the helper into the namespace's
module directory. Without `commands`, a crate behaves exactly as today (and a
single-command crate can still have a helper the same way).

### `native-dns`

- New workspace crate `native-dns`, namespace `dns`, `commands = ["query",
  "query_reverse"]`, plus a `dns.helper` helper. Not setuid.
- `query` and `query_reverse` move out of `src/builtins/dns.rs` with their behaviour
  unchanged, including CNAME following, the hop limit, TCP/UDP, the nameserver
  default from `/etc/resolv.conf`, and timeouts. They're built on the full
  `crush-lang` (their rows are plain scalars, but `query`'s output types and error
  handling are simplest there).
- `query.signature` declares an unknown static `output`, plus `helper`,
  `dynamic_output: true`. The helper answers the `A`-record columns itself when
  `record_type` is absent; whenever it can't answer (a record type the check can't
  see, or no helper) the output stays unknown, as the builtin's did, so a valid
  script never fails its check.
- `dns.helper` answers `output` requests for `query` with the same logic as today's
  `query_dynamic_output`: record type from the named `record_type` argument or the
  second positional argument; unknown if it isn't resolved; `A` if absent; an error
  naming the valid record types for anything else. `query_reverse` declares no
  dynamic output.
- `$dns.nameserver`, `$dns.search_paths` and `$dns.domain` stay builtins, so the
  `dns` namespace remains a builtin namespace that the native commands are merged
  into (like `host`).
- crush drops the `trust-dns-client` dependency. `resolv-conf` stays (used by both).
- `tests/system.rs` builds `native-dns` and registers its commands and helper in the
  test-only XDG module directory, like the other native commands, and
  `tests/dns_query.crush` and the other DNS tests run against them, using the
  existing `dns-service` fixture.
- `docs/builtins.html` is regenerated.

### Testing

- Golden tests showing the dynamic output works end to end through a helper:
  `$dns.query ... MX` has the MX columns when checked, and `record_type=BOGUS` fails
  the check, before anything runs.
- Failure behaviour, with a test-only helper (in the spirit of `native-fault`): a
  helper that crashes, one that never answers, one that answers out of order, one
  that writes garbage. Each must fall back to static behaviour without failing the
  script check, and out-of-order replies must reach the right requests.
- Unit tests for the request/reply encoding and the client's ID matching.
- Completion: a golden or unit test that a helper's candidates are offered.
- Highlighting: unit-level tests of the "latest reply for this exact text" logic; the
  redraw itself may only be checkable by hand.

## Left to the builder

- The exact trait/API shape for passing helper context into dynamic output and
  completion, and how the validator threads it to `compute_pipe_inputs`.
- How to trigger a reedline redraw when a reply arrives.
- The exact timeout values and the consecutive-timeout limit, within the spirit of
  "typing and Tab never visibly lag".
- How the session's helper registry is reached from highlighting, completion and
  validation in the interactive shell.
- The helper-side API's exact shape.
