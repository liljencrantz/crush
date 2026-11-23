#!/usr/bin/env bash
#
# Installs a native-command crate (its own <name>.exec binary plus
# <name>.signature file) into a crush module directory, so crush's module
# discovery finds it. `cargo install --path .` only installs the crush
# binary itself; this bridges the gap for everything else.
#
# Usage:
#   scripts/install-native-command.sh --path <crate-dir> --namespace <ns> [--root <dir>] [--name <name>] [--setuid]
#   scripts/install-native-command.sh --binary <exec> --signature <file> --namespace <ns> --name <name> [--root <dir>] [--setuid]
#
# --path        Crate directory to build. Either this or --binary is required.
# --binary      Already-built binary to install instead of building --path.
#               Requires --name and --signature too (no crate to infer them from).
# --signature   Signature file to install. Defaults to <path>/<name>.signature.
# --namespace   Module namespace, e.g. "host" (command becomes $host.<name>).
# --root        Crush config directory (the one directly containing modules/).
#               Default: $XDG_CONFIG_HOME/crush, else $HOME/.config/crush.
#               Use --root /etc/crush for a system-wide install.
# --name        Command name. Default: crate's package name with a leading
#               "native-" stripped (native-procs -> procs).
# --setuid      Install the .exec file setuid-root -- what lets a command
#               like procs see every user's processes, not just its own.
#               Requires running this script as root; chowns the installed
#               files to root. This script does not harden --root's own
#               ancestor directories -- point --setuid at a real system
#               directory (e.g. /etc/crush), not a user's home directory.
set -euo pipefail

script_name=$(basename "$0")

usage() {
    cat <<EOF
Usage: $script_name --path <crate-dir> --namespace <ns> [--root <dir>] [--name <name>] [--setuid]
   or: $script_name --binary <exec> --signature <file> --namespace <ns> --name <name> [--root <dir>] [--setuid]
EOF
}

die() { echo "$script_name: error: $*" >&2; exit 1; }

crate_path="" namespace="" root="" name="" binary_path="" signature_path="" setuid=false

while [ $# -gt 0 ]; do
    case "$1" in
        --path) crate_path="$2"; shift 2 ;;
        --binary) binary_path="$2"; shift 2 ;;
        --signature) signature_path="$2"; shift 2 ;;
        --namespace) namespace="$2"; shift 2 ;;
        --root) root="$2"; shift 2 ;;
        --name) name="$2"; shift 2 ;;
        --setuid) setuid=true; shift ;;
        -h|--help) usage; exit 0 ;;
        *) usage >&2; die "unrecognized argument: $1" ;;
    esac
done

[ -n "$namespace" ] || die "--namespace is required"
[ -n "$crate_path" ] || [ -n "$binary_path" ] || die "either --path or --binary is required"
if [ "$setuid" = true ] && [ "$(id -u)" -ne 0 ]; then
    die "--setuid requires running this script as root, e.g.: sudo $script_name ... --setuid"
fi

build_mode=true
if [ -n "$binary_path" ]; then
    build_mode=false
    [ -n "$name" ] || die "--name is required with --binary"
    [ -n "$signature_path" ] || die "--signature is required with --binary"
    [ -x "$binary_path" ] || die "binary not found or not executable: $binary_path"
fi

if [ -n "$crate_path" ]; then
    manifest="$crate_path/Cargo.toml"
    [ -f "$manifest" ] || die "no Cargo.toml in $crate_path"
    pkg_name=$(awk '
        /^\[package\]/ { in_pkg = 1; next }
        /^\[/ { in_pkg = 0 }
        in_pkg && /^[[:space:]]*name[[:space:]]*=/ {
            match($0, /"[^"]*"/); print substr($0, RSTART + 1, RLENGTH - 2); exit
        }' "$manifest")
    [ -n "$pkg_name" ] || die "could not determine package name from $manifest"
    [ -n "$name" ] || name="${pkg_name#native-}"
    [ -n "$signature_path" ] || signature_path="$crate_path/$name.signature"
fi

[ -n "$name" ] || die "could not determine --name (pass it explicitly)"
[ -f "$signature_path" ] || die "missing signature file: $signature_path"

# Mirrors crush's own per-user config-dir resolution (config_dir() in
# crush-lang/src/interactive/mod.rs): $XDG_CONFIG_HOME/crush if set, else
# $HOME/.config/crush.
[ -n "$root" ] || root="${XDG_CONFIG_HOME:-$HOME/.config}/crush"
[ "$(basename "$root")" != "modules" ] || die "--root ($root) looks like a modules/ directory -- pass the directory that contains modules/ instead"

module_dir="$root/modules/$namespace"
mkdir -p "$module_dir" || die "could not create $module_dir -- check you have write access to --root $root"

if [ "$build_mode" = true ]; then
    echo "$script_name: building $pkg_name (release)..." >&2
    # Ask cargo where it put the binary rather than guessing target/release/
    # <pkg_name>: that guess ignores a non-default target-dir and can
    # silently pick up a stale binary from an earlier build.
    json_file=$(mktemp)
    trap 'rm -f "$json_file"' EXIT
    cargo build --release --manifest-path "$manifest" --message-format=json-render-diagnostics >"$json_file" \
        || die "cargo build --release --manifest-path $manifest failed -- see its own output above"
    bin_path=$(grep '"reason":"compiler-artifact"' "$json_file" | grep '"kind":\[[^]]*"bin"[^]]*\]' \
        | grep -o '"executable":"[^"]*"' | sed -E 's/^"executable":"//; s/"$//' | head -n1)
    [ -n "$bin_path" ] || die "could not find a built \"bin\" target executable for $pkg_name in cargo's own output"
else
    bin_path="$binary_path"
fi

exec_dest="$module_dir/$name.exec"
signature_dest="$module_dir/$name.signature"
cp "$bin_path" "$exec_dest"
cp "$signature_path" "$signature_dest"
chmod 755 "$exec_dest"
chmod 644 "$signature_dest"

if [ "$setuid" = true ]; then
    chown root:root "$exec_dest" "$signature_dest"
    chmod 4755 "$exec_dest"
    echo "$script_name: installed \$$namespace.$name -> $exec_dest (setuid-root)" >&2
else
    echo "$script_name: installed \$$namespace.$name -> $exec_dest" >&2
fi
