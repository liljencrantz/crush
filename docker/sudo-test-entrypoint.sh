#!/bin/sh
# Entrypoint for sudo-test.Dockerfile (see that file's own header comment for
# the full rationale). Runs its command line as the unprivileged "tester"
# user, inside a login shell, so cargo/rustc/crush's own test binary all see
# the same PATH/RUSTUP_HOME/CARGO_HOME the rust:latest image sets via Docker
# ENV -- a plain `su - tester` login shell discards those otherwise.
#
# Limitation: the command is rejoined with spaces and handed to `su -c` as a
# single shell string, so an argument that itself contains a space or shell
# metacharacter won't round-trip correctly. Fine for the simple `cargo test
# ...`/`./target/debug/crush <script>` invocations this image exists for;
# anything fussier should exec into the container with `docker run -it
# <image> bash` instead and drive it interactively as root or tester.
set -eu

CARGO_PATH="$PATH"
CARGO_RUSTUP_HOME="$RUSTUP_HOME"
CARGO_CARGO_HOME="$CARGO_HOME"

exec su - tester -c "export PATH='$CARGO_PATH' RUSTUP_HOME='$CARGO_RUSTUP_HOME' CARGO_HOME='$CARGO_CARGO_HOME'; cd /src && $*"
