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

which checks for a Rust toolchain (bootstrapping one via rustup if it's missing
or too old), builds and installs the `crush` binary itself, and installs every
native-command crate in the workspace (e.g. `native-procs`, implementing
`$host.procs`) into crush's module directory -- the one-command path for a
normal, per-user install. A native command whose own metadata declares
`setuid = true` is still installed by this one run, per-user, just without the
setuid bit (so it works immediately, exactly like any other native command);
the script also prints an *optional* follow-up `sudo ...` command for anyone
who specifically wants that one command upgraded afterward to a system-wide,
setuid-root install (e.g. so `$host.procs` can see every user's processes, not
just your own). Run the whole script again under `sudo` to install every
native command, setuid or not, system-wide in one privileged pass instead
(building each one as yourself first, never as root).

For manual or more granular control -- installing just `crush` itself, or just
one native-command crate, or a system-wide/`sudo` install -- run the two steps
`scripts/install.sh` wraps directly:

    cd crush && cargo install --path .

and you should have a working binary to try out in `~/.cargo/bin`.
That directory should already be in your path, so just write `crush` to run
the shell.

`cargo install --path .` only builds/installs the `crush` binary itself -- for
a native command like `$host.procs` to work, also run
`scripts/install-native-command.sh --path native-procs --namespace host` (see
its own `--help` for the full flag set, including a system-wide/`sudo` install).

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

Have fun!
