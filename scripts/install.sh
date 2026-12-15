#!/usr/bin/env bash
#
# One-command install for crush: checks/bootstraps a Rust toolchain, builds
# and installs crush itself (cargo build --release && cargo install
# --path .), then builds and installs every native-command crate in the
# workspace (any [workspace] member whose Cargo.toml has a
# [package.metadata.native-command] table, e.g. { namespace = "host",
# setuid = true }) into crush's per-user module directory.
#
# Run as yourself, not root/sudo. Every native command is installed
# per-user first, without the setuid bit, so it works immediately even if
# the next step below fails or is declined. For any native command that
# also wants a system-wide, setuid-root install (e.g. so $host.procs can
# see every user's processes, not just yours), this script then shells
# out to `sudo` itself for that one step -- prompting for your password
# if needed -- so the whole install happens in this one run.
#
# Security model: `cargo build` is never run as root, for ANY installation
# tier, including the setuid one. Building a Rust project isn't inert -- it
# executes build.rs scripts, proc-macros, and anything a project-local
# .cargo/config.toml names (rustc-wrapper, custom linker) as whoever runs
# the build -- so the build always happens as an unprivileged user (see
# build_native_command below). The ONLY action this script ever performs as
# root is install_setuid_copy: taking an already-built binary and signature
# file and atomically installing them (chown root, chmod 4755, then rename
# into place) -- no compilation, no script execution, nothing Turing-complete
# runs as root. A --setuid-upgrade invoked as root (whether via `sudo` or a
# literal root login) re-derives an unprivileged user to build as --
# preferring $SUDO_USER when set, otherwise falling back to the target
# crate directory's own owner -- and runs the actual build as that user via
# `sudo -u`/de-escalation, before ever touching anything as root itself.
#
# Usage:
#   scripts/install.sh [--help]
#   scripts/install.sh --install <crate-dir> --namespace <ns> [--root <dir>]
#   scripts/install.sh --setuid-upgrade <crate-dir> --namespace <ns> [--root <dir>]
set -euo pipefail

script_name=$(basename "$0")
script_path=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/$(basename "${BASH_SOURCE[0]}")
repo_root=$(cd "$(dirname "$script_path")/.." && pwd)
root_manifest="$repo_root/Cargo.toml"

usage() {
    cat <<EOF
Usage: $script_name [--help]
   or: $script_name --install <crate-dir> --namespace <ns> [--root <dir>]
   or: $script_name --setuid-upgrade <crate-dir> --namespace <ns> [--root <dir>]

With no arguments: checks for a Rust toolchain (bootstrapping one via
rustup if missing or too old), builds and installs crush itself, then
builds and installs every native-command crate in the workspace,
per-user. Run as yourself, not root/sudo.

--install <crate-dir> --namespace <ns> [--root <dir>]
    Builds and installs just one native-command crate, per-user
    (--root defaults to \$XDG_CONFIG_HOME/crush or \$HOME/.config/crush).

--setuid-upgrade <crate-dir> --namespace <ns> [--root <dir>]
    Builds and installs one native-command crate system-wide,
    setuid-root (--root defaults to /etc/crush). Requires running as
    root -- this is the exact command the plain run above prints for you.
    The build itself still happens as an unprivileged user (preferring
    \$SUDO_USER, else the crate directory's own owner) -- only the final
    chown/chmod/placement of the already-built binary runs as root.
EOF
}

die() { echo "$script_name: error: $*" >&2; exit 1; }
info() { echo "$script_name: $*" >&2; }

# Extracts a key's value from one specific TOML table ($2, dotted, no
# brackets) in a Cargo.toml file ($1).
toml_get() {
    awk -v section="[$2]" -v key="$3" '
        $0 == section { in_sec = 1; next }
        /^\[/ { in_sec = 0 }
        in_sec && $0 ~ "^[[:space:]]*" key "[[:space:]]*=" {
            line = $0
            sub("^[^=]*=[[:space:]]*", "", line)
            if (match(line, /^"[^"]*"/)) print substr(line, 2, RLENGTH - 2)
            else { sub(/[[:space:]]*(#.*)?[[:space:]]*$/, "", line); print line }
            exit
        }
    ' "$1"
}

# Like toml_get, but for a multi-line array of strings, e.g. [workspace]
# members = [ "a", "b", ... ].
toml_get_array() {
    awk -v section="[$2]" -v key="$3" '
        $0 == section { in_sec = 1; next }
        /^\[/ { in_sec = 0 }
        in_sec && !in_arr && $0 ~ "^[[:space:]]*" key "[[:space:]]*=" { in_arr = 1 }
        in_sec && in_arr {
            line = $0
            while (match(line, /"[^"]*"/)) {
                print substr(line, RSTART + 1, RLENGTH - 2)
                line = substr(line, RSTART + RLENGTH)
            }
            if (line ~ /\]/) in_arr = 0
        }
    ' "$1"
}

has_toml_section() {
    awk -v section="[$2]" '$0 == section { found = 1; exit } END { exit !found }' "$1"
}

# True if version $1 >= version $2, both "X.Y.Z"-ish. No `sort -V` (GNU-only;
# this needs to work on macOS's BSD toolchain too).
version_ge() {
    local -a av bv
    IFS=. read -r -a av <<<"$1"
    IFS=. read -r -a bv <<<"$2"
    local i
    for i in 0 1 2; do
        local a="${av[i]:-0}" b="${bv[i]:-0}"
        a="${a%%[^0-9]*}"; a="${a:-0}"
        b="${b%%[^0-9]*}"; b="${b:-0}"
        ((10#$a > 10#$b)) && return 0
        ((10#$a < 10#$b)) && return 1
    done
    return 0
}

# Default install name for a native-command crate: its package name with a
# leading "native-" prefix stripped, e.g. native-procs -> procs.
command_name_of() {
    local pkg_name
    pkg_name=$(toml_get "$1/Cargo.toml" "package" "name")
    printf '%s\n' "${pkg_name#native-}"
}

# Prints the owning username of path $1, trying GNU stat's syntax first
# (Linux) and falling back to BSD stat's (macOS) -- there's no portable
# `stat` flag spelling across the two.
owner_of() {
    stat -c '%U' "$1" 2>/dev/null || stat -f '%Su' "$1" 2>/dev/null
}

# Builds one native-command crate's release binary and locates its
# .signature file, entirely as the invoking user. This is the ONLY place in
# this script that ever invokes `cargo build` (or anything else that runs
# a crate's own build.rs/proc-macros/a project-local .cargo/config.toml's
# rustc-wrapper) -- it refuses outright to run as root, so that property
# holds everywhere else below too. On success, prints the built binary's
# own path and the signature file's path, one per line, to stdout.
build_native_command() {
    local crate_path="$1"
    [ "$(id -u)" -ne 0 ] \
        || die "refusing to build $crate_path as root -- building a Rust project executes build.rs/proc-macros/a project-local .cargo/config.toml's rustc-wrapper as whoever runs the build; it must run as an unprivileged user"
    local manifest="$crate_path/Cargo.toml"
    [ -f "$manifest" ] || die "no Cargo.toml in $crate_path"
    local pkg_name name signature_path
    pkg_name=$(toml_get "$manifest" "package" "name")
    name="${pkg_name#native-}"
    signature_path="$crate_path/$name.signature"
    # Checked after the build below, not here: most crates' own .signature
    # file is a static, checked-in file that already exists either way, but
    # a crate whose output schema genuinely differs by platform (e.g.
    # native-threads, see its own build.rs) generates it fresh as part of
    # that same build -- it may not exist yet on a clean checkout.

    info "building $pkg_name (release) as $(id -un)..."
    # Ask cargo where it put the binary rather than guessing target/release/
    # <pkg_name>: that guess ignores a non-default target-dir and can
    # silently pick up a stale binary from an earlier build.
    local json_file bin_path
    json_file=$(mktemp)
    cargo build --release --manifest-path "$manifest" --message-format=json-render-diagnostics >"$json_file" \
        || { rm -f "$json_file"; die "cargo build --release --manifest-path $manifest failed -- see its own output above"; }
    bin_path=$(grep '"reason":"compiler-artifact"' "$json_file" | grep '"kind":\[[^]]*"bin"[^]]*\]' \
        | grep -o '"executable":"[^"]*"' | sed -E 's/^"executable":"//; s/"$//' | head -n1)
    rm -f "$json_file"
    [ -n "$bin_path" ] || die "could not find a built \"bin\" target executable for $pkg_name in cargo's own output"
    [ -f "$signature_path" ] || die "missing signature file: $signature_path (if this crate's own build.rs generates it, the build above should have just created it)"

    printf '%s\n%s\n' "$bin_path" "$signature_path"
}

# Copies an already-built binary+signature pair into
# <module_dir>/<name>.exec and <name>.signature, as the invoking user --
# no privilege change, no chown. Used for the per-user (non-setuid) tier,
# where there is no privilege boundary to cross at all.
install_user_copy() {
    local bin_path="$1" signature_path="$2" module_dir="$3" name="$4"
    local exec_dest="$module_dir/$name.exec" signature_dest="$module_dir/$name.signature"
    cp "$bin_path" "$exec_dest"
    cp "$signature_path" "$signature_dest"
    chmod 755 "$exec_dest"
    chmod 644 "$signature_dest"
}

# The ONLY code in this script that ever runs as root, and the only
# privileged step at all: takes an already-built binary+signature pair
# (built unprivileged -- see build_native_command above) and installs it
# into <module_dir>, root-owned and setuid, atomically. Never
# chmod/chown/overwrite the destination path in place -- that could hand a
# torn, partially-written, or momentarily world-writable/setuid binary to
# a concurrent reader (e.g. a process that already opened the old file via
# a verified fd). Instead: copy to a temp file in the SAME directory as
# the destination, chown+chmod the temp file, then atomically rename it
# into place (rename is atomic within one filesystem). This is a one-time
# admin action, not part of the shell's own runtime, so it doesn't defend
# against a concurrent attacker racing the install itself beyond that (see
# crush-lang/src/command/native_exec.rs for the shell's own, much more
# careful exec-time checks).
install_setuid_copy() {
    local bin_path="$1" signature_path="$2" module_dir="$3" name="$4"
    local exec_dest="$module_dir/$name.exec" signature_dest="$module_dir/$name.signature"
    local exec_tmp signature_tmp
    exec_tmp=$(mktemp "$module_dir/.$name.exec.XXXXXX")
    signature_tmp=$(mktemp "$module_dir/.$name.signature.XXXXXX")
    cp "$bin_path" "$exec_tmp"
    cp "$signature_path" "$signature_tmp"
    # Owner only, not "root:root" -- not every platform has a group named
    # "root" (macOS's is "wheel"). The mode below already excludes
    # group/other write, so the group doesn't need to be root.
    chown root "$exec_tmp" "$signature_tmp"
    chmod 4755 "$exec_tmp"
    chmod 644 "$signature_tmp"
    mv -f "$exec_tmp" "$exec_dest"
    mv -f "$signature_tmp" "$signature_dest"
}

# Builds (as the invoking user) and installs one native-command crate
# per-user, no privilege change involved anywhere.
install_user() {
    local crate_path="$1" namespace="$2" root="$3"
    # Mirrors crush's own per-user config-dir resolution (config_dir() in
    # crush-lang/src/interactive/mod.rs).
    [ -n "$root" ] || root="${XDG_CONFIG_HOME:-$HOME/.config}/crush"
    [ "$(basename "$root")" != "modules" ] \
        || die "--root ($root) looks like a modules/ directory -- pass the directory that contains modules/ instead"
    local name module_dir build_output bin_path signature_path
    name=$(command_name_of "$crate_path")
    module_dir="$root/modules/$namespace"
    mkdir -p "$module_dir" || die "could not create $module_dir -- check you have write access to $root"

    build_output=$(build_native_command "$crate_path") || die "build failed -- see its own output above"
    bin_path=$(printf '%s\n' "$build_output" | sed -n '1p')
    signature_path=$(printf '%s\n' "$build_output" | sed -n '2p')
    install_user_copy "$bin_path" "$signature_path" "$module_dir" "$name"
    info "installed \$$namespace.$name -> $module_dir/$name.exec"
}

# Builds (as an unprivileged user, NEVER as root -- see build_native_command)
# and installs one native-command crate system-wide, setuid-root. Requires
# running as root itself (for the final chown/chmod/placement only).
install_setuid() {
    local crate_path="$1" namespace="$2" root="$3"
    [ -n "$root" ] || root="/etc/crush"
    [ "$(basename "$root")" != "modules" ] \
        || die "--root ($root) looks like a modules/ directory -- pass the directory that contains modules/ instead"
    # Checked first, before any build/mkdir work, so a doomed --setuid
    # install fails immediately with a clear reason instead of a
    # confusing "permission denied" partway through.
    [ "$(id -u)" -eq 0 ] \
        || die "a setuid install requires running this script as root, e.g.: sudo env \"PATH=\$PATH\" $script_path --setuid-upgrade $crate_path --namespace $namespace --root $root"

    # The build itself must never run as root (see build_native_command's
    # own doc comment) -- so re-derive an unprivileged user to run it as,
    # even though this function itself is running as root. Prefer
    # $SUDO_USER (set by `sudo` itself, so it names whoever actually
    # invoked this): falls back to the target crate directory's own owner
    # for the case of a literal root login/shell with no $SUDO_USER (e.g.
    # a container's default root user) invoking this directly.
    local build_user="${SUDO_USER:-}"
    [ -n "$build_user" ] || build_user=$(owner_of "$crate_path")
    [ -n "$build_user" ] && [ "$build_user" != "root" ] \
        || die "could not determine an unprivileged user to build $crate_path as (neither \$SUDO_USER nor the crate directory's own owner give one that isn't root) -- building as root is refused; invoke this via sudo as the unprivileged user who should own the build, or make sure $crate_path is owned by that user"

    local name module_dir build_output bin_path signature_path
    name=$(command_name_of "$crate_path")
    module_dir="$root/modules/$namespace"

    # Forward PATH always (so the de-escalated build can find cargo at
    # all); also forward RUSTUP_HOME/CARGO_HOME when the invoking
    # environment set them -- most rustup installs don't (they resolve
    # ~/.rustup / ~/.cargo off whichever user's $HOME `sudo -u` itself
    # already switches to), but a system-wide toolchain install that
    # points them somewhere shared needs them preserved to be found at
    # all, same spirit as forwarding PATH itself.
    local -a env_args=("PATH=$PATH")
    [ -z "${RUSTUP_HOME:-}" ] || env_args+=("RUSTUP_HOME=$RUSTUP_HOME")
    [ -z "${CARGO_HOME:-}" ] || env_args+=("CARGO_HOME=$CARGO_HOME")

    info "building $(basename "$crate_path") (release) as $build_user, never as root..."
    build_output=$(sudo -u "$build_user" env "${env_args[@]}" "$script_path" --build-only "$crate_path") \
        || die "unprivileged build (as $build_user) failed -- see its own output above"
    bin_path=$(printf '%s\n' "$build_output" | sed -n '1p')
    signature_path=$(printf '%s\n' "$build_output" | sed -n '2p')
    [ -n "$bin_path" ] && [ -f "$bin_path" ] \
        || die "internal error: unprivileged build did not report a usable binary path"
    [ -n "$signature_path" ] && [ -f "$signature_path" ] \
        || die "internal error: unprivileged build did not report a usable signature path"

    mkdir -p "$module_dir" || die "could not create $module_dir"
    install_setuid_copy "$bin_path" "$signature_path" "$module_dir" "$name"
    info "installed \$$namespace.$name -> $module_dir/$name.exec (setuid-root)"
}

# --install / --setuid-upgrade <crate-dir> --namespace <ns> [--root <dir>]:
# the direct, single-command path to install (or re-install) just one
# native-command crate, rather than the full toolchain-check-and-build-
# everything flow below. --setuid-upgrade is what a plain run prints as a
# follow-up for anyone who wants one native command installed system-wide
# and setuid-root; --install is the plain, per-user equivalent.
#
# --build-only <crate-dir> is internal, not meant to be run directly: it's
# how install_setuid (above) gets a crate built as an unprivileged user
# (via `sudo -u <user> ... "$script_path" --build-only ...`) while it itself
# keeps running as root -- see build_native_command's own doc comment for
# why that split exists at all.
case "${1:-}" in
    --build-only)
        shift
        crate_path="${1:-}"
        [ -n "$crate_path" ] || die "--build-only requires a crate directory"
        build_native_command "$crate_path"
        exit 0
        ;;
    --install|--setuid-upgrade)
        mode="$1"; shift
        crate_path="" namespace="" root=""
        while [ $# -gt 0 ]; do
            case "$1" in
                --namespace) namespace="$2"; shift 2 ;;
                --root) root="$2"; shift 2 ;;
                *) [ -z "$crate_path" ] && crate_path="$1" || die "unrecognized argument: $1"; shift ;;
            esac
        done
        [ -n "$crate_path" ] && [ -n "$namespace" ] || { usage >&2; die "$mode requires a crate directory and --namespace"; }
        if [ "$mode" = "--setuid-upgrade" ]; then
            install_setuid "$crate_path" "$namespace" "$root"
        else
            install_user "$crate_path" "$namespace" "$root"
        fi
        exit 0
        ;;
esac

for arg in "$@"; do
    case "$arg" in
        -h|--help) usage; exit 0 ;;
        *) usage >&2; die "unrecognized argument: $arg" ;;
    esac
done

[ "$(id -u)" -ne 0 ] || die "run this as yourself, not as root/sudo -- for a system-wide setuid install of one native command, use --setuid-upgrade under sudo (see --help)"

required_rust_version=$(toml_get "$root_manifest" "package" "rust-version")
[ -n "$required_rust_version" ] || die "could not read package.rust-version from $root_manifest"

if command -v rustc >/dev/null 2>&1; then
    rustc_version=$(rustc --version | awk '{print $2}')
fi
if [ -n "${rustc_version:-}" ] && version_ge "$rustc_version" "$required_rust_version"; then
    info "found rustc $rustc_version (>= required $required_rust_version) -- toolchain OK"
else
    info "no Rust toolchain new enough found (need >= $required_rust_version) -- bootstrapping one via rustup"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain stable \
        || die "rustup bootstrap failed -- see its own output above"
    # shellcheck disable=SC1091
    . "$HOME/.cargo/env"
    command -v rustc >/dev/null 2>&1 || die "rustup bootstrap appeared to succeed, but rustc still isn't on PATH -- open a new shell and re-run this script"
    info "bootstrapped rustc $(rustc --version | awk '{print $2}')"
fi

info "building and installing crush itself (cargo build --release && cargo install --path .)..."
(cd "$repo_root" && cargo build --release && cargo install --path .) \
    || die "cargo build --release / cargo install --path . failed -- see its own output above"

installed=0
while IFS= read -r member; do
    [ -n "$member" ] || continue
    member_dir="$repo_root/$member"
    manifest="$member_dir/Cargo.toml"
    [ -f "$manifest" ] || die "workspace member '$member' has no Cargo.toml at $manifest"
    has_toml_section "$manifest" "package.metadata.native-command" || continue

    namespace=$(toml_get "$manifest" "package.metadata.native-command" "namespace")
    [ -n "$namespace" ] || die "$manifest: package.metadata.native-command.namespace is missing"
    setuid=$(toml_get "$manifest" "package.metadata.native-command" "setuid")
    name=$(command_name_of "$member_dir")

    # `os` (optional) restricts a command to one platform, e.g. "linux" for one that
    # reads the systemd journal; compared against `uname -s`, lowercased.
    os=$(toml_get "$manifest" "package.metadata.native-command" "os")
    if [ -n "$os" ] && [ "$os" != "$(uname -s | tr '[:upper:]' '[:lower:]')" ]; then
        info "skipping \$$namespace.$name: it's only for $os"
        continue
    fi

    install_user "$member_dir" "$namespace" ""
    installed=$((installed + 1))

    if [ "$setuid" = true ]; then
        info "  \$$namespace.$name can also run setuid-root, so it can see every user's processes, not just yours -- installing that now (may prompt for your password via sudo)..."
        if sudo env "PATH=$PATH" "$script_path" --setuid-upgrade "$member_dir" --namespace "$namespace"; then
            # The per-user copy just installed above would otherwise
            # permanently SHADOW the system-wide, setuid copy that sudo call
            # just installed: crush's own module-merge rule makes a
            # per-user entry win over a system-wide one on a name collision
            # (crush-lang/src/modules.rs), so leaving it in place would mean
            # this user's own crush never sees the elevated behavior they
            # just asked for, despite every step above reporting success.
            # Only removed AFTER the privileged install is confirmed to have
            # succeeded -- never before, so a failed upgrade never costs the
            # user their only working (non-setuid) copy.
            user_root="${XDG_CONFIG_HOME:-$HOME/.config}/crush"
            rm -f "$user_root/modules/$namespace/$name.exec" "$user_root/modules/$namespace/$name.signature"
        else
            info "  could not install \$$namespace.$name setuid-root (see sudo's own output above) -- it's still installed and working for you without that upgrade. Retry later with: sudo env \"PATH=\$PATH\" $script_path --setuid-upgrade '$member_dir' --namespace '$namespace'"
        fi
    fi
done < <(toml_get_array "$root_manifest" "workspace" "members")

info "done -- $installed native command(s) installed"
