# The image behind CLAUDE.md's "Testing Linux-only code from a non-Linux dev
# machine" recipe: rust:latest plus crush's Linux build dependencies, plus one
# extra layer adding a real, non-root user ("builder") that has an entry in
# /etc/passwd and passwordless sudo. Builds and tests run as that user, not root.
#
# Running as root on a bare rust:latest made ~48 tests fail for reasons that
# have nothing to do with crush: there's no sudo for `do`, scripts/install.sh
# refuses to run `cargo build` as root, and native_hardening's
# unprivileged-path test assumes it isn't root. A user
# with no passwd entry (e.g. `docker run --user 501`) wouldn't help either:
# anything asking "who is the current user" (crush's `$users.me`, `whoami`)
# fails without one.
#
# Unlike docker/sudo-test.Dockerfile, this image contains no source: the repo
# is bind-mounted at /work at run time, so it never needs rebuilding when the
# code changes. builder's uid/gid default to the host's (pass them as build
# args) so that files cargo writes into the bind-mounted checkout (e.g.
# Cargo.lock) stay owned by you on the host.
#
# Build (from the repo root):
#   docker build -t crush-linux-test -f docker/linux-test.Dockerfile \
#       --build-arg UID=$(id -u) --build-arg GID=$(id -g) docker
#
# Run (build artifacts go to /target inside the container, never the host's
# target/ -- see CLAUDE.md for why):
#   docker run --rm -v "$(pwd)":/work crush-linux-test bash -c 'cargo build && cargo test'
FROM rust:latest

# README.md's Debian dependency list, plus sudo (crush's `do` runs closures
# through it) and procps (`ps`, for debugging).
RUN apt-get update && apt-get install -y --no-install-recommends \
        protobuf-compiler libssl-dev libdbus-1-dev libsystemd-dev pkg-config sudo procps \
    && rm -rf /var/lib/apt/lists/*

# The non-root user. The gid may already belong to a Debian group (macOS's
# default gid 20 is Debian's "dialout"), so reuse an existing group with that
# gid rather than failing to create a duplicate. $CARGO_HOME and $RUSTUP_HOME
# are already world-writable in rust:latest, so builder can fetch crates.
ARG UID=1000
ARG GID=1000
RUN getent group "$GID" >/dev/null || groupadd -g "$GID" builder \
    && useradd -m -s /bin/bash -u "$UID" -g "$GID" builder \
    && mkdir /target && chown "$UID:$GID" /target

# Passwordless sudo, so the `do`/`$users.me.do` tests can use sudo's real code
# path unattended (no tty, no password prompt), as in sudo-test.Dockerfile.
RUN { \
        echo 'Defaults !requiretty'; \
        echo 'builder ALL=(ALL) NOPASSWD: ALL'; \
    } >/etc/sudoers.d/builder-nopasswd \
    && chmod 440 /etc/sudoers.d/builder-nopasswd

USER builder
ENV CARGO_TARGET_DIR=/target
WORKDIR /work
