#!/usr/bin/env bash
#
# Installs a native-command crate (one with its own `<name>.exec` binary and
# `<name>.signature` file -- e.g. native-procs, implementing $host.procs) into a
# crush module directory, so crush's own module discovery actually finds it.
#
# `cargo install --path .` (crush's own documented install command) only builds
# and installs the `crush` binary itself -- cargo has no mechanism for also
# placing a *different* workspace member's binary under crush's module-tree
# convention (`<root>/modules/<namespace>/<name>.{exec,signature}`). This script
# bridges that gap. It is deliberately generic: nothing below is specific to
# native-procs, so it works for any future native-command crate in this
# workspace the same way.
#
# Usage:
#   scripts/install-native-command.sh --path <crate-dir> --namespace <namespace> [--root <dir>] [--name <name>]
#   scripts/install-native-command.sh --binary <built-exec> --signature <file> --namespace <namespace> --name <name> [--root <dir>]
#
# Flag names/meanings deliberately mirror `cargo install`'s own:
#   --path <crate-dir>   Local crate directory to build (like `cargo install --path`).
#                        Either this or --binary is required.
#   --binary <path>      Skip the build step entirely and install this already-built
#                        binary directly, instead of building from --path. For a
#                        system-wide install (--root under /etc, which needs root),
#                        this is how to avoid running `cargo build` itself as root:
#                        `cargo` is frequently missing from `sudo`'s restricted
#                        `secure_path`, and even when it isn't, a build run as root
#                        leaves root-owned files under target/ that break later
#                        ordinary (non-root) builds in the same repo. Build once as
#                        your normal user:
#                            cargo build --release --manifest-path native-procs/Cargo.toml
#                        then install as root, with no compilation at all:
#                            sudo scripts/install-native-command.sh \
#                                --binary target/release/native-procs \
#                                --signature native-procs/procs.signature \
#                                --namespace host --name procs --root /etc/crush
#                        Requires --name and --signature as well, since there's no
#                        crate directory here to infer either default from.
#   --signature <path>   Signature file to install. Required together with --binary.
#                        When --path is given instead, defaults to
#                        <crate-dir>/<name>.signature (the crate's own canonical
#                        signature file).
#   --namespace <ns>     Module-directory namespace to install under, e.g. "host"
#                        (so the command becomes reachable as $host.<name>). There's
#                        no way to derive this from the crate alone, so it's required.
#   --root <dir>         The crush config directory itself -- the one that directly
#                        contains a modules/ subdirectory, e.g. $XDG_CONFIG_HOME/crush
#                        or $HOME/.config/crush -- NOT the modules/ directory itself,
#                        and not its parent (either mistake installs files crush's
#                        own module discovery will never look at). Mirrors crush's
#                        own per-user config-dir resolution exactly (see
#                        crush-lang/src/interactive/mod.rs's config_dir()): defaults
#                        to $XDG_CONFIG_HOME/crush if $XDG_CONFIG_HOME is set, else
#                        $HOME/.config/crush. Point this at /etc/crush for a
#                        system-wide install (see --binary above for how to do that
#                        without running the build itself as root) -- if that
#                        requires privileges this invocation doesn't have, the
#                        script fails with a plain permissions error rather than
#                        trying to escalate on its own.
#   --name <name>        Final command name -- what the installed .exec/.signature
#                        files are named, and (with --path) what the canonical
#                        .signature file is expected to be named inside the crate
#                        (e.g. native-procs/procs.signature, not
#                        native-procs/native-procs.signature). Default (with
#                        --path only): the crate's own package name with a leading
#                        "native-" stripped, e.g. native-procs -> procs. Required
#                        with --binary (no crate manifest to infer it from).
#   --setuid              Install the .exec file setuid-root -- the thing that
#                        actually makes a native command like procs able to see
#                        across users (see crush-lang/src/command/native_exec.rs's
#                        verify_exec_file). This script must itself be running as
#                        root when --setuid is given (checked up front, before any
#                        build work, since chown root would fail partway through
#                        otherwise).
#
#                        Ordering is deliberately TOCTOU-safe: nothing is ever
#                        chown'd/chmod'd to something more privileged BY PATH after
#                        it was placed somewhere a non-root user could already have
#                        reached it. Concretely, before the .exec/.signature files
#                        are built or copied anywhere:
#                          - every existing directory ABOVE --root (which this
#                            script never owns and so never touches) is verified
#                            root-owned, non-group/world-writable, and NOT a
#                            symlink -- refusing outright, rather than "fixing" it,
#                            if any ancestor fails this. A symlinked ancestor is
#                            refused outright rather than resolved and checked --
#                            this is exactly what catches macOS's own /etc, which
#                            is itself a symlink to /private/etc: crush's default
#                            sys_conf_dir() points there, and crush's own
#                            ancestors_are_setuid_safe (symlink_metadata-based,
#                            never resolving a symlink) would always reject it, so
#                            this script refuses too instead of reporting a false
#                            success for a setuid bit that would never be honored.
#                          - <root>, <root>/modules, and <root>/modules/<namespace>
#                            (the part of the chain this script does own, creating
#                            any that don't already exist) are then hardened
#                            top-down -- root-most first -- to root:root, mode
#                            0755, refusing outright if any of them is a symlink,
#                            before anything is ever written inside the innermost
#                            one. Because this happens before the .exec file is
#                            built or copied anywhere, a directory that was
#                            writable by a non-root user before this run (exactly
#                            the misconfiguration this hardening exists to correct)
#                            can no longer be written to by that user by the time
#                            anything attacker-reachable shows up inside it.
#                        Only then are the .exec and .signature files produced --
#                        and even then, never by writing into the (now-hardened,
#                        but worth protecting with one more layer) destination
#                        directory and fixing ownership up afterward: each is built
#                        in a private temp file (created directly under the
#                        already-hardened <root>, never under the attacker-
#                        reachable module directory), given its final root:root
#                        ownership and mode there -- 4755 (setuid) for .exec, 0644
#                        for .signature -- *before* it is ever placed where a
#                        non-root user could reach it, and only then atomically
#                        renamed into its final path. There is never a window
#                        where a partially-privileged, attacker-reachable file
#                        sits at the final path waiting for a privilege-widening
#                        step to land on it: by the time anything lands at a path
#                        an attacker could have raced, it is already fully
#                        root-owned and setuid, nothing left to escalate. (An
#                        earlier version of this script did the chown/chmod/setuid
#                        steps by path, after the normal install had already
#                        placed the file at its destination -- a real local-root
#                        TOCTOU if any directory under --root had been attacker-
#                        writable going in, exactly the misconfiguration this
#                        hardening exists to correct. Fixed; see this script's own
#                        git history for the full writeup.)
#
#                        After all of that, this script re-stats -- never trusting
#                        its own earlier chown/chmod calls to necessarily have
#                        stuck -- every directory and file it just hardened, and
#                        only then reports "verified": a genuine re-check, not
#                        just "the chown/chmod commands didn't return an error".
#
#                        One thing this hardening does NOT determine, on every
#                        platform, is whether the setuid bit is honored at all.
#                        crush's own ancestor-ownership check
#                        (ancestors_are_setuid_safe in
#                        crush-lang/src/command/native_exec.rs) only *gates*
#                        anything on a platform without a working fd-based exec
#                        primitive (macOS, as things stand) -- it decides whether
#                        crush treats the target as eligible for a plain,
#                        path-based execve of the original file, versus a copy
#                        made by the unprivileged crush process itself, which
#                        could never carry real setuid privilege. On Linux, crush
#                        always execs a native command via fexecve on an already-
#                        open, already-fstat'd descriptor -- which is TOCTOU-safe,
#                        and lets the kernel honor the setuid bit regardless of
#                        ancestor ownership. So this script's ancestor hardening
#                        is good hygiene and is still enforced unconditionally
#                        (it's load-bearing on macOS, and it's simply the correct
#                        way to install a setuid binary on any platform), but it
#                        is not what makes the setuid bit "work" on Linux
#                        specifically. The actual defense there against a
#                        malicious or misconfigured setuid install is the native
#                        command's own restricted-deserialization check, which
#                        runs inside the child process regardless of how it was
#                        invoked.
set -euo pipefail

script_name=$(basename "$0")

usage() {
    cat <<EOF
Usage: $script_name --path <crate-dir> --namespace <namespace> [--root <dir>] [--name <name>] [--setuid]
   or: $script_name --binary <built-exec> --signature <file> --namespace <namespace> --name <name> [--root <dir>] [--setuid]

  --path <crate-dir>   Local native-command crate directory to build. Either this
                       or --binary is required.
  --binary <path>      Skip the build; install this already-built binary directly.
                       Use this for a system-wide (sudo) install -- build as your
                       normal user first, then run just this script as root. See
                       the comment block at the top of this script for the full
                       two-step example. Requires --name and --signature too.
  --signature <path>   Signature file to install. Required with --binary. With
                       --path, defaults to <crate-dir>/<name>.signature.
  --namespace <ns>     Module-directory namespace to install under, e.g. "host" (required).
  --root <dir>         The crush config directory itself (the one that directly
                       contains a modules/ subdirectory) -- e.g. \$XDG_CONFIG_HOME/crush
                       or \$HOME/.config/crush. NOT the modules/ directory itself, and
                       not its parent. Default: \$XDG_CONFIG_HOME/crush if set, else
                       \$HOME/.config/crush (mirrors crush's own config_dir()).
  --name <name>        Final command name. Default (with --path only): the crate's
                       package name with a leading "native-" prefix stripped.
                       Required with --binary.
  --setuid             Install the .exec file setuid-root, and root-own + lock
                       down the module directory chain up to --root, using a
                       TOCTOU-safe install order (nothing attacker-reachable is
                       ever widened to root/setuid by path -- see the comment
                       block at the top of this script for the full explanation,
                       including exactly what this hardening does and doesn't
                       gate on Linux vs. other platforms). Requires running this
                       script itself as root. Refuses outright if --root sits
                       under a directory (e.g. a normal user's \$HOME), or under
                       a symlink (e.g. macOS's own /etc), that can never satisfy
                       crush's own ancestor-ownership check.
EOF
}

die() {
    echo "$script_name: error: $*" >&2
    exit 1
}

# Prints "<uid> <perm>" for $1 -- <perm> is the lower 3 octal digits of the file's
# mode (rwxrwxrwx; any file-type/setuid/setgid/sticky digit stripped off), which is
# exactly the pair --setuid's own ancestor-ownership check below needs (mirrors
# crush's own is_root_owned_and_not_group_world_writable: root-owned, and
# `mode & 0o022 == 0`). Tries GNU stat's `-c` syntax first, falling back to BSD/
# macOS stat's `-f` syntax -- this script otherwise has no platform branch at all,
# and this check only runs under --setuid, so it's worth keeping portable rather
# than assuming either one. Never follows a final-component symlink implicitly in
# a way that matters here: every call site below already refuses outright (via
# `is_symlink`) before ever reaching this function, mirroring crush's own
# symlink_metadata-based ancestor walk exactly -- see `is_symlink`'s own comment.
stat_uid_and_perm() {
    local path="$1" raw uid modeoct
    if raw=$(stat -c '%u %a' "$path" 2>/dev/null); then
        uid="${raw%% *}"
        modeoct="${raw##* }"
    else
        raw=$(stat -f '%u %p' "$path")
        uid="${raw%% *}"
        modeoct="${raw##* }"
    fi
    printf '%s %s\n' "$uid" "${modeoct: -3}"
}

# Prints the full octal mode for $1, including the setuid/setgid/sticky digit
# (unlike stat_uid_and_perm above, which deliberately strips it) -- used only by
# the post-install verification pass below, to confirm the setuid bit itself
# actually landed, not just the ownership/group-world-writable bits.
stat_full_mode() {
    local path="$1" raw
    if raw=$(stat -c '%a' "$path" 2>/dev/null); then
        :
    else
        raw=$(stat -f '%p' "$path")
    fi
    printf '%s\n' "${raw: -4}"
}

# Is $1 itself a symlink (its own final path component), checked without
# following it? Mirrors crush's own is_final_component_symlink/symlink_metadata
# usage in crush-lang/src/command/native_exec.rs exactly: a symlinked ancestor
# (or a symlinked --root itself) is refused outright everywhere in this script,
# never resolved and checked -- resolving it would mean re-deriving a path and
# stat-ing *that*, which is exactly the kind of fresh check-then-use gap this
# whole --setuid flow exists to avoid. `[ -L ]` deliberately doesn't require the
# path to exist as anything else first, so this also correctly reports a broken/
# dangling symlink as "is a symlink" rather than quietly treating it as absent.
is_symlink() {
    [ -L "$1" ]
}

# Clear, specific refusal message for a symlinked ancestor directory --
# deliberately does NOT report the symlink's own mode bits (which, on Linux, are
# unconditionally rwxrwxrwx/0777 regardless of permissions on whatever the link
# points to -- a cosmetic artifact of how the kernel reports symlink permissions,
# carrying no information about the real target at all): showing a number like
# "perm=777" next to an ownership/permission complaint would read as if the
# symlink's own permissions were the problem, when the sole, real problem is
# that it's a symlink at all. crush's own ancestor-safety check refuses any
# symlinked directory in the chain outright, never resolving and checking
# whatever it points to, so nothing about either the symlink's own mode bits or
# its target's changes that.
die_symlink_ancestor() {
    local dir="$1"
    die "--setuid refused: $dir is a symlink -- crush's own ancestor-safety check (ancestors_are_setuid_safe, via symlink_metadata) treats any symlinked directory in a setuid target's ancestor chain as unsafe outright, never resolving and checking whatever it points to, regardless of that symlink's own permission bits. A setuid .exec file installed under it would never be honored. This is exactly the situation on macOS, where /etc (crush's own documented default system root, sys_conf_dir()) is itself a symlink to /private/etc -- --root /etc/crush can never pass this check there. Use a real (non-symlink) directory for --root and everything above/under it."
}

crate_path=""
namespace=""
root=""
name=""
binary_path=""
signature_path=""
setuid=false

while [ $# -gt 0 ]; do
    case "$1" in
        --path)
            [ $# -ge 2 ] || die "--path requires an argument"
            crate_path="$2"
            shift 2
            ;;
        --binary)
            [ $# -ge 2 ] || die "--binary requires an argument"
            binary_path="$2"
            shift 2
            ;;
        --signature)
            [ $# -ge 2 ] || die "--signature requires an argument"
            signature_path="$2"
            shift 2
            ;;
        --namespace)
            [ $# -ge 2 ] || die "--namespace requires an argument"
            namespace="$2"
            shift 2
            ;;
        --root)
            [ $# -ge 2 ] || die "--root requires an argument"
            root="$2"
            shift 2
            ;;
        --name)
            [ $# -ge 2 ] || die "--name requires an argument"
            name="$2"
            shift 2
            ;;
        --setuid)
            setuid=true
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            usage
            die "unrecognized argument: $1"
            ;;
    esac
done

[ -n "$namespace" ] || { usage; die "--namespace is required"; }
[ -n "$crate_path" ] || [ -n "$binary_path" ] || { usage; die "either --path or --binary is required"; }

# --setuid requires chown-ing the installed .exec file (and the module-directory
# chain above it) to root, which only root itself can do -- checked here, as the
# very first thing after basic argument validation, before any build work (a
# potentially slow release build) or filesystem writes happen, so a doomed
# --setuid install fails immediately with a clear, specific reason instead of a
# confusing "Operation not permitted" from chown partway through.
if [ "$setuid" = true ] && [ "$(id -u)" -ne 0 ]; then
    die "--setuid requires running this script itself as root (chown root needs root) -- re-run under sudo, e.g.: sudo $script_name ... --setuid"
fi

build_mode=true
if [ -n "$binary_path" ]; then
    build_mode=false
    # Without --path there's no Cargo.toml to infer --name/--signature's defaults
    # from, so both must be given explicitly -- see the --binary flag's own help
    # text above for why (the system-wide, sudo-avoiding two-step install).
    [ -n "$name" ] || { usage; die "--name is required when using --binary without --path"; }
    [ -n "$signature_path" ] || { usage; die "--signature is required when using --binary without --path"; }
    [ -f "$binary_path" ] || die "binary not found: $binary_path"
    [ -x "$binary_path" ] || die "binary is not executable: $binary_path"
fi

pkg_name=""
if [ -n "$crate_path" ]; then
    [ -d "$crate_path" ] || die "crate directory not found: $crate_path"
    manifest_path="$crate_path/Cargo.toml"
    [ -f "$manifest_path" ] || die "no Cargo.toml found in crate directory: $crate_path"

    # Package name, read out of the crate's own [package] section (not any later
    # section, e.g. a renamed dependency's own "name = ..." line) -- this is the
    # binary filename cargo produces by default (no [[bin]] override), used below
    # (as a fallback) to derive the default --name.
    pkg_name=$(awk '
        /^\[package\]/ { in_pkg = 1; next }
        /^\[/ { in_pkg = 0 }
        in_pkg && /^[[:space:]]*name[[:space:]]*=/ {
            if (match($0, /"[^"]*"/)) {
                print substr($0, RSTART + 1, RLENGTH - 2)
                exit
            }
        }
    ' "$manifest_path")
    [ -n "$pkg_name" ] || die "could not determine package name from $manifest_path"

    # Default --name: the package name with a leading "native-" prefix stripped
    # (native-procs -> procs). An explicit --name always wins.
    if [ -z "$name" ]; then
        case "$pkg_name" in
            native-*) name="${pkg_name#native-}" ;;
            *) name="$pkg_name" ;;
        esac
    fi

    # Default --signature: the crate's own canonical <name>.signature file. An
    # explicit --signature always wins (needed for --binary, optional with --path).
    if [ -z "$signature_path" ]; then
        signature_path="$crate_path/$name.signature"
    fi
fi

[ -n "$name" ] || die "could not determine --name (pass it explicitly)"
[ -f "$signature_path" ] || die "missing signature file: $signature_path (expected the crate to ship its own canonical <name>.signature file, or pass --signature explicitly)"

# Default --root: mirror crush's own per-user config-dir resolution exactly (see
# crush-lang/src/interactive/mod.rs's config_dir()) -- $XDG_CONFIG_HOME/crush if
# that's set, else $HOME/.config/crush. Getting this wrong (e.g. hardcoding
# $HOME/.config/crush unconditionally) would silently install into a directory
# crush itself will never look at on a machine that sets $XDG_CONFIG_HOME.
if [ -z "$root" ]; then
    if [ -n "${XDG_CONFIG_HOME:-}" ]; then
        root="$XDG_CONFIG_HOME/crush"
    elif [ -n "${HOME:-}" ]; then
        root="$HOME/.config/crush"
    else
        die "cannot compute a default --root: neither \$XDG_CONFIG_HOME nor \$HOME is set -- pass --root explicitly"
    fi
fi

# Cheap sanity check on --root: every correct value, user or system, is a
# directory literally named "crush" (config_dir() above, or sys_conf_dir()'s own
# .join("crush") for /etc/crush) that directly contains modules/. Two concrete,
# previously-silent mistakes this catches: passing modules/ itself (double
# nesting: modules/modules/<namespace>/...), and passing --root's own parent
# (installs next to, not inside, the real config directory).
root_base=$(basename "$root")
if [ "$root_base" = "modules" ]; then
    die "--root ($root) looks like a modules/ directory, not a crush config directory -- pass the directory that CONTAINS modules/ (e.g. \$XDG_CONFIG_HOME/crush, \$HOME/.config/crush, /etc/crush), not modules/ itself"
elif [ "$root_base" != "crush" ]; then
    echo "$script_name: warning: --root ($root) does not end in \"crush\" -- crush's own module-tree convention expects a directory literally named crush (e.g. \$XDG_CONFIG_HOME/crush, \$HOME/.config/crush, /etc/crush). Files installed under $root/modules/$namespace may never be discovered by crush. Continuing, in case this is a deliberate nonstandard --root." >&2
fi

# --setuid-only: this script owns (and, below, hardens) everything from --root
# down to the installed .exec file, but it never touches anything ABOVE --root --
# yet crush's own verify_exec_file (crush-lang/src/command/native_exec.rs,
# ancestors_are_setuid_safe) walks the *entire* ancestor chain, all the way to the
# filesystem root, not just the part under --root this script manages. If anything
# above --root isn't root-owned, non-group/world-writable, and not itself a
# symlink, the setuid bit this script is about to set would not be treated as
# eligible by crush's own ancestor check (see this script's own header comment for
# exactly what that does and doesn't gate, platform by platform) no matter how
# carefully everything below --root is hardened -- and that's exactly the case for
# a --root under a normal (non-root) user's own home directory, like the default
# $HOME/.config/crush: that user's own home directory is never root-owned. It's
# also exactly the case for macOS's own documented default system root, /etc,
# which is itself a symlink to /private/etc -- see `is_symlink`'s own comment.
# Refusing outright here, rather than warning and continuing, is deliberate: a
# --setuid install that "succeeds" but produces a dead setuid bit is strictly
# worse than one that fails loudly, since it looks like it worked.
if [ "$setuid" = true ]; then
    case "$root" in
        /*) abs_root="$root" ;;
        *) abs_root="$PWD/$root" ;;
    esac
    check_dir=$(dirname "$abs_root")
    while :; do
        if [ -e "$check_dir" ] || is_symlink "$check_dir"; then
            if is_symlink "$check_dir"; then
                die_symlink_ancestor "$check_dir"
            fi
            anc_line=$(stat_uid_and_perm "$check_dir")
            anc_uid="${anc_line%% *}"
            anc_perm="${anc_line##* }"
            anc_mode_dec=$((8#$anc_perm))
            if [ "$anc_uid" -ne 0 ] || [ $((anc_mode_dec & 18)) -ne 0 ]; then
                die "--setuid refused: $check_dir (an ancestor of --root $root) is not root-owned and non-group/world-writable (uid=$anc_uid, perm=$anc_perm). crush's own setuid-eligibility check walks every directory above the installed .exec file, not just the ones this script manages below --root -- so the setuid bit this script would set would not be treated as eligible while this directory stays as it is. This is expected (and unfixable by this script) for a --root under a normal user's home directory, like the default \$HOME/.config/crush: point --setuid at a real system root instead, e.g. --root /etc/crush."
            fi
        fi
        [ "$check_dir" = "/" ] && break
        check_dir=$(dirname "$check_dir")
    done
fi

err_file=$(mktemp "${TMPDIR:-/tmp}/install-native-command.XXXXXX")
json_file=$(mktemp "${TMPDIR:-/tmp}/install-native-command.XXXXXX")
# Tracks the one temp file install_atomic()/install_privileged() currently has in
# flight (there's never more than one outstanding at a time: each call either
# renames it away or dies before the next call starts), so the EXIT trap can
# clean it up on any failure. Deliberately a plain scalar, not a bash array --
# macOS's shipped /usr/bin/env bash is still 3.2, whose `set -u` treats expanding
# an empty array (`"${arr[@]}"` with zero elements) as an unbound-variable error.
current_tmp=""
trap 'rm -f "$err_file" "$json_file" "$current_tmp"' EXIT

# Harden a single directory this script owns -- $1 -- to root:root, mode 0755,
# creating it first if it doesn't already exist. Refuses outright if $1 is
# itself a symlink, exactly like the ABOVE-root ancestor check above (see
# `is_symlink`'s own comment for why a symlink is never resolved and checked).
# Callers are responsible for calling this top-down (root-most directory
# first) -- see the --setuid block below, where that ordering is what makes the
# whole flow TOCTOU-safe: by the time this function ever creates/touches a
# directory, every directory above it in the chain this script owns has
# already been hardened to root:0755, so no non-root user still has write
# access to the directory this is about to create or harden next.
harden_setuid_owned_dir() {
    local dir="$1"
    if is_symlink "$dir"; then
        die_symlink_ancestor "$dir"
    fi
    mkdir -p "$dir" 2>"$err_file" || die "could not create $dir: $(cat "$err_file")"
    # Re-check after mkdir -p: a plain, pre-existing directory stays exactly
    # what it was, but this guards against the (should-be-impossible, since
    # every directory above this one in the chain is already root:0755 non-
    # writable by this point) case of something having replaced $dir with a
    # symlink in between.
    if is_symlink "$dir"; then
        die_symlink_ancestor "$dir"
    fi
    chown 0:0 "$dir" || die "could not chown $dir to root:root"
    chmod 0755 "$dir" || die "could not chmod $dir to 0755"
}

# Atomic, non-privileged install (used whenever --setuid is NOT given): write to
# a temp file in the same directory as $dest, then rename into place -- a plain
# `cp` over the destination could leave a half-written file visible to a
# concurrently-running crush process (module discovery only runs at process
# startup, but a new process could start mid-copy), and on Linux, overwriting a
# binary that's currently executing (an already-running procs.exec) with a direct
# write can fail with ETXTBSY; rename() doesn't have either problem. Never
# chowns anything -- there's no privilege escalation risk here at all, since
# nothing involved is ever made root-owned or setuid.
install_atomic() {
    local src="$1" dest="$2" mode="$3"
    current_tmp=$(mktemp "$(dirname "$dest")/.$(basename "$dest").XXXXXX")
    cp "$src" "$current_tmp" 2>"$err_file" || die "could not copy $src to $current_tmp: $(cat "$err_file")"
    chmod "$mode" "$current_tmp" || die "could not chmod $current_tmp"
    mv -f "$current_tmp" "$dest" || die "could not install $current_tmp as $dest"
    current_tmp=""
}

# The TOCTOU-safe counterpart to install_atomic, used only for a --setuid
# install: builds $dest's own final content in a private temp file created
# directly under $root (never under the attacker-reachable module directory),
# gives that temp file its full final root:root ownership and mode -- including
# the setuid bit, for the .exec file -- *before* it is ever placed anywhere a
# non-root user could reach it, and only then atomically renames it into place.
# By the time anything shows up at $dest, it is already exactly what it should
# be; there is no window where a partially-privileged, attacker-reachable file
# sits at $dest waiting for a privilege-widening step to land on it. $root
# itself is always already hardened (root:root, mode 0755, not a symlink) by
# the time this is ever called -- see the --setuid block below -- so a non-root
# user has no way to read, replace, or interfere with the temp file while it's
# being built there, even though its name is briefly visible via a plain
# directory listing (mktemp's own default 0600 mode means nobody but root can
# open it either way, and the hardened, non-group/world-writable directory
# means nobody but root can rename/replace/delete it).
install_privileged() {
    local src="$1" dest="$2" mode="$3"
    current_tmp=$(mktemp "$root/.$(basename "$dest").XXXXXX")
    cp "$src" "$current_tmp" 2>"$err_file" || die "could not copy $src to $current_tmp: $(cat "$err_file")"
    chown 0:0 "$current_tmp" || die "could not chown $current_tmp to root:root"
    chmod "$mode" "$current_tmp" || die "could not chmod $current_tmp to $mode"
    mv -f "$current_tmp" "$dest" || die "could not install $current_tmp as $dest"
    current_tmp=""
}

# Post-install verification for a directory that was supposed to end up
# root:root, mode 0755 (non-group/world-writable), not a symlink -- re-stats it
# for real rather than trusting that the earlier chown/chmod calls necessarily
# stuck, so this script's own final "verified" claim is actually backed by a
# fresh check, not just "the commands didn't return an error".
verify_hardened_dir() {
    local dir="$1"
    is_symlink "$dir" && die "setuid install verification failed: $dir is a symlink (it should have been hardened as a plain directory moments ago -- something changed it during this run)"
    [ -d "$dir" ] || die "setuid install verification failed: $dir does not exist or is not a directory"
    local line uid perm mode_dec
    line=$(stat_uid_and_perm "$dir")
    uid="${line%% *}"
    perm="${line##* }"
    mode_dec=$((8#$perm))
    [ "$uid" -eq 0 ] || die "setuid install verification failed: $dir is owned by uid $uid, not root"
    [ $((mode_dec & 18)) -eq 0 ] || die "setuid install verification failed: $dir is group- or world-writable (perm=$perm)"
}

# Post-install verification for the installed .exec file: root-owned, non-
# group/world-writable, not a symlink, AND carrying the setuid bit -- the one
# thing verify_hardened_dir above doesn't need to check, since directories are
# never themselves setuid.
verify_hardened_setuid_exec() {
    local f="$1"
    is_symlink "$f" && die "setuid install verification failed: $f is a symlink (it should have been installed as a plain file moments ago -- something changed it during this run)"
    [ -f "$f" ] || die "setuid install verification failed: $f does not exist or is not a regular file"
    local line uid perm mode_dec full_mode full_mode_dec setuid_mask
    line=$(stat_uid_and_perm "$f")
    uid="${line%% *}"
    perm="${line##* }"
    mode_dec=$((8#$perm))
    [ "$uid" -eq 0 ] || die "setuid install verification failed: $f is owned by uid $uid, not root"
    [ $((mode_dec & 18)) -eq 0 ] || die "setuid install verification failed: $f is group- or world-writable (perm=$perm)"
    full_mode=$(stat_full_mode "$f")
    full_mode_dec=$((8#$full_mode))
    setuid_mask=$((8#4000))
    [ $((full_mode_dec & setuid_mask)) -ne 0 ] || die "setuid install verification failed: $f does not have the setuid bit set (mode=$full_mode)"
}

# Post-install verification for the installed .signature file: root-owned,
# non-group/world-writable, not a symlink -- deliberately no setuid-bit check:
# modules.rs's own load_native_command_file never requires or looks at one for
# this file, and verify_exec_file never execs it, so giving it the bit would be
# meaningless, not just unnecessary (see install_privileged's own call sites
# below, which never pass it 4755).
verify_hardened_signature() {
    local f="$1"
    is_symlink "$f" && die "setuid install verification failed: $f is a symlink (it should have been installed as a plain file moments ago -- something changed it during this run)"
    [ -f "$f" ] || die "setuid install verification failed: $f does not exist or is not a regular file"
    local line uid perm mode_dec
    line=$(stat_uid_and_perm "$f")
    uid="${line%% *}"
    perm="${line##* }"
    mode_dec=$((8#$perm))
    [ "$uid" -eq 0 ] || die "setuid install verification failed: $f is owned by uid $uid, not root"
    [ $((mode_dec & 18)) -eq 0 ] || die "setuid install verification failed: $f is group- or world-writable (perm=$perm)"
}

module_dir="$root/modules/$namespace"

if [ "$setuid" = true ]; then
    # Harden the entire part of the ancestor chain this script owns, top-down
    # (root-most first: $root, then $root/modules, then $module_dir) -- BEFORE
    # anything else happens, in particular before the potentially slow build
    # below and well before the .exec/.signature files are ever produced. This
    # is what makes the whole --setuid flow TOCTOU-safe: by the time a binary
    # or signature file is ever written anywhere under $root, every directory
    # it could land in is already root-owned and non-group/world-writable, so
    # a non-root user who could write there before this run started (exactly
    # the misconfiguration this hardening exists to correct) no longer can by
    # the time there's anything here worth tampering with. This also doubles
    # as --setuid's own fail-fast "can a module directory even be created
    # here" check, same purpose as the plain `mkdir -p` the non-setuid branch
    # below uses.
    harden_setuid_owned_dir "$root"
    harden_setuid_owned_dir "$root/modules"
    harden_setuid_owned_dir "$module_dir"
else
    # Writability/creatability check on the target directory happens BEFORE
    # the (potentially slow, LTO release) build below, so a doomed install
    # fails fast instead of wasting a full build first. No privilege-widening
    # of any kind happens on this branch, so there's no ordering hazard here.
    if ! mkdir -p "$module_dir" 2>"$err_file"; then
        die "could not create module directory $module_dir: $(cat "$err_file") (check that you have write access to --root $root, or rerun with a --root you own -- this script never escalates privileges on its own)"
    fi
fi

if [ "$build_mode" = true ]; then
    echo "$script_name: building $pkg_name (release) from $crate_path..." >&2
    # Ask cargo itself where the built binary landed, rather than guessing a path
    # from CARGO_TARGET_DIR/target/release/<pkg_name>: that guess ignores
    # CARGO_BUILD_TARGET_DIR and a build.target-dir setting in
    # ~/.cargo/config.toml, is simply wrong for a crate that lives outside this
    # workspace (it builds into its own target/, not the workspace's), and -- worst
    # of all -- if a stale binary already happens to sit at the guessed path from
    # an earlier build, a guess-based script would silently install that instead of
    # noticing the real build didn't produce what it expected.
    # --message-format=json-render-diagnostics keeps normal human-readable
    # progress/diagnostics on stderr (so this still looks like an ordinary cargo
    # build to a human watching) while writing one JSON object per line to stdout,
    # which is what's parsed below.
    if ! cargo build --release --manifest-path "$manifest_path" --message-format=json-render-diagnostics >"$json_file"; then
        die "cargo build --release --manifest-path $manifest_path failed -- see cargo's own output above"
    fi

    # Pull out the one compiler-artifact message whose target is a "bin" and read
    # its "executable" field -- that's cargo's own authoritative answer to "what
    # binary did this build just produce, and where is it", regardless of any
    # target-dir configuration or workspace membership.
    bin_artifact_lines=$(grep '"reason":"compiler-artifact"' "$json_file" | grep '"kind":\[[^]]*"bin"[^]]*\]' || true)
    bin_count=0
    if [ -n "$bin_artifact_lines" ]; then
        bin_count=$(printf '%s\n' "$bin_artifact_lines" | grep -c '"executable":"[^"]')
    fi
    if [ "$bin_count" -eq 0 ]; then
        die "cargo build's own JSON output reported no built \"bin\" target executable for $pkg_name -- expected exactly one [[bin]] target (a plain native-command crate); check that $manifest_path defines one"
    elif [ "$bin_count" -gt 1 ]; then
        die "cargo build's own JSON output reported $bin_count built \"bin\" target executables for $pkg_name -- expected exactly one; this script doesn't know which one to install (does $manifest_path define more than one [[bin]]?)"
    fi
    bin_path=$(printf '%s\n' "$bin_artifact_lines" | grep -o '"executable":"[^"]*"' | sed -E 's/^"executable":"//; s/"$//')
    [ -n "$bin_path" ] || die "could not extract the built executable's path from cargo's own JSON output"
    [ -x "$bin_path" ] || die "cargo reported the built binary as $bin_path, but it's missing or not executable"
else
    bin_path="$binary_path"
fi

exec_dest="$module_dir/$name.exec"
signature_dest="$module_dir/$name.signature"

if [ "$setuid" = true ]; then
    # Both files are built in a private temp file under the already-hardened
    # $root, fully chowned/chmoded there, and only then renamed into
    # $module_dir -- see install_privileged's own doc comment for exactly why
    # this ordering is what closes the TOCTOU race an earlier version of this
    # script had. 4755: root-owned, setuid, same 755 base permissions the
    # non-setuid branch uses. The .signature file is also root-owned (required
    # for modules.rs's own discovery-time trust check, load_native_command_file)
    # but deliberately never given the setuid bit -- verify_exec_file only ever
    # inspects the .exec file's own mode for has_setuid_bit, and the .signature
    # file is never itself executed, so giving it the bit would be meaningless,
    # not just unnecessary.
    install_privileged "$bin_path" "$exec_dest" 4755
    install_privileged "$signature_path" "$signature_dest" 0644
else
    install_atomic "$bin_path" "$exec_dest" 755
    install_atomic "$signature_path" "$signature_dest" 644
fi

echo "$script_name: installed \$$namespace.$name -> $exec_dest" >&2

if [ "$setuid" = true ]; then
    # Genuine re-verification, not just "the chown/chmod/install commands
    # didn't error" -- re-stats everything this --setuid install just hardened
    # and only reports "verified" once that's actually confirmed.
    verify_hardened_dir "$module_dir"
    verify_hardened_dir "$root/modules"
    verify_hardened_dir "$root"
    verify_hardened_setuid_exec "$exec_dest"
    verify_hardened_signature "$signature_dest"

    echo "$script_name: $exec_dest installed and verified setuid-root; $module_dir, $root/modules, and $root verified root-owned and non-group/world-writable" >&2
fi
