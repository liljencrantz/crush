# Builds crush + native-procs from this repo's own source, then (via
# run-validation.sh, the container's entrypoint) demonstrates the real,
# end-to-end effect of installing procs.exec setuid-root with
# scripts/install-native-command.sh --setuid: an unprivileged user ("alice")
# running $host.procs should NOT be able to see another unprivileged user's
# ("bob"'s) process without the setuid bit, and SHOULD see it with it.
#
# See docs/superpowers/plans/native-command-setuid-validation-report.md for the
# full writeup of why a container needs extra configuration at all to make this
# a meaningful test (short version: a container's own /proc defaults to fully
# visible across users unless explicitly remounted with hidepid, which
# run-validation.sh does itself at container start).
#
# Build (run from the repo root, NOT this directory -- the build context has to
# be the whole repo so this can COPY the real source tree):
#   docker build -t crush-setuid-validation \
#       -f docs/superpowers/plans/setuid-validation/Dockerfile .
#
# Run (needs --cap-add SYS_ADMIN *and* --cap-add SYS_PTRACE -- see
# run-validation.sh's own header comment for exactly why both are required,
# including a real finding from this validation's own first, failing attempt):
#   docker run --rm --cap-add SYS_ADMIN --cap-add SYS_PTRACE crush-setuid-validation

FROM rust:latest

# Matches README.md's own documented Ubuntu/Debian dependency list exactly,
# plus a handful of tools run-validation.sh itself needs (procps for `ps`,
# util-linux for a modern `mount` that understands hidepid=invisible).
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential git curl pkg-config libssl-dev libdbus-1-dev libsystemd-dev \
        protobuf-compiler-grpc procps util-linux \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src
COPY . .

# The real binaries this validation exercises -- built from this exact worktree's
# source, not pre-built/copied in from the host, so the container proves
# something about this code, not about whatever happened to already exist on
# the host machine.
RUN cargo build --release
RUN cargo build --release --manifest-path native-procs/Cargo.toml

RUN chmod +x docs/superpowers/plans/setuid-validation/run-validation.sh

ENTRYPOINT ["docs/superpowers/plans/setuid-validation/run-validation.sh"]
