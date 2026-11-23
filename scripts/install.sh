#!/usr/bin/env bash
#
# One-command install for crush: checks/bootstraps a Rust toolchain, builds
# and installs crush itself (cargo build --release && cargo install
# --path .), then installs every native-command crate in the workspace
# (any [workspace] member whose Cargo.toml has a
# [package.metadata.native-command] table, e.g. { namespace = "host",
# setuid = true }) via scripts/install-native-command.sh.
#
# Run as yourself, not root/sudo: every native command is installed
# per-user, without the setuid bit even if it declares setuid = true, so
# it works immediately. For a system-wide, setuid install of a command
# that wants one (e.g. so $host.procs can see every user's processes),
# run scripts/install-native-command.sh yourself under sudo afterward --
# this script prints the exact command for each one it finds.
set -euo pipefail

script_name=$(basename "$0")
script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
repo_root=$(cd "$script_dir/.." && pwd)
root_manifest="$repo_root/Cargo.toml"
install_native_command_sh="$script_dir/install-native-command.sh"

usage() {
    cat <<EOF
Usage: $script_name [--help]

Checks for a Rust toolchain (bootstrapping one via rustup if missing or
too old), builds and installs crush itself, then installs every
native-command crate in the workspace. Run as yourself, not via sudo --
see the comment at the top of this script for the setuid upgrade path.
EOF
}

for arg in "$@"; do
    case "$arg" in
        -h|--help) usage; exit 0 ;;
        *) usage >&2; echo "$script_name: error: unrecognized argument: $arg" >&2; exit 1 ;;
    esac
done

die() { echo "$script_name: error: $*" >&2; exit 1; }
info() { echo "$script_name: $*" >&2; }

[ "$(id -u)" -ne 0 ] || die "run this as yourself, not as root/sudo -- for a system-wide, setuid install of a specific native command, run scripts/install-native-command.sh yourself under sudo afterward (see its own --help)"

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
    pkg_name=$(toml_get "$manifest" "package" "name")
    name="${pkg_name#native-}"

    info "installing \$$namespace.$name..."
    "$install_native_command_sh" --path "$member_dir" --namespace "$namespace"
    installed=$((installed + 1))

    if [ "$setuid" = true ]; then
        info "  \$$namespace.$name can also be installed system-wide, setuid-root (so it can see every user's processes, not just yours):"
        info "    sudo $install_native_command_sh --path '$member_dir' --namespace '$namespace' --root /etc/crush --setuid"
    fi
done < <(toml_get_array "$root_manifest" "workspace" "members")

info "done -- $installed native command(s) installed"
