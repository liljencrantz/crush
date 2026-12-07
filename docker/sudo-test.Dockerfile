# A reusable image for running crush's test suite somewhere a real,
# resolvable non-root user exists and can sudo to itself passwordlessly --
# unlike this project's interactive dev sandbox, where the shell's own uid
# has no resolvable passwd/NSS entry at all (confirmed via `whoami` printing
# the bare uid and `dscl` failing with eServerError), so anything built on
# "who is the current user" -- sudo, and crush's own `do`/`$users.me` --
# can't work there no matter what crush's code does.
#
# Builds crush from this repo's own source as an unprivileged user ("tester")
# with NOPASSWD sudo rights, the same way a real deployment's checkout is
# owned and built by whoever cloned it, never by root. This is a different,
# general-purpose counterpart to
# docs/superpowers/plans/setuid-validation/Dockerfile, which exists only for
# that one plan's narrow alice/bob setuid-visibility check and bakes in its
# own entrypoint; this image has no fixed entrypoint beyond "run my command
# line as tester" and is meant to be rebuilt and reused across sessions.
#
# Build (run from the repo root, NOT this directory -- the build context has
# to be the whole repo so this can COPY the real source tree):
#   docker build -t crush-sudo-test -f docker/sudo-test.Dockerfile .
#
# Run the full test suite:
#   docker run --rm crush-sudo-test cargo test
#
# Run one golden test directly against the already-built debug binary:
#   docker run --rm crush-sudo-test ./target/debug/crush tests/users_do_pause_resume.crush
#
# Drop into an interactive shell as tester instead (bypasses the entrypoint,
# e.g. to debug a failure or run several commands without rebuilding):
#   docker run --rm -it --entrypoint su crush-sudo-test - tester
FROM rust:latest

# Matches README.md's own documented Ubuntu/Debian dependency list, plus sudo
# (so tester can actually invoke it) and procps (so a human debugging inside
# the container has `ps` available).
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential git curl pkg-config libssl-dev libdbus-1-dev libsystemd-dev \
        protobuf-compiler-grpc sudo procps \
    && rm -rf /var/lib/apt/lists/*

RUN useradd -m -s /bin/bash tester

# NOPASSWD so an unattended `docker run` (no tty, no stdin for a password
# prompt) can still exercise do/$users.me.do's real sudo path; !requiretty
# for the same reason, since `docker run` without -t allocates no tty.
RUN { \
        echo 'Defaults !requiretty'; \
        echo 'Defaults:tester !requiretty'; \
        echo 'tester ALL=(ALL) NOPASSWD: ALL'; \
    } >/etc/sudoers.d/tester-nopasswd \
    && chmod 440 /etc/sudoers.d/tester-nopasswd

WORKDIR /src
COPY . .
# /src was COPY'd in as root at image-build time (tester didn't exist as far
# as this layer is concerned). Hand the whole checkout to tester so the
# build below -- and anything run against this image later -- owns it the
# way a real checkout would.
RUN chown -R tester:tester /src

# Build as tester, not root, so target/ is owned by the same user later
# `docker run` invocations build and test as.
RUN su - tester -c "export PATH='$PATH' RUSTUP_HOME='$RUSTUP_HOME' CARGO_HOME='$CARGO_HOME'; cd /src && cargo build && cargo build --tests"

RUN chmod +x docker/sudo-test-entrypoint.sh
ENTRYPOINT ["docker/sudo-test-entrypoint.sh"]
CMD ["cargo", "test"]
