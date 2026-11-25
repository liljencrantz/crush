#!/bin/sh
# Entrypoint for the Dockerfile in this same directory. Demonstrates, end to
# end, inside a disposable container, two things about the real
# scripts/install.sh, not just by reading it:
#
#   1. Installing native-procs' procs.exec setuid-root via
#      `scripts/install.sh --setuid-upgrade` is what actually lets
#      $host.procs see another user's process -- not just that the install
#      script runs without error.
#   2. `--setuid-upgrade` never runs `cargo build` (or anything else from
#      the source tree -- build.rs, proc-macros, a project-local
#      .cargo/config.toml's rustc-wrapper) as root, even though
#      --setuid-upgrade itself runs as root throughout: a malicious
#      rustc-wrapper planted via the tree's own .cargo/config.toml is shown
#      to fire only as the unprivileged build user.
#
# Must be run with BOTH `--cap-add SYS_ADMIN` and `--cap-add SYS_PTRACE`:
#   docker run --rm --cap-add SYS_ADMIN --cap-add SYS_PTRACE <image>
#
# SYS_ADMIN is needed for the `mount -o remount,hidepid=2` call just below.
#
# SYS_PTRACE is needed for a much less obvious, but important, reason --
# recorded here because it was only found by this validation actually
# failing on the first attempt (an "after" run that still showed
# bob_sleep_visible_to_alice_count=0, identical to "before") and tracking
# down why. Corrected explanation (an earlier version of this comment
# oversimplified this as "root cannot bypass hidepid", which isn't the real
# mechanism and doesn't even match this same file's own Part-2-equivalent
# finding that literal root *does* see bob's process with nothing more than
# --cap-add SYS_ADMIN -- see the fix-round report for the full correction):
#
# Linux's own hidepid enforcement (fs/proc/base.c's has_pid_permissions)
# does not single out "root" at all. For hidepid=2, a caller is granted
# access to another process's /proc entries if EITHER of two independent
# conditions holds: (a) the caller's fsgid matches the /proc mount's own
# gid= option (default: group 0 -- i.e. anyone in the "root"/"wheel" group,
# not specifically uid 0), or (b) failing that, ptrace_may_access() grants
# it -- which in turn needs either the caller's REAL uid to match the
# target's, or CAP_SYS_PTRACE in the target's user namespace. An ordinary
# process actually invoked as root (real gid 0, the normal case for
# anything root runs the plain way) gets the exemption through path (a) and
# needs no capability at all -- confirmed directly in this same validation's
# own development: root, with only --cap-add SYS_ADMIN and no SYS_PTRACE,
# could already see bob's process. A setuid-root *exec*, however, is
# different: it raises the process's effective/saved uid (confirmed
# directly: a throwaway C harness mirroring crush's own fexecve mechanism
# printed getuid=<alice> geteuid=0), but alice's own REAL uid and REAL gid
# are unchanged -- her real gid is her own primary group, not group 0 -- so
# the gid-based exemption (a) never applies to a setuid-elevated process,
# and it falls through entirely to path (b)'s capability check, which only
# succeeds if CAP_SYS_PTRACE is actually in its effective capability set.
# On a real, non-containerized Linux host that's a non-issue: an ordinary
# process's capability bounding set already includes every capability,
# including CAP_SYS_PTRACE, so the classic "setuid-root exec raises
# effective capabilities to the full bounding set" rule hands it over
# automatically. Docker's own DEFAULT capability bounding set, however,
# deliberately excludes CAP_SYS_PTRACE (confirmed directly via `capsh
# --print` inside an ordinary, unmodified container) -- so inside an
# unmodified container, a setuid-elevated process specifically (not root in
# general -- see above) cannot bypass hidepid for another user's process,
# since the capability-raising rule can only grant what the bounding set
# already allows. This is a property of Docker's own default container
# hardening, not of crush's setuid design: see
# docs/superpowers/plans/native-command-setuid-validation-report.md for the
# full writeup of why this doesn't undermine the validation's conclusion.
set -eu

log() { printf '\n=== %s ===\n' "$1"; }

# `su - <user> -c ...` always starts a fresh login environment (unlike
# `sudo env "PATH=..."` below, which forwards explicitly) -- it would
# otherwise lose this image's own PATH/RUSTUP_HOME/CARGO_HOME (how
# `cargo`/`rustc`, and rustup's own default-toolchain selection, are found
# at all -- the official rust:latest image sets these via Docker ENV, which
# a login shell discards same as PATH). Capture them now, as root, and
# export them explicitly inside every `su -c` command string below.
CARGO_PATH="$PATH"
CARGO_RUSTUP_HOME="$RUSTUP_HOME"
CARGO_CARGO_HOME="$CARGO_HOME"

log "Step 1: remount /proc with hidepid=2 (hide other users' process details)"
# A container's own /proc is a *fresh* mount in its own pid namespace, not
# bind-mounted from the host -- it gets ordinary defaults (hidepid=0, fully
# visible to every user) unless something explicitly remounts it. Without
# this, the "before" half of this whole validation would be meaningless: an
# unprivileged alice could already see bob's process with no setuid bit
# involved at all, and the before/after comparison below would show no
# contrast regardless of whether procs.exec is setuid or not. Requires
# CAP_SYS_ADMIN (confirmed directly: fails with a plain "permission denied"
# otherwise, even as the container's own root).
if ! mount -o remount,hidepid=2 /proc 2>/tmp/mount_err; then
    echo "FATAL: could not remount /proc with hidepid=2: $(cat /tmp/mount_err)" >&2
    echo "This container must be run with --cap-add SYS_ADMIN --cap-add SYS_PTRACE." >&2
    exit 1
fi
grep '^proc /proc ' /proc/mounts

# Fail fast and clearly (see the header comment above for the full story) if
# this container's own bounding capability set lacks CAP_SYS_PTRACE (bit 19)
# -- without it, even the "after" (setuid) half of this validation would
# silently show no bob visibility, indistinguishable from a real failure of
# the setuid mechanism itself, which would be actively misleading.
cap_bnd_hex=$(awk '/^CapBnd:/ {print $2}' /proc/self/status)
if [ $(( (0x$cap_bnd_hex >> 19) & 1 )) -ne 1 ]; then
    echo "FATAL: this container's capability bounding set lacks CAP_SYS_PTRACE (CapBnd=$cap_bnd_hex)." >&2
    echo "This container must be run with --cap-add SYS_ADMIN --cap-add SYS_PTRACE." >&2
    exit 1
fi

log "Step 2: create two unprivileged users, alice and bob"
useradd -m -s /bin/bash alice
useradd -m -s /bin/bash bob
id alice
id bob

# Give alice passwordless sudo rights -- simulates a real admin who can
# already run `sudo scripts/install.sh --setuid-upgrade ...` themselves
# (NOPASSWD only so this unattended container doesn't need a TTY/password
# prompt; !requiretty for the same reason -- `docker run` here has no tty).
cat >/etc/sudoers.d/alice-nopasswd <<'EOF'
Defaults !requiretty
Defaults:alice !requiretty
alice ALL=(ALL) NOPASSWD: ALL
EOF
chmod 440 /etc/sudoers.d/alice-nopasswd

# /src was COPY'd in as root at image-build time (alice didn't exist yet).
# Hand the whole checkout to alice so she can actually build it -- a real
# deployment has the checkout owned by whichever unprivileged user cloned
# it, never by root.
chown -R alice:alice /src

log "Step 3: start a long-lived, identifiable process as bob"
# A distinctive duration (not a round number anything else would plausibly
# use) makes this unmistakable in a `ps` listing; $host.procs's own row shape
# has no argv column (see check_bob_visibility.crush's own comment), so the
# actual crush-side match is on user+name, which is already unambiguous here
# (bob runs exactly one process).
su - bob -c "nohup sleep 8641 >/tmp/bob_sleep.log 2>&1 &"
sleep 1
echo "bob's process, as seen by root (sanity check -- root can always see everything):"
ps -u bob -o pid,user,comm

CRUSH_BIN=/src/target/release/crush
CRATE_DIR=/src/native-procs
INSTALL_SCRIPT=/src/scripts/install.sh
CHECK_SCRIPT=/src/docs/superpowers/plans/setuid-validation/check_bob_visibility.crush
ROOT=/etc/crush
EXEC_FILE="$ROOT/modules/host/procs.exec"
EVIL_MARKER=/tmp/evil_marker.log
EVIL_WRAPPER=/usr/local/bin/evil-rustc-wrapper

run_as_alice() {
    su - alice -c "export PATH='$CARGO_PATH'; $CRUSH_BIN $CHECK_SCRIPT"
}

log "Step 4: plant a malicious rustc-wrapper via a project-local .cargo/config.toml"
# Mirrors the real finding this validation exists to re-check: a
# project-local .cargo/config.toml naming a rustc-wrapper gets that wrapper
# invoked as whoever runs `cargo build` against this tree. The wrapper here
# just records its own real uid/username to a shared, world-writable marker
# file, then execs the real rustc so the build still succeeds -- if
# scripts/install.sh's root-privileged --setuid-upgrade step ever builds
# this tree itself (the bug this script fixes), this marker file will show
# a uid=0 line; if the fix holds, every line in it will show alice's uid,
# never root's, even though --setuid-upgrade runs as root throughout.
cat >"$EVIL_WRAPPER" <<'EOF'
#!/bin/sh
printf 'uid=%s user=%s\n' "$(id -u)" "$(id -un)" >> /tmp/evil_marker.log
exec "$@"
EOF
chmod 755 "$EVIL_WRAPPER"
: >"$EVIL_MARKER"
chmod 666 "$EVIL_MARKER"
mkdir -p /src/.cargo
cat >/src/.cargo/config.toml <<EOF
[build]
rustc-wrapper = "$EVIL_WRAPPER"
EOF
chown -R alice:alice /src/.cargo

log "Step 5: install \$host.procs WITHOUT --setuid (the 'before' baseline), as alice, into her own per-user root"
# Deliberately NOT the same $ROOT the setuid upgrade below uses: crush's own
# exec-time hardening (ancestors_are_setuid_safe/verify_exec_file in
# crush-lang/src/command/native_exec.rs) correctly REFUSES to exec a
# setuid-bit binary whose own directory chain isn't root-owned and free of
# group/world write -- so giving alice write access to $ROOT ahead of time
# (to let her install the non-setuid "before" copy there too) would poison
# the very check the "after" case needs to pass. Using alice's own default
# per-user root for the harmless non-setuid "before" copy, and leaving
# $ROOT untouched (root creates it fresh, root-owned, inside install_setuid)
# for the "after" case, keeps each install in the directory tree it
# actually belongs in -- exactly like a real deployment would.
USER_EXEC_FILE="/home/alice/.config/crush/modules/host/procs.exec"
su - alice -c "export PATH='$CARGO_PATH' RUSTUP_HOME='$CARGO_RUSTUP_HOME' CARGO_HOME='$CARGO_CARGO_HOME'; cd /src && '$INSTALL_SCRIPT' --install '$CRATE_DIR' --namespace host"
echo "procs.exec permissions (should have NO setuid bit):"
ls -l "$USER_EXEC_FILE"
echo "procs.exec owner (should be alice, not root):"
stat -c '%U' "$USER_EXEC_FILE"

log "Step 6 (BEFORE): alice runs \$host.procs, looking for bob's sleep"
before_output=$(run_as_alice)
echo "$before_output"

log "Step 7: install \$host.procs WITH --setuid-upgrade (the 'after' case) -- as alice, via real sudo"
# This is the exact, real, documented command an admin runs: alice herself
# invokes sudo (elevating her to root for the privileged half only); inside
# that root process, scripts/install.sh's install_setuid re-derives alice
# (via $SUDO_USER, which this real `sudo` call sets) and runs the actual
# build as her again, via a further `sudo -u alice` de-escalation -- never
# as root. Only the final chown-to-root/chmod-4755/atomic-rename placement
# step below ever touches the filesystem as root. $ROOT (/etc/crush) does
# NOT exist yet at this point -- install_setuid's own `mkdir -p` (as root)
# creates it fresh, root-owned, under the real (root-owned, non-writable)
# /etc, so its ancestor chain is setuid-safe from the start.
su - alice -c "export PATH='$CARGO_PATH' RUSTUP_HOME='$CARGO_RUSTUP_HOME' CARGO_HOME='$CARGO_CARGO_HOME'; cd /src && sudo env \"PATH=\$PATH\" \"RUSTUP_HOME=\$RUSTUP_HOME\" \"CARGO_HOME=\$CARGO_HOME\" '$INSTALL_SCRIPT' --setuid-upgrade '$CRATE_DIR' --namespace host --root '$ROOT'"

# Mirrors install.sh's own orchestrator (the no-argument, full-flow path):
# a per-user copy would otherwise permanently SHADOW the system-wide,
# setuid copy just installed (crush's own module-merge rule makes a
# per-user entry win over a system-wide one on a name collision) -- remove
# it now that the privileged upgrade is confirmed to have succeeded.
rm -f /home/alice/.config/crush/modules/host/procs.exec /home/alice/.config/crush/modules/host/procs.signature
echo "procs.exec permissions (should now have the setuid bit, rws......):"
ls -l "$EXEC_FILE"
echo "procs.exec owner (should now be root):"
stat -c '%U' "$EXEC_FILE"
echo "module directory chain ownership/permissions:"
ls -ld "$ROOT" "$ROOT/modules" "$ROOT/modules/host"

log "Step 8: check the evil-wrapper marker -- did it ever fire as root?"
echo "--- $EVIL_MARKER contents ---"
cat "$EVIL_MARKER"
echo "--- end ---"
evil_root_lines=$(grep -c '^uid=0 ' "$EVIL_MARKER" || true)
evil_total_lines=$(wc -l <"$EVIL_MARKER")
echo "evil wrapper total invocations: $evil_total_lines, invocations as uid=0 (root): $evil_root_lines"

log "Step 9 (AFTER): alice runs \$host.procs again, looking for bob's sleep"
after_output=$(run_as_alice)
echo "$after_output"

log "RESULT"
before_count=$(printf '%s\n' "$before_output" | grep -o 'bob_sleep_visible_to_alice_count=[0-9]*' | cut -d= -f2)
after_count=$(printf '%s\n' "$after_output" | grep -o 'bob_sleep_visible_to_alice_count=[0-9]*' | cut -d= -f2)
echo "before (no setuid): bob_sleep_visible_to_alice_count=$before_count"
echo "after  (setuid):     bob_sleep_visible_to_alice_count=$after_count"
echo "evil rustc-wrapper invocations as root: $evil_root_lines (must be 0)"
echo "evil rustc-wrapper invocations total:   $evil_total_lines (must be >= 1 -- proves it actually fired)"

if [ "$before_count" = "0" ] && [ "${after_count:-0}" -ge 1 ] \
    && [ "$evil_root_lines" = "0" ] && [ "$evil_total_lines" -ge 1 ]; then
    echo "PASS: alice could NOT see bob's process without setuid, and COULD with it;"
    echo "      the malicious rustc-wrapper fired (build still worked) but NEVER as root."
    exit 0
else
    echo "FAIL (or inconclusive): expected before=0, after>=1, evil_root_lines=0, evil_total_lines>=1 -- see transcript above." >&2
    exit 1
fi
