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
set -euo pipefail

script_name=$(basename "$0")

usage() {
    cat <<EOF
Usage: $script_name --path <crate-dir> --namespace <namespace> [--root <dir>] [--name <name>]
   or: $script_name --binary <built-exec> --signature <file> --namespace <namespace> --name <name> [--root <dir>]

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
EOF
}

die() {
    echo "$script_name: error: $*" >&2
    exit 1
}

crate_path=""
namespace=""
root=""
name=""
binary_path=""
signature_path=""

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

err_file=$(mktemp "${TMPDIR:-/tmp}/install-native-command.XXXXXX")
json_file=$(mktemp "${TMPDIR:-/tmp}/install-native-command.XXXXXX")
# Tracks the one temp file install_atomic() currently has in flight (there's
# never more than one outstanding at a time: each call either renames it away or
# dies before the next call starts), so the EXIT trap can clean it up on any
# failure. Deliberately a plain scalar, not a bash array -- macOS's shipped
# /usr/bin/env bash is still 3.2, whose `set -u` treats expanding an empty array
# (`"${arr[@]}"` with zero elements) as an unbound-variable error.
current_tmp=""
trap 'rm -f "$err_file" "$json_file" "$current_tmp"' EXIT

# Writability/creatability check on the target directory happens BEFORE the
# (potentially slow, LTO release) build below, so a doomed install fails fast
# instead of wasting a full build first.
module_dir="$root/modules/$namespace"
if ! mkdir -p "$module_dir" 2>"$err_file"; then
    die "could not create module directory $module_dir: $(cat "$err_file") (check that you have write access to --root $root, or rerun with a --root you own -- this script never escalates privileges on its own)"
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

# Atomic install: write to a temp file in the same directory, then rename into
# place, for both the .exec and the .signature file -- a plain `cp` over the
# destination could leave a half-written file visible to a concurrently-running
# crush process (module discovery only runs at process startup, but a new process
# could start mid-copy), and on Linux, overwriting a binary that's currently
# executing (an already-running procs.exec) with a direct write can fail with
# ETXTBSY; rename() doesn't have either problem.
install_atomic() {
    local src="$1" dest="$2" mode="$3"
    current_tmp=$(mktemp "$(dirname "$dest")/.$(basename "$dest").XXXXXX")
    cp "$src" "$current_tmp" 2>"$err_file" || die "could not copy $src to $current_tmp: $(cat "$err_file")"
    chmod "$mode" "$current_tmp" || die "could not chmod $current_tmp"
    mv -f "$current_tmp" "$dest" || die "could not install $current_tmp as $dest"
    current_tmp=""
}

exec_dest="$module_dir/$name.exec"
install_atomic "$bin_path" "$exec_dest" 755

signature_dest="$module_dir/$name.signature"
install_atomic "$signature_path" "$signature_dest" 644

echo "$script_name: installed \$$namespace.$name -> $exec_dest" >&2
