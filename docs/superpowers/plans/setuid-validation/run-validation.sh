#!/bin/sh
# Entrypoint for the Dockerfile in this same directory. Demonstrates, end to
# end, inside a disposable container, that installing native-procs'
# procs.exec setuid-root via scripts/install-native-command.sh --setuid is
# what actually lets $host.procs see another user's process -- not just that
# the install script runs without error.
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
# down why: Linux's own hidepid enforcement (fs/proc/base.c's
# has_pid_permissions) ultimately defers to ptrace_may_access, which grants
# access either when the caller's REAL uid matches the target's uid, or when
# the caller holds CAP_SYS_PTRACE in the target's user namespace -- it is
# NOT simply "does the caller have effective uid 0". A setuid-root exec genuinely
# raises the process's effective/saved uid to 0 (confirmed directly: a
# throwaway C harness mirroring crush's own fexecve mechanism printed
# getuid=<alice> geteuid=0), but alice's own REAL uid is unchanged, so the
# uid-match half of that check still fails; the process falls through to the
# capability check, which only succeeds if CAP_SYS_PTRACE is actually in its
# effective capability set. On a real, non-containerized Linux host that's a
# non-issue: an ordinary process's capability bounding set already includes
# every capability, including CAP_SYS_PTRACE, so the classic "setuid-root
# exec raises effective capabilities to the full bounding set" rule hands it
# over automatically. Docker's own DEFAULT capability bounding set, however,
# deliberately excludes CAP_SYS_PTRACE (confirmed directly via `capsh
# --print` inside an ordinary, unmodified container) -- so inside an
# unmodified container, even the container's own literal root user cannot
# bypass hidepid for another user's process (confirmed directly too), and
# neither can a setuid-elevated process, since the capability-raising rule
# can only grant what the bounding set already allows. This is a property of
# Docker's own default container hardening, not of crush's setuid design: see
# docs/superpowers/plans/native-command-setuid-validation-report.md for the
# full writeup of why this doesn't undermine the validation's conclusion.
set -eu

log() { printf '\n=== %s ===\n' "$1"; }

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
NATIVE_PROCS_BIN=/src/target/release/native-procs
SIGNATURE=/src/native-procs/procs.signature
INSTALL_SCRIPT=/src/scripts/install-native-command.sh
CHECK_SCRIPT=/src/docs/superpowers/plans/setuid-validation/check_bob_visibility.crush
ROOT=/etc/crush
EXEC_FILE="$ROOT/modules/host/procs.exec"

run_as_alice() {
    su - alice -c "$CRUSH_BIN $CHECK_SCRIPT"
}

log "Step 4: install \$host.procs WITHOUT --setuid (the 'before' baseline)"
"$INSTALL_SCRIPT" --binary "$NATIVE_PROCS_BIN" --signature "$SIGNATURE" \
    --namespace host --name procs --root "$ROOT"
echo "procs.exec permissions (should have NO setuid bit):"
ls -l "$EXEC_FILE"

log "Step 5 (BEFORE): alice runs \$host.procs, looking for bob's sleep"
before_output=$(run_as_alice)
echo "$before_output"

log "Step 6: reinstall \$host.procs WITH --setuid (the 'after' case)"
"$INSTALL_SCRIPT" --binary "$NATIVE_PROCS_BIN" --signature "$SIGNATURE" \
    --namespace host --name procs --root "$ROOT" --setuid
echo "procs.exec permissions (should now have the setuid bit, rws......):"
ls -l "$EXEC_FILE"
echo "module directory chain ownership/permissions:"
ls -ld "$ROOT" "$ROOT/modules" "$ROOT/modules/host"

log "Step 7 (AFTER): alice runs \$host.procs again, looking for bob's sleep"
after_output=$(run_as_alice)
echo "$after_output"

log "RESULT"
before_count=$(printf '%s\n' "$before_output" | grep -o 'bob_sleep_visible_to_alice_count=[0-9]*' | cut -d= -f2)
after_count=$(printf '%s\n' "$after_output" | grep -o 'bob_sleep_visible_to_alice_count=[0-9]*' | cut -d= -f2)
echo "before (no setuid): bob_sleep_visible_to_alice_count=$before_count"
echo "after  (setuid):     bob_sleep_visible_to_alice_count=$after_count"

if [ "$before_count" = "0" ] && [ "${after_count:-0}" -ge 1 ]; then
    echo "PASS: alice could NOT see bob's process without setuid, and COULD with it."
    exit 0
else
    echo "FAIL (or inconclusive): expected before=0 and after>=1 -- see transcript above." >&2
    exit 1
fi
