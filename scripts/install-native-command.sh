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
#
# Flag names/meanings deliberately mirror `cargo install`'s own:
#   --path <crate-dir>   Local crate directory to build (like `cargo install --path`).
#   --namespace <ns>     Module-directory namespace to install under, e.g. "host"
#                        (so the command becomes reachable as $host.<name>). There's
#                        no way to derive this from the crate alone, so it's required.
#   --root <dir>         Module-tree root (default: $HOME/.config/crush). Mirrors
#                        `cargo install --root`'s own meaning, applied to crush's
#                        module-tree convention instead of a bin/ directory. Point
#                        this at /etc/crush for a system-wide install -- if that
#                        requires privileges this invocation doesn't have, the
#                        script fails with a plain permissions error rather than
#                        trying to escalate on its own.
#   --name <name>        Final command name -- what the installed .exec/.signature
#                        files are named, and what the canonical .signature file is
#                        expected to be named inside the crate (e.g.
#                        native-procs/procs.signature, not
#                        native-procs/native-procs.signature). Default: the crate's
#                        own package name with a leading "native-" stripped, e.g.
#                        native-procs -> procs.
set -euo pipefail

script_name=$(basename "$0")

usage() {
    cat >&2 <<EOF
Usage: $script_name --path <crate-dir> --namespace <namespace> [--root <dir>] [--name <name>]

  --path <crate-dir>   Local native-command crate directory to build (required).
  --namespace <ns>     Module-directory namespace to install under, e.g. "host" (required).
  --root <dir>         Module-tree root. Default: \$HOME/.config/crush
  --name <name>        Final command name. Default: the crate's package name with
                       a leading "native-" prefix stripped.
EOF
}

die() {
    echo "$script_name: error: $*" >&2
    exit 1
}

crate_path=""
namespace=""
root="${HOME:-}/.config/crush"
name=""

while [ $# -gt 0 ]; do
    case "$1" in
        --path)
            [ $# -ge 2 ] || die "--path requires an argument"
            crate_path="$2"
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

[ -n "$crate_path" ] || { usage; die "--path is required"; }
[ -n "$namespace" ] || { usage; die "--namespace is required"; }

[ -d "$crate_path" ] || die "crate directory not found: $crate_path"
manifest_path="$crate_path/Cargo.toml"
[ -f "$manifest_path" ] || die "no Cargo.toml found in crate directory: $crate_path"

# Package name, read out of the crate's own [package] section (not any later
# section, e.g. a renamed dependency's own "name = ..." line) -- this is the
# binary filename cargo produces by default (no [[bin]] override), used below to
# locate the built binary.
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

signature_path="$crate_path/$name.signature"
[ -f "$signature_path" ] || die "missing signature file: $signature_path (expected the crate to ship its own canonical <name>.signature file)"

echo "$script_name: building $pkg_name (release) from $crate_path..." >&2
if ! cargo build --release --manifest-path "$manifest_path"; then
    die "cargo build --release --manifest-path $manifest_path failed -- see cargo's own output above"
fi

# Resolve this script's own real directory (portable: works even if invoked
# through a symlink), so the workspace's shared target directory can be found
# relative to it without depending on the caller's current directory.
resolve_script_dir() {
    local source="${BASH_SOURCE[0]}"
    while [ -h "$source" ]; do
        local dir
        dir="$(cd -P "$(dirname "$source")" && pwd)"
        source="$(readlink "$source")"
        case "$source" in
            /*) ;;
            *) source="$dir/$source" ;;
        esac
    done
    cd -P "$(dirname "$source")" && pwd
}
script_dir="$(resolve_script_dir)"
repo_root="$(cd -P "$script_dir/.." && pwd)"

target_dir="${CARGO_TARGET_DIR:-$repo_root/target}"
bin_path="$target_dir/release/$pkg_name"
[ -x "$bin_path" ] || die "built binary not found or not executable: $bin_path (expected cargo to produce this from package $pkg_name)"

err_file=$(mktemp "${TMPDIR:-/tmp}/install-native-command.XXXXXX")
trap 'rm -f "$err_file"' EXIT

module_dir="$root/modules/$namespace"
if ! mkdir -p "$module_dir" 2>"$err_file"; then
    die "could not create module directory $module_dir: $(cat "$err_file") (check that you have write access to --root $root, or rerun with a --root you own -- this script never escalates privileges on its own)"
fi

exec_dest="$module_dir/$name.exec"
if ! cp "$bin_path" "$exec_dest" 2>"$err_file"; then
    die "could not copy $bin_path to $exec_dest: $(cat "$err_file")"
fi
chmod +x "$exec_dest" || die "could not make $exec_dest executable"

signature_dest="$module_dir/$name.signature"
if ! cp "$signature_path" "$signature_dest" 2>"$err_file"; then
    die "could not copy $signature_path to $signature_dest: $(cat "$err_file")"
fi

echo "$script_name: installed \$$namespace.$name -> $exec_dest" >&2
