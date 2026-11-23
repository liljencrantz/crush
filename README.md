# Crush

Crush is an attempt to make a traditional command line shell that is also a
modern programming language. It has the features one would expect from a modern
programming language like a type system, closures and lexical scoping, but with
a syntax geared toward both batch and interactive shell usage.

- [The overview](docs/overview.md) is a narrative tour of the features of Crush.
- [The language reference](docs/language_reference.md) documents the syntax and
  core language features (error handling, background jobs, warnings, pattern
  matching, and more) in depth.
- [The configuration documentation](docs/config.md) describes how to configure Crush.
- [The builtin reference](https://liljencrantz.github.io/crush/builtins.html) is a
  searchable page documenting every builtin command and namespace, generated directly
  from the running binary. (Rendered from [`docs/builtins.html`](docs/builtins.html),
  which GitHub shows as raw source rather than rendering.)

## Building and installing Crush

### OS X dependencies

* Install [Brew](https://brew.sh/).
* Install openssl `brew install openssl`
* Install protobuf `brew install protobuf`
* Install git `xcode-select --install`

### Ubuntu dependencies

* Update apt index `sudo apt update`
* Install dependencies `sudo apt install build-essential git curl pkg-config libssl-dev libdbus-1-dev libsystemd-dev protobuf-compiler-grpc`

### Install Rust

Install Rust

    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

The installer adds `~/.cargo/bin` to your path in new shells. To use it in the
shell you installed it from, run

    . "$HOME/.cargo/env"

### Compile and install crush

clone this repository,

    git clone https://github.com/liljencrantz/crush.git

and run

    cd crush && scripts/install.sh

run as yourself, not root/sudo -- which checks for a Rust toolchain
(bootstrapping one via rustup if it's missing or too old), builds and
installs the `crush` binary itself, and builds and installs every
native-command crate in the workspace (e.g. `native-procs`, implementing
`$host.procs`) into crush's per-user module directory. A native command
whose own metadata declares `setuid = true` is first installed per-user,
without the setuid bit, so it works immediately even if the next step fails
or is declined -- then the script shells out to `sudo` itself (prompting for
your password if needed) to also install that one command system-wide,
setuid-root (e.g. so `$host.procs` can see every user's processes, not just
your own), all in this one run.

For manual or more granular control -- installing just `crush` itself, or
just one native-command crate -- run the steps `scripts/install.sh` wraps
directly:

    cd crush && cargo install --path .

and you should have a working binary to try out in `~/.cargo/bin`.
That directory should already be in your path, so just write `crush` to run
the shell.

`cargo install --path .` only builds/installs the `crush` binary itself -- for
a native command like `$host.procs` to work, also run
`scripts/install.sh --install native-procs --namespace host` (see its own
`--help` for the full flag set, including `--setuid-upgrade` for a
system-wide, setuid-root install).

### Overriding the system config directory

Crush looks for a system-wide config file (`config.crush`) and a system-wide
modules directory (see `docs/config.md`) under `/etc` by default. A packager
building for a different prefix can override this at build time by setting the
`CRUSH_SYSCONFDIR` environment variable, the same way `./configure --sysconfdir=...`
would for an autoconf-based project:

    CRUSH_SYSCONFDIR=/usr/local/etc cargo install --path .

This is baked into the resulting binary at compile time, not read from the
environment at runtime -- rebuilding (even just `touch build.rs && cargo build`) is
required to pick up a changed value.

On macOS, `/etc` is itself a symlink to `/private/etc` -- and crush's own
exec-time safety check for a setuid native command (`ancestors_are_setuid_safe`
in `crush-lang/src/command/native_exec.rs`) refuses a symlinked ancestor
directory outright, by design. That means a `--setuid-upgrade` install under
the *default* `/etc/crush` can never actually be honored there: the installed
file would look correct (right owner, right mode) but crush will always treat
it as ineligible and fall back to a non-privileged copy instead. To actually
get a working setuid native command on macOS, rebuild crush with a
`CRUSH_SYSCONFDIR` that isn't under a symlink (e.g. `/usr/local/etc`) and point
`--setuid-upgrade`'s `--root` at the matching path (`/usr/local/etc/crush`).
`scripts/install.sh` detects and refuses the `/etc/crush` case rather than
reporting a false success.

Have fun!
