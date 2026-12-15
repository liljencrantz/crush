#!/bin/sh
#
# Regenerates docs/builtins.html: runs generate_docs.crush with every native command
# in this workspace discoverable, so the docs cover them no matter what happens to be
# installed on the machine generating them (or which platform it is: the Linux-only
# $systemd.journal is documented from macOS too).
#
# Native commands are documented from their .signature alone, so none is built (only
# checked, where build.rs generates the signature): each
# goes into a private module directory next to a placeholder .exec that is never run.
# That directory stands in for the user's own ~/.config/crush, so modules installed
# there stay out of the docs as well. (Anything under /etc/crush/modules is still seen.)
#
# Usage: scripts/generate_docs.sh [crush binary, default ./target/debug/crush]

set -eu
cd "$(dirname "$0")/.."
crush=${1:-./target/debug/crush}

config_home=$(mktemp -d)
trap 'rm -rf "$config_home"' EXIT

# The [package.metadata.native-command] table's namespace, if the manifest has one.
namespace_of() {
    awk '
        $0 == "[package.metadata.native-command]" { in_sec = 1; next }
        /^\[/ { in_sec = 0 }
        in_sec && match($0, /^namespace[[:space:]]*=[[:space:]]*"[^"]*"/) {
            sub(/^[^"]*"/, ""); sub(/".*/, ""); print; exit
        }
    ' "$1"
}

for manifest in */Cargo.toml; do
    crate=$(dirname "$manifest")
    namespace=$(namespace_of "$manifest")
    [ -n "$namespace" ] || continue
    # Same naming as scripts/install.sh: the crate name without its native- prefix.
    name=${crate#native-}
    # Some crates write their .signature from build.rs (it's derived from their
    # argument struct); `cargo check` runs that without building the binary.
    if [ -f "$crate/build.rs" ]; then
        cargo check --quiet -p "$crate"
    fi
    [ -f "$crate/$name.signature" ] || { echo "$0: missing $crate/$name.signature" >&2; exit 1; }
    module_dir="$config_home/crush/modules/$namespace"
    mkdir -p "$module_dir"
    cp "$crate/$name.signature" "$module_dir/"
    printf '#!/bin/sh\necho "placeholder for documentation only" >&2\nexit 1\n' > "$module_dir/$name.exec"
    chmod 755 "$module_dir/$name.exec"
done

XDG_CONFIG_HOME=$config_home "$crush" generate_docs.crush > docs/builtins.html
