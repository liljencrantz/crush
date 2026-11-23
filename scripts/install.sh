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

# Builds and installs one native-command crate's <name>.exec/<name>.signature
# pair into <root>/modules/<namespace>/. With setuid=true, chowns the
# installed .exec to root and sets the setuid bit -- requires running as
# root. This is a one-time admin action, not part of the shell's own
# runtime, so it doesn't defend against a concurrent attacker racing the
# install itself (see crush-lang/src/command/native_exec.rs for the shell's
# own, much more careful exec-time checks).
install_native_command() {
    local crate_path="$1" namespace="$2" root="$3" setuid="$4"
    # Checked first, before any build/mkdir work, so a doomed --setuid
    # install fails immediately with a clear reason instead of a
    # confusing "permission denied" from mkdir/chown partway through.
    if [ "$setuid" = true ] && [ "$(id -u)" -ne 0 ]; then
        die "a setuid install requires running this script as root, e.g.: sudo env \"PATH=\$PATH\" $script_path --setuid-upgrade $crate_path --namespace $namespace --root ${root:-/etc/crush}"
    fi
    # Not a TOCTOU defense (this script makes no claim to be one) -- a plain,
    # deterministic correctness check. crush's own exec-time eligibility
    # check (ancestors_are_setuid_safe in crush-lang/src/command/
    # native_exec.rs) refuses a setuid file outright if ANY directory above
    # it is a symlink, by design, with no exception. /etc is always a
    # symlink to /private/etc on macOS, so a --setuid install under the
    # default /etc/crush there LOOKS correct (right owner, right mode) but
    # crush will never actually treat it as setuid-eligible -- a silent,
    # inert setuid bit, exactly the "looks like it worked" failure mode this
    # script elsewhere refuses to produce. Fix: build crush itself with a
    # CRUSH_SYSCONFDIR that isn't under a symlink (e.g. /usr/local/etc; see
    # README.md's "Overriding the system config directory"), and pass the
    # matching --root here.
    if [ "$setuid" = true ]; then
        local check_dir="${root:-/etc/crush}"
        while :; do
            check_dir=$(dirname "$check_dir")
            [ -L "$check_dir" ] && die "--setuid refused: $check_dir is a symlink -- crush's own exec-time check (ancestors_are_setuid_safe) refuses a symlinked ancestor outright, so a setuid install under $root would never actually be honored by crush despite looking correct. On macOS, /etc is always a symlink to /private/etc, so the default --root (/etc/crush) can never work for --setuid. Build crush with a non-default CRUSH_SYSCONFDIR instead (e.g. /usr/local/etc -- see README.md's \"Overriding the system config directory\"), and pass the matching --root here."
            [ "$check_dir" = "/" ] && break
        done
    fi
    local manifest="$crate_path/Cargo.toml"
    [ -f "$manifest" ] || die "no Cargo.toml in $crate_path"
    local pkg_name name signature_path
    pkg_name=$(toml_get "$manifest" "package" "name")
    name="${pkg_name#native-}"
    signature_path="$crate_path/$name.signature"
    [ -f "$signature_path" ] || die "missing signature file: $signature_path"

    # Mirrors crush's own per-user config-dir resolution (config_dir() in
    # crush-lang/src/interactive/mod.rs).
    [ -n "$root" ] || root="${XDG_CONFIG_HOME:-$HOME/.config}/crush"
    [ "$(basename "$root")" != "modules" ] \
        || die "--root ($root) looks like a modules/ directory -- pass the directory that contains modules/ instead"
    local module_dir="$root/modules/$namespace"
    mkdir -p "$module_dir" || die "could not create $module_dir -- check you have write access to $root"

    info "building $pkg_name (release)..."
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

    local exec_dest="$module_dir/$name.exec" signature_dest="$module_dir/$name.signature"
    cp "$bin_path" "$exec_dest"
    cp "$signature_path" "$signature_dest"
    chmod 755 "$exec_dest"
    chmod 644 "$signature_dest"

    if [ "$setuid" = true ]; then
        # Owner only, not "root:root" -- not every platform has a group
        # named "root" (macOS's is "wheel"). The mode below already
        # excludes group/other write, so the group doesn't need to be root.
        chown root "$exec_dest" "$signature_dest"
        chmod 4755 "$exec_dest"
        info "installed \$$namespace.$name -> $exec_dest (setuid-root)"
    else
        info "installed \$$namespace.$name -> $exec_dest"
    fi
}

# --install / --setuid-upgrade <crate-dir> --namespace <ns> [--root <dir>]:
# the direct, single-command path to install (or re-install) just one
# native-command crate, rather than the full toolchain-check-and-build-
# everything flow below. --setuid-upgrade is what a plain run prints as a
# follow-up for anyone who wants one native command installed system-wide
# and setuid-root; --install is the plain, per-user equivalent.
case "${1:-}" in
    --install|--setuid-upgrade)
        mode="$1"; shift
        crate_path="" namespace="" root=""
        [ "$mode" = "--setuid-upgrade" ] && root="/etc/crush"
        while [ $# -gt 0 ]; do
            case "$1" in
                --namespace) namespace="$2"; shift 2 ;;
                --root) root="$2"; shift 2 ;;
                *) [ -z "$crate_path" ] && crate_path="$1" || die "unrecognized argument: $1"; shift ;;
            esac
        done
        [ -n "$crate_path" ] && [ -n "$namespace" ] || { usage >&2; die "$mode requires a crate directory and --namespace"; }
        install_native_command "$crate_path" "$namespace" "$root" "$([ "$mode" = "--setuid-upgrade" ] && echo true || echo false)"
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

    install_native_command "$member_dir" "$namespace" "" false
    installed=$((installed + 1))

    if [ "$setuid" = true ]; then
        info "  \$$namespace.$name can also run setuid-root, so it can see every user's processes, not just yours -- installing that now (may prompt for your password via sudo)..."
        if ! sudo env "PATH=$PATH" "$script_path" --setuid-upgrade "$member_dir" --namespace "$namespace"; then
            info "  could not install \$$namespace.$name setuid-root (see sudo's own output above) -- it's still installed and working for you without that upgrade. Retry later with: sudo env \"PATH=\$PATH\" $script_path --setuid-upgrade '$member_dir' --namespace '$namespace'"
        fi
    fi
done < <(toml_get_array "$root_manifest" "workspace" "members")

info "done -- $installed native command(s) installed"
