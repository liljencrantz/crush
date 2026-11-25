# Builds crush + native-procs from this repo's own source, then (via
# run-validation.sh, the container's entrypoint) demonstrates two things about
# scripts/install.sh end to end, against the real script, not just by reading
# it:
#
#   1. Setuid actually matters: an unprivileged user ("alice") running
#      $host.procs should NOT be able to see another unprivileged user's
#      ("bob"'s) process without the setuid bit, and SHOULD see it with it.
#   2. The build-privilege fix actually holds: a malicious rustc-wrapper
#      named by a project-local .cargo/config.toml, planted in the source
#      tree scripts/install.sh --setuid-upgrade builds from, fires only as
#      the unprivileged build user -- never as root -- even though
#      --setuid-upgrade itself runs as root throughout.
#
# See docs/superpowers/plans/native-command-setuid-validation-report.md for the
# full writeup of why a container needs extra configuration at all to make
# finding 1 meaningful (short version: a container's own /proc defaults to
# fully visible across users unless explicitly remounted with hidepid, which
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
# util-linux for a modern `mount` that understands hidepid=invisible, sudo so
# alice can actually invoke scripts/install.sh --setuid-upgrade the real way).
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential git curl pkg-config libssl-dev libdbus-1-dev libsystemd-dev \
        protobuf-compiler-grpc procps util-linux sudo \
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
