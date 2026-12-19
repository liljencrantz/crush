# Extending Crush

Crush has three genuinely different ways to add a command, and you can mix all
three under one namespace. This document covers all of them together: what each
one looks like, where its files live, in what order they get wired up at startup,
and — the question that actually matters when you're deciding — when each one is
the right tool.

The three ways:

1. **A Rust builtin**, compiled directly into the `crush` binary itself.
2. **A native external command**, a separate compiled binary that `crush`
   discovers at runtime and talks to over its own wire protocol.
3. **A module written in the Crush language itself**, a `*.crush` file that
   `crush` discovers and loads lazily.

## Lazy namespaces, the mechanism all three share

Every namespace in Crush — `$fs`, `$host`, a module directory, all of it — is
backed by the same lazy-loading machinery (`crush-lang/src/state/scope.rs`), not
just module directories specifically. A namespace's *name* is known and reachable
(from `help`, from tab completion) the instant Crush starts, because the whole
namespace tree is described up front as a compile-time lookup table — a `phf::Map`
for a Rust builtin's `declare()` function, or a directory listing for a module root.
What's deferred is the *work* of actually constructing each entry's value: looking
up one specific command (`$fs.stat`) materializes only that one entry, not every
sibling in `$fs` alongside it. Something that genuinely needs the whole namespace
at once (`help $fs`, tab-completing `$fs.<TAB>`) pays for constructing every entry,
but a normal call never pays for more than the one command it actually uses.

This is why adding a hundred commands to a module or a builtin namespace costs
nothing at startup for a session that only ever calls one of them — and why you
don't need to think about "lazy loading" as something you opt into per-command; it's
the default behavior of every namespace, for all three extension mechanisms below.

## 1. Rust builtins

A Rust builtin is a command compiled directly into the `crush` binary. This is
where almost everything you interact with day to day lives: `$fs`, `$stream`,
`$host`, `$sockets`, and so on, each one a module under `src/builtins/`.

### File layout

- A small module is one file: `src/builtins/<name>.rs`.
- A larger module is a directory: `src/builtins/<name>/mod.rs`, plus whatever other
  files it needs (`src/builtins/fs/`, `src/builtins/control/`).

Each module exposes one function, `pub fn declare(root: &Scope) -> CrushResult<()>`,
which registers that module's commands into the scope it's given.
`src/builtins/mod.rs::declare()` calls every module's own `declare()` once, at
startup, to build the root scope.

### The shape of one command

The `#[signature(...)]` macro, from this project's own `signature` crate, generates
a command's argument parser, help text, and tab-completion metadata from a plain
Rust struct. The full pattern (see `src/builtins/sockets.rs` for a real, small
example):

```rust
#[signature(
    sockets.tcp,
    can_block = true,
    short = "List open TCP sockets.",
    output = Known(ValueType::table_input_stream(TCP_OUTPUT_TYPE.as_ref())),
)]
struct TCP {}

fn tcp(mut context: CommandContext) -> CrushResult<()> {
    let _ = TCP::parse(context.remove_arguments(), &context.global_state.printer())?;
    let output = context.initialize_output(TCP_OUTPUT_TYPE.as_ref())?;
    // ... read sockets, output.send(...) each row ...
    Ok(())
}

static SOCKETS_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "tcp" => Entry::Value(|| Ok(Value::Command(TCP::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace("sockets", "List opened sockets.", None, &SOCKETS_COMMANDS)?;
    Ok(())
}
```

Adding one new command to an *existing* module is just: write the struct and
function, and add one line to that module's own `phf_map!`. Adding a whole new
module needs one more line in `src/builtins/mod.rs`: a `mod <name>;` and a
`<name>::declare(root)?;` call.

### When this is the right choice

The default, for most things. Choose a Rust builtin when the command needs deep
integration with Crush's own types and streams, needs to be fast, or should simply
ship as part of the binary with no install step. The cost is iteration speed: any
change needs a full `crush` rebuild, and the command is permanently part of the
binary's own dependency footprint — not a good fit for something that needs a heavy
or unusual dependency most users will never touch.

## 2. Native external commands

A native command is a separate, independently compiled binary that `crush`
discovers on disk and talks to over its own wire protocol — not a Rust builtin, and
not a generic "run any external program" mechanism either. It exists specifically
for one purpose: giving a command that genuinely needs to run **setuid** (as root,
regardless of who invoked it) the smallest possible attack surface, by linking only
a minimal, purpose-built runtime (`crush-restricted-lang`) instead of the full
`crush-lang`. As that crate's own `Cargo.toml` puts it: *"not every native command
needs this: one that doesn't run setuid is free to use the full crush-lang runtime
instead."* If you don't need setuid, write a Rust builtin, or an ordinary external
program invoked the normal way — this tier is for the specific, narrower case.

### How discovery works

A native command is a matched pair of files, `<name>.exec` (the compiled binary)
and `<name>.signature` (its argument schema, generated by the crate's own `build.rs`
at compile time — never checked into git), sitting in the exact same directory tree
Crush-language modules use (see below): under `/etc/crush/modules/<namespace>/` or
`$XDG_CONFIG_HOME/crush/modules/<namespace>/` (`~/.config/crush/modules/<namespace>/`
if that variable isn't set). A directory full of `.exec`/`.signature` pairs becomes
commands in that namespace the same way a directory of `.crush` files does.

If `<name>.exec` has the setuid bit set, Crush refuses to load it at all unless
`<name>.signature` is root-owned and not group/world-writable — otherwise an
unprivileged user could rewrite a setuid binary's own argument schema client-side.

### Getting one installed

`scripts/install.sh` finds every workspace crate declaring a
`[package.metadata.native-command]` table (`namespace`, and optionally `setuid`) in
its own `Cargo.toml`, builds it, and copies the resulting `.exec`/`.signature` pair
into the system-wide module directory (`/etc/crush/modules/<ns>`), root-owned, via
`sudo` — setuid-root if the crate declares `setuid = true`. `--system <crate>
--namespace <ns>` (run as root) does that for one crate; `--install <crate>
--namespace <ns>` instead installs it per-user, never setuid, which is for your own
extra extensions and for development (a per-user copy of a command shadows a
system-wide one of the same name). See this project's own `CLAUDE.md` for the full
flag set.

### When this is the right choice

Only when the command genuinely needs to run as root regardless of who invokes it.
`native-threads` (`native-threads/`) is the smallest real, installable example in
this repository — a complete native-command crate is still a few hundred lines,
its own `Cargo.toml`, and an install step, so this is a meaningfully heavier tier
than either of the other two. Don't reach for it just because a command needs an
unusual dependency; that's still better served by a Rust builtin (if the dependency
is worth shipping in the main binary) or an ordinary external program run via `cmd`.

## 3. Modules written in the Crush language

The lightest-weight extension mechanism: drop a `*.crush` file in a module
directory, and it becomes a command — no compile step, no install step, no
restart. See `docs/config.md`'s own "Modules" section for the full, authoritative
description of the file format, the one-bare-closure-per-file rule, and the
collision/precedence rules; the short version:

```shell script
# ~/.config/crush/modules/greeter/hello.crush
{|$name| echo $("Hello, {}!".format $name)}
```

```shell script
crush# $global.greeter.hello "world"
Hello, world!
```

A directory becomes a namespace; each file inside it becomes exactly one command,
named after the file, whose entire content must be a single bare closure
definition and nothing else.

Don't confuse this with the `source` builtin (`cmd $file | source`, or
`source path/to/file.crush`): `source` *runs* a file's statements immediately, in
the calling scope, the way a shell's `.`/`source` does — it's an imperative action,
not a way to define a reusable, lazily-loaded command. A module file is never run
the normal way at all; its loader parses it once and extracts the closure
definition directly, the first time the command is actually called.

### When this is the right choice

Anything you'd otherwise put in your own `~/.config/crush/config.crush`, but want
reusable, lazily loaded, and shareable as a file rather than redefined at the top of
every session. It's confined to what the Crush language and its already-declared
commands can already do — there's no way to reach new system calls or external
dependencies this way, so a module command can only ever be as capable as an
interactive script you could type yourself.

## Mixing all three under one namespace

This isn't hypothetical: Crush's own module-discovery code (`crush-lang/src/
modules.rs`) is written specifically to let a discovered module namespace **merge**
with an existing builtin namespace of the same name, child by child, rather than
one simply losing to the other wholesale. Concretely, nothing stops `$host` from
carrying Rust-builtin commands, a `.crush` module command, and a native command's
`.exec`/`.signature` pair all at once, all reachable under the same `$host.*` path —
as long as none of their individual names collide. Where a name *does* collide, the
builtin always wins; the colliding module or native command is simply unreachable
under that name, and Crush logs a warning the first time it notices.

## Loading order

At startup, every Rust builtin's `declare()` runs first (`src/builtins/mod.rs`'s own
fixed, explicit list), filling the root scope completely. Module discovery — which
covers both `.crush` files and native `.exec`/`.signature` pairs, since they share
the same directory-walking code — runs last, immediately before the root scope is
made read-only. This ordering is exactly why the collision rule above is simple: by
the time a module or native command is discovered, every builtin it might collide
with is already in place, so discovery just checks what's already there before
deciding whether to add, merge, or warn-and-skip.

## Picking one

| | Rust builtin | Native command | Crush-language module |
|---|---|---|---|
| Needs a `crush` rebuild? | Yes | No | No |
| Needs a separate install step? | No | Yes | No |
| Can run setuid? | No | Yes | No |
| New dependency weight | Ships in the main binary | Isolated to its own crate | None — confined to the language itself |
| Typical size | A struct + a function | A whole crate | A few lines in one file |

If you're not sure: start with a Crush-language module (cheapest to write, nothing
to install) if the logic is pure Crush; reach for a Rust builtin once you need real
integration with Crush's own types, streams, or performance; reach for a native
command only once you've confirmed you specifically need the setuid tier, not just
"a separate process" (an ordinary external program via `cmd` covers that case far
more cheaply).
